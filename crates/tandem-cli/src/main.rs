//! `tandem` command line interface.

use std::io::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use tandem_core::config::{Config, Role};
use tandem_core::paths::Paths;
use tandem_daemon::TrustedStore;
use tandem_net::Identity;
use tandem_platform::Platform;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::{error, info};
use tracing_subscriber::filter::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "tandem",
    version,
    about = "Two machines, one desk: seamless keyboard, mouse, clipboard and files.",
    disable_help_subcommand = true
)]
struct Cli {
    /// Path to config.toml (defaults to %APPDATA%\Tandem\config.toml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run as the primary (owns the physical input).
    Serve(ServeArgs),
    /// Run as the secondary (receives input and injects it).
    Connect(ConnectArgs),
    /// Pair this machine with a primary using a one-time code.
    Pair(PairArgs),
    /// Connect and print the server fingerprint without sending a code.
    Probe(ProbeArgs),
    /// List nearby Tandem machines discovered on the LAN.
    Discover(DiscoverArgs),
    /// Print the status reported by the local daemon.
    Status(StatusArgs),
    /// Send files to the connected peer.
    Send(SendArgs),
    /// Generate a new pairing code on the primary.
    Code,
    /// List paired clients (primary).
    Clients,
    /// Revoke paired clients (primary).
    Revoke(RevokeArgs),
    /// Print the server certificate fingerprint.
    Fingerprint,
    /// Set which side the second screen is on: left, right, top or bottom.
    Layout {
        /// Where the secondary screen is relative to this PC.
        side: String,
    },
    /// Generate a new server certificate and key (all clients must re-pair).
    Rotate,
    /// Diagnose the local environment.
    Doctor(DoctorArgs),
}

#[derive(clap::Args, Debug)]
struct ServeArgs {
    /// Override the advertised device name.
    #[arg(long)]
    name: Option<String>,
    /// Override the bind address.
    #[arg(long)]
    bind: Option<String>,
    /// Override the TCP port.
    #[arg(long)]
    port: Option<u16>,
    /// Use the deterministic mock platform (no real hooks).
    #[arg(long)]
    mock: bool,
}

#[derive(clap::Args, Debug)]
struct ConnectArgs {
    /// Primary host or IP.
    #[arg(long)]
    host: Option<String>,
    /// Primary port.
    #[arg(long)]
    port: Option<u16>,
    /// Use the deterministic mock platform.
    #[arg(long)]
    mock: bool,
    /// Override the advertised device name.
    #[arg(long)]
    name: Option<String>,
}

#[derive(clap::Args, Debug)]
struct PairArgs {
    /// Primary host or IP.
    #[arg(long)]
    host: String,
    /// Primary port.
    #[arg(long, default_value_t = tandem_core::version::DEFAULT_PORT)]
    port: u16,
    /// Pairing code shown on the primary. Prompted if omitted.
    #[arg(long)]
    code: Option<String>,
    /// Ask the primary for approval instead of using a one-time code.
    #[arg(long)]
    request: bool,
    /// Expected server fingerprint (from `tandem fingerprint` on the primary).
    /// If omitted, pair asks for confirmation interactively.
    #[arg(long)]
    fingerprint: Option<String>,
}

#[derive(clap::Args, Debug)]
struct DiscoverArgs {
    /// Print raw JSON lines.
    #[arg(long)]
    json: bool,
    /// Discovery port to probe.
    #[arg(long, default_value_t = tandem_core::version::DEFAULT_DISCOVERY_PORT)]
    port: u16,
    /// Seconds to wait for answers.
    #[arg(long, default_value_t = 2)]
    wait: u64,
}

#[derive(clap::Args, Debug)]
struct ProbeArgs {
    /// Primary host or IP.
    #[arg(long)]
    host: String,
    /// Primary port.
    #[arg(long, default_value_t = tandem_core::version::DEFAULT_PORT)]
    port: u16,
}

#[derive(clap::Args, Debug)]
struct StatusArgs {
    /// Print raw JSON.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args, Debug)]
struct SendArgs {
    /// Files or directories to send.
    #[arg(required = true)]
    paths: Vec<PathBuf>,
}

#[derive(clap::Args, Debug)]
#[command(group(
    clap::ArgGroup::new("target")
        .required(true)
        .args(["all", "device"])
))]
struct RevokeArgs {
    /// Revoke every paired client.
    #[arg(long)]
    all: bool,
    /// Revoke one client by device id.
    #[arg(long)]
    device: Option<String>,
}

#[derive(clap::Args, Debug)]
struct DoctorArgs {
    /// Use the mock platform instead of installing hooks.
    #[arg(long)]
    mock: bool,
    /// Skip platform checks entirely.
    #[arg(long)]
    no_platform: bool,
}

fn main() -> Result<()> {
    // Russian help and diagnostic text must not become mojibake in cmd.exe.
    #[cfg(windows)]
    tandem_platform_windows::enable_utf8_console();

    // Logging is available before any path or config work, so a failure to
    // create %APPDATA%\Tandem or to parse config.toml is reported through the
    // log instead of vanishing into `?`.
    let mut logging = init_logging();
    let cli = Cli::parse();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(4)
        .build()
        .context("cannot start async runtime")?;

    runtime.block_on(async move {
        let paths = match Paths::resolve() {
            Ok(paths) => paths,
            Err(error) => {
                error!(
                    error = %error,
                    "cannot resolve the Tandem data directory"
                );
                return Err(error).context("cannot resolve the Tandem data directory");
            }
        };
        logging.enable_file(&paths);

        let config_path = cli.config.clone().unwrap_or_else(|| paths.config_file());
        let mut config = match Config::load_or_create(&config_path) {
            Ok(config) => config,
            Err(error) => {
                error!(
                    path = %config_path.display(),
                    error = %error,
                    "cannot load the configuration"
                );
                return Err(error)
                    .with_context(|| format!("cannot load {}", config_path.display()));
            }
        };
        logging.apply_level(&config.logging.level);
        if !config.logging.file {
            logging.disable_file();
        }

        info!(
            version = env!("CARGO_PKG_VERSION"),
            role = if config.role.is_primary() {
                "primary"
            } else {
                "secondary"
            },
            port = config.network.port,
            fingerprint = %existing_fingerprint(&paths),
            "tandem starting"
        );

        match cli.command {
            Command::Serve(args) => serve(config, paths, config_path, args).await,
            Command::Connect(args) => connect(&mut config, paths, config_path, args).await,
            Command::Pair(args) => pair(&config, &paths, args).await,
            Command::Probe(args) => probe(&config, &paths, args).await,
            Command::Discover(args) => discover(&paths, args).await,
            Command::Status(args) => status(&paths, args).await,
            Command::Send(args) => send(&paths, args).await,
            Command::Code => code(&paths).await,
            Command::Clients => clients(&paths).await,
            Command::Revoke(args) => revoke(&paths, args).await,
            Command::Fingerprint => fingerprint(&paths),
            Command::Layout { side } => layout(&mut config, &config_path, &side),
            Command::Rotate => rotate(&paths),
            Command::Doctor(args) => doctor(&config, &paths, args).await,
        }
    })
}

/// Fingerprint of the identity already on disk, or `-` when there is none.
///
/// Unlike [`Identity::load_or_create`], this never generates files: the startup
/// line and `doctor` must stay read-only.
fn existing_fingerprint(paths: &Paths) -> String {
    load_identity_read_only(paths)
        .map(|identity| identity.fingerprint_hex())
        .unwrap_or_else(|| "-".to_string())
}

/// Load an existing identity without creating one; `None` if either file is
/// missing or unreadable.
fn load_identity_read_only(paths: &Paths) -> Option<Identity> {
    let cert = std::fs::read_to_string(paths.cert_file()).ok()?;
    let key = std::fs::read_to_string(paths.key_file()).ok()?;
    Identity::from_pem(cert, key).ok()
}

/// Number of daily log files kept under `<data>/logs`.
const MAX_LOG_FILES: usize = 14;

/// A file writer that can be switched on once the data directory is known.
///
/// Logging has to start before `Paths::resolve`/`Config::load`, but the log
/// file lives under the data directory. The console layer is active from the
/// first statement; records written to this sink before [`Logging::enable_file`]
/// are discarded, and everything after it reaches the file.
#[derive(Clone, Default)]
struct FileSink {
    writer: Arc<std::sync::Mutex<Option<tracing_appender::non_blocking::NonBlocking>>>,
}

impl std::io::Write for FileSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let Ok(mut guard) = self.writer.lock() else {
            return Ok(buf.len());
        };
        match guard.as_mut() {
            Some(writer) => writer.write(buf),
            None => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let Ok(mut guard) = self.writer.lock() else {
            return Ok(());
        };
        match guard.as_mut() {
            Some(writer) => writer.flush(),
            None => Ok(()),
        }
    }
}

/// Process-wide logger handle.
struct Logging {
    filter: tracing_subscriber::reload::Handle<EnvFilter, tracing_subscriber::Registry>,
    sink: FileSink,
    guard: Option<tracing_appender::non_blocking::WorkerGuard>,
}

impl Logging {
    /// Start writing to `<data>/logs` and keep at most [`MAX_LOG_FILES`].
    fn enable_file(&mut self, paths: &Paths) {
        prune_logs(&paths.logs_dir());
        let appender = tracing_appender::rolling::daily(paths.logs_dir(), "tandem.log");
        let (writer, guard) = tracing_appender::non_blocking(appender);
        if let Ok(mut sink) = self.sink.writer.lock() {
            *sink = Some(writer);
        }
        self.guard = Some(guard);
    }

    /// Stop writing to the log file when the config disables it.
    fn disable_file(&mut self) {
        if let Ok(mut sink) = self.sink.writer.lock() {
            *sink = None;
        }
        self.guard = None;
    }

    /// Apply `logging.level` unless `RUST_LOG` was set explicitly.
    fn apply_level(&self, level: &str) {
        if std::env::var_os("RUST_LOG").is_some() {
            return;
        }
        let filter = EnvFilter::new(format!("tandem={level},warn"));
        if let Err(error) = self.filter.reload(filter) {
            eprintln!("warning: cannot apply the configured log level '{level}': {error}");
        }
    }
}

/// Remove the oldest daily files so the log directory stays bounded.
fn prune_logs(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut logs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.starts_with("tandem.log."))
                .unwrap_or(false)
        })
        .collect();
    logs.sort();
    let excess = logs.len().saturating_sub(MAX_LOG_FILES);
    for path in logs.into_iter().take(excess) {
        let _ = std::fs::remove_file(path);
    }
}

fn init_logging() -> Logging {
    use tracing_subscriber::prelude::*;

    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("tandem=info,warn"));
    let (filter, filter_handle) = tracing_subscriber::reload::Layer::new(filter);
    let sink = FileSink::default();
    let console = tracing_subscriber::fmt::layer()
        .with_target(false)
        .with_writer(std::io::stderr)
        .compact();
    let file = {
        let sink = sink.clone();
        tracing_subscriber::fmt::layer()
            .with_writer(move || sink.clone())
            .with_ansi(false)
            .with_target(true)
    };
    let subscriber = tracing_subscriber::registry()
        .with(filter)
        .with(console)
        .with(file);
    if let Err(error) = subscriber.try_init() {
        // A subscriber can already be installed when the CLI is embedded or a
        // test harness runs it. Say so instead of silently dropping our layers.
        eprintln!(
            "warning: logging is already initialised; keeping the existing subscriber: {error}"
        );
    }
    Logging {
        filter: filter_handle,
        sink,
        guard: None,
    }
}

fn make_platform(mock: bool) -> Result<Arc<dyn Platform>> {
    if mock {
        return Ok(Arc::new(tandem_platform::MockPlatform::new()));
    }
    #[cfg(windows)]
    {
        let platform = tandem_platform_windows::Win32Platform::start()
            .map_err(|e| anyhow!("cannot start Windows input backend: {e}"))?;
        Ok(Arc::new(platform))
    }
    #[cfg(not(windows))]
    {
        bail!("real input capture is only implemented on Windows; use --mock")
    }
}

async fn serve(
    mut config: Config,
    paths: Paths,
    config_path: PathBuf,
    args: ServeArgs,
) -> Result<()> {
    config.role = Role::Primary;
    if let Some(name) = args.name {
        config.device_name = name;
    }
    if let Some(bind) = args.bind {
        config.network.bind = bind;
    }
    if let Some(port) = args.port {
        config.network.port = port;
    }
    config.validate()?;

    let platform = make_platform(args.mock)?;
    print_banner("primary", &config);
    let bind = config.network.bind.clone();
    let daemon = tandem_daemon::start_primary(config, paths, platform, config_path)
        .await
        .context("cannot start primary")?;

    println!("  Слушаю:      {bind}:{}", daemon.listen_port());
    if let Some(code) = daemon.pairing_code() {
        println!("  Код:         {code}   (действует 5 минут)");
        println!("               на второй машине: tandem pair --host <ip> --code {code}");
    }
    if let Some(port) = daemon.discovery_port() {
        println!("  Обнаружение: UDP {port}");
    }
    // `publish_port_or_fail` in the daemon guarantees a non-zero port, so this
    // prints the value instead of duplicating the contract with a dead check.
    println!("  Control API: 127.0.0.1:{}", daemon.control_port());
    println!("\n  Ctrl+C — остановить.\n");

    // Stop on Ctrl+C or when the control API receives `shutdown` and the
    // daemon signals that it is winding down.
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = daemon.exited() => {}
    }
    println!("\nОстанавливаюсь…");
    daemon.stop().await;
    Ok(())
}

async fn connect(
    config: &mut Config,
    paths: Paths,
    config_path: PathBuf,
    args: ConnectArgs,
) -> Result<()> {
    config.role = Role::Secondary;
    if let Some(name) = args.name {
        config.device_name = name;
    }
    if let Some(host) = &args.host {
        config.client.host = host.clone();
    }
    if let Some(port) = args.port {
        config.client.port = port;
    }
    config.validate()?;

    let platform = make_platform(args.mock)?;
    print_banner("secondary", config);
    let daemon =
        tandem_daemon::start_secondary(config.clone(), paths, platform, None, false, config_path)
            .await
            .context("cannot start secondary")?;

    println!(
        "  Пир:         {}:{}",
        config.client.host, config.client.port
    );
    println!("  Сопряжение:  автоматически, если есть сохранённый токен");
    println!("\n  Ctrl+C — остановить.\n");

    // Stop on Ctrl+C or when the control API receives `shutdown` and the
    // daemon signals that it is winding down.
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = daemon.exited() => {}
    }
    println!("\nОстанавливаюсь…");
    daemon.stop().await;
    Ok(())
}

async fn pair(config: &Config, paths: &Paths, args: PairArgs) -> Result<()> {
    println!("Соединяюсь с {}:{}…", args.host, args.port);
    let probe = tandem_daemon::pair_probe(config, paths, &args.host, args.port)
        .await
        .context("не удалось установить TLS-соединение")?;
    let fingerprint = probe.fingerprint();
    println!("\nСервер:      {}", probe.server_name());
    println!("Отпечаток:   {fingerprint}");

    match &args.fingerprint {
        Some(expected) => {
            if !same_fingerprint(expected, &fingerprint) {
                bail!(
                    "отпечаток не совпадает с ожидаемым ({expected}).\nСоединение прервано, код не отправлен."
                );
            }
            println!("Отпечаток совпадает с указанным.");
        }
        None => {
            println!("\nСверьте его с выводом `tandem fingerprint` на главной машине.");
            print!("Совпадает? [y/N]: ");
            std::io::stdout().flush().ok();
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            let answer = answer.trim().to_ascii_lowercase();
            if !matches!(answer.as_str(), "y" | "yes" | "да" | "д") {
                bail!("сопряжение отменено; код не отправлен");
            }
        }
    }

    let code = if args.request {
        println!("\nОтправляю запрос на подтверждение.");
        println!("Подтвердите подключение в приложении Tandem на основной машине.");
        let expected = tandem_daemon::parse_fingerprint(&fingerprint);
        drop(probe);
        let (server_name, fingerprint) =
            tandem_daemon::pair_request_pinned(config, paths, &args.host, args.port, expected)
                .await
                .context("запрос сопряжения не удался")?;
        println!("\nГотово.");
        println!("  Сервер:       {server_name}");
        println!("  Отпечаток:    {fingerprint}");
        println!("\nТеперь можно запускать: tandem connect");
        return Ok(());
    } else {
        match args.code {
            Some(code) => code,
            None => {
                print!("Код сопряжения: ");
                std::io::stdout().flush().ok();
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                line.trim().to_string()
            }
        }
    };
    if code.trim().is_empty() {
        bail!("код не введён");
    }

    // `fingerprint` is the value the user just compared and approved (or the
    // `--fingerprint` argument that was checked against it). The code may only
    // ever be sent to a server presenting exactly this certificate.
    let (server_name, fingerprint) = match probe
        .confirm(paths, &args.host, args.port, code.trim())
        .await
    {
        Ok(done) => done,
        Err(error) => {
            // The primary drops an unauthenticated connection after
            // AUTH_TIMEOUT (15 s), while reading the fingerprint and typing
            // the code can easily take longer. A dropped connection is not
            // a rejection: reconnect once and resend — but only after
            // proving the certificate did not change under our feet.
            if !is_connection_break(&error) {
                return Err(error).context("сопряжение не удалось");
            }
            println!("\nСоединение с основной машиной прервано — похоже, истёк таймаут");
            println!("ожидания кода на primary. Переподключаюсь и сверяю отпечаток…");
            let again = tandem_daemon::pair_probe(config, paths, &args.host, args.port)
                .await
                .context("не удалось переподключиться после разрыва; повторите `tandem pair`")?;
            let observed = again.fingerprint();
            match plan_after_confirm_failure(&error, &fingerprint, &observed) {
                ConfirmOutcome::Resend => {
                    println!("Отпечаток тот же. Отправляю код.");
                    println!("Если код уже был принят на primary, получите новый: `tandem code`.");
                    again
                        .confirm(paths, &args.host, args.port, code.trim())
                        .await
                        .context("сопряжение не удалось после переподключения")?
                }
                ConfirmOutcome::Stop(message) => bail!("{message}"),
            }
        }
    };

    println!("\nГотово.");
    println!("  Сервер:       {server_name}");
    println!("  Отпечаток:    {fingerprint}");
    println!("\nТеперь можно запускать: tandem connect");
    Ok(())
}

fn same_fingerprint(a: &str, b: &str) -> bool {
    fn norm(value: &str) -> String {
        value
            .trim()
            .trim_start_matches("SHA256:")
            .trim_start_matches("sha256:")
            .replace(':', "")
            .to_ascii_lowercase()
    }
    norm(a) == norm(b)
}

/// What to do after `PairProbe::confirm` failed.
#[derive(Debug, PartialEq, Eq)]
enum ConfirmOutcome {
    /// The connection was torn down while the certificate stayed the same:
    /// reconnect once and resend the code.
    Resend,
    /// Send nothing else; show this text to the user (Russian, for the CLI).
    Stop(String),
}

/// Decide whether a failed code confirmation may be retried.
///
/// `confirmed` is the fingerprint the user saw and approved, `observed` the one
/// a fresh connection presents. A retry requires **both** that the failure is a
/// transport break (not a refusal or a client-side timeout) and that the server
/// still presents the confirmed certificate; anything else must stop, because
/// the one-time code may never follow a certificate the user did not approve.
///
/// Re-checking the error here (the caller already skipped the reconnect for
/// non-break failures) keeps `Resend` safe on its own: it is never returned for
/// anything but an unchanged certificate after a dropped connection.
fn plan_after_confirm_failure(
    error: &anyhow::Error,
    confirmed: &str,
    observed: &str,
) -> ConfirmOutcome {
    if !is_connection_break(error) {
        return ConfirmOutcome::Stop(format!("{error:#}"));
    }
    if same_fingerprint(confirmed, observed) {
        return ConfirmOutcome::Resend;
    }
    ConfirmOutcome::Stop(format!(
        "отпечаток сервера изменился за время ввода (было {confirmed}, сейчас {observed}).\n\
         Повторно код не отправлен. Повторите `tandem pair` и сверьте отпечаток заново."
    ))
}

/// Whether `error` means the connection died, rather than that the server said
/// no.
///
/// Only a positive match counts: a message that is not recognised as a break is
/// treated as a refusal, so an unexpected error never causes the pairing code to
/// be sent a second time. The messages come from `tandem_net`: `NetError::Closed`
/// ("peer closed the connection"), `IoFailure` ("network I/O failed during …
/// (os error 10054)") and rustls ("peer closed connection without sending TLS
/// close_notify"). Timeouts are deliberately absent: the server may still be
/// working on the code we already sent.
fn is_connection_break(error: &anyhow::Error) -> bool {
    const MARKERS: &[&str] = &[
        // `NetError::Closed` ("peer closed the connection") and friends.
        "closed the connection",
        "connection closed",
        "connection reset",
        "connection aborted",
        "broken pipe",
        "unexpected end of file",
        "early eof",
        "not connected",
        "close_notify",
        "closenotify",
        // WSAECONNABORTED / WSAECONNRESET / WSAESHUTDOWN.
        "os error 10053",
        "os error 10054",
        "os error 10058",
    ];
    let message = format!("{error:#}").to_ascii_lowercase();
    MARKERS.iter().any(|marker| message.contains(marker))
}

async fn probe(config: &Config, paths: &Paths, args: ProbeArgs) -> Result<()> {
    let probe = tandem_daemon::pair_probe(config, paths, &args.host, args.port)
        .await
        .context("не удалось подключиться к primary")?;
    let payload = serde_json::json!({
        "ok": true,
        "server": probe.server_name(),
        "fingerprint": probe.fingerprint(),
        "host": args.host,
        "port": args.port,
    });
    println!("{}", payload);
    Ok(())
}

async fn discover(paths: &Paths, args: DiscoverArgs) -> Result<()> {
    let local_id = std::fs::read_to_string(paths.device_file())
        .ok()
        .and_then(|text| serde_json::from_str::<tandem_core::device::DeviceIdentity>(&text).ok())
        .map(|device| device.id)
        .unwrap_or_default();
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0")
        .await
        .context("cannot open the discovery socket")?;
    socket.set_broadcast(true).ok();
    let mut targets: Vec<std::net::IpAddr> = vec![std::net::IpAddr::from([255, 255, 255, 255])];
    #[cfg(windows)]
    {
        for address in tandem_platform_windows::directed_broadcasts() {
            if !targets.contains(&address) {
                targets.push(address);
            }
        }
    }
    for target in targets {
        let _ = socket
            .send_to(tandem_daemon::discovery::probe_bytes(), (target, args.port))
            .await;
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(args.wait.max(1));
    let mut seen: Vec<tandem_daemon::discovery::Announcement> = Vec::new();
    let mut buffer = [0u8; tandem_daemon::discovery::MAX_DATAGRAM + 1];
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, socket.recv_from(&mut buffer)).await {
            Ok(Ok((len, _from))) => {
                if let Some(found) =
                    tandem_daemon::discovery::parse_announcement(&buffer[..len], &local_id)
                {
                    if !seen.iter().any(|peer| peer.device_id == found.device_id) {
                        seen.push(found);
                    }
                }
            }
            Ok(Err(_)) | Err(_) => break,
        }
    }

    if args.json {
        for peer in &seen {
            println!("{}", serde_json::to_string(peer)?);
        }
        return Ok(());
    }
    if seen.is_empty() {
        println!("Никого не найдено на порту {}.", args.port);
        println!("Проверьте, что Tandem запущен и UDP не заблокирован брандмауэром.");
        return Ok(());
    }
    for peer in &seen {
        println!(
            "  {:<20} {:<10} {:>5}  {}",
            peer.name, peer.role, peer.port, peer.fingerprint
        );
        println!("    id: {}  version: {}", peer.device_id, peer.version);
    }
    Ok(())
}

async fn status(paths: &Paths, args: StatusArgs) -> Result<()> {
    let value = control_call(paths, serde_json::json!({"cmd": "status"})).await?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    let state = value
        .get("state")
        .ok_or_else(|| anyhow!("daemon returned no state"))?;
    let text = |key: &str| state.get(key).and_then(|v| v.as_str()).unwrap_or("—");
    println!("Tandem {}", text("version"));
    println!("  Роль:        {}", text("role"));
    println!("  Устройство:  {}", text("device_name"));
    println!("  Статус:      {}", text("status"));
    println!("  Платформа:   {}", text("platform"));
    if let Some(peer) = state.get("peer").filter(|v| !v.is_null()) {
        println!(
            "  Пир:         {} ({})",
            peer.get("name").and_then(|v| v.as_str()).unwrap_or("—"),
            peer.get("addr").and_then(|v| v.as_str()).unwrap_or("—")
        );
    } else {
        println!("  Пир:         не подключён");
    }
    println!(
        "  Захват:      {}",
        if state
            .get("captured")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            "да"
        } else {
            "нет"
        }
    );
    if let Some(rtt) = state.get("rtt_ms").and_then(|v| v.as_u64()) {
        println!("  RTT:         {rtt} ms");
    }
    println!(
        "  Буфер:       {} событий",
        state
            .get("clipboard_events")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
    );
    if let Some(code) = state.get("pairing_code").and_then(|v| v.as_str()) {
        let left = state
            .get("pairing_seconds_left")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        println!("  Код:         {code} ({left}s)");
    }
    if let Some(pending) = state.get("pending_pairing").filter(|v| !v.is_null()) {
        println!(
            "  Запрос:      {} ({}) — подтвердите или отклоните в приложении",
            pending.get("name").and_then(|v| v.as_str()).unwrap_or("?"),
            pending.get("addr").and_then(|v| v.as_str()).unwrap_or("?")
        );
    }
    if let Some(discovered) = state.get("discovered").and_then(|v| v.as_array()) {
        for peer in discovered {
            println!(
                "  Рядом:       {} ({}) {}:{} trusted={}",
                peer.get("name").and_then(|v| v.as_str()).unwrap_or("?"),
                peer.get("role").and_then(|v| v.as_str()).unwrap_or("?"),
                peer.get("host").and_then(|v| v.as_str()).unwrap_or("?"),
                peer.get("port").and_then(|v| v.as_u64()).unwrap_or(0),
                peer.get("trusted")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
            );
        }
    }
    if let Some(trusted) = state.get("trusted").and_then(|v| v.as_array()) {
        for peer in trusted {
            println!(
                "  Доверенный:  {} {}:{} connected={}",
                peer.get("name").and_then(|v| v.as_str()).unwrap_or("?"),
                peer.get("host").and_then(|v| v.as_str()).unwrap_or("?"),
                peer.get("port").and_then(|v| v.as_u64()).unwrap_or(0),
                peer.get("connected")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
            );
        }
    }
    if let Some(transfers) = state.get("transfers").and_then(|v| v.as_array()) {
        for transfer in transfers.iter().rev().take(5) {
            println!(
                "  Передача #{}: {} / {} — {}",
                transfer.get("id").and_then(|v| v.as_u64()).unwrap_or(0),
                transfer
                    .get("transferred")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                transfer
                    .get("total_bytes")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                transfer
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?")
            );
        }
    }
    if let Some(error) = state.get("last_error").and_then(|v| v.as_str()) {
        println!("  Ошибка:      {error}");
    }
    Ok(())
}

async fn send(paths: &Paths, args: SendArgs) -> Result<()> {
    let mut absolute = Vec::new();
    for path in &args.paths {
        let canonical = std::fs::canonicalize(path)
            .with_context(|| format!("не найден путь {}", path.display()))?;
        absolute.push(canonical.to_string_lossy().to_string());
    }
    let value = control_call(paths, serde_json::json!({"cmd": "send", "paths": absolute})).await?;
    if value.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        println!(
            "Передача поставлена в очередь ({} элемент(ов)).",
            args.paths.len()
        );
        println!("Прогресс: tandem status.");
        Ok(())
    } else {
        bail!(
            "не удалось отправить: {}",
            value
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("неизвестная ошибка")
        )
    }
}

async fn code(paths: &Paths) -> Result<()> {
    let value = control_call(paths, serde_json::json!({"cmd": "code"})).await?;
    if let Some(code) = value.get("code").and_then(|v| v.as_str()) {
        let seconds = value
            .get("expires_in")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        println!("Код сопряжения: {code}");
        println!("Действует {seconds} секунд.");
        Ok(())
    } else {
        bail!(
            "не удалось получить код: {}",
            value
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("daemon не запущен?")
        )
    }
}

async fn clients(paths: &Paths) -> Result<()> {
    let value = control_call(paths, serde_json::json!({"cmd": "clients"})).await?;
    if let Some(list) = value.get("clients").and_then(|v| v.as_array()) {
        if list.is_empty() {
            println!("Нет сопряжённых клиентов.");
        }
        for client in list {
            println!(
                "  {}  {}  paired={} last_seen={}",
                client
                    .get("device_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?"),
                client
                    .get("device_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?"),
                client
                    .get("created_at_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                client
                    .get("last_seen_ms")
                    .and_then(|v| v.as_u64())
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "—".to_string())
            );
        }
        return Ok(());
    }
    bail!(
        "{}",
        value
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("daemon не запущен?")
    )
}

async fn revoke(paths: &Paths, args: RevokeArgs) -> Result<()> {
    let request = if args.all {
        serde_json::json!({"cmd": "revoke", "all": true})
    } else {
        let device = args
            .device
            .ok_or_else(|| anyhow::anyhow!("нужен --device <id> или --all"))?;
        serde_json::json!({"cmd": "revoke", "device_id": device})
    };
    let value = control_call(paths, request).await?;
    if value.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        println!("Готово.");
        Ok(())
    } else {
        bail!(
            "{}",
            value
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("неизвестная ошибка")
        )
    }
}

fn fingerprint(paths: &Paths) -> Result<()> {
    let identity = Identity::load_or_create(paths)?;
    println!("{}", identity.fingerprint_hex());
    println!("\nСверьте этот отпечаток с тем, что показал `tandem pair` на второй машине.");
    Ok(())
}

fn layout(config: &mut Config, path: &std::path::Path, side: &str) -> Result<()> {
    config.layout.side = match side.to_ascii_lowercase().as_str() {
        "left" => tandem_core::geometry::Edge::Left,
        "right" => tandem_core::geometry::Edge::Right,
        "top" => tandem_core::geometry::Edge::Top,
        "bottom" => tandem_core::geometry::Edge::Bottom,
        other => bail!("unknown side '{other}'; use left, right, top or bottom"),
    };
    config.save(path)?;
    println!("side={side}");
    Ok(())
}

fn rotate(paths: &Paths) -> Result<()> {
    println!("Пересоздаю сертификат и ключ…");
    let identity = Identity::rotate(paths)?;
    println!("Новый отпечаток: {}", identity.fingerprint_hex());
    println!("\nВсе клиенты должны выполнить `tandem pair` заново.");
    Ok(())
}

async fn doctor(config: &Config, paths: &Paths, args: DoctorArgs) -> Result<()> {
    let mut failures = 0usize;
    let mut check = |ok: bool, label: &str, detail: &str| {
        let mark = if ok { "OK  " } else { "FAIL" };
        println!("[{mark}] {label}: {detail}");
        if !ok {
            failures += 1;
        }
    };

    check(
        true,
        "OS",
        &format!("{} / {}", std::env::consts::OS, std::env::consts::ARCH),
    );
    check(true, "Data directory", &paths.root().display().to_string());
    let probe = paths.root().join(".doctor-write-test");
    let writable = std::fs::write(&probe, b"ok").is_ok();
    let _ = std::fs::remove_file(&probe);
    check(writable, "Writable", if writable { "yes" } else { "no" });

    let config_ok = config.validate().is_ok();
    check(
        config_ok,
        "Config",
        if config_ok {
            "valid"
        } else {
            "invalid (see config.toml)"
        },
    );

    check(
        config.network.port != 0,
        "Primary port",
        &config.network.port.to_string(),
    );

    let cert = paths.cert_file();
    let key = paths.key_file();
    match (cert.exists(), key.exists()) {
        (true, true) => match load_identity_read_only(paths) {
            Some(identity) => check(true, "Identity", &identity.fingerprint_hex()),
            None => check(
                false,
                "Identity",
                "cert.pem/key.pem are unreadable; run `tandem rotate`",
            ),
        },
        (false, false) => {
            println!("[INFO] Identity: not created yet (generated on first `tandem serve`)")
        }
        _ => check(
            false,
            "Identity",
            "only one of cert.pem/key.pem exists; run `tandem rotate`",
        ),
    }

    let credentials = TrustedStore::load(paths);
    let paired = credentials
        .as_ref()
        .map(|store| !store.is_empty())
        .unwrap_or(false);
    check(
        paired || config.role == Role::Primary,
        "Paired",
        if paired {
            "trusted primary token present"
        } else {
            "run `tandem pair --host <ip>` or connect from the app"
        },
    );

    // A running engine legitimately owns the port. Only a port held by a
    // foreign process is a failure; the old check treated a healthy machine
    // with `tandem serve` running as broken.
    if std::net::TcpListener::bind((config.network.bind.as_str(), config.network.port)).is_ok() {
        check(true, "Port availability", "свободен");
    } else {
        let ours = matches!(
            control_call(paths, serde_json::json!({"cmd": "status"})).await,
            Ok(value) if value.get("ok").and_then(|v| v.as_bool()) == Some(true)
        );
        if ours {
            check(
                true,
                "Port availability",
                "движок уже работает (control API отвечает)",
            );
        } else {
            check(
                false,
                "Port availability",
                "занят другим процессом (остановите его или смените порт)",
            );
        }
    }

    if args.no_platform {
        println!("[SKIP] Platform: disabled by --no-platform");
    } else if args.mock {
        let platform = tandem_platform::MockPlatform::new();
        check(
            !platform.displays().is_empty(),
            "Platform (mock)",
            &format!("{} display(s)", platform.displays().len()),
        );
    } else {
        #[cfg(windows)]
        {
            // `doctor` must not touch the desktop: starting the backend with the
            // input reset would clear another application's cursor clip.
            match tandem_platform_windows::Win32Platform::start_with_input_reset(false) {
                Ok(platform) => {
                    let displays = platform.displays();
                    check(
                        !displays.is_empty(),
                        "Monitors",
                        &format!(
                            "{} display(s), bounds {:?}",
                            displays.len(),
                            platform.virtual_bounds()
                        ),
                    );
                    println!("[INFO] Clipboard: listener started");
                    println!("[INFO] Input hooks and raw input are active (test window: 0)");
                }
                Err(error) => check(false, "Platform", &error.to_string()),
            }
        }
        #[cfg(not(windows))]
        check(false, "Platform", "Windows backend unavailable on this OS");
    }

    println!();
    if failures == 0 {
        println!("Всё готово. Запустите `tandem serve` или `tandem connect --host <ip>`.");
        Ok(())
    } else {
        bail!("{failures} проверок не прошло");
    }
}

fn print_banner(role: &str, config: &Config) {
    println!();
    println!("  Tandem {} — {role}", tandem_core::version::VERSION);
    println!("  Устройство: {}", config.device_name);
    println!();
}

async fn control_call(paths: &Paths, request: serde_json::Value) -> Result<serde_json::Value> {
    let port_file = paths.control_port_file();
    if !port_file.exists() {
        bail!("daemon не запущен (нет {})", port_file.display());
    }
    let port: u16 = std::fs::read_to_string(&port_file)?.trim().parse()?;
    let token = std::fs::read_to_string(paths.daemon_token_file())
        .unwrap_or_default()
        .trim()
        .to_string();
    let mut request = request;
    if let Some(object) = request.as_object_mut() {
        object.insert("token".to_string(), serde_json::Value::String(token));
    }
    let address: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut stream = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(address))
        .await
        .map_err(|_| anyhow!("control API не отвечает"))?
        .context("не удалось подключиться к control API")?;
    let mut payload = serde_json::to_vec(&request)?;
    payload.push(b'\n');
    stream.write_all(&payload).await?;
    stream.flush().await.ok();

    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
        .await
        .map_err(|_| anyhow!("control API не ответил вовремя"))??;
    let text = String::from_utf8_lossy(&response);
    let line = text.lines().next().unwrap_or("{}");
    Ok(serde_json::from_str(line)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_serve() {
        let cli = Cli::try_parse_from(["tandem", "serve", "--mock"]).unwrap();
        assert!(matches!(cli.command, Command::Serve(_)));
    }

    #[test]
    fn cli_parses_pair() {
        let cli = Cli::try_parse_from(["tandem", "pair", "--host", "10.0.0.2"]).unwrap();
        match cli.command {
            Command::Pair(args) => {
                assert_eq!(args.host, "10.0.0.2");
                assert_eq!(args.port, tandem_core::version::DEFAULT_PORT);
            }
            _ => panic!("wrong command"),
        }
    }

    #[test]
    fn cli_requires_send_paths() {
        assert!(Cli::try_parse_from(["tandem", "send"]).is_err());
    }

    #[test]
    fn cli_parses_discover_and_request_pairing() {
        let cli = Cli::try_parse_from(["tandem", "discover", "--json"]).unwrap();
        match cli.command {
            Command::Discover(args) => {
                assert!(args.json);
                assert_eq!(args.port, tandem_core::version::DEFAULT_DISCOVERY_PORT);
            }
            _ => panic!("wrong command"),
        }

        let cli =
            Cli::try_parse_from(["tandem", "pair", "--host", "10.0.0.2", "--request"]).unwrap();
        match cli.command {
            Command::Pair(args) => assert!(args.request && args.code.is_none()),
            _ => panic!("wrong command"),
        }
    }

    #[test]
    fn dashboard_command_is_gone() {
        assert!(Cli::try_parse_from(["tandem", "dashboard"]).is_err());
    }

    #[test]
    fn confirm_retries_only_after_a_break_with_the_same_fingerprint() {
        let confirmed = "SHA256:aa11bb22";
        let breakage = anyhow!("peer closed the connection");

        // Same certificate after a break: resend once.
        assert_eq!(
            plan_after_confirm_failure(&breakage, confirmed, confirmed),
            ConfirmOutcome::Resend
        );
        // A Windows reset is a break too, and formatting differences in the
        // fingerprint must not turn a retry into a refusal.
        let reset = anyhow!("network I/O failed during frame read (os error 10054)");
        assert_eq!(
            plan_after_confirm_failure(&reset, confirmed, "aa:11:bb:22"),
            ConfirmOutcome::Resend
        );
        // A different certificate must never receive the code.
        match plan_after_confirm_failure(&breakage, confirmed, "SHA256:cc33dd44") {
            ConfirmOutcome::Stop(message) => assert!(message.contains("изменился")),
            ConfirmOutcome::Resend => panic!("a new certificate must not be trusted"),
        }
        // A refusal is not a break: never retried, original text preserved.
        let rejected = anyhow!("pairing rejected: wrong code");
        match plan_after_confirm_failure(&rejected, confirmed, confirmed) {
            ConfirmOutcome::Stop(message) => assert!(message.contains("pairing rejected")),
            ConfirmOutcome::Resend => panic!("a refusal must not be retried"),
        }
        // Refusal + changed fingerprint: still no resend.
        assert!(matches!(
            plan_after_confirm_failure(&rejected, confirmed, "SHA256:cc33dd44"),
            ConfirmOutcome::Stop(_)
        ));
    }

    #[test]
    fn client_timeouts_are_not_connection_breaks() {
        // The server may still be processing the code we sent, so a timeout on
        // our side must not trigger a second Authenticate.
        assert!(!is_connection_break(&anyhow!("handshake timed out")));
        assert!(!is_connection_break(&anyhow!(
            "operation timed out: frame write"
        )));
        assert!(is_connection_break(&anyhow!(
            "TLS: peer closed connection without sending TLS close_notify"
        )));
    }
}

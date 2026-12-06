//! Tandem daemon: session engine, control API and LAN discovery.
//!
//! The daemon owns the platform backend and exactly one logical peer session.
//! It is a library so the CLI, the GUI and integration tests can drive it.

#![deny(unsafe_code)]
#![warn(missing_docs)]

pub mod approval;
pub mod clipboard_sync;
pub mod control;
pub mod credentials;
pub mod discovery;
pub mod primary;
pub mod secondary;
pub mod state;
pub mod transfer;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use rand::RngCore;
use tandem_core::config::{Config, Role};
use tandem_core::device::DeviceIdentity;
use tandem_core::paths::Paths;
use tandem_net::{build_server_config, ClientStore, Identity, PairingState};
use tandem_platform::{Platform, PlatformEvent};
use tokio::net::TcpListener;
use tokio::sync::{watch, Mutex as AsyncMutex};
use tracing::{info, warn};

pub use approval::{PairingQueue, WaitOutcome};
pub use credentials::{parse_fingerprint, TrustedPeer, TrustedStore, CREDENTIALS_VERSION};
pub use secondary::{pair_once, pair_probe, pair_request, pair_request_pinned, PairProbe};

use crate::control::{ControlContext, ControlSlot};
use crate::state::{AppState, SharedState, TrustedPeer as TrustedPeerView};

/// Directory for received files, re-reading the session's config file for
/// every transfer.
///
/// The GUI edits `files.download_dir` in place; a session snapshot taken at
/// connect time would keep receiving into the old folder until a reconnect.
/// `config_path` is the file the engine was started with (`--config`), not
/// necessarily [`Paths::config_file`], so a portable or test instance follows
/// its own file.
///
/// A missing or unreadable config is reported once per transfer and falls back
/// to the value the session started with; it is never silently ignored because
/// a typo in the file would otherwise look like "the GUI setting does nothing".
pub(crate) fn live_download_dir(config_path: &Path, paths: &Paths, fallback: &Config) -> PathBuf {
    match Config::load(config_path) {
        Ok(config) => config.download_dir(paths),
        Err(error) => {
            warn!(
                path = %config_path.display(),
                %error,
                "cannot reload the config for the download folder; using the session value"
            );
            fallback.download_dir(paths)
        }
    }
}

/// Handle to a running daemon.
pub struct Daemon {
    shutdown: watch::Sender<bool>,
    /// `None` once the tasks have been joined (or the handle was taken).
    join: Option<tokio::task::JoinHandle<()>>,
    listen_port: u16,
    control_port: u16,
    discovery_port: Option<u16>,
    state: SharedState,
}

impl Daemon {
    /// TCP port the primary listens on (0 for a secondary).
    pub fn listen_port(&self) -> u16 {
        self.listen_port
    }

    /// Local control API port.
    pub fn control_port(&self) -> u16 {
        self.control_port
    }

    /// UDP discovery port, if discovery is enabled.
    pub fn discovery_port(&self) -> Option<u16> {
        self.discovery_port
    }

    /// Shared state handle (control API / CLI integration).
    pub fn state(&self) -> SharedState {
        Arc::clone(&self.state)
    }

    /// Current one-time pairing code (primary only).
    pub fn pairing_code(&self) -> Option<String> {
        self.state.read().pairing_code.clone()
    }

    /// Request shutdown and wait for tasks to finish.
    ///
    /// Safe to call after [`Daemon::wait_stopped`]: the join handle is taken
    /// once and never polled a second time.
    pub async fn stop(mut self) {
        let _ = self.shutdown.send(true);
        if let Some(mut join) = self.join.take() {
            if tokio::time::timeout(Duration::from_secs(5), &mut join)
                .await
                .is_err()
            {
                join.abort();
                let _ = join.await;
            }
        }
    }

    /// Resolve once a shutdown has been requested, without joining the tasks.
    ///
    /// A control `shutdown` command or [`Daemon::stop`] triggers it. The
    /// intended use is a `select!` next to the console signal handler:
    ///
    /// ```ignore
    /// tokio::select! {
    ///     _ = tokio::signal::ctrl_c() => {}
    ///     _ = daemon.exited() => {}
    /// }
    /// daemon.stop().await;
    /// ```
    ///
    /// The engine may still be tearing down when this resolves: the session
    /// closes, the listener stops and `control.port` is removed a moment later.
    /// Call [`Daemon::stop`] to join the tasks, or poll for the port file to
    /// disappear when the process must exit only after the engine is really
    /// gone.
    pub async fn exited(&self) {
        let mut shutdown = self.shutdown.subscribe();
        if *shutdown.borrow() {
            return;
        }
        while shutdown.changed().await.is_ok() {
            if *shutdown.borrow() {
                return;
            }
        }
    }

    /// Wait for the background tasks to finish, without requesting shutdown.
    ///
    /// Returns `false` when `timeout` elapsed first; the handle stays usable, so
    /// a caller may then call [`Daemon::stop`] to abort the tasks.
    pub async fn wait_stopped(&mut self, timeout: Duration) -> bool {
        let Some(mut join) = self.join.take() else {
            return true;
        };
        if tokio::time::timeout(timeout, &mut join).await.is_ok() {
            true
        } else {
            self.join = Some(join);
            false
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Dropping the handle used to close the watch channel, and the tasks
        // treat a closed channel as shutdown. The control API now also holds a
        // sender (to answer `shutdown` after its reply), so the channel no
        // longer closes by itself: signal explicitly, or a dropped handle would
        // leave the session, the listener and discovery running.
        let _ = self.shutdown.send(true);
    }
}

/// Start the system as a primary.
///
/// `config_path` is the file the `layout` control command rewrites; pass the
/// same path the CLI was started with.
pub async fn start_primary(
    config: Config,
    paths: Paths,
    platform: Arc<dyn Platform>,
    config_path: PathBuf,
) -> Result<Daemon> {
    if config.role != Role::Primary {
        return Err(anyhow!("start_primary called with a non-primary config"));
    }
    let identity = Identity::load_or_create(&paths).context("loading server identity")?;
    let device = DeviceIdentity::load_or_create(&paths, config.device_name.clone())
        .context("loading device identity")?;
    let clients = ClientStore::load(paths.clients_file()).context("loading clients")?;
    let clients = Arc::new(Mutex::new(clients));
    let pairing = Arc::new(Mutex::new(PairingState::new(
        Duration::from_secs(config.security.pair_code_ttl_secs),
        config.security.max_pair_attempts,
    )));
    let pairing_code = if config.security.allow_pairing {
        Some(pairing.lock().generate())
    } else {
        None
    };
    let queue = Arc::new(PairingQueue::new());

    let tls = build_server_config(&identity).context("building TLS configuration")?;
    let listener = TcpListener::bind((config.network.bind.as_str(), config.network.port))
        .await
        .with_context(|| {
            format!(
                "cannot listen on {}:{}",
                config.network.bind, config.network.port
            )
        })?;
    let listen_port = listener.local_addr()?.port();

    let platform_name = platform.name();
    let events = platform
        .take_events()
        .ok_or_else(|| anyhow!("platform event stream was already taken"))?;
    let events = Arc::new(AsyncMutex::new(events));

    let mut state = AppState::new("primary", config.device_name.clone(), platform_name);
    state.layout_side = primary::layout_name(config.layout.side).to_string();
    state.set_displays(&platform.displays());
    state.set_status("listening for a peer");
    if let Some(code) = &pairing_code {
        state.pairing_code = Some(code.clone());
        state.pairing_seconds_left = pairing.lock().seconds_left();
    }
    let state: SharedState = Arc::new(parking_lot::RwLock::new(state));

    let control: ControlSlot = Arc::new(Mutex::new(None));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let credentials = Arc::new(Mutex::new(
        TrustedStore::load(&paths).unwrap_or_else(|_| TrustedStore::empty(paths.client_file())),
    ));

    // Bind the control port *before* touching the token. A second engine, or a
    // GUI that restarts the old one too quickly, must fail cleanly instead of
    // rotating the secret every client is still using: with the token rotated
    // and the bind failing, every request would be `unauthorized` forever.
    let control_listener = control::bind(config.control.port).await.map_err(|error| {
        anyhow!(
            "cannot bind the control API on the loopback address: {}; is another Tandem engine running?",
            tandem_net::describe_io("binding the control API", &error)
        )
    })?;
    let control_port = {
        let token = daemon_token(&paths)?;
        publish_port_or_fail(control::serve(
            control_listener,
            Arc::new(ControlContext {
                role: Role::Primary,
                state: Arc::clone(&state),
                control: Arc::clone(&control),
                clients: Arc::clone(&clients),
                credentials,
                pairing: Arc::clone(&pairing),
                queue: Arc::clone(&queue),
                paths: paths.clone(),
                config_path: config_path.clone(),
                device: device.clone(),
                token,
                allow_pairing: config.security.allow_pairing,
                secondary: None,
                shutdown: shutdown_tx.clone(),
            }),
            shutdown_rx.clone(),
        ))?
    };

    let discovery_port = start_discovery(
        &config,
        &state,
        &device,
        &identity,
        platform.directed_broadcasts(),
        listen_port,
        "primary",
        &shutdown_rx,
    )
    .await;

    let ctx = Arc::new(primary::PrimaryContext {
        config: config.clone(),
        paths: paths.clone(),
        config_path,
        platform: Arc::clone(&platform),
        state: Arc::clone(&state),
        pairing,
        queue,
        clients,
        identity,
        device,
        tls,
        active: Arc::new(AtomicBool::new(false)),
        generation: AtomicU64::new(0),
        control,
        handshakes: primary::HandshakeGate::new(),
        pair_requests: Arc::new(tokio::sync::Semaphore::new(
            primary::MAX_PENDING_PAIR_REQUESTS,
        )),
        events,
        shutdown: shutdown_rx.clone(),
    });

    let join = tokio::spawn(primary::accept_loop(Arc::clone(&ctx), listener));
    info!(port = listen_port, "primary listening");

    Ok(Daemon {
        shutdown: shutdown_tx,
        join: Some(join),
        listen_port,
        control_port,
        discovery_port,
        state,
    })
}

/// Start the system as a secondary.
///
/// With no saved credentials and no pairing code the daemon stays idle and
/// keeps discovery running; the user pairs from the app or with
/// [`pair_request`].
pub async fn start_secondary(
    config: Config,
    paths: Paths,
    platform: Arc<dyn Platform>,
    pairing_code: Option<String>,
    force_pair: bool,
    config_path: PathBuf,
) -> Result<Daemon> {
    let device = DeviceIdentity::load_or_create(&paths, config.device_name.clone())
        .context("loading device identity")?;
    let identity = Identity::load_or_create(&paths).context("loading identity")?;
    let events = platform
        .take_events()
        .ok_or_else(|| anyhow!("platform event stream was already taken"))?;
    let events = Arc::new(AsyncMutex::new(events));

    let mut state = AppState::new("secondary", config.device_name.clone(), platform.name());
    state.layout_side = primary::layout_name(config.layout.side).to_string();
    state.set_displays(&platform.displays());
    state.set_status("не подключено");
    let state: SharedState = Arc::new(parking_lot::RwLock::new(state));

    let credentials = match TrustedStore::load(&paths) {
        Ok(store) => store,
        Err(error) => {
            state
                .write()
                .set_error(format!("cannot read saved credentials: {error}"));
            TrustedStore::empty(paths.client_file())
        }
    };
    state.write().trusted = credentials
        .peers()
        .iter()
        .map(|peer| TrustedPeerView {
            device_id: peer.device_id.clone(),
            name: peer.name.clone(),
            host: peer.host.clone(),
            port: peer.port,
            fingerprint: peer.fingerprint.clone(),
            last_seen_ms: peer.last_seen_ms,
            connected: false,
        })
        .collect();
    let credentials = Arc::new(Mutex::new(credentials));

    let control: ControlSlot = Arc::new(Mutex::new(None));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let secondary = secondary::SecondaryControl::new();

    // Same ordering as the primary: bind first, then reuse or create the token.
    let control_listener = control::bind(config.control.port).await.map_err(|error| {
        anyhow!(
            "cannot bind the control API on the loopback address: {}; is another Tandem engine running?",
            tandem_net::describe_io("binding the control API", &error)
        )
    })?;
    let control_port = {
        let token = daemon_token(&paths)?;
        publish_port_or_fail(control::serve(
            control_listener,
            Arc::new(ControlContext {
                role: Role::Secondary,
                state: Arc::clone(&state),
                control: Arc::clone(&control),
                clients: Arc::new(Mutex::new(
                    ClientStore::load(paths.clients_file())
                        .unwrap_or_else(|_| ClientStore::empty(paths.clients_file())),
                )),
                credentials: Arc::clone(&credentials),
                pairing: Arc::new(Mutex::new(PairingState::new(Duration::from_secs(300), 1))),
                queue: Arc::new(PairingQueue::new()),
                paths: paths.clone(),
                config_path: config_path.clone(),
                device: device.clone(),
                token,
                allow_pairing: config.security.allow_pairing,
                secondary: Some(Arc::clone(&secondary)),
                shutdown: shutdown_tx.clone(),
            }),
            shutdown_rx.clone(),
        ))?
    };

    let discovery_port = start_discovery(
        &config,
        &state,
        &device,
        &identity,
        platform.directed_broadcasts(),
        // A secondary accepts no inbound connections; advertising a port it
        // does not listen on made peers dial a dead endpoint.
        0,
        "secondary",
        &shutdown_rx,
    )
    .await;

    let ctx = Arc::new(secondary::SecondaryContext {
        config,
        paths,
        config_path,
        platform,
        state: Arc::clone(&state),
        device,
        pairing_code,
        force_pair,
        control,
        events,
        shutdown: shutdown_rx.clone(),
        credentials,
        secondary,
    });
    let join = tokio::spawn(secondary::run(ctx));
    info!("secondary started");

    Ok(Daemon {
        shutdown: shutdown_tx,
        join: Some(join),
        listen_port: 0,
        control_port,
        discovery_port,
        state,
    })
}

/// Start LAN discovery when configured; failures are logged, not fatal.
#[allow(clippy::too_many_arguments)]
async fn start_discovery(
    config: &Config,
    state: &SharedState,
    device: &DeviceIdentity,
    identity: &Identity,
    broadcasts: Vec<std::net::IpAddr>,
    tcp_port: u16,
    role: &'static str,
    shutdown: &watch::Receiver<bool>,
) -> Option<u16> {
    if !config.discovery.enabled {
        return None;
    }
    let info = discovery::DiscoveryInfo {
        device_id: device.id.clone(),
        name: config.device_name.clone(),
        role,
        tcp_port,
        fingerprint: identity.fingerprint_hex(),
        version: tandem_core::version::VERSION.to_string(),
    };
    match discovery::start(
        &config.discovery,
        info,
        Arc::clone(state),
        broadcasts,
        shutdown.clone(),
    )
    .await
    {
        Ok(port) => {
            info!(port, role, "LAN discovery started");
            Some(port)
        }
        Err(error) => {
            warn!(%error, "LAN discovery unavailable");
            None
        }
    }
}

/// Perform a one-shot pairing with a one-time code without starting a daemon.
pub async fn pair(
    config: &Config,
    paths: &Paths,
    host: &str,
    port: u16,
    code: &str,
) -> Result<(String, String)> {
    secondary::pair_once(config, paths, host, port, code).await
}

/// Drain a platform event stream (used by diagnostics).
pub async fn drain_events(events: &AsyncMutex<tokio::sync::mpsc::Receiver<PlatformEvent>>) {
    let mut guard = events.lock().await;
    while guard.try_recv().is_ok() {}
}

/// Require the control API to publish its loopback port.
///
/// The GUI and `tandem status` find this engine only through `control.port`
/// and the per-install token. A daemon that cannot publish the port can never
/// be stopped or inspected from the app, so starting it would leave a process
/// the user has to kill from Task Manager.
fn publish_port_or_fail(port: Option<u16>) -> Result<u16> {
    port.ok_or_else(|| {
        anyhow!("cannot publish the control API port; check that the data directory is writable")
    })
}

/// Reuse the per-install control token, creating one only when it is missing.
///
/// The token is deliberately *not* rotated on start: another engine may still
/// be using it, and `start_*` has already proven it owns the control port
/// before calling this. An empty file is treated as missing.
fn daemon_token(paths: &Paths) -> Result<String> {
    let path = paths.daemon_token_file();
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let token = text.trim();
            if token.is_empty() {
                write_daemon_token(&path)
            } else if token.len() > 256 {
                // Corrupt or hand-edited file; a token this long is not ours.
                warn!("daemon token file is implausible; generating a new one");
                write_daemon_token(&path)
            } else {
                Ok(token.to_string())
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => write_daemon_token(&path),
        Err(error) => Err(anyhow!(
            "cannot read the daemon token at {}: {}",
            path.display(),
            tandem_net::describe_io("reading the daemon token", &error)
        )),
    }
}

/// Generate a fresh token and write it to `path`.
fn write_daemon_token(path: &std::path::Path) -> Result<String> {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let token = tandem_core::clipboard::hex(&bytes);
    std::fs::write(path, &token).map_err(|error| {
        anyhow!(
            "cannot write the daemon token to {}: {}",
            path.display(),
            tandem_net::describe_io("writing the daemon token", &error)
        )
    })?;
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_published_control_port_is_required() {
        assert_eq!(publish_port_or_fail(Some(24_802)).unwrap(), 24_802);
        let error = publish_port_or_fail(None).unwrap_err().to_string();
        assert!(error.contains("control API"), "{error}");
        assert!(error.contains("writable"), "{error}");
    }

    #[test]
    fn live_download_dir_follows_a_gui_edit() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        let mut config = Config::default();
        config.files.download_dir = Some(dir.path().join("old"));
        config.save(&paths.config_file()).unwrap();
        assert_eq!(
            live_download_dir(&paths.config_file(), &paths, &config),
            dir.path().join("old")
        );

        // The GUI writes only files.download_dir while the session is alive.
        let mut edited = Config::load(&paths.config_file()).unwrap();
        edited.files.download_dir = Some(dir.path().join("new"));
        edited.save(&paths.config_file()).unwrap();
        assert_eq!(
            live_download_dir(&paths.config_file(), &paths, &config),
            dir.path().join("new"),
            "the next transfer must use the folder from the freshly edited config"
        );
    }

    #[test]
    fn live_download_dir_reads_the_session_config_path_not_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        // The engine was started with `--config`, so its file is not
        // `paths.config_file()`; reading the wrong one is how a portable
        // instance ignored the folder the GUI had just written.
        let custom = dir.path().join("portable").join("tandem.toml");
        let mut config = Config::default();
        config.files.download_dir = Some(dir.path().join("portable-downloads"));
        config.save(&custom).unwrap();

        let mut default_file = Config::default();
        default_file.files.download_dir = Some(dir.path().join("wrong"));
        default_file.save(&paths.config_file()).unwrap();

        assert_eq!(
            live_download_dir(&custom, &paths, &config),
            dir.path().join("portable-downloads"),
            "the session must read the config file it was started with"
        );
    }

    #[test]
    fn live_download_dir_falls_back_when_the_config_is_missing_or_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        let mut config = Config::default();
        config.files.download_dir = Some(dir.path().join("fallback"));

        // Missing: `Config::load` fails with an I/O error.
        assert_eq!(
            live_download_dir(&paths.config_file(), &paths, &config),
            dir.path().join("fallback")
        );

        // Corrupt: `Config::load` fails to parse, and the session still works.
        std::fs::write(paths.config_file(), "not = [ valid toml").unwrap();
        assert_eq!(
            live_download_dir(&paths.config_file(), &paths, &config),
            dir.path().join("fallback")
        );
    }
}

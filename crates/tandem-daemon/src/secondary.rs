//! Secondary-side connection, reconnect loop and injection session.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::Mutex;
use tandem_core::clipboard::{ClipboardKind, ClipboardSnapshot};
use tandem_core::config::{Config, HotkeyKey};
use tandem_core::device::DeviceIdentity;
use tandem_core::geometry::{
    dpi_for_rect, edge_dpi, edge_hit, map_edge_entry_scaled, validated_bounds, validated_edge,
    virtual_bounds, Edge, Point, Rect,
};
use tandem_core::paths::Paths;
use tandem_net::{describe_io, PinnedClient, Session};
use tandem_platform::{Platform, PlatformError, PlatformEvent};
use tandem_proto::frame::FrameKind;
use tandem_proto::input::{decode_input_events, InputEvent, MouseButton};
use tandem_proto::message::{
    DropTarget, ErrorCode, FileOffer, Hello, HelloAck, Message, PROTOCOL_VERSION,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore};
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tracing::{debug, info, warn};

use crate::clipboard_sync::{ClipboardAction, ClipboardSync};
use crate::control::{ControlCommand, ControlSlot};
use crate::credentials::{parse_fingerprint, TrustedPeer, TrustedStore};
use crate::primary::{layout_name, MAX_TRACKED_UNKNOWN_TRANSFERS};
use crate::state::{
    clean_text, log_text, now_ms, DiscoveredPeer, DragState, Heartbeat, HeartbeatStatus, PeerInfo,
    SharedState, TransferInfo,
};
use crate::transfer::{
    collect_files, mark_send_failed, pending_accepts, pending_results, send_files,
    IncomingTransfer, OfferVerdict, Outbound, PendingAccepts, PendingResults, TransferLimits,
    MAX_CONCURRENT_SENDS,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(15);
/// How often an idle secondary re-checks discovery for a trusted primary.
const IDLE_POLL: Duration = Duration::from_secs(2);
/// How long the secondary waits for the human on the primary to decide.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
/// A session that lived at least this long is treated as healthy: the next
/// reconnect may start from the minimum delay instead of escalating.
const STABLE_SESSION: Duration = Duration::from_secs(30);
/// User-facing explanation of a UIPI boundary.
const INJECT_BLOCKED_ERROR: &str = "ввод не доходит: активное окно запущено с повышенными правами";

/// Whether a blocked-injection notice may claim the `last_error` slot.
///
/// The notice is about the focused window, not about Tandem, so it must not
/// cover a failing transfer or a real backend error the user can act on. It
/// only takes a free slot (or one that already shows this same notice).
fn blocked_notice_may_take_error(last_error: Option<&str>) -> bool {
    match last_error {
        None => true,
        Some(text) => text == INJECT_BLOCKED_ERROR,
    }
}

/// One `connect` request from the control API.
///
/// The device is always named; the address is optional and, when present, comes
/// from what the user typed (an IP from the app or `tandem connect --host`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectRequest {
    /// Device to dial.
    pub device_id: String,
    /// Explicit `host:port`; takes precedence over discovery and the stored
    /// endpoint.
    pub addr: Option<(String, u16)>,
}

/// User-driven control of the reconnect loop.
///
/// The loop blocks while paused (after `disconnect` or a rejected token) and
/// wakes on `connect`.
#[derive(Debug)]
pub struct SecondaryControl {
    target: Mutex<Option<ConnectRequest>>,
    auto_paused: AtomicBool,
    wake: watch::Sender<u64>,
}

impl SecondaryControl {
    /// Create the controller and its wake channel.
    pub fn new() -> Arc<Self> {
        let (wake, _receiver) = watch::channel(0u64);
        Arc::new(Self {
            target: Mutex::new(None),
            auto_paused: AtomicBool::new(false),
            wake,
        })
    }

    /// Subscribe to wake-ups.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.wake.subscribe()
    }

    /// Ask the loop to connect to a specific device.
    pub fn request(&self, device_id: &str) {
        self.request_at(device_id, None);
    }

    /// Like [`request`], but dial `addr` instead of the stored or discovered
    /// endpoint.
    ///
    /// Used by `connect` when the user typed an address: without this the loop
    /// fell back to `[client] host` (the default is `127.0.0.1`), so a fresh
    /// secondary dialled itself.
    pub fn request_at(&self, device_id: &str, addr: Option<(String, u16)>) {
        *self.target.lock() = Some(ConnectRequest {
            device_id: device_id.to_string(),
            addr,
        });
        self.auto_paused.store(false, Ordering::SeqCst);
        self.wake();
    }

    /// Close the session and stay idle until the next `request`.
    pub fn disconnect(&self) {
        *self.target.lock() = None;
        self.auto_paused.store(true, Ordering::SeqCst);
        self.wake();
    }

    /// Stop automatic reconnects without clearing the target.
    pub fn pause(&self) {
        self.auto_paused.store(true, Ordering::SeqCst);
    }

    /// Whether automatic reconnects are suspended.
    pub fn is_paused(&self) -> bool {
        self.auto_paused.load(Ordering::SeqCst)
    }

    /// Take the requested target, if any.
    pub fn take_target(&self) -> Option<ConnectRequest> {
        self.target.lock().take()
    }

    fn wake(&self) {
        self.wake
            .send_modify(|value| *value = value.wrapping_add(1));
    }
}

/// Shared context for the secondary daemon.
pub struct SecondaryContext {
    /// Effective configuration.
    pub config: Config,
    /// Resolved application paths.
    pub paths: Paths,
    /// Config file this daemon was started with (`--config`).
    ///
    /// Per-transfer reloads (the download folder) must read the same file the
    /// engine was started with, not [`Paths::config_file`].
    pub config_path: PathBuf,
    /// Windows backend.
    pub platform: Arc<dyn Platform>,
    /// Shared state.
    pub state: SharedState,
    /// Device identity.
    pub device: DeviceIdentity,
    /// One-shot pairing code, if supplied on the command line.
    pub pairing_code: Option<String>,
    /// Force using the pairing code even if a token exists.
    pub force_pair: bool,
    /// Slot for the active session's control channel.
    pub control: ControlSlot,
    /// Platform event stream.
    pub events: Arc<AsyncMutex<mpsc::Receiver<PlatformEvent>>>,
    /// Shutdown signal.
    pub shutdown: watch::Receiver<bool>,
    /// Trusted primaries with tokens.
    pub credentials: Arc<Mutex<TrustedStore>>,
    /// Session/reconnect controller used by the control API.
    pub secondary: Arc<SecondaryControl>,
}

/// A failed connection attempt, in two forms.
///
/// `code` and `detail` are English and go to the log; `user` is what the GUI
/// shows. Peer-supplied text (a primary's `Error` message, an auth reason) may
/// only become a `detail` after [`log_text`] has made it ASCII and
/// control-free; otherwise only the code is logged.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Failure {
    /// Stable identifier, e.g. `auth_rejected`.
    code: &'static str,
    /// Locally generated English cause (an OS code, a TLS error). `None` when
    /// the only detail would be peer-supplied text.
    detail: Option<String>,
    /// Text for the GUI; Russian where the app already showed Russian.
    user: String,
}

impl Failure {
    /// English text for both the log cause and the user.
    fn english(code: &'static str, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            code,
            detail: Some(text.clone()),
            user: text,
        }
    }

    /// An English cause with separate (possibly Russian) user text.
    fn caused(code: &'static str, cause: impl Into<String>, user: impl Into<String>) -> Self {
        Self {
            code,
            detail: Some(cause.into()),
            user: user.into(),
        }
    }

    /// User-facing text only: it may be Russian or peer-supplied, so it stays
    /// out of the log.
    fn user_only(code: &'static str, user: impl Into<String>) -> Self {
        Self {
            code,
            detail: None,
            user: user.into(),
        }
    }
}

/// Wrap error text that came from a session or a peer for the log.
///
/// Peer-supplied text may hold a newline, a terminal escape or non-ASCII text
/// (the user's language, a localized OS message). It is safe as a log cause
/// only when [`log_text`] would leave it untouched; otherwise the code goes to
/// the log and the cleaned text stays in `user` for the GUI.
fn failure_from_text(code: &'static str, text: String) -> Failure {
    let rendered = log_text(&text);
    if rendered == text {
        Failure::english(code, text)
    } else {
        Failure::user_only(code, clean_text(&text))
    }
}

/// Russian explanation for a terminal `Error` from the primary.
///
/// The protocol's `message` is English by contract, so the GUI must not show it
/// verbatim; the code selects a short user-facing sentence and the raw code is
/// kept as the log detail.
fn error_code_user(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::VersionMismatch => "версии протокола не совпадают",
        ErrorCode::NotAuthenticated => "главный компьютер не подтвердил доступ",
        ErrorCode::FrameTooLarge => "сообщение превышает допустимый размер",
        ErrorCode::BadMessage => "главный компьютер получил некорректное сообщение",
        ErrorCode::Busy => "главный компьютер уже занят другим подключением",
        ErrorCode::RateLimited => "слишком много попыток; попробуйте позже",
        ErrorCode::Internal => "внутренняя ошибка главного компьютера",
        ErrorCode::Unsupported => "главный компьютер не поддерживает операцию",
        ErrorCode::Revoked => "доступ отозван; требуется повторное сопряжение",
        // A newer peer may send a code this build does not know; the user
        // still needs a sensible sentence and the log keeps the raw value.
        _ => "главный компьютер отклонил соединение",
    }
}

/// Result of one connection attempt.
enum Outcome {
    /// A session ran and the peer disconnected after `Duration`.
    SessionEnded(Duration),
    /// A transient failure; reconnect with backoff.
    Retry {
        /// Step that failed, so one log line answers "where".
        phase: Phase,
        /// English log form plus the user-facing text.
        failure: Failure,
    },
    /// Nothing to connect to; wait for discovery or a control `connect`.
    Idle,
    /// A human must re-pair; do not retry automatically.
    NeedUser(Failure),
}

/// Step of a connection attempt.
///
/// Logged as `phase = "..."`; the set is fixed so a log can be grepped by stage
/// (`connect|handshake|hello|auth|layout|read|write`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// DNS/TCP connection to the peer.
    Connect,
    /// TLS handshake and certificate pin check.
    Handshake,
    /// `Hello`/`HelloAck` exchange.
    Hello,
    /// Sending the credential and reading `AuthResult`.
    Auth,
    /// Exchanging display layouts.
    Layout,
    /// Reading frames from the peer.
    Read,
    /// Writing frames to the peer.
    Write,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Phase::Connect => "connect",
            Phase::Handshake => "handshake",
            Phase::Hello => "hello",
            Phase::Auth => "auth",
            Phase::Layout => "layout",
            Phase::Read => "read",
            Phase::Write => "write",
        }
    }
}

/// Failure while establishing a session.
enum HandshakeError {
    /// Retrying will not help (protocol mismatch, wrong identity).
    Fatal(String),
    /// Network-level failure or timeout.
    Retry(String),
}

impl From<HandshakeError> for anyhow::Error {
    fn from(value: HandshakeError) -> Self {
        match value {
            HandshakeError::Fatal(message) => anyhow!(message),
            HandshakeError::Retry(message) => anyhow!(message),
        }
    }
}

/// A failed approval request.
enum RequestError {
    /// A human declined, or nobody answered in time.
    Denied {
        /// Stable English code for the log (`pairing_denied`).
        code: &'static str,
        /// Reason shown to the user; may be peer- or human-supplied.
        reason: String,
    },
    /// Network/protocol failure.
    Failed(Failure),
}

/// Run the reconnect loop until shutdown.
pub async fn run(ctx: Arc<SecondaryContext>) {
    let mut wake = ctx.secondary.subscribe();
    let mut backoff = MIN_BACKOFF;
    // Last failure text written to the log. A failing attempt is retried every
    // couple of seconds; repeating the same line hides the transition that
    // matters.
    let mut logged_error: Option<String> = None;
    loop {
        if *ctx.shutdown.borrow() {
            break;
        }
        if ctx.secondary.is_paused() {
            {
                let mut state = ctx.state.write();
                // Keep a "re-pair required" status and error visible.
                if state.last_error.is_none() {
                    state.set_status("не подключено");
                }
            }
            if !wait_idle(&ctx, &mut wake, None).await {
                break;
            }
            continue;
        }

        let requested = ctx.secondary.take_target();
        // Measure the whole attempt: a session that ran for ten minutes and
        // then failed must reset the delay, and `Retry` is also how a failed
        // *session* (not only a failed connect) ends.
        let attempt_started = Instant::now();
        let outcome = attempt(Arc::clone(&ctx), requested).await;
        let lived = attempt_started.elapsed();
        match outcome {
            Outcome::SessionEnded(lived) => {
                // A peer that accepts and immediately drops the session must
                // not be retried every 500 ms; a stable session resets the
                // delay.
                backoff = next_backoff(backoff, lived) + jitter();
                if lived < STABLE_SESSION {
                    warn!(lived = ?lived, backoff = ?backoff, "short-lived secondary session; backing off");
                }
                // A session that ends cleanly still may have recorded a reason
                // (a failed write, a dropped transfer); log it once.
                log_error_change(&ctx, &mut logged_error);
                if !wait_idle(&ctx, &mut wake, Some(backoff)).await {
                    break;
                }
            }
            Outcome::Retry { phase, failure } => {
                {
                    let mut state = ctx.state.write();
                    state.set_error(failure.user.clone());
                    state.set_status("переподключение…");
                }
                // A session that lived for minutes is healthy: one later
                // failure must not leave the reconnect loop at `MAX_BACKOFF`.
                let delay = retry_delay(backoff, lived);
                if lived >= STABLE_SESSION {
                    info!(
                        lived = ?lived,
                        "stable secondary session ended; reconnect delay reset"
                    );
                }
                // One line per failure with the phase and the next delay: the
                // whole point is that a user can see *why* the link dropped.
                // `reason` is an English code; `cause` is never peer text, so
                // the log stays English even when the GUI shows Russian.
                match failure.detail.as_deref() {
                    Some(cause) => warn!(
                        phase = phase.as_str(),
                        reason = failure.code,
                        cause = %cause,
                        next_backoff = ?delay,
                        "secondary session ended; retrying"
                    ),
                    None => warn!(
                        phase = phase.as_str(),
                        reason = failure.code,
                        next_backoff = ?delay,
                        "secondary session ended; retrying"
                    ),
                }
                logged_error = Some(failure.user);
                if !wait_idle(&ctx, &mut wake, Some(delay)).await {
                    break;
                }
                backoff = escalated_backoff(backoff, lived);
            }
            Outcome::Idle => {
                backoff = MIN_BACKOFF;
                ctx.state.write().set_status("не подключено");
                if !wait_idle(&ctx, &mut wake, Some(IDLE_POLL)).await {
                    break;
                }
            }
            Outcome::NeedUser(failure) => {
                {
                    let mut state = ctx.state.write();
                    state.set_error(failure.user.clone());
                    state.set_status("требуется повторное сопряжение");
                    state.peer = None;
                    state.captured = false;
                }
                warn!(reason = failure.code, "secondary needs the user to re-pair");
                logged_error = Some(failure.user);
                // Never auto-retry a rejected/expired credential.
                ctx.secondary.pause();
            }
        }
    }
    cleanup_platform(&ctx);
    info!("secondary stopped");
}

/// Log `state.last_error` once per change.
///
/// Session internals write straight into the shared state, so an error that
/// ends the session without an [`Outcome::Retry`] would never reach the log.
/// Logging on change keeps the log readable while a broken link retries.
fn log_error_change(ctx: &SecondaryContext, logged: &mut Option<String>) {
    let current = ctx.state.read().last_error.clone();
    match current {
        Some(error) if logged.as_deref() != Some(error.as_str()) => {
            // The state also carries user-facing text (Russian messages,
            // localized OS text). The log is English-only and must not gain a
            // newline or an escape sequence from it, so echo the text only when
            // it is already log-safe.
            let rendered = log_text(&error);
            if rendered == error {
                warn!(error = %rendered, "secondary state error changed");
            } else {
                warn!("secondary state error changed; the text is shown in the app only");
            }
            *logged = Some(error);
        }
        None => *logged = None,
        Some(_) => {}
    }
}

fn cleanup_platform(ctx: &SecondaryContext) {
    ctx.platform.set_suppressed(false);
    let _ = ctx.platform.set_cursor_hidden(false);
    let _ = ctx.platform.clip_cursor(None);
}

/// Wait for a wake-up, shutdown, or an optional poll timeout.
///
/// Returns false when shutdown was requested.
async fn wait_idle(
    ctx: &SecondaryContext,
    wake: &mut watch::Receiver<u64>,
    poll: Option<Duration>,
) -> bool {
    let mut shutdown = ctx.shutdown.clone();
    match poll {
        Some(poll) => tokio::select! {
            _ = wait_shutdown(&mut shutdown) => false,
            _ = wake.changed() => true,
            _ = tokio::time::sleep(poll) => true,
        },
        None => tokio::select! {
            _ = wait_shutdown(&mut shutdown) => false,
            _ = wake.changed() => true,
        },
    }
}

fn jitter() -> Duration {
    use rand::Rng;
    Duration::from_millis(rand::thread_rng().gen_range(0..250))
}

fn endpoint_known(peer: &TrustedPeer) -> bool {
    !peer.host.trim().is_empty() && peer.port != 0
}

/// Backoff after a session that lasted `lived`.
///
/// A stable session resets the delay; a flapping peer escalates it (bounded by
/// [`MAX_BACKOFF`]) so a broken pairing does not hammer it every 500 ms.
fn next_backoff(current: Duration, lived: Duration) -> Duration {
    if lived >= STABLE_SESSION {
        MIN_BACKOFF
    } else {
        (current * 2).min(MAX_BACKOFF)
    }
}

/// Delay before the next attempt after an attempt that lasted `lived`.
///
/// `Outcome::Retry` covers a failed connect *and* a failed session, so it must
/// apply the same rule as [`next_backoff`]: a session that lived for at least
/// [`STABLE_SESSION`] resets the delay to the minimum instead of escalating a
/// healthy link into a 15 s wait.
fn retry_delay(current: Duration, lived: Duration) -> Duration {
    if lived >= STABLE_SESSION {
        MIN_BACKOFF
    } else {
        current
    }
}

/// Backoff to carry into the attempt after the one that just failed.
fn escalated_backoff(current: Duration, lived: Duration) -> Duration {
    if lived >= STABLE_SESSION {
        MIN_BACKOFF
    } else {
        (current * 2).min(MAX_BACKOFF) + jitter()
    }
}

/// Where to dial: the trusted record plus the announcement that supplied the
/// address, if any.
struct Target {
    peer: TrustedPeer,
    /// Discovery entry that overrode the stored endpoint. Announcements are
    /// unauthenticated, so a failed identity check drops this entry and the
    /// stored endpoint is retried instead of pausing for a re-pair.
    discovered: Option<DiscoveredPeer>,
}

impl Target {
    fn stored(peer: TrustedPeer) -> Self {
        Self {
            peer,
            discovered: None,
        }
    }

    /// Adopt an announcement's address when its fingerprint is the pinned one.
    fn with_discovery(mut self, discovered: Option<DiscoveredPeer>) -> Self {
        if let Some(seen) = discovered {
            self.peer.host = seen.host.clone();
            self.peer.port = seen.port;
            self.discovered = Some(seen);
        }
        self
    }

    /// Dial an address the user typed instead of the stored/discovered one.
    ///
    /// `discovered` stays `None`: a pin mismatch on a user-typed address is
    /// fatal (re-pair), not a silent fallback to another endpoint.
    fn with_explicit_addr(mut self, host: String, port: u16) -> Self {
        self.peer.host = host;
        self.peer.port = port;
        self.discovered = None;
        self
    }
}

/// A discovered address that is safe to dial for `peer`.
///
/// Only an announcement whose fingerprint matches the pinned certificate may
/// replace the stored address. Otherwise a spoofed UDP packet could redirect
/// the client, and the resulting pin mismatch would look like a re-pair.
fn discovery_endpoint(discovered: &[DiscoveredPeer], peer: &TrustedPeer) -> Option<DiscoveredPeer> {
    let pinned = parse_fingerprint(&peer.fingerprint)?;
    discovered
        .iter()
        .find(|seen| {
            seen.role == "primary"
                && seen.device_id == peer.device_id
                && !seen.host.trim().is_empty()
                && seen.port != 0
                && parse_fingerprint(&seen.fingerprint) == Some(pinned)
        })
        .cloned()
}

/// Choose what to connect to when the user did not ask for a specific device.
fn auto_target(ctx: &SecondaryContext, store: &TrustedStore) -> Option<Target> {
    let discovered = ctx.state.read().discovered.clone();
    if let Some(peer) = store.preferred() {
        // Discovery can refresh a DHCP-changed endpoint; TLS pinning still
        // verifies the identity on connect, and only a matching announced
        // fingerprint is allowed to replace the stored address.
        let target =
            Target::stored(peer.clone()).with_discovery(discovery_endpoint(&discovered, peer));
        if endpoint_known(&target.peer) {
            return Some(target);
        }
    }
    for seen in &discovered {
        if seen.role != "primary" {
            continue;
        }
        if let Some(peer) = store.get(&seen.device_id) {
            let target =
                Target::stored(peer.clone()).with_discovery(discovery_endpoint(&discovered, peer));
            if endpoint_known(&target.peer) {
                return Some(target);
            }
        }
    }
    // Migrated records without a device id still have an endpoint.
    store
        .peers()
        .iter()
        .find(|p| endpoint_known(p))
        .cloned()
        .map(Target::stored)
}

async fn attempt(ctx: Arc<SecondaryContext>, requested: Option<ConnectRequest>) -> Outcome {
    if ctx.force_pair {
        let Some(code) = ctx.pairing_code.clone() else {
            return Outcome::NeedUser(Failure::english(
                "pairing_code_required",
                "--force-pair requires a pairing code",
            ));
        };
        return code_session(&ctx, &ctx.config.client.host, ctx.config.client.port, &code).await;
    }

    let store = ctx.credentials.lock().clone();
    if requested.is_none() && store.is_empty() {
        if let Some(code) = ctx.pairing_code.clone() {
            return code_session(&ctx, &ctx.config.client.host, ctx.config.client.port, &code)
                .await;
        }
        return Outcome::Idle;
    }

    let target = match requested {
        Some(request) => match resolve_requested(&ctx, &store, request).await {
            Ok(target) => target,
            Err(outcome) => return outcome,
        },
        None => match auto_target(&ctx, &store) {
            Some(target) => target,
            None => return Outcome::Idle,
        },
    };
    token_session(&ctx, &target).await
}

/// Where a `connect` request should dial.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedEndpoint {
    host: String,
    port: u16,
    source: EndpointSource,
}

/// Which input supplied [`ResolvedEndpoint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndpointSource {
    /// The address typed by the user in the `connect` request.
    Requested,
    /// The endpoint of a trusted peer's saved record.
    Stored,
    /// A LAN announcement carrying the peer's device id.
    Discovery,
    /// `[client] host/port` from the config file.
    Config,
}

/// Choose the address for a `connect {device_id}` request.
///
/// The single validation point for both a trusted and an untrusted device: an
/// explicit address is checked here before either branch may dial it, so the
/// control API and the loop cannot drift apart. Pure by design — the trusted
/// endpoint, discovery entries and the configured address are arguments.
///
/// Precedence: request → stored record → discovery → config. An explicit
/// address always wins; the config fallback is the last resort and the caller
/// warns about it.
fn resolve_connect_target(
    device_id: &str,
    local_device_id: &str,
    requested: Option<(&str, u16)>,
    stored: Option<(&str, u16)>,
    discovered: &[DiscoveredPeer],
    config_host: &str,
    config_port: u16,
) -> std::result::Result<ResolvedEndpoint, Failure> {
    if device_id.trim().is_empty() {
        return Err(Failure::english("device_id_required", "device_id required"));
    }
    if device_id == local_device_id {
        return Err(Failure::english(
            "self_connect",
            "cannot connect to this device",
        ));
    }
    if let Some((host, port)) = requested {
        let host = host.trim();
        if host.is_empty() {
            return Err(Failure::english("host_empty", "host must not be empty"));
        }
        if port == 0 {
            return Err(Failure::english(
                "port_invalid",
                "port must be between 1 and 65535",
            ));
        }
        return Ok(ResolvedEndpoint {
            host: host.to_string(),
            port,
            source: EndpointSource::Requested,
        });
    }
    if let Some((host, port)) = stored {
        if !host.trim().is_empty() && port != 0 {
            return Ok(ResolvedEndpoint {
                host: host.trim().to_string(),
                port,
                source: EndpointSource::Stored,
            });
        }
    }
    if let Some(seen) = discovered
        .iter()
        .find(|peer| peer.device_id == device_id && !peer.host.trim().is_empty() && peer.port != 0)
    {
        if seen.role != "primary" {
            return Err(Failure::user_only(
                "peer_role_invalid",
                "это устройство не может принимать подключения",
            ));
        }
        return Ok(ResolvedEndpoint {
            host: seen.host.clone(),
            port: seen.port,
            source: EndpointSource::Discovery,
        });
    }
    if !config_host.trim().is_empty() && config_port != 0 {
        return Ok(ResolvedEndpoint {
            host: config_host.trim().to_string(),
            port: config_port,
            source: EndpointSource::Config,
        });
    }
    Err(Failure::user_only(
        "device_not_found",
        format!("устройство {device_id} не найдено в локальной сети"),
    ))
}

/// Resolve a `connect {device_id}` request: trusted peer, or approval pairing
/// for a discovered but untrusted one.
///
/// [`resolve_connect_target`] validates the address for both cases, including a
/// trusted peer with an explicit address: an empty host, port `0` or our own
/// device id is refused before anything is dialled.
async fn resolve_requested(
    ctx: &Arc<SecondaryContext>,
    store: &TrustedStore,
    request: ConnectRequest,
) -> std::result::Result<Target, Outcome> {
    let ConnectRequest { device_id, addr } = request;
    let discovered = ctx.state.read().discovered.clone();
    let trusted = store.get(&device_id).cloned();
    let stored_endpoint = trusted
        .as_ref()
        .filter(|peer| endpoint_known(peer))
        .map(|peer| (peer.host.as_str(), peer.port));
    let endpoint = match resolve_connect_target(
        &device_id,
        &ctx.device.id,
        addr.as_ref().map(|(host, port)| (host.as_str(), *port)),
        stored_endpoint,
        &discovered,
        &ctx.config.client.host,
        ctx.config.client.port,
    ) {
        Ok(endpoint) => endpoint,
        Err(failure) => {
            return Err(Outcome::Retry {
                phase: Phase::Connect,
                failure,
            })
        }
    };
    if let Some(peer) = trusted {
        return trusted_target(peer, endpoint, &discovered);
    }

    if endpoint.source == EndpointSource::Config {
        // No explicit address and no announcement: this is the fallback that
        // used to point a fresh secondary at the configured (default
        // `127.0.0.1`) address — a session with itself.
        // `device_id` comes from the trusted store (a peer-supplied field) and
        // `host` may come from a control `connect`: filter both for the log.
        warn!(
            host = %log_text(&endpoint.host),
            port = endpoint.port,
            device = %log_text(&device_id),
            "no stored or discovered endpoint; dialing the configured primary address"
        );
    }

    let found = discovered
        .iter()
        .find(|peer| peer.device_id == device_id)
        .cloned();
    let name = found
        .map(|peer| peer.name)
        .unwrap_or_else(|| device_id.clone());

    ctx.state
        .write()
        .set_status(format!("запрос сопряжения с {name}"));
    match request_approval(
        &ctx.config,
        &ctx.device,
        &endpoint.host,
        endpoint.port,
        None,
    )
    .await
    {
        Ok(peer) => {
            remember_peer(ctx, peer.clone());
            // The address was used for an approval handshake, not taken from
            // an announcement, so there is nothing to drop on failure.
            Ok(Target::stored(peer))
        }
        Err(RequestError::Denied { code, reason }) => Err(Outcome::NeedUser(Failure::user_only(
            code,
            format!("сопряжение отклонено: {reason}"),
        ))),
        Err(RequestError::Failed(failure)) => Err(Outcome::Retry {
            phase: Phase::Connect,
            failure,
        }),
    }
}

/// Targets for a `connect` request that names a trusted peer.
///
/// Kept separate from [`resolve_requested`] so the "no endpoint means idle"
/// decision is unit-testable without a running daemon.
fn trusted_target(
    peer: TrustedPeer,
    endpoint: ResolvedEndpoint,
    discovered: &[DiscoveredPeer],
) -> std::result::Result<Target, Outcome> {
    match endpoint.source {
        // The user typed an address: dial it verbatim. Discovery must not
        // override it, and a pin mismatch on it is fatal (re-pair).
        EndpointSource::Requested => {
            Ok(Target::stored(peer).with_explicit_addr(endpoint.host, endpoint.port))
        }
        // A trusted record with no usable endpoint and nothing announced: stay
        // idle instead of dialing the configured address with a pinned token.
        // A wrong guess would look like a changed identity and force a
        // re-pair. Returning the record as-is also left `Target::stored` with
        // an empty host, and the retry loop dialled `""` forever — the idle
        // branch is what the old comment always promised.
        EndpointSource::Config => Err(Outcome::Idle),
        // A trusted peer may have moved (DHCP): prefer a discovered address if
        // it carries the pinned fingerprint. TLS pinning remains the identity
        // check, so this cannot redirect the token elsewhere.
        EndpointSource::Stored | EndpointSource::Discovery => {
            Ok(Target::stored(peer.clone()).with_discovery(discovery_endpoint(discovered, &peer)))
        }
    }
}

fn remember_peer(ctx: &SecondaryContext, peer: TrustedPeer) {
    remember_in_store(&ctx.credentials, peer);
}

/// Add `peer` to the in-memory store and persist it on the blocking pool.
///
/// The store the reconnect loop reads is the in-memory one: a peer written to
/// `credentials.json` but missing from memory would still send the loop to the
/// configured address instead of the approved one.
fn remember_in_store(credentials: &Arc<Mutex<TrustedStore>>, peer: TrustedPeer) {
    let mut guard = credentials.lock();
    guard.upsert(peer.clone());
    guard.set_last_used(&peer.device_id);
    match guard.image() {
        Ok(image) => {
            let credentials = Arc::clone(credentials);
            drop(guard);
            // Detached: a small write must not block the session task and the
            // in-memory store is already updated. Skip the write if a newer
            // mutation (forget/connect) happened while we were serializing.
            tokio::task::spawn_blocking(move || {
                let guard = credentials.lock();
                if guard.generation() != image.generation() {
                    return;
                }
                if let Err(write_error) = image.write() {
                    warn!(
                        reason = %describe_io("writing the trusted peers file", &write_error),
                        "cannot write trusted peers"
                    );
                }
            });
        }
        Err(error) => {
            warn!(%error, "cannot serialize trusted peers");
        }
    }
}

/// Failure after the peer did not present the pinned certificate.
///
/// A discovery-supplied address is unauthenticated even when its announced
/// fingerprint matched: a spoofed packet can copy the pin and point at another
/// machine. In that case the announcement is dropped and the stored endpoint is
/// retried on the next attempt instead of pausing the loop for a re-pair.
fn identity_failure(ctx: &SecondaryContext, target: &Target) -> Outcome {
    match &target.discovered {
        Some(seen) => {
            ctx.state.write().discovered.retain(|announced| {
                !(announced.device_id == seen.device_id
                    && announced.host == seen.host
                    && announced.port == seen.port)
            });
            warn!(
                host = %seen.host,
                port = seen.port,
                "discovery endpoint did not match the pinned certificate; retrying the stored address"
            );
            Outcome::Retry {
                phase: Phase::Connect,
                // The host/port come from an unauthenticated announcement, so
                // they stay out of the log.
                failure: Failure::user_only(
                    "discovery_identity_mismatch",
                    format!(
                        "discovery endpoint {}:{} did not match the pinned identity",
                        seen.host, seen.port
                    ),
                ),
            }
        }
        None => Outcome::NeedUser(Failure::user_only(
            "identity_changed",
            "идентичность сервера изменилась (fingerprint mismatch); выполните сопряжение заново",
        )),
    }
}

/// Connect to a trusted primary with its saved token.
async fn token_session(ctx: &Arc<SecondaryContext>, target: &Target) -> Outcome {
    let peer = &target.peer;
    if !endpoint_known(peer) {
        return Outcome::Idle;
    }
    let expected = match parse_fingerprint(&peer.fingerprint) {
        Some(fingerprint) => fingerprint,
        None => {
            return Outcome::NeedUser(Failure::user_only(
                "stored_fingerprint_invalid",
                "сохранённый отпечаток сервера повреждён; выполните сопряжение заново",
            ))
        }
    };
    ctx.state
        .write()
        .set_status(format!("подключение к {}:{}", peer.host, peer.port));

    let tcp = match tokio::time::timeout(
        Duration::from_millis(ctx.config.network.connect_timeout_ms),
        TcpStream::connect((peer.host.as_str(), peer.port)),
    )
    .await
    {
        Ok(Ok(socket)) => socket,
        Ok(Err(error)) => {
            return Outcome::Retry {
                phase: Phase::Connect,
                failure: Failure::english("tcp_connect_failed", describe_io("TCP connect", &error)),
            }
        }
        Err(_) => {
            return Outcome::Retry {
                phase: Phase::Connect,
                failure: Failure::english("tcp_connect_timeout", "TCP connect timed out"),
            }
        }
    };
    tcp.set_nodelay(true).ok();

    let pinned = PinnedClient::new(Some(expected));
    let connector = TlsConnector::from(pinned.config());
    let server_name = match "tandem.local".try_into() {
        Ok(name) => name,
        Err(_) => {
            return Outcome::Retry {
                phase: Phase::Handshake,
                failure: Failure::english("tls_server_name_invalid", "invalid TLS server name"),
            }
        }
    };
    let tls =
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, connector.connect(server_name, tcp)).await {
            Ok(Ok(tls)) => tls,
            Ok(Err(error)) => {
                if pinned.identity_mismatch() {
                    return identity_failure(ctx, target);
                }
                return Outcome::Retry {
                    phase: Phase::Handshake,
                    failure: Failure::english(
                        "tls_handshake_failed",
                        format!("TLS handshake failed: {error}"),
                    ),
                };
            }
            Err(_) => {
                return Outcome::Retry {
                    phase: Phase::Handshake,
                    failure: Failure::english("tls_handshake_timeout", "TLS handshake timed out"),
                }
            }
        };
    let observed = pinned.seen_fingerprint();
    if let Some(observed) = observed {
        if observed != expected {
            return identity_failure(ctx, target);
        }
    }

    let mut session = Session::new(tls);
    let ack = match hello_exchange(&mut session, &ctx.config, &ctx.device).await {
        Ok(ack) => ack,
        Err(HandshakeError::Fatal(error)) => {
            return Outcome::NeedUser(Failure::user_only("hello_rejected", error))
        }
        Err(HandshakeError::Retry(error)) => {
            return Outcome::Retry {
                phase: Phase::Hello,
                failure: Failure::english("hello_failed", error),
            }
        }
    };
    if let Some(observed) = observed {
        if parse_fingerprint(&ack.server_fingerprint) != Some(observed) {
            return Outcome::NeedUser(Failure::user_only(
                "server_fingerprint_mismatch",
                "сервер сообщил отпечаток, не совпадающий с TLS-сертификатом",
            ));
        }
    }

    let credential = tandem_proto::message::Credential::Token(peer.token.clone());
    if let Err(error) = session
        .send_message(&Message::Authenticate { credential })
        .await
    {
        return Outcome::Retry {
            phase: Phase::Auth,
            failure: Failure::english("auth_send_failed", error.to_string()),
        };
    }
    let auth = match recv_with_timeout(&mut session, HANDSHAKE_TIMEOUT).await {
        Ok(Message::AuthResult {
            ok,
            token,
            reason,
            code,
        }) => (ok, token, reason, code),
        Ok(Message::Error { code, message }) => {
            return Outcome::Retry {
                phase: Phase::Auth,
                // The message is peer text: GUI only, log gets the code.
                failure: Failure::caused(
                    "auth_rejected",
                    format!("{code:?}"),
                    format!("primary rejected authentication ({code:?}): {message}"),
                ),
            };
        }
        Ok(other) => {
            return Outcome::Retry {
                phase: Phase::Auth,
                failure: Failure::english(
                    "auth_unexpected_message",
                    format!("expected AuthResult, got {}", other.name()),
                ),
            }
        }
        Err(error) => {
            return Outcome::Retry {
                phase: Phase::Auth,
                failure: Failure::english("auth_read_failed", error.to_string()),
            }
        }
    };
    if !auth.0 {
        let reason = auth.2.unwrap_or_else(|| "unknown reason".to_string());
        // The code is authoritative; the text is for the log and the UI.
        return match auth.3 {
            Some(ErrorCode::Revoked) => Outcome::NeedUser(Failure::user_only(
                "auth_token_revoked",
                format!("доступ отозван или токен недействителен: {reason}"),
            )),
            Some(ErrorCode::Unsupported) => Outcome::NeedUser(Failure::user_only(
                "auth_pairing_disabled",
                format!("главный компьютер не принимает сопряжение: {reason}"),
            )),
            Some(ErrorCode::RateLimited) => Outcome::Retry {
                phase: Phase::Auth,
                failure: Failure::user_only(
                    "auth_rate_limited",
                    format!("слишком много попыток: {reason}"),
                ),
            },
            _ => Outcome::Retry {
                phase: Phase::Auth,
                // The peer's reason is user-facing text only.
                failure: Failure::user_only(
                    "auth_rejected",
                    format!("аутентификация отклонена: {reason}"),
                ),
            },
        };
    }

    let fingerprint = observed
        .map(|fingerprint| tandem_net::fingerprint_hex(&fingerprint))
        .unwrap_or_else(|| ack.server_fingerprint.clone());
    let stored = TrustedPeer {
        device_id: if ack.device_id.is_empty() {
            peer.device_id.clone()
        } else {
            ack.device_id.clone()
        },
        name: ack.device_name.clone(),
        host: peer.host.clone(),
        port: peer.port,
        token: peer.token.clone(),
        fingerprint,
        last_seen_ms: now_ms(),
    };
    remember_peer(ctx, stored.clone());

    run_session(ctx, session, &ack, &stored, observed).await
}

/// Pair with a one-time code and immediately run the session.
async fn code_session(ctx: &Arc<SecondaryContext>, host: &str, port: u16, code: &str) -> Outcome {
    let (ack, peer, observed) = match code_pair(ctx, host, port, code).await {
        Ok(value) => value,
        // Code-pairing text is user-facing (a rejected code, a protocol
        // mismatch); the log only gets the code.
        Err(HandshakeError::Fatal(error)) => {
            return Outcome::NeedUser(failure_from_text("pairing_rejected", error))
        }
        Err(HandshakeError::Retry(error)) => {
            return Outcome::Retry {
                phase: Phase::Handshake,
                failure: failure_from_text("pairing_failed", error),
            }
        }
    };
    // Reuse the token path: reconnect with the issued token, which also
    // verifies that the credential was persisted correctly.
    let _ = ack;
    let _ = observed;
    token_session(ctx, &Target::stored(peer)).await
}

async fn code_pair(
    ctx: &SecondaryContext,
    host: &str,
    port: u16,
    code: &str,
) -> std::result::Result<(HelloAck, TrustedPeer, Option<[u8; 32]>), HandshakeError> {
    let tcp = tokio::time::timeout(
        Duration::from_millis(ctx.config.network.connect_timeout_ms),
        TcpStream::connect((host, port)),
    )
    .await
    .map_err(|_| HandshakeError::Retry("TCP connect timed out".to_string()))?
    .map_err(|error| HandshakeError::Retry(describe_io("TCP connect", &error)))?;
    tcp.set_nodelay(true).ok();

    let pinned = PinnedClient::new(None);
    let connector = TlsConnector::from(pinned.config());
    let server_name = "tandem.local"
        .try_into()
        .map_err(|_| HandshakeError::Retry("invalid TLS server name".to_string()))?;
    let tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, connector.connect(server_name, tcp))
        .await
        .map_err(|_| HandshakeError::Retry("TLS handshake timed out".to_string()))?
        .map_err(|error| HandshakeError::Retry(format!("TLS handshake failed: {error}")))?;
    let observed = pinned.seen_fingerprint();

    let mut session = Session::new(tls);
    let ack = hello_exchange(&mut session, &ctx.config, &ctx.device).await?;
    if let Some(observed) = observed {
        if parse_fingerprint(&ack.server_fingerprint) != Some(observed) {
            return Err(HandshakeError::Fatal(
                "сервер сообщил отпечаток, не совпадающий с TLS-сертификатом".to_string(),
            ));
        }
    }
    session
        .send_message(&Message::Authenticate {
            credential: tandem_proto::message::Credential::PairCode(code.to_string()),
        })
        .await
        .map_err(|error| HandshakeError::Retry(error.to_string()))?;
    let auth = match recv_with_timeout(&mut session, HANDSHAKE_TIMEOUT).await {
        Ok(Message::AuthResult {
            ok,
            token,
            reason,
            code,
        }) => (ok, token, reason, code),
        Ok(Message::Error { code, message }) => {
            // A one-time code cannot be retried blindly: surface the server's
            // own code and text instead of "expected AuthResult, got Error".
            return Err(HandshakeError::Fatal(format!(
                "сопряжение отклонено сервером ({code:?}): {message}"
            )));
        }
        Ok(other) => {
            return Err(HandshakeError::Fatal(format!(
                "expected AuthResult, got {}",
                other.name()
            )))
        }
        Err(error) => return Err(HandshakeError::Retry(error.to_string())),
    };
    if !auth.0 {
        return Err(HandshakeError::Fatal(format!(
            "аутентификация отклонена: {}",
            auth.2.unwrap_or_else(|| "неизвестная причина".to_string())
        )));
    }
    let token = auth
        .1
        .ok_or_else(|| HandshakeError::Fatal("server did not issue a token".to_string()))?;
    let fingerprint = observed
        .map(|fingerprint| tandem_net::fingerprint_hex(&fingerprint))
        .unwrap_or_else(|| ack.server_fingerprint.clone());
    let peer = TrustedPeer {
        device_id: ack.device_id.clone(),
        name: ack.device_name.clone(),
        host: host.to_string(),
        port,
        token,
        fingerprint,
        last_seen_ms: now_ms(),
    };
    remember_peer(ctx, peer.clone());
    // The token is persisted and the exchange is complete. Saying goodbye and
    // half-closing is a *success*, not a retry: the primary may still be
    // sending its layout, and a reset here used to look like a crash on both
    // sides.
    if let Err(error) = session
        .send_message(&Message::Bye {
            reason: "pairing complete".to_string(),
        })
        .await
    {
        debug!(%error, "pairing finished, but the primary did not take the Bye");
    }
    let _ = session.shutdown().await;
    Ok((ack, peer, observed))
}

/// Send Hello and validate HelloAck.
async fn hello_exchange<S>(
    session: &mut Session<S>,
    config: &Config,
    device: &DeviceIdentity,
) -> std::result::Result<HelloAck, HandshakeError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    session
        .send_message(&Message::Hello(Hello::new(
            device.id.clone(),
            config.device_name.clone(),
            tandem_proto::message::Role::Secondary,
            tandem_proto::message::feature::LOCAL,
            random_nonce(),
        )))
        .await
        .map_err(|error| HandshakeError::Retry(error.to_string()))?;
    let ack = match recv_with_timeout(session, HANDSHAKE_TIMEOUT).await {
        Ok(Message::HelloAck(ack)) => ack,
        Ok(Message::Error { code, message }) => {
            // The primary answers refusals with a machine code; reporting it
            // as an unexpected message hid the real reason in the log.
            session.close().await;
            return Err(match code {
                ErrorCode::Busy | ErrorCode::RateLimited | ErrorCode::Internal => {
                    HandshakeError::Retry(format!(
                        "primary refused the handshake ({code:?}): {message}"
                    ))
                }
                _ => HandshakeError::Fatal(format!(
                    "primary rejected the handshake ({code:?}): {message}"
                )),
            });
        }
        Ok(other) => {
            session.close().await;
            return Err(HandshakeError::Fatal(format!(
                "expected HelloAck, got {}",
                other.name()
            )));
        }
        Err(error) => return Err(HandshakeError::Retry(error.to_string())),
    };
    if ack.protocol_version != PROTOCOL_VERSION {
        session
            .send_error(ErrorCode::VersionMismatch, "protocol version mismatch")
            .await;
        session.close().await;
        return Err(HandshakeError::Fatal(format!(
            "сервер использует протокол {}, клиент — {}",
            ack.protocol_version, PROTOCOL_VERSION
        )));
    }
    Ok(ack)
}

/// Run one authenticated session until it ends.
async fn run_session(
    ctx: &Arc<SecondaryContext>,
    mut session: Session<TlsStream<TcpStream>>,
    ack: &HelloAck,
    peer: &TrustedPeer,
    observed: Option<[u8; 32]>,
) -> Outcome {
    // Monitor enumeration is Win32 (`EnumDisplayMonitors`, `SPI_GETWORKAREA`);
    // it must not run on the session task or a slow enumeration looks like a
    // dead peer to the heartbeat.
    let platform = Arc::clone(&ctx.platform);
    let local = tokio::task::spawn_blocking(move || {
        let displays = platform.displays();
        let bounds = virtual_bounds(&displays).unwrap_or_else(|| platform.virtual_bounds());
        (displays, bounds)
    })
    .await;
    let (local_displays, local_bounds) = match local {
        Ok(value) => value,
        Err(error) => {
            return Outcome::Retry {
                phase: Phase::Layout,
                failure: Failure::english(
                    "local_layout_failed",
                    format!("local display query failed: {error}"),
                ),
            }
        }
    };
    if let Err(error) = session
        .send_message(&Message::Layout {
            displays: local_displays.clone(),
            side: ctx.config.layout.side,
            edge: None,
        })
        .await
    {
        return Outcome::Retry {
            phase: Phase::Layout,
            failure: Failure::english("layout_send_failed", error.to_string()),
        };
    }
    let (peer_displays, layout_side, peer_edge_bounds) =
        match recv_with_timeout(&mut session, HANDSHAKE_TIMEOUT).await {
            Ok(Message::Layout {
                displays,
                side,
                edge,
            }) => (displays, side, edge),
            Ok(Message::Error { code, message }) => {
                // A busy primary is normal and retryable. The peer's message is
                // user-facing only; the error code is a fixed protocol enum.
                return Outcome::Retry {
                    phase: Phase::Layout,
                    failure: Failure::caused(
                        "session_rejected",
                        format!("{code:?}"),
                        format!("primary rejected the session ({code:?}): {message}"),
                    ),
                };
            }
            Ok(Message::Bye { reason }) => {
                return Outcome::Retry {
                    phase: Phase::Layout,
                    failure: Failure::user_only(
                        "session_closed",
                        format!("primary closed the handshake: {reason}"),
                    ),
                }
            }
            Ok(other) => {
                return Outcome::Retry {
                    phase: Phase::Layout,
                    failure: Failure::english(
                        "layout_unexpected_message",
                        format!("expected Layout, got {}", other.name()),
                    ),
                }
            }
            Err(error) => {
                return Outcome::Retry {
                    phase: Phase::Layout,
                    failure: Failure::english("layout_read_failed", error.to_string()),
                }
            }
        };
    let peer_bounds = match validated_bounds(&peer_displays) {
        Some(bounds) => bounds,
        None => {
            return Outcome::Retry {
                phase: Phase::Layout,
                failure: Failure::english(
                    "layout_invalid",
                    "primary reported an invalid display layout",
                ),
            }
        }
    };

    let fingerprint = observed
        .map(|fingerprint| tandem_net::fingerprint_hex(&fingerprint))
        .unwrap_or_else(|| ack.server_fingerprint.clone());
    {
        let mut state = ctx.state.write();
        state.peer = Some(PeerInfo {
            name: ack.device_name.clone(),
            addr: format!("{}:{}", peer.host, peer.port),
            device_id: ack.device_id.clone(),
            fingerprint,
        });
        state.peer_displays = peer_displays.clone();
        state.set_status(format!("подключено к {}", ack.device_name));
        state.last_error = None;
    }

    {
        let mut events = ctx.events.lock().await;
        while events.try_recv().is_ok() {}
    }
    // A loss recorded while no session was active belongs to the previous
    // (dead) session: the stale flag used to raise a false "input queue
    // overflow" and a `ReleaseAll` on the first tick.
    let _ = ctx.platform.take_input_lost();

    let (out_tx, out_rx) = mpsc::channel(256);
    let (control_tx, control_rx) = mpsc::channel(16);
    *ctx.control.lock() = Some(control_tx);

    let mut secondary = SecondarySession {
        config: ctx.config.clone(),
        paths: ctx.paths.clone(),
        config_path: ctx.config_path.clone(),
        platform: Arc::clone(&ctx.platform),
        state: Arc::clone(&ctx.state),
        session,
        events: Arc::clone(&ctx.events),
        shutdown: ctx.shutdown.clone(),
        peer_name: ack.device_name.clone(),
        peer_bounds,
        local_bounds,
        local_displays,
        peer_displays,
        peer_edge_bounds,
        layout_side,
        captured: false,
        return_gate: ReturnGate::default(),
        clip: ClipboardSync::new(
            ctx.config.clipboard.enabled && ctx.config.clipboard.text,
            ctx.config.clipboard.max_bytes,
        ),
        clip_out: std::collections::VecDeque::new(),
        last_sent_files: None,
        incoming: None,
        accepts: pending_accepts(),
        results: pending_results(),
        unknown_transfers: HashSet::new(),
        send_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_SENDS)),
        next_transfer_id: 1,
        out_tx,
        out_rx,
        control_rx,
        heartbeat: Heartbeat::new(
            Duration::from_millis(ctx.config.network.heartbeat_ms),
            Duration::from_millis(ctx.config.network.dead_after_ms),
            Instant::now(),
        ),
        fatal: None,
        inject_blocked: false,
        stop: false,
        bye_received: false,
        drag: None,
        phase: Phase::Read,
    };

    let started = Instant::now();
    let result = secondary.run().await;
    let phase = secondary.phase;
    let bye_received = secondary.bye_received;
    let lived = started.elapsed();
    secondary.cleanup().await;
    *ctx.control.lock() = None;
    {
        // A clean end must not leave "connected to ..." in the GUI; the retry
        // path overwrites this with "переподключение…" immediately after. A
        // planned `Bye` is reported as such so the app — and the shutdown
        // regression test — can tell it from a dropped socket.
        let mut state = ctx.state.write();
        state.end_session(if bye_received {
            "главный компьютер закрыл соединение"
        } else {
            "не подключено"
        });
    }
    ctx.platform.set_suppressed(false);
    let _ = ctx.platform.set_cursor_hidden(false);
    let _ = ctx.platform.clip_cursor(None);

    match result {
        Ok(()) => Outcome::SessionEnded(lived),
        Err(error) => {
            // `phase` is the step the session was in when it failed (read,
            // write, or the phase of the last control action). The text can
            // contain peer or localized content, so it is classified before it
            // reaches the log.
            Outcome::Retry {
                phase,
                failure: failure_from_text("session_failed", error.to_string()),
            }
        }
    }
}
enum Step {
    Shutdown,
    Frame(Result<tandem_proto::frame::Frame>),
    Out(Option<Outbound>),
    Control(Option<ControlCommand>),
    Platform(Option<PlatformEvent>),
    Tick,
}

struct SecondarySession {
    config: Config,
    paths: Paths,
    /// Config file the engine was started with, for per-transfer reloads.
    config_path: PathBuf,
    platform: Arc<dyn Platform>,
    state: SharedState,
    session: Session<TlsStream<TcpStream>>,
    events: Arc<AsyncMutex<mpsc::Receiver<PlatformEvent>>>,
    shutdown: watch::Receiver<bool>,
    peer_name: String,
    peer_bounds: Rect,
    local_bounds: Rect,
    local_displays: Vec<tandem_core::geometry::DisplayInfo>,
    peer_displays: Vec<tandem_core::geometry::DisplayInfo>,
    peer_edge_bounds: Option<Rect>,
    layout_side: Edge,
    captured: bool,
    /// Near-edge return gate: armed after the cursor leaves the entry edge and
    /// blocked while a button is held (a drag must not end mid-gesture).
    return_gate: ReturnGate,
    clip: ClipboardSync,
    clip_out: std::collections::VecDeque<Message>,
    last_sent_files: Option<[u8; 32]>,
    incoming: Option<Arc<Mutex<IncomingTransfer>>>,
    /// Offers waiting for `FileAccept`; cleared when the session ends.
    accepts: PendingAccepts,
    /// Outbound transfers waiting for the peer's `FileResult`.
    results: PendingResults,
    /// Transfer ids already answered with "unknown transfer", bounded.
    unknown_transfers: HashSet<u64>,
    /// Bounds concurrent outbound transfers.
    send_slots: Arc<Semaphore>,
    next_transfer_id: u64,
    out_tx: mpsc::Sender<Outbound>,
    out_rx: mpsc::Receiver<Outbound>,
    control_rx: mpsc::Receiver<ControlCommand>,
    /// Ping/pong liveness; see [`Heartbeat`].
    heartbeat: Heartbeat,
    fatal: Option<String>,
    /// Whether the last synthetic injection was refused by the OS.
    ///
    /// The notice (log line and `last_error`) is raised once per transition
    /// into this state instead of once per sample, and cleared by the first
    /// accepted event; see [`SecondarySession::note_inject_blocked`].
    inject_blocked: bool,
    /// Set by the control API's `disconnect`; ends the session cleanly.
    stop: bool,
    /// Set when the primary sent `Bye`: a planned close, not a failure.
    ///
    /// [`token_session`] uses it to leave "главный компьютер закрыл
    /// соединение" in the status instead of "не подключено", which is how the
    /// app (and the shutdown regression test) distinguishes a `Bye` from a
    /// dropped socket.
    bye_received: bool,
    /// Drag currently bridged from the primary, if any.
    drag: Option<IncomingDrag>,
    /// Phase of the step being handled; labels a failure that ends the session.
    phase: Phase,
}

/// Near-edge return state.
///
/// Two sources of surprise are avoided here: the entry point itself counting as
/// a return, and a drag or a scrollbar gesture ending at the edge handing the
/// screen back mid-gesture.
#[derive(Debug, Default)]
struct ReturnGate {
    /// The cursor moved far enough from the entry edge for a return.
    armed: bool,
    /// Buttons currently held on the injected side.
    held: HashSet<MouseButton>,
}

impl ReturnGate {
    /// Start a remote session: disarm and forget any stale button state.
    fn enter(&mut self) {
        self.armed = false;
        self.held.clear();
    }

    /// Track a button event received from the primary.
    fn button(&mut self, button: MouseButton, pressed: bool) {
        if pressed {
            self.held.insert(button);
        } else {
            self.held.remove(&button);
            if self.held.is_empty() {
                // Releasing on the edge (a dropped window, a finished
                // scroll-drag) must not bounce straight back to the primary.
                self.armed = false;
            }
        }
    }

    /// The primary released everything (capture start/stop or overflow).
    fn release_all(&mut self) {
        self.held.clear();
    }

    /// Whether a near-edge return may fire now.
    fn allows_return(&self) -> bool {
        self.armed && self.held.is_empty()
    }
}

/// A drag announced by the primary.
struct IncomingDrag {
    drag_id: u64,
    files: usize,
    point: Point,
    started: Instant,
}

impl SecondarySession {
    /// Take an outbound transfer slot, or report a clear error.
    fn try_send_slot(&self) -> Option<OwnedSemaphorePermit> {
        match Arc::clone(&self.send_slots).try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => {
                self.state.write().set_error(format!(
                    "too many concurrent file transfers (max {MAX_CONCURRENT_SENDS}); wait for one to finish"
                ));
                None
            }
        }
    }

    /// Answer a chunk or a finish for a transfer this session does not own.
    ///
    /// Silence used to make a broken sender look like a successful one: the
    /// peer marked its card "done" and the file was simply absent. The verdict
    /// is sent once per id (and for at most
    /// [`MAX_TRACKED_UNKNOWN_TRANSFERS`] ids) so a peer streaming to an
    /// unknown id cannot turn one small message into a reply per chunk.
    async fn reject_unknown_transfer(&mut self, transfer_id: u64, what: &str) -> Result<()> {
        if self.unknown_transfers.contains(&transfer_id)
            || self.unknown_transfers.len() >= MAX_TRACKED_UNKNOWN_TRANSFERS
        {
            return Ok(());
        }
        self.unknown_transfers.insert(transfer_id);
        warn!(
            transfer_id,
            message = what,
            "rejecting file data for an unknown transfer"
        );
        self.session
            .send_message(&Message::FileResult {
                transfer_id,
                ok: false,
                message: "unknown transfer".to_string(),
            })
            .await?;
        Ok(())
    }

    async fn run(&mut self) -> Result<()> {
        let mut tick = tokio::time::interval(Duration::from_millis(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut out_open = true;
        let mut control_open = true;
        let mut events_open = true;
        // Clear any injected state left over from a previous session.
        let _ = self.platform.release_all();

        loop {
            let step = {
                let session = &mut self.session;
                let out_rx = &mut self.out_rx;
                let control_rx = &mut self.control_rx;
                let events = &self.events;
                let shutdown = &mut self.shutdown;
                tokio::select! {
                    _ = wait_shutdown(shutdown) => Step::Shutdown,
                    frame = session.recv_frame_or_report() => Step::Frame(frame.map_err(Into::into)),
                    out = out_rx.recv(), if out_open => Step::Out(out),
                    cmd = control_rx.recv(), if control_open => Step::Control(cmd),
                    event = async { events.lock().await.recv().await }, if events_open => Step::Platform(event),
                    _ = tick.tick() => Step::Tick,
                }
            };

            match step {
                Step::Shutdown => {
                    info!("secondary session stopped at shutdown");
                    break;
                }
                Step::Frame(Ok(frame)) => {
                    self.phase = Phase::Read;
                    if let Err(error) = self.on_frame(frame).await {
                        self.state.write().set_error(error.to_string());
                        return Err(error);
                    }
                }
                Step::Frame(Err(error)) => {
                    info!(
                        error = %log_text(&error.to_string()),
                        "secondary session read ended"
                    );
                    break;
                }
                Step::Out(Some(out)) => {
                    self.phase = Phase::Write;
                    let result = match out {
                        Outbound::Message(message) => self.session.send_message(&message).await,
                        Outbound::Input(events) => self.session.send_input(&events).await,
                    };
                    if let Err(error) = result {
                        // The loop returns `Ok(())` on a clean break, so the
                        // retry warning would never fire without this.
                        let error = error.to_string();
                        warn!(
                            error = %log_text(&error),
                            "secondary session write failed; closing"
                        );
                        self.state.write().set_error(error);
                        break;
                    }
                }
                Step::Out(None) => out_open = false,
                Step::Control(Some(command)) => {
                    // Control commands send messages (release, layout, files).
                    self.phase = Phase::Write;
                    self.on_command(command).await?
                }
                Step::Control(None) => control_open = false,
                Step::Platform(Some(event)) => self.on_platform(event).await?,
                Step::Platform(None) => {
                    // The platform is gone. The socket may still be healthy for
                    // clipboard/files, but local input must not stay suppressed
                    // with `captured` set forever.
                    events_open = false;
                    if self.captured {
                        self.end_remote(false).await;
                    }
                }
                Step::Tick => self.on_tick().await?,
            }

            if let Some(message) = self.fatal.take() {
                bail!(message);
            }
            if self.stop {
                break;
            }
        }
        Ok(())
    }

    async fn on_tick(&mut self) -> Result<()> {
        if self.platform.take_input_lost() {
            // A button-up may have been dropped by the hook queue: the gate
            // must not keep believing a drag is in progress, or the user could
            // never hand the screen back.
            self.return_gate.release_all();
            let _ = self.platform.release_all();
            self.state
                .write()
                .set_error("input queue overflow; released locally injected keys");
        }
        let stale = self
            .incoming
            .as_ref()
            .map(|incoming| incoming.lock().is_stale(Duration::from_secs(30)))
            .unwrap_or(false);
        if stale {
            let incoming = self.incoming.take().expect("checked");
            let transfer_id = { incoming.lock().transfer_id };
            let _ = tokio::task::spawn_blocking(move || abort_incoming(incoming)).await;
            self.state.write().fail_transfer(
                "receive",
                transfer_id,
                "передача прервана: данные не поступали 30 с; частичные файлы удалены",
            );
            self.state
                .write()
                .set_error("transfer timed out; partial files removed");
        }
        let drag_stuck = self
            .drag
            .as_ref()
            .map(|drag| {
                drag.started.elapsed() > Duration::from_secs(35)
                    && self
                        .state
                        .read()
                        .drag
                        .as_ref()
                        .map(|state| state.phase == "transfer")
                        .unwrap_or(false)
            })
            .unwrap_or(false);
        if drag_stuck {
            self.drag = None;
            let _ = self.platform.hide_drop_overlay();
            self.state.write().drag = None;
            self.state
                .write()
                .set_error("drag transfer timed out; the drop was cancelled");
        }
        if let Some(message) = self.clip_out.pop_front() {
            self.session.send_message(&message).await?;
        }
        // Liveness: a `Ping` per interval, and a verdict only after several
        // *observed* silent intervals and the full dead timeout. A blocking
        // call that kept this task off the runtime therefore cannot turn a
        // live peer into a dead one. See [`Heartbeat`].
        let now = Instant::now();
        if let Some(id) = self.heartbeat.due_ping(now) {
            self.session
                .send_message(&Message::Ping {
                    id,
                    sent_ms: now_ms(),
                })
                .await?;
        }
        match self.heartbeat.check(Instant::now()) {
            HeartbeatStatus::Alive => {}
            HeartbeatStatus::Missed { missed } => {
                if missed >= 2 {
                    warn!(
                        missed_pongs = missed,
                        "no Pong from the primary yet; keeping the session"
                    );
                } else {
                    debug!(
                        missed_pongs = missed,
                        "heartbeat interval passed before the Pong arrived"
                    );
                }
            }
            HeartbeatStatus::Dead { missed } => {
                bail!("peer heartbeat timeout: {missed} missed pongs");
            }
        }
        Ok(())
    }

    async fn on_frame(&mut self, frame: tandem_proto::frame::Frame) -> Result<()> {
        if frame.kind == FrameKind::Input {
            let events = match decode_input_events(&frame.payload) {
                Ok(events) => events,
                Err(error) => {
                    self.session.report_protocol_error(&error).await;
                    return Err(error.into());
                }
            };
            for event in events {
                self.on_input(event).await?;
            }
            return Ok(());
        }
        let message = match tandem_proto::decode_message(&frame.payload) {
            Ok(message) => message,
            Err(error) => {
                self.session.report_protocol_error(&error).await;
                return Err(error.into());
            }
        };
        // A control message must not ride in an Input frame (that path would
        // silently ignore it) and bulk data must not ride in Control.
        if message.frame_kind() != frame.kind {
            let detail = format!(
                "{} arrived in a {:?} frame, expected {:?}",
                message.name(),
                frame.kind,
                message.frame_kind()
            );
            self.session
                .send_error(ErrorCode::BadMessage, detail.clone())
                .await;
            bail!("{detail}");
        }
        self.on_message(message).await
    }

    async fn on_input(&mut self, event: InputEvent) -> Result<()> {
        match event {
            InputEvent::EnterRemote { edge, coord } => {
                self.captured = true;
                self.return_gate.enter();
                self.platform.set_suppressed(true);
                let local_edge = self.peer_edge_bounds.unwrap_or(self.peer_bounds);
                let entry = map_edge_entry_scaled(
                    local_edge,
                    self.local_bounds,
                    edge,
                    coord,
                    // The primary's edge rect belongs to one of its displays;
                    // take that display's DPI, not the outermost one's.
                    dpi_for_rect(&self.peer_displays, local_edge),
                    edge_dpi(&self.local_displays, edge.opposite()),
                );
                let _ = self.platform.warp_cursor(entry);
                {
                    let mut state = self.state.write();
                    state.captured = true;
                    state.set_status(format!("{} управляет курсором", self.peer_name));
                }
                debug!(?edge, x = entry.x, y = entry.y, "entered remote mode");
            }
            InputEvent::LeaveRemote { .. } => {}
            InputEvent::CaptureState { active } => {
                if !active {
                    self.end_remote(false).await;
                }
            }
            InputEvent::ReleaseAll => {
                self.return_gate.release_all();
                let _ = self.platform.release_all();
            }
            InputEvent::MouseButton { button, pressed } => {
                // A held button means a drag/scroll is in progress; the return
                // gate refuses to hand the screen back until it is released.
                // Only a delivered event counts: a blocked press never became
                // a held button, so it must not block the return either.
                let delivered = self.inject_inbound(InputEvent::MouseButton { button, pressed });
                debug!(
                    ?button,
                    pressed, delivered, "injecting button from the peer"
                );
                if delivered {
                    self.return_gate.button(button, pressed);
                }
            }
            other => {
                self.inject_inbound(other);
            }
        }
        Ok(())
    }

    /// Inject one event received from the primary.
    ///
    /// Returns whether the platform accepted it. A UIPI boundary is *not* a
    /// session failure: the peer is fine, only this event could not be
    /// delivered, so nothing is released and the notice is raised once per
    /// transition into the blocked state.
    fn inject_inbound(&mut self, event: InputEvent) -> bool {
        // Input that was already in flight when we left the remote screen must
        // never land in a local window.
        if !self.captured {
            return false;
        }
        match self.platform.inject(&[event]) {
            Ok(()) => {
                if self.inject_blocked {
                    self.inject_blocked = false;
                    debug!("synthetic input is accepted again");
                }
                true
            }
            Err(PlatformError::Blocked { operation }) => {
                self.note_inject_blocked(operation);
                false
            }
            Err(error) => {
                // A real backend failure: release whatever we did manage to
                // inject and surface the reason.
                let _ = self.platform.release_all();
                self.return_gate.release_all();
                self.state.write().set_error(error.to_string());
                false
            }
        }
    }

    /// Record a blocked injection once per transition into the blocked state.
    ///
    /// The OS refuses synthetic input while an elevated window has focus (UIPI),
    /// the secure desktop is up, or `BlockInput` is on; the same event is not
    /// retried, so a message per sample would only flood the log and repaint the
    /// GUI. Releasing everything here would drop the user's held keys on a
    /// *working* window, so the events are simply dropped.
    ///
    /// The `last_error` slot is only taken when it is free (or already holds
    /// this notice): a failed file write is more actionable than a boundary the
    /// user can only fix by changing the focus, and overwriting it every few
    /// seconds used to hide the real problem.
    fn note_inject_blocked(&mut self, operation: &'static str) {
        if self.inject_blocked {
            return;
        }
        self.inject_blocked = true;
        warn!(
            operation,
            "synthetic input was blocked by the OS (elevated window or secure desktop)"
        );
        let mut state = self.state.write();
        if blocked_notice_may_take_error(state.last_error.as_deref()) {
            state.set_error(INJECT_BLOCKED_ERROR);
        }
    }

    async fn on_platform(&mut self, event: PlatformEvent) -> Result<()> {
        match event {
            PlatformEvent::MouseMove { x, y, injected } => {
                let _ = injected;
                if !self.captured {
                    return Ok(());
                }
                // Any pointer sample may arm or trigger the return: the remote
                // pointer is moved by our own SendInput, and some builds do not
                // carry the Tandem tag on the hook event. A physical move on
                // this machine while it is controlled should also hand control
                // back, so there is no reason to filter on `injected` here.
                let position = Point::new(x, y);
                let return_edge = self.layout_side.opposite();
                if !self.return_gate.armed {
                    let distance = distance_from_edge(position, self.local_bounds, return_edge);
                    // Do not treat the entry point itself as a return. The
                    // cursor enters exactly on the near edge; require a short
                    // inward movement first.
                    let threshold = self.config.layout.return_margin_px as i32 + 12;
                    if distance > threshold {
                        self.return_gate.armed = true;
                    }
                }
                if self.return_gate.allows_return()
                    && edge_hit(
                        position,
                        self.local_bounds,
                        return_edge,
                        self.config.layout.return_margin_px,
                    )
                {
                    let coord = match return_edge {
                        Edge::Left | Edge::Right => position.y,
                        Edge::Top | Edge::Bottom => position.x,
                    };
                    // Leave the remote screen; the primary will warp its cursor
                    // to the corresponding edge.
                    let _ = self
                        .session
                        .send_input(&[InputEvent::LeaveRemote {
                            edge: self.layout_side,
                            coord,
                        }])
                        .await;
                    self.end_remote(true).await;
                }
            }
            PlatformEvent::MouseButton { injected, .. } | PlatformEvent::Wheel { injected, .. } => {
                if !injected && self.captured {
                    // The hook already suppresses these; nothing to forward.
                    debug!("ignoring local input while remote controls");
                }
            }
            PlatformEvent::Key {
                scancode,
                extended,
                up,
                injected,
                ..
            } => {
                let hotkey = self.config.input.release_hotkey();
                if !injected && is_local_escape(hotkey, scancode, extended, up, self.captured) {
                    // The peer is connected but may never release. The user
                    // must always be able to get the local keyboard back.
                    info!(
                        key = hotkey.name(),
                        "local hotkey: leaving the remote screen"
                    );
                    self.release_remote().await;
                } else if !injected && self.captured {
                    debug!("ignoring local input while remote controls");
                }
            }
            PlatformEvent::ClipboardChanged { snapshot, .. } => {
                if !self.config.clipboard.enabled {
                    return Ok(());
                }
                if snapshot.kind == ClipboardKind::Files {
                    if self.config.clipboard.files {
                        self.start_files_clipboard(snapshot).await?;
                    }
                    return Ok(());
                }
                if let ClipboardAction::Send(message) = self.clip.local_changed(snapshot) {
                    self.session.send_message(&message).await?;
                    self.state.write().clipboard_events += 1;
                }
            }
            PlatformEvent::DisplaysChanged => {
                // Enumeration touches Win32; keep it off the session task and
                // only then publish the new layout, so the message order is
                // unchanged.
                let platform = Arc::clone(&self.platform);
                let refreshed = tokio::task::spawn_blocking(move || platform.displays()).await;
                let displays = match refreshed {
                    Ok(displays) => displays,
                    Err(error) => {
                        debug!(%error, "display refresh task failed");
                        return Ok(());
                    }
                };
                if let Some(bounds) = virtual_bounds(&displays) {
                    self.local_bounds = bounds;
                }
                self.local_displays = displays.clone();
                self.state.write().set_displays(&displays);
                self.session
                    .send_message(&Message::Layout {
                        displays,
                        side: self.layout_side,
                        edge: None,
                    })
                    .await?;
            }
            PlatformEvent::Warning(message) => {
                self.state.write().set_error(message);
            }
            PlatformEvent::Fatal(message) => {
                self.fatal = Some(message);
            }
            PlatformEvent::MouseDelta { .. } => {}
            PlatformEvent::DragEntered { .. }
            | PlatformEvent::DragMoved { .. }
            | PlatformEvent::DragEnded { .. } => {
                // Only the primary originates drags; the secondary receives
                // DragOffer/DragPoint/DragEnd over the session.
            }
        }
        Ok(())
    }

    /// Leave the remote screen from this side.
    ///
    /// Used by the local ScrollLock escape and by the control API's `release`.
    /// Sends the primary a `LeaveRemote`/`CaptureState` pair (so it warps its
    /// cursor and releases keys) and restores local input. A duplicate release
    /// is harmless: `end_remote` returns early when not captured, and the
    /// primary's `stop_capture` does the same for a second `LeaveRemote`.
    async fn release_remote(&mut self) {
        if !self.captured {
            return;
        }
        let cursor = self.platform.cursor_position();
        let coord = match self.layout_side {
            Edge::Left | Edge::Right => cursor.y,
            Edge::Top | Edge::Bottom => cursor.x,
        };
        let _ = self
            .session
            .send_input(&[
                InputEvent::LeaveRemote {
                    edge: self.layout_side,
                    coord,
                },
                InputEvent::CaptureState { active: false },
            ])
            .await;
        self.end_remote(false).await;
    }

    async fn end_remote(&mut self, notify: bool) {
        if !self.captured {
            return;
        }
        self.captured = false;
        self.return_gate.enter();
        // The next capture is a fresh streak: a boundary crossed after leaving
        // and re-entering remote mode deserves its own notice.
        self.inject_blocked = false;
        self.platform.set_suppressed(false);
        let _ = self.platform.release_all();
        {
            let mut state = self.state.write();
            state.captured = false;
            state.set_status(format!("подключено к {}", self.peer_name));
        }
        if notify {
            debug!("left remote screen");
        }
    }

    async fn on_message(&mut self, message: Message) -> Result<()> {
        match message {
            Message::ClipboardOffer(offer) => {
                if let ClipboardAction::Send(request) = self.clip.on_offer(&offer) {
                    self.session.send_message(&request).await?;
                }
            }
            Message::ClipboardRequest { seq } => {
                if !self.clip_out.is_empty() {
                    return Ok(());
                }
                let Some(length) = self.clip.pending_len(seq) else {
                    return Ok(());
                };
                let chunks = length.div_ceil(crate::clipboard_sync::CHUNK_SIZE);
                if chunks > 64 {
                    return Ok(());
                }
                for offset in (0..length).step_by(crate::clipboard_sync::CHUNK_SIZE) {
                    if let Some(chunk) = self.clip.chunk_at(seq, offset) {
                        self.clip_out.push_back(chunk);
                    }
                }
            }
            Message::ClipboardChunk { seq, offset, data } => {
                match self.clip.on_chunk(seq, offset, &data) {
                    Ok(ClipboardAction::Apply(snapshot)) => self.apply_clipboard(snapshot),
                    Ok(_) => {}
                    Err(error) => {
                        self.state.write().set_error(error);
                    }
                }
            }
            Message::DragOffer {
                drag_id,
                files,
                total_bytes,
            } => {
                // Refusing here must reach the primary: it is the side that
                // clipped the pointer to the edge strip, so only it can cancel
                // the platform drag. `DragEnd { dropped: false }` is that
                // answer, and it also hides the ghost pointer on this side.
                if self.drag.is_some() || !self.config.files.enabled {
                    warn!(
                        drag_id,
                        files = files.len(),
                        active = self.drag.is_some(),
                        enabled = self.config.files.enabled,
                        "refusing a drag offer"
                    );
                    // The secondary registers no drop zone, so in the current
                    // backends there is normally nothing to cancel here; the
                    // call is kept so a backend that does own a drop target can
                    // never keep a clip or an overlay for a drag this side
                    // refused.
                    if let Err(error) = self.platform.cancel_drag() {
                        warn!(%error, "cannot cancel the refused drag");
                    }
                    let _ = self.platform.hide_drop_overlay();
                    self.state
                        .write()
                        .set_error("перетаскивание отклонено принимающей стороной");
                    self.session
                        .send_message(&Message::DragEnd {
                            drag_id,
                            dropped: false,
                            x: self.local_bounds.center().x,
                            y: self.local_bounds.center().y,
                        })
                        .await?;
                    return Ok(());
                }
                let point = self.local_bounds.center();
                let count = files.len();
                let _ = self
                    .platform
                    .show_drop_overlay(point, count, "Перетаскивание");
                self.drag = Some(IncomingDrag {
                    drag_id,
                    files: count,
                    point,
                    started: Instant::now(),
                });
                self.state.write().drag = Some(DragState {
                    active: true,
                    files: count,
                    total_bytes,
                    phase: "hover",
                });
            }
            Message::DragPoint { drag_id, x, y } => {
                let Some(drag) = self.drag.as_mut() else {
                    return Ok(());
                };
                if drag.drag_id != drag_id {
                    return Ok(());
                }
                drag.point = self.local_bounds.clamp_point(Point::new(x, y));
                let _ = self.platform.move_drop_overlay(drag.point);
            }
            Message::DragEnd {
                drag_id,
                dropped,
                x,
                y,
            } => {
                let Some((expected, files)) =
                    self.drag.as_ref().map(|drag| (drag.drag_id, drag.files))
                else {
                    return Ok(());
                };
                if expected != drag_id {
                    return Ok(());
                }
                let point = self.local_bounds.clamp_point(Point::new(x, y));
                if dropped {
                    let _ = self.platform.show_drop_overlay(point, files, "Копирую…");
                    if let Some(drag) = self.drag.as_mut() {
                        drag.point = point;
                    }
                    let mut state = self.state.write();
                    if let Some(drag_state) = state.drag.as_mut() {
                        drag_state.phase = "transfer";
                    }
                } else {
                    self.drag = None;
                    let _ = self.platform.hide_drop_overlay();
                    self.state.write().drag = None;
                }
            }
            Message::FileOffer(offer) => self.on_file_offer(offer).await?,
            Message::FileChunk {
                transfer_id,
                file_index,
                offset,
                data,
            } => {
                let Some(incoming) = self.incoming.as_ref().map(Arc::clone) else {
                    return self.reject_unknown_transfer(transfer_id, "chunk").await;
                };
                if incoming.lock().transfer_id != transfer_id {
                    return self.reject_unknown_transfer(transfer_id, "chunk").await;
                }
                // One write in flight per transfer (the session awaits), all on
                // the blocking pool: chunk order is structural, and a slow disk
                // never blocks the async runtime.
                let written = tokio::task::spawn_blocking({
                    let incoming = Arc::clone(&incoming);
                    move || {
                        let mut guard = incoming.lock();
                        guard
                            .write_chunk(file_index, offset, &data)
                            .map(|()| (guard.written(), guard.total()))
                    }
                })
                .await;
                match written {
                    Ok(Ok((written, total))) => {
                        if let Some(transfer) =
                            self.state.write().transfer_mut("receive", transfer_id)
                        {
                            transfer.transferred = written;
                            transfer.total_bytes = total;
                        }
                    }
                    Ok(Err(error)) => {
                        let failed = self.incoming.take().expect("checked above");
                        let _ = tokio::task::spawn_blocking(move || abort_incoming(failed)).await;
                        {
                            let mut state = self.state.write();
                            state.fail_transfer("receive", transfer_id, &error);
                            state.set_error(error.clone());
                        }
                        self.session
                            .send_message(&Message::FileResult {
                                transfer_id,
                                ok: false,
                                message: error,
                            })
                            .await?;
                    }
                    Err(error) => {
                        self.incoming = None;
                        bail!("file write task failed: {error}");
                    }
                }
            }
            Message::FileDone { transfer_id } => {
                let Some(incoming) = self.incoming.take() else {
                    return self.reject_unknown_transfer(transfer_id, "done").await;
                };
                let (matches, set_clipboard, drop_target, paths) = {
                    let guard = incoming.lock();
                    (
                        guard.transfer_id == transfer_id,
                        guard.set_clipboard(),
                        guard.drop_target(),
                        guard.final_paths(),
                    )
                };
                if !matches {
                    self.incoming = Some(incoming);
                    return self.reject_unknown_transfer(transfer_id, "done").await;
                }
                let finished =
                    tokio::task::spawn_blocking(move || match Arc::try_unwrap(incoming) {
                        Ok(mutex) => mutex.into_inner().finish(),
                        Err(_) => Err("incoming transfer is still in use".to_string()),
                    })
                    .await;
                let finish = match finished {
                    Ok(result) => result,
                    Err(error) => Err(format!("file finalise task failed: {error}")),
                };
                match finish {
                    Ok(_root) => {
                        if set_clipboard && self.config.clipboard.files {
                            let mut data = String::new();
                            for path in &paths {
                                if !data.is_empty() {
                                    data.push('\n');
                                }
                                data.push_str(&path.to_string_lossy());
                            }
                            let snapshot = ClipboardSnapshot::from_bytes(
                                ClipboardKind::Files,
                                data.into_bytes(),
                            );
                            // Opening the clipboard can block for seconds
                            // behind another application; never on this task.
                            let platform = Arc::clone(&self.platform);
                            let written = tokio::task::spawn_blocking({
                                let snapshot = snapshot.clone();
                                move || platform.write_clipboard(&snapshot)
                            })
                            .await;
                            match written {
                                Ok(Ok(())) => {
                                    self.last_sent_files = Some(snapshot.hash);
                                    self.state.write().clipboard_events += 1;
                                }
                                Ok(Err(error)) => {
                                    self.state
                                        .write()
                                        .set_error(format!("cannot set file clipboard: {error}"));
                                }
                                Err(error) => {
                                    self.state
                                        .write()
                                        .set_error(format!("file clipboard task failed: {error}"));
                                }
                            }
                        }
                        if let Some(target) = drop_target {
                            self.finish_drop(target, &paths).await;
                        }
                        let detail = "принято".to_string();
                        if let Some(transfer) =
                            self.state.write().transfer_mut("receive", transfer_id)
                        {
                            transfer.status = "done";
                            transfer.detail = detail.clone();
                        }
                        self.session
                            .send_message(&Message::FileResult {
                                transfer_id,
                                ok: true,
                                message: detail,
                            })
                            .await?;
                    }
                    Err(error) => {
                        // The card must not stay "active" when the finalise
                        // failed: the file is not on disk and the sender is told
                        // the same reason.
                        if let Some(transfer) =
                            self.state.write().transfer_mut("receive", transfer_id)
                        {
                            transfer.status = "failed";
                            transfer.detail = error.clone();
                        }
                        self.state.write().set_error(error.clone());
                        self.session
                            .send_message(&Message::FileResult {
                                transfer_id,
                                ok: false,
                                message: error,
                            })
                            .await?;
                    }
                }
            }
            Message::FileAccept { transfer_id } => {
                if let Some(verdict) = self.accepts.lock().remove(&transfer_id) {
                    let _ = verdict.send(OfferVerdict::Accepted);
                }
            }
            Message::FileReject {
                transfer_id,
                reason,
            } => {
                if let Some(verdict) = self.accepts.lock().remove(&transfer_id) {
                    let _ = verdict.send(OfferVerdict::Rejected(reason.clone()));
                }
                // `fail_transfer` leaves a `done` card alone: a duplicate or
                // late rejection of a transfer the primary already confirmed
                // must not repaint it red.
                self.state
                    .write()
                    .fail_transfer("send", transfer_id, &reason);
                // Peer text may carry newlines and terminal escapes. The log
                // keeps the id and ASCII-filtered text; the card keeps the
                // readable reason written above.
                warn!(
                    transfer_id,
                    reason = %log_text(&reason),
                    "peer rejected transfer"
                );
                if self
                    .state
                    .read()
                    .drag
                    .as_ref()
                    .map(|drag| drag.phase == "transfer")
                    .unwrap_or(false)
                {
                    self.drag = None;
                    let _ = self.platform.hide_drop_overlay();
                    self.state.write().drag = None;
                }
            }
            Message::FileResult {
                transfer_id,
                ok,
                message,
            } => {
                // The waiting sender task owns the card from here: it knows the
                // byte count and must not race a second writer.
                match self.results.lock().remove(&transfer_id) {
                    Some(waiter) => {
                        // `message` is peer text and often non-ASCII (the
                        // primary's success message is Russian): only the
                        // verdict and its length belong in the log. The sender
                        // task puts the cleaned text on the card.
                        info!(
                            transfer_id,
                            ok,
                            message_len = message.chars().count(),
                            "transfer finished"
                        );
                        let _ = waiter.send((ok, clean_text(&message)));
                    }
                    None => {
                        // A duplicate or stale verdict, or one for a transfer
                        // that already timed out. Never touch the card of the
                        // same numeric id in the other direction.
                        debug!(
                            transfer_id,
                            ok, "ignoring FileResult for an unknown transfer"
                        );
                    }
                }
            }
            Message::Ping { id, sent_ms } => {
                self.session
                    .send_message(&Message::Pong {
                        id,
                        sent_ms,
                        peer_ms: now_ms(),
                    })
                    .await?;
            }
            Message::Pong { sent_ms, .. } => {
                // The only traffic that proves liveness; any other frame must
                // not reset the timer.
                self.heartbeat.on_pong(Instant::now());
                self.state.write().rtt_ms = Some(now_ms().saturating_sub(sent_ms));
            }
            Message::Layout {
                displays,
                side,
                edge,
            } => {
                if let Some(bounds) = validated_bounds(&displays) {
                    // The edge comes from the peer: it must be a visible border
                    // of a real monitor on the claimed side. A fragment or a
                    // middle-of-the-screen value falls back to the whole virtual
                    // desktop. Validate before the list is moved into the
                    // shared state.
                    let peer_edge =
                        edge.and_then(|edge| validated_edge(bounds, &displays, edge, side));
                    self.peer_bounds = bounds;
                    self.peer_displays = displays.clone();
                    self.state.write().peer_displays = displays;
                    self.peer_edge_bounds = peer_edge;
                    self.layout_side = side;
                    self.state.write().layout_side = layout_name(side).to_string();
                } else {
                    self.state
                        .write()
                        .set_error("primary sent an invalid display layout; ignored");
                }
            }
            Message::Error { code, message } => {
                // Peer text goes to the user (the session loop records the
                // error in `state.last_error`, where `set_error` keeps it
                // readable). `failure_from_text` renders the log line ASCII and
                // control-free, so a newline or an escape cannot forge it.
                if code == ErrorCode::Busy {
                    bail!("primary is busy: {}", clean_text(&message));
                }
                bail!("peer error {code:?}: {}", clean_text(&message));
            }
            Message::Bye { reason } => {
                // A `Bye` is a planned close (the primary is shutting down or
                // the user disconnected), not a failed session: end the loop
                // cleanly so the reconnect path does not log `session_failed`
                // for a healthy shutdown. The peer-supplied reason stays out of
                // the log and `token_session` reports the planned close in the
                // status, not as an error.
                info!(reason = %log_text(&reason), "primary closed the session");
                self.bye_received = true;
                self.stop = true;
            }
            other => debug!(message = other.name(), "ignoring message"),
        }
        Ok(())
    }

    fn apply_clipboard(&mut self, snapshot: ClipboardSnapshot) {
        let platform = Arc::clone(&self.platform);
        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            let result =
                tokio::task::spawn_blocking(move || platform.write_clipboard(&snapshot)).await;
            match result {
                Ok(Ok(())) => {
                    state.write().clipboard_events += 1;
                }
                Ok(Err(error)) => {
                    state.write().set_error(error.to_string());
                }
                Err(error) => {
                    state
                        .write()
                        .set_error(format!("clipboard worker failed: {error}"));
                }
            }
        });
    }

    async fn finish_drop(&mut self, target: DropTarget, paths: &[PathBuf]) {
        let point = self
            .local_bounds
            .clamp_point(Point::new(target.x, target.y));
        self.drag = None;
        let _ = self.platform.hide_drop_overlay();
        // Delivering `WM_DROPFILES` is `SendMessageTimeoutW` with a two second
        // budget, and the clipboard can be held by another application: both
        // belong on the blocking pool, never on the session task.
        let absolute: Vec<PathBuf> = paths.to_vec();
        let platform = Arc::clone(&self.platform);
        let delivered = tokio::task::spawn_blocking({
            let absolute = absolute.clone();
            move || platform.drop_files_at(point, &absolute)
        })
        .await;
        if matches!(delivered, Ok(Ok(()))) {
            self.mark_drag_done();
            return;
        }
        // The target refused `WM_DROPFILES`; keep the transfer successful by
        // putting the files on the clipboard instead, when that is enabled.
        if !self.config.clipboard.files {
            self.state
                .write()
                .set_status("drop target refused the files; they are in the transfers folder");
            self.mark_drag_done();
            return;
        }
        let mut data = String::new();
        for path in paths {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(&path.to_string_lossy());
        }
        let snapshot = ClipboardSnapshot::from_bytes(ClipboardKind::Files, data.into_bytes());
        let mut detail = "the drop target refused the files; they are on the clipboard".to_string();
        let mut failed = false;
        let platform = Arc::clone(&self.platform);
        let written = tokio::task::spawn_blocking({
            let snapshot = snapshot.clone();
            move || platform.write_clipboard(&snapshot)
        })
        .await;
        match written {
            Ok(Ok(())) => {
                self.last_sent_files = Some(snapshot.hash);
                self.state.write().clipboard_events += 1;
                let platform = Arc::clone(&self.platform);
                let absolute = absolute.clone();
                let _ = tokio::task::spawn_blocking(move || platform.reveal_files(&absolute)).await;
            }
            Ok(Err(error)) => {
                failed = true;
                detail =
                    format!("the drop target refused the files and the clipboard failed: {error}");
            }
            Err(error) => {
                failed = true;
                detail = format!("the drop clipboard task failed: {error}");
            }
        }
        {
            let mut state = self.state.write();
            if failed {
                state.set_error(detail);
            } else {
                state.set_status(detail);
            }
        }
        self.mark_drag_done();
    }

    /// Show a brief "done" state, then clear the drag card unless a new drag
    /// has already started.
    fn mark_drag_done(&self) {
        {
            let mut state = self.state.write();
            if let Some(drag) = state.drag.as_mut() {
                drag.active = false;
                drag.phase = "done";
            }
        }
        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let mut guard = state.write();
            if guard
                .drag
                .as_ref()
                .map(|drag| drag.phase == "done")
                .unwrap_or(false)
            {
                guard.drag = None;
            }
        });
    }

    async fn on_file_offer(&mut self, offer: FileOffer) -> Result<()> {
        if !self.config.files.enabled || !self.config.files.auto_accept {
            self.session
                .send_message(&Message::FileReject {
                    transfer_id: offer.transfer_id,
                    reason: "file receiving is disabled".to_string(),
                })
                .await?;
            return Ok(());
        }
        if self.incoming.is_some() {
            self.session
                .send_message(&Message::FileReject {
                    transfer_id: offer.transfer_id,
                    reason: "another transfer is already active".to_string(),
                })
                .await?;
            return Ok(());
        }
        let limits = TransferLimits {
            max_files: self.config.files.max_files,
            max_total_bytes: self.config.files.max_total_bytes,
        };
        let paths_for_new = self.paths.clone();
        let config_for_new = self.config.clone();
        let config_path_for_new = self.config_path.clone();
        let peer_name = self.peer_name.clone();
        let offer_for_new = offer.clone();
        let created = tokio::task::spawn_blocking(move || {
            let base =
                crate::live_download_dir(&config_path_for_new, &paths_for_new, &config_for_new);
            IncomingTransfer::new(&offer_for_new, &base, &peer_name, limits)
        })
        .await;
        match created {
            Ok(Ok(incoming)) => {
                self.state.write().upsert_transfer(TransferInfo {
                    id: offer.transfer_id,
                    direction: "receive",
                    files: offer.files.len(),
                    total_bytes: offer.total_bytes,
                    transferred: 0,
                    status: "active",
                    detail: "приём…".to_string(),
                });
                self.incoming = Some(Arc::new(Mutex::new(incoming)));
                self.session
                    .send_message(&Message::FileAccept {
                        transfer_id: offer.transfer_id,
                    })
                    .await?;
            }
            Ok(Err(error)) => {
                self.state.write().set_error(error.clone());
                self.session
                    .send_message(&Message::FileReject {
                        transfer_id: offer.transfer_id,
                        reason: error,
                    })
                    .await?;
            }
            Err(error) => {
                let error = format!("transfer directory task failed: {error}");
                self.state.write().set_error(error.clone());
                self.session
                    .send_message(&Message::FileReject {
                        transfer_id: offer.transfer_id,
                        reason: error,
                    })
                    .await?;
            }
        }
        Ok(())
    }

    async fn start_files_clipboard(&mut self, snapshot: ClipboardSnapshot) -> Result<()> {
        if !self.config.clipboard.files || !self.config.files.enabled {
            return Ok(());
        }
        if self.last_sent_files == Some(snapshot.hash) {
            return Ok(());
        }
        let text = match std::str::from_utf8(&snapshot.data) {
            Ok(text) => text,
            Err(_) => return Ok(()),
        };
        let paths: Vec<PathBuf> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.exists())
            .collect();
        if paths.is_empty() {
            return Ok(());
        }
        let Some(permit) = self.try_send_slot() else {
            return Ok(());
        };
        self.last_sent_files = Some(snapshot.hash);

        let transfer_id = self.next_transfer_id;
        self.next_transfer_id = self.next_transfer_id.wrapping_add(1);
        self.state.write().upsert_transfer(TransferInfo {
            id: transfer_id,
            direction: "send",
            files: paths.len(),
            total_bytes: 0,
            transferred: 0,
            status: "pending",
            detail: "буфер обмена: файлы".to_string(),
        });
        let limits = TransferLimits {
            max_files: self.config.files.max_files,
            max_total_bytes: self.config.files.max_total_bytes,
        };
        let out = self.out_tx.clone();
        let state = Arc::clone(&self.state);
        let accepts = Arc::clone(&self.accepts);
        let results = Arc::clone(&self.results);
        tokio::spawn(async move {
            let _permit = permit;
            let collected =
                tokio::task::spawn_blocking(move || collect_files(&paths, limits)).await;
            match collected {
                Ok(Ok((files, absolute))) => {
                    if let Err(error) = send_files(
                        out,
                        Arc::clone(&state),
                        accepts,
                        results,
                        transfer_id,
                        files,
                        absolute,
                        true,
                        None,
                    )
                    .await
                    {
                        state.write().set_error(error.clone());
                        mark_send_failed(&state, transfer_id, &error);
                    }
                }
                Ok(Err(error)) => {
                    state.write().set_error(error.clone());
                    mark_send_failed(&state, transfer_id, &error);
                }
                Err(error) => {
                    state
                        .write()
                        .set_error(format!("file clipboard collection failed: {error}"));
                }
            }
        });
        Ok(())
    }

    async fn on_command(&mut self, command: ControlCommand) -> Result<()> {
        match command {
            ControlCommand::Disconnect => {
                debug!("session ended by the user");
                self.end_remote(false).await;
                self.stop = true;
                self.state
                    .write()
                    .fail_active_transfers("соединение закрыто пользователем; передача прервана");
            }
            ControlCommand::SetLayout(_) => {
                // The primary owns the side and will send a fresh Layout.
            }
            ControlCommand::ReleaseCapture => self.release_remote().await,
            ControlCommand::SendFiles(paths) => {
                let Some(permit) = self.try_send_slot() else {
                    return Ok(());
                };
                let transfer_id = self.next_transfer_id;
                self.next_transfer_id = self.next_transfer_id.wrapping_add(1);
                self.state.write().upsert_transfer(TransferInfo {
                    id: transfer_id,
                    direction: "send",
                    files: 0,
                    total_bytes: 0,
                    transferred: 0,
                    status: "pending",
                    detail: "collecting files".to_string(),
                });
                let limits = TransferLimits {
                    max_files: self.config.files.max_files,
                    max_total_bytes: self.config.files.max_total_bytes,
                };
                let out = self.out_tx.clone();
                let state = Arc::clone(&self.state);
                let accepts = Arc::clone(&self.accepts);
                let results = Arc::clone(&self.results);
                tokio::spawn(async move {
                    let _permit = permit;
                    let collected =
                        tokio::task::spawn_blocking(move || collect_files(&paths, limits)).await;
                    match collected {
                        Ok(Ok((files, absolute))) => {
                            if let Err(error) = send_files(
                                out,
                                Arc::clone(&state),
                                accepts,
                                results,
                                transfer_id,
                                files,
                                absolute,
                                false,
                                None,
                            )
                            .await
                            {
                                state.write().set_error(error.clone());
                                mark_send_failed(&state, transfer_id, &error);
                            }
                        }
                        Ok(Err(error)) => {
                            state.write().set_error(error.clone());
                            mark_send_failed(&state, transfer_id, &error);
                        }
                        Err(error) => {
                            state
                                .write()
                                .set_error(format!("file collection failed: {error}"));
                        }
                    }
                });
            }
        }
        Ok(())
    }

    async fn cleanup(&mut self) {
        self.end_remote(false).await;
        self.drag = None;
        self.state.write().drag = None;
        let _ = self.platform.hide_drop_overlay();
        let _ = self.platform.release_all();
        let _ = self
            .session
            .send_message(&Message::Bye {
                reason: "session ended".to_string(),
            })
            .await;
        if let Some(incoming) = self.incoming.take() {
            let _ = tokio::task::spawn_blocking(move || abort_incoming(incoming)).await;
        }
        // Cancels any detached send still waiting for a verdict.
        self.accepts.lock().clear();
        // Wakes a sender waiting for `FileResult`: the session is gone, so the
        // files were never confirmed.
        self.results.lock().clear();
    }
}

impl Drop for SecondarySession {
    fn drop(&mut self) {
        // This runs on normal exit, protocol errors, task abort and runtime
        // shutdown. Never leave local input suppressed or the cursor hidden.
        self.platform.set_suppressed(false);
        let _ = self.platform.set_cursor_hidden(false);
        let _ = self.platform.clip_cursor(None);
        let _ = self.platform.hide_drop_overlay();
        if let Some(incoming) = self.incoming.take() {
            // Drop cannot await; the transfer root only holds partial files.
            abort_incoming(incoming);
        }
        self.accepts.lock().clear();
        self.results.lock().clear();
    }
}

/// Abort an incoming transfer, taking the inner value when it is uniquely held.
fn abort_incoming(incoming: Arc<Mutex<IncomingTransfer>>) {
    match Arc::try_unwrap(incoming) {
        Ok(mutex) => mutex.into_inner().abort(),
        // A chunk write is still in flight; its own Drop removes `.part` files.
        Err(shared) => drop(shared),
    }
}

/// Ask a primary to approve this machine without a one-time code.
///
/// The fingerprint is sent to the primary and the human there compares it with
/// `tandem fingerprint`. When the caller already has a fingerprint the user
/// confirmed, `expected` pins the TLS certificate: a mismatching server is
/// refused before the `PairRequest` is sent.
async fn request_approval(
    config: &Config,
    device: &DeviceIdentity,
    host: &str,
    port: u16,
    expected: Option<[u8; 32]>,
) -> std::result::Result<TrustedPeer, RequestError> {
    let tcp = tokio::time::timeout(
        Duration::from_millis(config.network.connect_timeout_ms),
        TcpStream::connect((host, port)),
    )
    .await
    .map_err(|_| {
        RequestError::Failed(Failure::english(
            "tcp_connect_timeout",
            "TCP connect timed out",
        ))
    })?
    .map_err(|error| {
        RequestError::Failed(Failure::english(
            "tcp_connect_failed",
            describe_io("TCP connect", &error),
        ))
    })?;
    tcp.set_nodelay(true).ok();

    let pinned = PinnedClient::new(expected);
    let connector = TlsConnector::from(pinned.config());
    let server_name = "tandem.local".try_into().map_err(|_| {
        RequestError::Failed(Failure::english(
            "tls_server_name_invalid",
            "invalid TLS server name",
        ))
    })?;
    let tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, connector.connect(server_name, tcp))
        .await
        .map_err(|_| {
            RequestError::Failed(Failure::english(
                "tls_handshake_timeout",
                "TLS handshake timed out",
            ))
        })?
        .map_err(|error| {
            if pinned.identity_mismatch() {
                RequestError::Failed(Failure::caused(
                    "server_fingerprint_mismatch",
                    "server fingerprint does not match the confirmed value",
                    "отпечаток сервера не совпадает с подтверждённым значением",
                ))
            } else {
                RequestError::Failed(Failure::english(
                    "tls_handshake_failed",
                    format!("TLS handshake failed: {error}"),
                ))
            }
        })?;
    let observed = pinned.seen_fingerprint().ok_or_else(|| {
        RequestError::Failed(Failure::english(
            "server_certificate_missing",
            "server did not present a certificate",
        ))
    })?;

    let mut session = Session::new(tls);
    let ack = hello_exchange(&mut session, config, device)
        .await
        .map_err(|error| match error {
            HandshakeError::Fatal(message) | HandshakeError::Retry(message) => {
                RequestError::Failed(failure_from_text("pairing_handshake_failed", message))
            }
        })?;
    // `HelloAck` names the machine we dialled. If that is this installation the
    // user typed our own address: no `PairRequest` may be sent (the primary
    // would show a request to itself) and no token may be issued or saved.
    // Without this check `connect {host, port}` with no `device_id` could pair
    // a machine with itself, because the id is only known after the hello.
    if ack.device_id == device.id {
        return Err(RequestError::Failed(Failure::english(
            "self_connect",
            "cannot connect to this device",
        )));
    }
    if parse_fingerprint(&ack.server_fingerprint) != Some(observed) {
        return Err(RequestError::Failed(Failure::caused(
            "server_fingerprint_mismatch",
            "server fingerprint does not match its TLS certificate",
            "главный компьютер сообщил отпечаток, не совпадающий с TLS-сертификатом",
        )));
    }

    let fingerprint = tandem_net::fingerprint_hex(&observed);
    session
        .send_message(&Message::PairRequest {
            device_id: device.id.clone(),
            device_name: config.device_name.clone(),
            fingerprint: fingerprint.clone(),
        })
        .await
        .map_err(|error| {
            RequestError::Failed(Failure::english(
                "pairing_request_failed",
                error.to_string(),
            ))
        })?;

    let decision = match tokio::time::timeout(APPROVAL_TIMEOUT, session.recv_message()).await {
        Ok(Ok(Message::PairDecision {
            accepted,
            token,
            reason,
        })) => (accepted, token, reason),
        Ok(Ok(Message::Error { code, .. })) => {
            // The peer's `message` is English protocol text and stays out of
            // the log and the GUI; the user gets a Russian explanation of the
            // code, and the code itself is the English log detail.
            return Err(RequestError::Failed(Failure::caused(
                "pairing_rejected",
                format!("{code:?}"),
                format!(
                    "главный компьютер отклонил запрос: {}",
                    error_code_user(code)
                ),
            )));
        }
        Ok(Ok(other)) => {
            return Err(RequestError::Failed(Failure::english(
                "pairing_unexpected_message",
                format!("expected PairDecision, got {}", other.name()),
            )))
        }
        Ok(Err(error)) => {
            return Err(RequestError::Failed(Failure::english(
                "pairing_read_failed",
                error.to_string(),
            )))
        }
        Err(_) => {
            return Err(RequestError::Denied {
                code: "pairing_approval_timeout",
                reason: "не дождались подтверждения на главном компьютере".to_string(),
            })
        }
    };
    if !decision.0 {
        return Err(RequestError::Denied {
            code: "pairing_denied",
            reason: decision
                .2
                .unwrap_or_else(|| "причина не указана".to_string()),
        });
    }
    let token = decision.1.ok_or_else(|| {
        RequestError::Failed(Failure::english(
            "pairing_token_missing",
            "primary did not issue a token",
        ))
    })?;
    // Approval succeeded and the token is about to be persisted by the caller;
    // say goodbye and half-close. A failure here must not turn a successful
    // approval into a retry.
    if let Err(error) = session
        .send_message(&Message::Bye {
            reason: "pairing complete".to_string(),
        })
        .await
    {
        debug!(%error, "approval finished, but the primary did not take the Bye");
    }
    let _ = session.shutdown().await;
    Ok(TrustedPeer {
        device_id: ack.device_id,
        name: ack.device_name,
        host: host.to_string(),
        port,
        token,
        fingerprint,
        last_seen_ms: now_ms(),
    })
}

/// Ask for approval and persist the resulting token.
///
/// Returns `(primary name, pinned fingerprint)`. Used by `tandem pair --request`.
pub async fn pair_request(
    config: &Config,
    paths: &Paths,
    host: &str,
    port: u16,
) -> Result<(String, String)> {
    pair_request_pinned(config, paths, host, port, None).await
}

/// Like [`pair_request`], but pins the certificate to a fingerprint the user
/// already confirmed out of band.
pub async fn pair_request_pinned(
    config: &Config,
    paths: &Paths,
    host: &str,
    port: u16,
    expected: Option<[u8; 32]>,
) -> Result<(String, String)> {
    let device = DeviceIdentity::load_or_create(paths, config.device_name.clone())
        .context("loading device identity")?;
    let peer = request_approval(config, &device, host, port, expected)
        .await
        .map_err(|error| match error {
            RequestError::Denied { reason, .. } => anyhow!("pairing was not approved: {reason}"),
            // The CLI prints what the user would see in the app.
            RequestError::Failed(failure) => anyhow!("{}", failure.user),
        })?;
    let name = peer.name.clone();
    let fingerprint = peer.fingerprint.clone();
    let mut store = TrustedStore::load(paths).map_err(|e| anyhow!(e))?;
    store.upsert(peer.clone());
    store.set_last_used(&peer.device_id);
    store.save().context("cannot save trusted peers")?;
    Ok((name, fingerprint))
}

/// Ask the primary at `host:port` for access without knowing its device id.
///
/// This is the `connect {host, port}` control request: this install sends its
/// own `device_id` in `Hello` and a `PairRequest`, the human on the primary
/// approves, and the issued token is remembered in `credentials` (memory first,
/// then disk) so the reconnect loop can dial the new trusted peer.
///
/// The server is identified only by its certificate during the hello, so a
/// `HelloAck` naming this installation is refused as a self-connect *before*
/// a `PairRequest` is sent: nothing is written and no token is issued.
///
/// `device` is the identity the daemon loaded at start-up. Re-reading
/// `identity/device.json` here would (a) put file I/O on an async worker and
/// (b) risk advertising a different id than the reconnect loop, which is the
/// identity the primary just approved.
///
/// `expected` is the certificate fingerprint the user confirmed in the app; the
/// TLS handshake fails before a `PairRequest` when it does not match.
///
/// Errors are user-facing (the control API puts them into `state.last_error`);
/// the log gets a fixed English line instead, never peer text.
pub async fn request_access(
    config: &Config,
    device: &DeviceIdentity,
    credentials: &Arc<Mutex<TrustedStore>>,
    host: &str,
    port: u16,
    expected: Option<[u8; 32]>,
) -> Result<TrustedPeer> {
    let peer = request_approval(config, device, host, port, expected)
        .await
        .map_err(|error| match error {
            RequestError::Denied { reason, .. } => {
                anyhow!("сопряжение не подтверждено: {reason}")
            }
            RequestError::Failed(failure) => anyhow!("{}", failure.user),
        })?;
    remember_in_store(credentials, peer.clone());
    Ok(peer)
}

/// A connected, not-yet-authenticated pairing attempt.
///
/// This exists so the user can compare the server fingerprint with
/// `tandem fingerprint` on the primary **before** the one-time code is sent.
pub struct PairProbe {
    session: Session<TlsStream<TcpStream>>,
    fingerprint: [u8; 32],
    server_name: String,
    server_id: String,
    pairing_required: bool,
}

impl PairProbe {
    /// `SHA256:<hex>` of the certificate presented by the server.
    pub fn fingerprint(&self) -> String {
        tandem_net::fingerprint_hex(&self.fingerprint)
    }

    /// Whether the primary says a pairing credential is needed.
    pub fn pairing_required(&self) -> bool {
        self.pairing_required
    }

    /// Friendly name advertised by the server.
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Send the pairing code, persist the issued token and return
    /// `(server_name, fingerprint)`.
    pub async fn confirm(
        mut self,
        paths: &Paths,
        host: &str,
        port: u16,
        code: &str,
    ) -> Result<(String, String)> {
        self.session
            .send_message(&Message::Authenticate {
                credential: tandem_proto::message::Credential::PairCode(code.to_string()),
            })
            .await?;
        let (ok, token, reason, code) =
            match recv_with_timeout(&mut self.session, HANDSHAKE_TIMEOUT).await? {
                Message::AuthResult {
                    ok,
                    token,
                    reason,
                    code,
                } => (ok, token, reason, code),
                // A one-time code cannot be retried blindly: surface the
                // server's code and text, not "expected AuthResult, got Error".
                Message::Error { code, message } => {
                    bail!("pairing refused by the server ({code:?}): {message}")
                }
                other => bail!("expected AuthResult, got {}", other.name()),
            };
        if !ok {
            bail!(
                "pairing rejected ({code:?}): {}",
                reason.unwrap_or_else(|| "unknown reason".to_string())
            );
        }
        let token = token.ok_or_else(|| anyhow!("server did not issue a token"))?;
        let fingerprint = tandem_net::fingerprint_hex(&self.fingerprint);
        let peer = TrustedPeer {
            device_id: self.server_id.clone(),
            name: self.server_name.clone(),
            host: host.to_string(),
            port,
            token,
            fingerprint: fingerprint.clone(),
            last_seen_ms: now_ms(),
        };
        let mut store = TrustedStore::load(paths).map_err(|e| anyhow!(e))?;
        store.upsert(peer.clone());
        store.set_last_used(&peer.device_id);
        store.save()?;
        // The token is on disk; a polite close is part of success. The primary
        // may keep talking, which is not an error here.
        if let Err(error) = self
            .session
            .send_message(&Message::Bye {
                reason: "pairing complete".to_string(),
            })
            .await
        {
            debug!(%error, "pairing finished, but the primary did not take the Bye");
        }
        let _ = self.session.shutdown().await;
        Ok((self.server_name, fingerprint))
    }
}

/// Connect and perform the TLS/hello phase without sending the pairing code.
pub async fn pair_probe(
    config: &Config,
    paths: &Paths,
    host: &str,
    port: u16,
) -> Result<PairProbe> {
    let tcp = tokio::time::timeout(
        Duration::from_millis(config.network.connect_timeout_ms),
        TcpStream::connect((host, port)),
    )
    .await
    .map_err(|_| anyhow!("TCP connect timed out"))?
    .map_err(|error| anyhow!("{}", describe_io("TCP connect", &error)))?;
    tcp.set_nodelay(true).ok();

    let pinned = PinnedClient::new(None);
    let connector = TlsConnector::from(pinned.config());
    let name = "tandem.local"
        .try_into()
        .map_err(|_| anyhow!("invalid server name"))?;
    let tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, connector.connect(name, tcp))
        .await
        .map_err(|_| anyhow!("TLS handshake timed out"))?
        .map_err(|error| anyhow!("TLS handshake failed: {error}"))?;
    let observed = pinned
        .seen_fingerprint()
        .ok_or_else(|| anyhow!("server did not present a certificate"))?;

    let mut session = Session::new(tls);
    let device = DeviceIdentity::load_or_create(paths, config.device_name.clone())?;
    let ack = hello_exchange(&mut session, config, &device)
        .await
        .map_err(anyhow::Error::from)?;
    if parse_fingerprint(&ack.server_fingerprint) != Some(observed) {
        bail!("server fingerprint does not match its TLS certificate");
    }

    Ok(PairProbe {
        session,
        fingerprint: observed,
        server_name: ack.device_name,
        server_id: ack.device_id,
        pairing_required: ack.pairing_required,
    })
}

/// Pair with a one-time code, but only after checking that the server's
/// certificate matches a fingerprint the user already confirmed.
///
/// This is the safe in-app code path: it never sends the code to an unpinned
/// server.
pub async fn pair_code_pinned(
    config: &Config,
    paths: &Paths,
    host: &str,
    port: u16,
    code: &str,
    expected_fingerprint: &str,
) -> Result<(String, String)> {
    let probe = pair_probe(config, paths, host, port).await?;
    let seen = probe.fingerprint();
    let expected = expected_fingerprint.trim();
    if !seen.eq_ignore_ascii_case(expected) {
        bail!("server fingerprint does not match the confirmed value");
    }
    probe.confirm(paths, host, port, code).await
}

/// Perform a one-shot pairing with a code and persist credentials.
///
/// Prefer [`pair_probe`] + [`PairProbe::confirm`] in interactive tools so the
/// certificate fingerprint is checked before the code leaves the machine.
pub async fn pair_once(
    config: &Config,
    paths: &Paths,
    host: &str,
    port: u16,
    code: &str,
) -> Result<(String, String)> {
    let probe = pair_probe(config, paths, host, port).await?;
    probe.confirm(paths, host, port, code).await
}

async fn recv_with_timeout<S>(session: &mut Session<S>, timeout: Duration) -> Result<Message>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let message = tokio::time::timeout(timeout, session.recv_message_or_report())
        .await
        .map_err(|_| anyhow!("handshake timed out"))??;
    Ok(message)
}

fn random_nonce() -> Vec<u8> {
    use rand::RngCore;
    let mut nonce = vec![0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    nonce
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    match shutdown.changed().await {
        Ok(()) => *shutdown.borrow(),
        Err(_) => true,
    }
}

/// Whether a local key event is the "get my keyboard back" escape.
///
/// Only the press counts, and only the configured key: the release half and
/// every other key still belong to whatever the remote screen is doing.
fn is_local_escape(
    hotkey: HotkeyKey,
    scancode: u16,
    extended: bool,
    up: bool,
    captured: bool,
) -> bool {
    captured && !up && scancode == hotkey.scancode && extended == hotkey.extended
}

/// Distance from `point` to the inside of `edge`.
fn distance_from_edge(point: Point, bounds: Rect, edge: Edge) -> i32 {
    match edge {
        Edge::Left => point.x - bounds.left(),
        Edge::Right => bounds.right_inclusive() - point.x,
        Edge::Top => point.y - bounds.top(),
        Edge::Bottom => bounds.bottom_inclusive() - point.y,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_point_is_at_zero_distance() {
        let bounds = Rect::new(0, 0, 1920, 1080);
        assert_eq!(
            distance_from_edge(Point::new(0, 500), bounds, Edge::Left),
            0
        );
        assert_eq!(
            distance_from_edge(Point::new(1919, 500), bounds, Edge::Right),
            0
        );
        assert!(distance_from_edge(Point::new(20, 500), bounds, Edge::Left) > 12);
        assert!(distance_from_edge(Point::new(1900, 500), bounds, Edge::Right) > 12);
    }

    fn trusted(host: &str, fingerprint: [u8; 32]) -> TrustedPeer {
        TrustedPeer {
            device_id: "device-1".to_string(),
            name: "PRIMARY".to_string(),
            host: host.to_string(),
            port: 24_800,
            token: "ab".repeat(32),
            fingerprint: tandem_net::fingerprint_hex(&fingerprint),
            last_seen_ms: 0,
        }
    }

    fn announced(host: &str, fingerprint: [u8; 32]) -> DiscoveredPeer {
        DiscoveredPeer {
            device_id: "device-1".to_string(),
            name: "PRIMARY".to_string(),
            role: "primary".to_string(),
            host: host.to_string(),
            port: 24_800,
            fingerprint: tandem_net::fingerprint_hex(&fingerprint),
            version: "0.2.0".to_string(),
            last_seen_ms: 1,
            trusted: true,
            pairing_open: false,
        }
    }

    #[test]
    fn spoofed_discovery_cannot_replace_the_pinned_endpoint() {
        let pinned = [0x11u8; 32];
        let peer = trusted("192.168.1.10", pinned);

        // An announcement from another certificate must not redirect the
        // client: otherwise the pin mismatch would look like a re-pair and the
        // loop would pause for good.
        let spoof = announced("10.0.0.66", [0x22u8; 32]);
        assert!(discovery_endpoint(std::slice::from_ref(&spoof), &peer).is_none());
        let target =
            Target::stored(peer.clone()).with_discovery(discovery_endpoint(&[spoof], &peer));
        assert_eq!(target.peer.host, "192.168.1.10");
        assert!(target.discovered.is_none());

        // A genuine announcement carries the pinned fingerprint and is used,
        // e.g. after a DHCP change.
        let moved = announced("192.168.1.20", pinned);
        let target =
            Target::stored(peer.clone()).with_discovery(discovery_endpoint(&[moved], &peer));
        assert_eq!(target.peer.host, "192.168.1.20");
        assert!(target.discovered.is_some());
    }

    #[test]
    fn return_gate_waits_for_the_button_release() {
        let mut gate = ReturnGate::default();
        gate.enter();
        gate.armed = true;

        // A drag must not hand the screen back mid-gesture.
        gate.button(MouseButton::Left, true);
        assert!(!gate.allows_return());
        // Releasing on the edge (dropped window) re-arms only after moving
        // away again.
        gate.button(MouseButton::Left, false);
        assert!(!gate.allows_return());
        gate.armed = true;
        assert!(gate.allows_return());

        // Two buttons: the gate opens only after the last release, and then
        // still requires a re-arm.
        gate.button(MouseButton::Left, true);
        gate.button(MouseButton::Right, true);
        gate.button(MouseButton::Left, false);
        assert!(!gate.allows_return());
        gate.button(MouseButton::Right, false);
        assert!(!gate.allows_return());

        // `ReleaseAll` from the primary forgets held buttons; the arm flag is
        // whatever the movement logic decided.
        gate.armed = true;
        gate.button(MouseButton::Left, true);
        gate.release_all();
        assert!(gate.allows_return());

        // A new remote session starts disarmed.
        gate.enter();
        assert!(!gate.allows_return());
    }

    #[test]
    fn a_blocked_notice_does_not_hide_a_real_error() {
        // A free slot, or the same notice, may show the boundary.
        assert!(blocked_notice_may_take_error(None));
        assert!(blocked_notice_may_take_error(Some(INJECT_BLOCKED_ERROR)));
        // A failing transfer or a backend error is more actionable and must
        // survive the next blocked sample.
        assert!(!blocked_notice_may_take_error(Some(
            "transfer interrupted: no data for 30 s"
        )));
        assert!(!blocked_notice_may_take_error(Some(
            "cannot write C:\\Users\\me\\file.bin"
        )));
    }

    #[test]
    fn the_configured_hotkey_escapes_remote_control() {
        let scroll_lock = HotkeyKey::SCROLL_LOCK;
        assert!(is_local_escape(scroll_lock, 0x46, false, false, true));
        assert!(
            !is_local_escape(scroll_lock, 0x46, false, true, true),
            "key-up is not an escape"
        );
        assert!(
            !is_local_escape(scroll_lock, 0x46, false, false, false),
            "nothing to escape when the peer does not control us"
        );
        assert!(
            !is_local_escape(scroll_lock, 0x1E, false, false, true),
            "other keys belong to the remote screen"
        );

        // Pause (E1 45) and NumLock (E0 45) share a scan code: the configured
        // key must match the extended flag too, or one key would fire for the
        // other.
        let pause = HotkeyKey::PAUSE;
        assert!(is_local_escape(pause, 0x45, false, false, true));
        assert!(!is_local_escape(pause, 0x45, true, false, true));
        assert!(
            !is_local_escape(HotkeyKey::SCROLL_LOCK, 0x45, false, false, true),
            "ScrollLock must not act as the Pause hotkey"
        );
    }

    #[test]
    fn backoff_escalates_only_for_short_sessions() {
        assert_eq!(next_backoff(MIN_BACKOFF, STABLE_SESSION), MIN_BACKOFF);
        assert_eq!(
            next_backoff(MIN_BACKOFF, Duration::from_millis(50)),
            MIN_BACKOFF * 2
        );
        // Several flaps keep escalating...
        let mut backoff = MIN_BACKOFF;
        for _ in 0..10 {
            backoff = next_backoff(backoff, Duration::from_millis(10));
        }
        assert_eq!(backoff, MAX_BACKOFF);
        // ...and a stable session resets it.
        assert_eq!(next_backoff(backoff, Duration::from_secs(60)), MIN_BACKOFF);
    }

    #[test]
    fn a_long_session_resets_the_backoff_after_a_failure() {
        // A session that ran for ten minutes and then failed is not a flapping
        // peer: `Outcome::Retry` must start again from the minimum delay
        // instead of leaving the loop at the 15 s ceiling.
        let ten_minutes = Duration::from_secs(10 * 60);
        assert_eq!(retry_delay(MAX_BACKOFF, ten_minutes), MIN_BACKOFF);
        assert_eq!(escalated_backoff(MAX_BACKOFF, ten_minutes), MIN_BACKOFF);
        // A short-lived attempt keeps the old escalation (plus jitter).
        assert_eq!(
            retry_delay(MAX_BACKOFF, Duration::from_secs(1)),
            MAX_BACKOFF
        );
        let escalated = escalated_backoff(MIN_BACKOFF, Duration::from_millis(50));
        assert!(
            escalated >= MIN_BACKOFF * 2
                && escalated <= MIN_BACKOFF * 2 + Duration::from_millis(250),
            "unexpected escalation: {escalated:?}"
        );
    }

    #[test]
    fn connect_request_uses_the_typed_address() {
        let pinned = [0x11u8; 32];
        // A discovery announcement and a stored endpoint exist, but the user
        // typed an address: the typed one wins (that is how a peer on another
        // subnet is reached).
        let seen = announced("192.168.1.50", pinned);
        let stored = Some(("192.168.1.10", 24_800));
        let resolved = resolve_connect_target(
            "device-1",
            "self",
            Some(("10.0.0.7", 24_800)),
            stored,
            &[seen],
            "127.0.0.1",
            24_800,
        )
        .expect("a typed address always resolves");
        assert_eq!(resolved.host, "10.0.0.7");
        assert_eq!(resolved.port, 24_800);
        assert_eq!(resolved.source, EndpointSource::Requested);
    }

    #[test]
    fn connect_request_uses_discovery_when_no_address_is_typed() {
        let seen = announced("192.168.1.50", [0x11u8; 32]);
        let resolved =
            resolve_connect_target("device-1", "self", None, None, &[seen], "127.0.0.1", 24_800)
                .expect("annotation resolves");
        assert_eq!(resolved.host, "192.168.1.50");
        assert_eq!(resolved.source, EndpointSource::Discovery);
    }

    #[test]
    fn connect_request_prefers_the_stored_endpoint() {
        // A trusted record answers without discovery or config: the stored
        // endpoint is what the previous session used.
        let seen = announced("192.168.1.50", [0x11u8; 32]);
        let resolved = resolve_connect_target(
            "device-1",
            "self",
            None,
            Some(("192.168.1.10", 24_800)),
            &[seen],
            "127.0.0.1",
            24_800,
        )
        .expect("a stored endpoint resolves");
        assert_eq!(resolved.host, "192.168.1.10");
        assert_eq!(resolved.source, EndpointSource::Stored);
    }

    #[test]
    fn connect_request_falls_back_to_the_configured_address() {
        // The fallback is what used to dial 127.0.0.1 by accident; it still
        // exists for manual setups, but the caller must warn about it.
        let resolved =
            resolve_connect_target("device-1", "self", None, None, &[], "10.1.2.3", 24_801)
                .expect("config fallback resolves");
        assert_eq!(resolved.host, "10.1.2.3");
        assert_eq!(resolved.port, 24_801);
        assert_eq!(resolved.source, EndpointSource::Config);

        // No discovery, no config: nothing to dial.
        let error = resolve_connect_target("device-1", "self", None, None, &[], "", 0).unwrap_err();
        assert_eq!(error.code, "device_not_found");
        assert!(error.user.contains("не найдено"), "{}", error.user);
    }

    #[test]
    fn a_trusted_peer_without_an_endpoint_stays_idle() {
        // A stored token with no address and no announcement used to dial the
        // configured host with an empty peer host: a retry loop that could never
        // succeed. It must wait for discovery or a typed address instead.
        let mut peer = trusted("", [0x11u8; 32]);
        peer.port = 0;
        let endpoint = ResolvedEndpoint {
            host: "10.1.2.3".to_string(),
            port: 24_801,
            source: EndpointSource::Config,
        };
        match trusted_target(peer, endpoint, &[]) {
            Err(Outcome::Idle) => {}
            _ => panic!("a trusted peer with no known endpoint must stay idle"),
        }
    }

    #[test]
    fn connect_request_refuses_this_device() {
        let error = resolve_connect_target("self", "self", None, None, &[], "127.0.0.1", 24_800)
            .expect_err("connecting to ourselves must be refused");
        assert_eq!(error.code, "self_connect");
        assert_eq!(error.user, "cannot connect to this device");
        // An address does not make it valid either, even with a stored record.
        let error = resolve_connect_target(
            "self",
            "self",
            Some(("127.0.0.1", 24_800)),
            Some(("192.168.1.10", 24_800)),
            &[],
            "127.0.0.1",
            24_800,
        )
        .expect_err("an address must not bypass the self check");
        assert_eq!(error.code, "self_connect");
    }

    #[test]
    fn connect_request_validates_the_address() {
        let empty = resolve_connect_target("d", "self", Some(("  ", 24_800)), None, &[], "", 0)
            .expect_err("an empty host must be rejected");
        assert_eq!(empty.code, "host_empty");
        let zero = resolve_connect_target("d", "self", Some(("10.0.0.7", 0)), None, &[], "", 0)
            .expect_err("port 0 must be rejected");
        assert_eq!(zero.code, "port_invalid");
        // A discovered secondary is not a connectable target.
        let mut peer = announced("192.168.1.50", [0x11u8; 32]);
        peer.role = "secondary".to_string();
        let wrong_role = resolve_connect_target("device-1", "self", None, None, &[peer], "", 0)
            .expect_err("a secondary must not accept connections");
        assert_eq!(wrong_role.code, "peer_role_invalid");
        assert!(wrong_role.user.contains("не может принимать"));
    }

    #[test]
    fn explicit_address_is_validated_for_a_trusted_peer() {
        // `store.get` yields the stored endpoint; an explicit address must
        // still pass the same checks as for an unknown device, or the control
        // API would reject a request that the loop then happily dials.
        let stored = Some(("192.168.1.10", 24_800));
        let empty_host =
            resolve_connect_target("device-1", "self", Some(("", 24_800)), stored, &[], "", 0)
                .expect_err("an empty host must be refused for a trusted peer");
        assert_eq!(empty_host.code, "host_empty");
        let zero_port = resolve_connect_target(
            "device-1",
            "self",
            Some(("10.0.0.7", 0)),
            stored,
            &[],
            "",
            0,
        )
        .expect_err("port 0 must be refused for a trusted peer");
        assert_eq!(zero_port.code, "port_invalid");
        let own_id = resolve_connect_target(
            "self",
            "self",
            Some(("10.0.0.7", 24_800)),
            stored,
            &[],
            "",
            0,
        )
        .expect_err("our own device id must be refused for a trusted peer");
        assert_eq!(own_id.code, "self_connect");
        // The valid case still resolves to the typed address.
        let ok = resolve_connect_target(
            "device-1",
            "self",
            Some(("10.0.0.7", 24_800)),
            stored,
            &[],
            "",
            0,
        )
        .expect("a valid explicit address resolves");
        assert_eq!(ok.host, "10.0.0.7");
        assert_eq!(ok.source, EndpointSource::Requested);
    }

    #[test]
    fn failure_keeps_peer_text_out_of_the_log_form() {
        // The user text is Russian (or peer-supplied); the log form is an
        // English code and never the Russian sentence.
        let failure = Failure::user_only(
            "auth_rejected",
            "аутентификация отклонена: unknown or revoked token",
        );
        assert_eq!(failure.code, "auth_rejected");
        assert!(failure.detail.is_none());
        assert!(failure.code.is_ascii(), "log codes are English ASCII");
        // Locally generated causes stay in the log form.
        let failure = Failure::english("tcp_connect_failed", "TCP connect failed (os error 10054)");
        assert_eq!(
            failure.detail.as_deref(),
            Some("TCP connect failed (os error 10054)")
        );
        // Non-ASCII session text is not echoed as a cause.
        let failure = failure_from_text("session_failed", "фатальная ошибка".to_string());
        assert!(failure.detail.is_none());
        assert_eq!(failure.user, "фатальная ошибка");
        let failure = failure_from_text("session_failed", "peer heartbeat timeout".to_string());
        assert_eq!(failure.detail.as_deref(), Some("peer heartbeat timeout"));
        // ASCII is not enough: a newline or a terminal escape in a peer reason
        // could still forge a log line, so the text is not used as a cause and
        // the user gets the cleaned form.
        let failure = failure_from_text("session_failed", "line1\nline2\r\x1b[31m".to_string());
        assert!(failure.detail.is_none(), "{failure:?}");
        assert_eq!(failure.user, "line1line2[31m");
        let failure =
            failure_from_text("session_failed", "line1\nline2\r\x1b[31mпривет".to_string());
        assert!(failure.detail.is_none(), "{failure:?}");
        assert_eq!(failure.user, "line1line2[31mпривет");
        assert_eq!(failure.code, "session_failed");
    }
}

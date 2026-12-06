//! Primary-side connection handling and capture state machine.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::Mutex;
use tandem_core::clipboard::{ClipboardKind, ClipboardSnapshot};
use tandem_core::config::{parse_hotkey, Config, HotkeyKey};
use tandem_core::device::DeviceIdentity;
use tandem_core::geometry::{
    dpi_for_rect, edge_dpi, edge_hit, edge_hit_bounds, edge_inside, map_coord_scaled,
    map_edge_entry_scaled, validated_bounds, virtual_bounds, Edge, Point, Rect,
};
use tandem_core::paths::Paths;
use tandem_net::{ClientStore, Identity, PairingState, PairingVerdict, Session};
use tandem_platform::{Platform, PlatformEvent};
use tandem_proto::frame::FrameKind;
use tandem_proto::input::{decode_input_events, InputEvent, MouseButton};
use tandem_proto::message::{
    ClipboardOffer, DropTarget, ErrorCode, FileEntry, FileOffer, Hello, HelloAck, Message,
    PROTOCOL_VERSION,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

use crate::approval::{PairReject, PairingQueue, WaitOutcome};
use crate::clipboard_sync::{ClipboardAction, ClipboardSync};
use crate::control::{ControlCommand, ControlSlot};
use crate::credentials::parse_fingerprint;
use crate::state::{
    clean_text, log_text, now_ms, DragState, Heartbeat, HeartbeatStatus, PeerInfo, PendingPairing,
    SharedState, TransferInfo, TRANSFER_SESSION_LOST,
};
use crate::transfer::{
    collect_files, mark_send_failed, pending_accepts, pending_results, send_files,
    IncomingTransfer, OfferVerdict, Outbound, PendingAccepts, PendingResults, TransferLimits,
    MAX_CONCURRENT_SENDS,
};

/// Inward distance the pointer must reach after a hotkey release.
///
/// `stop_capture` parks the pointer a few pixels inside the edge, so a plain
/// band check re-armed immediately and the first pixel of jitter captured
/// again. A deliberate move is tens of pixels; a tremor is one or two.
const HOTKEY_REARM_INSET_PX: u32 = 64;

/// What the app shows when the final release frame could not be delivered.
///
/// The session is closed either way, but this is not a fatal engine or platform
/// failure: local input is already restored.
const RELEASE_TIMEOUT_NOTE: &str =
    "пир перестал читать; сессия закрыта, локальный ввод восстановлен";

const CAPTURE_COOLDOWN: Duration = Duration::from_millis(300);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the peer has after `HelloAck` to send `Authenticate`/`PairRequest`.
///
/// Was 180 s. A silent or crashed client held a handshake slot for three
/// minutes, and sixteen of them denied every legitimate reconnect. Fifteen
/// seconds is far longer than any real handshake on a LAN and still fails fast.
const AUTH_TIMEOUT: Duration = Duration::from_secs(15);
/// Concurrent unauthenticated connections the listener serves at once.
const MAX_HANDSHAKES: usize = 16;
/// Share of [`MAX_HANDSHAKES`] that one peer address may hold.
///
/// Without it a single host (a NAT, a restarting client or a hostile peer) can
/// occupy every slot and lock the real peer out.
const MAX_HANDSHAKES_PER_IP: usize = 4;
/// Pairing requests that may wait for the user's decision at the same time.
///
/// Waiting for a human is not a session: these connections do not take the
/// session slot, only a small bounded share of their own.
pub const MAX_PENDING_PAIR_REQUESTS: usize = 2;
/// How many distinct unknown transfer ids are answered per session.
///
/// Bounds both the memory of the set and the reply traffic a peer can provoke
/// by streaming to an id this side never offered.
pub(crate) const MAX_TRACKED_UNKNOWN_TRANSFERS: usize = 8;
/// Time budget for the final `ReleaseAll`/`CaptureState` write on teardown.
const RELEASE_TIMEOUT: Duration = Duration::from_millis(500);
/// Maximum events encoded into one Input frame.
///
/// Bounds a burst so the writer yields between frames instead of writing a
/// single multi-millisecond frame while the peer is slow.
const MAX_INPUT_EVENTS_PER_FRAME: usize = 128;
/// Platform events the tick may apply before its own housekeeping.
///
/// The tick recovers a dropped cursor sample from `latest_cursor`, which the
/// hook publishes before the event reaches the channel: queued events must be
/// applied first or a press still in the queue is invisible. The bound keeps a
/// continuous pointer stream from starving the heartbeat and clipboard work.
const MAX_EVENTS_PER_TICK: usize = 128;

/// Stage of a primary connection, reported by the single end-of-session line.
#[derive(Debug, Clone, Copy)]
enum Phase {
    Connect,
    Handshake,
    Hello,
    Auth,
    Layout,
    Read,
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

/// Why a pre-authentication connection was refused a handshake slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotRefusal {
    /// Every handshake slot is in use.
    Global,
    /// This peer address already holds its share of the slots.
    PerIp,
}

impl SlotRefusal {
    /// Short English label for the log (`limit = "..."`).
    fn as_str(self) -> &'static str {
        match self {
            SlotRefusal::Global => "global",
            SlotRefusal::PerIp => "per_ip",
        }
    }
}

/// Bounded pool of pre-authentication connections.
///
/// A slot is held only until the peer has authenticated (or its pairing request
/// has been queued for the user), never for the whole session: otherwise one
/// live peer would permanently remove capacity from everyone else and a
/// reconnect after a crash would be refused as "busy".
#[derive(Debug)]
pub struct HandshakeGate {
    /// Total slots; the permit lives in the [`HandshakeSlot`].
    global: Arc<Semaphore>,
    /// Slots currently held per peer address.
    per_ip: Mutex<HashMap<IpAddr, usize>>,
}

impl HandshakeGate {
    /// Create a gate allowing [`MAX_HANDSHAKES`] connections in total and
    /// [`MAX_HANDSHAKES_PER_IP`] from one address.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            global: Arc::new(Semaphore::new(MAX_HANDSHAKES)),
            per_ip: Mutex::new(HashMap::new()),
        })
    }

    /// Reserve a slot for `ip`, or say which limit was hit.
    ///
    /// Never waits: the accept loop must not queue connections it cannot serve
    /// (a backlog turns one slow peer into a timeout for everyone).
    pub fn try_acquire(
        self: &Arc<Self>,
        ip: IpAddr,
    ) -> std::result::Result<HandshakeSlot, SlotRefusal> {
        let permit = match Arc::clone(&self.global).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => return Err(SlotRefusal::Global),
        };
        {
            let mut per_ip = self.per_ip.lock();
            let held = per_ip.entry(ip).or_insert(0);
            if *held >= MAX_HANDSHAKES_PER_IP {
                // `permit` is dropped here, giving the global slot straight back.
                return Err(SlotRefusal::PerIp);
            }
            *held += 1;
        }
        Ok(HandshakeSlot {
            gate: Arc::clone(self),
            ip,
            _permit: permit,
        })
    }
}

/// One held handshake slot.
///
/// Dropping it frees both the global permit and the per-address count; the
/// session must drop it as soon as the peer is authenticated.
#[derive(Debug)]
pub struct HandshakeSlot {
    gate: Arc<HandshakeGate>,
    ip: IpAddr,
    _permit: OwnedSemaphorePermit,
}

impl Drop for HandshakeSlot {
    fn drop(&mut self) {
        let mut per_ip = self.gate.per_ip.lock();
        if let Some(held) = per_ip.get_mut(&self.ip) {
            *held = held.saturating_sub(1);
            if *held == 0 {
                per_ip.remove(&self.ip);
            }
        }
    }
}

/// Logging context for one accepted connection.
///
/// A short random id lets an operator follow a single session through the log;
/// the same struct produces the one and only end-of-session line, so a broken
/// connection cannot be reported twice with different levels.
struct SessionTrace {
    id: String,
    addr: std::net::SocketAddr,
    /// `addr` until the peer introduces itself, then `device (addr)`.
    peer: String,
    phase: Phase,
}

impl SessionTrace {
    fn new(addr: std::net::SocketAddr) -> Self {
        Self {
            id: short_session_id(),
            addr,
            peer: addr.to_string(),
            phase: Phase::Connect,
        }
    }

    fn set_peer(&mut self, name: &str) {
        self.peer = format!("{name} ({})", self.addr);
    }

    fn log_end(&self, result: &Result<()>) {
        match result {
            Ok(()) => info!(
                session = %self.id,
                peer = %self.peer,
                phase = self.phase.as_str(),
                "primary session ended"
            ),
            Err(error) => warn!(
                session = %self.id,
                peer = %self.peer,
                phase = self.phase.as_str(),
                error = %describe_anyhow(error),
                "primary session ended"
            ),
        }
    }
}

/// Eight hex characters from the OS RNG, used as a session correlation id.
fn short_session_id() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 4];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    tandem_core::clipboard::hex(&bytes)
}

/// English, locale-independent rendering of an error for the session log.
///
/// `std::io::Error`'s `Display` is localized by Windows; a UTF-8 log would
/// otherwise contain replacement characters instead of a grep-able reason.
/// Network errors already render in English.
///
/// The result is passed through [`log_text`]: the chain can carry peer-supplied
/// text (`Error`/`Bye` reasons), which may hold newlines or terminal escapes.
/// The readable copy for the user is written to [`crate::state::AppState`] from
/// the session loop, not taken from here.
fn describe_anyhow(error: &anyhow::Error) -> String {
    for cause in error.chain() {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            return log_text(&tandem_net::describe_io("socket I/O", io));
        }
        if let Some(net) = cause.downcast_ref::<tandem_net::NetError>() {
            return log_text(&net.to_string());
        }
    }
    log_text(&error.to_string())
}

/// A queued input item: a coalescable pointer position or an ordered event.
#[derive(Debug)]
enum QueuedInput {
    Mouse(Point),
    Event(InputEvent),
}

/// Input waiting for the writer.
///
/// Mouse motion coalesces into the newest position, but only while no other
/// event has been queued after it, so key/button ordering is preserved. Key and
/// button events are never dropped; only superseded pointer samples are.
#[derive(Debug, Default)]
struct InputQueue {
    items: std::collections::VecDeque<QueuedInput>,
    /// Number of non-mouse items, for an O(1) `has_event`.
    events: usize,
    /// When the oldest queued pointer sample was recorded.
    first_mouse: Option<Instant>,
}

impl InputQueue {
    fn push_mouse(&mut self, point: Point) {
        match self.items.back_mut() {
            Some(QueuedInput::Mouse(previous)) => *previous = point,
            _ => {
                self.items.push_back(QueuedInput::Mouse(point));
                if self.first_mouse.is_none() {
                    self.first_mouse = Some(Instant::now());
                }
            }
        }
    }

    fn push_event(&mut self, event: InputEvent) {
        self.items.push_back(QueuedInput::Event(event));
        self.events += 1;
    }

    fn clear(&mut self) {
        self.items.clear();
        self.events = 0;
        self.first_mouse = None;
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Whether a key/button/wheel event is waiting: those must not wait for the
    /// mouse batching interval.
    fn has_event(&self) -> bool {
        self.events > 0
    }

    /// Whether the queued pointer sample has waited long enough to batch.
    fn mouse_due(&self, batch: Duration) -> bool {
        self.first_mouse
            .map(|since| since.elapsed() >= batch)
            .unwrap_or(false)
    }

    /// Take up to `max` items, preserving order. Returns at least one event
    /// when the queue is not empty.
    fn take_batch(&mut self, max: usize) -> Vec<InputEvent> {
        let mut batch = Vec::new();
        while batch.len() < max {
            let Some(item) = self.items.pop_front() else {
                break;
            };
            match item {
                QueuedInput::Mouse(point) => batch.push(InputEvent::MouseAbs {
                    x: point.x,
                    y: point.y,
                }),
                QueuedInput::Event(event) => {
                    self.events = self.events.saturating_sub(1);
                    batch.push(event);
                }
            }
        }
        if !self
            .items
            .iter()
            .any(|item| matches!(item, QueuedInput::Mouse(_)))
        {
            self.first_mouse = None;
        }
        batch
    }
}

/// Shared context for every accepted connection.
pub struct PrimaryContext {
    /// Effective configuration.
    pub config: Config,
    /// Resolved application paths.
    pub paths: Paths,
    /// Config file this daemon was started with (for the `layout` command).
    pub config_path: PathBuf,
    /// Windows backend.
    pub platform: Arc<dyn Platform>,
    /// Shared app state.
    pub state: SharedState,
    /// Pairing code state.
    pub pairing: Arc<Mutex<PairingState>>,
    /// Pending approval requests.
    pub queue: Arc<PairingQueue>,
    /// Authorised clients.
    pub clients: Arc<Mutex<ClientStore>>,
    /// Server identity.
    pub identity: Identity,
    /// Stable device identity.
    pub device: DeviceIdentity,
    /// TLS configuration.
    pub tls: Arc<rustls::ServerConfig>,
    /// Guards against a second simultaneous session.
    pub active: Arc<AtomicBool>,
    /// Session generation counter.
    ///
    /// `ActiveGuard::new` increments it; teardown only clears the state and
    /// platform hooks of the newest generation, so a stale guard cannot erase
    /// the session that replaced it.
    pub generation: AtomicU64,
    /// Slot for the active session's control channel.
    pub control: ControlSlot,
    /// Limits concurrent unauthenticated TLS handshakes (global and per peer).
    pub handshakes: Arc<HandshakeGate>,
    /// Limits pairing requests that wait for the user at the same time.
    pub pair_requests: Arc<Semaphore>,
    /// Platform event stream, shared across sessions.
    pub events: Arc<AsyncMutex<mpsc::Receiver<PlatformEvent>>>,
    /// Shutdown signal.
    pub shutdown: watch::Receiver<bool>,
}

impl PrimaryContext {
    /// Persist the `last_seen_ms` updates collected during authentication.
    ///
    /// Called once per session teardown, never from the authentication path.
    /// The blocking write runs on the blocking pool so it cannot delay the
    /// slot release; a failure is logged and never fails a completed session.
    fn flush_last_seen(&self) {
        let clients = Arc::clone(&self.clients);
        let persist = move || {
            let mut store = clients.lock();
            match store.flush_last_seen() {
                Ok(true) => debug!("persisted client last_seen_ms"),
                Ok(false) => {}
                Err(error) => warn!(
                    error = %error,
                    "cannot persist client last_seen_ms"
                ),
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(persist);
            }
            // Only reachable when the runtime is already gone (process
            // shutdown). One small file write is still better than losing the
            // update, and this never runs from an async worker.
            Err(_) => persist(),
        }
    }
}

/// How long shutdown waits for accepted connections to finish their `Bye`.
///
/// A session that ignores shutdown must not keep the process alive: after this
/// the drain aborts it, and `Daemon::stop` is still bounded by its own timeout.
const SESSION_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

/// Accept loop; one active session, new connections get `Busy`.
///
/// Accepted connections live in a [`JoinSet`] owned by this loop. On shutdown
/// the loop stops accepting, then waits (bounded by [`SESSION_DRAIN_TIMEOUT`])
/// for every connection to finish. Without that wait `Daemon::stop` joined only
/// this function and the runtime could be dropped while a session task was
/// still sending its `Bye`; the peer then saw an abrupt reset instead of a
/// planned close.
pub async fn accept_loop(ctx: Arc<PrimaryContext>, listener: TcpListener) {
    let acceptor = TlsAcceptor::from(Arc::clone(&ctx.tls));
    let mut shutdown = ctx.shutdown.clone();
    let mut sessions: JoinSet<()> = JoinSet::new();
    let mut failures: u32 = 0;
    loop {
        tokio::select! {
            _ = wait_shutdown(&mut shutdown) => break,
            // Reap finished connections so the set does not grow for the life
            // of the daemon. Disabled while empty: `join_next` returns `None`
            // immediately and would spin the loop.
            finished = sessions.join_next(), if !sessions.is_empty() => {
                if let Some(Err(error)) = finished {
                    // A panicked or aborted connection; its final log line is
                    // the session trace, this names the task failure.
                    debug!(%error, "primary connection task ended abnormally");
                }
            }
            accepted = listener.accept() => {
                let (tcp, addr) = match accepted {
                    Ok(value) => {
                        failures = 0;
                        value
                    }
                    Err(error) => {
                        // A persistent accept error (descriptor exhaustion, a
                        // dead socket) used to loop with no log and no delay.
                        failures = failures.saturating_add(1);
                        let delay = accept_retry_delay(failures);
                        warn!(
                            error = %tandem_net::describe_io("accept", &error),
                            consecutive_failures = failures,
                            retry_in = ?delay,
                            "accept failed; backing off"
                        );
                        tokio::select! {
                            _ = wait_shutdown(&mut shutdown) => break,
                            _ = tokio::time::sleep(delay) => {}
                        }
                        continue;
                    }
                };
                match ctx.handshakes.try_acquire(addr.ip()) {
                    Ok(slot) => {
                        let ctx = Arc::clone(&ctx);
                        let acceptor = acceptor.clone();
                        sessions.spawn(async move {
                            // The connection logs exactly one final line itself;
                            // a second log here would describe the same
                            // disconnect twice.
                            handle_connection(ctx, acceptor, tcp, addr, slot).await;
                        });
                    }
                    Err(refusal) => {
                        // Too many half-open handshakes. Dropping silently made
                        // this look like a network fault.
                        warn!(
                            peer = %addr,
                            limit = refusal.as_str(),
                            "handshake slot busy; connection dropped"
                        );
                        drop(tcp);
                    }
                }
            }
        }
    }
    info!(
        sessions = sessions.len(),
        "primary listener stopped; draining connections"
    );
    // Stop accepting, then let every accepted connection finish. Sessions see
    // the same shutdown watch, send their `Bye` and release local input; this
    // is what makes `Daemon::stop`/`wait_stopped` mean "the engine is really
    // done", not just "the listener closed".
    let drain = tokio::time::sleep(SESSION_DRAIN_TIMEOUT);
    tokio::pin!(drain);
    while !sessions.is_empty() {
        tokio::select! {
            _ = &mut drain => {
                warn!(
                    sessions = sessions.len(),
                    "connections did not stop within the drain timeout; aborting"
                );
                sessions.abort_all();
                break;
            }
            joined = sessions.join_next() => match joined {
                Some(Ok(())) => {}
                Some(Err(error)) => {
                    debug!(%error, "primary connection task ended abnormally");
                }
                None => break,
            },
        }
    }
    info!("primary listener stopped");
}

/// Delay after the n-th consecutive `accept()` failure.
///
/// Starts at 50 ms, doubles per failure and is capped at one second so a
/// broken listener neither spins the loop at 100 % CPU nor stops serving the
/// moment the condition clears.
fn accept_retry_delay(consecutive_failures: u32) -> Duration {
    const BASE_MS: u64 = 50;
    const MAX: Duration = Duration::from_secs(1);
    let shift = consecutive_failures.saturating_sub(1).min(5);
    Duration::from_millis(BASE_MS << shift).min(MAX)
}

async fn handle_connection(
    ctx: Arc<PrimaryContext>,
    acceptor: TlsAcceptor,
    tcp: TcpStream,
    addr: std::net::SocketAddr,
    slot: HandshakeSlot,
) {
    let mut trace = SessionTrace::new(addr);
    let result = run_connection(&ctx, acceptor, tcp, addr, slot, &mut trace).await;
    trace.log_end(&result);
}

async fn run_connection(
    ctx: &Arc<PrimaryContext>,
    acceptor: TlsAcceptor,
    tcp: TcpStream,
    addr: std::net::SocketAddr,
    slot: HandshakeSlot,
    trace: &mut SessionTrace,
) -> Result<()> {
    tcp.set_nodelay(true).ok();

    trace.phase = Phase::Handshake;
    let tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp))
        .await
        .map_err(|_| anyhow!("TLS handshake timed out"))?
        .context("TLS handshake failed")?;
    let mut session = Session::new(tls);

    trace.phase = Phase::Hello;
    let hello = match recv_with_timeout(&mut session, HANDSHAKE_TIMEOUT).await? {
        Message::Hello(hello) => hello,
        other => {
            session
                .send_error(
                    ErrorCode::BadMessage,
                    format!("expected Hello, got {}", other.name()),
                )
                .await;
            session.close().await;
            bail!("expected Hello, got {}", other.name());
        }
    };

    if !valid_device_id(&hello.device_id) || !valid_device_name(&hello.device_name) {
        session
            .send_error(ErrorCode::BadMessage, "invalid device identity")
            .await;
        session.close().await;
        bail!("peer sent an invalid device identity");
    }

    if hello.protocol_version != PROTOCOL_VERSION {
        session
            .send_error(
                ErrorCode::VersionMismatch,
                format!(
                    "protocol {} is not supported (server uses {})",
                    hello.protocol_version, PROTOCOL_VERSION
                ),
            )
            .await;
        session.close().await;
        bail!("protocol version mismatch: {}", hello.protocol_version);
    }
    if hello.role != tandem_proto::message::Role::Secondary {
        session
            .send_error(
                ErrorCode::BadMessage,
                "only a secondary may connect to a primary",
            )
            .await;
        session.close().await;
        bail!("peer connected with a non-secondary role");
    }
    trace.set_peer(&hello.device_name);

    // Pairing is possible only when the config enables it. A fresh install
    // with pairing disabled must not advertise `true` (the old expression did,
    // because it also looked at the client list).
    let pairing_required = ctx.config.security.allow_pairing;
    session
        .send_message(&Message::HelloAck(HelloAck::new(
            ctx.device.id.clone(),
            ctx.config.device_name.clone(),
            tandem_proto::message::feature::LOCAL,
            pairing_required,
            ctx.identity.fingerprint_hex(),
            random_nonce(),
        )))
        .await?;

    trace.phase = Phase::Auth;
    let request = recv_with_timeout(&mut session, AUTH_TIMEOUT).await?;

    // The session slot belongs to an *authenticated* peer. Refusing here —
    // before a credential is examined — is what makes a parallel token
    // connection or a code confirmation fail without spending the code or
    // issuing a token. A pairing request that is only waiting for the user
    // never takes this slot (see `handle_pair_request`).
    if ctx.active.load(Ordering::SeqCst) {
        let _ = session
            .send_message(&Message::Error {
                code: ErrorCode::Busy,
                message: "primary already has an active secondary".to_string(),
            })
            .await;
        return Ok(());
    }

    let credential = match request {
        Message::Authenticate { credential } => credential,
        Message::PairRequest {
            device_id,
            device_name,
            fingerprint,
        } => {
            // The peer has introduced itself and asked the user: this is no
            // longer a handshake. Holding a handshake slot while a human
            // decides would deny another machine a connection for up to a
            // minute.
            drop(slot);
            handle_pair_request(
                ctx,
                &mut session,
                addr,
                &hello,
                device_id,
                device_name,
                fingerprint,
                &trace.id,
            )
            .await?;
            return Ok(());
        }
        other => bail!("expected Authenticate, got {}", other.name()),
    };

    let outcome = authenticate(ctx, &hello, credential, &trace.id).await?;
    let code_pairing = outcome.token.is_some();

    session
        .send_message(&Message::AuthResult {
            ok: outcome.authorised,
            token: outcome.token,
            reason: outcome.reason.clone(),
            code: outcome.code,
        })
        .await?;

    if !outcome.authorised {
        // The code in `AuthResult` is authoritative; the extra `Error` keeps
        // the old "refused, then closed" shape for logs and tests.
        session
            .send_error(
                outcome.code.unwrap_or(ErrorCode::NotAuthenticated),
                outcome
                    .reason
                    .unwrap_or_else(|| "authentication failed".to_string()),
            )
            .await;
        return Ok(());
    }

    // The peer is authenticated: its TLS/hello work is done, so the handshake
    // slot goes back to the pool before anything else can block.
    drop(slot);

    // A one-time pairing code is an exchange, not a session: the client reads
    // the issued token, persists it, sends `Bye` and reconnects with the token.
    // Publishing a `Layout` here made the primary wait for a layout that never
    // came and turned the client's clean close into a reset (WSAECONNRESET).
    if code_pairing {
        // No session slot was taken, so the token connection cannot be refused
        // as `Busy` while this exchange closes.
        if let Err(error) = session
            .send_message(&Message::Bye {
                reason: "pairing complete".to_string(),
            })
            .await
        {
            // The peer may already have closed after reading `AuthResult`; on
            // this path EOF is a successful pairing, not a session error.
            debug!(
                session = %trace.id,
                error = %error,
                "pairing client closed before the final Bye"
            );
        }
        return Ok(());
    }

    // Claim the single session slot only now, for a real token session. A
    // concurrent connection that authenticated in the same instant loses here
    // and is told why instead of silently sharing the peer state.
    if ctx
        .active
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        let _ = session
            .send_message(&Message::Error {
                code: ErrorCode::Busy,
                message: "another secondary authenticated at the same time; retry".to_string(),
            })
            .await;
        return Ok(());
    }
    // Holds the slot until this scope ends: teardown, the control channel and
    // the platform hooks are all owned by the guard.
    let _guard = ActiveGuard::new(Arc::clone(ctx));

    // Publish our layout and learn the peer's.
    //
    // The config is reloaded first: a `layout` command issued while no session
    // was active only rewrote the file. Advertising the startup snapshot would
    // tell the peer the wrong side while we already capture on the new one.
    trace.phase = Phase::Layout;
    // Reload the config (a `layout` command may have rewritten it while no
    // session was active, and advertising the startup snapshot would name the
    // wrong side) and enumerate monitors off the session task: `Config::load`
    // reads a file, `displays`/`edge_bounds` call Win32 (`EnumDisplayMonitors`,
    // `SPI_GETWORKAREA`, `SendMessageTimeoutW`). On the session task they
    // blocked the heartbeat for as long as the OS took, which is exactly how a
    // live session used to be reported as a dead peer.
    let config_path = ctx.config_path.clone();
    let fallback_config = ctx.config.clone();
    let platform = Arc::clone(&ctx.platform);
    let local_layout = tokio::task::spawn_blocking(move || {
        let config = Config::load(&config_path).unwrap_or(fallback_config);
        let displays = platform.displays();
        let bounds = virtual_bounds(&displays).unwrap_or_else(|| platform.virtual_bounds());
        let edge = visible_edge(platform.as_ref(), config.layout.side, bounds);
        let hit = edge_hit_bounds(edge, &displays, config.layout.side);
        (config, displays, bounds, edge, hit)
    })
    .await;
    let (session_config, displays, local_bounds, local_edge, local_hit_edge) = match local_layout {
        Ok(value) => value,
        Err(error) => bail!("local display query failed: {error}"),
    };
    session
        .send_message(&Message::Layout {
            displays: displays.clone(),
            side: session_config.layout.side,
            edge: Some(local_edge),
        })
        .await?;
    let peer_displays = match recv_with_timeout(&mut session, HANDSHAKE_TIMEOUT).await? {
        Message::Layout { displays, .. } => displays,
        other => bail!("expected Layout, got {}", other.name()),
    };
    let peer_bounds = validated_bounds(&peer_displays)
        .ok_or_else(|| anyhow!("peer reported an invalid display layout"))?;
    let peer_center =
        primary_display_center(&peer_displays).unwrap_or_else(|| peer_bounds.center());

    info!(
        session = %trace.id,
        peer = %trace.peer,
        peer_width = peer_bounds.width,
        peer_height = peer_bounds.height,
        local_left = local_bounds.left(),
        local_top = local_bounds.top(),
        local_width = local_bounds.width,
        local_height = local_bounds.height,
        edge_left = local_edge.left(),
        edge_top = local_edge.top(),
        edge_right = local_edge.right(),
        edge_bottom = local_edge.bottom(),
        hit_left = local_hit_edge.left(),
        hit_right = local_hit_edge.right(),
        "secondary authenticated"
    );

    {
        let mut state = ctx.state.write();
        // The discovery announcement is unauthenticated: never show its
        // fingerprint as if it had been verified. A secondary authenticates
        // with a token and presents no certificate, so this is normally empty;
        // if a future backend enables client certificates, this is the one that
        // was actually used.
        let fingerprint =
            PrimarySession::peer_certificate_fingerprint(&session).unwrap_or_default();
        state.peer = Some(PeerInfo {
            name: hello.device_name.clone(),
            addr: addr.to_string(),
            device_id: hello.device_id.clone(),
            fingerprint: fingerprint.clone(),
        });
        state.peer_displays = peer_displays.clone();
        state.set_status(format!("connected to {}", hello.device_name));
        state.last_error = None;
        drop(state);
        if fingerprint.is_empty() {
            debug!(
                session = %trace.id,
                "secondary authenticated with a token; no client certificate to pin"
            );
        } else {
            info!(
                session = %trace.id,
                %fingerprint,
                "secondary presented a client certificate"
            );
        }
    }

    // Drain events accumulated while no session was active.
    {
        let mut events = ctx.events.lock().await;
        while events.try_recv().is_ok() {}
    }
    // A loss recorded before this session started belongs to the previous
    // (dead) session: the stale flag used to raise a false "input queue
    // overflow" and queue a `ReleaseAll` on the very first tick.
    let _ = ctx.platform.take_input_lost();

    let connection = ConnectionChannels::new(ctx);
    let heartbeat = Heartbeat::new(
        Duration::from_millis(session_config.network.heartbeat_ms),
        Duration::from_millis(session_config.network.dead_after_ms),
        Instant::now(),
    );
    let hotkey = session_config.input.release_hotkey();
    if parse_hotkey(&session_config.input.hotkey).is_none() {
        // Never leave the user without an escape hatch, but say why the
        // configured key does nothing.
        warn!(
            session = %trace.id,
            configured = %log_text(&session_config.input.hotkey),
            using = hotkey.name(),
            "unknown input.hotkey; using ScrollLock"
        );
    }
    let (drag_tx, drag_rx) = mpsc::channel(4);
    let mut session_state = PrimarySession {
        session_id: trace.id.clone(),
        config: session_config,
        paths: ctx.paths.clone(),
        config_path: ctx.config_path.clone(),
        platform: Arc::clone(&ctx.platform),
        state: Arc::clone(&ctx.state),
        session,
        events: Arc::clone(&ctx.events),
        shutdown: ctx.shutdown.clone(),
        peer_name: hello.device_name.clone(),
        peer_bounds,
        local_bounds,
        local_edge,
        local_hit_edge,
        local_displays: displays.clone(),
        peer_displays,
        captured: false,
        edge_since: None,
        last_capture_end: None,
        remote_cursor: peer_bounds.center(),
        input: InputQueue::default(),
        pending_out: None,
        last_cursor: Some(ctx.platform.cursor_position()),
        held_keys: HashSet::new(),
        held_buttons: HashSet::new(),
        hotkey,
        rearm_needs_away: false,
        edge_armed: true,
        clip: ClipboardSync::new(
            ctx.config.clipboard.enabled && ctx.config.clipboard.text,
            ctx.config.clipboard.max_bytes,
        ),
        clip_out: VecDeque::new(),
        last_sent_files: None,
        incoming: None,
        accepts: pending_accepts(),
        results: pending_results(),
        unknown_transfers: HashSet::new(),
        send_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_SENDS)),
        next_transfer_id: 1,
        out_tx: connection.out_tx,
        out_rx: connection.out_rx,
        control_rx: connection.control_rx,
        heartbeat,
        fatal: None,
        peer_center,
        drag: None,

        pending_drag: None,
        drag_tx,
        drag_rx,
        stop: false,
        close_after_release: None,
        stream_poisoned: false,
        phase: Phase::Read,
    };

    if session_state.config.files.enabled {
        if let Err(error) = ctx.platform.set_drag_edge(session_state.config.layout.side) {
            debug!(
                session = %session_state.session_id,
                %error,
                "drag edge unavailable"
            );
        }
    }

    let result = session_state.run().await;
    trace.phase = session_state.phase;
    session_state.cleanup().await;
    result
}

/// Verdict of one credential check.
///
/// `code` is what the client branches on; `reason` is text for logs and the
/// GUI. Keeping both means the client never has to parse English prose.
struct AuthOutcome {
    authorised: bool,
    token: Option<String>,
    reason: Option<String>,
    code: Option<ErrorCode>,
}

async fn authenticate(
    ctx: &PrimaryContext,
    hello: &Hello,
    credential: tandem_proto::message::Credential,
    session_id: &str,
) -> Result<AuthOutcome> {
    match credential {
        tandem_proto::message::Credential::Token(token) => {
            let record = ctx.clients.lock().authorize(&token);
            match record {
                Some(record) if record.device_id == hello.device_id => Ok(AuthOutcome {
                    authorised: true,
                    token: None,
                    reason: None,
                    code: None,
                }),
                Some(_) => Ok(AuthOutcome {
                    authorised: false,
                    token: None,
                    reason: Some("token belongs to a different device".to_string()),
                    code: Some(ErrorCode::Revoked),
                }),
                None => Ok(AuthOutcome {
                    authorised: false,
                    token: None,
                    reason: Some("unknown or revoked token".to_string()),
                    code: Some(ErrorCode::Revoked),
                }),
            }
        }
        tandem_proto::message::Credential::PairCode(code) => {
            if !ctx.config.security.allow_pairing {
                return Ok(AuthOutcome {
                    authorised: false,
                    token: None,
                    reason: Some("pairing is disabled".to_string()),
                    code: Some(ErrorCode::Unsupported),
                });
            }
            let verdict = ctx.pairing.lock().verify(&code);
            match verdict {
                PairingVerdict::Ok => {
                    let mut store = ctx.clients.lock();
                    let token = match store.issue(&hello.device_id, &hello.device_name) {
                        Ok(token) => token,
                        Err(error) => {
                            warn!(
                                session = %session_id,
                                %error,
                                "cannot persist client token"
                            );
                            return Ok(AuthOutcome {
                                authorised: false,
                                token: None,
                                reason: Some("cannot persist the pairing token".to_string()),
                                code: Some(ErrorCode::Internal),
                            });
                        }
                    };
                    drop(store);
                    ctx.state.write().pairing_code = None;
                    info!(
                        session = %session_id,
                        device = %hello.device_name,
                        "pairing succeeded"
                    );
                    Ok(AuthOutcome {
                        authorised: true,
                        token: Some(token),
                        reason: None,
                        code: None,
                    })
                }
                PairingVerdict::Invalid { remaining } => Ok(AuthOutcome {
                    authorised: false,
                    token: None,
                    reason: Some(format!("wrong pairing code ({remaining} attempts left)")),
                    code: Some(ErrorCode::NotAuthenticated),
                }),
                PairingVerdict::Expired => Ok(AuthOutcome {
                    authorised: false,
                    token: None,
                    reason: Some("pairing code expired".to_string()),
                    code: Some(ErrorCode::NotAuthenticated),
                }),
                PairingVerdict::Locked => Ok(AuthOutcome {
                    authorised: false,
                    token: None,
                    reason: Some("too many attempts; generate a new code".to_string()),
                    code: Some(ErrorCode::RateLimited),
                }),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_pair_request(
    ctx: &Arc<PrimaryContext>,
    session: &mut Session<TlsStream<TcpStream>>,
    addr: std::net::SocketAddr,
    hello: &Hello,
    device_id: String,
    device_name: String,
    fingerprint: String,
    session_id: &str,
) -> Result<()> {
    if !ctx.config.security.allow_pairing {
        return send_pair_decision(session, false, None, "pairing is disabled").await;
    }
    // An authenticated session owns the machine; a pairing request may not
    // interrupt it. The session slot itself is checked there, not taken here:
    // waiting for a human must never block a trusted reconnect.
    if device_id != hello.device_id {
        return send_pair_decision(session, false, None, "device identity does not match Hello")
            .await;
    }
    if !valid_device_id(&device_id)
        || !valid_device_name(&device_name)
        || parse_fingerprint(&fingerprint) != Some(ctx.identity.fingerprint)
    {
        return send_pair_decision(session, false, None, "invalid pairing request").await;
    }

    // Bound the number of connections that may sit here waiting for the user.
    // The single-slot queue below already refuses a second request; this gate
    // keeps the connections themselves bounded too (each holds a socket, a TLS
    // session and a task for up to `pair_request_ttl_secs`).
    let _waiting = match Arc::clone(&ctx.pair_requests).try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            session
                .send_message(&Message::Error {
                    code: ErrorCode::Busy,
                    message: "too many pairing requests are waiting for approval".to_string(),
                })
                .await?;
            return Ok(());
        }
    };

    let info = PendingPairing {
        device_id: device_id.clone(),
        name: device_name.clone(),
        addr: addr.to_string(),
        fingerprint,
        requested_at_ms: now_ms(),
    };
    let waiter = match ctx.queue.enqueue(info.clone()) {
        Ok(waiter) => waiter,
        Err(PairReject::Busy) => {
            session
                .send_message(&Message::Error {
                    code: ErrorCode::Busy,
                    message: PairReject::Busy.reason().to_string(),
                })
                .await?;
            return Ok(());
        }
        Err(PairReject::RateLimited) => {
            session
                .send_message(&Message::Error {
                    code: ErrorCode::RateLimited,
                    message: PairReject::RateLimited.reason().to_string(),
                })
                .await?;
            return Ok(());
        }
    };
    info!(
        session = %session_id,
        device = %device_name,
        addr = %addr,
        "pairing request waiting for approval"
    );
    ctx.state.write().pending_pairing = Some(info);

    let ttl = Duration::from_secs(ctx.config.security.pair_request_ttl_secs.max(1));
    let outcome = waiter.wait(ttl).await;
    {
        let mut state = ctx.state.write();
        let still_ours = state
            .pending_pairing
            .as_ref()
            .map(|pending| pending.device_id == device_id)
            .unwrap_or(false);
        if still_ours {
            state.pending_pairing = None;
        }
    }

    match outcome {
        WaitOutcome::Approve => {
            // `issue` also persists the new client record. Keep the lock out of
            // the await path.
            let issued = {
                let mut store = ctx.clients.lock();
                store.issue(&device_id, &device_name)
            };
            let token = match issued {
                Ok(token) => token,
                Err(error) => {
                    warn!(
                        session = %session_id,
                        %error,
                        "cannot persist approved client"
                    );
                    send_pair_decision(
                        session,
                        false,
                        None,
                        "cannot persist the pairing token; try again",
                    )
                    .await?;
                    return Ok(());
                }
            };
            info!(
                session = %session_id,
                device = %device_name,
                "pairing approved"
            );
            // The token is persisted by `issue` before it is delivered. If the
            // peer is already gone, revoke it again: leaving a trusted client
            // whose token never left this process is a dangling credential.
            if let Err(error) = session
                .send_message(&Message::PairDecision {
                    accepted: true,
                    token: Some(token),
                    reason: None,
                })
                .await
            {
                match ctx.clients.lock().revoke(&device_id) {
                    Ok(_) => warn!(
                        session = %session_id,
                        %error,
                        device = %device_name,
                        "approved client could not be notified; token revoked"
                    ),
                    Err(revoke_error) => warn!(
                        session = %session_id,
                        %error,
                        %revoke_error,
                        device = %device_name,
                        "approved client could not be notified and its token could not be revoked"
                    ),
                }
                return Err(error.into());
            }
        }
        WaitOutcome::Deny => {
            send_pair_decision(session, false, None, "pairing request was denied").await?;
        }
        WaitOutcome::Timeout => {
            send_pair_decision(session, false, None, "pairing request timed out").await?;
        }
        WaitOutcome::Cancelled => {
            send_pair_decision(session, false, None, "pairing request was cancelled").await?;
        }
    }
    Ok(())
}

async fn send_pair_decision(
    session: &mut Session<TlsStream<TcpStream>>,
    accepted: bool,
    token: Option<String>,
    reason: &str,
) -> Result<()> {
    session
        .send_message(&Message::PairDecision {
            accepted,
            token,
            reason: Some(reason.to_string()),
        })
        .await?;
    Ok(())
}

struct ConnectionChannels {
    out_tx: mpsc::Sender<Outbound>,
    out_rx: mpsc::Receiver<Outbound>,
    control_rx: mpsc::Receiver<ControlCommand>,
}

impl ConnectionChannels {
    fn new(ctx: &PrimaryContext) -> Self {
        let (out_tx, out_rx) = mpsc::channel(256);
        let (control_tx, control_rx) = mpsc::channel(16);
        *ctx.control.lock() = Some(control_tx);
        Self {
            out_tx,
            out_rx,
            control_rx,
        }
    }
}

/// Owns the single session slot and the state that belongs to that session.
///
/// `id` lets teardown distinguish "the session that still owns the slot" from
/// a stale guard that must not touch the session that replaced it.
struct ActiveGuard {
    ctx: Arc<PrimaryContext>,
    /// Value this session took from `ctx.generation`.
    id: u64,
}

impl ActiveGuard {
    fn new(ctx: Arc<PrimaryContext>) -> Self {
        let id = ctx
            .generation
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        Self { ctx, id }
    }

    /// Whether no newer session has claimed the slot since this guard.
    fn is_current(&self) -> bool {
        self.ctx.generation.load(Ordering::SeqCst) == self.id
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        // The slot is released *last*, after this session's state and platform
        // hooks are gone. While `Drop` runs, `active` is still true, so a
        // reconnect that arrives in this window is refused as Busy and cannot
        // interleave with the cleanup. The generation check is the second line
        // of defence for paths that release the slot early (see the code
        // pairing branch above): a stale guard must neither erase the new
        // session's state nor release its slot.
        let current = self.is_current();
        if current {
            *self.ctx.control.lock() = None;
            let _ = self.ctx.platform.clear_drag_edge();
            let _ = self.ctx.platform.set_cursor_hidden(false);
            self.ctx.platform.set_suppressed(false);
            let _ = self.ctx.platform.clip_cursor(None);
            let mut state = self.ctx.state.write();
            state.captured = false;
            state.peer = None;
            state.peer_displays.clear();
            // An aborted session cannot deliver the rest of a file: the app
            // must show the transfer as failed instead of a frozen progress bar.
            state.fail_active_transfers(TRANSFER_SESSION_LOST);
            state.set_status("listening for a peer");
            drop(state);
        }
        // Session teardown is the only place `last_seen_ms` is persisted.
        self.ctx.flush_last_seen();
        if current {
            self.ctx.active.store(false, Ordering::SeqCst);
        }
    }
}

enum Step {
    Shutdown,
    Frame(Result<tandem_proto::frame::Frame>),
    Out(Option<Outbound>),
    Control(Option<ControlCommand>),
    Platform(Option<PlatformEvent>),
    DragReady(Option<PreparedDrag>),
    Tick,
}

struct PrimarySession {
    /// Short id shared with every log line of this connection.
    session_id: String,
    /// Stage of the connection when it ends, for the final log line.
    phase: Phase,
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
    /// Visible local edge that faces the peer (taskbar excluded).
    ///
    /// Cached: the handoff check runs on every mouse move, and asking the
    /// platform there would enumerate monitors on the session task's thread.
    local_edge: Rect,
    /// Hit-test band for the handoff. Same as `local_edge` but extended to the
    /// physical screen border so a fast flip that ends on the taskbar still
    /// crosses the bottom edge.
    local_hit_edge: Rect,
    local_displays: Vec<tandem_core::geometry::DisplayInfo>,
    peer_displays: Vec<tandem_core::geometry::DisplayInfo>,
    captured: bool,
    edge_since: Option<Instant>,
    last_capture_end: Option<Instant>,
    remote_cursor: Point,
    /// Input waiting for the writer. Event handlers only enqueue, so a slow
    /// socket can never delay a mouse move or a key in `on_platform`.
    input: InputQueue,
    /// One message handed over by the previous turn. Written only after the
    /// input queue has been drained (one message per turn = bounded bulk).
    pending_out: Option<Outbound>,
    /// Last local cursor position processed, so a move dropped by the hook's
    /// bounded queue can be recovered from [`Platform::latest_cursor`] on tick
    /// without replaying the same position twice.
    last_cursor: Option<Point>,
    held_keys: HashSet<(u16, bool)>,
    held_buttons: HashSet<MouseButton>,
    /// Key that releases the capture, resolved once from `input.hotkey`.
    hotkey: HotkeyKey,
    /// The capture was released by the hotkey; the pointer must leave the
    /// handoff band before the edge may capture again.
    rearm_needs_away: bool,
    edge_armed: bool,
    clip: ClipboardSync,
    clip_out: VecDeque<Message>,
    last_sent_files: Option<[u8; 32]>,
    incoming: Option<Arc<Mutex<IncomingTransfer>>>,
    /// Offers waiting for `FileAccept`; cleared when the session ends so no
    /// detached sender can stream into a dead connection.
    accepts: PendingAccepts,
    /// Outbound transfers waiting for the receiver's `FileResult`.
    results: PendingResults,
    /// Transfer ids already answered with "unknown transfer", bounded by
    /// [`MAX_TRACKED_UNKNOWN_TRANSFERS`].
    unknown_transfers: HashSet<u64>,
    /// Bounds concurrent outbound transfers (see [`MAX_CONCURRENT_SENDS`]).
    send_slots: Arc<Semaphore>,
    next_transfer_id: u64,
    out_tx: mpsc::Sender<Outbound>,
    out_rx: mpsc::Receiver<Outbound>,
    control_rx: mpsc::Receiver<ControlCommand>,
    /// Ping/pong liveness; see [`Heartbeat`].
    heartbeat: Heartbeat,
    fatal: Option<String>,
    /// Centre of the peer's primary display, in peer coordinates.
    peer_center: Point,
    /// Active outgoing drag, if any.
    drag: Option<ActiveDrag>,

    /// Drag accepted from OLE but not yet offered to the peer.
    pending_drag: Option<PendingDrag>,
    drag_tx: mpsc::Sender<PreparedDrag>,
    drag_rx: mpsc::Receiver<PreparedDrag>,
    /// Set when the user asked to close the session.
    stop: bool,
    /// Set when the final release frame missed its deadline.
    ///
    /// The stream may now hold a truncated frame, so the session cannot be
    /// reused, but local input is already restored: close cleanly instead of
    /// reporting a fatal failure. The value is also what the closing log line
    /// reports, so a timeout and a refused write read differently.
    close_after_release: Option<ReleaseOutcome>,
    /// Set when a write was cancelled mid-frame or refused outright.
    ///
    /// `write_all` is not cancel-safe: after [`ReleaseOutcome::TimedOut`] the
    /// stream may hold a partial frame, so `cleanup` must not append a `Bye` to
    /// it — the peer would decode the fragment as a header and see garbage
    /// instead of a clean EOF. Only the socket is closed.
    stream_poisoned: bool,
}

/// A drag the primary is bridging to the secondary.
struct ActiveDrag {
    drag_id: u64,
    files: Vec<FileEntry>,
    absolute: Vec<PathBuf>,
    total_bytes: u64,
    /// Virtual point on the secondary's desktop.
    point: Point,
    last_sent: Instant,
    /// Keeps an outbound slot for the whole drag; a drop streams immediately.
    permit: OwnedSemaphorePermit,
}

/// A drag whose file list is still being collected off the session task.
///
/// Collecting a folder walks the filesystem and can take seconds. Doing that
/// inline used to block the session loop: no `Pong` was read, the peer declared
/// the session dead, and the remote drag ghost never appeared. The drag is now
/// accepted immediately and the list arrives through [`PreparedDrag`].
struct PendingDrag {
    drag_id: u64,
    point: Point,
    last_sent: Instant,
    /// Set when the user released the mouse before the list was ready.
    ///
    /// The drag is still offered once collection finishes and then immediately
    /// ended with this verdict; dropping it instead would lose the files.
    ended: Option<bool>,
    permit: OwnedSemaphorePermit,
}

/// Result of collecting the files for a [`PendingDrag`].
struct PreparedDrag {
    drag_id: u64,
    files: Vec<FileEntry>,
    absolute: Vec<PathBuf>,
    total_bytes: u64,
    /// Wall time of the filesystem walk, for the slow-drag diagnostic.
    elapsed_ms: u128,
    error: Option<String>,
}

impl PrimarySession {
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
            session = %self.session_id,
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

    /// Recompute the cached local edge (and optionally the drag strip) off the
    /// async session task.
    ///
    /// `displays`, `edge_bounds` and `set_drag_edge` all touch Win32: monitor
    /// enumeration and `SendMessageTimeoutW` with a two second budget. Running
    /// them on the session task would stall the 2 ms input tick and every mouse
    /// event while a monitor is being enumerated. They therefore run on the
    /// blocking pool; this task only swaps the cached values afterwards.
    ///
    /// Returns the fresh display list, or `None` when the worker could not run
    /// (runtime shutting down). In that case the previous cache stays in place.
    async fn refresh_local_edge(
        &mut self,
        register_drag: bool,
    ) -> Option<Vec<tandem_core::geometry::DisplayInfo>> {
        let platform = Arc::clone(&self.platform);
        let side = self.config.layout.side;
        let fallback_bounds = self.local_bounds;
        let session_id = self.session_id.clone();
        let computed = tokio::task::spawn_blocking(move || {
            let displays = platform.displays();
            let bounds = virtual_bounds(&displays).unwrap_or(fallback_bounds);
            let visible = platform.edge_bounds(side);
            // An empty edge would make handoff impossible; the whole desktop is
            // always a safe fallback.
            let visible = if visible.is_non_empty() {
                visible
            } else {
                bounds
            };
            let hit = edge_hit_bounds(visible, &displays, side);
            if register_drag {
                // Idempotent: the backend revokes any previous registration.
                if let Err(error) = platform.set_drag_edge(side) {
                    debug!(
                        session = %session_id,
                        %error,
                        "drag edge unavailable after a layout change"
                    );
                }
            }
            (displays, bounds, visible, hit)
        })
        .await;
        let (displays, bounds, visible, hit) = match computed {
            Ok(value) => value,
            Err(error) => {
                debug!(
                    session = %self.session_id,
                    %error,
                    "local edge refresh task failed"
                );
                return None;
            }
        };
        self.local_bounds = bounds;
        self.local_displays = displays.clone();
        self.local_edge = visible;
        self.local_hit_edge = hit;
        self.state.write().set_displays(&displays);
        Some(displays)
    }

    async fn run(&mut self) -> Result<()> {
        let mut tick = tokio::time::interval(Duration::from_millis(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut out_open = true;
        let mut control_open = true;
        let mut events_open = true;
        self.phase = Phase::Read;
        self.state
            .write()
            .set_status(format!("connected to {}", self.peer_name));
        // Idempotent resync after a reconnect: the peer must not keep keys held
        // from a previous session.
        let _ = self.session.send_input(&[InputEvent::ReleaseAll]).await;

        loop {
            // The session waits on the peer until a write below moves the phase.
            self.phase = Phase::Read;
            // Input first, always. Event handlers only enqueue, so this is the
            // first socket write of the turn; a queued key/button goes out
            // immediately, a pointer sample after `mouse_batch_ms`.
            let batch = Duration::from_millis(self.config.input.mouse_batch_ms);
            if !self.input.is_empty() && (self.input.has_event() || self.input.mouse_due(batch)) {
                self.flush_input().await?;
            }
            // Then at most one queued message. The budget is one frame per
            // turn (<= 32 KiB for file chunks), and the next turn starts with
            // input again, so bulk cannot add more than one frame of latency.
            if let Some(out) = self.pending_out.take() {
                self.write_outbound(out).await?;
                continue;
            }

            let waiting_drag = self.pending_drag.is_some();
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
                    prepared = self.drag_rx.recv(), if waiting_drag => Step::DragReady(prepared),
                    _ = tick.tick() => Step::Tick,
                }
            };

            match step {
                Step::Shutdown => {
                    info!(
                        session = %self.session_id,
                        "primary session stopped at shutdown"
                    );
                    break;
                }
                Step::Frame(Ok(frame)) => {
                    if let Err(error) = self.on_frame(frame).await {
                        self.state.write().set_error(error.to_string());
                        return Err(error);
                    }
                }
                Step::Frame(Err(error)) => {
                    // A read failure (EOF, TLS error, bad frame) ends the
                    // session. The one final line in `SessionTrace` reports it
                    // with the session id, peer and phase, so no second line
                    // is logged here.
                    return Err(error);
                }
                Step::Out(Some(out)) => {
                    // Never write inline: schedule it for the next turn so the
                    // input queue is drained first.
                    self.pending_out = Some(out);
                }
                Step::Out(None) => out_open = false,
                Step::Control(Some(command)) => {
                    if let Err(error) = self.on_command(command).await {
                        self.state.write().set_error(error.to_string());
                    }
                    if self.stop {
                        break;
                    }
                }
                Step::Control(None) => control_open = false,
                Step::Platform(Some(event)) => {
                    if let Err(error) = self.on_platform(event).await {
                        self.state.write().set_error(error.to_string());
                        return Err(error);
                    }
                }
                Step::Platform(None) => {
                    // The platform is gone; keep the session alive but stop capture.
                    events_open = false;
                    if self.captured {
                        self.stop_capture(None).await;
                    }
                }
                Step::DragReady(Some(prepared)) => {
                    if let Err(error) = self.on_drag_prepared(prepared).await {
                        self.state.write().set_error(error.to_string());
                        return Err(error);
                    }
                }
                Step::DragReady(None) => {
                    // The sender lives in this session, so this only happens
                    // during teardown; there is nothing to collect.
                }
                Step::Tick => {
                    // Apply the events the hook has already queued before the
                    // tick looks at `latest_cursor`: the hook publishes a new
                    // position before (and independently of) the event, so
                    // without this a button press still in the queue was
                    // invisible and the edge could be crossed mid-drag.
                    let mut drained = 0;
                    loop {
                        let queued = { self.events.lock().await.try_recv() };
                        match queued {
                            Ok(event) => {
                                if let Err(error) = self.on_platform(event).await {
                                    self.state.write().set_error(error.to_string());
                                    return Err(error);
                                }
                                drained += 1;
                                if drained >= MAX_EVENTS_PER_TICK {
                                    break;
                                }
                            }
                            Err(mpsc::error::TryRecvError::Empty) => break,
                            Err(mpsc::error::TryRecvError::Disconnected) => {
                                events_open = false;
                                if self.captured {
                                    self.stop_capture(None).await;
                                }
                                break;
                            }
                        }
                    }
                    if let Err(error) = self.on_tick().await {
                        self.state.write().set_error(error.to_string());
                        return Err(error);
                    }
                }
            }

            if let Some(outcome) = self.close_after_release {
                // The final release frame did not complete, so the stream may
                // hold a truncated frame and cannot be reused. Local input is
                // already restored and this is not a fatal failure, so end the
                // session like a normal hang-up. `cleanup` sees
                // `stream_poisoned` and closes without writing `Bye`.
                info!(
                    session = %self.session_id,
                    outcome = outcome.as_str(),
                    "ending the session after the capture release did not complete"
                );
                break;
            }

            if let Some(message) = self.fatal.take() {
                // A fatal platform failure may have left keys or buttons
                // logically held on the peer. Release them before the session
                // closes; the write is bounded so a dead peer cannot block
                // teardown, and `cleanup` restores local input either way.
                self.input.clear();
                self.phase = Phase::Write;
                let _ = tokio::time::timeout(
                    RELEASE_TIMEOUT,
                    self.session.send_input(&[
                        InputEvent::ReleaseAll,
                        InputEvent::CaptureState { active: false },
                    ]),
                )
                .await;
                self.phase = Phase::Read;
                bail!(message);
            }
        }
        Ok(())
    }

    /// Periodic housekeeping and the stalled-peer detector.
    ///
    /// The 2 ms tick is what keeps a peer that stops reading or answering from
    /// hanging the session: `Session` bounds every write to 3 s (a stalled
    /// `write_all` surfaces as an error and closes the session), and this tick
    /// bails after `network.dead_after_ms` without a pong. A stalled *read* does
    /// not block the tick because the read lives in the same `select!`. Every
    /// close path restores local input: `cleanup`/`Drop` release suppression,
    /// and `stop_capture` sends `ReleaseAll` (bounded) so the peer drops keys.
    async fn on_tick(&mut self) -> Result<()> {
        // M6: the input hook keeps the newest position even when its bounded
        // queue drops an event. Recover a dropped approach move here; the
        // `last_cursor` guard prevents replaying a position that already
        // arrived normally (which would look like the user holding still).
        if let Some(point) = self.platform.latest_cursor() {
            if Some(point) != self.last_cursor && !self.captured {
                self.last_cursor = Some(point);
                self.on_local_move(point).await?;
            }
        }

        if self.platform.take_input_lost() {
            // A key-up or a button-up may have been dropped: the local
            // bookkeeping no longer describes reality. Release everything on
            // the peer and forget the local sets, otherwise `start_capture`
            // stays blocked by a button that was never released.
            self.held_keys.clear();
            self.held_buttons.clear();
            // The queue keeps this ordered with input already pending.
            self.input.push_event(InputEvent::ReleaseAll);
            self.state
                .write()
                .set_error("input queue overflow; released all remote keys");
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
            // The card must not keep pretending the file is still arriving: no
            // chunk came for the whole timeout and the partial files are gone.
            self.state.write().fail_transfer(
                "receive",
                transfer_id,
                "передача прервана: данные не поступали 30 с; частичные файлы удалены",
            );
            self.state
                .write()
                .set_error("transfer timed out; partial files removed");
        }

        if let Some(message) = self.clip_out.pop_front() {
            self.phase = Phase::Write;
            self.session.send_message(&message).await?;
            self.phase = Phase::Read;
        }

        // Liveness. A `Ping` is due once per heartbeat interval; the verdict
        // needs several *observed* silent intervals and the full dead timeout,
        // so a blocking call that kept this task off the runtime for seconds is
        // not mistaken for a dead peer. See [`Heartbeat`].
        let now = Instant::now();
        if let Some(id) = self.heartbeat.due_ping(now) {
            self.phase = Phase::Write;
            self.session
                .send_message(&Message::Ping {
                    id,
                    sent_ms: now_ms(),
                })
                .await?;
            self.phase = Phase::Read;
        }
        match self.heartbeat.check(Instant::now()) {
            HeartbeatStatus::Alive => {}
            HeartbeatStatus::Missed { missed } => {
                if missed >= 2 {
                    warn!(
                        session = %self.session_id,
                        missed_pongs = missed,
                        "no Pong from the peer yet; keeping the session"
                    );
                } else {
                    debug!(
                        session = %self.session_id,
                        missed_pongs = missed,
                        "heartbeat interval passed before the Pong arrived"
                    );
                }
            }
            HeartbeatStatus::Dead { missed } => {
                self.phase = Phase::Read;
                bail!("peer heartbeat timeout: {missed} missed pongs");
            }
        }
        Ok(())
    }

    /// `SHA256:<hex>` of the certificate the client actually presented, if any.
    ///
    /// The secondary authenticates with a token, not a client certificate, so
    /// this is normally `None`; `PeerInfo.fingerprint` then stays empty rather
    /// than echoing an unauthenticated discovery announcement.
    fn peer_certificate_fingerprint(session: &Session<TlsStream<TcpStream>>) -> Option<String> {
        let (_tcp, connection) = session.inner().get_ref();
        let cert = connection.peer_certificates()?.first()?;
        Some(tandem_net::fingerprint_hex(
            &tandem_core::clipboard::sha256(cert.as_ref()),
        ))
    }

    /// Handoff logic for a local cursor position.
    ///
    /// Called from a hook event and from the tick's dropped-move recovery, so
    /// it must be safe to call with a repeated position.
    async fn on_local_move(&mut self, position: Point) -> Result<()> {
        if self.captured {
            return Ok(());
        }
        // Do not switch screens in the middle of a drag.
        if !self.held_buttons.is_empty() {
            self.edge_since = None;
            return Ok(());
        }
        let edge = self.config.layout.side;
        // Two rectangles: the visible edge is what we map and what the rearm
        // test uses, while the hit band also reaches the physical screen
        // border. A quick flip to the bottom of the screen ends on the taskbar,
        // below the visible edge, so accepting only the visible band would
        // require the pointer to stop inside a two-pixel strip. Both bands must
        // hand off.
        let margin = self.config.layout.edge_margin_px;
        let at_edge = edge_hit(position, self.local_edge, edge, margin)
            || edge_hit(position, self.local_hit_edge, edge, margin);
        if !self.edge_armed {
            let now = Instant::now();
            if !rearm_allowed(
                self.last_capture_end,
                now,
                position,
                self.local_edge,
                self.local_hit_edge,
                edge,
                margin,
            ) {
                return Ok(());
            }
            // After a hotkey release the cooldown alone is not enough: the
            // parked pointer sits a few pixels inside the edge, so the first
            // pixel of jitter used to capture again. Require a deliberate
            // inward move first.
            if self.rearm_needs_away
                && !edge_rearmed(
                    position,
                    self.local_edge,
                    self.local_hit_edge,
                    edge,
                    self.hotkey_rearm_inset(),
                )
            {
                return Ok(());
            }
            self.rearm_needs_away = false;
            self.edge_armed = true;
        }
        if at_edge {
            let now = Instant::now();
            if self.edge_since.is_none() {
                self.edge_since = Some(now);
                debug!(
                    session = %self.session_id,
                    x = position.x,
                    y = position.y,
                    armed = self.edge_armed,
                    buttons = self.held_buttons.len(),
                    "capture: pointer reached the edge"
                );
            }
            let dwell = Duration::from_millis(self.config.layout.switch_delay_ms as u64);
            let ready = self
                .edge_since
                .map(|since| now.duration_since(since) >= dwell)
                .unwrap_or(false);
            let cooled = self
                .last_capture_end
                .map(|end| now.duration_since(end) >= CAPTURE_COOLDOWN)
                .unwrap_or(true);
            if ready && cooled {
                self.start_capture(position, edge).await?;
            }
        } else {
            self.edge_since = None;
        }
        Ok(())
    }

    async fn on_platform(&mut self, event: PlatformEvent) -> Result<()> {
        match event {
            PlatformEvent::MouseMove { x, y, injected } => {
                if injected || self.captured {
                    return Ok(());
                }
                let position = Point::new(x, y);
                self.last_cursor = Some(position);
                self.on_local_move(position).await?;
            }
            PlatformEvent::MouseDelta { dx, dy } => {
                if !self.captured {
                    return Ok(());
                }
                self.remote_cursor = self.peer_bounds.clamp_point(Point::new(
                    self.remote_cursor.x + dx,
                    self.remote_cursor.y + dy,
                ));
                // Coalesces: only the newest position is kept.
                self.input.push_mouse(self.remote_cursor);
            }
            PlatformEvent::MouseButton {
                button,
                pressed,
                injected,
            } => {
                debug!(
                    session = %self.session_id,
                    ?button,
                    pressed,
                    injected,
                    captured = self.captured,
                    "button event"
                );
                if injected {
                    return Ok(());
                }
                if pressed {
                    self.held_buttons.insert(button);
                } else {
                    self.held_buttons.remove(&button);
                }
                if !self.captured {
                    return Ok(());
                }
                // Queued, never dropped: button-down before button-up.
                self.input
                    .push_event(InputEvent::MouseButton { button, pressed });
            }
            PlatformEvent::Wheel {
                vertical,
                horizontal,
                injected,
            } => {
                if injected || !self.captured {
                    return Ok(());
                }
                self.input.push_event(InputEvent::Wheel {
                    vertical,
                    horizontal,
                });
            }
            PlatformEvent::Key {
                scancode,
                extended,
                up,
                injected,
            } => {
                if injected {
                    return Ok(());
                }
                if up {
                    self.held_keys.remove(&(scancode, extended));
                } else {
                    self.held_keys.insert((scancode, extended));
                }
                let key = HotkeyKey { scancode, extended };
                if key == self.hotkey {
                    // The escape hatch is daemon-side only: neither the press
                    // nor the paired key-up may reach the peer, so a half of
                    // the chord can never leave a key held on the remote side.
                    if !up && self.captured {
                        info!(
                            session = %self.session_id,
                            key = self.hotkey.name(),
                            "capture released by the hotkey"
                        );
                        // A plain cooldown let the next pixel of jitter capture
                        // again; the pointer has to move away.
                        self.rearm_needs_away = true;
                        self.stop_capture(None).await;
                    }
                    return Ok(());
                }
                if !self.captured {
                    return Ok(());
                }
                self.input.push_event(InputEvent::Key {
                    scancode,
                    extended,
                    up,
                });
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
            PlatformEvent::DragEntered { paths, edge } => {
                self.on_drag_entered(paths, edge).await?;
            }
            PlatformEvent::DragMoved { dx, dy } => {
                self.on_drag_moved(dx, dy).await?;
            }
            PlatformEvent::DragEnded { dropped } => {
                self.on_drag_ended(dropped).await?;
            }
            PlatformEvent::DisplaysChanged => {
                // The Windows backend already re-registers its own drop strip
                // on WM_DISPLAYCHANGE/WM_SETTINGCHANGE; only the daemon's
                // cached edge and hit band need recomputing, off the async task.
                let Some(displays) = self.refresh_local_edge(false).await else {
                    return Ok(());
                };
                self.session
                    .send_message(&Message::Layout {
                        displays,
                        side: self.config.layout.side,
                        edge: Some(self.local_edge),
                    })
                    .await?;
            }
            PlatformEvent::Warning(message) => {
                // Platform text can carry a localized OS message or a path with
                // non-ASCII characters: it is shown in the app, but the log
                // stays English and free of newlines/escapes.
                warn!(
                    session = %self.session_id,
                    message = %log_text(&message),
                    "platform warning"
                );
                self.state.write().set_error(message);
            }
            PlatformEvent::Fatal(message) => {
                // The end-of-session line carries the reason; record it for the
                // GUI too, then let the session loop tear the connection down.
                self.state.write().set_error(message.clone());
                self.fatal = Some(message);
            }
        }
        Ok(())
    }

    /// Inward distance that counts as "the user moved away" after a release.
    ///
    /// `stop_capture` parks the pointer `warp_inset_px` inside the edge, so
    /// the threshold must be larger than the park inset even for a
    /// hand-tuned config.
    fn hotkey_rearm_inset(&self) -> u32 {
        HOTKEY_REARM_INSET_PX.max(self.config.layout.warp_inset_px.saturating_add(32))
    }

    async fn start_capture(&mut self, position: Point, edge: Edge) -> Result<()> {
        if self.captured
            || self.drag.is_some()
            || self.pending_drag.is_some()
            || !self.peer_bounds.is_non_empty()
            || !self.held_buttons.is_empty()
            || self.platform.primary_button_down()
        {
            debug!(
                session = %self.session_id,
                captured = self.captured,
                drag = self.drag.is_some(),
                pending_drag = self.pending_drag.is_some(),
                buttons = self.held_buttons.len(),
                "capture: not started"
            );
            return Ok(());
        }
        let coord = match edge {
            Edge::Left | Edge::Right => position.y,
            Edge::Top | Edge::Bottom => position.x,
        };
        // The cached visible edge: the same rectangle we sent in `Layout.edge`,
        // so the peer maps the entry point identically.
        let local_edge = self.local_edge;
        let entry = map_edge_entry_scaled(
            local_edge,
            self.peer_bounds,
            edge,
            coord,
            dpi_for_rect(&self.local_displays, local_edge),
            edge_dpi(&self.peer_displays, edge.opposite()),
        );
        self.remote_cursor = entry;
        self.captured = true;
        self.edge_since = None;
        self.edge_armed = false;

        self.platform.set_suppressed(true);
        if self.config.input.hide_local_cursor {
            let _ = self.platform.set_cursor_hidden(true);
        }
        if self.config.input.clip_cursor {
            // Keep the hidden local cursor parked on the edge. Moves must not
            // be swallowed by the hook any more (that also removed them from
            // Raw Input), so the clip is what stops the pointer from roaming
            // across the desktop while the peer owns it.
            let anchor = self.local_bounds.clamp_point(position);
            let _ = self
                .platform
                .clip_cursor(Some(Rect::new(anchor.x, anchor.y, 1, 1)));
        }
        {
            let mut state = self.state.write();
            state.captured = true;
            state.set_status(format!("controlling {}", self.peer_name));
        }

        // Queue the handoff in order: EnterRemote, keys held before crossing,
        // then the entry position. The loop flushes this before anything else.
        self.input.clear();
        self.input
            .push_event(InputEvent::EnterRemote { edge, coord });
        for (scancode, extended) in &self.held_keys {
            let key = HotkeyKey {
                scancode: *scancode,
                extended: *extended,
            };
            if key != self.hotkey {
                self.input.push_event(InputEvent::Key {
                    scancode: *scancode,
                    extended: *extended,
                    up: false,
                });
            }
        }
        self.input.push_mouse(entry);
        debug!(
            session = %self.session_id,
            ?edge,
            x = entry.x,
            y = entry.y,
            "capture started"
        );
        Ok(())
    }

    async fn stop_capture(&mut self, return_coord: Option<i32>) {
        if !self.captured {
            return;
        }
        self.captured = false;
        // Everything still queued was produced for the remote screen; the
        // explicit `ReleaseAll` below supersedes it and keeps the order sane.
        self.input.clear();
        self.edge_since = None;
        self.edge_armed = false;

        // Restore local input first. A dead or congested peer must never keep
        // the local desktop suppressed or the overlay on screen.
        let _ = self.platform.set_cursor_hidden(false);
        self.platform.set_suppressed(false);
        let _ = self.platform.clip_cursor(None);
        {
            let mut state = self.state.write();
            state.captured = false;
            state.set_status(format!("connected to {}", self.peer_name));
        }

        // Always park the pointer just inside the edge. Without this the cursor
        // stays on the last edge pixel and the next movement would re-capture.
        let local_edge = self.local_edge;
        // Park far enough inside that the next outward move produces real
        // position events and can arm the edge again. Two pixels is inside the
        // re-arm band, which left the pointer visibly stuck on the border after
        // a return.
        let park_inset = self
            .config
            .layout
            .warp_inset_px
            .max(self.config.layout.edge_margin_px.saturating_add(10));
        let point = match return_coord {
            Some(coord) => {
                let mapped = match self.config.layout.side {
                    Edge::Left | Edge::Right => map_coord_scaled(
                        coord,
                        self.peer_bounds.top(),
                        self.peer_bounds.bottom_inclusive(),
                        edge_dpi(&self.peer_displays, self.config.layout.side.opposite()),
                        local_edge.top(),
                        local_edge.bottom_inclusive(),
                        dpi_for_rect(&self.local_displays, local_edge),
                    ),
                    Edge::Top | Edge::Bottom => map_coord_scaled(
                        coord,
                        self.peer_bounds.left(),
                        self.peer_bounds.right_inclusive(),
                        edge_dpi(&self.peer_displays, self.config.layout.side.opposite()),
                        local_edge.left(),
                        local_edge.right_inclusive(),
                        dpi_for_rect(&self.local_displays, local_edge),
                    ),
                };
                edge_inside(local_edge, self.config.layout.side, mapped, park_inset)
            }
            None => {
                let current = self.platform.cursor_position();
                let coord = match self.config.layout.side {
                    Edge::Left | Edge::Right => current.y,
                    Edge::Top | Edge::Bottom => current.x,
                };
                edge_inside(local_edge, self.config.layout.side, coord, park_inset)
            }
        };
        let _ = self.platform.warp_cursor(point);
        self.last_capture_end = Some(Instant::now());

        // Tell the peer to release anything it holds. The write is bounded so
        // a peer that stops reading cannot block the teardown forever, but a
        // deadline or a failed write can leave a truncated frame on the wire.
        // `write_all` is not cancel-safe, so we do not continue on that stream:
        // the session is closed below. Local input was restored above, so a
        // dead or congested peer can never trap the user even here.
        let outcome = await_release(
            RELEASE_TIMEOUT,
            self.session.send_input(&[
                InputEvent::ReleaseAll,
                InputEvent::CaptureState { active: false },
            ]),
        )
        .await;
        match outcome {
            ReleaseOutcome::Sent => {}
            ReleaseOutcome::Failed => {
                // The socket is already broken; the next read returns the
                // reason. Closing here keeps the queue from writing into it.
                debug!(
                    session = %self.session_id,
                    "release frame was not written; the session is gone"
                );
            }
            ReleaseOutcome::TimedOut => {
                // Not fatal: local input is restored and the peer's EOF path
                // releases its own keys. Only the connection cannot be reused.
                warn!(
                    session = %self.session_id,
                    "peer stopped reading during capture release; closing the session"
                );
                self.state.write().set_error(RELEASE_TIMEOUT_NOTE);
            }
        }
        if poisons_stream(outcome) {
            // A failed or cancelled `write_all` may have left part of the
            // frame in the socket buffer: nothing may be written after it.
            self.stream_poisoned = true;
            self.close_after_release = Some(outcome);
        }
        debug!(session = %self.session_id, "capture stopped");
    }

    /// Write one queued input frame.
    ///
    /// Only the session loop calls this; platform event handlers just enqueue,
    /// so a mouse move or a key never awaits a socket write.
    async fn flush_input(&mut self) -> Result<()> {
        let batch = self.input.take_batch(MAX_INPUT_EVENTS_PER_FRAME);
        if batch.is_empty() {
            return Ok(());
        }
        self.phase = Phase::Write;
        if let Err(error) = self.session.send_input(&batch).await {
            // The session loop reports this error once, with the session id
            // and phase; logging it here as well duplicated the reason.
            return Err(error.into());
        }
        self.phase = Phase::Read;
        Ok(())
    }

    /// Write one scheduled message: the only non-input work of a turn.
    async fn write_outbound(&mut self, out: Outbound) -> Result<()> {
        match out {
            Outbound::Message(message) => {
                self.phase = Phase::Write;
                if let Err(error) = self.session.send_message(&message).await {
                    // Reported once by the session loop with session and phase.
                    return Err(error.into());
                }
                self.phase = Phase::Read;
            }
            // Out-of-band input still goes through the priority queue.
            Outbound::Input(events) => {
                for event in events {
                    self.input.push_event(event);
                }
            }
        }
        Ok(())
    }

    async fn on_frame(&mut self, frame: tandem_proto::frame::Frame) -> Result<()> {
        if frame.kind == FrameKind::Input {
            let events = decode_input_events(&frame.payload)?;
            for event in events {
                match event {
                    InputEvent::LeaveRemote { edge, coord } => {
                        debug!(
                            session = %self.session_id,
                            ?edge,
                            coord,
                            "peer left the remote screen"
                        );
                        if edge == self.config.layout.side {
                            self.stop_capture(Some(coord)).await;
                        } else {
                            self.stop_capture(None).await;
                        }
                    }
                    other => debug!(
                        session = %self.session_id,
                        event = ?other,
                        "ignoring inbound input event"
                    ),
                }
            }
            return Ok(());
        }
        let message = match tandem_proto::decode_message(&frame.payload) {
            Ok(message) => message,
            Err(error) => {
                // Answer before the session closes: the peer should log a
                // machine-readable reason, not a bare reset.
                self.session.report_protocol_error(&error).await;
                return Err(error.into());
            }
        };
        // Reject a message in the wrong frame kind before it reaches the state
        // machine: a peer must not smuggle control messages through an Input
        // frame (that path ignores them) or bulk data through Control.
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

    async fn on_message(&mut self, message: Message) -> Result<()> {
        match message {
            Message::ClipboardOffer(offer) => {
                if let ClipboardAction::Send(request) = self.clip.on_offer(&offer) {
                    self.session.send_message(&request).await?;
                }
            }
            Message::ClipboardRequest { seq } => {
                // Serve one request at a time; a peer cannot amplify a small
                // offer into an unbounded queue of copies.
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
                    Ok(ClipboardAction::Apply(snapshot)) => {
                        self.apply_clipboard(snapshot);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        warn!(
                            session = %self.session_id,
                            %error,
                            "clipboard transfer failed"
                        );
                        self.state.write().set_error(error);
                    }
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
                // Chunks are written one at a time: the session awaits this
                // call, so there is exactly one write in flight per transfer and
                // ordering is structural. All disk work happens on the blocking
                // pool, never on the session task.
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
                            // The receiver's card is the only one this error
                            // owns: a transfer in the other direction keeps its
                            // progress.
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
                        // The worker died (panic or runtime shutdown); the
                        // connection cannot trust the file state any more.
                        self.incoming = None;
                        bail!("file write task failed: {error}");
                    }
                }
            }
            Message::FileDone { transfer_id } => {
                let Some(incoming) = self.incoming.take() else {
                    return self.reject_unknown_transfer(transfer_id, "done").await;
                };
                let (matches, set_clipboard, paths) = {
                    let guard = incoming.lock();
                    (
                        guard.transfer_id == transfer_id,
                        guard.set_clipboard(),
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
                            // Setting `CF_HDROP` opens the clipboard and can
                            // block for seconds while another application holds
                            // it: never on the session task.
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
                        // The card must not stay "active" forever when the
                        // finalise fails: the file is not there, and the sender
                        // is told the same reason.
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
                // late rejection of a transfer the receiver already confirmed
                // must not repaint it red.
                self.state
                    .write()
                    .fail_transfer("send", transfer_id, &reason);
                // Peer text may carry newlines and terminal escapes. The log
                // keeps the id and ASCII-filtered text; the card keeps the
                // readable reason written above.
                warn!(
                    session = %self.session_id,
                    transfer_id,
                    reason = %log_text(&reason),
                    "peer rejected transfer"
                );
                let mut state = self.state.write();
                if state
                    .drag
                    .as_ref()
                    .map(|drag| drag.phase == "transfer")
                    .unwrap_or(false)
                {
                    state.drag = None;
                }
            }
            Message::FileResult {
                transfer_id,
                ok,
                message,
            } => {
                // The waiting sender task owns the card from here: it knows
                // the byte count and must not race a second writer.
                match self.results.lock().remove(&transfer_id) {
                    Some(waiter) => {
                        // `message` is peer text and often non-ASCII (the
                        // receiver's success message is Russian): only the
                        // verdict and its length belong in the log. The text
                        // itself goes to the sender task, which puts the
                        // cleaned version on the card.
                        info!(
                            session = %self.session_id,
                            transfer_id,
                            ok,
                            message_len = message.chars().count(),
                            "transfer finished"
                        );
                        let _ = waiter.send((ok, message));
                    }
                    None => {
                        // A duplicate or stale verdict, or one for a transfer
                        // that already timed out. Never touch the card of the
                        // same numeric id in the other direction.
                        debug!(
                            session = %self.session_id,
                            transfer_id,
                            ok,
                            "ignoring FileResult for a transfer this session is not waiting for"
                        );
                    }
                }
                let mut state = self.state.write();
                if state
                    .drag
                    .as_ref()
                    .map(|drag| drag.phase == "transfer")
                    .unwrap_or(false)
                {
                    state.drag = None;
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
                let rtt = now_ms().saturating_sub(sent_ms);
                // `Pong` is written inline from the frame handler (see the
                // `Ping` arm) and is the only traffic that proves liveness.
                self.heartbeat.on_pong(Instant::now());
                self.state.write().rtt_ms = Some(rtt);
            }
            Message::Layout { displays, .. } => {
                if let Some(bounds) = validated_bounds(&displays) {
                    self.peer_bounds = bounds;
                    self.peer_displays = displays.clone();
                    self.state.write().peer_displays = displays;
                    // A layout can arrive after a side/monitor change; the drag
                    // ghost starts at the peer's primary display, so recompute
                    // it instead of keeping the one from the handshake.
                    self.peer_center = primary_display_center(&self.peer_displays)
                        .unwrap_or_else(|| bounds.center());
                    self.remote_cursor = bounds.clamp_point(self.remote_cursor);
                } else {
                    self.state
                        .write()
                        .set_error("peer sent an invalid display layout; ignored");
                }
            }
            Message::DragEnd {
                drag_id, dropped, ..
            } => {
                // Only the drop target sends this back: it refused an offer
                // (files disabled, busy, ...). Cancelling the platform drag is
                // what frees the pointer from the edge strip.
                let Some(drag) = self.drag.take() else {
                    debug!(
                        session = %self.session_id,
                        drag_id,
                        "ignoring DragEnd with no drag in progress"
                    );
                    return Ok(());
                };
                if drag.drag_id != drag_id {
                    // A stale verdict for a drag that already ended; keep the
                    // live one.
                    self.drag = Some(drag);
                    debug!(
                        session = %self.session_id,
                        drag_id,
                        "ignoring DragEnd for a stale drag id"
                    );
                    return Ok(());
                }
                self.state.write().drag = None;
                warn!(
                    session = %self.session_id,
                    drag_id,
                    dropped,
                    "peer ended the drag; cancelling it locally"
                );
                if let Err(error) = self.platform.cancel_drag() {
                    warn!(
                        session = %self.session_id,
                        %error,
                        "cannot cancel the drag the peer refused"
                    );
                }
                drop(drag);
            }
            Message::Error { code, message } => {
                // The peer's text belongs to the user: the session loop copies
                // the error into `state.last_error`, where `set_error` keeps it
                // readable. Only the machine code is added here, and
                // `describe_anyhow` renders the log line ASCII-only, so a
                // newline or an escape sequence cannot forge it.
                bail!("peer error {code:?}: {}", clean_text(&message));
            }
            Message::Bye { reason } => {
                // The final session line reports the reason and phase; a
                // second `info!` here duplicated the disconnect. `Bye` has no
                // code: the user keeps the cleaned reason in `last_error` and
                // the log gets the filtered form of it.
                bail!("peer disconnected: {}", clean_text(&reason));
            }
            other => {
                debug!(
                    session = %self.session_id,
                    message = other.name(),
                    "ignoring message"
                );
            }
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
        // Directory creation is disk I/O; do it on the blocking pool.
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

    /// Refuse a drag the platform has already accepted.
    ///
    /// The drop zone clips the pointer to a narrow strip and holds the button
    /// from `DragEntered` until the drag ends; refusing without
    /// [`Platform::cancel_drag`] left the user with a cursor trapped in that
    /// strip (REPAIR-PLAN 3.1).
    fn refuse_drag(&self, reason: DragRefusal) {
        if let Err(error) = self.platform.cancel_drag() {
            warn!(
                session = %self.session_id,
                %error,
                "cannot cancel the refused drag"
            );
        }
        warn!(
            session = %self.session_id,
            reason = reason.as_str(),
            "refusing a file drag over the peer edge"
        );
        if let Some(text) = reason.user_text() {
            self.state.write().set_error(text);
        }
    }

    async fn on_drag_entered(&mut self, paths: Vec<PathBuf>, edge: Edge) -> Result<()> {
        if let Some(refusal) = drag_refusal(
            edge,
            self.config.layout.side,
            self.drag.is_some() || self.pending_drag.is_some(),
            self.config.files.enabled,
        ) {
            if refusal == DragRefusal::AlreadyActive {
                // The platform tracks one drag, so the tracked one must be
                // stale: its `DragEnded` was lost. Tear the peer's ghost down
                // before cancelling, otherwise its overlay stays on screen.
                if let Some(pending) = self.pending_drag.take() {
                    self.state.write().drag = None;
                    warn!(
                        session = %self.session_id,
                        drag_id = pending.drag_id,
                        "dropping a stale drag that never reached the peer"
                    );
                }
                if let Some(drag) = self.drag.take() {
                    self.state.write().drag = None;
                    warn!(
                        session = %self.session_id,
                        drag_id = drag.drag_id,
                        "dropping a stale drag; its DragEnded was lost"
                    );
                    if let Err(error) = self
                        .session
                        .send_message(&Message::DragEnd {
                            drag_id: drag.drag_id,
                            dropped: false,
                            x: drag.point.x,
                            y: drag.point.y,
                        })
                        .await
                    {
                        // The peer may keep its ghost overlay: the session loop
                        // will report the reason, but the drag id must show up
                        // in the log next to it.
                        warn!(
                            session = %self.session_id,
                            drag_id = drag.drag_id,
                            %error,
                            "cannot tear down the stale drag on the peer"
                        );
                    }
                }
            }
            self.refuse_drag(refusal);
            return Ok(());
        }
        // Hold a send slot for the whole drag: refusing here is better than
        // promising a drop the daemon cannot stream.
        let Some(permit) = take_drag_slot(&self.send_slots) else {
            self.refuse_drag(DragRefusal::NoSlot);
            return Ok(());
        };
        let limits = TransferLimits {
            max_files: self.config.files.max_files,
            max_total_bytes: self.config.files.max_total_bytes,
        };
        let drag_id = self.next_transfer_id;
        self.next_transfer_id = self.next_transfer_id.wrapping_add(1);
        // Accept the drag now and collect the list off the session task. Walking
        // a folder used to block this task long enough to miss heartbeats: the
        // peer closed the session and the drag ghost never appeared.
        self.pending_drag = Some(PendingDrag {
            drag_id,
            point: self.peer_center,
            // Allow the first movement through as soon as the offer is sent.
            last_sent: Instant::now() - Duration::from_millis(16),
            ended: None,
            permit,
        });
        self.state.write().drag = Some(DragState {
            active: true,
            files: 0,
            total_bytes: 0,
            phase: "preparing",
        });
        let sender = self.drag_tx.clone();
        tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let prepared = match collect_files(&paths, limits) {
                Ok((files, absolute)) => {
                    let total_bytes = files.iter().map(|file| file.size).sum();
                    PreparedDrag {
                        drag_id,
                        files,
                        absolute,
                        total_bytes,
                        elapsed_ms: started.elapsed().as_millis(),
                        error: None,
                    }
                }
                Err(error) => PreparedDrag {
                    drag_id,
                    files: Vec::new(),
                    absolute: Vec::new(),
                    total_bytes: 0,
                    elapsed_ms: started.elapsed().as_millis(),
                    error: Some(error),
                },
            };
            // The session may have ended while the filesystem walk ran; a
            // failed send just drops the slot with this task.
            let _ = sender.blocking_send(prepared);
        });
        debug!(
            session = %self.session_id,
            drag_id,
            "drag entered the peer edge; collecting the file list"
        );
        Ok(())
    }

    /// Send `DragOffer` once the dragged file list is ready.
    async fn on_drag_prepared(&mut self, prepared: PreparedDrag) -> Result<()> {
        let Some(pending) = self.pending_drag.take() else {
            // The drag ended (or a newer one replaced it) while the walk ran.
            return Ok(());
        };
        if pending.drag_id != prepared.drag_id {
            debug!(
                session = %self.session_id,
                drag_id = prepared.drag_id,
                "dropping a file list for an already finished drag"
            );
            return Ok(());
        }
        if let Some(error) = prepared.error {
            self.state.write().set_error(error);
            self.state.write().drag = None;
            self.refuse_drag(DragRefusal::CollectionFailed);
            return Ok(());
        }
        let file_count = prepared.files.len();
        if prepared.elapsed_ms > 500 {
            warn!(
                session = %self.session_id,
                drag_id = prepared.drag_id,
                elapsed_ms = prepared.elapsed_ms,
                files = file_count,
                "collecting the dragged files was slow; the session stayed responsive"
            );
        }
        self.session
            .send_message(&Message::DragOffer {
                drag_id: prepared.drag_id,
                files: prepared.files.clone(),
                total_bytes: prepared.total_bytes,
            })
            .await?;
        // The pointer may have moved while the list was being collected: put
        // the ghost where the user is now, not at the centre.
        self.session
            .send_message(&Message::DragPoint {
                drag_id: prepared.drag_id,
                x: pending.point.x,
                y: pending.point.y,
            })
            .await?;
        self.state.write().drag = Some(DragState {
            active: true,
            files: file_count,
            total_bytes: prepared.total_bytes,
            phase: "hover",
        });
        self.drag = Some(ActiveDrag {
            drag_id: prepared.drag_id,
            files: prepared.files,
            absolute: prepared.absolute,
            total_bytes: prepared.total_bytes,
            point: pending.point,
            last_sent: pending.last_sent,
            permit: pending.permit,
        });
        debug!(
            session = %self.session_id,
            drag_id = prepared.drag_id,
            elapsed_ms = prepared.elapsed_ms,
            files = file_count,
            "drag offered to the peer"
        );
        // The user may have released while the list was being collected. The
        // offer above made the ghost real, so now finish the drag normally.
        if let Some(dropped) = pending.ended {
            return self.on_drag_ended(dropped).await;
        }
        Ok(())
    }

    async fn on_drag_moved(&mut self, dx: i32, dy: i32) -> Result<()> {
        // Before the offer is sent the ghost does not exist yet; remember the
        // movement so the first point after the offer is already correct.
        if let Some(pending) = self.pending_drag.as_mut() {
            let bounds = self.peer_bounds;
            pending.point =
                bounds.clamp_point(Point::new(pending.point.x + dx, pending.point.y + dy));
            return Ok(());
        }
        let point = {
            let Some(drag) = self.drag.as_mut() else {
                return Ok(());
            };
            drag.point = self
                .peer_bounds
                .clamp_point(Point::new(drag.point.x + dx, drag.point.y + dy));
            if drag.last_sent.elapsed() < Duration::from_millis(16) {
                return Ok(());
            }
            drag.last_sent = Instant::now();
            drag.point
        };
        let Some(drag) = self.drag.as_ref() else {
            return Ok(());
        };
        self.session
            .send_message(&Message::DragPoint {
                drag_id: drag.drag_id,
                x: point.x,
                y: point.y,
            })
            .await?;
        Ok(())
    }

    async fn on_drag_ended(&mut self, dropped: bool) -> Result<()> {
        // A quick drag can end before the filesystem walk finishes. The peer
        // has not seen a `DragOffer` yet: a cancel can be forgotten, but a drop
        // must be remembered and replayed after the offer.
        if self.drag.is_none() {
            if dropped {
                if let Some(pending) = self.pending_drag.as_mut() {
                    pending.ended = Some(true);
                    debug!(
                        session = %self.session_id,
                        drag_id = pending.drag_id,
                        "drag dropped before its file list was ready; waiting for the offer"
                    );
                    return Ok(());
                }
            }
            if let Some(pending) = self.pending_drag.take() {
                self.state.write().drag = None;
                debug!(
                    session = %self.session_id,
                    drag_id = pending.drag_id,
                    dropped,
                    "drag ended before its file list was ready"
                );
            }
            return Ok(());
        }
        let Some(drag) = self.drag.take() else {
            return Ok(());
        };
        self.session
            .send_message(&Message::DragEnd {
                drag_id: drag.drag_id,
                dropped,
                x: drag.point.x,
                y: drag.point.y,
            })
            .await?;
        if !dropped {
            self.state.write().drag = None;
            return Ok(());
        }

        let drop = DropTarget {
            x: drag.point.x,
            y: drag.point.y,
        };
        self.state.write().drag = Some(DragState {
            active: true,
            files: drag.files.len(),
            total_bytes: drag.total_bytes,
            phase: "transfer",
        });
        let out = self.out_tx.clone();
        let state = Arc::clone(&self.state);
        let accepts = Arc::clone(&self.accepts);
        let results = Arc::clone(&self.results);
        let transfer_id = drag.drag_id;
        let permit = drag.permit;
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = send_files(
                out,
                Arc::clone(&state),
                accepts,
                results,
                transfer_id,
                drag.files,
                drag.absolute,
                false,
                Some(drop),
            )
            .await
            {
                state.write().set_error(error.clone());
                mark_send_failed(&state, transfer_id, &error);
                state.write().drag = None;
            }
        });
        Ok(())
    }

    async fn on_command(&mut self, command: ControlCommand) -> Result<()> {
        match command {
            ControlCommand::Disconnect => {
                let _ = self
                    .session
                    .send_message(&Message::Bye {
                        reason: "session closed by the user".to_string(),
                    })
                    .await;
                self.stop = true;
                {
                    let mut state = self.state.write();
                    // A card left "active" here would spin forever: the session
                    // that could finish it is being closed right now.
                    state.fail_active_transfers(
                        "соединение закрыто пользователем; передача прервана",
                    );
                    state.set_status("disconnected by user");
                }
            }
            ControlCommand::SetLayout(side) => {
                self.config.layout.side = side;
                self.state.write().layout_side = layout_name(side).to_string();
                // Recompute the edge before anything reads it, then
                // re-register the drag strip for the new side. Monitor
                // enumeration and the drag-edge window message must not run on
                // this task.
                let register_drag = self.config.files.enabled;
                let displays = match self.refresh_local_edge(register_drag).await {
                    Some(displays) => displays,
                    None => self.local_displays.clone(),
                };
                self.session
                    .send_message(&Message::Layout {
                        displays,
                        side,
                        edge: Some(self.local_edge),
                    })
                    .await?;
                self.stop_capture(None).await;
            }
            ControlCommand::ReleaseCapture => {
                self.stop_capture(None).await;
            }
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
        self.stop_capture(None).await;
        self.drag = None;
        self.state.write().drag = None;
        let _ = self.platform.clear_drag_edge();
        if self.stream_poisoned {
            // A previous write was cancelled mid-frame: appending `Bye` would
            // glue it to the fragment, and the peer would decode garbage
            // instead of a clean EOF. Closing the socket is the whole goodbye.
            debug!(
                session = %self.session_id,
                outcome = ?self.close_after_release,
                "stream may hold a truncated frame; closing without a Bye"
            );
        } else {
            let _ = self
                .session
                .send_message(&Message::Bye {
                    reason: "session ended".to_string(),
                })
                .await;
        }
        if let Some(incoming) = self.incoming.take() {
            let _ = tokio::task::spawn_blocking(move || abort_incoming(incoming)).await;
        }
        // Cancels any detached send that is still waiting for a verdict.
        self.accepts.lock().clear();
        // Wakes a sender waiting for `FileResult`: the session is gone, so the
        // files were never confirmed.
        self.results.lock().clear();
        self.state.write().captured = false;
        self.platform.set_suppressed(false);
        let _ = self.platform.set_cursor_hidden(false);
        let _ = self.platform.clip_cursor(None);
    }
}

impl Drop for PrimarySession {
    fn drop(&mut self) {
        // Runs on normal exit, protocol errors, task abort and runtime
        // shutdown. `cleanup` handles the graceful path; this guard makes an
        // aborted session task harmless too: local input must never stay
        // suppressed, the cursor hidden or the drag edge registered.
        {
            let mut state = self.state.write();
            state.captured = false;
            state.drag = None;
        }
        self.platform.set_suppressed(false);
        let _ = self.platform.set_cursor_hidden(false);
        let _ = self.platform.clip_cursor(None);
        let _ = self.platform.clear_drag_edge();
        if let Some(incoming) = self.incoming.take() {
            // Drop cannot await: abort synchronously, bounded by the transfer
            // root being small (only partial files are removed there).
            abort_incoming(incoming);
        }
        self.accepts.lock().clear();
        self.results.lock().clear();
    }
}

/// Abort an incoming transfer, taking the inner value when it is uniquely held.
///
/// A surviving reference (a chunk write in flight) falls back to `Drop`, which
/// removes the `.part` files.
fn abort_incoming(incoming: Arc<Mutex<IncomingTransfer>>) {
    match Arc::try_unwrap(incoming) {
        Ok(mutex) => mutex.into_inner().abort(),
        Err(shared) => drop(shared),
    }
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

/// Visible edge for `side`, falling back to the whole desktop.
///
/// A backend that cannot enumerate monitors returns an empty rectangle; using
/// it as-is would make handoff (and the drag strip) impossible, so the user
/// could be trapped on one machine. The virtual desktop is always a safe
/// fallback.
fn visible_edge(platform: &dyn Platform, side: Edge, bounds: Rect) -> Rect {
    let edge = platform.edge_bounds(side);
    if edge.is_non_empty() {
        edge
    } else {
        bounds
    }
}

/// Centre of the peer's primary display, in peer coordinates.
fn primary_display_center(displays: &[tandem_core::geometry::DisplayInfo]) -> Option<Point> {
    let display = displays
        .iter()
        .find(|display| display.primary)
        .or_else(|| displays.first())?;
    Some(Rect::new(display.x, display.y, display.width, display.height).center())
}

fn valid_device_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

fn valid_device_name(value: &str) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= 64
        && !value.chars().any(|c| c.is_control())
}

/// Whether the pointer has left the handoff band far enough to capture again.
///
/// Both rectangles are checked: the visible edge (taskbar excluded) *and* the
/// physical border band. Otherwise the cursor parked just above a bottom
/// taskbar re-arms as soon as it touches the taskbar row, even though it never
/// left the border region.
fn edge_rearmed(position: Point, visible: Rect, hit: Rect, edge: Edge, margin: u32) -> bool {
    !edge_hit(position, visible, edge, margin) && !edge_hit(position, hit, edge, margin)
}

/// Whether a released capture may be armed again for the next handoff.
///
/// After a return the pointer is parked a couple of pixels inside the edge.
/// Requiring an inward move there leaves the cursor stuck on the border when
/// the user simply keeps pulling toward the second screen. The capture
/// cooldown already prevents an immediate bounce, so once it has elapsed the
/// next edge hit arms directly; before it, the pointer must leave the band.
fn rearm_allowed(
    last_capture_end: Option<Instant>,
    now: Instant,
    position: Point,
    visible: Rect,
    hit: Rect,
    edge: Edge,
    margin: u32,
) -> bool {
    let cooled = last_capture_end
        .map(|end| now.duration_since(end) >= CAPTURE_COOLDOWN)
        .unwrap_or(false);
    cooled || edge_rearmed(position, visible, hit, edge, margin.saturating_add(8))
}

/// Why a drag that the platform already accepted is not bridged.
///
/// Every variant ends with [`Platform::cancel_drag`]: the drop zone has
/// already clipped the pointer and taken the button, so returning silently
/// leaves the user dragging against an invisible wall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragRefusal {
    /// The drag entered an edge that does not face the peer.
    WrongEdge,
    /// Another bridged drag is still tracked (its `DragEnded` was lost).
    AlreadyActive,
    /// File transfer is disabled in the config.
    FilesDisabled,
    /// Every outbound transfer slot is taken (see [`MAX_CONCURRENT_SENDS`]).
    NoSlot,
    /// The dragged file list could not be read.
    CollectionFailed,
}

impl DragRefusal {
    /// Short English label for the log.
    fn as_str(self) -> &'static str {
        match self {
            DragRefusal::WrongEdge => "wrong_edge",
            DragRefusal::AlreadyActive => "already_active",
            DragRefusal::FilesDisabled => "files_disabled",
            DragRefusal::NoSlot => "no_send_slot",
            DragRefusal::CollectionFailed => "collection_failed",
        }
    }

    /// Text for the app, unless a more specific error was already recorded.
    fn user_text(self) -> Option<&'static str> {
        match self {
            DragRefusal::WrongEdge => Some("перетаскивание отменено: это не та граница экрана"),
            DragRefusal::AlreadyActive => {
                Some("перетаскивание отменено: предыдущее ещё не завершено")
            }
            DragRefusal::FilesDisabled => {
                Some("передача файлов выключена; перетаскивание отменено")
            }
            DragRefusal::NoSlot => {
                Some("слишком много одновременных передач; перетаскивание отменено")
            }
            // `collect_files` already put its own reason into `last_error`.
            DragRefusal::CollectionFailed => None,
        }
    }
}

/// Whether a drag entering `edge` may be bridged to the peer.
fn drag_refusal(edge: Edge, side: Edge, active: bool, files_enabled: bool) -> Option<DragRefusal> {
    if active {
        return Some(DragRefusal::AlreadyActive);
    }
    if edge != side {
        return Some(DragRefusal::WrongEdge);
    }
    if !files_enabled {
        return Some(DragRefusal::FilesDisabled);
    }
    None
}

/// Take an outbound slot for a whole drag, if one is free.
///
/// Split out from [`PrimarySession::try_send_slot`] so the refusal path can be
/// tested without a session: a drag must not promise a transfer it cannot
/// stream.
fn take_drag_slot(slots: &Arc<Semaphore>) -> Option<OwnedSemaphorePermit> {
    Arc::clone(slots).try_acquire_owned().ok()
}

/// What the final "release everything" write of a capture achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReleaseOutcome {
    /// The frame reached the socket before the deadline.
    Sent,
    /// The peer's socket refused the frame outright.
    ///
    /// Like [`ReleaseOutcome::TimedOut`], the failure can come after part of
    /// the frame was written, so the stream is not reused either.
    Failed,
    /// The peer did not accept the frame within the deadline.
    ///
    /// The stream may now hold a truncated frame, so the session cannot be
    /// reused, but the local desktop is already free again.
    TimedOut,
}

impl ReleaseOutcome {
    /// Stable name for the closing log line.
    fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Failed => "failed",
            Self::TimedOut => "timed out",
        }
    }
}

/// Whether a release outcome leaves the stream unusable.
///
/// Only a completed write is safe to follow with another frame: a failed or
/// timed-out `write_all` may have written part of the frame, so the next write
/// (even a `Bye`) would be decoded as the rest of that frame.
fn poisons_stream(outcome: ReleaseOutcome) -> bool {
    match outcome {
        ReleaseOutcome::Sent => false,
        ReleaseOutcome::Failed | ReleaseOutcome::TimedOut => true,
    }
}

/// Write one frame with a hard deadline.
///
/// Shared by [`PrimarySession::stop_capture`] and its unit test: a stalled peer
/// must never keep the capture alive, and a deadline must not be reported as a
/// fatal failure.
async fn await_release<F>(budget: Duration, write: F) -> ReleaseOutcome
where
    F: std::future::Future<Output = tandem_net::Result<()>>,
{
    match tokio::time::timeout(budget, write).await {
        Ok(Ok(())) => ReleaseOutcome::Sent,
        Ok(Err(_)) => ReleaseOutcome::Failed,
        Err(_) => ReleaseOutcome::TimedOut,
    }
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

/// Helper so the accept loop can log the configured layout once.
pub fn layout_name(edge: Edge) -> &'static str {
    match edge {
        Edge::Left => "left",
        Edge::Right => "right",
        Edge::Top => "top",
        Edge::Bottom => "bottom",
    }
}

/// Convenience for tests and diagnostics.
pub fn describe_offer(offer: &ClipboardOffer) -> String {
    format!("{} bytes, seq {}", offer.len, offer.seq)
}

#[allow(dead_code)]
fn unused_mouse_button(_: MouseButton) {}

#[cfg(test)]
mod tests {
    use super::*;
    use tandem_core::geometry::{edge_hit_bounds, DisplayInfo};

    #[test]
    fn a_drag_refusal_names_every_reason_that_must_cancel() {
        // The configured side is Right.
        assert_eq!(
            drag_refusal(Edge::Left, Edge::Right, false, true),
            Some(DragRefusal::WrongEdge)
        );
        assert_eq!(
            drag_refusal(Edge::Right, Edge::Right, true, true),
            Some(DragRefusal::AlreadyActive)
        );
        assert_eq!(
            drag_refusal(Edge::Right, Edge::Right, false, false),
            Some(DragRefusal::FilesDisabled)
        );
        assert_eq!(drag_refusal(Edge::Right, Edge::Right, false, true), None);

        // Every reason must be actionable in the log.
        for refusal in [
            DragRefusal::WrongEdge,
            DragRefusal::AlreadyActive,
            DragRefusal::FilesDisabled,
            DragRefusal::NoSlot,
            DragRefusal::CollectionFailed,
        ] {
            assert!(!refusal.as_str().is_empty());
        }
    }

    #[tokio::test]
    async fn a_drag_needs_a_free_outbound_slot() {
        let slots = Arc::new(Semaphore::new(MAX_CONCURRENT_SENDS));
        let mut permits = Vec::new();
        for _ in 0..MAX_CONCURRENT_SENDS {
            permits.push(take_drag_slot(&slots).expect("a slot must be free"));
        }
        // A drag holds its slot for the whole gesture: promising a drop the
        // daemon cannot stream is worse than cancelling it now.
        assert!(take_drag_slot(&slots).is_none());
        permits.clear();
        assert!(take_drag_slot(&slots).is_some());
    }

    #[test]
    fn a_hotkey_release_blocks_the_parked_position() {
        let visible = Rect::new(0, 0, 1920, 1080);
        let hit = visible;
        let edge = Edge::Right;
        // `stop_capture` parks the pointer `warp_inset_px` (11 px here) inside
        // the edge. A band check with a small margin would re-arm right away,
        // which is exactly the jitter that used to capture again.
        let parked = Point::new(1919 - 11, 540);
        assert!(!edge_rearmed(
            parked,
            visible,
            hit,
            edge,
            HOTKEY_REARM_INSET_PX
        ));
        assert!(edge_rearmed(
            Point::new(1700, 540),
            visible,
            hit,
            edge,
            HOTKEY_REARM_INSET_PX
        ));
    }

    #[tokio::test]
    async fn a_release_timeout_poisons_the_stream_and_skips_bye() {
        // A peer that stopped reading: the write never completes, so the frame
        // may be half in the socket buffer. `cleanup` gates the final `Bye` on
        // `stream_poisoned`: appending it would glue `Bye` to the fragment and
        // the peer would decode garbage instead of a clean EOF.
        let outcome = await_release(Duration::from_millis(20), std::future::pending()).await;
        assert_eq!(outcome, ReleaseOutcome::TimedOut);
        assert!(poisons_stream(outcome), "a timeout must poison the stream");

        assert!(poisons_stream(ReleaseOutcome::Failed));
        assert!(
            !poisons_stream(ReleaseOutcome::Sent),
            "a completed write leaves the stream reusable"
        );

        // The closing log line names the outcome, so a timeout and a refused
        // write do not read as the same event.
        assert_eq!(ReleaseOutcome::TimedOut.as_str(), "timed out");
        assert_eq!(ReleaseOutcome::Failed.as_str(), "failed");
        assert_eq!(ReleaseOutcome::Sent.as_str(), "sent");
    }

    #[tokio::test]
    async fn a_release_timeout_closes_the_session_without_being_fatal() {
        // A peer that stopped reading: the write never completes.
        let outcome = await_release(Duration::from_millis(20), std::future::pending()).await;
        assert_eq!(outcome, ReleaseOutcome::TimedOut);

        // The user-facing note must read like a hang-up, not like a fatal
        // engine failure: local input is already restored at this point.
        assert!(
            RELEASE_TIMEOUT_NOTE.contains("ввод"),
            "{RELEASE_TIMEOUT_NOTE}"
        );
        assert!(
            !RELEASE_TIMEOUT_NOTE.to_ascii_lowercase().contains("fatal"),
            "{RELEASE_TIMEOUT_NOTE}"
        );

        assert_eq!(
            await_release(Duration::from_millis(20), async { Ok(()) }).await,
            ReleaseOutcome::Sent
        );
        assert_eq!(
            await_release(Duration::from_millis(20), async {
                Err::<(), _>(tandem_net::NetError::Closed)
            })
            .await,
            ReleaseOutcome::Failed
        );
    }

    #[test]
    fn rearm_requires_leaving_the_taskbar_band() {
        // 1920x1080 with a 40 px taskbar: the visible edge ends at y = 1039,
        // the physical border is y = 1079.
        let displays = [DisplayInfo {
            id: 1,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
            dpi: 96,
        }];
        let visible = Rect::new(0, 0, 1920, 1040);
        let hit = edge_hit_bounds(visible, &displays, Edge::Bottom);
        assert_eq!(hit, Rect::new(0, 0, 1920, 1080));
        let margin = 1 + 8;

        // Parked just above the taskbar after a bottom return: still in band.
        assert!(!edge_rearmed(
            Point::new(960, 1037),
            visible,
            hit,
            Edge::Bottom,
            margin
        ));
        // On the taskbar row: still in band. Checking only the visible edge
        // would re-arm here, which is the bug this guards against.
        assert!(!edge_rearmed(
            Point::new(960, 1070),
            visible,
            hit,
            Edge::Bottom,
            margin
        ));
        assert!(!edge_hit(
            Point::new(960, 1070),
            visible,
            Edge::Bottom,
            margin
        ));
        // Moving well away re-arms.
        assert!(edge_rearmed(
            Point::new(960, 1000),
            visible,
            hit,
            Edge::Bottom,
            margin
        ));

        // Horizontal edges keep the old behaviour (the rects are equal).
        let full = Rect::new(0, 0, 1920, 1080);
        assert!(!edge_rearmed(
            Point::new(1919, 500),
            full,
            full,
            Edge::Right,
            margin
        ));
        assert!(edge_rearmed(
            Point::new(1900, 500),
            full,
            full,
            Edge::Right,
            margin
        ));
    }

    #[test]
    fn rearm_after_release_does_not_need_an_inward_move() {
        use std::time::{Duration, Instant};

        let visible = Rect::new(0, 0, 1920, 1040);
        let hit = Rect::new(0, 0, 1920, 1080);
        let margin = 1;
        let edge = Edge::Bottom;
        // Parked ~2 px inside the visible edge after a return.
        let parked = Point::new(960, 1037);
        let now = Instant::now();

        // Startup (no previous capture) still waits for an inward move.
        assert!(!rearm_allowed(
            None, now, parked, visible, hit, edge, margin
        ));

        // Immediately after a return the cooldown blocks a bounce.
        let shortly = now.checked_sub(Duration::from_millis(100)).unwrap();
        assert!(!rearm_allowed(
            Some(shortly),
            now,
            parked,
            visible,
            hit,
            edge,
            margin
        ));

        // Once the cooldown has passed, the same edge hit may arm without the
        // user first moving away from the border.
        let cooled = now.checked_sub(CAPTURE_COOLDOWN).unwrap();
        assert!(rearm_allowed(
            Some(cooled),
            now,
            parked,
            visible,
            hit,
            edge,
            margin
        ));

        // Moving away still arms before the cooldown.
        assert!(rearm_allowed(
            Some(shortly),
            now,
            Point::new(960, 900),
            visible,
            hit,
            edge,
            margin
        ));
    }

    #[test]
    fn input_queue_coalesces_pointer_samples_but_never_keys_or_buttons() {
        let mut queue = InputQueue::default();
        queue.push_mouse(Point::new(1, 1));
        queue.push_mouse(Point::new(2, 2));
        queue.push_event(InputEvent::Key {
            scancode: 0x1E,
            extended: false,
            up: false,
        });
        queue.push_event(InputEvent::Key {
            scancode: 0x1E,
            extended: false,
            up: true,
        });
        queue.push_mouse(Point::new(3, 3));
        queue.push_mouse(Point::new(4, 4));
        queue.push_event(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        });
        queue.push_event(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        });

        assert!(queue.has_event());
        let batch = queue.take_batch(MAX_INPUT_EVENTS_PER_FRAME);
        assert_eq!(batch.len(), 6);
        assert_eq!(
            batch[0],
            InputEvent::MouseAbs { x: 2, y: 2 },
            "older samples must coalesce"
        );
        assert_eq!(
            batch[1],
            InputEvent::Key {
                scancode: 0x1E,
                extended: false,
                up: false
            }
        );
        assert_eq!(
            batch[2],
            InputEvent::Key {
                scancode: 0x1E,
                extended: false,
                up: true
            }
        );
        assert_eq!(batch[3], InputEvent::MouseAbs { x: 4, y: 4 });
        assert_eq!(
            batch[4],
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true
            }
        );
        assert_eq!(
            batch[5],
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false
            }
        );
        assert!(queue.is_empty());
        assert!(!queue.has_event());
    }

    #[test]
    fn input_queue_batches_without_losing_or_reordering_events() {
        let mut queue = InputQueue::default();
        queue.push_mouse(Point::new(7, 7));
        for scancode in 0..300u16 {
            queue.push_event(InputEvent::Key {
                scancode,
                extended: false,
                up: false,
            });
        }
        let mut seen = Vec::new();
        while !queue.is_empty() {
            let batch = queue.take_batch(64);
            assert!(batch.len() <= 64, "batch must respect the frame budget");
            assert!(!batch.is_empty());
            seen.extend(batch);
        }
        assert_eq!(seen.len(), 301, "no key may be dropped");
        assert_eq!(seen[0], InputEvent::MouseAbs { x: 7, y: 7 });
        for (index, event) in seen.iter().skip(1).enumerate() {
            assert_eq!(
                *event,
                InputEvent::Key {
                    scancode: index as u16,
                    extended: false,
                    up: false
                },
                "key order must be preserved"
            );
        }
    }

    #[test]
    fn input_queue_flush_policy() {
        let mut queue = InputQueue::default();
        queue.push_mouse(Point::new(1, 2));
        assert!(!queue.has_event(), "a lone pointer sample is batched");
        assert!(queue.mouse_due(Duration::ZERO));
        assert!(!queue.mouse_due(Duration::from_secs(1)));
        queue.push_event(InputEvent::Wheel {
            vertical: 120,
            horizontal: 0,
        });
        assert!(queue.has_event(), "wheel/keys flush immediately");
        queue.clear();
        assert!(queue.is_empty());
    }

    #[test]
    fn accept_backoff_grows_and_is_capped() {
        assert_eq!(accept_retry_delay(1), Duration::from_millis(50));
        assert_eq!(accept_retry_delay(2), Duration::from_millis(100));
        assert_eq!(accept_retry_delay(3), Duration::from_millis(200));
        assert!(accept_retry_delay(4) > accept_retry_delay(3));
        // A listener that stays broken must not hammer the kernel nor stop
        // retrying: the delay is bounded at one second.
        assert_eq!(accept_retry_delay(6), Duration::from_secs(1));
        assert_eq!(accept_retry_delay(100_000), Duration::from_secs(1));
    }

    #[test]
    fn handshake_gate_limits_each_address_and_the_pool() {
        let gate = HandshakeGate::new();
        let ip = |last: u8| IpAddr::from([127, 0, 0, last]);
        let mut held = Vec::new();

        // One address may hold only its share of the pool.
        for index in 0..MAX_HANDSHAKES_PER_IP {
            held.push(
                gate.try_acquire(ip(1))
                    .unwrap_or_else(|_| panic!("slot {index} refused for the first address")),
            );
        }
        assert_eq!(gate.try_acquire(ip(1)).unwrap_err(), SlotRefusal::PerIp);

        // The per-address refusal returned its global permit: another address
        // still gets its share.
        held.push(gate.try_acquire(ip(2)).expect("second address"));
        for _ in 1..MAX_HANDSHAKES_PER_IP {
            held.push(gate.try_acquire(ip(2)).expect("second address"));
        }
        for address in 3..=(MAX_HANDSHAKES / MAX_HANDSHAKES_PER_IP) as u8 {
            for _ in 0..MAX_HANDSHAKES_PER_IP {
                held.push(gate.try_acquire(ip(address)).expect("fills the pool"));
            }
        }
        assert_eq!(held.len(), MAX_HANDSHAKES);
        // Every slot is taken: even a previously unseen address is refused.
        assert_eq!(gate.try_acquire(ip(200)).unwrap_err(), SlotRefusal::Global);

        // Releasing one handshake frees both the global slot and the address
        // count, so a reconnect from the same peer succeeds immediately.
        drop(held.remove(0));
        held.push(gate.try_acquire(ip(1)).expect("the freed slot is reusable"));
    }

    #[test]
    fn io_errors_in_the_session_log_are_english() {
        let direct = anyhow::Error::new(std::io::Error::from_raw_os_error(10054));
        let rendered = describe_anyhow(&direct);
        assert!(rendered.contains("os error 10054"), "{rendered}");
        assert!(rendered.is_ascii(), "{rendered}");
        assert!(!rendered.contains('\u{FFFD}'), "{rendered}");

        // TLS/read paths wrap the I/O error in a context; the downcast walks
        // the chain and still finds the OS code.
        use anyhow::Context as _;
        let contextual: anyhow::Error = Err::<(), _>(std::io::Error::from_raw_os_error(10054))
            .context("TLS handshake failed")
            .unwrap_err();
        let rendered = describe_anyhow(&contextual);
        assert!(rendered.contains("10054"), "{rendered}");
        assert!(rendered.is_ascii(), "{rendered}");
    }
}

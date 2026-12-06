//! Loopback JSON-line control API used by the GUI and the CLI.
//!
//! One JSON object per line in, one JSON object per line out. The listener is
//! bound to `127.0.0.1` and every request must carry the per-install token from
//! `%APPDATA%\Tandem\daemon.token`. See `docs/CONTROL_API.md` for the contract.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{json, Value};
use tandem_core::config::{Config, Role};
use tandem_core::device::DeviceIdentity;
use tandem_core::geometry::Edge;
use tandem_core::paths::Paths;
use tandem_net::{ClientStore, PairingState};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, warn};

use crate::approval::PairingQueue;
use crate::credentials::{parse_fingerprint, TrustedStore};
use crate::secondary::SecondaryControl;
use crate::state::{snapshot, AppState, SharedState, TrustedPeer};

/// Commands the active session accepts from the local control API.
#[derive(Debug, Clone)]
pub enum ControlCommand {
    /// Send files to the connected peer.
    SendFiles(Vec<PathBuf>),
    /// Release the remote screen immediately.
    ReleaseCapture,
    /// Close the session at the user's request (secondary only).
    Disconnect,
    /// Apply a new screen side to the live session.
    SetLayout(Edge),
}

/// Slot holding the current session's command sender.
pub type ControlSlot = Arc<Mutex<Option<mpsc::Sender<ControlCommand>>>>;

/// Everything a control request may need.
pub struct ControlContext {
    /// Role of this daemon.
    pub role: Role,
    /// Shared state.
    pub state: SharedState,
    /// Current session command channel.
    pub control: ControlSlot,
    /// Authorised clients (primary).
    pub clients: Arc<Mutex<ClientStore>>,
    /// Trusted primaries (secondary).
    pub credentials: Arc<Mutex<TrustedStore>>,
    /// Pairing code state (primary).
    pub pairing: Arc<Mutex<PairingState>>,
    /// Pending approval requests (primary).
    pub queue: Arc<PairingQueue>,
    /// Application paths.
    pub paths: Paths,
    /// The config file this daemon was started with.
    pub config_path: PathBuf,
    /// This installation's device identity, loaded once when the daemon
    /// started.
    ///
    /// The pairing/approval path must use this copy instead of reading
    /// `identity/device.json` again: a re-read could disagree with the identity
    /// the reconnect loop advertises, and file I/O does not belong on an async
    /// worker.
    pub device: DeviceIdentity,
    /// Per-install secret.
    pub token: String,
    /// Whether pairing is enabled in the config.
    pub allow_pairing: bool,
    /// Secondary session controller.
    pub secondary: Option<Arc<SecondaryControl>>,
    /// Raises the daemon-wide shutdown watch.
    ///
    /// The `shutdown` command must not stop the session, the listener and the
    /// discovery task while its own answer is still in flight: the GUI would
    /// see a broken pipe instead of `{"ok":true}` and would start the engine
    /// again. `handle` sends `true` here only after the reply is flushed.
    pub shutdown: watch::Sender<bool>,
}

impl ControlContext {
    fn is_primary(&self) -> bool {
        self.role.is_primary()
    }
}

/// Bind the loopback control listener.
///
/// Kept separate from [`serve`] so the daemon can prove the port is free
/// *before* touching the per-install token. A second engine must fail here
/// without rotating the secret that the running engine's clients are using.
pub async fn bind(port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind(("127.0.0.1", port)).await
}

/// Serve the control API on an already bound listener.
///
/// Publishes the bound port for the GUI/CLI, then returns it.
///
/// Returns `None` when the listener has no usable address, or when the port
/// file cannot be written: without that file the GUI can never find this
/// engine, so running on would be a half-working daemon. The failure is logged
/// with the path and the OS error and recorded in `state.last_error`; the
/// caller must treat `None` as fatal (see the integration report: `lib.rs`
/// currently maps it to port `0`).
pub fn serve(
    listener: TcpListener,
    ctx: Arc<ControlContext>,
    mut shutdown: watch::Receiver<bool>,
) -> Option<u16> {
    let bound = listener.local_addr().ok()?.port();
    if bound == 0 {
        return None;
    }
    let port_file = ctx.paths.control_port_file();
    // A file left behind by a killed engine would point the GUI at a dead port
    // while this one is starting; remove it before publishing.
    clear_port_file(&port_file);
    if let Err(write_error) = std::fs::write(&port_file, bound.to_string()) {
        let reason = tandem_net::describe_io("writing the control port file", &write_error);
        error!(
            path = %port_file.display(),
            port = bound,
            %reason,
            "cannot publish the control API port; the GUI cannot find this engine"
        );
        ctx.state.write().set_error(format!(
            "cannot publish the control API port {}: {reason}",
            port_file.display()
        ));
        clear_port_file(&port_file);
        return None;
    }

    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    // `Err` means the sender is gone: nothing can request a
                    // stop any more, so exit instead of spinning on a closed
                    // channel.
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    let Ok((stream, addr)) = accepted else { continue };
                    if !addr.ip().is_loopback() {
                        continue;
                    }
                    let ctx = Arc::clone(&ctx);
                    tokio::spawn(async move {
                        if let Err(io_error) = handle(stream, ctx).await {
                            debug!(
                                reason = %tandem_net::describe_io("control response", &io_error),
                                "control request failed"
                            );
                        }
                    });
                }
            }
        }
        // The port file must disappear with the engine: a stale file makes the
        // GUI spawn a second daemon instead of connecting to a live one.
        clear_port_file(&port_file);
        debug!("control API listener stopped");
    });
    Some(bound)
}

/// Remove the control-port file, ignoring "not found".
fn clear_port_file(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(io_error) if io_error.kind() == std::io::ErrorKind::NotFound => {}
        Err(io_error) => warn!(
            path = %path.display(),
            reason = %tandem_net::describe_io("removing the control port file", &io_error),
            "cannot remove a stale control port file"
        ),
    }
}

async fn handle(mut stream: TcpStream, ctx: Arc<ControlContext>) -> std::io::Result<()> {
    stream.set_nodelay(true).ok();
    let mut buffer = vec![0u8; 64 * 1024];
    let read = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buffer))
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(0);
    if read == 0 {
        return Ok(());
    }
    let request = String::from_utf8_lossy(&buffer[..read]);
    let line = request.lines().next().unwrap_or_default().trim();
    // Set by the `shutdown` command; acted on only after the reply is written.
    let mut stop_after_reply = false;
    let response = match serde_json::from_str::<Value>(line) {
        Ok(value) => execute(value, &ctx, &mut stop_after_reply).await,
        Err(e) => json!({"ok": false, "error": format!("invalid request: {e}")}),
    };
    let mut body = serde_json::to_vec(&response).unwrap_or_else(|_| b"{}".to_vec());
    body.push(b'\n');
    // Answer first, half-close second, stop third. Tearing the engine down
    // from inside the request handler would close this socket (and remove
    // `control.port`) before the caller could read its `{"ok":true}`.
    let written = stream.write_all(&body).await;
    stream.shutdown().await.ok();
    if stop_after_reply {
        info!("shutdown requested over the control API");
        // `Err` means nobody is listening any more, i.e. the engine has
        // already stopped: there is nothing left to signal.
        let _ = ctx.shutdown.send(true);
    }
    written?;
    Ok(())
}

/// Handle one request; `stop_after_reply` is set by `shutdown`.
async fn execute(request: Value, ctx: &ControlContext, stop_after_reply: &mut bool) -> Value {
    let supplied = request
        .get("token")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if !constant_time_equal(supplied, &ctx.token) {
        return json!({"ok": false, "error": "unauthorized"});
    }
    let command = request
        .get("cmd")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let device_id = request
        .get("device_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default();

    match command {
        "ping" => json!({"ok": true, "pong": true}),
        "status" => status(ctx),
        "shutdown" => {
            // Both roles may stop the engine; the caller already holds the
            // per-install token. `handle` raises the watch only after this
            // answer is on the wire, so the reply is never lost in the
            // teardown. A repeated request is harmless: the signal is
            // idempotent and a stopped listener simply refuses the connection.
            *stop_after_reply = true;
            json!({"ok": true})
        }
        "code" => {
            if !ctx.is_primary() {
                return json!({"ok": false, "error": "pairing codes are only available on the primary"});
            }
            if !ctx.allow_pairing {
                return json!({"ok": false, "error": "pairing is disabled in the config"});
            }
            let code = ctx.pairing.lock().generate();
            let seconds = ctx.pairing.lock().seconds_left();
            {
                let mut state = ctx.state.write();
                state.pairing_code = Some(code.clone());
                state.pairing_seconds_left = seconds;
            }
            json!({"ok": true, "code": code, "expires_in": seconds})
        }
        "approve" | "deny" => {
            if !ctx.is_primary() {
                return json!({"ok": false, "error": "pairing approval is only available on the primary"});
            }
            if device_id.is_empty() {
                return json!({"ok": false, "error": "device_id required"});
            }
            let resolved = if command == "approve" {
                ctx.queue.approve(device_id)
            } else {
                ctx.queue.deny(device_id)
            };
            if resolved {
                json!({"ok": true})
            } else {
                json!({"ok": false, "error": "no pending pairing request for that device"})
            }
        }
        "trusted" => {
            let state = snapshot(&ctx.state);
            let peers = trusted_view(ctx, &state);
            json!({"ok": true, "peers": peers})
        }
        "forget" => {
            if device_id.is_empty() {
                return json!({"ok": false, "error": "device_id required"});
            }
            if ctx.is_primary() {
                match ctx.clients.lock().revoke(device_id) {
                    Ok(true) => {
                        ctx.state.write().clear_error();
                        json!({"ok": true})
                    }
                    Ok(false) => json!({"ok": false, "error": "unknown device"}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                }
            } else {
                let forgotten = ctx.credentials.lock().forget(device_id);
                match forgotten {
                    Ok(true) => {
                        if let Some(secondary) = &ctx.secondary {
                            secondary.disconnect();
                        }
                        // `disconnect()` only clears the outer target; tell the
                        // live session to stop, otherwise the primary keeps the
                        // slot busy and the next pairing request is refused.
                        let sender = ctx.control.lock().clone();
                        if let Some(tx) = sender {
                            let _ = tx.send(ControlCommand::Disconnect).await;
                        }
                        let mut state = ctx.state.write();
                        // The old failure (for example "identity changed") is
                        // about the peer that was just forgotten. Leaving it on
                        // screen made the next pairing look broken.
                        state.clear_error();
                        state.set_status("не подключено");
                        drop(state);
                        json!({"ok": true})
                    }
                    Ok(false) => json!({"ok": false, "error": "unknown device"}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                }
            }
        }
        "probe" => {
            if ctx.is_primary() {
                return json!({"ok": false, "error": "probe is only available on the secondary"});
            }
            let config = match load_config(&ctx.config_path).await {
                Ok(config) => config,
                Err(error) => return json!({"ok": false, "error": error}),
            };
            let host = request
                .get("host")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| config.client.host.clone());
            let port = request
                .get("port")
                .and_then(|v| v.as_u64())
                .filter(|value| *value <= u16::MAX as u64)
                .map(|value| value as u16)
                .filter(|value| *value != 0)
                .unwrap_or(config.client.port);
            if host.trim().is_empty() || port == 0 {
                return json!({"ok": false, "error": "host and port are required"});
            }
            match crate::secondary::pair_probe(&config, &ctx.paths, &host, port).await {
                Ok(probe) => json!({
                    "ok": true,
                    "fingerprint": probe.fingerprint(),
                    "name": probe.server_name(),
                }),
                Err(error) => json!({"ok": false, "error": format!("{error:#}")}),
            }
        }
        "connect" => {
            if ctx.is_primary() {
                return json!({"ok": false, "error": "connect is only available on the secondary"});
            }
            let Some(secondary) = &ctx.secondary else {
                return json!({"ok": false, "error": "secondary controller is not running"});
            };
            let code = request
                .get("code")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if let Some(code) = code {
                let expected = request
                    .get("fingerprint")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                let Some(expected) = expected else {
                    return json!({
                        "ok": false,
                        "error": "fingerprint required; run probe and confirm it first"
                    });
                };
                let expected = expected.to_string();
                let config = match load_config(&ctx.config_path).await {
                    Ok(config) => config,
                    Err(error) => return json!({"ok": false, "error": error}),
                };
                let host = request
                    .get("host")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| config.client.host.clone());
                let port = request
                    .get("port")
                    .and_then(|v| v.as_u64())
                    .filter(|value| *value <= u16::MAX as u64)
                    .map(|value| value as u16)
                    .filter(|value| *value != 0)
                    .unwrap_or(config.client.port);
                if host.trim().is_empty() || port == 0 {
                    return json!({"ok": false, "error": "host and port are required"});
                }
                let paths = ctx.paths.clone();
                let credentials = Arc::clone(&ctx.credentials);
                let secondary = Arc::clone(secondary);
                let state = Arc::clone(&ctx.state);
                let code = code.to_string();
                state.write().set_status("сопряжение по коду…");
                tokio::spawn(async move {
                    match crate::secondary::pair_code_pinned(
                        &config, &paths, &host, port, &code, &expected,
                    )
                    .await
                    {
                        Ok((name, _fingerprint)) => match TrustedStore::load(&paths) {
                            Ok(store) => {
                                if let Some(peer) = store.preferred().cloned() {
                                    {
                                        let mut guard = credentials.lock();
                                        guard.upsert(peer.clone());
                                        guard.set_last_used(&peer.device_id);
                                        if let Err(error) = guard.save() {
                                            state.write().set_error(error.to_string());
                                        }
                                    }
                                    secondary.request(&peer.device_id);
                                    state
                                        .write()
                                        .set_status(format!("сопряжение с {name} завершено"));
                                } else {
                                    state.write().set_error(
                                        "pairing succeeded but no trusted peer was saved",
                                    );
                                }
                            }
                            Err(error) => state.write().set_error(error),
                        },
                        Err(error) => state
                            .write()
                            .set_error(format!("code pairing failed: {error:#}")),
                    }
                });
                return json!({"ok": true, "queued": true});
            }
            if device_id.is_empty() {
                // No id: the user typed the address of a primary this install
                // has never paired with. Ask that address for access instead of
                // failing with `device_id required` — this is the GUI's
                // "connect by IP" on a fresh install with discovery off.
                return connect_by_address(ctx, Arc::clone(secondary), &request).await;
            }
            // The address typed by the user (GUI "connect to IP", CLI
            // `--host/--port`). Without it the loop falls back to discovery and
            // then to `[client] host`, which is `127.0.0.1` by default.
            let endpoint = match requested_endpoint(&request) {
                Ok(endpoint) => endpoint,
                Err(error) => return json!({"ok": false, "error": error}),
            };
            // A request naming this machine would dial our own listener and
            // look like a pairing failure; refuse it with a clear message.
            if let Some(local) = local_device_id(&ctx.paths).await {
                if local == device_id {
                    return json!({"ok": false, "error": "cannot connect to this device"});
                }
            }
            secondary.request_at(device_id, endpoint);
            ctx.state
                .write()
                .set_status(format!("подключение к {device_id}"));
            json!({"ok": true})
        }
        "disconnect" => {
            let sender = ctx.control.lock().clone();
            if ctx.is_primary() {
                // A primary without a session has nothing to disconnect; do not
                // report success and overwrite the status with "disconnected".
                let Some(tx) = sender else {
                    return json!({"ok": false, "error": "no peer connected"});
                };
                match tx.send(ControlCommand::Disconnect).await {
                    Ok(()) => {
                        ctx.state.write().set_status("disconnected");
                        json!({"ok": true})
                    }
                    Err(_) => json!({"ok": false, "error": "session is closing"}),
                }
            } else {
                let Some(secondary) = &ctx.secondary else {
                    return json!({"ok": false, "error": "secondary controller is not running"});
                };
                secondary.disconnect();
                if let Some(tx) = sender {
                    let _ = tx.send(ControlCommand::Disconnect).await;
                }
                {
                    let mut state = ctx.state.write();
                    state.set_status("не подключено");
                    state.last_error = None;
                }
                json!({"ok": true})
            }
        }
        "layout" => layout(ctx, &request).await,
        "release" => {
            let sender = ctx.control.lock().clone();
            match sender {
                Some(tx) => match tx.send(ControlCommand::ReleaseCapture).await {
                    Ok(()) => json!({"ok": true}),
                    Err(_) => json!({"ok": false, "error": "session is closing"}),
                },
                None => json!({"ok": false, "error": "no peer connected"}),
            }
        }
        "send" => send(ctx, &request).await,
        "revoke" => revoke(ctx, &request, device_id),
        "clients" => {
            if !ctx.is_primary() {
                return json!({"ok": false, "error": "client management is only available on the primary"});
            }
            let clients = ctx.clients.lock();
            let list: Vec<Value> = clients
                .records()
                .iter()
                .map(|c| {
                    json!({
                        "device_id": c.device_id,
                        "device_name": c.device_name,
                        "created_at_ms": c.created_at_ms,
                        "last_seen_ms": c.last_seen_ms,
                    })
                })
                .collect();
            json!({"ok": true, "clients": list})
        }
        other => json!({"ok": false, "error": format!("unknown command: {other}")}),
    }
}

fn status(ctx: &ControlContext) -> Value {
    // Authentication updates `last_seen_ms` in memory only; persist it from
    // this polling path (rate-limited, on the blocking pool) so `clients.json`
    // stops saying "never seen" for a device that connects every day.
    flush_last_seen_in_background(ctx);
    let mut current = snapshot(&ctx.state);

    if ctx.is_primary() {
        let pairing = ctx.pairing.lock();
        match pairing.active_code() {
            Some(code) => {
                current.pairing_code = Some(code.to_string());
                current.pairing_seconds_left = pairing.seconds_left();
            }
            None => {
                current.pairing_code = None;
                current.pairing_seconds_left = 0;
            }
        }
        drop(pairing);
        // The queue is authoritative for a pending approval, not the cached
        // state field.
        current.pending_pairing = ctx.queue.pending();
    } else {
        current.pairing_code = None;
        current.pairing_seconds_left = 0;
        current.pending_pairing = None;
    }

    let trusted_ids = trusted_ids(ctx);
    let connected = current.peer.as_ref().map(|peer| peer.device_id.clone());
    let pending = current
        .pending_pairing
        .as_ref()
        .map(|pending| pending.device_id.clone());
    current.sync_discovered(&trusted_ids, connected.as_deref(), pending.as_deref());
    current.trusted = trusted_view(ctx, &current);

    // Keep the shared state consistent for consumers that read it directly.
    // Only derived fields are written back, so a concurrent discovery update
    // is never lost.
    {
        let mut guard = ctx.state.write();
        guard.sync_discovered(&trusted_ids, connected.as_deref(), pending.as_deref());
        guard.trusted = current.trusted.clone();
        guard.pending_pairing = current.pending_pairing.clone();
        guard.pairing_code = current.pairing_code.clone();
        guard.pairing_seconds_left = current.pairing_seconds_left;
    }
    json!({"ok": true, "state": current})
}

fn trusted_ids(ctx: &ControlContext) -> std::collections::HashSet<String> {
    if ctx.is_primary() {
        ctx.clients
            .lock()
            .records()
            .iter()
            .map(|record| record.device_id.clone())
            .collect()
    } else {
        ctx.credentials
            .lock()
            .peers()
            .iter()
            .map(|peer| peer.device_id.clone())
            .collect()
    }
}

fn trusted_view(ctx: &ControlContext, state: &AppState) -> Vec<TrustedPeer> {
    let connected = state.peer.as_ref().map(|peer| peer.device_id.clone());
    if ctx.is_primary() {
        let clients = ctx.clients.lock();
        clients
            .records()
            .iter()
            .map(|record| {
                let discovered = state
                    .discovered
                    .iter()
                    .find(|peer| peer.device_id == record.device_id);
                let peer = state
                    .peer
                    .as_ref()
                    .filter(|peer| peer.device_id == record.device_id);
                let (host, port, fingerprint) = match peer {
                    Some(peer) => {
                        let (host, port) = split_endpoint(&peer.addr);
                        (host, port, peer.fingerprint.clone())
                    }
                    None => match discovered {
                        Some(discovered) => (
                            discovered.host.clone(),
                            discovered.port,
                            discovered.fingerprint.clone(),
                        ),
                        None => (String::new(), 0, String::new()),
                    },
                };
                TrustedPeer {
                    device_id: record.device_id.clone(),
                    name: record.device_name.clone(),
                    host,
                    port,
                    fingerprint,
                    last_seen_ms: record.last_seen_ms.unwrap_or(record.created_at_ms),
                    connected: connected.as_deref() == Some(record.device_id.as_str()),
                }
            })
            .collect()
    } else {
        ctx.credentials
            .lock()
            .peers()
            .iter()
            .map(|peer| TrustedPeer {
                device_id: peer.device_id.clone(),
                name: peer.name.clone(),
                host: peer.host.clone(),
                port: peer.port,
                fingerprint: peer.fingerprint.clone(),
                last_seen_ms: peer.last_seen_ms,
                connected: connected.as_deref() == Some(peer.device_id.as_str()),
            })
            .collect()
    }
}

fn split_endpoint(addr: &str) -> (String, u16) {
    match addr.rsplit_once(':') {
        Some((host, port)) => (host.to_string(), port.parse().unwrap_or(0)),
        None => (addr.to_string(), 0),
    }
}

/// Minimum gap between two `last_seen_ms` flushes.
const LAST_SEEN_FLUSH_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Rate limit for the control API's `last_seen_ms` flush.
///
/// The interval starts only after a flush has *succeeded*. Stamping the time
/// before the write used to hide a failed (read-only directory, full disk) or
/// rejected flush for another five minutes, so `clients.json` kept saying
/// "never seen" for the rest of the day.
#[derive(Default)]
struct LastSeenFlushGate {
    /// When the last flush was persisted.
    last_success: Option<Instant>,
    /// A blocking write is queued; do not queue a second one.
    in_flight: bool,
}

impl LastSeenFlushGate {
    /// Reserve the gate, or `false` when a flush is too soon or already queued.
    fn try_begin(&mut self) -> bool {
        if self.in_flight {
            return false;
        }
        if let Some(at) = self.last_success {
            if at.elapsed() < LAST_SEEN_FLUSH_INTERVAL {
                return false;
            }
        }
        self.in_flight = true;
        true
    }

    /// Release the gate; only a successful write starts the interval.
    fn finish(&mut self, succeeded: bool) {
        self.in_flight = false;
        if succeeded {
            self.last_success = Some(Instant::now());
        }
    }
}

/// Flush state, process-wide on purpose: the interval only limits disk writes,
/// and one store per process is the normal case.
static LAST_SEEN_FLUSH: std::sync::OnceLock<Mutex<LastSeenFlushGate>> = std::sync::OnceLock::new();

/// Persist client `last_seen_ms` updates, at most once per interval.
///
/// `ClientStore::authorize` deliberately keeps `last_seen_ms` in memory: the
/// authentication path must not block a tokio worker on file I/O. The control
/// API is polled by the GUI, so it is a natural place to flush the timestamps
/// from the blocking pool.
fn flush_last_seen_in_background(ctx: &ControlContext) {
    if !ctx.is_primary() {
        return;
    }
    let gate = LAST_SEEN_FLUSH.get_or_init(|| Mutex::new(LastSeenFlushGate::default()));
    if !gate.lock().try_begin() {
        return;
    }
    let clients = Arc::clone(&ctx.clients);
    tokio::task::spawn_blocking(move || {
        let result = clients.lock().flush_last_seen();
        let gate = LAST_SEEN_FLUSH.get_or_init(|| Mutex::new(LastSeenFlushGate::default()));
        match result {
            Ok(_) => gate.lock().finish(true),
            Err(flush_error) => {
                // Keep the interval closed until a write actually succeeds.
                gate.lock().finish(false);
                warn!(%flush_error, "cannot persist client last_seen timestamps");
            }
        }
    });
}

/// Load `config.toml` without blocking the async control handler.
///
/// `connect` and `probe` are plain async tasks: a synchronous file read there
/// would stall whatever else shares the worker (a live session's heartbeat, for
/// instance). The small read runs on the blocking pool instead.
async fn load_config(path: &Path) -> std::result::Result<Config, String> {
    let path = path.to_path_buf();
    match tokio::task::spawn_blocking(move || Config::load(&path)).await {
        Ok(Ok(config)) => Ok(config),
        Ok(Err(error)) => Err(error.to_string()),
        Err(error) => Err(format!("config read task failed: {error}")),
    }
}

/// Parse a fingerprint the user confirmed out of band.
///
/// The probe reply is already `SHA256:<hex>`, but a fingerprint copied from
/// `tandem fingerprint` may be upper case, carry byte separators (`:`, `-`) or
/// omit the `SHA256:` prefix. All of those name the same certificate, so the
/// optional address form of `connect` accepts them instead of failing in the
/// TLS pin check with a confusing mismatch.
fn normalize_fingerprint(value: &str) -> Option<[u8; 32]> {
    let trimmed = value.trim();
    let hex = match trimmed.get(..7) {
        Some(prefix) if prefix.eq_ignore_ascii_case("SHA256:") => &trimmed[7..],
        _ => trimmed,
    };
    let compact: String = hex
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace() && *ch != ':' && *ch != '-')
        .collect();
    if compact.len() != 64 || !compact.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    parse_fingerprint(&compact)
}

/// Validate the optional `host`/`port` of a `connect` request.
///
/// Both are supplied together: a port without a host (or the reverse) is a
/// client bug and would silently dial the wrong endpoint. An empty host or a
/// port outside `1..=65535` is rejected before anything is dialled.
fn requested_endpoint(request: &Value) -> std::result::Result<Option<(String, u16)>, String> {
    let host = request
        .get("host")
        .map(|value| value.as_str().unwrap_or_default().trim().to_string());
    let port = request.get("port").map(|value| value.as_u64());
    match (host, port) {
        (None, None) => Ok(None),
        (Some(host), Some(Some(port))) => {
            if host.is_empty() {
                return Err("host must not be empty".to_string());
            }
            if !(1..=u16::MAX as u64).contains(&port) {
                return Err("port must be between 1 and 65535".to_string());
            }
            Ok(Some((host, port as u16)))
        }
        (Some(_), Some(None)) => Err("port must be between 1 and 65535".to_string()),
        (Some(_), None) => Err("port is required with host".to_string()),
        (None, Some(_)) => Err("host is required with port".to_string()),
    }
}

/// Read this installation's device id for the self-connect check.
///
/// The identity file is small and read-only here; the read runs on the blocking
/// pool so the control handler never stalls the runtime. A missing or corrupt
/// file means "unknown", and the loop's own check still applies.
async fn local_device_id(paths: &Paths) -> Option<String> {
    let path = paths.device_file();
    tokio::task::spawn_blocking(move || {
        let text = std::fs::read_to_string(&path).ok()?;
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        value
            .get("id")
            .and_then(|id| id.as_str())
            .map(str::to_string)
    })
    .await
    .ok()
    .flatten()
}

/// `connect {host, port}` without a `device_id`.
///
/// The user knows the other PC's address but not its id — the normal case on a
/// fresh install, or on a network where discovery is off. The request is not a
/// session yet: it is the same approval exchange as `tandem pair --request`
/// (`Hello` → `PairRequest` → wait for the human on the primary), so it is
/// answered immediately with `queued` and finished in the background. After
/// approval the token is saved and the reconnect loop dials the new peer.
///
/// Validation matches `probe`: an address is required (the configured
/// `[client] host` is `127.0.0.1` by default and would dial this machine), the
/// host must not be empty and the port must be in `1..=65535`.
///
/// The certificate `fingerprint` the user confirmed in the app is mandatory and
/// is checked before a `PairRequest` leaves the machine: the dialog names a
/// certificate, and without pinning a DNS/MITM answer could show the request on
/// a different primary. The same rule already applies to the code form above.
///
/// A primary whose `HelloAck` names our own `device_id` is refused as a
/// self-connect by [`crate::secondary::request_access`], because without a
/// `device_id` in the request the id is only known after the TLS hello.
async fn connect_by_address(
    ctx: &ControlContext,
    secondary: Arc<SecondaryControl>,
    request: &Value,
) -> Value {
    let (host, port) = match requested_endpoint(request) {
        Ok(Some(endpoint)) => endpoint,
        // No id and no address: there is nothing to dial, and the configured
        // address is deliberately not used here (it is `127.0.0.1` by default).
        Ok(None) => return json!({"ok": false, "error": "device_id or host and port required"}),
        Err(error) => return json!({"ok": false, "error": error}),
    };
    let Some(raw_fingerprint) = request
        .get("fingerprint")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return json!({
            "ok": false,
            "error": "fingerprint required; run probe and confirm it first"
        });
    };
    let Some(expected) = normalize_fingerprint(raw_fingerprint) else {
        return json!({
            "ok": false,
            "error": "fingerprint is invalid; run probe and confirm it first"
        });
    };
    let config = match load_config(&ctx.config_path).await {
        Ok(config) => config,
        Err(error) => return json!({"ok": false, "error": error}),
    };
    let credentials = Arc::clone(&ctx.credentials);
    let state = Arc::clone(&ctx.state);
    // The identity loaded at start-up, not a fresh read: the id must match the
    // one the reconnect loop sends in `Hello`.
    let device = ctx.device.clone();
    // `host` is user input and may hold anything; filter it before the log.
    let logged_host = crate::state::log_text(&host);
    state
        .write()
        .set_status(format!("запрос доступа к {host}:{port}"));
    tokio::spawn(async move {
        match crate::secondary::request_access(
            &config,
            &device,
            &credentials,
            &host,
            port,
            Some(expected),
        )
        .await
        {
            Ok(peer) => {
                // The token is remembered; the reconnect loop dials the saved
                // endpoint on the next wake-up.
                {
                    let mut guard = state.write();
                    guard.last_error = None;
                    guard.set_status(format!("сопряжение с {} завершено", peer.name));
                }
                secondary.request(&peer.device_id);
            }
            Err(error) => {
                warn!(
                    host = %logged_host,
                    port,
                    "connect by address failed; the reason is shown in the app"
                );
                let mut guard = state.write();
                guard.set_error(format!("{error:#}"));
                // Only clear the status we just claimed: a live session keeps
                // its own text.
                if guard.peer.is_none() {
                    guard.set_status("не подключено");
                }
            }
        }
    });
    json!({"ok": true, "queued": true})
}

async fn layout(ctx: &ControlContext, request: &Value) -> Value {
    // The side is the primary's view of where the second screen sits. A
    // secondary has no say in it: previously this saved the side, reported ok
    // and did nothing, so the GUI showed a layout that never took effect.
    if !ctx.is_primary() {
        return json!({
            "ok": false,
            "error": "the primary owns the screen side; change the layout on the primary"
        });
    }
    let Some(raw) = request.get("side").and_then(|v| v.as_str()) else {
        return json!({"ok": false, "error": "side required (left, right, top or bottom)"});
    };
    let side = match raw.to_ascii_lowercase().as_str() {
        "left" => Edge::Left,
        "right" => Edge::Right,
        "top" => Edge::Top,
        "bottom" => Edge::Bottom,
        other => {
            return json!({
                "ok": false,
                "error": format!("unknown side '{other}'; use left, right, top or bottom")
            })
        }
    };
    // The read-modify-write of `config.toml` is a blocking file operation; do
    // it on the blocking pool instead of stalling the control/event loop.
    let path = ctx.config_path.clone();
    let saved = tokio::task::spawn_blocking(move || {
        let mut config = Config::load(&path)?;
        config.layout.side = side;
        config.save(&path)
    })
    .await;
    match saved {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return json!({"ok": false, "error": error.to_string()}),
        Err(error) => {
            return json!({"ok": false, "error": format!("config write task failed: {error}")})
        }
    }
    let name = crate::primary::layout_name(side);
    ctx.state.write().layout_side = name.to_string();
    let sender = ctx.control.lock().clone();
    if let Some(tx) = sender {
        let _ = tx.send(ControlCommand::SetLayout(side)).await;
    }
    json!({"ok": true, "side": name})
}

async fn send(ctx: &ControlContext, request: &Value) -> Value {
    let paths: Vec<PathBuf> = request
        .get("paths")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    if paths.is_empty() {
        return json!({"ok": false, "error": "no paths supplied"});
    }
    if paths.iter().any(|p| !p.exists()) {
        return json!({"ok": false, "error": "one or more paths do not exist"});
    }
    let sender = ctx.control.lock().clone();
    match sender {
        Some(tx) => match tx.send(ControlCommand::SendFiles(paths)).await {
            Ok(()) => json!({"ok": true, "queued": true}),
            Err(_) => json!({"ok": false, "error": "session is closing"}),
        },
        None => json!({"ok": false, "error": "no peer connected"}),
    }
}

fn revoke(ctx: &ControlContext, request: &Value, device_id: &str) -> Value {
    if !ctx.is_primary() {
        return json!({"ok": false, "error": "client management is only available on the primary"});
    }
    let all = request
        .get("all")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if all {
        match ctx.clients.lock().revoke_all() {
            Ok(()) => json!({"ok": true, "revoked": "all"}),
            Err(e) => json!({"ok": false, "error": e.to_string()}),
        }
    } else if device_id.is_empty() {
        json!({"ok": false, "error": "device_id or all=true required"})
    } else {
        match ctx.clients.lock().revoke(device_id) {
            Ok(true) => json!({"ok": true, "revoked": device_id}),
            Ok(false) => json!({"ok": false, "error": "unknown device"}),
            Err(e) => json!({"ok": false, "error": e.to_string()}),
        }
    }
}

fn constant_time_equal(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::PairingQueue;
    use crate::credentials::TrustedStore;
    use crate::state::AppState;
    use tandem_net::ClientStore;

    #[test]
    fn endpoint_split_handles_ipv4() {
        assert_eq!(
            split_endpoint("192.168.1.20:24800"),
            ("192.168.1.20".to_string(), 24800)
        );
        assert_eq!(split_endpoint("nonsense"), ("nonsense".to_string(), 0));
    }

    #[test]
    fn token_comparison_is_length_safe() {
        assert!(constant_time_equal("abc", "abc"));
        assert!(!constant_time_equal("abc", "abd"));
        assert!(!constant_time_equal("abc", "ab"));
    }

    #[test]
    fn connect_endpoint_is_validated() {
        let valid = serde_json::json!({"host": " 10.0.0.5 ", "port": 24800});
        assert_eq!(
            requested_endpoint(&valid).unwrap(),
            Some(("10.0.0.5".to_string(), 24_800))
        );
        // Omitting both is how the GUI asks for discovery.
        assert_eq!(requested_endpoint(&serde_json::json!({})).unwrap(), None);

        let empty = serde_json::json!({"host": "   ", "port": 24800});
        assert!(requested_endpoint(&empty).unwrap_err().contains("host"));
        for port in [0u64, 65_536, 100_000] {
            let bad = serde_json::json!({"host": "10.0.0.5", "port": port});
            assert!(
                requested_endpoint(&bad).unwrap_err().contains("port"),
                "port {port} must be rejected"
            );
        }
        // Half an address is a client bug, not a discoverable default.
        assert!(requested_endpoint(&serde_json::json!({"host": "10.0.0.5"})).is_err());
        assert!(requested_endpoint(&serde_json::json!({"port": 24800})).is_err());
    }

    #[test]
    fn fingerprints_are_normalised_before_pinning() {
        let hex = "ab".repeat(32);
        let canonical = format!("SHA256:{hex}");
        let expected = parse_fingerprint(&canonical).expect("canonical fingerprint");

        assert_eq!(normalize_fingerprint(&canonical), Some(expected));
        assert_eq!(
            normalize_fingerprint(&format!("sha256:{}", hex.to_ascii_uppercase())),
            Some(expected),
            "the prefix and hex digits are case-insensitive"
        );
        // Byte separators and stray whitespace name the same certificate.
        let separated = (0..32).map(|_| "AB").collect::<Vec<_>>().join(":");
        assert_eq!(normalize_fingerprint(&separated), Some(expected));
        assert_eq!(
            normalize_fingerprint(&format!("  {canonical}  ")),
            Some(expected)
        );

        assert_eq!(normalize_fingerprint(""), None);
        assert_eq!(normalize_fingerprint("SHA256:nothex"), None);
        assert_eq!(normalize_fingerprint(&"ab".repeat(31)), None);
        assert_eq!(normalize_fingerprint(&format!("{hex}zz")), None);
    }

    #[test]
    fn last_seen_flush_interval_starts_after_a_successful_write() {
        let mut gate = LastSeenFlushGate::default();
        assert!(gate.try_begin(), "the first poll may flush");
        assert!(!gate.try_begin(), "only one write at a time");

        // A failed write must not wait for the full interval again.
        gate.finish(false);
        assert!(
            gate.try_begin(),
            "a failed flush is retried on the next poll"
        );

        gate.finish(true);
        assert!(
            !gate.try_begin(),
            "a successful flush suppresses the next one for the interval"
        );
    }

    fn test_context(paths: Paths, shutdown: watch::Sender<bool>) -> ControlContext {
        let state: SharedState = Arc::new(parking_lot::RwLock::new(AppState::new(
            "primary", "TEST", "mock",
        )));
        ControlContext {
            role: Role::Primary,
            state,
            control: Arc::new(Mutex::new(None)),
            clients: Arc::new(Mutex::new(ClientStore::empty(paths.clients_file()))),
            credentials: Arc::new(Mutex::new(TrustedStore::empty(paths.client_file()))),
            pairing: Arc::new(Mutex::new(PairingState::new(Duration::from_secs(300), 5))),
            queue: Arc::new(PairingQueue::new()),
            paths,
            config_path: PathBuf::new(),
            device: DeviceIdentity::generate("TEST"),
            token: "test-token".to_string(),
            allow_pairing: true,
            secondary: None,
            shutdown,
        }
    }

    async fn ping(port: u16) -> Value {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("control port is listening");
        stream
            .write_all(b"{\"cmd\":\"ping\",\"token\":\"test-token\"}\n")
            .await
            .expect("write");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.expect("read");
        serde_json::from_slice(&response).expect("json reply")
    }

    #[tokio::test]
    async fn serve_publishes_and_removes_the_port_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        // A file left by a killed engine must be replaced, not trusted.
        std::fs::write(paths.control_port_file(), "stale").unwrap();
        let listener = bind(0).await.expect("bind");
        let (shutdown, receiver) = watch::channel(false);
        // The context gets the same sender: a `shutdown` command must stop the
        // listener this test is watching, not a private channel.
        let port = serve(
            listener,
            Arc::new(test_context(paths.clone(), shutdown.clone())),
            receiver,
        )
        .expect("the control API must bind");
        assert_eq!(
            std::fs::read_to_string(paths.control_port_file()).expect("port file"),
            port.to_string()
        );
        let reply = tokio::time::timeout(Duration::from_secs(2), ping(port))
            .await
            .expect("the advertised port must answer");
        assert_eq!(reply["ok"], true);

        shutdown.send(true).unwrap();
        let removed = async {
            for _ in 0..200 {
                if !paths.control_port_file().exists() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            false
        }
        .await;
        assert!(removed, "the port file must disappear on shutdown");
    }

    #[test]
    fn clearing_a_missing_port_file_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.port");
        clear_port_file(&path);
        std::fs::write(&path, "24802").unwrap();
        clear_port_file(&path);
        assert!(!path.exists());
    }
}

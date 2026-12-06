//! Shared, serializable state exposed by the control API.
//!
//! The module also hosts [`Heartbeat`], the liveness monitor both session
//! loops run on their tick: it is not part of the serialized payload, but it
//! is the one piece of per-session state both sides must compute identically.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::RwLock;
use serde::Serialize;

/// Shared state handle.
pub type SharedState = Arc<RwLock<AppState>>;

/// Information about the connected peer.
#[derive(Debug, Clone, Serialize, Default)]
pub struct PeerInfo {
    /// Friendly name.
    pub name: String,
    /// Socket address.
    pub addr: String,
    /// Stable device id.
    pub device_id: String,
    /// Pinned certificate fingerprint (empty on the primary, which does not
    /// authenticate the secondary with a certificate).
    pub fingerprint: String,
}

/// One transfer shown in the app.
#[derive(Debug, Clone, Serialize)]
pub struct TransferInfo {
    /// Transfer id.
    pub id: u64,
    /// `send` or `receive`.
    pub direction: &'static str,
    /// Number of files.
    pub files: usize,
    /// Total bytes.
    pub total_bytes: u64,
    /// Bytes already transferred.
    pub transferred: u64,
    /// `pending`, `active`, `done` or `failed`.
    pub status: &'static str,
    /// Optional detail.
    pub detail: String,
}

/// A peer seen through LAN discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscoveredPeer {
    /// Stable device id from the announcement.
    pub device_id: String,
    /// Friendly name from the announcement.
    pub name: String,
    /// `primary` or `secondary`.
    pub role: String,
    /// Source address of the announcement.
    pub host: String,
    /// TCP port the peer advertises.
    pub port: u16,
    /// `SHA256:<hex>` of the peer's certificate, as claimed by the peer.
    pub fingerprint: String,
    /// Peer's software version.
    pub version: String,
    /// When the last announcement was received (UNIX ms).
    pub last_seen_ms: u64,
    /// Whether the peer is in the local trusted store.
    pub trusted: bool,
    /// Whether pairing with this peer is currently possible.
    pub pairing_open: bool,
}

/// A peer with a saved token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrustedPeer {
    /// Stable device id.
    pub device_id: String,
    /// Friendly name.
    pub name: String,
    /// Last known host.
    pub host: String,
    /// Last known TCP port.
    pub port: u16,
    /// `SHA256:<hex>` fingerprint pinned at pairing time.
    pub fingerprint: String,
    /// Last successful contact (UNIX ms).
    pub last_seen_ms: u64,
    /// Whether this peer is the current session peer.
    pub connected: bool,
}

/// A pairing request waiting for a human decision on the primary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingPairing {
    /// Stable device id of the requester.
    pub device_id: String,
    /// Friendly name shown to the user.
    pub name: String,
    /// Socket address the request came from.
    pub addr: String,
    /// `SHA256:<hex>` of the requester's certificate.
    pub fingerprint: String,
    /// When the request arrived (UNIX ms).
    pub requested_at_ms: u64,
}

/// Drag-and-drop state shown by the app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DragState {
    /// Whether a drag is in progress.
    pub active: bool,
    /// Number of files being dragged.
    pub files: usize,
    /// Total payload size.
    pub total_bytes: u64,
    /// `offer`, `hover`, `drop` or `cancel`.
    pub phase: &'static str,
}

/// Everything the in-app control panel renders.
#[derive(Debug, Clone, Serialize)]
pub struct AppState {
    /// `primary` or `secondary`.
    pub role: &'static str,
    /// Human-readable device name.
    pub device_name: String,
    /// Tandem version.
    pub version: String,
    /// Platform backend.
    pub platform: String,
    /// High-level status string.
    pub status: String,
    /// Connected peer, if any.
    pub peer: Option<PeerInfo>,
    /// Display layout reported by the connected peer.
    pub peer_displays: Vec<tandem_core::geometry::DisplayInfo>,
    /// Who is driving the pointer.
    ///
    /// On the primary this means "the local user is controlling the peer"; on
    /// the secondary it means "the peer is controlling this machine". The GUI
    /// labels the two cases differently; the JSON field stays `captured` for
    /// compatibility.
    pub captured: bool,
    /// Configured layout side.
    pub layout_side: String,
    /// Clipboard events applied/sent.
    pub clipboard_events: u64,
    /// Last measured RTT in milliseconds.
    pub rtt_ms: Option<u64>,
    /// Number of monitors attached.
    pub monitors: usize,
    /// Virtual desktop size, e.g. `5120×1440`.
    pub desktop: String,
    /// Recent transfers (newest last).
    pub transfers: Vec<TransferInfo>,
    /// UNIX milliseconds at startup.
    pub started_at_ms: u64,
    /// Last error shown to the user.
    pub last_error: Option<String>,
    /// Pairing code for the primary, if active.
    pub pairing_code: Option<String>,
    /// Seconds until the pairing code expires.
    pub pairing_seconds_left: u64,
    /// Peers seen through LAN discovery.
    pub discovered: Vec<DiscoveredPeer>,
    /// Peers with a saved token (primary: clients; secondary: primaries).
    pub trusted: Vec<TrustedPeer>,
    /// Pairing request waiting for approval (primary).
    pub pending_pairing: Option<PendingPairing>,
    /// Current drag-and-drop, if any.
    pub drag: Option<DragState>,
}

impl AppState {
    /// Create initial state for a running daemon.
    pub fn new(role: &'static str, device_name: impl Into<String>, platform: &str) -> Self {
        Self {
            role,
            device_name: device_name.into(),
            version: tandem_core::version::VERSION.to_string(),
            platform: platform.to_string(),
            status: "starting".to_string(),
            peer: None,
            peer_displays: Vec::new(),
            captured: false,
            layout_side: "right".to_string(),
            clipboard_events: 0,
            rtt_ms: None,
            monitors: 1,
            desktop: String::new(),
            transfers: Vec::new(),
            started_at_ms: now_ms(),
            last_error: None,
            pairing_code: None,
            pairing_seconds_left: 0,
            discovered: Vec::new(),
            trusted: Vec::new(),
            pending_pairing: None,
            drag: None,
        }
    }

    /// Update the status line.
    pub fn set_status(&mut self, status: impl Into<String>) {
        self.status = status.into();
    }

    /// Clear everything that describes a live peer session and show `status`.
    ///
    /// A session that ended must not leave `peer`/`captured` behind: the GUI
    /// would keep showing the old peer as connected and the secondary would
    /// look like the remote machine still owns the cursor.
    pub fn end_session(&mut self, status: impl Into<String>) {
        self.peer = None;
        self.peer_displays.clear();
        self.captured = false;
        self.rtt_ms = None;
        // Nothing can finish once the session that owned the transfer is gone.
        // Leaving the card `active` shows a progress bar that never moves again.
        self.fail_active_transfers(TRANSFER_SESSION_LOST);
        self.set_status(status);
    }

    /// Record an error for the app.
    ///
    /// Peer-supplied text is stripped of control characters and capped so it
    /// cannot forge log lines or inject terminal escapes.
    pub fn set_error(&mut self, error: impl Into<String>) {
        self.last_error = Some(clean_text(&error.into()));
    }

    /// Clear the last error after the cause is gone (forget, reconnect).
    pub fn clear_error(&mut self) {
        self.last_error = None;
    }

    /// Update the monitor summary shown in the app.
    pub fn set_displays(&mut self, displays: &[tandem_core::geometry::DisplayInfo]) {
        self.monitors = displays.len().max(1);
        if let Some(bounds) = tandem_core::geometry::virtual_bounds(displays) {
            self.desktop = format!("{}×{}", bounds.width, bounds.height);
        }
    }

    /// Find a transfer by direction and the id of the side that numbered it.
    ///
    /// Both peers number their transfers independently and both start at 1, so
    /// the numeric id alone is ambiguous: a receive and a send can share it.
    pub fn transfer_mut(&mut self, direction: &str, id: u64) -> Option<&mut TransferInfo> {
        self.transfers
            .iter_mut()
            .find(|transfer| transfer.id == id && transfer.direction == direction)
    }

    /// Upsert a transfer entry and cap the list at 20 entries.
    ///
    /// The key is `(direction, id)`: the two directions number their transfers
    /// separately, so an outgoing `1` must not overwrite an incoming `1`.
    pub fn upsert_transfer(&mut self, transfer: TransferInfo) {
        if let Some(existing) = self
            .transfers
            .iter_mut()
            .find(|t| t.id == transfer.id && t.direction == transfer.direction)
        {
            *existing = transfer;
        } else {
            self.transfers.push(transfer);
            if self.transfers.len() > 20 {
                self.transfers.remove(0);
            }
        }
    }

    /// Mark every unfinished transfer failed with `reason`.
    ///
    /// Called when the session that owned the cards ended: a transfer cannot
    /// make progress any more, so leaving the card `active` would show a
    /// progress bar that never moves. `done` cards are left alone (a send that
    /// already received `FileResult { ok: true }` has finished), and a card that
    /// already failed keeps its more specific reason.
    pub fn fail_active_transfers(&mut self, reason: &str) {
        let reason = clean_text(reason);
        for transfer in &mut self.transfers {
            if is_unfinished(transfer.status) {
                transfer.status = "failed";
                transfer.detail = reason.clone();
            }
        }
    }

    /// Mark one `(direction, id)` card failed with `reason`.
    ///
    /// Used by the per-transfer abort paths (a failed chunk write, a stale
    /// incoming transfer): only the card the error belongs to changes, so a
    /// concurrent transfer in the other direction keeps its progress. `done`
    /// and already `failed` cards are not rewritten.
    pub fn fail_transfer(&mut self, direction: &str, id: u64, reason: &str) {
        let reason = clean_text(reason);
        if let Some(transfer) = self.transfer_mut(direction, id) {
            if is_unfinished(transfer.status) {
                transfer.status = "failed";
                transfer.detail = reason;
            }
        }
    }

    /// Mark discovered peers with their trust state.
    ///
    /// `connected` is the device id of the current session peer; every other
    /// peer is considered pairable. `pending` is the device id of a request
    /// waiting for approval; that peer is not advertised as pairable again.
    pub fn sync_discovered(
        &mut self,
        trusted_ids: &HashSet<String>,
        connected: Option<&str>,
        pending: Option<&str>,
    ) {
        for peer in &mut self.discovered {
            peer.trusted = trusted_ids.contains(&peer.device_id);
            peer.pairing_open = Some(peer.device_id.as_str()) != connected
                && Some(peer.device_id.as_str()) != pending;
        }
    }
}

/// Cards in these states can still change; `done`/`failed` are terminal.
fn is_unfinished(status: &str) -> bool {
    status == "pending" || status == "active"
}

/// Strip control characters and cap the length of user-facing text.
///
/// The same rule as [`AppState::set_error`]: peer-supplied or disk error text
/// must not be able to forge log lines or inject terminal escapes, and a card
/// detail is rendered verbatim by the app.
pub(crate) fn clean_text(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(512).collect()
}

/// Peer-supplied text rendered for a WARN/ERROR log line.
///
/// [`clean_text`] removes the newline, tab and escape characters a peer would
/// use to forge a log entry or paint a terminal; on top of that every
/// non-ASCII character becomes `?` and the result is capped, so the log stays
/// grep-able ASCII regardless of the language the peer writes in. The text the
/// user should see still goes through [`AppState::set_error`] /
/// [`AppState::fail_transfer`], which keep it readable.
pub(crate) fn log_text(text: &str) -> String {
    clean_text(text)
        .chars()
        .map(|c| if c.is_ascii() { c } else { '?' })
        .take(200)
        .collect()
}

/// Current UNIX time in milliseconds.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

/// Consecutive missed heartbeat intervals a peer is allowed before the
/// session is declared dead.
///
/// A session task that was not polled (one long blocking call) counts at most
/// one miss when it resumes, so a stall is forgiven; a peer that really stopped
/// answering still trips the limit on the next intervals.
const MAX_MISSED_PONGS: u32 = 3;

/// Verdict of one [`Heartbeat::check`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeartbeatStatus {
    /// The peer answered within the last interval.
    Alive,
    /// Another interval passed without a `Pong`. The session stays up; the
    /// caller only logs the growing counter.
    Missed {
        /// Intervals observed without a `Pong` since the last one.
        missed: u32,
    },
    /// The peer has been silent for at least `dead_after` *and* for
    /// `MAX_MISSED_PONGS` observed intervals.
    Dead {
        /// Consecutive missed intervals at the moment of the verdict.
        missed: u32,
    },
}

/// Ping/pong liveness monitor shared by the primary and secondary sessions.
///
/// The contract is deliberately conservative about when a peer is "dead":
///
/// - the clock that matters is the time since the last `Pong`, and nothing
///   else resets it (any other inbound traffic is not evidence of liveness);
/// - a miss is counted only when the *session loop* observes an interval
///   without a `Pong`, at most one per interval. A blocking call that keeps
///   the loop off the runtime for several seconds therefore produces a single
///   miss, not three, so it cannot be mistaken for a dead peer;
/// - the session is declared dead only when both `MAX_MISSED_PONGS` misses
///   were observed and the peer has been silent for `dead_after`.
///
/// Pings are due once per `interval`; the id is monotonic and only used for
/// `Pong` correlation in the log.
pub(crate) struct Heartbeat {
    interval: Duration,
    dead_after: Duration,
    last_pong: Instant,
    last_ping: Instant,
    ping_id: u64,
    /// Intervals observed without a `Pong` since the last one.
    missed: u32,
    /// When the current gap was counted, so a single long stall is counted
    /// once instead of once per tick.
    gap_at: Option<Instant>,
}

impl Heartbeat {
    /// Start monitoring a freshly established session.
    ///
    /// `dead_after` is raised to [`MAX_MISSED_PONGS`] intervals: the verdict
    /// needs that many *observed* misses, so a shorter deadline could never be
    /// honoured (and would lie about the worst case). The clamp is logged once
    /// per session instead of rejecting the config, so a config that used to
    /// start keeps starting.
    pub(crate) fn new(interval: Duration, dead_after: Duration, now: Instant) -> Self {
        let floor = interval.saturating_mul(MAX_MISSED_PONGS);
        let dead_after = if dead_after < floor {
            tracing::warn!(
                interval_ms = interval.as_millis() as u64,
                configured_ms = dead_after.as_millis() as u64,
                effective_ms = floor.as_millis() as u64,
                "network.dead_after_ms is shorter than the heartbeat verdict needs; using the floor"
            );
            floor
        } else {
            dead_after
        };
        Self {
            interval,
            dead_after,
            last_pong: now,
            last_ping: now,
            ping_id: 0,
            missed: 0,
            gap_at: None,
        }
    }

    /// Record a `Pong`; this is the only event that clears the miss counter.
    pub(crate) fn on_pong(&mut self, now: Instant) {
        self.last_pong = now;
        self.missed = 0;
        self.gap_at = None;
    }

    /// The next `Ping` id, when one is due.
    ///
    /// Returns `Some(id)` at most once per interval so the caller can write the
    /// frame without consulting the clock again. The ping is sent slightly
    /// before the deadline (90% of the interval) so that a healthy `Pong`
    /// arrives *inside* the interval; otherwise every interval would count one
    /// boundary miss and log a warning on a perfectly live link.
    pub(crate) fn due_ping(&mut self, now: Instant) -> Option<u64> {
        let lead = self.interval / 10;
        let due = self.interval.saturating_sub(lead);
        if now.saturating_duration_since(self.last_ping) < due {
            return None;
        }
        self.last_ping = now;
        self.ping_id = self.ping_id.wrapping_add(1);
        Some(self.ping_id)
    }

    /// Consecutive intervals observed without a `Pong`.
    #[cfg(test)]
    pub(crate) fn missed(&self) -> u32 {
        self.missed
    }

    /// Effective dead-peer deadline after the three-interval floor.
    #[cfg(test)]
    pub(crate) fn dead_after(&self) -> Duration {
        self.dead_after
    }

    /// Classify the peer for this tick.
    ///
    /// Cheap: called every 2 ms. Only a new interval boundary changes the
    /// state, so the caller can log on `Missed` without a separate rate limit.
    pub(crate) fn check(&mut self, now: Instant) -> HeartbeatStatus {
        let since_pong = now.saturating_duration_since(self.last_pong);
        if since_pong < self.interval {
            if self.missed != 0 {
                self.missed = 0;
                self.gap_at = None;
            }
            return HeartbeatStatus::Alive;
        }
        let new_gap = self
            .gap_at
            .map(|at| now.saturating_duration_since(at) >= self.interval)
            .unwrap_or(true);
        if new_gap {
            self.missed = self.missed.saturating_add(1);
            self.gap_at = Some(now);
        }
        if self.missed >= MAX_MISSED_PONGS && since_pong >= self.dead_after {
            HeartbeatStatus::Dead {
                missed: self.missed,
            }
        } else if new_gap {
            HeartbeatStatus::Missed {
                missed: self.missed,
            }
        } else {
            HeartbeatStatus::Alive
        }
    }
}

#[cfg(test)]
mod heartbeat_tests {
    use super::{Heartbeat, HeartbeatStatus, MAX_MISSED_PONGS};
    use std::time::{Duration, Instant};

    fn monitor(at: Instant) -> Heartbeat {
        Heartbeat::new(Duration::from_millis(100), Duration::from_millis(300), at)
    }

    #[test]
    fn a_short_dead_timeout_is_raised_to_three_intervals() {
        // 100 ms heartbeat with a configured 150 ms deadline: the session needs
        // three observed misses, so the effective deadline is 300 ms. The
        // daemon clamps instead of rejecting the config.
        let start = Instant::now();
        let mut heartbeat = Heartbeat::new(
            Duration::from_millis(100),
            Duration::from_millis(150),
            start,
        );
        assert_eq!(heartbeat.dead_after(), Duration::from_millis(300));
        // Two observed misses by 200 ms: a 150 ms deadline would already have
        // killed the peer here if it were honoured.
        for step in [100u64, 200] {
            assert_ne!(
                heartbeat.check(start + Duration::from_millis(step)),
                HeartbeatStatus::Dead {
                    missed: MAX_MISSED_PONGS
                }
            );
        }
        assert!(matches!(
            heartbeat.check(start + Duration::from_millis(301)),
            HeartbeatStatus::Dead { .. }
        ));

        // A deadline that already covers three intervals is kept as configured.
        let generous = Heartbeat::new(
            Duration::from_millis(100),
            Duration::from_millis(2_000),
            start,
        );
        assert_eq!(generous.dead_after(), Duration::from_millis(2_000));
    }

    #[test]
    fn pongs_keep_the_session_alive() {
        let start = Instant::now();
        let mut heartbeat = Heartbeat::new(
            Duration::from_millis(100),
            Duration::from_millis(300),
            start,
        );
        let mut step = Duration::ZERO;
        for _ in 0..30 {
            step += Duration::from_millis(100);
            heartbeat.on_pong(start + step);
            assert_eq!(heartbeat.check(start + step), HeartbeatStatus::Alive);
        }
    }

    #[test]
    fn one_long_stall_is_forgiven() {
        // A blocking call keeps the loop off the runtime for 6.5 s: on resume
        // exactly one interval boundary was observed, so the peer is not dead.
        let start = Instant::now();
        let mut heartbeat = Heartbeat::new(Duration::from_secs(2), Duration::from_secs(6), start);
        assert_eq!(
            heartbeat.check(start + Duration::from_millis(6500)),
            HeartbeatStatus::Missed { missed: 1 }
        );
        // A following Pong (the frame was already buffered) clears it.
        let resumed = start + Duration::from_millis(6501);
        heartbeat.on_pong(resumed);
        assert_eq!(
            heartbeat.check(resumed + Duration::from_millis(50)),
            HeartbeatStatus::Alive
        );
    }

    #[test]
    fn a_silent_peer_dies_only_after_the_dead_timeout() {
        let start = Instant::now();
        let mut heartbeat = Heartbeat::new(
            Duration::from_millis(100),
            Duration::from_millis(300),
            start,
        );
        // Polled every 50 ms like the session tick: nothing before dead_after.
        for step in 1..6 {
            let elapsed = Duration::from_millis(step * 50);
            assert_ne!(
                heartbeat.check(start + elapsed),
                HeartbeatStatus::Dead {
                    missed: MAX_MISSED_PONGS
                },
                "declared dead before dead_after at {elapsed:?}"
            );
        }
        let verdict = heartbeat.check(start + Duration::from_millis(300));
        assert_eq!(
            verdict,
            HeartbeatStatus::Dead {
                missed: MAX_MISSED_PONGS
            }
        );
    }

    #[test]
    fn a_pong_resets_the_dead_countdown() {
        let start = Instant::now();
        let mut heartbeat = monitor(start);
        assert_eq!(
            heartbeat.check(start + Duration::from_millis(100)),
            HeartbeatStatus::Missed { missed: 1 }
        );
        heartbeat.on_pong(start + Duration::from_millis(150));
        assert_eq!(heartbeat.missed(), 0);
        assert_eq!(
            heartbeat.check(start + Duration::from_millis(200)),
            HeartbeatStatus::Alive
        );
        assert_eq!(
            heartbeat.check(start + Duration::from_millis(260)),
            HeartbeatStatus::Missed { missed: 1 }
        );
    }

    #[test]
    fn pings_are_due_once_per_interval() {
        let start = Instant::now();
        let mut heartbeat = monitor(start);
        assert_eq!(heartbeat.due_ping(start), None);
        assert_eq!(
            heartbeat.due_ping(start + Duration::from_millis(100)),
            Some(1)
        );
        assert_eq!(heartbeat.due_ping(start + Duration::from_millis(150)), None);
        assert_eq!(
            heartbeat.due_ping(start + Duration::from_millis(201)),
            Some(2)
        );
    }
}

/// Reason written on a card whose session ended before the transfer did.
///
/// Shared by [`AppState::end_session`] and both session loops so an interrupted
/// transfer always reads the same in the app.
pub const TRANSFER_SESSION_LOST: &str = "соединение потеряно; передача прервана";

/// Clone a snapshot for serialization.
pub fn snapshot(state: &SharedState) -> AppState {
    state.read().clone()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use super::*;

    #[test]
    fn transfers_are_capped() {
        let mut state = AppState::new("primary", "PC", "mock");
        for id in 0..25 {
            state.upsert_transfer(TransferInfo {
                id,
                direction: "send",
                files: 1,
                total_bytes: 10,
                transferred: 0,
                status: "pending",
                detail: String::new(),
            });
        }
        assert_eq!(state.transfers.len(), 20);
        assert_eq!(state.transfers.first().unwrap().id, 5);
    }

    #[test]
    fn upsert_updates_existing() {
        let mut state = AppState::new("primary", "PC", "mock");
        let mut transfer = TransferInfo {
            id: 1,
            direction: "send",
            files: 1,
            total_bytes: 10,
            transferred: 0,
            status: "pending",
            detail: String::new(),
        };
        state.upsert_transfer(transfer.clone());
        transfer.transferred = 5;
        state.upsert_transfer(transfer);
        assert_eq!(state.transfers.len(), 1);
        assert_eq!(state.transfers[0].transferred, 5);
    }

    #[test]
    fn the_same_id_in_both_directions_is_two_transfers() {
        // Both sides start their ids at 1, so an active send and an active
        // receive can legitimately share the number. They must not overwrite
        // each other's progress or status.
        let mut state = AppState::new("primary", "PC", "mock");
        state.upsert_transfer(TransferInfo {
            id: 1,
            direction: "send",
            files: 1,
            total_bytes: 100,
            transferred: 40,
            status: "active",
            detail: String::new(),
        });
        state.upsert_transfer(TransferInfo {
            id: 1,
            direction: "receive",
            files: 1,
            total_bytes: 200,
            transferred: 10,
            status: "active",
            detail: String::new(),
        });
        assert_eq!(state.transfers.len(), 2);

        // A progress update touches only its own direction.
        if let Some(transfer) = state.transfer_mut("receive", 1) {
            transfer.transferred = 150;
        }
        let send = state.transfer_mut("send", 1).expect("send card");
        assert_eq!(send.transferred, 40);
        assert_eq!(send.total_bytes, 100);
        let receive = state.transfer_mut("receive", 1).expect("receive card");
        assert_eq!(receive.transferred, 150);
        assert_eq!(receive.total_bytes, 200);

        // Upserting one direction replaces only that card.
        state.upsert_transfer(TransferInfo {
            id: 1,
            direction: "send",
            files: 1,
            total_bytes: 100,
            transferred: 100,
            status: "done",
            detail: "ok".to_string(),
        });
        assert_eq!(state.transfers.len(), 2);
        assert_eq!(state.transfer_mut("send", 1).unwrap().status, "done");
        assert_eq!(state.transfer_mut("receive", 1).unwrap().status, "active");
    }

    #[test]
    fn serializes_contract_field_names() {
        let mut state = AppState::new("secondary", "PC", "mock");
        state.discovered.push(DiscoveredPeer {
            device_id: "id".to_string(),
            name: "A".to_string(),
            role: "primary".to_string(),
            host: "127.0.0.1".to_string(),
            port: 24800,
            fingerprint: "SHA256:00".to_string(),
            version: "0.2.0".to_string(),
            last_seen_ms: 1,
            trusted: false,
            pairing_open: true,
        });
        state.drag = Some(DragState {
            active: true,
            files: 1,
            total_bytes: 2,
            phase: "hover",
        });
        let value = serde_json::to_value(&state).unwrap();
        for key in [
            "role",
            "device_name",
            "version",
            "platform",
            "status",
            "peer",
            "peer_displays",
            "captured",
            "layout_side",
            "clipboard_events",
            "rtt_ms",
            "monitors",
            "desktop",
            "started_at_ms",
            "last_error",
            "pairing_code",
            "pairing_seconds_left",
            "transfers",
            "discovered",
            "trusted",
            "pending_pairing",
            "drag",
        ] {
            assert!(value.get(key).is_some(), "missing field {key}");
        }
        let discovered = &value["discovered"][0];
        for key in [
            "device_id",
            "name",
            "role",
            "host",
            "port",
            "fingerprint",
            "version",
            "last_seen_ms",
            "trusted",
            "pairing_open",
        ] {
            assert!(discovered.get(key).is_some(), "missing discovered.{key}");
        }
        assert_eq!(value["drag"]["phase"], "hover");
    }

    #[test]
    fn sync_discovered_marks_trust_and_connection() {
        let mut state = AppState::new("primary", "PC", "mock");
        for id in ["a", "b"] {
            state.discovered.push(DiscoveredPeer {
                device_id: id.to_string(),
                name: id.to_string(),
                role: "secondary".to_string(),
                host: "127.0.0.1".to_string(),
                port: 1,
                fingerprint: String::new(),
                version: String::new(),
                last_seen_ms: 0,
                trusted: false,
                pairing_open: true,
            });
        }
        let mut ids = HashSet::new();
        ids.insert("a".to_string());
        state.sync_discovered(&ids, Some("a"), None);
        assert!(state.discovered[0].trusted);
        assert!(!state.discovered[0].pairing_open);
        assert!(!state.discovered[1].trusted);
        assert!(state.discovered[1].pairing_open);
    }

    #[test]
    fn end_session_clears_peer_state_and_status() {
        let mut state = AppState::new("secondary", "PC", "mock");
        state.peer = Some(PeerInfo {
            name: "PRIMARY".to_string(),
            addr: "192.168.1.10:24800".to_string(),
            device_id: "dev".to_string(),
            fingerprint: String::new(),
        });
        state.peer_displays = vec![tandem_core::geometry::DisplayInfo {
            id: 1,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
            dpi: 96,
        }];
        state.captured = true;
        state.rtt_ms = Some(4);
        state.set_status("подключено к PRIMARY");

        state.end_session("не подключено");

        assert!(state.peer.is_none());
        assert!(state.peer_displays.is_empty());
        assert!(!state.captured);
        assert!(state.rtt_ms.is_none());
        assert_eq!(state.status, "не подключено");
    }

    #[test]
    fn fail_active_transfers_fails_unfinished_and_spares_done() {
        let mut state = AppState::new("primary", "PC", "mock");
        for (id, direction, status) in [
            (1u64, "send", "pending"),
            (2, "send", "active"),
            (1, "receive", "active"),
            (3, "receive", "done"),
            (4, "send", "failed"),
        ] {
            state.upsert_transfer(TransferInfo {
                id,
                direction,
                files: 1,
                total_bytes: 10,
                transferred: 5,
                status,
                detail: "old".to_string(),
            });
        }

        state.fail_active_transfers("прервано");

        assert_eq!(state.transfer_mut("send", 1).unwrap().status, "failed");
        assert_eq!(state.transfer_mut("send", 2).unwrap().status, "failed");
        assert_eq!(state.transfer_mut("receive", 1).unwrap().status, "failed");
        assert_eq!(state.transfer_mut("receive", 1).unwrap().detail, "прервано");
        // A finished send must not turn red, and a specific reason survives.
        assert_eq!(state.transfer_mut("receive", 3).unwrap().status, "done");
        assert_eq!(state.transfer_mut("receive", 3).unwrap().detail, "old");
        assert_eq!(state.transfer_mut("send", 4).unwrap().status, "failed");
        assert_eq!(state.transfer_mut("send", 4).unwrap().detail, "old");
    }

    #[test]
    fn fail_transfer_touches_only_the_named_card() {
        let mut state = AppState::new("secondary", "PC", "mock");
        state.upsert_transfer(TransferInfo {
            id: 1,
            direction: "receive",
            files: 1,
            total_bytes: 500,
            transferred: 10,
            status: "active",
            detail: String::new(),
        });
        state.upsert_transfer(TransferInfo {
            id: 1,
            direction: "send",
            files: 1,
            total_bytes: 500,
            transferred: 300,
            status: "active",
            detail: String::new(),
        });

        state.fail_transfer("receive", 1, "запись не удалась");

        assert_eq!(state.transfer_mut("receive", 1).unwrap().status, "failed");
        assert_eq!(
            state.transfer_mut("receive", 1).unwrap().detail,
            "запись не удалась"
        );
        assert_eq!(state.transfer_mut("send", 1).unwrap().status, "active");
        assert_eq!(state.transfer_mut("send", 1).unwrap().transferred, 300);

        // An unknown id changes nothing and does not create a card.
        state.fail_transfer("receive", 9, "?");
        assert_eq!(state.transfers.len(), 2);
    }

    #[test]
    fn log_text_removes_everything_that_could_forge_a_log_line() {
        let hostile = "line1\nline2\r\x1b[31mпривет\t!";
        let rendered = log_text(hostile);
        assert_eq!(rendered, "line1line2[31m??????!");
        assert!(rendered.is_ascii());
    }

    #[test]
    fn end_session_fails_an_active_transfer() {
        let mut state = AppState::new("secondary", "PC", "mock");
        state.upsert_transfer(TransferInfo {
            id: 4,
            direction: "receive",
            files: 1,
            total_bytes: 1_000,
            transferred: 400,
            status: "active",
            detail: "приём…".to_string(),
        });

        state.end_session("не подключено");

        let card = state.transfer_mut("receive", 4).expect("card");
        assert_eq!(card.status, "failed");
        assert_eq!(card.detail, TRANSFER_SESSION_LOST);
    }
}

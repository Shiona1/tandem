//! Approval-based pairing: one pending request, a human decision, no auto-approve.
//!
//! The primary keeps at most one pending [`PairRequest`](tandem_proto::Message)
//! at a time. The requested connection waits on a oneshot channel that the
//! control API resolves with `approve` or `deny`; if the waiter is dropped (the
//! peer hung up) the pending entry is cleared so a later session can request.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::oneshot;
use tracing::debug;

use crate::state::PendingPairing;

/// Minimum time between two requests from the same device.
pub const REQUEST_COOLDOWN: Duration = Duration::from_secs(5);

/// Why a request was refused before it reached the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairReject {
    /// Another request is already waiting for a decision.
    Busy,
    /// This device asked recently.
    RateLimited,
}

impl PairReject {
    /// Reason sent to the requesting peer.
    pub fn reason(self) -> &'static str {
        match self {
            PairReject::Busy => "another pairing request is pending on the primary",
            PairReject::RateLimited => "too many pairing requests; try again later",
        }
    }
}

/// The user's decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairReply {
    /// Issue a token and persist the client.
    Approve,
    /// Refuse and close.
    Deny,
}

/// Result of waiting for a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    /// The user approved.
    Approve,
    /// The user denied.
    Deny,
    /// Nobody decided within the timeout.
    Timeout,
    /// The pending entry was removed (another request replaced it, or the
    /// primary is shutting down).
    Cancelled,
}

#[derive(Debug)]
struct Pending {
    info: PendingPairing,
    reply: oneshot::Sender<PairReply>,
}

/// A registered request waiting for the user.
pub struct PairWaiter {
    queue: Arc<PairingQueue>,
    device_id: String,
    rx: Option<oneshot::Receiver<PairReply>>,
}

impl PairWaiter {
    /// Wait up to `timeout` for the user's decision.
    pub async fn wait(mut self, timeout: Duration) -> WaitOutcome {
        let Some(rx) = self.rx.take() else {
            return WaitOutcome::Cancelled;
        };
        let outcome = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(PairReply::Approve)) => WaitOutcome::Approve,
            Ok(Ok(PairReply::Deny)) => WaitOutcome::Deny,
            Ok(Err(_)) => WaitOutcome::Cancelled,
            Err(_) => WaitOutcome::Timeout,
        };
        // Approve/deny already removed the entry; this clears a timed out or
        // cancelled one.
        self.queue.clear_if(&self.device_id);
        outcome
    }
}

impl Drop for PairWaiter {
    fn drop(&mut self) {
        self.queue.clear_if(&self.device_id);
    }
}

impl std::fmt::Debug for PairWaiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairWaiter")
            .field("device_id", &self.device_id)
            .finish_non_exhaustive()
    }
}

/// Single-slot queue with a per-device cooldown.
#[derive(Debug, Default)]
pub struct PairingQueue {
    pending: Mutex<Option<Pending>>,
    cooldown: Mutex<HashMap<String, Instant>>,
}

impl PairingQueue {
    /// Create an empty queue.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a request, refusing busy/duplicate/rapid ones.
    pub fn enqueue(self: &Arc<Self>, info: PendingPairing) -> Result<PairWaiter, PairReject> {
        let now = Instant::now();
        let mut cooldown = self.cooldown.lock();
        cooldown.retain(|_, seen| now.duration_since(*seen) < REQUEST_COOLDOWN);
        if let Some(seen) = cooldown.get(&info.device_id) {
            if now.duration_since(*seen) < REQUEST_COOLDOWN {
                return Err(PairReject::RateLimited);
            }
        }

        let mut pending = self.pending.lock();
        if pending.is_some() {
            return Err(PairReject::Busy);
        }
        let (tx, rx) = oneshot::channel();
        *pending = Some(Pending {
            info: info.clone(),
            reply: tx,
        });
        cooldown.insert(info.device_id.clone(), now);
        drop(pending);
        drop(cooldown);
        debug!(device = %info.device_id, "pairing request queued");
        Ok(PairWaiter {
            queue: Arc::clone(self),
            device_id: info.device_id,
            rx: Some(rx),
        })
    }

    /// Approve the pending request. Returns false when there is none.
    pub fn approve(&self, device_id: &str) -> bool {
        self.resolve(device_id, PairReply::Approve)
    }

    /// Deny the pending request. Returns false when there is none.
    pub fn deny(&self, device_id: &str) -> bool {
        self.resolve(device_id, PairReply::Deny)
    }

    fn resolve(&self, device_id: &str, reply: PairReply) -> bool {
        let pending = {
            let mut guard = self.pending.lock();
            let matches = guard
                .as_ref()
                .map(|pending| pending.info.device_id == device_id)
                .unwrap_or(false);
            if !matches {
                return false;
            }
            guard.take()
        };
        let Some(pending) = pending else {
            return false;
        };
        let _ = pending.reply.send(reply);
        true
    }

    /// The request currently waiting for a decision.
    pub fn pending(&self) -> Option<PendingPairing> {
        self.pending
            .lock()
            .as_ref()
            .map(|pending| pending.info.clone())
    }

    /// Remove a pending request if it belongs to `device_id`.
    pub fn clear_if(&self, device_id: &str) {
        let mut guard = self.pending.lock();
        let matches = guard
            .as_ref()
            .map(|pending| pending.info.device_id == device_id)
            .unwrap_or(false);
        if matches {
            *guard = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::now_ms;

    fn request(device: &str) -> PendingPairing {
        PendingPairing {
            device_id: device.to_string(),
            name: "LAPTOP".to_string(),
            addr: "127.0.0.1:5555".to_string(),
            fingerprint: format!("SHA256:{}", "00".repeat(32)),
            requested_at_ms: now_ms(),
        }
    }

    #[test]
    fn only_one_request_is_pending() {
        let queue = Arc::new(PairingQueue::new());
        let waiter = queue.enqueue(request("a")).unwrap();
        assert_eq!(queue.pending().unwrap().device_id, "a");
        assert_eq!(queue.enqueue(request("b")).unwrap_err(), PairReject::Busy);
        drop(waiter);
        assert!(queue.pending().is_none());
        assert!(queue.enqueue(request("b")).is_ok());
    }

    #[tokio::test]
    async fn approve_resolves_the_waiter() {
        let queue = Arc::new(PairingQueue::new());
        let waiter = queue.enqueue(request("a")).unwrap();
        assert!(queue.approve("a"));
        assert_eq!(queue.pending(), None);
        assert_eq!(
            waiter.wait(Duration::from_secs(1)).await,
            WaitOutcome::Approve
        );
    }

    #[tokio::test]
    async fn deny_resolves_with_deny() {
        let queue = Arc::new(PairingQueue::new());
        let waiter = queue.enqueue(request("a")).unwrap();
        assert!(queue.deny("a"));
        assert_eq!(waiter.wait(Duration::from_secs(1)).await, WaitOutcome::Deny);
    }

    #[tokio::test]
    async fn wrong_device_is_not_resolved() {
        let queue = Arc::new(PairingQueue::new());
        let waiter = queue.enqueue(request("a")).unwrap();
        assert!(!queue.approve("b"));
        assert!(queue.pending().is_some());
        assert!(queue.deny("a"));
        assert_eq!(waiter.wait(Duration::from_secs(1)).await, WaitOutcome::Deny);
    }

    #[tokio::test]
    async fn timeout_clears_the_slot() {
        let queue = Arc::new(PairingQueue::new());
        let waiter = queue.enqueue(request("a")).unwrap();
        assert_eq!(
            waiter.wait(Duration::from_millis(10)).await,
            WaitOutcome::Timeout
        );
        assert!(queue.pending().is_none());
        // The cooldown still applies to the same device.
        assert_eq!(
            queue.enqueue(request("a")).unwrap_err(),
            PairReject::RateLimited
        );
        // A different device is not rate limited.
        assert!(queue.enqueue(request("b")).is_ok());
    }

    #[test]
    fn dropped_waiter_frees_the_slot() {
        let queue = Arc::new(PairingQueue::new());
        let waiter = queue.enqueue(request("a")).unwrap();
        drop(waiter);
        assert!(queue.pending().is_none());
    }
}

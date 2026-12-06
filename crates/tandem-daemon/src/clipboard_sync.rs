//! Clipboard offer/pull state machine with echo suppression.
//!
//! Both sides use the same type. It is deliberately free of I/O so the
//! interesting rules (hash checks, offsets, sequence ordering) are unit-tested.

use std::collections::HashMap;

use tandem_core::clipboard::ClipboardSnapshot;
use tandem_proto::message::{ClipboardOffer, Message};
use tandem_proto::ClipboardKind;

/// Size of one clipboard chunk on the wire.
pub const CHUNK_SIZE: usize = 32 * 1024;

/// Maximum number of outbound offers remembered for retries.
const MAX_PENDING_OFFERS: usize = 4;

#[derive(Debug)]
struct Inbound {
    seq: u64,
    expected_hash: String,
    expected_len: u64,
    buffer: Vec<u8>,
}

/// Result of feeding an event into the state machine.
#[derive(Debug)]
pub enum ClipboardAction {
    /// Nothing to do.
    None,
    /// Send this message to the peer.
    Send(Message),
    /// Write this snapshot to the local clipboard.
    Apply(ClipboardSnapshot),
}

/// Clipboard synchronisation state for one session.
#[derive(Debug)]
pub struct ClipboardSync {
    enabled: bool,
    max_bytes: u64,
    next_seq: u64,
    pending: HashMap<u64, ClipboardSnapshot>,
    inbound: Option<Inbound>,
    last_applied: Option<[u8; 32]>,
    last_applied_at: Option<std::time::Instant>,
}

const ECHO_TTL: std::time::Duration = std::time::Duration::from_secs(60);

impl ClipboardSync {
    /// Create a synchroniser.
    pub fn new(enabled: bool, max_bytes: u64) -> Self {
        Self {
            enabled,
            max_bytes,
            next_seq: 0,
            pending: HashMap::new(),
            inbound: None,
            last_applied: None,
            last_applied_at: None,
        }
    }

    /// Note a payload applied from the peer so it is not echoed back.
    pub fn mark_applied(&mut self, snapshot: &ClipboardSnapshot) {
        self.last_applied = Some(snapshot.hash);
        self.last_applied_at = Some(std::time::Instant::now());
    }

    fn recently_applied(&self, hash: &[u8; 32]) -> bool {
        self.last_applied == Some(*hash)
            && self
                .last_applied_at
                .map(|at| at.elapsed() < ECHO_TTL)
                .unwrap_or(false)
    }

    /// Handle a local clipboard change. Returns an offer to send.
    pub fn local_changed(&mut self, snapshot: ClipboardSnapshot) -> ClipboardAction {
        if !self.enabled || snapshot.kind != ClipboardKind::Text {
            return ClipboardAction::None;
        }
        if snapshot.data.len() as u64 > self.max_bytes {
            return ClipboardAction::None;
        }
        if self.recently_applied(&snapshot.hash) {
            return ClipboardAction::None;
        }
        // Empty text is not interesting and some applications emit it spuriously.
        if snapshot.data.is_empty() {
            return ClipboardAction::None;
        }

        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        let seq = self.next_seq;
        if self.pending.len() >= MAX_PENDING_OFFERS {
            if let Some(oldest) = self.pending.keys().min().copied() {
                self.pending.remove(&oldest);
            }
        }
        self.pending.insert(seq, snapshot.clone());

        ClipboardAction::Send(Message::ClipboardOffer(ClipboardOffer {
            seq,
            kind: snapshot.kind,
            sha256: snapshot.hash_hex(),
            len: snapshot.data.len() as u64,
        }))
    }

    /// Handle an offer from the peer, returning a request if we want it.
    pub fn on_offer(&mut self, offer: &ClipboardOffer) -> ClipboardAction {
        if !self.enabled || offer.kind != ClipboardKind::Text {
            return ClipboardAction::None;
        }
        if offer.len > self.max_bytes || offer.len == 0 {
            return ClipboardAction::None;
        }
        // Already have this exact content.
        if let Some(bytes) = tandem_core::clipboard::hex_decode(&offer.sha256) {
            if bytes.len() == 32 {
                let mut hash = [0u8; 32];
                hash.copy_from_slice(&bytes);
                if self.recently_applied(&hash) {
                    return ClipboardAction::None;
                }
            }
        }
        if let Some(current) = &self.inbound {
            if offer.seq <= current.seq {
                return ClipboardAction::None;
            }
        }
        self.inbound = Some(Inbound {
            seq: offer.seq,
            expected_hash: offer.sha256.clone(),
            expected_len: offer.len,
            buffer: Vec::with_capacity(offer.len as usize),
        });
        ClipboardAction::Send(Message::ClipboardRequest { seq: offer.seq })
    }

    /// Handle a data chunk.
    pub fn on_chunk(
        &mut self,
        seq: u64,
        offset: u64,
        data: &[u8],
    ) -> Result<ClipboardAction, String> {
        let Some(inbound) = self.inbound.as_mut() else {
            return Ok(ClipboardAction::None);
        };
        if inbound.seq != seq {
            return Ok(ClipboardAction::None);
        }
        if offset != inbound.buffer.len() as u64 {
            return Err(format!(
                "clipboard chunk out of order: got offset {offset}, expected {}",
                inbound.buffer.len()
            ));
        }
        if inbound.buffer.len() + data.len() > inbound.expected_len as usize {
            return Err("clipboard payload exceeds announced length".to_string());
        }
        inbound.buffer.extend_from_slice(data);
        if inbound.buffer.len() as u64 != inbound.expected_len {
            return Ok(ClipboardAction::None);
        }

        let mut inbound = self.inbound.take().expect("checked above");
        let hash = tandem_core::clipboard::sha256(&inbound.buffer);
        let hash_hex = tandem_core::clipboard::hex(&hash);
        if hash_hex != inbound.expected_hash {
            return Err("clipboard SHA-256 mismatch".to_string());
        }
        if std::str::from_utf8(&inbound.buffer).is_err() {
            return Err("clipboard text is not valid UTF-8".to_string());
        }
        let snapshot =
            ClipboardSnapshot::from_bytes(ClipboardKind::Text, std::mem::take(&mut inbound.buffer));
        self.last_applied = Some(snapshot.hash);
        self.last_applied_at = Some(std::time::Instant::now());
        Ok(ClipboardAction::Apply(snapshot))
    }

    /// Handle a request for one of our offers.
    pub fn on_request(&mut self, seq: u64) -> ClipboardAction {
        let Some(snapshot) = self.pending.get(&seq) else {
            return ClipboardAction::None;
        };
        if snapshot.data.is_empty() {
            return ClipboardAction::None;
        }
        // Return a single chunk. The caller may call `next_chunk` repeatedly.
        ClipboardAction::Send(Message::ClipboardChunk {
            seq,
            offset: 0,
            data: snapshot.data[..snapshot.data.len().min(CHUNK_SIZE)].to_vec(),
        })
    }

    /// Build the chunk at `offset` for an existing offer.
    pub fn chunk_at(&self, seq: u64, offset: usize) -> Option<Message> {
        let snapshot = self.pending.get(&seq)?;
        if offset >= snapshot.data.len() {
            return None;
        }
        let end = (offset + CHUNK_SIZE).min(snapshot.data.len());
        Some(Message::ClipboardChunk {
            seq,
            offset: offset as u64,
            data: snapshot.data[offset..end].to_vec(),
        })
    }

    /// Total length of a pending offer.
    pub fn pending_len(&self, seq: u64) -> Option<usize> {
        self.pending.get(&seq).map(|s| s.data.len())
    }

    /// Drop pending data after a successful transfer (best effort).
    pub fn finish(&mut self, seq: u64) {
        self.pending.remove(&seq);
    }

    /// Whether the synchroniser is enabled.
    pub fn enabled(&self) -> bool {
        self.enabled
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use super::*;

    fn offer(seq: u64, text: &str) -> ClipboardOffer {
        ClipboardOffer {
            seq,
            kind: ClipboardKind::Text,
            sha256: tandem_core::clipboard::hex(&tandem_core::clipboard::sha256(text.as_bytes())),
            len: text.len() as u64,
        }
    }

    #[test]
    fn full_transfer_between_two_syncs() {
        let mut sender = ClipboardSync::new(true, 1024 * 1024);
        let mut receiver = ClipboardSync::new(true, 1024 * 1024);
        let action = sender.local_changed(ClipboardSnapshot::text("hello world"));
        let ClipboardAction::Send(Message::ClipboardOffer(offer)) = action else {
            panic!("expected offer");
        };

        let ClipboardAction::Send(Message::ClipboardRequest { seq }) = receiver.on_offer(&offer)
        else {
            panic!("expected request");
        };
        assert_eq!(seq, offer.seq);

        let mut offset = 0;
        while let Some(Message::ClipboardChunk { data, .. }) = sender.chunk_at(seq, offset) {
            let start = offset;
            offset += data.len();
            match receiver.on_chunk(seq, start as u64, &data).unwrap() {
                ClipboardAction::Apply(snapshot) => {
                    assert_eq!(snapshot.as_text(), Some("hello world"));
                    break;
                }
                ClipboardAction::None => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        // Echo suppression: local change with the same content must not offer.
        assert!(matches!(
            receiver.local_changed(ClipboardSnapshot::text("hello world")),
            ClipboardAction::None
        ));
    }

    #[test]
    fn rejects_bad_hash() {
        let mut sender = ClipboardSync::new(true, 1024);
        let mut receiver = ClipboardSync::new(true, 1024);
        let ClipboardAction::Send(Message::ClipboardOffer(mut offer)) =
            sender.local_changed(ClipboardSnapshot::text("secret"))
        else {
            panic!()
        };
        offer.sha256 = "00".repeat(32);
        let ClipboardAction::Send(Message::ClipboardRequest { seq }) = receiver.on_offer(&offer)
        else {
            panic!()
        };
        let Message::ClipboardChunk { data, .. } = sender.chunk_at(seq, 0).unwrap() else {
            panic!()
        };
        assert!(receiver.on_chunk(seq, 0, &data).is_err());
    }

    #[test]
    fn rejects_out_of_order_chunks() {
        let mut receiver = ClipboardSync::new(true, 1024);
        let offer = offer(1, "abcdef");
        receiver.on_offer(&offer);
        assert!(receiver.on_chunk(1, 3, b"def").is_err());
    }

    #[test]
    fn rejects_oversized_payload() {
        let mut sender = ClipboardSync::new(true, 4);
        assert!(matches!(
            sender.local_changed(ClipboardSnapshot::text("too long")),
            ClipboardAction::None
        ));
    }

    #[test]
    fn duplicates_are_not_requested() {
        let mut receiver = ClipboardSync::new(true, 1024);
        let mut sender = ClipboardSync::new(true, 1024);
        let ClipboardAction::Send(Message::ClipboardOffer(offer)) =
            sender.local_changed(ClipboardSnapshot::text("x"))
        else {
            panic!()
        };
        let ClipboardAction::Send(Message::ClipboardRequest { seq }) = receiver.on_offer(&offer)
        else {
            panic!()
        };
        let Message::ClipboardChunk { data, .. } = sender.chunk_at(seq, 0).unwrap() else {
            panic!()
        };
        receiver.on_chunk(seq, 0, &data).unwrap();
        assert!(matches!(receiver.on_offer(&offer), ClipboardAction::None));
    }
}

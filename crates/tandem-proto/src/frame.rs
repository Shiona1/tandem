//! Frame encoding and incremental decoding.

use bytes::{Buf, BytesMut};

use crate::ProtoError;

/// Maximum payload accepted for any frame kind.
///
/// This is the absolute bound a peer can make us buffer for a single frame.
/// It must stay at 1 MiB because `Control` messages carry unbounded file
/// lists (`FileOffer`/`DragOffer`); a multi-file drag of a few thousand entries
/// legitimately exceeds 64 KiB. Pre-authentication traffic is bounded
/// separately by [`MAX_PREAUTH_PAYLOAD`].
pub const MAX_FRAME_PAYLOAD: usize = 1024 * 1024;

/// Maximum payload for control messages (1 MiB).
///
/// Large enough for a `FileOffer`/`DragOffer` listing thousands of files.
/// Bulk payloads cannot ride a `Control` frame: the decoder enforces
/// [`crate::Message::frame_kind`] (see [`crate::decode_frame`]).
pub const MAX_CONTROL_PAYLOAD: usize = 1024 * 1024;

/// Maximum payload accepted before the peer has authenticated.
///
/// The handshake kind is already 16 KiB. Applying the same bound to every
/// other kind keeps the pre-authentication buffer small; a state machine that
/// has not authenticated yet must reject frames larger than this (see
/// [`FrameKind::pre_auth_max_payload`]).
pub const MAX_PREAUTH_PAYLOAD: usize = 16 * 1024;

/// Extra bytes accepted beyond the pending frame's announced length so that a
/// single read carrying the end of one frame plus the next header is never
/// rejected.
const COALESCE_SLACK: usize = 64 * 1024;

/// Size of the frame header: 4-byte length, kind, flags.
pub const HEADER_LEN: usize = 6;

/// Classifies a frame for prioritisation and limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameKind {
    /// Hello, authentication and pairing.
    Handshake = 1,
    /// Serialized [`crate::Message`].
    Control = 2,
    /// Compact input events.
    Input = 3,
    /// Clipboard payloads and file chunks.
    Bulk = 4,
    /// Heartbeat (currently unused; pings are control messages).
    KeepAlive = 5,
}

impl FrameKind {
    /// Convert from the wire byte.
    pub fn from_u8(value: u8) -> Result<Self, ProtoError> {
        match value {
            1 => Ok(FrameKind::Handshake),
            2 => Ok(FrameKind::Control),
            3 => Ok(FrameKind::Input),
            4 => Ok(FrameKind::Bulk),
            5 => Ok(FrameKind::KeepAlive),
            other => Err(ProtoError::UnknownFrameKind(other)),
        }
    }

    /// Maximum payload for this kind.
    pub const fn max_payload(self) -> usize {
        match self {
            FrameKind::Handshake => 16 * 1024,
            FrameKind::Input => 64 * 1024,
            FrameKind::Bulk => 64 * 1024,
            FrameKind::KeepAlive => 64,
            FrameKind::Control => MAX_CONTROL_PAYLOAD,
        }
    }

    /// Maximum payload allowed while the peer is still unauthenticated.
    ///
    /// Use this in the handshake state instead of [`Self::max_payload`]; it
    /// never loosens a kind's own limit, so the handshake limit stays 16 KiB.
    pub const fn pre_auth_max_payload(self) -> usize {
        let limit = self.max_payload();
        if limit < MAX_PREAUTH_PAYLOAD {
            limit
        } else {
            MAX_PREAUTH_PAYLOAD
        }
    }
}

/// A decoded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Frame classification.
    pub kind: FrameKind,
    /// Reserved flags; currently always zero.
    pub flags: u8,
    /// Payload bytes.
    pub payload: Vec<u8>,
}

impl Frame {
    /// Construct a frame.
    pub fn new(kind: FrameKind, payload: Vec<u8>) -> Self {
        Self {
            kind,
            flags: 0,
            payload,
        }
    }
}

/// Encode a frame into a contiguous buffer.
pub fn encode_frame(kind: FrameKind, flags: u8, payload: &[u8]) -> Result<Vec<u8>, ProtoError> {
    let limit = kind.max_payload();
    if payload.len() > limit {
        return Err(ProtoError::FrameTooLarge {
            actual: payload.len(),
            limit,
            kind,
        });
    }
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.push(kind as u8);
    out.push(flags);
    out.extend_from_slice(payload);
    Ok(out)
}

/// Incremental decoder that tolerates arbitrary TCP fragmentation.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: BytesMut,
}

impl FrameDecoder {
    /// Create an empty decoder.
    pub fn new() -> Self {
        Self {
            buf: BytesMut::with_capacity(8 * 1024),
        }
    }

    /// Number of bytes currently buffered.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Append bytes received from the socket.
    ///
    /// The buffer is bounded by the payload length announced by the pending
    /// frame plus [`COALESCE_SLACK`]; it is never bounded by
    /// `buffered + incoming`, which used to reject a valid coalesced read that
    /// carried the tail of a near-max frame together with the next header.
    ///
    /// `data` is expected to be one socket read (a few KiB); chunks much larger
    /// than the slack can be rejected even when the bytes are valid.
    pub fn push(&mut self, data: &[u8]) -> Result<(), ProtoError> {
        let cap = self.buffer_cap();
        if self.buf.len().saturating_add(data.len()) > cap {
            return Err(ProtoError::BufferOverflow);
        }
        self.buf.extend_from_slice(data);
        Ok(())
    }

    /// Largest buffer this decoder will hold given the pending frame header.
    fn buffer_cap(&self) -> usize {
        let pending = if self.buf.len() >= HEADER_LEN {
            let mut header = &self.buf[..HEADER_LEN];
            (header.get_u32() as usize).min(MAX_FRAME_PAYLOAD)
        } else {
            MAX_FRAME_PAYLOAD
        };
        HEADER_LEN + pending + COALESCE_SLACK
    }

    /// Try to decode the next complete frame.
    ///
    /// Returns `Ok(None)` when more bytes are needed.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, ProtoError> {
        if self.buf.len() < HEADER_LEN {
            return Ok(None);
        }

        let mut header = &self.buf[..HEADER_LEN];
        let len = header.get_u32() as usize;
        let kind = FrameKind::from_u8(header.get_u8())?;
        let flags = header.get_u8();

        let limit = kind.max_payload();
        if len > limit {
            return Err(ProtoError::FrameTooLarge {
                actual: len,
                limit,
                kind,
            });
        }
        if self.buf.len() < HEADER_LEN + len {
            return Ok(None);
        }

        self.buf.advance(HEADER_LEN);
        let payload = self.buf.split_to(len).to_vec();
        Ok(Some(Frame {
            kind,
            flags,
            payload,
        }))
    }

    /// Drop all buffered bytes (used after a protocol error).
    pub fn clear(&mut self) {
        self.buf.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_single_frame() {
        let bytes = encode_frame(FrameKind::Input, 0, &[1, 2, 3]).unwrap();
        assert_eq!(&bytes[..4], &[0, 0, 0, 3]);
        assert_eq!(bytes[4], FrameKind::Input as u8);
        let mut decoder = FrameDecoder::new();
        decoder.push(&bytes).unwrap();
        let frame = decoder.next_frame().unwrap().unwrap();
        assert_eq!(frame.kind, FrameKind::Input);
        assert_eq!(frame.payload, vec![1, 2, 3]);
        assert!(decoder.next_frame().unwrap().is_none());
    }

    #[test]
    fn handles_fragmentation_and_coalescing() {
        let a = encode_frame(FrameKind::Control, 0, b"hello").unwrap();
        let b = encode_frame(FrameKind::Bulk, 0, b"world").unwrap();
        let mut decoder = FrameDecoder::new();

        // One byte at a time, then both frames in one push.
        for byte in &a[..3] {
            decoder.push(std::slice::from_ref(byte)).unwrap();
            assert!(decoder.next_frame().unwrap().is_none());
        }
        decoder.push(&a[3..]).unwrap();
        assert_eq!(
            decoder.next_frame().unwrap().unwrap().payload,
            b"hello".to_vec()
        );

        let mut combined = b.clone();
        combined.extend_from_slice(&a);
        decoder.push(&combined).unwrap();
        assert_eq!(
            decoder.next_frame().unwrap().unwrap().payload,
            b"world".to_vec()
        );
        assert_eq!(
            decoder.next_frame().unwrap().unwrap().payload,
            b"hello".to_vec()
        );
    }

    #[test]
    fn rejects_oversize_before_allocating() {
        let mut decoder = FrameDecoder::new();
        // Declare a 2 MiB input frame; the limit is 64 KiB.
        let mut header = Vec::new();
        header.extend_from_slice(&(2 * 1024 * 1024u32).to_be_bytes());
        header.push(FrameKind::Input as u8);
        header.push(0);
        decoder.push(&header).unwrap();
        assert!(matches!(
            decoder.next_frame(),
            Err(ProtoError::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn rejects_unknown_kind() {
        let mut decoder = FrameDecoder::new();
        decoder.push(&[0, 0, 0, 0, 99, 0]).unwrap();
        assert!(matches!(
            decoder.next_frame(),
            Err(ProtoError::UnknownFrameKind(99))
        ));
    }

    #[test]
    fn encode_respects_limit() {
        let payload = vec![0u8; FrameKind::KeepAlive.max_payload() + 1];
        assert!(encode_frame(FrameKind::KeepAlive, 0, &payload).is_err());
    }

    #[test]
    fn buffer_is_bounded() {
        let mut decoder = FrameDecoder::new();
        let huge = vec![0u8; HEADER_LEN + MAX_FRAME_PAYLOAD + COALESCE_SLACK + 1];
        assert!(decoder.push(&huge).is_err());
    }

    #[test]
    fn accepts_near_max_frame_plus_next_header_in_one_read() {
        // Regression: a valid coalesced read used to trip BufferOverflow as
        // soon as a max-sized frame and the next header arrived together.
        let payload = vec![0xABu8; FrameKind::Input.max_payload()];
        let mut bytes = encode_frame(FrameKind::Input, 0, &payload).unwrap();
        bytes.extend_from_slice(&encode_frame(FrameKind::Control, 0, b"").unwrap());

        let mut decoder = FrameDecoder::new();
        decoder.push(&bytes).unwrap();
        let first = decoder.next_frame().unwrap().unwrap();
        assert_eq!(first.kind, FrameKind::Input);
        assert_eq!(first.payload, payload);
        let second = decoder.next_frame().unwrap().unwrap();
        assert_eq!(second.kind, FrameKind::Control);
        assert!(second.payload.is_empty());
        assert!(decoder.next_frame().unwrap().is_none());
    }

    #[test]
    fn accepts_coalesced_tail_after_partial_max_frame() {
        let payload = vec![0x5Au8; FrameKind::Bulk.max_payload()];
        let mut bytes = encode_frame(FrameKind::Bulk, 0, &payload).unwrap();
        bytes.extend_from_slice(&encode_frame(FrameKind::Input, 0, &[1, 2, 3]).unwrap());
        let split = HEADER_LEN + FrameKind::Bulk.max_payload() / 2;

        let mut decoder = FrameDecoder::new();
        decoder.push(&bytes[..split]).unwrap();
        assert!(decoder.next_frame().unwrap().is_none());
        decoder.push(&bytes[split..]).unwrap();
        assert_eq!(
            decoder.next_frame().unwrap().unwrap().payload.len(),
            payload.len()
        );
        assert_eq!(
            decoder.next_frame().unwrap().unwrap().payload,
            vec![1, 2, 3]
        );
    }

    #[test]
    fn control_payload_is_one_mib() {
        assert_eq!(MAX_CONTROL_PAYLOAD, 1024 * 1024);
        assert_eq!(MAX_FRAME_PAYLOAD, 1024 * 1024);
        let ok = vec![0u8; MAX_CONTROL_PAYLOAD];
        assert!(encode_frame(FrameKind::Control, 0, &ok).is_ok());
        let too_big = vec![0u8; MAX_CONTROL_PAYLOAD + 1];
        assert!(matches!(
            encode_frame(FrameKind::Control, 0, &too_big),
            Err(ProtoError::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn pre_auth_limit_never_exceeds_kind_limit() {
        assert_eq!(FrameKind::Handshake.pre_auth_max_payload(), 16 * 1024);
        assert_eq!(
            FrameKind::Control.pre_auth_max_payload(),
            MAX_PREAUTH_PAYLOAD
        );
        assert_eq!(FrameKind::Bulk.pre_auth_max_payload(), MAX_PREAUTH_PAYLOAD);
        assert_eq!(FrameKind::Input.pre_auth_max_payload(), MAX_PREAUTH_PAYLOAD);
        assert_eq!(FrameKind::KeepAlive.pre_auth_max_payload(), 64);
    }
}

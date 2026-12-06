//! Typed control messages carried in `Control`/`Handshake`/`Bulk` frames.

use bincode::Options as _;
use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};

use crate::frame::{Frame, FrameKind, MAX_CONTROL_PAYLOAD};
use crate::ProtoError;

pub use tandem_core::clipboard::ClipboardKind;
pub use tandem_core::geometry::{DisplayInfo, Edge, Rect};

/// Wire protocol version implemented by this build.
pub const PROTOCOL_VERSION: u16 = 5;

/// Maximum serialized size of a control message.
const MESSAGE_LIMIT: u64 = MAX_CONTROL_PAYLOAD as u64;

/// Role advertised in the hello message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(u8)]
pub enum Role {
    /// Owns the physical input.
    Primary = 1,
    /// Injects remote input.
    Secondary = 2,
}

/// Feature bits exchanged during the handshake.
pub mod feature {
    /// Plain-text clipboard supported.
    pub const CLIPBOARD_TEXT: u64 = 1 << 0;
    /// PNG image clipboard supported.
    pub const CLIPBOARD_IMAGE: u64 = 1 << 1;
    /// File-list clipboard supported.
    pub const CLIPBOARD_FILES: u64 = 1 << 2;
    /// File transfer supported.
    pub const FILE_TRANSFER: u64 = 1 << 3;
    /// Cursor shape sync supported.
    pub const CURSOR_SHAPE: u64 = 1 << 4;
    /// Multi-monitor layouts supported.
    pub const MULTI_MONITOR: u64 = 1 << 5;
    /// RTT metrics supported.
    pub const METRICS_RTT: u64 = 1 << 6;

    /// Features implemented by this build.
    pub const LOCAL: u64 = CLIPBOARD_TEXT | FILE_TRANSFER | MULTI_MONITOR | METRICS_RTT;
}

/// Machine identity and capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Hello {
    /// Must equal [`PROTOCOL_VERSION`].
    pub protocol_version: u16,
    /// Stable device id (UUID string).
    pub device_id: String,
    /// Friendly name.
    pub device_name: String,
    /// Role of the sender.
    pub role: Role,
    /// Capability bitmask.
    pub features: u64,
    /// Random nonce for future SAS binding.
    pub nonce: Vec<u8>,
}

impl Hello {
    /// Build a greeting with the protocol version of this build.
    ///
    /// The version is not a parameter: it must always match
    /// [`PROTOCOL_VERSION`], and a caller that could pass anything else would
    /// only create a way to send a wrong Hello.
    pub fn new(
        device_id: impl Into<String>,
        device_name: impl Into<String>,
        role: Role,
        features: u64,
        nonce: Vec<u8>,
    ) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            device_id: device_id.into(),
            device_name: device_name.into(),
            role,
            features,
            nonce,
        }
    }
}

/// Server response to [`Hello`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HelloAck {
    /// Protocol version of the server.
    pub protocol_version: u16,
    /// Server device id.
    pub device_id: String,
    /// Server name.
    pub device_name: String,
    /// Server capabilities.
    pub features: u64,
    /// Whether the client must pair with a code.
    pub pairing_required: bool,
    /// `SHA256:<hex>` fingerprint of the server certificate.
    pub server_fingerprint: String,
    /// Random nonce for future SAS binding.
    pub nonce: Vec<u8>,
}

impl HelloAck {
    /// Build the server greeting with the protocol version of this build.
    pub fn new(
        device_id: impl Into<String>,
        device_name: impl Into<String>,
        features: u64,
        pairing_required: bool,
        server_fingerprint: impl Into<String>,
        nonce: Vec<u8>,
    ) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            device_id: device_id.into(),
            device_name: device_name.into(),
            features,
            pairing_required,
            server_fingerprint: server_fingerprint.into(),
            nonce,
        }
    }
}

/// Authentication credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Credential {
    /// Long-lived token issued during pairing (64 hex chars).
    Token(String),
    /// One-time pairing code, e.g. `K7QM-3XP9`.
    PairCode(String),
}

/// Clipboard announcement; the payload is pulled with [`Message::ClipboardRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardOffer {
    /// Monotonic sequence number on the sender.
    pub seq: u64,
    /// Payload type.
    pub kind: ClipboardKind,
    /// Lower-case hex SHA-256 of the payload.
    pub sha256: String,
    /// Payload length in bytes.
    pub len: u64,
}

/// One file in a transfer offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Sanitised relative path using `/` separators.
    pub relative_path: String,
    /// File size in bytes.
    pub size: u64,
}

/// Where a dragged payload should be dropped on the receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DropTarget {
    /// X in the receiver's virtual-desktop coordinates.
    pub x: i32,
    /// Y in the receiver's virtual-desktop coordinates.
    pub y: i32,
}

/// Offer to send one or more files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FileOffer {
    /// Transfer identifier chosen by the sender.
    pub transfer_id: u64,
    /// Files included in the transfer.
    pub files: Vec<FileEntry>,
    /// Sum of all file sizes.
    pub total_bytes: u64,
    /// When true, the receiver puts the saved files on its clipboard
    /// (`CF_HDROP`) so the user can paste them locally.
    pub set_clipboard: bool,
    /// Set for drag-and-drop: where to post `WM_DROPFILES` after the transfer.
    /// `None` for a normal file send.
    pub drop: Option<DropTarget>,
}

impl FileOffer {
    /// Build an offer from already validated files and their total size.
    pub fn new(
        transfer_id: u64,
        files: Vec<FileEntry>,
        total_bytes: u64,
        set_clipboard: bool,
        drop: Option<DropTarget>,
    ) -> Self {
        Self {
            transfer_id,
            files,
            total_bytes,
            set_clipboard,
            drop,
        }
    }
}

/// Protocol error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(u8)]
#[non_exhaustive]
pub enum ErrorCode {
    /// Protocol versions are incompatible.
    VersionMismatch = 1,
    /// A message arrived before authentication.
    NotAuthenticated = 2,
    /// A frame exceeded its limit.
    FrameTooLarge = 3,
    /// A message could not be decoded or is not valid here.
    BadMessage = 4,
    /// The primary already has an active secondary.
    Busy = 5,
    /// Too many attempts; try again later.
    RateLimited = 6,
    /// Internal failure on the peer.
    Internal = 7,
    /// Feature not supported by this build.
    Unsupported = 8,
    /// The credential was revoked, is unknown, or belongs to another device.
    ///
    /// The user must pair again; retrying with the same token cannot succeed.
    Revoked = 9,
}

/// Control message enum.
///
/// New variants must be appended and never reordered within a protocol version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Message {
    /// Initial client greeting.
    Hello(Hello),
    /// Server greeting.
    HelloAck(HelloAck),
    /// Authenticate with a token or a pairing code.
    Authenticate {
        /// Credential to verify.
        credential: Credential,
    },
    /// Result of authentication. On success the token is present exactly once.
    AuthResult {
        /// Whether authentication succeeded.
        ok: bool,
        /// Newly issued token (pairing only).
        token: Option<String>,
        /// Human-readable reason on failure.
        reason: Option<String>,
        /// Machine-readable reason on failure (v5).
        ///
        /// `None` on success. Clients must branch on this code, not on the
        /// text in `reason`, which is for logs and the UI.
        code: Option<ErrorCode>,
    },
    /// Ask the primary to approve this machine without a one-time code.
    PairRequest {
        /// Stable device id of the requester.
        device_id: String,
        /// Friendly name shown to the user who approves.
        device_name: String,
        /// Fingerprint of the primary certificate observed by the requester.
        ///
        /// This is a channel binding, not requester identity: Tandem does not
        /// use client certificates. The human approves the device by name/IP.
        fingerprint: String,
    },
    /// Primary's answer to [`Message::PairRequest`].
    PairDecision {
        /// Whether the request was approved.
        accepted: bool,
        /// Token issued on approval, sent exactly once.
        token: Option<String>,
        /// Human-readable reason on denial.
        reason: Option<String>,
    },
    /// Monitor layout of the sender.
    Layout {
        /// Displays in virtual-desktop coordinates.
        displays: Vec<DisplayInfo>,
        /// Side on which the secondary screen is attached (primary's view).
        side: Edge,
        /// Visible bounds of the primary edge facing the secondary.
        /// Excludes the taskbar and selects the monitor that actually touches
        /// the secondary. `None` for a secondary's own layout.
        edge: Option<Rect>,
    },
    /// Announce a clipboard payload.
    ClipboardOffer(ClipboardOffer),
    /// Request the full clipboard payload.
    ClipboardRequest {
        /// Sequence number from the offer.
        seq: u64,
    },
    /// A chunk of clipboard data.
    ClipboardChunk {
        /// Sequence number from the offer.
        seq: u64,
        /// Byte offset in the payload.
        offset: u64,
        /// Chunk bytes.
        data: Vec<u8>,
    },
    /// Offer files for transfer.
    FileOffer(FileOffer),
    /// Announce a drag that entered the peer's screen edge.
    DragOffer {
        /// Drag identifier chosen by the sender.
        drag_id: u64,
        /// Files being dragged.
        files: Vec<FileEntry>,
        /// Sum of all file sizes.
        total_bytes: u64,
    },
    /// Move the drag ghost on the receiver.
    DragPoint {
        /// Drag identifier.
        drag_id: u64,
        /// X in the receiver's virtual-desktop coordinates.
        x: i32,
        /// Y in the receiver's virtual-desktop coordinates.
        y: i32,
    },
    /// End a drag: either a real drop or a cancellation.
    DragEnd {
        /// Drag identifier.
        drag_id: u64,
        /// True when the user released the mouse over the remote screen.
        dropped: bool,
        /// Drop point in the receiver's virtual-desktop coordinates.
        x: i32,
        /// Drop point in the receiver's virtual-desktop coordinates.
        y: i32,
    },
    /// Accept a file transfer.
    FileAccept {
        /// Transfer identifier.
        transfer_id: u64,
    },
    /// Reject a file transfer.
    FileReject {
        /// Transfer identifier.
        transfer_id: u64,
        /// Why the offer was rejected.
        reason: String,
    },
    /// A chunk of file data.
    FileChunk {
        /// Transfer identifier.
        transfer_id: u64,
        /// Index into the offer's file list.
        file_index: u16,
        /// Byte offset within the file.
        offset: u64,
        /// Chunk bytes.
        data: Vec<u8>,
    },
    /// Sender finished all chunks.
    FileDone {
        /// Transfer identifier.
        transfer_id: u64,
    },
    /// Receiver's verdict on a completed transfer.
    FileResult {
        /// Transfer identifier.
        transfer_id: u64,
        /// Whether the transfer was written successfully.
        ok: bool,
        /// Details for the UI/log.
        message: String,
    },
    /// Heartbeat request.
    Ping {
        /// Monotonic id.
        id: u64,
        /// Sender clock in milliseconds (for RTT measurement).
        sent_ms: u64,
    },
    /// Heartbeat response.
    Pong {
        /// Id from the ping.
        id: u64,
        /// Sender clock from the ping.
        sent_ms: u64,
        /// Peer clock when the pong was sent.
        peer_ms: u64,
    },
    /// Protocol-level error; the connection is closed after this.
    Error {
        /// Machine-readable code.
        code: ErrorCode,
        /// Human-readable detail.
        message: String,
    },
    /// Graceful shutdown.
    Bye {
        /// Why the peer is leaving.
        reason: String,
    },
}

impl Message {
    /// Frame kind used for this message.
    pub const fn frame_kind(&self) -> FrameKind {
        match self {
            Message::Hello(_)
            | Message::HelloAck(_)
            | Message::Authenticate { .. }
            | Message::AuthResult { .. }
            | Message::PairRequest { .. }
            | Message::PairDecision { .. } => FrameKind::Handshake,
            Message::ClipboardChunk { .. } | Message::FileChunk { .. } => FrameKind::Bulk,
            _ => FrameKind::Control,
        }
    }

    /// Short name for logs (never includes payload contents).
    pub const fn name(&self) -> &'static str {
        match self {
            Message::Hello(_) => "Hello",
            Message::HelloAck(_) => "HelloAck",
            Message::Authenticate { .. } => "Authenticate",
            Message::AuthResult { .. } => "AuthResult",
            Message::PairRequest { .. } => "PairRequest",
            Message::PairDecision { .. } => "PairDecision",
            Message::DragOffer { .. } => "DragOffer",
            Message::DragPoint { .. } => "DragPoint",
            Message::DragEnd { .. } => "DragEnd",
            Message::Layout { .. } => "Layout",
            Message::ClipboardOffer(_) => "ClipboardOffer",
            Message::ClipboardRequest { .. } => "ClipboardRequest",
            Message::ClipboardChunk { .. } => "ClipboardChunk",
            Message::FileOffer(_) => "FileOffer",
            Message::FileAccept { .. } => "FileAccept",
            Message::FileReject { .. } => "FileReject",
            Message::FileChunk { .. } => "FileChunk",
            Message::FileDone { .. } => "FileDone",
            Message::FileResult { .. } => "FileResult",
            Message::Ping { .. } => "Ping",
            Message::Pong { .. } => "Pong",
            Message::Error { .. } => "Error",
            Message::Bye { .. } => "Bye",
        }
    }
}

fn options() -> impl bincode::Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(MESSAGE_LIMIT)
}

/// Serialize a control message.
pub fn encode_message(message: &Message) -> Result<Vec<u8>, ProtoError> {
    options()
        .serialize(message)
        .map_err(|e| ProtoError::Encode(e.to_string()))
}

/// Deserialize a control message.
///
/// Rejects trailing bytes and anything over the control-frame limit.
pub fn decode_message(bytes: &[u8]) -> Result<Message, ProtoError> {
    if bytes.len() as u64 > MESSAGE_LIMIT {
        return Err(ProtoError::Malformed("message too large".to_string()));
    }
    options()
        .reject_trailing_bytes()
        .deserialize(bytes)
        .map_err(|e| ProtoError::Malformed(e.to_string()))
}

/// Decode a message from a frame and enforce that the frame kind matches it.
///
/// [`Message::frame_kind`] is the contract: a `Hello` must arrive in a
/// `Handshake` frame, a clipboard/file chunk in a `Bulk` frame, everything else
/// in a `Control` frame. This keeps a peer from flushing bulk transfers through
/// the smaller, pre-authentication control path.
pub fn decode_frame(frame: &Frame) -> Result<Message, ProtoError> {
    let message = decode_message(&frame.payload)?;
    let expected = message.frame_kind();
    if expected != frame.kind {
        return Err(ProtoError::FrameKindMismatch {
            expected,
            actual: frame.kind,
        });
    }
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello() -> Hello {
        Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: "0b6f5a3e-8a1e-4d4b-9f0e-2f5c1d9b7a11".to_string(),
            device_name: "WORKSTATION".to_string(),
            role: Role::Secondary,
            features: feature::LOCAL,
            nonce: vec![1, 2, 3, 4],
        }
    }

    fn all_test_messages() -> Vec<Message> {
        vec![
            Message::Hello(hello()),
            Message::HelloAck(HelloAck {
                protocol_version: 1,
                device_id: "id".to_string(),
                device_name: "server".to_string(),
                features: feature::LOCAL,
                pairing_required: true,
                server_fingerprint: "SHA256:00".to_string(),
                nonce: vec![9; 16],
            }),
            Message::Authenticate {
                credential: Credential::PairCode("K7QM-3XP9".to_string()),
            },
            Message::AuthResult {
                ok: true,
                token: Some("ab".repeat(32)),
                reason: None,
                code: None,
            },
            Message::PairRequest {
                device_id: "0b6f5a3e".to_string(),
                device_name: "LAPTOP".to_string(),
                fingerprint: format!("SHA256:{}", "00".repeat(32)),
            },
            Message::PairDecision {
                accepted: true,
                token: Some("ab".repeat(32)),
                reason: None,
            },
            Message::PairDecision {
                accepted: false,
                token: None,
                reason: Some("denied".to_string()),
            },
            Message::Layout {
                displays: vec![DisplayInfo {
                    id: 1,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    primary: true,
                    dpi: 96,
                }],
                side: Edge::Right,
                edge: Some(Rect::new(0, 0, 1920, 1040)),
            },
            Message::ClipboardOffer(ClipboardOffer {
                seq: 7,
                kind: ClipboardKind::Text,
                sha256: "00".repeat(32),
                len: 12,
            }),
            Message::ClipboardRequest { seq: 7 },
            Message::ClipboardChunk {
                seq: 7,
                offset: 0,
                data: b"hello".to_vec(),
            },
            Message::FileOffer(FileOffer {
                transfer_id: 42,
                files: vec![FileEntry {
                    relative_path: "dir/a.txt".to_string(),
                    size: 5,
                }],
                total_bytes: 5,
                set_clipboard: false,
                drop: None,
            }),
            Message::FileOffer(FileOffer {
                transfer_id: 43,
                files: vec![FileEntry {
                    relative_path: "dropped.txt".to_string(),
                    size: 1,
                }],
                total_bytes: 1,
                set_clipboard: false,
                drop: Some(DropTarget { x: 10, y: -20 }),
            }),
            Message::DragOffer {
                drag_id: 1,
                files: vec![FileEntry {
                    relative_path: "a.txt".to_string(),
                    size: 1,
                }],
                total_bytes: 1,
            },
            Message::DragPoint {
                drag_id: 1,
                x: 100,
                y: 200,
            },
            Message::DragEnd {
                drag_id: 1,
                dropped: true,
                x: 300,
                y: 400,
            },
            Message::FileAccept { transfer_id: 42 },
            Message::FileReject {
                transfer_id: 42,
                reason: "too big".to_string(),
            },
            Message::FileChunk {
                transfer_id: 42,
                file_index: 0,
                offset: 0,
                data: b"hello".to_vec(),
            },
            Message::FileDone { transfer_id: 42 },
            Message::FileResult {
                transfer_id: 42,
                ok: true,
                message: "ok".to_string(),
            },
            Message::Ping {
                id: 1,
                sent_ms: 1234,
            },
            Message::Pong {
                id: 1,
                sent_ms: 1234,
                peer_ms: 1200,
            },
            Message::Error {
                code: ErrorCode::Busy,
                message: "busy".to_string(),
            },
            Message::Bye {
                reason: "done".to_string(),
            },
        ]
    }

    #[test]
    fn roundtrip_all_message_kinds() {
        for message in all_test_messages() {
            let bytes = encode_message(&message).unwrap();
            let decoded = decode_message(&bytes).unwrap();
            assert_eq!(decoded, message, "roundtrip failed for {}", message.name());
        }
    }

    #[test]
    fn rejects_trailing_bytes() {
        let mut bytes = encode_message(&Message::Bye {
            reason: "x".to_string(),
        })
        .unwrap();
        bytes.push(0);
        assert!(decode_message(&bytes).is_err());
    }

    #[test]
    fn rejects_garbage_without_panicking() {
        for len in 0..64 {
            let bytes = vec![0xFFu8; len];
            let _ = decode_message(&bytes);
        }
    }

    #[test]
    fn clipboard_kind_wire_values() {
        let message = Message::ClipboardOffer(ClipboardOffer {
            seq: 0,
            kind: ClipboardKind::Text,
            sha256: String::new(),
            len: 0,
        });
        let bytes = encode_message(&message).unwrap();
        assert_eq!(decode_message(&bytes).unwrap(), message);
        assert_eq!(ClipboardKind::Text as u8, 1);
    }

    #[test]
    fn decode_frame_enforces_the_declared_kind() {
        let hello = encode_message(&Message::Hello(hello())).unwrap();
        let handshake = Frame::new(FrameKind::Handshake, hello.clone());
        assert!(matches!(
            decode_frame(&handshake).unwrap(),
            Message::Hello(_)
        ));

        let wrong = Frame::new(FrameKind::Control, hello);
        assert!(matches!(
            decode_frame(&wrong),
            Err(ProtoError::FrameKindMismatch {
                expected: FrameKind::Handshake,
                actual: FrameKind::Control
            })
        ));

        let chunk = encode_message(&Message::ClipboardChunk {
            seq: 1,
            offset: 0,
            data: vec![1, 2, 3],
        })
        .unwrap();
        let bulk = Frame::new(FrameKind::Bulk, chunk.clone());
        assert!(matches!(
            decode_frame(&bulk),
            Ok(Message::ClipboardChunk { .. })
        ));
        let control = Frame::new(FrameKind::Control, chunk);
        assert!(matches!(
            decode_frame(&control),
            Err(ProtoError::FrameKindMismatch { .. })
        ));
    }

    #[test]
    fn file_offer_with_a_thousand_entries_fits_the_control_cap() {
        // Each entry costs 16 bytes + path length. With ~14-char paths the
        // 1 MiB control cap holds roughly 34,000 entries, so a 1,000-file drag
        // is comfortably inside it (a 5,000-file drag would also fit today but
        // is the point where Bulk/pagination becomes worth designing).
        let files: Vec<FileEntry> = (0..1000)
            .map(|i| FileEntry {
                relative_path: format!("drop/f{i:04}.txt"),
                size: 4096,
            })
            .collect();
        let message = Message::FileOffer(FileOffer {
            transfer_id: 7,
            files,
            total_bytes: 1000 * 4096,
            set_clipboard: true,
            drop: Some(DropTarget { x: 10, y: -20 }),
        });

        let payload = encode_message(&message).unwrap();
        assert!(
            payload.len() < MAX_CONTROL_PAYLOAD,
            "payload is {} bytes",
            payload.len()
        );
        assert_eq!(decode_message(&payload).unwrap(), message);

        let bytes = crate::frame::encode_frame(FrameKind::Control, 0, &payload).unwrap();
        let mut decoder = crate::frame::FrameDecoder::new();
        decoder.push(&bytes).unwrap();
        let frame = decoder.next_frame().unwrap().unwrap();
        assert_eq!(decode_frame(&frame).unwrap(), message);
    }

    #[test]
    fn every_message_maps_to_a_message_frame_kind() {
        for message in all_test_messages() {
            let kind = message.frame_kind();
            assert!(
                matches!(
                    kind,
                    FrameKind::Handshake | FrameKind::Control | FrameKind::Bulk
                ),
                "{} maps to non-message frame kind {kind:?}",
                message.name()
            );
        }
    }
}

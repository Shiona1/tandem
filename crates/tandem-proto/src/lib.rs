//! Tandem wire protocol: framing, messages and the input codec.
//!
//! The protocol is a length-prefixed binary framing layer. Each frame carries a
//! kind byte and an opaque payload. Control messages use `bincode`; input events
//! use a hand-written compact encoding because they are on the hot path.
//!
//! Invariant: this crate never panics on untrusted bytes. All lengths are
//! validated before allocating, and every decode path returns `ProtoError`.

#![deny(unsafe_code)]
#![warn(missing_docs)]

pub mod frame;
pub mod input;
pub mod message;

pub use frame::{Frame, FrameDecoder, FrameKind, MAX_CONTROL_PAYLOAD, MAX_FRAME_PAYLOAD};
pub use input::{
    decode_input_events, encode_input_events, InputEvent, MouseButton, MAX_INPUT_EVENTS_PER_FRAME,
};
pub use message::{
    decode_frame, decode_message, encode_message, ClipboardKind, ClipboardOffer, Credential,
    DisplayInfo, DropTarget, ErrorCode, FileEntry, FileOffer, Hello, HelloAck, Message, Role,
    PROTOCOL_VERSION,
};

/// Errors produced while framing or decoding messages.
#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    /// The frame kind byte is not recognised.
    #[error("unknown frame kind {0}")]
    UnknownFrameKind(u8),

    /// A frame exceeded the limit for its kind.
    #[error("frame too large: {actual} bytes (limit {limit}) for {kind:?}")]
    FrameTooLarge {
        /// Declared payload length.
        actual: usize,
        /// Configured limit.
        limit: usize,
        /// Frame kind.
        kind: FrameKind,
    },

    /// The peer sent a message that cannot be decoded.
    #[error("malformed message: {0}")]
    Malformed(String),

    /// A message arrived in a frame kind it must never use.
    #[error("frame kind {actual:?} does not match message kind {expected:?}")]
    FrameKindMismatch {
        /// Kind required by this message variant.
        expected: FrameKind,
        /// Kind observed on the wire.
        actual: FrameKind,
    },

    /// A message variant is not valid in the current state.
    #[error("unexpected message: {0}")]
    Unexpected(&'static str),

    /// Serialization failed internally.
    #[error("serialization error: {0}")]
    Encode(String),

    /// The buffer cannot grow any further.
    #[error("frame buffer overflow")]
    BufferOverflow,

    /// The input codec hit an invalid tag or truncated event.
    #[error("invalid input event: {0}")]
    Input(String),
}

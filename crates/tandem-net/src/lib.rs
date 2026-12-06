//! TLS transport, pairing and authenticated sessions for Tandem.
//!
//! Security model (see `docs/SECURITY.md`):
//! * TLS 1.3 with a self-signed ECDSA certificate.
//! * Clients pin the server certificate fingerprint (SHA-256).
//! * Pairing uses a short-lived one-time code; successful pairing issues a
//!   256-bit client token. Only the token hash is stored on the primary.
//!
//! The crate is transport-only: it does not decide when to capture input.

#![deny(unsafe_code)]
#![warn(missing_docs)]

pub mod auth;
pub mod identity;
pub mod pairing;
pub mod session;
pub mod tls;

pub use auth::{ClientRecord, ClientStore};
pub use identity::Identity;
pub use pairing::{PairingState, PairingVerdict};
pub use session::{decode_input_frame, Session, TcpKeepalive};
pub use tls::{build_client_config, build_server_config, fingerprint_hex, PinnedClient};

/// A failed socket or stream operation.
///
/// The OS message carried by [`std::io::Error`] is deliberately never used: on
/// Windows it is localized, so a UTF-8 log ends up full of replacement
/// characters and cannot be grepped. The operation label plus `raw_os_error()`
/// is enough to diagnose a failure in any locale.
#[derive(Debug)]
pub struct IoFailure {
    /// What was being attempted, e.g. `TLS handshake` or `frame write`.
    pub operation: &'static str,
    /// The underlying error, kept for `source()` and its OS code.
    pub source: std::io::Error,
}

impl std::fmt::Display for IoFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.source.raw_os_error() {
            Some(code) => write!(
                f,
                "network I/O failed during {} (os error {code})",
                self.operation
            ),
            None => write!(
                f,
                "network I/O failed during {} ({})",
                self.operation,
                self.source.kind()
            ),
        }
    }
}

impl std::error::Error for IoFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// English, locale-independent description of an I/O failure.
///
/// Use this instead of `{error}` when building a message outside this crate:
/// `std::io::Error`'s own `Display` is localized by the OS.
pub fn describe_io(operation: &str, error: &std::io::Error) -> String {
    match error.raw_os_error() {
        Some(code) => format!("{operation} failed (os error {code})"),
        None => format!("{operation} failed ({})", error.kind()),
    }
}

/// Errors produced by the network layer.
#[derive(Debug, thiserror::Error)]
pub enum NetError {
    /// Socket or TLS I/O failed.
    #[error("{0}")]
    Io(#[source] IoFailure),

    /// TLS handshake or record processing failed.
    #[error("TLS: {0}")]
    Tls(#[from] rustls::Error),

    /// Identity files are missing or invalid.
    #[error("identity: {0}")]
    Identity(String),

    /// The peer's certificate does not match the pinned fingerprint.
    #[error("server certificate fingerprint mismatch")]
    FingerprintMismatch,

    /// JSON serialization failed.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),

    /// Protocol-level failure.
    #[error("protocol: {0}")]
    Protocol(#[from] tandem_proto::ProtoError),

    /// Authentication failed.
    #[error("authentication failed: {0}")]
    Auth(String),

    /// The operation timed out.
    #[error("operation timed out: {0}")]
    Timeout(&'static str),

    /// The peer closed the connection.
    #[error("peer closed the connection")]
    Closed,

    /// A message arrived in the wrong state.
    #[error("unexpected message: {0}")]
    Unexpected(&'static str),
}

/// Convenience alias.
pub type Result<T> = std::result::Result<T, NetError>;

impl From<std::io::Error> for NetError {
    fn from(source: std::io::Error) -> Self {
        Self::Io(IoFailure {
            operation: "socket I/O",
            source,
        })
    }
}

impl NetError {
    /// Wrap an I/O failure together with the operation that was running.
    pub fn io(operation: &'static str, source: std::io::Error) -> Self {
        Self::Io(IoFailure { operation, source })
    }
}

/// Compare two byte slices without early exit.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Current UNIX time in milliseconds, saturating to zero before the epoch.
pub fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_errors_are_reported_in_ascii_with_their_os_code() {
        // 10054 is WSAECONNRESET; its localized text must never reach a log.
        let error = NetError::io("handshake", std::io::Error::from_raw_os_error(10054));
        let displayed = error.to_string();
        assert!(displayed.contains("10054"), "{displayed}");
        assert!(displayed.contains("handshake"), "{displayed}");
        assert!(displayed.is_ascii(), "{displayed}");
        assert!(!displayed.contains('\u{FFFD}'), "{displayed}");
    }

    #[test]
    fn io_errors_without_a_code_describe_the_kind() {
        let error = NetError::io(
            "frame read",
            std::io::Error::from(std::io::ErrorKind::UnexpectedEof),
        );
        let displayed = error.to_string();
        assert!(displayed.contains("frame read"), "{displayed}");
        assert!(displayed.contains("unexpected end of file"), "{displayed}");
        assert!(displayed.is_ascii(), "{displayed}");
    }

    #[test]
    fn describe_io_is_english_and_ascii() {
        let displayed = describe_io("TCP connect", &std::io::Error::from_raw_os_error(10054));
        assert_eq!(displayed, "TCP connect failed (os error 10054)");
        assert!(displayed.is_ascii());
    }
}

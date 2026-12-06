//! Clipboard payload types shared by the protocol and platform backends.

use serde_repr::{Deserialize_repr, Serialize_repr};

/// Clipboard payload types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(u8)]
pub enum ClipboardKind {
    /// UTF-8 text.
    Text = 1,
    /// PNG image bytes.
    ImagePng = 2,
    /// Newline-separated absolute paths.
    Files = 3,
}

impl ClipboardKind {
    /// Stable name for logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            ClipboardKind::Text => "text",
            ClipboardKind::ImagePng => "image",
            ClipboardKind::Files => "files",
        }
    }
}

/// A clipboard item read from the local platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardSnapshot {
    /// Payload type.
    pub kind: ClipboardKind,
    /// Payload bytes (UTF-8 for text, PNG for images, newline-separated for files).
    pub data: Vec<u8>,
    /// SHA-256 of `data`, used for echo suppression.
    pub hash: [u8; 32],
}

impl ClipboardSnapshot {
    /// Build a text snapshot.
    pub fn text(value: impl Into<String>) -> Self {
        let data = value.into().into_bytes();
        let hash = sha256(&data);
        Self {
            kind: ClipboardKind::Text,
            data,
            hash,
        }
    }

    /// Build a snapshot from raw bytes, computing the hash.
    pub fn from_bytes(kind: ClipboardKind, data: Vec<u8>) -> Self {
        let hash = sha256(&data);
        Self { kind, data, hash }
    }

    /// Lower-case hex SHA-256.
    pub fn hash_hex(&self) -> String {
        hex(&self.hash)
    }

    /// Interpret the payload as UTF-8 text.
    pub fn as_text(&self) -> Option<&str> {
        if self.kind == ClipboardKind::Text {
            std::str::from_utf8(&self.data).ok()
        } else {
            None
        }
    }
}

/// SHA-256 helper.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

/// Lower-case hex encoding.
pub fn hex(bytes: &[u8]) -> String {
    const TABLE: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(TABLE[(byte >> 4) as usize] as char);
        out.push(TABLE[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Decode a hex string. Returns `None` on invalid input or odd length.
pub fn hex_decode(value: &str) -> Option<Vec<u8>> {
    if value.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(value.len() / 2);
    let bytes = value.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_hash_is_stable() {
        let snapshot = ClipboardSnapshot::text("hello");
        assert_eq!(
            snapshot.hash_hex(),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(snapshot.as_text(), Some("hello"));
    }

    #[test]
    fn binary_snapshot_has_no_text() {
        let snapshot = ClipboardSnapshot::from_bytes(ClipboardKind::ImagePng, vec![1, 2, 3]);
        assert!(snapshot.as_text().is_none());
        assert_eq!(snapshot.kind.as_str(), "image");
    }
}

//! Trusted primaries and their tokens (secondary side).
//!
//! `identity/client.json` is version 2: a list of primaries, each with its
//! token, pinned fingerprint and last known endpoint. Version 1 held a single
//! credential at the top level; it is migrated in place on first load.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tandem_core::paths::Paths;

/// Current on-disk schema version.
pub const CREDENTIALS_VERSION: u32 = 2;

/// One primary this machine is allowed to connect to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedPeer {
    /// Stable device id of the primary (may be empty right after v1 migration
    /// until the first successful connection).
    pub device_id: String,
    /// Friendly name of the primary.
    pub name: String,
    /// Last known host or IP.
    pub host: String,
    /// Last known TCP port.
    pub port: u16,
    /// 64-character hex token issued at pairing time.
    pub token: String,
    /// `SHA256:<hex>` fingerprint pinned at pairing time.
    pub fingerprint: String,
    /// Last successful contact (UNIX ms).
    pub last_seen_ms: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct CredentialsFile {
    version: u32,
    #[serde(default)]
    last_device_id: Option<String>,
    #[serde(default)]
    peers: Vec<TrustedPeer>,
}

#[derive(Debug, Deserialize)]
struct LegacyCredentials {
    host: String,
    port: u16,
    token: String,
    fingerprint: String,
    server_name: String,
}

/// Serialized store ready to be written by a blocking task.
#[derive(Debug, Clone)]
pub struct CredentialsImage {
    path: PathBuf,
    text: String,
    generation: u64,
}

impl CredentialsImage {
    /// In-memory generation this image was serialized from.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Write the image atomically, creating the parent directory if needed.
    ///
    /// I/O failures carry an English operation + OS code: the raw
    /// `std::io::Error` text is localized by Windows and would be unreadable
    /// in a UTF-8 log.
    pub fn write(&self) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| io_failure("creating the trusted-store directory", error))?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, &self.text)
            .map_err(|error| io_failure("writing the trusted store", error))?;
        std::fs::rename(&tmp, &self.path)
            .map_err(|error| io_failure("replacing the trusted store", error))
    }
}

/// Rebuild an I/O error with an English, locale-independent description.
fn io_failure(operation: &str, error: std::io::Error) -> std::io::Error {
    std::io::Error::new(error.kind(), tandem_net::describe_io(operation, &error))
}

/// Persistent list of trusted primaries.
#[derive(Debug, Clone)]
pub struct TrustedStore {
    path: PathBuf,
    last_device_id: Option<String>,
    peers: Vec<TrustedPeer>,
    generation: u64,
}

impl TrustedStore {
    /// An empty store backed by `path`.
    pub fn empty(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            last_device_id: None,
            peers: Vec::new(),
            generation: 0,
        }
    }

    /// Load the store; a missing file is an empty store.
    ///
    /// A version 1 file is migrated and rewritten as version 2.
    pub fn load(paths: &Paths) -> Result<Self, String> {
        Self::load_from(&paths.client_file())
    }

    /// Load from an explicit path (tests and embedding).
    pub fn load_from(path: &Path) -> Result<Self, String> {
        let path = path.to_path_buf();
        if !path.exists() {
            return Ok(Self {
                path,
                last_device_id: None,
                peers: Vec::new(),
                generation: 0,
            });
        }
        let text = std::fs::read_to_string(&path).map_err(|error| {
            format!(
                "cannot read {}: {}",
                path.display(),
                tandem_net::describe_io("reading the trusted store", &error)
            )
        })?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("cannot parse {}: {e}", path.display()))?;

        let version = value.get("version").and_then(|v| v.as_u64());
        let store = match version {
            Some(2) => {
                let file: CredentialsFile = serde_json::from_value(value)
                    .map_err(|e| format!("invalid credentials file: {e}"))?;
                Self {
                    path,
                    last_device_id: file.last_device_id,
                    peers: file.peers,
                    generation: 0,
                }
            }
            Some(other) => {
                return Err(format!("unsupported credentials version {other}"));
            }
            None => {
                let legacy: LegacyCredentials = serde_json::from_value(value)
                    .map_err(|e| format!("invalid legacy credentials file: {e}"))?;
                Self {
                    path,
                    last_device_id: None,
                    peers: vec![TrustedPeer {
                        device_id: String::new(),
                        name: legacy.server_name,
                        host: legacy.host,
                        port: legacy.port,
                        token: legacy.token,
                        fingerprint: legacy.fingerprint,
                        last_seen_ms: 0,
                    }],
                    generation: 0,
                }
            }
        };
        if version != Some(2) {
            // Persist the migrated form. A failure here is not fatal: the data
            // is in memory and the next save retries.
            let _ = store.save();
        }
        Ok(store)
    }

    /// Serialized image for a blocking write.
    pub fn image(&self) -> std::io::Result<CredentialsImage> {
        let file = CredentialsFile {
            version: CREDENTIALS_VERSION,
            last_device_id: self.last_device_id.clone(),
            peers: self.peers.clone(),
        };
        let text = serde_json::to_string_pretty(&file)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        Ok(CredentialsImage {
            path: self.path.clone(),
            text,
            generation: self.generation,
        })
    }

    /// Monotonic in-memory mutation counter.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Persist the store atomically.
    pub fn save(&self) -> std::io::Result<()> {
        self.image()?.write()
    }

    /// Path of the backing JSON file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// All trusted peers.
    pub fn peers(&self) -> &[TrustedPeer] {
        &self.peers
    }

    /// Number of trusted peers.
    pub fn len(&self) -> usize {
        self.peers.len()
    }

    /// Whether no peer is trusted.
    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }

    /// Look up a peer by device id.
    pub fn get(&self, device_id: &str) -> Option<&TrustedPeer> {
        if device_id.is_empty() {
            return None;
        }
        self.peers.iter().find(|p| p.device_id == device_id)
    }

    /// Look up a peer by endpoint (used by migrated, id-less records).
    pub fn find_by_endpoint(&self, host: &str, port: u16) -> Option<&TrustedPeer> {
        self.peers
            .iter()
            .find(|p| p.host.eq_ignore_ascii_case(host) && p.port == port)
    }

    /// The device id used most recently.
    pub fn last_device_id(&self) -> Option<&str> {
        self.last_device_id.as_deref()
    }

    /// Mark a device as the most recently used one.
    pub fn set_last_used(&mut self, device_id: &str) {
        if !device_id.is_empty() {
            self.generation = self.generation.wrapping_add(1);
            self.last_device_id = Some(device_id.to_string());
        }
    }

    /// The peer to try first: the last used one, or the first saved one.
    pub fn preferred(&self) -> Option<&TrustedPeer> {
        self.last_device_id
            .as_deref()
            .and_then(|id| self.get(id))
            .or_else(|| self.peers.first())
    }

    /// Insert or replace a peer. Returns true when an existing record was
    /// replaced. Matching is by device id, falling back to host+port for
    /// migrated records without an id.
    pub fn upsert(&mut self, peer: TrustedPeer) -> bool {
        let existing = if !peer.device_id.is_empty() {
            self.peers
                .iter_mut()
                .find(|p| p.device_id == peer.device_id)
        } else {
            self.peers
                .iter_mut()
                .find(|p| p.host.eq_ignore_ascii_case(&peer.host) && p.port == peer.port)
        };
        let result = match existing {
            Some(slot) => {
                *slot = peer;
                true
            }
            None => {
                self.peers.push(peer);
                false
            }
        };
        self.generation = self.generation.wrapping_add(1);
        result
    }

    /// Remove one peer by device id. Returns whether anything was removed.
    pub fn forget(&mut self, device_id: &str) -> std::io::Result<bool> {
        let before = self.peers.len();
        self.peers.retain(|p| p.device_id != device_id);
        let removed = self.peers.len() != before;
        if removed {
            self.generation = self.generation.wrapping_add(1);
            if self.last_device_id.as_deref() == Some(device_id) {
                self.last_device_id = self.peers.first().map(|p| p.device_id.clone());
            }
            self.save()?;
        }
        Ok(removed)
    }
}

/// Parse `SHA256:<hex>` into a 32-byte fingerprint.
pub fn parse_fingerprint(value: &str) -> Option<[u8; 32]> {
    let hex = value.strip_prefix("SHA256:").unwrap_or(value);
    let bytes = tandem_core::clipboard::hex_decode(hex)?;
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(id: &str, host: &str, port: u16) -> TrustedPeer {
        TrustedPeer {
            device_id: id.to_string(),
            name: format!("PC-{id}"),
            host: host.to_string(),
            port,
            token: "ab".repeat(32),
            fingerprint: format!("SHA256:{}", "00".repeat(32)),
            last_seen_ms: 7,
        }
    }

    #[test]
    fn roundtrip_keeps_last_device() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.json");
        let mut store = TrustedStore::load_from(&path).unwrap();
        store.upsert(peer("a", "10.0.0.2", 24800));
        store.upsert(peer("b", "10.0.0.3", 24801));
        store.set_last_used("b");
        store.save().unwrap();

        let loaded = TrustedStore::load_from(&path).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.last_device_id(), Some("b"));
        assert_eq!(loaded.get("b").unwrap().host, "10.0.0.3");
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["version"], 2);
        assert_eq!(value["peers"][0]["device_id"], "a");
        assert!(value["peers"][0].get("token").is_some());
    }

    #[test]
    fn migrates_version_one_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.json");
        std::fs::write(
            &path,
            r#"{
                "host": "192.168.1.5",
                "port": 24800,
                "token": "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff",
                "fingerprint": "SHA256:1111111111111111111111111111111111111111111111111111111111111111",
                "server_name": "DESKTOP-OLD"
            }"#,
        )
        .unwrap();

        let store = TrustedStore::load_from(&path).unwrap();
        assert_eq!(store.len(), 1);
        let migrated = store.preferred().unwrap();
        assert_eq!(migrated.name, "DESKTOP-OLD");
        assert_eq!(migrated.host, "192.168.1.5");
        assert_eq!(migrated.port, 24800);
        assert!(migrated.device_id.is_empty());

        // The file is rewritten in v2 form.
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["version"], 2);
        assert!(value["last_device_id"].is_null());
        assert_eq!(value["peers"][0]["name"], "DESKTOP-OLD");
    }

    #[test]
    fn forget_removes_one_peer_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.json");
        let mut store = TrustedStore::load_from(&path).unwrap();
        store.upsert(peer("a", "10.0.0.2", 24800));
        store.upsert(peer("b", "10.0.0.3", 24800));
        store.set_last_used("a");
        store.save().unwrap();

        assert!(store.forget("a").unwrap());
        assert_eq!(store.len(), 1);
        assert_eq!(store.last_device_id(), Some("b"));
        assert!(!store.forget("zzz").unwrap());

        let reloaded = TrustedStore::load_from(&path).unwrap();
        assert_eq!(reloaded.len(), 1);
        assert!(reloaded.get("b").is_some());
    }

    #[test]
    fn upsert_replaces_matching_device() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = TrustedStore::load_from(&dir.path().join("client.json")).unwrap();
        assert!(!store.upsert(peer("a", "10.0.0.2", 24800)));
        let mut updated = peer("a", "10.0.0.9", 24900);
        updated.name = "RENAMED".to_string();
        assert!(store.upsert(updated));
        assert_eq!(store.len(), 1);
        assert_eq!(store.get("a").unwrap().name, "RENAMED");
        assert_eq!(store.get("a").unwrap().port, 24900);
    }

    #[test]
    fn rejects_unknown_version_and_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.json");
        std::fs::write(&path, r#"{"version": 9, "peers": []}"#).unwrap();
        assert!(TrustedStore::load_from(&path).is_err());
        std::fs::write(&path, "not json").unwrap();
        assert!(TrustedStore::load_from(&path).is_err());
    }

    #[test]
    fn fingerprint_parser_is_strict() {
        let value = format!("SHA256:{}", "ab".repeat(32));
        assert!(parse_fingerprint(&value).is_some());
        assert!(parse_fingerprint("SHA256:abcd").is_none());
        assert!(parse_fingerprint("zz").is_none());
    }

    #[test]
    fn io_failures_are_english_with_an_os_code() {
        let message = io_failure(
            "writing the trusted store",
            std::io::Error::from_raw_os_error(5),
        )
        .to_string();
        assert!(message.contains("os error 5"), "{message}");
        assert!(!message.contains('\u{FFFD}'), "{message}");
        assert!(
            !message.contains("Отказано") && !message.contains("Access is denied"),
            "the localized OS text leaked into the error: {message}"
        );

        // A directory where the file is expected fails to read; the error must
        // name the operation instead of the system text.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.json");
        std::fs::create_dir(&path).unwrap();
        let error = TrustedStore::load_from(&path).unwrap_err();
        assert!(error.contains("reading the trusted store"), "{error}");
        assert!(!error.contains('\u{FFFD}'), "{error}");
    }
}

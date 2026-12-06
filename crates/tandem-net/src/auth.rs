//! Authorised clients and long-lived tokens.
//!
//! Only the SHA-256 of a token is stored. A leaked `clients.json` therefore
//! does not allow an attacker to authenticate.

use std::path::{Path, PathBuf};

use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::{constant_time_eq, unix_ms, NetError, Result};

/// One paired client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRecord {
    /// Stable device id.
    pub device_id: String,
    /// Last known display name.
    pub device_name: String,
    /// Lower-case hex SHA-256 of the token.
    pub token_sha256: String,
    /// When the client was paired (UNIX ms).
    pub created_at_ms: u64,
    /// Last successful authentication (UNIX ms).
    pub last_seen_ms: Option<u64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ClientFile {
    #[serde(default)]
    clients: Vec<ClientRecord>,
}

/// Persistent list of paired clients.
#[derive(Debug)]
pub struct ClientStore {
    path: PathBuf,
    records: Vec<ClientRecord>,
    /// [`ClientStore::authorize`] updated a `last_seen_ms` that is not on disk
    /// yet. Written by [`ClientStore::flush_last_seen`], never by `authorize`.
    last_seen_dirty: bool,
}

impl ClientStore {
    /// An empty store backed by `path`.
    pub fn empty(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            records: Vec::new(),
            last_seen_dirty: false,
        }
    }

    /// Load the store; a missing file is an empty store.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if !path.exists() {
            return Ok(Self {
                path,
                records: Vec::new(),
                last_seen_dirty: false,
            });
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| NetError::io("reading the clients file", e))?;
        let file: ClientFile = serde_json::from_str(&text)
            .map_err(|e| NetError::Auth(format!("cannot parse clients file: {e}")))?;
        Ok(Self {
            path,
            records: file.clients,
            last_seen_dirty: false,
        })
    }

    /// Persist the store atomically.
    pub fn save(&mut self) -> Result<()> {
        let file = ClientFile {
            clients: self.records.clone(),
        };
        let text = serde_json::to_string_pretty(&file)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, text).map_err(|e| NetError::io("writing the clients file", e))?;
        std::fs::rename(&tmp, &self.path)
            .map_err(|e| NetError::io("replacing the clients file", e))?;
        self.last_seen_dirty = false;
        Ok(())
    }

    /// Check a token and update `last_seen_ms` on success.
    ///
    /// The comparison is constant time with respect to the stored hash.
    /// `last_seen_ms` is updated in memory only; see
    /// [`ClientStore::flush_last_seen`] for persisting it off the auth path.
    pub fn authorize(&mut self, token: &str) -> Option<ClientRecord> {
        let hash = tandem_core::clipboard::sha256(token.as_bytes());
        let hash_hex = tandem_core::clipboard::hex(&hash);
        let now = unix_ms();
        let mut found = None;
        for record in &mut self.records {
            if constant_time_eq(record.token_sha256.as_bytes(), hash_hex.as_bytes()) {
                record.last_seen_ms = Some(now);
                self.last_seen_dirty = true;
                found = Some(record.clone());
                break;
            }
        }
        found
    }

    /// Persist `last_seen_ms` updates collected by [`ClientStore::authorize`].
    ///
    /// This performs blocking file I/O: call it from `spawn_blocking` or the
    /// shutdown path, never from the per-connection authentication path.
    /// Returns whether anything was written; a store with no pending update is
    /// left untouched.
    pub fn flush_last_seen(&mut self) -> Result<bool> {
        if !self.last_seen_dirty {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }

    /// Issue a new token for a device, replacing any previous token for it.
    ///
    /// Returns the plaintext token; the caller must send it to the client and
    /// then forget it.
    pub fn issue(&mut self, device_id: &str, device_name: &str) -> Result<String> {
        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        let token = tandem_core::clipboard::hex(&bytes);
        let hash = tandem_core::clipboard::sha256(token.as_bytes());

        self.records.retain(|record| record.device_id != device_id);
        self.records.push(ClientRecord {
            device_id: device_id.to_string(),
            device_name: device_name.to_string(),
            token_sha256: tandem_core::clipboard::hex(&hash),
            created_at_ms: unix_ms(),
            last_seen_ms: None,
        });
        // Persist immediately: this is called once per pairing, not on the
        // hot authentication path. A disk failure must fail pairing instead of
        // handing out a token that disappears on restart.
        self.save()?;
        Ok(token)
    }

    /// Remove every paired client.
    pub fn revoke_all(&mut self) -> Result<()> {
        self.records.clear();
        self.save()
    }

    /// Remove one client by device id. Returns whether it existed.
    pub fn revoke(&mut self, device_id: &str) -> Result<bool> {
        let before = self.records.len();
        self.records.retain(|r| r.device_id != device_id);
        let changed = self.records.len() != before;
        if changed {
            self.save()?;
        }
        Ok(changed)
    }

    /// Number of paired clients.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether no clients are paired.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Whether this device id is already paired.
    pub fn has_device(&self, device_id: &str) -> bool {
        self.records.iter().any(|r| r.device_id == device_id)
    }

    /// Look up a record by device id.
    pub fn record(&self, device_id: &str) -> Option<&ClientRecord> {
        self.records.iter().find(|r| r.device_id == device_id)
    }

    /// Read-only view of the records.
    pub fn records(&self) -> &[ClientRecord] {
        &self.records
    }

    /// Path of the backing JSON file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_and_authorize() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clients.json");
        let mut store = ClientStore::load(&path).unwrap();
        let token = store.issue("device-a", "Alpha").unwrap();
        assert_eq!(store.len(), 1);
        assert_eq!(store.authorize(&token).unwrap().device_id, "device-a");
        assert!(store.authorize("deadbeef").is_none());

        // Reload from disk and verify the token still works.
        let mut reloaded = ClientStore::load(&path).unwrap();
        assert_eq!(reloaded.authorize(&token).unwrap().device_name, "Alpha");
    }

    #[test]
    fn reissue_replaces_old_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clients.json");
        let mut store = ClientStore::load(&path).unwrap();
        let first = store.issue("device-a", "Alpha").unwrap();
        let second = store.issue("device-a", "Alpha 2").unwrap();
        assert_eq!(store.len(), 1);
        assert!(store.authorize(&first).is_none());
        assert_eq!(store.authorize(&second).unwrap().device_name, "Alpha 2");
    }

    #[test]
    fn revoke_all_removes_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clients.json");
        let mut store = ClientStore::load(&path).unwrap();
        let token = store.issue("device-a", "Alpha").unwrap();
        store.revoke_all().unwrap();
        assert!(store.is_empty());
        assert!(store.authorize(&token).is_none());
    }

    #[test]
    fn token_is_256_bits_of_hex() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ClientStore::empty(dir.path().join("clients.json"));
        let token = store.issue("id", "name").unwrap();
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn last_seen_is_persisted_by_flush_not_by_authorize() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clients.json");
        let mut store = ClientStore::load(&path).unwrap();
        let token = store.issue("device-a", "Alpha").unwrap();

        // A fresh pairing has never been seen.
        let reloaded = ClientStore::load(&path).unwrap();
        assert!(reloaded.record("device-a").unwrap().last_seen_ms.is_none());

        assert_eq!(store.authorize(&token).unwrap().device_id, "device-a");
        // `authorize` must not touch the disk: the file still says "never seen".
        let reloaded = ClientStore::load(&path).unwrap();
        assert!(
            reloaded.record("device-a").unwrap().last_seen_ms.is_none(),
            "authorize must not block on file I/O"
        );

        assert!(store.flush_last_seen().unwrap());
        let reloaded = ClientStore::load(&path).unwrap();
        assert!(
            reloaded.record("device-a").unwrap().last_seen_ms.is_some(),
            "flush_last_seen must persist the timestamp"
        );
        // Nothing changed since: a second flush is a no-op.
        assert!(!store.flush_last_seen().unwrap());
    }
}

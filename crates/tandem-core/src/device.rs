//! Stable device identity.
//!
//! The id is generated once and persisted under `identity/device.json`. It is
//! used in pairing records and logs; it is not a secret.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::paths::Paths;

/// Identity advertised to peers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceIdentity {
    /// Stable UUID v4.
    pub id: String,
    /// Human-readable name (may change).
    pub name: String,
}

impl DeviceIdentity {
    /// Create a fresh identity.
    pub fn generate(name: impl Into<String>) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.into(),
        }
    }

    /// Load the identity or create and persist a new one.
    pub fn load_or_create(paths: &Paths, name: impl Into<String>) -> Result<Self> {
        let path = paths.device_file();
        if path.exists() {
            let text = std::fs::read_to_string(&path).map_err(|source| CoreError::Read {
                path: path.clone(),
                source,
            })?;
            let mut identity: DeviceIdentity = serde_json::from_str(&text)?;
            if identity.id.trim().is_empty() {
                return Err(CoreError::Identity("device id is empty".to_string()));
            }
            let name = name.into();
            if !name.trim().is_empty() {
                identity.name = name;
            }
            return Ok(identity);
        }
        let identity = Self::generate(name);
        identity.save(&path)?;
        Ok(identity)
    }

    /// Persist the identity.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = serde_json::to_string_pretty(self)?;
        std::fs::write(path, text).map_err(|source| CoreError::Write {
            path: path.to_path_buf(),
            source,
        })
    }
}

/// Backwards-compatible alias used by the CLI.
pub type Device = DeviceIdentity;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        let first = DeviceIdentity::load_or_create(&paths, "Alpha").unwrap();
        let second = DeviceIdentity::load_or_create(&paths, "Alpha").unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(second.name, "Alpha");
    }

    #[test]
    fn rename_keeps_id() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        let first = DeviceIdentity::load_or_create(&paths, "Alpha").unwrap();
        let second = DeviceIdentity::load_or_create(&paths, "Beta").unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(second.name, "Beta");
    }
}

//! Filesystem locations owned by Tandem.
//!
//! Everything lives under `%APPDATA%\Tandem` by default. Tests and portable
//! builds can override the root with `TANDEM_DATA_DIR`.

use std::path::{Path, PathBuf};

use crate::error::{CoreError, Result};

/// Resolved set of application paths.
#[derive(Debug, Clone)]
pub struct Paths {
    root: PathBuf,
}

impl Paths {
    /// Resolve paths from the environment and create the directory skeleton.
    pub fn resolve() -> Result<Self> {
        let root = if let Some(dir) = std::env::var_os("TANDEM_DATA_DIR") {
            PathBuf::from(dir)
        } else {
            let appdata = std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
                .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
                .ok_or(CoreError::NoDataDir)?;
            appdata.join("Tandem")
        };

        let paths = Self { root };
        paths.ensure()?;
        Ok(paths)
    }

    /// Use an explicit root (useful for tests and embedding).
    pub fn with_root(root: impl Into<PathBuf>) -> Result<Self> {
        let paths = Self { root: root.into() };
        paths.ensure()?;
        Ok(paths)
    }

    fn ensure(&self) -> Result<()> {
        for dir in [
            self.root.clone(),
            self.identity_dir(),
            self.logs_dir(),
            self.transfers_dir(),
        ] {
            std::fs::create_dir_all(&dir)
                .map_err(|source| CoreError::Write { path: dir, source })?;
        }
        Ok(())
    }

    /// Root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Main configuration file.
    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    /// Directory containing certificates, tokens and device identity.
    pub fn identity_dir(&self) -> PathBuf {
        self.root.join("identity")
    }

    /// Server certificate (public).
    pub fn cert_file(&self) -> PathBuf {
        self.identity_dir().join("cert.pem")
    }

    /// Server private key. Never log or transmit this file.
    pub fn key_file(&self) -> PathBuf {
        self.identity_dir().join("key.pem")
    }

    /// Persisted device identity (`id` + display name).
    pub fn device_file(&self) -> PathBuf {
        self.identity_dir().join("device.json")
    }

    /// Authorised clients and their token hashes (server side).
    pub fn clients_file(&self) -> PathBuf {
        self.identity_dir().join("clients.json")
    }

    /// Trusted primaries, tokens and pinned fingerprints (client side, v2).
    ///
    /// Older installs stored a single credential here; it is migrated in place.
    pub fn client_file(&self) -> PathBuf {
        self.identity_dir().join("client.json")
    }

    /// Log directory.
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// Default directory for received files.
    pub fn transfers_dir(&self) -> PathBuf {
        self.root.join("transfers")
    }

    /// File containing the local control API port, written by the daemon.
    pub fn control_port_file(&self) -> PathBuf {
        self.root.join("control.port")
    }

    /// Per-install secret required by the loopback control API.
    pub fn daemon_token_file(&self) -> PathBuf {
        self.root.join("daemon.token")
    }
}

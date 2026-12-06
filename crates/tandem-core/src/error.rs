//! Error types shared across Tandem crates.

use std::path::PathBuf;

/// Result alias used throughout the core crate.
pub type Result<T> = std::result::Result<T, CoreError>;

/// Errors produced by configuration, identity and filesystem helpers.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    /// A configuration file could not be read.
    #[error("cannot read config {path}: {source}")]
    ConfigRead {
        /// Path that failed.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// A configuration file could not be parsed.
    #[error("invalid config {path}: {source}")]
    ConfigParse {
        /// Path that failed.
        path: PathBuf,
        /// TOML parse error.
        #[source]
        source: toml::de::Error,
    },

    /// A configuration value is outside its allowed range.
    #[error("invalid configuration: {0}")]
    ConfigInvalid(String),

    /// Writing a file failed.
    #[error("cannot write {path}: {source}")]
    Write {
        /// Path that failed.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// Reading a file failed.
    #[error("cannot read {path}: {source}")]
    Read {
        /// Path that failed.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// JSON serialization failed.
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),

    /// The device identity is missing or malformed.
    #[error("invalid device identity: {0}")]
    Identity(String),

    /// There is no usable application data directory.
    #[error("cannot determine the application data directory")]
    NoDataDir,
}

//! Configuration model and loading.
//!
//! The config is plain TOML, because users must be able to edit and diff it.
//! Secrets never live here: tokens and certificates are stored under
//! `identity/` and are managed by `tandem-net`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::geometry::Edge;
use crate::paths::Paths;

/// Role of this installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Owns the physical input and listens for a secondary.
    #[default]
    Primary,
    /// Connects to a primary and injects the received input.
    Secondary,
}

impl Role {
    /// Whether this role owns the physical input.
    pub fn is_primary(self) -> bool {
        matches!(self, Role::Primary)
    }
}

/// Side on which the secondary screen is attached to the primary.
pub type Side = Edge;

/// Network settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct NetworkConfig {
    /// Address the primary listens on. `0.0.0.0` means all interfaces.
    pub bind: String,
    /// TCP port of the primary.
    pub port: u16,
    /// Timeout for the TCP and TLS handshake.
    pub connect_timeout_ms: u64,
    /// Interval between heartbeat pings.
    pub heartbeat_ms: u64,
    /// Close the session after this long without a pong.
    pub dead_after_ms: u64,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0".to_string(),
            port: crate::version::DEFAULT_PORT,
            connect_timeout_ms: 5_000,
            heartbeat_ms: 2_000,
            dead_after_ms: 6_000,
        }
    }
}

/// Screen layout between the two machines.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct LayoutConfig {
    /// Where the secondary screen sits relative to the primary.
    pub side: Side,
    /// Dwell time on the edge before switching. `0` switches immediately.
    pub switch_delay_ms: u32,
    /// How close to the edge (in pixels) the cursor must be.
    pub edge_margin_px: u32,
    /// Distance from the edge to warp the cursor after returning.
    pub warp_inset_px: u32,
    /// Number of pixels of movement required to leave the remote screen.
    pub return_margin_px: u32,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            side: Side::Right,
            switch_delay_ms: 0,
            edge_margin_px: 1,
            warp_inset_px: 2,
            return_margin_px: 1,
        }
    }
}

/// A physical key identified by its set-1 scan code.
///
/// The daemon sees raw scan codes from the low-level keyboard hook, so the
/// configured hotkey is resolved to this form once per session instead of
/// string-comparing every key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeyKey {
    /// Scan code from the low-level hook (set 1).
    pub scancode: u16,
    /// True for `E0`-prefixed keys (NumLock, arrows, right Ctrl/Alt, ...).
    pub extended: bool,
}

impl HotkeyKey {
    /// ScrollLock (`0x46`), the default escape hatch.
    pub const SCROLL_LOCK: Self = Self {
        scancode: 0x46,
        extended: false,
    };
    /// Pause: the `E1 45` sequence, not extended.
    pub const PAUSE: Self = Self {
        scancode: 0x45,
        extended: false,
    };
    /// NumLock: `E0 45`, i.e. the same scan code as Pause but extended.
    pub const NUM_LOCK: Self = Self {
        scancode: 0x45,
        extended: true,
    };

    /// Whether a real key press can produce exactly this key.
    ///
    /// Used to reject `scan:` values that would never fire. The hook reports
    /// set-1 scan codes with the `E0` prefix folded into
    /// [`HotkeyKey::extended`], so:
    ///
    /// - scan code 0 is never reported (the Win32 hook drops it), and a scan
    ///   code is one byte wide, so anything above `0xFF` cannot match either;
    /// - `0x46` exists only without `E0` (ScrollLock): `E0 46` is the
    ///   `Ctrl+Break` chord, not a key of its own, so it can never match a
    ///   single key press;
    /// - `0x45` is NumLock with `E0` (`VK_NUMLOCK` maps to `E0 45`) and Pause
    ///   without it (the `E1 1D 45` sequence is reported as a bare `45`). Both
    ///   are real keys, so both states stay valid.
    pub fn is_reachable(self) -> bool {
        match self {
            Self { scancode: 0, .. } => false,
            Self { scancode, .. } if scancode > 0xFF => false,
            Self {
                scancode: 0x46,
                extended: true,
            } => false,
            _ => true,
        }
    }

    /// Short stable name for logs.
    pub fn name(self) -> &'static str {
        match self {
            Self::SCROLL_LOCK => "ScrollLock",
            Self::PAUSE => "Pause",
            Self::NUM_LOCK => "NumLock",
            _ => "custom",
        }
    }
}

/// Parse a configured hotkey name into a scan code.
///
/// Accepted, case-insensitively: `ScrollLock`, `Pause`, `NumLock`, and an
/// explicit `scan:<code>[:extended]` where `<code>` is decimal or `0x`-prefixed
/// hex (`scan:0x45:extended` is NumLock, `scan:0x45` is Pause).
///
/// Anything else returns `None`; the caller must then fall back to ScrollLock so
/// a typo in the config can never leave the user without an escape hatch. That
/// includes values that can never arrive from the keyboard hook (see
/// [`HotkeyKey::is_reachable`]): silently binding a key that never fires would
/// hide the mistake until the user needed the escape hatch.
pub fn parse_hotkey(value: &str) -> Option<HotkeyKey> {
    let value = value.trim();
    if let Some(rest) = value
        .strip_prefix("scan:")
        .or_else(|| value.strip_prefix("SCAN:"))
    {
        let (code, extended) = match rest.split_once(':') {
            Some((code, flag)) => {
                // An unknown suffix used to be read as "not extended", which
                // quietly bound a different key than the one the user named.
                if !flag.trim().eq_ignore_ascii_case("extended") {
                    return None;
                }
                (code, true)
            }
            None => (rest, false),
        };
        let code = code.trim();
        let scancode = match code.strip_prefix("0x").or_else(|| code.strip_prefix("0X")) {
            Some(hex) => u16::from_str_radix(hex, 16).ok()?,
            None => code.parse::<u16>().ok()?,
        };
        let key = HotkeyKey { scancode, extended };
        return key.is_reachable().then_some(key);
    }
    match value.to_ascii_lowercase().replace(['_', '-'], "").as_str() {
        "scrolllock" => Some(HotkeyKey::SCROLL_LOCK),
        "pause" => Some(HotkeyKey::PAUSE),
        "numlock" => Some(HotkeyKey::NUM_LOCK),
        _ => None,
    }
}

/// Local input capture settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct InputConfig {
    /// Key that releases the remote screen.
    ///
    /// One of `ScrollLock` (default), `Pause`, `NumLock`, or an explicit
    /// `scan:<code>` / `scan:<code>:extended` (see [`parse_hotkey`]). An
    /// unknown name falls back to ScrollLock, and the daemon logs a warning
    /// once per session.
    pub hotkey: String,
    /// Hide the local cursor while the remote machine has control.
    pub hide_local_cursor: bool,
    /// Confine the local cursor while captured (defence in depth).
    pub clip_cursor: bool,
    /// Minimum interval between mouse position frames, in milliseconds.
    pub mouse_batch_ms: u64,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            hotkey: "ScrollLock".to_string(),
            hide_local_cursor: true,
            clip_cursor: true,
            mouse_batch_ms: 4,
        }
    }
}

impl InputConfig {
    /// Resolve [`InputConfig::hotkey`] to a scan code.
    ///
    /// An unknown or empty value falls back to [`HotkeyKey::SCROLL_LOCK`]: the
    /// escape hatch must keep working even when the user mistypes the name.
    /// Use [`parse_hotkey`] directly to tell "configured" from "fell back".
    pub fn release_hotkey(&self) -> HotkeyKey {
        parse_hotkey(&self.hotkey).unwrap_or(HotkeyKey::SCROLL_LOCK)
    }
}

/// Clipboard synchronisation settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct ClipboardConfig {
    /// Master switch.
    pub enabled: bool,
    /// Synchronise plain text (M1).
    pub text: bool,
    /// Synchronise images as PNG (M2, accepted but not produced in M1).
    pub images: bool,
    /// Synchronise file lists as `CF_HDROP` (M2).
    pub files: bool,
    /// Maximum payload accepted from a peer.
    pub max_bytes: u64,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            text: true,
            images: false,
            files: true,
            max_bytes: 512 * 1024,
        }
    }
}

/// File transfer settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct FilesConfig {
    /// Allow receiving files.
    pub enabled: bool,
    /// Accept incoming offers without prompting (daemon has no prompt UI in M1).
    pub auto_accept: bool,
    /// Maximum number of files in one transfer.
    pub max_files: usize,
    /// Maximum total transfer size in bytes.
    pub max_total_bytes: u64,
    /// Optional destination directory. Defaults to `<data>/transfers`.
    ///
    /// Must be an absolute path when set. An empty value is treated as unset by
    /// [`Config::download_dir`]; [`Config::validate`] rejects it so a config
    /// written by hand cannot silently root files in the process directory.
    pub download_dir: Option<PathBuf>,
}

impl Default for FilesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_accept: true,
            max_files: 64,
            max_total_bytes: 2 * 1024 * 1024 * 1024,
            download_dir: None,
        }
    }
}

/// Pairing and trust settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct SecurityConfig {
    /// Allow pairing (one-time code or an approval request).
    pub allow_pairing: bool,
    /// Lifetime of a pairing code in seconds.
    pub pair_code_ttl_secs: u64,
    /// Maximum failed attempts before the code is invalidated.
    pub max_pair_attempts: u32,
    /// How long an approval request waits for a human decision.
    pub pair_request_ttl_secs: u64,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            allow_pairing: true,
            pair_code_ttl_secs: 300,
            max_pair_attempts: 5,
            pair_request_ttl_secs: 60,
        }
    }
}

/// Local network discovery settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct DiscoveryConfig {
    /// Answer probes and announce this device on the LAN.
    pub enabled: bool,
    /// UDP port used for probes and announcements.
    pub port: u16,
    /// Seconds between unsolicited announcements.
    pub announce_interval_secs: u64,
    /// Send announcements to the subnet broadcast address.
    ///
    /// Turn this off on networks where broadcast is filtered; probes and unicast
    /// replies still work.
    pub broadcast: bool,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            port: crate::version::DEFAULT_DISCOVERY_PORT,
            announce_interval_secs: 10,
            broadcast: true,
        }
    }
}

/// Local CLI control API.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct ControlConfig {
    /// JSON-line control port on `127.0.0.1`.
    pub port: u16,
}

impl Default for ControlConfig {
    fn default() -> Self {
        Self {
            port: crate::version::DEFAULT_CONTROL_PORT,
        }
    }
}

/// Logging settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct LoggingConfig {
    /// `error`, `warn`, `info`, `debug` or `trace`.
    pub level: String,
    /// Write a rotating log file under `<data>/logs`.
    pub file: bool,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            file: true,
        }
    }
}

/// Window appearance owned by the GUI.
///
/// The GUI writes `theme` (directly by rewriting `config.toml` or through the
/// control API); the daemon only round-trips it and must never fail to start
/// because of it. [`Config::save`] normalises the value before writing, and
/// [`Config::load`] normalises it before validation, so a hand-edited or newer
/// value such as `auto` degrades to `light` instead of blocking `serve`,
/// `connect` or `layout`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct UiConfig {
    /// `light`, `dark` or `system` (case-insensitive on load).
    pub theme: String,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: "light".to_string(),
        }
    }
}

impl UiConfig {
    /// Canonicalise `theme` in place; returns the previous value when changed.
    ///
    /// `light`/`dark`/`system` are accepted case-insensitively and stored in
    /// lowercase. Anything else falls back to `light` so the saved file always
    /// holds a value the GUI understands.
    fn normalize(&mut self) -> Option<String> {
        let canonical = match self.theme.trim().to_ascii_lowercase().as_str() {
            "light" => "light",
            "dark" => "dark",
            "system" => "system",
            _ => "light",
        };
        if self.theme == canonical {
            None
        } else {
            Some(std::mem::replace(&mut self.theme, canonical.to_string()))
        }
    }
}

/// Client-side connection settings (secondary only).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct ClientConfig {
    /// Host or IP of the primary.
    pub host: String,
    /// Port of the primary.
    pub port: u16,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: crate::version::DEFAULT_PORT,
        }
    }
}

/// Complete Tandem configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct Config {
    /// Display name advertised to peers.
    pub device_name: String,
    /// Schema version for migrations.
    #[serde(default)]
    pub config_version: u32,
    /// Role for this installation.
    pub role: Role,
    /// Network settings.
    pub network: NetworkConfig,
    /// Screen layout.
    pub layout: LayoutConfig,
    /// Input capture.
    pub input: InputConfig,
    /// Clipboard synchronisation.
    pub clipboard: ClipboardConfig,
    /// File transfer.
    pub files: FilesConfig,
    /// Security and pairing.
    pub security: SecurityConfig,
    /// LAN discovery.
    pub discovery: DiscoveryConfig,
    /// Local control API.
    pub control: ControlConfig,
    /// Logging.
    pub logging: LoggingConfig,
    /// Window appearance (written by the GUI).
    pub ui: UiConfig,
    /// Client connection target.
    pub client: ClientConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            device_name: default_device_name(),
            config_version: 2,
            role: Role::Primary,
            network: NetworkConfig::default(),
            layout: LayoutConfig::default(),
            input: InputConfig::default(),
            clipboard: ClipboardConfig::default(),
            files: FilesConfig::default(),
            security: SecurityConfig::default(),
            discovery: DiscoveryConfig::default(),
            control: ControlConfig::default(),
            logging: LoggingConfig::default(),
            ui: UiConfig::default(),
            client: ClientConfig::default(),
        }
    }
}

fn default_device_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Tandem".to_string())
}

impl Config {
    /// Load from a file, returning defaults when it does not exist.
    ///
    /// The file is created with default values on first use so users can edit it.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        if path.exists() {
            return Self::load(path);
        }
        let config = Self::default();
        config.save(path)?;
        Ok(config)
    }

    /// Load and validate a configuration file.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|source| CoreError::ConfigRead {
            path: path.to_path_buf(),
            source,
        })?;
        let config: Config = toml::from_str(&text).map_err(|source| CoreError::ConfigParse {
            path: path.to_path_buf(),
            source,
        })?;
        let mut config = config;
        // Cosmetic fields are normalised before validation: a hand-edited
        // `theme = "auto"` must never stop the daemon from starting.
        config.normalize_ui();
        if config.config_version < 1 {
            // Migrate pre-file-clipboard configs: the old default was `false`,
            // which would silently disable the new Ctrl+C/Ctrl+V file flow.
            config.clipboard.files = true;
            config.config_version = 1;
            let _ = config.save(path);
        }
        if config.config_version < 2 {
            // v2 adds LAN discovery. A v1 file has no `[discovery]` section, so
            // serde already filled in the defaults; do not overwrite a section
            // that the user may have added manually. The removed `[dashboard]`
            // section is ignored by serde. This rewrites the file once and does
            // not preserve comments.
            config.config_version = 2;
            let _ = config.save(path);
        }
        config.validate()?;
        Ok(config)
    }

    /// Save atomically (write to `.tmp`, then rename).
    ///
    /// Cosmetic GUI-owned fields are normalised in the written copy, so saving
    /// never fails because of `ui.theme` and the file always round-trips to a
    /// value the GUI understands. `self` is left untouched.
    pub fn save(&self, path: &Path) -> Result<()> {
        let mut config = self.clone();
        config.normalize_ui();
        config.validate()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| CoreError::Write {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let text = toml::to_string_pretty(&config)
            .map_err(|e| CoreError::ConfigInvalid(format!("cannot serialise config: {e}")))?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).map_err(|source| CoreError::Write {
            path: tmp.clone(),
            source,
        })?;
        std::fs::rename(&tmp, path).map_err(|source| CoreError::Write {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(())
    }

    /// Normalise GUI-owned cosmetic fields, logging when a value is replaced.
    ///
    /// These fields are not invariants: refusing to start because a theme name
    /// is unknown would brick the daemon over a cosmetic setting, and `save`
    /// (used by `layout`) would fail with it.
    fn normalize_ui(&mut self) {
        if let Some(previous) = self.ui.normalize() {
            tracing::warn!(
                theme = %previous,
                "unsupported ui.theme in config; using 'light'"
            );
        }
    }

    /// Validate invariants that would otherwise produce confusing runtime errors.
    pub fn validate(&self) -> Result<()> {
        if self.device_name.trim().is_empty() {
            return Err(CoreError::ConfigInvalid(
                "device_name must not be empty".to_string(),
            ));
        }
        if self.device_name.chars().count() > 64 {
            return Err(CoreError::ConfigInvalid(
                "device_name must be at most 64 characters".to_string(),
            ));
        }
        if self.network.port == 0 {
            return Err(CoreError::ConfigInvalid(
                "network.port must be between 1 and 65535".to_string(),
            ));
        }
        if self.network.heartbeat_ms < 50 {
            return Err(CoreError::ConfigInvalid(
                "network.heartbeat_ms must be at least 50 ms".to_string(),
            ));
        }
        // The session needs three observed missed heartbeats before it may
        // declare the peer dead, so a shorter `dead_after_ms` is raised to
        // `max(dead_after_ms, 3 * heartbeat_ms)` by the daemon (with a warning)
        // instead of rejecting a config that used to start fine.
        if self.network.dead_after_ms <= self.network.heartbeat_ms {
            return Err(CoreError::ConfigInvalid(
                "network.dead_after_ms must be greater than network.heartbeat_ms".to_string(),
            ));
        }
        if self.network.connect_timeout_ms == 0 {
            return Err(CoreError::ConfigInvalid(
                "network.connect_timeout_ms must be greater than zero".to_string(),
            ));
        }
        if self.clipboard.max_bytes > 16 * 1024 * 1024 {
            return Err(CoreError::ConfigInvalid(
                "clipboard.max_bytes must not exceed 16 MiB".to_string(),
            ));
        }
        if self.files.max_files == 0 {
            return Err(CoreError::ConfigInvalid(
                "files.max_files must be greater than zero".to_string(),
            ));
        }
        if self.files.max_files > u16::MAX as usize {
            return Err(CoreError::ConfigInvalid(
                "files.max_files must fit in u16 (wire file index)".to_string(),
            ));
        }
        if self.files.max_total_bytes == 0 {
            return Err(CoreError::ConfigInvalid(
                "files.max_total_bytes must be greater than zero".to_string(),
            ));
        }
        if let Some(download_dir) = self.files.download_dir.as_deref() {
            if download_dir.as_os_str().is_empty() {
                return Err(CoreError::ConfigInvalid(
                    "files.download_dir must be an absolute path, not empty; remove the key to \
                     use the default transfers folder"
                        .to_string(),
                ));
            }
            if download_dir.is_relative() {
                return Err(CoreError::ConfigInvalid(format!(
                    "files.download_dir must be an absolute path, got a relative one: {}",
                    download_dir.display()
                )));
            }
        }
        if self.security.pair_code_ttl_secs < 30 {
            return Err(CoreError::ConfigInvalid(
                "security.pair_code_ttl_secs must be at least 30".to_string(),
            ));
        }
        if self.security.pair_request_ttl_secs == 0 || self.security.pair_request_ttl_secs > 120 {
            return Err(CoreError::ConfigInvalid(
                "security.pair_request_ttl_secs must be between 1 and 120".to_string(),
            ));
        }
        if self.input.mouse_batch_ms == 0 || self.input.mouse_batch_ms > 50 {
            return Err(CoreError::ConfigInvalid(
                "input.mouse_batch_ms must be between 1 and 50".to_string(),
            ));
        }
        if self.discovery.enabled && self.discovery.port == 0 {
            return Err(CoreError::ConfigInvalid(
                "discovery.port must be between 1 and 65535".to_string(),
            ));
        }
        if self.discovery.enabled && self.discovery.announce_interval_secs == 0 {
            return Err(CoreError::ConfigInvalid(
                "discovery.announce_interval_secs must be greater than zero".to_string(),
            ));
        }
        Ok(())
    }

    /// Directory where received files are placed.
    ///
    /// A configured empty path counts as unset: `Some("")` used to resolve to
    /// the process working directory, which is where neither the app nor the
    /// user expects received files to appear.
    pub fn download_dir(&self, paths: &Paths) -> PathBuf {
        self.files
            .download_dir
            .as_ref()
            .filter(|path| !path.as_os_str().is_empty())
            .cloned()
            .unwrap_or_else(|| paths.transfers_dir())
    }

    /// Load the configuration for a resolved set of paths.
    pub fn load_for(paths: &Paths) -> Result<Self> {
        Self::load_or_create(&paths.config_file())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use super::*;

    #[test]
    fn defaults_are_valid() {
        Config::default().validate().unwrap();
    }

    #[test]
    fn toml_roundtrip() {
        let mut config = Config::default();
        config.device_name = "DESKTOP-TEST".to_string();
        config.layout.side = Side::Left;
        config.client.host = "192.168.0.10".to_string();
        let text = toml::to_string_pretty(&config).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(config, parsed);
    }

    #[test]
    fn rejects_empty_name() {
        let mut config = Config::default();
        config.device_name = "  ".to_string();
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_bad_heartbeat() {
        let mut config = Config::default();
        config.network.heartbeat_ms = 10_000;
        config.network.dead_after_ms = 5_000;
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_a_zero_heartbeat_interval() {
        let mut config = Config::default();
        config.network.heartbeat_ms = 0;
        config.network.dead_after_ms = 6_000;
        assert!(config.validate().is_err());
    }

    #[test]
    fn accepts_dead_after_shorter_than_three_intervals() {
        // The daemon raises the real deadline to `3 * heartbeat_ms`; a config
        // that used to start must keep starting (wave-3 regression).
        let mut config = Config::default();
        config.network.heartbeat_ms = 2_000;
        config.network.dead_after_ms = 4_000;
        assert!(
            config.validate().is_ok(),
            "a 4 s deadline over a 2 s heartbeat must not brick startup"
        );
        config.network.heartbeat_ms = 10_000;
        config.network.dead_after_ms = 15_000;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn rejects_dead_after_at_or_below_one_interval() {
        let mut config = Config::default();
        config.network.heartbeat_ms = 2_000;
        // Equal is not enough: the peer would be checked and killed within the
        // same interval, before a pong can arrive.
        config.network.dead_after_ms = 2_000;
        assert!(config.validate().is_err());
        config.network.dead_after_ms = 2_001;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn default_heartbeat_settings_are_valid() {
        assert!(Config::default().validate().is_ok());
    }

    #[test]
    fn missing_fields_use_defaults() {
        let parsed: Config = toml::from_str("device_name = \"A\"\n").unwrap();
        assert_eq!(parsed.network.port, crate::version::DEFAULT_PORT);
        assert_eq!(parsed.role, Role::Primary);
    }

    #[test]
    fn migrates_pre_file_clipboard_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "device_name = \"OLD\"\n\n[clipboard]\nfiles = false\n",
        )
        .unwrap();
        let loaded = Config::load(&path).unwrap();
        assert!(
            loaded.clipboard.files,
            "old config must enable file clipboard"
        );
        assert_eq!(loaded.config_version, 2);
        assert!(loaded.discovery.enabled);
        assert_eq!(
            loaded.discovery.port,
            crate::version::DEFAULT_DISCOVERY_PORT
        );
    }

    #[test]
    fn removed_dashboard_section_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "device_name = \"A\"\n\n[dashboard]\nenabled = true\nport = 24803\n",
        )
        .unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.device_name, "A");
        assert_eq!(loaded.config_version, 2);
    }

    #[test]
    fn discovery_port_must_be_non_zero_when_enabled() {
        let mut config = Config::default();
        config.discovery.port = 0;
        assert!(config.validate().is_err());
        config.discovery.enabled = false;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn empty_download_dir_falls_back_to_the_transfers_folder() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        let mut config = Config::default();
        config.files.download_dir = Some(PathBuf::new());
        assert_eq!(
            config.download_dir(&paths),
            paths.transfers_dir(),
            "an empty override must not resolve to the process directory"
        );
    }

    #[test]
    fn relative_download_dir_is_rejected() {
        let mut config = Config::default();
        config.files.download_dir = Some(PathBuf::from("received"));
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("files.download_dir"), "{error}");
        assert!(error.contains("absolute"), "{error}");
        assert!(error.contains("received"), "{error}");

        config.files.download_dir = Some(PathBuf::new());
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("files.download_dir"), "{error}");
        assert!(error.contains("empty"), "{error}");

        config.files.download_dir = Some(std::env::temp_dir().join("tandem-download"));
        config.validate().unwrap();
    }

    #[test]
    fn save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = Config::default();
        config.device_name = "UNIT".to_string();
        config.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.device_name, "UNIT");
        assert_eq!(loaded.layout, config.layout);
    }

    #[test]
    fn ui_theme_roundtrip_preserves_dark() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = Config::default();
        config.ui.theme = "dark".to_string();
        config.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.ui.theme, "dark");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[ui]"), "{text}");
        assert!(text.contains("theme = \"dark\""), "{text}");
    }

    #[test]
    fn missing_ui_section_defaults_to_light() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "device_name = \"A\"\n").unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.ui.theme, "light");
    }

    #[test]
    fn unknown_ui_theme_is_normalized_not_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        // A cosmetic value must never be a hard error: `save` validates too,
        // and a failure there would stop `serve`, `connect` and `layout`.
        let mut config = Config::default();
        config.ui.theme = "auto".to_string();
        config.validate().unwrap();

        std::fs::write(&path, "device_name = \"A\"\n\n[ui]\ntheme = \"auto\"\n").unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.ui.theme, "light");
        loaded.validate().unwrap();

        // Known values are canonicalised case-insensitively and survive a save.
        std::fs::write(&path, "device_name = \"A\"\n\n[ui]\ntheme = \"DARK\"\n").unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.ui.theme, "dark");
        loaded.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("theme = \"dark\""), "{text}");

        // Saving normalises the written copy without mutating the caller.
        let mut raw = Config::default();
        raw.ui.theme = "Auto".to_string();
        raw.save(&path).unwrap();
        assert_eq!(raw.ui.theme, "Auto", "save must not mutate self");
        let saved = Config::load(&path).unwrap();
        assert_eq!(saved.ui.theme, "light");
    }

    #[test]
    fn release_hotkey_accepts_the_documented_names() {
        assert_eq!(parse_hotkey("ScrollLock"), Some(HotkeyKey::SCROLL_LOCK));
        assert_eq!(parse_hotkey(" scrolllock "), Some(HotkeyKey::SCROLL_LOCK));
        assert_eq!(parse_hotkey("Pause"), Some(HotkeyKey::PAUSE));
        assert_eq!(parse_hotkey("NUM_LOCK"), Some(HotkeyKey::NUM_LOCK));
        // NumLock and Pause share scan code 0x45 and differ only by the E0
        // prefix, so the extended flag is part of the key.
        assert_eq!(HotkeyKey::PAUSE.scancode, HotkeyKey::NUM_LOCK.scancode);
        assert_ne!(parse_hotkey("Pause"), parse_hotkey("NumLock"));

        assert_eq!(parse_hotkey("scan:70"), Some(HotkeyKey::SCROLL_LOCK));
        assert_eq!(parse_hotkey("scan:0x46"), Some(HotkeyKey::SCROLL_LOCK));
        assert_eq!(
            parse_hotkey("scan:0x45:extended"),
            Some(HotkeyKey::NUM_LOCK)
        );
        assert_eq!(parse_hotkey("scan:69"), Some(HotkeyKey::PAUSE));
    }

    #[test]
    fn unreachable_scan_codes_are_rejected() {
        // Scan code 0 is never reported by the hook, and a scan code is one
        // byte: both would bind a hotkey that can never fire.
        for bad in ["scan:0", "scan:0x00", "scan:0x1FF", "scan:255:banana"] {
            assert_eq!(parse_hotkey(bad), None, "{bad:?} must not parse");
        }
        // `E0 46` is Ctrl+Break, not a key of its own.
        assert_eq!(parse_hotkey("scan:0x46:extended"), None);
        assert_eq!(parse_hotkey("scan:70:extended"), None);
        // An unknown suffix must not silently mean "not extended".
        assert_eq!(parse_hotkey("scan:0x45:ext"), None);

        // 0x45 exists both ways and both are usable: NumLock with E0, Pause
        // without it (the E1 1D 45 sequence is reported as a bare 45).
        assert_eq!(parse_hotkey("scan:0x45"), Some(HotkeyKey::PAUSE));
        assert_eq!(
            parse_hotkey("scan:0x45:extended"),
            Some(HotkeyKey::NUM_LOCK)
        );
        assert!(HotkeyKey::PAUSE.is_reachable());
        assert!(HotkeyKey::NUM_LOCK.is_reachable());
        assert!(HotkeyKey::SCROLL_LOCK.is_reachable());
        assert!(!HotkeyKey {
            scancode: 0x46,
            extended: true
        }
        .is_reachable());
    }

    #[test]
    fn an_unknown_hotkey_falls_back_to_scroll_lock() {
        // A typo must never lock the user out of the escape hatch.
        for bad in ["", "Scroll", "Ctrl+Alt+Delete", "scan:", "scan:0xZZ", "F13"] {
            assert_eq!(parse_hotkey(bad), None, "{bad:?} must not parse");
        }
        let mut input = InputConfig::default();
        input.hotkey = "nonsense".to_string();
        assert_eq!(input.release_hotkey(), HotkeyKey::SCROLL_LOCK);

        input.hotkey = "Pause".to_string();
        assert_eq!(input.release_hotkey(), HotkeyKey::PAUSE);
    }

    #[test]
    fn hotkey_names_are_stable_for_logs() {
        assert_eq!(HotkeyKey::SCROLL_LOCK.name(), "ScrollLock");
        assert_eq!(HotkeyKey::PAUSE.name(), "Pause");
        assert_eq!(HotkeyKey::NUM_LOCK.name(), "NumLock");
        assert_eq!(
            HotkeyKey {
                scancode: 0x1E,
                extended: false
            }
            .name(),
            "custom"
        );
    }
}

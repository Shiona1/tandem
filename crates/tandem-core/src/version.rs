//! Version and product constants.

/// Human-readable product name.
pub const APP_NAME: &str = "Tandem";

/// Crate version (from `Cargo.toml`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

// The wire protocol version lives in `tandem-proto` (`PROTOCOL_VERSION`),
// next to the message definitions it describes. Keeping a second copy here
// let the two drift apart (3 vs 4), so it was removed.

/// Default TCP port for the primary.
pub const DEFAULT_PORT: u16 = 24_800;

/// Default UDP port used for LAN discovery.
pub const DEFAULT_DISCOVERY_PORT: u16 = 24_801;

/// Default loopback port for the local control API.
pub const DEFAULT_CONTROL_PORT: u16 = 24_802;

/// Magic value stored in `dwExtraInfo` on every event Tandem injects.
///
/// The low-level hooks use this to ignore their own synthetic input without
/// relying on the injected flag (which legitimate tools also set). The value
/// spells "TANDEM" in ASCII with a version nibble.
pub const INJECT_TAG: usize = 0x5441_4E44_454D_0001;

/// `LLMHF_INJECTED` from `MSLLHOOKSTRUCT.flags`.
pub const LLMHF_INJECTED_FLAG: u32 = 0x0000_0001;

/// `LLKHF_INJECTED` from `KBDLLHOOKSTRUCT.flags` (note: bit 4, not bit 0).
pub const LLKHF_INJECTED_FLAG: u32 = 0x0000_0010;

/// `MOUSE_MOVE_ABSOLUTE` from `RAWMOUSE.usFlags`.
pub const RAW_MOUSE_ABSOLUTE_FLAG: u16 = 0x0001;

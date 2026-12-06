//! Small Win32 helpers.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

/// Convert a Rust string into a NUL-terminated UTF-16 buffer.
pub(crate) fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    let mut out: Vec<u16> = value.as_ref().encode_wide().collect();
    out.push(0);
    out
}

/// Last Win32 error code.
pub(crate) fn last_error() -> u32 {
    unsafe { windows_sys::Win32::Foundation::GetLastError() }
}

/// Monotonic milliseconds since boot.
///
/// Reads `KUSER_SHARED_DATA` only: no allocation, no lock, no syscall, so it is
/// safe to call from a low-level hook callback.
#[inline]
pub(crate) fn now_ms() -> u64 {
    // SAFETY: GetTickCount64 has no preconditions and never fails.
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() }
}

/// Format an operation failure with the current Win32 error code.
pub(crate) fn os_error(operation: &'static str) -> tandem_platform::PlatformError {
    tandem_platform::PlatformError::Os {
        operation,
        message: format!("Win32 error {}", last_error()),
    }
}

/// Convert a Windows failure with an explicit error code.
pub(crate) fn os_error_code(operation: &'static str, code: u32) -> tandem_platform::PlatformError {
    tandem_platform::PlatformError::Os {
        operation,
        message: format!("Win32 error {code}"),
    }
}

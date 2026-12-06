//! `DROPFILES`/`CF_HDROP` packing, parsing and clipboard payload helpers.
//!
//! A `CF_HDROP` handle is a `DROPFILES` header followed by a double-NUL
//! terminated list of file names. `fWide` selects UTF-16 (1) or ANSI (0).
//! Everything here is pure except [`alloc_global`] and [`query_hdrop`]; the
//! packing is unit-tested against the exact byte layout documented by Win32.

use std::mem::size_of;
use std::ptr::{null_mut, write_unaligned};

use windows_sys::Win32::Foundation::{GlobalFree, HGLOBAL, POINT};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::UI::Shell::{DragQueryFileW, DROPFILES, HDROP};

use crate::util::last_error;

/// Maximum number of paths accepted in one file-list payload.
///
/// Windows itself imposes no small limit; 4096 keeps our worst case inside the
/// 16 MiB budget even for long paths while supporting "select all" in a large
/// folder.
pub(crate) const MAX_PATHS: usize = 4096;

/// Maximum UTF-16 units per path (the Win32 long-path limit).
pub(crate) const MAX_PATH_UNITS: usize = 32_767;

/// Maximum total payload for a file list (matches the clipboard limit).
pub(crate) const MAX_BYTES: usize = 16 * 1024 * 1024;

/// Why a file list could not be packed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PackError {
    /// No paths were supplied.
    Empty,
    /// More than [`MAX_PATHS`] paths.
    TooMany,
    /// A path was empty, contained a NUL, or exceeded [`MAX_PATH_UNITS`].
    PathTooLong,
    /// The packed payload would exceed [`MAX_BYTES`].
    TooLarge,
}

impl PackError {
    /// Stable English message for logs and `PlatformError::Os`.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            PackError::Empty => "no files in payload",
            PackError::TooMany => "too many files for one drag payload",
            PackError::PathTooLong => "file path is empty, contains NUL, or is too long",
            PackError::TooLarge => "file list exceeds 16 MiB",
        }
    }
}

/// Build a `DROPFILES` + double-NUL UTF-16 `CF_HDROP` image.
///
/// `pFiles` is the header size, `fWide` is 1 and the payload ends with two
/// UTF-16 NULs; this is exactly what `DragQueryFileW` expects.
pub(crate) fn pack(paths: &[String]) -> Result<Vec<u8>, PackError> {
    if paths.is_empty() {
        return Err(PackError::Empty);
    }
    if paths.len() > MAX_PATHS {
        return Err(PackError::TooMany);
    }

    let header_size = size_of::<DROPFILES>();
    let mut units: Vec<u16> = Vec::new();
    for path in paths {
        let encoded: Vec<u16> = path.encode_utf16().collect();
        if encoded.is_empty() || encoded.len() > MAX_PATH_UNITS || encoded.contains(&0) {
            return Err(PackError::PathTooLong);
        }
        units.extend_from_slice(&encoded);
        units.push(0);
        if header_size + units.len() * size_of::<u16>() > MAX_BYTES {
            return Err(PackError::TooLarge);
        }
    }
    // The list terminator: the final path already ends with one NUL, so one
    // more NUL produces the required double NUL.
    units.push(0);

    let total = header_size + units.len() * size_of::<u16>();
    if total > MAX_BYTES {
        return Err(PackError::TooLarge);
    }

    let header = DROPFILES {
        pFiles: header_size as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: 0,
        fWide: 1,
    };
    let mut bytes = vec![0u8; total];
    // SAFETY: `bytes` is at least `header_size` long; `DROPFILES` is packed
    // (alignment 1) so an unaligned write is valid. The UTF-16 payload is
    // copied into the remaining bytes, which is exactly `units.len() * 2`.
    unsafe {
        write_unaligned(bytes.as_mut_ptr() as *mut DROPFILES, header);
        std::ptr::copy_nonoverlapping(
            units.as_ptr() as *const u8,
            bytes.as_mut_ptr().add(header_size),
            units.len() * size_of::<u16>(),
        );
    }
    Ok(bytes)
}

/// Parse a `DROPFILES` image back into paths.
///
/// The hot paths use [`query_hdrop`] so Windows validates its own handle; this
/// parser exists to unit-test the exact byte layout we produce.
#[cfg(test)]
pub(crate) fn parse(bytes: &[u8]) -> Vec<String> {
    let header_size = size_of::<DROPFILES>();
    if bytes.len() < header_size {
        return Vec::new();
    }
    // SAFETY: the slice is at least header_size bytes; the struct is packed so
    // an unaligned read is valid.
    let header = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const DROPFILES) };
    // Packed fields must be copied to locals before they are borrowed.
    let offset = header.pFiles as usize;
    let wide = header.fWide != 0;
    if offset < header_size || offset >= bytes.len() {
        return Vec::new();
    }
    let data = &bytes[offset..];
    if wide {
        parse_utf16(data)
    } else {
        parse_ansi(data)
    }
}

#[cfg(test)]
fn parse_utf16(data: &[u8]) -> Vec<String> {
    let units: Vec<u16> = data
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let mut out = Vec::new();
    let mut start = 0usize;
    for (index, unit) in units.iter().enumerate() {
        if *unit != 0 {
            continue;
        }
        if index > start {
            out.push(String::from_utf16_lossy(&units[start..index]));
            if out.len() >= MAX_PATHS {
                return out;
            }
        } else {
            // Empty entry: with a previous path this is the list terminator.
            if index > 0 {
                break;
            }
        }
        start = index + 1;
    }
    out
}

#[cfg(test)]
fn parse_ansi(data: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    for chunk in data.split(|byte| *byte == 0) {
        if chunk.is_empty() {
            if !out.is_empty() {
                break;
            }
            continue;
        }
        // The ANSI code page is not known here; lossy UTF-8 keeps non-ASCII
        // bytes visible instead of dropping them.
        out.push(String::from_utf8_lossy(chunk).into_owned());
        if out.len() >= MAX_PATHS {
            break;
        }
    }
    out
}

/// Split a newline-separated clipboard payload into paths.
///
/// Empty lines are ignored, a single trailing newline is tolerated and `\r\n`
/// endings are accepted. Paths are not trimmed, so a leading space in a file
/// name survives.
pub(crate) fn split_payload(text: &str) -> Result<Vec<String>, &'static str> {
    let mut paths = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        if line.contains('\0') {
            return Err("file path contains NUL");
        }
        paths.push(line.to_string());
        if paths.len() > MAX_PATHS {
            return Err("too many files for one payload");
        }
    }
    if paths.is_empty() {
        Err("no files in payload")
    } else {
        Ok(paths)
    }
}

/// Read a file list through `DragQueryFileW`.
///
/// Returns `None` for a null handle, an empty list, more than [`MAX_PATHS`]
/// entries or a payload over [`MAX_BYTES`]. Never frees the handle; the owner
/// (clipboard or OLE medium) keeps that responsibility.
pub(crate) fn query_hdrop(hdrop: HDROP) -> Option<Vec<String>> {
    if hdrop.is_null() {
        return None;
    }
    // SAFETY: `hdrop` is a valid CF_HDROP handle for the duration of the call;
    // index 0xFFFFFFFF asks for the file count and writes nothing.
    let count = unsafe { DragQueryFileW(hdrop, u32::MAX, null_mut(), 0) };
    if count == 0 || count as usize > MAX_PATHS {
        return None;
    }
    let mut paths = Vec::with_capacity(count as usize);
    let mut bytes = 0usize;
    for index in 0..count {
        // SAFETY: same handle; null buffer asks for the required length.
        let length = unsafe { DragQueryFileW(hdrop, index, null_mut(), 0) };
        if length == 0 || length as usize > MAX_PATH_UNITS {
            continue;
        }
        let mut buffer = vec![0u16; length as usize + 1];
        // SAFETY: the buffer has length + 1 units, as required.
        let copied =
            unsafe { DragQueryFileW(hdrop, index, buffer.as_mut_ptr(), buffer.len() as u32) };
        if copied == 0 {
            continue;
        }
        let path = String::from_utf16_lossy(&buffer[..copied as usize]);
        bytes = bytes.saturating_add(path.len() + 1);
        if bytes > MAX_BYTES {
            return None;
        }
        paths.push(path);
    }
    if paths.is_empty() {
        None
    } else {
        Some(paths)
    }
}

/// Copy a packed image into a `GMEM_MOVEABLE` global block.
///
/// On success the caller owns the handle: it must be handed to
/// `SetClipboardData`/`PostMessage` or freed with `GlobalFree`. The block is
/// already unlocked, which is what both consumers expect.
pub(crate) fn alloc_global(bytes: &[u8]) -> Result<HGLOBAL, u32> {
    // SAFETY: standard global-memory allocation; the returned handle is
    // checked before use and every failure path frees it.
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
        if handle.is_null() {
            return Err(last_error());
        }
        let destination = GlobalLock(handle) as *mut u8;
        if destination.is_null() {
            let code = last_error();
            GlobalFree(handle);
            return Err(code);
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), destination, bytes.len());
        GlobalUnlock(handle);
        Ok(handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| (*path).to_string()).collect()
    }

    #[test]
    fn header_layout_is_exact() {
        let bytes = pack(&strings(&["C:\\a.txt", "C:\\b.txt"])).expect("pack");
        assert_eq!(size_of::<DROPFILES>(), 20, "DROPFILES must stay 20 bytes");
        // SAFETY: the buffer is at least the header size.
        let header = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const DROPFILES) };
        let p_files = header.pFiles;
        let f_wide = header.fWide;
        let f_nc = header.fNC;
        let pt = header.pt;
        assert_eq!(p_files, 20);
        assert_eq!(f_wide, 1);
        assert_eq!(f_nc, 0);
        assert_eq!(pt.x, 0);
        assert_eq!(pt.y, 0);

        let units: Vec<u16> = bytes[20..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        assert_eq!(units.last(), Some(&0));
        assert_eq!(units[units.len() - 2], 0, "list must end with a double NUL");
        assert_eq!(
            &units[..5],
            &"C:\\a.".encode_utf16().collect::<Vec<_>>()[..]
        );
    }

    #[test]
    fn pack_parse_roundtrip_supports_unicode_and_spaces() {
        let paths = strings(&[
            "C:\\Users\\me\\отчёт 2026.pdf",
            "D:\\projects\\tandem\\target\\debug\\tandem.exe",
            "\\\\server\\share\\a b\\c.txt",
        ]);
        let bytes = pack(&paths).expect("pack");
        assert_eq!(parse(&bytes), paths);
    }

    #[test]
    fn parse_handles_ansi_payloads() {
        // Header with fWide = 0 plus two ANSI names and a double NUL.
        let mut bytes = vec![0u8; 20];
        bytes[0] = 20; // pFiles
                       // fWide stays 0.
        bytes.extend_from_slice(b"C:\\one.txt\0C:\\two.txt\0\0");
        assert_eq!(parse(&bytes), strings(&["C:\\one.txt", "C:\\two.txt"]));
    }

    #[test]
    fn parse_rejects_truncated_headers() {
        assert!(parse(&[]).is_empty());
        assert!(parse(&[0u8; 8]).is_empty());
        // pFiles pointing past the end.
        let mut bytes = vec![0u8; 28];
        bytes[0] = 99;
        assert!(parse(&bytes).is_empty());
        // pFiles pointing into the header.
        bytes[0] = 4;
        assert!(parse(&bytes).is_empty());
    }

    #[test]
    fn pack_limits_are_enforced() {
        assert_eq!(pack(&[]), Err(PackError::Empty));
        assert_eq!(pack(&strings(&[""])), Err(PackError::PathTooLong));

        let many: Vec<String> = (0..MAX_PATHS + 1)
            .map(|index| format!("C:\\file{index}.txt"))
            .collect();
        assert_eq!(pack(&many), Err(PackError::TooMany));

        let huge = "x".repeat(MAX_PATH_UNITS + 1);
        assert_eq!(pack(&[huge]), Err(PackError::PathTooLong));

        let mut total = 0usize;
        let mut paths = Vec::new();
        while total < MAX_BYTES {
            let path = format!("C:\\{}\\", "d".repeat(5000));
            total += path.len() + 1;
            paths.push(path);
        }
        assert_eq!(pack(&paths), Err(PackError::TooLarge));
    }

    #[test]
    fn pack_accepts_more_than_sixty_four_files() {
        let paths: Vec<String> = (0..200)
            .map(|index| format!("C:\\Users\\me\\file{index}.txt"))
            .collect();
        let bytes = pack(&paths).expect("200 files fit");
        assert_eq!(parse(&bytes), paths);
    }

    #[test]
    fn split_payload_accepts_crlf_and_trailing_newline() {
        let paths = split_payload("C:\\a.txt\r\nC:\\b.txt\n").expect("split");
        assert_eq!(paths, strings(&["C:\\a.txt", "C:\\b.txt"]));
        assert!(split_payload("\n\n").is_err());
        assert!(split_payload("C:\\a\0b").is_err());
    }

    #[test]
    fn split_payload_preserves_leading_spaces() {
        assert_eq!(
            split_payload("C:\\ dir\\a.txt").expect("split"),
            strings(&["C:\\ dir\\a.txt"])
        );
    }
}

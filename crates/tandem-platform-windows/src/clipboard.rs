//! Clipboard listener and text/file read/write.
//!
//! The listener runs on its own thread with a hidden window. It debounces
//! `WM_CLIPBOARDUPDATE` before reading, retries `OpenClipboard` with
//! exponential backoff, and never blocks the input hook thread.

use std::mem::{size_of, zeroed};
use std::ptr::null_mut;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tandem_core::clipboard::{ClipboardKind, ClipboardSnapshot};
use tandem_platform::{PlatformError, PlatformEvent, Result};
use windows_sys::Win32::Foundation::{GlobalFree, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
    RemoveClipboardFormatListener, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows_sys::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT, DROPEFFECT_COPY};
use windows_sys::Win32::UI::Shell::{CFSTR_PREFERREDDROPEFFECT, HDROP};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer,
    PostQuitMessage, RegisterClassW, SetTimer, TranslateMessage, MSG, SPI_SETWORKAREA,
    WM_CLIPBOARDUPDATE, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE, WM_SETTINGCHANGE, WM_TIMER,
    WNDCLASSW,
};

use crate::dropfiles::{self, MAX_BYTES};
use crate::util::{last_error, os_error_code, wide};
use crate::Shared;

static CLIP_SHARED: std::sync::OnceLock<Arc<Shared>> = std::sync::OnceLock::new();

/// Serialises every clipboard `open/read/close` and `open/write/close` window.
///
/// `OpenClipboard` is process-wide state: a read on the listener thread and a
/// write from the daemon thread race each other into `ERROR_ACCESS_DENIED`, and
/// the snapshot is then lost after the retries even though nothing is wrong
/// with the clipboard. One mutex spans the whole operation — not just the
/// call — because `CloseClipboard` must pair with its own open before the other
/// thread may take the clipboard.
static CLIPBOARD_OP: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

const DEBOUNCE_MS: u32 = 80;
const TIMER_ID: usize = 1;
const OPEN_ATTEMPTS: u32 = 8;

/// Take the process-wide clipboard lock.
///
/// RAII on purpose: every path below — early return, error, panic — must
/// release the lock, otherwise one failed read would wedge all clipboard
/// traffic forever. Callers hold it for a bounded time: `open_with_retry`
/// gives up after [`OPEN_ATTEMPTS`] attempts.
fn lock_clipboard() -> parking_lot::MutexGuard<'static, ()> {
    CLIPBOARD_OP.lock()
}

/// Try to take the clipboard lock without waiting.
///
/// The listener's window procedure must never block on it. That thread owns the
/// clipboard window, and `OpenClipboard` from any other thread sends
/// `WM_RENDERALLFORMATS` to the current owner: if the owner waited for the
/// writer while the writer waited for the owner to pump, both would stall for
/// the message timeout on every retry.
fn try_lock_clipboard() -> Option<parking_lot::MutexGuard<'static, ()>> {
    CLIPBOARD_OP.try_lock()
}

/// Start the clipboard listener thread.
pub(crate) fn spawn(
    shared: Arc<Shared>,
    ready: std::sync::mpsc::Sender<std::result::Result<(), String>>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("tandem-clipboard".to_string())
        .spawn(move || thread_main(shared, ready))
}

fn thread_main(
    shared: Arc<Shared>,
    ready: std::sync::mpsc::Sender<std::result::Result<(), String>>,
) {
    if CLIP_SHARED.get().is_some() {
        let _ = ready.send(Err(
            "clipboard listener is already running in this process".to_string()
        ));
        return;
    }
    let _ = CLIP_SHARED.set(Arc::clone(&shared));
    let class_name = wide("TandemClipboardWindow");
    // SAFETY: a null module name asks for this executable's module handle; the
    // call has no pointer preconditions.
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let window_class = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(clipboard_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: null_mut(),
        hCursor: null_mut(),
        hbrBackground: null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name.as_ptr(),
    };
    // SAFETY: the class name buffer is NUL-terminated and outlives the call. A
    // duplicate registration in this process fails harmlessly, which is fine:
    // the class already exists with this procedure.
    unsafe {
        RegisterClassW(&window_class);
    }

    // A hidden top-level window (not message-only) so broadcast messages such
    // as WM_DISPLAYCHANGE are delivered.
    // SAFETY: creating a window on this thread. `class_name` outlives the call,
    // `instance` is the module handle above, and every other handle argument is
    // null (no parent, no menu, no extra parameter).
    let window = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            std::ptr::null(),
        )
    };
    if window.is_null() {
        let _ = ready.send(Err(format!("clipboard window failed ({})", last_error())));
        return;
    }
    shared.clip_hwnd.store(window as isize, Ordering::SeqCst);

    // SAFETY: `window` is the live top-level window created above; registering
    // it as a clipboard-format listener has no other precondition.
    if unsafe { AddClipboardFormatListener(window) } == 0 {
        let _ = ready.send(Err(format!(
            "AddClipboardFormatListener failed ({})",
            last_error()
        )));
        // SAFETY: `window` was created on this thread and is never used again.
        unsafe { DestroyWindow(window) };
        return;
    }

    let _ = ready.send(Ok(()));

    // SAFETY: `MSG` is plain old data; all-zero is a valid starting point and
    // `GetMessageW` fills it before it is read.
    let mut message: MSG = unsafe { zeroed() };
    loop {
        // SAFETY: standard message loop on this thread; `message` is a valid
        // out-pointer and a null HWND filter means "every message of the
        // queue".
        let result = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
        if result <= 0 {
            break;
        }
        // SAFETY: `GetMessageW` returned a message; both calls only read it and
        // dispatch to the window procedure of the target window.
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    shared.clip_hwnd.store(0, Ordering::SeqCst);
}

unsafe extern "system" fn clipboard_wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(shared) = CLIP_SHARED.get() else {
        // SAFETY: the default handler receives exactly the arguments the OS
        // passed to this procedure and only reads them.
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    };

    match message {
        WM_CLIPBOARDUPDATE => {
            // Restart the debounce timer; reading immediately would race the
            // owning application, which may still hold the clipboard open.
            // SAFETY: `hwnd` is this procedure's live window; a timer id of 1
            // is never used anywhere else in the process.
            unsafe {
                SetTimer(hwnd, TIMER_ID, DEBOUNCE_MS, None);
            }
            0
        }
        WM_TIMER if wparam == TIMER_ID => {
            // SAFETY: killing the timer this procedure just armed; a missing
            // timer is harmless.
            unsafe {
                KillTimer(hwnd, TIMER_ID);
            }
            // Never wait for the operation lock on this thread: it owns the
            // clipboard window, and a writer holding the lock is waiting for
            // exactly this thread to pump. Re-arm the debounce instead; the
            // read happens right after the writer releases the clipboard.
            let Some(operation) = try_lock_clipboard() else {
                // SAFETY: same window and timer id as the armed timer above.
                unsafe {
                    SetTimer(hwnd, TIMER_ID, DEBOUNCE_MS, None);
                }
                return 0;
            };
            if let Some(snapshot) = read_with_guard(hwnd, operation) {
                let already_written = {
                    let mut last = shared.last_written.lock();
                    let matched = last
                        .as_ref()
                        .map(|hash| *hash == snapshot.hash)
                        .unwrap_or(false);
                    // Consume the marker: a later user copy of identical content
                    // must be sent to the peer.
                    *last = None;
                    matched
                };
                if !already_written {
                    let seq = shared.clipboard_seq.fetch_add(1, Ordering::SeqCst) + 1;
                    let _ = shared
                        .tx
                        .try_send(PlatformEvent::ClipboardChanged { seq, snapshot });
                }
            }
            0
        }
        WM_DISPLAYCHANGE => {
            // Monitor layout changed: the drop strip covers a rectangle that no
            // longer matches. Recompute it even without an active session.
            crate::drag::refresh(shared);
            // Re-assert the cursor clip against the new desktop geometry.
            crate::reapply_clip(shared);
            let _ = shared.tx.try_send(PlatformEvent::DisplaysChanged);
            0
        }
        WM_SETTINGCHANGE if wparam == SPI_SETWORKAREA as WPARAM => {
            // The taskbar moved or changed size. `edge_bounds` excludes it, so
            // both the strip and the daemon's handoff band must follow.
            crate::drag::refresh(shared);
            crate::reapply_clip(shared);
            let _ = shared.tx.try_send(PlatformEvent::DisplaysChanged);
            0
        }
        WM_CLOSE => {
            // SAFETY: `hwnd` is this procedure's live window; DestroyWindow on
            // the owning thread is the only supported teardown.
            unsafe {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            // SAFETY: the listener was registered for this window in
            // `thread_main`, and `PostQuitMessage` ends the message loop on the
            // thread that owns it.
            unsafe {
                RemoveClipboardFormatListener(hwnd);
                PostQuitMessage(0);
            }
            0
        }
        _ => {
            // SAFETY: the default handler receives exactly the arguments the
            // OS passed to this procedure and only reads them.
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
    }
}

/// Read the current clipboard as a file list, falling back to text.
///
/// `OpenClipboard` is retried with exponential backoff and `CloseClipboard` is
/// called exactly once on every path after a successful open. Callers block
/// until any other clipboard operation finishes; the listener window procedure
/// uses [`read_with_guard`] with `try_lock_clipboard` instead, so it never
/// waits.
pub(crate) fn read(hwnd: HWND) -> Option<ClipboardSnapshot> {
    if hwnd.is_null() {
        return None;
    }
    // Held across the retries too: releasing it between attempts would let a
    // writer take the clipboard and make the next attempt fail for a reason
    // the retry loop cannot fix.
    let operation = lock_clipboard();
    read_with_guard(hwnd, operation)
}

/// Read while already holding the clipboard operation lock.
///
/// The guard argument is the invariant: the clipboard must not be open or
/// written by anyone else in this process, and it is released when the caller
/// drops the returned guard.
fn read_with_guard(
    hwnd: HWND,
    _operation: parking_lot::MutexGuard<'static, ()>,
) -> Option<ClipboardSnapshot> {
    if !open_with_retry(hwnd) {
        tracing::debug!("OpenClipboard failed after retries; skipping clipboard read");
        return None;
    }
    // SAFETY: the clipboard is open for this thread until CloseClipboard.
    let snapshot = unsafe { read_locked() };
    // SAFETY: exactly one successful open above; every branch reaches this.
    unsafe {
        CloseClipboard();
    }
    snapshot
}

/// `SAFETY`: the clipboard must be open on the calling thread.
unsafe fn read_locked() -> Option<ClipboardSnapshot> {
    // Prefer CF_HDROP: a file copy also carries CF_UNICODETEXT, and the text
    // form would lose the file kind.
    // SAFETY: the clipboard is open; format checks are read-only.
    if unsafe { IsClipboardFormatAvailable(CF_HDROP as u32) } != 0 {
        // SAFETY: the clipboard is open; the helper only reads.
        if let Some(snapshot) = unsafe { read_files_locked() } {
            return Some(snapshot);
        }
    }
    // SAFETY: the clipboard is open; the helper only reads.
    unsafe { read_text_locked() }
}

/// `SAFETY`: the clipboard must be open.
unsafe fn read_files_locked() -> Option<ClipboardSnapshot> {
    // SAFETY: the clipboard is open and the format is known to be present.
    let handle = unsafe { GetClipboardData(CF_HDROP as u32) };
    if handle.is_null() {
        return None;
    }
    let paths = dropfiles::query_hdrop(handle as HDROP)?;
    // The serialized form is the newline-joined path list; this exact shape is
    // what `write_files` accepts, so our own writes hash-match on re-read.
    let payload = paths.join("\n");
    if payload.len() > MAX_BYTES {
        return None;
    }
    Some(ClipboardSnapshot::from_bytes(
        ClipboardKind::Files,
        payload.into_bytes(),
    ))
}

/// `SAFETY`: the clipboard must be open.
unsafe fn read_text_locked() -> Option<ClipboardSnapshot> {
    // SAFETY: the clipboard is open; format checks are read-only.
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT as u32) } == 0 {
        return None;
    }
    // SAFETY: the clipboard is open and the format is present.
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT as u32) };
    if handle.is_null() {
        return None;
    }
    // SAFETY: `handle` is a clipboard HGLOBAL held open by this thread.
    let size = unsafe { GlobalSize(handle) };
    if size == 0 || size > MAX_BYTES {
        return None;
    }
    // SAFETY: same live clipboard HGLOBAL.
    let pointer = unsafe { GlobalLock(handle) } as *const u16;
    if pointer.is_null() {
        return None;
    }
    // SAFETY: `GlobalLock` returned a valid block of `size` bytes and the
    // clipboard keeps it alive while open. The block may not be NUL-terminated
    // in a hostile app, so the length comes from `GlobalSize`.
    let units = unsafe { std::slice::from_raw_parts(pointer, size / 2) };
    let end = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    let text = String::from_utf16_lossy(&units[..end]);
    // SAFETY: pairs with the successful GlobalLock above.
    unsafe {
        GlobalUnlock(handle);
    }
    if text.is_empty() {
        return None;
    }
    Some(ClipboardSnapshot::from_bytes(
        ClipboardKind::Text,
        text.into_bytes(),
    ))
}

/// Write text or a file list (`CF_HDROP`) to the clipboard.
pub(crate) fn write(hwnd: HWND, snapshot: &ClipboardSnapshot) -> Result<()> {
    if snapshot.data.len() > MAX_BYTES {
        return Err(PlatformError::Os {
            operation: "clipboard write",
            message: "payload exceeds 16 MiB".to_string(),
        });
    }
    if hwnd.is_null() {
        return Err(PlatformError::Unavailable(
            "clipboard window is not ready".to_string(),
        ));
    }
    // One clipboard operation at a time; the listener thread may be reading
    // the same clipboard right now. See `CLIPBOARD_OP`.
    let _operation = lock_clipboard();
    match snapshot.kind {
        ClipboardKind::Text => write_text(hwnd, snapshot),
        ClipboardKind::Files => write_files(hwnd, snapshot),
        ClipboardKind::ImagePng => Err(PlatformError::Unsupported(
            "image clipboard is not implemented in M1",
        )),
    }
}

fn write_text(hwnd: HWND, snapshot: &ClipboardSnapshot) -> Result<()> {
    let text = std::str::from_utf8(&snapshot.data).map_err(|e| PlatformError::Os {
        operation: "clipboard write",
        message: format!("invalid UTF-8: {e}"),
    })?;
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);

    if !open_with_retry(hwnd) {
        return Err(PlatformError::Os {
            operation: "OpenClipboard",
            message: format!("Win32 error {}", last_error()),
        });
    }

    // SAFETY: the clipboard is open, and every path closes it below.
    unsafe {
        if EmptyClipboard() == 0 {
            let code = last_error();
            CloseClipboard();
            return Err(os_error_code("EmptyClipboard", code));
        }
        if let Err(error) = set_text_locked(&units) {
            CloseClipboard();
            return Err(error);
        }
        CloseClipboard();
    }
    mark_written(snapshot.hash);
    Ok(())
}

fn write_files(hwnd: HWND, snapshot: &ClipboardSnapshot) -> Result<()> {
    let text = std::str::from_utf8(&snapshot.data).map_err(|e| PlatformError::Os {
        operation: "clipboard write",
        message: format!("invalid UTF-8: {e}"),
    })?;
    let paths = dropfiles::split_payload(text).map_err(|message| PlatformError::Os {
        operation: "clipboard write",
        message: message.to_string(),
    })?;
    // Pack once, up front: it validates every path and the 16 MiB budget before
    // the clipboard is emptied, so a bad payload cannot leave it blank.
    let packed = dropfiles::pack(&paths).map_err(|error| PlatformError::Os {
        operation: "clipboard write",
        message: error.as_str().to_string(),
    })?;

    // Plain-text fallback: CRLF-joined paths for applications that do not
    // understand CF_HDROP.
    let mut text_units: Vec<u16> = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        if index > 0 {
            text_units.push(b'\r' as u16);
            text_units.push(b'\n' as u16);
        }
        text_units.extend(path.encode_utf16());
    }
    text_units.push(0);

    if !open_with_retry(hwnd) {
        return Err(PlatformError::Os {
            operation: "OpenClipboard",
            message: format!("Win32 error {}", last_error()),
        });
    }

    // SAFETY: the clipboard is open, and every path closes it exactly once.
    unsafe {
        if EmptyClipboard() == 0 {
            let code = last_error();
            CloseClipboard();
            return Err(os_error_code("EmptyClipboard", code));
        }

        let handle = match dropfiles::alloc_global(&packed) {
            Ok(handle) => handle,
            Err(code) => {
                CloseClipboard();
                return Err(os_error_code("GlobalAlloc", code));
            }
        };
        // Ownership of `handle` transfers to the clipboard only when
        // SetClipboardData succeeds; after that it must never be freed here.
        if SetClipboardData(CF_HDROP as u32, handle).is_null() {
            let code = last_error();
            GlobalFree(handle);
            CloseClipboard();
            return Err(os_error_code("SetClipboardData(CF_HDROP)", code));
        }

        // The file list is already on the clipboard; the text form is only a
        // fallback for applications that cannot read CF_HDROP. Losing it must
        // not fail the transfer, but it must be visible in the log.
        if let Err(error) = set_text_locked(&text_units) {
            tracing::warn!(error = %error, "clipboard text fallback for the file list failed");
        }
        set_preferred_drop_effect();
        CloseClipboard();
    }
    mark_written(snapshot.hash);
    Ok(())
}

/// Tell Explorer that a file list should be copied, never moved.
///
/// `SAFETY`: the clipboard must be open and empty. Failures are non-fatal: the
/// CF_HDROP payload is still valid without this hint.
unsafe fn set_preferred_drop_effect() {
    // SAFETY: registering a clipboard format is read-only and thread-safe.
    let format = unsafe { RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) };
    if format == 0 {
        return;
    }
    // SAFETY: standard global allocation; the handle is freed on every failure
    // and ownership moves to the clipboard on success.
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, size_of::<u32>());
        if handle.is_null() {
            return;
        }
        let pointer = GlobalLock(handle) as *mut u32;
        if pointer.is_null() {
            GlobalFree(handle);
            return;
        }
        std::ptr::write(pointer, DROPEFFECT_COPY);
        GlobalUnlock(handle);
        if SetClipboardData(format, handle).is_null() {
            GlobalFree(handle);
        }
    }
}

/// `SAFETY`: the clipboard must be open and empty.
unsafe fn set_text_locked(units: &[u16]) -> Result<()> {
    let bytes = std::mem::size_of_val(units);
    // SAFETY: standard global allocation; the handle is freed on every failure
    // and ownership moves to the clipboard on success.
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if handle.is_null() {
            return Err(os_error_code("GlobalAlloc", last_error()));
        }
        let destination = GlobalLock(handle) as *mut u16;
        if destination.is_null() {
            let code = last_error();
            GlobalFree(handle);
            return Err(os_error_code("GlobalLock", code));
        }
        std::ptr::copy_nonoverlapping(units.as_ptr(), destination, units.len());
        GlobalUnlock(handle);
        if SetClipboardData(CF_UNICODETEXT as u32, handle).is_null() {
            let code = last_error();
            GlobalFree(handle);
            return Err(os_error_code("SetClipboardData(CF_UNICODETEXT)", code));
        }
    }
    Ok(())
}

fn mark_written(hash: [u8; 32]) {
    if let Some(shared) = CLIP_SHARED.get() {
        *shared.last_written.lock() = Some(hash);
    }
}

/// Open the clipboard, retrying with exponential backoff while another process
/// holds it (common right after a copy in Explorer).
fn open_with_retry(hwnd: HWND) -> bool {
    let mut delay = 2u64;
    for attempt in 0..OPEN_ATTEMPTS {
        // SAFETY: hwnd is our hidden clipboard owner window; `OpenClipboard`
        // copies the handle and keeps no reference after the matching
        // `CloseClipboard`.
        if unsafe { OpenClipboard(hwnd) } != 0 {
            return true;
        }
        tracing::debug!(attempt, error = last_error(), "OpenClipboard busy");
        std::thread::sleep(Duration::from_millis(delay));
        delay = (delay * 2).min(96);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn clipboard_lock_is_released_when_its_guard_drops() {
        {
            let _guard = lock_clipboard();
            assert!(
                CLIPBOARD_OP.try_lock().is_none(),
                "a second clipboard operation must wait for the first"
            );
            // The listener path must be able to skip instead of waiting: it is
            // the clipboard owner and a waiting owner stalls the writer.
            assert!(
                try_lock_clipboard().is_none(),
                "try_lock must not block or steal a held clipboard lock"
            );
        }
        // The guard must free the lock on drop; a lock left held would wedge
        // every later read and write in the process. Other tests may race for
        // it, so wait for the owner (bounded) instead of a single try.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(_guard) = CLIPBOARD_OP.try_lock() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the clipboard lock was never released after its guard dropped"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    unsafe extern "system" fn test_wnd_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: the default handler receives exactly the arguments the OS
        // passed to this procedure and only reads them.
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }

    /// Write and read the real clipboard from two threads at once.
    ///
    /// Before the shared mutex, the reader raced the writer's
    /// `EmptyClipboard`/`SetClipboardData` window, got `ERROR_ACCESS_DENIED`
    /// through all retries and the snapshot was lost. The test restores the
    /// user's clipboard afterwards.
    ///
    /// The owner window pumps messages on its own thread exactly like
    /// `thread_main` does: `OpenClipboard` sends `WM_RENDERALLFORMATS` to the
    /// previous clipboard owner, and a non-pumping owner would make every call
    /// wait for a 5-second timeout (a test artifact, not a product behaviour).
    #[test]
    #[ignore = "rewrites the real desktop clipboard (restored afterwards)"]
    fn concurrent_write_and_read_never_see_access_denied() {
        use windows_sys::Win32::System::Threading::GetCurrentThreadId;
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<(isize, u32)>();
        let owner = std::thread::spawn(move || {
            let class_name = wide("TandemClipboardOpTest");
            // SAFETY: a null module name asks for this executable's module
            // handle; no pointer preconditions.
            let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
            // SAFETY: `WNDCLASSW` is plain old data; all-zero is a valid
            // starting point and the fields used below are assigned.
            let mut window_class: WNDCLASSW = unsafe { zeroed() };
            window_class.lpfnWndProc = Some(test_wnd_proc);
            window_class.hInstance = instance;
            window_class.lpszClassName = class_name.as_ptr();
            // SAFETY: the class name buffer outlives the call.
            unsafe {
                RegisterClassW(&window_class);
            }
            // SAFETY: window on this thread; every handle argument is null and
            // `instance` is the module handle above.
            let window = unsafe {
                CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    class_name.as_ptr(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    null_mut(),
                    null_mut(),
                    instance,
                    std::ptr::null(),
                )
            };
            // SAFETY: no preconditions; returns this thread's id.
            let thread_id = unsafe { GetCurrentThreadId() };
            ready_tx
                .send((window as isize, thread_id))
                .expect("publish test window");
            if window.is_null() {
                return;
            }
            // SAFETY: standard pump on the window's own thread; `message` is a
            // valid out-pointer and the loop ends on WM_QUIT.
            unsafe {
                let mut message: MSG = zeroed();
                while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                DestroyWindow(window);
            }
        });

        let (raw_window, owner_thread) = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("test window thread did not start");
        let window = raw_window as HWND;
        assert!(!window.is_null(), "test window failed ({})", last_error());

        // Preserve what the user had on the clipboard.
        let before = read(window);
        let payload = ClipboardSnapshot::text("tandem clipboard mutex smoke");

        // Deterministic proof that a read takes the shared operation lock:
        // while the main thread holds it, the read must not complete.
        {
            let guard = lock_clipboard();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let probe = std::thread::spawn(move || {
                let _ = read(raw_window as HWND);
                let _ = done_tx.send(());
            });
            assert!(
                done_rx.recv_timeout(Duration::from_millis(100)).is_err(),
                "a clipboard read did not wait for the shared operation lock"
            );
            drop(guard);
            done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("clipboard read never resumed after the lock was released");
            probe.join().expect("join lock probe");
        }

        let writer = {
            let payload = payload.clone();
            std::thread::spawn(move || {
                let window = raw_window as HWND;
                let mut failures = Vec::new();
                for _ in 0..20 {
                    if let Err(error) = write(window, &payload) {
                        failures.push(error.to_string());
                    }
                }
                failures
            })
        };
        let reader = std::thread::spawn(move || {
            let window = raw_window as HWND;
            let mut failures = Vec::new();
            let mut seen = 0usize;
            for _ in 0..20 {
                match read(window) {
                    Some(snapshot) => {
                        assert_eq!(snapshot.kind, ClipboardKind::Text);
                        seen += 1;
                    }
                    None => failures.push("reader saw an empty clipboard".to_string()),
                }
            }
            (failures, seen)
        });

        let write_failures = writer.join().expect("join writer");
        let (read_failures, seen) = reader.join().expect("join reader");
        assert!(
            write_failures.is_empty(),
            "clipboard writes failed while a read was running: {write_failures:?}"
        );
        assert!(
            read_failures.is_empty(),
            "clipboard reads failed while a write was running: {read_failures:?}"
        );
        assert!(seen > 0, "the reader never saw a complete snapshot");

        if let Some(before) = before {
            let _ = write(window, &before);
        }
        // SAFETY: posting WM_QUIT to the live owner thread whose queue exists
        // ends its pump; the window is destroyed there, on its owning thread.
        let posted = unsafe { PostThreadMessageW(owner_thread, WM_QUIT, 0, 0) };
        assert_ne!(posted, 0, "could not stop the test window thread");
        owner.join().expect("join test window thread");
    }
}

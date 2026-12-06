//! Invisible full-screen overlay used to hide the local cursor during capture.
//!
//! `ShowCursor` maintains a per-thread counter, so calling it from a background
//! thread does not hide the desktop cursor. Instead we show a nearly transparent
//! topmost, non-activating window that covers the virtual desktop. Its
//! `WM_SETCURSOR` handler calls `SetCursor(NULL)`, which hides the cursor while
//! the pointer is over it. Local input is suppressed by the hook anyway, so the
//! overlay never steals clicks from local applications.

use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetSystemMetrics, LoadCursorW, PostMessageW,
    RegisterClassW, SendMessageTimeoutW, SetCursor, SetLayeredWindowAttributes, SetWindowPos,
    ShowWindow, HTCLIENT, HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, SMTO_ABORTIFHUNG, SMTO_BLOCK,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST,
    WM_SETCURSOR, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};

use crate::util::wide;

const WM_TANDEM_SHOW: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 11;

/// How long a caller waits for the overlay thread to process show/hide.
///
/// The overlay window lives on the input thread. A plain `SendMessageW` blocks
/// the caller for as long as that thread is wedged, and the liveness watchdog
/// (as well as the daemon's teardown) must never wait on it.
const OVERLAY_TIMEOUT_MS: u32 = 100;

/// Create the hidden overlay window on the calling thread.
pub(crate) fn create() -> Option<HWND> {
    let class_name = wide("TandemCursorOverlay");
    // SAFETY: a null module name asks for this executable's module handle; the
    // call has no pointer preconditions and the handle is used for window
    // creation only.
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let window_class = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: null_mut(),
        hCursor: null_mut(),
        hbrBackground: null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name.as_ptr(),
    };
    // SAFETY: the class name buffer is NUL-terminated and outlives the call;
    // registering a duplicate class for this process fails harmlessly.
    unsafe {
        RegisterClassW(&window_class);
    }

    // SAFETY: creating a window on this thread. Every pointer argument is null
    // or a buffer (`class_name`) that outlives the call, and `instance` is the
    // handle returned by `GetModuleHandleW`.
    let window = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            class_name.as_ptr(),
            class_name.as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            null_mut(),
            null_mut(),
            instance,
            std::ptr::null(),
        )
    };
    if window.is_null() {
        return None;
    }
    // Alpha 1/255 is imperceptible but keeps the window hit-testable.
    // SAFETY: `window` is a live HWND owned by the calling thread.
    unsafe {
        SetLayeredWindowAttributes(window, 0, 1, LWA_ALPHA);
    }
    Some(window)
}

/// Show or hide the overlay. Safe to call from any thread.
///
/// Bounded on purpose: the request is delivered with `SendMessageTimeoutW`, so
/// a wedged input thread costs at most [`OVERLAY_TIMEOUT_MS`] and never blocks
/// the caller forever.
pub(crate) fn set_visible(window: HWND, visible: bool) {
    if window.is_null() {
        return;
    }
    let mut result: usize = 0;
    // SendMessage is intentional: it runs the window procedure on the owning
    // (hook) thread, so SetCursor affects the cursor actually under the
    // window. `SMTO_BLOCK` keeps this thread from re-entering its own message
    // loop meanwhile, and `SMTO_ABORTIFHUNG` plus the timeout guarantee that a
    // wedged input thread cannot trap the caller.
    // SAFETY: `window` is our overlay HWND; `result` is a valid out-pointer for
    // the optional message result, which the handler always sets to 0.
    let ok = unsafe {
        SendMessageTimeoutW(
            window,
            WM_TANDEM_SHOW,
            usize::from(visible),
            0,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            OVERLAY_TIMEOUT_MS,
            &mut result,
        )
    };
    if ok == 0 {
        // Not fatal: the pointer stays usable and the liveness watchdog owns
        // the "input thread is wedged" diagnosis.
        tracing::warn!(
            visible,
            error = crate::util::last_error(),
            "cursor overlay did not answer in time"
        );
    }
}

/// Ask the overlay to hide without waiting for the owning thread.
///
/// [`set_visible`] is bounded by [`OVERLAY_TIMEOUT_MS`], but the liveness
/// watchdog runs on its own thread and must not wait at all, so it posts the
/// request instead; the window procedure restores the arrow when it processes
/// the message.
pub(crate) fn post_hidden(window: HWND) {
    if window.is_null() {
        return;
    }
    // SAFETY: the HWND belongs to this process and is only posted to; a dead
    // window makes PostMessageW fail without blocking.
    unsafe {
        PostMessageW(window, WM_TANDEM_SHOW, 0, 0);
    }
}

/// Destroy the overlay (must be called on the owning thread).
pub(crate) fn destroy(window: HWND) {
    if !window.is_null() {
        // SAFETY: the caller guarantees this runs on the thread that created
        // the window, which is the only thread allowed to destroy it.
        unsafe {
            DestroyWindow(window);
        }
    }
}

/// Whether a [`WM_TANDEM_SHOW`] command has to nudge the cursor.
///
/// Hit-testing is only recomputed when the pointer moves, so a freshly *shown*
/// overlay needs the nudge to receive `WM_SETCURSOR` right away. Hiding must
/// leave the pointer alone: the nudge would close an open menu or interrupt a
/// drag that is still running under the overlay.
fn nudge_needed(visible: bool) -> bool {
    visible
}

/// Move the cursor by one pixel and back.
///
/// Window hit-testing is only recomputed when the pointer moves. Without this,
/// a freshly shown overlay is not yet "under" the cursor and `SetCursor(NULL)`
/// does not take effect until the user moves the mouse.
fn nudge_cursor() {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};

    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: valid out-pointer; the calls only move the pointer by one pixel.
    unsafe {
        if GetCursorPos(&mut point) == 0 {
            return;
        }
        let (x, y) = (point.x, point.y);
        SetCursorPos(x + 1, y);
        if GetCursorPos(&mut point) != 0 && point.x == x {
            // At the right edge of the clip; try the other direction.
            SetCursorPos(x.saturating_sub(1), y);
        }
        SetCursorPos(x, y);
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_TANDEM_SHOW => {
            if wparam != 0 {
                // SAFETY: metrics have no preconditions.
                let (x, y, width, height) = unsafe {
                    (
                        GetSystemMetrics(SM_XVIRTUALSCREEN),
                        GetSystemMetrics(SM_YVIRTUALSCREEN),
                        GetSystemMetrics(SM_CXVIRTUALSCREEN),
                        GetSystemMetrics(SM_CYVIRTUALSCREEN),
                    )
                };
                // SAFETY: `hwnd` is the live overlay this procedure belongs to;
                // the coordinates come from the desktop metrics above and
                // `SWP_NOACTIVATE` keeps the foreground window unchanged.
                unsafe {
                    SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        x,
                        y,
                        width.max(1),
                        height.max(1),
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    if nudge_needed(true) {
                        // Force hit-testing so the overlay becomes the window
                        // under the cursor and receives WM_SETCURSOR now.
                        nudge_cursor();
                    }
                    SetCursor(std::ptr::null_mut());
                }
            } else {
                // SAFETY: `hwnd` is this procedure's live window. Hiding does
                // not nudge the pointer: that would close menus and abort a
                // drag that the overlay was covering.
                unsafe {
                    ShowWindow(hwnd, SW_HIDE);
                    // Restore a visible arrow immediately; the underlying app
                    // will replace it on the next WM_SETCURSOR.
                    SetCursor(LoadCursorW(null_mut(), 32512u16 as *const u16));
                }
            }
            0
        }
        WM_SETCURSOR => {
            // Hide while the pointer is over the overlay.
            // SAFETY: `hwnd` is this procedure's live window; a null cursor
            // resource hides the pointer until the next WM_SETCURSOR.
            unsafe {
                SetCursor(std::ptr::null_mut());
            }
            1
        }
        WM_NCHITTEST => HTCLIENT as LRESULT,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => 1,
        _ => {
            // SAFETY: every argument is the one the OS passed to this
            // procedure; the default handler only reads them.
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::zeroed;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };

    #[test]
    fn nudge_is_only_needed_when_showing() {
        assert!(
            nudge_needed(true),
            "a freshly shown overlay needs the nudge to receive WM_SETCURSOR"
        );
        assert!(
            !nudge_needed(false),
            "hiding must not move the pointer: it closes menus and breaks a drag"
        );
    }

    /// Pump the calling thread's queue until `stop` fires, then destroy the
    /// window that was created on this thread.
    fn pump_until_stop(window: HWND, stop: std::sync::mpsc::Receiver<()>) {
        while stop.try_recv().is_err() {
            // SAFETY: standard non-blocking pump on the window's own thread;
            // `message` is a valid out-pointer and dispatched messages go to
            // `wnd_proc` on this thread.
            unsafe {
                let mut message: MSG = zeroed();
                while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // SAFETY: `window` was created on this thread, so destroying it here is
        // the only legal place.
        unsafe {
            DestroyWindow(window);
        }
    }

    #[test]
    #[ignore = "creates a topmost overlay window and nudges the real desktop cursor"]
    fn show_and_hide_return_promptly_on_a_live_thread() {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let window = create().expect("overlay window");
            ready_tx.send(window as isize).expect("publish overlay");
            pump_until_stop(window, stop_rx);
        });
        let raw = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("overlay thread did not start");
        let window = raw as HWND;
        assert!(!window.is_null(), "overlay window was not created");

        // Show hides the cursor and nudges the pointer by one pixel; hide only
        // restores the arrow. Neither may wait for the (live) owner.
        for visible in [true, false] {
            let started = Instant::now();
            set_visible(window, visible);
            let elapsed = started.elapsed();
            assert!(
                elapsed < Duration::from_millis(1_000),
                "set_visible({visible}) took {elapsed:?}"
            );
        }

        let _ = stop_tx.send(());
        thread.join().expect("join overlay thread");
    }

    #[test]
    #[ignore = "leaks a deliberately wedged window thread until the test process exits"]
    fn a_wedged_owner_does_not_block_the_caller() {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let window = create().expect("overlay window");
            ready_tx.send(window as isize).expect("publish overlay");
            // Never pump again: the caller must time out instead of waiting
            // for a message that nobody will process.
            std::thread::sleep(Duration::from_secs(30));
        });
        let raw = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("overlay thread did not start");
        let window = raw as HWND;

        let started = Instant::now();
        set_visible(window, false);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "a wedged overlay thread blocked the caller for {elapsed:?}"
        );
        // Joining would wait the full 30 s; the window dies with the process.
        drop(thread);
    }
}

//! Desktop smoke test for the drag bridge primitives.
//!
//! Ignored by default: it installs global hooks, creates topmost windows and
//! briefly shows a drop-target window.
//!
//! ```powershell
//! cargo test -p tandem-platform-windows --test drag_edge -- --ignored --nocapture
//! ```
//!
//! Manual two-machine checklist (cannot be automated here):
//! * Drag files onto the configured edge. A normal drag arrives as COPY; a
//!   source that sets `Preferred DropEffect = MOVE` (Shift/right-drag) must
//!   report MOVE and remove the source files after the drop.
//! * Start a drag from a UNC path on a hung/slow share. Typing and pointer
//!   movement on the primary must stay responsive: `GetData` runs on the
//!   `tandem-drag-io` thread, never on the hook thread.
//! * With capture active, start and then cancel a drag. Ending the drag must
//!   not release the capture clip; `clip_cursor(None)` must not disturb a live
//!   drag clip. Repeat after a display/taskbar change.
//! * While the edge is registered, resize the foreground window by its outer
//!   border inside the 24 px strip. With no button held the strip answers
//!   `WM_NCHITTEST = HTTRANSPARENT`, so clicks pass through. While a button is
//!   held (an OLE drag in progress) it answers `HTCLIENT`, otherwise
//!   `WindowFromPoint` skips the strip and the drop target is never found.

#![cfg(windows)]

use std::mem::zeroed;
use std::ptr::{null, null_mut};
use std::sync::mpsc;
use std::time::Duration;

use parking_lot::Mutex;
use tandem_core::geometry::{Edge, Point};
use tandem_platform::Platform;
use tandem_platform_windows::Win32Platform;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{DragFinish, DragQueryFileW, HDROP};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, PostQuitMessage,
    RegisterClassW, TranslateMessage, MSG, WM_DESTROY, WM_DROPFILES, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};

static RECEIVED: Mutex<Option<Vec<String>>> = Mutex::new(None);

unsafe extern "system" fn probe_wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_DROPFILES {
        let hdrop = wparam as HDROP;
        // SAFETY: wparam is the HDROP posted by the platform.
        let count = unsafe { DragQueryFileW(hdrop, u32::MAX, null_mut(), 0) };
        let mut paths = Vec::new();
        for index in 0..count {
            // SAFETY: same valid handle; null buffer asks for the length.
            let length = unsafe { DragQueryFileW(hdrop, index, null_mut(), 0) };
            let mut buffer = vec![0u16; length as usize + 1];
            // SAFETY: buffer holds length + 1 UTF-16 units.
            let copied =
                unsafe { DragQueryFileW(hdrop, index, buffer.as_mut_ptr(), buffer.len() as u32) };
            if copied > 0 {
                paths.push(String::from_utf16_lossy(&buffer[..copied as usize]));
            }
        }
        // SAFETY: the receiving window owns the HDROP.
        unsafe {
            DragFinish(hdrop);
        }
        *RECEIVED.lock() = Some(paths);
        // SAFETY: ends the probe thread's message loop.
        unsafe {
            PostQuitMessage(0);
        }
        return 0;
    }
    if message == WM_DESTROY {
        // SAFETY: ends the probe thread's message loop.
        unsafe {
            PostQuitMessage(0);
        }
        return 0;
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

#[test]
#[ignore = "installs global hooks and topmost windows"]
fn drag_edge_registration_overlay_and_local_drop() {
    let platform = Win32Platform::start().expect("platform starts");
    let bounds = platform.virtual_bounds();
    assert!(bounds.is_non_empty(), "virtual desktop is empty");

    // Register, re-register the same edge, then move it. OLE must accept all
    // three transitions without a COM apartment error.
    platform
        .set_drag_edge(Edge::Right)
        .expect("register right edge");
    std::thread::sleep(Duration::from_millis(80));
    platform
        .set_drag_edge(Edge::Right)
        .expect("re-register right edge");
    platform
        .set_drag_edge(Edge::Bottom)
        .expect("move edge to the bottom");
    std::thread::sleep(Duration::from_millis(80));

    // Overlay control must be safe while the edge target is live.
    let near = Point::new(bounds.center().x, bounds.center().y);
    platform
        .show_drop_overlay(near, 3, "Перетащите файлы")
        .expect("show overlay");
    std::thread::sleep(Duration::from_millis(120));
    platform
        .move_drop_overlay(Point::new(near.x + 40, near.y + 30))
        .expect("move overlay");
    std::thread::sleep(Duration::from_millis(80));
    platform.hide_drop_overlay().expect("hide overlay");
    platform
        .hide_drop_overlay()
        .expect("hide overlay is idempotent");
    std::thread::sleep(Duration::from_millis(80));

    // --- drop_files_at against a real visible top-level window -------------

    *RECEIVED.lock() = None;
    let (ready_tx, ready_rx) = mpsc::channel::<isize>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let width = 320i32;
    let height = 240i32;
    let left = bounds.center().x - width / 2;
    let top = bounds.center().y - height / 2;

    let probe = std::thread::spawn(move || {
        let class_name: Vec<u16> = "TandemDropProbeWindow\0".encode_utf16().collect();
        // SAFETY: returns this executable's module handle.
        let instance = unsafe { GetModuleHandleW(null()) };
        let mut window_class: WNDCLASSW = unsafe { zeroed() };
        window_class.lpfnWndProc = Some(probe_wnd_proc);
        window_class.hInstance = instance;
        window_class.lpszClassName = class_name.as_ptr();
        // SAFETY: class name buffer outlives the call.
        if unsafe { RegisterClassW(&window_class) } == 0 {
            let _ = ready_tx.send(0);
            return;
        }
        // SAFETY: a visible, topmost, no-activate popup used as a drop target.
        let window = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                class_name.as_ptr(),
                class_name.as_ptr(),
                WS_POPUP | WS_VISIBLE,
                left,
                top,
                width,
                height,
                null_mut(),
                null_mut(),
                instance,
                null(),
            )
        };
        if window.is_null() {
            let _ = ready_tx.send(0);
            return;
        }
        let _ = ready_tx.send(window as isize);
        let mut message: MSG = unsafe { zeroed() };
        loop {
            // SAFETY: standard message loop on the window's own thread.
            let result = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
            if result <= 0 {
                break;
            }
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        // SAFETY: destroy the window we created on this thread.
        unsafe {
            DestroyWindow(window);
        }
        let _ = done_tx.send(());
    });

    let raw = ready_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("probe window thread did not start");
    assert_ne!(raw, 0, "could not create the probe window");
    std::thread::sleep(Duration::from_millis(200));

    let dir = std::env::temp_dir().join(format!("tandem-drop-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let files: Vec<std::path::PathBuf> = ["a.txt", "два файла.txt"]
        .iter()
        .map(|name| {
            let path = dir.join(name);
            std::fs::write(&path, name.as_bytes()).expect("write temp file");
            path
        })
        .collect();
    let expected: Vec<String> = files
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();

    let drop_point = Point::new(left + width / 2, top + height / 2);
    platform
        .drop_files_at(drop_point, &files)
        .expect("drop files onto the probe window");
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("probe window did not receive WM_DROPFILES");
    probe.join().expect("join probe thread");

    let received = RECEIVED
        .lock()
        .clone()
        .expect("probe window recorded no paths");
    assert_eq!(received, expected, "dropped paths differ");

    for path in &files {
        let _ = std::fs::remove_file(path);
    }
    let _ = std::fs::remove_dir_all(&dir);

    // Clearing twice must also be safe; no cursor clip may survive.
    platform.clear_drag_edge().expect("clear edge");
    platform
        .clear_drag_edge()
        .expect("clear edge is idempotent");
    platform.clip_cursor(None).expect("release clip");
}

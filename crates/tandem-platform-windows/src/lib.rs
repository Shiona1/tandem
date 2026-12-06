//! Win32 implementation of the Tandem platform traits.
//!
//! Design notes:
//! * Low-level hooks capture and suppress input. They run on a dedicated
//!   message-pump thread and only enqueue POD events.
//! * Raw Input provides relative deltas while the local cursor is frozen,
//!   which is what makes captured movement smooth and resolution-independent.
//! * Injection uses absolute coordinates (`VIRTUALDESK`) and scan codes.
//! * Every synthetic event carries [`INJECT_TAG`] in `dwExtraInfo`; the hooks
//!   ignore those events by tag rather than by the `INJECTED` flag alone.

#![cfg(windows)]
#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

mod clipboard;
mod display;
mod drag;
mod dropfiles;
mod dropoverlay;
mod hooks;
mod inject;
mod netinfo;
mod overlay;
mod util;

pub use netinfo::directed_broadcasts;

/// Switches the attached console to UTF-8 so Russian text, arrows and box
/// drawing print correctly instead of turning into question marks.
///
/// Call once at startup, before printing anything to the user. A process
/// without a console (GUI launch, redirected output) fails silently, which is
/// fine: there is nothing to switch.
///
/// This is a process-wide setting; it does not touch the GUI windows of the
/// application.
pub fn enable_utf8_console() {
    // SAFETY: both calls take a plain integer code page and have no pointer
    // arguments or ownership requirements. 65001 (UTF-8) is a valid code page.
    // The return values only report whether a console was attached; ignoring
    // them is intentional because "no console" is not an error here.
    unsafe {
        SetConsoleOutputCP(65001);
        SetConsoleCP(65001);
    }
}

use std::collections::HashSet;
use std::mem::{size_of, zeroed};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use parking_lot::Mutex;
use tandem_core::clipboard::ClipboardSnapshot;
use tandem_core::geometry::{DisplayInfo, Edge, Point, Rect};
use tandem_platform::{Platform, PlatformError, PlatformEvent, Result};
use tandem_proto::input::{InputEvent, MouseButton};
use tokio::sync::mpsc::{channel, Receiver, Sender};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::System::Console::{SetConsoleCP, SetConsoleOutputCP};
use windows_sys::Win32::System::Ole::DROPEFFECT_COPY;
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ClipCursor, GetCursorInfo, PostMessageW, PostThreadMessageW, CURSORINFO, CURSOR_SHOWING,
    WM_CLOSE, WM_QUIT,
};

/// Keys and buttons currently held by Tandem injection.
#[derive(Debug, Default)]
pub(crate) struct Pressed {
    keys: HashSet<(u16, bool)>,
    buttons: HashSet<MouseButton>,
}

/// One cursor clip per owner. Capture and drag share the desktop clip, so
/// both are recorded here and only the effective one is applied.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ClipState {
    /// Capture clip owned by [`Platform::clip_cursor`].
    pub capture: Option<Rect>,
    /// Edge-strip clip owned by the drag bridge.
    pub drag: Option<Rect>,
}

impl ClipState {
    /// Capture wins over drag: a live capture must never be narrowed by a
    /// drag that is ending at the same time.
    pub fn effective(&self) -> Option<Rect> {
        self.capture.or(self.drag)
    }
}

/// State shared with the hook and clipboard threads.
pub(crate) struct Shared {
    pub tx: Sender<PlatformEvent>,
    pub suppress: AtomicBool,
    pub hidden: AtomicBool,
    pub pressed: Mutex<Pressed>,
    pub last_written: Mutex<Option<[u8; 32]>>,
    /// The one cursor clip, with a well-defined priority between owners.
    pub clip: Mutex<ClipState>,
    pub clip_hwnd: AtomicIsize,
    pub overlay_hwnd: AtomicIsize,
    pub edge_hwnd: AtomicIsize,
    pub drop_hwnd: AtomicIsize,
    /// A bridged drag is active; raw deltas become [`PlatformEvent::DragMoved`].
    pub drag_active: AtomicBool,
    /// A `DragEnter` hand-off was queued for the active drag. `DragOver`
    /// refuses to advertise a drop when this is false.
    pub drag_entered: AtomicBool,
    /// Generation of the active drag; stale worker results are discarded.
    pub drag_generation: AtomicU64,
    /// Drop effect advertised to the OLE source (`COPY` unless the source
    /// asked for `MOVE` via `Preferred DropEffect`).
    pub drag_effect: AtomicU32,
    /// Configured edge code (0 = disabled); see `drag::edge_code`.
    pub drag_edge: AtomicU8,
    /// Cached drop strip for the configured edge, in virtual-desktop pixels.
    ///
    /// Computed once when the edge is configured; recomputed on a display or
    /// work-area change. OLE calls `DragOver` at pointer rate, so enumerating
    /// monitors there would stall the drag.
    pub drag_strip: Mutex<Option<Rect>>,
    pub clipboard_seq: AtomicU64,
    pub hook_thread_id: AtomicU32,
    pub stop: AtomicBool,
    pub input_lost: AtomicBool,
    /// Last absolute cursor position seen by the mouse hook, packed as
    /// `(y as u32) << 32 | (x as u32)`. Valid when `latest_valid` is set.
    ///
    /// Written from the hook with relaxed atomics so the daemon can recover a
    /// final approach move that the bounded queue had to drop. Absolute raw
    /// input also publishes here, because a hook event for the same movement
    /// may be coalesced away.
    pub latest_cursor: AtomicU64,
    pub latest_valid: AtomicBool,
    /// Previous absolute raw-input position, packed like [`Shared::latest_cursor`].
    ///
    /// Absolute devices (precision touchpads, pens, tablet PCs) report a
    /// position instead of a delta; the hook converts consecutive samples into
    /// a delta. Valid when `absolute_valid` is set.
    pub absolute_cursor: AtomicU64,
    /// Whether [`Shared::absolute_cursor`] holds a usable sample.
    pub absolute_valid: AtomicBool,
    /// Monotonic time (`GetTickCount64`) of the previous absolute sample.
    ///
    /// A gap makes the next sample a new baseline: after an idle period the
    /// device may be at a completely different position, and forwarding that
    /// as motion would teleport the remote pointer.
    pub absolute_seen_ms: AtomicU64,
    /// Monotonic time of the last low-level *mouse* hook callback.
    ///
    /// Written by `mouse_proc` with a relaxed store and read by the liveness
    /// watchdog. A hook Windows silently removed can no longer stamp it, which
    /// is the only observable difference between "removed" and "idle".
    ///
    /// Only the mouse hook stamps this: the canary is a mouse event, so a
    /// keyboard stamp would keep the watchdog quiet while the pointer hook is
    /// dead. A keyboard-hook-only failure cannot be probed without typing.
    pub last_mouse_seen: AtomicU64,
    /// One absolute raw-input sample must be ignored because it may be the
    /// echo of the liveness probe.
    ///
    /// `inject::send_canary` arms this before the probe; `hooks::absolute_delta`
    /// consumes it once, and only while `canary_skip_at` is fresh. A
    /// probe-to-current-pixel move is not user motion and on a precision
    /// touchpad can be one pixel off the real position; an unarmed stale flag
    /// must never swallow a real sample.
    pub canary_absolute_skip: AtomicU32,
    /// Monotonic time at which [`Shared::canary_absolute_skip`] was armed.
    pub canary_skip_at: AtomicU64,
    /// Key events with `scancode == 0` that were not forwarded (they are
    /// no-ops on the peer). Logged from the daemon thread, never from a hook.
    pub zero_scancode: AtomicU64,
    /// Events that carried an OS `INJECTED` flag but not Tandem's tag.
    /// Diagnostics only; classification uses the tag.
    pub foreign_injected: AtomicU64,
}

impl Shared {
    fn new(tx: Sender<PlatformEvent>) -> Self {
        Self {
            tx,
            suppress: AtomicBool::new(false),
            hidden: AtomicBool::new(false),
            pressed: Mutex::new(Pressed::default()),
            last_written: Mutex::new(None),
            clip: Mutex::new(ClipState::default()),
            clip_hwnd: AtomicIsize::new(0),
            overlay_hwnd: AtomicIsize::new(0),
            edge_hwnd: AtomicIsize::new(0),
            drop_hwnd: AtomicIsize::new(0),
            drag_active: AtomicBool::new(false),
            drag_entered: AtomicBool::new(false),
            drag_generation: AtomicU64::new(0),
            drag_effect: AtomicU32::new(DROPEFFECT_COPY),
            drag_edge: AtomicU8::new(0),
            drag_strip: Mutex::new(None),
            clipboard_seq: AtomicU64::new(0),
            hook_thread_id: AtomicU32::new(0),
            stop: AtomicBool::new(false),
            input_lost: AtomicBool::new(false),
            latest_cursor: AtomicU64::new(0),
            latest_valid: AtomicBool::new(false),
            absolute_cursor: AtomicU64::new(0),
            absolute_valid: AtomicBool::new(false),
            absolute_seen_ms: AtomicU64::new(0),
            last_mouse_seen: AtomicU64::new(0),
            canary_absolute_skip: AtomicU32::new(0),
            canary_skip_at: AtomicU64::new(0),
            zero_scancode: AtomicU64::new(0),
            foreign_injected: AtomicU64::new(0),
        }
    }
}

/// Real Windows backend.
pub struct Win32Platform {
    shared: Arc<Shared>,
    events: Mutex<Option<Receiver<PlatformEvent>>>,
    hooks_thread: Option<JoinHandle<()>>,
    clipboard_thread: Option<JoinHandle<()>>,
    /// Whether this instance owns the desktop input state it may reset on
    /// startup and release on drop.
    reset_input_state: bool,
}

impl Win32Platform {
    /// Start the hook and clipboard threads, resetting desktop input left over
    /// by a killed previous instance.
    ///
    /// This is what the daemon uses. `tandem doctor` must use
    /// [`Win32Platform::start_with_input_reset`] with `false`: a diagnostic run
    /// must not release another application's `ClipCursor`.
    pub fn start() -> Result<Self> {
        Self::start_with_input_reset(true)
    }

    /// Start the hook and clipboard threads, optionally resetting input state.
    ///
    /// When `reset_input_state` is `false` the constructor does not call
    /// `ClipCursor(NULL)` and the instance does not release the desktop clip on
    /// drop. Use it for short-lived diagnostics (`tandem doctor`) that share the
    /// desktop with a real capture owned by another process; the hook and
    /// clipboard threads are still started so the reported health is real.
    pub fn start_with_input_reset(reset_input_state: bool) -> Result<Self> {
        // Per-monitor v2 must be set before any window is created. Failure is
        // not fatal (the process may already be DPI aware via manifest).
        // SAFETY: no pointers; this only changes process-wide DPI behaviour.
        unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }

        let (tx, events) = channel(16 * 1024);
        let shared = Arc::new(Shared::new(tx));

        // A previous instance that was killed while capturing leaves the
        // desktop clip set: the clip is desktop-wide and outlives the dead
        // process, so the pointer would stay trapped in the old strip. Reset
        // the recorded owners and release the clip before any hook or window
        // of this process exists. A fresh `Shared` already starts with
        // `drag_active == false`; clearing the strip clip is what makes the
        // restart independent of the previous run.
        if reset_input_state {
            shared.drag_active.store(false, Ordering::SeqCst);
            shared.drag_entered.store(false, Ordering::SeqCst);
            release_desktop_clip(&shared);
        }
        // Tandem hides the pointer with its own overlay window, which died
        // with the previous process. A hidden arrow at this point therefore
        // comes from a foreign `ShowCursor(FALSE)` or a half-dead overlay; the
        // overlay restores it once its window exists (below). `ShowCursor` is
        // deliberately not called: it is reference-counted, and an unbalanced
        // `TRUE` would change another application's counter.
        let cursor_was_hidden = !cursor_showing();
        if cursor_was_hidden {
            tracing::warn!("cursor is hidden at startup; restoring the arrow with the overlay");
        }

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let hooks_thread = hooks::spawn(Arc::clone(&shared), ready_tx)
            .map_err(|e| PlatformError::Unavailable(format!("cannot spawn input thread: {e}")))?;
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(message)) => {
                let _ = hooks_thread.join();
                return Err(PlatformError::Os {
                    operation: "input capture setup",
                    message,
                });
            }
            Err(_) => {
                let _ = hooks_thread.join();
                return Err(PlatformError::Unavailable(
                    "input thread did not become ready".to_string(),
                ));
            }
        }

        // The overlay window exists now (the input thread created it before
        // reporting ready). Hiding it restores the arrow that was left hidden
        // by a previous, killed instance; doing it here keeps the call off the
        // hook thread.
        if cursor_was_hidden {
            let window = shared.overlay_hwnd.load(Ordering::SeqCst) as HWND;
            overlay::set_visible(window, false);
            tracing::warn!(showing = cursor_showing(), "startup cursor reset applied");
        }

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let clipboard_thread = clipboard::spawn(Arc::clone(&shared), ready_tx).map_err(|e| {
            PlatformError::Unavailable(format!("cannot spawn clipboard thread: {e}"))
        })?;
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(message)) => {
                shutdown_hooks(&shared);
                let _ = clipboard_thread.join();
                let _ = hooks_thread.join();
                return Err(PlatformError::Os {
                    operation: "clipboard setup",
                    message,
                });
            }
            Err(_) => {
                shutdown_hooks(&shared);
                let _ = clipboard_thread.join();
                let _ = hooks_thread.join();
                return Err(PlatformError::Unavailable(
                    "clipboard thread did not become ready".to_string(),
                ));
            }
        }

        Ok(Self {
            shared,
            events: Mutex::new(Some(events)),
            hooks_thread: Some(hooks_thread),
            clipboard_thread: Some(clipboard_thread),
            reset_input_state,
        })
    }

    fn clipboard_window(&self) -> HWND {
        self.shared.clip_hwnd.load(Ordering::SeqCst) as HWND
    }
}

impl Drop for Win32Platform {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        let _ = self.set_cursor_hidden(false);
        self.shared.suppress.store(false, Ordering::SeqCst);
        // Releasing the clip is a desktop-wide side effect: a diagnostic
        // instance that never owned the pointer must not clear a real capture's
        // clip on the way out.
        if self.reset_input_state {
            let _ = self.clip_cursor(None);
        }
        let _ = inject::release_all(&self.shared);
        // Stop accepting drags before the input thread is torn down; the thread
        // itself also revokes OLE and releases the cursor clip on exit.
        let _ = drag::clear_edge(&self.shared);
        let _ = dropoverlay::hide(&self.shared);
        let hwnd = self.clipboard_window();
        if !hwnd.is_null() {
            // SAFETY: hwnd belongs to the clipboard thread; WM_CLOSE makes it
            // destroy itself and post WM_QUIT.
            unsafe {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
        shutdown_hooks(&self.shared);

        if let Some(handle) = self.hooks_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.clipboard_thread.take() {
            let _ = handle.join();
        }
    }
}

fn shutdown_hooks(shared: &Shared) {
    let thread_id = shared.hook_thread_id.load(Ordering::SeqCst);
    if thread_id != 0 {
        // SAFETY: thread messages are safe to post to a live thread.
        unsafe {
            PostThreadMessageW(thread_id, WM_QUIT, 0, 0);
        }
    }
}

fn cursor_showing() -> bool {
    // SAFETY: `CURSORINFO` is plain old data; all-zero is a valid starting
    // point and `cbSize` is set below, which is the only requirement
    // `GetCursorInfo` documents.
    let mut info: CURSORINFO = unsafe { zeroed() };
    info.cbSize = size_of::<CURSORINFO>() as u32;
    // SAFETY: valid struct with cbSize.
    let ok = unsafe { GetCursorInfo(&mut info) };
    ok != 0 && info.flags & CURSOR_SHOWING != 0
}

/// Set the capture-owned clip. `None` releases only the capture clip, leaving
/// a live drag clip intact.
pub(crate) fn set_capture_clip(shared: &Shared, rect: Option<Rect>) -> Result<()> {
    update_clip(shared, |clips| clips.capture = rect)
}

/// Set the drag-owned clip. A drag ending clears only its own clip.
pub(crate) fn set_drag_clip(shared: &Shared, rect: Option<Rect>) {
    let _ = update_clip(shared, |clips| clips.drag = rect);
}

/// Re-apply the effective clip after a display or work-area change.
pub(crate) fn reapply_clip(shared: &Shared) {
    let _ = update_clip(shared, |_| {});
}

fn update_clip(shared: &Shared, update: impl FnOnce(&mut ClipState)) -> Result<()> {
    let effective = {
        // The watchdog never enters here: it takes the state with `try_lock`
        // and calls `apply_effective_clip` after releasing the guard, so a
        // wedged input thread cannot stall recovery. `drag::abort` does the
        // same for `Platform::cancel_drag`.
        let mut clips = shared.clip.lock();
        update(&mut clips);
        clips.effective()
    };
    apply_effective_clip(effective)
}

/// Apply an already-computed effective clip to the desktop cursor.
///
/// Separate from [`update_clip`] so a caller that took the clip state with
/// `try_lock` can drop the guard before touching the cursor. `ClipCursor`
/// itself never waits on another thread.
pub(crate) fn apply_effective_clip(effective: Option<Rect>) -> Result<()> {
    match effective {
        Some(rect) => {
            let win_rect = RECT {
                left: rect.left(),
                top: rect.top(),
                right: rect.right(),
                bottom: rect.bottom(),
            };
            // SAFETY: a valid RECT borrowed for the call; ClipCursor copies it
            // and confines the desktop pointer to it.
            let ok = unsafe { ClipCursor(&win_rect) };
            if ok == 0 {
                Err(util::os_error("ClipCursor"))
            } else {
                Ok(())
            }
        }
        None => {
            // SAFETY: null releases the desktop clip; safe from any thread.
            unsafe {
                ClipCursor(std::ptr::null());
            }
            Ok(())
        }
    }
}

/// Drop every recorded clip owner and release the desktop clip.
///
/// Used at startup, where a killed previous instance may still own the desktop
/// clip, and by [`Platform::cancel_drag`]. Not callable from the hook path: it
/// takes the clip mutex, which a hook callback must never wait on.
pub(crate) fn release_desktop_clip(shared: &Shared) {
    {
        let mut clips = shared.clip.lock();
        clips.capture = None;
        clips.drag = None;
    }
    // SAFETY: a null clip releases the desktop cursor clip. `ClipCursor` takes
    // no pointer arguments, has no preconditions and never blocks on another
    // thread, so this is safe from any thread.
    unsafe {
        ClipCursor(std::ptr::null());
    }
}

/// Release the desktop clip when no owner claims it any more.
///
/// The capture clip always wins, so a caller clearing only the drag clip must
/// never re-confine the pointer to a live capture rectangle — and must never
/// touch the desktop clip at all while a capture owns it.
fn release_clip_if_unowned(shared: &Shared) {
    let unowned = {
        let clips = shared.clip.lock();
        clips.effective().is_none()
    };
    if unowned {
        // SAFETY: a null clip releases the desktop cursor clip; no pointer
        // preconditions and no blocking.
        unsafe {
            ClipCursor(std::ptr::null());
        }
    }
}

impl Platform for Win32Platform {
    fn name(&self) -> &'static str {
        "win32"
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        display::enumerate()
    }

    fn virtual_bounds(&self) -> Rect {
        display::virtual_rect()
    }

    fn cursor_position(&self) -> Point {
        display::cursor_position()
    }

    fn warp_cursor(&self, point: Point) -> Result<()> {
        display::warp(point)
    }

    fn set_cursor_hidden(&self, hidden: bool) -> Result<()> {
        let window = self.shared.overlay_hwnd.load(Ordering::SeqCst) as HWND;
        if window.is_null() {
            return Err(PlatformError::Unavailable(
                "cursor overlay is not available".to_string(),
            ));
        }
        overlay::set_visible(window, hidden);
        self.shared.hidden.store(hidden, Ordering::SeqCst);
        Ok(())
    }

    fn clip_cursor(&self, rect: Option<Rect>) -> Result<()> {
        set_capture_clip(&self.shared, rect)
    }

    fn set_drag_edge(&self, edge: Edge) -> Result<()> {
        drag::set_edge(&self.shared, edge)
    }

    fn clear_drag_edge(&self) -> Result<()> {
        drag::clear_edge(&self.shared)
    }

    fn cancel_drag(&self) -> Result<()> {
        // OLE is deliberately not torn down here: `IDropTarget` belongs to the
        // input thread and may only be revoked from it. `drag::abort` is
        // thread-safe (atomics, a `try_lock` on the drag clip, the watchdog
        // timer and one event) and is a no-op without an active drag, which is
        // what makes the whole call idempotent.
        drag::abort(&self.shared);
        self.shared.drag_active.store(false, Ordering::SeqCst);
        self.shared.drag_entered.store(false, Ordering::SeqCst);

        // A drag that never reached `DragEntered` (failed extraction, refused
        // offer) can still own the strip clip. Take it out of the state and
        // release the desktop clip only if nothing else owns it: a live capture
        // clip is already applied and must not be re-confined from here.
        let had_drag_clip = {
            let mut clips = self.shared.clip.lock();
            clips.drag.take().is_some()
        };
        if had_drag_clip {
            release_clip_if_unowned(&self.shared);
        }

        // Posted, never sent: the input thread may be wedged, and a refused
        // drag must not block the daemon. A live capture keeps the pointer
        // hidden on purpose, so the arrow is restored only when the overlay is
        // not hiding it for capture.
        let capturing = self.shared.suppress.load(Ordering::SeqCst)
            || self.shared.hidden.load(Ordering::SeqCst);
        if !capturing {
            let overlay = self.shared.overlay_hwnd.load(Ordering::SeqCst) as HWND;
            overlay::post_hidden(overlay);
        }
        // The drop card was drawn for the drag that was just refused.
        let _ = dropoverlay::hide(&self.shared);
        Ok(())
    }

    fn show_drop_overlay(&self, point: Point, files: usize, label: &str) -> Result<()> {
        dropoverlay::show(&self.shared, point, files, label)
    }

    fn move_drop_overlay(&self, point: Point) -> Result<()> {
        dropoverlay::move_to(&self.shared, point)
    }

    fn hide_drop_overlay(&self) -> Result<()> {
        dropoverlay::hide(&self.shared)
    }

    fn drop_files_at(&self, point: Point, paths: &[PathBuf]) -> Result<()> {
        drag::drop_files_at(&self.shared, point, paths)
    }

    fn reveal_files(&self, paths: &[PathBuf]) -> Result<()> {
        let Some(first) = paths.first() else {
            return Err(PlatformError::Unsupported("no files to reveal"));
        };
        std::process::Command::new("explorer.exe")
            .arg(format!("/select,{}", first.display()))
            .spawn()
            .map(|_| ())
            .map_err(|error| PlatformError::Os {
                operation: "explorer /select",
                message: error.to_string(),
            })
    }

    fn set_suppressed(&self, suppressed: bool) {
        if !suppressed {
            // Absolute devices report positions, not motion. Drop the baseline
            // so re-entering capture cannot forward the movement the user made
            // locally as one large jump on the peer.
            self.shared.absolute_valid.store(false, Ordering::Relaxed);
        }
        self.shared.suppress.store(suppressed, Ordering::SeqCst);
    }

    fn inject(&self, events: &[InputEvent]) -> Result<()> {
        inject::inject(&self.shared, events)
    }

    fn release_all(&self) -> Result<()> {
        inject::release_all(&self.shared)
    }

    fn read_clipboard(&self) -> Option<ClipboardSnapshot> {
        clipboard::read(self.clipboard_window())
    }

    fn write_clipboard(&self, snapshot: &ClipboardSnapshot) -> Result<()> {
        clipboard::write(self.clipboard_window(), snapshot)
    }

    fn take_events(&self) -> Option<Receiver<PlatformEvent>> {
        self.events.lock().take()
    }

    fn take_input_lost(&self) -> bool {
        // Runs on the daemon thread, never on the hook: safe to log here.
        let skipped = self.shared.zero_scancode.swap(0, Ordering::Relaxed);
        if skipped > 0 {
            tracing::debug!(count = skipped, "skipped key events with scancode 0");
        }
        let foreign = self.shared.foreign_injected.swap(0, Ordering::Relaxed);
        if foreign > 0 {
            tracing::debug!(
                count = foreign,
                "ignored INJECTED-flagged events without the Tandem tag"
            );
        }
        self.shared.input_lost.swap(false, Ordering::SeqCst)
    }

    fn latest_cursor(&self) -> Option<Point> {
        if !self.shared.latest_valid.load(Ordering::Relaxed) {
            return None;
        }
        let packed = self.shared.latest_cursor.load(Ordering::Relaxed);
        Some(hooks::unpack_point(packed))
    }

    fn primary_button_down(&self) -> bool {
        // SAFETY: no pointers; reads the current async key state.
        unsafe { GetAsyncKeyState(VK_LBUTTON as i32) & 0x8000u16 as i16 != 0 }
    }

    fn directed_broadcasts(&self) -> Vec<std::net::IpAddr> {
        netinfo::directed_broadcasts()
    }

    fn edge_bounds(&self, edge: Edge) -> Rect {
        display::edge_bounds(edge)
    }
}

/// Whether the foreground window is on a different desktop (UAC/lock screen).
/// Used by the daemon to explain why input appears frozen.
pub fn cursor_visible() -> bool {
    cursor_showing()
}

/// A `Shared` and its event receiver for unit tests that must not start the
/// OS threads.
#[cfg(test)]
pub(crate) fn test_shared() -> (Arc<Shared>, Receiver<PlatformEvent>) {
    let (tx, rx) = channel(1024);
    (Arc::new(Shared::new(tx)), rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32) -> Rect {
        Rect::new(x, 0, 100, 100)
    }

    /// A `Shared` and `Win32Platform` without any OS thread.
    ///
    /// The platform's `Drop` tolerates a bare `Shared`: a zero HWND and an
    /// absent thread mean every teardown step is a no-op. `reset_input_state`
    /// is false so a unit test never calls `ClipCursor` on the runner's
    /// desktop.
    fn test_platform() -> Win32Platform {
        let (shared, events) = test_shared();
        Win32Platform {
            shared,
            events: Mutex::new(Some(events)),
            hooks_thread: None,
            clipboard_thread: None,
            reset_input_state: false,
        }
    }

    #[test]
    fn clip_priority_is_capture_then_drag() {
        let mut clips = ClipState::default();
        assert_eq!(clips.effective(), None);

        clips.drag = Some(rect(1));
        assert_eq!(clips.effective(), Some(rect(1)));

        // Capture takes priority while both are set.
        clips.capture = Some(rect(2));
        assert_eq!(clips.effective(), Some(rect(2)));

        // A drag ending must not drop the capture clip.
        clips.drag = None;
        assert_eq!(clips.effective(), Some(rect(2)));

        // Releasing capture falls back to a still-live drag clip.
        clips.drag = Some(rect(3));
        clips.capture = None;
        assert_eq!(clips.effective(), Some(rect(3)));

        clips.drag = None;
        assert_eq!(clips.effective(), None);
    }

    #[test]
    fn cancel_drag_is_idempotent_without_an_active_drag() {
        let platform = test_platform();
        let mut events = platform.take_events().expect("event receiver");

        platform.cancel_drag().expect("first cancel");
        platform.cancel_drag().expect("second cancel");

        assert!(!platform.shared.drag_active.load(Ordering::SeqCst));
        assert!(!platform.shared.drag_entered.load(Ordering::SeqCst));
        assert!(
            platform.shared.clip.lock().effective().is_none(),
            "cancel_drag leaked a clip"
        );
        // No drag ever started, so no `DragEnded` may be invented: the daemon
        // would answer a drop the user never made.
        assert!(
            events.try_recv().is_err(),
            "cancel without a drag must not emit an event"
        );
    }

    #[test]
    fn cancel_drag_releases_a_started_drag() {
        let platform = test_platform();
        let mut events = platform.take_events().expect("event receiver");
        platform.shared.drag_active.store(true, Ordering::SeqCst);
        platform.shared.drag_entered.store(true, Ordering::SeqCst);
        // Set the strip clip through the state, not through `ClipCursor`: the
        // point here is only that cancel clears the owner.
        platform.shared.clip.lock().drag = Some(rect(1));

        platform.cancel_drag().expect("cancel");

        assert!(!platform.shared.drag_active.load(Ordering::SeqCst));
        assert!(!platform.shared.drag_entered.load(Ordering::SeqCst));
        assert!(
            platform.shared.clip.lock().effective().is_none(),
            "cancel_drag left the strip clip in place"
        );
        match events.try_recv() {
            Ok(PlatformEvent::DragEnded { dropped }) => {
                assert!(!dropped, "a cancelled drag must be reported as not dropped")
            }
            other => panic!("expected DragEnded{{dropped:false}}, got {other:?}"),
        }
    }

    #[test]
    fn cancel_drag_keeps_a_live_capture_clip() {
        let platform = test_platform();
        let capture = rect(2);
        platform.shared.clip.lock().capture = Some(capture);
        platform.shared.clip.lock().drag = Some(rect(1));

        platform.cancel_drag().expect("cancel");

        assert_eq!(
            platform.shared.clip.lock().effective(),
            Some(capture),
            "ending a refused drag must never release a live capture"
        );
        // Clean up for the test process, not for the platform contract.
        platform.shared.clip.lock().capture = None;
    }

    #[test]
    fn release_desktop_clip_clears_every_owner() {
        let platform = test_platform();
        {
            let mut clips = platform.shared.clip.lock();
            clips.capture = Some(rect(1));
            clips.drag = Some(rect(2));
        }
        release_desktop_clip(&platform.shared);
        assert!(platform.shared.clip.lock().effective().is_none());
    }

    #[test]
    fn packed_cursor_roundtrips_negative_coordinates() {
        // Mirror the encoding used by the hook and `latest_cursor`.
        for (x, y) in [(0, 0), (1920, 1080), (-1920, -200), (i32::MIN, i32::MAX)] {
            let packed = ((y as u32 as u64) << 32) | (x as u32 as u64);
            let decoded = Point::new(packed as u32 as i32, (packed >> 32) as u32 as i32);
            assert_eq!(decoded, Point::new(x, y));
        }
    }
}

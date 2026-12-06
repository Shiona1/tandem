//! Low-level input capture and raw relative motion.
//!
//! Everything in this module runs on one dedicated thread with a message loop.
//! The hook callbacks only touch atomics and a preallocated bounded channel;
//! they never allocate, lock a contended mutex, log to disk or perform I/O.

use std::mem::{size_of, zeroed};
use std::ptr::null_mut;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Condvar, Mutex as PlMutex};
use tandem_core::geometry::{Point, Rect};
use tandem_core::version::INJECT_TAG;
use tandem_platform::PlatformEvent;
use tandem_proto::input::MouseButton;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RAWMOUSE, RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEMOUSE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, ClipCursor, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW,
    PeekMessageW, RegisterClassW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_UP, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WM_CLOSE, WM_INPUT, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW,
};

use crate::util::{last_error, now_ms, wide};
use crate::Shared;

static HOOK_SHARED: std::sync::OnceLock<Arc<Shared>> = std::sync::OnceLock::new();

/// How often the watchdog probes the hooks while capture is active.
const CANARY_INTERVAL_MS: u64 = 2_000;

/// Silence after which the hooks are declared removed.
///
/// Windows removes a low-level hook whose callback exceeds
/// `LowLevelHooksTimeout` (300 ms by default on current builds, 5 s when
/// configured). Three probes keep margin for a probe blocked in `SendInput`.
const HOOK_STALE_MS: u64 = 6_000;

/// Watchdog wake-up period.
const WATCHDOG_TICK_MS: u64 = 250;

/// A wake-up gap larger than this means the process (or the machine) was
/// suspended; silence across it says nothing about the hooks.
const WATCHDOG_GAP_MS: u64 = 1_500;

/// Minimum interval between "the probe was refused" log lines.
const PROBE_BLOCKED_LOG_MS: u64 = 60_000;

/// An absolute sample older than this starts a new baseline.
const ABSOLUTE_GAP_MS: u64 = 1_000;

/// How long a probe echo may legitimately take to arrive.
///
/// `SendInput` is synchronous with respect to low-level hooks, and a raw echo
/// (if a driver produces one at all) is posted immediately, so a skip armed
/// longer ago than this cannot belong to the probe.
const CANARY_SKIP_MS: u64 = 50;

/// `MOUSE_VIRTUAL_DESKTOP` from `RAWMOUSE.usFlags`: the absolute coordinate
/// space is the whole virtual desktop instead of the primary monitor.
const RAW_MOUSE_VIRTUAL_DESKTOP_FLAG: u16 = 0x0002;

/// Stop signal for the liveness watchdog.
type WatchdogStop = Arc<(PlMutex<bool>, Condvar)>;

/// Handle to the running liveness watchdog.
struct Watchdog {
    stop: WatchdogStop,
    /// Signalled by the watchdog right before it exits.
    done: std::sync::mpsc::Receiver<()>,
    handle: std::thread::JoinHandle<()>,
}

impl Watchdog {
    /// Ask the thread to stop without waiting for it.
    ///
    /// Non-blocking on purpose: the input thread signals before it removes the
    /// hooks, so the watchdog cannot start a new probe in the window where the
    /// thread is no longer pumping the hook callback.
    fn signal_stop(&self) {
        *self.stop.0.lock() = true;
        self.stop.1.notify_all();
    }

    /// Wait for the thread, but never longer than `timeout`.
    ///
    /// A probe already inside `SendInput` can wait for a hook callback that
    /// will never come, and there is no way to interrupt it. The shutdown must
    /// stay bounded, so the thread is detached in that case; it only touches
    /// atomics, `PostMessageW` on a window that may already be gone and a
    /// channel whose send failures are ignored.
    fn wait(self, timeout: Duration) {
        if self.done.recv_timeout(timeout).is_ok() {
            let _ = self.handle.join();
            return;
        }
        tracing::warn!("hook watchdog did not stop in time; detaching");
        drop(self.handle);
    }
}

/// What the watchdog must do on this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LivenessAction {
    /// Hooks look healthy, or capture is inactive.
    Idle,
    /// Probe the hooks with a tagged, pointer-neutral event.
    Canary,
    /// The hooks are gone; restore the desktop and report `Fatal`.
    Failed,
}

/// Liveness policy for the low-level hooks.
///
/// Windows silently removes a hook whose callback exceeds
/// `LowLevelHooksTimeout`. The input thread keeps pumping an empty queue, so
/// nothing is reported while `suppress` stays enabled: local input works, the
/// peer is dead and ScrollLock is no longer seen. A live mouse hook stamps
/// `last_mouse_seen` on every event; a removed one cannot. While capture is
/// active the watchdog injects a tagged probe so silence is distinguishable
/// from an idle user.
///
/// The type owns no clock and no OS handle, so the decision table is tested
/// with fake time.
#[derive(Debug)]
struct Liveness {
    /// A capture is active and probes are required.
    armed: bool,
    /// `Failed` was already reported; the hooks cannot recover without a
    /// process restart, so the decision is latched.
    failed: bool,
    last_callback_ms: u64,
    last_canary_ms: u64,
    last_tick_ms: u64,
}

impl Liveness {
    const fn new() -> Self {
        Self {
            armed: false,
            failed: false,
            last_callback_ms: 0,
            last_canary_ms: 0,
            last_tick_ms: 0,
        }
    }

    /// Fold in the freshness stamp published by the hook callback.
    ///
    /// Monotonic on purpose: a delayed watchdog wake-up must not move the
    /// observed clock backwards.
    fn on_callback(&mut self, seen_ms: u64) {
        self.last_callback_ms = self.last_callback_ms.max(seen_ms);
    }

    /// Decide what to do at `now_ms`.
    ///
    /// Arming re-baselines the clock: a capture that starts after a long idle
    /// period must not inherit that silence as evidence of a dead hook. A
    /// watchdog wake-up gap (system sleep, a blocked probe) does the same,
    /// because the hooks may well be alive across it.
    fn check(&mut self, armed: bool, now_ms: u64) -> LivenessAction {
        if self.failed {
            return LivenessAction::Idle;
        }
        let tick_gap = now_ms.saturating_sub(self.last_tick_ms);
        self.last_tick_ms = now_ms;
        if tick_gap > WATCHDOG_GAP_MS {
            self.armed = armed;
            self.last_callback_ms = now_ms;
            self.last_canary_ms = now_ms;
            return LivenessAction::Idle;
        }
        if !armed {
            self.armed = false;
            self.last_callback_ms = now_ms;
            self.last_canary_ms = now_ms;
            return LivenessAction::Idle;
        }
        if !self.armed {
            self.armed = true;
            self.last_callback_ms = self.last_callback_ms.max(now_ms);
            self.last_canary_ms = now_ms;
            return LivenessAction::Idle;
        }
        if now_ms.saturating_sub(self.last_callback_ms) > HOOK_STALE_MS {
            self.failed = true;
            self.armed = false;
            return LivenessAction::Failed;
        }
        if now_ms.saturating_sub(self.last_canary_ms) >= CANARY_INTERVAL_MS {
            self.last_canary_ms = now_ms;
            return LivenessAction::Canary;
        }
        LivenessAction::Idle
    }

    /// Fold in the outcome of the probe that was just sent.
    ///
    /// A *delivered* probe changes nothing: the hook must stamp
    /// `last_mouse_seen` if it is alive, so the silence that follows is real
    /// evidence. A *refused* probe (locked workstation, secure desktop,
    /// `BlockInput`, an elevated foreground window) proves nothing at all: the
    /// event never reached the input queue, so no hook could have seen it.
    /// That case re-baselines both clocks to `now_ms`, so the time before the
    /// refusal is not counted as silence. `armed` is cleared for one tick; the
    /// next `check` re-arms and probes again, which is how an unlock is
    /// noticed. The guarantee against a fatal comes from the re-baselining,
    /// not from staying disarmed.
    fn on_probe(&mut self, delivered: bool, now_ms: u64) {
        if delivered {
            return;
        }
        self.armed = false;
        self.last_callback_ms = now_ms;
        self.last_canary_ms = now_ms;
    }
}

/// Pack a point into the layout used by [`Shared::latest_cursor`].
fn pack_point(point: Point) -> u64 {
    ((point.y as u32 as u64) << 32) | (point.x as u32 as u64)
}

/// Unpack a point stored by [`pack_point`].
pub(crate) fn unpack_point(packed: u64) -> Point {
    Point::new(packed as u32 as i32, (packed >> 32) as u32 as i32)
}

/// Start the capture thread. `ready` receives `Ok` after hooks and raw input
/// are installed, or an error message if setup failed.
pub(crate) fn spawn(
    shared: Arc<Shared>,
    ready: std::sync::mpsc::Sender<Result<(), String>>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("tandem-input".to_string())
        .spawn(move || thread_main(shared, ready))
}

fn thread_main(shared: Arc<Shared>, ready: std::sync::mpsc::Sender<Result<(), String>>) {
    if HOOK_SHARED.get().is_some() {
        let _ = ready.send(Err(
            "input capture is already running in this process".to_string()
        ));
        return;
    }
    let _ = HOOK_SHARED.set(Arc::clone(&shared));
    // SAFETY: no preconditions; returns the calling thread's id, which is
    // published for `PostThreadMessageW(WM_QUIT)` teardown.
    let thread_id = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    shared.hook_thread_id.store(thread_id, Ordering::SeqCst);

    let class_name = wide("TandemRawInputWindow");
    // SAFETY: a null module name asks for this executable's module handle; the
    // call has no pointer preconditions.
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let window_class = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(raw_input_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: null_mut(),
        hCursor: null_mut(),
        hbrBackground: null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name.as_ptr(),
    };
    // SAFETY: the class name buffer outlives the call; a duplicate class
    // registration in this process fails harmlessly.
    unsafe {
        RegisterClassW(&window_class);
    }

    // A real (but never shown) top-level window is used so raw input and
    // broadcast messages are delivered reliably.
    // SAFETY: creating a window on this thread. `class_name` outlives the call,
    // `instance` is the module handle above and every other handle argument is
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
        let _ = ready.send(Err(format!("CreateWindowExW failed ({})", last_error())));
        return;
    }

    let raw_device = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x02, // mouse
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: window,
    };
    // SAFETY: one valid descriptor with the correct size.
    let raw_ok =
        unsafe { RegisterRawInputDevices(&raw_device, 1, size_of::<RAWINPUTDEVICE>() as u32) };
    if raw_ok == 0 {
        let _ = ready.send(Err(format!(
            "RegisterRawInputDevices failed ({})",
            last_error()
        )));
        // SAFETY: `window` was created on this thread and is never used again.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(window);
        }
        return;
    }

    let overlay = match crate::overlay::create() {
        Some(overlay) => overlay,
        None => {
            let _ = ready.send(Err(format!(
                "cursor overlay window failed ({})",
                last_error()
            )));
            // SAFETY: `window` was created on this thread and is never used
            // again.
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(window);
            }
            return;
        }
    };
    shared
        .overlay_hwnd
        .store(overlay as isize, Ordering::SeqCst);

    // The drag bridge is best-effort: losing OLE must never cost normal input.
    if let Err(message) = crate::drag::init(Arc::clone(&shared)) {
        tracing::warn!(%message, "drag bridge unavailable");
        let _ = shared.tx.try_send(PlatformEvent::Warning(format!(
            "drag bridge unavailable: {message}"
        )));
    }
    if crate::dropoverlay::create(&shared).is_none() {
        let message = format!("drop overlay window failed ({})", last_error());
        tracing::warn!(%message, "drop overlay unavailable");
        let _ = shared.tx.try_send(PlatformEvent::Warning(message));
    }

    // SAFETY: a null module name asks for this executable's module handle, and
    // `module` must stay valid for the lifetime of the hooks installed below.
    let module = unsafe { GetModuleHandleW(std::ptr::null()) };
    // SAFETY: both hook procedures have the `HOOKPROC` signature, `module` is
    // this executable's handle and thread id 0 means "global, every thread".
    // The returned handles are only passed back to `UnhookWindowsHookEx`.
    let mouse_hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0) };
    let keyboard_hook =
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0) };
    if mouse_hook.is_null() || keyboard_hook.is_null() {
        let code = last_error();
        // SAFETY: each non-null handle came from the `SetWindowsHookExW` calls
        // above on this thread and is not used afterwards.
        if !mouse_hook.is_null() {
            unsafe { UnhookWindowsHookEx(mouse_hook) };
        }
        if !keyboard_hook.is_null() {
            // SAFETY: same as above; this handle is live and unused afterwards.
            unsafe { UnhookWindowsHookEx(keyboard_hook) };
        }
        let _ = ready.send(Err(format!(
            "SetWindowsHookExW failed ({code}); try running with normal user rights"
        )));
        // SAFETY: `window` was created on this thread and is never used again.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(window);
        }
        return;
    }

    // A hook timeout silently removes the hook. Keep the callback trivial; this
    // thread priority bump reduces the chance of scheduler-induced timeouts
    // without going to REALTIME_PRIORITY_CLASS.
    // SAFETY: `GetCurrentThread` returns a pseudo-handle for this thread and the
    // priority constant is valid; neither call has a pointer precondition.
    unsafe {
        windows_sys::Win32::System::Threading::SetThreadPriority(
            windows_sys::Win32::System::Threading::GetCurrentThread(),
            windows_sys::Win32::System::Threading::THREAD_PRIORITY_ABOVE_NORMAL,
        );
    }

    // Force creation of this thread's message queue *before* reporting ready.
    // `shutdown_hooks` posts WM_QUIT immediately after `start` returns, and
    // PostThreadMessageW fails with ERROR_INVALID_THREAD_ID until the queue
    // exists. Creating it here makes the shutdown signal lossless.
    // SAFETY: `MSG` is plain data; all-zero is a valid starting point.
    let mut message: MSG = unsafe { zeroed() };
    // SAFETY: standard queue-creation peek with a valid out-pointer; the
    // message is not removed and is not inspected.
    unsafe {
        PeekMessageW(&mut message, null_mut(), 0, 0, PM_NOREMOVE);
    }

    let _ = ready.send(Ok(()));

    // The watchdog runs on its own thread: probing and recovery must never
    // delay a hook callback or the message pump.
    let watchdog = match spawn_watchdog(Arc::clone(&shared)) {
        Ok(watchdog) => Some(watchdog),
        Err(error) => {
            tracing::warn!(%error, "hook liveness watchdog unavailable");
            None
        }
    };

    loop {
        // SAFETY: standard message loop; `message` is a valid out-pointer.
        let result = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
        if result <= 0 {
            break;
        }
        // SAFETY: `GetMessageW` returned a message; both calls only read it and
        // dispatch it to the target window procedure, which is the raw-input
        // procedure created on this thread.
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }

    let graceful = shared.stop.load(Ordering::SeqCst);

    // Local input must never stay suppressed or clipped once the hooks are
    // gone: without this, the desktop looks frozen and only a restart recovers
    // it.
    shared.suppress.store(false, Ordering::SeqCst);

    // Shutdown order matters. Signal the watchdog first (non-blocking, so it
    // cannot start another probe), then remove the hooks, and only then join.
    // A still-installed hook makes this thread responsible for callbacks while
    // it is no longer pumping, and joining before unhooking could wait for a
    // probe that needs exactly those callbacks.
    if let Some(watchdog) = &watchdog {
        watchdog.signal_stop();
    }
    // SAFETY: both handles came from `SetWindowsHookExW` on this thread and are
    // not used afterwards; `UnhookWindowsHookEx` has no other preconditions.
    unsafe {
        UnhookWindowsHookEx(mouse_hook);
        UnhookWindowsHookEx(keyboard_hook);
    }
    if let Some(watchdog) = watchdog {
        watchdog.wait(Duration::from_secs(1));
    }

    let _ = crate::set_capture_clip(&shared, None);
    crate::set_drag_clip(&shared, None);
    // Publish the teardown before the window is destroyed: a detached watchdog
    // must not post to a recycled HWND.
    shared.overlay_hwnd.store(0, Ordering::SeqCst);

    // SAFETY: every window and OLE registration below was created on this
    // thread by `thread_main`, and the overlay HWND was already unpublished so
    // a detached watchdog cannot post to a recycled handle. Destroying windows
    // from their owning thread is the only supported teardown.
    unsafe {
        crate::dropoverlay::destroy(&shared);
        crate::drag::shutdown();
        crate::overlay::set_visible(overlay, false);
        crate::overlay::destroy(overlay);
        windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(window);
    }

    if !graceful {
        // Deliberate shutdown (`shutdown_hooks`) sets `stop`; anything else is
        // an unexpected death of the capture thread and the daemon must tear
        // the session down instead of forwarding from a dead hook.
        let _ = shared.tx.try_send(PlatformEvent::Fatal(
            "input capture thread stopped unexpectedly".to_string(),
        ));
    }
}

/// Start the hook liveness watchdog.
fn spawn_watchdog(shared: Arc<Shared>) -> std::io::Result<Watchdog> {
    let stop: WatchdogStop = Arc::new((PlMutex::new(false), Condvar::new()));
    let thread_stop = Arc::clone(&stop);
    let (done_tx, done) = std::sync::mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("tandem-hooks-watchdog".to_string())
        .spawn(move || {
            watchdog_main(&shared, &thread_stop);
            let _ = done_tx.send(());
        })?;
    Ok(Watchdog { stop, done, handle })
}

/// Whether the input thread asked the watchdog to stop.
///
/// Kept as a function so the guard can never be captured by an `if` temporary
/// and held across a probe.
fn stop_requested(stop: &WatchdogStop) -> bool {
    *stop.0.lock()
}

/// Watchdog body: probe the hooks and recover when they stop answering.
fn watchdog_main(shared: &Arc<Shared>, stop: &WatchdogStop) {
    let mut liveness = Liveness::new();
    // Rate limit for the "the probe was refused" diagnostic: a locked screen
    // would otherwise log every two seconds for hours.
    let mut blocked_logged_ms = 0u64;
    loop {
        {
            let mut stopped = stop.0.lock();
            stop.1
                .wait_for(&mut stopped, Duration::from_millis(WATCHDOG_TICK_MS));
            if *stopped {
                return;
            }
        }
        let now = now_ms();
        // The callback cannot lock, so it only publishes a timestamp; fold it
        // into the policy before deciding.
        liveness.on_callback(shared.last_mouse_seen.load(Ordering::Relaxed));
        let armed =
            shared.suppress.load(Ordering::Relaxed) || shared.drag_active.load(Ordering::Relaxed);
        match liveness.check(armed, now) {
            LivenessAction::Idle => {}
            LivenessAction::Canary => {
                // The input thread may be tearing down right now; never start a
                // probe that its shutdown would have to wait for.
                if stop_requested(stop) {
                    return;
                }
                let probe = crate::inject::send_canary(shared);
                // Two times on purpose: `check` above used the tick time, so
                // the stale-hook window is not shortened by the probe. The
                // outcome is stamped with the time `SendInput` returned: a
                // refused probe can block up to the hook timeout, and that
                // wait must not later be counted as hook silence.
                let probe_now = now_ms();
                liveness.on_probe(probe.delivered, probe_now);
                if probe.delivered {
                    if blocked_logged_ms != 0 {
                        tracing::debug!("hook probes are delivered again");
                        blocked_logged_ms = 0;
                    }
                } else if blocked_logged_ms == 0
                    || probe_now.saturating_sub(blocked_logged_ms) >= PROBE_BLOCKED_LOG_MS
                {
                    blocked_logged_ms = probe_now.max(1);
                    tracing::debug!(
                        error = probe.error,
                        "hook probe was not delivered; input is blocked or the desktop is locked"
                    );
                }
            }
            LivenessAction::Failed => {
                recover_dead_hooks(shared);
                // The watchdog is not restarted automatically: on genuinely
                // dead hooks that would loop `Fatal` events at the daemon.
                // The hooks themselves cannot come back without a process
                // restart, so say once that protection is gone.
                tracing::warn!("input liveness monitoring is disabled until restart");
                return;
            }
        }
    }
}

/// Restore the desktop after Windows silently removed the hooks.
///
/// Runs on the watchdog thread, so it must not wait for the input thread: the
/// overlay is hidden with a posted message rather than `SendMessageW`, and the
/// clip mutex is taken with `try_lock` only. A wedged input thread may hold that
/// mutex from `DragOver`; recovery must still reach `ClipCursor(NULL)` and
/// `Fatal`, so a failed `try_lock` is not an error — `ClipCursor` needs no lock.
/// The daemon's teardown reconciles the recorded clip state afterwards.
fn recover_dead_hooks(shared: &Shared) {
    tracing::warn!("input hooks stopped responding; releasing capture");
    shared.suppress.store(false, Ordering::SeqCst);
    // Clear the recorded owners only if the input thread is not holding the
    // lock; whether or not that succeeds, release the desktop clip below.
    if let Some(mut clips) = shared.clip.try_lock() {
        clips.capture = None;
        clips.drag = None;
    }
    // SAFETY: a null clip releases the desktop cursor clip. ClipCursor has no
    // pointer preconditions and never blocks on another thread.
    unsafe {
        ClipCursor(std::ptr::null());
    }
    // Atomics, `KillTimer` and one bounded send only: no clip lock, no wait.
    crate::drag::abort_no_clip(shared);
    let overlay = shared.overlay_hwnd.load(Ordering::SeqCst);
    if overlay != 0 {
        crate::overlay::post_hidden(overlay as HWND);
    }
    let _ = shared.tx.try_send(PlatformEvent::Fatal(
        "input hooks stopped responding".to_string(),
    ));
}

unsafe extern "system" fn raw_input_wnd_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_INPUT {
        if let Some(shared) = HOOK_SHARED.get() {
            // While a bridged drag is active the local cursor is frozen on the
            // edge strip, so the remote pointer must follow raw deltas even
            // when input suppression is off.
            let dragging = shared.drag_active.load(Ordering::Relaxed);
            if dragging || shared.suppress.load(Ordering::Relaxed) {
                read_raw_mouse(shared, lparam, dragging);
            }
        }
        return 0;
    }
    if message == WM_CLOSE {
        // SAFETY: `hwnd` is this procedure's live window; destroying it from
        // its owning thread is the only supported teardown.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
        }
        return 0;
    }
    // SAFETY: the default handler receives exactly the arguments the OS passed
    // to this procedure and only reads them.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn read_raw_mouse(shared: &Shared, lparam: LPARAM, dragging: bool) {
    let header_size = size_of::<RAWINPUTHEADER>() as u32;
    let mut size = 0u32;
    // SAFETY: the first call only asks for the required size.
    let probe = unsafe {
        GetRawInputData(
            lparam as HRAWINPUT,
            RID_INPUT,
            null_mut(),
            &mut size,
            header_size,
        )
    };
    if probe != 0 || size == 0 || size > 256 {
        return;
    }
    // Stack buffer: no allocation on the hook thread.
    let mut buffer = [0u8; 256];
    let mut written = size;
    // SAFETY: buffer is large enough for the reported size.
    let result = unsafe {
        GetRawInputData(
            lparam as HRAWINPUT,
            RID_INPUT,
            buffer.as_mut_ptr() as *mut core::ffi::c_void,
            &mut written,
            header_size,
        )
    };
    if result == u32::MAX || written == 0 {
        return;
    }
    // SAFETY: the OS wrote a complete RAWINPUT structure into the buffer.
    let raw = unsafe { &*(buffer.as_ptr() as *const RAWINPUT) };
    if raw.header.dwType != RIM_TYPEMOUSE {
        return;
    }
    // SAFETY: dwType guarantees the mouse member of the union.
    let mouse = unsafe { &raw.data.mouse };
    let (dx, dy) = if mouse.usFlags & tandem_core::version::RAW_MOUSE_ABSOLUTE_FLAG != 0 {
        // Absolute devices (precision touchpads, pens, RDP, tablets) report a
        // position, not motion. The daemon's captured path consumes deltas,
        // which is why dropping these packets froze the peer pointer.
        let Some(delta) = absolute_delta(shared, mouse) else {
            return;
        };
        delta
    } else {
        (mouse.lLastX, mouse.lLastY)
    };
    if dx != 0 || dy != 0 {
        // Prefer the drag channel while a drag is active: the daemon must not
        // move the primary's captured cursor and the remote overlay at once.
        let event = if dragging {
            PlatformEvent::DragMoved { dx, dy }
        } else {
            PlatformEvent::MouseDelta { dx, dy }
        };
        let _ = shared.tx.try_send(event);
    }
}

/// Turn one absolute raw sample into a screen-space delta.
///
/// Returns `None` for the first sample of a capture and for the first sample
/// after a pause, because those would otherwise move the peer pointer by the
/// whole distance between two unrelated positions. The position is published
/// to [`Shared::latest_cursor`] in every case so the daemon can still recover a
/// dropped approach move.
fn absolute_delta(shared: &Shared, mouse: &RAWMOUSE) -> Option<(i32, i32)> {
    let now = now_ms();
    // A liveness probe is an absolute move to the pixel the pointer already
    // occupies. Some drivers mirror synthetic input into raw input; such a
    // sample is not user motion and must not move the peer pointer. The flag is
    // consumed on every absolute sample, but only suppresses one if the probe
    // was armed moments ago.
    if shared.canary_absolute_skip.swap(0, Ordering::Acquire) != 0 {
        let armed_ms = shared.canary_skip_at.load(Ordering::Relaxed);
        if canary_skip_applies(armed_ms, now) {
            return None;
        }
    }
    let space = absolute_space(
        mouse.usFlags,
        crate::display::virtual_rect(),
        crate::display::primary_rect(),
    );
    let current = absolute_to_pixels(mouse.lLastX, mouse.lLastY, space);
    let packed = pack_point(current);
    shared.latest_cursor.store(packed, Ordering::Relaxed);
    shared.latest_valid.store(true, Ordering::Relaxed);
    let previous = shared.absolute_cursor.swap(packed, Ordering::Relaxed);
    let previous_ms = shared.absolute_seen_ms.swap(now, Ordering::Relaxed);
    let was_valid = shared.absolute_valid.swap(true, Ordering::Relaxed);
    if !was_valid {
        return None;
    }
    absolute_step(
        Some(unpack_point(previous)),
        now.saturating_sub(previous_ms),
        current,
    )
}

/// Coordinate space an absolute raw sample is expressed in.
///
/// Devices that report `MOUSE_VIRTUAL_DESKTOP` span the whole desktop; the
/// rest — including precision touchpads, which report `0x0D`/`0x05`
/// (absolute, attributes changed, no-coalesce) — span the primary monitor.
fn absolute_space(flags: u16, virtual_rect: Rect, primary_rect: Rect) -> Rect {
    if flags & RAW_MOUSE_VIRTUAL_DESKTOP_FLAG != 0 {
        virtual_rect
    } else {
        primary_rect
    }
}

/// Map an absolute raw coordinate (`0..=65535`) into `space` pixels.
///
/// The result is inclusive of the far edge, so `65535` maps to
/// `right_inclusive`/`bottom_inclusive` and a device can reach the last pixel.
fn absolute_to_pixels(nx: i32, ny: i32, space: Rect) -> Point {
    let width = space.width as i64;
    let height = space.height as i64;
    if width <= 1 || height <= 1 {
        return Point::new(space.left(), space.top());
    }
    let nx = nx.clamp(0, 65_535) as i64;
    let ny = ny.clamp(0, 65_535) as i64;
    let x = (space.left() as i64 + nx * (width - 1) / 65_535)
        .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let y = (space.top() as i64 + ny * (height - 1) / 65_535)
        .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    Point::new(x, y)
}

/// Decide the delta for an absolute sample.
///
/// A missing previous sample and a gap longer than [`ABSOLUTE_GAP_MS`] both
/// start a new baseline instead of producing motion.
fn absolute_step(
    previous: Option<Point>,
    since_previous_ms: u64,
    current: Point,
) -> Option<(i32, i32)> {
    let previous = previous?;
    if since_previous_ms > ABSOLUTE_GAP_MS {
        return None;
    }
    Some(delta_from_absolute(previous, current))
}

/// Whether a probe echo armed at `armed_ms` may still suppress this sample.
///
/// The window exists so a stale flag cannot discard a real touchpad sample
/// after a probe that produced no raw echo at all.
fn canary_skip_applies(armed_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(armed_ms) <= CANARY_SKIP_MS
}

/// Screen-space delta between two absolute samples.
///
/// Saturating on purpose: a device can report the widest possible range on a
/// mixed-DPI layout, and wrapping would move the peer pointer backwards.
fn delta_from_absolute(previous: Point, current: Point) -> (i32, i32) {
    (
        current.x.saturating_sub(previous.x),
        current.y.saturating_sub(previous.y),
    )
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        // SAFETY: standard hook chain call with the callback's own arguments;
        // a null hook handle means "the chain this callback belongs to".
        return unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) };
    }
    let Some(shared) = HOOK_SHARED.get() else {
        // SAFETY: same chained call as above; the hook is installed but the
        // process is shutting down, so the event must not be swallowed.
        return unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) };
    };
    // Liveness stamp: a removed hook can no longer update it. One relaxed store
    // is the entire cost added to the callback.
    shared.last_mouse_seen.store(now_ms(), Ordering::Relaxed);
    // SAFETY: for WH_MOUSE_LL with code >= 0, lparam is a valid MSLLHOOKSTRUCT.
    let info = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
    let flagged = info.flags & tandem_core::version::LLMHF_INJECTED_FLAG != 0;
    let injected = is_own_event(info.dwExtraInfo);
    record_foreign_injection(shared, flagged, injected);
    // Snapshot for the daemon: recovers a final move even when the bounded
    // event queue is full. Relaxed is enough; the packed pair is consistent.
    let packed = pack_point(Point::new(info.pt.x, info.pt.y));
    shared.latest_cursor.store(packed, Ordering::Relaxed);
    shared.latest_valid.store(true, Ordering::Relaxed);
    let message = wparam as u32;
    let mut consume = false;

    match message {
        WM_MOUSEMOVE => {
            let _ = shared.tx.try_send(PlatformEvent::MouseMove {
                x: info.pt.x,
                y: info.pt.y,
                injected,
            });
            // Never swallow a move. When capture is active the local cursor is
            // hidden and clipped, and the remote pointer follows Raw Input.
            // Returning 1 here removed the event before Raw Input saw it, so
            // the peer received the entry sample and then nothing.
            consume = false;
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP => {
            let (button, pressed) = match message {
                WM_LBUTTONDOWN => (MouseButton::Left, true),
                WM_LBUTTONUP => (MouseButton::Left, false),
                WM_RBUTTONDOWN => (MouseButton::Right, true),
                WM_RBUTTONUP => (MouseButton::Right, false),
                WM_MBUTTONDOWN => (MouseButton::Middle, true),
                _ => (MouseButton::Middle, false),
            };
            emit_critical(
                shared,
                PlatformEvent::MouseButton {
                    button,
                    pressed,
                    injected,
                },
            );
            consume = !injected;
        }
        WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let which = ((info.mouseData >> 16) & 0xFFFF) as u16;
            let button = if which == 1 {
                MouseButton::X1
            } else {
                MouseButton::X2
            };
            emit_critical(
                shared,
                PlatformEvent::MouseButton {
                    button,
                    pressed: message == WM_XBUTTONDOWN,
                    injected,
                },
            );
            consume = !injected;
        }
        WM_MOUSEWHEEL => {
            let delta = ((info.mouseData >> 16) & 0xFFFF) as u16 as i16;
            emit_critical(
                shared,
                PlatformEvent::Wheel {
                    vertical: delta,
                    horizontal: 0,
                    injected,
                },
            );
            consume = !injected;
        }
        WM_MOUSEHWHEEL => {
            let delta = ((info.mouseData >> 16) & 0xFFFF) as u16 as i16;
            emit_critical(
                shared,
                PlatformEvent::Wheel {
                    vertical: 0,
                    horizontal: delta,
                    injected,
                },
            );
            consume = !injected;
        }
        _ => {}
    }

    if consume && shared.suppress.load(Ordering::Relaxed) {
        // Never swallow an event the OS marks as injected: that is how
        // Tandem's own SendInput reaches the peer desktop. The Tandem tag is
        // preferred for classification, but some builds deliver the event with
        // the generic INJECTED bit and no extra info; suppressing it made
        // clicks and the return-to-primary gesture disappear.
        if !flagged {
            return 1;
        }
    }
    // SAFETY: standard hook chain call with the callback's own arguments; the
    // event was only observed, never modified, so it is forwarded intact.
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        // SAFETY: standard hook chain call with the callback's own arguments.
        return unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) };
    }
    let Some(shared) = HOOK_SHARED.get() else {
        // SAFETY: same chained call; a shutting-down process must not swallow
        // a key event.
        return unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) };
    };
    // Deliberately no liveness stamp: the watchdog probes with a mouse event,
    // and a keyboard stamp would hide a dead mouse hook. See
    // `Shared::last_mouse_seen`.
    // SAFETY: for WH_KEYBOARD_LL with code >= 0, lparam is a valid KBDLLHOOKSTRUCT.
    let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
    let flagged = info.flags & LLKHF_INJECTED != 0;
    let injected = is_own_event(info.dwExtraInfo);
    record_foreign_injection(shared, flagged, injected);
    let message = wparam as u32;
    let up = message == WM_KEYUP || message == WM_SYSKEYUP;

    if info.scanCode == 0 {
        // Scan-code-only injection cannot express scancode 0; forwarding it
        // would send a meaningless key event to the peer. Count, do not send.
        shared.zero_scancode.fetch_add(1, Ordering::Relaxed);
        if !injected && shared.suppress.load(Ordering::Relaxed) {
            return 1;
        }
        // SAFETY: standard hook chain call with the callback's own arguments.
        return unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) };
    }

    emit_critical(
        shared,
        PlatformEvent::Key {
            scancode: info.scanCode as u16,
            extended: info.flags & LLKHF_EXTENDED != 0,
            up: up || info.flags & LLKHF_UP != 0,
            injected,
        },
    );

    if !injected && shared.suppress.load(Ordering::Relaxed) {
        return 1;
    }
    // SAFETY: standard hook chain call with the callback's own arguments.
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

/// Send a state-changing event. If the queue is full the daemon is told to
/// perform a full `ReleaseAll`, so a lost key-up cannot stick a modifier.
fn emit_critical(shared: &Shared, event: PlatformEvent) {
    if shared.tx.try_send(event).is_err() {
        shared.input_lost.store(true, Ordering::SeqCst);
    }
}

/// Injection is classified by the tag Tandem stamps into `dwExtraInfo`.
///
/// The `INJECTED` flags are set by every injector (RDP, automation,
/// accessibility software). Classifying by flag would make foreign input look
/// like ours; the flags are read only for diagnostics.
fn is_own_event(dw_extra_info: usize) -> bool {
    dw_extra_info == INJECT_TAG
}

/// Count `INJECTED`-flagged events that do not carry our tag.
///
/// This is diagnostics only: it must never change classification.
#[inline]
fn record_foreign_injection(shared: &Shared, flagged: bool, own: bool) {
    if flagged && !own {
        shared.foreign_injected.fetch_add(1, Ordering::Relaxed);
    }
}

/// Poll-based fallback used by `doctor` when raw input is unavailable.
#[allow(dead_code)]
pub(crate) fn cursor_delta(
    previous: tandem_core::geometry::Point,
    current: tandem_core::geometry::Point,
) -> (i32, i32) {
    (current.x - previous.x, current.y - previous.y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

    #[test]
    fn injected_flag_without_tag_is_local() {
        // The OS bits are only diagnostics; if they were used for
        // classification, RDP/automation would look like Tandem.
        let mouse_flag = tandem_core::version::LLMHF_INJECTED_FLAG;
        let keyboard_flag = tandem_core::version::LLKHF_INJECTED_FLAG;
        assert_eq!(mouse_flag, 0x0000_0001);
        assert_eq!(keyboard_flag, 0x0000_0010, "keyboard flag is bit 4");

        assert!(!is_own_event(0));
        assert!(!is_own_event(0xDEAD_BEEF));
        assert!(!is_own_event(mouse_flag as usize));
        assert!(!is_own_event(keyboard_flag as usize));
        assert!(is_own_event(INJECT_TAG));
    }

    #[test]
    fn message_queue_exists_before_ready_signal() {
        // Mirrors `thread_main`: create the queue with PeekMessageW, publish
        // the thread id, then pump. PostThreadMessageW(WM_QUIT) must be
        // delivered and end the loop; this fails without the early peek.
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            // SAFETY: `MSG` is plain data; all-zero is a valid starting point.
            let mut message: MSG = unsafe { zeroed() };
            // SAFETY: standard queue-creation peek with a valid out-pointer.
            unsafe {
                PeekMessageW(&mut message, null_mut(), 0, 0, PM_NOREMOVE);
            }
            // SAFETY: no preconditions; returns the calling thread's id.
            let id = unsafe { GetCurrentThreadId() };
            let _ = ready_tx.send(id);
            // SAFETY: valid out-pointer; loop ends on WM_QUIT.
            unsafe { GetMessageW(&mut message, null_mut(), 0, 0) }
        });
        let id = ready_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("input thread did not become ready");
        // SAFETY: posting to the live thread whose queue now exists.
        let posted = unsafe { PostThreadMessageW(id, WM_QUIT, 0, 0) };
        assert_ne!(posted, 0, "PostThreadMessageW(WM_QUIT) failed");
        let result = thread.join().expect("join input thread");
        assert_eq!(result, 0, "GetMessageW should return 0 on WM_QUIT");
    }

    // -- hook liveness ---------------------------------------------------

    #[test]
    fn liveness_stays_quiet_while_callbacks_arrive() {
        let mut liveness = Liveness::new();
        // Arming must not fire anything by itself.
        assert_eq!(liveness.check(true, 0), LivenessAction::Idle);
        let mut canaries = 0;
        let mut now = 0;
        for _ in 0..40 {
            now += WATCHDOG_TICK_MS;
            liveness.on_callback(now);
            let action = liveness.check(true, now);
            assert_ne!(action, LivenessAction::Failed, "false positive at {now} ms");
            if action == LivenessAction::Canary {
                canaries += 1;
            }
        }
        assert!(
            canaries >= 4,
            "the watchdog should still probe a live capture, saw {canaries}"
        );
    }

    #[test]
    fn liveness_reports_one_fatal_after_six_seconds_of_silence() {
        let mut liveness = Liveness::new();
        assert_eq!(liveness.check(true, 0), LivenessAction::Idle);
        let mut failures = 0;
        let mut now = 0;
        for _ in 0..40 {
            now += WATCHDOG_TICK_MS;
            let action = liveness.check(true, now);
            if action == LivenessAction::Canary {
                // Delivered but the hook never called back: this is the real
                // "Windows removed the hook" state.
                liveness.on_probe(true, now);
            }
            if action == LivenessAction::Failed {
                failures += 1;
                assert!(
                    now > HOOK_STALE_MS,
                    "fatal fired at {now} ms, before the {HOOK_STALE_MS} ms threshold"
                );
            }
        }
        assert_eq!(failures, 1, "fatal must be reported exactly once");
    }

    #[test]
    fn liveness_ignores_probes_that_are_not_delivered() {
        // A locked workstation, the secure desktop or `BlockInput` refuses the
        // probe. The hook is alive, so silence must never become a fatal.
        let mut liveness = Liveness::new();
        assert_eq!(liveness.check(true, 0), LivenessAction::Idle);
        let mut now = 0;
        let mut probes = 0;
        for _ in 0..240 {
            // 60 seconds, long past the stale threshold.
            now += WATCHDOG_TICK_MS;
            let action = liveness.check(true, now);
            if action == LivenessAction::Canary {
                probes += 1;
                liveness.on_probe(false, now);
            }
            assert_ne!(
                action,
                LivenessAction::Failed,
                "a refused probe must not be treated as a dead hook ({now} ms)"
            );
        }
        assert!(probes >= 20, "the watchdog stopped probing, saw {probes}");
    }

    #[test]
    fn liveness_resumes_detection_after_a_delivered_probe() {
        let mut liveness = Liveness::new();
        let mut now = 0;
        assert_eq!(liveness.check(true, 0), LivenessAction::Idle);
        // 10 s of refused probes: no fatal, no lost state.
        for _ in 0..40 {
            now += WATCHDOG_TICK_MS;
            if liveness.check(true, now) == LivenessAction::Canary {
                liveness.on_probe(false, now);
            }
        }
        // The desktop is unlocked: probes are delivered again, but the hook is
        // dead (no callbacks), so detection must resume instead of latching.
        let mut failed_at = None;
        for _ in 0..40 {
            now += WATCHDOG_TICK_MS;
            let action = liveness.check(true, now);
            if action == LivenessAction::Canary {
                liveness.on_probe(true, now);
            }
            if action == LivenessAction::Failed {
                failed_at = Some(now);
                break;
            }
        }
        assert!(
            failed_at.is_some(),
            "detection never resumed after a delivered probe"
        );
    }

    #[test]
    fn liveness_ignores_silence_without_capture() {
        let mut liveness = Liveness::new();
        let mut now = 0;
        for _ in 0..120 {
            now += WATCHDOG_TICK_MS;
            assert_eq!(
                liveness.check(false, now),
                LivenessAction::Idle,
                "no capture, so silence is normal ({now} ms)"
            );
        }
    }

    #[test]
    fn liveness_rebaselines_when_capture_starts_again() {
        let mut liveness = Liveness::new();
        let mut now = 0;
        // A long idle period with no capture must not count against the hooks.
        for _ in 0..240 {
            now += WATCHDOG_TICK_MS;
            liveness.on_callback(now);
            assert_eq!(liveness.check(false, now), LivenessAction::Idle);
        }
        // Capture starts: no callback has happened for a while, but that is
        // not evidence that the hook is dead.
        assert_eq!(liveness.check(true, now), LivenessAction::Idle);
        let mut failed_at = None;
        for _ in 0..32 {
            now += WATCHDOG_TICK_MS;
            if liveness.check(true, now) == LivenessAction::Failed {
                failed_at = Some(now);
                break;
            }
        }
        let failed_at = failed_at.expect("silence during capture must be fatal");
        assert!(failed_at > HOOK_STALE_MS, "fatal fired too early");
    }

    #[test]
    fn liveness_treats_a_suspension_gap_as_a_new_baseline() {
        let mut liveness = Liveness::new();
        let mut now = 0;
        assert_eq!(liveness.check(true, 0), LivenessAction::Idle);
        for _ in 0..8 {
            now += WATCHDOG_TICK_MS;
            liveness.on_callback(now);
            assert_ne!(liveness.check(true, now), LivenessAction::Failed);
        }
        // The machine slept for 30 s: no callback could possibly be delivered,
        // so this silence must not tear the session down.
        now += 30_000;
        assert_eq!(liveness.check(true, now), LivenessAction::Idle);
        // Detection resumes from the new baseline.
        let mut failed = false;
        for _ in 0..40 {
            now += WATCHDOG_TICK_MS;
            if liveness.check(true, now) == LivenessAction::Failed {
                failed = true;
                break;
            }
        }
        assert!(failed, "the watchdog stopped detecting after a suspension");
    }

    // -- absolute devices ------------------------------------------------

    #[test]
    fn absolute_to_pixels_maps_the_full_range() {
        let space = Rect::new(0, 0, 101, 101);
        assert_eq!(absolute_to_pixels(0, 0, space), Point::new(0, 0));
        assert_eq!(
            absolute_to_pixels(65_535, 65_535, space),
            Point::new(100, 100)
        );
        assert_eq!(
            absolute_to_pixels(32_768, 32_768, space),
            Point::new(50, 50)
        );
        // Out-of-range samples are clamped, never wrapped to the other edge.
        assert_eq!(absolute_to_pixels(-1, -1, space), Point::new(0, 0));
        assert_eq!(
            absolute_to_pixels(70_000, 70_000, space),
            Point::new(100, 100)
        );
        // A degenerate space must not divide by zero or escape its origin.
        assert_eq!(
            absolute_to_pixels(32_000, 32_000, Rect::new(5, 7, 1, 1)),
            Point::new(5, 7)
        );
        assert_eq!(
            absolute_to_pixels(32_000, 32_000, Rect::default()),
            Point::new(0, 0)
        );
    }

    #[test]
    fn absolute_to_pixels_handles_a_negative_desktop_origin() {
        // A monitor to the left and above the primary shifts the origin
        // negative; the normalized value still has to reach the far corner.
        let space = Rect::new(-1920, -200, 3840, 1280);
        assert_eq!(absolute_to_pixels(0, 0, space), Point::new(-1920, -200));
        assert_eq!(
            absolute_to_pixels(65_535, 65_535, space),
            Point::new(-1920 + 3839, -200 + 1279)
        );
        let middle = absolute_to_pixels(32_767, 32_767, space);
        assert!(
            (middle.x + 1).abs() <= 1,
            "middle of the desktop expected near x=-1, got {middle:?}"
        );
    }

    #[test]
    fn absolute_space_follows_the_virtual_desktop_flag() {
        let virtual_desk = Rect::new(-1920, 0, 3840, 1080);
        let primary = Rect::new(0, 0, 1920, 1080);
        // Precision touchpads report these flag combinations in the field.
        assert_eq!(
            absolute_space(0x0D, virtual_desk, primary),
            primary,
            "0x0D has no MOUSE_VIRTUAL_DESKTOP"
        );
        assert_eq!(absolute_space(0x05, virtual_desk, primary), primary);
        // ABSOLUTE | VIRTUAL_DESKTOP, as RDP and tablets report.
        assert_eq!(absolute_space(0x03, virtual_desk, primary), virtual_desk);
        assert_eq!(absolute_space(0x01, virtual_desk, primary), primary);
    }

    #[test]
    fn absolute_step_skips_the_first_sample_and_long_gaps() {
        let previous = Point::new(-1920, 0);
        let current = Point::new(-1916, 4);
        assert_eq!(absolute_step(None, 16, current), None);
        assert_eq!(absolute_step(Some(previous), 16, current), Some((4, 4)));
        assert_eq!(
            absolute_step(Some(previous), ABSOLUTE_GAP_MS + 1, current),
            None,
            "a device that rested must start a new baseline"
        );
        // Exactly at the boundary is still continuous.
        assert_eq!(
            absolute_step(Some(previous), ABSOLUTE_GAP_MS, current),
            Some((4, 4))
        );
    }

    #[test]
    fn delta_from_absolute_saturates_instead_of_wrapping() {
        assert_eq!(
            delta_from_absolute(Point::new(-10, 10), Point::new(5, -5)),
            (15, -15)
        );
        assert_eq!(
            delta_from_absolute(Point::new(i32::MIN, 0), Point::new(i32::MAX, 0)),
            (i32::MAX, 0)
        );
        assert_eq!(
            delta_from_absolute(Point::new(i32::MAX, 0), Point::new(i32::MIN, 0)),
            (i32::MIN, 0)
        );
    }

    #[test]
    fn canary_skip_expires_with_its_window() {
        // Fresh: the sample may be the probe's own echo and is suppressed.
        assert!(canary_skip_applies(1_000, 1_000));
        assert!(canary_skip_applies(1_000, 1_000 + CANARY_SKIP_MS));
        // Expired: the probe produced no raw echo, so the next real touchpad
        // sample must reach the tracker instead of being swallowed.
        assert!(!canary_skip_applies(1_000, 1_000 + CANARY_SKIP_MS + 1));
        assert!(!canary_skip_applies(1_000, 121_000));
        // A clock that appears to move backwards is treated as fresh, not as a
        // permanently armed skip.
        assert!(canary_skip_applies(1_000, 999));
    }

    #[test]
    fn packed_points_roundtrip() {
        for point in [
            Point::new(0, 0),
            Point::new(-1920, 1080),
            Point::new(i32::MIN, i32::MAX),
        ] {
            assert_eq!(unpack_point(pack_point(point)), point);
        }
    }

    #[test]
    fn recovery_does_not_wait_for_a_wedged_clip_mutex() {
        use std::sync::mpsc;
        use std::time::Instant;

        let (shared, mut events) = crate::test_shared();
        shared.drag_active.store(true, Ordering::SeqCst);
        shared.drag_entered.store(true, Ordering::SeqCst);
        shared.clip.lock().drag = Some(Rect::new(0, 0, 4, 4));

        // Pretend the input thread is wedged in `DragOver` holding `clip`.
        // Before the fix, `recover_dead_hooks` called `drag::abort`, which
        // wanted this mutex and hung until the hook timeout — never reaching
        // `ClipCursor(NULL)` or `Fatal`.
        let guard = shared.clip.lock();

        let (done_tx, done_rx) = mpsc::channel();
        let worker = Arc::clone(&shared);
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            recover_dead_hooks(&worker);
            let _ = done_tx.send(started.elapsed());
        });

        let elapsed = done_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("recovery waited on the clip mutex held by a wedged input thread");
        handle.join().expect("recovery thread");
        drop(guard);

        assert!(
            elapsed < Duration::from_millis(100),
            "recovery took {elapsed:?}"
        );
        assert!(
            !shared.suppress.load(Ordering::SeqCst),
            "recovery left local input suppressed"
        );
        assert!(!shared.drag_active.load(Ordering::SeqCst));

        let mut drag_ended = false;
        let mut fatal = false;
        while let Ok(event) = events.try_recv() {
            match event {
                PlatformEvent::DragEnded { dropped } => {
                    assert!(!dropped, "recovery must not report a drop");
                    drag_ended = true;
                }
                PlatformEvent::Fatal(message) => {
                    assert_eq!(message, "input hooks stopped responding");
                    fatal = true;
                }
                _ => {}
            }
        }
        assert!(drag_ended, "recovery did not report DragEnded");
        assert!(fatal, "recovery did not report Fatal");
    }

    // -- manual desktop checks -------------------------------------------

    /// Drain events until a `Fatal` arrives (or the deadline expires).
    fn wait_for_fatal(
        events: &mut tokio::sync::mpsc::Receiver<PlatformEvent>,
        timeout: Duration,
    ) -> Option<String> {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            match events.try_recv() {
                Ok(PlatformEvent::Fatal(message)) => return Some(message),
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        None
    }

    #[test]
    #[ignore = "installs global hooks and drives the real desktop cursor"]
    fn hooks_liveness_reports_fatal_and_releases_capture() {
        use tandem_platform::Platform;

        // The hook thread is a process-wide singleton, so every check below
        // shares one platform instance; a second `start` would be refused.
        let Ok(platform) = crate::Win32Platform::start() else {
            eprintln!("skipping: the input thread could not start in this session");
            return;
        };

        // 0. Startup must not inherit a clip or a drag from a killed instance.
        assert!(
            platform.shared.clip.lock().effective().is_none(),
            "start must release a stale desktop clip"
        );
        assert!(
            !platform.shared.drag_active.load(Ordering::SeqCst),
            "start must not claim an active drag"
        );

        // 1. The canary must reach the live hook and leave the pointer alone.
        let before = platform.cursor_position();
        let seen = platform.shared.last_mouse_seen.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(30));
        let probe = crate::inject::send_canary(&platform.shared);
        assert!(
            probe.delivered,
            "SendInput refused the canary (error {})",
            probe.error
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            platform.shared.last_mouse_seen.load(Ordering::SeqCst) > seen,
            "the canary never reached the low-level mouse hook"
        );
        assert_eq!(
            platform.cursor_position(),
            before,
            "the canary displaced the local pointer"
        );

        // 2. Simulate the "hook removed, thread still pumping" state by running
        // the recovery the watchdog would run after six seconds of silence.
        let mut events = platform.take_events().expect("event receiver");
        let cursor_testable = crate::cursor_visible();
        if cursor_testable {
            platform.set_cursor_hidden(true).expect("hide cursor");
            std::thread::sleep(Duration::from_millis(150));
            assert!(!crate::cursor_visible(), "cursor did not hide");
        }

        let bounds = platform.virtual_bounds();
        let clip = Rect::new(bounds.center().x - 20, bounds.center().y - 20, 40, 40);
        platform.set_suppressed(true);
        platform.clip_cursor(Some(clip)).expect("clip cursor");

        recover_dead_hooks(&platform.shared);

        // The overlay hides through a posted message, so give the pump a frame.
        std::thread::sleep(Duration::from_millis(250));
        assert!(
            !platform.shared.suppress.load(Ordering::SeqCst),
            "recovery left local input suppressed"
        );
        assert!(
            platform.shared.clip.lock().effective().is_none(),
            "recovery left a recorded clip"
        );
        if cursor_testable {
            assert!(crate::cursor_visible(), "recovery left the cursor hidden");
        }
        assert_eq!(
            wait_for_fatal(&mut events, Duration::from_secs(2)).as_deref(),
            Some("input hooks stopped responding"),
            "the watchdog must report a fatal event to the daemon"
        );

        // 3. An unexpected end of the message loop must report the same way.
        //    `stop` is still false, so this is not a deliberate shutdown.
        let thread_id = platform.shared.hook_thread_id.load(Ordering::SeqCst);
        assert_ne!(thread_id, 0, "input thread id was never published");
        // SAFETY: the id belongs to the live input thread whose queue exists.
        let posted = unsafe { PostThreadMessageW(thread_id, WM_QUIT, 0, 0) };
        assert_ne!(posted, 0, "could not stop the input thread");
        assert_eq!(
            wait_for_fatal(&mut events, Duration::from_secs(2)).as_deref(),
            Some("input capture thread stopped unexpectedly"),
            "an unexpected message-loop exit must be fatal for the session"
        );
        assert!(
            !platform.shared.suppress.load(Ordering::SeqCst),
            "a dead input thread must not leave input suppressed"
        );
    }
}

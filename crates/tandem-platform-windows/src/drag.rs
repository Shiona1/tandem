//! Best-effort drag-and-drop bridge: a screen-edge OLE drop target and local
//! `WM_DROPFILES` delivery.
//!
//! The edge window is created and registered on the input thread: OLE requires
//! `OleInitialize` and `RegisterDragDrop` on the thread that owns the HWND, and
//! that thread already runs a message pump for raw input. OLE marshals
//! `IDropTarget` calls from Explorer's drag loop onto that thread, so every
//! callback stays short: `DragEnter` only marshals the source object and
//! enqueues a job; a dedicated `tandem-drag-io` thread performs the
//! cross-process `GetData` and sends one event when the file list is ready.
//! A hung network shell therefore delays the drop, never the input hooks.
//!
//! The COM interface is implemented with a hand-written `#[repr(C)]` vtable to
//! avoid pulling the full `windows` crate into the build.

use std::ffi::c_void;
use std::mem::zeroed;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

use tandem_core::geometry::{Edge, Point, Rect};
use tandem_platform::{PlatformError, PlatformEvent, Result};
use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{
    GlobalFree, HWND, LPARAM, LRESULT, POINT, POINTL, RECT, RPC_E_CHANGED_MODE, S_OK, WPARAM,
};
use windows_sys::Win32::System::Com::Marshal::CoMarshalInterThreadInterfaceInStream;
use windows_sys::Win32::System::Com::StructuredStorage::CoGetInterfaceAndReleaseStream;
use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows_sys::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, STGMEDIUM, TYMED_HGLOBAL};
use windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows_sys::Win32::System::Ole::{
    OleInitialize, OleUninitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop, CF_HDROP,
    DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
use windows_sys::Win32::UI::Shell::CFSTR_PREFERREDDROPEFFECT;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetAncestor, GetWindow, GetWindowRect,
    IsWindowVisible, KillTimer, PostMessageW, RegisterClassW, SendMessageTimeoutW, SetCursor,
    SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow, WindowFromPoint, GA_ROOT,
    GW_HWNDNEXT, HTCLIENT, HTTRANSPARENT, HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, SMTO_ABORTIFHUNG,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, WM_APP, WM_CLOSE, WM_DROPFILES, WM_ERASEBKGND,
    WM_MOUSEACTIVATE, WM_NCHITTEST, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::dropfiles;
use crate::util::{last_error, os_error_code, wide};
use crate::Shared;

/// Width of the drop strip at the configured screen edge, in pixels.
const EDGE_THICKNESS: u32 = 24;
/// Watchdog timer: if the OLE drag loop disappears we must not trap the cursor.
const TIMER_ID: usize = 1;
const WATCHDOG_MS: u32 = 500;
/// Configure the edge strip. `wparam` is an [`Edge`] code, 0 disables.
const WM_TANDEM_SET_EDGE: u32 = WM_APP + 41;
/// Unregister the drop target and hide the strip.
const WM_TANDEM_CLEAR_EDGE: u32 = WM_APP + 42;
/// Recompute the strip from the currently registered edge (display/taskbar
/// change). Re-read on the owning thread so a racing clear cannot resurrect a
/// revoked drop target.
const WM_TANDEM_REFRESH_EDGE: u32 = WM_APP + 43;
/// The path worker could not read a usable file list; end the drag on the
/// owning thread. `wparam` carries the drag generation.
const WM_TANDEM_DRAG_FAILED: u32 = WM_APP + 44;

/// The `IDropTarget` IID: `00000122-0000-0000-C000-000000000046`.
const IID_DROP_TARGET: u128 = 0x0000_0122_0000_0000_C000_0000_0000_0046;
/// The `IUnknown` IID: `00000000-0000-0000-C000-000000000046`.
const IID_UNKNOWN: u128 = 0x0000_0000_0000_0000_C000_0000_0000_0046;
/// The `IDataObject` IID: `0000010E-0000-0000-C000-000000000046`.
const IID_DATA_OBJECT: u128 = 0x0000_010E_0000_0000_C000_0000_0000_0046;
/// Depth of the path-extraction queue. Deeper would only delay teardown.
const WORKER_QUEUE: usize = 4;

/// A unit of work for the dedicated path-extraction thread.
enum Job {
    /// Read `CF_HDROP` and `Preferred DropEffect` from a marshalled source.
    Extract {
        generation: u64,
        edge: Edge,
        /// `IStream` from `CoMarshalInterThreadInterfaceInStream`; consumed
        /// by `CoGetInterfaceAndReleaseStream` in the worker.
        stream: *mut c_void,
    },
    /// Ask the worker to exit.
    Stop,
}

// SAFETY: `stream` is a marshalled COM reference that is only dereferenced by
// the worker that receives it in its own apartment.
unsafe impl Send for Job {}

static DRAG_SHARED: OnceLock<Arc<Shared>> = OnceLock::new();
static TARGET: OnceLock<usize> = OnceLock::new();
static OLE_INITIALIZED: AtomicBool = AtomicBool::new(false);
static JOBS: OnceLock<std::sync::mpsc::SyncSender<Job>> = OnceLock::new();
static WORKER_STARTED: AtomicBool = AtomicBool::new(false);
static WORKER_STOP: AtomicBool = AtomicBool::new(false);

type QueryInterfaceFn =
    unsafe extern "system" fn(*mut DropTarget, *const GUID, *mut *mut c_void) -> HRESULT;
type AddRefFn = unsafe extern "system" fn(*mut DropTarget) -> u32;
type ReleaseFn = unsafe extern "system" fn(*mut DropTarget) -> u32;
type DragEnterFn =
    unsafe extern "system" fn(*mut DropTarget, *mut c_void, u32, POINTL, *mut u32) -> HRESULT;
type DragOverFn = unsafe extern "system" fn(*mut DropTarget, u32, POINTL, *mut u32) -> HRESULT;
type DragLeaveFn = unsafe extern "system" fn(*mut DropTarget) -> HRESULT;
type DropFn =
    unsafe extern "system" fn(*mut DropTarget, *mut c_void, u32, POINTL, *mut u32) -> HRESULT;

/// `IDropTarget` vtable, in COM declaration order.
#[repr(C)]
struct IDropTargetVtbl {
    query_interface: QueryInterfaceFn,
    add_ref: AddRefFn,
    release: ReleaseFn,
    drag_enter: DragEnterFn,
    drag_over: DragOverFn,
    drag_leave: DragLeaveFn,
    drop: DropFn,
}

/// Our `IDropTarget` instance. The vtable pointer must stay first.
#[repr(C)]
struct DropTarget {
    vtbl: *const IDropTargetVtbl,
    refs: AtomicU32,
}

// SAFETY: the object is only reachable through COM and all mutable state is
// atomic; `Shared` is Send + Sync.
unsafe impl Send for DropTarget {}
// SAFETY: see above; methods take raw pointers but never alias Rust references.
unsafe impl Sync for DropTarget {}

static DROP_TARGET_VTBL: IDropTargetVtbl = IDropTargetVtbl {
    query_interface: drop_target_query_interface,
    add_ref: drop_target_add_ref,
    release: drop_target_release,
    drag_enter: drop_target_drag_enter,
    drag_over: drop_target_drag_over,
    drag_leave: drop_target_drag_leave,
    drop: drop_target_drop,
};

/// The `IDataObject` vtable prefix up to and including `GetData`.
///
/// COM guarantees this order; slots 0-2 are `IUnknown`, slot 3 is `GetData`.
#[repr(C)]
struct IDataObjectVtblPrefix {
    query_interface: *const c_void,
    add_ref: *const c_void,
    release: *const c_void,
    get_data: GetDataFn,
}

type GetDataFn =
    unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut STGMEDIUM) -> HRESULT;

/// Create the edge window and initialise OLE. Must run on the input thread.
///
/// Bridges failures are non-fatal: the caller reports a warning and normal
/// input, clipboard and explicit file sending keep working.
pub(crate) fn init(shared: Arc<Shared>) -> std::result::Result<(), String> {
    // SAFETY: the only argument is reserved and must be null.
    let hr = unsafe { OleInitialize(null()) };
    if hr < 0 {
        if hr == RPC_E_CHANGED_MODE {
            return Err(format!(
                "OLE is already initialised in another apartment (0x{hr:08X})"
            ));
        }
        return Err(format!("OleInitialize failed (0x{hr:08X})"));
    }
    OLE_INITIALIZED.store(true, Ordering::SeqCst);
    let _ = DRAG_SHARED.set(Arc::clone(&shared));

    let class_name = wide("TandemDragEdge");
    // SAFETY: returns the module handle of this executable; no preconditions.
    let instance = unsafe { GetModuleHandleW(null()) };
    // SAFETY: `WNDCLASSW` is plain data; all-zero is a valid starting point.
    let mut window_class: WNDCLASSW = unsafe { zeroed() };
    window_class.lpfnWndProc = Some(edge_wnd_proc);
    window_class.hInstance = instance;
    window_class.lpszClassName = class_name.as_ptr();
    // SAFETY: the class name buffer outlives the call; a duplicate class
    // registration fails harmlessly.
    unsafe {
        RegisterClassW(&window_class);
    }

    // SAFETY: creating a window on this thread; every pointer argument is null
    // or a buffer that outlives the call.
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
            null(),
        )
    };
    if window.is_null() {
        let error = last_error();
        shutdown();
        return Err(format!("edge window failed (Win32 error {error})"));
    }
    // Alpha 1/255 is imperceptible but keeps the strip hit-testable, which OLE
    // needs to find the drop target under the pointer.
    // SAFETY: window is a live HWND owned by this thread.
    unsafe {
        SetLayeredWindowAttributes(window, 0, 1, LWA_ALPHA);
    }
    shared.edge_hwnd.store(window as isize, Ordering::SeqCst);

    // The COM object lives for the whole process; RevokeDragDrop releases the
    // registration, and the one local reference intentionally leaks.
    let target = Box::into_raw(Box::new(DropTarget {
        vtbl: &DROP_TARGET_VTBL,
        refs: AtomicU32::new(1),
    }));
    let _ = TARGET.set(target as usize);
    if let Err(message) = start_worker() {
        shutdown();
        return Err(message);
    }
    Ok(())
}

/// Start the dedicated path-extraction thread once per process.
///
/// The worker owns COM (MTA) and is the only thread that calls
/// `IDataObject::GetData`, so a slow or hung network shell can delay the drop
/// but never the low-level input hooks.
fn start_worker() -> std::result::Result<(), String> {
    if WORKER_STARTED.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(WORKER_QUEUE);
    if JOBS.set(tx).is_err() {
        // Already started by a previous `init`; keep the existing worker.
        return Ok(());
    }
    if let Err(error) = std::thread::Builder::new()
        .name("tandem-drag-io".to_string())
        .spawn(move || worker_main(rx))
    {
        return Err(format!("drag worker thread failed ({error})"));
    }
    Ok(())
}

fn worker_main(jobs: std::sync::mpsc::Receiver<Job>) {
    // SAFETY: COM init for this thread; balanced below on every path. MTA is
    // fine: the marshalled proxy does the cross-apartment work for us.
    let hr = unsafe { CoInitializeEx(null(), COINIT_MULTITHREADED as u32) };
    let com_ready = hr >= 0;
    while !WORKER_STOP.load(Ordering::SeqCst) {
        let job = match jobs.recv_timeout(std::time::Duration::from_millis(200)) {
            Ok(job) => job,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match job {
            Job::Stop => break,
            Job::Extract {
                generation,
                edge,
                stream,
            } => {
                if !com_ready {
                    // SAFETY: we own the marshalled stream reference.
                    unsafe { release_com(stream) };
                    post_drag_failed(generation);
                    continue;
                }
                let guid = GUID::from_u128(IID_DATA_OBJECT);
                let mut object: *mut c_void = null_mut();
                // SAFETY: `stream` is a valid marshalled reference and
                // consumes it; `object` is a valid out-pointer.
                let hr = unsafe { CoGetInterfaceAndReleaseStream(stream, &guid, &mut object) };
                if hr < 0 || object.is_null() {
                    post_drag_failed(generation);
                    continue;
                }
                // SAFETY: `object` is a live IDataObject in this apartment.
                let paths = unsafe { read_paths(object) }.unwrap_or_default();
                // SAFETY: same live object.
                let preferred = unsafe { read_drop_effect(object) };
                // SAFETY: balances the reference produced by the unmarshal.
                unsafe { release_com(object) };
                deliver(generation, edge, paths, preferred);
            }
        }
    }
    if com_ready {
        // SAFETY: pairs with the successful CoInitializeEx above.
        unsafe { CoUninitialize() };
    }
}

/// Publish the extracted drag to the daemon, or end a drag we cannot bridge.
fn deliver(generation: u64, edge: Edge, paths: Vec<PathBuf>, preferred: Option<u32>) {
    let Some(shared) = DRAG_SHARED.get() else {
        return;
    };
    if !shared.drag_active.load(Ordering::SeqCst)
        || shared.drag_generation.load(Ordering::SeqCst) != generation
    {
        // A newer drag (or an ended one) already replaced this result.
        return;
    }
    shared.drag_effect.store(
        preferred.map(normalize_effect).unwrap_or(DROPEFFECT_COPY),
        Ordering::SeqCst,
    );
    tracing::info!(paths = paths.len(), ?edge, "drag files extracted from OLE");
    if paths.is_empty() {
        post_drag_failed(generation);
        return;
    }
    if shared
        .tx
        .try_send(PlatformEvent::DragEntered { paths, edge })
        .is_err()
    {
        post_drag_failed(generation);
    }
}

/// Ask the owning thread to end a drag the worker could not use. We must not
/// kill the window timer or touch the clip from here.
fn post_drag_failed(generation: u64) {
    let Some(shared) = DRAG_SHARED.get() else {
        return;
    };
    let hwnd = shared.edge_hwnd.load(Ordering::SeqCst) as HWND;
    if !hwnd.is_null() {
        // SAFETY: our edge window; the handler re-checks the generation.
        unsafe {
            PostMessageW(hwnd, WM_TANDEM_DRAG_FAILED, generation as WPARAM, 0);
        }
    }
}

/// Tear the drag bridge down. Must run on the input thread; idempotent.
pub(crate) fn shutdown() {
    WORKER_STOP.store(true, Ordering::SeqCst);
    if let Some(jobs) = JOBS.get() {
        // The worker may be inside a slow `GetData`; never block teardown.
        let _ = jobs.try_send(Job::Stop);
    }
    if let Some(shared) = DRAG_SHARED.get() {
        end_drag(shared, false);
        *shared.drag_strip.lock() = None;
        let hwnd = shared.edge_hwnd.swap(0, Ordering::SeqCst) as HWND;
        if !hwnd.is_null() {
            let registered = shared.drag_edge.swap(0, Ordering::SeqCst) != 0;
            if registered {
                // SAFETY: the HWND is ours and RevokeDragDrop is matched with
                // RegisterDragDrop from `configure`.
                unsafe {
                    RevokeDragDrop(hwnd);
                }
            }
            // SAFETY: the window belongs to this thread and is no longer shown.
            unsafe {
                KillTimer(hwnd, TIMER_ID);
                DestroyWindow(hwnd);
            }
        }
    }
    if OLE_INITIALIZED.swap(false, Ordering::SeqCst) {
        // SAFETY: balances the successful OleInitialize in `init`.
        unsafe {
            OleUninitialize();
        }
    }
}

/// Register the edge facing the peer. Safe to call from any thread.
pub(crate) fn set_edge(shared: &Shared, edge: Edge) -> Result<()> {
    let hwnd = shared.edge_hwnd.load(Ordering::SeqCst) as HWND;
    if hwnd.is_null() {
        return Err(PlatformError::Unavailable(
            "drag bridge is not available".to_string(),
        ));
    }
    send_edge(hwnd, WM_TANDEM_SET_EDGE, edge_code(edge) as usize)
}

/// Remove the drop target. Safe to call from any thread.
pub(crate) fn clear_edge(shared: &Shared) -> Result<()> {
    let hwnd = shared.edge_hwnd.load(Ordering::SeqCst) as HWND;
    if hwnd.is_null() {
        return Ok(());
    }
    send_edge(hwnd, WM_TANDEM_CLEAR_EDGE, 0)
}

/// Recompute the strip after a display-mode or taskbar change.
///
/// Safe to call from any thread. Posts [`WM_TANDEM_REFRESH_EDGE`] to the input
/// thread that owns the edge window; the handler re-reads the registered edge
/// there, so a `clear_edge` racing this call cannot re-register a dead target.
pub(crate) fn refresh(shared: &Shared) {
    let hwnd = shared.edge_hwnd.load(Ordering::SeqCst) as HWND;
    if hwnd.is_null() {
        return;
    }
    // SAFETY: hwnd is our live edge window; the message only re-reads atomics
    // and repositions the window on its owning thread.
    unsafe {
        PostMessageW(hwnd, WM_TANDEM_REFRESH_EDGE, 0, 0);
    }
}

fn send_edge(hwnd: HWND, message: u32, code: usize) -> Result<()> {
    let mut result: usize = 0;
    // SAFETY: hwnd is our live edge window. SendMessageTimeoutW runs the
    // window procedure on the owning (input) thread and gives up after two
    // seconds instead of hanging a daemon thread forever.
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            message,
            code as WPARAM,
            0,
            SMTO_ABORTIFHUNG,
            2000,
            &mut result,
        )
    };
    if ok == 0 {
        return Err(PlatformError::Os {
            operation: "SendMessageTimeoutW(drag edge)",
            message: format!("Win32 error {}", last_error()),
        });
    }
    if result == 0 {
        Ok(())
    } else {
        Err(PlatformError::Os {
            operation: "RegisterDragDrop",
            message: format!("code {result:#x}"),
        })
    }
}

fn edge_code(edge: Edge) -> u8 {
    match edge {
        Edge::Left => 1,
        Edge::Right => 2,
        Edge::Top => 3,
        Edge::Bottom => 4,
    }
}

fn edge_from_code(code: u8) -> Option<Edge> {
    match code {
        1 => Some(Edge::Left),
        2 => Some(Edge::Right),
        3 => Some(Edge::Top),
        4 => Some(Edge::Bottom),
        _ => None,
    }
}

/// Strip occupied by the drop target for `edge`.
///
/// Pure geometry so it can be unit-tested; always inside `bounds`.
pub(crate) fn edge_rect(bounds: Rect, edge: Edge, thickness: u32) -> Rect {
    if !bounds.is_non_empty() || thickness == 0 {
        return Rect::default();
    }
    let thickness = thickness.min(bounds.width.min(bounds.height));
    if thickness == 0 {
        return Rect::default();
    }
    match edge {
        Edge::Left => Rect::new(bounds.left(), bounds.top(), thickness, bounds.height),
        Edge::Right => Rect::new(
            bounds.right().saturating_sub(thickness as i32),
            bounds.top(),
            thickness,
            bounds.height,
        ),
        Edge::Top => Rect::new(bounds.left(), bounds.top(), bounds.width, thickness),
        Edge::Bottom => Rect::new(
            bounds.left(),
            bounds.bottom().saturating_sub(thickness as i32),
            bounds.width,
            thickness,
        ),
    }
}

unsafe extern "system" fn edge_wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_TANDEM_SET_EDGE => unsafe { configure_edge(hwnd, wparam as u8) },
        WM_TANDEM_CLEAR_EDGE => {
            unsafe { disable_edge(hwnd) };
            0
        }
        WM_TANDEM_REFRESH_EDGE => {
            // Re-read the registration on the owning thread. A `clear_edge`
            // that landed between the post and this pump must win, so a zero
            // code is a no-op rather than a re-registration.
            let code = DRAG_SHARED
                .get()
                .map(|shared| shared.drag_edge.load(Ordering::SeqCst))
                .unwrap_or(0);
            if code == 0 {
                0
            } else {
                unsafe { configure_edge(hwnd, code) }
            }
        }
        WM_TANDEM_DRAG_FAILED => {
            // The path worker could not read a usable file list. End the drag
            // on the owning thread; a stale generation is ignored.
            if let Some(shared) = DRAG_SHARED.get() {
                if shared.drag_active.load(Ordering::SeqCst)
                    && shared.drag_generation.load(Ordering::SeqCst) == wparam as u64
                {
                    end_drag(shared, false);
                }
            }
            0
        }
        WM_TIMER if wparam == TIMER_ID => {
            // The source may lose the drag loop without calling Drop or
            // DragLeave (for example when Explorer crashes mid-drag). Release
            // the clip as soon as no mouse button is held.
            if let Some(shared) = DRAG_SHARED.get() {
                if shared.drag_active.load(Ordering::Relaxed) && !mouse_button_down() {
                    end_drag(shared, false);
                }
            }
            0
        }
        WM_CLOSE => {
            // SAFETY: hwnd is ours.
            unsafe {
                DestroyWindow(hwnd);
            }
            0
        }
        // Let normal clicks through: the strip must not create a dead band at
        // the screen edge. OLE finds drop targets with `WindowFromPoint`, which
        // honours `WM_NCHITTEST`: an unconditional `HTTRANSPARENT` made the
        // strip invisible to the drag loop, so no drag ever reached DragEnter.
        // While a mouse button is held (i.e. a drag is in progress) the strip is
        // hit-testable; with no button down it stays click-through.
        WM_NCHITTEST => {
            if mouse_button_down() {
                HTCLIENT as LRESULT
            } else {
                HTTRANSPARENT as LRESULT
            }
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => 1,
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

unsafe fn configure_edge(hwnd: HWND, code: u8) -> LRESULT {
    let Some(shared) = DRAG_SHARED.get() else {
        return 2;
    };
    let Some(target) = TARGET.get().copied() else {
        return 2;
    };
    let Some(edge) = edge_from_code(code) else {
        unsafe { disable_edge(hwnd) };
        return 0;
    };

    end_drag(shared, false);
    *shared.drag_strip.lock() = None;
    // Always revoke first; RevokeDragDrop on an unregistered window fails
    // harmlessly and this makes reconfiguration idempotent.
    // SAFETY: hwnd is our edge window.
    unsafe {
        RevokeDragDrop(hwnd);
    }
    // SAFETY: `target` is the leaked DropTarget allocation; RegisterDragDrop
    // requires an STA thread with OLE initialised, which is this thread.
    let hr = unsafe { RegisterDragDrop(hwnd, target as *mut c_void) };
    if hr < 0 {
        shared.drag_edge.store(0, Ordering::SeqCst);
        // SAFETY: hide the strip; it must not be registered when unavailable.
        unsafe {
            ShowWindow(hwnd, SW_HIDE);
        }
        return (hr as u32 as usize) as LRESULT;
    }

    let strip = edge_rect(crate::display::edge_bounds(edge), edge, EDGE_THICKNESS);
    if !strip.is_non_empty() {
        // SAFETY: undo the registration we just made.
        unsafe {
            RevokeDragDrop(hwnd);
            ShowWindow(hwnd, SW_HIDE);
        }
        shared.drag_edge.store(0, Ordering::SeqCst);
        return 2;
    }
    // SAFETY: valid window and rectangle; SWP_NOACTIVATE keeps focus where it
    // is and the strip never activates.
    let ok = unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            strip.x,
            strip.y,
            strip.width as i32,
            strip.height as i32,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
    };
    if ok == 0 {
        let error = last_error();
        // SAFETY: undo the registration on failure.
        unsafe {
            RevokeDragDrop(hwnd);
            ShowWindow(hwnd, SW_HIDE);
        }
        shared.drag_edge.store(0, Ordering::SeqCst);
        return error as LRESULT;
    }
    *shared.drag_strip.lock() = Some(strip);
    shared.drag_edge.store(code, Ordering::SeqCst);
    0
}

unsafe fn disable_edge(hwnd: HWND) {
    if let Some(shared) = DRAG_SHARED.get() {
        end_drag(shared, false);
        *shared.drag_strip.lock() = None;
        if shared.drag_edge.swap(0, Ordering::SeqCst) != 0 {
            // SAFETY: matched with RegisterDragDrop in `configure_edge`.
            unsafe {
                RevokeDragDrop(hwnd);
            }
        }
    }
    // SAFETY: hwnd is our edge window.
    unsafe {
        KillTimer(hwnd, TIMER_ID);
        ShowWindow(hwnd, SW_HIDE);
    }
}

fn mouse_button_down() -> bool {
    // SAFETY: GetAsyncKeyState has no preconditions; the high bit means "down".
    unsafe {
        ((GetAsyncKeyState(VK_LBUTTON as i32) as u16) & 0x8000) != 0
            || ((GetAsyncKeyState(VK_RBUTTON as i32) as u16) & 0x8000) != 0
    }
}

/// Kill the drag watchdog timer, if the edge window exists.
///
/// `KillTimer` only clears the timer; it never waits for a `WM_TIMER` already
/// in the queue, so it is safe on the recovery path.
fn kill_watchdog_timer(shared: &Shared) {
    let hwnd = shared.edge_hwnd.load(Ordering::SeqCst) as HWND;
    if !hwnd.is_null() {
        // SAFETY: killing a timer that may not exist is harmless.
        unsafe {
            KillTimer(hwnd, TIMER_ID);
        }
    }
}

/// Release the drag-owned cursor clip and clear drag state. Returns whether a
/// drag was active so callers can decide the drop effect.
fn end_drag(shared: &Shared, dropped: bool) -> bool {
    let was_active = shared.drag_active.swap(false, Ordering::SeqCst);
    shared.drag_entered.store(false, Ordering::SeqCst);
    if !was_active {
        return false;
    }
    kill_watchdog_timer(shared);
    // Only the drag clip is cleared. A capture clip owned by the daemon
    // survives, so ending a drag can never release a live capture.
    crate::set_drag_clip(shared, None);
    let _ = shared.tx.try_send(PlatformEvent::DragEnded { dropped });
    true
}

/// Clear drag state without touching the clip lock.
///
/// Atomics, `KillTimer` and one bounded-channel send only. Used by the hook
/// liveness watchdog: the input thread may be wedged while holding the clip
/// mutex (it takes it from `DragOver`), and recovery must still reach
/// `ClipCursor(NULL)` and `Fatal`. The caller releases the desktop clip
/// separately; `ClipCursor` needs no lock.
pub(crate) fn abort_no_clip(shared: &Shared) {
    let was_active = shared.drag_active.swap(false, Ordering::SeqCst);
    shared.drag_entered.store(false, Ordering::SeqCst);
    if was_active {
        kill_watchdog_timer(shared);
        let _ = shared
            .tx
            .try_send(PlatformEvent::DragEnded { dropped: false });
    }
}

/// Cancel an active drag without tearing down OLE, waiting on the clip lock or
/// the input thread.
///
/// The OLE registration is left for [`shutdown`] on the input thread. The clip
/// state is taken with `try_lock`: if the input thread currently holds it, that
/// thread's own `DragOver` sees `drag_active == false` after the swap and clears
/// the strip. `Platform::cancel_drag` follows up with its own cleanup, so the
/// drag clip is never leaked by a lost race.
pub(crate) fn abort(shared: &Shared) {
    abort_no_clip(shared);
    // Only the drag clip is released; a capture clip stays with the daemon.
    if let Some(mut clips) = shared.clip.try_lock() {
        clips.drag = None;
        let effective = clips.effective();
        drop(clips);
        let _ = crate::apply_effective_clip(effective);
    }
}

fn clip_to_strip(shared: &Shared) {
    // The strip is cached when the edge is configured so `DragOver` does not
    // enumerate monitors at pointer rate. Fall back to computing it if a drag
    // starts before the cache is written, or if the cache was cleared by a
    // racing reconfiguration.
    let cached = *shared.drag_strip.lock();
    let strip = match cached {
        Some(strip) => strip,
        None => {
            let Some(edge) = edge_from_code(shared.drag_edge.load(Ordering::SeqCst)) else {
                return;
            };
            edge_rect(crate::display::edge_bounds(edge), edge, EDGE_THICKNESS)
        }
    };
    if !strip.is_non_empty() {
        return;
    }
    // A capture clip has priority inside the shared clip state.
    crate::set_drag_clip(shared, Some(strip));
}

fn set_effect(effect: *mut u32, value: u32) {
    if !effect.is_null() {
        // SAFETY: OLE passes a valid in/out pointer for the duration of the
        // callback.
        unsafe {
            *effect = value;
        }
    }
}

unsafe extern "system" fn drop_target_query_interface(
    target: *mut DropTarget,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return 0x8000_4003u32 as HRESULT; // E_POINTER
    }
    // SAFETY: OLE passes a valid GUID pointer for the call.
    let iid = unsafe { &*iid };
    let wanted = guid_matches(iid, IID_DROP_TARGET) || guid_matches(iid, IID_UNKNOWN);
    // SAFETY: `out` is a valid out-pointer.
    unsafe {
        if wanted {
            *out = target as *mut c_void;
            drop_target_add_ref(target);
            S_OK
        } else {
            *out = null_mut();
            0x8000_4002u32 as HRESULT // E_NOINTERFACE
        }
    }
}

fn guid_matches(guid: &GUID, value: u128) -> bool {
    let expected = GUID::from_u128(value);
    guid.data1 == expected.data1
        && guid.data2 == expected.data2
        && guid.data3 == expected.data3
        && guid.data4 == expected.data4
}

unsafe extern "system" fn drop_target_add_ref(target: *mut DropTarget) -> u32 {
    if target.is_null() {
        return 0;
    }
    // SAFETY: `target` is our live COM object.
    unsafe { (*target).refs.fetch_add(1, Ordering::SeqCst) + 1 }
}

unsafe extern "system" fn drop_target_release(target: *mut DropTarget) -> u32 {
    if target.is_null() {
        return 0;
    }
    // SAFETY: `target` is our live COM object. The object is intentionally
    // leaked for the process lifetime, so a zero count is not freed here.
    let previous = unsafe { (*target).refs.fetch_sub(1, Ordering::SeqCst) };
    previous.saturating_sub(1)
}

unsafe extern "system" fn drop_target_drag_enter(
    _target: *mut DropTarget,
    data: *mut c_void,
    _key_state: u32,
    _point: POINTL,
    effect: *mut u32,
) -> HRESULT {
    set_effect(effect, DROPEFFECT_NONE);
    let Some(shared) = DRAG_SHARED.get() else {
        return 0x8000_FFFFu32 as HRESULT; // E_UNEXPECTED
    };
    if data.is_null() {
        return S_OK;
    }
    // Never invent an edge: with no registration (`drag_edge == 0`) the drag
    // is simply not bridged.
    let Some(edge) = edge_from_code(shared.drag_edge.load(Ordering::SeqCst)) else {
        return S_OK;
    };
    tracing::info!(edge = ?edge, "drag entered the peer edge");
    let Some(jobs) = JOBS.get() else {
        return S_OK;
    };

    // A new drag always starts clean, even if the previous one was interrupted.
    end_drag(shared, false);
    let generation = shared.drag_generation.fetch_add(1, Ordering::SeqCst) + 1;

    // Marshal the source into the worker apartment. This is the only COM call
    // left on the UI thread; it does not fetch the data, so a hung network
    // shell cannot stall the hook thread here. `GetData` (CF_HDROP and the
    // Preferred DropEffect) runs on the worker.
    let guid = GUID::from_u128(IID_DATA_OBJECT);
    let mut stream: *mut c_void = null_mut();
    // SAFETY: `data` is the live source object for this callback and `stream`
    // is a valid out-pointer; COM creates a marshalled reference we own.
    let hr = unsafe { CoMarshalInterThreadInterfaceInStream(&guid, data, &mut stream) };
    if hr < 0 || stream.is_null() {
        return S_OK;
    }
    if jobs
        .try_send(Job::Extract {
            generation,
            edge,
            stream,
        })
        .is_err()
    {
        // SAFETY: nobody will consume the marshalled stream; release it.
        unsafe { release_com(stream) };
        return S_OK;
    }

    shared.drag_active.store(true, Ordering::SeqCst);
    shared.drag_entered.store(true, Ordering::SeqCst);
    shared.drag_effect.store(DROPEFFECT_COPY, Ordering::SeqCst);
    clip_to_strip(shared);
    let hwnd = shared.edge_hwnd.load(Ordering::SeqCst) as HWND;
    if !hwnd.is_null() {
        // SAFETY: our edge window; the watchdog and Drop/DragLeave all kill
        // this timer and release the clip.
        unsafe {
            SetTimer(hwnd, TIMER_ID, WATCHDOG_MS, None);
            SetCursor(null_mut());
        }
    }
    // Accept immediately; a source that asked for MOVE is answered on the
    // first DragOver, once the worker has read its Preferred DropEffect.
    set_effect(effect, DROPEFFECT_COPY);
    S_OK
}

unsafe extern "system" fn drop_target_drag_over(
    _target: *mut DropTarget,
    _key_state: u32,
    _point: POINTL,
    effect: *mut u32,
) -> HRESULT {
    let Some(shared) = DRAG_SHARED.get() else {
        set_effect(effect, DROPEFFECT_NONE);
        return S_OK;
    };
    // Refuse a drag we never handed to the daemon: advertising a drop for
    // `drag_active` without a queued `DragEnter` would strand the pointer.
    if !shared.drag_active.load(Ordering::SeqCst) || !shared.drag_entered.load(Ordering::SeqCst) {
        set_effect(effect, DROPEFFECT_NONE);
        return S_OK;
    }
    // Defend against the source resetting the clip between drag messages.
    clip_to_strip(shared);
    // `cancel_drag` runs on another thread and can swap `drag_active` between
    // the check above and the clip. Never leave the pointer confined for a
    // drag that ended in that window.
    if !shared.drag_active.load(Ordering::SeqCst) || !shared.drag_entered.load(Ordering::SeqCst) {
        // Clears only the drag owner; a live capture clip is re-applied rather
        // than released by `ClipState::effective`.
        crate::set_drag_clip(shared, None);
        set_effect(effect, DROPEFFECT_NONE);
        return S_OK;
    }
    set_effect(effect, shared.drag_effect.load(Ordering::SeqCst));
    S_OK
}

unsafe extern "system" fn drop_target_drag_leave(_target: *mut DropTarget) -> HRESULT {
    if let Some(shared) = DRAG_SHARED.get() {
        let was_active = shared.drag_active.load(Ordering::SeqCst);
        end_drag(shared, false);
        if was_active {
            tracing::info!("drag left the edge without a drop");
        }
    }
    S_OK
}

unsafe extern "system" fn drop_target_drop(
    _target: *mut DropTarget,
    _data: *mut c_void,
    _key_state: u32,
    _point: POINTL,
    effect: *mut u32,
) -> HRESULT {
    let (dropped, preferred) = match DRAG_SHARED.get() {
        Some(shared) => {
            let preferred = shared.drag_effect.load(Ordering::SeqCst);
            (end_drag(shared, true), preferred)
        }
        None => (false, DROPEFFECT_COPY),
    };
    tracing::info!(dropped, "drag dropped on the peer edge");
    // Echo the effect the source asked for (COPY unless it requested MOVE).
    set_effect(effect, if dropped { preferred } else { DROPEFFECT_NONE });
    S_OK
}

/// Read the CF_HDROP file list from an OLE data object.
///
/// `SAFETY`: `data` must be a live `IDataObject` in the calling apartment.
unsafe fn read_paths(data: *mut c_void) -> Option<Vec<PathBuf>> {
    let format = FORMATETC {
        cfFormat: CF_HDROP,
        ptd: null_mut(),
        dwAspect: DVASPECT_CONTENT,
        lindex: -1,
        tymed: TYMED_HGLOBAL as u32,
    };
    // SAFETY: `data` is a live IDataObject; the helper validates the vtable.
    let get_data = unsafe { get_data_fn(data) }?;
    let mut medium: STGMEDIUM = unsafe { zeroed() };
    // SAFETY: valid object, format and out-pointer; the source renders the data.
    let hr = unsafe { get_data(data, &format, &mut medium) };
    if hr < 0 {
        return None;
    }
    // SAFETY: a successful GetData leaves an owned STGMEDIUM in `medium`.
    let paths = unsafe { paths_from_medium(&medium) };
    // SAFETY: GetData succeeded, so the medium holds a reference we own.
    unsafe {
        ReleaseStgMedium(&mut medium);
    }
    paths
}

/// Read `Preferred DropEffect` (a DWORD) from an OLE data object.
///
/// `SAFETY`: `data` must be a live `IDataObject` in the calling apartment.
unsafe fn read_drop_effect(data: *mut c_void) -> Option<u32> {
    // SAFETY: registering a clipboard format only reads; it is thread-safe.
    let format = unsafe { RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) };
    if format == 0 || format > u16::MAX as u32 {
        return None;
    }
    let formatetc = FORMATETC {
        cfFormat: format as u16,
        ptd: null_mut(),
        dwAspect: DVASPECT_CONTENT,
        lindex: -1,
        tymed: TYMED_HGLOBAL as u32,
    };
    // SAFETY: `data` is a live IDataObject; the helper validates the vtable.
    let get_data = unsafe { get_data_fn(data) }?;
    let mut medium: STGMEDIUM = unsafe { zeroed() };
    // SAFETY: valid object, format and out-pointer; the source renders the data.
    let hr = unsafe { get_data(data, &formatetc, &mut medium) };
    if hr < 0 {
        return None;
    }
    // SAFETY: a successful GetData leaves an owned STGMEDIUM in `medium`.
    let effect = unsafe { dword_from_medium(&medium) };
    // SAFETY: GetData succeeded, so the medium holds a reference we own.
    unsafe {
        ReleaseStgMedium(&mut medium);
    }
    effect
}

/// Map a source `Preferred DropEffect` to the one we echo back.
///
/// Anything outside COPY/MOVE (including 0 or a foreign bit pattern) is COPY.
fn normalize_effect(value: u32) -> u32 {
    if value & DROPEFFECT_MOVE != 0 {
        DROPEFFECT_MOVE
    } else {
        DROPEFFECT_COPY
    }
}

/// `GetData` is vtable slot 3 of `IDataObject` (after `IUnknown`).
///
/// `SAFETY`: `data` must point to a live COM object whose first field is a
/// non-null vtable pointer.
unsafe fn get_data_fn(data: *mut c_void) -> Option<GetDataFn> {
    if data.is_null() {
        return None;
    }
    // SAFETY: the first field of a COM object is its vtable pointer.
    let vtable = unsafe { *(data as *const *const IDataObjectVtblPrefix) };
    if vtable.is_null() {
        return None;
    }
    // SAFETY: `get_data` is the third slot of IDataObject.
    Some(unsafe { (*vtable).get_data })
}

/// `SAFETY`: `object` must be a live COM interface pointer we own a reference to.
unsafe fn release_com(object: *mut c_void) {
    if object.is_null() {
        return;
    }
    // SAFETY: a COM interface pointer starts with a vtable pointer.
    let vtable = unsafe { *(object as *const *const c_void) };
    if vtable.is_null() {
        return;
    }
    // SAFETY: slot 2 of `IUnknown` is `Release` with this exact signature.
    let release: unsafe extern "system" fn(*mut c_void) -> u32 =
        unsafe { std::mem::transmute(*(vtable as *const *const c_void).add(2)) };
    // SAFETY: releases the reference we own; the object stays alive if OLE
    // still holds other references.
    unsafe {
        release(object);
    }
}

/// `SAFETY`: `medium` must be a successfully rendered `STGMEDIUM`.
unsafe fn dword_from_medium(medium: &STGMEDIUM) -> Option<u32> {
    if medium.tymed != TYMED_HGLOBAL as u32 {
        return None;
    }
    // SAFETY: TYMED_HGLOBAL means the union holds an HGLOBAL.
    let handle = unsafe { medium.u.hGlobal };
    if handle.is_null() {
        return None;
    }
    // SAFETY: a live HGLOBAL; size is checked before the read.
    let size = unsafe { GlobalSize(handle) };
    if size < std::mem::size_of::<u32>() {
        return None;
    }
    // SAFETY: same live HGLOBAL, at least a DWORD long.
    let pointer = unsafe { GlobalLock(handle) } as *const u32;
    if pointer.is_null() {
        return None;
    }
    // SAFETY: at least 4 readable bytes from a locked block.
    let value = unsafe { std::ptr::read_unaligned(pointer) };
    // SAFETY: pairs with the successful GlobalLock above.
    unsafe {
        GlobalUnlock(handle);
    }
    Some(value)
}

/// `SAFETY`: `medium` must be a successfully rendered `STGMEDIUM`.
unsafe fn paths_from_medium(medium: &STGMEDIUM) -> Option<Vec<PathBuf>> {
    if medium.tymed != TYMED_HGLOBAL as u32 {
        return None;
    }
    // SAFETY: TYMED_HGLOBAL means the union holds an HGLOBAL/HDROP.
    let hdrop = unsafe { medium.u.hGlobal };
    dropfiles::query_hdrop(hdrop).map(|paths| paths.into_iter().map(PathBuf::from).collect())
}

/// Deliver files to the window under `point` as a local `WM_DROPFILES`.
///
/// Best-effort: applications that only implement OLE drop targets ignore it.
pub(crate) fn drop_files_at(shared: &Shared, point: Point, paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() {
        return Err(PlatformError::Os {
            operation: "drop files",
            message: "no paths to drop".to_string(),
        });
    }
    for path in paths {
        if !path.is_absolute() {
            return Err(PlatformError::Os {
                operation: "drop files",
                message: format!("path is not absolute: {}", path.display()),
            });
        }
    }
    let names: Vec<String> = paths
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    // Hide the overlay first; WindowFromPoint must not return our own card.
    let _ = crate::dropoverlay::hide(shared);
    let hwnd = window_at_point(shared, point);
    if hwnd.is_null() {
        return Err(PlatformError::Os {
            operation: "WindowFromPoint",
            message: format!("no window under {},{}", point.x, point.y),
        });
    }
    // WM_DROPFILES is a top-level protocol: controls such as Notepad's edit
    // only forward drops handled by their frame window.
    let hwnd = root_window(hwnd);
    if is_own_window(shared, hwnd) {
        return Err(PlatformError::Os {
            operation: "WindowFromPoint",
            message: "drop point is covered by a Tandem window".to_string(),
        });
    }
    post_files_to(hwnd, &names)
}

/// Climb to the top-level window that owns `hwnd`.
fn root_window(hwnd: HWND) -> HWND {
    // SAFETY: GetAncestor only walks the window hierarchy of a live window.
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    if root.is_null() {
        hwnd
    } else {
        root
    }
}

/// Pack `paths` and post `WM_DROPFILES` to `hwnd`.
pub(crate) fn post_files_to(hwnd: HWND, paths: &[String]) -> Result<()> {
    let packed = dropfiles::pack(paths).map_err(|error| PlatformError::Os {
        operation: "drop files",
        message: error.as_str().to_string(),
    })?;
    post_drop_files(hwnd, &packed)
}

fn post_drop_files(hwnd: HWND, packed: &[u8]) -> Result<()> {
    let hdrop =
        dropfiles::alloc_global(packed).map_err(|code| os_error_code("GlobalAlloc", code))?;
    // SAFETY: hdrop is a valid global block. PostMessageW transfers ownership
    // to the target window, which must call DragFinish; we never touch it again
    // after a successful post.
    let posted = unsafe { PostMessageW(hwnd, WM_DROPFILES, hdrop as WPARAM, 0) };
    if posted == 0 {
        let code = last_error();
        // SAFETY: the message was not queued, so ownership never transferred.
        unsafe {
            GlobalFree(hdrop);
        }
        return Err(os_error_code("PostMessageW(WM_DROPFILES)", code));
    }
    Ok(())
}

/// Topmost window under `point`, skipping Tandem's own windows.
fn window_at_point(shared: &Shared, point: Point) -> HWND {
    // SAFETY: WindowFromPoint takes a POINT by value and only reads the desktop.
    let mut current = unsafe {
        WindowFromPoint(POINT {
            x: point.x,
            y: point.y,
        })
    };
    for _ in 0..8 {
        if current.is_null() {
            return null_mut();
        }
        if !is_own_window(shared, current) {
            return current;
        }
        // SAFETY: `current` is a live window; GetWindow/GetWindowRect only read.
        let next = unsafe { GetWindow(current, GW_HWNDNEXT) };
        if next.is_null() {
            return null_mut();
        }
        // SAFETY: `next` is a live window; geometry queries only read.
        let mut rect: RECT = unsafe { zeroed() };
        // SAFETY: same live window handle.
        let visible = unsafe { IsWindowVisible(next) } != 0;
        // SAFETY: `rect` is a valid out-pointer for a live window.
        let got_rect = unsafe { GetWindowRect(next, &mut rect) } != 0;
        let covers = got_rect
            && point.x >= rect.left
            && point.x < rect.right
            && point.y >= rect.top
            && point.y < rect.bottom;
        current = next;
        if visible && covers {
            return current;
        }
    }
    if is_own_window(shared, current) {
        null_mut()
    } else {
        current
    }
}

fn is_own_window(shared: &Shared, hwnd: HWND) -> bool {
    let value = hwnd as isize;
    let slots = [
        &shared.edge_hwnd,
        &shared.drop_hwnd,
        &shared.overlay_hwnd,
        &shared.clip_hwnd,
    ];
    slots
        .iter()
        .any(|slot| slot.load(Ordering::SeqCst) == value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{DragFinish, DragQueryFileW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, PostQuitMessage, RegisterClassW, TranslateMessage, MSG,
        WM_DESTROY,
    };

    static RECEIVED: parking_lot::Mutex<Option<Vec<String>>> = parking_lot::Mutex::new(None);

    #[test]
    fn edge_rect_covers_only_the_configured_edge() {
        let bounds = Rect::new(-100, -50, 1000, 800);
        for (edge, expected) in [
            (Edge::Left, Rect::new(-100, -50, 8, 800)),
            (Edge::Right, Rect::new(892, -50, 8, 800)),
            (Edge::Top, Rect::new(-100, -50, 1000, 8)),
            (Edge::Bottom, Rect::new(-100, 742, 1000, 8)),
        ] {
            assert_eq!(edge_rect(bounds, edge, 8), expected, "{edge:?}");
        }
        assert_eq!(edge_rect(Rect::default(), Edge::Left, 8), Rect::default());
        assert_eq!(edge_rect(bounds, Edge::Left, 0), Rect::default());
        // Never thicker than the screen itself.
        assert_eq!(edge_rect(Rect::new(0, 0, 4, 4), Edge::Left, 99).width, 4);
    }

    #[test]
    fn edge_codes_roundtrip() {
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            assert_eq!(edge_from_code(edge_code(edge)), Some(edge));
        }
        assert_eq!(edge_from_code(0), None);
        assert_eq!(edge_from_code(5), None);
    }

    unsafe extern "system" fn test_wnd_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match message {
            WM_DROPFILES => {
                let hdrop = wparam as windows_sys::Win32::UI::Shell::HDROP;
                // SAFETY: wparam is the HDROP posted by `post_files_to`.
                let count = unsafe { DragQueryFileW(hdrop, u32::MAX, null_mut(), 0) };
                let mut paths = Vec::new();
                for index in 0..count {
                    // SAFETY: same valid handle; null buffer asks for length.
                    let length = unsafe { DragQueryFileW(hdrop, index, null_mut(), 0) };
                    let mut buffer = vec![0u16; length as usize + 1];
                    // SAFETY: the buffer is length + 1 units.
                    let copied = unsafe {
                        DragQueryFileW(hdrop, index, buffer.as_mut_ptr(), buffer.len() as u32)
                    };
                    if copied > 0 {
                        paths.push(String::from_utf16_lossy(&buffer[..copied as usize]));
                    }
                }
                // SAFETY: the receiving window owns the HDROP.
                unsafe {
                    DragFinish(hdrop);
                }
                *RECEIVED.lock() = Some(paths);
                // SAFETY: ends the test thread's message loop.
                unsafe {
                    PostQuitMessage(0);
                }
                0
            }
            WM_DESTROY => {
                // SAFETY: ends the test thread's message loop.
                unsafe {
                    PostQuitMessage(0);
                }
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
        }
    }

    #[test]
    fn preferred_effect_maps_to_copy_or_move() {
        assert_eq!(normalize_effect(0), DROPEFFECT_COPY);
        assert_eq!(normalize_effect(DROPEFFECT_COPY), DROPEFFECT_COPY);
        assert_eq!(normalize_effect(DROPEFFECT_MOVE), DROPEFFECT_MOVE);
        // A foreign or nonsensical value must never turn into MOVE.
        assert_eq!(normalize_effect(0x8000_0000), DROPEFFECT_COPY);
        assert_eq!(normalize_effect(DROPEFFECT_COPY | 0x100), DROPEFFECT_COPY);
    }

    #[test]
    fn wm_dropfiles_reaches_a_target_window() {
        *RECEIVED.lock() = None;
        let (ready_tx, ready_rx) = mpsc::channel::<isize>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let class_name = wide("TandemDropTestWindow");
            // SAFETY: returns this executable's module handle.
            let instance = unsafe { GetModuleHandleW(null()) };
            let mut window_class: WNDCLASSW = unsafe { zeroed() };
            window_class.lpfnWndProc = Some(test_wnd_proc);
            window_class.hInstance = instance;
            window_class.lpszClassName = class_name.as_ptr();
            // SAFETY: the class name buffer lives for the call.
            let atom = unsafe { RegisterClassW(&window_class) };
            if atom == 0 {
                let _ = ready_tx.send(0);
                return;
            }
            // SAFETY: a hidden popup window; only posted messages are used.
            let window = unsafe {
                CreateWindowExW(
                    0,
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
            .expect("test window thread did not start");
        assert_ne!(raw, 0, "could not create the test window");
        let hwnd = raw as HWND;

        let paths = vec![
            "C:\\tandem test\\one.txt".to_string(),
            "C:\\tandem test\\файл 2.txt".to_string(),
        ];
        post_files_to(hwnd, &paths).expect("post WM_DROPFILES");
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("test window did not receive WM_DROPFILES");
        thread.join().expect("join test window thread");

        let received = RECEIVED.lock().clone().expect("no paths received");
        assert_eq!(received, paths);
    }
}

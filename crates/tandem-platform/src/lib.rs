//! Platform abstraction for Tandem.
//!
//! The daemon only talks to this trait. Windows provides a real implementation
//! in `tandem-platform-windows`; tests use [`MockPlatform`], which is fully
//! deterministic and needs no desktop session.

#![deny(unsafe_code)]
#![warn(missing_docs)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use tandem_core::clipboard::ClipboardSnapshot;
use tandem_core::geometry::{DisplayInfo, Edge, Point, Rect};
use tandem_proto::input::{InputEvent, MouseButton};
use tokio::sync::mpsc::{channel, Receiver, Sender};

pub mod mock;

/// Errors returned by a platform backend.
#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    /// The operating system rejected an operation.
    #[error("{operation} failed: {message}")]
    Os {
        /// Operation that failed.
        operation: &'static str,
        /// Human-readable details.
        message: String,
    },

    /// The platform backend has not been started or has shut down.
    #[error("platform backend is not available: {0}")]
    Unavailable(String),

    /// The feature is not implemented by this backend.
    #[error("unsupported operation: {0}")]
    Unsupported(&'static str),

    /// The operating system refused synthetic input.
    ///
    /// Raised on UIPI boundaries (a focused elevated window), the secure
    /// desktop and `BlockInput`. The daemon must not treat it as a broken
    /// session: the peer is fine, only this event could not be delivered.
    #[error("{operation} was blocked by the operating system")]
    Blocked {
        /// Operation that was refused.
        operation: &'static str,
    },
}

/// Result alias for platform operations.
pub type Result<T> = std::result::Result<T, PlatformError>;

/// Events produced by the platform and consumed by the daemon.
#[derive(Debug, Clone)]
pub enum PlatformEvent {
    /// Absolute cursor position from the low-level mouse hook.
    MouseMove {
        /// X in virtual-desktop coordinates.
        x: i32,
        /// Y in virtual-desktop coordinates.
        y: i32,
        /// True for events Tandem itself injected.
        injected: bool,
    },
    /// Relative movement from raw input. Only emitted while capture is active.
    MouseDelta {
        /// Horizontal delta in device units.
        dx: i32,
        /// Vertical delta in device units.
        dy: i32,
    },
    /// Mouse button state change.
    MouseButton {
        /// Which button.
        button: MouseButton,
        /// True for press.
        pressed: bool,
        /// True for events Tandem injected.
        injected: bool,
    },
    /// Wheel movement.
    Wheel {
        /// Vertical delta in units of 120.
        vertical: i16,
        /// Horizontal delta in units of 120.
        horizontal: i16,
        /// True for events Tandem injected.
        injected: bool,
    },
    /// Keyboard event.
    Key {
        /// Scan code.
        scancode: u16,
        /// E0-prefixed key.
        extended: bool,
        /// Key-up.
        up: bool,
        /// True for events Tandem injected.
        injected: bool,
    },
    /// The local clipboard changed and a snapshot was captured.
    ClipboardChanged {
        /// Monotonic local clipboard sequence.
        seq: u64,
        /// New content.
        snapshot: ClipboardSnapshot,
    },
    /// A local file drag entered the configured screen edge.
    ///
    /// Emitted by the primary when the user drags files onto the edge that
    /// faces the secondary. The daemon answers with a `DragOffer` handshake;
    /// paths are absolute.
    DragEntered {
        /// Files being dragged, in source order.
        paths: Vec<PathBuf>,
        /// Screen edge the drag entered.
        edge: Edge,
    },
    /// Raw pointer movement while a bridged drag is active.
    ///
    /// These are device deltas, not virtual-desktop coordinates; the daemon
    /// maps them onto the secondary's screen without warping the local cursor.
    DragMoved {
        /// Horizontal delta in device units.
        dx: i32,
        /// Vertical delta in device units.
        dy: i32,
    },
    /// The bridged drag ended.
    ///
    /// Sent on release (`dropped == true`) and on leave, Escape, cancel or a
    /// lost session (`dropped == false`). The platform already released the
    /// cursor clip when this event is delivered.
    DragEnded {
        /// True when the user released the mouse over the drop target.
        dropped: bool,
    },
    /// Monitor layout changed; call [`Platform::displays`] again.
    DisplaysChanged,
    /// Non-fatal problem the user should know about.
    Warning(String),
    /// Fatal problem; the session should be torn down.
    Fatal(String),
}

/// Everything the daemon needs from an operating system.
pub trait Platform: Send + Sync {
    /// Backend name, e.g. `win32` or `mock`.
    fn name(&self) -> &'static str;

    /// Current monitor layout.
    fn displays(&self) -> Vec<DisplayInfo>;

    /// Bounding box of all monitors.
    fn virtual_bounds(&self) -> Rect;

    /// Current cursor position.
    fn cursor_position(&self) -> Point;

    /// Move the cursor immediately (no input events generated).
    fn warp_cursor(&self, point: Point) -> Result<()>;

    /// Hide or show the local cursor. Implementations must balance counters.
    fn set_cursor_hidden(&self, hidden: bool) -> Result<()>;

    /// Confine the cursor to a rectangle, or release it with `None`.
    fn clip_cursor(&self, rect: Option<Rect>) -> Result<()>;

    /// Register the screen edge that faces the peer as a file drop target.
    ///
    /// Backends that cannot bridge drag-and-drop return
    /// [`PlatformError::Unsupported`] and must keep working normally.
    /// Re-registering the same edge is idempotent; call
    /// [`Platform::clear_drag_edge`] when no peer is available.
    ///
    /// A backend that creates a native drop zone must also reposition it when
    /// the monitor layout or the work area changes; the daemon does not
    /// re-register the edge for every display change.
    fn set_drag_edge(&self, edge: Edge) -> Result<()> {
        let _ = edge;
        Err(PlatformError::Unsupported("drag edge"))
    }

    /// Stop accepting file drags on the screen edge.
    ///
    /// Safe to call when no edge is registered. Any active drag is cancelled.
    fn clear_drag_edge(&self) -> Result<()> {
        Ok(())
    }

    /// Cancel a drag that already started on the backend's edge drop zone.
    ///
    /// The daemon calls this when it refuses a drag the platform has already
    /// accepted (no peer, files disabled, no transfer slot, wrong edge). The
    /// backend must release the button, drop the cursor clip and remove any
    /// overlay so the user is not left with a stuck drag.
    ///
    /// Idempotent and safe to call when no drag is active.
    fn cancel_drag(&self) -> Result<()> {
        Ok(())
    }

    /// Show the drop overlay at a virtual-desktop point on the secondary.
    ///
    /// `label` is already localized user-facing text; `files` is a count shown
    /// next to the ghost pointer. The overlay never takes input focus and never
    /// intercepts clicks. Safe to call from any thread.
    fn show_drop_overlay(&self, point: Point, files: usize, label: &str) -> Result<()> {
        let _ = (point, files, label);
        Err(PlatformError::Unsupported("drop overlay"))
    }

    /// Move an already visible drop overlay. No-op when the overlay is hidden.
    fn move_drop_overlay(&self, point: Point) -> Result<()> {
        let _ = point;
        Err(PlatformError::Unsupported("drop overlay"))
    }

    /// Hide the drop overlay. Safe to call when it is already hidden.
    fn hide_drop_overlay(&self) -> Result<()> {
        Err(PlatformError::Unsupported("drop overlay"))
    }

    /// Deliver `paths` to the window under `point` as a best-effort local drop.
    ///
    /// On Windows this posts `WM_DROPFILES`. Applications that only implement
    /// OLE drop targets will not accept it; the caller should keep the
    /// clipboard fallback. Returns an error when no window accepts the drop.
    fn drop_files_at(&self, point: Point, paths: &[PathBuf]) -> Result<()> {
        let _ = (point, paths);
        Err(PlatformError::Unsupported("drop files"))
    }

    /// Open the folder that contains `paths` and select the first one.
    ///
    /// Used only as a last-resort fallback after a drop target refuses
    /// `WM_DROPFILES`. Backends that cannot do this return
    /// [`PlatformError::Unsupported`]; the files are still on the clipboard.
    fn reveal_files(&self, paths: &[PathBuf]) -> Result<()> {
        let _ = paths;
        Err(PlatformError::Unsupported("reveal files"))
    }

    /// Enable or disable suppression of local input in the hook thread.
    fn set_suppressed(&self, suppressed: bool);

    /// Inject a batch of input events. Must preserve order.
    fn inject(&self, events: &[InputEvent]) -> Result<()>;

    /// Release every key/button Tandem believes is held.
    fn release_all(&self) -> Result<()>;

    /// Read the current clipboard, if a supported format is present.
    fn read_clipboard(&self) -> Option<ClipboardSnapshot>;

    /// Replace the local clipboard.
    fn write_clipboard(&self, snapshot: &ClipboardSnapshot) -> Result<()>;

    /// Subscribe to platform events.
    ///
    /// The receiver can only be taken once; the daemon owns it for the lifetime
    /// of the process. Returns `None` if it has already been taken.
    fn take_events(&self) -> Option<Receiver<PlatformEvent>>;

    /// Returns true (once) if a key/button event had to be dropped.
    ///
    /// The daemon responds with a full `ReleaseAll`, so a lost key-up can never
    /// leave a modifier stuck on the remote machine.
    fn take_input_lost(&self) -> bool;

    /// Return true if a physical primary mouse button is currently held.
    ///
    /// Used to avoid starting a capture mid-drag. The low-level hook ignores
    /// injected events for this state, so the daemon asks the OS directly.
    fn primary_button_down(&self) -> bool {
        false
    }

    /// Most recent absolute cursor position seen by the input hook.
    ///
    /// Updated on every mouse hook callback, including when the bounded event
    /// queue is full, so the daemon can recover a dropped approach move before
    /// handing off. Backends without a hook return `None`.
    fn latest_cursor(&self) -> Option<Point> {
        None
    }

    /// Subnet-directed broadcast addresses for LAN discovery.
    ///
    /// Backends that cannot enumerate adapters return an empty list; discovery
    /// still uses the limited `255.255.255.255` broadcast.
    fn directed_broadcasts(&self) -> Vec<std::net::IpAddr> {
        Vec::new()
    }

    /// Visible bounds of `edge`, excluding the taskbar where it overlaps.
    ///
    /// Used for handoff, return and drag-and-drop. Defaults to the whole
    /// virtual desktop.
    fn edge_bounds(&self, edge: Edge) -> Rect {
        let _ = edge;
        self.virtual_bounds()
    }
}

/// Convenience helper: build a display list for tests.
pub fn display(id: u32, rect: Rect, primary: bool, dpi: u32) -> DisplayInfo {
    DisplayInfo {
        id,
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
        primary,
        dpi,
    }
}

/// Shared state used by the mock backend.
#[derive(Debug, Clone)]
pub struct MockState {
    /// Injected events in order.
    pub injected: Vec<InputEvent>,
    /// Cursor warps in order.
    pub warps: Vec<Point>,
    /// Clipboard writes in order.
    pub clipboard_writes: Vec<ClipboardSnapshot>,
    /// Current clipboard.
    pub clipboard: Option<ClipboardSnapshot>,
    /// Events emitted through the channel.
    pub events: Vec<PlatformEvent>,
}

impl MockState {
    /// Create empty state.
    pub fn new() -> Self {
        Self {
            injected: Vec::new(),
            warps: Vec::new(),
            clipboard_writes: Vec::new(),
            clipboard: None,
            events: Vec::new(),
        }
    }
}

impl Default for MockState {
    fn default() -> Self {
        Self::new()
    }
}

/// Deterministic, side-effect-free backend used by tests and `--platform mock`.
#[derive(Debug, Clone)]
pub struct MockPlatform {
    inner: Arc<MockInner>,
}

/// Drop-overlay state recorded by [`MockPlatform`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockDropOverlay {
    /// Virtual-desktop point where the overlay was last placed.
    pub point: Point,
    /// File count shown on the overlay.
    pub files: usize,
    /// Localized label shown on the overlay.
    pub label: String,
}

/// One [`Platform::drop_files_at`] call recorded by [`MockPlatform`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockDrop {
    /// Virtual-desktop point that was targeted.
    pub point: Point,
    /// Paths that were offered to the target window.
    pub paths: Vec<PathBuf>,
}

#[derive(Debug)]
struct MockInner {
    tx: Sender<PlatformEvent>,
    rx: Mutex<Option<Receiver<PlatformEvent>>>,
    displays: Mutex<Vec<DisplayInfo>>,
    cursor: Mutex<Point>,
    bounds: Mutex<Rect>,
    hidden: AtomicBool,
    suppressed: AtomicBool,
    clip_rect: Mutex<Option<Rect>>,
    /// Drag-owned clip. The real backend clips the pointer when a drag enters
    /// the edge strip, before the daemon sees `DragEntered`; the mock mirrors
    /// that so tests can tell "released" from "never clipped".
    drag_clip: Mutex<Option<Rect>>,
    drag_edge: Mutex<Option<Edge>>,
    drop_overlay: Mutex<Option<MockDropOverlay>>,
    drops: Mutex<Vec<MockDrop>>,
    state: Mutex<MockState>,
    clipboard_seq: AtomicU64,
    /// Emulated taskbar height for top/bottom `edge_bounds`, in pixels.
    taskbar_px: AtomicU32,
    /// Side the emulated taskbar is docked to; only that edge is inset.
    taskbar_side: Mutex<Edge>,
    /// Whether a platform event was dropped since the last [`Platform::take_input_lost`].
    input_lost: AtomicBool,
    /// Number of events dropped because the channel was full; tests assert on it.
    dropped_events: AtomicUsize,
    /// How many times [`Platform::cancel_drag`] was called.
    drag_cancels: AtomicUsize,
    /// When set, [`Platform::inject`] reports [`PlatformError::Blocked`].
    inject_blocked: AtomicBool,
}

impl MockPlatform {
    /// Create a mock with a single 1920Г—1080 display at the origin.
    pub fn new() -> Self {
        Self::with_displays(vec![display(1, Rect::new(0, 0, 1920, 1080), true, 96)])
    }

    /// Create a mock with an explicit display layout.
    pub fn with_displays(displays: Vec<DisplayInfo>) -> Self {
        let (tx, rx) = channel(1024);
        let bounds = tandem_core::geometry::virtual_bounds(&displays)
            .unwrap_or_else(|| Rect::new(0, 0, 1920, 1080));
        Self {
            inner: Arc::new(MockInner {
                tx,
                rx: Mutex::new(Some(rx)),
                displays: Mutex::new(displays),
                cursor: Mutex::new(bounds.center()),
                bounds: Mutex::new(bounds),
                hidden: AtomicBool::new(false),
                suppressed: AtomicBool::new(false),
                clip_rect: Mutex::new(None),
                drag_clip: Mutex::new(None),
                drag_edge: Mutex::new(None),
                drop_overlay: Mutex::new(None),
                drops: Mutex::new(Vec::new()),
                state: Mutex::new(MockState::new()),
                clipboard_seq: AtomicU64::new(0),
                taskbar_px: AtomicU32::new(0),
                taskbar_side: Mutex::new(Edge::Bottom),
                input_lost: AtomicBool::new(false),
                dropped_events: AtomicUsize::new(0),
                drag_cancels: AtomicUsize::new(0),
                inject_blocked: AtomicBool::new(false),
            }),
        }
    }

    /// Replace the display layout and emit [`PlatformEvent::DisplaysChanged`].
    pub fn set_displays(&self, displays: Vec<DisplayInfo>) {
        self.inner.bounds.lock().clone_from(
            &tandem_core::geometry::virtual_bounds(&displays)
                .unwrap_or_else(|| Rect::new(0, 0, 1920, 1080)),
        );
        *self.inner.displays.lock() = displays;
        let _ = self.inner.tx.try_send(PlatformEvent::DisplaysChanged);
    }

    /// Emulate a `px`-pixel taskbar docked to `side` on the primary monitor.
    ///
    /// Windows excludes the taskbar from [`Platform::edge_bounds`] only on the
    /// side it is docked to; tests use this to exercise bottom/top handoff
    /// without a desktop session.
    pub fn set_taskbar(&self, px: u32, side: Edge) {
        self.inner.taskbar_px.store(px, Ordering::SeqCst);
        *self.inner.taskbar_side.lock() = side;
    }

    /// Push an arbitrary platform event.
    ///
    /// When the simulated platform channel is full the event is dropped and
    /// [`Platform::take_input_lost`] reports it, mirroring the Windows backend.
    pub fn push_event(&self, event: PlatformEvent) {
        // A real platform clips the pointer to the edge strip when a drag
        // enters and drops that clip when it ends. Mirror it here so a test
        // that asserts `clip_rect().is_none()` after a refusal proves the clip
        // was released, not that it was never modelled.
        match &event {
            PlatformEvent::DragEntered { edge, .. } => {
                *self.inner.drag_clip.lock() = Some(self.edge_bounds(*edge));
            }
            PlatformEvent::DragEnded { .. } => {
                *self.inner.drag_clip.lock() = None;
            }
            _ => {}
        }
        if self.inner.tx.try_send(event).is_err() {
            self.inner.input_lost.store(true, Ordering::SeqCst);
            self.inner.dropped_events.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Emulate a platform-side input loss (for example a full hook queue).
    ///
    /// The next [`Platform::take_input_lost`] returns `true` once.
    pub fn push_input_lost(&self) {
        self.inner.input_lost.store(true, Ordering::SeqCst);
    }

    /// How many events `push_event` dropped because the channel was full.
    pub fn dropped_events(&self) -> usize {
        self.inner.dropped_events.load(Ordering::SeqCst)
    }

    /// How many times the daemon asked the platform to cancel a drag.
    pub fn drag_cancels(&self) -> usize {
        self.inner.drag_cancels.load(Ordering::SeqCst)
    }

    /// Make subsequent [`Platform::inject`] calls fail with
    /// [`PlatformError::Blocked`], emulating a UIPI boundary.
    pub fn set_inject_blocked(&self, blocked: bool) {
        self.inner.inject_blocked.store(blocked, Ordering::SeqCst);
    }

    /// Simulate non-injected cursor movement.
    pub fn push_local_mouse(&self, x: i32, y: i32) {
        *self.inner.cursor.lock() = Point::new(x, y);
        self.push_event(PlatformEvent::MouseMove {
            x,
            y,
            injected: false,
        });
    }

    /// Simulate a raw relative movement.
    pub fn push_delta(&self, dx: i32, dy: i32) {
        self.push_event(PlatformEvent::MouseDelta { dx, dy });
    }

    /// Simulate a key press/release.
    pub fn push_key(&self, scancode: u16, extended: bool, up: bool) {
        self.push_event(PlatformEvent::Key {
            scancode,
            extended,
            up,
            injected: false,
        });
    }

    /// Simulate a local clipboard change.
    pub fn push_clipboard(&self, snapshot: ClipboardSnapshot) {
        let seq = self.inner.clipboard_seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.inner.state.lock().clipboard = Some(snapshot.clone());
        self.push_event(PlatformEvent::ClipboardChanged { seq, snapshot });
    }

    /// Current mutable state snapshot.
    pub fn state(&self) -> MockState {
        (*self.inner.state.lock()).clone()
    }

    /// Take all events currently queued.
    pub fn drain_events(&self) -> Vec<PlatformEvent> {
        let mut out = Vec::new();
        if let Some(rx) = self.inner.rx.lock().as_mut() {
            while let Ok(event) = rx.try_recv() {
                out.push(event);
            }
        }
        out
    }

    /// Whether local input is suppressed.
    pub fn suppressed(&self) -> bool {
        self.inner.suppressed.load(Ordering::SeqCst)
    }

    /// Whether the cursor is hidden.
    pub fn hidden(&self) -> bool {
        self.inner.hidden.load(Ordering::SeqCst)
    }

    /// Current effective clip rectangle.
    ///
    /// Capture wins over drag, matching the Windows backend's `ClipState`.
    pub fn clip_rect(&self) -> Option<Rect> {
        self.inner.clip_rect.lock().or(*self.inner.drag_clip.lock())
    }

    /// Currently registered drag edge, if any.
    pub fn drag_edge(&self) -> Option<Edge> {
        *self.inner.drag_edge.lock()
    }

    /// Current drop-overlay state, if the overlay is visible.
    pub fn drop_overlay(&self) -> Option<MockDropOverlay> {
        self.inner.drop_overlay.lock().clone()
    }

    /// Every local drop that was requested through [`Platform::drop_files_at`].
    pub fn drops(&self) -> Vec<MockDrop> {
        self.inner.drops.lock().clone()
    }

    /// Injected events in order.
    pub fn injected(&self) -> Vec<InputEvent> {
        self.inner.state.lock().injected.clone()
    }

    /// Recorded cursor warps.
    pub fn warps(&self) -> Vec<Point> {
        self.inner.state.lock().warps.clone()
    }

    /// Clear recorded injections and warps.
    pub fn clear_recordings(&self) {
        let mut state = self.inner.state.lock();
        state.injected.clear();
        state.warps.clear();
        state.clipboard_writes.clear();
    }
}

impl Default for MockPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl Platform for MockPlatform {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        self.inner.displays.lock().clone()
    }

    fn virtual_bounds(&self) -> Rect {
        *self.inner.bounds.lock()
    }

    fn cursor_position(&self) -> Point {
        *self.inner.cursor.lock()
    }

    fn warp_cursor(&self, point: Point) -> Result<()> {
        let bounds = self.virtual_bounds();
        let point = Point::new(
            point
                .x
                .clamp(bounds.left(), bounds.right_inclusive().max(bounds.left())),
            point
                .y
                .clamp(bounds.top(), bounds.bottom_inclusive().max(bounds.top())),
        );
        *self.inner.cursor.lock() = point;
        self.inner.state.lock().warps.push(point);
        Ok(())
    }

    fn set_cursor_hidden(&self, hidden: bool) -> Result<()> {
        self.inner.hidden.store(hidden, Ordering::SeqCst);
        Ok(())
    }

    fn clip_cursor(&self, rect: Option<Rect>) -> Result<()> {
        *self.inner.clip_rect.lock() = rect;
        Ok(())
    }

    fn set_drag_edge(&self, edge: Edge) -> Result<()> {
        *self.inner.drag_edge.lock() = Some(edge);
        Ok(())
    }

    fn clear_drag_edge(&self) -> Result<()> {
        *self.inner.drag_edge.lock() = None;
        *self.inner.drag_clip.lock() = None;
        *self.inner.drop_overlay.lock() = None;
        Ok(())
    }

    fn cancel_drag(&self) -> Result<()> {
        // Contract: release the button, drop the cursor clip and remove the
        // overlay. The configured edge is *not* part of a cancelled drag and
        // stays registered, exactly like the Windows backend, which leaves the
        // OLE drop target installed.
        self.inner.drag_cancels.fetch_add(1, Ordering::SeqCst);
        *self.inner.drag_clip.lock() = None;
        *self.inner.drop_overlay.lock() = None;
        Ok(())
    }

    fn show_drop_overlay(&self, point: Point, files: usize, label: &str) -> Result<()> {
        *self.inner.drop_overlay.lock() = Some(MockDropOverlay {
            point,
            files,
            label: label.to_string(),
        });
        Ok(())
    }

    fn move_drop_overlay(&self, point: Point) -> Result<()> {
        if let Some(overlay) = self.inner.drop_overlay.lock().as_mut() {
            overlay.point = point;
        }
        Ok(())
    }

    fn hide_drop_overlay(&self) -> Result<()> {
        *self.inner.drop_overlay.lock() = None;
        Ok(())
    }

    fn drop_files_at(&self, point: Point, paths: &[PathBuf]) -> Result<()> {
        self.inner.drops.lock().push(MockDrop {
            point,
            paths: paths.to_vec(),
        });
        Ok(())
    }

    fn set_suppressed(&self, suppressed: bool) {
        self.inner.suppressed.store(suppressed, Ordering::SeqCst);
    }

    fn inject(&self, events: &[InputEvent]) -> Result<()> {
        if self.inner.inject_blocked.load(Ordering::SeqCst) {
            return Err(PlatformError::Blocked {
                operation: "SendInput",
            });
        }
        let mut state = self.inner.state.lock();
        for event in events {
            state.injected.push(event.clone());
            if let InputEvent::MouseAbs { x, y } = event {
                *self.inner.cursor.lock() = Point::new(*x, *y);
            }
        }
        Ok(())
    }

    fn release_all(&self) -> Result<()> {
        self.inner
            .state
            .lock()
            .injected
            .push(InputEvent::ReleaseAll);
        Ok(())
    }

    fn read_clipboard(&self) -> Option<ClipboardSnapshot> {
        self.inner.state.lock().clipboard.clone()
    }

    fn write_clipboard(&self, snapshot: &ClipboardSnapshot) -> Result<()> {
        let mut state = self.inner.state.lock();
        state.clipboard_writes.push(snapshot.clone());
        state.clipboard = Some(snapshot.clone());
        Ok(())
    }

    fn take_events(&self) -> Option<Receiver<PlatformEvent>> {
        self.inner.rx.lock().take()
    }

    fn take_input_lost(&self) -> bool {
        self.inner.input_lost.swap(false, Ordering::SeqCst)
    }

    fn latest_cursor(&self) -> Option<Point> {
        Some(*self.inner.cursor.lock())
    }

    fn edge_bounds(&self, edge: Edge) -> Rect {
        // Mirror the Windows backend: left/right hand off from the outer edge
        // of the virtual desktop, top/bottom from the primary monitor. The
        // emulated taskbar only insets the side it is docked to, like
        // `SPI_GETWORKAREA` on Windows.
        let primary = {
            let displays = self.inner.displays.lock();
            displays
                .iter()
                .find(|display| display.primary)
                .or_else(|| displays.first())
                .map(DisplayInfo::rect)
        };
        let Some(primary) = primary else {
            return self.virtual_bounds();
        };
        let taskbar_px = self
            .inner
            .taskbar_px
            .load(Ordering::SeqCst)
            .min(primary.height.saturating_sub(1));
        let taskbar_side = *self.inner.taskbar_side.lock();
        let inset = |side: Edge| {
            if taskbar_side == side {
                taskbar_px
            } else {
                0
            }
        };
        match edge {
            Edge::Left | Edge::Right => self.virtual_bounds(),
            Edge::Top => {
                let inset = inset(Edge::Top);
                Rect::new(
                    primary.x,
                    primary.y + inset as i32,
                    primary.width,
                    primary.height - inset,
                )
            }
            Edge::Bottom => {
                let inset = inset(Edge::Bottom);
                Rect::new(primary.x, primary.y, primary.width, primary.height - inset)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_records_injection_and_warps() {
        let platform = MockPlatform::new();
        platform
            .inject(&[InputEvent::MouseAbs { x: 10, y: 20 }])
            .unwrap();
        assert_eq!(platform.cursor_position(), Point::new(10, 20));
        platform.warp_cursor(Point::new(5, 5)).unwrap();
        assert_eq!(platform.warps(), vec![Point::new(5, 5)]);
        assert!(matches!(
            platform.injected().as_slice(),
            [InputEvent::MouseAbs { x: 10, y: 20 }]
        ));
    }

    #[tokio::test]
    async fn mock_emits_events() {
        let platform = MockPlatform::new();
        let mut rx = platform.take_events().unwrap();
        platform.push_key(0x1E, false, false);
        match rx.recv().await.unwrap() {
            PlatformEvent::Key {
                scancode,
                extended,
                up,
                injected,
            } => {
                assert_eq!(scancode, 0x1E);
                assert!(!extended);
                assert!(!up);
                assert!(!injected);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn clipboard_roundtrip() {
        let platform = MockPlatform::new();
        let snapshot = ClipboardSnapshot::text("hello");
        platform.write_clipboard(&snapshot).unwrap();
        assert_eq!(platform.read_clipboard().unwrap().as_text(), Some("hello"));
        platform.push_clipboard(ClipboardSnapshot::text("world"));
        assert_eq!(platform.read_clipboard().unwrap().as_text(), Some("world"));
    }

    #[test]
    fn mock_records_drag_bridge_calls() {
        let platform = MockPlatform::new();
        assert_eq!(platform.drag_edge(), None);
        platform.set_drag_edge(Edge::Left).unwrap();
        assert_eq!(platform.drag_edge(), Some(Edge::Left));

        platform
            .show_drop_overlay(Point::new(10, 20), 3, "drop here")
            .unwrap();
        let overlay = platform.drop_overlay().unwrap();
        assert_eq!(overlay.point, Point::new(10, 20));
        assert_eq!(overlay.files, 3);
        assert_eq!(overlay.label, "drop here");
        platform.move_drop_overlay(Point::new(30, 40)).unwrap();
        assert_eq!(platform.drop_overlay().unwrap().point, Point::new(30, 40));
        platform.hide_drop_overlay().unwrap();
        assert!(platform.drop_overlay().is_none());

        platform
            .drop_files_at(Point::new(1, 2), &[PathBuf::from("C:\\a.txt")])
            .unwrap();
        let drops = platform.drops();
        assert_eq!(drops.len(), 1);
        assert_eq!(drops[0].point, Point::new(1, 2));
        assert_eq!(drops[0].paths, vec![PathBuf::from("C:\\a.txt")]);

        platform.clear_drag_edge().unwrap();
        assert_eq!(platform.drag_edge(), None);

        platform.push_event(PlatformEvent::DragEnded { dropped: true });
        assert!(matches!(
            platform.drain_events().as_slice(),
            [PlatformEvent::DragEnded { dropped: true }]
        ));
    }

    #[test]
    fn cancel_drag_releases_the_drag_clip_but_keeps_the_edge() {
        let platform = MockPlatform::new();
        platform.set_drag_edge(Edge::Right).unwrap();
        platform.push_event(PlatformEvent::DragEntered {
            paths: vec![PathBuf::from("C:\\a.txt")],
            edge: Edge::Right,
        });
        assert!(
            platform.clip_rect().is_some(),
            "a drag entering the edge must clip the pointer"
        );

        platform.cancel_drag().unwrap();

        assert!(
            platform.clip_rect().is_none(),
            "cancel_drag must release the drag clip"
        );
        assert_eq!(
            platform.drag_edge(),
            Some(Edge::Right),
            "cancelling a drag must not unregister the edge"
        );
        assert_eq!(platform.drag_cancels(), 1);
    }

    #[test]
    fn mock_edge_bounds_select_the_primary_monitor() {
        let platform = MockPlatform::with_displays(vec![
            display(1, Rect::new(0, 0, 2560, 1440), true, 96),
            display(2, Rect::new(2560, 0, 1920, 1080), false, 96),
        ]);
        // Left/right use the whole virtual desktop: the outer edge is the
        // rightmost monitor's border.
        assert_eq!(
            platform.edge_bounds(Edge::Right),
            Rect::new(0, 0, 4480, 1440)
        );
        // Top/bottom must select the primary monitor, not the full width.
        assert_eq!(
            platform.edge_bounds(Edge::Bottom),
            Rect::new(0, 0, 2560, 1440)
        );
        platform.set_taskbar(40, Edge::Bottom);
        assert_eq!(
            platform.edge_bounds(Edge::Bottom),
            Rect::new(0, 0, 2560, 1400)
        );
        // A bottom taskbar does not inset the top edge.
        assert_eq!(platform.edge_bounds(Edge::Top), Rect::new(0, 0, 2560, 1440));
        platform.set_taskbar(40, Edge::Top);
        assert_eq!(
            platform.edge_bounds(Edge::Top),
            Rect::new(0, 40, 2560, 1400)
        );
        assert_eq!(
            platform.edge_bounds(Edge::Bottom),
            Rect::new(0, 0, 2560, 1440)
        );
        // A taskbar docked to the side does not change a top/bottom edge,
        // matching `SPI_GETWORKAREA` usage in the Windows backend.
        platform.set_taskbar(40, Edge::Left);
        assert_eq!(
            platform.edge_bounds(Edge::Bottom),
            Rect::new(0, 0, 2560, 1440)
        );
        // A nonsensical taskbar must never consume the whole monitor.
        platform.set_taskbar(5000, Edge::Bottom);
        assert_eq!(platform.edge_bounds(Edge::Bottom).height, 1);
    }
}

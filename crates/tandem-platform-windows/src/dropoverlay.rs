//! Layered drop overlay shown on the secondary during a bridged drag.
//!
//! The window is a no-activate, click-through, topmost tool window painted with
//! GDI: a dark rounded card, a ghost pointer and a localized label. All control
//! entry points enqueue a command and post a message, so they are safe to call
//! from any thread; the window procedure runs on the input thread.

use std::mem::zeroed;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use tandem_core::geometry::{Point, Rect};
use tandem_platform::{PlatformError, Result};
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreatePen, CreateRoundRectRgn, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
    FillRect, FrameRect, GetStockObject, InvalidateRect, Polygon, SelectObject, SetBkMode,
    SetTextColor, SetWindowRgn, DEFAULT_GUI_FONT, DT_END_ELLIPSIS, DT_SINGLELINE, DT_VCENTER, HDC,
    PAINTSTRUCT, PS_SOLID, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, PostMessageW, RegisterClassW,
    SetLayeredWindowAttributes, SetWindowPos, ShowWindow, HTTRANSPARENT, HWND_TOPMOST, LWA_ALPHA,
    MA_NOACTIVATE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, WM_APP,
    WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::display;
use crate::util::wide;
use crate::Shared;

const CARD_WIDTH: i32 = 272;
const CARD_HEIGHT: i32 = 76;
const CARD_MARGIN: i32 = 18;
const WM_TANDEM_DROP_WAKE: u32 = WM_APP + 51;

/// Latest requested overlay state.
#[derive(Debug, Clone, Default)]
struct Visual {
    visible: bool,
    point: Point,
    files: usize,
    label: String,
}

/// Control commands; the queue lets any thread drive the window thread.
#[derive(Debug)]
enum Command {
    Show {
        point: Point,
        files: usize,
        label: String,
    },
    Move(Point),
    Hide,
}

/// One queued command plus the id used to withdraw it if the wake fails.
#[derive(Debug)]
struct Queued {
    id: u64,
    command: Command,
}

static QUEUE: Mutex<Vec<Queued>> = Mutex::new(Vec::new());
static NEXT_COMMAND: AtomicU64 = AtomicU64::new(0);
static VISUAL: Mutex<Option<Visual>> = Mutex::new(None);

/// Create the overlay window on the calling (input) thread. Hidden initially.
pub(crate) fn create(shared: &Shared) -> Option<HWND> {
    let class_name = wide("TandemDropOverlay");
    // SAFETY: returns this executable's module handle.
    let instance = unsafe { GetModuleHandleW(null()) };
    // SAFETY: `WNDCLASSW` is plain data; all-zero is a valid starting point.
    let mut window_class: WNDCLASSW = unsafe { zeroed() };
    window_class.lpfnWndProc = Some(overlay_wnd_proc);
    window_class.hInstance = instance;
    window_class.lpszClassName = class_name.as_ptr();
    // SAFETY: the class name buffer outlives the call; duplicate registration
    // fails harmlessly.
    unsafe {
        RegisterClassW(&window_class);
    }
    // SAFETY: creating a window on this thread with a live class name buffer.
    let window = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            class_name.as_ptr(),
            class_name.as_ptr(),
            WS_POPUP,
            0,
            0,
            CARD_WIDTH,
            CARD_HEIGHT,
            null_mut(),
            null_mut(),
            instance,
            null(),
        )
    };
    if window.is_null() {
        return None;
    }
    // SAFETY: live HWND owned by this thread. 232/255 keeps the card readable
    // while the desktop shows through slightly.
    unsafe {
        SetLayeredWindowAttributes(window, 0, 232, LWA_ALPHA);
    }
    shared.drop_hwnd.store(window as isize, Ordering::SeqCst);
    Some(window)
}

/// Destroy the overlay; must run on the owning thread.
pub(crate) fn destroy(shared: &Shared) {
    QUEUE.lock().clear();
    *VISUAL.lock() = None;
    let window = shared.drop_hwnd.swap(0, Ordering::SeqCst) as HWND;
    if window.is_null() {
        return;
    }
    // SAFETY: the window belongs to this thread.
    unsafe {
        DestroyWindow(window);
    }
}

fn post(shared: &Shared, command: Command) -> bool {
    let window = shared.drop_hwnd.load(Ordering::SeqCst) as HWND;
    if window.is_null() {
        return false;
    }
    let id = NEXT_COMMAND.fetch_add(1, Ordering::Relaxed);
    let mut queue = QUEUE.lock();
    queue.push(Queued { id, command });
    // SAFETY: `window` is our overlay; posting a private message only signals
    // the owning thread to drain the queue.
    let posted = unsafe { PostMessageW(window, WM_TANDEM_DROP_WAKE, 0, 0) };
    if posted == 0 {
        // Nobody will drain this command. Remove *this* id rather than the
        // tail: a concurrent producer may have appended after us.
        queue.retain(|queued| queued.id != id);
        return false;
    }
    true
}

/// Show (or update) the overlay at `point`. Safe from any thread.
pub(crate) fn show(shared: &Shared, point: Point, files: usize, label: &str) -> Result<()> {
    let label: String = label
        .chars()
        .take(120)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    if post(
        shared,
        Command::Show {
            point,
            files: files.min(999),
            label,
        },
    ) {
        Ok(())
    } else {
        Err(PlatformError::Unavailable(
            "drop overlay is not available".to_string(),
        ))
    }
}

/// Move the overlay; a no-op while it is hidden. Safe from any thread.
pub(crate) fn move_to(shared: &Shared, point: Point) -> Result<()> {
    if post(shared, Command::Move(point)) {
        Ok(())
    } else {
        Err(PlatformError::Unavailable(
            "drop overlay is not available".to_string(),
        ))
    }
}

/// Hide the overlay. Safe from any thread and idempotent.
pub(crate) fn hide(shared: &Shared) -> Result<()> {
    if shared.drop_hwnd.load(Ordering::SeqCst) == 0 {
        return Ok(());
    }
    if post(shared, Command::Hide) {
        Ok(())
    } else {
        Err(PlatformError::Unavailable(
            "drop overlay is not available".to_string(),
        ))
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_TANDEM_DROP_WAKE => {
            drain_commands(hwnd);
            0
        }
        WM_PAINT => {
            // SAFETY: `PAINTSTRUCT` is plain data; BeginPaint fills it.
            let mut paint: PAINTSTRUCT = unsafe { zeroed() };
            // SAFETY: BeginPaint/EndPaint are paired and only draw on our HDC.
            let hdc = unsafe { BeginPaint(hwnd, &mut paint) };
            if !hdc.is_null() {
                paint_card(hwnd, hdc);
                // SAFETY: pairs with BeginPaint above.
                unsafe {
                    EndPaint(hwnd, &paint);
                }
            }
            0
        }
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => 1,
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn drain_commands(hwnd: HWND) {
    let mut visual = VISUAL.lock();
    let state = visual.get_or_insert_with(Visual::default);
    {
        let mut queue = QUEUE.lock();
        for queued in queue.drain(..) {
            match queued.command {
                Command::Show {
                    point,
                    files,
                    label,
                } => {
                    state.visible = true;
                    state.point = point;
                    state.files = files;
                    state.label = label;
                }
                Command::Move(point) => {
                    if state.visible {
                        state.point = point;
                    }
                }
                Command::Hide => state.visible = false,
            }
        }
    }

    if !state.visible {
        // SAFETY: our window; hiding is idempotent.
        unsafe {
            ShowWindow(hwnd, SW_HIDE);
        }
        return;
    }
    let rect = place_card(display::virtual_rect(), state.point);
    // SAFETY: valid window, coordinates are clamped to the virtual desktop and
    // SWP_NOACTIVATE keeps the foreground window unchanged.
    unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            rect.x,
            rect.y,
            CARD_WIDTH,
            CARD_HEIGHT,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let region = CreateRoundRectRgn(0, 0, CARD_WIDTH + 1, CARD_HEIGHT + 1, 16, 16);
        if !region.is_null() {
            // SetWindowRgn takes ownership of the region.
            SetWindowRgn(hwnd, region, 1);
        }
        InvalidateRect(hwnd, null(), 1);
    }
}

/// Place the card near the virtual point while keeping it fully on-screen.
pub(crate) fn place_card(bounds: Rect, point: Point) -> Rect {
    let max_x = bounds.right().saturating_sub(CARD_WIDTH);
    let max_y = bounds.bottom().saturating_sub(CARD_HEIGHT);
    let x = point
        .x
        .saturating_add(CARD_MARGIN)
        .min(max_x)
        .max(bounds.left());
    let y = point
        .y
        .saturating_add(CARD_MARGIN)
        .min(max_y)
        .max(bounds.top());
    Rect::new(x, y, CARD_WIDTH as u32, CARD_HEIGHT as u32)
}

fn color(red: u8, green: u8, blue: u8) -> COLORREF {
    (red as u32) | ((green as u32) << 8) | ((blue as u32) << 16)
}

fn paint_card(hwnd: HWND, hdc: HDC) {
    let visual = VISUAL.lock().clone().unwrap_or_default();
    // SAFETY: `RECT` is plain data; GetClientRect fills it for our window.
    let mut client: RECT = unsafe { zeroed() };
    // SAFETY: valid out-pointer for our window.
    unsafe {
        GetClientRect(hwnd, &mut client);
    }
    // SAFETY: `hdc` is a valid paint DC; every GDI object created here is
    // deleted and every selection is restored below.
    unsafe {
        let background = CreateSolidBrush(color(26, 26, 30));
        if !background.is_null() {
            FillRect(hdc, &client, background);
            DeleteObject(background);
        }
        let border = CreateSolidBrush(color(92, 96, 108));
        if !border.is_null() {
            FrameRect(hdc, &client, border);
            DeleteObject(border);
        }

        // Ghost pointer: a small arrow where the remote pointer would be.
        let arrow = [
            windows_sys::Win32::Foundation::POINT { x: 20, y: 18 },
            windows_sys::Win32::Foundation::POINT { x: 20, y: 54 },
            windows_sys::Win32::Foundation::POINT { x: 29, y: 45 },
            windows_sys::Win32::Foundation::POINT { x: 35, y: 58 },
            windows_sys::Win32::Foundation::POINT { x: 42, y: 55 },
            windows_sys::Win32::Foundation::POINT { x: 36, y: 43 },
            windows_sys::Win32::Foundation::POINT { x: 46, y: 42 },
        ];
        let arrow_brush = CreateSolidBrush(color(232, 233, 238));
        let arrow_pen = CreatePen(PS_SOLID, 1, color(232, 233, 238));
        let old_brush = SelectObject(hdc, arrow_brush);
        let old_pen = SelectObject(hdc, arrow_pen);
        Polygon(hdc, arrow.as_ptr(), arrow.len() as i32);
        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);
        DeleteObject(arrow_brush);
        DeleteObject(arrow_pen);

        let font = GetStockObject(DEFAULT_GUI_FONT);
        let old_font = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT as i32);

        let mut label_rect = RECT {
            left: 58,
            top: 14,
            right: CARD_WIDTH - 12,
            bottom: 42,
        };
        SetTextColor(hdc, color(240, 240, 244));
        if !visual.label.is_empty() {
            let text = wide(&visual.label);
            DrawTextW(
                hdc,
                text.as_ptr(),
                -1,
                &mut label_rect,
                DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
            );
        }

        let mut count_rect = RECT {
            left: 58,
            top: 42,
            right: CARD_WIDTH - 12,
            bottom: 66,
        };
        SetTextColor(hdc, color(126, 180, 255));
        let count = wide(format!("{}", visual.files));
        DrawTextW(
            hdc,
            count.as_ptr(),
            -1,
            &mut count_rect,
            DT_SINGLELINE | DT_VCENTER,
        );

        SelectObject(hdc, old_font);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn place_card_stays_inside_the_desktop() {
        let bounds = Rect::new(0, 0, 1920, 1080);
        let card = place_card(bounds, Point::new(100, 100));
        assert_eq!(
            card,
            Rect::new(100 + CARD_MARGIN, 100 + CARD_MARGIN, 272, 76)
        );
        assert!(bounds.contains(Point::new(card.right(), card.bottom())));

        let corner = place_card(bounds, Point::new(1915, 1075));
        assert!(corner.right() <= bounds.right());
        assert!(corner.bottom() <= bounds.bottom());

        let negative = place_card(Rect::new(-1920, -200, 1920, 1080), Point::new(-1900, -180));
        assert!(negative.x >= -1920);
        assert!(negative.y >= -200);

        // Degenerate desktops clamp to their origin instead of underflowing.
        let tiny = place_card(Rect::new(5, 7, 10, 10), Point::new(0, 0));
        assert_eq!(tiny.x, 5);
        assert_eq!(tiny.y, 7);
    }
}

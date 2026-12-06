//! Display enumeration and cursor geometry.

use std::mem::{size_of, zeroed};
use std::ptr::null_mut;

use tandem_core::geometry::{DisplayInfo, Point, Rect};
use tandem_platform::{PlatformError, Result};
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SetCursorPos, SystemParametersInfoW, MONITORINFOF_PRIMARY,
    SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SPI_GETWORKAREA,
};

use crate::util::os_error;

/// Enumerate monitors in virtual-desktop coordinates.
pub fn enumerate() -> Vec<DisplayInfo> {
    unsafe extern "system" fn callback(
        monitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        // SAFETY: `data` is a pointer to a `Vec<DisplayInfo>` owned by
        // `enumerate` for the duration of EnumDisplayMonitors, which is
        // synchronous.
        let out = unsafe { &mut *(data as *mut Vec<DisplayInfo>) };
        let mut info: MONITORINFOEXW = unsafe { zeroed() };
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: the struct is valid and has the correct cbSize.
        let ok = unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) };
        if ok != 0 {
            let r = info.monitorInfo.rcMonitor;
            let width = (r.right - r.left).max(0) as u32;
            let height = (r.bottom - r.top).max(0) as u32;
            if width > 0 && height > 0 {
                // Effective DPI is required to map cursor coordinates between
                // displays with different Windows scaling. Failure is not
                // fatal; fall back to 100%.
                let mut dpi_x = 96u32;
                let mut dpi_y = 96u32;
                let dpi = if unsafe {
                    GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)
                } == 0
                {
                    dpi_x.max(96)
                } else {
                    96
                };
                out.push(DisplayInfo {
                    id: monitor as usize as u32,
                    x: r.left,
                    y: r.top,
                    width,
                    height,
                    primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
                    dpi,
                });
            }
        }
        1
    }

    let mut displays = Vec::new();
    // SAFETY: null HDC/clip rect means "all monitors"; the callback only pushes
    // into a Vec that outlives the call.
    unsafe {
        EnumDisplayMonitors(
            null_mut(),
            std::ptr::null(),
            Some(callback),
            &mut displays as *mut Vec<DisplayInfo> as LPARAM,
        );
    }
    displays
}

/// Bounding box of the virtual desktop, in physical pixels.
pub fn virtual_rect() -> Rect {
    // SAFETY: GetSystemMetrics has no preconditions.
    let (x, y, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    Rect::new(x, y, width.max(0) as u32, height.max(0) as u32)
}

/// Bounding box of the primary monitor in virtual-desktop coordinates.
///
/// The primary monitor's top-left corner is the virtual origin `(0, 0)` by
/// definition. Raw absolute input from devices without
/// `MOUSE_VIRTUAL_DESKTOP` is expressed in this space, so the hook needs it
/// without enumerating monitors on every packet.
pub fn primary_rect() -> Rect {
    // SAFETY: GetSystemMetrics has no preconditions.
    let (width, height) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    Rect::new(0, 0, width.max(0) as u32, height.max(0) as u32)
}

/// Visible edge used for handoff and drag-and-drop.
///
/// For top/bottom this is the primary monitor and excludes the taskbar; the
/// taskbar is topmost, so the bottom-most pixels of the virtual desktop cannot
/// be reached by the cursor or by OLE hit-testing.
pub fn edge_bounds(edge: tandem_core::geometry::Edge) -> Rect {
    use tandem_core::geometry::Edge;
    match edge {
        Edge::Left | Edge::Right => virtual_rect(),
        Edge::Top | Edge::Bottom => {
            let displays = enumerate();
            let primary = displays
                .iter()
                .find(|display| display.primary)
                .map(|display| display.rect())
                .unwrap_or_else(virtual_rect);
            let mut work: RECT = unsafe { zeroed() };
            // SAFETY: valid RECT out-pointer.
            let ok = unsafe {
                SystemParametersInfoW(
                    SPI_GETWORKAREA,
                    0,
                    &mut work as *mut RECT as *mut core::ffi::c_void,
                    0,
                )
            };
            if ok == 0 {
                return primary;
            }
            if edge == Edge::Bottom {
                let bottom = work.bottom.min(primary.bottom());
                Rect::new(
                    primary.x,
                    primary.y,
                    primary.width,
                    (bottom - primary.y).max(1) as u32,
                )
            } else {
                let top = work.top.max(primary.y);
                Rect::new(
                    primary.x,
                    top,
                    primary.width,
                    (primary.bottom() - top).max(1) as u32,
                )
            }
        }
    }
}

/// Current cursor position.
pub fn cursor_position() -> Point {
    let mut point = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
    // SAFETY: valid out-pointer.
    unsafe {
        GetCursorPos(&mut point);
    }
    Point::new(point.x, point.y)
}

/// Move the cursor, clamped to the virtual desktop.
pub fn warp(point: Point) -> Result<()> {
    let bounds = virtual_rect();
    let x = point
        .x
        .clamp(bounds.left(), bounds.right_inclusive().max(bounds.left()));
    let y = point
        .y
        .clamp(bounds.top(), bounds.bottom_inclusive().max(bounds.top()));
    // SAFETY: no pointers, coordinates are within the virtual screen.
    let ok = unsafe { SetCursorPos(x, y) };
    if ok == 0 {
        return Err(os_error("SetCursorPos"));
    }
    Ok(())
}

/// Error helper used by the module.
#[allow(dead_code)]
pub(crate) fn invalid_layout() -> PlatformError {
    PlatformError::Os {
        operation: "EnumDisplayMonitors",
        message: "no monitors reported".to_string(),
    }
}

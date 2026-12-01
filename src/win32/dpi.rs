//! Per-Monitor DPI Awareness V2 and monitor geometry enumeration.
//!
//! Uses only documented Win32 HiDPI and GDI APIs.

use std::mem::size_of;

use windows::Win32::Foundation::{BOOL, ERROR_ACCESS_DENIED, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HDC, HMONITOR,
    MONITORINFO, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, GetDpiForWindow, SetProcessDpiAwareness, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI, PROCESS_PER_MONITOR_DPI_AWARE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, MONITORINFOF_PRIMARY, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::core::geometry::Rect;
use crate::core::monitor::MonitorRect;
use crate::win32::catch_ffi_unwind;

/// Standard Windows 100% scaling DPI.
pub const DEFAULT_DPI: u32 = 96;

/// Converts a Win32 `RECT` (`left, top, right, bottom`) into a `core::geometry::Rect`.
#[inline]
pub fn rect_from_win32(r: RECT) -> Rect {
    Rect {
        x: r.left,
        y: r.top,
        width: r.right.saturating_sub(r.left).max(0),
        height: r.bottom.saturating_sub(r.top).max(0),
    }
}

/// Converts a `core::geometry::Rect` into a Win32 `RECT`.
#[inline]
pub fn rect_to_win32(r: Rect) -> RECT {
    RECT {
        left: r.x,
        top: r.y,
        right: r.x.saturating_add(r.width),
        bottom: r.y.saturating_add(r.height),
    }
}

/// Enables Per-Monitor DPI Awareness V2 for the current process.
///
/// Must be called as early as possible on startup before creating any windows
/// or querying display metrics. If awareness was already set (e.g. via
/// manifest or an earlier call), returns `Ok(())`.
pub fn enable_per_monitor_dpi_v2() -> Result<(), String> {
    // SAFETY: Process-wide DPI awareness configuration using documented Win32 constants.
    unsafe {
        match SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) {
            Ok(()) => Ok(()),
            Err(err) => {
                // ERROR_ACCESS_DENIED indicates DPI awareness was already configured.
                if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
                    return Ok(());
                }
                // Fallback for older Windows 10 builds lacking Per-Monitor V2.
                match SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE) {
                    Ok(()) => Ok(()),
                    Err(fb_err) if fb_err.code() == ERROR_ACCESS_DENIED.to_hresult() => Ok(()),
                    Err(fb_err) => Err(format!(
                        "SetProcessDpiAwarenessContext failed ({err}); fallback failed ({fb_err})"
                    )),
                }
            }
        }
    }
}

/// Queries the effective DPI for a specific `HMONITOR`, falling back to `96`.
pub fn dpi_for_monitor(hmonitor: HMONITOR) -> u32 {
    if hmonitor.0.is_null() {
        return DEFAULT_DPI;
    }
    let mut dpi_x: u32 = 0;
    let mut dpi_y: u32 = 0;
    // SAFETY: `hmonitor` is non-null and out-pointers refer to valid stack locals.
    let ok = unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    if ok.is_ok() && dpi_x > 0 {
        dpi_x
    } else {
        DEFAULT_DPI
    }
}

/// Queries the DPI for a window, falling back to its monitor's DPI or `96`.
pub fn dpi_for_window(hwnd: HWND) -> u32 {
    if hwnd.0.is_null() {
        return DEFAULT_DPI;
    }
    // SAFETY: `GetDpiForWindow` safely returns 0 if `hwnd` is invalid or stale.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi > 0 {
        return dpi;
    }
    // SAFETY: `MonitorFromWindow` safely handles any `HWND` with `MONITOR_DEFAULTTONEAREST`.
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    dpi_for_monitor(hmon)
}

/// Builds a `MonitorRect` from an `HMONITOR` handle.
pub fn monitor_info_from_handle(hmonitor: HMONITOR) -> Option<MonitorRect> {
    if hmonitor.0.is_null() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info.cbSize` is set to `size_of::<MONITORINFO>()` and `info` is valid stack storage.
    let ok = unsafe { GetMonitorInfoW(hmonitor, &mut info) };
    if !ok.as_bool() {
        return None;
    }
    Some(MonitorRect {
        id: hmonitor.0 as isize,
        bounds: rect_from_win32(info.rcMonitor),
        work_area: rect_from_win32(info.rcWork),
        scale_dpi: dpi_for_monitor(hmonitor),
        primary: (info.dwFlags & MONITORINFOF_PRIMARY) != 0,
    })
}

/// Enumerates all active display monitors with physical bounds, work areas, and DPI.
pub fn enumerate_monitors() -> Vec<MonitorRect> {
    unsafe extern "system" fn enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _clip: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        catch_ffi_unwind(BOOL(0), || {
            if lparam.0 == 0 {
                return BOOL(0);
            }
            // SAFETY: `lparam` is the `&mut Vec<MonitorRect>` passed synchronously
            // by `enumerate_monitors` on this thread and remains uniquely borrowed
            // for the duration of `EnumDisplayMonitors`.
            let monitors = unsafe { &mut *(lparam.0 as *mut Vec<MonitorRect>) };
            if let Some(m) = monitor_info_from_handle(hmonitor) {
                monitors.push(m);
            }
            BOOL(1)
        })
    }

    let mut monitors: Vec<MonitorRect> = Vec::new();
    let ptr = &mut monitors as *mut Vec<MonitorRect>;
    // SAFETY: `EnumDisplayMonitors` invokes `enum_proc` synchronously on this thread
    // before returning, so `ptr` remains valid and uniquely accessible throughout.
    unsafe {
        let _ = EnumDisplayMonitors(HDC::default(), None, Some(enum_proc), LPARAM(ptr as isize));
    }
    monitors
}

/// Returns the `MonitorRect` nearest to `hwnd`.
pub fn monitor_for_window(hwnd: HWND) -> Option<MonitorRect> {
    if hwnd.0.is_null() {
        return None;
    }
    // SAFETY: `MonitorFromWindow` accepts any HWND and returns the nearest valid `HMONITOR`.
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    monitor_info_from_handle(hmon)
}

/// Returns the `MonitorRect` nearest to virtual-screen point `(x, y)`.
pub fn monitor_for_point(x: i32, y: i32) -> Option<MonitorRect> {
    // SAFETY: `MonitorFromPoint` is a pure query with no pointer or handle preconditions.
    let hmon = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    monitor_info_from_handle(hmon)
}

/// Returns the primary monitor's `MonitorRect`.
pub fn primary_monitor() -> Option<MonitorRect> {
    // SAFETY: `MonitorFromPoint` with `MONITOR_DEFAULTTOPRIMARY` always resolves safely.
    let hmon = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    monitor_info_from_handle(hmon)
}

/// Finds the index in `monitors` matching the monitor nearest to `hwnd`.
pub fn monitor_index_for_window(hwnd: HWND, monitors: &[MonitorRect]) -> Option<usize> {
    if hwnd.0.is_null() || monitors.is_empty() {
        return None;
    }
    // SAFETY: `MonitorFromWindow` accepts any HWND safely.
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let id = hmon.0 as isize;
    monitors.iter().position(|m| m.id == id)
}

/// Finds the index in `monitors` matching the monitor nearest to `(x, y)`.
pub fn monitor_index_for_point(x: i32, y: i32, monitors: &[MonitorRect]) -> Option<usize> {
    if monitors.is_empty() {
        return None;
    }
    // SAFETY: `MonitorFromPoint` is a pure query with no pointer or handle preconditions.
    let hmon = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let id = hmon.0 as isize;
    monitors.iter().position(|m| m.id == id)
}

/// Returns the bounding rectangle of the entire virtual desktop across all monitors.
pub fn virtual_screen_rect() -> Rect {
    // SAFETY: `GetSystemMetrics` is a pure read-only Win32 query.
    unsafe {
        Rect {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(0),
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_win32_round_trip_supports_negative_coords() {
        let r = Rect::new(-1920, -240, 1920, 1080);
        let w = rect_to_win32(r);
        assert_eq!(w.left, -1920);
        assert_eq!(w.top, -240);
        assert_eq!(w.right, 0);
        assert_eq!(w.bottom, 840);
        assert_eq!(rect_from_win32(w), r);
    }

    #[test]
    fn enumerate_monitors_returns_valid_geometry() {
        let monitors = enumerate_monitors();
        assert!(!monitors.is_empty());
        for m in &monitors {
            assert!(m.bounds.width > 0);
            assert!(m.bounds.height > 0);
            assert!(m.work_area.width > 0);
            assert!(m.work_area.height > 0);
            assert!(m.scale_dpi >= 96);
        }
    }
}

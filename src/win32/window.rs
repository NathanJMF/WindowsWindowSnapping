//! Documented Win32/DWM window inspection, invisible-border math, RAII
//! transition suppression, and update-safe window placement.

use std::ffi::c_void;
use std::mem::size_of;

use windows::Win32::Foundation::{
    CloseHandle, BOOL, ERROR_ACCESS_DENIED, HANDLE, HWND, RECT,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
    DWMWA_TRANSITIONS_FORCEDISABLED,
};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowPlacement,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, IsZoomed, SetWindowPlacement, SetWindowPos, ShowWindow,
    GWL_EXSTYLE, GWL_STYLE, GW_OWNER, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOZORDER,
    SW_RESTORE, SW_SHOWMAXIMIZED, SW_SHOWNORMAL, WINDOWPLACEMENT, WS_CAPTION, WS_CHILD,
    WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP, WS_THICKFRAME,
};

use crate::core::geometry::{grown_frame, same_frame, Rect};
use crate::win32::dpi::{monitor_for_window, primary_monitor, rect_from_win32, rect_to_win32};
use crate::win32::elevation::is_elevated;

/// Shell and desktop window classes that must never be snapped.
const EXCLUDED_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Shell_InputSwitchTopLevelWindow",
    "Windows.UI.Core.CoreWindow",
    "NotifyIconOverflowWindow",
    "TopLevelWindowForOverflowXamlIsland",
    "XamlExplorerHostIslandWindow",
    "MultitaskingViewFrame",
    "TaskListThumbnailWnd",
    "ForegroundStaging",
    "EdgeUiInputTopWndClass",
    "Shell_CharmWindow",
    "DummyDWMListenerWindow",
];

/// Invisible DWM frame resize border insets around a window's visible bounds
/// (on Windows 10/11 typically ~7 px at 100% DPI on left/right/bottom and 0 px
/// on top).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameInsets {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Outcome of [`place_window`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlacementResult {
    /// Final confirmed visible frame (`DWMWA_EXTENDED_FRAME_BOUNDS`).
    pub visible_rect: Rect,
    /// Whether the window ended up maximized.
    pub maximized: bool,
    /// Whether the app's minimum window size prevented shrinking to the exact target.
    pub min_size_clamped: bool,
}

/// RAII guard that disables DWM native maximize/restore transition animations
/// for `hwnd` (`DWMWA_TRANSITIONS_FORCEDISABLED = TRUE`) and unconditionally
/// restores `FALSE` on `Drop`.
pub struct TransitionGuard {
    hwnd: HWND,
}

impl TransitionGuard {
    pub fn new(hwnd: HWND) -> Self {
        if !hwnd.0.is_null() {
            let disable = BOOL(1);
            unsafe {
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_TRANSITIONS_FORCEDISABLED,
                    (&disable as *const BOOL).cast::<c_void>(),
                    size_of::<BOOL>() as u32,
                );
            }
        }
        Self { hwnd }
    }

    /// Explicitly drops the guard, restoring DWM transitions immediately.
    pub fn release(self) {}
}

impl Drop for TransitionGuard {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            let enable = BOOL(0);
            unsafe {
                let _ = DwmSetWindowAttribute(
                    self.hwnd,
                    DWMWA_TRANSITIONS_FORCEDISABLED,
                    (&enable as *const BOOL).cast::<c_void>(),
                    size_of::<BOOL>() as u32,
                );
            }
        }
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Returns the current foreground window if valid.
pub fn foreground_window() -> Option<HWND> {
    let hwnd = unsafe { GetForegroundWindow() };
    if is_valid_window(hwnd) {
        Some(hwnd)
    } else {
        None
    }
}

/// Returns `true` if `hwnd` is non-null and refers to an existing window.
#[inline]
pub fn is_valid_window(hwnd: HWND) -> bool {
    !hwnd.0.is_null() && unsafe { IsWindow(hwnd).as_bool() }
}

/// Returns `true` if `hwnd` is currently maximized (`IsZoomed`).
#[inline]
pub fn is_maximized(hwnd: HWND) -> bool {
    is_valid_window(hwnd) && unsafe { IsZoomed(hwnd).as_bool() }
}

/// Returns `true` if `hwnd` is currently minimized (`IsIconic`).
#[inline]
pub fn is_minimized(hwnd: HWND) -> bool {
    is_valid_window(hwnd) && unsafe { IsIconic(hwnd).as_bool() }
}

/// Returns `true` if `hwnd` has a resizing border (`WS_THICKFRAME`).
#[inline]
pub fn is_resizable(hwnd: HWND) -> bool {
    if !is_valid_window(hwnd) {
        return false;
    }
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    (style & WS_THICKFRAME.0) != 0
}

/// Returns `true` if DWM reports `hwnd` as cloaked (e.g. suspended UWP or
/// window on another virtual desktop).
pub fn is_cloaked(hwnd: HWND) -> bool {
    if !is_valid_window(hwnd) {
        return false;
    }
    let mut cloaked: u32 = 0;
    let res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    };
    res.is_ok() && cloaked != 0
}

/// Reads the Win32 class name of `hwnd`.
pub fn window_class_name(hwnd: HWND) -> String {
    if !is_valid_window(hwnd) {
        return String::new();
    }
    let mut buf = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

/// Reads the window title text of `hwnd` (useful for debug logs).
pub fn window_title(hwnd: HWND) -> String {
    if !is_valid_window(hwnd) {
        return String::new();
    }
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize) + 1];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..copied as usize])
}

/// Returns `true` if `hwnd` belongs to an elevated process that the current
/// (non-elevated) process cannot manipulate due to UIPI.
pub fn is_foreground_elevated_inaccessible(hwnd: HWND) -> bool {
    if !is_valid_window(hwnd) {
        return false;
    }
    // An elevated process can manipulate both elevated and non-elevated windows.
    if is_elevated() {
        return false;
    }

    let mut pid: u32 = 0;
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return false;
    }

    let proc_handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => OwnedHandle(h),
        Err(e) => {
            return e.code() == ERROR_ACCESS_DENIED.to_hresult();
        }
    };

    let mut token_raw = HANDLE::default();
    if let Err(e) = unsafe { OpenProcessToken(proc_handle.0, TOKEN_QUERY, &mut token_raw) } {
        return e.code() == ERROR_ACCESS_DENIED.to_hresult();
    }
    let token = OwnedHandle(token_raw);

    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned_len: u32 = 0;
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned_len,
        )
    };
    ok.is_ok() && elevation.TokenIsElevated != 0
}

/// Returns the raw Win32 outer bounding rectangle (`GetWindowRect`), which on
/// Windows 10/11 includes invisible resize borders.
pub fn raw_rect(hwnd: HWND) -> Option<Rect> {
    if !is_valid_window(hwnd) {
        return None;
    }
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    Some(rect_from_win32(rect))
}

/// Returns the visible DWM window frame (`DWMWA_EXTENDED_FRAME_BOUNDS`),
/// falling back to [`raw_rect`] if DWM attributes are unavailable.
pub fn visible_rect(hwnd: HWND) -> Option<Rect> {
    if !is_valid_window(hwnd) {
        return None;
    }
    let mut rect = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast::<c_void>(),
            size_of::<RECT>() as u32,
        )
    };
    if ok.is_ok() {
        Some(rect_from_win32(rect))
    } else {
        raw_rect(hwnd)
    }
}

/// Computes the invisible border insets between `GetWindowRect` and
/// `DWMWA_EXTENDED_FRAME_BOUNDS`.
pub fn frame_insets(hwnd: HWND) -> FrameInsets {
    let (Some(raw), Some(vis)) = (raw_rect(hwnd), visible_rect(hwnd)) else {
        return FrameInsets::default();
    };
    compute_insets(raw, vis)
}

/// Pure helper computing invisible frame insets from `raw` and `visible` rects.
#[inline]
pub fn compute_insets(raw: Rect, visible: Rect) -> FrameInsets {
    let raw_right = raw.x + raw.width;
    let raw_bottom = raw.y + raw.height;
    let vis_right = visible.x + visible.width;
    let vis_bottom = visible.y + visible.height;

    FrameInsets {
        left: (visible.x - raw.x).max(0),
        top: (visible.y - raw.y).max(0),
        right: (raw_right - vis_right).max(0),
        bottom: (raw_bottom - vis_bottom).max(0),
    }
}

/// Expands `target_visible` by `insets` to obtain the raw rectangle to pass to
/// `SetWindowPos` so the visible DWM frame lands exactly on `target_visible`.
#[inline]
pub fn compensate_for_insets(target_visible: Rect, insets: FrameInsets) -> Rect {
    Rect {
        x: target_visible.x - insets.left,
        y: target_visible.y - insets.top,
        width: target_visible.width + insets.left + insets.right,
        height: target_visible.height + insets.top + insets.bottom,
    }
}

/// Returns `true` if `hwnd` is a normal top-level application window eligible
/// for keyboard or mouse snapping.
///
/// Excludes:
/// - invalid, invisible, minimized, or child windows
/// - tool windows (`WS_EX_TOOLWINDOW`) and no-activate overlays (`WS_EX_NOACTIVATE`)
/// - owned popups/dialogs without `WS_EX_APPWINDOW`, and captionless non-resizable popups
/// - known Windows shell/desktop classes (`Progman`, `WorkerW`, `Shell_TrayWnd`, etc.)
/// - cloaked UWP/virtual-desktop windows (`DWMWA_CLOAKED != 0`)
/// - borderless fullscreen windows/games (no `WS_CAPTION` and covering full monitor bounds)
pub fn is_snappable(hwnd: HWND) -> bool {
    if !is_valid_window(hwnd) {
        return false;
    }
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
    }

    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;

    if (style & WS_CHILD.0) != 0 {
        return false;
    }
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 || (ex_style & WS_EX_NOACTIVATE.0) != 0 {
        return false;
    }

    // Skip owned popups/dialogs unless explicitly marked WS_EX_APPWINDOW.
    let owner = unsafe { GetWindow(hwnd, GW_OWNER) }.ok();
    let has_owner = owner.is_some_and(|h| !h.0.is_null());
    if has_owner && (ex_style & WS_EX_APPWINDOW.0) == 0 {
        return false;
    }

    let has_caption = (style & WS_CAPTION.0) == WS_CAPTION.0;
    let has_thickframe = (style & WS_THICKFRAME.0) != 0;

    // Unowned popups without a caption or resize frame (menus, splash screens, flyouts).
    if (style & WS_POPUP.0) != 0 && !has_caption && !has_thickframe {
        return false;
    }

    let class_name = window_class_name(hwnd);
    if EXCLUDED_CLASSES.iter().any(|&c| c == class_name) {
        return false;
    }

    if is_cloaked(hwnd) {
        return false;
    }

    let Some(vis) = visible_rect(hwnd) else {
        return false;
    };
    if vis.width <= 0 || vis.height <= 0 {
        return false;
    }

    // Skip borderless fullscreen games/apps: no WS_CAPTION and covering full monitor bounds.
    if !has_caption {
        if let Some(mon) = monitor_for_window(hwnd) {
            if covers_rect(vis, mon.bounds) {
                return false;
            }
        }
    }

    true
}

#[inline]
fn covers_rect(window: Rect, bounds: Rect) -> bool {
    window.x <= bounds.x
        && window.y <= bounds.y
        && (window.x + window.width) >= (bounds.x + bounds.width)
        && (window.y + window.height) >= (bounds.y + bounds.height)
}

/// Converts a screen-coordinate rectangle into `WINDOWPLACEMENT::rcNormalPosition`
/// workspace coordinates (offset by the primary monitor's work-area origin).
fn screen_to_workspace_rect(screen: Rect) -> RECT {
    let (ox, oy) = primary_monitor()
        .map(|m| (m.work_area.x, m.work_area.y))
        .unwrap_or((0, 0));
    RECT {
        left: screen.x - ox,
        top: screen.y - oy,
        right: screen.x + screen.width - ox,
        bottom: screen.y + screen.height - oy,
    }
}

/// Moves and resizes a restored (non-maximized) window so its visible DWM
/// frame lands on `target_visible`, compensating for invisible borders.
pub fn set_window_visible_rect(hwnd: HWND, target_visible: Rect) -> Result<Rect, String> {
    if !is_valid_window(hwnd) {
        return Err("window handle is invalid".to_string());
    }
    let insets = frame_insets(hwnd);
    let raw = compensate_for_insets(target_visible, insets);
    unsafe {
        SetWindowPos(
            hwnd,
            HWND::default(),
            raw.x,
            raw.y,
            raw.width,
            raw.height,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        )
        .map_err(|e| format!("SetWindowPos failed: {e}"))?;
    }
    Ok(visible_rect(hwnd).unwrap_or(target_visible))
}

/// Places `hwnd` cleanly at `target_visible` on the monitor whose work area is
/// `monitor_work_area`, optionally maximizing it for `FULL`.
///
/// Handles:
/// - Suppressing native DWM maximize/restore transitions via [`TransitionGuard`].
/// - Unmaximizing via `SetWindowPlacement` (updating `rcNormalPosition` first
///   so the old floating rectangle never flashes) + `ShowWindow(SW_RESTORE)`.
/// - Invisible border inset compensation (`DWMWA_EXTENDED_FRAME_BOUNDS`).
/// - Mixed-DPI monitor crossings via two-pass inset verification.
/// - Minimum-size clamping via `core::geometry::grown_frame`.
/// - Maximizing on the destination monitor when `maximize` is `true`.
pub fn place_window(
    hwnd: HWND,
    target_visible: Rect,
    monitor_work_area: Rect,
    maximize: bool,
) -> Result<PlacementResult, String> {
    if !is_valid_window(hwnd) {
        return Err("window handle is invalid".to_string());
    }

    let _transition_guard = TransitionGuard::new(hwnd);

    let was_maximized = is_maximized(hwnd);
    let was_minimized = is_minimized(hwnd);

    // Already maximized on the exact target monitor work area: nothing to do.
    if maximize && was_maximized && !was_minimized {
        if let Some(cur) = visible_rect(hwnd) {
            if same_frame(cur, monitor_work_area, 3) {
                return Ok(PlacementResult {
                    visible_rect: cur,
                    maximized: true,
                    min_size_clamped: false,
                });
            }
        }
    }

    // Unmaximize / unminimize cleanly without flashing the old floating rect.
    if was_maximized || was_minimized {
        let mut wp = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if unsafe { GetWindowPlacement(hwnd, &mut wp) }.is_ok() {
            // Maximized windows hang ~8 px off the top edge as well, whereas
            // restored frames have top inset 0; zero top so rcNormalPosition
            // matches the restored top edge immediately.
            let mut est_insets = if was_minimized {
                FrameInsets::default()
            } else {
                frame_insets(hwnd)
            };
            if was_maximized {
                est_insets.top = 0;
            }
            let est_raw = compensate_for_insets(target_visible, est_insets);
            wp.rcNormalPosition = screen_to_workspace_rect(est_raw);
            wp.showCmd = SW_SHOWNORMAL.0 as u32;
            let _ = unsafe { SetWindowPlacement(hwnd, &wp) };
        }
        if is_maximized(hwnd) || is_minimized(hwnd) {
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
        }
    }

    // Pass 1: apply compensated target rect.
    let insets1 = frame_insets(hwnd);
    let raw1 = compensate_for_insets(target_visible, insets1);
    unsafe {
        SetWindowPos(
            hwnd,
            HWND::default(),
            raw1.x,
            raw1.y,
            raw1.width,
            raw1.height,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        )
        .map_err(|e| format!("SetWindowPos (pass 1) failed: {e}"))?;
    }

    // Pass 2 (mixed-DPI crossing verification): re-read frame insets and actual
    // visible rect after landing on the target monitor. If DPI changed the
    // border thickness or WM_DPICHANGED shifted the window, re-apply once.
    let insets2 = frame_insets(hwnd);
    let mut actual_vis = visible_rect(hwnd).unwrap_or(target_visible);
    if insets2 != insets1 || !same_frame(actual_vis, target_visible, 1) {
        let raw2 = compensate_for_insets(target_visible, insets2);
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                HWND::default(),
                raw2.x,
                raw2.y,
                raw2.width,
                raw2.height,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            )
        };
        actual_vis = visible_rect(hwnd).unwrap_or(target_visible);
    }

    // Maximize on the target monitor when FULL was requested.
    if maximize {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWMAXIMIZED);
        }
        let final_vis = visible_rect(hwnd).unwrap_or(monitor_work_area);
        return Ok(PlacementResult {
            visible_rect: final_vis,
            maximized: is_maximized(hwnd),
            min_size_clamped: false,
        });
    }

    // Detect minimum-size clamping and reposition using core::geometry::grown_frame
    // so the window stays pinned to its monitor edge(s) and grows inward.
    let mut min_size_clamped = false;
    if actual_vis.width > target_visible.width + 3 || actual_vis.height > target_visible.height + 3
    {
        min_size_clamped = true;
        if let Some(grown) = grown_frame(
            target_visible,
            monitor_work_area,
            actual_vis.size(),
        ) {
            if !same_frame(actual_vis, grown, 1) {
                let insets3 = frame_insets(hwnd);
                let raw3 = compensate_for_insets(grown, insets3);
                let _ = unsafe {
                    SetWindowPos(
                        hwnd,
                        HWND::default(),
                        raw3.x,
                        raw3.y,
                        raw3.width,
                        raw3.height,
                        SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                    )
                };
                actual_vis = visible_rect(hwnd).unwrap_or(grown);
            }
        }
    }

    Ok(PlacementResult {
        visible_rect: actual_vis,
        maximized: is_maximized(hwnd),
        min_size_clamped,
    })
}

/// Convenience helper for converting a `RECT` directly if callers work with raw Win32 rects.
pub fn rect_as_win32(r: Rect) -> RECT {
    rect_to_win32(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inset_compensation_cancels_invisible_win11_borders() {
        let raw = Rect {
            x: 93,
            y: 100,
            width: 814,
            height: 607,
        };
        let visible = Rect {
            x: 100,
            y: 100,
            width: 800,
            height: 600,
        };
        let insets = compute_insets(raw, visible);
        assert_eq!(
            insets,
            FrameInsets {
                left: 7,
                top: 0,
                right: 7,
                bottom: 7,
            }
        );

        let target = Rect {
            x: 0,
            y: 0,
            width: 960,
            height: 1040,
        };
        let compensated = compensate_for_insets(target, insets);
        assert_eq!(
            compensated,
            Rect {
                x: -7,
                y: 0,
                width: 974,
                height: 1047,
            }
        );
    }

    #[test]
    fn covers_rect_detects_borderless_fullscreen() {
        let mon = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        assert!(covers_rect(mon, mon));
        let smaller = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
        };
        assert!(!covers_rect(smaller, mon));
    }
}

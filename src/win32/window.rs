//! Documented Win32/DWM window inspection, invisible-border math, RAII
//! transition suppression, and update-safe window placement.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{BOOL, ERROR_ACCESS_DENIED, HANDLE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
    DWMWA_TRANSITIONS_FORCEDISABLED, DWMWA_VISIBLE_FRAME_BORDER_THICKNESS,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DEFAULT, DWMWCP_DONOTROUND,
    DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowPlacement,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsHungAppWindow,
    IsIconic, IsWindow, IsWindowVisible, IsZoomed, SendMessageTimeoutW, SetWindowPlacement,
    SetWindowPos, ShowWindow, GWL_EXSTYLE, GWL_STYLE, GW_OWNER, SMTO_ABORTIFHUNG, SMTO_BLOCK,
    SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_RESTORE,
    SW_SHOWMAXIMIZED, SW_SHOWNORMAL, WINDOWPLACEMENT, WM_NULL, WS_CAPTION, WS_CHILD,
    WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP, WS_THICKFRAME,
};

use crate::core::geometry::{grown_frame, same_frame, Rect};
use crate::core::monitor::MonitorRect;
use crate::win32::dpi::{enumerate_monitors, monitor_for_window, primary_monitor, rect_from_win32};
use crate::win32::elevation::is_elevated;
use crate::win32::{lock_or_recover, OwnedHandle};

/// Safety cap (in physical pixels) on `DWMWA_VISIBLE_FRAME_BORDER_THICKNESS`
/// outward edge expansion so malformed drivers or exotic themes cannot push a
/// snapped window far off-screen.
pub const MAX_VISIBLE_BORDER_COMPENSATION_PX: i32 = 4;

fn squared_corners_set() -> &'static Mutex<HashSet<isize>> {
    static SET: OnceLock<Mutex<HashSet<isize>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

fn transition_disable_counts() -> &'static Mutex<HashMap<isize, usize>> {
    static COUNTS: OnceLock<Mutex<HashMap<isize, usize>>> = OnceLock::new();
    COUNTS.get_or_init(|| Mutex::new(HashMap::new()))
}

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
/// for `hwnd` (`DWMWA_TRANSITIONS_FORCEDISABLED = TRUE`) with per-HWND
/// reference counting so nested guards (e.g. `ConcealGuard` + `place_window`)
/// only restore `FALSE` once the outermost guard drops.
pub struct TransitionGuard {
    hwnd: HWND,
}

impl TransitionGuard {
    pub fn new(hwnd: HWND) -> Self {
        if !hwnd.0.is_null() {
            let raw = hwnd.0 as isize;
            let mut counts = lock_or_recover(transition_disable_counts());
            let entry = counts.entry(raw).or_insert(0);
            *entry += 1;
            if *entry == 1 {
                let disable = BOOL(1);
                // SAFETY: Holding `counts` across `DwmSetWindowAttribute` serializes
                // 0->1 and 1->0 transitions so a concurrent drop can never re-enable
                // transitions after a new guard incremented the count.
                unsafe {
                    let _ = DwmSetWindowAttribute(
                        hwnd,
                        DWMWA_TRANSITIONS_FORCEDISABLED,
                        (&disable as *const BOOL).cast::<c_void>(),
                        size_of::<BOOL>() as u32,
                    );
                }
            }
        }
        Self { hwnd }
    }
}

impl Drop for TransitionGuard {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            let raw = self.hwnd.0 as isize;
            let mut counts = lock_or_recover(transition_disable_counts());
            let should_enable = if let Some(count) = counts.get_mut(&raw) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    counts.remove(&raw);
                    true
                } else {
                    false
                }
            } else {
                true
            };
            if should_enable && is_valid_window(self.hwnd) {
                let enable = BOOL(0);
                // SAFETY: Serialized under `counts` against concurrent `TransitionGuard::new`;
                // `enable` is a valid stack `BOOL` matching `DWMWA_TRANSITIONS_FORCEDISABLED`.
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
}

/// Returns the current foreground window if valid.
pub fn foreground_window() -> Option<HWND> {
    // SAFETY: `GetForegroundWindow` is a read-only Win32 query with no preconditions.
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
    // SAFETY: `IsWindow` safely validates any arbitrary `HWND`.
    !hwnd.0.is_null() && unsafe { IsWindow(hwnd).as_bool() }
}

/// Returns `true` if `hwnd` is a valid window whose message queue responds
/// within a short timeout (guards synchronous cross-process calls like
/// `PrintWindow` against hung applications).
pub fn is_window_responsive(hwnd: HWND) -> bool {
    if !is_valid_window(hwnd) {
        return false;
    }
    // SAFETY: `IsHungAppWindow` accepts any valid HWND.
    if unsafe { IsHungAppWindow(hwnd).as_bool() } {
        return false;
    }
    let mut result: usize = 0;
    // SAFETY: `WM_NULL` with a 25 ms `SMTO_ABORTIFHUNG | SMTO_BLOCK` timeout is a
    // standard non-mutating liveness probe; `result` is valid stack storage.
    let sent = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            25,
            Some(&mut result),
        )
    };
    sent.0 != 0
}

/// Returns `true` if `hwnd` is currently maximized (`IsZoomed`).
#[inline]
pub fn is_maximized(hwnd: HWND) -> bool {
    // SAFETY: `IsZoomed` is called after `is_valid_window` confirms `hwnd` is non-null.
    is_valid_window(hwnd) && unsafe { IsZoomed(hwnd).as_bool() }
}

/// Returns `true` if `hwnd` is currently minimized (`IsIconic`).
#[inline]
pub fn is_minimized(hwnd: HWND) -> bool {
    // SAFETY: `IsIconic` is called after `is_valid_window` confirms `hwnd` is non-null.
    is_valid_window(hwnd) && unsafe { IsIconic(hwnd).as_bool() }
}

/// Returns `true` if `hwnd` has a resizing border (`WS_THICKFRAME`).
#[inline]
pub fn is_resizable(hwnd: HWND) -> bool {
    if !is_valid_window(hwnd) {
        return false;
    }
    // SAFETY: `GetWindowLongW(hwnd, GWL_STYLE)` is a read-only window style query.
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
    // SAFETY: `cloaked` is a stack `u32` matching `DWMWA_CLOAKED`'s expected attribute size.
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
    // SAFETY: `buf` is a writable UTF-16 stack buffer whose length is passed via slice.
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
    // SAFETY: `GetWindowTextLengthW` is a read-only Win32 query on a valid HWND.
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize) + 1];
    // SAFETY: `buf` has capacity `len + 1` UTF-16 code units for `GetWindowTextW`.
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
    // SAFETY: `pid` is valid stack storage for `GetWindowThreadProcessId`.
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return false;
    }

    // SAFETY: Opening a process with `PROCESS_QUERY_LIMITED_INFORMATION`; wrapped in `OwnedHandle`.
    let proc_handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => OwnedHandle(h),
        Err(e) => {
            return e.code() == ERROR_ACCESS_DENIED.to_hresult();
        }
    };

    let mut token_raw = HANDLE::default();
    // SAFETY: `proc_handle.0` is a valid opened process handle; `token_raw` receives an owned token.
    if let Err(e) = unsafe { OpenProcessToken(proc_handle.0, TOKEN_QUERY, &mut token_raw) } {
        return e.code() == ERROR_ACCESS_DENIED.to_hresult();
    }
    let token = OwnedHandle(token_raw);

    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned_len: u32 = 0;
    // SAFETY: `token.0` is an open queryable token handle and `elevation` matches `TokenElevation`.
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
    // SAFETY: `rect` is valid stack storage for `GetWindowRect`.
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
    // SAFETY: `rect` is a stack `RECT` matching `DWMWA_EXTENDED_FRAME_BOUNDS`.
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

/// Queries Windows 11's translucent visible outer frame border thickness
/// (`DWMWA_VISIBLE_FRAME_BORDER_THICKNESS`, typically 1 px at 96 DPI),
/// clamped to `0..=MAX_VISIBLE_BORDER_COMPENSATION_PX`. Returns `0` on
/// Windows 10 or when unsupported.
pub fn visible_frame_border_thickness(hwnd: HWND) -> i32 {
    if !is_valid_window(hwnd) {
        return 0;
    }
    let mut thickness: u32 = 0;
    // SAFETY: `thickness` is a stack `u32` matching `DWMWA_VISIBLE_FRAME_BORDER_THICKNESS`.
    let res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_VISIBLE_FRAME_BORDER_THICKNESS,
            (&mut thickness as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    };
    if res.is_ok() {
        (thickness.min(MAX_VISIBLE_BORDER_COMPENSATION_PX as u32)) as i32
    } else {
        0
    }
}

/// Expands a snapped (non-maximized) target rectangle outward by `border` px
/// on edges that do **not** cross a shared inter-monitor boundary onto an
/// adjacent display.
///
/// On Windows 11, `DWMWA_EXTENDED_FRAME_BOUNDS` includes a 1 px translucent
/// outer border (`DWMWA_VISIBLE_FRAME_BORDER_THICKNESS`) on all 4 sides.
/// Pushing that 1 px translucent border off outer screen edges, behind the
/// taskbar, and over interior seams eliminates visible wallpaper bleed at
/// monitor edges and the 2 px seam between adjacent snapped windows while
/// never spilling onto a neighbouring monitor.
pub fn flush_border_adjusted_rect(
    target_visible: Rect,
    monitor_work_area: Rect,
    monitors: &[MonitorRect],
    border: i32,
) -> Rect {
    let border = border.clamp(0, MAX_VISIBLE_BORDER_COMPENSATION_PX);
    if border == 0 || target_visible.width <= 0 || target_visible.height <= 0 {
        return target_visible;
    }

    // Locate the destination monitor in `monitors` (prefer exact work-area
    // match, fall back to largest intersection area).
    let target_mon = monitors
        .iter()
        .find(|m| m.work_area == monitor_work_area)
        .or_else(|| {
            monitors
                .iter()
                .max_by_key(|m| m.bounds.intersection_area(target_visible))
                .filter(|m| m.bounds.intersection_area(target_visible) > 0)
        });

    let (shared_left, shared_right, shared_top, shared_bottom) = if let Some(mon) = target_mon {
        let on_bounds_left = target_visible.left() <= mon.bounds.left();
        let on_bounds_right = target_visible.right() >= mon.bounds.right();
        let on_bounds_top = target_visible.top() <= mon.bounds.top();
        let on_bounds_bottom = target_visible.bottom() >= mon.bounds.bottom();

        let shared_l = on_bounds_left
            && monitors.iter().any(|o| {
                o.id != mon.id
                    && (o.bounds.right() - mon.bounds.left()).abs() <= 1
                    && spans_overlap(
                        o.bounds.top(),
                        o.bounds.bottom(),
                        target_visible.top(),
                        target_visible.bottom(),
                    )
            });
        let shared_r = on_bounds_right
            && monitors.iter().any(|o| {
                o.id != mon.id
                    && (o.bounds.left() - mon.bounds.right()).abs() <= 1
                    && spans_overlap(
                        o.bounds.top(),
                        o.bounds.bottom(),
                        target_visible.top(),
                        target_visible.bottom(),
                    )
            });
        let shared_t = on_bounds_top
            && monitors.iter().any(|o| {
                o.id != mon.id
                    && (o.bounds.bottom() - mon.bounds.top()).abs() <= 1
                    && spans_overlap(
                        o.bounds.left(),
                        o.bounds.right(),
                        target_visible.left(),
                        target_visible.right(),
                    )
            });
        let shared_b = on_bounds_bottom
            && monitors.iter().any(|o| {
                o.id != mon.id
                    && (o.bounds.top() - mon.bounds.bottom()).abs() <= 1
                    && spans_overlap(
                        o.bounds.left(),
                        o.bounds.right(),
                        target_visible.left(),
                        target_visible.right(),
                    )
            });
        (shared_l, shared_r, shared_t, shared_b)
    } else {
        (false, false, false, false)
    };

    let expand_left = if shared_left { 0 } else { border };
    let expand_top = if shared_top { 0 } else { border };
    let expand_right = if shared_right { 0 } else { border };
    let expand_bottom = if shared_bottom { 0 } else { border };

    Rect {
        x: target_visible.x - expand_left,
        y: target_visible.y - expand_top,
        width: target_visible.width + expand_left + expand_right,
        height: target_visible.height + expand_top + expand_bottom,
    }
}

#[inline]
fn spans_overlap(a_start: i32, a_end: i32, b_start: i32, b_end: i32) -> bool {
    a_start < b_end && b_start < a_end
}

/// Sets or restores Windows 11's `DWMWA_WINDOW_CORNER_PREFERENCE` on `hwnd`
/// so snapped halves/quarters have flush square corners (`DWMWCP_DONOTROUND`)
/// and untiled/restored windows regain their default rounded corners
/// (`DWMWCP_DEFAULT`).
///
/// Degrades gracefully (returns `false`) on Windows 10 or if DWM rejects
/// cross-process modification (`E_ACCESSDENIED`). Tracks only HWNDs we
/// actually modified so [`restore_window_corners`] and
/// [`restore_all_window_corners`] never clobber untouched windows.
pub fn set_snapped_corners(hwnd: HWND, snapped: bool) -> bool {
    if !is_valid_window(hwnd) {
        lock_or_recover(squared_corners_set()).remove(&(hwnd.0 as isize));
        return false;
    }

    let raw = hwnd.0 as isize;
    if snapped {
        let pref: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_DONOTROUND;
        // SAFETY: `pref` is a stack `DWM_WINDOW_CORNER_PREFERENCE` for `DWMWA_WINDOW_CORNER_PREFERENCE`.
        let res = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&pref as *const DWM_WINDOW_CORNER_PREFERENCE).cast::<c_void>(),
                size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
            )
        };
        if res.is_ok() {
            let mut set = lock_or_recover(squared_corners_set());
            set.insert(raw);
            if set.len() > 64 {
                set.retain(|&h| is_valid_window(HWND(h as *mut c_void)));
            }
            true
        } else {
            false
        }
    } else {
        let was_tracked = lock_or_recover(squared_corners_set()).remove(&raw);
        if !was_tracked {
            return false;
        }
        let pref: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_DEFAULT;
        // SAFETY: `pref` is a stack `DWM_WINDOW_CORNER_PREFERENCE` restoring default corners.
        unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&pref as *const DWM_WINDOW_CORNER_PREFERENCE).cast::<c_void>(),
                size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
            )
            .is_ok()
        }
    }
}

/// Restores default Windows 11 rounded corners on `hwnd` if `wws` previously
/// squared them during snapping. Safe to call on any HWND (no-op if untouched).
pub fn restore_window_corners(hwnd: HWND) {
    let _ = set_snapped_corners(hwnd, false);
}

/// Restores default Windows 11 rounded corners on all windows whose corners
/// were squared by `wws` (called on clean shutdown).
pub fn restore_all_window_corners() {
    let tracked: Vec<isize> = lock_or_recover(squared_corners_set()).drain().collect();
    let pref: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_DEFAULT;
    for raw in tracked {
        let hwnd = HWND(raw as *mut c_void);
        if is_valid_window(hwnd) {
            // SAFETY: `pref` is valid stack storage for `DWMWA_WINDOW_CORNER_PREFERENCE`.
            unsafe {
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    (&pref as *const DWM_WINDOW_CORNER_PREFERENCE).cast::<c_void>(),
                    size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
                );
            }
        }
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

/// Pure fullscreen geometry check: returns `true` when `vis` covers full
/// `mon.bounds` and either lacks full `WS_CAPTION` (standard borderless
/// fullscreen) or covers a monitor with a visible taskbar (`work_area` inset
/// from `bounds` by >= 16 px, catching fullscreen-exit transition states where
/// `WS_CAPTION` is restored before `SetWindowPos` shrinks off the taskbar).
#[inline]
pub(crate) fn is_fullscreen_bounds(vis: Rect, mon: MonitorRect, has_caption: bool) -> bool {
    if !covers_rect(vis, mon.bounds) {
        return false;
    }
    if !has_caption {
        return true;
    }
    let taskbar_h = mon.bounds.height - mon.work_area.height;
    let taskbar_w = mon.bounds.width - mon.work_area.width;
    taskbar_h >= 16 || taskbar_w >= 16
}

/// Returns `true` if `hwnd` appears to be a fullscreen window (either borderless
/// fullscreen without full `WS_CAPTION`, or covering full monitor bounds across
/// a visible taskbar during a fullscreen enter/exit transition).
pub(crate) fn is_borderless_fullscreen(hwnd: HWND) -> bool {
    if !is_valid_window(hwnd) {
        return false;
    }
    // SAFETY: `GetWindowLongW(hwnd, GWL_STYLE)` is a read-only style query.
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    let has_caption = (style & WS_CAPTION.0) == WS_CAPTION.0;
    let Some(vis) = visible_rect(hwnd) else {
        return false;
    };
    let Some(mon) = monitor_for_window(hwnd) else {
        return false;
    };
    is_fullscreen_bounds(vis, mon, has_caption)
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
    // SAFETY: `IsWindowVisible` and `IsIconic` are read-only Win32 window queries.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
    }

    // SAFETY: `GetWindowLongW` is a read-only Win32 style query on a valid HWND.
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    // SAFETY: `GetWindowLongW` is a read-only Win32 extended-style query on a valid HWND.
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;

    if (style & WS_CHILD.0) != 0 {
        return false;
    }
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 || (ex_style & WS_EX_NOACTIVATE.0) != 0 {
        return false;
    }

    // Skip owned popups/dialogs unless explicitly marked WS_EX_APPWINDOW.
    // SAFETY: `GetWindow(hwnd, GW_OWNER)` is a read-only Win32 hierarchy query.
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

fn primary_work_origin(monitors: Option<&[MonitorRect]>) -> (i32, i32) {
    if let Some(mons) = monitors {
        if let Some(primary) = mons.iter().find(|m| m.primary) {
            return (primary.work_area.x, primary.work_area.y);
        }
    }
    primary_monitor()
        .map(|m| (m.work_area.x, m.work_area.y))
        .unwrap_or((0, 0))
}

/// Converts a screen-coordinate rectangle into `WINDOWPLACEMENT::rcNormalPosition`
/// workspace coordinates (offset by the primary monitor's work-area origin),
/// reusing an already-enumerated monitor slice when available.
pub(crate) fn screen_to_workspace_rect_with_monitors(
    screen: Rect,
    monitors: Option<&[MonitorRect]>,
) -> RECT {
    let (ox, oy) = primary_work_origin(monitors);
    RECT {
        left: screen.x - ox,
        top: screen.y - oy,
        right: screen.x + screen.width - ox,
        bottom: screen.y + screen.height - oy,
    }
}

/// Converts a screen-coordinate rectangle into `WINDOWPLACEMENT::rcNormalPosition`
/// workspace coordinates (offset by the primary monitor's work-area origin).
pub(crate) fn screen_to_workspace_rect(screen: Rect) -> RECT {
    screen_to_workspace_rect_with_monitors(screen, None)
}

/// Converts a `WINDOWPLACEMENT::rcNormalPosition` workspace-coordinate rectangle
/// back into screen coordinates.
fn workspace_to_screen_rect(ws: RECT) -> Rect {
    let (ox, oy) = primary_work_origin(None);
    Rect {
        x: ws.left + ox,
        y: ws.top + oy,
        width: (ws.right - ws.left).max(0),
        height: (ws.bottom - ws.top).max(0),
    }
}

/// Reads the window's saved floating (normal/restored) visible rectangle from
/// `GetWindowPlacement` (`rcNormalPosition`), converted to screen coordinates
/// and adjusted for invisible Win11 frame borders.
/// Useful for preserving a maximized window's pre-maximize floating dimensions
/// before unmaximizing/snapping it.
pub fn normal_rect(hwnd: HWND) -> Option<Rect> {
    if !is_valid_window(hwnd) {
        return None;
    }
    let mut wp = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: `wp.length` is set to `size_of::<WINDOWPLACEMENT>()` on valid stack storage.
    unsafe { GetWindowPlacement(hwnd, &mut wp) }.ok()?;
    let raw = workspace_to_screen_rect(wp.rcNormalPosition);
    if raw.width <= 0 || raw.height <= 0 {
        return None;
    }
    let mut insets = frame_insets(hwnd);
    if is_maximized(hwnd) {
        insets.top = 0;
    }
    let vis_w = raw.width - insets.left - insets.right;
    let vis_h = raw.height - insets.top - insets.bottom;
    if vis_w > 0 && vis_h > 0 {
        Some(Rect::new(
            raw.x + insets.left,
            raw.y + insets.top,
            vis_w,
            vis_h,
        ))
    } else {
        Some(raw)
    }
}

/// Computes a safe visible floating rectangle inside `monitor_work_area` for
/// `WINDOWPLACEMENT::rcNormalPosition` when a window is maximized.
///
/// - Preserves `floating_visible`'s size (clamped to `monitor_work_area`).
/// - Keeps `floating_visible`'s position (clamped inside `monitor_work_area`)
///   when its center already lies on that monitor.
/// - Centers the preserved size inside `monitor_work_area` when maximizing on
///   a different monitor so `SetWindowPlacement(..., SW_SHOWMAXIMIZED)` stays
///   pinned to the destination monitor.
pub fn resolve_maximized_normal_rect(floating_visible: Rect, monitor_work_area: Rect) -> Rect {
    let max_w = monitor_work_area.width.max(1);
    let max_h = monitor_work_area.height.max(1);
    let w = floating_visible.width.clamp(1, max_w);
    let h = floating_visible.height.clamp(1, max_h);

    let cx = floating_visible.x + floating_visible.width / 2;
    let cy = floating_visible.y + floating_visible.height / 2;
    let on_monitor = cx >= monitor_work_area.left()
        && cx < monitor_work_area.right()
        && cy >= monitor_work_area.top()
        && cy < monitor_work_area.bottom();

    let (x, y) = if on_monitor {
        let min_x = monitor_work_area.left();
        let max_x = (monitor_work_area.right() - w).max(min_x);
        let min_y = monitor_work_area.top();
        let max_y = (monitor_work_area.bottom() - h).max(min_y);
        (
            floating_visible.x.clamp(min_x, max_x),
            floating_visible.y.clamp(min_y, max_y),
        )
    } else {
        (
            monitor_work_area.x + (monitor_work_area.width - w) / 2,
            monitor_work_area.y + (monitor_work_area.height - h) / 2,
        )
    };

    Rect::new(x, y, w, h)
}

fn sync_maximized_normal_rect_with_insets(
    hwnd: HWND,
    floating_visible: Rect,
    monitor_work_area: Rect,
    insets: FrameInsets,
    monitors: Option<&[MonitorRect]>,
) -> bool {
    if !is_valid_window(hwnd) || !is_maximized(hwnd) || is_borderless_fullscreen(hwnd) {
        return false;
    }
    if floating_visible.width <= 0 || floating_visible.height <= 0 {
        return false;
    }

    let target_vis = resolve_maximized_normal_rect(floating_visible, monitor_work_area);
    let target_raw = compensate_for_insets(target_vis, insets);
    let target_ws = screen_to_workspace_rect_with_monitors(target_raw, monitors);

    let mut wp = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: `wp.length` matches `size_of::<WINDOWPLACEMENT>()` on stack storage.
    if unsafe { GetWindowPlacement(hwnd, &mut wp) }.is_err() {
        return false;
    }

    let cur = wp.rcNormalPosition;
    if (cur.left - target_ws.left).abs() <= 2
        && (cur.top - target_ws.top).abs() <= 2
        && (cur.right - target_ws.right).abs() <= 2
        && (cur.bottom - target_ws.bottom).abs() <= 2
    {
        return false;
    }

    let _guard = TransitionGuard::new(hwnd);
    wp.rcNormalPosition = target_ws;
    wp.showCmd = SW_SHOWMAXIMIZED.0 as u32;
    // SAFETY: `wp` was retrieved via `GetWindowPlacement` and updated with valid coordinates.
    unsafe { SetWindowPlacement(hwnd, &wp) }.is_ok()
}

/// Repairs a maximized window's `WINDOWPLACEMENT::rcNormalPosition` so native
/// restore (`[]`, titlebar double-click, custom-titlebar drag-from-maximize,
/// or app restart) returns to `floating_visible` instead of an intermediate
/// snapped half/quarter (such as the Top half from pressing `Win+Up` twice).
pub fn sync_maximized_normal_rect(
    hwnd: HWND,
    floating_visible: Rect,
    monitor_work_area: Rect,
) -> bool {
    if !is_valid_window(hwnd) || !is_maximized(hwnd) {
        return false;
    }
    let mut insets = frame_insets(hwnd);
    insets.top = 0;
    sync_maximized_normal_rect_with_insets(hwnd, floating_visible, monitor_work_area, insets, None)
}

/// Non-blocking variant of [`set_window_visible_rect`] using `SWP_ASYNCWINDOWPOS`
/// so reverting a small frame slip on another thread's window can never stall
/// the caller (e.g. the drag tracker shutdown path) if the target hangs.
pub(crate) fn set_window_visible_rect_async(hwnd: HWND, target_visible: Rect) -> bool {
    if !is_valid_window(hwnd) {
        return false;
    }
    let insets = frame_insets(hwnd);
    let raw = compensate_for_insets(target_visible, insets);
    // SAFETY: `SetWindowPos` with `SWP_ASYNCWINDOWPOS` posts the geometry update
    // to the owning thread asynchronously without blocking the calling thread.
    unsafe {
        SetWindowPos(
            hwnd,
            HWND::default(),
            raw.x,
            raw.y,
            raw.width,
            raw.height,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        )
        .is_ok()
    }
}

/// Moves and resizes a restored (non-maximized) window so its visible DWM
/// frame lands on `target_visible`, compensating for invisible borders and
/// restoring default rounded corners if the window was previously snapped.
pub fn set_window_visible_rect(hwnd: HWND, target_visible: Rect) -> Result<Rect, String> {
    if !is_valid_window(hwnd) {
        return Err("window handle is invalid".to_string());
    }
    restore_window_corners(hwnd);
    let insets = frame_insets(hwnd);
    let raw = compensate_for_insets(target_visible, insets);
    // SAFETY: `SetWindowPos` repositions a validated HWND using documented flags.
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
/// Enumerates monitors automatically for shared-edge awareness; callers that
/// already have an up-to-date monitor slice can call
/// [`place_window_with_monitors`].
pub fn place_window(
    hwnd: HWND,
    target_visible: Rect,
    monitor_work_area: Rect,
    maximize: bool,
) -> Result<PlacementResult, String> {
    let monitors = enumerate_monitors();
    place_window_with_restore(
        hwnd,
        target_visible,
        monitor_work_area,
        &monitors,
        maximize,
        None,
    )
}

/// Places `hwnd` cleanly at `target_visible` on the monitor whose work area is
/// `monitor_work_area`, optionally maximizing it for `FULL`.
pub fn place_window_with_monitors(
    hwnd: HWND,
    target_visible: Rect,
    monitor_work_area: Rect,
    monitors: &[MonitorRect],
    maximize: bool,
) -> Result<PlacementResult, String> {
    place_window_with_restore(
        hwnd,
        target_visible,
        monitor_work_area,
        monitors,
        maximize,
        None,
    )
}

fn place_maximized(
    hwnd: HWND,
    monitor_work_area: Rect,
    monitors: &[MonitorRect],
    was_maximized: bool,
    was_minimized: bool,
    restore_normal_rect: Option<Rect>,
) -> Result<PlacementResult, String> {
    restore_window_corners(hwnd);

    let restored_insets = if was_maximized || was_minimized {
        let mut i = frame_insets(hwnd);
        i.top = 0;
        i
    } else {
        frame_insets(hwnd)
    };

    let on_target_monitor =
        monitor_for_window(hwnd).is_some_and(|m| m.work_area == monitor_work_area);

    if was_maximized && !was_minimized && on_target_monitor {
        if let Some(floating) = restore_normal_rect {
            let _ = sync_maximized_normal_rect_with_insets(
                hwnd,
                floating,
                monitor_work_area,
                restored_insets,
                Some(monitors),
            );
        }
        let cur = visible_rect(hwnd).unwrap_or(monitor_work_area);
        return Ok(PlacementResult {
            visible_rect: cur,
            maximized: true,
            min_size_clamped: false,
        });
    }

    if !on_target_monitor || was_maximized || was_minimized {
        let mut wp = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        let current_raw = raw_rect(hwnd);
        if was_maximized || was_minimized {
            // SAFETY: `wp.length` matches `size_of::<WINDOWPLACEMENT>()`.
            if unsafe { GetWindowPlacement(hwnd, &mut wp) }.is_ok() {
                let target_float = if let Some(floating) = restore_normal_rect {
                    let vis = resolve_maximized_normal_rect(floating, monitor_work_area);
                    compensate_for_insets(vis, restored_insets)
                } else {
                    let norm_w = (wp.rcNormalPosition.right - wp.rcNormalPosition.left).max(200);
                    let norm_h = (wp.rcNormalPosition.bottom - wp.rcNormalPosition.top).max(150);
                    let clamped_w = norm_w.min(monitor_work_area.width.max(1));
                    let clamped_h = norm_h.min(monitor_work_area.height.max(1));
                    Rect::new(
                        monitor_work_area.x + (monitor_work_area.width - clamped_w) / 2,
                        monitor_work_area.y + (monitor_work_area.height - clamped_h) / 2,
                        clamped_w,
                        clamped_h,
                    )
                };
                wp.rcNormalPosition =
                    screen_to_workspace_rect_with_monitors(target_float, Some(monitors));
                wp.showCmd = SW_SHOWNORMAL.0 as u32;
                // SAFETY: `wp` is valid placement data for `hwnd`.
                let _ = unsafe { SetWindowPlacement(hwnd, &wp) };
            }
            if is_maximized(hwnd) || is_minimized(hwnd) {
                // SAFETY: `ShowWindow(hwnd, SW_RESTORE)` is safe on a validated HWND.
                unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
            }
        } else if !on_target_monitor {
            let preferred_raw = restore_normal_rect.map(|floating| {
                let vis = resolve_maximized_normal_rect(floating, monitor_work_area);
                compensate_for_insets(vis, restored_insets)
            });
            let (cur_w, cur_h) = preferred_raw
                .or(current_raw)
                .map(|r| (r.width, r.height))
                .unwrap_or((monitor_work_area.width / 2, monitor_work_area.height / 2));
            let fits = preferred_raw.is_none()
                && cur_w <= monitor_work_area.width
                && cur_h <= monitor_work_area.height;
            let dest_w = cur_w.min(monitor_work_area.width.max(1));
            let dest_h = cur_h.min(monitor_work_area.height.max(1));
            let dest_x = monitor_work_area.x + (monitor_work_area.width - dest_w) / 2;
            let dest_y = monitor_work_area.y + (monitor_work_area.height - dest_h) / 2;
            let flags = if fits {
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSIZE
            } else {
                SWP_NOZORDER | SWP_NOACTIVATE
            };
            // SAFETY: Moves `hwnd` onto destination monitor prior to maximizing.
            unsafe {
                SetWindowPos(hwnd, HWND::default(), dest_x, dest_y, dest_w, dest_h, flags)
                    .map_err(|e| format!("SetWindowPos (move before maximize) failed: {e}"))?;
            }
        }
    }

    // SAFETY: Maximizes the validated window on its target monitor.
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWMAXIMIZED);
    }
    if let Some(floating) = restore_normal_rect {
        let _ = sync_maximized_normal_rect_with_insets(
            hwnd,
            floating,
            monitor_work_area,
            restored_insets,
            Some(monitors),
        );
    }
    let final_vis = visible_rect(hwnd).unwrap_or(monitor_work_area);
    Ok(PlacementResult {
        visible_rect: final_vis,
        maximized: is_maximized(hwnd),
        min_size_clamped: false,
    })
}

fn place_snapped(
    hwnd: HWND,
    target_visible: Rect,
    monitor_work_area: Rect,
    monitors: &[MonitorRect],
    was_maximized: bool,
    was_minimized: bool,
) -> Result<PlacementResult, String> {
    let mut visible_border = visible_frame_border_thickness(hwnd);
    let mut desired_visible =
        flush_border_adjusted_rect(target_visible, monitor_work_area, monitors, visible_border);

    // Unmaximize / unminimize cleanly without flashing the old floating rect.
    if was_maximized || was_minimized {
        let mut wp = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: `wp.length` matches `size_of::<WINDOWPLACEMENT>()`.
        if unsafe { GetWindowPlacement(hwnd, &mut wp) }.is_ok() {
            let mut est_insets = if was_minimized {
                FrameInsets::default()
            } else {
                frame_insets(hwnd)
            };
            if was_maximized {
                est_insets.top = 0;
            }
            let est_raw = compensate_for_insets(desired_visible, est_insets);
            wp.rcNormalPosition = screen_to_workspace_rect_with_monitors(est_raw, Some(monitors));
            wp.showCmd = SW_SHOWNORMAL.0 as u32;
            // SAFETY: `wp` contains valid placement data for `hwnd`.
            let _ = unsafe { SetWindowPlacement(hwnd, &wp) };
        }
        if is_maximized(hwnd) || is_minimized(hwnd) {
            // SAFETY: `ShowWindow(hwnd, SW_RESTORE)` restores the window out of max/min state.
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
        }
        // Re-query border thickness only after unmaximize/unminimize since
        // maximized/minimized windows can report different border metrics until restored.
        visible_border = visible_frame_border_thickness(hwnd);
        desired_visible =
            flush_border_adjusted_rect(target_visible, monitor_work_area, monitors, visible_border);
    }

    // Square corners on snapped halves/quarters to match native Win11 Snap and
    // eliminate triangular corner wallpaper gaps. Track whether we newly applied
    // it so we can roll back cleanly if SetWindowPos fails.
    let was_squared_before = lock_or_recover(squared_corners_set()).contains(&(hwnd.0 as isize));
    let newly_squared = !was_squared_before && set_snapped_corners(hwnd, true);

    // Pass 1: apply compensated target rect.
    let insets1 = frame_insets(hwnd);
    let raw1 = compensate_for_insets(desired_visible, insets1);
    // SAFETY: Positions a validated top-level window using documented `SetWindowPos` flags.
    let pass1 = unsafe {
        SetWindowPos(
            hwnd,
            HWND::default(),
            raw1.x,
            raw1.y,
            raw1.width,
            raw1.height,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        )
    };
    if let Err(e) = pass1 {
        if newly_squared {
            let _ = set_snapped_corners(hwnd, false);
        }
        return Err(format!("SetWindowPos (pass 1) failed: {e}"));
    }

    // Pass 2 (mixed-DPI crossing & exact error-feedback verification):
    // re-read frame insets, border thickness, and actual visible rect after
    // landing on the target monitor. If DPI changed insets/border or actual
    // visible bounds differ by even 1 px, re-apply once.
    let visible_border2 = visible_frame_border_thickness(hwnd);
    let desired_visible2 =
        flush_border_adjusted_rect(target_visible, monitor_work_area, monitors, visible_border2);
    let insets2 = frame_insets(hwnd);
    let mut actual_vis = visible_rect(hwnd).unwrap_or(desired_visible2);
    if insets2 != insets1
        || desired_visible2 != desired_visible
        || !same_frame(actual_vis, desired_visible2, 0)
    {
        let raw2 = compensate_for_insets(desired_visible2, insets2);
        // SAFETY: Re-applies compensated bounds after DPI/inset change on a validated HWND.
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
        actual_vis = visible_rect(hwnd).unwrap_or(desired_visible2);
    }

    // Detect minimum-size clamping and reposition using core::geometry::grown_frame
    // so the window stays pinned to its monitor edge(s) and grows inward.
    let mut min_size_clamped = false;
    if actual_vis.width > desired_visible2.width + 3
        || actual_vis.height > desired_visible2.height + 3
    {
        min_size_clamped = true;
        if let Some(grown) = grown_frame(target_visible, monitor_work_area, actual_vis.size()) {
            let grown_flush =
                flush_border_adjusted_rect(grown, monitor_work_area, monitors, visible_border2);
            if !same_frame(actual_vis, grown_flush, 1) {
                let insets3 = frame_insets(hwnd);
                let raw3 = compensate_for_insets(grown_flush, insets3);
                // SAFETY: Repositions a min-size-clamped window flush to its target edges.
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
                actual_vis = visible_rect(hwnd).unwrap_or(grown_flush);
            }
        }
    }

    Ok(PlacementResult {
        visible_rect: actual_vis,
        maximized: is_maximized(hwnd),
        min_size_clamped,
    })
}

/// Places `hwnd` cleanly at `target_visible` on the monitor whose work area is
/// `monitor_work_area`, optionally maximizing it for `FULL`.
///
/// When `maximize` is `true` and `restore_normal_rect` is `Some(floating)`,
/// restores `WINDOWPLACEMENT::rcNormalPosition` to `floating` so unmaximizing
/// (via drag-down, Restore button, double-click, or app restart) returns to the
/// window's pre-snap floating size instead of an intermediate snapped half/quarter.
pub fn place_window_with_restore(
    hwnd: HWND,
    target_visible: Rect,
    monitor_work_area: Rect,
    monitors: &[MonitorRect],
    maximize: bool,
    restore_normal_rect: Option<Rect>,
) -> Result<PlacementResult, String> {
    if !is_valid_window(hwnd) {
        return Err("window handle is invalid".to_string());
    }

    let _transition_guard = TransitionGuard::new(hwnd);
    let was_maximized = is_maximized(hwnd);
    let was_minimized = is_minimized(hwnd);

    if maximize {
        place_maximized(
            hwnd,
            monitor_work_area,
            monitors,
            was_maximized,
            was_minimized,
            restore_normal_rect,
        )
    } else {
        place_snapped(
            hwnd,
            target_visible,
            monitor_work_area,
            monitors,
            was_maximized,
            was_minimized,
        )
    }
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

    #[test]
    fn flush_border_expands_all_four_edges_on_single_monitor() {
        let mon = MonitorRect {
            id: 1,
            bounds: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1032),
            scale_dpi: 96,
            primary: true,
        };
        let left_half = Rect::new(0, 0, 960, 1032);
        assert_eq!(
            flush_border_adjusted_rect(left_half, mon.work_area, &[mon], 1),
            Rect::new(-1, -1, 962, 1034)
        );

        let right_half = Rect::new(960, 0, 960, 1032);
        assert_eq!(
            flush_border_adjusted_rect(right_half, mon.work_area, &[mon], 1),
            Rect::new(959, -1, 962, 1034)
        );

        // Zero border is a no-op; border > MAX is capped.
        assert_eq!(
            flush_border_adjusted_rect(left_half, mon.work_area, &[mon], 0),
            left_half
        );
        assert_eq!(
            flush_border_adjusted_rect(left_half, mon.work_area, &[mon], 10),
            Rect::new(
                -MAX_VISIBLE_BORDER_COMPENSATION_PX,
                -MAX_VISIBLE_BORDER_COMPENSATION_PX,
                960 + 2 * MAX_VISIBLE_BORDER_COMPENSATION_PX,
                1032 + 2 * MAX_VISIBLE_BORDER_COMPENSATION_PX
            )
        );
    }

    #[test]
    fn flush_border_never_bleeds_across_shared_inter_monitor_edge() {
        let left_mon = MonitorRect {
            id: 1,
            bounds: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1032),
            scale_dpi: 96,
            primary: true,
        };
        let right_mon = MonitorRect {
            id: 2,
            bounds: Rect::new(1920, 0, 1920, 1080),
            work_area: Rect::new(1920, 0, 1920, 1032),
            scale_dpi: 96,
            primary: false,
        };
        let monitors = [left_mon, right_mon];

        // Right half on left monitor touches shared edge at x=1920 -> do NOT expand right.
        let left_mon_right_half = Rect::new(960, 0, 960, 1032);
        assert_eq!(
            flush_border_adjusted_rect(left_mon_right_half, left_mon.work_area, &monitors, 1),
            Rect::new(959, -1, 961, 1034)
        );

        // Left half on right monitor touches shared edge at x=1920 -> do NOT expand left.
        let right_mon_left_half = Rect::new(1920, 0, 960, 1032);
        assert_eq!(
            flush_border_adjusted_rect(right_mon_left_half, right_mon.work_area, &monitors, 1),
            Rect::new(1920, -1, 961, 1034)
        );

        // Bottom edge above a vertically stacked monitor still expands behind the
        // taskbar (work_area.bottom = 1032 < bounds.bottom = 1080), while an
        // edge without taskbar directly touching the lower monitor does not.
        let top_mon = MonitorRect {
            id: 10,
            bounds: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1080),
            scale_dpi: 96,
            primary: true,
        };
        let bot_mon = MonitorRect {
            id: 11,
            bounds: Rect::new(0, 1080, 1920, 1080),
            work_area: Rect::new(0, 1080, 1920, 1032),
            scale_dpi: 96,
            primary: false,
        };
        let bot_half_top_mon = Rect::new(0, 540, 1920, 540);
        assert_eq!(
            flush_border_adjusted_rect(bot_half_top_mon, top_mon.work_area, &[top_mon, bot_mon], 1),
            Rect::new(-1, 539, 1922, 541)
        );
    }

    #[test]
    fn transition_guard_refcounts_nested_guards_per_hwnd() {
        let fake_raw: isize = 0x7FFF_1234;
        let fake_hwnd = HWND(fake_raw as *mut c_void);

        {
            let g1 = TransitionGuard::new(fake_hwnd);
            assert_eq!(
                transition_disable_counts().lock().unwrap().get(&fake_raw),
                Some(&1)
            );
            {
                let g2 = TransitionGuard::new(fake_hwnd);
                assert_eq!(
                    transition_disable_counts().lock().unwrap().get(&fake_raw),
                    Some(&2)
                );
                drop(g2);
            }
            assert_eq!(
                transition_disable_counts().lock().unwrap().get(&fake_raw),
                Some(&1)
            );
            drop(g1);
        }
        assert!(!transition_disable_counts()
            .lock()
            .unwrap()
            .contains_key(&fake_raw));
    }

    #[test]
    fn resolve_maximized_normal_rect_preserves_square_on_same_and_cross_monitor() {
        let mon1 = Rect::new(0, 0, 1920, 1032);
        let mon2 = Rect::new(1920, 0, 1920, 1032);
        let square = Rect::new(400, 120, 900, 800);

        // Same monitor: preserves exact position and square dimensions.
        assert_eq!(resolve_maximized_normal_rect(square, mon1), square);

        // Slightly off-edge on same monitor: keeps dimensions, clamps inside work area.
        let near_edge = Rect::new(1300, 300, 900, 800);
        assert_eq!(
            resolve_maximized_normal_rect(near_edge, mon1),
            Rect::new(1020, 232, 900, 800)
        );

        // Cross-monitor maximize: centers preserved 900x800 square on target monitor.
        assert_eq!(
            resolve_maximized_normal_rect(square, mon2),
            Rect::new(1920 + (1920 - 900) / 2, (1032 - 800) / 2, 900, 800)
        );

        // Smaller target monitor: clamps dimensions cleanly.
        let small = Rect::new(-1280, 0, 1280, 720);
        assert_eq!(
            resolve_maximized_normal_rect(square, small),
            Rect::new(-1280 + (1280 - 900) / 2, 0, 900, 720)
        );
    }

    #[test]
    fn fullscreen_bounds_catches_borderless_and_taskbar_covering_transitions_only() {
        let standard_mon = MonitorRect {
            id: 1,
            bounds: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1032),
            scale_dpi: 96,
            primary: true,
        };
        let autohide_mon = MonitorRect {
            id: 2,
            bounds: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1078),
            scale_dpi: 96,
            primary: true,
        };

        // Maximized on standard monitor (stops at taskbar): NOT fullscreen.
        assert!(!is_fullscreen_bounds(
            Rect::new(0, 0, 1920, 1032),
            standard_mon,
            true
        ));
        // Snapped with 1 px Win11 flush-border expansion: NOT fullscreen.
        assert!(!is_fullscreen_bounds(
            Rect::new(-1, -1, 1922, 1034),
            standard_mon,
            true
        ));
        // Fullscreen covering taskbar even when WS_CAPTION was just restored: fullscreen.
        assert!(is_fullscreen_bounds(
            Rect::new(0, 0, 1920, 1080),
            standard_mon,
            true
        ));
        // Borderless fullscreen on auto-hide taskbar monitor: fullscreen.
        assert!(is_fullscreen_bounds(
            Rect::new(0, 0, 1920, 1080),
            autohide_mon,
            false
        ));
        // Normal maximized window on auto-hide taskbar monitor (with caption): NOT fullscreen.
        assert!(!is_fullscreen_bounds(
            Rect::new(0, 0, 1920, 1080),
            autohide_mon,
            true
        ));
    }
}

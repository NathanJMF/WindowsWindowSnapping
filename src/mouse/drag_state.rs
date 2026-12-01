//! Pure, unit-testable state machines and data types for mouse drag tracking.
//!
//! Separated from Win32 hook/event plumbing (`drag_tracker.rs`) so core
//! classification, untiled geometry storage, release resolution, and coordinate
//! packing remain compact and directly testable without Win32 hooks.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Mutex;

use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    HTCAPTION, HTCLIENT, HTCLOSE, HTMAXBUTTON, HTMINBUTTON,
};

use crate::core::geometry::{Rect, Size, DEFAULT_TOLERANCE};
use crate::core::monitor::{scale_px_for_dpi, MonitorRect};
use crate::core::mouse_zones::{ZoneConfig, ZoneDwellTracker, ZoneHit};
use crate::win32::lock_or_recover;

/// Configuration for [`crate::mouse::drag_tracker::DragTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DragTrackerConfig {
    pub zones: ZoneConfig,
    /// Enable custom `WH_MOUSE_LL` + `WM_NCHITTEST(HTCAPTION)` drag-from-maximize
    /// when `WindowArrangementActive=0` (`full_disable_snap`, the default) disables
    /// Windows' native drag-from-maximize.
    pub enable_drag_from_maximize: bool,
}

impl Default for DragTrackerConfig {
    fn default() -> Self {
        Self {
            zones: ZoneConfig::default(),
            enable_drag_from_maximize: true,
        }
    }
}

/// Thread-safe per-window store of saved floating (`untiled_rect`) geometries
/// for tiled/snapped windows so dragging them out restores their pre-snap size.
#[derive(Debug, Default)]
pub struct UntiledStore {
    inner: Mutex<HashMap<isize, Rect>>,
}

impl UntiledStore {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    fn key(hwnd: HWND) -> isize {
        hwnd.0 as isize
    }

    /// Saves or overwrites the `untiled_rect` for `hwnd`.
    pub fn record(&self, hwnd: HWND, rect: Rect) {
        if rect.is_empty() || hwnd.0.is_null() {
            return;
        }
        lock_or_recover(&self.inner).insert(Self::key(hwnd), rect);
    }

    /// Saves `untiled_rect` only if `hwnd` does not already have one recorded
    /// (preserves the original floating size across chained snaps).
    pub fn record_if_absent(&self, hwnd: HWND, rect: Rect) {
        if rect.is_empty() || hwnd.0.is_null() {
            return;
        }
        lock_or_recover(&self.inner)
            .entry(Self::key(hwnd))
            .or_insert(rect);
    }

    /// Returns the saved `untiled_rect` for `hwnd`, if any.
    pub fn get(&self, hwnd: HWND) -> Option<Rect> {
        lock_or_recover(&self.inner).get(&Self::key(hwnd)).copied()
    }

    /// Removes and returns the saved `untiled_rect` for `hwnd`.
    pub fn take(&self, hwnd: HWND) -> Option<Rect> {
        lock_or_recover(&self.inner).remove(&Self::key(hwnd))
    }

    /// Clears any saved `untiled_rect` for `hwnd`.
    pub fn remove(&self, hwnd: HWND) {
        let _ = self.take(hwnd);
    }

    /// Clears all tracked windows.
    pub fn clear(&self) {
        lock_or_recover(&self.inner).clear();
    }
}

/// Classification of an interactive move/size loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragKind {
    /// Not yet moved or resized beyond jitter tolerance.
    Pending,
    /// Interactive window move drag (eligible for snap zones and untile-on-drag-out).
    Move,
    /// Interactive window resize drag (resets snap state, never triggers snap zones).
    Resize,
}

/// Pure, DPI-aware classifier distinguishing interactive moves from resizes
/// across Win32, Chromium/Electron custom titlebars, UWP, and Qt windows.
#[derive(Debug, Clone, Copy)]
pub struct MoveResizeClassifier {
    initial_rect: Rect,
    expected_size: Size,
    snapback_size: Option<Size>,
    was_maximized: bool,
    last_dpi: u32,
    kind: DragKind,
}

impl MoveResizeClassifier {
    pub fn new(initial_rect: Rect, initial_dpi: u32) -> Self {
        Self::with_maximized(initial_rect, initial_dpi, false)
    }

    pub fn with_maximized(initial_rect: Rect, initial_dpi: u32, started_maximized: bool) -> Self {
        Self {
            initial_rect,
            expected_size: initial_rect.size(),
            snapback_size: None,
            was_maximized: started_maximized,
            last_dpi: initial_dpi,
            kind: DragKind::Pending,
        }
    }

    pub fn kind(&self) -> DragKind {
        self.kind
    }

    /// Updates the expected window size (called immediately before we apply an
    /// untile-on-drag-out resize so our own restore is never mistaken for a
    /// user resize).
    pub fn expect_size(&mut self, size: Size) {
        self.expected_size = size;
    }

    /// Records the pre-untile snapped window size as a tolerated snapback size
    /// for the remainder of this move drag.
    pub fn allow_snapback_size(&mut self, size: Size) {
        self.snapback_size = Some(size);
    }

    /// Feeds the latest window rectangle and DPI, returning the updated [`DragKind`].
    pub fn observe(&mut self, current_rect: Rect, current_dpi: u32) -> DragKind {
        self.observe_with_maximized(current_rect, current_dpi, self.was_maximized)
    }

    /// Feeds the latest window rectangle, DPI, and live maximized state,
    /// returning the updated [`DragKind`].
    pub fn observe_with_maximized(
        &mut self,
        current_rect: Rect,
        current_dpi: u32,
        is_currently_maximized: bool,
    ) -> DragKind {
        if self.kind == DragKind::Resize {
            return DragKind::Resize;
        }

        // Native Windows drag-from-maximize (`WindowArrangementActive=1`) starts
        // MOVESIZESTART while maximized and unmaximizes the window ~20-40ms later.
        if self.was_maximized && !is_currently_maximized {
            self.was_maximized = false;
            self.snapback_size = Some(self.expected_size);
            self.expected_size = current_rect.size();
            if current_dpi != 0 {
                self.last_dpi = current_dpi;
            }
            self.kind = DragKind::Move;
            return self.kind;
        }

        // Cross-monitor DPI transitions trigger WM_DPICHANGED which rescales
        // width/height during a pure move drag.
        if current_dpi != 0 && self.last_dpi != 0 && current_dpi != self.last_dpi {
            self.last_dpi = current_dpi;
            self.expected_size = current_rect.size();
            self.snapback_size = None;
            if current_rect.x != self.initial_rect.x || current_rect.y != self.initial_rect.y {
                self.kind = DragKind::Move;
            }
            return self.kind;
        }

        let matches_size = |target: Size| -> bool {
            (current_rect.width - target.width).abs() <= DEFAULT_TOLERANCE
                && (current_rect.height - target.height).abs() <= DEFAULT_TOLERANCE
        };

        let size_expected =
            matches_size(self.expected_size) || self.snapback_size.is_some_and(matches_size);

        if !size_expected {
            self.kind = DragKind::Resize;
        } else if current_rect.x != self.initial_rect.x || current_rect.y != self.initial_rect.y {
            self.kind = DragKind::Move;
        }

        self.kind
    }
}

/// Converts a Win32 [`HWND`] into a `Send`-safe integer handle representation.
#[inline]
pub fn hwnd_to_raw(hwnd: HWND) -> isize {
    hwnd.0 as isize
}

/// Reconstructs a Win32 [`HWND`] from its integer representation.
#[inline]
pub fn hwnd_from_raw(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

/// High-level events emitted by [`crate::mouse::drag_tracker::DragTracker`] to
/// [`crate::mouse::controller::MouseController`].
#[derive(Debug, Clone, Copy)]
pub enum DragEvent {
    /// User began an interactive move or resize loop on `hwnd`.
    DragStarted { hwnd: isize, initial_rect: Rect },
    /// Drag was classified as a resize (cancel preview and reset tracked snap state).
    ResizeDetected { hwnd: isize },
    /// Snapped or maximized window was restored to its `untiled_rect` during drag-out.
    Untiled { hwnd: isize, restored_rect: Rect },
    /// Active snap zone changed (or cleared when `hit` is `None`).
    ZoneChanged {
        hwnd: isize,
        hit: Option<ZoneHit>,
        monitor: Option<MonitorRect>,
    },
    /// Interactive drag finished (`MOVESIZEEND` or safety fallback).
    DragEnded {
        hwnd: isize,
        initial_rect: Rect,
        final_rect: Rect,
        /// Original floating `untiled_rect` if the window was untiled earlier in this drag.
        preserved_untiled_rect: Option<Rect>,
        active_hit: Option<ZoneHit>,
        monitor: Option<MonitorRect>,
        was_resize: bool,
        cancelled: bool,
    },
    /// A tracked top-level window was destroyed (garbage-collect tracked state).
    WindowDestroyed { hwnd: isize },
}

#[inline]
pub(crate) fn pack_lparam(x: i32, y: i32) -> LPARAM {
    let lx = (x as i16 as u16) as usize;
    let ly = (y as i16 as u16) as usize;
    LPARAM(((ly << 16) | lx) as isize)
}

#[inline]
pub(crate) fn unpack_lparam(lp: LPARAM) -> (i32, i32) {
    let raw = lp.0 as usize;
    let x = (raw & 0xFFFF) as u16 as i16 as i32;
    let y = ((raw >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

/// Returns `true` when `(cursor_y)` sits in the top-edge resize strip of a
/// non-maximized window snapped flush against `work_area.top()`.
///
/// Uses `window_vis.top().min(work_area.top())` as the lower bound so the 1 px
/// Win11 flush-border expansion (`window_vis.top() == work_area.top() - 1`) on
/// monitors with a top taskbar (`work_area.top() > 0`) is also covered.
#[inline]
pub(crate) fn is_in_top_edge_snap_strip(
    window_vis: Rect,
    work_area: Rect,
    cursor_y: i32,
    dpi: u32,
) -> bool {
    let top_strip_px = scale_px_for_dpi(10, dpi).max(8);
    let min_y = window_vis.top().min(work_area.top());
    window_vis.top() <= work_area.top() + 2
        && cursor_y >= min_y
        && cursor_y <= work_area.top() + top_strip_px
}

/// Returns `true` when a mouse-down on a maximized window should repair
/// `WINDOWPLACEMENT::rcNormalPosition` before the app processes the click.
///
/// Only triggers for genuine titlebar/restore interactions:
/// - `HTCAPTION` (dragging or double-clicking the titlebar)
/// - `HTMAXBUTTON` (clicking the native Restore `[]` button)
/// - A positive `HTCLIENT` hit inside the top-right custom caption-button corner
///   (`<= 48 DIP` from top, `<= 160 DIP` from right edge) for Chromium/Electron/WinUI
///   apps whose custom Restore button reports `HTCLIENT`.
///
/// Never triggers when hit-testing timed out (`None`, preventing synchronous
/// `SetWindowPlacement` on hung windows), on `HTCLOSE`/`HTMINBUTTON`, or on
/// general `HTCLIENT` web/video content clicks.
#[inline]
pub(crate) fn should_sync_maximized_restore_on_click(
    vis: Rect,
    cursor_x: i32,
    cursor_y: i32,
    dpi: u32,
    ht_root: Option<isize>,
    ht_raw: Option<isize>,
) -> bool {
    // If the top-level window timed out on `WM_NCHITTEST`, never risk calling
    // synchronous `SetWindowPlacement` on it (even if a child HWND responded).
    if ht_root.is_none() {
        return false;
    }
    let is_titlebar_hit =
        |ht: Option<isize>| ht == Some(HTCAPTION as isize) || ht == Some(HTMAXBUTTON as isize);
    if is_titlebar_hit(ht_root) || is_titlebar_hit(ht_raw) {
        return true;
    }
    let is_non_restore_button =
        |ht: Option<isize>| ht == Some(HTCLOSE as isize) || ht == Some(HTMINBUTTON as isize);
    if is_non_restore_button(ht_root) || is_non_restore_button(ht_raw) {
        return false;
    }
    let is_client_hit = ht_root == Some(HTCLIENT as isize) || ht_raw == Some(HTCLIENT as isize);
    if !is_client_hit {
        return false;
    }
    let btn_h = scale_px_for_dpi(48, dpi).max(32);
    let btn_w = scale_px_for_dpi(160, dpi).max(120);
    cursor_y >= vis.y
        && cursor_y <= vis.y + btn_h
        && cursor_x >= vis.right() - btn_w
        && cursor_x <= vis.right()
}

/// Computes the effective `(grab_offset_x, grab_offset_y)` used when untiling a
/// snapped window on drag-out.
///
/// For a converted top-edge grab (`HTTOP` -> `SC_MOVE | HTCAPTION`), the click
/// landed on the top 0..8 px border (`grab_offset.1 ≈ 0`). Clamping Y down into
/// the caption band (`scale_px_for_dpi(14, dpi)`, matching drag-from-maximize)
/// ensures the restored floating window's titlebar lands directly under the
/// cursor so caption re-anchoring succeeds and the restored size sticks.
#[inline]
pub(crate) fn effective_untile_grab_offset(
    grab_offset: (i32, i32),
    converted_top_edge: bool,
    dpi: u32,
) -> (i32, i32) {
    if converted_top_edge {
        let min_caption_y = scale_px_for_dpi(14, dpi).max(10);
        (grab_offset.0, grab_offset.1.max(min_caption_y))
    } else {
        grab_offset
    }
}

/// Generates local-X probe positions inside `[margin .. width - margin]` ordered
/// outward from `start_x` so caption-landing searches shift the window by the
/// smallest horizontal delta needed to clear browser tabs or caption buttons.
pub(crate) fn candidate_caption_probe_offsets(
    width: i32,
    start_x: i32,
    margin: i32,
    step: i32,
) -> Vec<i32> {
    if width <= 0 {
        return Vec::new();
    }
    let min_x = margin.clamp(0, (width - 1).max(0));
    let max_x = (width - 1 - margin).clamp(min_x, (width - 1).max(0));
    let step = step.max(1);
    let center = start_x.clamp(min_x, max_x);

    let mut out = Vec::with_capacity(24);
    let mut k = 1i32;
    loop {
        let right = center.saturating_add(k.saturating_mul(step));
        let left = center.saturating_sub(k.saturating_mul(step));
        let in_r = right <= max_x;
        let in_l = left >= min_x;
        if !in_r && !in_l {
            break;
        }
        if in_r {
            out.push(right);
        }
        if in_l {
            out.push(left);
        }
        k += 1;
        if out.len() >= 24 {
            break;
        }
    }
    out
}

/// Pure WYSIWYG release resolver for mouse snapping:
/// - If the cursor is on a shared inter-monitor edge and no preview was shown
///   (`last_emitted_hit.is_none()`), refuses to activate an unpreviewed shared-edge snap.
/// - Otherwise evaluates outer-edge flicks cleanly against `dwell`.
pub(crate) fn resolve_release_hit(
    raw: Option<ZoneHit>,
    last_emitted_hit: Option<ZoneHit>,
    dwell: &mut ZoneDwellTracker,
    now_ms: u64,
    cfg: &ZoneConfig,
) -> Option<ZoneHit> {
    match (raw, last_emitted_hit) {
        (Some(r), None) if r.is_shared_edge => None,
        _ => dwell.update(raw, now_ms, cfg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::mouse_zones::{hit_test_zone, SnapZone};

    #[test]
    fn candidate_caption_probe_offsets_search_outward_within_bounds() {
        let probes = candidate_caption_probe_offsets(1150, 575, 16, 40);
        assert!(!probes.is_empty());
        assert_eq!(probes[0], 615);
        assert_eq!(probes[1], 535);
        assert_eq!(probes[2], 655);
        assert_eq!(probes[3], 495);
        assert!(probes.iter().all(|&x| (16..=(1150 - 17)).contains(&x)));

        let right_probes = candidate_caption_probe_offsets(1000, 970, 16, 40);
        assert!(!right_probes.is_empty());
        assert!(right_probes[0] < 970);
        assert!(right_probes
            .iter()
            .all(|&x| (16..=(1000 - 17)).contains(&x)));
    }

    #[test]
    fn classifier_detects_pure_move_even_with_small_jitter() {
        let start = Rect::new(100, 100, 800, 600);
        let mut clf = MoveResizeClassifier::new(start, 96);
        assert_eq!(clf.kind(), DragKind::Pending);

        assert_eq!(
            clf.observe(Rect::new(150, 110, 801, 599), 96),
            DragKind::Move
        );
        assert_eq!(
            clf.observe(Rect::new(260, 140, 800, 600), 96),
            DragKind::Move
        );
    }

    #[test]
    fn classifier_detects_resize_from_any_edge() {
        let start = Rect::new(100, 100, 800, 600);

        let mut clf_rb = MoveResizeClassifier::new(start, 96);
        assert_eq!(
            clf_rb.observe(Rect::new(100, 100, 840, 600), 96),
            DragKind::Resize
        );

        let mut clf_lt = MoveResizeClassifier::new(start, 96);
        assert_eq!(
            clf_lt.observe(Rect::new(80, 90, 820, 610), 96),
            DragKind::Resize
        );
        assert_eq!(
            clf_lt.observe(Rect::new(85, 95, 820, 610), 96),
            DragKind::Resize
        );
    }

    #[test]
    fn classifier_stays_pending_until_window_actually_moves_or_resizes() {
        let start = Rect::new(0, 0, 960, 1040);
        let mut clf = MoveResizeClassifier::new(start, 96);
        assert_eq!(clf.kind(), DragKind::Pending);

        assert_eq!(clf.observe(start, 96), DragKind::Pending);
        assert_ne!(clf.kind(), DragKind::Move);

        assert_eq!(
            clf.observe(Rect::new(0, 0, 980, 1040), 96),
            DragKind::Resize
        );
    }

    #[test]
    fn classifier_does_not_misclassify_cross_dpi_move_as_resize() {
        let start = Rect::new(100, 100, 800, 600);
        let mut clf = MoveResizeClassifier::new(start, 96);
        assert_eq!(
            clf.observe(Rect::new(1800, 100, 800, 600), 96),
            DragKind::Move
        );

        assert_eq!(
            clf.observe(Rect::new(1950, 100, 1200, 900), 144),
            DragKind::Move
        );
        assert_eq!(
            clf.observe(Rect::new(2100, 120, 1200, 900), 144),
            DragKind::Move
        );
    }

    #[test]
    fn classifier_allows_programmatic_untile_resize_during_move() {
        let snapped = Rect::new(0, 0, 960, 1040);
        let mut clf = MoveResizeClassifier::new(snapped, 96);
        assert_eq!(clf.observe(Rect::new(10, 5, 960, 1040), 96), DragKind::Move);

        clf.allow_snapback_size(snapped.size());
        clf.expect_size(Size::new(800, 600));
        assert_eq!(clf.observe(Rect::new(40, 20, 800, 600), 96), DragKind::Move);
        assert_eq!(
            clf.observe(Rect::new(55, 25, 960, 1040), 96),
            DragKind::Move
        );
        assert_eq!(
            clf.observe(Rect::new(55, 25, 700, 500), 96),
            DragKind::Resize
        );
    }

    #[test]
    fn classifier_tolerates_native_unmaximize_on_drag_from_maximized() {
        let maximized = Rect::new(0, 0, 1920, 1034);
        let mut clf = MoveResizeClassifier::with_maximized(maximized, 96, true);
        assert_eq!(clf.kind(), DragKind::Pending);

        assert_eq!(
            clf.observe_with_maximized(Rect::new(340, 22, 758, 514), 96, false),
            DragKind::Move
        );
        assert_eq!(
            clf.observe_with_maximized(Rect::new(1200, 140, 758, 514), 96, false),
            DragKind::Move
        );
        assert_eq!(
            clf.observe_with_maximized(Rect::new(0, 0, 1920, 1034), 96, false),
            DragKind::Move
        );
        assert_eq!(
            clf.observe_with_maximized(Rect::new(1200, 140, 620, 480), 96, false),
            DragKind::Resize
        );
    }

    #[test]
    fn pack_and_unpack_lparam_preserves_negative_monitor_coords() {
        let lp = pack_lparam(-1280, -340);
        assert_eq!(unpack_lparam(lp), (-1280, -340));

        let lp2 = pack_lparam(3839, 2159);
        assert_eq!(unpack_lparam(lp2), (3839, 2159));
    }

    #[test]
    fn untiled_store_preserves_original_rect_on_record_if_absent() {
        let store = UntiledStore::new();
        let hwnd = HWND(0x1234 as *mut c_void);
        let floating = Rect::new(200, 150, 800, 600);
        let half = Rect::new(0, 0, 960, 1040);

        store.record_if_absent(hwnd, floating);
        store.record_if_absent(hwnd, half);
        assert_eq!(store.get(hwnd), Some(floating));

        assert_eq!(store.take(hwnd), Some(floating));
        assert_eq!(store.get(hwnd), None);
    }

    #[test]
    fn top_edge_snap_strip_matches_only_top_flushed_windows() {
        let work_area = Rect::new(0, 0, 1920, 1040);
        let top_half = Rect::new(0, 0, 1920, 520);
        let bottom_half = Rect::new(0, 520, 1920, 520);

        assert!(is_in_top_edge_snap_strip(top_half, work_area, 0, 96));
        assert!(is_in_top_edge_snap_strip(top_half, work_area, 6, 96));
        assert!(!is_in_top_edge_snap_strip(top_half, work_area, 25, 96));
        assert!(!is_in_top_edge_snap_strip(bottom_half, work_area, 0, 96));

        // Top taskbar (`work_area.top() > 0`) with 1 px flush-border expansion above work_area.
        let top_bar_work = Rect::new(0, 48, 1920, 1032);
        let top_bar_snapped = Rect::new(0, 47, 1920, 517);
        assert!(is_in_top_edge_snap_strip(
            top_bar_snapped,
            top_bar_work,
            47,
            96
        ));
    }

    #[test]
    fn converted_top_edge_grab_clamps_vertical_offset_into_caption_band() {
        let normal = effective_untile_grab_offset((320, 1), false, 96);
        assert_eq!(normal, (320, 1));

        let converted_96 = effective_untile_grab_offset((320, 1), true, 96);
        assert_eq!(converted_96, (320, 14));

        let converted_144 = effective_untile_grab_offset((320, 2), true, 144);
        assert_eq!(converted_144, (320, 21));

        let already_in_caption = effective_untile_grab_offset((320, 28), true, 96);
        assert_eq!(already_in_caption, (320, 28));
    }

    #[test]
    fn maximized_restore_sync_ignores_general_client_video_clicks() {
        let vis = Rect::new(0, 0, 1920, 1032);
        let ht_client = Some(HTCLIENT as isize);
        let ht_caption = Some(HTCAPTION as isize);
        let ht_maxbtn = Some(HTMAXBUTTON as isize);
        let ht_close = Some(HTCLOSE as isize);
        let ht_minbtn = Some(HTMINBUTTON as isize);

        // Video/page clicks even near the top of the screen must NOT trigger SetWindowPlacement.
        assert!(!should_sync_maximized_restore_on_click(
            vis, 960, 140, 96, ht_client, None
        ));
        assert!(!should_sync_maximized_restore_on_click(
            vis, 500, 30, 96, ht_client, None
        ));

        // Hit-test timeout on root (`None`) — even if a child HWND returns `HTCLIENT` —
        // or explicit `HTCLOSE`/`HTMINBUTTON` in top-right corner must NOT sync.
        assert!(!should_sync_maximized_restore_on_click(
            vis, 1850, 20, 96, None, None
        ));
        assert!(!should_sync_maximized_restore_on_click(
            vis, 1850, 20, 96, None, ht_client
        ));
        assert!(!should_sync_maximized_restore_on_click(
            vis, 1900, 20, 96, ht_close, None
        ));
        assert!(!should_sync_maximized_restore_on_click(
            vis, 1900, 20, 96, ht_client, ht_close
        ));
        assert!(!should_sync_maximized_restore_on_click(
            vis, 1800, 20, 96, ht_client, ht_minbtn
        ));

        // Genuine titlebar caption & native Restore button MUST sync.
        assert!(should_sync_maximized_restore_on_click(
            vis, 500, 16, 96, ht_caption, None
        ));
        assert!(should_sync_maximized_restore_on_click(
            vis, 1850, 16, 96, ht_maxbtn, None
        ));
        // Custom Chromium/Electron Restore button reporting HTCLIENT in top-right cluster.
        assert!(should_sync_maximized_restore_on_click(
            vis, 1850, 20, 96, ht_client, None
        ));
    }

    #[test]
    fn resolve_release_hit_respects_unpreviewed_shared_edge_and_outer_top_zones() {
        let cfg = ZoneConfig::default();
        let left_mon = MonitorRect {
            id: 1,
            bounds: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1040),
            scale_dpi: 96,
            primary: true,
        };
        let right_mon = MonitorRect {
            id: 2,
            bounds: Rect::new(1920, 0, 1920, 1080),
            work_area: Rect::new(1920, 0, 1920, 1040),
            scale_dpi: 96,
            primary: false,
        };

        let mut dwell = ZoneDwellTracker::new();
        let raw_full = hit_test_zone(&[left_mon], 960, 2, &cfg);
        assert_eq!(
            resolve_release_hit(raw_full, raw_full, &mut dwell, 50, &cfg).map(|h| h.zone),
            Some(SnapZone::Full)
        );
        let raw_top_left_band = hit_test_zone(&[left_mon], 300, 2, &cfg);
        assert_eq!(
            resolve_release_hit(raw_top_left_band, raw_top_left_band, &mut dwell, 50, &cfg)
                .map(|h| h.zone),
            Some(SnapZone::Top)
        );

        let raw_shared = hit_test_zone(&[left_mon, right_mon], 1919, 500, &cfg);
        assert!(raw_shared.is_some_and(|h| h.is_shared_edge));
        let mut dwell2 = ZoneDwellTracker::new();
        let _ = dwell2.update(raw_shared, 0, &cfg);
        assert_eq!(
            resolve_release_hit(raw_shared, None, &mut dwell2, 300, &cfg),
            None
        );
    }
}

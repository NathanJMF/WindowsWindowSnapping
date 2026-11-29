//! Pure Ubuntu-style mouse snapping hit-testing, shared-edge dwell
//! filtering, and drag-out untile restoration math.
//!
//! Layout per monitor work area:
//! - Top-left corner                        -> Top-left quarter
//! - Top edge (left/right outside mid 1/3)  -> Top half
//! - Top edge (center third)                -> Full (maximize within work area)
//! - Top-right corner                       -> Top-right quarter
//! - Left edge (middle)                     -> Left half
//! - Center (interior)                      -> None (no snap)
//! - Right edge (middle)                    -> Right half
//! - Bottom-left corner                     -> Bottom-left quarter
//! - Bottom edge (middle)                   -> Bottom half
//! - Bottom-right corner                    -> Bottom-right quarter

use serde::{Deserialize, Serialize};

use crate::core::engine::{rectangle, Direction, Horizontal, Layout, Vertical, FULL};
use crate::core::geometry::{js_round, Rect};
use crate::core::monitor::{monitor_containing_point, MonitorRect};

/// Active mouse snap zone on a monitor (full, all four halves, and all four quarters).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SnapZone {
    Full,
    Top,
    Left,
    Right,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl SnapZone {
    pub const ALL: [SnapZone; 9] = [
        SnapZone::Full,
        SnapZone::Top,
        SnapZone::Left,
        SnapZone::Right,
        SnapZone::Bottom,
        SnapZone::TopLeft,
        SnapZone::TopRight,
        SnapZone::BottomLeft,
        SnapZone::BottomRight,
    ];

    /// Equivalent keyboard [`Layout`] for this mouse snap zone.
    pub const fn to_layout(self) -> Layout {
        match self {
            SnapZone::Full => FULL,
            SnapZone::Top => Layout::new(None, Some(Vertical::Up)),
            SnapZone::Left => Layout::new(Some(Horizontal::Left), None),
            SnapZone::Right => Layout::new(Some(Horizontal::Right), None),
            SnapZone::Bottom => Layout::new(None, Some(Vertical::Down)),
            SnapZone::TopLeft => Layout::new(Some(Horizontal::Left), Some(Vertical::Up)),
            SnapZone::TopRight => Layout::new(Some(Horizontal::Right), Some(Vertical::Up)),
            SnapZone::BottomLeft => Layout::new(Some(Horizontal::Left), Some(Vertical::Down)),
            SnapZone::BottomRight => Layout::new(Some(Horizontal::Right), Some(Vertical::Down)),
        }
    }

    /// Target window rectangle within `work_area`.
    pub fn target_rect(self, work_area: Rect) -> Rect {
        rectangle(self.to_layout(), work_area)
    }
}

/// Result of hit-testing a cursor coordinate against monitor snap zones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZoneHit {
    pub monitor_idx: usize,
    pub zone: SnapZone,
    pub target_rect: Rect,
    /// True when the triggered edge borders another monitor (subject to dwell).
    pub is_shared_edge: bool,
}

/// Configurable thresholds for mouse snapping hit-testing (logical 96-DPI pixels).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZoneConfig {
    /// Edge activation thickness on outer monitor edges (logical px at 96 DPI).
    pub edge_margin_px: i32,
    /// Edge activation thickness along a shared monitor boundary (logical px at 96 DPI).
    pub shared_edge_margin_px: i32,
    /// Corner band size from each corner along both edges (logical px at 96 DPI).
    pub corner_size_px: i32,
    /// Minimum dwell time (ms) before activating a zone on a shared monitor edge.
    pub shared_edge_dwell_ms: u32,
    /// Minimum drag distance (logical px at 96 DPI) before untiling a snapped window.
    pub drag_out_threshold_px: i32,
}

impl Default for ZoneConfig {
    fn default() -> Self {
        Self {
            edge_margin_px: 16,
            shared_edge_margin_px: 8,
            corner_size_px: 120,
            shared_edge_dwell_ms: 180,
            drag_out_threshold_px: 16,
        }
    }
}

/// Whether `edge` of `monitors[idx]` directly borders another monitor at cursor `(x, y)`.
pub fn is_edge_shared_at(
    monitors: &[MonitorRect],
    idx: usize,
    edge: Direction,
    x: i32,
    y: i32,
) -> bool {
    let Some(cur) = monitors.get(idx) else {
        return false;
    };
    let b = cur.bounds;
    const EDGE_TOL: i32 = 4;

    monitors.iter().enumerate().any(|(i, other)| {
        if i == idx {
            return false;
        }
        let ob = other.bounds;
        match edge {
            Direction::Left => {
                (ob.right() - b.left()).abs() <= EDGE_TOL && y >= ob.top() && y < ob.bottom()
            }
            Direction::Right => {
                (ob.left() - b.right()).abs() <= EDGE_TOL && y >= ob.top() && y < ob.bottom()
            }
            Direction::Up => {
                (ob.bottom() - b.top()).abs() <= EDGE_TOL && x >= ob.left() && x < ob.right()
            }
            Direction::Down => {
                (ob.top() - b.bottom()).abs() <= EDGE_TOL && x >= ob.left() && x < ob.right()
            }
        }
    })
}

/// Hit-test cursor `(cursor_x, cursor_y)` against all monitors using `config`.
///
/// Cursors over a monitor's taskbar strip (inside `bounds` but outside `work_area`)
/// are clamped onto the adjacent work-area edge so dragging to the bottom or top
/// physical screen edge reliably activates the corresponding edge or corner zone.
pub fn hit_test_zone(
    monitors: &[MonitorRect],
    cursor_x: i32,
    cursor_y: i32,
    config: &ZoneConfig,
) -> Option<ZoneHit> {
    let monitor_idx = monitor_containing_point(monitors, cursor_x, cursor_y)?;
    let mon = monitors[monitor_idx];
    let wa = mon.work_area;
    if wa.is_empty() {
        return None;
    }

    let left_shared = is_edge_shared_at(monitors, monitor_idx, Direction::Left, cursor_x, cursor_y);
    let right_shared =
        is_edge_shared_at(monitors, monitor_idx, Direction::Right, cursor_x, cursor_y);
    let top_shared = is_edge_shared_at(monitors, monitor_idx, Direction::Up, cursor_x, cursor_y);
    let bottom_shared =
        is_edge_shared_at(monitors, monitor_idx, Direction::Down, cursor_x, cursor_y);

    let outer_margin = mon.scale_px(config.edge_margin_px).max(1);
    let shared_margin = mon.scale_px(config.shared_edge_margin_px).max(1);

    let left_margin = if left_shared {
        shared_margin
    } else {
        outer_margin
    };
    let right_margin = if right_shared {
        shared_margin
    } else {
        outer_margin
    };
    let top_margin = if top_shared {
        shared_margin
    } else {
        outer_margin
    };
    let bottom_margin = if bottom_shared {
        shared_margin
    } else {
        outer_margin
    };

    // Cap corner band to 1/4 of the shorter work-area dimension so small displays
    // always preserve generous middle edge zones.
    let corner = mon
        .scale_px(config.corner_size_px)
        .min(wa.width / 4)
        .min(wa.height / 4)
        .max(outer_margin);

    // Distance inward from each work-area edge; negative values mean cursor is in
    // the taskbar/appbar strip beyond that work-area edge (still inside monitor bounds).
    let d_left = cursor_x - wa.left();
    let d_right = (wa.right() - 1) - cursor_x;
    let d_top = cursor_y - wa.top();
    let d_bottom = (wa.bottom() - 1) - cursor_y;

    let near_left = d_left < left_margin;
    let near_right = d_right < right_margin;
    let near_top = d_top < top_margin;
    let near_bottom = d_bottom < bottom_margin;

    if !near_left && !near_right && !near_top && !near_bottom {
        return None;
    }

    let in_left_band = d_left < corner;
    let in_right_band = d_right < corner;
    let in_top_band = d_top < corner;
    let in_bottom_band = d_bottom < corner;

    let (zone, is_shared_edge) = if (near_left && in_top_band) || (near_top && in_left_band) {
        let shared = match (near_left, near_top) {
            (true, true) => left_shared && top_shared,
            (true, false) => left_shared,
            (false, true) => top_shared,
            (false, false) => false,
        };
        (SnapZone::TopLeft, shared)
    } else if (near_right && in_top_band) || (near_top && in_right_band) {
        let shared = match (near_right, near_top) {
            (true, true) => right_shared && top_shared,
            (true, false) => right_shared,
            (false, true) => top_shared,
            (false, false) => false,
        };
        (SnapZone::TopRight, shared)
    } else if (near_left && in_bottom_band) || (near_bottom && in_left_band) {
        let shared = match (near_left, near_bottom) {
            (true, true) => left_shared && bottom_shared,
            (true, false) => left_shared,
            (false, true) => bottom_shared,
            (false, false) => false,
        };
        (SnapZone::BottomLeft, shared)
    } else if (near_right && in_bottom_band) || (near_bottom && in_right_band) {
        let shared = match (near_right, near_bottom) {
            (true, true) => right_shared && bottom_shared,
            (true, false) => right_shared,
            (false, true) => bottom_shared,
            (false, false) => false,
        };
        (SnapZone::BottomRight, shared)
    } else if near_top {
        // Top edge split by horizontal position:
        // - Center third [1/3 .. 2/3) of the monitor work area -> Full (maximize)
        // - Left and right outer thirds (between top corners and center third) -> Top half
        let center_start = wa.left() + wa.width / 3;
        let center_end = wa.left() + (wa.width * 2) / 3;
        let top_zone = if cursor_x >= center_start && cursor_x < center_end {
            SnapZone::Full
        } else {
            SnapZone::Top
        };
        (top_zone, top_shared)
    } else if near_bottom {
        (SnapZone::Bottom, bottom_shared)
    } else if near_left {
        (SnapZone::Left, left_shared)
    } else {
        (SnapZone::Right, right_shared)
    };

    Some(ZoneHit {
        monitor_idx,
        zone,
        target_rect: zone.target_rect(wa),
        is_shared_edge,
    })
}

/// Stateful dwell filter preventing casually dragging a window across a shared
/// monitor border from false-triggering a snap zone until `shared_edge_dwell_ms`
/// has elapsed.
#[derive(Debug, Default, Clone)]
pub struct ZoneDwellTracker {
    pending: Option<(ZoneHit, u64)>,
    active: Option<ZoneHit>,
}

impl ZoneDwellTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active(&self) -> Option<ZoneHit> {
        self.active
    }

    pub fn reset(&mut self) {
        self.pending = None;
        self.active = None;
    }

    /// Feed the latest hit-test result and monotonic timestamp `now_ms`.
    /// Returns the currently active snap zone, if any.
    pub fn update(
        &mut self,
        hit: Option<ZoneHit>,
        now_ms: u64,
        config: &ZoneConfig,
    ) -> Option<ZoneHit> {
        let Some(hit) = hit else {
            self.reset();
            return None;
        };

        if !hit.is_shared_edge || config.shared_edge_dwell_ms == 0 {
            self.pending = None;
            self.active = Some(hit);
            return self.active;
        }

        if let Some(act) = self.active {
            if act.monitor_idx == hit.monitor_idx && act.zone == hit.zone {
                self.active = Some(hit);
                return self.active;
            }
        }

        match self.pending {
            Some((prev, since_ms))
                if prev.monitor_idx == hit.monitor_idx && prev.zone == hit.zone =>
            {
                if now_ms.saturating_sub(since_ms) >= config.shared_edge_dwell_ms as u64 {
                    self.pending = None;
                    self.active = Some(hit);
                    self.active
                } else {
                    self.active = None;
                    None
                }
            }
            _ => {
                self.pending = Some((hit, now_ms));
                self.active = None;
                None
            }
        }
    }
}

/// Whether the cursor has moved at least `threshold_px` (Euclidean distance) from `start`.
pub fn exceeded_drag_threshold(start: (i32, i32), current: (i32, i32), threshold_px: i32) -> bool {
    let t = threshold_px.max(0) as i64;
    let dx = (current.0 - start.0) as i64;
    let dy = (current.1 - start.1) as i64;
    dx * dx + dy * dy >= t * t
}

/// Compute the restored `untiled_rect` position anchored proportionally under `cursor`.
///
/// Horizontal offset scales proportionally across the window width so the cursor
/// remains at the same relative horizontal fraction on the titlebar; vertical offset
/// preserves the titlebar grab distance from the top edge.
pub fn restore_rect_under_cursor(
    cursor: (i32, i32),
    current_rect: Rect,
    untiled_rect: Rect,
    grab_offset: Option<(i32, i32)>,
) -> Rect {
    let (grab_x, grab_y) = grab_offset.unwrap_or((
        cursor.0 - current_rect.x,
        cursor.1 - current_rect.y,
    ));

    let cur_w = current_rect.width.max(1) as f64;
    let ratio_x = (grab_x as f64 / cur_w).clamp(0.0, 1.0);
    let restored_grab_x = js_round(ratio_x * untiled_rect.width.max(1) as f64);

    let max_grab_y = (untiled_rect.height - 1).max(0);
    let restored_grab_y = grab_y.clamp(0, max_grab_y);

    Rect {
        x: cursor.0 - restored_grab_x,
        y: cursor.1 - restored_grab_y,
        width: untiled_rect.width,
        height: untiled_rect.height,
    }
}

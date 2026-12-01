//! Geometric monitor representation and adjacency lookup.
//!
//! No numbered-monitor assumptions are made; adjacency is computed purely from
//! virtual desktop geometry, supporting negative coordinates, mixed resolutions,
//! unequal heights/widths, and gaps or offsets.

use serde::{Deserialize, Serialize};

use crate::core::engine::Direction;
use crate::core::geometry::Rect;

/// Physical monitor geometry and DPI metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorRect {
    /// OS monitor handle (`HMONITOR` cast to `isize`).
    pub id: isize,
    /// Full monitor rectangle in virtual desktop pixels.
    pub bounds: Rect,
    /// Usable work area excluding taskbar and docked appbars.
    pub work_area: Rect,
    /// Effective DPI for this monitor (96 = 100%, 144 = 150%, 192 = 200%).
    pub scale_dpi: u32,
    /// Whether this is the primary display.
    pub primary: bool,
}

/// Scale a logical 96-DPI pixel count to physical pixels at `dpi` (defaulting to 96 if `< 96`).
#[inline]
pub fn scale_px_for_dpi(logical_px: i32, dpi: u32) -> i32 {
    let eff = dpi.max(96) as i64;
    let scaled = (logical_px as i64 * eff + 48) / 96;
    scaled.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

impl MonitorRect {
    /// Scale factor relative to 96 DPI (e.g. `1.0`, `1.25`, `1.5`, `2.0`).
    pub fn scale_factor(self) -> f64 {
        let dpi = self.scale_dpi.max(96);
        dpi as f64 / 96.0
    }

    /// Scale a logical 96-DPI pixel count to physical pixels on this monitor.
    pub fn scale_px(self, logical_px: i32) -> i32 {
        scale_px_for_dpi(logical_px, self.scale_dpi)
    }
}

/// Find the physically adjacent monitor index in `direction`, matching GNOME/Mutter's
/// `get_monitor_neighbor_index` semantics:
///
/// - Only considers monitors strictly in `direction` (no wrapping from outer edges).
/// - Requires positive perpendicular projection overlap so diagonal-only monitors
///   in L-shaped layouts are not falsely treated as neighbors.
/// - Picks the closest monitor along the travel axis, breaking ties by largest
///   perpendicular overlap, then closest perpendicular center distance.
pub fn find_neighbor(
    monitors: &[MonitorRect],
    current_idx: usize,
    direction: Direction,
) -> Option<usize> {
    let cur = monitors.get(current_idx)?.bounds;
    let mut best: Option<(usize, i32, i32, i64)> = None;

    for (idx, mon) in monitors.iter().enumerate() {
        if idx == current_idx {
            continue;
        }
        let cand = mon.bounds;

        let (axis_gap, overlap, perp_center_diff_2x) = match direction {
            Direction::Left => {
                if cand.right() > cur.left() {
                    continue;
                }
                let gap = cur.left() - cand.right();
                let ov = cur.bottom().min(cand.bottom()) - cur.top().max(cand.top());
                let cdiff =
                    ((cur.top() + cur.bottom()) as i64 - (cand.top() + cand.bottom()) as i64).abs();
                (gap, ov, cdiff)
            }
            Direction::Right => {
                if cand.left() < cur.right() {
                    continue;
                }
                let gap = cand.left() - cur.right();
                let ov = cur.bottom().min(cand.bottom()) - cur.top().max(cand.top());
                let cdiff =
                    ((cur.top() + cur.bottom()) as i64 - (cand.top() + cand.bottom()) as i64).abs();
                (gap, ov, cdiff)
            }
            Direction::Up => {
                if cand.bottom() > cur.top() {
                    continue;
                }
                let gap = cur.top() - cand.bottom();
                let ov = cur.right().min(cand.right()) - cur.left().max(cand.left());
                let cdiff =
                    ((cur.left() + cur.right()) as i64 - (cand.left() + cand.right()) as i64).abs();
                (gap, ov, cdiff)
            }
            Direction::Down => {
                if cand.top() < cur.bottom() {
                    continue;
                }
                let gap = cand.top() - cur.bottom();
                let ov = cur.right().min(cand.right()) - cur.left().max(cand.left());
                let cdiff =
                    ((cur.left() + cur.right()) as i64 - (cand.left() + cand.right()) as i64).abs();
                (gap, ov, cdiff)
            }
        };

        if overlap <= 0 {
            continue;
        }

        let is_better = match best {
            None => true,
            Some((_, best_gap, best_ov, best_cdiff)) => {
                axis_gap < best_gap
                    || (axis_gap == best_gap && overlap > best_ov)
                    || (axis_gap == best_gap
                        && overlap == best_ov
                        && perp_center_diff_2x < best_cdiff)
            }
        };

        if is_better {
            best = Some((idx, axis_gap, overlap, perp_center_diff_2x));
        }
    }

    best.map(|(idx, _, _, _)| idx)
}

/// Find the monitor index whose `bounds` contain `(x, y)`.
pub fn monitor_containing_point(monitors: &[MonitorRect], x: i32, y: i32) -> Option<usize> {
    monitors.iter().position(|m| m.bounds.contains_point(x, y))
}

/// Find the monitor index that best owns `rect` (largest intersection area,
/// falling back to nearest monitor center when completely off-screen).
pub fn monitor_for_rect(monitors: &[MonitorRect], rect: Rect) -> Option<usize> {
    if monitors.is_empty() {
        return None;
    }
    let mut best_area = 0i64;
    let mut best_idx = None;
    for (idx, m) in monitors.iter().enumerate() {
        let area = m.bounds.intersection_area(rect);
        if area > best_area {
            best_area = area;
            best_idx = Some(idx);
        }
    }
    if best_idx.is_some() {
        return best_idx;
    }
    let cx = rect.center_x();
    let cy = rect.center_y();
    monitors
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            let da = (a.bounds.center_x() - cx).powi(2) + (a.bounds.center_y() - cy).powi(2);
            let db = (b.bounds.center_x() - cx).powi(2) + (b.bounds.center_y() - cy).powi(2);
            da.total_cmp(&db)
        })
        .map(|(idx, _)| idx)
}

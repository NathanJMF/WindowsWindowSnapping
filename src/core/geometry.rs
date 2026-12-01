//! Pure geometry: rectangles, easing, alignment, animation path, and minimum-size adjustment.
//!
//! Direct port of UbuntuWindowSnapping's `geometry.js`.

use serde::{Deserialize, Serialize};

/// Default pixel tolerance for frame/size equality comparisons.
pub const DEFAULT_TOLERANCE: i32 = 3;

/// Below this scale factor an app is too small to use; it keeps its real size instead.
pub const MIN_ZOOM: f64 = 0.5;

/// Screen-space rectangle in virtual desktop coordinates (`x`, `y` may be negative).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn from_ltrb(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            x: left,
            y: top,
            width: right.saturating_sub(left),
            height: bottom.saturating_sub(top),
        }
    }

    pub const fn left(self) -> i32 {
        self.x
    }

    pub const fn top(self) -> i32 {
        self.y
    }

    pub const fn right(self) -> i32 {
        self.x.saturating_add(self.width)
    }

    pub const fn bottom(self) -> i32 {
        self.y.saturating_add(self.height)
    }

    pub const fn size(self) -> Size {
        Size {
            width: self.width,
            height: self.height,
        }
    }

    pub fn center_x(self) -> f64 {
        self.x as f64 + self.width as f64 * 0.5
    }

    pub fn center_y(self) -> f64 {
        self.y as f64 + self.height as f64 * 0.5
    }

    pub const fn is_empty(self) -> bool {
        self.width <= 0 || self.height <= 0
    }

    pub const fn contains_point(self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    pub fn union(self, other: Rect) -> Rect {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let left = self.x.min(other.x);
        let top = self.y.min(other.y);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        Rect::from_ltrb(left, top, right, bottom)
    }

    pub fn intersection_area(self, other: Rect) -> i64 {
        let w = (self.right().min(other.right()) - self.x.max(other.x)).max(0) as i64;
        let h = (self.bottom().min(other.bottom()) - self.y.max(other.y)).max(0) as i64;
        w * h
    }
}

/// 2D integer dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Size {
    pub width: i32,
    pub height: i32,
}

impl Size {
    pub const fn new(width: i32, height: i32) -> Self {
        Self { width, height }
    }
}

/// Per-axis alignment anchor (`0.0` = start edge, `0.5` = centre, `1.0` = end edge).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Anchor {
    pub x: f64,
    pub y: f64,
}

impl Anchor {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Zoom scale and target unscaled dimensions for an oversized window.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Zoom {
    pub scale: f64,
    pub width: i32,
    pub height: i32,
}

/// JavaScript `Math.round(x)` semantics: rounds halves toward +infinity.
#[inline]
pub(crate) fn js_round(v: f64) -> i32 {
    (v + 0.5).floor() as i32
}

/// Whether two rectangles match on all four fields within `tolerance` pixels.
pub fn same_frame(a: Rect, b: Rect, tolerance: i32) -> bool {
    (a.x - b.x).abs() <= tolerance
        && (a.y - b.y).abs() <= tolerance
        && (a.width - b.width).abs() <= tolerance
        && (a.height - b.height).abs() <= tolerance
}

/// Whether two rectangles have the same width and height within `tolerance` pixels.
pub fn same_size(a: Rect, b: Rect, tolerance: i32) -> bool {
    (a.width - b.width).abs() <= tolerance && (a.height - b.height).abs() <= tolerance
}

/// Linearly interpolate between `from` and `to` (`t` in `0.0..=1.0`), rounded to pixels.
pub fn interpolate_rect(from: Rect, to: Rect, t: f64) -> Rect {
    Rect {
        x: js_round(from.x as f64 + (to.x - from.x) as f64 * t),
        y: js_round(from.y as f64 + (to.y - from.y) as f64 * t),
        width: js_round(from.width as f64 + (to.width - from.width) as f64 * t),
        height: js_round(from.height as f64 + (to.height - from.height) as f64 * t),
    }
}

/// Cubic ease-out clamped to `[0.0, 1.0]`.
pub fn ease_out_cubic(t: f64) -> f64 {
    let x = t.clamp(0.0, 1.0);
    1.0 - (1.0 - x).powi(3)
}

/// Cubic ease-in-out clamped to `[0.0, 1.0]` (gentle start for growing moves).
pub fn ease_in_out_cubic(t: f64) -> f64 {
    let x = t.clamp(0.0, 1.0);
    if x < 0.5 {
        4.0 * x.powi(3)
    } else {
        1.0 - (-2.0 * x + 2.0).powi(3) / 2.0
    }
}

/// Standard C1 smoothstep clamped to `[0.0, 1.0]`.
pub fn smoothstep(u: f64) -> f64 {
    if u <= 0.0 {
        0.0
    } else if u >= 1.0 {
        1.0
    } else {
        u * u * (3.0 - 2.0 * u)
    }
}

/// Per axis, which point of the window stays put: `0.0` = start edge,
/// `1.0` = end edge, `0.5` = centre (both edges move, e.g. across monitors).
/// Uses 1 px tolerance because an interrupted motion starts from a rounded rect.
pub fn anchor_for(from: Rect, to: Rect) -> Anchor {
    let axis = |from_start: i32, from_size: i32, to_start: i32, to_size: i32| -> f64 {
        if (from_start - to_start).abs() <= 1 {
            0.0
        } else if ((from_start + from_size) - (to_start + to_size)).abs() <= 1 {
            1.0
        } else {
            0.5
        }
    };
    Anchor {
        x: axis(from.x, from.width, to.x, to.width),
        y: axis(from.y, from.height, to.y, to.height),
    }
}

/// Start position of something `size` long whose anchor point (`0.0` start edge,
/// `1.0` end edge, `0.5` centre) lines up with that point of `[start, start + span]`.
pub fn align_on(size: f64, start: f64, span: f64, anchor: f64) -> f64 {
    start + anchor * span - anchor * size
}

/// Longer moves take a little longer: the largest edge travel, relative to
/// 1000 px, scales `base_ms` by its square root clamped to `[0.75, 1.35]`.
pub fn travel_duration(base_ms: f64, from: Rect, to: Rect) -> u32 {
    let travel = (from.x - to.x)
        .abs()
        .max((from.y - to.y).abs())
        .max((from.right() - to.right()).abs())
        .max((from.bottom() - to.bottom()).abs()) as f64;
    let factor = (travel / 1000.0).sqrt().clamp(0.75, 1.35);
    js_round(base_ms * factor).max(0) as u32
}

#[derive(Debug, Clone, Copy)]
struct Glide {
    from: Rect,
    at: f64,
    ms: f64,
}

/// Animated outline from `from` to `end` over `duration` ms.
///
/// Each axis eases independently: a growing axis uses `ease_in_out_cubic`
/// (gentle start), while a shrinking or stationary axis uses `ease_out_cubic`
/// (quick settle). `retarget()` glides the end point smoothly over `ms` via
/// `smoothstep`, preventing jumps in position or velocity.
#[derive(Debug, Clone)]
pub struct EasedPath {
    pub from: Rect,
    pub end: Rect,
    pub duration: f64,
    pub grow_x: bool,
    pub grow_y: bool,
    glide: Option<Glide>,
}

impl EasedPath {
    pub fn new(from: Rect, to: Rect, duration: f64) -> Self {
        let grow_x = to.width > from.width + DEFAULT_TOLERANCE;
        let grow_y = to.height > from.height + DEFAULT_TOLERANCE;
        Self {
            from,
            end: to,
            duration,
            grow_x,
            grow_y,
            glide: None,
        }
    }

    pub fn growing(&self) -> bool {
        self.grow_x || self.grow_y
    }

    pub fn end_at(&self, elapsed: f64) -> Rect {
        match self.glide {
            Some(glide) => interpolate_rect(
                glide.from,
                self.end,
                smoothstep((elapsed - glide.at) / glide.ms),
            ),
            None => self.end,
        }
    }

    pub fn at(&self, elapsed: f64) -> Rect {
        let target = self.end_at(elapsed);
        let t = if self.duration > 0.0 {
            elapsed / self.duration
        } else {
            1.0
        };
        let ex = if self.grow_x {
            ease_in_out_cubic(t)
        } else {
            ease_out_cubic(t)
        };
        let ey = if self.grow_y {
            ease_in_out_cubic(t)
        } else {
            ease_out_cubic(t)
        };
        let from = self.from;
        Rect {
            x: js_round(from.x as f64 + (target.x - from.x) as f64 * ex),
            y: js_round(from.y as f64 + (target.y - from.y) as f64 * ey),
            width: js_round(from.width as f64 + (target.width - from.width) as f64 * ex),
            height: js_round(from.height as f64 + (target.height - from.height) as f64 * ey),
        }
    }

    /// Glide the end point to `target` over up to `ms` milliseconds, returning
    /// the endpoint the glide starts from.
    pub fn retarget(&mut self, elapsed: f64, target: Rect, ms: f64) -> Rect {
        let current = self.end_at(elapsed);
        self.glide = Some(Glide {
            from: current,
            at: elapsed,
            ms: ms.min(self.duration - elapsed).max(1.0),
        });
        self.end = target;
        current
    }
}

/// Scale factor and unscaled frame size for a window larger than its slot.
/// Returns `None` when it already fits (within 3 px) or would scale below `MIN_ZOOM`.
pub fn zoom_for(frame: Size, slot: Rect) -> Option<Zoom> {
    if frame.width - slot.width <= DEFAULT_TOLERANCE
        && frame.height - slot.height <= DEFAULT_TOLERANCE
    {
        return None;
    }
    if frame.width <= 0 || frame.height <= 0 {
        return None;
    }
    let scale =
        (slot.width as f64 / frame.width as f64).min(slot.height as f64 / frame.height as f64);
    if scale < MIN_ZOOM {
        return None;
    }
    Some(Zoom {
        scale,
        width: js_round(slot.width as f64 / scale),
        height: js_round(slot.height as f64 / scale),
    })
}

/// Where a window that cannot shrink to `slot` goes: it grows from the slot
/// toward the middle of the monitor's work area `area`, so it stays on that
/// monitor as far as it fits. Returns `None` when `minimum` already fits `slot`.
pub fn grown_frame(slot: Rect, area: Rect, minimum: Size) -> Option<Rect> {
    if minimum.width - slot.width <= DEFAULT_TOLERANCE
        && minimum.height - slot.height <= DEFAULT_TOLERANCE
    {
        return None;
    }
    let axis = |slot_start: i32, slot_size: i32, area_start: i32, area_size: i32, min_size: i32| {
        let length = slot_size.max(min_size);
        let past_middle = (slot_start as f64 + slot_size as f64 / 2.0)
            > (area_start as f64 + area_size as f64 / 2.0);
        let from = if past_middle {
            slot_start + slot_size - length
        } else {
            slot_start
        };
        let clamped = from.min(area_start + area_size - length).max(area_start);
        (clamped, length)
    };
    let (x, width) = axis(slot.x, slot.width, area.x, area.width, minimum.width);
    let (y, height) = axis(slot.y, slot.height, area.y, area.height, minimum.height);
    Some(Rect {
        x,
        y,
        width,
        height,
    })
}

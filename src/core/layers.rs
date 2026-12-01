//! Animation layer placement and clipping math.
//!
//! Direct port of UbuntuWindowSnapping's `layers.js`.
//!
//! Content is never scaled down: everything is cropped to the outline and
//! aligned on its anchor (the fixed edge, or top-left when both edges move).

use serde::{Deserialize, Serialize};

use crate::core::geometry::{align_on, anchor_for, Anchor, Rect, Size};

/// Floating-point clip rectangle in a layer's local coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ClipRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Positioned snapshot rectangle and its local clip rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SnapshotLayout {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub clip: ClipRect,
}

/// Translation and local clip rectangle for the live revealed window.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RevealedWindowLayout {
    pub translation_x: f64,
    pub translation_y: f64,
    pub clip: ClipRect,
}

/// Anchor for the animation: the fixed edge (`0.0` or `1.0`), or top-left (`0.0`)
/// when both edges move.
pub fn content_anchor(from: Rect, to: Rect) -> Anchor {
    let fixed = anchor_for(from, to);
    Anchor {
        x: if fixed.x == 0.5 { 0.0 } else { fixed.x },
        y: if fixed.y == 0.5 { 0.0 } else { fixed.y },
    }
}

/// Place a snapshot of `natural` dimensions for `outline`.
///
/// When `fill` is true, stretches the snapshot up (never down) to cover `outline`.
/// Returns its screen-space rectangle and its clip rectangle in its own coordinates.
pub fn snapshot_layout(outline: Rect, natural: Size, anchor: Anchor, fill: bool) -> SnapshotLayout {
    let width = if fill {
        natural.width.max(outline.width) as f64
    } else {
        natural.width as f64
    };
    let height = if fill {
        natural.height.max(outline.height) as f64
    } else {
        natural.height as f64
    };
    let x = align_on(width, outline.x as f64, outline.width as f64, anchor.x);
    let y = align_on(height, outline.y as f64, outline.height as f64, anchor.y);
    SnapshotLayout {
        x,
        y,
        width,
        height,
        clip: ClipRect {
            x: outline.x as f64 - x,
            y: outline.y as f64 - y,
            width: outline.width as f64,
            height: outline.height as f64,
        },
    }
}

/// Place the live unscaled window whose drawn frame is `frame` and whose
/// untransformed surface origin is `actor_at`, aligned and clipped to `outline`.
pub fn revealed_window_layout(
    frame: Rect,
    actor_at: (i32, i32),
    outline: Rect,
    anchor: Anchor,
) -> RevealedWindowLayout {
    let translation_x = align_on(
        frame.width as f64,
        outline.x as f64,
        outline.width as f64,
        anchor.x,
    ) - frame.x as f64;
    let translation_y = align_on(
        frame.height as f64,
        outline.y as f64,
        outline.height as f64,
        anchor.y,
    ) - frame.y as f64;
    RevealedWindowLayout {
        translation_x,
        translation_y,
        clip: ClipRect {
            x: outline.x as f64 - actor_at.0 as f64 - translation_x,
            y: outline.y as f64 - actor_at.1 as f64 - translation_y,
            width: outline.width as f64,
            height: outline.height as f64,
        },
    }
}

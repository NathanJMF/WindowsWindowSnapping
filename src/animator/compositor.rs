//! Pure CPU BGRA pixel compositor for the snap animation overlay.
//!
//! Separated from Win32 window management (`overlay.rs`) for clarity, direct
//! unit testing, and vectorization-friendly hot loops:
//! - Caches sampled theme backdrop colors once per snapshot (`BackdropColors`).
//! - Clears only the difference strips `prev_dirty \ cur_dirty` when frames overlap.
//! - Uses exact shift-division (`((v + 128) + ((v + 128) >> 8)) >> 8`) and an
//!   opaque-source fast path over 4-byte pixel chunks for crossfade blending.
//! - Validates `Snapshot` buffer dimensions before any slice indexing.

use crate::animator::capture::Snapshot;
use crate::core::geometry::{Anchor, Rect};
use crate::core::layers::{snapshot_layout, SnapshotLayout};

/// Pre-sampled theme backdrop colors for a snapshot's growing margins, computed
/// once per animation instead of re-sampling 72 pixels and sorting on every frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BackdropColors {
    pub(crate) body_color: [u8; 4],
    pub(crate) titlebar_color: [u8; 4],
    pub(crate) titlebar_h: i32,
}

impl BackdropColors {
    /// Sample clean interior body and titlebar median colors from `snap`.
    pub(crate) fn sample(snap: &Snapshot) -> Self {
        if !snap.has_valid_backing() {
            return Self {
                body_color: [0, 0, 0, 255],
                titlebar_color: [0, 0, 0, 255],
                titlebar_h: 0,
            };
        }
        let sw = snap.width as i32;
        let sh = snap.height as i32;

        // Sample the clean interior client background (skipping titlebar, outer borders,
        // scrollbar gutter, and bottom status bar when the window is large enough).
        let margin_x = (sw / 10).clamp(2, 32).min((sw - 1) / 2);
        let top_skip = 40.min((sh / 4).max(2)).min((sh - 1) / 2);
        let bot_skip = 32.min((sh / 6).max(2)).min((sh - 1) / 2);
        let body_color = sample_median_bgra(
            snap,
            margin_x,
            top_skip,
            (sw - 1 - margin_x).max(margin_x),
            (sh - 1 - bot_skip).max(top_skip),
        );

        // Sample the titlebar band for clean horizontal expansion along the top strip.
        let titlebar_h = if sh >= 64 { 32.min(sh / 4) } else { 0 };
        let titlebar_color = if titlebar_h > 0 {
            let tx0 = (sw / 5).min(sw - 1);
            let tx1 = ((sw * 3) / 4).clamp(tx0, sw - 1);
            let ty0 = 4.min(titlebar_h - 1);
            let ty1 = (titlebar_h - 4).clamp(ty0, sh - 1);
            sample_median_bgra(snap, tx0, ty0, tx1, ty1)
        } else {
            body_color
        };

        Self {
            body_color,
            titlebar_color,
            titlebar_h,
        }
    }
}

/// Exact division by 255 with round-to-nearest for all `v in 0..=65025`.
#[inline]
const fn div255(v: u32) -> u32 {
    let t = v + 128;
    (t + (t >> 8)) >> 8
}

/// Returns `true` if `layout` completely covers every pixel of `outline`.
#[inline]
pub(crate) fn layout_covers_outline(layout: SnapshotLayout, outline: Rect) -> bool {
    let left = layout.x.round() as i32;
    let top = layout.y.round() as i32;
    let right = left + (layout.width.round() as i32).max(0);
    let bottom = top + (layout.height.round() as i32).max(0);
    left <= outline.x && top <= outline.y && right >= outline.right() && bottom >= outline.bottom()
}

/// Compute the 1:1 layout for `after`, preserving exact flush-border offset
/// relative to `after_target` (`path.end`) when the landed window was expanded
/// by 1–4 px on outer/seam edges so reveal has zero 1 px shift.
pub(crate) fn aligned_after_layout(
    outline: Rect,
    after: &Snapshot,
    after_target: Option<Rect>,
    anchor: Anchor,
) -> SnapshotLayout {
    if let Some(target) = after_target {
        let dx = after.bounds.x - target.x;
        let dy = after.bounds.y - target.y;
        let dw = after.bounds.width - target.width;
        let dh = after.bounds.height - target.height;
        // Apply flush-border offset only when `after.bounds` matches `target` within
        // flush-border tolerance (up to 4 px per edge), so a stale/clamped capture
        // falls back cleanly to standard anchored alignment.
        if dx.abs() <= 4 && dy.abs() <= 4 && (0..=8).contains(&dw) && (0..=8).contains(&dh) {
            let base = snapshot_layout(outline, target.size(), anchor, false);
            let x = base.x + dx as f64;
            let y = base.y + dy as f64;
            return SnapshotLayout {
                x,
                y,
                width: after.width as f64,
                height: after.height as f64,
                clip: crate::core::layers::ClipRect {
                    x: outline.x as f64 - x,
                    y: outline.y as f64 - y,
                    width: outline.width as f64,
                    height: outline.height as f64,
                },
            };
        }
    }
    snapshot_layout(outline, after.size(), anchor, false)
}

/// Sample the median premultiplied BGRA color across a sub-rectangle of `snap`.
fn sample_median_bgra(snap: &Snapshot, x0: i32, y0: i32, x1: i32, y1: i32) -> [u8; 4] {
    let sw = snap.width as i32;
    let sh = snap.height as i32;
    if sw <= 0 || sh <= 0 {
        return [0, 0, 0, 255];
    }
    let lx0 = x0.clamp(0, sw - 1);
    let ly0 = y0.clamp(0, sh - 1);
    let lx1 = x1.clamp(lx0, sw - 1);
    let ly1 = y1.clamp(ly0, sh - 1);

    let mut bs = [0u8; 36];
    let mut gs = [0u8; 36];
    let mut rs = [0u8; 36];
    let mut count = 0usize;
    let stride = (snap.width as usize) * 4;

    let gx = 6i32;
    let gy = 6i32;
    for iy in 0..gy {
        let y = ly0 + ((ly1 - ly0) * iy) / (gy - 1);
        for ix in 0..gx {
            let x = lx0 + ((lx1 - lx0) * ix) / (gx - 1);
            let off = (y as usize) * stride + (x as usize) * 4;
            if off + 4 <= snap.bgra.len() {
                bs[count] = snap.bgra[off];
                gs[count] = snap.bgra[off + 1];
                rs[count] = snap.bgra[off + 2];
                count += 1;
            }
        }
    }

    if count == 0 {
        return [0, 0, 0, 255];
    }
    bs[..count].sort_unstable();
    gs[..count].sort_unstable();
    rs[..count].sort_unstable();
    let mid = count / 2;
    [bs[mid], gs[mid], rs[mid], 255]
}

/// Fill a contiguous slice of BGRA pixels with a single solid premultiplied pixel.
#[inline]
fn fill_bgra_span(dst_row: &mut [u8], px: [u8; 4]) {
    for chunk in dst_row.as_chunks_mut::<4>().0 {
        *chunk = px;
    }
}

/// Blit `snap` at true 1:1 scale inside its anchored rect (`layout`), filling
/// any uncovered margin of `outline` with a clean, solid theme-matched surface
/// color (titlebar color along the top strip when expanding horizontally, and
/// client body color everywhere else).
#[allow(clippy::too_many_arguments)]
pub(crate) fn blit_surface_fill_backdrop(
    dst: &mut [u8],
    dst_w: i32,
    dst_h: i32,
    origin: Rect,
    outline: Rect,
    snap: &Snapshot,
    layout: SnapshotLayout,
    colors: BackdropColors,
) {
    if !snap.has_valid_backing() || outline.is_empty() || dst_w <= 0 || dst_h <= 0 {
        return;
    }

    let clip_left = outline.x.max(origin.x);
    let clip_top = outline.y.max(origin.y);
    let clip_right = outline.right().min(origin.x + dst_w);
    let clip_bottom = outline.bottom().min(origin.y + dst_h);
    if clip_right <= clip_left || clip_bottom <= clip_top {
        return;
    }

    let sw = snap.width as i32;
    let sh = snap.height as i32;
    let layout_left = layout.x.round() as i32;
    let layout_top = layout.y.round() as i32;
    let layout_right = layout_left + sw;
    let layout_bottom = layout_top + sh;

    // Horizontal intersection between `clip_left..clip_right` and `snap`'s 1:1 rect.
    let copy_left = clip_left.max(layout_left).min(clip_right);
    let copy_right = clip_right.min(layout_right).max(copy_left);
    let left_fill_cols = (copy_left - clip_left) as usize;
    let copy_cols = (copy_right - copy_left) as usize;
    let right_fill_cols = (clip_right - copy_right) as usize;
    let total_cols = (clip_right - clip_left) as usize;

    let dst_stride = (dst_w as usize) * 4;
    let src_stride = (snap.width as usize) * 4;
    let dx0 = (clip_left - origin.x) as usize;
    let sx0 = (copy_left - layout_left).max(0) as usize;

    for screen_y in clip_top..clip_bottom {
        let dy = (screen_y - origin.y) as usize;
        let dst_row = &mut dst[dy * dst_stride + dx0 * 4..dy * dst_stride + (dx0 + total_cols) * 4];

        if screen_y >= layout_top && screen_y < layout_bottom && copy_cols > 0 {
            let ry = screen_y - layout_top;
            let fill_px = if ry < colors.titlebar_h {
                colors.titlebar_color
            } else {
                colors.body_color
            };

            let mid_start = left_fill_cols * 4;
            let mid_end = mid_start + copy_cols * 4;
            if left_fill_cols > 0 {
                fill_bgra_span(&mut dst_row[..mid_start], fill_px);
            }
            let sy = ry as usize;
            let src_start = sy * src_stride + sx0 * 4;
            dst_row[mid_start..mid_end]
                .copy_from_slice(&snap.bgra[src_start..src_start + copy_cols * 4]);
            if right_fill_cols > 0 {
                fill_bgra_span(&mut dst_row[mid_end..], fill_px);
            }
        } else {
            // Above or below `snap`'s 1:1 vertical bounds: always solid body color (zero streaks).
            fill_bgra_span(dst_row, colors.body_color);
        }
    }
}

/// Clamp a local rectangle to `[0..width, 0..height]`.
#[inline]
pub(crate) fn clamp_local_rect(r: Rect, width: i32, height: i32) -> Rect {
    let left = r.x.clamp(0, width);
    let top = r.y.clamp(0, height);
    let right = r.right().clamp(left, width);
    let bottom = r.bottom().clamp(top, height);
    Rect::from_ltrb(left, top, right, bottom)
}

/// Zero out a local rectangle inside a top-down BGRA surface.
pub(crate) fn clear_rect(dst: &mut [u8], dst_w: i32, dst_h: i32, rect: Rect) {
    let r = clamp_local_rect(rect, dst_w, dst_h);
    if r.is_empty() {
        return;
    }
    let stride = (dst_w as usize) * 4;
    let x_off = (r.x as usize) * 4;
    let span = (r.width as usize) * 4;
    for y in r.y..r.bottom() {
        let start = (y as usize) * stride + x_off;
        dst[start..start + span].fill(0);
    }
}

/// Clear only the region of `prev` that is NOT covered by `cur` (up to 4 strips:
/// top, bottom, left, right), avoiding redundant zero-fills of pixels about to be
/// overwritten by the current opaque frame.
pub(crate) fn clear_rect_diff(
    dst: &mut [u8],
    dst_w: i32,
    dst_h: i32,
    prev: Rect,
    cur: Option<Rect>,
) {
    let prev = clamp_local_rect(prev, dst_w, dst_h);
    if prev.is_empty() {
        return;
    }
    let Some(cur) = cur
        .map(|c| clamp_local_rect(c, dst_w, dst_h))
        .filter(|c| !c.is_empty())
    else {
        clear_rect(dst, dst_w, dst_h, prev);
        return;
    };

    // Intersection of `prev` and `cur`.
    let ix0 = prev.left().max(cur.left());
    let iy0 = prev.top().max(cur.top());
    let ix1 = prev.right().min(cur.right());
    let iy1 = prev.bottom().min(cur.bottom());
    if ix1 <= ix0 || iy1 <= iy0 {
        clear_rect(dst, dst_w, dst_h, prev);
        return;
    }

    // Top strip
    if prev.top() < iy0 {
        clear_rect(
            dst,
            dst_w,
            dst_h,
            Rect::from_ltrb(prev.left(), prev.top(), prev.right(), iy0),
        );
    }
    // Bottom strip
    if iy1 < prev.bottom() {
        clear_rect(
            dst,
            dst_w,
            dst_h,
            Rect::from_ltrb(prev.left(), iy1, prev.right(), prev.bottom()),
        );
    }
    // Left strip (between iy0..iy1)
    if prev.left() < ix0 {
        clear_rect(
            dst,
            dst_w,
            dst_h,
            Rect::from_ltrb(prev.left(), iy0, ix0, iy1),
        );
    }
    // Right strip (between iy0..iy1)
    if ix1 < prev.right() {
        clear_rect(
            dst,
            dst_w,
            dst_h,
            Rect::from_ltrb(ix1, iy0, prev.right(), iy1),
        );
    }
}

/// Premultiplied Porter-Duff `src-over` blend of one pixel with extra `alpha` (0..=255),
/// using exact shift-division (`div255`) for auto-vectorization.
#[inline]
fn blend_premul_over(dst_px: &mut [u8; 4], src_px: &[u8; 4], alpha: u8) {
    if src_px[3] == 255 {
        if alpha == 255 {
            *dst_px = *src_px;
            return;
        }
        let a = alpha as u32;
        let inv = 255 - a;
        dst_px[0] = div255(src_px[0] as u32 * a + dst_px[0] as u32 * inv) as u8;
        dst_px[1] = div255(src_px[1] as u32 * a + dst_px[1] as u32 * inv) as u8;
        dst_px[2] = div255(src_px[2] as u32 * a + dst_px[2] as u32 * inv) as u8;
        dst_px[3] = (a + div255(dst_px[3] as u32 * inv)).min(255) as u8;
        return;
    }
    let a = alpha as u32;
    let sb = div255(src_px[0] as u32 * a);
    let sg = div255(src_px[1] as u32 * a);
    let sr = div255(src_px[2] as u32 * a);
    let sa = div255(src_px[3] as u32 * a);
    let inv = 255 - sa;
    dst_px[0] = (sb + div255(dst_px[0] as u32 * inv)).min(255) as u8;
    dst_px[1] = (sg + div255(dst_px[1] as u32 * inv)).min(255) as u8;
    dst_px[2] = (sr + div255(dst_px[2] as u32 * inv)).min(255) as u8;
    dst_px[3] = (sa + div255(dst_px[3] as u32 * inv)).min(255) as u8;
}

/// Blit `snap` placed according to `layout`, clipped to `outline`, into `dst`
/// whose screen-space origin is `origin`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn blit_snapshot_layer(
    dst: &mut [u8],
    dst_w: i32,
    dst_h: i32,
    origin: Rect,
    outline: Rect,
    snap: &Snapshot,
    layout: SnapshotLayout,
    alpha: u8,
    blend_over: bool,
    x_map: &mut Vec<usize>,
) {
    if alpha == 0 || !snap.has_valid_backing() || outline.is_empty() || dst_w <= 0 || dst_h <= 0 {
        return;
    }

    let layout_left = layout.x.round() as i32;
    let layout_top = layout.y.round() as i32;
    let layout_w = (layout.width.round() as i32).max(1);
    let layout_h = (layout.height.round() as i32).max(1);

    // Intersect: overlay bounds ∩ outline ∩ placed snapshot rect.
    let clip_left = outline.x.max(origin.x).max(layout_left);
    let clip_top = outline.y.max(origin.y).max(layout_top);
    let clip_right = outline
        .right()
        .min(origin.x + dst_w)
        .min(layout_left + layout_w);
    let clip_bottom = outline
        .bottom()
        .min(origin.y + dst_h)
        .min(layout_top + layout_h);

    if clip_right <= clip_left || clip_bottom <= clip_top {
        return;
    }

    let dst_stride = (dst_w as usize) * 4;
    let src_stride = (snap.width as usize) * 4;
    let unscaled = layout_w == snap.width as i32 && layout_h == snap.height as i32;
    let cols = (clip_right - clip_left) as usize;

    if unscaled {
        let sx0 = (clip_left - layout_left) as usize;
        let dx0 = (clip_left - origin.x) as usize;
        let row_bytes = cols * 4;

        for sy_screen in clip_top..clip_bottom {
            let sy = (sy_screen - layout_top) as usize;
            let dy = (sy_screen - origin.y) as usize;
            let src_row_start = sy * src_stride + sx0 * 4;
            let dst_row_start = dy * dst_stride + dx0 * 4;

            if !blend_over && alpha == 255 {
                dst[dst_row_start..dst_row_start + row_bytes]
                    .copy_from_slice(&snap.bgra[src_row_start..src_row_start + row_bytes]);
            } else {
                let src_row = &snap.bgra[src_row_start..src_row_start + row_bytes];
                let dst_row = &mut dst[dst_row_start..dst_row_start + row_bytes];
                let src_chunks = src_row.as_chunks::<4>().0;
                let dst_chunks = dst_row.as_chunks_mut::<4>().0;
                for (d_px, s_px) in dst_chunks.iter_mut().zip(src_chunks.iter()) {
                    blend_premul_over(d_px, s_px, alpha);
                }
            }
        }
    } else {
        // Stretched path: precompute source X column map once.
        x_map.clear();
        x_map.reserve(cols);
        let sw = snap.width as usize;
        let sh = snap.height as usize;
        let lw = layout_w as usize;
        let lh = layout_h as usize;

        for screen_x in clip_left..clip_right {
            let rel_x = (screen_x - layout_left) as usize;
            let sx = ((rel_x * sw) / lw).min(sw - 1);
            x_map.push(sx * 4);
        }

        let dx0 = (clip_left - origin.x) as usize;
        for screen_y in clip_top..clip_bottom {
            let rel_y = (screen_y - layout_top) as usize;
            let sy = ((rel_y * sh) / lh).min(sh - 1);
            let src_row = &snap.bgra[sy * src_stride..(sy + 1) * src_stride];

            let dy = (screen_y - origin.y) as usize;
            let dst_row = &mut dst[dy * dst_stride + dx0 * 4..dy * dst_stride + (dx0 + cols) * 4];
            let dst_chunks = dst_row.as_chunks_mut::<4>().0;

            if !blend_over && alpha == 255 {
                for (d_px, &src_off) in dst_chunks.iter_mut().zip(x_map.iter()) {
                    d_px.copy_from_slice(&src_row[src_off..src_off + 4]);
                }
            } else {
                for (d_px, &src_off) in dst_chunks.iter_mut().zip(x_map.iter()) {
                    let s_px = [
                        src_row[src_off],
                        src_row[src_off + 1],
                        src_row[src_off + 2],
                        src_row[src_off + 3],
                    ];
                    blend_premul_over(d_px, &s_px, alpha);
                }
            }
        }
    }
}

/// Apply anti-aliased rounded corners only to the 4 `r × r` corner patches of
/// `local_outline` inside `dst`, preserving premultiplied BGRA alpha.
pub(crate) fn apply_rounded_corners(
    dst: &mut [u8],
    dst_w: i32,
    dst_h: i32,
    local_outline: Rect,
    radius: i32,
) {
    let rect = clamp_local_rect(local_outline, dst_w, dst_h);
    if rect.is_empty() || radius <= 0 {
        return;
    }
    let r = radius.min(rect.width / 2).min(rect.height / 2);
    if r <= 0 {
        return;
    }

    let rf = r as f32;
    let stride = (dst_w as usize) * 4;

    // Evaluate one quadrant of r x r pixels and mirror to all 4 corners.
    for cy in 0..r {
        for cx in 0..r {
            // Distance from corner circle center at (r, r) to pixel center (cx + 0.5, cy + 0.5).
            let dx = rf - (cx as f32 + 0.5);
            let dy = rf - (cy as f32 + 0.5);
            let dist = (dx * dx + dy * dy).sqrt();
            // Smooth 1px anti-aliasing band around radius `rf`.
            let cov = (rf + 0.5 - dist).clamp(0.0, 1.0);
            if cov >= 0.999 {
                continue;
            }
            let scale = (cov * 255.0).round() as u32;

            let corners = [
                (rect.x + cx, rect.y + cy),
                (rect.right() - 1 - cx, rect.y + cy),
                (rect.x + cx, rect.bottom() - 1 - cy),
                (rect.right() - 1 - cx, rect.bottom() - 1 - cy),
            ];
            for (px, py) in corners {
                let off = (py as usize) * stride + (px as usize) * 4;
                if scale == 0 {
                    dst[off..off + 4].fill(0);
                } else {
                    dst[off] = div255(dst[off] as u32 * scale) as u8;
                    dst[off + 1] = div255(dst[off + 1] as u32 * scale) as u8;
                    dst[off + 2] = div255(dst[off + 2] as u32 * scale) as u8;
                    dst[off + 3] = div255(dst[off + 3] as u32 * scale) as u8;
                }
            }
        }
    }
}

/// Convenience helper for creating a solid-color synthetic `Snapshot` in tests.
#[cfg(test)]
pub(crate) fn solid_snapshot(bounds: Rect, bgra: [u8; 4]) -> Snapshot {
    let w = bounds.width.max(0) as u32;
    let h = bounds.height.max(0) as u32;
    let mut buf = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..(w * h) {
        buf.extend_from_slice(&bgra);
    }
    Snapshot {
        width: w,
        height: h,
        bgra: buf,
        bounds,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blit_unscaled_and_dirty_clear_work_on_negative_multimonitor_coords() {
        let origin = Rect::new(-1920, 0, 200, 100);
        let mut dst = vec![0u8; (origin.width * origin.height * 4) as usize];
        let snap = solid_snapshot(Rect::new(-1900, 10, 40, 30), [10, 20, 30, 255]);
        let outline = Rect::new(-1900, 10, 40, 30);
        let layout = snapshot_layout(outline, snap.size(), Anchor::new(0.0, 0.0), false);
        let mut x_map = Vec::new();

        blit_snapshot_layer(
            &mut dst,
            origin.width,
            origin.height,
            origin,
            outline,
            &snap,
            layout,
            255,
            false,
            &mut x_map,
        );

        let inside = (10 * origin.width as usize + 20) * 4;
        assert_eq!(&dst[inside..inside + 4], &[10, 20, 30, 255]);
        assert_eq!(&dst[0..4], &[0, 0, 0, 0]);

        clear_rect(
            &mut dst,
            origin.width,
            origin.height,
            Rect::new(20, 10, 40, 30),
        );
        assert!(dst.iter().all(|&b| b == 0));
    }

    #[test]
    fn clear_rect_diff_clears_only_uncovered_strips() {
        let mut dst = vec![99u8; (20 * 20 * 4) as usize];
        clear_rect_diff(
            &mut dst,
            20,
            20,
            Rect::new(2, 2, 10, 10),
            Some(Rect::new(4, 4, 6, 6)),
        );
        // Pixel inside `cur` (5,5) stays untouched (99).
        let inner = (5 * 20 + 5) * 4;
        assert_eq!(&dst[inner..inner + 4], &[99, 99, 99, 99]);
        // Pixels in `prev \ cur` (2,2) and (11,11) are zeroed.
        let top_left = (2 * 20 + 2) * 4;
        assert_eq!(&dst[top_left..top_left + 4], &[0, 0, 0, 0]);
        let bot_right = (11 * 20 + 11) * 4;
        assert_eq!(&dst[bot_right..bot_right + 4], &[0, 0, 0, 0]);
        // Pixel outside `prev` (0,0) stays untouched (99).
        assert_eq!(&dst[0..4], &[99, 99, 99, 99]);
    }

    #[test]
    fn surface_fill_backdrop_preserves_1to1_interior_without_stretch_or_vertical_streaks() {
        let origin = Rect::new(0, 0, 120, 140);
        let mut dst = vec![0u8; (120 * 140 * 4) as usize];

        let mut bgra = vec![0u8; 80 * 80 * 4];
        for y in 0..80usize {
            for x in 0..80usize {
                let off = (y * 80 + x) * 4;
                let px = if y < 20 {
                    [40, 40, 40, 255]
                } else if y >= 74 {
                    if x % 8 < 4 {
                        [0, 0, 220, 255]
                    } else {
                        [0, 220, 220, 255]
                    }
                } else if x == 40 && y == 40 {
                    [0, 255, 0, 255]
                } else {
                    [200, 0, 0, 255]
                };
                bgra[off..off + 4].copy_from_slice(&px);
            }
        }
        let snap = Snapshot {
            width: 80,
            height: 80,
            bgra,
            bounds: Rect::new(10, 10, 80, 80),
        };
        let outline = Rect::new(10, 10, 100, 120);
        let layout = snapshot_layout(outline, snap.size(), Anchor::new(0.0, 0.0), false);
        let colors = BackdropColors::sample(&snap);

        blit_surface_fill_backdrop(&mut dst, 120, 140, origin, outline, &snap, layout, colors);

        let marker = (50 * 120 + 50) * 4;
        assert_eq!(&dst[marker..marker + 4], &[0, 255, 0, 255]);
        let next = (50 * 120 + 51) * 4;
        assert_eq!(&dst[next..next + 4], &[200, 0, 0, 255]);

        for x in 10..110usize {
            let below = (115 * 120 + x) * 4;
            assert_eq!(&dst[below..below + 4], &[200, 0, 0, 255]);
        }
        let right_title = (18 * 120 + 100) * 4;
        assert_eq!(&dst[right_title..right_title + 4], &[40, 40, 40, 255]);
        let outside = (130 * 120 + 110) * 4;
        assert_eq!(&dst[outside..outside + 4], &[0, 0, 0, 0]);
    }

    #[test]
    fn aligned_after_layout_preserves_flush_border_offset_for_exact_reveal() {
        let target = Rect::new(960, 0, 960, 1032);
        let after = solid_snapshot(Rect::new(959, -1, 962, 1034), [1, 2, 3, 255]);
        let layout = aligned_after_layout(target, &after, Some(target), Anchor::new(1.0, 0.0));
        assert_eq!(layout.x.round() as i32, 959);
        assert_eq!(layout.y.round() as i32, -1);
        assert!(layout_covers_outline(layout, target));
    }

    #[test]
    fn crossfade_blends_before_and_after_at_half_alpha() {
        let origin = Rect::new(0, 0, 20, 20);
        let mut dst = vec![0u8; (20 * 20 * 4) as usize];
        let before = solid_snapshot(Rect::new(0, 0, 20, 20), [0, 0, 200, 255]);
        let after = solid_snapshot(Rect::new(0, 0, 20, 20), [200, 0, 0, 255]);
        let outline = Rect::new(0, 0, 20, 20);
        let layout = snapshot_layout(outline, before.size(), Anchor::new(0.0, 0.0), false);
        let mut x_map = Vec::new();

        blit_snapshot_layer(
            &mut dst, 20, 20, origin, outline, &before, layout, 255, false, &mut x_map,
        );
        blit_snapshot_layer(
            &mut dst, 20, 20, origin, outline, &after, layout, 128, true, &mut x_map,
        );

        assert!((dst[0] as i32 - 100).abs() <= 2);
        assert_eq!(dst[1], 0);
        assert!((dst[2] as i32 - 100).abs() <= 2);
        assert_eq!(dst[3], 255);
    }

    #[test]
    fn rounded_corners_clear_outermost_pixel_and_preserve_interior() {
        let mut dst = vec![255u8; (40 * 40 * 4) as usize];
        apply_rounded_corners(&mut dst, 40, 40, Rect::new(0, 0, 40, 40), 8);

        for (x, y) in [(0, 0), (39, 0), (0, 39), (39, 39)] {
            let off = (y * 40 + x) * 4;
            assert_eq!(&dst[off..off + 4], &[0, 0, 0, 0]);
        }
        let mid = (20 * 40 + 20) * 4;
        assert_eq!(&dst[mid..mid + 4], &[255, 255, 255, 255]);
    }

    #[test]
    fn malformed_snapshot_with_short_buffer_does_not_panic() {
        let origin = Rect::new(0, 0, 20, 20);
        let mut dst = vec![0u8; (20 * 20 * 4) as usize];
        let bad_snap = Snapshot {
            width: 100,
            height: 100,
            bgra: vec![0u8; 16],
            bounds: Rect::new(0, 0, 100, 100),
        };
        let outline = Rect::new(0, 0, 20, 20);
        let layout = snapshot_layout(outline, bad_snap.size(), Anchor::new(0.0, 0.0), false);
        let mut x_map = Vec::new();
        let colors = BackdropColors::sample(&bad_snap);

        blit_snapshot_layer(
            &mut dst, 20, 20, origin, outline, &bad_snap, layout, 255, false, &mut x_map,
        );
        blit_surface_fill_backdrop(&mut dst, 20, 20, origin, outline, &bad_snap, layout, colors);
    }
}

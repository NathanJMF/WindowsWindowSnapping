//! Fast, borderless window snapshot capture using documented Win32/DWM APIs.
//!
//! Captures the target window via `PrintWindow(hwnd, hdc, PW_RENDERFULLCONTENT)`
//! (no yellow WGC capture border, no undocumented DWM internals, no DLL injection)
//! and crops the resulting DIB to `DWMWA_EXTENDED_FRAME_BOUNDS` so invisible
//! Windows 10/11 resize borders are excluded.

use windows::Win32::Foundation::{BOOL, HWND, RECT};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{
    GetLayeredWindowAttributes, GetWindowDisplayAffinity, GetWindowLongPtrW, IsIconic, IsWindow,
    IsWindowVisible, GWL_EXSTYLE, WDA_NONE, WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP,
};

use crate::core::geometry::Rect;
use crate::win32::dib::{OwnedDib, DEFAULT_MAX_DIB_BYTES};
use crate::win32::dpi::rect_from_win32 as dpi_rect_from_win32;
use crate::win32::window::{is_borderless_fullscreen, raw_rect, visible_rect};

/// Documented Win8.1+ `PrintWindow` flag that captures DirectComposition / D3D /
/// Chromium / Electron / UWP surfaces cleanly without any OS capture border.
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);

/// Defensive upper bound on capture dimensions (combined with [`DEFAULT_MAX_DIB_BYTES`]).
const MAX_CAPTURE_DIM: i32 = 16_384;

/// A cropped, top-down premultiplied BGRA snapshot of a window's visible frame.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Width of the cropped visible frame in physical pixels.
    pub width: u32,
    /// Height of the cropped visible frame in physical pixels.
    pub height: u32,
    /// Top-down premultiplied BGRA pixels (`width * height * 4` bytes).
    pub bgra: Vec<u8>,
    /// On-screen visible frame bounds (`DWMWA_EXTENDED_FRAME_BOUNDS` or `GetWindowRect`).
    pub bounds: Rect,
}

impl Snapshot {
    /// Dimensions as a `core::geometry::Size`.
    pub fn size(&self) -> crate::core::geometry::Size {
        crate::core::geometry::Size::new(self.width as i32, self.height as i32)
    }

    /// Returns `true` if `bgra` has at least `width * height * 4` bytes.
    #[inline]
    pub(crate) fn has_valid_backing(&self) -> bool {
        if self.width == 0 || self.height == 0 {
            return false;
        }
        (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|px| px.checked_mul(4))
            .is_some_and(|needed| self.bgra.len() >= needed)
    }
}

/// Reusable thread-local DIB scratch buffer for repeated `PrintWindow` captures
/// within a single animation so Tier 1 retries avoid reallocating large DIBs.
#[derive(Default)]
pub(crate) struct CaptureScratch {
    dib: Option<OwnedDib>,
}

impl CaptureScratch {
    fn acquire(&mut self, width: u32, height: u32) -> Option<&mut OwnedDib> {
        let needs_alloc = self
            .dib
            .as_ref()
            .is_none_or(|d| d.width() != width || d.height() != height);
        if needs_alloc {
            self.dib = OwnedDib::new(width, height, DEFAULT_MAX_DIB_BYTES);
        } else if let Some(d) = self.dib.as_mut() {
            d.clear_all();
        }
        self.dib.as_mut()
    }
}

/// Convert a Win32 `RECT` into a `core::geometry::Rect`.
#[inline]
pub fn rect_from_win32(r: RECT) -> Rect {
    dpi_rect_from_win32(r)
}

/// Query the window's visible on-screen frame (`DWMWA_EXTENDED_FRAME_BOUNDS`),
/// falling back to `GetWindowRect` if DWM cannot report it.
pub fn visible_frame_rect(hwnd: HWND) -> Option<Rect> {
    visible_rect(hwnd).filter(|r| !r.is_empty())
}

/// Query the raw Win32 `GetWindowRect` (including invisible resize borders).
pub fn window_rect(hwnd: HWND) -> Option<Rect> {
    raw_rect(hwnd).filter(|r| !r.is_empty())
}

/// Returns `true` if the window has display-affinity protection (`WDA_MONITOR`
/// or `WDA_EXCLUDEFROMCAPTURE`) such as DRM playback or secure dialogs.
pub fn is_window_protected(hwnd: HWND) -> bool {
    if hwnd.is_invalid() {
        return true;
    }
    let mut affinity: u32 = 0;
    // SAFETY: `affinity` is a valid stack `u32` out-parameter for `GetWindowDisplayAffinity`.
    unsafe {
        if GetWindowDisplayAffinity(hwnd, &mut affinity).is_ok() {
            return affinity != WDA_NONE.0;
        }
    }
    false
}

/// Returns `true` if `hwnd` appears to be a borderless fullscreen window covering
/// its entire monitor bounds (games, video players, presentations).
pub fn is_window_fullscreen(hwnd: HWND) -> bool {
    is_borderless_fullscreen(hwnd)
}

/// Returns `true` if `hwnd` is safe for Tier 1 temporary concealment
/// (`WS_EX_LAYERED` + `LWA_ALPHA` via `ConcealGuard`).
///
/// Rejects invalid/invisible/minimized windows, DRM-protected windows,
/// borderless fullscreen windows, `WS_EX_NOREDIRECTIONBITMAP` windows (e.g.
/// pure DirectComposition surfaces without GDI redirection), and windows that
/// already use `UpdateLayeredWindow` (where `GetLayeredWindowAttributes` fails).
pub fn is_tier1_compatible(hwnd: HWND) -> bool {
    if hwnd.is_invalid() {
        return false;
    }
    // SAFETY: Read-only Win32 window state queries on a non-null HWND.
    unsafe {
        if !IsWindow(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool()
        {
            return false;
        }
    }
    if is_window_protected(hwnd) || is_window_fullscreen(hwnd) {
        return false;
    }
    // SAFETY: Read-only `GWL_EXSTYLE` query and optional layered-attribute probe.
    unsafe {
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_NOREDIRECTIONBITMAP.0) != 0 {
            return false;
        }
        // If already WS_EX_LAYERED, only allow Tier 1 if it uses SetLayeredWindowAttributes
        // (so we can faithfully read and restore exact attributes). Windows using
        // UpdateLayeredWindow return an error from GetLayeredWindowAttributes and MUST
        // use Tier 2 so we never corrupt their per-pixel layered state.
        if (ex_style & WS_EX_LAYERED.0) != 0
            && GetLayeredWindowAttributes(hwnd, None, None, None).is_err()
        {
            return false;
        }
    }
    true
}

/// Compute the crop rectangle `(x, y, width, height)` inside a `PrintWindow` buffer
/// of size `win_rect` corresponding to the visible `ext_rect`.
#[inline]
pub(crate) fn compute_crop_region(win_rect: Rect, ext_rect: Rect) -> Option<(u32, u32, u32, u32)> {
    if win_rect.width <= 0 || win_rect.height <= 0 {
        return None;
    }
    let full_w = win_rect.width;
    let full_h = win_rect.height;

    let crop_x = (ext_rect.x - win_rect.x).clamp(0, full_w);
    let crop_y = (ext_rect.y - win_rect.y).clamp(0, full_h);
    let max_w = full_w - crop_x;
    let max_h = full_h - crop_y;
    let crop_w = ext_rect.width.clamp(0, max_w);
    let crop_h = ext_rect.height.clamp(0, max_h);

    if crop_w <= 0 || crop_h <= 0 {
        return Some((0, 0, full_w as u32, full_h as u32));
    }
    Some((crop_x as u32, crop_y as u32, crop_w as u32, crop_h as u32))
}

/// Returns `true` if every byte in the captured BGRA slice is zero (indicating a
/// failed, blank, or DRM-protected capture).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn is_all_zero_bgra(bgra: &[u8]) -> bool {
    // SAFETY: Reinterpreting a `&[u8]` slice as aligned `&[u64]` words is sound
    // because `u64` has no invalid bit patterns and `align_to` handles unaligned
    // prefix/suffix bytes safely.
    let (prefix, aligned, suffix) = unsafe { bgra.align_to::<u64>() };
    prefix.iter().all(|&b| b == 0)
        && aligned.iter().all(|&w| w == 0)
        && suffix.iter().all(|&b| b == 0)
}

/// Crop a top-down 32-bit BGRA buffer and normalize its alpha channel into valid
/// premultiplied BGRA for `UpdateLayeredWindow`.
///
/// Uses a single streaming pass over source rows (zero redundant full-buffer
/// zero-fill or extra scan passes for the common opaque path):
/// - For standard opaque windows (`preserve_alpha == false`), detects whether
///   any non-zero byte exists while copying rows and setting `alpha = 255`.
/// - For already-layered windows (`preserve_alpha == true`), preserves alpha if
///   any non-zero alpha is present (clamping RGB <= alpha for premultiplied
///   correctness), or promotes to opaque if RGB is present with all-zero alpha.
pub(crate) fn crop_and_normalize_bgra(
    src: &[u8],
    src_width: u32,
    crop_x: u32,
    crop_y: u32,
    crop_w: u32,
    crop_h: u32,
    preserve_alpha: bool,
) -> Option<Vec<u8>> {
    let row_bytes = (crop_w as usize).checked_mul(4)?;
    let total_bytes = row_bytes.checked_mul(crop_h as usize)?;
    let src_stride = (src_width as usize).checked_mul(4)?;
    let x_offset = (crop_x as usize).checked_mul(4)?;

    if crop_w == 0 || crop_h == 0 {
        return None;
    }

    // Validate the final row's bounds upfront so the inner loop has no overflow checks.
    let last_src_end = (crop_y as usize)
        .checked_add(crop_h as usize - 1)?
        .checked_mul(src_stride)?
        .checked_add(x_offset)?
        .checked_add(row_bytes)?;
    if last_src_end > src.len() {
        return None;
    }

    let mut out = Vec::with_capacity(total_bytes);
    let mut any_nonzero = 0u8;

    if !preserve_alpha {
        for row in 0..(crop_h as usize) {
            let src_start = (crop_y as usize + row) * src_stride + x_offset;
            let src_row = &src[src_start..src_start + row_bytes];
            for px in src_row.as_chunks::<4>().0 {
                any_nonzero |= px[0] | px[1] | px[2] | px[3];
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        if any_nonzero == 0 {
            return None;
        }
    } else {
        let mut has_nonzero_alpha = false;
        for row in 0..(crop_h as usize) {
            let src_start = (crop_y as usize + row) * src_stride + x_offset;
            let src_row = &src[src_start..src_start + row_bytes];
            for px in src_row.as_chunks::<4>().0 {
                any_nonzero |= px[0] | px[1] | px[2] | px[3];
                if px[3] != 0 {
                    has_nonzero_alpha = true;
                }
                out.extend_from_slice(px);
            }
        }
        if any_nonzero == 0 {
            return None;
        }
        if !has_nonzero_alpha {
            for px in out.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
        } else {
            for px in out.as_chunks_mut::<4>().0 {
                let a = px[3];
                if px[0] > a {
                    px[0] = a;
                }
                if px[1] > a {
                    px[1] = a;
                }
                if px[2] > a {
                    px[2] = a;
                }
            }
        }
    }

    Some(out)
}

/// Capture a borderless snapshot of `hwnd` cropped to `DWMWA_EXTENDED_FRAME_BOUNDS`.
///
/// Returns `None` cleanly if the window is invalid, invisible, minimized,
/// DRM-protected, fails `PrintWindow`, or produces an all-zero buffer.
pub fn capture_window(hwnd: HWND) -> Option<Snapshot> {
    if hwnd.is_invalid() {
        return None;
    }
    // SAFETY: Read-only `GWL_EXSTYLE` query on a non-null HWND.
    let is_layered = unsafe {
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        (ex_style & WS_EX_LAYERED.0) != 0
    };
    let mut scratch = CaptureScratch::default();
    capture_window_with_scratch(hwnd, is_layered, &mut scratch)
}

/// Capture a borderless snapshot of `hwnd` with an explicit `preserve_alpha` flag
/// and a reusable [`CaptureScratch`] DIB buffer.
///
/// Used by Tier 1 when `ConcealGuard` has temporarily added `WS_EX_LAYERED` to an
/// otherwise opaque window, ensuring GDI client areas are never left with alpha=0 holes.
pub(crate) fn capture_window_with_scratch(
    hwnd: HWND,
    preserve_alpha: bool,
    scratch: &mut CaptureScratch,
) -> Option<Snapshot> {
    if hwnd.is_invalid() {
        return None;
    }

    // SAFETY: Read-only Win32 window state queries on a non-null HWND.
    let eligible = unsafe {
        IsWindow(hwnd).as_bool() && IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool()
    };
    if !eligible || is_window_protected(hwnd) {
        return None;
    }

    let win_rect = window_rect(hwnd)?;
    if win_rect.width <= 0
        || win_rect.height <= 0
        || win_rect.width > MAX_CAPTURE_DIM
        || win_rect.height > MAX_CAPTURE_DIM
    {
        return None;
    }
    let ext_rect = visible_frame_rect(hwnd).unwrap_or(win_rect);
    let (crop_x, crop_y, crop_w, crop_h) = compute_crop_region(win_rect, ext_rect)?;

    let dib = scratch.acquire(win_rect.width as u32, win_rect.height as u32)?;

    // First try PW_RENDERFULLCONTENT (captures DComp/Chromium/Electron/UWP).
    // IMPORTANT: Never create a Rust `&[u8]` slice over DIB memory before
    // `PrintWindow` finishes writing; `dib.flush_and_bytes()` calls `GdiFlush()`
    // and returns a fresh, tightly-scoped read slice strictly AFTER GDI returns.
    // SAFETY: `hwnd` is a valid visible window and `dib.hdc()` is our owned
    // memory DC with no live Rust reference to its backing DIB bits.
    let ok: BOOL = unsafe { PrintWindow(hwnd, dib.hdc(), PW_RENDERFULLCONTENT) };
    let mut captured = if ok.as_bool() {
        let src_slice = dib.flush_and_bytes();
        crop_and_normalize_bgra(
            src_slice,
            win_rect.width as u32,
            crop_x,
            crop_y,
            crop_w,
            crop_h,
            preserve_alpha,
        )
    } else {
        None
    };

    // Fallback to standard PrintWindow(0) if PW_RENDERFULLCONTENT failed or was blank.
    if captured.is_none() {
        dib.clear_all();
        // SAFETY: `dib.clear_all()` dropped its mutable slice before `PrintWindow`
        // mutates the DIB backing memory.
        if unsafe { PrintWindow(hwnd, dib.hdc(), PRINT_WINDOW_FLAGS(0)) }.as_bool() {
            let src_slice = dib.flush_and_bytes();
            captured = crop_and_normalize_bgra(
                src_slice,
                win_rect.width as u32,
                crop_x,
                crop_y,
                crop_w,
                crop_h,
                preserve_alpha,
            );
        }
    }

    let bgra = captured?;
    let bounds = Rect::new(
        win_rect.x + crop_x as i32,
        win_rect.y + crop_y as i32,
        crop_w as i32,
        crop_h as i32,
    );

    Some(Snapshot {
        width: crop_w,
        height: crop_h,
        bgra,
        bounds,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_region_strips_invisible_win11_borders() {
        // Typical Win11 window with 7px invisible border on left, right, bottom.
        let win = Rect::new(93, 100, 814, 607);
        let ext = Rect::new(100, 100, 800, 600);
        assert_eq!(compute_crop_region(win, ext), Some((7, 0, 800, 600)));
    }

    #[test]
    fn crop_region_clamps_out_of_bounds_extended_rect() {
        let win = Rect::new(100, 100, 400, 300);
        let ext = Rect::new(90, 95, 450, 350);
        assert_eq!(compute_crop_region(win, ext), Some((0, 0, 400, 300)));
    }

    #[test]
    fn all_zero_detection_identifies_blank_and_nonblank() {
        assert!(is_all_zero_bgra(&[0u8; 64]));
        let mut buf = vec![0u8; 64];
        buf[63] = 1;
        assert!(!is_all_zero_bgra(&buf));
        let mut short = vec![0u8; 4];
        assert!(is_all_zero_bgra(&short));
        short[1] = 200;
        assert!(!is_all_zero_bgra(&short));
    }

    #[test]
    fn crop_and_normalize_opaque_sets_alpha_255() {
        // 4x3 image with non-zero RGB and alpha=0 (typical GDI PrintWindow output).
        let mut src = vec![0u8; 4 * 3 * 4];
        for y in 0..3 {
            for x in 0..4 {
                let idx = (y * 4 + x) * 4;
                src[idx] = (x * 40) as u8;
                src[idx + 1] = (y * 60) as u8;
                src[idx + 2] = 128;
                src[idx + 3] = 0;
            }
        }
        let cropped = crop_and_normalize_bgra(&src, 4, 1, 1, 2, 2, false).unwrap();
        assert_eq!(cropped.len(), 2 * 2 * 4);
        // Pixel (0,0) in crop corresponds to (1,1) in src: B=40, G=60, R=128, A=255
        assert_eq!(&cropped[0..4], &[40, 60, 128, 255]);
        assert!(cropped.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
    }

    #[test]
    fn crop_and_normalize_returns_none_for_all_zero_drm_capture() {
        let src = vec![0u8; 8 * 8 * 4];
        assert!(crop_and_normalize_bgra(&src, 8, 1, 1, 4, 4, false).is_none());
    }

    #[test]
    fn crop_and_normalize_layered_clamps_premultiplied_rgb() {
        let src = vec![200, 100, 50, 120, 10, 20, 30, 0];
        let out = crop_and_normalize_bgra(&src, 2, 0, 0, 2, 1, true).unwrap();
        assert_eq!(&out[0..4], &[120, 100, 50, 120]);
        assert_eq!(&out[4..8], &[0, 0, 0, 0]);
    }
}

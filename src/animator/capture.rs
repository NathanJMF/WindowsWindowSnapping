//! Fast, borderless window snapshot capture using documented Win32/DWM APIs.
//!
//! Captures the target window via `PrintWindow(hwnd, hdc, PW_RENDERFULLCONTENT)`
//! (no yellow WGC capture border, no undocumented DWM internals, no DLL injection)
//! and crops the resulting DIB to `DWMWA_EXTENDED_FRAME_BOUNDS` so invisible
//! Windows 10/11 resize borders are excluded.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;

use windows::Win32::Foundation::{BOOL, HWND, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW,
    MonitorFromWindow, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{
    GetLayeredWindowAttributes, GetWindowDisplayAffinity, GetWindowLongPtrW, GetWindowRect,
    IsIconic, IsWindow, IsWindowVisible, GWL_EXSTYLE, GWL_STYLE, WDA_NONE, WS_CAPTION,
    WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP,
};

use crate::core::geometry::Rect;

/// Documented Win8.1+ `PrintWindow` flag that captures DirectComposition / D3D /
/// Chromium / Electron / UWP surfaces cleanly without any OS capture border.
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);

/// Defensive upper bound on capture dimensions to guard against pathological
/// window sizes causing huge allocations.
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
}

/// RAII guard for a screen `HDC` obtained via `GetDC(None)`.
struct ScreenDcGuard(HDC);

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = ReleaseDC(HWND::default(), self.0);
            }
        }
    }
}

/// RAII guard for a memory `HDC` created via `CreateCompatibleDC`.
struct MemDcGuard(HDC);

impl Drop for MemDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

/// RAII guard for an `HBITMAP` created via `CreateDIBSection`.
struct BitmapGuard(HBITMAP);

impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteObject(self.0);
            }
        }
    }
}

/// RAII guard restoring the previously selected `HGDIOBJ` into a memory DC before
/// either the DC or the bitmap is deleted.
struct SelectGuard {
    hdc: HDC,
    prev: HGDIOBJ,
}

impl Drop for SelectGuard {
    fn drop(&mut self) {
        if !self.hdc.is_invalid() && !self.prev.is_invalid() {
            unsafe {
                let _ = SelectObject(self.hdc, self.prev);
            }
        }
    }
}

/// Convert a Win32 `RECT` into a `core::geometry::Rect`.
#[inline]
pub fn rect_from_win32(r: RECT) -> Rect {
    Rect::from_ltrb(r.left, r.top, r.right, r.bottom)
}

/// Query the window's visible on-screen frame (`DWMWA_EXTENDED_FRAME_BOUNDS`),
/// falling back to `GetWindowRect` if DWM cannot report it.
pub fn visible_frame_rect(hwnd: HWND) -> Option<Rect> {
    if hwnd.is_invalid() {
        return None;
    }
    unsafe {
        if !IsWindow(hwnd).as_bool() {
            return None;
        }
        let mut ext = RECT::default();
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut ext as *mut RECT as *mut c_void,
            size_of::<RECT>() as u32,
        );
        if hr.is_ok() {
            let r = rect_from_win32(ext);
            if !r.is_empty() {
                return Some(r);
            }
        }
        let mut wr = RECT::default();
        if GetWindowRect(hwnd, &mut wr).is_ok() {
            let r = rect_from_win32(wr);
            if !r.is_empty() {
                return Some(r);
            }
        }
    }
    None
}

/// Query the raw Win32 `GetWindowRect` (including invisible resize borders).
pub fn window_rect(hwnd: HWND) -> Option<Rect> {
    if hwnd.is_invalid() {
        return None;
    }
    unsafe {
        if !IsWindow(hwnd).as_bool() {
            return None;
        }
        let mut wr = RECT::default();
        if GetWindowRect(hwnd, &mut wr).is_ok() {
            let r = rect_from_win32(wr);
            if !r.is_empty() {
                return Some(r);
            }
        }
    }
    None
}

/// Returns `true` if the window has display-affinity protection (`WDA_MONITOR`
/// or `WDA_EXCLUDEFROMCAPTURE`) such as DRM playback or secure dialogs.
pub fn is_window_protected(hwnd: HWND) -> bool {
    if hwnd.is_invalid() {
        return true;
    }
    let mut affinity: u32 = 0;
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
    if hwnd.is_invalid() {
        return false;
    }
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if (style & WS_CAPTION.0) != 0 {
            return false;
        }
        let Some(bounds) = visible_frame_rect(hwnd) else {
            return false;
        };
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if hmon.is_invalid() {
            return false;
        }
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut info).as_bool() {
            return false;
        }
        let mon = rect_from_win32(info.rcMonitor);
        bounds.x <= mon.x
            && bounds.y <= mon.y
            && bounds.right() >= mon.right()
            && bounds.bottom() >= mon.bottom()
    }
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
    unsafe {
        if !IsWindow(hwnd).as_bool()
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
        {
            return false;
        }
        if is_window_protected(hwnd) || is_window_fullscreen(hwnd) {
            return false;
        }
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
pub(crate) fn is_all_zero_bgra(bgra: &[u8]) -> bool {
    // Check 8 bytes at a time for speed on 4K captures.
    let (prefix, aligned, suffix) = unsafe { bgra.align_to::<u64>() };
    prefix.iter().all(|&b| b == 0)
        && aligned.iter().all(|&w| w == 0)
        && suffix.iter().all(|&b| b == 0)
}

/// Crop a top-down 32-bit BGRA buffer and normalize its alpha channel into valid
/// premultiplied BGRA for `UpdateLayeredWindow`.
///
/// - For standard opaque windows (`preserve_alpha == false`), forces `alpha = 255`
///   inside the visible extended frame bounds because GDI widgets commonly leave
///   the alpha byte at `0` in `PrintWindow` DIBs.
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

    let mut out = vec![0u8; total_bytes];
    for row in 0..(crop_h as usize) {
        let src_start = (crop_y as usize + row).checked_mul(src_stride)?.checked_add(x_offset)?;
        let src_end = src_start.checked_add(row_bytes)?;
        if src_end > src.len() {
            return None;
        }
        let dst_start = row * row_bytes;
        out[dst_start..dst_start + row_bytes].copy_from_slice(&src[src_start..src_end]);
    }

    if is_all_zero_bgra(&out) {
        return None;
    }

    if !preserve_alpha {
        for px in out.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    } else {
        let has_nonzero_alpha = out.as_chunks::<4>().0.iter().any(|px| px[3] != 0);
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
    let is_layered = unsafe {
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        (ex_style & WS_EX_LAYERED.0) != 0
    };
    capture_window_with_alpha(hwnd, is_layered)
}

/// Capture a borderless snapshot of `hwnd` with an explicit `preserve_alpha` flag.
///
/// Used by Tier 1 when `ConcealGuard` has temporarily added `WS_EX_LAYERED` to an
/// otherwise opaque window, ensuring GDI client areas are never left with alpha=0 holes.
pub(crate) fn capture_window_with_alpha(hwnd: HWND, preserve_alpha: bool) -> Option<Snapshot> {
    if hwnd.is_invalid() {
        return None;
    }

    unsafe {
        if !IsWindow(hwnd).as_bool()
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
        {
            return None;
        }
        if is_window_protected(hwnd) {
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

        let screen_dc = ScreenDcGuard(GetDC(HWND::default()));
        if screen_dc.0.is_invalid() {
            return None;
        }

        let mem_dc = MemDcGuard(CreateCompatibleDC(screen_dc.0));
        if mem_dc.0.is_invalid() {
            return None;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: win_rect.width,
                // Negative height => top-down DIB matching screen scanline order.
                biHeight: -win_rect.height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [Default::default()],
        };

        let mut bits: *mut c_void = ptr::null_mut();
        let bitmap = BitmapGuard(
            CreateDIBSection(mem_dc.0, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?,
        );
        if bitmap.0.is_invalid() || bits.is_null() {
            return None;
        }

        let prev = SelectObject(mem_dc.0, bitmap.0);
        if prev.is_invalid() {
            return None;
        }
        let _select_guard = SelectGuard {
            hdc: mem_dc.0,
            prev,
        };

        let total_src_bytes = (win_rect.width as usize)
            .checked_mul(win_rect.height as usize)?
            .checked_mul(4)?;
        let src_slice = std::slice::from_raw_parts(bits as *const u8, total_src_bytes);

        // First try PW_RENDERFULLCONTENT (captures DComp/Chromium/Electron/UWP).
        let ok: BOOL = PrintWindow(hwnd, mem_dc.0, PW_RENDERFULLCONTENT);
        let mut captured = if ok.as_bool() {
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
            ptr::write_bytes(bits as *mut u8, 0, total_src_bytes);
            if PrintWindow(hwnd, mem_dc.0, PRINT_WINDOW_FLAGS(0)).as_bool() {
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

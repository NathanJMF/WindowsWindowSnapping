//! Borderless, click-through, no-activate overlay window and optional live DWM
//! thumbnail host spanning the virtual bounding box of `from ∪ to`.
//!
//! Renders cropped/anchored 1:1 "before" and "after" snapshots (with a clean
//! theme-matched solid surface fill — never stretching window UI or streaking
//! edge pixels — for any growing margin not yet covered by `after`) with
//! anti-aliased rounded corners via `UpdateLayeredWindowIndirect` (with dirty-
//! rect updates so multi-monitor crossings stay sub-millisecond).
//!
//! All Win32/GDI/DWM handles are owned by RAII `Drop` guards so an overlay or
//! thumbnail can never be orphaned on cancel, error, or panic.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::Once;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{BOOL, COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmGetWindowAttribute, DwmQueryThumbnailSourceSize,
    DwmRegisterThumbnail, DwmSetWindowAttribute, DwmUnregisterThumbnail,
    DwmUpdateThumbnailProperties, DWMNCRP_DISABLED, DWMWA_NCRENDERING_POLICY,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUNDSMALL,
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE,
    DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetStockObject,
    ReleaseDC, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    BLACK_BRUSH, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HBRUSH, HDC, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SetWindowPos, ShowWindow,
    UpdateLayeredWindow, UpdateLayeredWindowIndirect, CS_HREDRAW, CS_VREDRAW, HWND_TOPMOST,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, UPDATELAYEREDWINDOWINFO, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::animator::capture::Snapshot;
use crate::core::geometry::{Anchor, Rect, Size};
use crate::core::layers::{revealed_window_layout, snapshot_layout, SnapshotLayout};

const OVERLAY_CLASS_NAME: PCWSTR = w!("WwsSnapOverlayWindow");
const THUMBNAIL_CLASS_NAME: PCWSTR = w!("WwsSnapThumbnailHost");
const MAX_OVERLAY_DIM: i32 = 16_384;

static REGISTER_CLASSES: Once = Once::new();

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn ensure_window_classes_registered() {
    REGISTER_CLASSES.call_once(|| unsafe {
        let hmodule = GetModuleHandleW(None).unwrap_or_default();
        let hinstance = HINSTANCE(hmodule.0);

        let overlay_wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(overlay_wnd_proc),
            hInstance: hinstance,
            lpszClassName: OVERLAY_CLASS_NAME,
            ..Default::default()
        };
        let _ = RegisterClassW(&overlay_wc);

        let black_brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
        let thumb_wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(overlay_wnd_proc),
            hInstance: hinstance,
            hbrBackground: black_brush,
            lpszClassName: THUMBNAIL_CLASS_NAME,
            ..Default::default()
        };
        let _ = RegisterClassW(&thumb_wc);
    });
}

/// Compute the physical corner radius matching Windows 11 window rounding at the
/// target window's DPI and `DWMWA_WINDOW_CORNER_PREFERENCE`.
pub fn corner_radius_for_window(hwnd: HWND) -> i32 {
    if hwnd.is_invalid() {
        return 8;
    }
    unsafe {
        let mut pref: i32 = 0;
        let base_dip = if DwmGetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &mut pref as *mut i32 as *mut c_void,
            size_of::<i32>() as u32,
        )
        .is_ok()
        {
            if pref == DWMWCP_DONOTROUND.0 {
                return 0;
            } else if pref == DWMWCP_ROUNDSMALL.0 {
                4.0
            } else {
                8.0
            }
        } else {
            8.0
        };

        let dpi = GetDpiForWindow(hwnd);
        let scale = if dpi >= 48 { dpi as f64 / 96.0 } else { 1.0 };
        ((base_dip * scale).round() as i32).clamp(0, 24)
    }
}

/// Parameters describing all visual layers to composite for a single animation frame.
pub struct FrameLayers<'a> {
    /// Current animated window outline in virtual screen coordinates.
    pub outline: Rect,
    /// Fixed content anchor from `core::layers::content_anchor`.
    pub anchor: Anchor,
    /// Whether the motion is growing on at least one axis (`EasedPath::growing()`).
    pub growing: bool,
    /// Captured "before" snapshot of the window.
    pub before: &'a Snapshot,
    /// Optional freshly captured "after" snapshot once the app has reflowed.
    pub after: Option<&'a Snapshot>,
    /// Optional target reference rect used to preserve exact sub-pixel flush-border
    /// alignment of `after` relative to the landed window (`path.end`).
    pub after_target: Option<Rect>,
    /// Handover crossfade progress (`0.0..=1.0`), or `None` before handover begins.
    pub fade: Option<f64>,
    /// Overall constant opacity (`0..=255`) applied to the overlay surface.
    pub global_alpha: u8,
    /// Physical rounded-corner radius in pixels (`0` for sharp corners).
    pub corner_radius: i32,
}

/// Click-through, no-activate borderless layered window spanning `from ∪ to`.
pub struct OverlayWindow {
    hwnd: HWND,
    bounds: Rect,
    mem_dc: HDC,
    bitmap: HBITMAP,
    prev_obj: HGDIOBJ,
    bits: *mut u8,
    byte_len: usize,
    prev_dirty: Option<Rect>,
    visible: bool,
    x_map_scratch: Vec<usize>,
}

impl OverlayWindow {
    /// Create a hidden overlay window spanning `bounds` (the virtual bounding box
    /// of `from ∪ to`, supporting negative multi-monitor coordinates).
    pub fn new(bounds: Rect) -> Option<Self> {
        if bounds.width <= 0
            || bounds.height <= 0
            || bounds.width > MAX_OVERLAY_DIM
            || bounds.height > MAX_OVERLAY_DIM
        {
            return None;
        }
        ensure_window_classes_registered();

        unsafe {
            let hmodule = GetModuleHandleW(None).unwrap_or_default();
            let ex_style = WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_NOACTIVATE
                | WS_EX_TOOLWINDOW
                | WS_EX_TOPMOST;

            let hwnd = CreateWindowExW(
                ex_style,
                OVERLAY_CLASS_NAME,
                w!(""),
                WS_POPUP,
                bounds.x,
                bounds.y,
                bounds.width,
                bounds.height,
                HWND::default(),
                None,
                HINSTANCE(hmodule.0),
                None,
            )
            .ok()?;

            if hwnd.is_invalid() {
                return None;
            }

            let screen_dc = GetDC(HWND::default());
            if screen_dc.is_invalid() {
                let _ = DestroyWindow(hwnd);
                return None;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            let _ = ReleaseDC(HWND::default(), screen_dc);
            if mem_dc.is_invalid() {
                let _ = DestroyWindow(hwnd);
                return None;
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: bounds.width,
                    biHeight: -bounds.height, // top-down BGRA
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                bmiColors: [Default::default()],
            };

            let mut bits: *mut c_void = ptr::null_mut();
            let bitmap = match CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bmp) if !bmp.is_invalid() && !bits.is_null() => bmp,
                _ => {
                    let _ = DeleteDC(mem_dc);
                    let _ = DestroyWindow(hwnd);
                    return None;
                }
            };

            let prev_obj = SelectObject(mem_dc, bitmap);
            if prev_obj.is_invalid() {
                let _ = DeleteObject(bitmap);
                let _ = DeleteDC(mem_dc);
                let _ = DestroyWindow(hwnd);
                return None;
            }

            let byte_len = match (bounds.width as usize)
                .checked_mul(bounds.height as usize)
                .and_then(|n| n.checked_mul(4))
            {
                Some(len) => len,
                None => {
                    let _ = SelectObject(mem_dc, prev_obj);
                    let _ = DeleteObject(bitmap);
                    let _ = DeleteDC(mem_dc);
                    let _ = DestroyWindow(hwnd);
                    return None;
                }
            };

            // DIB starts zeroed (fully transparent).
            ptr::write_bytes(bits as *mut u8, 0, byte_len);

            Some(Self {
                hwnd,
                bounds,
                mem_dc,
                bitmap,
                prev_obj,
                bits: bits as *mut u8,
                byte_len,
                prev_dirty: None,
                visible: false,
                x_map_scratch: Vec::with_capacity(bounds.width as usize),
            })
        }
    }

    /// Raw window handle of this overlay (for Z-order placement).
    #[inline]
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Virtual screen-space bounding box covered by this overlay.
    #[inline]
    pub fn bounds(&self) -> Rect {
        self.bounds
    }

    /// Re-assert `HWND_TOPMOST` Z-order on this overlay without activating or
    /// moving it. Call after `apply(to)` or `conceal.restore()` so the target
    /// window can never jump above the animation overlay.
    pub fn ensure_topmost(&self) {
        if self.visible && !self.hwnd.is_invalid() {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
        }
    }

    /// Composite the frame's layers into the overlay DIB and present via
    /// `UpdateLayeredWindowIndirect` (with dirty-rect optimization).
    pub fn render_frame(&mut self, layers: &FrameLayers<'_>) -> bool {
        let dst_w = self.bounds.width;
        let dst_h = self.bounds.height;
        let dst = unsafe { std::slice::from_raw_parts_mut(self.bits, self.byte_len) };

        // Clear only the previous frame's dirty rectangle.
        if let Some(prev) = self.prev_dirty {
            clear_rect(dst, dst_w, dst_h, prev);
        }

        let local_outline = clamp_local_rect(
            Rect::new(
                layers.outline.x - self.bounds.x,
                layers.outline.y - self.bounds.y,
                layers.outline.width,
                layers.outline.height,
            ),
            dst_w,
            dst_h,
        );

        let cur_dirty = if layers.global_alpha == 0 || local_outline.is_empty() {
            None
        } else {
            let natural = layers.before.size();
            let fade = layers.fade.map(|f| f.clamp(0.0, 1.0));
            let cover_layout = snapshot_layout(layers.outline, natural, layers.anchor, false);
            let after_layout = layers
                .after
                .map(|after| aligned_after_layout(layers.outline, after, layers.after_target, layers.anchor));

            if layers.growing {
                // Growing layer stack (bottom -> top) matching Ubuntu's reveal.js,
                // WITHOUT stretching window UI or streaking edge pixels:
                // 1. If `after` does not yet cover `outline`, fill `outline` with 1:1
                //    `before` plus a clean solid theme-matched surface fill.
                // 2. Reflowed 1:1 `after` snapshot underneath the fading cover (shown
                //    immediately as soon as captured, just like Ubuntu's live actor).
                // 3. Crisp 1:1 `before` cover on top, fading out (255 -> 0) during handover.
                let after_covers = after_layout
                    .is_some_and(|l| layout_covers_outline(l, layers.outline));

                if let (Some(after), Some(a_layout)) = (layers.after, after_layout) {
                    if after_covers {
                        blit_snapshot_layer(
                            dst,
                            dst_w,
                            dst_h,
                            self.bounds,
                            layers.outline,
                            after,
                            a_layout,
                            255,
                            false,
                            &mut self.x_map_scratch,
                        );
                    } else {
                        blit_surface_fill_backdrop(
                            dst,
                            dst_w,
                            dst_h,
                            self.bounds,
                            layers.outline,
                            layers.before,
                            cover_layout,
                        );
                        blit_snapshot_layer(
                            dst,
                            dst_w,
                            dst_h,
                            self.bounds,
                            layers.outline,
                            after,
                            a_layout,
                            255,
                            true,
                            &mut self.x_map_scratch,
                        );
                    }

                    let cover_alpha = match fade {
                        Some(f) => ((1.0 - f) * 255.0).round() as u8,
                        None => 255,
                    };
                    if cover_alpha > 0 {
                        blit_snapshot_layer(
                            dst,
                            dst_w,
                            dst_h,
                            self.bounds,
                            layers.outline,
                            layers.before,
                            cover_layout,
                            cover_alpha,
                            true,
                            &mut self.x_map_scratch,
                        );
                    }
                } else {
                    // Before `after` is available (or in Tier 2 growing): draw 1:1 `before`
                    // anchored cleanly with solid theme-matched surface fill (zero stretch/streaks).
                    blit_surface_fill_backdrop(
                        dst,
                        dst_w,
                        dst_h,
                        self.bounds,
                        layers.outline,
                        layers.before,
                        cover_layout,
                    );
                }
            } else {
                // Shrinking / same-size layer stack (bottom -> top) matching Ubuntu's reveal.js:
                // 1. Crisp 1:1 `before` cropped to `outline` (with solid surface fallback only if
                //    an interrupted animation started from a slightly smaller snapshot).
                if layout_covers_outline(cover_layout, layers.outline) {
                    blit_snapshot_layer(
                        dst,
                        dst_w,
                        dst_h,
                        self.bounds,
                        layers.outline,
                        layers.before,
                        cover_layout,
                        255,
                        false,
                        &mut self.x_map_scratch,
                    );
                } else {
                    blit_surface_fill_backdrop(
                        dst,
                        dst_w,
                        dst_h,
                        self.bounds,
                        layers.outline,
                        layers.before,
                        cover_layout,
                    );
                }

                // 2. Reflowed 1:1 `after` snapshot fading IN on top (0 -> 255) during handover.
                if let (Some(after), Some(a_layout), Some(f)) = (layers.after, after_layout, fade) {
                    let live_alpha = (f * 255.0).round() as u8;
                    if live_alpha > 0 {
                        blit_snapshot_layer(
                            dst,
                            dst_w,
                            dst_h,
                            self.bounds,
                            layers.outline,
                            after,
                            a_layout,
                            live_alpha,
                            true,
                            &mut self.x_map_scratch,
                        );
                    }
                }
            }

            if layers.corner_radius > 0 {
                apply_rounded_corners(dst, dst_w, dst_h, local_outline, layers.corner_radius);
            }

            Some(local_outline)
        };

        let upload_dirty = match (self.prev_dirty, cur_dirty) {
            (Some(a), Some(b)) => Some(a.union(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        self.prev_dirty = cur_dirty;

        self.commit_surface(layers.global_alpha, upload_dirty)
    }

    /// Update only the global opacity of the already-rendered frame (zero pixel
    /// re-blitting; ideal for trailing fade-out over a landed window).
    pub fn set_global_alpha(&mut self, global_alpha: u8) -> bool {
        self.commit_surface(global_alpha, None)
    }

    /// Hide the overlay immediately without destroying it yet.
    pub fn hide(&mut self) {
        if self.visible && !self.hwnd.is_invalid() {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
    }

    fn commit_surface(&mut self, global_alpha: u8, dirty: Option<Rect>) -> bool {
        unsafe {
            let pt_dst = POINT {
                x: self.bounds.x,
                y: self.bounds.y,
            };
            let size = SIZE {
                cx: self.bounds.width,
                cy: self.bounds.height,
            };
            let pt_src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: global_alpha,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };

            let dirty_win32 = dirty.map(|r| RECT {
                left: r.x,
                top: r.y,
                right: r.right(),
                bottom: r.bottom(),
            });

            // Must call full UpdateLayeredWindow (without prcDirty) on the very
            // first commit before the layered surface has been initialized.
            let updated = if self.visible {
                if let Some(ref rc) = dirty_win32 {
                    let info = UPDATELAYEREDWINDOWINFO {
                        cbSize: size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
                        hdcDst: HDC::default(),
                        pptDst: &pt_dst,
                        psize: &size,
                        hdcSrc: self.mem_dc,
                        pptSrc: &pt_src,
                        crKey: COLORREF(0),
                        pblend: &blend,
                        dwFlags: ULW_ALPHA,
                        prcDirty: rc,
                    };
                    if UpdateLayeredWindowIndirect(self.hwnd, &info).as_bool() {
                        true
                    } else {
                        UpdateLayeredWindow(
                            self.hwnd,
                            HDC::default(),
                            Some(&pt_dst),
                            Some(&size),
                            self.mem_dc,
                            Some(&pt_src),
                            COLORREF(0),
                            Some(&blend),
                            ULW_ALPHA,
                        )
                        .is_ok()
                    }
                } else {
                    UpdateLayeredWindow(
                        self.hwnd,
                        HDC::default(),
                        Some(&pt_dst),
                        Some(&size),
                        self.mem_dc,
                        Some(&pt_src),
                        COLORREF(0),
                        Some(&blend),
                        ULW_ALPHA,
                    )
                    .is_ok()
                }
            } else {
                UpdateLayeredWindow(
                    self.hwnd,
                    HDC::default(),
                    Some(&pt_dst),
                    Some(&size),
                    self.mem_dc,
                    Some(&pt_src),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                )
                .is_ok()
            };

            if updated && !self.visible {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
                );
                self.visible = true;
            }
            updated
        }
    }
}

impl Drop for OverlayWindow {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_invalid() {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            if !self.mem_dc.is_invalid() && !self.prev_obj.is_invalid() {
                let _ = SelectObject(self.mem_dc, self.prev_obj);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap);
            }
            if !self.mem_dc.is_invalid() {
                let _ = DeleteDC(self.mem_dc);
            }
            if !self.hwnd.is_invalid() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

/// Optional GPU-composited live DWM thumbnail host (`DwmRegisterThumbnail` /
/// `DwmUpdateThumbnailProperties`).
///
/// Hosted on a dedicated non-layered transparent top-level popup window (using
/// `DwmExtendFrameIntoClientArea(-1)`) because Win32 `UpdateLayeredWindow`
/// conflicts with `DwmRegisterThumbnail` on the same destination HWND.
///
/// Note: DWM thumbnails inherit the source window's top-level `LWA_ALPHA`, so
/// this host is used when the source window is opaque (visible) and we want
/// GPU-composited live cropping and crossfading.
pub struct DwmThumbnailHost {
    hwnd: HWND,
    thumb: isize,
    bounds: Rect,
    visible: bool,
}

impl DwmThumbnailHost {
    /// Create a transparent top-level thumbnail host spanning `bounds` and
    /// register a live DWM thumbnail of `source_hwnd`.
    pub fn new(bounds: Rect, source_hwnd: HWND) -> Option<Self> {
        if bounds.is_empty() || source_hwnd.is_invalid() {
            return None;
        }
        ensure_window_classes_registered();

        unsafe {
            let hmodule = GetModuleHandleW(None).unwrap_or_default();
            let ex_style =
                WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
            let hwnd = CreateWindowExW(
                ex_style,
                THUMBNAIL_CLASS_NAME,
                w!(""),
                WS_POPUP,
                bounds.x,
                bounds.y,
                bounds.width,
                bounds.height,
                HWND::default(),
                None,
                HINSTANCE(hmodule.0),
                None,
            )
            .ok()?;

            if hwnd.is_invalid() {
                return None;
            }

            // Disable non-client borders/shadows and make client area transparent glass.
            let ncrp = DWMNCRP_DISABLED.0;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_NCRENDERING_POLICY,
                &ncrp as *const i32 as *const c_void,
                size_of::<i32>() as u32,
            );
            let corner = DWMWCP_DONOTROUND.0;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner as *const i32 as *const c_void,
                size_of::<i32>() as u32,
            );
            let margins = MARGINS {
                cxLeftWidth: -1,
                cxRightWidth: -1,
                cyTopHeight: -1,
                cyBottomHeight: -1,
            };
            if DwmExtendFrameIntoClientArea(hwnd, &margins).is_err() {
                let _ = DestroyWindow(hwnd);
                return None;
            }

            let thumb = match DwmRegisterThumbnail(hwnd, source_hwnd) {
                Ok(t) if t != 0 => t,
                _ => {
                    let _ = DestroyWindow(hwnd);
                    return None;
                }
            };

            Some(Self {
                hwnd,
                thumb,
                bounds,
                visible: false,
            })
        }
    }

    /// Update the GPU-composited thumbnail crop, destination rect, and opacity.
    pub fn update(
        &mut self,
        outline: Rect,
        source_visible_rect: Rect,
        source_window_rect: Rect,
        anchor: Anchor,
        opacity: u8,
        show: bool,
    ) -> bool {
        unsafe {
            let Ok(src_size) = DwmQueryThumbnailSourceSize(self.thumb) else {
                return false;
            };
            if src_size.cx <= 0 || src_size.cy <= 0 || outline.is_empty() {
                return false;
            }

            // Align the source's visible frame inside `outline` per core::layers.
            let layout = revealed_window_layout(
                source_visible_rect,
                (source_window_rect.x, source_window_rect.y),
                outline,
                anchor,
            );

            // Convert the clipped region into source-window coordinates clamped to `src_size`.
            let src_left = (layout.clip.x.round() as i32).clamp(0, src_size.cx);
            let src_top = (layout.clip.y.round() as i32).clamp(0, src_size.cy);
            let src_right =
                ((layout.clip.x + layout.clip.width).round() as i32).clamp(src_left, src_size.cx);
            let src_bottom =
                ((layout.clip.y + layout.clip.height).round() as i32).clamp(src_top, src_size.cy);

            if src_right <= src_left || src_bottom <= src_top {
                return false;
            }

            let dst_left = (outline.x - self.bounds.x).clamp(0, self.bounds.width);
            let dst_top = (outline.y - self.bounds.y).clamp(0, self.bounds.height);
            let dst_right = (dst_left + (src_right - src_left)).clamp(dst_left, self.bounds.width);
            let dst_bottom =
                (dst_top + (src_bottom - src_top)).clamp(dst_top, self.bounds.height);

            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION
                    | DWM_TNP_RECTSOURCE
                    | DWM_TNP_OPACITY
                    | DWM_TNP_VISIBLE
                    | DWM_TNP_SOURCECLIENTAREAONLY,
                rcDestination: RECT {
                    left: dst_left,
                    top: dst_top,
                    right: dst_right,
                    bottom: dst_bottom,
                },
                rcSource: RECT {
                    left: src_left,
                    top: src_top,
                    right: src_right,
                    bottom: src_bottom,
                },
                opacity,
                fVisible: BOOL(if show && opacity > 0 { 1 } else { 0 }),
                fSourceClientAreaOnly: BOOL(0),
            };

            if DwmUpdateThumbnailProperties(self.thumb, &props).is_err() {
                return false;
            }

            if show && opacity > 0 && !self.visible {
                // Use SetWindowPos(SWP_NOZORDER | SWP_SHOWWINDOW) instead of ShowWindow so
                // any prior `insert_after(overlay.hwnd())` Z-order placement is preserved.
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND::default(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
                );
                self.visible = true;
            } else if (!show || opacity == 0) && self.visible {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                self.visible = false;
            }
            true
        }
    }

    /// Position this thumbnail host immediately above or below another overlay HWND.
    pub fn insert_after(&self, insert_after: HWND) {
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                insert_after,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }
}

impl Drop for DwmThumbnailHost {
    fn drop(&mut self) {
        unsafe {
            if self.thumb != 0 {
                let _ = DwmUnregisterThumbnail(self.thumb);
                self.thumb = 0;
            }
            if !self.hwnd.is_invalid() {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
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
/// Using the per-channel median automatically rejects text, icons, scrollbars,
/// and status-bar highlights so the fill matches the window's clean background.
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
///
/// Unlike stretching or edge-clamping, this NEVER stretches text/UI and NEVER
/// smears status bars or scrollbars into vertical/horizontal streaks.
#[allow(clippy::too_many_arguments)]
pub(crate) fn blit_surface_fill_backdrop(
    dst: &mut [u8],
    dst_w: i32,
    dst_h: i32,
    origin: Rect,
    outline: Rect,
    snap: &Snapshot,
    layout: SnapshotLayout,
) {
    if snap.width == 0 || snap.height == 0 || outline.is_empty() {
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
            let fill_px = if ry < titlebar_h {
                titlebar_color
            } else {
                body_color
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
            fill_bgra_span(dst_row, body_color);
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

/// Premultiplied Porter-Duff `src-over` blend of one pixel with extra `alpha` (0..=255).
#[inline]
fn blend_premul_over(dst_px: &mut [u8; 4], src_px: &[u8; 4], alpha: u8) {
    if alpha == 255 && src_px[3] == 255 {
        *dst_px = *src_px;
        return;
    }
    let a = alpha as u32;
    let sb = (src_px[0] as u32 * a + 127) / 255;
    let sg = (src_px[1] as u32 * a + 127) / 255;
    let sr = (src_px[2] as u32 * a + 127) / 255;
    let sa = (src_px[3] as u32 * a + 127) / 255;
    let inv = 255 - sa;
    dst_px[0] = (sb + (dst_px[0] as u32 * inv + 127) / 255).min(255) as u8;
    dst_px[1] = (sg + (dst_px[1] as u32 * inv + 127) / 255).min(255) as u8;
    dst_px[2] = (sr + (dst_px[2] as u32 * inv + 127) / 255).min(255) as u8;
    dst_px[3] = (sa + (dst_px[3] as u32 * inv + 127) / 255).min(255) as u8;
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
    if alpha == 0 || snap.width == 0 || snap.height == 0 || outline.is_empty() {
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
                for i in 0..cols {
                    let off = i * 4;
                    let s = [
                        src_row[off],
                        src_row[off + 1],
                        src_row[off + 2],
                        src_row[off + 3],
                    ];
                    let d = &mut dst_row[off..off + 4];
                    let mut d_arr = [d[0], d[1], d[2], d[3]];
                    blend_premul_over(&mut d_arr, &s, alpha);
                    d.copy_from_slice(&d_arr);
                }
            }
        }
    } else {
        // Stretched path (e.g. growing backdrop): precompute source X column map once.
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

            if !blend_over && alpha == 255 {
                for (i, &src_off) in x_map.iter().enumerate() {
                    let dst_off = i * 4;
                    dst_row[dst_off..dst_off + 4].copy_from_slice(&src_row[src_off..src_off + 4]);
                }
            } else {
                for (i, &src_off) in x_map.iter().enumerate() {
                    let dst_off = i * 4;
                    let s = [
                        src_row[src_off],
                        src_row[src_off + 1],
                        src_row[src_off + 2],
                        src_row[src_off + 3],
                    ];
                    let d = &mut dst_row[dst_off..dst_off + 4];
                    let mut d_arr = [d[0], d[1], d[2], d[3]];
                    blend_premul_over(&mut d_arr, &s, alpha);
                    d.copy_from_slice(&d_arr);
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
                    dst[off] = ((dst[off] as u32 * scale + 127) / 255) as u8;
                    dst[off + 1] = ((dst[off + 1] as u32 * scale + 127) / 255) as u8;
                    dst[off + 2] = ((dst[off + 2] as u32 * scale + 127) / 255) as u8;
                    dst[off + 3] = ((dst[off + 3] as u32 * scale + 127) / 255) as u8;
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

/// Size helper for tests.
#[allow(dead_code)]
pub(crate) fn rect_size(r: Rect) -> Size {
    r.size()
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

        // Local (20, 10) should match snapshot pixel; (0, 0) stays transparent.
        let inside = (10 * origin.width as usize + 20) * 4;
        assert_eq!(&dst[inside..inside + 4], &[10, 20, 30, 255]);
        assert_eq!(&dst[0..4], &[0, 0, 0, 0]);

        // Clearing local dirty rect zeroes all painted pixels cleanly.
        clear_rect(&mut dst, origin.width, origin.height, Rect::new(20, 10, 40, 30));
        assert!(dst.iter().all(|&b| b == 0));
    }

    #[test]
    fn surface_fill_backdrop_preserves_1to1_interior_without_stretch_or_vertical_streaks() {
        let origin = Rect::new(0, 0, 120, 140);
        let mut dst = vec![0u8; (120 * 140 * 4) as usize];

        // 80x80 snapshot: dark gray titlebar (top 20px), blue client body [200,0,0,255],
        // a bright red bottom status bar (bottom 6px) with yellow icons, and a green
        // interior marker at (40, 40).
        let mut bgra = vec![0u8; 80 * 80 * 4];
        for y in 0..80usize {
            for x in 0..80usize {
                let off = (y * 80 + x) * 4;
                let px = if y < 20 {
                    [40, 40, 40, 255]
                } else if y >= 74 {
                    if x % 8 < 4 {
                        [0, 0, 220, 255] // red status bar
                    } else {
                        [0, 220, 220, 255] // yellow icon in status bar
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

        blit_surface_fill_backdrop(&mut dst, 120, 140, origin, outline, &snap, layout);

        // Interior marker stays at exact 1:1 pixel (10+40, 10+40) = (50, 50) — NEVER stretched.
        let marker = (50 * 120 + 50) * 4;
        assert_eq!(&dst[marker..marker + 4], &[0, 255, 0, 255]);
        let next = (50 * 120 + 51) * 4;
        assert_eq!(&dst[next..next + 4], &[200, 0, 0, 255]);

        // Vertical expansion below the red/yellow status bar must be clean solid blue body
        // color across the entire width — ZERO vertical streaks from the status bar!
        for x in 10..110usize {
            let below = (115 * 120 + x) * 4;
            assert_eq!(&dst[below..below + 4], &[200, 0, 0, 255]);
        }
        // Horizontal expansion beside the titlebar gets clean titlebar gray.
        let right_title = (18 * 120 + 100) * 4;
        assert_eq!(&dst[right_title..right_title + 4], &[40, 40, 40, 255]);
        // Pixels outside outline stay transparent.
        let outside = (130 * 120 + 110) * 4;
        assert_eq!(&dst[outside..outside + 4], &[0, 0, 0, 0]);
    }

    #[test]
    fn aligned_after_layout_preserves_flush_border_offset_for_exact_reveal() {
        let target = Rect::new(960, 0, 960, 1032);
        // 1px flush-border expansion on left, top, right, bottom.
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

        blit_snapshot_layer(&mut dst, 20, 20, origin, outline, &before, layout, 255, false, &mut x_map);
        blit_snapshot_layer(&mut dst, 20, 20, origin, outline, &after, layout, 128, true, &mut x_map);

        // ~50% blend between [0,0,200,255] and [200,0,0,255] -> ~[100, 0, 100, 255]
        assert!((dst[0] as i32 - 100).abs() <= 2);
        assert_eq!(dst[1], 0);
        assert!((dst[2] as i32 - 100).abs() <= 2);
        assert_eq!(dst[3], 255);
    }

    #[test]
    fn rounded_corners_clear_outermost_pixel_and_preserve_interior() {
        let mut dst = vec![255u8; (40 * 40 * 4) as usize];
        apply_rounded_corners(&mut dst, 40, 40, Rect::new(0, 0, 40, 40), 8);

        // Outermost corner pixels (0,0), (39,0), (0,39), (39,39) must be transparent.
        for (x, y) in [(0, 0), (39, 0), (0, 39), (39, 39)] {
            let off = (y * 40 + x) * 4;
            assert_eq!(&dst[off..off + 4], &[0, 0, 0, 0]);
        }
        // Center pixel must remain completely untouched.
        let mid = (20 * 40 + 20) * 4;
        assert_eq!(&dst[mid..mid + 4], &[255, 255, 255, 255]);
    }

    #[test]
    fn overlay_window_raii_drop_destroys_hwnd_and_sets_noactivate_transparent() {
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, IsWindow, GWL_EXSTYLE};

        let bounds = Rect::new(0, 0, 64, 64);
        let hwnd = {
            let mut overlay = OverlayWindow::new(bounds).expect("create overlay");
            let h = overlay.hwnd();
            unsafe {
                assert!(IsWindow(h).as_bool());
                let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
                assert_ne!(ex & WS_EX_NOACTIVATE.0, 0);
                assert_ne!(ex & WS_EX_TRANSPARENT.0, 0);
                assert_ne!(ex & WS_EX_LAYERED.0, 0);
                assert_ne!(ex & WS_EX_TOOLWINDOW.0, 0);
            }
            let snap = solid_snapshot(bounds, [10, 20, 30, 255]);
            let _ = overlay.render_frame(&FrameLayers {
                outline: bounds,
                anchor: Anchor::new(0.0, 0.0),
                growing: false,
                before: &snap,
                after: None,
                after_target: None,
                fade: None,
                global_alpha: 0, // keep visually invisible during test
                corner_radius: 8,
            });
            h
        };
        // Immediately after Drop, the overlay HWND must be destroyed.
        unsafe {
            assert!(!IsWindow(hwnd).as_bool());
        }
    }
}

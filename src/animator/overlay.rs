//! Borderless, click-through, no-activate overlay window spanning the virtual
//! bounding box of `from ∪ to`.
//!
//! Renders cropped/anchored 1:1 "before" and "after" snapshots (with a clean
//! theme-matched solid surface fill — never stretching window UI or streaking
//! edge pixels — for any growing margin not yet covered by `after`) with
//! anti-aliased rounded corners via `UpdateLayeredWindowIndirect` (with dirty-
//! rect updates so multi-monitor crossings stay sub-millisecond).
//!
//! All Win32/GDI handles are owned by RAII `Drop` guards (`OwnedDib` +
//! `OverlayWindow`) so an overlay can never be orphaned on cancel, error, or panic.

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::Once;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUNDSMALL,
};
use windows::Win32::Graphics::Gdi::{AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, HDC};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SetWindowPos, ShowWindow,
    UpdateLayeredWindow, UpdateLayeredWindowIndirect, CS_HREDRAW, CS_VREDRAW, HWND_TOPMOST,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE,
    SW_SHOWNOACTIVATE, ULW_ALPHA, UPDATELAYEREDWINDOWINFO, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::animator::capture::Snapshot;
use crate::animator::compositor::{
    aligned_after_layout, apply_rounded_corners, blit_snapshot_layer, blit_surface_fill_backdrop,
    clamp_local_rect, clear_rect_diff, layout_covers_outline, BackdropColors,
};
use crate::core::geometry::{Anchor, Rect};
use crate::core::layers::snapshot_layout;
use crate::win32::catch_ffi_unwind;
use crate::win32::dib::{OwnedDib, DEFAULT_MAX_DIB_BYTES};

const OVERLAY_CLASS_NAME: PCWSTR = w!("WwsSnapOverlayWindow");
const MAX_OVERLAY_DIM: i32 = 16_384;

static REGISTER_CLASSES: Once = Once::new();

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_ffi_unwind(LRESULT(0), || {
        // SAFETY: Forwarding unhandled window messages to `DefWindowProcW` is standard Win32 practice.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    })
}

fn ensure_window_class_registered() {
    REGISTER_CLASSES.call_once(|| {
        // SAFETY: Registers a static process-wide window class using a `'static` class name
        // and `overlay_wnd_proc`.
        unsafe {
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
        }
    });
}

/// Compute the physical corner radius matching Windows 11 window rounding at the
/// target window's DPI and `DWMWA_WINDOW_CORNER_PREFERENCE`.
pub fn corner_radius_for_window(hwnd: HWND) -> i32 {
    if hwnd.is_invalid() {
        return 8;
    }
    let mut pref: i32 = 0;
    // SAFETY: `pref` is valid stack storage matching `DWMWA_WINDOW_CORNER_PREFERENCE`.
    let base_dip = if unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&mut pref as *mut i32).cast::<c_void>(),
            size_of::<i32>() as u32,
        )
    }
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

    // SAFETY: `GetDpiForWindow` is a read-only Win32 query that safely returns 0 on invalid HWNDs.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let scale = if dpi >= 48 { dpi as f64 / 96.0 } else { 1.0 };
    ((base_dip * scale).round() as i32).clamp(0, 24)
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
    dib: OwnedDib,
    prev_dirty: Option<Rect>,
    visible: bool,
    last_global_alpha: Option<u8>,
    cached_backdrop: Option<BackdropColors>,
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
        ensure_window_class_registered();

        // Allocate the backing DIB first so failing the byte budget avoids
        // creating and tearing down a Win32 window.
        let mut dib = OwnedDib::new(
            bounds.width as u32,
            bounds.height as u32,
            DEFAULT_MAX_DIB_BYTES,
        )?;
        dib.clear_all();

        let ex_style =
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        // SAFETY: Creates a thread-owned layered popup window of our registered class;
        // destroyed in `Drop`.
        let hwnd = unsafe {
            let hmodule = GetModuleHandleW(None).unwrap_or_default();
            CreateWindowExW(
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
        }
        .ok()?;
        if hwnd.is_invalid() {
            return None;
        }

        Some(Self {
            hwnd,
            bounds,
            dib,
            prev_dirty: None,
            visible: false,
            last_global_alpha: None,
            cached_backdrop: None,
            x_map_scratch: Vec::new(),
        })
    }

    /// Pre-sample and cache the theme backdrop colors for the animation's
    /// immutable `before` snapshot so `render_frame` never re-samples per frame.
    pub(crate) fn cache_backdrop_for(&mut self, before: &Snapshot) {
        self.cached_backdrop = Some(BackdropColors::sample(before));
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
            // SAFETY: `self.hwnd` is owned by this thread and alive until `Drop`.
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
            Some(local_outline)
        };

        let backdrop_colors = self
            .cached_backdrop
            .unwrap_or_else(|| BackdropColors::sample(layers.before));

        {
            let dst = self.dib.bytes_mut();

            // Clear only the strips of `prev_dirty` not overwritten by `cur_dirty`.
            if let Some(prev) = self.prev_dirty {
                clear_rect_diff(dst, dst_w, dst_h, prev, cur_dirty);
            }

            if cur_dirty.is_some() {
                let natural = layers.before.size();
                let fade = layers.fade.map(|f| f.clamp(0.0, 1.0));
                let cover_layout = snapshot_layout(layers.outline, natural, layers.anchor, false);
                let after_layout = layers.after.map(|after| {
                    aligned_after_layout(layers.outline, after, layers.after_target, layers.anchor)
                });

                if layers.growing {
                    let after_covers =
                        after_layout.is_some_and(|l| layout_covers_outline(l, layers.outline));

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
                                backdrop_colors,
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
                        blit_surface_fill_backdrop(
                            dst,
                            dst_w,
                            dst_h,
                            self.bounds,
                            layers.outline,
                            layers.before,
                            cover_layout,
                            backdrop_colors,
                        );
                    }
                } else {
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
                            backdrop_colors,
                        );
                    }

                    if let (Some(after), Some(a_layout), Some(f)) =
                        (layers.after, after_layout, fade)
                    {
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
            }
        }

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
        if self.visible && self.last_global_alpha == Some(global_alpha) {
            return true;
        }
        self.commit_surface(global_alpha, None)
    }

    /// Hide the overlay immediately without destroying it yet.
    pub fn hide(&mut self) {
        if self.visible && !self.hwnd.is_invalid() {
            // SAFETY: `self.hwnd` is our owned overlay window.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
            self.last_global_alpha = None;
        }
    }

    fn update_layered_full(&mut self, pt_dst: &POINT, size: &SIZE, blend: &BLENDFUNCTION) -> bool {
        let pt_src = POINT { x: 0, y: 0 };
        // SAFETY: `self.hwnd` is a `WS_EX_LAYERED` window owned by this thread,
        // `self.dib.hdc()` holds the backing top-down 32-bit DIB, and all structs
        // are valid stack references.
        unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                HDC::default(),
                Some(pt_dst),
                Some(size),
                self.dib.hdc(),
                Some(&pt_src),
                COLORREF(0),
                Some(blend),
                ULW_ALPHA,
            )
            .is_ok()
        }
    }

    fn commit_surface(&mut self, global_alpha: u8, dirty: Option<Rect>) -> bool {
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

        // Must call full `UpdateLayeredWindow` (without `prcDirty`) on the very
        // first commit before the layered surface has been initialized.
        let updated = if self.visible {
            if let Some(r) = dirty {
                let rc = RECT {
                    left: r.x,
                    top: r.y,
                    right: r.right(),
                    bottom: r.bottom(),
                };
                let info = UPDATELAYEREDWINDOWINFO {
                    cbSize: size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
                    hdcDst: HDC::default(),
                    pptDst: &pt_dst,
                    psize: &size,
                    hdcSrc: self.dib.hdc(),
                    pptSrc: &pt_src,
                    crKey: COLORREF(0),
                    pblend: &blend,
                    dwFlags: ULW_ALPHA,
                    prcDirty: &rc,
                };
                // SAFETY: `info.cbSize` matches `UPDATELAYEREDWINDOWINFO`, and every
                // pointer inside `info` points to a stack local living through the call.
                if unsafe { UpdateLayeredWindowIndirect(self.hwnd, &info).as_bool() } {
                    true
                } else {
                    self.update_layered_full(&pt_dst, &size, &blend)
                }
            } else {
                self.update_layered_full(&pt_dst, &size, &blend)
            }
        } else {
            self.update_layered_full(&pt_dst, &size, &blend)
        };

        if updated {
            self.last_global_alpha = Some(global_alpha);
            if !self.visible {
                // SAFETY: `self.hwnd` is our owned `WS_EX_NOACTIVATE` overlay window.
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                    let _ = SetWindowPos(
                        self.hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE
                            | SWP_NOSIZE
                            | SWP_NOACTIVATE
                            | SWP_NOOWNERZORDER
                            | SWP_SHOWWINDOW,
                    );
                }
                self.visible = true;
            }
        }
        updated
    }
}

impl Drop for OverlayWindow {
    fn drop(&mut self) {
        if !self.hwnd.is_invalid() {
            // SAFETY: `self.hwnd` was created on this thread by `OverlayWindow::new`
            // and is hidden/destroyed before `self.dib` drops its GDI handles.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::animator::compositor::solid_snapshot;

    #[test]
    fn overlay_window_raii_drop_destroys_hwnd_and_sets_noactivate_transparent() {
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, IsWindow, GWL_EXSTYLE};

        let bounds = Rect::new(0, 0, 64, 64);
        let hwnd = {
            let mut overlay = OverlayWindow::new(bounds).expect("create overlay");
            let h = overlay.hwnd();
            // SAFETY: Inspecting styles of our test overlay window.
            unsafe {
                assert!(IsWindow(h).as_bool());
                let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
                assert_ne!(ex & WS_EX_NOACTIVATE.0, 0);
                assert_ne!(ex & WS_EX_TRANSPARENT.0, 0);
                assert_ne!(ex & WS_EX_LAYERED.0, 0);
                assert_ne!(ex & WS_EX_TOOLWINDOW.0, 0);
            }
            let snap = solid_snapshot(bounds, [10, 20, 30, 255]);
            overlay.cache_backdrop_for(&snap);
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
        // SAFETY: `IsWindow` safely returns false on a destroyed HWND.
        unsafe {
            assert!(!IsWindow(hwnd).as_bool());
        }
    }
}

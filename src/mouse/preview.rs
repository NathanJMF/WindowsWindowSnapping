//! Translucent, click-through rounded-rectangle snap preview overlay.
//!
//! Uses only documented Win32/GDI/DWM APIs (`CreateWindowExW` with
//! `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`,
//! `UpdateLayeredWindow` with a premultiplied 32-bit BGRA DIB section,
//! `SetWindowPos` immediately beneath the dragged window, and
//! `DwmGetColorizationColor` for native accent tinting).
//!
//! Never steals focus and runs its own lightweight animation timer only while
//! entering, switching, or leaving a snap zone.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null;
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use serde_json::json;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    BOOL, COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Dwm::DwmGetColorizationColor;
use windows::Win32::Graphics::Gdi::{AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, HDC};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, IsWindowVisible,
    PeekMessageW, PostThreadMessageW, RegisterClassExW, SetWindowPos, ShowWindow, TranslateMessage,
    UnregisterClassW, UpdateLayeredWindow, CS_HREDRAW, CS_VREDRAW, HTTRANSPARENT, HWND_TOP,
    MA_NOACTIVATE, MSG, PM_NOREMOVE, PM_REMOVE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER,
    SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, UPDATE_LAYERED_WINDOW_FLAGS, WM_APP,
    WM_MOUSEACTIVATE, WM_NCHITTEST, WM_QUIT, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::core::geometry::{ease_out_cubic, interpolate_rect, Rect};
use crate::core::monitor::scale_px_for_dpi;
use crate::core::trace::Tracer;
use crate::win32::dib::{OwnedDib, VsyncPacer, DEFAULT_MAX_DIB_BYTES};
use crate::win32::dpi::DEFAULT_DPI;
use crate::win32::window::is_valid_window;
use crate::win32::{catch_ffi_unwind, to_wide_null};

/// Custom thread message waking the preview thread to drain commands.
const WM_PREVIEW_WAKE: u32 = WM_APP + 0x41;

/// Visual styling and transition timings for the snap preview overlay.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewStyle {
    /// Override RGB accent color; `None` queries Windows DWM accent color with fallback.
    pub accent_rgb: Option<(u8, u8, u8)>,
    /// Interior translucent fill alpha (`0..=255`).
    pub fill_alpha: u8,
    /// Accent border alpha (`0..=255`).
    pub border_alpha: u8,
    /// Rounded corner radius in logical 96-DPI pixels.
    pub corner_radius_px: f32,
    /// Border stroke thickness in logical 96-DPI pixels.
    pub border_width_px: f32,
    /// Visual margin inset inside the target snap zone (logical 96-DPI pixels).
    pub inset_px: i32,
    /// Duration (ms) when fading/expanding into a snap zone from hidden.
    pub enter_duration_ms: f64,
    /// Duration (ms) when morphing between two snap zones.
    pub switch_duration_ms: f64,
    /// Duration (ms) when fading out after leaving all snap zones.
    pub exit_duration_ms: f64,
}

impl Default for PreviewStyle {
    fn default() -> Self {
        Self {
            accent_rgb: None,
            fill_alpha: 96,
            border_alpha: 240,
            corner_radius_px: 10.0,
            border_width_px: 2.5,
            inset_px: 6,
            enter_duration_ms: 140.0,
            switch_duration_ms: 130.0,
            exit_duration_ms: 100.0,
        }
    }
}

/// Premultiplied RGBA render parameters in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewRenderParams {
    pub fill_rgba: (u8, u8, u8, u8),
    /// Saturated outer accent stroke (high contrast on light/white windows).
    pub border_rgba: (u8, u8, u8, u8),
    /// Luminous inner rim (high contrast on dark themes and Win11 blue Bloom wallpaper).
    pub inner_rim_rgba: (u8, u8, u8, u8),
    pub corner_radius: f32,
    pub border_width: f32,
}

impl PreviewRenderParams {
    pub fn from_style(style: &PreviewStyle, accent: (u8, u8, u8), dpi: u32) -> Self {
        let scale = scale_for_dpi(dpi) as f32;
        // Frosted light-tinted accent fill (~50% toward white) so the translucent
        // zone stands out unmistakably on dark themes, blue Win11 Bloom wallpaper,
        // and pure white app windows alike.
        let fill_r = ((accent.0 as u16 + 255) / 2) as u8;
        let fill_g = ((accent.1 as u16 + 255) / 2) as u8;
        let fill_b = ((accent.2 as u16 + 255) / 2) as u8;

        // Crisp luminous inner rim (~75% white + 25% accent) for dark/blue backgrounds.
        let rim_r = ((accent.0 as u16 + 255 * 3) / 4) as u8;
        let rim_g = ((accent.1 as u16 + 255 * 3) / 4) as u8;
        let rim_b = ((accent.2 as u16 + 255 * 3) / 4) as u8;

        Self {
            fill_rgba: (fill_r, fill_g, fill_b, style.fill_alpha),
            border_rgba: (accent.0, accent.1, accent.2, style.border_alpha),
            inner_rim_rgba: (rim_r, rim_g, rim_b, style.border_alpha),
            corner_radius: (style.corner_radius_px * scale).max(2.0),
            border_width: (style.border_width_px * scale).max(2.0),
        }
    }
}

#[inline]
fn scale_for_dpi(dpi: u32) -> f64 {
    let eff = if dpi == 0 { DEFAULT_DPI } else { dpi };
    eff as f64 / DEFAULT_DPI as f64
}

#[inline]
fn scale_i32(logical_px: i32, dpi: u32) -> i32 {
    scale_px_for_dpi(logical_px, dpi)
}

/// Insets `rect` uniformly by `margin` pixels on all four sides, keeping at least
/// `min_size` dimensions.
#[inline]
pub fn inset_rect(rect: Rect, margin: i32, min_size: i32) -> Rect {
    let max_mx = ((rect.width - min_size) / 2).max(0);
    let max_my = ((rect.height - min_size) / 2).max(0);
    let mx = margin.clamp(0, max_mx);
    let my = margin.clamp(0, max_my);
    Rect {
        x: rect.x + mx,
        y: rect.y + my,
        width: (rect.width - 2 * mx).max(1),
        height: (rect.height - 2 * my).max(1),
    }
}

/// Converts `(r, g, b, a)` into a premultiplied 32-bit little-endian BGRA pixel
/// (`0xAA_RR_GG_BB`) suitable for Win32 `UpdateLayeredWindow` (`AC_SRC_ALPHA`).
#[inline]
pub fn premultiply_bgra(r: u8, g: u8, b: u8, a: u8) -> u32 {
    let af = a as u32;
    let rp = (r as u32 * af + 127) / 255;
    let gp = (g as u32 * af + 127) / 255;
    let bp = (b as u32 * af + 127) / 255;
    (af << 24) | (rp << 16) | (gp << 8) | bp
}

#[inline]
fn composite_premul_pixel(
    fill_rgba: (u8, u8, u8, u8),
    outer_border_rgba: (u8, u8, u8, u8),
    inner_rim_rgba: (u8, u8, u8, u8),
    inner_cov: f32,
    outer_border_cov: f32,
    inner_rim_cov: f32,
) -> u32 {
    if inner_cov <= 0.0 && outer_border_cov <= 0.0 && inner_rim_cov <= 0.0 {
        return 0;
    }
    let fa = (fill_rgba.3 as f32 / 255.0) * inner_cov;
    let oa = (outer_border_rgba.3 as f32 / 255.0) * outer_border_cov;
    let ra = (inner_rim_rgba.3 as f32 / 255.0) * inner_rim_cov;

    let out_a = (fa + oa + ra).clamp(0.0, 1.0);
    if out_a <= 0.0 {
        return 0;
    }
    let out_r =
        (fill_rgba.0 as f32 * fa + outer_border_rgba.0 as f32 * oa + inner_rim_rgba.0 as f32 * ra)
            .clamp(0.0, 255.0);
    let out_g =
        (fill_rgba.1 as f32 * fa + outer_border_rgba.1 as f32 * oa + inner_rim_rgba.1 as f32 * ra)
            .clamp(0.0, 255.0);
    let out_b =
        (fill_rgba.2 as f32 * fa + outer_border_rgba.2 as f32 * oa + inner_rim_rgba.2 as f32 * ra)
            .clamp(0.0, 255.0);

    let a_u8 = (out_a * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
    // Clamp premultiplied channels to <= alpha so UpdateLayeredWindow never overflows.
    let r_u8 = (out_r + 0.5).clamp(0.0, a_u8 as f32) as u8;
    let g_u8 = (out_g + 0.5).clamp(0.0, a_u8 as f32) as u8;
    let b_u8 = (out_b + 0.5).clamp(0.0, a_u8 as f32) as u8;

    ((a_u8 as u32) << 24) | ((r_u8 as u32) << 16) | ((g_u8 as u32) << 8) | (b_u8 as u32)
}

/// Renders an anti-aliased rounded rectangle with translucent fill and dual-contrast
/// accent + luminous border into a top-down premultiplied BGRA pixel buffer.
///
/// Uses a fast interior `slice::fill` path for uniform interior spans and an
/// analytical rounded-box SDF along the edges and corners, keeping 4K frame
/// rasterization well under 1 ms.
pub fn render_rounded_rect_bgra(
    buf: &mut [u32],
    width: u32,
    height: u32,
    params: &PreviewRenderParams,
) {
    render_rounded_rect_bgra_strided(buf, width, width, height, params);
}

/// Strided variant writing a `width × height` anti-aliased rounded rectangle into
/// the top-left corner of a larger reusable `stride`-pixel-wide DIB buffer.
pub fn render_rounded_rect_bgra_strided(
    buf: &mut [u32],
    stride: u32,
    width: u32,
    height: u32,
    params: &PreviewRenderParams,
) {
    let s = stride as usize;
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || s < w || buf.len() < (h - 1) * s + w {
        return;
    }

    let wf = width as f32;
    let hf = height as f32;
    let hx = wf * 0.5;
    let hy = hf * 0.5;
    let max_r = hx.min(hy).max(0.5);
    let r = params.corner_radius.clamp(0.5, max_r);
    let bw = params.border_width.clamp(0.5, max_r);
    let outer_w = (bw * 0.5).max(1.0).min(bw);
    let bx = (hx - r).max(0.0);
    let by = (hy - r).max(0.0);

    let solid_fill = premultiply_bgra(
        params.fill_rgba.0,
        params.fill_rgba.1,
        params.fill_rgba.2,
        params.fill_rgba.3,
    );

    let edge_band = (r.max(bw).ceil() as usize + 2).min(w / 2).min(h / 2);
    let top_band = edge_band;
    let bottom_start = h.saturating_sub(edge_band);
    let left_band = edge_band;
    let right_start = w.saturating_sub(edge_band);

    let eval_pixel = |x: usize, y: usize| -> u32 {
        let px = x as f32 + 0.5 - hx;
        let py = y as f32 + 0.5 - hy;
        let qx = px.abs() - bx;
        let qy = py.abs() - by;
        let outside = qx.max(0.0).hypot(qy.max(0.0));
        let inside = qx.max(qy).min(0.0);
        let sdf = outside + inside - r;

        let outer_cov = (0.5 - sdf).clamp(0.0, 1.0);
        if outer_cov <= 0.0 {
            return 0;
        }
        let mid_cov = (0.5 - (sdf + outer_w)).clamp(0.0, 1.0);
        let inner_cov = (0.5 - (sdf + bw)).clamp(0.0, 1.0);
        let outer_border_cov = (outer_cov - mid_cov).max(0.0);
        let inner_rim_cov = (mid_cov - inner_cov).max(0.0);
        composite_premul_pixel(
            params.fill_rgba,
            params.border_rgba,
            params.inner_rim_rgba,
            inner_cov,
            outer_border_cov,
            inner_rim_cov,
        )
    };

    for y in 0..h {
        let row = &mut buf[y * s..y * s + w];
        if left_band >= right_start {
            for (x, px) in row.iter_mut().enumerate() {
                *px = eval_pixel(x, y);
            }
        } else {
            for (x, px) in row[..left_band].iter_mut().enumerate() {
                *px = eval_pixel(x, y);
            }
            // In top/bottom edge bands, every pixel in `left_band..right_start`
            // has identical SDF distance to the horizontal edge, so evaluate once per row.
            let span_px = if y < top_band || y >= bottom_start {
                eval_pixel(left_band, y)
            } else {
                solid_fill
            };
            row[left_band..right_start].fill(span_px);
            for (offset, px) in row[right_start..].iter_mut().enumerate() {
                *px = eval_pixel(right_start + offset, y);
            }
        }
    }
}

/// Output of a single animation step from [`PreviewAnimator`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewFrame {
    pub visible: bool,
    pub rect: Rect,
    pub opacity: f64,
    pub settled: bool,
}

/// Pure, deterministic rect & opacity transition state machine for the snap
/// preview overlay.
#[derive(Debug, Clone)]
pub struct PreviewAnimator {
    visible: bool,
    fading_out: bool,
    current_rect: Rect,
    from_rect: Rect,
    target_rect: Rect,
    rect_elapsed_ms: f64,
    rect_duration_ms: f64,
    current_opacity: f64,
    from_opacity: f64,
    target_opacity: f64,
    opacity_elapsed_ms: f64,
    opacity_duration_ms: f64,
    dpi: u32,
}

impl Default for PreviewAnimator {
    fn default() -> Self {
        Self::new()
    }
}

impl PreviewAnimator {
    pub fn new() -> Self {
        Self {
            visible: false,
            fading_out: false,
            current_rect: Rect::default(),
            from_rect: Rect::default(),
            target_rect: Rect::default(),
            rect_elapsed_ms: 0.0,
            rect_duration_ms: 0.0,
            current_opacity: 0.0,
            from_opacity: 0.0,
            target_opacity: 0.0,
            opacity_elapsed_ms: 0.0,
            opacity_duration_ms: 0.0,
            dpi: DEFAULT_DPI,
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn dpi(&self) -> u32 {
        self.dpi
    }

    /// Starts showing `zone_rect` (if hidden) or smoothly retargets to `zone_rect`
    /// (if already visible or fading out).
    pub fn set_target(&mut self, zone_rect: Rect, dpi: u32, style: &PreviewStyle) {
        self.dpi = if dpi == 0 { DEFAULT_DPI } else { dpi };
        let visual_margin = scale_i32(style.inset_px, self.dpi);
        let visual_target = inset_rect(zone_rect, visual_margin, 24);

        if !self.visible {
            // Enter from a subtle inset and non-zero initial opacity so frame 0
            // immediately presents a visible layered surface in DWM.
            let bloom_inset = scale_i32(14, self.dpi);
            self.from_rect = inset_rect(visual_target, bloom_inset, 24);
            self.current_rect = self.from_rect;
            self.target_rect = visual_target;
            self.rect_elapsed_ms = 0.0;
            self.rect_duration_ms = style.enter_duration_ms.max(1.0);

            self.from_opacity = 0.25;
            self.current_opacity = 0.25;
            self.target_opacity = 1.0;
            self.opacity_elapsed_ms = 0.0;
            self.opacity_duration_ms = style.enter_duration_ms.max(1.0);

            self.visible = true;
            self.fading_out = false;
        } else if self.target_rect != visual_target || self.fading_out {
            self.from_rect = self.current_rect;
            self.target_rect = visual_target;
            self.rect_elapsed_ms = 0.0;
            self.rect_duration_ms = style.switch_duration_ms.max(1.0);

            self.from_opacity = self.current_opacity;
            self.target_opacity = 1.0;
            self.opacity_elapsed_ms = 0.0;
            self.opacity_duration_ms = style.enter_duration_ms.max(1.0);
            self.fading_out = false;
        }
    }

    /// Begins a smooth fade-out transition (leaving all snap zones).
    pub fn begin_fade_out(&mut self, style: &PreviewStyle) {
        if !self.visible || self.fading_out {
            return;
        }
        let shrink = scale_i32(8, self.dpi);
        self.from_rect = self.current_rect;
        self.target_rect = inset_rect(self.current_rect, shrink, 24);
        self.rect_elapsed_ms = 0.0;
        self.rect_duration_ms = style.exit_duration_ms.max(1.0);

        self.from_opacity = self.current_opacity;
        self.target_opacity = 0.0;
        self.opacity_elapsed_ms = 0.0;
        self.opacity_duration_ms = style.exit_duration_ms.max(1.0);
        self.fading_out = true;
    }

    /// Immediately hides the preview without animation.
    pub fn hide_immediate(&mut self) {
        self.visible = false;
        self.fading_out = false;
        self.current_opacity = 0.0;
        self.target_opacity = 0.0;
        self.rect_elapsed_ms = self.rect_duration_ms;
        self.opacity_elapsed_ms = self.opacity_duration_ms;
    }

    /// Advances the transition by `dt_ms` milliseconds and returns the frame to render.
    pub fn step(&mut self, dt_ms: f64) -> PreviewFrame {
        if !self.visible {
            return PreviewFrame {
                visible: false,
                rect: self.current_rect,
                opacity: 0.0,
                settled: true,
            };
        }

        let dt = dt_ms.max(0.0);
        self.rect_elapsed_ms += dt;
        self.opacity_elapsed_ms += dt;

        let rt = if self.rect_duration_ms > 0.0 {
            (self.rect_elapsed_ms / self.rect_duration_ms).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let ot = if self.opacity_duration_ms > 0.0 {
            (self.opacity_elapsed_ms / self.opacity_duration_ms).clamp(0.0, 1.0)
        } else {
            1.0
        };

        let er = ease_out_cubic(rt);
        let eo = ease_out_cubic(ot);

        self.current_rect = interpolate_rect(self.from_rect, self.target_rect, er);
        self.current_opacity =
            (self.from_opacity + (self.target_opacity - self.from_opacity) * eo).clamp(0.0, 1.0);

        let settled = rt >= 1.0 && ot >= 1.0;
        if settled && self.fading_out {
            self.visible = false;
            self.fading_out = false;
            self.current_opacity = 0.0;
        }

        PreviewFrame {
            visible: self.visible,
            rect: self.current_rect,
            opacity: self.current_opacity,
            settled,
        }
    }
}

/// Queries the current Windows DWM accent color `(R, G, B)`, falling back to a
/// clean Windows 11 / Ubuntu-friendly blue if DWM colorization is unavailable.
pub fn query_system_accent_rgb() -> (u8, u8, u8) {
    let mut color: u32 = 0;
    let mut opaque = BOOL(0);
    // SAFETY: `color` and `opaque` are valid stack out-parameters for `DwmGetColorizationColor`.
    let ok = unsafe { DwmGetColorizationColor(&mut color, &mut opaque) };
    if ok.is_ok() && color != 0 {
        let r = ((color >> 16) & 0xFF) as u8;
        let g = ((color >> 8) & 0xFF) as u8;
        let b = (color & 0xFF) as u8;
        // Avoid near-black accent colors that disappear on dark wallpapers.
        if (r as u16 + g as u16 + b as u16) >= 72 {
            return (r, g, b);
        }
    }
    (0, 120, 215)
}

#[derive(Debug, Clone, Copy)]
enum PreviewCommand {
    ShowZone {
        target_rect: Rect,
        dragged_hwnd: isize,
        dpi: u32,
    },
    FadeOut,
    HideImmediate,
    UpdateStyle(PreviewStyle),
    Shutdown,
}

/// Thread-safe handle to the click-through translucent snap preview overlay.
///
/// Dropping `PreviewOverlay` cleanly hides and destroys the overlay window
/// and joins its dedicated UI thread.
pub struct PreviewOverlay {
    tx: mpsc::Sender<PreviewCommand>,
    thread_id: u32,
    hwnd: isize,
    join: Option<JoinHandle<()>>,
}

impl PreviewOverlay {
    /// Spawns the preview overlay window on a dedicated Win32 message-loop thread.
    pub fn new(style: PreviewStyle) -> Result<Self, String> {
        Self::new_with_tracer(style, Arc::new(Tracer::disabled()))
    }

    /// Spawns the preview overlay window with optional structured trace logging.
    pub fn new_with_tracer(style: PreviewStyle, tracer: Arc<Tracer>) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel::<PreviewCommand>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(u32, isize), String>>();

        let join = thread::Builder::new()
            .name("wws-snap-preview".to_string())
            .spawn(move || {
                run_preview_thread(style, tracer, &rx, &ready_tx);
            })
            .map_err(|e| format!("failed to spawn preview overlay thread: {e}"))?;

        let (thread_id, hwnd) = match ready_rx.recv() {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                let _ = join.join();
                return Err(err);
            }
            Err(_) => {
                let _ = join.join();
                return Err("preview overlay thread exited before initialization".to_string());
            }
        };

        Ok(Self {
            tx,
            thread_id,
            hwnd,
            join: Some(join),
        })
    }

    /// Returns the underlying overlay window handle (useful for diagnostics and tests).
    #[inline]
    pub fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut c_void)
    }

    /// Shows or smoothly transitions the preview overlay to `target_rect`,
    /// positioned immediately beneath `dragged_hwnd` without stealing focus.
    pub fn show_zone(&self, target_rect: Rect, dragged_hwnd: HWND, dpi: u32) {
        let _ = self.tx.send(PreviewCommand::ShowZone {
            target_rect,
            dragged_hwnd: dragged_hwnd.0 as isize,
            dpi,
        });
        self.wake();
    }

    /// Smoothly fades out and hides the preview overlay.
    pub fn fade_out(&self) {
        let _ = self.tx.send(PreviewCommand::FadeOut);
        self.wake();
    }

    /// Immediately hides the preview overlay (used on drop or drag cancel).
    pub fn hide_immediate(&self) {
        let _ = self.tx.send(PreviewCommand::HideImmediate);
        self.wake();
    }

    /// Updates visual styling (takes effect on the next frame).
    pub fn set_style(&self, style: PreviewStyle) {
        let _ = self.tx.send(PreviewCommand::UpdateStyle(style));
        self.wake();
    }

    fn wake(&self) {
        // SAFETY: `self.thread_id` was captured after the preview thread created
        // its Win32 message queue.
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_PREVIEW_WAKE, WPARAM(0), LPARAM(0));
        }
    }
}

impl Drop for PreviewOverlay {
    fn drop(&mut self) {
        let _ = self.tx.send(PreviewCommand::Shutdown);
        // SAFETY: Posting `WM_QUIT` wakes the preview thread cleanly.
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

unsafe extern "system" fn preview_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_ffi_unwind(LRESULT(0), || match msg {
        // Belt-and-suspenders: never activate or steal focus under any circumstance.
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        // Belt-and-suspenders: completely click-through even without WS_EX_TRANSPARENT.
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        // SAFETY: Forwarding unhandled window messages to `DefWindowProcW`.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    })
}

struct OverlayRuntime {
    hwnd: HWND,
    style: PreviewStyle,
    accent: (u8, u8, u8),
    tracer: Arc<Tracer>,
    animator: PreviewAnimator,
    dragged_hwnd: HWND,
    surface: Option<OwnedDib>,
    rendered_dims: (u32, u32, u32), // (width, height, dpi)
    last_presented: Option<(Rect, u8)>,
    window_shown: bool,
    z_order_dirty: bool,
    animating: bool,
    last_tick: Instant,
    pacer: VsyncPacer,
}

impl OverlayRuntime {
    fn new(hwnd: HWND, style: PreviewStyle, tracer: Arc<Tracer>) -> Self {
        let accent = style.accent_rgb.unwrap_or_else(query_system_accent_rgb);
        Self {
            hwnd,
            style,
            accent,
            tracer,
            animator: PreviewAnimator::new(),
            dragged_hwnd: HWND::default(),
            surface: None,
            rendered_dims: (0, 0, 0),
            last_presented: None,
            window_shown: false,
            z_order_dirty: true,
            animating: false,
            last_tick: Instant::now(),
            pacer: VsyncPacer::new(),
        }
    }

    #[inline]
    fn is_animating(&self) -> bool {
        self.animating
    }

    fn wait_vsync(&mut self) {
        self.pacer.wait();
    }

    fn hide_window(&mut self) {
        self.animating = false;
        self.z_order_dirty = true;
        self.last_presented = None;
        if self.window_shown {
            // SAFETY: `self.hwnd` is our owned preview overlay window on this thread.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.window_shown = false;
        }
        // Release the backing DIB when hidden so a 4K Full-zone preview (~33 MB)
        // is never pinned indefinitely while the daemon sits idle.
        self.surface = None;
        self.rendered_dims = (0, 0, 0);
    }

    fn handle_command(&mut self, cmd: PreviewCommand) -> bool {
        match cmd {
            PreviewCommand::ShowZone {
                target_rect,
                dragged_hwnd,
                dpi,
            } => {
                let new_dragged = HWND(dragged_hwnd as *mut c_void);
                if self.dragged_hwnd != new_dragged || !self.window_shown {
                    self.dragged_hwnd = new_dragged;
                    self.z_order_dirty = true;
                }
                // Refresh system accent color when waking from hidden so theme
                // changes take effect automatically.
                if !self.animator.is_visible() && self.style.accent_rgb.is_none() {
                    self.accent = query_system_accent_rgb();
                }
                self.animator.set_target(target_rect, dpi, &self.style);
                self.last_tick = Instant::now();
                self.tick_and_present(0.0);
                true
            }
            PreviewCommand::FadeOut => {
                if self.animator.is_visible() {
                    self.animator.begin_fade_out(&self.style);
                    self.last_tick = Instant::now();
                    self.tick_and_present(0.0);
                }
                true
            }
            PreviewCommand::HideImmediate => {
                self.animator.hide_immediate();
                self.hide_window();
                true
            }
            PreviewCommand::UpdateStyle(style) => {
                self.style = style;
                self.accent = style.accent_rgb.unwrap_or_else(query_system_accent_rgb);
                // Invalidate cached raster so the next frame redraws with new style.
                self.rendered_dims = (0, 0, 0);
                self.last_presented = None;
                true
            }
            PreviewCommand::Shutdown => {
                self.animator.hide_immediate();
                self.hide_window();
                false
            }
        }
    }

    fn step_vsync_frame(&mut self) {
        let now = Instant::now();
        let dt_ms = now.duration_since(self.last_tick).as_secs_f64() * 1000.0;
        self.last_tick = now;
        self.tick_and_present(dt_ms);
    }

    fn tick_and_present(&mut self, dt_ms: f64) {
        let frame = self.animator.step(dt_ms);
        if !frame.visible {
            self.hide_window();
            return;
        }

        let w = frame.rect.width.max(1) as u32;
        let h = frame.rect.height.max(1) as u32;
        let dpi = self.animator.dpi();

        // Grow-only reusable DIB allocation for the duration of a visible drag:
        // allocate only if current capacity is too small, and drop on hide.
        let dims_changed = self.rendered_dims != (w, h, dpi) || self.surface.is_none();
        if dims_changed {
            let needs_alloc = self
                .surface
                .as_ref()
                .is_none_or(|s| s.width() < w || s.height() < h);
            if needs_alloc {
                let target_w = self.animator.target_rect.width.max(1) as u32;
                let target_h = self.animator.target_rect.height.max(1) as u32;
                let prev_w = self.surface.as_ref().map_or(0, OwnedDib::width);
                let prev_h = self.surface.as_ref().map_or(0, OwnedDib::height);
                let cap_w = w.max(target_w).max(prev_w);
                let cap_h = h.max(target_h).max(prev_h);
                self.surface = OwnedDib::new(cap_w, cap_h, DEFAULT_MAX_DIB_BYTES).or_else(|| {
                    // Across mixed landscape/portrait high-res monitors, the grow-only
                    // bounding box `cap_w x cap_h` can exceed the 128 MiB cap; fall back
                    // to the exact size needed for this frame/target.
                    OwnedDib::new(w.max(target_w), h.max(target_h), DEFAULT_MAX_DIB_BYTES)
                });
            }
            if let Some(surface) = self.surface.as_mut() {
                let stride = surface.width();
                let params = PreviewRenderParams::from_style(&self.style, self.accent, dpi);
                render_rounded_rect_bgra_strided(surface.pixels_u32_mut(), stride, w, h, &params);
                self.rendered_dims = (w, h, dpi);
            }
        }

        let Some(surface) = self.surface.as_mut() else {
            self.animating = false;
            return;
        };

        let alpha = (frame.opacity * 255.0).round().clamp(0.0, 255.0) as u8;
        let was_shown = self.window_shown;

        // Skip genuinely unchanged frames (same rendered surface, rect, and opacity).
        let needs_present =
            !was_shown || dims_changed || self.last_presented != Some((frame.rect, alpha));

        let ulw_res = if !needs_present {
            Ok(())
        } else {
            let dst = POINT {
                x: frame.rect.x,
                y: frame.rect.y,
            };
            let position_only = was_shown
                && !dims_changed
                && self
                    .last_presented
                    .is_some_and(|(_, prev_alpha)| prev_alpha == alpha);

            if position_only {
                // Microsoft UpdateLayeredWindow contract: when `hdcSrc` is NULL,
                // `psize`, `pptSrc`, and `pblend` must be NULL and `dwFlags` must be 0.
                // SAFETY: `self.hwnd` is our owned `WS_EX_LAYERED` window on this thread.
                unsafe {
                    UpdateLayeredWindow(
                        self.hwnd,
                        HDC::default(),
                        Some(&dst),
                        None,
                        HDC::default(),
                        None,
                        COLORREF(0),
                        None,
                        UPDATE_LAYERED_WINDOW_FLAGS(0),
                    )
                }
            } else {
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: alpha,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let sz = SIZE {
                    cx: w as i32,
                    cy: h as i32,
                };
                let src = POINT { x: 0, y: 0 };
                // SAFETY: `self.hwnd` is our owned `WS_EX_LAYERED` window and `surface.hdc()`
                // selects our backing 32-bit BGRA DIB of at least `w x h` pixels.
                unsafe {
                    UpdateLayeredWindow(
                        self.hwnd,
                        HDC::default(),
                        Some(&dst),
                        Some(&sz),
                        surface.hdc(),
                        Some(&src),
                        COLORREF(0),
                        Some(&blend),
                        ULW_ALPHA,
                    )
                }
            }
        };

        if ulw_res.is_ok() {
            self.last_presented = Some((frame.rect, alpha));
        }

        // Re-assert Z-order immediately beneath the dragged window only after a
        // successful presentation when newly shown or when the dragged HWND changed.
        let swp_ok = if ulw_res.is_ok() && (!self.window_shown || self.z_order_dirty) {
            let ok = self.position_below_dragged();
            self.z_order_dirty = false;
            ok
        } else {
            ulw_res.is_ok()
        };

        if self.tracer.is_enabled() && (!was_shown || ulw_res.is_err() || !swp_ok) {
            // SAFETY: `IsWindowVisible` is a read-only query on our owned HWND.
            let visible_now = unsafe { IsWindowVisible(self.hwnd).as_bool() };
            self.tracer.trace_with("mouse-preview-present", || {
                json!({
                    "hwnd": self.hwnd.0 as isize,
                    "dragged": self.dragged_hwnd.0 as isize,
                    "rect": frame.rect,
                    "alpha": alpha,
                    "accent": [self.accent.0, self.accent.1, self.accent.2],
                    "ulw_ok": ulw_res.is_ok(),
                    "ulw_err": ulw_res.err().map(|e| e.to_string()),
                    "swp_ok": swp_ok,
                    "visible": visible_now,
                })
            });
        }

        self.animating = self.animator.is_visible() && !frame.settled;
    }

    fn position_below_dragged(&mut self) -> bool {
        if !self.window_shown {
            // SAFETY: Showing our owned `WS_EX_NOACTIVATE` overlay without activating.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }

        let z_flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
        let ok = if is_valid_window(self.dragged_hwnd) {
            // SAFETY: Places our owned preview window directly beneath `self.dragged_hwnd`.
            unsafe { SetWindowPos(self.hwnd, self.dragged_hwnd, 0, 0, 0, 0, z_flags) }.is_ok()
        } else {
            false
        };

        let positioned = if ok {
            true
        } else {
            // SAFETY: Fallback Z-order placement to `HWND_TOP` without activating.
            unsafe { SetWindowPos(self.hwnd, HWND_TOP, 0, 0, 0, 0, z_flags) }.is_ok()
        };

        self.window_shown = true;
        positioned
    }
}

fn run_preview_thread(
    style: PreviewStyle,
    tracer: Arc<Tracer>,
    rx: &mpsc::Receiver<PreviewCommand>,
    ready_tx: &mpsc::Sender<Result<(u32, isize), String>>,
) {
    // SAFETY: `GetCurrentThreadId` has no preconditions.
    let tid = unsafe { GetCurrentThreadId() };

    // Force creation of this thread's Win32 message queue before reporting ready.
    let mut dummy = MSG::default();
    // SAFETY: `PeekMessageW(..., PM_NOREMOVE)` creates the thread message queue.
    unsafe {
        let _ = PeekMessageW(&mut dummy, HWND::default(), 0, 0, PM_NOREMOVE);
    }

    // SAFETY: `GetModuleHandleW(null)` retrieves the current process module handle.
    let hmodule = unsafe { GetModuleHandleW(PCWSTR(null())) }.unwrap_or_default();
    let hinstance = HINSTANCE(hmodule.0);

    // Unique per-thread class name avoids collisions if multiple instances exist in tests.
    let class_name_str = format!("WwsSnapPreviewOverlay_{tid}");
    let class_name = to_wide_null(&class_name_str);

    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(preview_wnd_proc),
        hInstance: hinstance,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };

    // SAFETY: `wc.cbSize` is initialized and `class_name` is NUL-terminated UTF-16.
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        let _ = ready_tx.send(Err(
            "RegisterClassExW failed for preview overlay".to_string()
        ));
        return;
    }

    let ex_style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
    // SAFETY: Creates our thread-owned preview overlay popup window; destroyed on exit.
    let hwnd = match unsafe {
        CreateWindowExW(
            ex_style,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(null()),
            WS_POPUP,
            0,
            0,
            1,
            1,
            HWND::default(),
            None,
            hinstance,
            None,
        )
    } {
        Ok(h) if !h.0.is_null() => h,
        Ok(_) => {
            // SAFETY: Unregisters the class registered above on initialization failure.
            let _ = unsafe { UnregisterClassW(PCWSTR(class_name.as_ptr()), hinstance) };
            let _ = ready_tx.send(Err("CreateWindowExW returned null HWND".to_string()));
            return;
        }
        Err(e) => {
            // SAFETY: Unregisters the class registered above on initialization failure.
            let _ = unsafe { UnregisterClassW(PCWSTR(class_name.as_ptr()), hinstance) };
            let _ = ready_tx.send(Err(format!("CreateWindowExW failed: {e}")));
            return;
        }
    };

    let _ = ready_tx.send(Ok((tid, hwnd.0 as isize)));

    let mut runtime = OverlayRuntime::new(hwnd, style, tracer);
    let mut msg = MSG::default();
    let mut keep_running = true;
    while keep_running {
        if runtime.is_animating() {
            // Drain all pending commands/messages before waiting on the next vblank
            // so zone switches and hide commands take effect with zero lag.
            // SAFETY: Non-blocking thread message pump with valid stack `MSG`.
            while unsafe { PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() } {
                if msg.message == WM_QUIT {
                    keep_running = false;
                    break;
                }
                if msg.message == WM_PREVIEW_WAKE {
                    while let Ok(cmd) = rx.try_recv() {
                        if !runtime.handle_command(cmd) {
                            keep_running = false;
                            break;
                        }
                    }
                    if !keep_running {
                        break;
                    }
                    continue;
                }
                // SAFETY: `msg` was populated by `PeekMessageW` on this thread.
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            if !keep_running {
                break;
            }
            if runtime.is_animating() {
                runtime.wait_vsync();
                // Re-drain any hide/switch command that arrived during DwmFlush
                // so a release/drop never renders one stale frame.
                while let Ok(cmd) = rx.try_recv() {
                    if !runtime.handle_command(cmd) {
                        keep_running = false;
                        break;
                    }
                }
                if !keep_running {
                    break;
                }
                if runtime.is_animating() {
                    runtime.step_vsync_frame();
                }
            }
        } else {
            // Idle / settled: block cleanly with 0% CPU until the next command.
            // SAFETY: Standard blocking Win32 thread message loop with valid stack `MSG`.
            let ret = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
            if ret.0 <= 0 {
                break;
            }
            if msg.message == WM_PREVIEW_WAKE {
                while let Ok(cmd) = rx.try_recv() {
                    if !runtime.handle_command(cmd) {
                        keep_running = false;
                        break;
                    }
                }
                continue;
            }
            // SAFETY: `msg` was populated by `GetMessageW` on this thread.
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    runtime.hide_window();
    drop(runtime);
    // SAFETY: Destroys our owned window and unregisters its thread-unique class on exit.
    unsafe {
        let _ = DestroyWindow(hwnd);
        let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), hinstance);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premultiply_bgra_respects_alpha_bound() {
        assert_eq!(premultiply_bgra(255, 128, 64, 0), 0);
        assert_eq!(premultiply_bgra(255, 128, 64, 255), 0xFF_FF_80_40);
        let px = premultiply_bgra(200, 100, 50, 128);
        let a = (px >> 24) & 0xFF;
        let r = (px >> 16) & 0xFF;
        let g = (px >> 8) & 0xFF;
        let b = px & 0xFF;
        assert_eq!(a, 128);
        assert!(r <= a && g <= a && b <= a);
    }

    #[test]
    fn rounded_rect_rasterizer_produces_transparent_corners_border_and_fill() {
        let w = 120u32;
        let h = 80u32;
        let mut buf = vec![0u32; (w * h) as usize];
        let params = PreviewRenderParams {
            fill_rgba: (128, 183, 226, 96),
            border_rgba: (0, 120, 215, 240),
            inner_rim_rgba: (191, 221, 245, 240),
            corner_radius: 12.0,
            border_width: 2.5,
        };

        render_rounded_rect_bgra(&mut buf, w, h, &params);

        // Extreme corner (0, 0) must be fully transparent.
        assert_eq!(buf[0], 0);
        assert_eq!(buf[(w - 1) as usize], 0);
        assert_eq!(buf[((h - 1) * w) as usize], 0);
        assert_eq!(buf[((h - 1) * w + (w - 1)) as usize], 0);

        // Center pixel must equal exact premultiplied fill color.
        let center = buf[(h as usize / 2) * w as usize + (w as usize / 2)];
        assert_eq!(center, premultiply_bgra(128, 183, 226, 96));

        // Top middle edge (x = 60, y = 0) must have border alpha > fill alpha.
        let top_edge_alpha = (buf[60] >> 24) & 0xFF;
        assert!(
            top_edge_alpha > 96,
            "expected border alpha > 96, got {top_edge_alpha}"
        );

        // Every pixel must satisfy premultiplied alpha invariant: r,g,b <= a.
        for &px in &buf {
            let a = (px >> 24) & 0xFF;
            let r = (px >> 16) & 0xFF;
            let g = (px >> 8) & 0xFF;
            let b = px & 0xFF;
            assert!(
                r <= a && g <= a && b <= a,
                "invalid premul pixel {px:#010x}"
            );
        }
    }

    #[test]
    fn strided_rounded_rect_writes_only_subrect_into_reusable_buffer() {
        let stride = 200u32;
        let cap_h = 150u32;
        let sentinel = 0xDEADBEEFu32;
        let mut buf = vec![sentinel; (stride * cap_h) as usize];
        let params = PreviewRenderParams {
            fill_rgba: (128, 183, 226, 96),
            border_rgba: (0, 120, 215, 240),
            inner_rim_rgba: (191, 221, 245, 240),
            corner_radius: 10.0,
            border_width: 2.5,
        };
        let w = 100u32;
        let h = 80u32;
        render_rounded_rect_bgra_strided(&mut buf, stride, w, h, &params);

        // Top-left corner inside subrect is transparent, center is solid fill.
        assert_eq!(buf[0], 0);
        assert_eq!(
            buf[(40 * stride + 50) as usize],
            premultiply_bgra(128, 183, 226, 96)
        );
        // Columns beyond `w` and rows beyond `h` stay untouched.
        assert_eq!(buf[(40 * stride + 100) as usize], sentinel);
        assert_eq!(buf[(80 * stride + 50) as usize], sentinel);
    }

    #[test]
    fn preview_animator_transitions_enter_switch_and_fade_out() {
        let style = PreviewStyle::default();
        let mut anim = PreviewAnimator::new();
        assert!(!anim.is_visible());

        let left = Rect::new(0, 0, 960, 1040);
        anim.set_target(left, 96, &style);
        assert!(anim.is_visible());

        // Mid-enter: partially opaque and still moving toward target.
        let mid = anim.step(style.enter_duration_ms * 0.5);
        assert!(mid.visible);
        assert!(mid.opacity > 0.0 && mid.opacity < 1.0);
        assert!(!mid.settled);

        // Settled at left target.
        let done = anim.step(style.enter_duration_ms);
        assert!(done.visible);
        assert!((done.opacity - 1.0).abs() < 1e-6);
        assert!(done.settled);
        assert_eq!(done.rect, inset_rect(left, style.inset_px, 24));

        // Switch to top-right quarter: smoothly interpolates from left rect.
        let tr = Rect::new(960, 0, 960, 520);
        anim.set_target(tr, 96, &style);
        let mid_switch = anim.step(style.switch_duration_ms * 0.5);
        assert!(mid_switch.visible);
        assert!(mid_switch.rect.x > done.rect.x && mid_switch.rect.x < 960);
        let end_switch = anim.step(style.switch_duration_ms);
        assert!(end_switch.settled);
        assert_eq!(end_switch.rect, inset_rect(tr, style.inset_px, 24));

        // Leave zone: fade out smoothly until hidden.
        anim.begin_fade_out(&style);
        let mid_fade = anim.step(style.exit_duration_ms * 0.5);
        assert!(mid_fade.visible);
        assert!(mid_fade.opacity < 1.0 && mid_fade.opacity > 0.0);
        let end_fade = anim.step(style.exit_duration_ms);
        assert!(!end_fade.visible);
        assert_eq!(end_fade.opacity, 0.0);
        assert!(end_fade.settled);
    }

    #[test]
    fn preview_overlay_shows_nonempty_layered_window_without_activating() {
        use std::time::Duration;
        use windows::Win32::Foundation::RECT;
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongW, GetWindowRect, GWL_EXSTYLE};

        let style = PreviewStyle::default();
        let overlay = PreviewOverlay::new(style).expect("PreviewOverlay::new");
        let hwnd = overlay.hwnd();
        assert!(!hwnd.0.is_null());

        // SAFETY: `hwnd` is the live preview window owned by `overlay`.
        let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        assert_ne!(ex & WS_EX_LAYERED.0, 0);
        assert_ne!(ex & WS_EX_TRANSPARENT.0, 0);
        assert_ne!(ex & WS_EX_NOACTIVATE.0, 0);
        assert_ne!(ex & WS_EX_TOOLWINDOW.0, 0);

        let target = Rect::new(960, 0, 960, 1040);
        overlay.show_zone(target, HWND::default(), 96);
        std::thread::sleep(Duration::from_millis(220));

        // SAFETY: `IsWindowVisible` safely inspects the live preview window.
        assert!(unsafe { IsWindowVisible(hwnd).as_bool() });
        let mut r = RECT::default();
        // SAFETY: `r` is a valid writable `RECT` and `hwnd` is live.
        unsafe { GetWindowRect(hwnd, &mut r) }.expect("GetWindowRect");
        let expected = inset_rect(target, style.inset_px, 24);
        assert_eq!(r.left, expected.x);
        assert_eq!(r.top, expected.y);
        assert_eq!(r.right - r.left, expected.width);
        assert_eq!(r.bottom - r.top, expected.height);

        overlay.hide_immediate();
        std::thread::sleep(Duration::from_millis(30));
        // SAFETY: `IsWindowVisible` safely inspects the live preview window.
        assert!(!unsafe { IsWindowVisible(hwnd).as_bool() });
    }
}

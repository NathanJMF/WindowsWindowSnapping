//! DWM-paced snap animation loop with two-tier concealment, live handover,
//! re-aiming, interruption support, and bulletproof RAII cleanup.
//!
//! Direct behavioral port of UbuntuWindowSnapping's `reveal.js`, implemented
//! exclusively with documented Win32/DWM APIs.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use serde_json::json;
use windows::Win32::Foundation::{BOOL, COLORREF, HWND};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetLayeredWindowAttributes, GetWindowLongPtrW, IsWindow, PeekMessageW,
    PostQuitMessage, SetLayeredWindowAttributes, SetWindowLongPtrW, SystemParametersInfoW,
    TranslateMessage, GWL_EXSTYLE, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, MSG, PM_REMOVE,
    SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WM_QUIT, WS_EX_LAYERED,
};

use crate::animator::capture::{
    capture_window, capture_window_with_alpha, is_tier1_compatible, visible_frame_rect,
    window_rect, Snapshot,
};
use crate::animator::overlay::{
    corner_radius_for_window, DwmThumbnailHost, FrameLayers, OverlayWindow,
};
use crate::core::follow_up::{follow_up_delay, FollowUpStore};
use crate::core::geometry::{
    same_frame, same_size, travel_duration, EasedPath, Rect, DEFAULT_TOLERANCE,
};
use crate::core::handover::{Handover, HandoverInput, MIN_FADE_MS};
use crate::core::layers::content_anchor;
use crate::core::trace::{Timer, Tracer};
use crate::win32::window::{
    is_window_responsive, visible_frame_border_thickness, TransitionGuard,
};

/// Default base snap animation duration in milliseconds before `travel_duration` scaling.
pub const DEFAULT_BASE_DURATION_MS: f64 = 120.0;

/// Duration (ms) over which a re-aimed animation glides its end point to an app's
/// granted minimum size (matches `reveal.js` `REAIM_MS`).
const REAIM_MS: f64 = 40.0;

/// Smooth trailing fade-out duration (ms) in Tier 2 after the real window lands.
const TIER2_LANDING_FADE_MS: f64 = 48.0;

/// Minimum trailing fade-out duration (ms) in Tier 1 when no in-flight "after"
/// capture was available while concealed.
const TIER1_TRAILING_FADE_MIN_MS: f64 = 24.0;

/// Maximum trailing fade-out duration (ms) so overlays never linger.
const MAX_TRAILING_FADE_MS: f64 = 70.0;

/// Configuration for the snap animation engine.
#[derive(Debug, Clone, Copy)]
pub struct AnimationConfig {
    /// Base animation length in ms before `travel_duration` scaling (`0.0` disables animation).
    pub base_duration_ms: f64,
    /// When `true` (`--safe-animation`), never mutate target window styles (always Tier 2).
    pub safe_animation: bool,
    /// When `true`, attempt GPU-composited `DwmRegisterThumbnail` live preview when supported.
    pub enable_dwm_thumbnail: bool,
}

impl Default for AnimationConfig {
    fn default() -> Self {
        Self {
            base_duration_ms: DEFAULT_BASE_DURATION_MS,
            safe_animation: false,
            enable_dwm_thumbnail: true,
        }
    }
}

/// Which execution tier an animation used (reported in `TRACE`/`FRAME` telemetry).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnimationTier {
    /// Eager commit while window is temporarily concealed (`ConcealGuard`), live reflow during glide.
    Tier1,
    /// Zero-mutation fallback: never mutates target window styles, commits placement at landing.
    Tier2,
    /// Animation skipped (OS animations disabled, zero duration, identical rects, or protected window).
    Instant,
}

impl AnimationTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tier1 => "tier1",
            Self::Tier2 => "tier2",
            Self::Instant => "instant",
        }
    }
}

/// Outcome returned by a completed or cancelled snap animation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapOutcome {
    pub tier: AnimationTier,
    pub cancelled: bool,
    pub final_outline: Rect,
    pub frames: u32,
    pub duration_ms: u32,
}

/// Query Windows' `SPI_GETCLIENTAREAANIMATION` setting.
///
/// Returns `false` when the user has disabled client-area animations in Windows
/// Accessibility / Performance Options. Defaults to `true` if the API fails.
pub fn os_animations_enabled() -> bool {
    let mut enabled = BOOL(1);
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(&mut enabled as *mut BOOL as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    };
    if ok {
        enabled.as_bool()
    } else {
        true
    }
}

#[derive(Clone, Copy)]
struct ConcealRecord {
    had_layered: bool,
    original_layered: Option<(COLORREF, u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS)>,
}

fn active_concealed_windows() -> &'static Mutex<HashMap<isize, ConcealRecord>> {
    static MAP: OnceLock<Mutex<HashMap<isize, ConcealRecord>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn restore_conceal_attributes(hwnd: HWND, rec: ConcealRecord) {
    unsafe {
        if !IsWindow(hwnd).as_bool() {
            return;
        }
        if rec.had_layered {
            if let Some((key, alpha, flags)) = rec.original_layered {
                let _ = SetLayeredWindowAttributes(hwnd, key, alpha, flags);
            } else {
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            }
        } else {
            // Guarantee opacity is restored to 255 BEFORE stripping WS_EX_LAYERED so
            // the window can NEVER remain invisible even if SetWindowLongPtrW fails.
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            // Clear ONLY WS_EX_LAYERED from the live style so unrelated ex-style bits
            // changed by the app during reflow are never clobbered.
            let current_ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let cleared = current_ex_style & !(WS_EX_LAYERED.0 as isize);
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cleared);
        }
    }
}

/// Emergency shutdown fallback: restores opacity / `WS_EX_LAYERED` on any
/// window still concealed by a timed-out/detached animation worker so process
/// exit can never leave a target window transparent.
pub(crate) fn restore_all_concealed_windows() {
    let entries: Vec<(isize, ConcealRecord)> = active_concealed_windows()
        .lock()
        .map(|mut map| map.drain().collect())
        .unwrap_or_default();
    for (raw, rec) in entries {
        restore_conceal_attributes(HWND(raw as *mut c_void), rec);
    }
}

/// Bulletproof RAII concealment guard for Tier 1 animations.
///
/// Temporarily disables DWM transitions (via refcounted [`TransitionGuard`]) and
/// conceals `hwnd` via `WS_EX_LAYERED` + `LWA_ALPHA = 0` so the app can reflow
/// invisibly during the ~120ms travel.
///
/// On `restore()` or `Drop` (including cancel, error, or panic unwind):
/// - Restores exact original layered attributes (if the window was already layered), OR
/// - Sets `LWA_ALPHA = 255` first (so the window can NEVER remain invisible even if
///   `SetWindowLongPtrW` fails) and clears ONLY `WS_EX_LAYERED` from the current
///   `GWL_EXSTYLE` so unrelated style bits modified in flight are preserved.
/// - Releases its [`TransitionGuard`] reference.
pub(crate) struct ConcealGuard {
    hwnd: HWND,
    had_layered: bool,
    original_layered: Option<(COLORREF, u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS)>,
    transition_guard: Option<TransitionGuard>,
    restored: bool,
}

impl ConcealGuard {
    /// Engage Tier 1 concealment on `hwnd`.
    ///
    /// Returns `Err(())` without leaving any mutated state if `hwnd` is
    /// incompatible (e.g. `UpdateLayeredWindow` window) or if any Win32 call fails.
    pub fn engage(hwnd: HWND) -> Result<Self, ()> {
        if hwnd.is_invalid() {
            return Err(());
        }

        unsafe {
            if !IsWindow(hwnd).as_bool() {
                return Err(());
            }

            let original_ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let had_layered = (original_ex_style as u32 & WS_EX_LAYERED.0) != 0;

            let original_layered = if had_layered {
                let mut key = COLORREF(0);
                let mut alpha: u8 = 255;
                let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
                if GetLayeredWindowAttributes(
                    hwnd,
                    Some(&mut key),
                    Some(&mut alpha),
                    Some(&mut flags),
                )
                .is_err()
                {
                    // Window uses UpdateLayeredWindow — refuse Tier 1 so we never corrupt it.
                    return Err(());
                }
                Some((key, alpha, flags))
            } else {
                None
            };

            let transition_guard = Some(TransitionGuard::new(hwnd));

            let mut guard = Self {
                hwnd,
                had_layered,
                original_layered,
                transition_guard,
                restored: false,
            };

            if !had_layered {
                let new_ex_style = original_ex_style | (WS_EX_LAYERED.0 as isize);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex_style);
                // Verify the style bit actually took effect (e.g. UIPI/elevated target rejects it).
                let actual = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                if (actual as u32 & WS_EX_LAYERED.0) == 0 {
                    guard.restore();
                    return Err(());
                }
            }

            if SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA).is_err() {
                guard.restore();
                return Err(());
            }

            if let Ok(mut map) = active_concealed_windows().lock() {
                map.insert(
                    hwnd.0 as isize,
                    ConcealRecord {
                        had_layered,
                        original_layered,
                    },
                );
            }

            Ok(guard)
        }
    }

    /// Whether the target window already had `WS_EX_LAYERED` before concealment.
    #[inline]
    pub fn had_layered(&self) -> bool {
        self.had_layered
    }

    /// Idempotently restore the window's layered attributes / `WS_EX_LAYERED` bit
    /// and release our DWM transition suppression reference. Safe to call
    /// explicitly on the landing beat and again in `Drop`.
    pub fn restore(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;

        if let Ok(mut map) = active_concealed_windows().lock() {
            map.remove(&(self.hwnd.0 as isize));
        }

        restore_conceal_attributes(
            self.hwnd,
            ConcealRecord {
                had_layered: self.had_layered,
                original_layered: self.original_layered,
            },
        );

        self.transition_guard.take();
    }
}

/// Non-blockingly drains any pending Win32 messages on the animation worker
/// thread so our overlay window never stalls desktop broadcasts (`WM_SETTINGCHANGE`,
/// `WM_THEMECHANGED`, `WM_DISPLAYCHANGE`), preserving `WM_QUIT` if encountered.
fn drain_thread_messages() {
    let mut msg = MSG::default();
    unsafe {
        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
            if msg.message == WM_QUIT {
                PostQuitMessage(msg.wParam.0 as i32);
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

impl Drop for ConcealGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Threshold below which a `DwmFlush()` return is treated as non-blocking.
const VSYNC_FAST_THRESHOLD_US: u64 = 200;

/// Consecutive near-zero `DwmFlush()` returns required before engaging the
/// anti-spin sleep fallback (prevents false stalls on 120–240Hz displays when
/// a single frame happens to finish right before the next vblank).
const VSYNC_FAST_STREAK_LIMIT: u8 = 2;

/// Paces frames against `DwmFlush()` while guarding against tight CPU spin when
/// DWM composition is unavailable (e.g. headless / Session 0 / RDP).
#[derive(Default)]
struct VsyncPacer {
    fast_streak: u8,
}

impl VsyncPacer {
    fn wait(&mut self) {
        let t = Timer::start();
        let ok = unsafe { DwmFlush().is_ok() };
        if self.should_fallback_sleep(ok, t.elapsed_us()) {
            thread::sleep(Duration::from_millis(8));
        }
    }

    fn should_fallback_sleep(&mut self, ok: bool, elapsed_us: u64) -> bool {
        if !ok {
            self.fast_streak = 0;
            return true;
        }
        if elapsed_us < VSYNC_FAST_THRESHOLD_US {
            self.fast_streak = self.fast_streak.saturating_add(1);
            self.fast_streak >= VSYNC_FAST_STREAK_LIMIT
        } else {
            self.fast_streak = 0;
            false
        }
    }
}

/// Port of `reveal.js::grantedFrame`: trusts a changed frame only when it is at
/// least the requested size (a minimum size only ever enlarges) and aligned on at
/// least one requested edge per axis within `tol`.
pub(crate) fn granted_frame_with_tolerance(drawn: Rect, to: Rect, tol: i32) -> Option<Rect> {
    let aligned_x = (drawn.x - to.x).abs() <= tol || (drawn.right() - to.right()).abs() <= tol;
    let aligned_y = (drawn.y - to.y).abs() <= tol || (drawn.bottom() - to.bottom()).abs() <= tol;
    if drawn.width >= to.width - tol && drawn.height >= to.height - tol && aligned_x && aligned_y {
        Some(drawn)
    } else {
        None
    }
}

#[cfg(test)]
pub(crate) fn granted_frame(drawn: Rect, to: Rect) -> Option<Rect> {
    granted_frame_with_tolerance(drawn, to, DEFAULT_TOLERANCE)
}

/// Shared interruption state for an in-flight animation.
pub(crate) struct CancelState {
    pub cancel: Arc<AtomicBool>,
    pub current_outline: Arc<Mutex<Rect>>,
}

impl CancelState {
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    pub fn set_outline(&self, rect: Rect) {
        if let Ok(mut guard) = self.current_outline.lock() {
            *guard = rect;
        }
    }

    pub fn get_outline(&self) -> Rect {
        self.current_outline
            .lock()
            .map(|g| *g)
            .unwrap_or_default()
    }
}

/// Execute a snap animation for `hwnd` from `from` to `to`, calling `apply(to)`
/// at most ONCE.
///
/// Automatically chooses Tier 1, Tier 2, or Instant fallback based on
/// `SPI_GETCLIENTAREAANIMATION`, `config`, window compatibility, and capture success.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_reveal<F>(
    hwnd: HWND,
    from: Rect,
    to: Rect,
    app_name: &str,
    config: AnimationConfig,
    cancel_state: &CancelState,
    follow_ups: &Arc<Mutex<FollowUpStore>>,
    tracer: &Tracer,
    apply: F,
) -> SnapOutcome
where
    F: FnOnce(Rect),
{
    cancel_state.set_outline(from);

    // 1. Check instant-skip conditions (OS setting, config, zero travel, invalid handle).
    if config.base_duration_ms <= 0.0
        || same_frame(from, to, 0)
        || hwnd.is_invalid()
        || !os_animations_enabled()
    {
        tracer.trace(
            "animate",
            json!({
                "app": app_name,
                "hwnd": hwnd.0 as isize,
                "from": from,
                "to": to,
                "duration_ms": 0,
                "tier": AnimationTier::Instant.as_str(),
            }),
        );
        apply(to);
        cancel_state.set_outline(to);
        tracer.trace(
            "animate_end",
            json!({
                "app": app_name,
                "hwnd": hwnd.0 as isize,
                "tier": AnimationTier::Instant.as_str(),
                "duration_ms": 0,
            }),
        );
        return SnapOutcome {
            tier: AnimationTier::Instant,
            cancelled: false,
            final_outline: to,
            frames: 0,
            duration_ms: 0,
        };
    }

    // 2. Capture "before" snapshot while the target window is still opaque & untouched.
    //    Guard with `is_window_responsive` so a hung app cannot block `PrintWindow`.
    let before = if is_window_responsive(hwnd) {
        capture_window(hwnd)
    } else {
        None
    };
    let Some(before) = before else {
        // Unresponsive, DRM-protected, minimized, or uncapturable window: place cleanly without animation.
        tracer.trace(
            "animate",
            json!({
                "app": app_name,
                "hwnd": hwnd.0 as isize,
                "from": from,
                "to": to,
                "duration_ms": 0,
                "tier": AnimationTier::Instant.as_str(),
                "reason": "capture_unavailable",
            }),
        );
        apply(to);
        cancel_state.set_outline(to);
        return SnapOutcome {
            tier: AnimationTier::Instant,
            cancelled: false,
            final_outline: to,
            frames: 0,
            duration_ms: 0,
        };
    };

    let duration_ms = travel_duration(config.base_duration_ms, from, to).max(1);
    let bounds = from.union(to);
    let Some(mut overlay) = OverlayWindow::new(bounds) else {
        apply(to);
        cancel_state.set_outline(to);
        return SnapOutcome {
            tier: AnimationTier::Instant,
            cancelled: false,
            final_outline: to,
            frames: 0,
            duration_ms: 0,
        };
    };

    let corner_radius = corner_radius_for_window(hwnd);
    let anchor = content_anchor(from, to);
    let path = EasedPath::new(from, to, duration_ms as f64);

    // Show the initial "before" frame at `from` BEFORE concealing or moving the window
    // so there is zero visual pop on frame 0.
    overlay.render_frame(&FrameLayers {
        outline: from,
        anchor,
        growing: path.growing(),
        before: &before,
        after: None,
        fade: None,
        global_alpha: 255,
        corner_radius,
    });

    // Decide Tier 1 vs Tier 2.
    let try_tier1 = !config.safe_animation && is_tier1_compatible(hwnd);
    if try_tier1 {
        if let Ok(conceal) = ConcealGuard::engage(hwnd) {
            return run_tier1(
                hwnd,
                from,
                to,
                app_name,
                duration_ms,
                corner_radius,
                before,
                overlay,
                conceal,
                cancel_state,
                follow_ups,
                tracer,
                apply,
            );
        }
    }

    run_tier2(
        hwnd,
        from,
        to,
        app_name,
        duration_ms,
        corner_radius,
        config.enable_dwm_thumbnail,
        before,
        overlay,
        cancel_state,
        tracer,
        apply,
    )
}

/// Tier 1: Eager commit while concealed (`ConcealGuard`), live reflow during travel,
/// handover crossfade, and same-beat reveal.
#[allow(clippy::too_many_arguments)]
fn run_tier1<F>(
    hwnd: HWND,
    from: Rect,
    to: Rect,
    app_name: &str,
    duration_ms: u32,
    corner_radius: i32,
    before: Snapshot,
    mut overlay: OverlayWindow,
    mut conceal: ConcealGuard,
    cancel_state: &CancelState,
    follow_ups: &Arc<Mutex<FollowUpStore>>,
    tracer: &Tracer,
    apply: F,
) -> SnapOutcome
where
    F: FnOnce(Rect),
{
    let follow_key = format!("{}:{}", app_name, hwnd.0 as isize);
    let learned_follow_up = follow_ups
        .lock()
        .map(|store| store.learned(&follow_key))
        .unwrap_or(0.0);

    let mut path = EasedPath::new(from, to, duration_ms as f64);
    let anchor = content_anchor(from, to);
    let mut handover = Handover::new(duration_ms as f64, learned_follow_up);

    tracer.trace(
        "animate",
        json!({
            "app": app_name,
            "hwnd": hwnd.0 as isize,
            "from": from,
            "to": to,
            "duration": duration_ms,
            "duration_ms": duration_ms,
            "follow_up_ms": learned_follow_up.round(),
            "growing": path.growing(),
            "tier": AnimationTier::Tier1.as_str(),
        }),
    );

    // Ask the target app ONCE for its final size right at the beginning so it
    // reflows in parallel with the ~120ms glide!
    apply(to);

    let start_size = before.bounds;
    let mut last_drawn = visible_frame_rect(hwnd).unwrap_or(start_size);
    let mut last_damage_us = tracer.now_us();
    let mut draws_us: Vec<i64> = Vec::with_capacity(64);
    let mut after_snap: Option<Snapshot> = None;
    let mut after_capture_attempted = false;

    let motion_timer = Timer::start();
    let mut prev_frame_us = tracer.now_us();
    let mut frames: u32 = 0;
    let mut pacer = VsyncPacer::default();
    // Account for flush-border compensation on high-DPI displays (up to 2px/side
    // = +4px width/height at 200% DPI) so reaim only fires on genuine min-size clamps.
    let size_tol = DEFAULT_TOLERANCE.max(2 * visible_frame_border_thickness(hwnd));

    loop {
        pacer.wait();
        drain_thread_messages();

        if cancel_state.is_cancelled() {
            let outline = cancel_state.get_outline();
            conceal.restore();
            overlay.hide();
            tracer.trace(
                "cancel",
                json!({
                    "app": app_name,
                    "hwnd": hwnd.0 as isize,
                    "tier": AnimationTier::Tier1.as_str(),
                    "outline": outline,
                    "elapsed_ms": motion_timer.elapsed_ms(),
                }),
            );
            return SnapOutcome {
                tier: AnimationTier::Tier1,
                cancelled: true,
                final_outline: outline,
                frames,
                duration_ms,
            };
        }

        if unsafe { !IsWindow(hwnd).as_bool() } {
            conceal.restore();
            overlay.hide();
            return SnapOutcome {
                tier: AnimationTier::Tier1,
                cancelled: true,
                final_outline: cancel_state.get_outline(),
                frames,
                duration_ms,
            };
        }

        let handler_timer = Timer::start();
        let now_us = tracer.now_us();
        let frame_gap_us = (now_us - prev_frame_us).max(0);
        prev_frame_us = now_us;

        let elapsed = motion_timer.elapsed_ms();
        let drawn = visible_frame_rect(hwnd).unwrap_or(last_drawn);
        if !same_frame(drawn, last_drawn, 0) {
            last_drawn = drawn;
            last_damage_us = now_us;
            if draws_us.len() < 64 {
                draws_us.push(now_us);
            }
        }

        // Re-aim smoothly if the app settled on a larger minimum size than requested.
        if !handover.started()
            && !same_size(drawn, path.end, size_tol)
            && !same_size(drawn, start_size, size_tol)
        {
            if let Some(g) = granted_frame_with_tolerance(drawn, to, size_tol) {
                if !same_size(g, path.end, size_tol) {
                    let was = path.retarget(elapsed, g, REAIM_MS);
                    handover.reset_sized();
                    tracer.trace(
                        "reaim",
                        json!({
                            "app": app_name,
                            "hwnd": hwnd.0 as isize,
                            "elapsed_ms": elapsed,
                            "from": was,
                            "to": g,
                        }),
                    );
                }
            }
        }

        let outline = path.at(elapsed);
        cancel_state.set_outline(outline);

        let sized = same_size(drawn, path.end, size_tol);
        let fade = handover.update(HandoverInput {
            elapsed,
            now_us,
            sized,
            last_damage_us,
        });

        // When handover begins, attempt a single fresh PrintWindow capture of the
        // reflowed window so we can crossfade cleanly inside the overlay with
        // preserved rounded corners. Guard with `is_window_responsive` so a hung
        // app never stalls concealment teardown.
        if fade.is_some() && !after_capture_attempted {
            after_capture_attempted = true;
            if is_window_responsive(hwnd) {
                after_snap = capture_window_with_alpha(hwnd, conceal.had_layered());
            }
        }

        overlay.render_frame(&FrameLayers {
            outline,
            anchor,
            growing: path.growing(),
            before: &before,
            after: after_snap.as_ref(),
            fade,
            global_alpha: 255,
            corner_radius,
        });

        let cost_us = handler_timer.elapsed_us();
        frames += 1;

        if tracer.is_enabled() {
            tracer.frame(json!({
                "hwnd": hwnd.0 as isize,
                "tier": AnimationTier::Tier1.as_str(),
                "elapsed_ms": elapsed,
                "frame_gap_us": frame_gap_us,
                "cost_us": cost_us,
                "outline": outline,
                "curve": outline,
                "end": path.end,
                "drawn": drawn,
                "sized": sized,
                "ready": handover.ready,
                "fade_from": handover.fade_from,
                "fade_ms": handover.fade_ms,
                "since_damage": ((now_us - last_damage_us) as f64 / 1000.0).round(),
                "growing": path.growing(),
            }));
        }

        if elapsed >= path.duration {
            break;
        }
    }

    // Record learned follow-up timing if observed.
    if let Some(sized_at) = handover.sized_at {
        if let Some(delay) = follow_up_delay(sized_at, &draws_us, true) {
            if let Ok(mut store) = follow_ups.lock() {
                let learned = store.record(follow_key, delay);
                tracer.trace(
                    "follow_up",
                    json!({
                        "app": app_name,
                        "hwnd": hwnd.0 as isize,
                        "delay_ms": delay,
                        "learned_ms": learned,
                    }),
                );
            }
        }
    }

    // Same-beat reveal & drop:
    // - If we already crossfaded in-flight via `after_snap`, restore the live
    //   window and drop the overlay together on one DwmFlush beat.
    // - Otherwise, reveal the already-reflowed live window underneath the landed
    //   overlay and smoothly fade the overlay out over the remaining fade time.
    let final_elapsed = motion_timer.elapsed_ms();
    if after_snap.is_some() {
        pacer.wait();
        conceal.restore();
        overlay.hide();
    } else {
        // Ensure overlay sits squarely at final `path.end` before revealing underneath.
        overlay.render_frame(&FrameLayers {
            outline: path.end,
            anchor,
            growing: path.growing(),
            before: &before,
            after: None,
            fade: None,
            global_alpha: 255,
            corner_radius,
        });
        conceal.restore();

        let fade_ms = handover
            .remaining(final_elapsed)
            .clamp(TIER1_TRAILING_FADE_MIN_MS, MAX_TRAILING_FADE_MS);
        fade_out_overlay(&mut overlay, fade_ms, cancel_state, &mut pacer);
        overlay.hide();
    }

    let final_outline = path.end;
    cancel_state.set_outline(final_outline);

    tracer.trace(
        "animate_end",
        json!({
            "app": app_name,
            "hwnd": hwnd.0 as isize,
            "tier": AnimationTier::Tier1.as_str(),
            "duration_ms": motion_timer.elapsed_ms().round(),
            "frames": frames,
        }),
    );

    SnapOutcome {
        tier: AnimationTier::Tier1,
        cancelled: false,
        final_outline,
        frames,
        duration_ms,
    }
}

/// Tier 2: Zero-mutation fallback. Never modifies target `GWL_EXSTYLE`, layered
/// attributes, or `DWMWA_TRANSITIONS_FORCEDISABLED`.
///
/// Animates the captured "before" snapshot along `EasedPath`, issues the single
/// `apply(to)` placement call at landing while the overlay covers the jump, and
/// smoothly fades out the overlay (optionally assisted by a live `DwmThumbnailHost`).
#[allow(clippy::too_many_arguments)]
fn run_tier2<F>(
    hwnd: HWND,
    from: Rect,
    to: Rect,
    app_name: &str,
    duration_ms: u32,
    corner_radius: i32,
    enable_dwm_thumbnail: bool,
    before: Snapshot,
    mut overlay: OverlayWindow,
    cancel_state: &CancelState,
    tracer: &Tracer,
    apply: F,
) -> SnapOutcome
where
    F: FnOnce(Rect),
{
    let path = EasedPath::new(from, to, duration_ms as f64);
    let anchor = content_anchor(from, to);

    tracer.trace(
        "animate",
        json!({
            "app": app_name,
            "hwnd": hwnd.0 as isize,
            "from": from,
            "to": to,
            "duration": duration_ms,
            "duration_ms": duration_ms,
            "growing": path.growing(),
            "tier": AnimationTier::Tier2.as_str(),
        }),
    );

    let motion_timer = Timer::start();
    let mut prev_frame_us = tracer.now_us();
    let mut frames: u32 = 0;
    let mut pacer = VsyncPacer::default();

    loop {
        pacer.wait();
        drain_thread_messages();

        if cancel_state.is_cancelled() {
            let outline = cancel_state.get_outline();
            overlay.hide();
            tracer.trace(
                "cancel",
                json!({
                    "app": app_name,
                    "hwnd": hwnd.0 as isize,
                    "tier": AnimationTier::Tier2.as_str(),
                    "outline": outline,
                    "elapsed_ms": motion_timer.elapsed_ms(),
                }),
            );
            return SnapOutcome {
                tier: AnimationTier::Tier2,
                cancelled: true,
                final_outline: outline,
                frames,
                duration_ms,
            };
        }

        if unsafe { !IsWindow(hwnd).as_bool() } {
            overlay.hide();
            return SnapOutcome {
                tier: AnimationTier::Tier2,
                cancelled: true,
                final_outline: cancel_state.get_outline(),
                frames,
                duration_ms,
            };
        }

        let handler_timer = Timer::start();
        let now_us = tracer.now_us();
        let frame_gap_us = (now_us - prev_frame_us).max(0);
        prev_frame_us = now_us;

        let elapsed = motion_timer.elapsed_ms();
        let outline = path.at(elapsed);
        cancel_state.set_outline(outline);

        overlay.render_frame(&FrameLayers {
            outline,
            anchor,
            growing: path.growing(),
            before: &before,
            after: None,
            fade: None,
            global_alpha: 255,
            corner_radius,
        });

        let cost_us = handler_timer.elapsed_us();
        frames += 1;

        if tracer.is_enabled() {
            tracer.frame(json!({
                "hwnd": hwnd.0 as isize,
                "tier": AnimationTier::Tier2.as_str(),
                "elapsed_ms": elapsed,
                "frame_gap_us": frame_gap_us,
                "cost_us": cost_us,
                "outline": outline,
                "curve": outline,
                "end": path.end,
                "growing": path.growing(),
            }));
        }

        if elapsed >= path.duration {
            break;
        }
    }

    // Commit placement ONCE while the overlay sits on top at `to` covering the resize jump.
    apply(to);

    // Optional GPU-composited live thumbnail crossfade when supported on the landed window.
    let mut thumb = if enable_dwm_thumbnail {
        let host = DwmThumbnailHost::new(overlay.bounds(), hwnd);
        if let Some(ref h) = host {
            h.insert_after(overlay.hwnd());
        }
        host
    } else {
        None
    };

    if let Some(ref mut host) = thumb {
        let vis = visible_frame_rect(hwnd).unwrap_or(to);
        let raw = window_rect(hwnd).unwrap_or(vis);
        let _ = host.update(to, vis, raw, anchor, 255, true);
    }

    // Smoothly fade the "before" snapshot overlay out over the landed real window.
    fade_out_overlay(
        &mut overlay,
        TIER2_LANDING_FADE_MS.max(MIN_FADE_MS),
        cancel_state,
        &mut pacer,
    );
    drop(thumb);
    overlay.hide();

    cancel_state.set_outline(to);

    tracer.trace(
        "animate_end",
        json!({
            "app": app_name,
            "hwnd": hwnd.0 as isize,
            "tier": AnimationTier::Tier2.as_str(),
            "duration_ms": motion_timer.elapsed_ms().round(),
            "frames": frames,
        }),
    );

    SnapOutcome {
        tier: AnimationTier::Tier2,
        cancelled: false,
        final_outline: to,
        frames,
        duration_ms,
    }
}

/// Smoothly fade `overlay`'s constant opacity from 255 -> 0 over `fade_ms` synced
/// to `DwmFlush()`, aborting immediately if cancelled.
fn fade_out_overlay(
    overlay: &mut OverlayWindow,
    fade_ms: f64,
    cancel_state: &CancelState,
    pacer: &mut VsyncPacer,
) {
    if fade_ms <= 0.0 {
        return;
    }
    let timer = Timer::start();
    loop {
        pacer.wait();
        drain_thread_messages();
        if cancel_state.is_cancelled() {
            return;
        }
        let t = (timer.elapsed_ms() / fade_ms).clamp(0.0, 1.0);
        // Ease-out quad fade matching effects.js `dropCover`.
        let eased = 1.0 - (1.0 - t) * (1.0 - t);
        let alpha = ((1.0 - eased) * 255.0).round() as u8;
        overlay.set_global_alpha(alpha);
        if t >= 1.0 || alpha == 0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn granted_frame_accepts_enlarged_minimum_aligned_on_edge() {
        let requested = Rect::new(0, 0, 400, 500);
        let granted = Rect::new(0, 0, 520, 500);
        assert_eq!(granted_frame(granted, requested), Some(granted));

        // Right-aligned minimum-size window.
        let requested_r = Rect::new(600, 0, 400, 500);
        let granted_r = Rect::new(480, 0, 520, 500);
        assert_eq!(granted_frame(granted_r, requested_r), Some(granted_r));
    }

    #[test]
    fn granted_frame_rejects_smaller_or_unaligned_stale_frames() {
        let requested = Rect::new(0, 0, 800, 600);
        // Smaller than requested -> stale floating frame, must be rejected.
        assert_eq!(granted_frame(Rect::new(0, 0, 600, 600), requested), None);
        // Unaligned on X -> rejected.
        assert_eq!(granted_frame(Rect::new(50, 0, 820, 600), requested), None);
    }

    #[test]
    fn instant_tier_invokes_apply_once_when_zero_duration_or_same_rect() {
        let tracer = Tracer::disabled();
        let follow_ups = Arc::new(Mutex::new(FollowUpStore::new()));
        let cancel_state = CancelState {
            cancel: Arc::new(AtomicBool::new(false)),
            current_outline: Arc::new(Mutex::new(Rect::default())),
        };
        let from = Rect::new(100, 100, 800, 600);
        let to = Rect::new(0, 0, 960, 1040);

        let mut called = 0usize;
        let mut received = Rect::default();
        let outcome = run_reveal(
            HWND::default(),
            from,
            to,
            "test.exe",
            AnimationConfig {
                base_duration_ms: 0.0,
                ..Default::default()
            },
            &cancel_state,
            &follow_ups,
            &tracer,
            |r| {
                called += 1;
                received = r;
            },
        );
        assert_eq!(called, 1);
        assert_eq!(received, to);
        assert_eq!(outcome.tier, AnimationTier::Instant);
        assert!(!outcome.cancelled);
        assert_eq!(outcome.final_outline, to);
    }

    #[test]
    fn vsync_pacer_avoids_single_frame_false_stall_and_catches_spin() {
        let mut pacer = VsyncPacer::default();
        // Single fast return (e.g. frame finished right before vblank on 240Hz) must NOT stall.
        assert!(!pacer.should_fallback_sleep(true, 100));
        // Normal blocking vblank resets streak.
        assert!(!pacer.should_fallback_sleep(true, 4_000));
        // Another single fast return still does not stall.
        assert!(!pacer.should_fallback_sleep(true, 50));
        // Two consecutive near-zero returns trigger anti-spin fallback.
        assert!(pacer.should_fallback_sleep(true, 50));
        // Error always triggers fallback and resets streak.
        assert!(pacer.should_fallback_sleep(false, 5_000));
        assert!(!pacer.should_fallback_sleep(true, 50));
    }

    #[test]
    fn conceal_guard_rejects_invalid_hwnd_cleanly() {
        assert!(ConcealGuard::engage(HWND::default()).is_err());
    }

    #[test]
    fn conceal_guard_restores_exstyle_and_alpha_on_drop_and_panic() {
        use windows::core::w;
        use windows::Win32::Foundation::HINSTANCE;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WS_EX_TOOLWINDOW, WS_POPUP,
        };

        struct TempHwnd(HWND);
        impl Drop for TempHwnd {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }

        // Create a hidden top-level test window (never shown on screen).
        let hwnd = unsafe {
            let hmod = GetModuleHandleW(None).unwrap_or_default();
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("wws-conceal-test"),
                WS_POPUP,
                -30000,
                -30000,
                64,
                64,
                HWND::default(),
                None,
                HINSTANCE(hmod.0),
                None,
            )
            .expect("create hidden test window")
        };
        let _cleanup = TempHwnd(hwnd);

        let orig_ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
        assert_eq!((orig_ex as u32) & WS_EX_LAYERED.0, 0);

        // 1. Panic unwind while ConcealGuard is active MUST restore exact original GWL_EXSTYLE.
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ConcealGuard::engage(hwnd).expect("engage tier1 conceal");
            let during_ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
            assert_ne!((during_ex as u32) & WS_EX_LAYERED.0, 0);
            let mut alpha = 255u8;
            unsafe {
                GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), None).unwrap();
            }
            assert_eq!(alpha, 0);
            panic!("simulated mid-animation panic");
        }));
        assert!(res.is_err());
        let after_panic_ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
        assert_eq!(after_panic_ex, orig_ex);

        // 2. Unrelated ex-style bit added while concealed MUST be preserved on restore.
        {
            use windows::Win32::UI::WindowsAndMessaging::WS_EX_NOACTIVATE;
            let _guard = ConcealGuard::engage(hwnd).expect("engage conceal for exstyle test");
            let mid = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
            unsafe {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, mid | WS_EX_NOACTIVATE.0 as isize);
            }
        }
        let after_extra_ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
        assert_eq!((after_extra_ex as u32) & WS_EX_LAYERED.0, 0);
        assert_ne!(
            (after_extra_ex as u32) & windows::Win32::UI::WindowsAndMessaging::WS_EX_NOACTIVATE.0,
            0,
            "unrelated GWL_EXSTYLE bits changed during concealment must be preserved"
        );
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, orig_ex);
        }

        // 3. Already-layered window with custom alpha=180 MUST restore exact alpha=180.
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, orig_ex | WS_EX_LAYERED.0 as isize);
            SetLayeredWindowAttributes(hwnd, COLORREF(0), 180, LWA_ALPHA).unwrap();
        }
        {
            let _guard = ConcealGuard::engage(hwnd).expect("engage on pre-layered window");
            let mut alpha = 255u8;
            unsafe {
                GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), None).unwrap();
            }
            assert_eq!(alpha, 0);
        }
        let mut restored_alpha = 0u8;
        unsafe {
            GetLayeredWindowAttributes(hwnd, None, Some(&mut restored_alpha), None).unwrap();
        }
        assert_eq!(restored_alpha, 180);
    }
}

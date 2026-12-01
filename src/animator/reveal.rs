//! DWM-paced snap animation loop with two-tier concealment, live handover,
//! re-aiming, interruption support, and bulletproof RAII cleanup.
//!
//! Direct behavioral port of UbuntuWindowSnapping's `reveal.js`, implemented
//! exclusively with documented Win32/DWM APIs.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::json;
use windows::Win32::Foundation::{BOOL, COLORREF, HWND};
use windows::Win32::Graphics::Gdi::{
    RedrawWindow, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetLayeredWindowAttributes, GetWindowLongPtrW, IsWindow, PeekMessageW,
    PostQuitMessage, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos,
    SystemParametersInfoW, TranslateMessage, GWL_EXSTYLE, LAYERED_WINDOW_ATTRIBUTES_FLAGS,
    LWA_ALPHA, MSG, PM_REMOVE, SPI_GETCLIENTAREAANIMATION, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    WM_QUIT, WS_EX_LAYERED,
};

use crate::animator::capture::{
    capture_window, capture_window_with_scratch, is_tier1_compatible, visible_frame_rect,
    CaptureScratch, Snapshot,
};
use crate::animator::overlay::{corner_radius_for_window, FrameLayers, OverlayWindow};
use crate::core::follow_up::{follow_up_delay, FollowUpStore};
use crate::core::geometry::{
    same_frame, same_size, travel_duration, EasedPath, Rect, DEFAULT_TOLERANCE,
};
use crate::core::handover::{Handover, HandoverInput, MIN_FADE_MS};
use crate::core::layers::content_anchor;
use crate::core::trace::{Timer, Tracer};
use crate::win32::dib::VsyncPacer;
use crate::win32::lock_or_recover;
use crate::win32::window::{
    is_maximized, is_window_responsive, visible_frame_border_thickness, TransitionGuard,
};

/// Default base snap animation duration in milliseconds before `travel_duration` scaling.
pub const DEFAULT_BASE_DURATION_MS: f64 = 120.0;

/// Duration (ms) over which a re-aimed animation glides its end point to an app's
/// granted minimum size (matches `reveal.js` `REAIM_MS`).
const REAIM_MS: f64 = 40.0;

/// Earliest elapsed time (ms) in Tier 1 growing moves to attempt an early
/// `after_snap` capture so the reflowed layout sits underneath the fading cover
/// as soon as `outline` begins expanding past `before`.
const TIER1_GROWING_EARLY_CAPTURE_MS: f64 = 16.0;

/// Second early retry checkpoint (ms) in Tier 1 growing moves if the first
/// capture at 16 ms had not yet seen the resized frame.
const TIER1_GROWING_RETRY_CAPTURE_MS: f64 = 28.0;

/// Brief settle hold (ms) in Tier 2 after `apply(to)` at landing so the target
/// app can paint its first frame underneath the opaque overlay before fade-out
/// (analogous to Ubuntu's `effects.coverState()`).
const TIER2_LANDING_SETTLE_MS: f64 = 24.0;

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
}

impl Default for AnimationConfig {
    fn default() -> Self {
        Self {
            base_duration_ms: DEFAULT_BASE_DURATION_MS,
            safe_animation: false,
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
    // SAFETY: `enabled` is a valid stack `BOOL` out-parameter for `SPI_GETCLIENTAREAANIMATION`.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut enabled as *mut BOOL).cast::<c_void>()),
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

/// Restores layered attributes / `WS_EX_LAYERED` on `hwnd`.
///
/// Returns `true` if the window no longer exists or restoration succeeded,
/// and `false` if a Win32 call failed (or was deferred because `skip_hung` is
/// set on an unresponsive target) while the window is still alive.
fn restore_conceal_attributes(hwnd: HWND, rec: ConcealRecord, skip_hung: bool) -> bool {
    // SAFETY: `IsWindow`, `SetLayeredWindowAttributes`, `GetWindowLongPtrW`,
    // `SetWindowLongPtrW`, `SetWindowPos`, and `RedrawWindow` are documented
    // Win32 APIs safe to call on any `HWND` (returning errors cleanly if the
    // window closes concurrently).
    unsafe {
        if !IsWindow(hwnd).as_bool() {
            return true;
        }
        if rec.had_layered {
            let res = if let Some((key, alpha, flags)) = rec.original_layered {
                SetLayeredWindowAttributes(hwnd, key, alpha, flags)
            } else {
                SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA)
            };
            res.is_ok() || !IsWindow(hwnd).as_bool()
        } else {
            // Guarantee opacity is restored to 255 BEFORE stripping WS_EX_LAYERED so
            // the window can NEVER remain invisible even if SetWindowLongPtrW is
            // skipped or fails.
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            // `SetWindowLongPtrW(GWL_EXSTYLE)` sends synchronous style-change
            // messages to the target's UI thread. On shutdown/panic paths, skip
            // stripping the bit on an unresponsive window so cleanup never hangs.
            if skip_hung && !is_window_responsive(hwnd) {
                return false;
            }
            // Clear ONLY WS_EX_LAYERED from the live style so unrelated ex-style bits
            // changed by the app during reflow are never clobbered.
            let current_ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let cleared = current_ex_style & !(WS_EX_LAYERED.0 as isize);
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cleared);
            let after_ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let ex_cleared = (after_ex_style as u32 & WS_EX_LAYERED.0) == 0;
            if ex_cleared {
                // Flush cached `GWL_EXSTYLE` frame data (`SWP_FRAMECHANGED` with
                // `SWP_ASYNCWINDOWPOS` so a hung target never blocks) and
                // asynchronously invalidate frame + children per Microsoft's
                // Layered Windows docs so DWM / DirectComposition surfaces
                // (e.g. Chromium/Edge video overlays) drop stale layered state.
                let _ = SetWindowPos(
                    hwnd,
                    HWND::default(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE
                        | SWP_NOSIZE
                        | SWP_NOZORDER
                        | SWP_NOACTIVATE
                        | SWP_FRAMECHANGED
                        | SWP_ASYNCWINDOWPOS,
                );
                let _ = RedrawWindow(
                    hwnd,
                    None,
                    None,
                    RDW_ERASE | RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN,
                );
            }
            // Once `WS_EX_LAYERED` is confirmed cleared, layered alpha attributes
            // no longer apply; returning `ex_cleared` prevents leaking records or
            // double-firing `RedrawWindow` if the target already stripped the bit.
            ex_cleared || !IsWindow(hwnd).as_bool()
        }
    }
}

/// Emergency shutdown fallback: restores opacity / `WS_EX_LAYERED` on any
/// window still concealed by an active or timed-out animation worker so process
/// exit can never leave a target window transparent, while skipping synchronous
/// style changes on hung targets so shutdown never blocks.
pub(crate) fn restore_all_concealed_windows() {
    let entries: Vec<(isize, ConcealRecord)> = lock_or_recover(active_concealed_windows())
        .iter()
        .map(|(&k, &v)| (k, v))
        .collect();
    let mut restored_keys = Vec::new();
    for (raw, rec) in entries {
        if restore_conceal_attributes(HWND(raw as *mut c_void), rec, true) {
            restored_keys.push(raw);
        }
    }
    if !restored_keys.is_empty() {
        let mut map = lock_or_recover(active_concealed_windows());
        for raw in restored_keys {
            map.remove(&raw);
        }
    }
}

/// Non-blocking variant of [`restore_all_concealed_windows`] for use inside the
/// panic hook: uses `try_lock` so a panic while already holding
/// `active_concealed_windows()` can never deadlock.
pub(crate) fn restore_all_concealed_windows_nonblocking() {
    let entries: Vec<(isize, ConcealRecord)> = match active_concealed_windows().try_lock() {
        Ok(guard) => guard.iter().map(|(&k, &v)| (k, v)).collect(),
        Err(std::sync::TryLockError::Poisoned(e)) => {
            e.into_inner().iter().map(|(&k, &v)| (k, v)).collect()
        }
        Err(std::sync::TryLockError::WouldBlock) => return,
    };
    let mut restored_keys = Vec::new();
    for (raw, rec) in entries {
        if restore_conceal_attributes(HWND(raw as *mut c_void), rec, true) {
            restored_keys.push(raw);
        }
    }
    if !restored_keys.is_empty() {
        if let Ok(mut map) = active_concealed_windows().try_lock() {
            for raw in restored_keys {
                map.remove(&raw);
            }
        }
    }
}

/// Bulletproof RAII concealment guard for Tier 1 animations.
///
/// Temporarily disables DWM transitions (via refcounted [`TransitionGuard`]) and
/// conceals `hwnd` via `WS_EX_LAYERED` + `LWA_ALPHA = 0` so the app can reflow
/// invisibly during the ~120ms travel.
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

        // SAFETY: Validated `hwnd` is checked with `IsWindow`; all Win32 style
        // and layered attribute calls are verified and rolled back via `guard.restore()`.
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

            // Register recovery record BEFORE mutating opacity so even a sudden
            // shutdown/panic mid-engage knows how to restore `hwnd`.
            lock_or_recover(active_concealed_windows()).insert(
                hwnd.0 as isize,
                ConcealRecord {
                    had_layered,
                    original_layered,
                },
            );

            if !had_layered {
                let new_ex_style = original_ex_style | (WS_EX_LAYERED.0 as isize);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex_style);
                // Verify the style bit actually took effect (e.g. UIPI/elevated target rejects it).
                let actual = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                if (actual as u32 & WS_EX_LAYERED.0) == 0 {
                    // Style was never applied — remove our recovery record cleanly
                    // without calling `SetLayeredWindowAttributes` on a non-layered window.
                    lock_or_recover(active_concealed_windows()).remove(&(hwnd.0 as isize));
                    guard.restored = true;
                    guard.transition_guard.take();
                    return Err(());
                }
            }

            if SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA).is_err() {
                guard.restore();
                return Err(());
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
    /// and release our DWM transition suppression reference. Retains the global
    /// recovery record if restoration fails while the window is still alive.
    pub fn restore(&mut self) {
        if self.restored {
            return;
        }

        let ok = restore_conceal_attributes(
            self.hwnd,
            ConcealRecord {
                had_layered: self.had_layered,
                original_layered: self.original_layered,
            },
            false,
        );

        if ok {
            self.restored = true;
            lock_or_recover(active_concealed_windows()).remove(&(self.hwnd.0 as isize));
        }

        self.transition_guard.take();
    }
}

/// Non-blockingly drains any pending Win32 messages on the animation worker
/// thread so our overlay window never stalls desktop broadcasts (`WM_SETTINGCHANGE`,
/// `WM_THEMECHANGED`, `WM_DISPLAYCHANGE`), preserving `WM_QUIT` if encountered.
fn drain_thread_messages() {
    let mut msg = MSG::default();
    // SAFETY: Standard non-blocking thread message drain with stack `MSG`.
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

/// Returns `true` if `outer` completely contains `inner` on both axes.
#[inline]
pub(crate) fn rect_contains(outer: Rect, inner: Rect) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.right() <= outer.right()
        && inner.bottom() <= outer.bottom()
}

/// Effective physical corner radius of `hwnd`, returning `0` when maximized.
fn effective_corner_radius(hwnd: HWND) -> i32 {
    if is_maximized(hwnd) {
        0
    } else {
        corner_radius_for_window(hwnd)
    }
}

/// Linearly interpolate corner radius across `[0.0, 1.0]`.
#[inline]
fn lerp_corner_radius(start: i32, end: i32, t: f64) -> i32 {
    if start == end {
        return start;
    }
    let u = t.clamp(0.0, 1.0);
    (start as f64 + (end - start) as f64 * u).round() as i32
}

/// Returns `true` when a newly captured `after` snapshot reflects the resized
/// target window rather than a stale pre-move frame.
///
/// Accepts captures matching either `path_end` or the window's live `drawn` size
/// (so maximized windows or line-height-rounded apps that differ slightly from
/// `path_end` still get their real 1:1 `after` layer).
#[inline]
pub(crate) fn is_valid_after_capture(
    captured: Rect,
    before: Rect,
    drawn: Rect,
    path_end: Rect,
    tol: i32,
) -> bool {
    if same_size(captured, path_end, tol) {
        return true;
    }
    let expects_resize = !same_size(before, path_end, tol);
    same_size(captured, drawn, tol) && (!expects_resize || !same_size(captured, before, tol))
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
        *lock_or_recover(&self.current_outline) = rect;
    }

    pub fn get_outline(&self) -> Rect {
        *lock_or_recover(&self.current_outline)
    }
}

/// Attempts a single responsive capture of `hwnd` using reusable `scratch`,
/// returning it only if it reflects the resized target frame rather than stale content.
#[allow(clippy::too_many_arguments)]
fn try_capture_after(
    hwnd: HWND,
    preserve_alpha: bool,
    before_bounds: Rect,
    drawn: Rect,
    path_end: Rect,
    size_tol: i32,
    scratch: &mut CaptureScratch,
) -> Option<Snapshot> {
    if !is_window_responsive(hwnd) {
        return None;
    }
    let snap = capture_window_with_scratch(hwnd, preserve_alpha, scratch)?;
    if is_valid_after_capture(snap.bounds, before_bounds, drawn, path_end, size_tol) {
        Some(snap)
    } else {
        None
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

    if cancel_state.is_cancelled() {
        return SnapOutcome {
            tier: AnimationTier::Instant,
            cancelled: true,
            final_outline: from,
            frames: 0,
            duration_ms: 0,
        };
    }

    // 1. Check instant-skip conditions (OS setting, config, zero travel, invalid handle).
    if config.base_duration_ms <= 0.0
        || same_frame(from, to, 0)
        || hwnd.is_invalid()
        || !os_animations_enabled()
    {
        tracer.trace_with("animate", || {
            json!({
                "app": app_name,
                "hwnd": hwnd.0 as isize,
                "from": from,
                "to": to,
                "duration_ms": 0,
                "tier": AnimationTier::Instant.as_str(),
            })
        });
        apply(to);
        cancel_state.set_outline(to);
        tracer.trace_with("animate_end", || {
            json!({
                "app": app_name,
                "hwnd": hwnd.0 as isize,
                "tier": AnimationTier::Instant.as_str(),
                "duration_ms": 0,
            })
        });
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
    if cancel_state.is_cancelled() {
        return SnapOutcome {
            tier: AnimationTier::Instant,
            cancelled: true,
            final_outline: cancel_state.get_outline(),
            frames: 0,
            duration_ms: 0,
        };
    }
    let before = if is_window_responsive(hwnd) {
        capture_window(hwnd)
    } else {
        None
    };
    // Re-check cancellation immediately after the potentially slow `PrintWindow`
    // call so a delayed worker NEVER places or conceals a window after the caller
    // moved on (e.g. user started dragging or issued a newer snap).
    if cancel_state.is_cancelled() {
        return SnapOutcome {
            tier: AnimationTier::Instant,
            cancelled: true,
            final_outline: cancel_state.get_outline(),
            frames: 0,
            duration_ms: 0,
        };
    }
    let Some(before) = before else {
        tracer.trace_with("animate", || {
            json!({
                "app": app_name,
                "hwnd": hwnd.0 as isize,
                "from": from,
                "to": to,
                "duration_ms": 0,
                "tier": AnimationTier::Instant.as_str(),
                "reason": "capture_unavailable",
            })
        });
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
        if cancel_state.is_cancelled() {
            return SnapOutcome {
                tier: AnimationTier::Instant,
                cancelled: true,
                final_outline: cancel_state.get_outline(),
                frames: 0,
                duration_ms: 0,
            };
        }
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
    // Pre-sample theme backdrop colors once for the entire animation.
    overlay.cache_backdrop_for(&before);

    let start_corner_radius = effective_corner_radius(hwnd);
    let anchor = content_anchor(from, to);
    let path = EasedPath::new(from, to, duration_ms as f64);

    // Show the initial 1:1 "before" frame at `from` AND wait one DwmFlush beat so
    // DWM visibly composites the overlay on top of the window BEFORE concealing
    // or moving it (zero 1-frame flash).
    overlay.render_frame(&FrameLayers {
        outline: from,
        anchor,
        growing: path.growing(),
        before: &before,
        after: None,
        after_target: None,
        fade: None,
        global_alpha: 255,
        corner_radius: start_corner_radius,
    });
    let mut pacer = VsyncPacer::new();
    pacer.wait();

    if cancel_state.is_cancelled() {
        overlay.hide();
        return SnapOutcome {
            tier: AnimationTier::Instant,
            cancelled: true,
            final_outline: cancel_state.get_outline(),
            frames: 0,
            duration_ms: 0,
        };
    }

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
                start_corner_radius,
                &before,
                overlay,
                conceal,
                pacer,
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
        start_corner_radius,
        &before,
        overlay,
        pacer,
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
    start_corner_radius: i32,
    before: &Snapshot,
    mut overlay: OverlayWindow,
    mut conceal: ConcealGuard,
    mut pacer: VsyncPacer,
    cancel_state: &CancelState,
    follow_ups: &Arc<Mutex<FollowUpStore>>,
    tracer: &Tracer,
    apply: F,
) -> SnapOutcome
where
    F: FnOnce(Rect),
{
    // Key by window class / app name (bounded 256-entry LRU in FollowUpStore)
    // so learned timings transfer across windows of the same app and never leak
    // unbounded per-HWND entries over multi-day daemon uptime.
    let follow_key = if app_name.is_empty() {
        "unknown"
    } else {
        app_name
    };
    let learned_follow_up = lock_or_recover(follow_ups).learned(follow_key);

    let mut path = EasedPath::new(from, to, duration_ms as f64);
    let anchor = content_anchor(from, to);
    let mut handover = Handover::new(duration_ms as f64, learned_follow_up);

    tracer.trace_with("animate", || {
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
        })
    });

    if cancel_state.is_cancelled() {
        conceal.restore();
        overlay.hide();
        return SnapOutcome {
            tier: AnimationTier::Tier1,
            cancelled: true,
            final_outline: cancel_state.get_outline(),
            frames: 0,
            duration_ms,
        };
    }

    // Ask the target app ONCE for its final size right at the beginning so it
    // reflows in parallel with the ~120ms glide, then re-assert topmost Z-order
    // on the overlay (ShowWindow/SetWindowPos can raise the target window).
    apply(to);
    overlay.ensure_topmost();

    let end_corner_radius = effective_corner_radius(hwnd);
    let start_size = before.bounds;
    let mut last_drawn = visible_frame_rect(hwnd).unwrap_or(start_size);
    let mut last_damage_us = tracer.now_us();
    let mut draws_us: Vec<i64> = Vec::with_capacity(64);
    let mut after_snap: Option<Snapshot> = None;
    let mut capture_scratch = CaptureScratch::default();
    let mut early_capture_attempted = false;
    let mut early_retry_attempted = false;
    let mut handover_capture_attempted = false;
    let mut retry_capture_attempted = false;
    let mut handover_capture_ms: Option<f64> = None;
    let mut reflow_floor_crossed = false;

    let reflow_floor_ms = (duration_ms as f64 * 0.20).clamp(16.0, 24.0);

    let motion_timer = Timer::start();
    let mut prev_frame_us = tracer.now_us();
    let mut frames: u32 = 0;
    let size_tol = DEFAULT_TOLERANCE.max(2 * visible_frame_border_thickness(hwnd));

    loop {
        pacer.wait();
        drain_thread_messages();

        if cancel_state.is_cancelled() {
            let outline = cancel_state.get_outline();
            conceal.restore();
            overlay.hide();
            tracer.trace_with("cancel", || {
                json!({
                    "app": app_name,
                    "hwnd": hwnd.0 as isize,
                    "tier": AnimationTier::Tier1.as_str(),
                    "outline": outline,
                    "elapsed_ms": motion_timer.elapsed_ms(),
                })
            });
            return SnapOutcome {
                tier: AnimationTier::Tier1,
                cancelled: true,
                final_outline: outline,
                frames,
                duration_ms,
            };
        }

        // SAFETY: `IsWindow` safely checks whether the target window is still alive.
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
                    tracer.trace_with("reaim", || {
                        json!({
                            "app": app_name,
                            "hwnd": hwnd.0 as isize,
                            "elapsed_ms": elapsed,
                            "from": was,
                            "to": g,
                        })
                    });
                }
            }
        }

        let outline = path.at(elapsed);
        cancel_state.set_outline(outline);

        let rect_sized = same_size(drawn, path.end, size_tol);
        if rect_sized && !reflow_floor_crossed && elapsed >= reflow_floor_ms {
            reflow_floor_crossed = true;
            last_damage_us = now_us;
        }
        let sized = rect_sized && reflow_floor_crossed;

        let fade = handover.update(HandoverInput {
            elapsed,
            now_us,
            sized,
            last_damage_us,
        });

        // Stage 1 (growing moves only): capture `after_snap` early (~16 ms, with a
        // 28 ms retry if the app hadn't resized yet) so the real 1:1 reflowed window
        // sits underneath the fading `before` cover.
        let want_early_capture = path.growing()
            && ((!early_capture_attempted
                && elapsed >= TIER1_GROWING_EARLY_CAPTURE_MS
                && elapsed < path.duration - 24.0)
                || (after_snap.is_none()
                    && !early_retry_attempted
                    && elapsed >= TIER1_GROWING_RETRY_CAPTURE_MS
                    && elapsed < path.duration - 20.0));
        if want_early_capture {
            if !early_capture_attempted {
                early_capture_attempted = true;
            } else {
                early_retry_attempted = true;
            }
            if let Some(snap) = try_capture_after(
                hwnd,
                conceal.had_layered(),
                before.bounds,
                drawn,
                path.end,
                size_tol,
                &mut capture_scratch,
            ) {
                after_snap = Some(snap);
            }
        }

        // Stage 2 (handover): capture (or refresh once for growing moves so slower
        // Chromium/Electron reflows are crisp before crossfading out `before`).
        let want_handover_capture = fade.is_some()
            && elapsed < path.duration - 16.0
            && (!handover_capture_attempted
                || (after_snap.is_none()
                    && !retry_capture_attempted
                    && handover_capture_ms.is_some_and(|t0| elapsed - t0 >= 24.0)));
        if want_handover_capture {
            if !handover_capture_attempted {
                handover_capture_attempted = true;
                handover_capture_ms = Some(elapsed);
            } else {
                retry_capture_attempted = true;
            }
            if let Some(snap) = try_capture_after(
                hwnd,
                conceal.had_layered(),
                before.bounds,
                drawn,
                path.end,
                size_tol,
                &mut capture_scratch,
            ) {
                after_snap = Some(snap);
            }
        }

        let corner_radius = lerp_corner_radius(
            start_corner_radius,
            end_corner_radius,
            elapsed / path.duration,
        );

        overlay.render_frame(&FrameLayers {
            outline,
            anchor,
            growing: path.growing(),
            before,
            after: after_snap.as_ref(),
            after_target: Some(path.end),
            fade,
            global_alpha: 255,
            corner_radius,
        });

        let cost_us = handler_timer.elapsed_us();
        frames += 1;

        tracer.frame_with(|| {
            json!({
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
                "has_after": after_snap.is_some(),
            })
        });

        if elapsed >= path.duration {
            break;
        }
    }

    // Record learned follow-up timing if observed.
    if let Some(sized_at) = handover.sized_at {
        if let Some(delay) = follow_up_delay(sized_at, &draws_us, true) {
            let learned = lock_or_recover(follow_ups).record(follow_key, delay);
            tracer.trace_with("follow_up", || {
                json!({
                    "app": app_name,
                    "hwnd": hwnd.0 as isize,
                    "delay_ms": delay,
                    "learned_ms": learned,
                })
            });
        }
    }

    let final_elapsed = motion_timer.elapsed_ms();
    if after_snap.is_some() {
        overlay.render_frame(&FrameLayers {
            outline: path.end,
            anchor,
            growing: path.growing(),
            before,
            after: after_snap.as_ref(),
            after_target: Some(path.end),
            fade: Some(1.0),
            global_alpha: 255,
            corner_radius: end_corner_radius,
        });
        pacer.wait();
        conceal.restore();
        overlay.hide();
    } else {
        overlay.render_frame(&FrameLayers {
            outline: path.end,
            anchor,
            growing: path.growing(),
            before,
            after: None,
            after_target: None,
            fade: None,
            global_alpha: 255,
            corner_radius: end_corner_radius,
        });
        conceal.restore();
        overlay.ensure_topmost();

        let fade_ms = handover
            .remaining(final_elapsed)
            .clamp(TIER1_TRAILING_FADE_MIN_MS, MAX_TRAILING_FADE_MS);
        fade_out_overlay(&mut overlay, fade_ms, cancel_state, &mut pacer);
        overlay.hide();
    }

    let final_outline = path.end;
    cancel_state.set_outline(final_outline);

    tracer.trace_with("animate_end", || {
        json!({
            "app": app_name,
            "hwnd": hwnd.0 as isize,
            "tier": AnimationTier::Tier1.as_str(),
            "duration_ms": motion_timer.elapsed_ms().round(),
            "frames": frames,
        })
    });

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
#[allow(clippy::too_many_arguments)]
fn run_tier2<F>(
    hwnd: HWND,
    from: Rect,
    to: Rect,
    app_name: &str,
    duration_ms: u32,
    start_corner_radius: i32,
    before: &Snapshot,
    mut overlay: OverlayWindow,
    mut pacer: VsyncPacer,
    cancel_state: &CancelState,
    tracer: &Tracer,
    apply: F,
) -> SnapOutcome
where
    F: FnOnce(Rect),
{
    let path = EasedPath::new(from, to, duration_ms as f64);
    let anchor = content_anchor(from, to);
    let eager_shrink = !path.growing() && rect_contains(from, to);

    tracer.trace_with("animate", || {
        json!({
            "app": app_name,
            "hwnd": hwnd.0 as isize,
            "from": from,
            "to": to,
            "duration": duration_ms,
            "duration_ms": duration_ms,
            "growing": path.growing(),
            "eager_shrink": eager_shrink,
            "tier": AnimationTier::Tier2.as_str(),
        })
    });

    let mut apply_opt = Some(apply);
    let end_corner_radius = if eager_shrink {
        if cancel_state.is_cancelled() {
            overlay.hide();
            return SnapOutcome {
                tier: AnimationTier::Tier2,
                cancelled: true,
                final_outline: cancel_state.get_outline(),
                frames: 0,
                duration_ms,
            };
        }
        if let Some(f) = apply_opt.take() {
            f(to);
        }
        overlay.ensure_topmost();
        effective_corner_radius(hwnd)
    } else {
        start_corner_radius
    };

    let size_tol = DEFAULT_TOLERANCE.max(2 * visible_frame_border_thickness(hwnd));
    let mut after_snap: Option<Snapshot> = None;
    let mut after_capture_attempted = false;
    let handover_start_ms = (duration_ms as f64 * 0.38).clamp(32.0, 48.0);
    let handover_fade_ms = (duration_ms as f64 * 0.90 - handover_start_ms).max(MIN_FADE_MS);

    let motion_timer = Timer::start();
    let mut prev_frame_us = tracer.now_us();
    let mut frames: u32 = 0;

    loop {
        pacer.wait();
        drain_thread_messages();

        if cancel_state.is_cancelled() {
            let outline = cancel_state.get_outline();
            overlay.hide();
            tracer.trace_with("cancel", || {
                json!({
                    "app": app_name,
                    "hwnd": hwnd.0 as isize,
                    "tier": AnimationTier::Tier2.as_str(),
                    "outline": outline,
                    "elapsed_ms": motion_timer.elapsed_ms(),
                })
            });
            return SnapOutcome {
                tier: AnimationTier::Tier2,
                cancelled: true,
                final_outline: outline,
                frames,
                duration_ms,
            };
        }

        // SAFETY: `IsWindow` safely checks whether the target window is still alive.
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

        let fade = if eager_shrink && elapsed >= handover_start_ms {
            if !after_capture_attempted && elapsed < path.duration - 16.0 {
                after_capture_attempted = true;
                if is_window_responsive(hwnd) {
                    if let Some(snap) = capture_window(hwnd) {
                        if same_size(snap.bounds, path.end, size_tol) {
                            after_snap = Some(snap);
                        }
                    }
                }
            }
            if after_snap.is_some() {
                Some(((elapsed - handover_start_ms) / handover_fade_ms).clamp(0.0, 1.0))
            } else {
                None
            }
        } else {
            None
        };

        let corner_radius = lerp_corner_radius(
            start_corner_radius,
            end_corner_radius,
            elapsed / path.duration,
        );

        overlay.render_frame(&FrameLayers {
            outline,
            anchor,
            growing: path.growing(),
            before,
            after: after_snap.as_ref(),
            after_target: Some(path.end),
            fade,
            global_alpha: 255,
            corner_radius,
        });

        let cost_us = handler_timer.elapsed_us();
        frames += 1;

        tracer.frame_with(|| {
            json!({
                "hwnd": hwnd.0 as isize,
                "tier": AnimationTier::Tier2.as_str(),
                "elapsed_ms": elapsed,
                "frame_gap_us": frame_gap_us,
                "cost_us": cost_us,
                "outline": outline,
                "curve": outline,
                "end": path.end,
                "growing": path.growing(),
                "has_after": after_snap.is_some(),
            })
        });

        if elapsed >= path.duration {
            break;
        }
    }

    if eager_shrink && after_snap.is_some() {
        overlay.render_frame(&FrameLayers {
            outline: to,
            anchor,
            growing: false,
            before,
            after: after_snap.as_ref(),
            after_target: Some(to),
            fade: Some(1.0),
            global_alpha: 255,
            corner_radius: end_corner_radius,
        });
        pacer.wait();
        overlay.hide();
    } else if cancel_state.is_cancelled() {
        overlay.hide();
        return SnapOutcome {
            tier: AnimationTier::Tier2,
            cancelled: true,
            final_outline: cancel_state.get_outline(),
            frames,
            duration_ms,
        };
    } else {
        if let Some(f) = apply_opt.take() {
            f(to);
        }
        overlay.ensure_topmost();

        let settle_timer = Timer::start();
        while !cancel_state.is_cancelled() && settle_timer.elapsed_ms() < TIER2_LANDING_SETTLE_MS {
            pacer.wait();
            drain_thread_messages();
        }

        if !cancel_state.is_cancelled() {
            fade_out_overlay(
                &mut overlay,
                TIER2_LANDING_FADE_MS.max(MIN_FADE_MS),
                cancel_state,
                &mut pacer,
            );
        }
        overlay.hide();
    }

    cancel_state.set_outline(to);

    tracer.trace_with("animate_end", || {
        json!({
            "app": app_name,
            "hwnd": hwnd.0 as isize,
            "tier": AnimationTier::Tier2.as_str(),
            "duration_ms": motion_timer.elapsed_ms().round(),
            "frames": frames,
        })
    });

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
    fn is_valid_after_capture_accepts_drawn_size_for_rounded_or_clamped_apps() {
        let before = Rect::new(0, 0, 960, 516);
        let path_end = Rect::new(0, 0, 960, 1032);
        // Line-height rounded console/editor settles 10px shorter than path_end:
        let drawn = Rect::new(0, 0, 960, 1022);
        assert!(is_valid_after_capture(drawn, before, drawn, path_end, 4));
        // Stale capture still at `before` size must be rejected when resize is expected:
        assert!(!is_valid_after_capture(before, before, before, path_end, 4));
        // Lateral same-size move accepts same-size capture:
        let lateral_end = Rect::new(960, 0, 960, 516);
        assert!(is_valid_after_capture(
            lateral_end,
            before,
            lateral_end,
            lateral_end,
            4
        ));
    }

    #[test]
    fn rect_contains_identifies_contained_shrinks_only() {
        let full = Rect::new(0, 0, 1920, 1032);
        let left_half = Rect::new(0, 0, 960, 1032);
        let right_half = Rect::new(960, 0, 960, 1032);
        let top_left = Rect::new(0, 0, 960, 516);
        assert!(rect_contains(full, left_half));
        assert!(rect_contains(full, top_left));
        assert!(rect_contains(left_half, top_left));
        assert!(!rect_contains(left_half, right_half));
        assert!(!rect_contains(left_half, full));
    }

    #[test]
    fn lerp_corner_radius_interpolates_and_clamps() {
        assert_eq!(lerp_corner_radius(8, 0, 0.0), 8);
        assert_eq!(lerp_corner_radius(8, 0, 0.5), 4);
        assert_eq!(lerp_corner_radius(8, 0, 1.0), 0);
        assert_eq!(lerp_corner_radius(8, 0, 2.0), 0);
        assert_eq!(lerp_corner_radius(0, 8, -1.0), 0);
    }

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
                // SAFETY: Destroys the test window created on this thread.
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }

        // SAFETY: Creates a hidden off-screen STATIC test window owned by this thread.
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

        // SAFETY: Read-only ex-style query on our live test window.
        let orig_ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
        assert_eq!((orig_ex as u32) & WS_EX_LAYERED.0, 0);

        // 1. Panic unwind while ConcealGuard is active MUST restore exact original GWL_EXSTYLE.
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ConcealGuard::engage(hwnd).expect("engage tier1 conceal");
            // SAFETY: Inspecting styles on our live test window.
            let during_ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
            assert_ne!((during_ex as u32) & WS_EX_LAYERED.0, 0);
            let mut alpha = 255u8;
            // SAFETY: Reading layered attributes on our live test window.
            unsafe {
                GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), None).unwrap();
            }
            assert_eq!(alpha, 0);
            panic!("simulated mid-animation panic");
        }));
        assert!(res.is_err());
        // SAFETY: Inspecting restored ex-style on our live test window.
        let after_panic_ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
        assert_eq!(after_panic_ex, orig_ex);

        // 2. Unrelated ex-style bit added while concealed MUST be preserved on restore.
        {
            use windows::Win32::UI::WindowsAndMessaging::WS_EX_NOACTIVATE;
            let _guard = ConcealGuard::engage(hwnd).expect("engage conceal for exstyle test");
            // SAFETY: Modifying ex-style on our live test window.
            let mid = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
            // SAFETY: Setting an extra style bit on our live test window.
            unsafe {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, mid | WS_EX_NOACTIVATE.0 as isize);
            }
        }
        // SAFETY: Inspecting restored ex-style on our live test window.
        let after_extra_ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
        assert_eq!((after_extra_ex as u32) & WS_EX_LAYERED.0, 0);
        assert_ne!(
            (after_extra_ex as u32) & windows::Win32::UI::WindowsAndMessaging::WS_EX_NOACTIVATE.0,
            0,
            "unrelated GWL_EXSTYLE bits changed during concealment must be preserved"
        );
        // SAFETY: Resetting ex-style on our live test window.
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, orig_ex);
        }

        // 3. Already-layered window with custom alpha=180 MUST restore exact alpha=180.
        // SAFETY: Configuring layered attributes on our live test window.
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, orig_ex | WS_EX_LAYERED.0 as isize);
            SetLayeredWindowAttributes(hwnd, COLORREF(0), 180, LWA_ALPHA).unwrap();
        }
        {
            let _guard = ConcealGuard::engage(hwnd).expect("engage on pre-layered window");
            let mut alpha = 255u8;
            // SAFETY: Reading layered attributes on our live test window.
            unsafe {
                GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), None).unwrap();
            }
            assert_eq!(alpha, 0);
        }
        let mut restored_alpha = 0u8;
        // SAFETY: Reading restored layered attributes on our live test window.
        unsafe {
            GetLayeredWindowAttributes(hwnd, None, Some(&mut restored_alpha), None).unwrap();
        }
        assert_eq!(restored_alpha, 180);
    }

    #[test]
    fn cancelled_reveal_never_invokes_apply() {
        let cancel_state = CancelState {
            cancel: Arc::new(AtomicBool::new(true)),
            current_outline: Arc::new(Mutex::new(Rect::new(10, 20, 400, 300))),
        };
        let follow_ups = Arc::new(Mutex::new(FollowUpStore::new()));
        let tracer = Tracer::disabled();
        let mut called = false;
        let outcome = run_reveal(
            HWND::default(),
            Rect::new(10, 20, 400, 300),
            Rect::new(0, 0, 960, 1040),
            "test.exe",
            AnimationConfig::default(),
            &cancel_state,
            &follow_ups,
            &tracer,
            |_| {
                called = true;
            },
        );
        assert!(outcome.cancelled);
        assert!(!called);
    }
}

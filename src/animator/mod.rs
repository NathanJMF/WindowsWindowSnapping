//! Update-safe custom snap animation engine for Windows.
//!
//! Ports the visual feel of UbuntuWindowSnapping's `reveal.js` using exclusively
//! documented Win32/DWM APIs (`PrintWindow`, `DWMWA_EXTENDED_FRAME_BOUNDS`,
//! `UpdateLayeredWindowIndirect`, `DwmFlush`, `DwmRegisterThumbnail`,
//! `SetLayeredWindowAttributes`, `SPI_GETCLIENTAREAANIMATION`):
//!
//! - Asks the target app **once** for its final size (never per-frame `SetWindowPos`).
//! - Paces motion along `core::geometry::EasedPath` synced to `DwmFlush()`.
//! - Supports clean mid-snap interruption via [`Animator::cancel_for`], returning
//!   the current on-screen outline `Rect` after guaranteeing all RAII cleanup
//!   guards (`ConcealGuard`, `OverlayWindow`, `DwmThumbnailHost`) have dropped.
//! - Respects Windows' `SPI_GETCLIENTAREAANIMATION` accessibility setting.
//! - Provides Tier 1 (eager commit + live reveal) with automatic Tier 2
//!   (zero-mutation fallback) and Instant fallback.

pub mod capture;
pub mod overlay;
pub mod reveal;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;

use crate::core::follow_up::FollowUpStore;
use crate::core::geometry::Rect;
use crate::core::trace::Tracer;

pub use capture::{capture_window, is_tier1_compatible, is_window_protected, visible_frame_rect, Snapshot};
pub use overlay::{corner_radius_for_window, DwmThumbnailHost, FrameLayers, OverlayWindow};
pub use reveal::{
    os_animations_enabled, AnimationConfig, AnimationTier, SnapOutcome, DEFAULT_BASE_DURATION_MS,
};

use reveal::{run_reveal, CancelState};

/// Internal tracking record for a single in-flight window animation.
struct ActiveEntry {
    id: u64,
    cancel: Arc<AtomicBool>,
    current_outline: Arc<Mutex<Rect>>,
    done: Arc<(Mutex<bool>, Condvar)>,
    worker_thread_id: Arc<Mutex<Option<ThreadId>>>,
    join_handle: Option<JoinHandle<SnapOutcome>>,
}

/// RAII guard that always unregisters an animation from `Animator::active` and
/// notifies waiters in `cancel_for` — even on panic unwind.
struct ActiveSlotGuard {
    active: Arc<Mutex<HashMap<isize, ActiveEntry>>>,
    hwnd_key: isize,
    id: u64,
    done: Arc<(Mutex<bool>, Condvar)>,
}

impl Drop for ActiveSlotGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.done;
        if let Ok(mut map) = self.active.lock() {
            if map.get(&self.hwnd_key).is_some_and(|e| e.id == self.id) {
                map.remove(&self.hwnd_key);
            }
            if let Ok(mut finished) = lock.lock() {
                *finished = true;
            }
        } else if let Ok(mut finished) = lock.lock() {
            *finished = true;
        }
        cvar.notify_all();
    }
}

/// High-level thread-safe facade managing active window snap animations.
///
/// Dropping `Animator` cleanly cancels and joins all active animation threads so
/// no window can ever be left concealed or covered by an orphaned overlay.
pub struct Animator {
    config: Mutex<AnimationConfig>,
    tracer: Arc<Tracer>,
    follow_ups: Arc<Mutex<FollowUpStore>>,
    active: Arc<Mutex<HashMap<isize, ActiveEntry>>>,
    next_id: AtomicU64,
}

impl Animator {
    /// Create a new `Animator` with the given configuration and structured tracer.
    pub fn new(config: AnimationConfig, tracer: Arc<Tracer>) -> Self {
        Self {
            config: Mutex::new(config),
            tracer,
            follow_ups: Arc::new(Mutex::new(FollowUpStore::new())),
            active: Arc::new(Mutex::new(HashMap::new())),
            next_id: AtomicU64::new(1),
        }
    }

    /// Create an `Animator` with default settings (120 ms base, Tier 1 enabled).
    pub fn with_default_config(tracer: Arc<Tracer>) -> Self {
        Self::new(AnimationConfig::default(), tracer)
    }

    /// Read the current animation configuration.
    pub fn config(&self) -> AnimationConfig {
        self.config.lock().map(|g| *g).unwrap_or_default()
    }

    /// Update the animation configuration for subsequent snaps.
    pub fn set_config(&self, config: AnimationConfig) {
        if let Ok(mut guard) = self.config.lock() {
            *guard = config;
        }
    }

    /// Returns `true` if `hwnd` currently has an in-flight snap animation.
    pub fn is_animating(&self, hwnd: HWND) -> bool {
        let key = hwnd.0 as isize;
        self.active
            .lock()
            .map(|map| map.contains_key(&key))
            .unwrap_or(false)
    }

    /// Cancel any running animation for `hwnd` and wait until its RAII cleanup
    /// (`ConcealGuard`, `OverlayWindow`, `DwmThumbnailHost`) has completed.
    ///
    /// Returns `Some(current_outline)` if an animation was active so the caller
    /// can start the next snap seamlessly from where the window visually is.
    pub fn cancel_for(&self, hwnd: HWND) -> Option<Rect> {
        let key = hwnd.0 as isize;
        let entry = self.active.lock().ok()?.remove(&key)?;
        Some(cancel_and_wait_entry(entry))
    }

    /// Cancel and cleanly join every running snap animation.
    pub fn cancel_all(&self) {
        let entries: Vec<ActiveEntry> = match self.active.lock() {
            Ok(mut map) => map.drain().map(|(_, v)| v).collect(),
            Err(_) => return,
        };
        for entry in entries {
            let _ = cancel_and_wait_entry(entry);
        }
    }

    /// Cancel every running snap animation and wait up to `timeout` total for
    /// workers to finish RAII cleanup. If a worker is blocked on a hung target
    /// window beyond `timeout`, detaches it so daemon shutdown and Windows
    /// settings restoration are never prevented.
    pub fn cancel_all_with_timeout(&self, timeout: Duration) {
        let mut entries: Vec<ActiveEntry> = match self.active.lock() {
            Ok(mut map) => map.drain().map(|(_, v)| v).collect(),
            Err(_) => return,
        };
        for entry in &entries {
            entry.cancel.store(true, Ordering::SeqCst);
        }
        let deadline = Instant::now() + timeout;
        let current_tid = thread::current().id();
        for entry in &mut entries {
            let is_same_thread = entry
                .worker_thread_id
                .lock()
                .ok()
                .and_then(|g| *g)
                .is_some_and(|tid| tid == current_tid);
            if is_same_thread {
                continue;
            }
            let (lock, cvar) = &*entry.done;
            let finished_in_time = if let Ok(mut finished) = lock.lock() {
                loop {
                    if *finished {
                        break true;
                    }
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        break false;
                    };
                    match cvar.wait_timeout(finished, rem) {
                        Ok((g, wait_res)) => {
                            finished = g;
                            if wait_res.timed_out() {
                                break *finished;
                            }
                        }
                        Err(_) => break false,
                    }
                }
            } else {
                false
            };
            if finished_in_time {
                if let Some(handle) = entry.join_handle.take() {
                    let _ = handle.join();
                }
            }
        }
        // If any worker timed out while holding ConcealGuard, immediately restore
        // opacity/ex-style on all still-concealed windows so shutdown never leaves
        // a target window transparent.
        reveal::restore_all_concealed_windows();
    }

    /// Start a non-blocking snap animation for `hwnd` from `from` to `to` on a
    /// dedicated worker thread, calling `apply(to)` at most once.
    ///
    /// If an animation is already running for `hwnd`, it is cleanly cancelled
    /// and joined first so two animations never race on the same window.
    /// Call [`Animator::cancel_for`] beforehand to obtain the interrupted on-screen
    /// outline rect and pass it as `from`.
    pub fn animate_snap<F>(
        &self,
        hwnd: HWND,
        from: Rect,
        to: Rect,
        app_name: impl Into<String>,
        apply: F,
    ) where
        F: FnOnce(Rect) + Send + 'static,
    {
        // Ensure no previous animation is still holding ConcealGuard on `hwnd`.
        let _ = self.cancel_for(hwnd);

        let hwnd_raw = hwnd.0 as isize;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        let current_outline = Arc::new(Mutex::new(from));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_thread_id = Arc::new(Mutex::new(None));

        let config = self.config();
        let tracer = Arc::clone(&self.tracer);
        let follow_ups = Arc::clone(&self.follow_ups);
        let active_map = Arc::clone(&self.active);
        let app = app_name.into();
        let app_for_thread = app.clone();
        let apply_slot = Arc::new(Mutex::new(Some(apply)));
        let apply_for_thread = Arc::clone(&apply_slot);

        let thread_cancel = Arc::clone(&cancel);
        let thread_outline = Arc::clone(&current_outline);
        let thread_done = Arc::clone(&done);
        let thread_tid = Arc::clone(&worker_thread_id);

        let spawned = thread::Builder::new()
            .name(format!("wws-anim-{id}"))
            .spawn(move || {
                if let Ok(mut tid) = thread_tid.lock() {
                    *tid = Some(thread::current().id());
                }
                let _slot_guard = ActiveSlotGuard {
                    active: active_map,
                    hwnd_key: hwnd_raw,
                    id,
                    done: thread_done,
                };
                let cancel_state = CancelState {
                    cancel: thread_cancel,
                    current_outline: thread_outline,
                };
                let target = HWND(hwnd_raw as *mut std::ffi::c_void);
                let apply_fn = apply_for_thread.lock().ok().and_then(|mut g| g.take());
                run_reveal(
                    target,
                    from,
                    to,
                    &app_for_thread,
                    config,
                    &cancel_state,
                    &follow_ups,
                    &tracer,
                    move |rect| {
                        if let Some(f) = apply_fn {
                            f(rect);
                        }
                    },
                )
            });

        match spawned {
            Ok(handle) => {
                if let Ok(mut map) = self.active.lock() {
                    // If the animation already finished before we locked, don't re-insert.
                    let already_done = done.0.lock().map(|g| *g).unwrap_or(false);
                    if !already_done {
                        map.insert(
                            hwnd_raw,
                            ActiveEntry {
                                id,
                                cancel,
                                current_outline,
                                done,
                                worker_thread_id,
                                join_handle: Some(handle),
                            },
                        );
                    }
                }
            }
            Err(_) => {
                // Thread spawn failed (extremely rare): still execute `apply` synchronously
                // via blocking fallback so the snap is never dropped.
                let cancel_state = CancelState {
                    cancel,
                    current_outline,
                };
                let apply_fn = apply_slot.lock().ok().and_then(|mut g| g.take());
                let _ = run_reveal(
                    hwnd,
                    from,
                    to,
                    &app,
                    AnimationConfig {
                        base_duration_ms: 0.0,
                        ..config
                    },
                    &cancel_state,
                    &self.follow_ups,
                    &self.tracer,
                    move |rect| {
                        if let Some(f) = apply_fn {
                            f(rect);
                        }
                    },
                );
            }
        }
    }

    /// Run a snap animation synchronously on the current thread (still cleanly
    /// cancellable from another thread via [`Animator::cancel_for`]).
    pub fn animate_snap_blocking<F>(
        &self,
        hwnd: HWND,
        from: Rect,
        to: Rect,
        app_name: &str,
        apply: F,
    ) -> SnapOutcome
    where
        F: FnOnce(Rect),
    {
        let _ = self.cancel_for(hwnd);

        let hwnd_raw = hwnd.0 as isize;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        let current_outline = Arc::new(Mutex::new(from));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_thread_id = Arc::new(Mutex::new(Some(thread::current().id())));

        if let Ok(mut map) = self.active.lock() {
            map.insert(
                hwnd_raw,
                ActiveEntry {
                    id,
                    cancel: Arc::clone(&cancel),
                    current_outline: Arc::clone(&current_outline),
                    done: Arc::clone(&done),
                    worker_thread_id,
                    join_handle: None,
                },
            );
        }

        let _slot_guard = ActiveSlotGuard {
            active: Arc::clone(&self.active),
            hwnd_key: hwnd_raw,
            id,
            done,
        };
        let cancel_state = CancelState {
            cancel,
            current_outline,
        };

        run_reveal(
            hwnd,
            from,
            to,
            app_name,
            self.config(),
            &cancel_state,
            &self.follow_ups,
            &self.tracer,
            apply,
        )
    }
}

impl Drop for Animator {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

fn cancel_and_wait_entry(mut entry: ActiveEntry) -> Rect {
    entry.cancel.store(true, Ordering::SeqCst);
    let outline = entry
        .current_outline
        .lock()
        .map(|g| *g)
        .unwrap_or_default();

    let current_tid = thread::current().id();
    let is_same_thread = entry
        .worker_thread_id
        .lock()
        .ok()
        .and_then(|g| *g)
        .is_some_and(|tid| tid == current_tid);

    if !is_same_thread {
        if let Some(handle) = entry.join_handle.take() {
            let _ = handle.join();
        } else {
            let (lock, cvar) = &*entry.done;
            if let Ok(mut finished) = lock.lock() {
                while !*finished {
                    match cvar.wait(finished) {
                        Ok(g) => finished = g,
                        Err(_) => break,
                    }
                }
            }
        }
    }

    // Read outline one final time in case one last frame updated it before exit.
    entry
        .current_outline
        .lock()
        .map(|g| *g)
        .unwrap_or(outline)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_for_returns_none_when_no_animation_active() {
        let animator = Animator::with_default_config(Arc::new(Tracer::disabled()));
        assert_eq!(animator.cancel_for(HWND::default()), None);
        assert!(!animator.is_animating(HWND::default()));
    }

    #[test]
    fn blocking_instant_snap_runs_apply_once_and_cleans_up_slot() {
        let animator = Animator::new(
            AnimationConfig {
                base_duration_ms: 0.0,
                ..Default::default()
            },
            Arc::new(Tracer::disabled()),
        );
        let from = Rect::new(50, 50, 800, 600);
        let to = Rect::new(0, 0, 960, 1040);
        let mut calls = 0;

        let outcome = animator.animate_snap_blocking(HWND::default(), from, to, "notepad.exe", |r| {
            calls += 1;
            assert_eq!(r, to);
        });

        assert_eq!(calls, 1);
        assert_eq!(outcome.tier, AnimationTier::Instant);
        assert!(!outcome.cancelled);
        assert!(!animator.is_animating(HWND::default()));
    }

    #[test]
    fn config_roundtrip_and_drop_safety() {
        let animator = Animator::with_default_config(Arc::new(Tracer::disabled()));
        assert_eq!(animator.config().base_duration_ms, DEFAULT_BASE_DURATION_MS);
        assert!(!animator.config().safe_animation);

        animator.set_config(AnimationConfig {
            base_duration_ms: 90.0,
            safe_animation: true,
            enable_dwm_thumbnail: false,
        });
        assert_eq!(animator.config().base_duration_ms, 90.0);
        assert!(animator.config().safe_animation);
        assert!(!animator.config().enable_dwm_thumbnail);
    }
}

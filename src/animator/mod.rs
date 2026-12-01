//! Update-safe custom snap animation engine for Windows.
//!
//! Ports the visual feel of UbuntuWindowSnapping's `reveal.js` using exclusively
//! documented Win32/DWM APIs (`PrintWindow`, `DWMWA_EXTENDED_FRAME_BOUNDS`,
//! `UpdateLayeredWindowIndirect`, `DwmFlush`, `SetLayeredWindowAttributes`,
//! `SPI_GETCLIENTAREAANIMATION`):
//!
//! - Asks the target app **once** for its final size (never per-frame `SetWindowPos`).
//! - Paces motion along `core::geometry::EasedPath` synced to `DwmFlush()`.
//! - Supports clean, bounded mid-snap interruption via [`Animator::cancel_for`],
//!   returning the current on-screen outline `Rect` after waiting for RAII cleanup
//!   (`ConcealGuard`, `OverlayWindow`) without ever allowing a hung app to stall
//!   the daemon event loop or shutdown path.
//! - Respects Windows' `SPI_GETCLIENTAREAANIMATION` accessibility setting.
//! - Provides Tier 1 (eager commit + live reveal) with automatic Tier 2
//!   (zero-mutation fallback) and Instant fallback.

pub mod capture;
mod compositor;
pub mod overlay;
pub mod reveal;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use serde_json::json;
use windows::Win32::Foundation::HWND;

use crate::core::follow_up::FollowUpStore;
use crate::core::geometry::Rect;
use crate::core::trace::Tracer;
use crate::win32::lock_or_recover;

pub use capture::{
    capture_window, is_tier1_compatible, is_window_protected, visible_frame_rect, Snapshot,
};
pub use overlay::{corner_radius_for_window, FrameLayers, OverlayWindow};
pub use reveal::{
    os_animations_enabled, AnimationConfig, AnimationTier, SnapOutcome, DEFAULT_BASE_DURATION_MS,
};

use reveal::{run_reveal, CancelState};

/// Maximum time `cancel_for` waits on an active animation worker before
/// moving it to timed-out supervision so a hung target window (e.g. blocked
/// inside `PrintWindow`) can never stall the daemon event loop or shutdown.
const CANCEL_FOR_TIMEOUT: Duration = Duration::from_millis(250);

/// Internal tracking record for a single in-flight window animation.
struct ActiveEntry {
    id: u64,
    cancel: Arc<AtomicBool>,
    current_outline: Arc<Mutex<Rect>>,
    done: Arc<(Mutex<bool>, Condvar)>,
    worker_thread_id: Arc<Mutex<Option<ThreadId>>>,
    join_handle: Option<JoinHandle<SnapOutcome>>,
}

impl ActiveEntry {
    fn is_done(&self) -> bool {
        *lock_or_recover(&self.done.0)
    }

    fn current_outline(&self) -> Rect {
        *lock_or_recover(&self.current_outline)
    }

    fn is_same_thread(&self) -> bool {
        let current_tid = thread::current().id();
        lock_or_recover(&self.worker_thread_id).is_some_and(|tid| tid == current_tid)
    }

    /// Signals cancellation and waits up to `timeout` for the worker to complete.
    /// Returns `(true, outline)` if the worker finished and was joined, or
    /// `(false, outline)` if it is still blocked beyond `timeout`.
    fn cancel_and_wait(&mut self, timeout: Option<Duration>) -> (bool, Rect) {
        self.cancel.store(true, Ordering::SeqCst);
        let outline = self.current_outline();

        if self.is_same_thread() {
            return (true, outline);
        }

        let finished_in_time = {
            let (lock, cvar) = &*self.done;
            let mut finished = lock_or_recover(lock);
            match timeout {
                None => {
                    while !*finished {
                        finished = cvar.wait(finished).unwrap_or_else(|e| e.into_inner());
                    }
                    true
                }
                Some(limit) => {
                    let deadline = Instant::now() + limit;
                    loop {
                        if *finished {
                            break true;
                        }
                        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                            break false;
                        };
                        let (guard, wait_res) = cvar
                            .wait_timeout(finished, rem)
                            .unwrap_or_else(|e| e.into_inner());
                        finished = guard;
                        if wait_res.timed_out() {
                            break *finished;
                        }
                    }
                }
            }
        };

        if finished_in_time {
            if let Some(handle) = self.join_handle.take() {
                let _ = handle.join();
            }
        }

        (finished_in_time, self.current_outline())
    }
}

struct ReservedSlot {
    id: u64,
    cancel: Arc<AtomicBool>,
    current_outline: Arc<Mutex<Rect>>,
    done: Arc<(Mutex<bool>, Condvar)>,
    worker_thread_id: Arc<Mutex<Option<ThreadId>>>,
}

#[derive(Default)]
struct SlotState {
    active: HashMap<isize, ActiveEntry>,
    /// HWNDs currently being cancelled/waited on in `cancel_for_with_timeout`,
    /// closing any concurrency window before an unfinished worker enters `timed_out`.
    cancelling: HashSet<isize>,
    /// Workers that exceeded `CANCEL_FOR_TIMEOUT` (typically blocked inside a
    /// hung target's `PrintWindow`). Retained under supervision so no new
    /// animation can concurrently mutate the same `HWND` until the stuck worker exits.
    timed_out: HashMap<isize, ActiveEntry>,
}

impl SlotState {
    fn take_finished_timed_out_handles(&mut self) -> Vec<JoinHandle<SnapOutcome>> {
        let done_keys: Vec<isize> = self
            .timed_out
            .iter()
            .filter_map(|(&k, entry)| entry.is_done().then_some(k))
            .collect();
        let mut handles = Vec::with_capacity(done_keys.len());
        for k in done_keys {
            if let Some(mut entry) = self.timed_out.remove(&k) {
                if let Some(h) = entry.join_handle.take() {
                    handles.push(h);
                }
            }
        }
        handles
    }

    #[inline]
    fn is_busy(&self, key: isize) -> bool {
        self.active.contains_key(&key)
            || self.cancelling.contains(&key)
            || self.timed_out.contains_key(&key)
    }
}

/// RAII guard that always unregisters an animation from `SlotState::active` and
/// notifies waiters in `cancel_for` — even on panic unwind.
struct ActiveSlotGuard {
    slots: Arc<Mutex<SlotState>>,
    hwnd_key: isize,
    id: u64,
    done: Arc<(Mutex<bool>, Condvar)>,
}

impl Drop for ActiveSlotGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.done;
        {
            let mut state = lock_or_recover(&self.slots);
            if state
                .active
                .get(&self.hwnd_key)
                .is_some_and(|e| e.id == self.id)
            {
                state.active.remove(&self.hwnd_key);
            }
            *lock_or_recover(lock) = true;
        }
        cvar.notify_all();
    }
}

/// High-level thread-safe facade managing active window snap animations.
///
/// Dropping `Animator` cleanly cancels and joins active animation threads (with
/// a bounded timeout) so no window can ever be left concealed or covered by an
/// orphaned overlay.
pub struct Animator {
    config: Mutex<AnimationConfig>,
    tracer: Arc<Tracer>,
    follow_ups: Arc<Mutex<FollowUpStore>>,
    slots: Arc<Mutex<SlotState>>,
    next_id: AtomicU64,
}

impl Animator {
    /// Create a new `Animator` with the given configuration and structured tracer.
    pub fn new(config: AnimationConfig, tracer: Arc<Tracer>) -> Self {
        Self {
            config: Mutex::new(config),
            tracer,
            follow_ups: Arc::new(Mutex::new(FollowUpStore::new())),
            slots: Arc::new(Mutex::new(SlotState::default())),
            next_id: AtomicU64::new(1),
        }
    }

    /// Create an `Animator` with default settings (120 ms base, Tier 1 enabled).
    pub fn with_default_config(tracer: Arc<Tracer>) -> Self {
        Self::new(AnimationConfig::default(), tracer)
    }

    /// Read the current animation configuration.
    pub fn config(&self) -> AnimationConfig {
        *lock_or_recover(&self.config)
    }

    /// Update the animation configuration for subsequent snaps.
    pub fn set_config(&self, config: AnimationConfig) {
        *lock_or_recover(&self.config) = config;
    }

    /// Returns `true` if `hwnd` currently has an in-flight, cancelling, or timed-out snap animation.
    pub fn is_animating(&self, hwnd: HWND) -> bool {
        let key = hwnd.0 as isize;
        let (busy, finished_handles) = {
            let mut state = lock_or_recover(&self.slots);
            let handles = state.take_finished_timed_out_handles();
            (state.is_busy(key), handles)
        };
        for h in finished_handles {
            let _ = h.join();
        }
        busy
    }

    /// Cancel any running animation for `hwnd` and wait up to `timeout` for its
    /// RAII cleanup (`ConcealGuard`, `OverlayWindow`) to complete.
    ///
    /// Ownership stays reserved in `cancelling` throughout the wait and moves to
    /// `timed_out` atomically if the worker does not finish within `timeout`, so
    /// no concurrent replacement animation can ever race against the worker.
    pub fn cancel_for_with_timeout(&self, hwnd: HWND, timeout: Duration) -> Option<Rect> {
        let key = hwnd.0 as isize;
        let (entry_opt, finished_handles) = {
            let mut state = lock_or_recover(&self.slots);
            let handles = state.take_finished_timed_out_handles();
            let entry = state.active.remove(&key);
            if entry.is_some() {
                state.cancelling.insert(key);
            }
            (entry, handles)
        };
        for h in finished_handles {
            let _ = h.join();
        }
        let mut entry = entry_opt?;

        let (finished, outline) = entry.cancel_and_wait(Some(timeout));
        {
            let mut state = lock_or_recover(&self.slots);
            state.cancelling.remove(&key);
            if !finished {
                self.tracer.trace_with("cancel_timeout", || {
                    json!({
                        "hwnd": key,
                        "timeout_ms": timeout.as_millis() as u64,
                    })
                });
                state.timed_out.insert(key, entry);
            }
        }
        Some(outline)
    }

    /// Cancel any running animation for `hwnd` with the default bounded deadline
    /// (`250 ms`) so a hung target can never stall the daemon event loop.
    ///
    /// Returns `Some(current_outline)` if an animation was active so the caller
    /// can start the next snap seamlessly from where the window visually is.
    pub fn cancel_for(&self, hwnd: HWND) -> Option<Rect> {
        self.cancel_for_with_timeout(hwnd, CANCEL_FOR_TIMEOUT)
    }

    /// Cancel and cleanly join every running snap animation (bounded by
    /// `CANCEL_FOR_TIMEOUT` per shutdown call).
    pub fn cancel_all(&self) {
        self.cancel_all_with_timeout(Duration::from_millis(500));
    }

    /// Cancel every running snap animation (including previously timed-out ones)
    /// and wait up to `timeout` total for workers to finish RAII cleanup.
    /// If a worker is blocked on a hung target beyond `timeout`, detaches it so
    /// daemon shutdown and Windows settings restoration are never prevented.
    pub fn cancel_all_with_timeout(&self, timeout: Duration) {
        let mut entries: Vec<ActiveEntry> = {
            let mut state = lock_or_recover(&self.slots);
            let mut list: Vec<ActiveEntry> = state.active.drain().map(|(_, v)| v).collect();
            list.extend(state.timed_out.drain().map(|(_, v)| v));
            list
        };
        for entry in &entries {
            entry.cancel.store(true, Ordering::SeqCst);
        }
        let deadline = Instant::now() + timeout;
        for entry in &mut entries {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or(Duration::ZERO);
            let _ = entry.cancel_and_wait(Some(rem));
        }
        // If any worker timed out while holding ConcealGuard, immediately restore
        // opacity/ex-style on responsive still-concealed windows so shutdown never
        // leaves a window transparent or hangs on a deadlocked target.
        reveal::restore_all_concealed_windows();
    }

    /// Atomically reserves an `active` animation slot for `hwnd_raw` if no worker
    /// is currently active, cancelling, or timed out for that window.
    fn try_reserve_slot(
        &self,
        hwnd_raw: isize,
        from: Rect,
        initial_tid: Option<ThreadId>,
    ) -> Option<ReservedSlot> {
        let (reserved, finished_handles) = {
            let mut state = lock_or_recover(&self.slots);
            let handles = state.take_finished_timed_out_handles();
            if state.is_busy(hwnd_raw) {
                (None, handles)
            } else {
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                let cancel = Arc::new(AtomicBool::new(false));
                let current_outline = Arc::new(Mutex::new(from));
                let done = Arc::new((Mutex::new(false), Condvar::new()));
                let worker_thread_id = Arc::new(Mutex::new(initial_tid));
                state.active.insert(
                    hwnd_raw,
                    ActiveEntry {
                        id,
                        cancel: Arc::clone(&cancel),
                        current_outline: Arc::clone(&current_outline),
                        done: Arc::clone(&done),
                        worker_thread_id: Arc::clone(&worker_thread_id),
                        join_handle: None,
                    },
                );
                (
                    Some(ReservedSlot {
                        id,
                        cancel,
                        current_outline,
                        done,
                        worker_thread_id,
                    }),
                    handles,
                )
            }
        };
        for h in finished_handles {
            let _ = h.join();
        }
        reserved
    }

    /// Start a non-blocking snap animation for `hwnd` from `from` to `to` on a
    /// dedicated worker thread, calling `apply(to)` at most once.
    ///
    /// Returns `true` if the animation was started (or applied inline on thread
    /// spawn fallback), and `false` if skipped because an earlier timed-out or
    /// cancelling worker still owns `hwnd`.
    pub fn animate_snap<F>(
        &self,
        hwnd: HWND,
        from: Rect,
        to: Rect,
        app_name: impl Into<String>,
        apply: F,
    ) -> bool
    where
        F: FnOnce(Rect) + Send + 'static,
    {
        // Ensure no previous animation is still holding ConcealGuard on `hwnd`.
        let _ = self.cancel_for(hwnd);

        let hwnd_raw = hwnd.0 as isize;
        let app = app_name.into();

        // Atomically reserve the slot; refuses to spawn a replacement while any
        // previous worker is still active, cancelling, or timed out on `hwnd`.
        let Some(ReservedSlot {
            id,
            cancel,
            current_outline,
            done,
            worker_thread_id,
        }) = self.try_reserve_slot(hwnd_raw, from, None)
        else {
            self.tracer.trace_with("animate_skipped_busy", || {
                json!({
                    "app": app,
                    "hwnd": hwnd_raw,
                    "reason": "previous_worker_still_blocked",
                })
            });
            return false;
        };

        let config = self.config();
        let tracer = Arc::clone(&self.tracer);
        let follow_ups = Arc::clone(&self.follow_ups);
        let slots = Arc::clone(&self.slots);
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
                *lock_or_recover(&thread_tid) = Some(thread::current().id());
                let _slot_guard = ActiveSlotGuard {
                    slots,
                    hwnd_key: hwnd_raw,
                    id,
                    done: thread_done,
                };
                let cancel_state = CancelState {
                    cancel: thread_cancel,
                    current_outline: thread_outline,
                };
                let target = HWND(hwnd_raw as *mut std::ffi::c_void);
                let apply_fn = lock_or_recover(&apply_for_thread).take();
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
                let mut state = lock_or_recover(&self.slots);
                if let Some(entry) = state.active.get_mut(&hwnd_raw) {
                    if entry.id == id {
                        entry.join_handle = Some(handle);
                    }
                }
            }
            Err(_) => {
                // Remove pre-inserted slot before executing synchronous fallback.
                {
                    let mut state = lock_or_recover(&self.slots);
                    if state.active.get(&hwnd_raw).is_some_and(|e| e.id == id) {
                        state.active.remove(&hwnd_raw);
                    }
                    *lock_or_recover(&done.0) = true;
                }
                done.1.notify_all();

                let cancel_state = CancelState {
                    cancel,
                    current_outline,
                };
                let apply_fn = lock_or_recover(&apply_slot).take();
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
        true
    }

    /// Run a snap animation synchronously on the calling thread and return its [`SnapOutcome`].
    ///
    /// Useful for deterministic tests and CLI single-shot snaps. Respects the
    /// same timed-out/cancelling worker supervision as [`Animator::animate_snap`].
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
        let Some(ReservedSlot {
            id,
            cancel,
            current_outline,
            done,
            worker_thread_id: _,
        }) = self.try_reserve_slot(hwnd_raw, from, Some(thread::current().id()))
        else {
            self.tracer.trace_with("animate_skipped_busy", || {
                json!({
                    "app": app_name,
                    "hwnd": hwnd_raw,
                    "reason": "previous_worker_still_blocked",
                })
            });
            return SnapOutcome {
                tier: AnimationTier::Instant,
                cancelled: true,
                final_outline: from,
                frames: 0,
                duration_ms: 0,
            };
        };

        let _slot_guard = ActiveSlotGuard {
            slots: Arc::clone(&self.slots),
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

        let outcome =
            animator.animate_snap_blocking(HWND::default(), from, to, "notepad.exe", |r| {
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
        });
        assert_eq!(animator.config().base_duration_ms, 90.0);
        assert!(animator.config().safe_animation);
    }

    #[test]
    fn cancel_for_timeout_supervises_hung_worker_and_blocks_concurrent_replacement() {
        use std::ffi::c_void;
        use std::sync::mpsc;

        let animator = Animator::new(
            AnimationConfig {
                base_duration_ms: 0.0,
                ..Default::default()
            },
            Arc::new(Tracer::disabled()),
        );
        let fake_hwnd = HWND(0x1234 as *mut c_void);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        // Simulate a worker stuck in a blocking Win32 call inside `apply`.
        animator.animate_snap(
            fake_hwnd,
            Rect::new(0, 0, 100, 100),
            Rect::new(0, 0, 200, 200),
            "hung.exe",
            move |_| {
                let _ = started_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
            },
        );
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        let t0 = Instant::now();
        let outline = animator.cancel_for_with_timeout(fake_hwnd, Duration::from_millis(30));
        assert!(outline.is_some());
        assert!(t0.elapsed() < Duration::from_millis(500));
        // Timed-out worker is still supervised as busy until it finishes.
        assert!(animator.is_animating(fake_hwnd));

        // A competing replacement snap must NOT run while the timed-out worker still owns `fake_hwnd`.
        let ran = Arc::new(AtomicBool::new(false));
        let ran_clone = Arc::clone(&ran);
        let started = animator.animate_snap(
            fake_hwnd,
            Rect::new(0, 0, 100, 100),
            Rect::new(0, 0, 300, 300),
            "hung.exe",
            move |_| {
                ran_clone.store(true, Ordering::SeqCst);
            },
        );
        assert!(!started);
        assert!(!ran.load(Ordering::SeqCst));

        // Blocking entry point must also respect timed-out worker supervision.
        let mut blocking_ran = false;
        let blocking_outcome = animator.animate_snap_blocking(
            fake_hwnd,
            Rect::new(0, 0, 100, 100),
            Rect::new(0, 0, 300, 300),
            "hung.exe",
            |_| {
                blocking_ran = true;
            },
        );
        assert!(blocking_outcome.cancelled);
        assert!(!blocking_ran);

        // Once the stuck worker finishes, supervision clears cleanly.
        let _ = release_tx.send(());
        animator.cancel_all_with_timeout(Duration::from_secs(1));
        assert!(!animator.is_animating(fake_hwnd));
    }
}

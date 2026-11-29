//! When the live window takes over from the captured snapshot.
//!
//! Direct port of UbuntuWindowSnapping's `handover.js`.

/// Hand over once the app has drawn the final size and then nothing new for `QUIET_MS`.
pub const QUIET_MS: f64 = 24.0;

/// Minimum learned follow-up delay (ms) to treat a window as drawing a delayed reflow frame.
pub const FOLLOW_MIN_MS: f64 = 10.0;

/// Maximum learned follow-up wait (ms).
pub const FOLLOW_CAP_MS: f64 = 60.0;

/// Quiet window (ms) required after the learned follow-up wait.
pub const FOLLOW_QUIET_MS: f64 = 8.0;

/// Fallback handover fraction of motion duration when final layout is not confirmed.
pub const READY_LIMIT: f64 = 0.6;

/// Fallback handover fraction for windows with a learned follow-up delay.
pub const FOLLOW_READY_LIMIT: f64 = 0.75;

/// Nominal crossfade duration (ms).
pub const FADE_MS: f64 = 70.0;

/// Minimum crossfade duration (ms).
pub const MIN_FADE_MS: f64 = 16.0;

/// Fraction of motion duration by which the crossfade tries to finish.
pub const FADE_END: f64 = 0.9;

/// Per-frame inputs to [`Handover::update`].
#[derive(Debug, Clone, Copy)]
pub struct HandoverInput {
    /// Elapsed milliseconds into the motion.
    pub elapsed: f64,
    /// Current monotonic timestamp in microseconds.
    pub now_us: i64,
    /// Whether the app has drawn at the final target size.
    pub sized: bool,
    /// Monotonic timestamp (us) of the app's most recent draw/update.
    pub last_damage_us: i64,
}

/// Pure state machine governing snapshot-to-live-window handover and crossfade progress.
#[derive(Debug, Clone)]
pub struct Handover {
    pub duration: f64,
    pub follows: bool,
    pub follow_wait: f64,
    pub ready_limit: f64,
    /// Monotonic timestamp (us) of the draw that first showed the final size.
    pub sized_at: Option<i64>,
    /// Elapsed time (ms) when the fade began.
    pub fade_from: Option<f64>,
    /// Crossfade duration (ms).
    pub fade_ms: f64,
    pub ready: bool,
}

impl Handover {
    /// Create a handover tracker for a motion of `duration` ms and learned `follow_up` ms.
    pub fn new(duration: f64, follow_up: f64) -> Self {
        let follows = follow_up >= FOLLOW_MIN_MS;
        let follow_wait = follow_up.min(FOLLOW_CAP_MS);
        let ready_limit = if follows {
            FOLLOW_READY_LIMIT
        } else {
            READY_LIMIT
        };
        Self {
            duration,
            follows,
            follow_wait,
            ready_limit,
            sized_at: None,
            fade_from: None,
            fade_ms: FADE_MS,
            ready: false,
        }
    }

    pub fn started(&self) -> bool {
        self.fade_from.is_some()
    }

    /// Target changed (re-aim): wait for the new final size.
    pub fn reset_sized(&mut self) {
        self.sized_at = None;
    }

    /// Advance one animation frame. Returns crossfade progress (`0.0..=1.0`),
    /// or `None` before the handover starts.
    pub fn update(&mut self, input: HandoverInput) -> Option<f64> {
        if input.sized && self.sized_at.is_none() {
            self.sized_at = Some(input.last_damage_us);
        }
        self.ready = input.sized
            && if self.follows {
                match self.sized_at {
                    Some(sized_at) => {
                        ((input.now_us - sized_at) as f64)
                            >= (self.follow_wait + FOLLOW_QUIET_MS) * 1000.0
                            && ((input.now_us - input.last_damage_us) as f64)
                                >= FOLLOW_QUIET_MS * 1000.0
                    }
                    None => false,
                }
            } else {
                ((input.now_us - input.last_damage_us) as f64) >= QUIET_MS * 1000.0
            };

        if self.fade_from.is_none()
            && (self.ready || input.elapsed >= self.ready_limit * self.duration)
        {
            self.fade_from = Some(input.elapsed);
            self.fade_ms = MIN_FADE_MS.max(FADE_MS.min(FADE_END * self.duration - input.elapsed));
        }

        self.progress(input.elapsed)
    }

    pub fn progress(&self, elapsed: f64) -> Option<f64> {
        self.fade_from
            .map(|from| ((elapsed - from) / self.fade_ms).min(1.0))
    }

    /// Fade time (ms) left after the motion ends at `elapsed`.
    pub fn remaining(&self, elapsed: f64) -> f64 {
        match self.fade_from {
            None => MIN_FADE_MS,
            Some(from) => (self.fade_ms - (elapsed - from)).max(0.0),
        }
    }
}

//! Learning a window's follow-up frame delay after resize.
//!
//! Direct port of UbuntuWindowSnapping's `follow-up.js`.

use std::collections::HashMap;

/// Draws up to `FOLLOW_WINDOW_MS` after the first frame at the final size count.
pub const FOLLOW_WINDOW_MS: f64 = 80.0;

/// Rolling window size of recent samples kept per window/app.
pub const FOLLOW_SAMPLES: usize = 12;

/// Percentile of recent samples used as the learned follow-up delay.
pub const FOLLOW_PERCENTILE: f64 = 0.75;

/// Analyze draw timestamps (`draws_us`) after `sized_at_us` (all monotonic microseconds).
///
/// Draws within 3 ms form one burst; the latest burst starting within `FOLLOW_WINDOW_MS`
/// is the follow-up. Returns its delay in ms, `Some(0.0)` when the full window was
/// observed with no follow-up, or `None` when observation stopped early without one.
pub fn follow_up_delay(sized_at_us: i64, draws_us: &[i64], complete: bool) -> Option<f64> {
    let mut follow: Option<f64> = None;
    let mut burst: Option<(i64, i64)> = None; // (start_us, last_us)

    for &at in draws_us {
        if at <= sized_at_us + 1000 {
            continue;
        }
        let b = match burst {
            Some((start, last)) if at - last <= 3000 => (start, at),
            _ => (at, at),
        };
        burst = Some(b);
        let delay = (b.0 - sized_at_us) as f64 / 1000.0;
        if delay <= FOLLOW_WINDOW_MS {
            follow = Some(delay);
        }
    }

    if follow.is_none() && !complete {
        return None;
    }
    Some(follow.unwrap_or(0.0))
}

/// Append `delay` to `samples` (retaining at most `FOLLOW_SAMPLES` recent values)
/// and return the `FOLLOW_PERCENTILE` learned delay.
pub fn learn_follow_up(samples: &mut Vec<f64>, delay: f64) -> f64 {
    samples.push(delay);
    if samples.len() > FOLLOW_SAMPLES {
        samples.remove(0);
    }
    let mut sorted = samples.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((FOLLOW_PERCENTILE * sorted.len() as f64).floor() as usize)
        .min(sorted.len().saturating_sub(1));
    sorted[idx]
}

/// Per-window/app rolling store of learned follow-up delays.
#[derive(Debug, Default, Clone)]
pub struct FollowUpStore {
    samples: HashMap<String, Vec<f64>>,
    learned: HashMap<String, f64>,
}

impl FollowUpStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a new observed follow-up delay (ms) for `key` and return the updated learned delay.
    pub fn record(&mut self, key: impl Into<String>, delay: f64) -> f64 {
        let key = key.into();
        let entry = self.samples.entry(key.clone()).or_default();
        let value = learn_follow_up(entry, delay);
        self.learned.insert(key, value);
        value
    }

    /// Return the learned follow-up delay (ms) for `key`, or `0.0` if unknown.
    pub fn learned(&self, key: &str) -> f64 {
        self.learned.get(key).copied().unwrap_or(0.0)
    }

    /// Remove stored state for `key`.
    pub fn remove(&mut self, key: &str) {
        self.samples.remove(key);
        self.learned.remove(key);
    }

    /// Clear all stored samples.
    pub fn clear(&mut self) {
        self.samples.clear();
        self.learned.clear();
    }
}

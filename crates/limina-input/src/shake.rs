//! Shake-to-locate gesture detector.
//!
//! The detector consumes monotonic timestamps and relative pointer deltas.
//! A trigger requires at least four horizontal direction reversals within a
//! one-second sliding window, with every committed segment travelling at
//! least 36 pixels horizontally and total vertical drift staying bounded.
//! Triggers are rate limited by a 1500 ms cooldown and by at most one trigger
//! per second.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use std::collections::VecDeque;

/// Sliding window in which reversals are counted.
pub const WINDOW_MS: u64 = 1000;
/// Minimum horizontal reversals required to trigger.
pub const MIN_REVERSALS: usize = 4;
/// Minimum horizontal travel for one committed reversal segment.
pub const MIN_SEGMENT_PX: i64 = 36;
/// Maximum vertical/horizontal travel ratio, in percent.
pub const MAX_VERTICAL_RATIO_PERCENT: i128 = 75;
/// Delay after a trigger before another trigger is allowed.
pub const COOLDOWN_MS: u64 = 1500;
/// Sliding window for the one-trigger-per-second rate limit.
pub const RATE_LIMIT_WINDOW_MS: u64 = 1000;
/// Maximum triggers permitted inside the rate-limit window.
pub const MAX_TRIGGERS_PER_WINDOW: usize = 1;

#[derive(Debug, Clone, Copy)]
struct Sample {
    timestamp_ms: u64,
    abs_dx: i64,
    abs_dy: i64,
}

#[derive(Debug, Default)]
pub struct ShakeDetector {
    direction: i8,
    segment_x: i64,
    reversals: VecDeque<u64>,
    samples: VecDeque<Sample>,
    last_trigger_ms: Option<u64>,
    recent_triggers: VecDeque<u64>,
    last_timestamp_ms: u64,
}

impl ShakeDetector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear all motion history and cooldown state.
    pub fn reset(&mut self) {
        self.direction = 0;
        self.segment_x = 0;
        self.reversals.clear();
        self.samples.clear();
        self.last_trigger_ms = None;
        self.recent_triggers.clear();
        self.last_timestamp_ms = 0;
    }

    /// Feed one relative motion sample. Returns `true` on the sample that
    /// completes a qualifying shake and passes the cooldown/rate limit.
    pub fn push(&mut self, now_ms: u64, dx: i32, dy: i32) -> bool {
        if now_ms < self.last_timestamp_ms {
            self.reset_gesture();
        }
        self.last_timestamp_ms = now_ms;
        self.prune(now_ms);

        let abs_dx = i64::from(dx).abs();
        let abs_dy = i64::from(dy).abs();
        if abs_dx != 0 || abs_dy != 0 {
            self.samples.push_back(Sample {
                timestamp_ms: now_ms,
                abs_dx,
                abs_dy,
            });
        }

        if dx != 0 {
            let direction = if dx > 0 { 1i8 } else { -1i8 };
            if self.direction == 0 {
                self.direction = direction;
                self.segment_x = abs_dx;
            } else if self.direction == direction {
                self.segment_x = self.segment_x.saturating_add(abs_dx);
            } else if self.segment_x >= MIN_SEGMENT_PX {
                self.reversals.push_back(now_ms);
                self.direction = direction;
                self.segment_x = abs_dx;
            }
            // Opposite motion shorter than MIN_SEGMENT_PX is jitter and is
            // ignored without disturbing the committed segment.
        }

        self.prune(now_ms);
        if self.reversals.len() < MIN_REVERSALS {
            return false;
        }
        if !self.vertical_drift_ok() {
            return false;
        }
        if !self.rate_allows(now_ms) {
            return false;
        }
        self.last_trigger_ms = Some(now_ms);
        self.recent_triggers.push_back(now_ms);
        self.reset_gesture();
        true
    }

    fn prune(&mut self, now_ms: u64) {
        while let Some(timestamp) = self.reversals.front().copied() {
            if now_ms.saturating_sub(timestamp) > WINDOW_MS {
                self.reversals.pop_front();
            } else {
                break;
            }
        }
        while let Some(sample) = self.samples.front() {
            if now_ms.saturating_sub(sample.timestamp_ms) > WINDOW_MS {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        while let Some(timestamp) = self.recent_triggers.front().copied() {
            if now_ms.saturating_sub(timestamp) >= RATE_LIMIT_WINDOW_MS {
                self.recent_triggers.pop_front();
            } else {
                break;
            }
        }
    }

    fn vertical_drift_ok(&self) -> bool {
        let mut horizontal = 0i128;
        let mut vertical = 0i128;
        for sample in &self.samples {
            horizontal = horizontal.saturating_add(i128::from(sample.abs_dx));
            vertical = vertical.saturating_add(i128::from(sample.abs_dy));
        }
        horizontal > 0 && vertical * 100 <= horizontal * MAX_VERTICAL_RATIO_PERCENT
    }

    fn rate_allows(&self, now_ms: u64) -> bool {
        if let Some(last) = self.last_trigger_ms
            && now_ms.saturating_sub(last) < COOLDOWN_MS
        {
            return false;
        }
        self.recent_triggers.len() < MAX_TRIGGERS_PER_WINDOW
    }

    fn reset_gesture(&mut self) {
        self.direction = 0;
        self.segment_x = 0;
        self.reversals.clear();
        self.samples.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shake(detector: &mut ShakeDetector, start_ms: u64) -> bool {
        let mut triggered = false;
        for (index, dx) in [40, -40, 40, -40, 40].into_iter().enumerate() {
            let now = start_ms + u64::try_from(index).unwrap_or(0) * 100;
            triggered |= detector.push(now, dx, 0);
        }
        triggered
    }

    #[test]
    fn slow_single_direction_motion_never_triggers() {
        let mut detector = ShakeDetector::new();
        for step in 0..40u64 {
            assert!(!detector.push(step * 50, 8, 2));
        }
    }

    #[test]
    fn four_horizontal_reversals_trigger() {
        let mut detector = ShakeDetector::new();
        assert!(shake(&mut detector, 0));
    }

    #[test]
    fn small_jitter_is_filtered() {
        let mut detector = ShakeDetector::new();
        for step in 0..30u64 {
            let dx = if step % 2 == 0 { 4 } else { -4 };
            assert!(!detector.push(step * 20, dx, 0));
        }
        // A tiny opposite jitter interleaved with same-direction motion must
        // not accumulate into a chain of 36 px reversal segments.
        let mut detector = ShakeDetector::new();
        let mut triggered = false;
        for (index, dx) in [40, -4, 40, -4, 40, -4, 40].into_iter().enumerate() {
            let now = u64::try_from(index).unwrap_or(0) * 50;
            triggered |= detector.push(now, dx, 0);
        }
        assert!(!triggered);
    }

    #[test]
    fn vertical_drift_rejects_diagonal_motion() {
        let mut detector = ShakeDetector::new();
        let mut triggered = false;
        for (index, (dx, dy)) in [(40, 80), (-40, 80), (40, 80), (-40, 80), (40, 80)]
            .into_iter()
            .enumerate()
        {
            let now = u64::try_from(index).unwrap_or(0) * 100;
            triggered |= detector.push(now, dx, dy);
        }
        assert!(!triggered);
    }

    #[test]
    fn reversals_outside_the_window_do_not_accumulate() {
        let mut detector = ShakeDetector::new();
        let mut triggered = false;
        for (index, dx) in [40, -40, 40, -40, 40].into_iter().enumerate() {
            let now = u64::try_from(index).unwrap_or(0) * 400;
            triggered |= detector.push(now, dx, 0);
        }
        assert!(!triggered);
    }

    #[test]
    fn cooldown_and_rate_limit_block_back_to_back_triggers() {
        let mut detector = ShakeDetector::new();
        assert!(shake(&mut detector, 0));
        assert!(!shake(&mut detector, 500));
        assert!(!shake(&mut detector, 1000));
        assert!(shake(&mut detector, 2000));
    }

    #[test]
    fn reset_clears_history_and_cooldown() {
        let mut detector = ShakeDetector::new();
        assert!(shake(&mut detector, 0));
        detector.reset();
        assert!(shake(&mut detector, 100));
    }
}

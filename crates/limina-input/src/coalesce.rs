//! Adaptive pointer coalescing and token-bucket pacing for outbound motion.
//!
//! Relative deltas are linear, so coalescing a frame window changes only
//! latency, never endpoint position. The window and packet rate follow the
//! link's RTT variance and loss estimate: a clean LAN runs at 1.0 ms/1000 Hz,
//! while a jittery or lossy Wi-Fi link smoothly backs off toward 8 ms/125 Hz.
//! Key, button, and wheel frames bypass the window and flush motion at once.

use std::time::{Duration, Instant};

use limina_proto::InputEvent;

pub const COALESCE_MIN_MS: f64 = 1.0;
pub const COALESCE_BASE_MS: f64 = 1.0;
pub const COALESCE_MAX_MS: f64 = 8.0;
pub const RATE_MIN_PPS: f64 = 125.0;
pub const RATE_MAX_PPS: f64 = 1000.0;
const RTTVAR_WEIGHT: f64 = 0.05;
const LOSS_WEIGHT: f64 = 50.0;
const BUCKET_CAPACITY: f64 = 1.0;
/// Windows at or below this are paced at (or near) 1000 Hz, where the Tokio
/// 1 ms timer wheel quantizes deadlines unless early phase tolerance is
/// allowed and the phase grid is preserved across frames.
const TIGHT_WINDOW_MS: f64 = 1.05;
/// Maximum early/late tolerance for tight-window phase-locked stepping.
const PHASE_TOLERANCE_MS: f64 = 0.15;

/// Compute the link-adaptive coalescing window in milliseconds.
pub fn adaptive_window_ms(rttvar_ms: f64, loss_rate: f64) -> f64 {
    let rttvar = if rttvar_ms.is_finite() {
        rttvar_ms.max(0.0)
    } else {
        0.0
    };
    let loss = if loss_rate.is_finite() {
        loss_rate.clamp(0.0, 1.0)
    } else {
        0.0
    };
    (COALESCE_BASE_MS + RTTVAR_WEIGHT * rttvar + LOSS_WEIGHT * loss)
        .clamp(COALESCE_MIN_MS, COALESCE_MAX_MS)
}

#[derive(Debug, Clone)]
pub struct PointerCoalescer {
    origin: Instant,
    window_ms: f64,
    rate_pps: f64,
    tokens: f64,
    refilled_ms: Option<f64>,
    last_sent_ms: Option<f64>,
    dx: i32,
    dy: i32,
    has_dx: bool,
    has_dy: bool,
    deadline_ms: Option<f64>,
}

impl Default for PointerCoalescer {
    fn default() -> Self {
        Self::new()
    }
}

impl PointerCoalescer {
    pub fn new() -> Self {
        Self::at(Instant::now())
    }

    /// Construct with an explicit monotonic origin (useful for deterministic
    /// simulation tests).
    pub fn at(origin: Instant) -> Self {
        Self {
            origin,
            window_ms: adaptive_window_ms(0.0, 0.0),
            rate_pps: 1000.0 / adaptive_window_ms(0.0, 0.0),
            tokens: 1.0,
            refilled_ms: None,
            last_sent_ms: None,
            dx: 0,
            dy: 0,
            has_dx: false,
            has_dy: false,
            deadline_ms: None,
        }
    }

    /// Update the coalescing window and token-bucket refill rate from link
    /// feedback. `rttvar_ms` and `loss_rate` (0..=1) are estimates for the
    /// current outbound target.
    pub fn set_link_stats(&mut self, rttvar_ms: f64, loss_rate: f64) {
        let window = adaptive_window_ms(rttvar_ms, loss_rate);
        self.window_ms = window;
        self.rate_pps = (1000.0 / window).clamp(RATE_MIN_PPS, RATE_MAX_PPS);
        if self.has_pending() {
            let now_ms = self.refilled_ms.unwrap_or(0.0);
            self.deadline_ms = Some(self.phase_deadline_ms(now_ms));
        }
    }

    pub fn window_ms(&self) -> f64 {
        self.window_ms
    }

    pub fn rate_pps(&self) -> f64 {
        self.rate_pps
    }

    pub fn has_pending(&self) -> bool {
        self.has_dx || self.has_dy
    }

    pub fn clear(&mut self) {
        self.dx = 0;
        self.dy = 0;
        self.has_dx = false;
        self.has_dy = false;
        self.deadline_ms = None;
        self.last_sent_ms = None;
        self.tokens = 1.0;
        self.refilled_ms = None;
    }

    fn now_ms(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.origin).as_secs_f64() * 1000.0
    }

    fn phase_deadline_ms(&self, now_ms: f64) -> f64 {
        self.last_sent_ms
            .map_or(now_ms, |last| (last + self.window_ms).max(now_ms))
    }

    fn refill(&mut self, now_ms: f64) {
        if let Some(last) = self.refilled_ms {
            let elapsed = (now_ms - last).max(0.0);
            self.tokens = (self.tokens + elapsed / 1000.0 * self.rate_pps).min(BUCKET_CAPACITY);
        }
        self.refilled_ms = Some(now_ms);
    }

    /// Add a pointer frame's `REL_X`/`REL_Y` deltas to the pending window.
    pub fn push(&mut self, events: &[InputEvent], now: Instant) {
        let (mut dx, mut dy) = (0i32, 0i32);
        let (mut saw_x, mut saw_y) = (false, false);
        for event in events {
            if event.kind != 2 {
                continue;
            }
            match event.code {
                0 => {
                    saw_x = true;
                    dx = dx.saturating_add(event.value);
                }
                1 => {
                    saw_y = true;
                    dy = dy.saturating_add(event.value);
                }
                _ => {}
            }
        }
        if !saw_x && !saw_y {
            return;
        }
        let now_ms = self.now_ms(now);
        self.refill(now_ms);
        if saw_x {
            self.has_dx = true;
            self.dx = self.dx.saturating_add(dx);
        }
        if saw_y {
            self.has_dy = true;
            self.dy = self.dy.saturating_add(dy);
        }
        if self.deadline_ms.is_none() {
            self.deadline_ms = Some(self.phase_deadline_ms(now_ms));
        }
    }

    /// Absolute wall-clock deadline for the next window or token refill.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline_ms
            .map(|ms| self.origin + Duration::from_secs_f64(ms / 1000.0))
    }

    fn take_events(&mut self) -> Option<Vec<InputEvent>> {
        if !self.has_pending() {
            return None;
        }
        let mut out = Vec::with_capacity(3);
        if self.has_dx {
            out.push(InputEvent {
                kind: 2,
                code: 0,
                value: self.dx,
            });
        }
        if self.has_dy {
            out.push(InputEvent {
                kind: 2,
                code: 1,
                value: self.dy,
            });
        }
        out.push(InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        });
        self.dx = 0;
        self.dy = 0;
        self.has_dx = false;
        self.has_dy = false;
        self.deadline_ms = None;
        Some(out)
    }

    /// Emit the pending pointer frame if both its phase-locked window and
    /// token budget allow it. Otherwise schedules the next deadline.
    pub fn due(&mut self, now: Instant) -> Option<Vec<InputEvent>> {
        if !self.has_pending() {
            return None;
        }
        let now_ms = self.now_ms(now);
        let tolerance_ms = if self.window_ms <= TIGHT_WINDOW_MS {
            PHASE_TOLERANCE_MS
        } else {
            0.0
        };
        if self
            .deadline_ms
            .is_some_and(|deadline| now_ms + tolerance_ms < deadline)
        {
            return None;
        }
        self.refill(now_ms);
        // A 1000 Hz stream arrives within a fraction of a millisecond of the
        // phase grid. Allowing 0.15 ms of slack on both the phase window and
        // token budget keeps a 1 ms timer-wheel wake from halving the rate,
        // while stepping `last_sent_ms` by whole windows stops phase drift.
        let in_phase_window = self
            .last_sent_ms
            .is_some_and(|last| now_ms + tolerance_ms < last + self.window_ms);
        let token_tolerance = tolerance_ms * self.rate_pps / 1000.0;
        if self.tokens + token_tolerance < 1.0 || in_phase_window {
            let wait_ms = ((1.0 - self.tokens) / self.rate_pps * 1000.0).max(0.05);
            let phase_deadline = self
                .last_sent_ms
                .map_or(now_ms, |last| last + self.window_ms);
            self.deadline_ms = Some(phase_deadline.max(now_ms + wait_ms));
            return None;
        }
        self.tokens -= 1.0;
        self.last_sent_ms = Some(if tolerance_ms > 0.0 {
            self.last_sent_ms.map_or(now_ms, |last| {
                let phase = last + self.window_ms;
                if now_ms <= phase + tolerance_ms {
                    phase
                } else {
                    now_ms
                }
            })
        } else {
            now_ms
        });
        self.take_events()
    }

    /// Flush pending motion immediately for a key, button, or wheel boundary.
    /// The token bucket is consumed when available but never delays discrete
    /// input behind the coalescing window.
    pub fn flush_now(&mut self, now: Instant) -> Option<Vec<InputEvent>> {
        if !self.has_pending() {
            return None;
        }
        let now_ms = self.now_ms(now);
        self.refill(now_ms);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
        }
        self.last_sent_ms = Some(now_ms);
        self.take_events()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn motion(dx: i32) -> Vec<InputEvent> {
        vec![
            InputEvent {
                kind: 2,
                code: 0,
                value: dx,
            },
            InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            },
        ]
    }

    fn delta_x(events: &[InputEvent]) -> i64 {
        events
            .iter()
            .filter(|event| event.kind == 2 && event.code == 0)
            .map(|event| i64::from(event.value))
            .sum()
    }

    fn simulate(
        interval_ms: f64,
        jitter_ms: f64,
        events: usize,
        stats: Option<(f64, f64)>,
        timer_wheel_ms: Option<f64>,
    ) -> (usize, i64, Vec<f64>) {
        let origin = Instant::now();
        let mut coalescer = PointerCoalescer::at(origin);
        if let Some((rttvar, loss)) = stats {
            coalescer.set_link_stats(rttvar, loss);
        }
        let duration_ms = events as f64 * interval_ms;
        let window_end = origin + Duration::from_secs_f64(duration_ms / 1000.0);
        let mut frames = 0usize;
        let mut total = 0i64;
        let mut times = Vec::new();
        let count = |coalescer: &mut PointerCoalescer,
                     at: Instant,
                     frames: &mut usize,
                     total: &mut i64,
                     times: &mut Vec<f64>| {
            if let Some(events) = coalescer.due(at) {
                *frames += 1;
                *total += delta_x(&events);
                times.push(at.saturating_duration_since(origin).as_secs_f64() * 1000.0);
            }
        };
        for index in 0..events {
            let jitter = if jitter_ms == 0.0 {
                0.0
            } else if index % 2 == 0 {
                jitter_ms
            } else {
                -jitter_ms
            };
            let t_ms = (index as f64 * interval_ms + jitter).max(0.0);
            let at = origin + Duration::from_secs_f64(t_ms / 1000.0);
            while let Some(deadline) = coalescer.deadline() {
                let wake = match timer_wheel_ms {
                    Some(wheel) => {
                        let deadline_ms =
                            deadline.saturating_duration_since(origin).as_secs_f64() * 1000.0;
                        let quantized_ms = (deadline_ms / wheel).ceil() * wheel;
                        origin + Duration::from_secs_f64(quantized_ms.max(deadline_ms) / 1000.0)
                    }
                    None => deadline + Duration::from_nanos(1),
                };
                if wake > at || wake >= window_end {
                    break;
                }
                count(&mut coalescer, wake, &mut frames, &mut total, &mut times);
            }
            coalescer.push(&motion(1), at);
            if coalescer
                .deadline()
                .is_some_and(|deadline| deadline <= at && deadline < window_end)
            {
                count(
                    &mut coalescer,
                    at + Duration::from_nanos(1),
                    &mut frames,
                    &mut total,
                    &mut times,
                );
            }
        }
        let tail = window_end + Duration::from_millis(20);
        if let Some(events) = coalescer.due(tail) {
            total += delta_x(&events);
        }
        (frames, total, times)
    }

    #[test]
    fn thousand_hertz_jittered_stream_stays_phase_locked_on_clean_link() {
        let (frames, total, _times) = simulate(1.0, 0.1, 1000, Some((0.0, 0.0)), None);
        assert_eq!(total, 1000, "coalescing must preserve total motion");
        assert!(
            (900..=1000).contains(&frames),
            "1000 Hz jittered stream should stay near 1000 Hz, got {frames} frames"
        );
    }

    #[test]
    fn eight_kilohertz_stream_bursts_never_double_on_clean_link() {
        let (frames, total, times) = simulate(0.125, 0.0, 8000, Some((0.0, 0.0)), None);
        assert_eq!(total, 8000, "coalescing must preserve total motion");
        assert!(
            (950..=1000).contains(&frames),
            "8000 Hz should pace to 950-1000 Hz on a clean link, got {frames} frames"
        );
        for pair in times.windows(2) {
            let gap = pair[1] - pair[0];
            assert!(
                gap >= 0.9,
                "clean link emitted a double burst after {gap} ms"
            );
        }
    }

    #[test]
    fn link_jitter_and_loss_smoothly_reduce_packet_rate() {
        let (frames, total, _times) = simulate(0.125, 0.0, 8000, Some((40.0, 0.03)), None);
        assert_eq!(total, 8000, "coalescing must preserve total motion");
        assert!(
            (125..=250).contains(&frames),
            "degraded link should drop into the 125-250 Hz range, got {frames} frames"
        );
    }

    #[test]
    fn clean_link_reaches_minimum_window_and_highest_rate() {
        assert_eq!(adaptive_window_ms(0.0, 0.0), COALESCE_MIN_MS);
        let mut coalescer = PointerCoalescer::at(Instant::now());
        coalescer.set_link_stats(0.0, 0.0);
        assert_eq!(coalescer.window_ms(), COALESCE_MIN_MS);
        assert_eq!(coalescer.rate_pps(), RATE_MAX_PPS);
    }

    #[test]
    fn discrete_input_flushes_motion_immediately() {
        let origin = Instant::now();
        let mut coalescer = PointerCoalescer::at(origin);
        coalescer.push(&motion(7), origin);
        let first = coalescer
            .due(origin)
            .expect("first frame sends immediately");
        assert_eq!(first[0].value, 7);
        let now = origin + Duration::from_micros(500);
        coalescer.push(&motion(5), now);
        assert!(coalescer.due(now).is_none(), "window is still open");
        let flushed = coalescer
            .flush_now(now)
            .expect("key boundary must flush motion");
        assert_eq!(flushed[0].value, 5);
        assert!(!coalescer.has_pending());
    }

    #[test]
    fn thousand_hertz_stream_stays_near_native_rate_through_one_millisecond_timer_wheel() {
        let (frames, total, times) = simulate(1.0, 0.1, 1000, Some((0.0, 0.0)), Some(1.0));
        assert_eq!(total, 1000, "coalescing must preserve total motion");
        assert!(
            (900..=1000).contains(&frames),
            "1 ms timer-wheel quantization must not halve a 1000 Hz stream, got {frames} frames"
        );
        for pair in times.windows(2) {
            let gap = pair[1] - pair[0];
            assert!(
                gap >= 0.85,
                "timer-wheel pacing emitted a burst after {gap} ms"
            );
        }
    }

    #[test]
    fn tight_window_tolerates_fifteenth_millisecond_phase_jitter() {
        let origin = Instant::now();
        let mut coalescer = PointerCoalescer::at(origin);
        coalescer.set_link_stats(0.0, 0.0);
        coalescer.push(&motion(1), origin);
        assert!(coalescer.due(origin).is_some());
        let early = origin + Duration::from_micros(860);
        coalescer.push(&motion(2), early);
        let emitted = coalescer
            .due(early)
            .expect("0.14 ms before the phase grid must still send at 1000 Hz");
        assert_eq!(delta_x(&emitted), 2);
        coalescer.push(&motion(3), early);
        let deadline = coalescer.deadline().expect("next phase deadline");
        let offset = deadline.saturating_duration_since(origin);
        assert!(
            offset >= Duration::from_micros(1_999) && offset <= Duration::from_micros(2_001),
            "phase stepping must keep the next 1 ms grid, got {offset:?}"
        );
    }
}

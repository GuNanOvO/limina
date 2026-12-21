//! Adaptive pointer coalescing and token-bucket pacing for outbound motion.
//!
//! Relative deltas are linear, so coalescing a frame window changes only
//! latency, never endpoint position. The window and packet rate follow the
//! link's RTT variance and loss estimate: a clean LAN stays near 1.5 ms/666 Hz,
//! while a jittery or lossy Wi-Fi link smoothly backs off toward 8 ms/125 Hz.
//! Key, button, and wheel frames bypass the window and flush motion at once.

use std::time::{Duration, Instant};

use limina_proto::InputEvent;

pub const COALESCE_MIN_MS: f64 = 1.5;
pub const COALESCE_BASE_MS: f64 = 1.5;
pub const COALESCE_MAX_MS: f64 = 8.0;
pub const RATE_MIN_PPS: f64 = 125.0;
pub const RATE_MAX_PPS: f64 = 666.0;
const RTTVAR_WEIGHT: f64 = 0.05;
const LOSS_WEIGHT: f64 = 50.0;
const BUCKET_CAPACITY: f64 = 2.0;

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
    }

    fn now_ms(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.origin).as_secs_f64() * 1000.0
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
            self.deadline_ms = Some(now_ms + self.window_ms);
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

    /// Emit the pending pointer frame if both its coalescing window and token
    /// budget allow it. Otherwise schedules the next deadline.
    pub fn due(&mut self, now: Instant) -> Option<Vec<InputEvent>> {
        if !self.has_pending() {
            return None;
        }
        let now_ms = self.now_ms(now);
        if self.deadline_ms.is_some_and(|deadline| now_ms < deadline) {
            return None;
        }
        self.refill(now_ms);
        if self.tokens < 1.0 {
            let wait_ms = ((1.0 - self.tokens) / self.rate_pps * 1000.0).ceil();
            self.deadline_ms = Some(now_ms + wait_ms.max(1.0));
            return None;
        }
        self.tokens -= 1.0;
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

    #[test]
    fn eight_kilohertz_stream_coalesces_with_zero_position_error() {
        let origin = Instant::now();
        let mut coalescer = PointerCoalescer::at(origin);
        let mut frames = 0usize;
        let mut total = 0i64;
        for index in 0..8000u32 {
            let now = origin + Duration::from_secs_f64(f64::from(index) / 8000.0);
            coalescer.push(&motion(1), now);
            if let Some(events) = coalescer.due(now) {
                frames += 1;
                total += i64::from(events[0].value);
            }
        }
        let end = origin + Duration::from_secs_f64(1.0 + 0.01);
        if let Some(events) = coalescer.due(end) {
            frames += 1;
            total += i64::from(events[0].value);
        }
        assert_eq!(total, 8000, "coalescing must preserve total motion");
        assert!(
            (500..=666).contains(&frames),
            "8000 Hz should pace to 500-666 Hz on a clean link, got {frames} frames"
        );
    }

    #[test]
    fn link_jitter_and_loss_smoothly_reduce_packet_rate() {
        let origin = Instant::now();
        let mut coalescer = PointerCoalescer::at(origin);
        coalescer.set_link_stats(40.0, 0.03);
        let window = coalescer.window_ms();
        assert!((4.0..=8.0).contains(&window), "window={window}");
        let mut frames = 0usize;
        for index in 0..8000u32 {
            let now = origin + Duration::from_secs_f64(f64::from(index) / 8000.0);
            coalescer.push(&motion(2), now);
            if coalescer.due(now).is_some() {
                frames += 1;
            }
        }
        assert!(
            (125..=260).contains(&frames),
            "degraded link should drop into the 125-250 Hz range, got {frames}"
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
        let now = origin + Duration::from_millis(1);
        coalescer.push(&motion(7), now);
        assert!(coalescer.due(now).is_none(), "window is still open");
        let flushed = coalescer
            .flush_now(now)
            .expect("key boundary must flush motion");
        assert_eq!(flushed[0].value, 7);
        assert!(!coalescer.has_pending());
    }
}

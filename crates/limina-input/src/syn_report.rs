//! `SYN_REPORT`-aligned relative motion aggregation.
//!
//! Physical mouse reports are summed by axis until their terminal
//! `SYN_REPORT`, so diagonal `REL_X`/`REL_Y` pairs never split across frames.
//! Normal devices up to 1000 Hz flush each report immediately; only reports
//! arriving faster than the flush floor arm a short flood window that merges
//! multiple physical reports into one wire frame.

use std::time::{Duration, Instant};

pub const RELATIVE_FLUSH_MIN_INTERVAL: Duration = Duration::from_micros(400);
pub const RELATIVE_FLOOD_WINDOW: Duration = Duration::from_micros(500);

#[derive(Debug, Default)]
pub struct SynReportCoalescer {
    dx: i32,
    dy: i32,
    has_motion: bool,
    deadline: Option<Instant>,
    last_flush: Option<Instant>,
}

impl SynReportCoalescer {
    pub fn push_rel(&mut self, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 {
            return;
        }
        self.dx = self.dx.saturating_add(dx);
        self.dy = self.dy.saturating_add(dy);
        self.has_motion = true;
    }

    pub fn has_pending(&self) -> bool {
        self.has_motion
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Register one completed physical report. Returns `true` when the
    /// caller must flush immediately; otherwise a flood timer is armed and
    /// the terminal `SYN_REPORT` is consumed into the pending frame.
    pub fn finish_report(&mut self, now: Instant) -> bool {
        if !self.has_motion {
            return false;
        }
        if let Some(deadline) = self.deadline {
            return now >= deadline;
        }
        let due = self.last_flush.is_none_or(|last| {
            now.checked_duration_since(last)
                .is_none_or(|elapsed| elapsed >= RELATIVE_FLUSH_MIN_INTERVAL)
        });
        if due {
            return true;
        }
        self.deadline = Some(now + RELATIVE_FLOOD_WINDOW);
        false
    }

    /// Take the accumulated displacement and record the flush time.
    pub fn take(&mut self, now: Instant) -> Option<(i32, i32)> {
        if !self.has_motion {
            self.deadline = None;
            return None;
        }
        let dx = std::mem::take(&mut self.dx);
        let dy = std::mem::take(&mut self.dy);
        self.deadline = None;
        self.has_motion = false;
        if dx == 0 && dy == 0 {
            return None;
        }
        self.last_flush = Some(now);
        Some((dx, dy))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagonal_axes_flush_together_on_syn_report() {
        let start = Instant::now();
        let mut coalescer = SynReportCoalescer::default();
        coalescer.push_rel(12, -4);
        assert!(coalescer.finish_report(start));
        assert_eq!(coalescer.take(start), Some((12, -4)));
        assert_eq!(coalescer.take(start), None);
    }

    #[test]
    fn early_reports_arm_a_short_flood_window() {
        let start = Instant::now();
        let mut coalescer = SynReportCoalescer::default();
        coalescer.push_rel(1, 0);
        assert!(coalescer.finish_report(start));
        assert_eq!(coalescer.take(start), Some((1, 0)));

        let early = start + Duration::from_micros(125);
        coalescer.push_rel(2, 3);
        assert!(!coalescer.finish_report(early));
        assert_eq!(coalescer.deadline(), Some(early + RELATIVE_FLOOD_WINDOW));
        assert_eq!(coalescer.take(early + RELATIVE_FLOOD_WINDOW), Some((2, 3)));
    }

    #[test]
    fn cancelling_reports_do_not_emit_an_empty_frame() {
        let start = Instant::now();
        let mut coalescer = SynReportCoalescer::default();
        coalescer.push_rel(4, -2);
        coalescer.push_rel(-4, 2);
        assert!(coalescer.finish_report(start));
        assert_eq!(coalescer.take(start), None);
        assert!(!coalescer.has_pending());
        assert_eq!(coalescer.deadline(), None);
    }

    #[test]
    fn normal_report_rate_flushes_without_a_timer() {
        let start = Instant::now();
        let mut coalescer = SynReportCoalescer::default();
        coalescer.push_rel(1, 0);
        assert!(coalescer.finish_report(start));
        assert_eq!(coalescer.take(start), Some((1, 0)));
        let next = start + Duration::from_millis(1);
        coalescer.push_rel(1, -1);
        assert!(coalescer.finish_report(next));
        assert_eq!(coalescer.deadline(), None);
        assert_eq!(coalescer.take(next), Some((1, -1)));
    }
}

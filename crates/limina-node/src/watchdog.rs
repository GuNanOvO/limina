//! Bounded, explainable focus recovery. The policy is intentionally small:
//! it only acts on observable failure signals and never polls a healthy focus
//! owner into a takeover loop.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchdogConfig {
    pub enabled: bool,
    pub timeout: Duration,
    pub threshold: usize,
}

#[derive(Debug, Default)]
pub struct FocusWatchdog {
    config: Option<WatchdogConfig>,
    changes: VecDeque<Instant>,
    cooldown_until: Option<Instant>,
    last_action: Option<&'static str>,
}

impl FocusWatchdog {
    pub fn configure(&mut self, enabled: bool, timeout_ms: u64, threshold: u32) {
        self.config = enabled.then(|| WatchdogConfig {
            enabled,
            timeout: Duration::from_millis(timeout_ms.max(1)),
            threshold: usize::try_from(threshold).unwrap_or(usize::MAX).max(1),
        });
        self.changes.clear();
        self.cooldown_until = None;
        self.last_action = None;
    }

    pub fn last_action(&self) -> Option<&'static str> {
        self.last_action
    }

    fn ready(&mut self, now: Instant) -> Option<WatchdogConfig> {
        let config = self.config?;
        if self.cooldown_until.is_some_and(|until| now < until) {
            return None;
        }
        Some(config)
    }

    fn acted(
        &mut self,
        now: Instant,
        config: WatchdogConfig,
        reason: &'static str,
    ) -> Option<&'static str> {
        self.last_action = Some(reason);
        self.cooldown_until = Some(now + config.timeout);
        self.changes.clear();
        Some(reason)
    }

    /// Record a focus-owner change. Returns an action when changes exceed the
    /// configured threshold inside one timeout window.
    pub fn note_focus_change(&mut self, now: Instant) -> Option<&'static str> {
        let config = self.ready(now)?;
        self.changes
            .retain(|at| now.saturating_duration_since(*at) <= config.timeout);
        self.changes.push_back(now);
        if self.changes.len() >= config.threshold {
            return self.acted(now, config, "focus ping-pong");
        }
        None
    }

    /// Acknowledge a control failure that already returned focus locally.
    pub fn note_failure(&mut self, now: Instant, reason: &'static str) -> Option<&'static str> {
        let config = self.ready(now)?;
        self.acted(now, config, reason)
    }

    /// Clear an expired target lease. This does not steal a healthy local
    /// focus; it only records the bounded recovery for diagnostics.
    pub fn note_lease_expired(&mut self, now: Instant) -> Option<&'static str> {
        self.note_failure(now, "input lease expired")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_pong_is_bounded_and_cools_down() {
        let mut watchdog = FocusWatchdog::default();
        watchdog.configure(true, 1_000, 3);
        let now = Instant::now();
        assert!(watchdog.note_focus_change(now).is_none());
        assert!(
            watchdog
                .note_focus_change(now + Duration::from_millis(100))
                .is_none()
        );
        assert_eq!(
            watchdog.note_focus_change(now + Duration::from_millis(200)),
            Some("focus ping-pong")
        );
        assert!(
            watchdog
                .note_focus_change(now + Duration::from_millis(300))
                .is_none()
        );
        assert!(
            watchdog
                .note_focus_change(now + Duration::from_millis(1_300))
                .is_none()
        );
    }

    #[test]
    fn failure_and_expiry_are_reported_once_per_window() {
        let mut watchdog = FocusWatchdog::default();
        watchdog.configure(true, 500, 3);
        let now = Instant::now();
        assert_eq!(
            watchdog.note_failure(now, "input lease ack timeout"),
            Some("input lease ack timeout")
        );
        assert_eq!(watchdog.note_lease_expired(now), None);
        assert_eq!(
            watchdog.note_lease_expired(now + Duration::from_millis(600)),
            Some("input lease expired")
        );
    }

    #[test]
    fn disabled_watchdog_never_acts() {
        let mut watchdog = FocusWatchdog::default();
        watchdog.configure(false, 100, 1);
        assert!(watchdog.note_focus_change(Instant::now()).is_none());
        assert!(watchdog.note_failure(Instant::now(), "x").is_none());
    }
}

//! Emergency local-focus escape for a keyboard that cannot send the
//! Ctrl+Alt+Shift+F12 chord (for example a compact keyboard without F12).
//! Holding Right Shift instead works because it is a raw evdev code and never
//! depends on the active layout.
//! The state machine is pure: callers supply monotonic timestamps and the
//! input frames they observed, so the hold policy is independent of the
//! helper, the mesh, and the clock.

use std::time::{Duration, Instant};

use limina_proto::InputEvent;

/// `KEY_RIGHTSHIFT` from the Linux input-event-codes header.
pub const KEY_RIGHTSHIFT: u16 = 54;
/// How long Right Shift must stay held before reclaiming local focus.
pub const RIGHT_SHIFT_HOLD: Duration = Duration::from_secs(3);

const EV_KEY: u16 = 1;

/// Tracks a Right Shift hold that panics back to local focus.
/// A press starts the hold. Autorepeat (`value == 2`) keeps the original
/// deadline, any other key event cancels the hold, and a release always
/// clears it. Once the deadline passes the escape fires exactly once; it
/// cannot fire again until the key has been released, so a held key cannot
/// produce a second takeover.
#[derive(Debug, Clone, Default)]
pub struct RightShiftEscape {
    started: Option<Instant>,
    fired: bool,
}

impl RightShiftEscape {
    /// Observe one input frame. Returns `true` if the escape fired, including
    /// when the deadline elapsed between focus ticks and this frame carries
    /// the release that ends the hold.
    pub fn observe(&mut self, events: &[InputEvent], now: Instant) -> bool {
        // A late arriving frame must still fire a hold that reached the
        // deadline while the focus tick was starved; process the deadline
        // before events such as the release that ends the hold.
        let triggered = self.check(now);
        for event in events {
            if event.kind != EV_KEY {
                continue;
            }
            if event.code == KEY_RIGHTSHIFT {
                match event.value {
                    // Release ends the hold and permits a later re-arm.
                    0 => {
                        self.started = None;
                        self.fired = false;
                    }
                    // A duplicate press must not move the deadline.
                    1 if self.started.is_none() && !self.fired => self.started = Some(now),
                    // Autorepeat (2) deliberately keeps the original start;
                    // a press while already armed or fired is ignored.
                    _ => {}
                }
            } else if self.started.is_some() {
                // Any other key while the hold is live cancels it. Other
                // keys after the escape fired cannot re-arm it; only a
                // Right Shift release does that.
                self.started = None;
            }
        }
        triggered
    }

    /// Fire when the current hold has reached [`RIGHT_SHIFT_HOLD`]. The
    /// deadline is checked here so a silent hold still fires from the focus
    /// tick even when no further input frames arrive.
    pub fn check(&mut self, now: Instant) -> bool {
        if self.fired {
            return false;
        }
        let Some(started) = self.started else {
            return false;
        };
        if now.saturating_duration_since(started) >= RIGHT_SHIFT_HOLD {
            self.started = None;
            self.fired = true;
            true
        } else {
            false
        }
    }

    /// Forget any partial or fired hold, for example when capture is
    /// suspended or resumed.
    pub fn reset(&mut self) {
        self.started = None;
        self.fired = false;
    }
}

#[cfg(test)]
mod tests {
    use super::{KEY_RIGHTSHIFT, RIGHT_SHIFT_HOLD, RightShiftEscape};
    use limina_proto::InputEvent;
    use std::time::{Duration, Instant};

    fn key(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: 1,
            code,
            value,
        }
    }

    fn press() -> InputEvent {
        key(KEY_RIGHTSHIFT, 1)
    }

    fn repeat() -> InputEvent {
        key(KEY_RIGHTSHIFT, 2)
    }

    fn release() -> InputEvent {
        key(KEY_RIGHTSHIFT, 0)
    }

    fn syn() -> InputEvent {
        InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        }
    }

    #[test]
    fn three_second_hold_fires_once_at_the_deadline() {
        let mut escape = RightShiftEscape::default();
        let start = Instant::now();
        assert!(!escape.observe(&[press(), syn()], start));
        assert!(!escape.check(start + RIGHT_SHIFT_HOLD - Duration::from_millis(1)));
        assert!(escape.check(start + RIGHT_SHIFT_HOLD));
        assert!(!escape.check(start + RIGHT_SHIFT_HOLD));
        assert!(!escape.observe(&[repeat(), syn()], start + Duration::from_secs(10)));
    }

    #[test]
    fn release_before_the_deadline_resets_the_hold() {
        let mut escape = RightShiftEscape::default();
        let start = Instant::now();
        escape.observe(&[press(), syn()], start);
        assert!(!escape.observe(&[release(), syn()], start + Duration::from_secs(2)));
        assert!(!escape.check(start + Duration::from_secs(10)));
    }

    #[test]
    fn another_key_cancels_the_hold() {
        let mut escape = RightShiftEscape::default();
        let start = Instant::now();
        escape.observe(&[press(), syn()], start);
        escape.observe(&[key(30, 1), syn()], start + Duration::from_secs(1));
        assert!(!escape.check(start + Duration::from_secs(10)));
    }

    #[test]
    fn another_key_repeat_also_cancels() {
        let mut escape = RightShiftEscape::default();
        let start = Instant::now();
        escape.observe(&[press(), syn()], start);
        escape.observe(&[key(30, 2), syn()], start + Duration::from_secs(1));
        assert!(!escape.check(start + Duration::from_secs(10)));
    }

    #[test]
    fn pointer_events_do_not_cancel_the_hold() {
        let mut escape = RightShiftEscape::default();
        let start = Instant::now();
        escape.observe(&[press(), syn()], start);
        let motion = InputEvent {
            kind: 2,
            code: 0,
            value: 12,
        };
        escape.observe(&[motion, syn()], start + Duration::from_secs(1));
        assert!(escape.check(start + RIGHT_SHIFT_HOLD));
    }

    #[test]
    fn autorepeat_does_not_move_the_deadline() {
        let mut escape = RightShiftEscape::default();
        let start = Instant::now();
        escape.observe(&[press(), syn()], start);
        escape.observe(
            &[repeat(), syn()],
            start + RIGHT_SHIFT_HOLD - Duration::from_millis(100),
        );
        assert!(escape.check(start + RIGHT_SHIFT_HOLD));
    }

    #[test]
    fn release_rearms_after_a_trigger() {
        let mut escape = RightShiftEscape::default();
        let start = Instant::now();
        escape.observe(&[press(), syn()], start);
        assert!(escape.observe(
            &[repeat(), syn()],
            start + RIGHT_SHIFT_HOLD + Duration::from_millis(200)
        ));
        escape.observe(
            &[release(), syn()],
            start + RIGHT_SHIFT_HOLD + Duration::from_secs(1),
        );
        let second = start + Duration::from_secs(10);
        assert!(!escape.observe(&[press(), syn()], second));
        assert!(!escape.check(second + RIGHT_SHIFT_HOLD - Duration::from_millis(1)));
        assert!(escape.check(second + RIGHT_SHIFT_HOLD));
    }

    #[test]
    fn a_held_key_cannot_trigger_twice_without_a_release() {
        let mut escape = RightShiftEscape::default();
        let start = Instant::now();
        escape.observe(&[press(), syn()], start);
        assert!(escape.check(start + RIGHT_SHIFT_HOLD));
        assert!(!escape.check(start + Duration::from_secs(30)));
        // Duplicate presses and repeats while still held do not re-arm.
        assert!(!escape.observe(&[press(), syn()], start + Duration::from_secs(31)));
        assert!(!escape.observe(&[repeat(), syn()], start + Duration::from_secs(32)));
        assert!(!escape.check(start + Duration::from_secs(33)));
    }

    #[test]
    fn late_frame_still_fires_before_processing_its_release() {
        let mut escape = RightShiftEscape::default();
        let start = Instant::now();
        escape.observe(&[press(), syn()], start);
        // The focus tick was starved past the deadline; the release frame
        // itself must not hide the completed hold.
        assert!(escape.observe(
            &[release(), syn()],
            start + RIGHT_SHIFT_HOLD + Duration::from_millis(50)
        ));
        assert!(!escape.check(start + Duration::from_secs(10)));
    }

    #[test]
    fn reset_forgets_a_fired_hold() {
        let mut escape = RightShiftEscape::default();
        let start = Instant::now();
        escape.observe(&[press(), syn()], start);
        assert!(escape.check(start + RIGHT_SHIFT_HOLD));
        escape.reset();
        assert!(!escape.observe(&[press(), syn()], start + Duration::from_secs(4)));
        assert!(escape.check(start + Duration::from_secs(7)));
    }
}

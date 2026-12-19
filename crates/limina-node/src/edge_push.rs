//! Pure push-through barrier for local physical edge crossings.
//!
//! The daemon arms this state when a compositor/helper reports that the
//! pointer reached an outer edge. The cursor is already pinned there, so only
//! raw device displacement reported after that point counts. A crossing needs
//! enough accumulated outward displacement; touching the edge, dragging a
//! window, or resting at it never crosses on its own.

use std::time::{Duration, Instant};

use limina_proto::Side;

/// A barrier with no displacement for this long is abandoned. The value sits
/// inside the user-facing 150–200 ms contract.
pub const PUSH_IDLE_RESET: Duration = Duration::from_millis(180);

/// One pending edge attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgePush {
    side: Side,
    threshold_px: u16,
    accumulated_px: i32,
    buttons: u8,
    last_motion: Instant,
    withdrew: bool,
}

impl EdgePush {
    pub fn begin(side: Side, threshold_px: u16, buttons: u8, now: Instant) -> Self {
        Self {
            side,
            threshold_px,
            accumulated_px: 0,
            buttons,
            last_motion: now,
            withdrew: false,
        }
    }

    pub const fn side(&self) -> Side {
        self.side
    }

    pub const fn threshold_px(&self) -> u16 {
        self.threshold_px
    }

    pub const fn accumulated_px(&self) -> i32 {
        self.accumulated_px
    }

    pub const fn buttons(&self) -> u8 {
        self.buttons
    }

    /// Any left/right/middle button down suppresses this crossing. The
    /// caller ends the attempt; releasing does not resume a cancelled push.
    pub const fn suppressed(&self) -> bool {
        self.buttons != 0
    }

    pub fn set_buttons(&mut self, buttons: u8) {
        self.buttons = buttons;
    }

    /// A live level change applies to the attempt already in progress.
    pub fn set_threshold(&mut self, threshold_px: u16) {
        self.threshold_px = threshold_px;
    }

    pub const fn withdrew(&self) -> bool {
        self.withdrew
    }

    pub const fn crossed(&self) -> bool {
        self.threshold_px == 0 || self.accumulated_px >= self.threshold_px as i32
    }

    /// Feed one raw relative sample. Returns whether the barrier is now
    /// satisfied. Outward displacement accumulates; inward displacement
    /// clears the charge because the user is no longer pushing through the
    /// edge. Perpendicular motion keeps the charge and only refreshes the
    /// inactivity deadline.
    pub fn motion(&mut self, dx: i32, dy: i32, now: Instant) -> bool {
        if dx == 0 && dy == 0 {
            return self.crossed();
        }
        let outward = match self.side {
            Side::Left => dx.saturating_neg(),
            Side::Right => dx,
            Side::Top => dy.saturating_neg(),
            Side::Bottom => dy,
        };
        if outward > 0 {
            self.accumulated_px = self.accumulated_px.saturating_add(outward);
            self.withdrew = false;
        } else if outward < 0 {
            self.accumulated_px = 0;
            self.withdrew = true;
        }
        self.last_motion = now;
        self.crossed()
    }

    /// True once the attempt has gone quiet for [`PUSH_IDLE_RESET`].
    pub fn idle_expired(&self, now: Instant) -> bool {
        now.checked_duration_since(self.last_motion)
            .is_some_and(|elapsed| elapsed >= PUSH_IDLE_RESET)
    }

    pub fn deadline(&self) -> Instant {
        self.last_motion + PUSH_IDLE_RESET
    }

    /// The pointer left the edge; the next attempt starts from zero.
    pub fn leave(&mut self) {
        self.accumulated_px = 0;
        self.withdrew = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: u64) -> Instant {
        Instant::now() + Duration::from_millis(ms)
    }

    #[test]
    fn threshold_counts_only_outward_displacement() {
        let now = at(0);
        let mut push = EdgePush::begin(Side::Right, 60, 0, now);
        assert!(!push.motion(59, 0, at(1)));
        assert_eq!(push.accumulated_px(), 59);
        assert!(push.motion(1, 0, at(2)));
        assert_eq!(push.accumulated_px(), 60);
    }

    #[test]
    fn each_side_uses_its_own_outward_axis() {
        let cases = [
            (Side::Right, 40, 0),
            (Side::Left, -40, 0),
            (Side::Bottom, 0, 40),
            (Side::Top, 0, -40),
        ];
        for (side, dx, dy) in cases {
            let mut push = EdgePush::begin(side, 40, 0, at(0));
            assert!(push.motion(dx, dy, at(1)), "{side:?} outward must cross");
        }
        for (side, dx, dy) in [
            (Side::Right, -1, 0),
            (Side::Left, 1, 0),
            (Side::Bottom, 0, -1),
            (Side::Top, 0, 1),
        ] {
            let mut push = EdgePush::begin(side, 40, 0, at(0));
            push.motion(40, 40, at(1));
            assert!(
                !push.motion(dx, dy, at(2)),
                "{side:?} inward motion must clear the charge"
            );
            assert_eq!(push.accumulated_px(), 0);
            assert!(
                push.withdrew(),
                "{side:?} inward sample must cancel the attempt"
            );
        }
    }

    #[test]
    fn perpendicular_motion_keeps_the_charge_and_refreshes_idle() {
        let mut push = EdgePush::begin(Side::Right, 60, 0, at(0));
        assert!(!push.motion(30, 0, at(10)));
        assert!(!push.motion(0, 25, at(200)));
        assert_eq!(push.accumulated_px(), 30);
        assert!(!push.idle_expired(at(379)));
        assert!(push.motion(30, 0, at(380)));
    }

    #[test]
    fn any_pointer_button_suppresses_the_attempt() {
        let mut push = EdgePush::begin(Side::Right, 60, 0, at(0));
        push.set_buttons(1);
        assert!(push.suppressed());
        push.motion(70, 0, at(1));
        // The caller must end the attempt; the pure state reports the charge
        // separately from the suppression decision.
        assert!(push.crossed());
        push.set_buttons(0);
        assert!(!push.suppressed());
    }

    #[test]
    fn inactivity_resets_after_one_hundred_eighty_milliseconds() {
        let base = Instant::now();
        let mut push = EdgePush::begin(Side::Top, 60, 0, base);
        assert!(!push.motion(0, -12, base + Duration::from_millis(100)));
        assert!(!push.idle_expired(base + Duration::from_millis(279)));
        assert!(push.idle_expired(base + Duration::from_millis(280)));
        assert!(push.idle_expired(base + Duration::from_millis(281)));
        assert_eq!(push.deadline(), base + Duration::from_millis(280));
    }

    #[test]
    fn leaving_the_edge_clears_the_charge() {
        let mut push = EdgePush::begin(Side::Bottom, 60, 0, at(0));
        push.motion(0, 45, at(1));
        assert_eq!(push.accumulated_px(), 45);
        push.leave();
        assert_eq!(push.accumulated_px(), 0);
        assert!(!push.crossed());
    }

    #[test]
    fn level_changes_apply_live() {
        let mut push = EdgePush::begin(Side::Right, 120, 0, at(0));
        push.motion(70, 0, at(1));
        assert!(!push.crossed());
        push.set_threshold(60);
        assert!(push.crossed());
        push.set_threshold(120);
        assert!(!push.crossed());
        push.set_threshold(0);
        assert!(push.crossed(), "Off means no threshold");
    }
}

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

/// Exponential leak used when outward motion pauses. It keeps the barrier
/// responsive to deliberate pushes while preventing stale charge from
/// surviving a long rest at the edge.
const PUSH_DECAY_TAU_MS: f64 = 120.0;

/// Sustained pullback beyond this many raw counts cancels the attempt.
/// Small opposite samples (sensor jitter) only reduce the charge slightly.
const PULLBACK_CANCEL_PX: i32 = 12;

/// One pending edge attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgePush {
    side: Side,
    threshold_px: u16,
    accumulated_px: i32,
    pullback_px: i32,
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
            pullback_px: 0,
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
    /// satisfied. Outward displacement accumulates into a leaky integrator;
    /// small inward jitter only reduces the charge, while a sustained
    /// pullback of at least [`PULLBACK_CANCEL_PX`] cancels the attempt.
    /// Perpendicular motion keeps the decayed charge and refreshes the
    /// inactivity deadline.
    pub fn motion(&mut self, dx: i32, dy: i32, now: Instant) -> bool {
        if dx == 0 && dy == 0 {
            return self.crossed();
        }
        let elapsed_ms = now
            .saturating_duration_since(self.last_motion)
            .as_secs_f64()
            * 1000.0;
        if elapsed_ms > 0.0 {
            let decay = (-elapsed_ms / PUSH_DECAY_TAU_MS).exp();
            self.accumulated_px = (f64::from(self.accumulated_px) * decay).round() as i32;
        }
        let outward = match self.side {
            Side::Left => dx.saturating_neg(),
            Side::Right => dx,
            Side::Top => dy.saturating_neg(),
            Side::Bottom => dy,
        };
        if outward > 0 {
            self.accumulated_px = self.accumulated_px.saturating_add(outward);
            self.pullback_px = 0;
            self.withdrew = false;
        } else if outward < 0 {
            let pullback = outward.saturating_neg();
            self.pullback_px = self.pullback_px.saturating_add(pullback);
            let charged = self.accumulated_px > 0;
            self.accumulated_px = self.accumulated_px.saturating_add(outward).max(0);
            if self.pullback_px >= PULLBACK_CANCEL_PX || (charged && self.accumulated_px == 0) {
                self.accumulated_px = 0;
                self.withdrew = true;
            }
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
        self.pullback_px = 0;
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
        for (side, outward_dx, outward_dy, dx, dy) in [
            (Side::Right, 30, 0, -1, 0),
            (Side::Left, -30, 0, 1, 0),
            (Side::Bottom, 0, 30, 0, -1),
            (Side::Top, 0, -30, 0, 1),
        ] {
            let mut push = EdgePush::begin(side, 40, 0, at(0));
            push.motion(outward_dx, outward_dy, at(1));
            assert!(
                !push.motion(dx, dy, at(2)),
                "{side:?} a single inward jitter sample must not cross"
            );
            assert!(
                !push.withdrew(),
                "{side:?} a single inward count is tolerated as jitter"
            );
        }
    }

    #[test]
    fn perpendicular_motion_keeps_the_charge_and_refreshes_idle() {
        let mut push = EdgePush::begin(Side::Right, 60, 0, at(0));
        assert!(!push.motion(30, 0, at(10)));
        assert!(!push.motion(0, 25, at(20)));
        assert!(push.accumulated_px() > 20);
        assert!(!push.idle_expired(at(199)));
        assert!(push.motion(60, 0, at(200)));
    }

    #[test]
    fn zero_charge_inward_jitter_does_not_withdraw() {
        let mut push = EdgePush::begin(Side::Right, 60, 0, at(0));
        assert!(!push.motion(-1, 0, at(1)));
        assert!(
            !push.withdrew(),
            "a first -1 count is sensor jitter, not a pullback"
        );
        assert!(!push.motion(-2, 0, at(2)));
        assert!(!push.withdrew());
        assert!(!push.motion(30, 0, at(3)));
        assert_eq!(push.accumulated_px(), 30);
        assert!(!push.motion(-1, 0, at(4)));
        assert!(!push.withdrew());
    }

    #[test]
    fn jitter_and_sustained_pullback_are_distinct() {
        let now = at(0);
        let mut push = EdgePush::begin(Side::Right, 60, 0, now);
        assert!(!push.motion(30, 0, now));
        assert!(!push.motion(-1, 0, now));
        assert!(!push.withdrew());
        assert!(!push.motion(-2, 0, now));
        assert!(!push.withdrew());
        assert!(!push.motion(3, 0, now));
        assert!(!push.withdrew());
        assert!(!push.motion(-12, 0, now));
        assert!(push.withdrew());
        assert_eq!(push.accumulated_px(), 0);
        assert!(!push.crossed());
    }

    #[test]
    fn unused_charge_decays_exponentially() {
        let now = at(0);
        let mut push = EdgePush::begin(Side::Right, 120, 0, now);
        assert!(!push.motion(60, 0, now));
        assert!(!push.motion(0, 1, now + Duration::from_millis(600)));
        assert!(
            push.accumulated_px() <= 2,
            "after five decay time constants the charge should be nearly gone"
        );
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

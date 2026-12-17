//! Platform-neutral state machines for Windows hook liveness and resume
//! handshakes. Kept outside the Win32-only module so their cancellation and
//! race properties are exercised by the Linux test suite too.

use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HookLivenessLoss {
    pub(crate) mouse: bool,
    pub(crate) keyboard: bool,
}

impl HookLivenessLoss {
    pub(crate) fn any(self) -> bool {
        self.mouse || self.keyboard
    }
}

#[derive(Debug, Default)]
pub(crate) struct HookChannelLiveness {
    last_raw: u64,
    last_hook: u64,
    silent_ticks: u32,
}

impl HookChannelLiveness {
    fn reset(&mut self, raw: u64, hook: u64) {
        self.last_raw = raw;
        self.last_hook = hook;
        self.silent_ticks = 0;
    }

    /// Observe one timer tick. Idle ticks (no raw and no hook events) keep the
    /// accumulated mismatch count: bursty physical use is separated by idle
    /// gaps, and resetting on every gap would hide a silently removed hook.
    /// Only a positive hook callback proves the hook is alive; only a raw
    /// event with no matching hook callback counts toward loss.
    fn observe(&mut self, raw: u64, hook: u64, threshold: u32) -> bool {
        let raw_delta = raw.wrapping_sub(self.last_raw);
        let hook_delta = hook.wrapping_sub(self.last_hook);
        self.last_raw = raw;
        self.last_hook = hook;
        if hook_delta > 0 {
            self.silent_ticks = 0;
            return false;
        }
        if raw_delta > 0 {
            self.silent_ticks = self.silent_ticks.saturating_add(1);
            if self.silent_ticks >= threshold {
                self.silent_ticks = 0;
                return true;
            }
        }
        false
    }
}

#[derive(Debug, Default)]
pub(crate) struct HookLiveness {
    mouse: HookChannelLiveness,
    keyboard: HookChannelLiveness,
}

impl HookLiveness {
    pub(crate) fn reset(
        &mut self,
        mouse_raw: u64,
        mouse_hook: u64,
        keyboard_raw: u64,
        keyboard_hook: u64,
    ) {
        self.mouse.reset(mouse_raw, mouse_hook);
        self.keyboard.reset(keyboard_raw, keyboard_hook);
    }

    pub(crate) fn observe(
        &mut self,
        mouse_raw: u64,
        mouse_hook: u64,
        keyboard_raw: u64,
        keyboard_hook: u64,
        threshold: u32,
    ) -> HookLivenessLoss {
        HookLivenessLoss {
            mouse: self.mouse.observe(mouse_raw, mouse_hook, threshold),
            keyboard: self
                .keyboard
                .observe(keyboard_raw, keyboard_hook, threshold),
        }
    }
}

/// Linearizable commit/abort gate for one hook resume attempt.
///
/// The waiter can abandon a resume on timeout while the hook thread is about
/// to unpause capture. Exactly one side wins this gate for the active
/// generation: a committed resume may clear `paused`, while an aborted resume
/// prevents a late hook callback from unpausing after the caller already
/// reported failure. Encoding the generation in the same atomic prevents a
/// stale callback from a previous timed-out resume from committing against a
/// newer attempt.
#[derive(Debug)]
pub(crate) struct ResumeGate {
    state: AtomicU64,
}

impl Default for ResumeGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ResumeGate {
    const PENDING: u64 = 1;
    const COMMITTED: u64 = 2;
    const ABORTED: u64 = 3;

    pub(crate) const fn new() -> Self {
        Self {
            state: AtomicU64::new(0),
        }
    }

    fn encode(generation: u32, state: u64) -> u64 {
        (u64::from(generation) << 2) | state
    }

    pub(crate) fn begin(&self, generation: u32) {
        self.state
            .store(Self::encode(generation, Self::PENDING), Ordering::Release);
    }

    pub(crate) fn try_commit(&self, generation: u32) -> bool {
        self.state
            .compare_exchange(
                Self::encode(generation, Self::PENDING),
                Self::encode(generation, Self::COMMITTED),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(crate) fn try_abort(&self, generation: u32) -> bool {
        self.state
            .compare_exchange(
                Self::encode(generation, Self::PENDING),
                Self::encode(generation, Self::ABORTED),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(crate) fn committed(&self, generation: u32) -> bool {
        self.state.load(Ordering::Acquire) == Self::encode(generation, Self::COMMITTED)
    }

    pub(crate) fn aborted(&self, generation: u32) -> bool {
        self.state.load(Ordering::Acquire) == Self::encode(generation, Self::ABORTED)
    }
}

#[cfg(test)]
mod tests {
    use super::{HookLiveness, ResumeGate};

    const THRESHOLD: u32 = 5;

    #[test]
    fn idle_ticks_preserve_silent_mouse_ticks_until_the_hook_fires() {
        let mut liveness = HookLiveness::default();
        liveness.reset(0, 0, 0, 0);
        let mut raw = 0u64;
        let hook = 0u64;
        let mut lost = false;
        for _ in 0..THRESHOLD {
            raw += 1;
            lost |= liveness.observe(raw, hook, 0, 0, THRESHOLD).mouse;
            // Simulate normal idle ticks between bursty input.
            let idle = liveness.observe(raw, hook, 0, 0, THRESHOLD);
            assert!(!idle.any());
        }
        assert!(lost, "idle ticks must not reset accumulated mismatch ticks");
    }

    #[test]
    fn positive_hook_callback_resets_the_mismatch_counter() {
        let mut liveness = HookLiveness::default();
        liveness.reset(0, 0, 0, 0);
        let mut raw = 0u64;
        for _ in 0..THRESHOLD - 1 {
            raw += 1;
            let loss = liveness.observe(raw, 0, 0, 0, THRESHOLD);
            assert!(!loss.any());
        }
        // A positive hook callback proves liveness and clears the streak.
        raw += 1;
        let healthy = liveness.observe(raw, 1, 0, 0, THRESHOLD);
        assert!(!healthy.any());
        let mut lost = false;
        for _ in 0..THRESHOLD {
            raw += 1;
            lost |= liveness.observe(raw, 1, 0, 0, THRESHOLD).mouse;
        }
        assert!(lost, "a new streak after reset still detects loss");
    }

    #[test]
    fn keyboard_hook_loss_is_tracked_independently_of_mouse() {
        let mut liveness = HookLiveness::default();
        liveness.reset(0, 0, 0, 0);
        let mut mouse_raw = 0u64;
        let mut mouse_hook = 0u64;
        let mut keyboard_raw = 0u64;
        let mut keyboard_hook = 0u64;
        let mut keyboard_lost = false;
        for _ in 0..THRESHOLD {
            // Mouse is healthy and firing while the keyboard hook is gone.
            mouse_raw += 1;
            mouse_hook += 1;
            keyboard_raw += 1;
            let loss = liveness.observe(
                mouse_raw,
                mouse_hook,
                keyboard_raw,
                keyboard_hook,
                THRESHOLD,
            );
            assert!(!loss.mouse);
            keyboard_lost |= loss.keyboard;
            // Keyboard idle gaps in between must not reset the counter.
            let idle = liveness.observe(
                mouse_raw,
                mouse_hook,
                keyboard_raw,
                keyboard_hook,
                THRESHOLD,
            );
            assert!(!idle.any());
        }
        assert!(keyboard_lost);
        keyboard_hook += 1;
        let healthy = liveness.observe(
            mouse_raw + 1,
            mouse_hook + 1,
            keyboard_raw,
            keyboard_hook,
            THRESHOLD,
        );
        assert!(!healthy.any());
    }

    #[test]
    fn resume_abort_precedes_and_blocks_a_late_commit() {
        let gate = ResumeGate::new();
        gate.begin(7);
        assert!(gate.try_abort(7));
        assert!(gate.aborted(7));
        assert!(!gate.committed(7));
        assert!(
            !gate.try_commit(7),
            "late hook callback must not unpause after waiter timeout"
        );

        gate.begin(8);
        assert!(gate.try_commit(8));
        assert!(gate.committed(8));
        assert!(!gate.aborted(8));
        assert!(!gate.try_abort(8));

        gate.begin(9);
        assert!(!gate.aborted(7));
        assert!(!gate.committed(7));
        assert!(gate.try_abort(9));

        // A stale generation cannot commit against a newer pending attempt.
        gate.begin(11);
        assert!(!gate.try_commit(10));
        assert!(gate.try_commit(11));
    }
}

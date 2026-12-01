use limina_proto::{PeerId, Role};

/// Whether the local session is locked. `Unknown` is the safe default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    Unknown,
    Unlocked,
    Locked,
}

/// Helper mode. Only `Held` may own the grab and forward input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Waiting,
    Disarmed,
    HandoffOut,
    Held,
    Receiving,
    SafeLocal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaveReason {
    Locked,
    LockUnknown,
    LinkLost,
    UserRelease,
    PeerReleased,
    LocalInput,
}

/// Side effects the caller must perform after a state transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Unchanged,
    HandoffStarted,
    EnterHeld,
    EnterReceiving,
    LeftHeld(LeaveReason),
    LeftReceiving(LeaveReason),
    SafeLocal(LeaveReason),
    HandoffCancelled,
    Disarmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateError {
    WrongRole,
    NotHealthy,
    AlreadyHeld,
    EpochNotMonotonic,
    UnexpectedHandoff,
    InvalidSequence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionState {
    role: Role,
    mode: Mode,
    lock: LockState,
    peer: Option<PeerId>,
    epoch: u32,
    pending_seq: Option<u32>,
    remote_unlock: bool,
    enabled: bool,
}

impl SessionState {
    pub const fn new(role: Role) -> Self {
        Self {
            role,
            mode: Mode::Waiting,
            lock: LockState::Unknown,
            peer: None,
            epoch: 0,
            pending_seq: None,
            remote_unlock: false,
            enabled: false,
        }
    }

    pub const fn role(&self) -> Role {
        self.role
    }

    pub const fn mode(&self) -> Mode {
        self.mode
    }

    pub const fn lock(&self) -> LockState {
        self.lock
    }

    pub const fn peer(&self) -> Option<PeerId> {
        self.peer
    }

    pub const fn epoch(&self) -> u32 {
        self.epoch
    }

    pub const fn pending_seq(&self) -> Option<u32> {
        self.pending_seq
    }

    pub const fn remote_unlock(&self) -> bool {
        self.remote_unlock
    }

    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    /// Controlled-side opt-in, checked after the per-boot enable permit.
    pub fn set_remote_unlock(&mut self, enabled: bool) {
        self.remote_unlock = enabled;
    }

    /// Only the controlling side, while held and locally unlocked, may forward.
    pub const fn can_forward_input(&self) -> bool {
        self.enabled
            && matches!(self.role, Role::Controlling)
            && matches!(self.mode, Mode::Held)
            && matches!(self.lock, LockState::Unlocked)
    }

    /// Only the controlling side, while held and locally unlocked, may grab.
    pub const fn can_grab(&self) -> bool {
        self.can_forward_input()
    }

    /// Only the controlled side, while receiving and unlocked, may inject.
    pub const fn can_inject(&self) -> bool {
        self.enabled
            && matches!(self.role, Role::Controlled)
            && matches!(self.mode, Mode::Receiving)
            && (matches!(self.lock, LockState::Unlocked)
                || (self.remote_unlock && matches!(self.lock, LockState::Locked)))
    }

    /// Edge emission is possible when disarmed; the controlled side may emit a
    /// handback even while locked, because polling still works there.
    pub const fn can_emit_edge(&self) -> bool {
        self.enabled && matches!(self.mode, Mode::Disarmed)
    }

    pub fn enable(&mut self) -> Result<Transition, StateError> {
        if !matches!(self.mode, Mode::Waiting) {
            return Ok(Transition::Unchanged);
        }
        if matches!(self.role, Role::Controlling) && !matches!(self.lock, LockState::Unlocked) {
            return Err(StateError::NotHealthy);
        }
        self.mode = Mode::Disarmed;
        self.enabled = true;
        Ok(Transition::Disarmed)
    }

    pub fn disable(&mut self) -> Transition {
        let was_held = matches!(self.mode, Mode::Held);
        let was_receiving = matches!(self.mode, Mode::Receiving);
        let was_handoff = matches!(self.mode, Mode::HandoffOut);
        self.enabled = false;
        self.mode = Mode::Waiting;
        self.peer = None;
        self.pending_seq = None;
        if was_held {
            Transition::LeftHeld(LeaveReason::UserRelease)
        } else if was_receiving {
            Transition::LeftReceiving(LeaveReason::UserRelease)
        } else if was_handoff {
            Transition::HandoffCancelled
        } else {
            Transition::Unchanged
        }
    }

    /// Observe a lock/active transition. Any non-unlocked state on the
    /// controlling side forces local safety and releases ownership.
    pub fn observe_lock(&mut self, lock: LockState) -> Transition {
        let previous = self.lock;
        self.lock = lock;
        if matches!(self.role, Role::Controlled) {
            let remote_unlock_ok = self.remote_unlock
                && matches!(lock, LockState::Locked)
                && matches!(previous, LockState::Locked);
            if matches!(self.mode, Mode::Receiving)
                && !matches!(lock, LockState::Unlocked)
                && !remote_unlock_ok
            {
                let reason = if matches!(lock, LockState::Locked) {
                    LeaveReason::Locked
                } else {
                    LeaveReason::LockUnknown
                };
                self.mode = if self.enabled {
                    Mode::Disarmed
                } else {
                    Mode::Waiting
                };
                self.peer = None;
                self.pending_seq = None;
                return Transition::LeftReceiving(reason);
            }
            return Transition::Unchanged;
        }
        match lock {
            LockState::Unlocked => {
                if matches!(self.mode, Mode::SafeLocal) {
                    self.mode = if self.enabled {
                        Mode::Disarmed
                    } else {
                        Mode::Waiting
                    };
                    Transition::Disarmed
                } else {
                    Transition::Unchanged
                }
            }
            LockState::Locked | LockState::Unknown => {
                let reason = if matches!(lock, LockState::Locked) {
                    LeaveReason::Locked
                } else {
                    LeaveReason::LockUnknown
                };
                let was_held = matches!(self.mode, Mode::Held);
                let was_handoff = matches!(self.mode, Mode::HandoffOut);
                self.mode = Mode::SafeLocal;
                self.peer = None;
                self.pending_seq = None;
                if was_held {
                    Transition::LeftHeld(reason)
                } else if was_handoff {
                    Transition::HandoffCancelled
                } else {
                    Transition::SafeLocal(reason)
                }
            }
        }
    }

    /// Begin a handoff after a local edge crossing. The caller sends
    /// `TakeFocus`; no grab is allowed until a matching `FocusGranted`.
    pub fn begin_handoff(&mut self, peer: PeerId, seq: u32) -> Result<Transition, StateError> {
        if !matches!(self.role, Role::Controlling) {
            return Err(StateError::WrongRole);
        }
        if !self.enabled
            || !matches!(self.lock, LockState::Unlocked)
            || !matches!(self.mode, Mode::Disarmed)
        {
            return Err(StateError::NotHealthy);
        }
        if seq == 0 {
            return Err(StateError::InvalidSequence);
        }
        self.peer = Some(peer);
        self.pending_seq = Some(seq);
        self.mode = Mode::HandoffOut;
        Ok(Transition::HandoffStarted)
    }

    /// Accept a matching `FocusGranted`. Epochs must be strictly monotonic.
    pub fn grant(
        &mut self,
        peer: PeerId,
        epoch: u32,
        applied_seq: u32,
    ) -> Result<Transition, StateError> {
        if !matches!(self.role, Role::Controlling) {
            return Err(StateError::WrongRole);
        }
        if !self.enabled
            || !matches!(self.lock, LockState::Unlocked)
            || !matches!(self.mode, Mode::HandoffOut)
        {
            return Err(StateError::NotHealthy);
        }
        if self.peer != Some(peer) || self.pending_seq != Some(applied_seq) {
            return Err(StateError::UnexpectedHandoff);
        }
        if epoch <= self.epoch {
            return Err(StateError::EpochNotMonotonic);
        }
        self.epoch = epoch;
        self.peer = Some(peer);
        self.pending_seq = None;
        self.mode = Mode::Held;
        Ok(Transition::EnterHeld)
    }

    /// Accept a `TakeFocus` on the controlled side. The session may only
    /// receive while locally unlocked and disarmed.
    pub fn accept_focus(
        &mut self,
        peer: PeerId,
        epoch: u32,
        applied_seq: u32,
    ) -> Result<Transition, StateError> {
        if !matches!(self.role, Role::Controlled) {
            return Err(StateError::WrongRole);
        }
        let healthy_lock = matches!(self.lock, LockState::Unlocked)
            || (self.remote_unlock && matches!(self.lock, LockState::Locked));
        if !self.enabled || !healthy_lock || !matches!(self.mode, Mode::Disarmed) {
            return Err(StateError::NotHealthy);
        }
        if applied_seq == 0 {
            return Err(StateError::InvalidSequence);
        }
        if epoch <= self.epoch {
            return Err(StateError::EpochNotMonotonic);
        }
        self.epoch = epoch;
        self.peer = Some(peer);
        self.pending_seq = Some(applied_seq);
        self.mode = Mode::Receiving;
        Ok(Transition::EnterReceiving)
    }

    pub fn release(&mut self, reason: LeaveReason) -> Transition {
        let was_held = matches!(self.mode, Mode::Held);
        let was_receiving = matches!(self.mode, Mode::Receiving);
        let was_handoff = matches!(self.mode, Mode::HandoffOut);
        self.mode = if self.enabled {
            Mode::Disarmed
        } else {
            Mode::Waiting
        };
        self.peer = None;
        self.pending_seq = None;
        if was_held {
            Transition::LeftHeld(reason)
        } else if was_receiving {
            Transition::LeftReceiving(reason)
        } else if was_handoff {
            Transition::HandoffCancelled
        } else {
            Transition::Unchanged
        }
    }

    pub fn peer_lost(&mut self) -> Transition {
        self.release(LeaveReason::LinkLost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer() -> PeerId {
        PeerId([9; 16])
    }

    #[test]
    fn new_state_is_fail_closed() {
        let state = SessionState::new(Role::Controlling);
        assert_eq!(state.mode(), Mode::Waiting);
        assert_eq!(state.lock(), LockState::Unknown);
        assert!(!state.can_forward_input());
        assert!(!state.can_grab());
        assert!(!state.can_emit_edge());
    }

    #[test]
    fn controlling_requires_unlocked_enable() {
        let mut state = SessionState::new(Role::Controlling);
        assert_eq!(state.enable(), Err(StateError::NotHealthy));
        assert_eq!(
            state.observe_lock(LockState::Unlocked),
            Transition::Unchanged
        );
        assert_eq!(state.enable(), Ok(Transition::Disarmed));
        assert!(state.can_emit_edge());
    }

    #[test]
    fn grant_requires_matching_handoff_and_monotonic_epoch() {
        let mut state = SessionState::new(Role::Controlling);
        state.observe_lock(LockState::Unlocked);
        state.enable().expect("enable");

        assert_eq!(state.grant(peer(), 2, 1), Err(StateError::NotHealthy));
        assert_eq!(
            state.begin_handoff(peer(), 0),
            Err(StateError::InvalidSequence)
        );
        assert_eq!(
            state.begin_handoff(peer(), 7),
            Ok(Transition::HandoffStarted)
        );
        assert_eq!(state.mode(), Mode::HandoffOut);
        assert_eq!(state.pending_seq(), Some(7));
        assert!(!state.can_forward_input());
        assert!(!state.can_grab());
        assert!(!state.can_emit_edge());

        assert_eq!(
            state.grant(peer(), 2, 6),
            Err(StateError::UnexpectedHandoff)
        );
        assert_eq!(
            state.grant(PeerId([8; 16]), 2, 7),
            Err(StateError::UnexpectedHandoff)
        );
        assert_eq!(state.grant(peer(), 2, 7), Ok(Transition::EnterHeld));
        assert!(state.can_forward_input());
        assert_eq!(state.pending_seq(), None);

        assert_eq!(
            state.release(LeaveReason::UserRelease),
            Transition::LeftHeld(LeaveReason::UserRelease)
        );
        assert_eq!(state.grant(peer(), 2, 7), Err(StateError::NotHealthy));
        assert_eq!(
            state.begin_handoff(peer(), 8),
            Ok(Transition::HandoffStarted)
        );
        assert_eq!(
            state.grant(peer(), 2, 8),
            Err(StateError::EpochNotMonotonic)
        );
        assert_eq!(state.grant(peer(), 3, 8), Ok(Transition::EnterHeld));
    }

    #[test]
    fn local_lock_releases_and_blocks_forwarding() {
        let mut state = SessionState::new(Role::Controlling);
        state.observe_lock(LockState::Unlocked);
        state.enable().expect("enable");
        state.begin_handoff(peer(), 1).expect("handoff");
        state.grant(peer(), 1, 1).expect("grant");
        assert!(state.can_forward_input());

        assert_eq!(
            state.observe_lock(LockState::Locked),
            Transition::LeftHeld(LeaveReason::Locked)
        );
        assert_eq!(state.mode(), Mode::SafeLocal);
        assert!(!state.can_forward_input());
        assert!(!state.can_grab());
        assert!(!state.can_emit_edge());
        assert_eq!(state.peer(), None);

        assert_eq!(
            state.observe_lock(LockState::Unlocked),
            Transition::Disarmed
        );
        assert!(state.can_emit_edge());
    }

    #[test]
    fn unknown_lock_is_safe_local() {
        let mut state = SessionState::new(Role::Controlling);
        state.observe_lock(LockState::Unlocked);
        state.enable().expect("enable");
        assert_eq!(
            state.observe_lock(LockState::Unknown),
            Transition::SafeLocal(LeaveReason::LockUnknown)
        );
        assert!(!state.can_forward_input());
    }

    #[test]
    fn controlled_side_can_handback_even_locked_but_cannot_grab() {
        let mut state = SessionState::new(Role::Controlled);
        state.observe_lock(LockState::Locked);
        assert_eq!(state.enable(), Ok(Transition::Disarmed));
        assert!(state.can_emit_edge());
        assert!(!state.can_forward_input());
        assert_eq!(state.grant(peer(), 1, 1), Err(StateError::WrongRole));
        assert_eq!(state.begin_handoff(peer(), 1), Err(StateError::WrongRole));
        assert_eq!(
            state.observe_lock(LockState::Unlocked),
            Transition::Unchanged
        );
        assert!(state.can_emit_edge());
    }

    #[test]
    fn handoff_is_cancelled_by_lock_and_disable() {
        let mut state = SessionState::new(Role::Controlling);
        state.observe_lock(LockState::Unlocked);
        state.enable().expect("enable");
        state.begin_handoff(peer(), 4).expect("handoff");
        assert_eq!(
            state.observe_lock(LockState::Locked),
            Transition::HandoffCancelled
        );
        assert_eq!(state.mode(), Mode::SafeLocal);
        assert_eq!(state.pending_seq(), None);
        assert_eq!(state.peer(), None);
        assert_eq!(
            state.observe_lock(LockState::Unlocked),
            Transition::Disarmed
        );

        state.begin_handoff(peer(), 5).expect("handoff");
        assert_eq!(state.disable(), Transition::HandoffCancelled);
        assert_eq!(state.mode(), Mode::Waiting);
        assert_eq!(state.pending_seq(), None);
        assert_eq!(state.peer(), None);
    }

    #[test]
    fn remote_unlock_allows_receiving_while_locked() {
        let mut state = SessionState::new(Role::Controlled);
        state.observe_lock(LockState::Locked);
        state.set_remote_unlock(true);
        state.enable().expect("enable");
        assert_eq!(
            state.accept_focus(peer(), 1, 1),
            Ok(Transition::EnterReceiving)
        );
        assert!(state.can_inject());
        assert_eq!(state.observe_lock(LockState::Locked), Transition::Unchanged);
        assert!(state.can_inject());
        state.set_remote_unlock(false);
        assert_eq!(
            state.observe_lock(LockState::Unknown),
            Transition::LeftReceiving(LeaveReason::LockUnknown)
        );
        assert!(!state.can_inject());
    }

    #[test]
    fn locking_during_remote_control_preempts_it() {
        let mut state = SessionState::new(Role::Controlled);
        state.observe_lock(LockState::Unlocked);
        state.set_remote_unlock(true);
        state.enable().expect("enable");
        state.accept_focus(peer(), 1, 1).expect("accept");
        assert_eq!(
            state.observe_lock(LockState::Locked),
            Transition::LeftReceiving(LeaveReason::Locked)
        );
        assert_eq!(state.mode(), Mode::Disarmed);
    }

    #[test]
    fn controlled_accepts_focus_only_when_unlocked_and_disarmed() {
        let mut state = SessionState::new(Role::Controlled);
        assert_eq!(
            state.accept_focus(peer(), 1, 1),
            Err(StateError::NotHealthy)
        );
        state.observe_lock(LockState::Unlocked);
        state.enable().expect("enable");
        assert_eq!(
            state.accept_focus(peer(), 1, 0),
            Err(StateError::InvalidSequence)
        );
        assert_eq!(
            state.accept_focus(peer(), 0, 1),
            Err(StateError::EpochNotMonotonic)
        );
        assert_eq!(
            state.accept_focus(peer(), 1, 1),
            Ok(Transition::EnterReceiving)
        );
        assert!(state.can_inject());
        assert!(!state.can_forward_input());
        assert!(!state.can_grab());
        assert!(!state.can_emit_edge());
        assert_eq!(state.pending_seq(), Some(1));

        assert_eq!(
            state.observe_lock(LockState::Locked),
            Transition::LeftReceiving(LeaveReason::Locked)
        );
        assert_eq!(state.mode(), Mode::Disarmed);
        assert!(!state.can_inject());
        assert_eq!(state.peer(), None);
        assert!(state.can_emit_edge());
    }

    #[test]
    fn local_input_releases_receiving() {
        let mut state = SessionState::new(Role::Controlled);
        state.observe_lock(LockState::Unlocked);
        state.enable().expect("enable");
        state.accept_focus(peer(), 1, 1).expect("accept");
        assert_eq!(
            state.release(LeaveReason::LocalInput),
            Transition::LeftReceiving(LeaveReason::LocalInput)
        );
        assert_eq!(state.mode(), Mode::Disarmed);
        assert!(state.can_emit_edge());
    }

    #[test]
    fn disabled_state_rejects_peer_initiated_focus() {
        let mut controller = SessionState::new(Role::Controlling);
        controller.observe_lock(LockState::Unlocked);
        controller.enable().expect("enable");
        controller.disable();
        assert_eq!(controller.mode(), Mode::Waiting);
        assert!(!controller.can_forward_input());
        assert_eq!(
            controller.begin_handoff(peer(), 1),
            Err(StateError::NotHealthy)
        );
        assert_eq!(controller.grant(peer(), 1, 1), Err(StateError::NotHealthy));

        let mut controlled = SessionState::new(Role::Controlled);
        controlled.observe_lock(LockState::Unlocked);
        controlled.set_remote_unlock(true);
        controlled.enable().expect("enable");
        controlled.disable();
        assert_eq!(controlled.mode(), Mode::Waiting);
        assert_eq!(
            controlled.accept_focus(peer(), 1, 1),
            Err(StateError::NotHealthy)
        );
        assert!(!controlled.can_inject());
    }

    #[test]
    fn controlled_disable_and_peer_loss_release() {
        let mut state = SessionState::new(Role::Controlled);
        state.observe_lock(LockState::Unlocked);
        state.enable().expect("enable");
        state.accept_focus(peer(), 1, 1).expect("accept");
        assert_eq!(
            state.disable(),
            Transition::LeftReceiving(LeaveReason::UserRelease)
        );
        assert_eq!(state.mode(), Mode::Waiting);

        state.observe_lock(LockState::Unlocked);
        state.enable().expect("enable");
        state.accept_focus(peer(), 2, 2).expect("accept");
        assert_eq!(
            state.peer_lost(),
            Transition::LeftReceiving(LeaveReason::LinkLost)
        );
        assert_eq!(state.mode(), Mode::Disarmed);
        assert!(!state.can_inject());
    }

    #[test]
    fn peer_loss_releases() {
        let mut state = SessionState::new(Role::Controlling);
        state.observe_lock(LockState::Unlocked);
        state.enable().expect("enable");
        state.begin_handoff(peer(), 1).expect("handoff");
        state.grant(peer(), 1, 1).expect("grant");
        assert_eq!(
            state.peer_lost(),
            Transition::LeftHeld(LeaveReason::LinkLost)
        );
        assert_eq!(state.mode(), Mode::Disarmed);
        assert_eq!(state.peer(), None);
        assert!(!state.can_forward_input());
    }
}

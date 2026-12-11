use limina_proto::PeerId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkPresence {
    Active,
    Away,
    Left,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureIntent {
    On,
    Off,
}

/// Local capture is wanted only while the user asked for it and focus is on
/// another machine. Away, local focus, and a disabled capture intent all keep
/// the helper grab closed.
pub fn capture_desired(intent: CaptureIntent, focus: PeerId, local: PeerId) -> bool {
    intent == CaptureIntent::On && focus != local
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformSession {
    Allowed,
    Locked,
    Inactive,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputOrigin {
    LocalPhysical,
    RemoteRelay,
    LocalInjectedReturn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeasePolicy {
    LocalPriority,
    Shared,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetLease {
    pub target: PeerId,
    pub source: PeerId,
    pub epoch: u64,
    pub expires_at_ms: u64,
    pub policy: LeasePolicy,
}

impl TargetLease {
    pub fn is_expired(self, now_ms: u64) -> bool {
        now_ms >= self.expires_at_ms
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    Away,
    Locked,
    NoLease,
    LeaseBusy,
    Cooldown,
    FocusLock,
    Unreachable,
    CaptureOff,
    LeaseExpired,
    SourceMismatch,
    NotTarget,
    SessionUnavailable,
    UnlockGraceExpired,
    InvalidInput,
    LocalInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDisposition {
    ConsumeLocally,
    ForwardTo(PeerId),
    Reject(RejectReason),
}

#[derive(Debug)]
pub struct TargetLeaseState {
    lease: Option<TargetLease>,
    cooldown_until_ms: Option<u64>,
    policy: LeasePolicy,
}

impl TargetLeaseState {
    pub fn new(policy: LeasePolicy) -> Self {
        Self {
            lease: None,
            cooldown_until_ms: None,
            policy,
        }
    }

    pub fn lease(&self) -> Option<TargetLease> {
        self.lease
    }

    pub fn is_active(&self, now_ms: u64) -> bool {
        self.lease.is_some_and(|lease| !lease.is_expired(now_ms))
    }

    pub fn clear(&mut self) {
        self.lease = None;
        self.cooldown_until_ms = None;
    }

    pub fn cooldown_until_ms(&self) -> Option<u64> {
        self.cooldown_until_ms
    }

    pub fn try_acquire(
        &mut self,
        target: PeerId,
        source: PeerId,
        epoch: u64,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<TargetLease, RejectReason> {
        if let Some(until) = self.cooldown_until_ms {
            if now_ms < until {
                return Err(RejectReason::Cooldown);
            }
            self.cooldown_until_ms = None;
        }
        if let Some(current) = self.lease {
            if current.is_expired(now_ms) {
                self.lease = None;
            } else if current.source != source {
                return Err(RejectReason::LeaseBusy);
            }
        }
        let lease = TargetLease {
            target,
            source,
            epoch,
            expires_at_ms: now_ms.saturating_add(ttl_ms),
            policy: self.policy,
        };
        self.lease = Some(lease);
        Ok(lease)
    }

    pub fn release(&mut self, source: PeerId, epoch: u64) -> bool {
        if self
            .lease
            .is_some_and(|lease| lease.source == source && lease.epoch == epoch)
        {
            self.lease = None;
            true
        } else {
            false
        }
    }

    pub fn revoke_for_local_input(&mut self, now_ms: u64, cooldown_ms: u64) -> Option<TargetLease> {
        let lease = self.lease.take()?;
        if cooldown_ms > 0 {
            self.cooldown_until_ms = Some(now_ms.saturating_add(cooldown_ms));
        }
        Some(lease)
    }

    pub fn inbound(&self, source: PeerId, now_ms: u64) -> Result<TargetLease, RejectReason> {
        let Some(lease) = self.lease else {
            return Err(RejectReason::NoLease);
        };
        if lease.is_expired(now_ms) {
            return Err(RejectReason::LeaseExpired);
        }
        if lease.source != source {
            return Err(RejectReason::SourceMismatch);
        }
        Ok(lease)
    }
}

pub fn rejection_targets_local(source: &str, local: PeerId) -> bool {
    source == crate::hex(&local.0)
}

/// Bounded continuity after a remote-unlock session becomes unlocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnlockContinuity {
    /// No lock transition is in effect.
    #[default]
    Normal,
    /// The current target source may continue briefly after unlock.
    Grace { source: PeerId, expires_at_ms: u64 },
    /// Grace expired; local recovery is required before remote input resumes.
    Expired,
}

impl UnlockContinuity {
    /// A lock or any non-unlocked session clears a pending continuity grant.
    pub fn on_lock(&mut self) {
        *self = Self::Normal;
    }

    /// After a locked session becomes unlocked, grant a bounded continuation
    /// only to the source that actually used remote unlock. Without a source
    /// there was no remote-unlock transition to bridge.
    pub fn on_unlock(&mut self, source: Option<PeerId>, now_ms: u64, grace_ms: u64) {
        *self = match source {
            Some(source) if grace_ms > 0 => Self::Grace {
                source,
                expires_at_ms: now_ms.saturating_add(grace_ms),
            },
            Some(_) => Self::Expired,
            None => Self::Normal,
        };
    }

    /// Returns true when the grace just expired.
    pub fn expire_if_due(&mut self, now_ms: u64) -> bool {
        let Self::Grace { expires_at_ms, .. } = *self else {
            return false;
        };
        if now_ms < expires_at_ms {
            return false;
        }
        *self = Self::Expired;
        true
    }

    fn recover(&mut self) {
        *self = Self::Normal;
    }

    /// A genuine local physical key/pointer event is authoritative recovery.
    pub fn recover_from_physical_input(&mut self) {
        self.recover();
    }

    /// A local `capture on`, `take focus`, or equivalent command is explicit
    /// recovery. Edge commands are not included: they cannot reliably prove
    /// physical origin and are often generated by injected pointer motion.
    pub fn recover_from_explicit_command(&mut self) {
        self.recover();
    }
}

/// Inbound policy for remote input after a lock transition. `source` is the
/// peer that sent the input; `now_ms` is used only for the bounded grace.
pub fn inbound_allowed_with_continuity(
    presence: NetworkPresence,
    session: PlatformSession,
    remote_lock_allowed: bool,
    continuity: UnlockContinuity,
    source: PeerId,
    now_ms: u64,
) -> Result<(), RejectReason> {
    if presence != NetworkPresence::Active {
        return Err(match presence {
            NetworkPresence::Away => RejectReason::Away,
            NetworkPresence::Left | NetworkPresence::Closed => RejectReason::Unreachable,
            NetworkPresence::Active => unreachable!(),
        });
    }
    match session {
        PlatformSession::Allowed => match continuity {
            UnlockContinuity::Normal => Ok(()),
            UnlockContinuity::Grace {
                source: allowed,
                expires_at_ms,
            } => {
                if now_ms >= expires_at_ms {
                    Err(RejectReason::UnlockGraceExpired)
                } else if source == allowed {
                    Ok(())
                } else {
                    Err(RejectReason::NotTarget)
                }
            }
            UnlockContinuity::Expired => Err(RejectReason::UnlockGraceExpired),
        },
        PlatformSession::Locked => {
            if remote_lock_allowed {
                Ok(())
            } else {
                Err(RejectReason::Locked)
            }
        }
        PlatformSession::Inactive | PlatformSession::Unknown => {
            Err(RejectReason::SessionUnavailable)
        }
    }
}

pub fn inbound_allowed(
    presence: NetworkPresence,
    session: PlatformSession,
    remote_lock_allowed: bool,
) -> bool {
    inbound_allowed_with_continuity(
        presence,
        session,
        remote_lock_allowed,
        UnlockContinuity::Normal,
        PeerId([0; 16]),
        u64::MAX,
    )
    .is_ok()
}

pub fn edge_allowed(
    presence: NetworkPresence,
    capture: CaptureIntent,
    origin: InputOrigin,
) -> Result<(), RejectReason> {
    if presence != NetworkPresence::Active {
        return Err(match presence {
            NetworkPresence::Away => RejectReason::Away,
            NetworkPresence::Left | NetworkPresence::Closed => RejectReason::Unreachable,
            NetworkPresence::Active => unreachable!(),
        });
    }
    match origin {
        InputOrigin::LocalInjectedReturn => Ok(()),
        InputOrigin::LocalPhysical if capture == CaptureIntent::On => Ok(()),
        InputOrigin::LocalPhysical => Err(RejectReason::CaptureOff),
        InputOrigin::RemoteRelay => Err(RejectReason::NotTarget),
    }
}

pub fn origin_allowed(
    presence: NetworkPresence,
    capture: CaptureIntent,
    origin: InputOrigin,
) -> Result<(), RejectReason> {
    if presence != NetworkPresence::Active {
        return Err(match presence {
            NetworkPresence::Away => RejectReason::Away,
            NetworkPresence::Left | NetworkPresence::Closed => RejectReason::Unreachable,
            NetworkPresence::Active => unreachable!(),
        });
    }
    match origin {
        InputOrigin::LocalPhysical if capture == CaptureIntent::Off => {
            Err(RejectReason::CaptureOff)
        }
        InputOrigin::LocalPhysical | InputOrigin::LocalInjectedReturn => Ok(()),
        InputOrigin::RemoteRelay => Err(RejectReason::NotTarget),
    }
}

pub fn route_local_input(
    presence: NetworkPresence,
    capture: CaptureIntent,
    focus: Option<PeerId>,
    target_reachable: bool,
    origin: InputOrigin,
) -> InputDisposition {
    if origin == InputOrigin::RemoteRelay {
        return InputDisposition::Reject(RejectReason::NotTarget);
    }
    if origin == InputOrigin::LocalInjectedReturn
        || presence != NetworkPresence::Active
        || capture == CaptureIntent::Off
        || focus.is_none()
        || !target_reachable
    {
        return InputDisposition::ConsumeLocally;
    }
    InputDisposition::ForwardTo(focus.expect("focus checked above"))
}

pub fn route_remote_input(
    presence: NetworkPresence,
    session: PlatformSession,
    state: &TargetLeaseState,
    source: PeerId,
    now_ms: u64,
) -> Result<TargetLease, RejectReason> {
    if presence != NetworkPresence::Active {
        return Err(match presence {
            NetworkPresence::Away => RejectReason::Away,
            NetworkPresence::Left | NetworkPresence::Closed => RejectReason::Unreachable,
            NetworkPresence::Active => unreachable!(),
        });
    }
    match session {
        PlatformSession::Allowed => {}
        PlatformSession::Locked => return Err(RejectReason::Locked),
        PlatformSession::Inactive | PlatformSession::Unknown => {
            return Err(RejectReason::SessionUnavailable);
        }
    }
    state.inbound(source, now_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: PeerId = PeerId([0xaa; 16]);
    const B: PeerId = PeerId([0xbb; 16]);
    const C: PeerId = PeerId([0xcc; 16]);

    fn state() -> TargetLeaseState {
        TargetLeaseState::new(LeasePolicy::LocalPriority)
    }

    #[test]
    fn presence_allows_inbound_only_when_active() {
        let allowed = PlatformSession::Allowed;
        let mut lease_state = state();
        lease_state.try_acquire(B, A, 1, 100, 100).expect("lease");

        assert!(route_remote_input(NetworkPresence::Active, allowed, &lease_state, A, 110).is_ok());
        assert_eq!(
            route_remote_input(NetworkPresence::Away, allowed, &lease_state, A, 110),
            Err(RejectReason::Away)
        );
        assert_eq!(
            route_remote_input(NetworkPresence::Left, allowed, &lease_state, A, 110),
            Err(RejectReason::Unreachable)
        );
        assert_eq!(
            route_remote_input(NetworkPresence::Closed, allowed, &lease_state, A, 110),
            Err(RejectReason::Unreachable)
        );
    }

    #[test]
    fn platform_session_is_independent_of_capture() {
        let mut lease_state = state();
        lease_state.try_acquire(B, A, 1, 100, 100).expect("lease");

        assert_eq!(
            route_remote_input(
                NetworkPresence::Active,
                PlatformSession::Locked,
                &lease_state,
                A,
                110
            ),
            Err(RejectReason::Locked)
        );
        assert_eq!(
            route_remote_input(
                NetworkPresence::Active,
                PlatformSession::Inactive,
                &lease_state,
                A,
                110
            ),
            Err(RejectReason::SessionUnavailable)
        );
        assert_eq!(
            route_remote_input(
                NetworkPresence::Active,
                PlatformSession::Unknown,
                &lease_state,
                A,
                110
            ),
            Err(RejectReason::SessionUnavailable)
        );
        assert!(
            route_remote_input(
                NetworkPresence::Active,
                PlatformSession::Allowed,
                &lease_state,
                A,
                110
            )
            .is_ok()
        );
    }

    #[test]
    fn capture_only_limits_physical_origin() {
        assert_eq!(
            origin_allowed(
                NetworkPresence::Active,
                CaptureIntent::Off,
                InputOrigin::LocalPhysical
            ),
            Err(RejectReason::CaptureOff)
        );
        assert_eq!(
            origin_allowed(
                NetworkPresence::Active,
                CaptureIntent::On,
                InputOrigin::LocalPhysical
            ),
            Ok(())
        );
        assert_eq!(
            origin_allowed(
                NetworkPresence::Active,
                CaptureIntent::Off,
                InputOrigin::LocalInjectedReturn
            ),
            Ok(())
        );
        assert_eq!(
            origin_allowed(
                NetworkPresence::Away,
                CaptureIntent::On,
                InputOrigin::LocalPhysical
            ),
            Err(RejectReason::Away)
        );
        assert_eq!(
            origin_allowed(
                NetworkPresence::Away,
                CaptureIntent::On,
                InputOrigin::LocalInjectedReturn
            ),
            Err(RejectReason::Away)
        );
        assert_eq!(
            origin_allowed(
                NetworkPresence::Active,
                CaptureIntent::On,
                InputOrigin::RemoteRelay
            ),
            Err(RejectReason::NotTarget)
        );
    }

    #[test]
    fn target_accepts_one_source_and_rejects_busy() {
        let mut lease_state = state();
        let lease = lease_state.try_acquire(B, A, 7, 100, 50).expect("first");
        assert_eq!(lease.target, B);
        assert_eq!(lease.source, A);
        assert_eq!(lease.epoch, 7);
        assert_eq!(lease.expires_at_ms, 150);
        assert_eq!(lease.policy, LeasePolicy::LocalPriority);

        assert_eq!(
            lease_state.try_acquire(B, C, 8, 120, 50),
            Err(RejectReason::LeaseBusy)
        );
        let refreshed = lease_state.try_acquire(B, A, 8, 120, 50).expect("refresh");
        assert_eq!(refreshed.epoch, 8);
        assert_eq!(refreshed.expires_at_ms, 170);
    }

    #[test]
    fn expired_lease_is_rejected_and_can_be_replaced() {
        let mut lease_state = state();
        lease_state.try_acquire(B, A, 1, 100, 10).expect("lease");
        assert_eq!(
            route_remote_input(
                NetworkPresence::Active,
                PlatformSession::Allowed,
                &lease_state,
                A,
                110
            ),
            Err(RejectReason::LeaseExpired)
        );
        let replacement = lease_state
            .try_acquire(B, C, 2, 110, 10)
            .expect("replacement");
        assert_eq!(replacement.source, C);
    }

    #[test]
    fn inbound_rejects_missing_and_wrong_source() {
        let lease_state = state();
        assert_eq!(
            route_remote_input(
                NetworkPresence::Active,
                PlatformSession::Allowed,
                &lease_state,
                A,
                1
            ),
            Err(RejectReason::NoLease)
        );

        let mut lease_state = state();
        lease_state.try_acquire(B, A, 1, 0, 100).expect("lease");
        assert_eq!(
            route_remote_input(
                NetworkPresence::Active,
                PlatformSession::Allowed,
                &lease_state,
                C,
                1
            ),
            Err(RejectReason::SourceMismatch)
        );
    }

    #[test]
    fn local_input_revokes_and_sets_cooldown() {
        let mut lease_state = state();
        lease_state.try_acquire(B, A, 1, 100, 100).expect("lease");
        let revoked = lease_state
            .revoke_for_local_input(120, 50)
            .expect("revoked");
        assert_eq!(revoked.source, A);
        assert_eq!(lease_state.cooldown_until_ms(), Some(170));
        assert_eq!(
            lease_state.try_acquire(B, A, 2, 130, 100),
            Err(RejectReason::Cooldown)
        );
        assert!(lease_state.try_acquire(B, A, 2, 170, 100).is_ok());
    }

    #[test]
    fn release_requires_matching_source_and_epoch() {
        let mut lease_state = state();
        lease_state.try_acquire(B, A, 4, 0, 100).expect("lease");
        assert!(!lease_state.release(A, 3));
        assert!(lease_state.release(A, 4));
        assert!(lease_state.lease().is_none());
        assert!(!lease_state.release(A, 4));
    }

    #[test]
    fn local_route_never_drops_a_physical_event() {
        let remote = Some(B);
        assert_eq!(
            route_local_input(
                NetworkPresence::Active,
                CaptureIntent::On,
                remote,
                true,
                InputOrigin::LocalPhysical
            ),
            InputDisposition::ForwardTo(B)
        );
        for (presence, capture, focus, reachable, origin) in [
            (
                NetworkPresence::Active,
                CaptureIntent::Off,
                remote,
                true,
                InputOrigin::LocalPhysical,
            ),
            (
                NetworkPresence::Active,
                CaptureIntent::On,
                remote,
                false,
                InputOrigin::LocalPhysical,
            ),
            (
                NetworkPresence::Active,
                CaptureIntent::On,
                None,
                true,
                InputOrigin::LocalPhysical,
            ),
            (
                NetworkPresence::Away,
                CaptureIntent::On,
                remote,
                true,
                InputOrigin::LocalPhysical,
            ),
            (
                NetworkPresence::Left,
                CaptureIntent::On,
                remote,
                true,
                InputOrigin::LocalPhysical,
            ),
            (
                NetworkPresence::Closed,
                CaptureIntent::On,
                remote,
                true,
                InputOrigin::LocalPhysical,
            ),
            (
                NetworkPresence::Active,
                CaptureIntent::Off,
                None,
                true,
                InputOrigin::LocalInjectedReturn,
            ),
        ] {
            assert_eq!(
                route_local_input(presence, capture, focus, reachable, origin),
                InputDisposition::ConsumeLocally,
                "{presence:?} {capture:?} {focus:?} {reachable} {origin:?}"
            );
        }
    }

    #[test]
    fn remote_relay_is_not_a_local_route() {
        assert_eq!(
            route_local_input(
                NetworkPresence::Active,
                CaptureIntent::On,
                Some(B),
                true,
                InputOrigin::RemoteRelay
            ),
            InputDisposition::Reject(RejectReason::NotTarget)
        );
    }

    #[test]
    fn inbound_allowed_ignores_capture_and_handles_remote_lock() {
        assert!(inbound_allowed(
            NetworkPresence::Active,
            PlatformSession::Allowed,
            false
        ));
        assert!(!inbound_allowed(
            NetworkPresence::Active,
            PlatformSession::Locked,
            false
        ));
        assert!(inbound_allowed(
            NetworkPresence::Active,
            PlatformSession::Locked,
            true
        ));
        assert!(!inbound_allowed(
            NetworkPresence::Away,
            PlatformSession::Allowed,
            false
        ));
        assert!(!inbound_allowed(
            NetworkPresence::Away,
            PlatformSession::Locked,
            true
        ));
    }

    #[test]
    fn edge_gate_separates_physical_origin_from_injected_return() {
        assert_eq!(
            edge_allowed(
                NetworkPresence::Active,
                CaptureIntent::On,
                InputOrigin::LocalPhysical
            ),
            Ok(())
        );
        assert_eq!(
            edge_allowed(
                NetworkPresence::Active,
                CaptureIntent::Off,
                InputOrigin::LocalPhysical
            ),
            Err(RejectReason::CaptureOff)
        );
        assert_eq!(
            edge_allowed(
                NetworkPresence::Active,
                CaptureIntent::Off,
                InputOrigin::LocalInjectedReturn
            ),
            Ok(())
        );
        assert_eq!(
            edge_allowed(
                NetworkPresence::Away,
                CaptureIntent::On,
                InputOrigin::LocalInjectedReturn
            ),
            Err(RejectReason::Away)
        );
        assert_eq!(
            edge_allowed(
                NetworkPresence::Left,
                CaptureIntent::On,
                InputOrigin::LocalInjectedReturn
            ),
            Err(RejectReason::Unreachable)
        );
        assert_eq!(
            edge_allowed(
                NetworkPresence::Active,
                CaptureIntent::On,
                InputOrigin::RemoteRelay
            ),
            Err(RejectReason::NotTarget)
        );
    }

    #[test]
    fn lease_active_tracks_expiry_and_clear() {
        let mut lease = TargetLeaseState::new(LeasePolicy::LocalPriority);
        assert!(!lease.is_active(0));
        lease.try_acquire(B, A, 1, 10, 5).expect("lease");
        assert!(lease.is_active(14));
        assert!(!lease.is_active(15));
        lease.clear();
        assert!(lease.lease().is_none());
    }

    #[test]
    fn rejection_targets_local_uses_the_input_source() {
        assert!(rejection_targets_local(&crate::hex(&A.0), A));
        assert!(!rejection_targets_local(&crate::hex(&A.0), B));
    }

    #[test]
    fn reject_reasons_are_distinct() {
        let reasons = [
            RejectReason::Away,
            RejectReason::Locked,
            RejectReason::NoLease,
            RejectReason::LeaseBusy,
            RejectReason::Cooldown,
            RejectReason::FocusLock,
            RejectReason::Unreachable,
            RejectReason::CaptureOff,
            RejectReason::LeaseExpired,
            RejectReason::SourceMismatch,
            RejectReason::NotTarget,
            RejectReason::SessionUnavailable,
            RejectReason::UnlockGraceExpired,
            RejectReason::InvalidInput,
            RejectReason::LocalInput,
        ];
        for (index, reason) in reasons.iter().enumerate() {
            assert!(!reasons[..index].contains(reason));
        }
    }
}

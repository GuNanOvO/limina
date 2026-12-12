use limina_proto::{InputEvent, PeerId, Side};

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

/// The side a target enters from when the source reports the edge it left.
pub fn claim_entry_edge(side: Option<&str>) -> Option<Side> {
    side.and_then(Side::parse).map(Side::opposite)
}

/// Injected motion counts as leaving the entry edge only when it points into
/// the target. This is the arming half of the anti-bounce rule; it is
/// deliberately independent of timers.
pub fn entry_motion_arms(edge: Side, events: &[InputEvent]) -> bool {
    let (axis, sign) = match edge {
        Side::Left => (0u16, 1i32),
        Side::Right => (0, -1),
        Side::Top => (1, 1),
        Side::Bottom => (1, -1),
    };
    events
        .iter()
        .any(|event| event.kind == 2 && event.code == axis && event.value.signum() == sign)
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
    Reciprocal,
    StaleEpoch,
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

/// Whether this node is currently sending its physical input somewhere.
/// A provisional claim is not an active lease and must not grab or forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboundState {
    Provisional,
    Active,
}

/// The single target this node may currently operate. `Provisional` means a
/// `LeaseClaim` is in flight and local input must stay local until the target
/// acknowledges it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutboundLease {
    pub target: PeerId,
    pub epoch: u64,
    pub state: OutboundState,
    pub expires_at_ms: u64,
}

impl OutboundLease {
    pub fn is_expired(self, now_ms: u64) -> bool {
        now_ms >= self.expires_at_ms
    }

    pub fn is_active(self) -> bool {
        self.state == OutboundState::Active
    }
}

/// The single source allowed to inject input into this node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InboundLease {
    pub source: PeerId,
    pub epoch: u64,
    pub expires_at_ms: u64,
}

impl InboundLease {
    pub fn is_expired(self, now_ms: u64) -> bool {
        now_ms >= self.expires_at_ms
    }
}

/// `Input` and `InputRejected` carry a 32-bit epoch even though lease epochs
/// are 64-bit. Both ends must compare the same truncated value; otherwise a
/// real epoch over `u32::MAX` can never acknowledge a rejection.
pub fn lease_epoch_matches_wire(epoch: u64, wire_epoch: u32) -> bool {
    epoch as u32 == wire_epoch
}

/// A return is valid only through the recorded entry edge of the current
/// inbound lease. Crossing a different edge can start a new outbound link but
/// must not release the source that entered from elsewhere.
pub fn is_return_edge(
    entry_edge: Option<Side>,
    side: Side,
    inbound: Option<InboundLease>,
    target: PeerId,
    now_ms: u64,
) -> bool {
    entry_edge == Some(side)
        && inbound.is_some_and(|lease| lease.source == target && !lease.is_expired(now_ms))
}

/// A target accepted a claim. `cancelled_outbound` is set when deterministic
/// arbitration gave a reciprocal claim to the smaller peer id; the caller
/// must release that outbound direction so the pair converges on one owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimAccepted {
    pub inbound: InboundLease,
    pub cancelled_outbound: Option<OutboundLease>,
}

/// Per-node lease book: at most one outbound and one inbound lease, plus the
/// last rejection and a bounded cooldown after local input preempts a lease.
/// Both directions are independent; only a direct reciprocal pair is refused.
#[derive(Debug, Default)]
pub struct LeaseBook {
    outbound: Option<OutboundLease>,
    inbound: Option<InboundLease>,
    rejection: Option<(PeerId, u64, String)>,
    cooldown_until_ms: Option<u64>,
}

impl LeaseBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn outbound(&self) -> Option<OutboundLease> {
        self.outbound
    }

    pub fn inbound(&self) -> Option<InboundLease> {
        self.inbound
    }

    pub fn rejection(&self) -> Option<(PeerId, u64, &str)> {
        self.rejection
            .as_ref()
            .map(|(peer, epoch, reason)| (*peer, *epoch, reason.as_str()))
    }

    pub fn cooldown_until_ms(&self) -> Option<u64> {
        self.cooldown_until_ms
    }

    pub fn clear_leases(&mut self) {
        self.outbound = None;
        self.inbound = None;
        self.cooldown_until_ms = None;
    }

    pub fn reset(&mut self) {
        self.clear_leases();
        self.rejection = None;
    }

    /// Start a new claim. Only one outbound lease may exist per node; a stale
    /// expired one is replaced. The new lease stays provisional until the
    /// target acknowledges it.
    pub fn begin_outbound(
        &mut self,
        target: PeerId,
        epoch: u64,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<OutboundLease, RejectReason> {
        if let Some(current) = self.outbound {
            if !current.is_expired(now_ms) {
                return Err(RejectReason::LeaseBusy);
            }
            self.outbound = None;
        }
        let lease = OutboundLease {
            target,
            epoch,
            state: OutboundState::Provisional,
            expires_at_ms: now_ms.saturating_add(ttl_ms),
        };
        self.outbound = Some(lease);
        Ok(lease)
    }

    /// Promote the matching provisional claim after a `LeaseAck`.
    pub fn activate_outbound(
        &mut self,
        target: PeerId,
        epoch: u64,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Option<OutboundLease> {
        let current = self.outbound?;
        if current.target != target
            || current.epoch != epoch
            || current.state != OutboundState::Provisional
        {
            return None;
        }
        let lease = OutboundLease {
            state: OutboundState::Active,
            expires_at_ms: now_ms.saturating_add(ttl_ms),
            ..current
        };
        self.outbound = Some(lease);
        Some(lease)
    }

    pub fn refresh_outbound(&mut self, target: PeerId, epoch: u64, now_ms: u64, ttl_ms: u64) {
        if let Some(current) = self.outbound
            && current.target == target
            && current.epoch == epoch
        {
            self.outbound = Some(OutboundLease {
                expires_at_ms: now_ms.saturating_add(ttl_ms),
                ..current
            });
        }
    }

    pub fn clear_outbound(&mut self) -> Option<OutboundLease> {
        self.outbound.take()
    }

    pub fn clear_outbound_if(&mut self, target: PeerId, epoch: u64) -> Option<OutboundLease> {
        if self
            .outbound
            .is_some_and(|lease| lease.target == target && lease.epoch == epoch)
        {
            return self.outbound.take();
        }
        None
    }

    /// Target-side claim arbitration. A source may refresh its own inbound
    /// lease, but a second source is refused. A reciprocal pair is resolved by
    /// peer id: the smaller node is the source, so this target keeps its
    /// outbound and rejects the other claim, or accepts and cancels its own
    /// outbound when the incoming source is smaller.
    pub fn accept_claim(
        &mut self,
        local: PeerId,
        source: PeerId,
        epoch: u64,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<ClaimAccepted, RejectReason> {
        if source == local {
            return Err(RejectReason::NotTarget);
        }
        if let Some(until) = self.cooldown_until_ms {
            if now_ms < until {
                return Err(RejectReason::Cooldown);
            }
            self.cooldown_until_ms = None;
        }
        if let Some(current) = self.inbound {
            if current.is_expired(now_ms) {
                self.inbound = None;
            } else if current.source != source {
                return Err(RejectReason::LeaseBusy);
            } else if epoch < current.epoch {
                return Err(RejectReason::StaleEpoch);
            }
        }
        let mut cancelled_outbound = None;
        if let Some(outbound) = self.outbound {
            if outbound.is_expired(now_ms) {
                self.outbound = None;
            } else if outbound.target == source {
                if source.0 >= local.0 {
                    return Err(RejectReason::Reciprocal);
                }
                self.outbound = None;
                cancelled_outbound = Some(outbound);
            }
        }
        let inbound = InboundLease {
            source,
            epoch,
            expires_at_ms: now_ms.saturating_add(ttl_ms),
        };
        self.inbound = Some(inbound);
        Ok(ClaimAccepted {
            inbound,
            cancelled_outbound,
        })
    }

    pub fn refresh_inbound(
        &mut self,
        source: PeerId,
        epoch: u64,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Option<InboundLease> {
        let current = self.inbound?;
        if current.source != source || current.epoch != epoch {
            return None;
        }
        let lease = InboundLease {
            expires_at_ms: now_ms.saturating_add(ttl_ms),
            ..current
        };
        self.inbound = Some(lease);
        Some(lease)
    }

    pub fn inbound_allows(
        &self,
        source: PeerId,
        epoch: u64,
        now_ms: u64,
    ) -> Result<InboundLease, RejectReason> {
        let Some(lease) = self.inbound else {
            return Err(RejectReason::NoLease);
        };
        if lease.is_expired(now_ms) {
            return Err(RejectReason::LeaseExpired);
        }
        if lease.source != source {
            return Err(RejectReason::SourceMismatch);
        }
        if lease.epoch != epoch {
            return Err(RejectReason::NoLease);
        }
        Ok(lease)
    }

    pub fn clear_inbound(&mut self) -> Option<InboundLease> {
        self.inbound.take()
    }

    pub fn clear_inbound_if(&mut self, source: PeerId, epoch: u64) -> Option<InboundLease> {
        if self
            .inbound
            .is_some_and(|lease| lease.source == source && lease.epoch == epoch)
        {
            return self.inbound.take();
        }
        None
    }

    /// Local physical input always wins on a target. The source is told why
    /// through `InputRejected`; the target keeps local focus.
    pub fn revoke_inbound_for_local_input(
        &mut self,
        now_ms: u64,
        cooldown_ms: u64,
    ) -> Option<InboundLease> {
        let lease = self.inbound.take()?;
        if cooldown_ms > 0 {
            self.cooldown_until_ms = Some(now_ms.saturating_add(cooldown_ms));
        }
        Some(lease)
    }

    pub fn record_rejection(&mut self, peer: PeerId, epoch: u64, reason: impl Into<String>) {
        self.rejection = Some((peer, epoch, reason.into()));
    }

    /// Refuse immediate new claims after a local reclaim. A claim already in
    /// flight must not re-enter a target that just returned to local input.
    pub fn cool_down(&mut self, now_ms: u64, cooldown_ms: u64) {
        if cooldown_ms > 0 {
            self.cooldown_until_ms = Some(now_ms.saturating_add(cooldown_ms));
        }
    }

    pub fn clear_rejection(&mut self) {
        self.rejection = None;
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
    fn outbound_stays_provisional_until_ack_and_allows_one_target() {
        let mut book = LeaseBook::new();
        let lease = book.begin_outbound(B, 7, 100, 50).expect("claim");
        assert_eq!(lease.state, OutboundState::Provisional);
        assert!(!lease.is_active());
        assert_eq!(
            book.begin_outbound(C, 8, 110, 50),
            Err(RejectReason::LeaseBusy)
        );
        assert_eq!(book.activate_outbound(B, 8, 120, 50), None);
        let active = book.activate_outbound(B, 7, 120, 50).expect("acked");
        assert_eq!(active.state, OutboundState::Active);
        assert!(active.is_active());
        assert_eq!(active.expires_at_ms, 170);
        assert!(book.clear_outbound_if(B, 6).is_none());
        assert_eq!(book.clear_outbound_if(B, 7), Some(active));
        assert!(book.outbound().is_none());
    }

    #[test]
    fn target_accepts_one_inbound_and_refreshes_the_same_source() {
        let mut book = LeaseBook::new();
        let accepted = book.accept_claim(B, A, 4, 100, 50).expect("claim");
        assert_eq!(accepted.inbound.source, A);
        assert!(accepted.cancelled_outbound.is_none());
        assert_eq!(
            book.accept_claim(B, C, 5, 110, 50),
            Err(RejectReason::LeaseBusy)
        );
        let refreshed = book.accept_claim(B, A, 5, 120, 50).expect("refresh");
        assert_eq!(refreshed.inbound.epoch, 5);
        assert_eq!(book.inbound_allows(A, 5, 130), Ok(refreshed.inbound));
        assert_eq!(
            book.inbound_allows(A, 5, 170),
            Err(RejectReason::LeaseExpired)
        );
    }

    #[test]
    fn stale_claim_cannot_replace_a_newer_inbound_epoch() {
        let mut book = LeaseBook::new();
        book.accept_claim(B, A, 9, 0, 100).expect("claim");
        assert_eq!(
            book.accept_claim(B, A, 8, 10, 100),
            Err(RejectReason::StaleEpoch)
        );
        assert_eq!(book.inbound().map(|lease| lease.epoch), Some(9));
    }

    #[test]
    fn reciprocal_claims_resolve_to_the_smaller_source() {
        // A is the smaller node: it keeps its outbound to B and refuses B's
        // reciprocal claim, so the only direction left is A -> B.
        let mut smaller = LeaseBook::new();
        smaller.begin_outbound(B, 3, 0, 100).expect("outbound");
        assert_eq!(
            smaller.accept_claim(A, B, 4, 10, 100),
            Err(RejectReason::Reciprocal)
        );
        assert!(smaller.outbound().is_some());

        // B is the larger node: the incoming claim from A wins and B drops
        // its own provisional outbound to A.
        let mut larger = LeaseBook::new();
        let own = larger.begin_outbound(A, 3, 0, 100).expect("outbound");
        let accepted = larger.accept_claim(B, A, 4, 10, 100).expect("claim");
        assert_eq!(accepted.cancelled_outbound, Some(own));
        assert!(larger.outbound().is_none());
        assert_eq!(larger.inbound().map(|lease| lease.source), Some(A));
    }

    #[test]
    fn non_reciprocal_outbound_and_inbound_may_coexist() {
        let mut book = LeaseBook::new();
        book.begin_outbound(C, 3, 0, 100).expect("outbound");
        let accepted = book.accept_claim(B, A, 4, 10, 100).expect("claim");
        assert!(accepted.cancelled_outbound.is_none());
        assert_eq!(book.outbound().map(|lease| lease.target), Some(C));
        assert_eq!(book.inbound().map(|lease| lease.source), Some(A));
    }

    #[test]
    fn local_input_revokes_inbound_and_cools_down() {
        let mut book = LeaseBook::new();
        book.accept_claim(B, A, 4, 100, 100).expect("claim");
        let revoked = book
            .revoke_inbound_for_local_input(120, 50)
            .expect("revoked");
        assert_eq!(revoked.source, A);
        assert!(book.inbound().is_none());
        assert_eq!(book.cooldown_until_ms(), Some(170));
        assert_eq!(
            book.accept_claim(B, A, 5, 130, 100),
            Err(RejectReason::Cooldown)
        );
        assert!(book.accept_claim(B, A, 5, 170, 100).is_ok());
    }

    #[test]
    fn local_reclaim_cooldown_blocks_an_in_flight_claim() {
        let mut book = LeaseBook::new();
        book.cool_down(100, 50);
        assert_eq!(
            book.accept_claim(B, A, 4, 110, 100),
            Err(RejectReason::Cooldown)
        );
        assert!(book.accept_claim(B, A, 5, 150, 100).is_ok());
    }

    #[test]
    fn rejection_is_recorded_for_status_display() {
        let mut book = LeaseBook::new();
        book.record_rejection(B, 7, format!("{:?}", RejectReason::LocalInput));
        assert_eq!(book.rejection(), Some((B, 7, "LocalInput")));
        book.clear_rejection();
        assert!(book.rejection().is_none());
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
            RejectReason::Reciprocal,
            RejectReason::StaleEpoch,
        ];
        for (index, reason) in reasons.iter().enumerate() {
            assert!(!reasons[..index].contains(reason));
        }
    }
}

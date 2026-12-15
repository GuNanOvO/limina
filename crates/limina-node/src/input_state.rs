use std::time::Duration;

use limina_config::ConflictMode;
use limina_ipc::{Reply, ReplyCode};
use limina_proto::{InputEvent, PeerId, Side};
use tokio::sync::oneshot;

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
    /// The platform can no longer guarantee a trusted input path, for example
    /// because UIPI blocks synthetic input. This state always fails closed.
    Blocked,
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

/// How long injected pointer motion attributes a following edge crossing to
/// the remote source. Local pointer activity after the injection overrides
/// the attribution.
pub const REMOTE_EDGE_WINDOW: Duration = Duration::from_millis(250);

/// How long local pointer activity keeps a crossing local. The local monitor
/// has to be quiet for this long before an edge report is trusted as remote;
/// a single local frame racing the injected motion must win.
pub const LOCAL_EDGE_QUIET: Duration = Duration::from_millis(300);

/// How long a target waits before acting on a remotely attributed edge. The
/// hold lets a local `LocalActivity` produced by the same physical motion
/// arrive first, so the attribution is re-read instead of trusting a stale
/// injection timestamp.
pub const EDGE_ATTRIBUTION_HOLD: Duration = Duration::from_millis(40);

/// True when the most recent pointer activity that reached this node was
/// remote injection, not a local device. `since_remote`/`since_local` are
/// elapsed times, so their ordering is the reverse of the event ordering.
/// A local pointer event inside `LOCAL_EDGE_QUIET` always wins.
pub fn remote_pointer_attributed(since_remote: Duration, since_local: Option<Duration>) -> bool {
    since_remote <= REMOTE_EDGE_WINDOW
        && since_local.is_none_or(|local| local >= LOCAL_EDGE_QUIET && since_remote <= local)
}

/// The source remembers the last handoff it committed or aborted. A retried
/// request with the same `(from, epoch, handoff_id)` is answered with a reject
/// instead of claiming a candidate again.
pub fn handoff_already_resolved(
    resolved: Option<(PeerId, u64, u64)>,
    from: PeerId,
    epoch: u64,
    handoff_id: u64,
) -> bool {
    resolved.is_some_and(|(resolved_from, resolved_epoch, resolved_id)| {
        resolved_from == from && resolved_epoch == epoch && resolved_id == handoff_id
    })
}

/// True when `peer`/`epoch` is the in-flight handoff candidate. A candidate
/// that rejects input or releases its provisional claim must abort the
/// handoff immediately instead of waiting for an ack that is now invalid.
pub fn handoff_candidate_matches(pending: Option<(PeerId, u64)>, peer: PeerId, epoch: u64) -> bool {
    pending.is_some_and(|(next, next_epoch)| next == peer && next_epoch == epoch)
}

/// Candidate correlation for `InputRejected`, whose epoch is the 32-bit wire
/// value. Lease epochs are 64-bit, so both ends must compare the truncated
/// value exactly as `lease_epoch_matches_wire` does.
pub fn handoff_candidate_matches_wire(
    pending: Option<(PeerId, u64)>,
    peer: PeerId,
    epoch: u32,
) -> bool {
    pending.is_some_and(|(next, next_epoch)| {
        next == peer && lease_epoch_matches_wire(next_epoch, epoch)
    })
}

/// Input events that represent pointer motion: `EV_REL` and `EV_ABS`.
pub fn is_pointer_motion(event: &InputEvent) -> bool {
    matches!(event.kind, 2 | 3)
}

/// A target asks its source to move the session to an adjacent node. The
/// target keeps this record until the source correlates a resolution with the
/// exact request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetHandoff {
    pub next: PeerId,
    pub epoch: u64,
    pub handoff_id: u64,
    pub deadline_ms: u64,
}

impl TargetHandoff {
    pub fn is_expired(self, now_ms: u64) -> bool {
        now_ms >= self.deadline_ms
    }

    /// A `LeaseHandoffReject` clears the request only when every correlator
    /// matches: the authenticated owner, this node as `from`, the candidate,
    /// the inbound epoch, and the target-generated id.
    #[allow(clippy::too_many_arguments)]
    pub fn matches_reject(
        self,
        transport_peer: PeerId,
        owner: PeerId,
        local: PeerId,
        from: PeerId,
        to: PeerId,
        epoch: u64,
        handoff_id: u64,
    ) -> bool {
        owner == transport_peer
            && from == local
            && self.next == to
            && self.epoch == epoch
            && self.handoff_id == handoff_id
    }
}

/// Target-side bookkeeping for a pending `LeaseHandoff` plus the bridge reply
/// it is holding. KWin disarms its edge gate as soon as the D-Bus call returns
/// accepted, so the reply must stay outstanding until the source commits the
/// retarget (release) or rejects it. Every clearing path answers the held
/// reply: there is no silent-drop route.
#[derive(Default)]
pub struct TargetHandoffSlot {
    pending: Option<(TargetHandoff, oneshot::Sender<Reply>)>,
}

impl TargetHandoffSlot {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending(&self) -> Option<TargetHandoff> {
        self.pending.as_ref().map(|(handoff, _)| *handoff)
    }

    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Hold `reply` for `handoff`, to be answered when the source resolves the
    /// request. If another request is already outstanding, the new reply is
    /// handed back to the caller, which answers it non-ok so the bridge stays
    /// retryable while the first request finishes.
    #[allow(clippy::result_large_err)]
    pub fn begin(
        &mut self,
        handoff: TargetHandoff,
        reply: oneshot::Sender<Reply>,
    ) -> Result<(), oneshot::Sender<Reply>> {
        if self.pending.is_some() {
            return Err(reply);
        }
        self.pending = Some((handoff, reply));
        Ok(())
    }

    /// The source committed the retarget and released this node. Accepting the
    /// held reply disarms the edge gate because the pointer has moved on.
    pub fn resolve_accepted(&mut self) -> bool {
        let Some((_, reply)) = self.pending.take() else {
            return false;
        };
        let _ = reply.send(Reply::ok("focus moved", None));
        true
    }

    /// The handoff failed, timed out, or was superseded. Releasing the held
    /// reply non-ok keeps the bridge armed so the user can retry from the edge.
    pub fn reject(&mut self, reason: &str) -> bool {
        let Some((_, reply)) = self.pending.take() else {
            return false;
        };
        let _ = reply.send(Reply::coded(
            ReplyCode::EntryEdgeSuppressed,
            format!("handoff failed: {reason}; edge stays armed"),
        ));
        true
    }
}

/// Why a `LeaseHandoff` request was refused. The variant name is sent back in
/// `LeaseHandoffReject.reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffRejectReason {
    WrongOwner,
    SelfTarget,
    NoSession,
    NotCurrentTarget,
    StaleEpoch,
    NextUnreachable,
}

/// Validate a target's request to retarget the local session. The transport
/// peer is checked by the caller; everything else that can be decided without
/// mutable state lives here.
pub fn validate_handoff_request(
    local: PeerId,
    owner: PeerId,
    from: PeerId,
    to: PeerId,
    epoch: u64,
    next_connected: bool,
    outbound: Option<OutboundLease>,
) -> Result<(), HandoffRejectReason> {
    if owner != local {
        return Err(HandoffRejectReason::WrongOwner);
    }
    if to == local || to == from {
        return Err(HandoffRejectReason::SelfTarget);
    }
    let Some(outbound) = outbound.filter(|lease| lease.state == OutboundState::Active) else {
        return Err(HandoffRejectReason::NoSession);
    };
    if outbound.target != from {
        return Err(HandoffRejectReason::NotCurrentTarget);
    }
    if outbound.epoch != epoch {
        return Err(HandoffRejectReason::StaleEpoch);
    }
    if !next_connected {
        return Err(HandoffRejectReason::NextUnreachable);
    }
    Ok(())
}

/// Bound on physical input buffered while a handoff waits for its ack.
pub const HANDOFF_BUFFER_LIMIT: usize = 2048;

/// Append one complete input frame to the source's handoff buffer. Pointer
/// frames are the first thing dropped when the buffer fills; held keys and
/// their order survive so a slow handoff never leaves a key stuck down.
pub fn push_handoff_events(buffer: &mut Vec<InputEvent>, frame: Vec<InputEvent>) {
    buffer.extend(frame);
    if buffer.len() <= HANDOFF_BUFFER_LIMIT {
        return;
    }
    let excess = buffer.len() - HANDOFF_BUFFER_LIMIT;
    let mut kept = Vec::with_capacity(HANDOFF_BUFFER_LIMIT);
    let mut dropped = 0;
    for event in buffer.drain(..) {
        if dropped < excess && matches!(event.kind, 0 | 2) {
            dropped += 1;
            continue;
        }
        kept.push(event);
    }
    if kept.len() > HANDOFF_BUFFER_LIMIT {
        let overflow = kept.len() - HANDOFF_BUFFER_LIMIT;
        kept.drain(..overflow);
    }
    *buffer = kept;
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

/// What an edge crossing means on a node that currently has an inbound
/// session. The entry edge is suppressed only before it is armed; once armed
/// it is a normal crossing, so it can hand off to a neighbour that is not the
/// source (for example D's entry edge back toward C).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeDecision {
    Suppressed,
    ReturnToSource,
    RequestHandoff,
}

pub fn target_edge_decision(
    entry_edge: Option<Side>,
    entry_armed: bool,
    side: Side,
    source: PeerId,
    target: PeerId,
) -> EdgeDecision {
    if entry_edge == Some(side) && !entry_armed {
        return EdgeDecision::Suppressed;
    }
    if target == source {
        EdgeDecision::ReturnToSource
    } else {
        EdgeDecision::RequestHandoff
    }
}

/// A target accepted a claim. `cancelled_outbound` is set when deterministic
/// arbitration gave a reciprocal claim to the smaller peer id; the caller
/// must release that outbound direction so the pair converges on one owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimAccepted {
    pub inbound: InboundLease,
    pub cancelled_outbound: Option<OutboundLease>,
}

/// Whether real local physical activity should revoke the current inbound
/// lease. Blend mode lets local and remote input coexist; exclusive mode
/// preserves keyboard preemption and the pointer/handoff policy.
pub fn local_input_preempts_inbound(
    mode: ConflictMode,
    key: bool,
    pointer_preempts: bool,
    pointer_cancels_handoff: bool,
) -> bool {
    match mode {
        ConflictMode::LocalExclusive => key || pointer_preempts || pointer_cancels_handoff,
        ConflictMode::BlendConcurrent => false,
    }
}

/// Per-node lease book: at most one outbound lease and either one inbound
/// lease (exclusive mode) or one per distinct remote source (blend mode),
/// plus the last rejection and a bounded cooldown after local input preempts
/// a lease. Both directions are independent; only a direct reciprocal pair is
/// refused.
#[derive(Debug, Default)]
pub struct LeaseBook {
    outbound: Option<OutboundLease>,
    inbounds: Vec<InboundLease>,
    rejection: Option<(PeerId, u64, String)>,
    cooldown_until_ms: Option<u64>,
    conflict_mode: ConflictMode,
}

impl LeaseBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_conflict_mode(mode: ConflictMode) -> Self {
        Self {
            conflict_mode: mode,
            ..Self::default()
        }
    }

    pub fn set_conflict_mode(&mut self, mode: ConflictMode) {
        self.conflict_mode = mode;
    }

    pub fn conflict_mode(&self) -> ConflictMode {
        self.conflict_mode
    }

    pub fn outbound(&self) -> Option<OutboundLease> {
        self.outbound
    }

    /// Compatibility accessor for older single-inbound callers. Multi-source
    /// callers should use `inbounds` or `inbound_for`.
    pub fn inbound(&self) -> Option<InboundLease> {
        self.inbounds.first().copied()
    }

    pub fn inbounds(&self) -> &[InboundLease] {
        &self.inbounds
    }

    pub fn inbound_for(&self, source: PeerId) -> Option<InboundLease> {
        self.inbounds
            .iter()
            .copied()
            .find(|lease| lease.source == source)
    }

    pub fn has_active_inbound(&self, now_ms: u64) -> bool {
        self.inbounds.iter().any(|lease| !lease.is_expired(now_ms))
    }

    pub fn take_expired_inbounds(&mut self, now_ms: u64) -> Vec<InboundLease> {
        let mut expired = Vec::new();
        self.inbounds.retain(|lease| {
            if lease.is_expired(now_ms) {
                expired.push(*lease);
                false
            } else {
                true
            }
        });
        expired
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
        self.inbounds.clear();
        self.cooldown_until_ms = None;
    }

    pub fn reset(&mut self) {
        self.clear_leases();
        self.rejection = None;
    }

    /// Start a new claim. Only one outbound lease may exist per node; a stale
    /// expired one is replaced. The new lease stays provisional until the
    /// target acknowledges it. A node that is currently a target never opens
    /// its own outbound chain.
    pub fn begin_outbound(
        &mut self,
        target: PeerId,
        epoch: u64,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<OutboundLease, RejectReason> {
        self.inbounds.retain(|lease| !lease.is_expired(now_ms));
        if !self.inbounds.is_empty() {
            return Err(RejectReason::LeaseBusy);
        }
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

    /// Atomically move the session to the acknowledged handoff candidate. The
    /// previous lease stays authoritative (and receives no input) until this
    /// call. Returns the new active lease and the replaced one so the caller
    /// can release the old target.
    pub fn replace_outbound(
        &mut self,
        target: PeerId,
        epoch: u64,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<(OutboundLease, OutboundLease), RejectReason> {
        let Some(previous) = self.outbound else {
            return Err(RejectReason::NoLease);
        };
        if previous.is_expired(now_ms) {
            self.outbound = None;
            return Err(RejectReason::LeaseExpired);
        }
        if target == previous.target {
            return Err(RejectReason::NotTarget);
        }
        let lease = OutboundLease {
            target,
            epoch,
            state: OutboundState::Active,
            expires_at_ms: now_ms.saturating_add(ttl_ms),
        };
        self.outbound = Some(lease);
        Ok((lease, previous))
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

    /// Target-side claim arbitration. `LocalExclusive` allows one inbound
    /// source and refuses a second with `LeaseBusy`; `BlendConcurrent` keeps
    /// one independent lease per distinct source. A reciprocal outbound pair
    /// is resolved by peer id as before.
    pub fn accept_claim(
        &mut self,
        local: PeerId,
        source: PeerId,
        epoch: u64,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<ClaimAccepted, RejectReason> {
        let mode = self.conflict_mode;
        self.accept_claim_with_mode(local, source, epoch, now_ms, ttl_ms, mode)
    }

    pub fn accept_claim_with_mode(
        &mut self,
        local: PeerId,
        source: PeerId,
        epoch: u64,
        now_ms: u64,
        ttl_ms: u64,
        mode: ConflictMode,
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
        let existing = self
            .inbounds
            .iter()
            .position(|lease| lease.source == source);
        if let Some(index) = existing {
            if self.inbounds[index].is_expired(now_ms) {
                self.inbounds.remove(index);
            }
        }
        let existing = self
            .inbounds
            .iter()
            .position(|lease| lease.source == source);
        if let Some(index) = existing {
            if epoch < self.inbounds[index].epoch {
                return Err(RejectReason::StaleEpoch);
            }
        }
        if mode == ConflictMode::LocalExclusive
            && self
                .inbounds
                .iter()
                .any(|lease| lease.source != source && !lease.is_expired(now_ms))
        {
            return Err(RejectReason::LeaseBusy);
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
            } else {
                // Role exclusivity: a node that is operating a target may not
                // become another session's target at the same time.
                return Err(RejectReason::LeaseBusy);
            }
        }
        let inbound = InboundLease {
            source,
            epoch,
            expires_at_ms: now_ms.saturating_add(ttl_ms),
        };
        if let Some(index) = existing {
            self.inbounds[index] = inbound;
        } else {
            self.inbounds.push(inbound);
        }
        Ok(ClaimAccepted {
            inbound,
            cancelled_outbound,
        })
    }

    /// Reduce active inbound leases to one for strict exclusive mode. Expired
    /// leases and all extra active sources are returned for notification.
    pub fn enforce_single_inbound(&mut self, now_ms: u64) -> Vec<InboundLease> {
        let mut kept = None;
        let mut removed = Vec::new();
        for lease in std::mem::take(&mut self.inbounds) {
            if lease.is_expired(now_ms) {
                removed.push(lease);
            } else if kept.is_none() {
                kept = Some(lease);
            } else {
                removed.push(lease);
            }
        }
        if let Some(lease) = kept {
            self.inbounds.push(lease);
        }
        removed
    }

    pub fn refresh_inbound(
        &mut self,
        source: PeerId,
        epoch: u64,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Option<InboundLease> {
        let index = self
            .inbounds
            .iter()
            .position(|lease| lease.source == source && lease.epoch == epoch)?;
        let lease = InboundLease {
            expires_at_ms: now_ms.saturating_add(ttl_ms),
            ..self.inbounds[index]
        };
        self.inbounds[index] = lease;
        Some(lease)
    }

    pub fn inbound_allows(
        &self,
        source: PeerId,
        epoch: u64,
        now_ms: u64,
    ) -> Result<InboundLease, RejectReason> {
        if self.inbounds.is_empty() {
            return Err(RejectReason::NoLease);
        }
        let Some(lease) = self.inbounds.iter().find(|lease| lease.source == source) else {
            return Err(RejectReason::SourceMismatch);
        };
        if lease.is_expired(now_ms) {
            return Err(RejectReason::LeaseExpired);
        }
        if lease.epoch != epoch {
            return Err(RejectReason::NoLease);
        }
        Ok(*lease)
    }

    /// Clear every inbound lease. Returns the first for compatibility with
    /// single-lease callers; use `clear_inbounds` to notify all sources.
    pub fn clear_inbound(&mut self) -> Option<InboundLease> {
        let mut leases = self.clear_inbounds();
        if leases.is_empty() {
            None
        } else {
            Some(leases.remove(0))
        }
    }

    pub fn clear_inbounds(&mut self) -> Vec<InboundLease> {
        std::mem::take(&mut self.inbounds)
    }

    pub fn clear_inbound_if(&mut self, source: PeerId, epoch: u64) -> Option<InboundLease> {
        let index = self
            .inbounds
            .iter()
            .position(|lease| lease.source == source && lease.epoch == epoch)?;
        Some(self.inbounds.remove(index))
    }

    /// Local physical input always wins on a target in exclusive mode. The
    /// source is told why through `InputRejected`; the target keeps local
    /// focus.
    pub fn revoke_inbound_for_local_input(
        &mut self,
        now_ms: u64,
        cooldown_ms: u64,
    ) -> Option<InboundLease> {
        let mut leases = self.revoke_inbounds_for_local_input(now_ms, cooldown_ms);
        if leases.is_empty() {
            None
        } else {
            Some(leases.remove(0))
        }
    }

    pub fn revoke_inbounds_for_local_input(
        &mut self,
        now_ms: u64,
        cooldown_ms: u64,
    ) -> Vec<InboundLease> {
        let leases = std::mem::take(&mut self.inbounds);
        if !leases.is_empty() && cooldown_ms > 0 {
            self.cooldown_until_ms = Some(now_ms.saturating_add(cooldown_ms));
        }
        leases
    }

    /// Apply the configured local/remote conflict policy. `BlendConcurrent`
    /// leaves every inbound lease and cooldown untouched.
    pub fn revoke_inbound_for_local_activity(
        &mut self,
        mode: ConflictMode,
        key: bool,
        pointer_preempts: bool,
        pointer_cancels_handoff: bool,
        now_ms: u64,
        cooldown_ms: u64,
    ) -> Option<InboundLease> {
        let mut leases = self.revoke_inbounds_for_local_activity(
            mode,
            key,
            pointer_preempts,
            pointer_cancels_handoff,
            now_ms,
            cooldown_ms,
        );
        if leases.is_empty() {
            None
        } else {
            Some(leases.remove(0))
        }
    }

    pub fn revoke_inbounds_for_local_activity(
        &mut self,
        mode: ConflictMode,
        key: bool,
        pointer_preempts: bool,
        pointer_cancels_handoff: bool,
        now_ms: u64,
        cooldown_ms: u64,
    ) -> Vec<InboundLease> {
        if !local_input_preempts_inbound(mode, key, pointer_preempts, pointer_cancels_handoff) {
            return Vec::new();
        }
        self.revoke_inbounds_for_local_input(now_ms, cooldown_ms)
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
    /// The authenticated remote-unlock source continues after unlock until a
    /// lock/session/network/teardown reset clears it.
    Kept { source: PeerId },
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

    /// Keep the authenticated remote-unlock source after unlock without a
    /// timeout until an explicit lock/session/network/teardown reset.
    pub fn keep_after_unlock(&mut self, source: PeerId) {
        *self = Self::Kept { source };
    }

    /// Clear only a kept continuity, preserving bounded Grace/Expired state.
    pub fn clear_kept(&mut self) {
        if matches!(self, Self::Kept { .. }) {
            *self = Self::Normal;
        }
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
            UnlockContinuity::Kept { source: allowed } => {
                if source == allowed {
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
        PlatformSession::Inactive | PlatformSession::Unknown | PlatformSession::Blocked => {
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
        // A target relays injected pointer motion to its source regardless of
        // its own capture intent; capture off only stops local physical input.
        InputOrigin::RemoteRelay => Ok(()),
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
        PlatformSession::Inactive | PlatformSession::Unknown | PlatformSession::Blocked => {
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
        assert_eq!(
            route_remote_input(
                NetworkPresence::Active,
                PlatformSession::Blocked,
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
        assert!(!inbound_allowed(
            NetworkPresence::Active,
            PlatformSession::Blocked,
            false
        ));
        assert!(
            !inbound_allowed(NetworkPresence::Active, PlatformSession::Blocked, true),
            "a blocked platform session must fail closed even for remote unlock"
        );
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
            Ok(())
        );
        assert_eq!(
            edge_allowed(
                NetworkPresence::Active,
                CaptureIntent::Off,
                InputOrigin::RemoteRelay
            ),
            Ok(())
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
    fn role_exclusivity_refuses_a_second_role() {
        // A node operating a target may not also become another session's
        // target: there is no multi-hop chain.
        let mut book = LeaseBook::new();
        book.begin_outbound(C, 3, 0, 100).expect("outbound");
        assert_eq!(
            book.accept_claim(B, A, 4, 10, 100),
            Err(RejectReason::LeaseBusy)
        );
        assert_eq!(book.outbound().map(|lease| lease.target), Some(C));
        assert!(book.inbound().is_none());

        // A node already acting as a target may not open its own outbound.
        let mut book = LeaseBook::new();
        book.accept_claim(B, A, 4, 0, 100).expect("claim");
        assert_eq!(
            book.begin_outbound(C, 5, 10, 100),
            Err(RejectReason::LeaseBusy)
        );
        assert!(book.outbound().is_none());
    }

    #[test]
    fn entry_edge_hands_off_to_a_neighbour_after_arming() {
        // D entered from C (its left edge) and is controlled by A. Crossing the
        // entry edge back toward C must ask A to retarget to C; it must not be
        // suppressed just because C is not the session source.
        assert_eq!(
            target_edge_decision(Some(Side::Left), true, Side::Left, A, C),
            EdgeDecision::RequestHandoff
        );
        // Before arming the same crossing is suppressed: the warp must not
        // bounce the lease back on the first compositor report.
        assert_eq!(
            target_edge_decision(Some(Side::Left), false, Side::Left, A, C),
            EdgeDecision::Suppressed
        );
        // An armed entry edge toward the source is the direct return.
        assert_eq!(
            target_edge_decision(Some(Side::Left), true, Side::Left, A, A),
            EdgeDecision::ReturnToSource
        );
        assert_eq!(
            target_edge_decision(Some(Side::Left), false, Side::Left, A, A),
            EdgeDecision::Suppressed
        );
        // A different edge is a normal crossing even before arming.
        assert_eq!(
            target_edge_decision(Some(Side::Left), false, Side::Right, A, C),
            EdgeDecision::RequestHandoff
        );
        assert_eq!(
            target_edge_decision(Some(Side::Left), false, Side::Right, A, A),
            EdgeDecision::ReturnToSource
        );
        assert_eq!(
            target_edge_decision(None, false, Side::Top, A, C),
            EdgeDecision::RequestHandoff
        );
    }

    #[test]
    fn replace_outbound_swaps_the_target_and_returns_the_previous_lease() {
        let mut book = LeaseBook::new();
        book.begin_outbound(B, 7, 100, 100).expect("claim");
        let first = book.activate_outbound(B, 7, 110, 100).expect("ack");
        assert_eq!(first.target, B);

        let (current, previous) = book.replace_outbound(C, 9, 120, 100).expect("replace");
        assert_eq!(current.target, C);
        assert_eq!(current.epoch, 9);
        assert_eq!(current.state, OutboundState::Active);
        assert_eq!(current.expires_at_ms, 220);
        assert_eq!(previous, first);
        assert_eq!(book.outbound(), Some(current));

        // The old target no longer owns the outbound slot.
        assert!(book.clear_outbound_if(B, 7).is_none());
        assert!(book.clear_outbound_if(C, 9).is_some());
    }

    #[test]
    fn replace_outbound_requires_an_unexpired_session_and_a_new_target() {
        let mut book = LeaseBook::new();
        assert_eq!(
            book.replace_outbound(B, 2, 10, 100),
            Err(RejectReason::NoLease)
        );

        book.begin_outbound(B, 7, 100, 50).expect("claim");
        book.activate_outbound(B, 7, 100, 50).expect("ack");
        assert_eq!(
            book.replace_outbound(B, 8, 120, 50),
            Err(RejectReason::NotTarget)
        );
        assert_eq!(
            book.replace_outbound(C, 8, 150, 50),
            Err(RejectReason::LeaseExpired)
        );
        assert!(book.outbound().is_none());
    }

    #[test]
    fn handoff_request_validation_checks_the_live_session() {
        let mut book = LeaseBook::new();
        book.begin_outbound(B, 7, 100, 100).expect("claim");
        let active = book.activate_outbound(B, 7, 100, 100).expect("ack");

        assert_eq!(
            validate_handoff_request(B, B, B, C, 7, true, Some(active)),
            Ok(())
        );
        assert_eq!(
            validate_handoff_request(B, A, B, C, 7, true, Some(active)),
            Err(HandoffRejectReason::WrongOwner)
        );
        assert_eq!(
            validate_handoff_request(B, B, B, B, 7, true, Some(active)),
            Err(HandoffRejectReason::SelfTarget)
        );
        assert_eq!(
            validate_handoff_request(B, B, B, C, 7, true, None),
            Err(HandoffRejectReason::NoSession)
        );
        assert_eq!(
            validate_handoff_request(
                B,
                B,
                B,
                C,
                7,
                true,
                Some(OutboundLease {
                    state: OutboundState::Provisional,
                    ..active
                })
            ),
            Err(HandoffRejectReason::NoSession)
        );
        assert_eq!(
            validate_handoff_request(B, B, C, B, 7, true, Some(active)),
            Err(HandoffRejectReason::SelfTarget)
        );
        assert_eq!(
            validate_handoff_request(B, B, A, C, 7, true, Some(active)),
            Err(HandoffRejectReason::NotCurrentTarget)
        );
        assert_eq!(
            validate_handoff_request(B, B, B, C, 6, true, Some(active)),
            Err(HandoffRejectReason::StaleEpoch)
        );
        assert_eq!(
            validate_handoff_request(B, B, B, C, 7, false, Some(active)),
            Err(HandoffRejectReason::NextUnreachable)
        );
    }

    #[test]
    fn handoff_reject_needs_the_authenticated_owner_and_full_correlators() {
        let pending = TargetHandoff {
            next: C,
            epoch: 11,
            handoff_id: 42,
            deadline_ms: 1_000,
        };
        assert!(pending.matches_reject(A, A, B, B, C, 11, 42));
        // Spoofed transport peer, wrong owner, wrong from/to/epoch/id all fail.
        assert!(!pending.matches_reject(C, A, B, B, C, 11, 42));
        assert!(!pending.matches_reject(A, C, B, B, C, 11, 42));
        assert!(!pending.matches_reject(A, A, B, C, C, 11, 42));
        assert!(!pending.matches_reject(A, A, B, B, A, 11, 42));
        assert!(!pending.matches_reject(A, A, B, B, C, 10, 42));
        assert!(!pending.matches_reject(A, A, B, B, C, 11, 41));
        assert!(!pending.is_expired(999));
        assert!(pending.is_expired(1_000));
    }

    #[test]
    fn remote_attribution_needs_a_recent_injection_after_local_activity() {
        let window = REMOTE_EDGE_WINDOW;
        let just_now = Duration::from_millis(10);
        assert!(remote_pointer_attributed(just_now, None));
        assert!(remote_pointer_attributed(window, None));
        assert!(!remote_pointer_attributed(
            window + Duration::from_millis(1),
            None
        ));
        // A local pointer event newer than the injection overrides it.
        assert!(!remote_pointer_attributed(
            Duration::from_millis(80),
            Some(Duration::from_millis(20))
        ));
        // A local event inside LOCAL_EDGE_QUIET also overrides an older
        // injection; the monitor must be quiet before remote attribution.
        assert!(!remote_pointer_attributed(
            Duration::from_millis(20),
            Some(Duration::from_millis(80))
        ));
        assert!(!remote_pointer_attributed(
            Duration::from_millis(20),
            Some(LOCAL_EDGE_QUIET - Duration::from_millis(1))
        ));
        assert!(remote_pointer_attributed(
            Duration::from_millis(20),
            Some(LOCAL_EDGE_QUIET)
        ));
        // Newer injection after a stale local event wins.
        assert!(remote_pointer_attributed(
            Duration::from_millis(10),
            Some(Duration::from_millis(2_000))
        ));
        // The injection itself still has to sit inside the remote window.
        assert!(!remote_pointer_attributed(
            window + Duration::from_millis(1),
            Some(Duration::from_millis(2_000))
        ));
    }

    #[test]
    fn resolved_handoff_ids_suppress_a_replayed_request() {
        let resolved = Some((B, 11, 42));
        assert!(handoff_already_resolved(resolved, B, 11, 42));
        assert!(!handoff_already_resolved(resolved, C, 11, 42));
        assert!(!handoff_already_resolved(resolved, B, 10, 42));
        assert!(!handoff_already_resolved(resolved, B, 11, 41));
        assert!(!handoff_already_resolved(None, B, 11, 42));
    }

    #[test]
    fn handoff_candidate_matching_uses_the_claimed_epoch() {
        let pending = Some((C, 12));
        assert!(handoff_candidate_matches(pending, C, 12));
        assert!(!handoff_candidate_matches(pending, C, 11));
        assert!(!handoff_candidate_matches(pending, B, 12));
        assert!(!handoff_candidate_matches(None, C, 12));

        // Rejections carry the truncated epoch; a full 64-bit epoch must
        // still correlate through the same value the target received.
        let wide = Some((C, u64::from(u32::MAX) + 7));
        assert!(handoff_candidate_matches_wire(wide, C, 6));
        assert!(!handoff_candidate_matches_wire(wide, C, 7));
        assert!(!handoff_candidate_matches_wire(wide, B, 6));
        assert!(!handoff_candidate_matches_wire(None, C, 6));
    }

    #[test]
    fn deferred_edge_reply_is_held_until_the_source_resolves_it() {
        let pending = TargetHandoff {
            next: C,
            epoch: 11,
            handoff_id: 42,
            deadline_ms: 1_000,
        };

        // Accepted: the held reply is only sent when the source releases the
        // old target, so KWin cannot disarm before the commit.
        let mut slot = TargetHandoffSlot::new();
        let (reply, mut resolved) = tokio::sync::oneshot::channel();
        assert!(slot.begin(pending, reply).is_ok());
        assert_eq!(slot.pending(), Some(pending));
        assert!(resolved.try_recv().is_err());
        assert!(slot.resolve_accepted());
        let reply = resolved.try_recv().expect("accepted reply");
        assert!(reply.ok);
        assert_eq!(reply.message, "focus moved");
        assert!(!slot.is_pending());

        // Failed: the bridge receives a non-ok coded reply and stays armed.
        let mut slot = TargetHandoffSlot::new();
        let (reply, mut failed) = tokio::sync::oneshot::channel();
        assert!(slot.begin(pending, reply).is_ok());
        assert!(slot.reject("candidate rejected"));
        let reply = failed.try_recv().expect("rejected reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::EntryEdgeSuppressed));
        assert!(reply.message.contains("edge stays armed"));
        assert!(!slot.is_pending());

        // A second request cannot displace the held reply; it is returned so
        // the caller can answer it non-ok without leaking the first one.
        let mut slot = TargetHandoffSlot::new();
        let (first, mut first_rx) = tokio::sync::oneshot::channel::<Reply>();
        assert!(slot.begin(pending, first).is_ok());
        let (second, _second_rx) = tokio::sync::oneshot::channel::<Reply>();
        assert!(slot.begin(pending, second).is_err());
        assert!(first_rx.try_recv().is_err());
        assert!(slot.reject("superseded"));
        assert!(!first_rx.try_recv().expect("first reply").ok);
    }

    #[test]
    fn handoff_buffer_drops_old_pointer_frames_and_keeps_keys() {
        let key = |code| InputEvent {
            kind: 1,
            code,
            value: 1,
        };
        let motion = |code| InputEvent {
            kind: 2,
            code,
            value: 3,
        };
        let syn = InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        };
        let mut buffer = Vec::new();
        push_handoff_events(
            &mut buffer,
            vec![key(30), motion(0), syn, key(31), motion(1), syn],
        );
        assert_eq!(buffer.len(), 6);

        // Fill past the cap with pointer frames; the held keys survive.
        let mut buffer = Vec::new();
        push_handoff_events(&mut buffer, vec![key(30), motion(0), syn]);
        let mut flood = Vec::with_capacity(HANDOFF_BUFFER_LIMIT);
        for _ in 0..HANDOFF_BUFFER_LIMIT {
            flood.push(motion(0));
        }
        flood.push(syn);
        push_handoff_events(&mut buffer, flood);
        assert_eq!(buffer.len(), HANDOFF_BUFFER_LIMIT);
        assert_eq!(buffer[0], key(30));
        assert!(buffer.iter().any(|event| event.kind == 1));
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
    fn blend_mode_keeps_inbound_lease_and_cooldown_on_local_activity() {
        let mut book = LeaseBook::new();
        book.accept_claim(B, A, 4, 100, 100).expect("claim");
        for (key, pointer_preempts, pointer_cancels_handoff) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            assert_eq!(
                book.revoke_inbound_for_local_activity(
                    ConflictMode::BlendConcurrent,
                    key,
                    pointer_preempts,
                    pointer_cancels_handoff,
                    120,
                    50
                ),
                None
            );
            assert!(book.inbound_allows(A, 4, 121).is_ok());
            assert_eq!(book.cooldown_until_ms(), None);
        }
        assert!(
            book.revoke_inbound_for_local_activity(
                ConflictMode::LocalExclusive,
                true,
                false,
                false,
                130,
                50
            )
            .is_some()
        );
        assert_eq!(book.cooldown_until_ms(), Some(180));
    }

    #[test]
    fn blend_mode_allows_concurrent_sources_and_isolates_refresh_and_expiry() {
        let mut book = LeaseBook::with_conflict_mode(ConflictMode::BlendConcurrent);
        book.accept_claim(B, A, 4, 100, 100).expect("A claim");
        book.accept_claim(B, C, 5, 100, 100).expect("C claim");
        assert_eq!(book.inbounds().len(), 2);
        assert_eq!(
            book.inbound_allows(A, 4, 110),
            Ok(book.inbound_for(A).unwrap())
        );
        assert_eq!(
            book.inbound_allows(C, 5, 110),
            Ok(book.inbound_for(C).unwrap())
        );

        let refreshed = book.refresh_inbound(A, 4, 150, 200).expect("A refresh");
        assert_eq!(refreshed.expires_at_ms, 350);
        assert_eq!(
            book.inbound_for(C).map(|lease| lease.expires_at_ms),
            Some(200)
        );
        assert!(book.inbound_allows(A, 4, 210).is_ok());
        assert_eq!(
            book.inbound_allows(C, 5, 210),
            Err(RejectReason::LeaseExpired)
        );
        let expired = book.take_expired_inbounds(210);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].source, C);
        assert!(book.inbound_allows(A, 4, 210).is_ok());

        assert_eq!(
            book.clear_inbound_if(A, 3),
            None,
            "stale epoch does not clear another lease"
        );
        assert!(book.clear_inbound_if(A, 4).is_some());
        assert!(book.inbounds().is_empty());
    }

    #[test]
    fn exclusive_mode_refuses_a_second_distinct_inbound_source() {
        let mut book = LeaseBook::new();
        book.accept_claim(B, A, 4, 100, 100).expect("A claim");
        assert_eq!(
            book.accept_claim(B, C, 5, 110, 100),
            Err(RejectReason::LeaseBusy)
        );
        assert_eq!(book.inbounds().len(), 1);
        assert_eq!(book.inbound().map(|lease| lease.source), Some(A));
        assert!(book.inbound_for(C).is_none());
    }

    #[test]
    fn blend_local_activity_leaves_all_inbound_leases_and_clear_all_works() {
        let mut book = LeaseBook::with_conflict_mode(ConflictMode::BlendConcurrent);
        book.accept_claim(B, A, 4, 100, 100).expect("A claim");
        book.accept_claim(B, C, 5, 100, 100).expect("C claim");
        assert!(
            book.revoke_inbounds_for_local_activity(
                ConflictMode::BlendConcurrent,
                true,
                true,
                true,
                120,
                50,
            )
            .is_empty()
        );
        assert_eq!(book.inbounds().len(), 2);
        assert_eq!(book.cooldown_until_ms(), None);
        let cleared = book.clear_inbounds();
        assert_eq!(cleared.len(), 2);
        assert!(book.inbounds().is_empty());
    }

    #[test]
    fn exclusive_pointer_policy_still_honors_preempts_and_handoff_cancel() {
        assert!(!local_input_preempts_inbound(
            ConflictMode::LocalExclusive,
            false,
            false,
            false
        ));
        assert!(local_input_preempts_inbound(
            ConflictMode::LocalExclusive,
            false,
            true,
            false
        ));
        assert!(local_input_preempts_inbound(
            ConflictMode::LocalExclusive,
            false,
            false,
            true
        ));
        assert!(local_input_preempts_inbound(
            ConflictMode::LocalExclusive,
            true,
            false,
            false
        ));
        assert!(!local_input_preempts_inbound(
            ConflictMode::BlendConcurrent,
            true,
            true,
            true
        ));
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

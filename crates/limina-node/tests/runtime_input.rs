use limina_mesh::MeshMessage;
use limina_node::hex;
use limina_node::input_state::{
    CaptureIntent, InputOrigin, LeasePolicy, NetworkPresence, PlatformSession, RejectReason,
    TargetLeaseState, edge_allowed, inbound_allowed, rejection_targets_local,
};
use limina_proto::PeerId;

const A: PeerId = PeerId([0xaa; 16]);
const B: PeerId = PeerId([0xbb; 16]);
const TTL_MS: u64 = 300_000;

struct RuntimeNode {
    local: PeerId,
    presence: NetworkPresence,
    capture: CaptureIntent,
    session: PlatformSession,
    focus_local: bool,
    focus: Option<PeerId>,
    lease: TargetLeaseState,
    captured: bool,
    generation: u64,
    held: Vec<u16>,
}

impl RuntimeNode {
    fn new(local: PeerId) -> Self {
        Self {
            local,
            presence: NetworkPresence::Active,
            capture: CaptureIntent::Off,
            session: PlatformSession::Allowed,
            focus_local: true,
            focus: None,
            lease: TargetLeaseState::new(LeasePolicy::LocalPriority),
            captured: false,
            generation: 1,
            held: Vec::new(),
        }
    }

    fn receive_focus(&mut self, source: PeerId, generation: u64, now_ms: u64) {
        self.focus_local = true;
        self.focus = None;
        let _ = self
            .lease
            .try_acquire(self.local, source, generation, now_ms, TTL_MS);
    }

    fn accept_input(&self, source: PeerId, now_ms: u64, remote_lock_allowed: bool) -> bool {
        inbound_allowed(self.presence, self.session, remote_lock_allowed)
            && self.lease.inbound(source, now_ms).is_ok()
    }

    fn edge(&self, now_ms: u64) -> Result<(), RejectReason> {
        let origin = if self.capture == CaptureIntent::Off && self.lease.is_active(now_ms) {
            InputOrigin::LocalInjectedReturn
        } else {
            InputOrigin::LocalPhysical
        };
        edge_allowed(self.presence, self.capture, origin)
    }

    fn reject(&self, source: PeerId, epoch: u32, seq: u32) -> MeshMessage {
        MeshMessage::InputRejected {
            source: hex(&source.0),
            epoch,
            seq,
            reason: "NoLease".to_owned(),
        }
    }

    fn receive_rejection(&mut self, peer: PeerId, message: MeshMessage) -> bool {
        let MeshMessage::InputRejected { source, epoch, .. } = message else {
            return false;
        };
        if !rejection_targets_local(&source, self.local)
            || self.focus != Some(peer)
            || epoch != self.generation as u32
        {
            return false;
        }
        self.focus = None;
        self.focus_local = true;
        self.captured = false;
        self.held.clear();
        self.lease.clear();
        true
    }

    fn preempt_local(
        &mut self,
        key: bool,
        pointer_preempts: bool,
        now: u64,
        cooldown_ms: u64,
    ) -> Option<PeerId> {
        if !key && !pointer_preempts {
            return None;
        }
        let lease = self.lease.lease()?;
        self.lease.revoke_for_local_input(now, cooldown_ms)?;
        self.captured = false;
        self.held.clear();
        Some(lease.source)
    }

    fn suspend(&mut self) -> bool {
        if self.capture == CaptureIntent::Off && !self.captured {
            return false;
        }
        self.capture = CaptureIntent::Off;
        self.captured = false;
        true
    }
}

#[test]
fn target_rejection_reaches_the_source_and_reclaims_it() {
    let target = RuntimeNode::new(B);
    let message = target.reject(A, 1, 7);

    let mut source = RuntimeNode::new(A);
    source.capture = CaptureIntent::On;
    source.captured = true;
    source.focus = Some(B);

    assert!(source.receive_rejection(B, message));
    assert_eq!(source.focus, None);
    assert!(!source.captured);
}

#[test]
fn capture_off_target_accepts_relay_and_returns() {
    let mut target = RuntimeNode::new(B);
    target.capture = CaptureIntent::Off;

    target.receive_focus(A, 1, 100);
    assert!(target.accept_input(A, 101, false));
    assert_eq!(target.edge(101), Ok(()));
}

#[test]
fn capture_off_target_without_lease_cannot_origin() {
    let target = RuntimeNode::new(B);
    assert_eq!(target.edge(100), Err(RejectReason::CaptureOff));
}

#[test]
fn suspended_source_does_not_close_target_inbound() {
    let mut source = RuntimeNode::new(A);
    source.capture = CaptureIntent::On;
    source.captured = true;
    let mut target = RuntimeNode::new(B);
    target.receive_focus(A, 2, 100);

    assert!(source.suspend());
    assert!(!source.captured);
    assert_eq!(source.capture, CaptureIntent::Off);
    assert!(target.accept_input(A, 101, false));
    assert_eq!(target.edge(101), Ok(()));
}

#[test]
fn locked_target_rejects_without_remote_lock_and_accepts_with_it() {
    let mut target = RuntimeNode::new(B);
    target.receive_focus(A, 3, 100);
    target.session = PlatformSession::Locked;
    assert!(!target.accept_input(A, 101, false));
    assert!(target.accept_input(A, 101, true));
}

#[test]
fn suspend_releases_a_stale_capture_even_when_intent_is_off() {
    let mut node = RuntimeNode::new(A);
    node.capture = CaptureIntent::Off;
    node.captured = true;
    assert!(node.suspend());
    assert!(!node.captured);
}

#[test]
fn suspended_target_keeps_lease_return() {
    let mut target = RuntimeNode::new(B);
    target.capture = CaptureIntent::On;
    target.captured = true;
    target.receive_focus(A, 4, 100);
    assert!(target.suspend());
    assert!(target.accept_input(A, 101, false));
    assert_eq!(target.edge(101), Ok(()));
}

#[test]
fn local_key_preempts_with_capture_off_and_on() {
    for capture in [CaptureIntent::Off, CaptureIntent::On] {
        let mut target = RuntimeNode::new(B);
        target.capture = capture;
        target.receive_focus(A, 5, 100);
        assert_eq!(target.preempt_local(true, false, 101, 50), Some(A));
        assert!(!target.accept_input(A, 101, false));
        assert_eq!(target.preempt_local(true, false, 101, 50), None);
    }
}

#[test]
fn pointer_activity_does_not_preempt_by_default() {
    let mut target = RuntimeNode::new(B);
    target.receive_focus(A, 6, 100);
    assert_eq!(target.preempt_local(false, false, 101, 50), None);
    assert!(target.accept_input(A, 101, false));
}

#[test]
fn cooldown_blocks_then_allows_a_new_lease() {
    let mut target = RuntimeNode::new(B);
    target.receive_focus(A, 7, 100);
    assert_eq!(target.preempt_local(true, false, 101, 50), Some(A));
    assert!(target.lease.try_acquire(B, A, 8, 120, TTL_MS).is_err());
    assert!(target.lease.try_acquire(B, A, 8, 151, TTL_MS).is_ok());
}

#[test]
fn local_preemption_clears_held_keys_and_buttons() {
    let mut target = RuntimeNode::new(B);
    target.receive_focus(A, 10, 100);
    target.held = vec![30, 272];
    assert_eq!(target.preempt_local(true, false, 101, 50), Some(A));
    assert!(target.held.is_empty());
    assert!(!target.captured);
}

#[test]
fn second_keyboard_input_is_safe_after_first_preemption() {
    let mut target = RuntimeNode::new(B);
    target.receive_focus(A, 11, 100);
    target.held = vec![30];
    assert_eq!(target.preempt_local(true, false, 101, 50), Some(A));
    assert!(target.held.is_empty());
    assert_eq!(target.preempt_local(true, false, 102, 50), None);
    assert!(target.held.is_empty());
    assert!(!target.accept_input(A, 102, false));
}

#[test]
fn pointer_preemption_is_opt_in() {
    let mut target = RuntimeNode::new(B);
    target.receive_focus(A, 12, 100);
    assert_eq!(target.preempt_local(false, true, 101, 50), Some(A));
    assert!(!target.accept_input(A, 101, false));
}

#[test]
fn local_input_rejection_reaches_source_with_reason() {
    let mut target = RuntimeNode::new(B);
    target.receive_focus(A, 13, 100);
    let source_id = target.preempt_local(true, false, 101, 50).expect("preempt");
    let rejection = MeshMessage::InputRejected {
        source: hex(&source_id.0),
        epoch: 13,
        seq: 0,
        reason: "LocalInput".to_owned(),
    };
    assert!(matches!(
        &rejection,
        MeshMessage::InputRejected { reason, .. } if reason == "LocalInput"
    ));

    let mut source = RuntimeNode::new(source_id);
    source.focus = Some(B);
    source.captured = true;
    source.generation = 13;
    source.held = vec![30];
    assert!(source.receive_rejection(B, rejection));
    assert_eq!(source.focus, None);
    assert!(!source.captured);
    assert!(source.held.is_empty());
    assert!(!target.accept_input(source_id, 101, false));
}

use std::time::{Duration, Instant};

use limina_mesh::MeshMessage;
use limina_node::hex;
use limina_node::input_state::{CaptureIntent, LeasePolicy, TargetLeaseState};
use limina_proto::PeerId;

const A: PeerId = PeerId([0xaa; 16]);
const B: PeerId = PeerId([0xbb; 16]);
const TTL_MS: u64 = 300_000;

struct Pending {
    target: PeerId,
    epoch: u64,
    deadline: Instant,
}

struct Source {
    local: PeerId,
    focus: PeerId,
    captured: bool,
    generation: u64,
    pending: Option<Pending>,
}

impl Source {
    fn new(local: PeerId) -> Self {
        Self {
            local,
            focus: local,
            captured: false,
            generation: 1,
            pending: None,
        }
    }

    fn claim(&mut self, target: PeerId, epoch: u64, now: Instant) -> MeshMessage {
        self.pending = Some(Pending {
            target,
            epoch,
            deadline: now + Duration::from_millis(450),
        });
        MeshMessage::LeaseClaim {
            target: hex(&target.0),
            source: hex(&self.local.0),
            epoch,
            side: Some("right".to_owned()),
            along: 500,
            to_output: 0,
            global_x: 0,
            global_y: 0,
            aligned: false,
        }
    }

    fn ack(&mut self, from: PeerId, message: MeshMessage, now: Instant) -> bool {
        let MeshMessage::LeaseAck { source, epoch, .. } = message else {
            return false;
        };
        if source != hex(&self.local.0) {
            return false;
        }
        let Some(pending) = self.pending.take() else {
            return false;
        };
        if pending.target != from || pending.epoch != epoch || now >= pending.deadline {
            self.pending = Some(pending);
            return false;
        }
        self.focus = from;
        self.generation = epoch;
        self.captured = true;
        true
    }

    fn reject(&mut self, from: PeerId, message: MeshMessage) -> bool {
        let MeshMessage::LeaseReject { source, epoch, .. } = message else {
            return false;
        };
        if source != hex(&self.local.0) {
            return false;
        }
        let Some(pending) = self.pending.take() else {
            return false;
        };
        if pending.target != from || pending.epoch != epoch {
            self.pending = Some(pending);
            return false;
        }
        self.focus = self.local;
        self.captured = false;
        true
    }

    fn receive_release(&mut self, from: PeerId, message: MeshMessage) -> bool {
        let MeshMessage::LeaseRelease { target, source, .. } = message else {
            return false;
        };
        if source != hex(&self.local.0) || target != hex(&from.0) || self.focus != from {
            return false;
        }
        self.focus = self.local;
        self.captured = false;
        true
    }

    fn disconnect(&mut self, _peer: PeerId) -> bool {
        let had_state = self.pending.take().is_some() || self.focus != self.local;
        self.focus = self.local;
        self.captured = false;
        had_state
    }

    fn timeout(&mut self, now: Instant) -> bool {
        let Some(pending) = self.pending.take() else {
            return false;
        };
        if now < pending.deadline {
            self.pending = Some(pending);
            return false;
        }
        self.focus = self.local;
        self.captured = false;
        true
    }
}

fn ack() -> MeshMessage {
    MeshMessage::LeaseAck {
        target: hex(&B.0),
        source: hex(&A.0),
        epoch: 7,
    }
}

fn reject() -> MeshMessage {
    MeshMessage::LeaseReject {
        target: hex(&B.0),
        source: hex(&A.0),
        epoch: 7,
        reason: "NoLease".to_owned(),
    }
}

#[test]
fn source_grabs_only_after_ack() {
    let mut source = Source::new(A);
    let claim = source.claim(B, 7, Instant::now());
    assert!(matches!(claim, MeshMessage::LeaseClaim { .. }));
    assert!(!source.captured);
    assert_eq!(source.focus, A);
    assert!(source.ack(B, ack(), Instant::now()));
    assert!(source.captured);
    assert_eq!(source.focus, B);
}

#[test]
fn reject_keeps_source_local() {
    let mut source = Source::new(A);
    source.claim(B, 7, Instant::now());
    assert!(source.reject(B, reject()));
    assert!(!source.captured);
    assert_eq!(source.focus, A);
    assert!(source.pending.is_none());
}

#[test]
fn timeout_keeps_source_local() {
    let now = Instant::now();
    let mut source = Source::new(A);
    source.claim(B, 7, now);
    assert!(!source.timeout(now + Duration::from_millis(100)));
    assert!(source.timeout(now + Duration::from_millis(500)));
    assert!(!source.captured);
    assert_eq!(source.focus, A);
}

#[test]
fn stale_ack_does_not_grab() {
    let mut source = Source::new(A);
    source.claim(B, 7, Instant::now());
    let wrong_epoch = MeshMessage::LeaseAck {
        target: hex(&B.0),
        source: hex(&A.0),
        epoch: 6,
    };
    assert!(!source.ack(B, wrong_epoch, Instant::now()));
    assert!(!source.captured);
    assert!(source.pending.is_some());
}

#[test]
fn reject_for_another_epoch_does_not_cancel() {
    let mut source = Source::new(A);
    source.claim(B, 7, Instant::now());
    let wrong_epoch = MeshMessage::LeaseReject {
        target: hex(&B.0),
        source: hex(&A.0),
        epoch: 6,
        reason: "NoLease".to_owned(),
    };
    assert!(!source.reject(B, wrong_epoch));
    assert!(source.pending.is_some());
}

#[test]
fn target_return_releases_source_and_clears_target_lease() {
    let mut target = TargetLeaseState::new(LeasePolicy::LocalPriority);
    target.try_acquire(B, A, 7, 100, TTL_MS).expect("lease");
    let mut source = Source::new(A);
    source.focus = B;
    source.captured = true;

    let release = MeshMessage::LeaseRelease {
        target: hex(&B.0),
        source: hex(&A.0),
        epoch: 7,
    };
    assert!(source.receive_release(B, release));
    target.clear();
    assert_eq!(source.focus, A);
    assert!(!source.captured);
    assert!(!target.is_active(101));
}

struct ReturnTarget {
    local: PeerId,
    lease: TargetLeaseState,
    capture: CaptureIntent,
}

impl ReturnTarget {
    fn new(capture: CaptureIntent) -> Self {
        Self {
            local: B,
            lease: TargetLeaseState::new(LeasePolicy::LocalPriority),
            capture,
        }
    }

    fn grant(&mut self, source: PeerId, epoch: u64, now: u64) {
        self.lease
            .try_acquire(self.local, source, epoch, now, TTL_MS)
            .expect("target lease");
    }

    fn return_message(&self, source: PeerId, epoch: u64) -> MeshMessage {
        let lease = self.lease.lease().expect("active lease");
        assert_eq!(lease.source, source);
        MeshMessage::LeaseRelease {
            target: hex(&self.local.0),
            source: hex(&source.0),
            epoch,
        }
    }

    fn accepts(&self, source: PeerId, now: u64) -> bool {
        self.lease.inbound(source, now).is_ok()
    }
}

#[test]
fn target_return_works_with_capture_off_and_on() {
    for capture in [CaptureIntent::Off, CaptureIntent::On] {
        let mut target = ReturnTarget::new(capture);
        target.grant(A, 7, 100);
        let message = target.return_message(A, 7);
        assert!(matches!(message, MeshMessage::LeaseRelease { .. }));
        target.lease.clear();

        let mut source = Source::new(A);
        source.focus = B;
        source.captured = true;
        assert!(source.receive_release(B, message));
        assert_eq!(source.focus, A);
        assert!(!source.captured);
        assert!(
            !target.accepts(A, 101),
            "target must not accept old input after return with capture={:?}",
            target.capture
        );
    }
}

#[test]
fn disconnect_clears_pending_and_active_lease() {
    let mut source = Source::new(A);
    source.claim(B, 9, Instant::now());
    assert!(source.disconnect(B));
    assert!(source.pending.is_none());
    assert_eq!(source.focus, A);
    assert!(!source.captured);

    let mut target = TargetLeaseState::new(LeasePolicy::LocalPriority);
    target.try_acquire(B, A, 7, 100, TTL_MS).expect("lease");
    target.clear();
    assert!(!target.is_active(101));
}

#[test]
fn target_lease_refreshes_on_heartbeat_and_rejects_busy_source() {
    let mut lease = TargetLeaseState::new(LeasePolicy::LocalPriority);
    lease.try_acquire(B, A, 3, 100, TTL_MS).expect("lease");
    let refreshed = lease.try_acquire(B, A, 3, 200, TTL_MS).expect("refresh");
    assert_eq!(refreshed.source, A);
    assert_eq!(
        lease.try_acquire(B, PeerId([0xcc; 16]), 4, 300, TTL_MS),
        Err(limina_node::input_state::RejectReason::LeaseBusy)
    );
}

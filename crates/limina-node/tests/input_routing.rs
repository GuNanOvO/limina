use limina_node::input_state::{
    CaptureIntent, InputDisposition, InputOrigin, LeasePolicy, NetworkPresence, PlatformSession,
    RejectReason, TargetLeaseState, edge_allowed, inbound_allowed, origin_allowed,
    route_local_input,
};
use limina_proto::PeerId;

const A: PeerId = PeerId([0xaa; 16]);
const B: PeerId = PeerId([0xbb; 16]);

#[test]
fn capture_off_target_accepts_relay_and_can_return() {
    assert_eq!(
        route_local_input(
            NetworkPresence::Active,
            CaptureIntent::On,
            Some(B),
            true,
            InputOrigin::LocalPhysical
        ),
        InputDisposition::ForwardTo(B)
    );
    assert!(inbound_allowed(
        NetworkPresence::Active,
        PlatformSession::Allowed,
        false
    ));
    assert_eq!(
        edge_allowed(
            NetworkPresence::Active,
            CaptureIntent::Off,
            InputOrigin::LocalInjectedReturn
        ),
        Ok(())
    );
    assert_eq!(
        origin_allowed(
            NetworkPresence::Active,
            CaptureIntent::Off,
            InputOrigin::LocalPhysical
        ),
        Err(RejectReason::CaptureOff)
    );
}

#[test]
fn capture_off_without_remote_input_cannot_origin_an_edge() {
    assert_eq!(
        edge_allowed(
            NetworkPresence::Active,
            CaptureIntent::Off,
            InputOrigin::LocalPhysical
        ),
        Err(RejectReason::CaptureOff)
    );
}

#[test]
fn suspended_target_keeps_inbound_and_injected_return() {
    assert!(inbound_allowed(
        NetworkPresence::Active,
        PlatformSession::Allowed,
        false
    ));
    assert_eq!(
        edge_allowed(
            NetworkPresence::Active,
            CaptureIntent::Off,
            InputOrigin::LocalInjectedReturn
        ),
        Ok(())
    );
}

#[test]
fn locked_target_requires_remote_lock_opt_in() {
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
}

#[test]
fn unreachable_target_stays_local_instead_of_being_dropped() {
    assert_eq!(
        route_local_input(
            NetworkPresence::Active,
            CaptureIntent::On,
            Some(B),
            false,
            InputOrigin::LocalPhysical
        ),
        InputDisposition::ConsumeLocally
    );
}

#[test]
fn lease_rejection_reasons_are_available_to_the_source() {
    let mut lease = TargetLeaseState::new(LeasePolicy::LocalPriority);
    assert_eq!(
        lease
            .try_acquire(B, A, 1, 100, 10)
            .map(|lease| lease.source),
        Ok(A)
    );
    assert_eq!(
        lease.try_acquire(B, PeerId([0xcc; 16]), 2, 105, 10),
        Err(RejectReason::LeaseBusy)
    );
    assert_eq!(lease.inbound(A, 111), Err(RejectReason::LeaseExpired));
}

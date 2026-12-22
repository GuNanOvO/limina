//! Per-target lease lifetime. A lease persists until an explicit return or
//! disconnect; time alone never bounces it, and a return releases each
//! direction exactly once. Focus is only a projection of the outbound lease.
//!
//! The runtime's entry-edge arming (`Runtime::claim_entry_edge` /
//! `entry_motion_arms`) and its `return_to_source` handler are private to the
//! `liminad` binary, so these tests cover the reachable `LeaseBook` half and
//! the caller-facing release primitives.

use limina_node::focus::project_focus;
use limina_node::input_state::{
    InboundLease, LeaseBook, OutboundState, RejectReason, claim_entry_edge, entry_motion_arms,
    is_return_edge, lease_epoch_matches_wire,
};
use limina_proto::{InputEvent, PeerId, Side};

const A: PeerId = PeerId([0xaa; 16]);
const B: PeerId = PeerId([0xbb; 16]);
const C: PeerId = PeerId([0xcc; 16]);
const TTL_MS: u64 = 300_000;
const LOCAL_GENERATION: u64 = 11;

fn active_pair() -> (LeaseBook, LeaseBook) {
    let mut target = LeaseBook::new();
    target
        .accept_claim(B, A, 7, 1_000, TTL_MS)
        .expect("target accepts A's claim");
    let mut source = LeaseBook::new();
    source
        .begin_outbound(B, 7, 1_000, TTL_MS)
        .expect("A claims B");
    source
        .activate_outbound(B, 7, 1_000, TTL_MS)
        .expect("B acknowledges A's claim");
    (source, target)
}

#[test]
fn lease_stays_active_without_entry_motion_then_a_return_releases_once() {
    let (mut source, mut target) = active_pair();
    let later_ms = 2_500;

    let inbound = target
        .inbound_allows(A, 7, later_ms)
        .expect("inbound survives a >1s dwell");
    assert_eq!(inbound.source, A);
    assert_eq!(inbound.epoch, 7);

    let outbound = source.outbound().expect("active outbound");
    assert_eq!(outbound.state, OutboundState::Active);
    assert_eq!(outbound.target, B);
    assert!(!outbound.is_expired(later_ms));
    assert_eq!(
        project_focus(A, LOCAL_GENERATION, source.outbound(), None).owner,
        B
    );

    let returned = target
        .clear_inbound_if(A, 7)
        .expect("target releases the inbound lease");
    assert_eq!(returned.source, A);
    assert!(target.inbounds().first().copied().is_none());
    assert!(
        target.clear_inbound_if(A, 7).is_none(),
        "the inbound return is applied once"
    );

    let released = source
        .clear_outbound_if(B, 7)
        .expect("source releases its outbound lease");
    assert_eq!(released.target, B);
    assert!(source.outbound().is_none());
    assert!(
        source.clear_outbound_if(B, 7).is_none(),
        "the outbound release is applied once"
    );

    assert!(project_focus(A, LOCAL_GENERATION, source.outbound(), None).is_local(A));
    assert!(
        project_focus(
            B,
            LOCAL_GENERATION,
            target.outbound(),
            target.inbounds().first().copied()
        )
        .is_local(B)
    );
}

#[test]
fn handoff_abort_and_candidate_disconnect_keep_the_old_target() {
    // The runtime keeps a retarget candidate only in `PendingHandoff`, while
    // the active outbound lease stays on the old target until the candidate
    // acknowledges. Abort/timeout/disconnect therefore release the candidate
    // without touching the old lease.
    let mut source = LeaseBook::new();
    source
        .begin_outbound(B, 7, 1_000, TTL_MS)
        .expect("A claims B");
    source
        .activate_outbound(B, 7, 1_000, TTL_MS)
        .expect("B acknowledges A's claim");

    assert!(
        source
            .outbound()
            .is_some_and(|lease| lease.target == B && lease.epoch == 7)
    );
    // A candidate release is a local no-op; the old session is untouched.
    assert!(source.clear_outbound_if(C, 8).is_none());
    assert_eq!(
        source.outbound().map(|lease| (lease.target, lease.epoch)),
        Some((B, 7))
    );
    // A candidate disconnect is the same release path.
    assert!(source.clear_outbound_if(C, 8).is_none());
    assert_eq!(
        source.outbound().map(|lease| (lease.target, lease.epoch)),
        Some((B, 7))
    );
    // Only the old target's own release ends the session.
    assert_eq!(
        source.clear_outbound_if(B, 7).map(|lease| lease.target),
        Some(B)
    );
    assert!(source.outbound().is_none());
}

#[test]
fn focus_projection_follows_only_an_active_outbound_lease() {
    let mut book = LeaseBook::new();
    let idle = project_focus(
        A,
        LOCAL_GENERATION,
        book.outbound(),
        book.inbounds().first().copied(),
    );
    assert!(idle.is_local(A));
    assert_eq!(idle.epoch, LOCAL_GENERATION);
    assert!(idle.outbound.is_none());
    assert!(idle.inbound.is_none());

    book.accept_claim(A, C, 3, 1_000, TTL_MS)
        .expect("inbound lease");
    let inbound_only = project_focus(
        A,
        LOCAL_GENERATION,
        book.outbound(),
        book.inbounds().first().copied(),
    );
    assert!(inbound_only.is_local(A));
    assert_eq!(inbound_only.epoch, LOCAL_GENERATION);
    assert!(inbound_only.outbound.is_none());
    assert_eq!(inbound_only.inbound, Some(C));

    // Role exclusivity: the node is a target now, so it cannot also become a
    // source and open its own outbound link.
    assert_eq!(
        book.begin_outbound(B, 7, 1_000, TTL_MS),
        Err(RejectReason::LeaseBusy)
    );
    assert!(book.outbound().is_none());

    // A source has no inbound lease and projects its outbound only once the
    // claim is acknowledged.
    let mut source = LeaseBook::new();
    source
        .begin_outbound(B, 7, 1_000, TTL_MS)
        .expect("provisional claim");
    let provisional = project_focus(
        A,
        LOCAL_GENERATION,
        source.outbound(),
        source.inbounds().first().copied(),
    );
    assert!(provisional.is_local(A));
    assert_eq!(provisional.epoch, LOCAL_GENERATION);
    assert!(provisional.outbound.is_none());

    source
        .activate_outbound(B, 7, 1_100, TTL_MS)
        .expect("ack activates");
    let active = project_focus(
        A,
        LOCAL_GENERATION,
        source.outbound(),
        source.inbounds().first().copied(),
    );
    assert_eq!(active.owner, B);
    assert_eq!(active.epoch, 7);
    assert_eq!(active.outbound, Some(B));
    assert_eq!(active.inbound, None);
}

#[test]
fn entry_edge_arms_only_after_inward_motion() {
    assert_eq!(claim_entry_edge(Some("right")), Some(Side::Left));
    assert_eq!(claim_entry_edge(Some("left")), Some(Side::Right));
    assert_eq!(claim_entry_edge(Some("top")), Some(Side::Bottom));
    assert_eq!(claim_entry_edge(Some("bottom")), Some(Side::Top));
    assert_eq!(claim_entry_edge(None), None);
    assert_eq!(claim_entry_edge(Some("nonsense")), None);

    let jitter = InputEvent {
        kind: 2,
        code: 0,
        value: 5,
    };
    let inward = InputEvent {
        kind: 2,
        code: 0,
        value: 12,
    };
    let outward = InputEvent {
        kind: 2,
        code: 0,
        value: -3,
    };
    let key = InputEvent {
        kind: 1,
        code: 0,
        value: 1,
    };
    assert!(!entry_motion_arms(Side::Left, &[jitter]));
    assert!(entry_motion_arms(Side::Left, &[inward]));
    assert!(!entry_motion_arms(Side::Left, &[outward, key]));
}

#[test]
fn return_is_only_valid_through_the_entry_edge_and_live_lease() {
    let inbound = InboundLease {
        source: A,
        epoch: 7,
        expires_at_ms: 2_000,
    };
    assert!(is_return_edge(
        Some(Side::Left),
        Side::Left,
        Some(inbound),
        A,
        1_500
    ));
    assert!(!is_return_edge(
        Some(Side::Left),
        Side::Right,
        Some(inbound),
        A,
        1_500
    ));
    assert!(!is_return_edge(
        Some(Side::Left),
        Side::Left,
        Some(inbound),
        B,
        1_500
    ));
    assert!(!is_return_edge(
        Some(Side::Left),
        Side::Left,
        Some(inbound),
        A,
        2_000
    ));
    assert!(!is_return_edge(
        Some(Side::Left),
        Side::Left,
        None,
        A,
        1_500
    ));
}

#[test]
fn rejection_epochs_compare_the_full_64_bit_value() {
    let epoch = u64::from(u32::MAX) + 8;
    assert!(lease_epoch_matches_wire(epoch, epoch));
    assert!(!lease_epoch_matches_wire(epoch, 7));
    assert!(!lease_epoch_matches_wire(epoch, 6));
    assert!(lease_epoch_matches_wire(7, 7));
}

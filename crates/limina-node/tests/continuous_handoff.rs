//! Source-owned continuous edge routing.
//!
//! These tests model the real lease transitions for A -> B -> C -> D and the
//! reverse path without requiring a live compositor. They deliberately use the
//! production `LeaseBook` and `target_edge_decision` helpers so a regression in
//! the routing contract fails here before it reaches three machines.

use limina_config::ConflictMode;
use limina_ipc::ReplyCode;
use limina_node::edge_push::EdgePush;
use limina_node::input_state::{
    EdgeDecision, LeaseBook, OutboundState, PointerLeasePolicy, RejectPeers, RejectReason,
    TargetHandoff, TargetHandoffSlot, handoff_already_resolved, handoff_candidate_matches,
    handoff_candidate_matches_wire, target_edge_decision, validate_handoff_request,
};
use limina_proto::{PeerId, Side};
use std::time::Instant;

const A: PeerId = PeerId([0xaa; 16]);
const B: PeerId = PeerId([0xbb; 16]);
const C: PeerId = PeerId([0xcc; 16]);
const D: PeerId = PeerId([0xdd; 16]);
const TTL_MS: u64 = 300_000;

fn source_with_target(target: PeerId, epoch: u64) -> LeaseBook {
    let mut source = LeaseBook::new();
    source
        .begin_outbound(target, epoch, 1_000, TTL_MS)
        .expect("provisional source claim");
    source
        .activate_outbound(target, epoch, 1_000, TTL_MS)
        .expect("target acknowledged source");
    source
}

/// Model the target side of an accepted claim.
fn accept_target_at(local: PeerId, source: PeerId, epoch: u64) -> LeaseBook {
    let mut target = LeaseBook::new();
    target
        .accept_claim(local, source, epoch, 1_000, TTL_MS)
        .expect("target accepts the source claim");
    target
}

#[test]
fn forward_chain_retargets_the_single_source_session() {
    let mut source = source_with_target(B, 7);
    let mut b = accept_target_at(B, A, 7);

    assert_eq!(
        target_edge_decision(Some(Side::Left), true, Side::Right, A, C),
        EdgeDecision::RequestHandoff
    );
    assert_eq!(
        validate_handoff_request(A, A, B, C, 7, true, source.outbound()),
        Ok(())
    );

    // Source claims C while B still owns the old active lease.
    let (c_lease, old_b) = source
        .replace_outbound(C, 8, 1_100, TTL_MS)
        .expect("source atomically retargets to C");
    assert_eq!(old_b.target, B);
    assert_eq!(old_b.epoch, 7);
    assert_eq!(c_lease.target, C);
    assert_eq!(c_lease.state, OutboundState::Active);
    assert!(b.clear_inbound_if(A, 7).is_some());

    let mut c = accept_target_at(C, A, 8);
    assert_eq!(
        c.inbounds()
            .first()
            .copied()
            .expect("C is controlled by A")
            .source,
        A
    );
    assert_eq!(
        c.inbounds()
            .first()
            .copied()
            .expect("C is controlled by A")
            .epoch,
        8
    );

    // B -> C -> D uses the same source-owned retarget, never a target-owned
    // outbound.
    assert_eq!(
        target_edge_decision(Some(Side::Left), true, Side::Right, A, D),
        EdgeDecision::RequestHandoff
    );
    let (d_lease, old_c) = source
        .replace_outbound(D, 9, 1_200, TTL_MS)
        .expect("source retargets C -> D");
    assert_eq!(old_c.target, C);
    assert!(c.clear_inbound_if(A, 8).is_some());
    let d = accept_target_at(D, A, 9);
    assert_eq!(
        d.inbounds()
            .first()
            .copied()
            .expect("D is controlled by A")
            .epoch,
        9
    );
    assert_eq!(source.outbound().expect("source target").target, D);
    assert_eq!(d_lease.target, D);
}

#[test]
fn reverse_chain_retargets_through_each_entry_edge_and_returns_to_source() {
    // Set up A -> B -> C -> D, the same state the forward test ends in.
    let mut source = source_with_target(B, 7);
    let mut b = accept_target_at(B, A, 7);
    let (_, old_b) = source
        .replace_outbound(C, 8, 1_100, TTL_MS)
        .expect("A -> B -> C");
    assert!(b.clear_inbound_if(A, old_b.epoch).is_some());
    let mut c = accept_target_at(C, A, 8);
    let (_, old_c) = source
        .replace_outbound(D, 9, 1_200, TTL_MS)
        .expect("A -> C -> D");
    assert!(c.clear_inbound_if(A, old_c.epoch).is_some());
    let mut d = accept_target_at(D, A, 9);
    assert_eq!(source.outbound().expect("source target").target, D);

    // D's entry edge points back to C, not to the source A. It must request a
    // retarget, not release directly to A (which would strand the pointer on A).
    assert_eq!(
        target_edge_decision(Some(Side::Left), true, Side::Left, A, C),
        EdgeDecision::RequestHandoff
    );
    let (c_again, old_d) = source
        .replace_outbound(C, 10, 1_300, TTL_MS)
        .expect("D -> C");
    assert_eq!(old_d.target, D);
    assert!(d.clear_inbound_if(A, old_d.epoch).is_some());
    let mut c_again_book = accept_target_at(C, A, 10);
    assert_eq!(
        c_again_book
            .inbounds()
            .first()
            .copied()
            .expect("C controlled by A")
            .epoch,
        10
    );
    assert_eq!(c_again.target, C);

    // C's edge back toward B is not the entry edge (it is a different side),
    // so it is a normal handoff too.
    assert_eq!(
        target_edge_decision(Some(Side::Right), true, Side::Left, A, B),
        EdgeDecision::RequestHandoff
    );
    let (b_again, old_c_again) = source
        .replace_outbound(B, 11, 1_400, TTL_MS)
        .expect("C -> B");
    assert_eq!(old_c_again.target, C);
    assert!(
        c_again_book
            .clear_inbound_if(A, old_c_again.epoch)
            .is_some()
    );
    let mut b_again_book = accept_target_at(B, A, 11);
    assert_eq!(
        b_again_book
            .inbounds()
            .first()
            .copied()
            .expect("B controlled by A")
            .epoch,
        11
    );
    assert_eq!(b_again.target, B);

    // B is adjacent to the source. Crossing toward A is a direct return.
    assert_eq!(
        target_edge_decision(Some(Side::Right), true, Side::Left, A, A),
        EdgeDecision::ReturnToSource
    );
    assert!(b_again_book.clear_inbound_if(A, 11).is_some());
    assert!(source.clear_outbound_if(B, 11).is_some());
    assert!(source.outbound().is_none());
}

#[test]
fn target_may_not_open_an_outbound_and_source_may_not_accept_a_handoff_while_inbound() {
    let mut target = accept_target_at(B, A, 7);
    assert_eq!(
        target.begin_outbound(C, 8, 1_000, TTL_MS),
        Err(RejectReason::LeaseBusy)
    );

    let source = source_with_target(B, 7);
    target = accept_target_at(B, C, 8);
    assert_eq!(
        target.accept_claim(C, A, 9, 1_000, TTL_MS),
        Err(RejectReason::LeaseBusy)
    );
    assert_eq!(source.outbound().expect("source target").target, B);
}

#[test]
fn a_resolved_handoff_id_is_rejected_instead_of_claiming_the_candidate_again() {
    let mut source = source_with_target(B, 7);
    // B's request is resolved by committing A -> C. A replay of the exact
    // tuple must be refused before validation or a second claim.
    let (_, old_b) = source
        .replace_outbound(C, 8, 1_100, TTL_MS)
        .expect("source commits the retarget");
    assert_eq!(old_b.target, B);
    let resolved = Some((B, 7, 21));
    assert!(handoff_already_resolved(resolved, B, 7, 21));
    assert!(!handoff_already_resolved(resolved, B, 7, 22));
    assert!(!handoff_already_resolved(resolved, B, 8, 21));
    // Even without the resolved-id guard, B is no longer the current target.
    assert_eq!(
        validate_handoff_request(A, A, B, C, 7, true, source.outbound()),
        Err(limina_node::input_state::HandoffRejectReason::NotCurrentTarget)
    );
    // The replay did not disturb the committed session.
    assert_eq!(source.outbound().expect("C remains active").target, C);
}

#[test]
fn a_candidate_rejection_aborts_instead_of_waiting_for_its_late_ack() {
    let mut source = source_with_target(B, 7);
    // A -> B is active; a handoff to C at epoch 8 is in flight.
    let pending = Some((C, 8));
    assert!(handoff_candidate_matches(pending, C, 8));
    assert!(handoff_candidate_matches_wire(pending, C, 8));
    assert!(!handoff_candidate_matches_wire(pending, B, 8));
    assert!(!handoff_candidate_matches_wire(pending, C, 7));

    // Abort + release candidate: the outbound stays on B, so C's late ack
    // cannot activate a target the source already gave up on.
    assert!(source.activate_outbound(C, 8, 1_200, TTL_MS).is_none());
    assert_eq!(
        source.outbound().expect("old target still active").target,
        B
    );
}

#[test]
fn target_handoff_reply_is_held_until_the_source_resolves_it() {
    let pending = TargetHandoff {
        next: C,
        epoch: 7,
        handoff_id: 21,
        deadline_ms: 2_000,
    };

    // While the request is outstanding nothing may answer the bridge.
    let mut slot = TargetHandoffSlot::new();
    let (reply, mut accepted) = tokio::sync::oneshot::channel();
    assert!(slot.begin(pending, reply).is_ok());
    assert!(
        accepted.try_recv().is_err(),
        "the edge reply must not be accepted before the source commits"
    );
    assert!(slot.resolve_accepted());
    assert!(accepted.try_recv().expect("accepted reply").ok);

    // A failed handoff answers non-ok (coded) so KWin stays armed.
    let mut slot = TargetHandoffSlot::new();
    let (reply, mut rejected) = tokio::sync::oneshot::channel();
    assert!(slot.begin(pending, reply).is_ok());
    assert!(slot.reject("candidate rejected"));
    let reply = rejected.try_recv().expect("rejected reply");
    assert!(!reply.ok);
    assert_eq!(reply.code, Some(ReplyCode::EntryEdgeSuppressed));
}

fn pointer_policy_for_target(target: PeerId) -> PointerLeasePolicy {
    PointerLeasePolicy {
        edge_push_px: Some(120),
        edge_dwell_ms: Some(200),
        corner_deadzone_px: Some(40),
        pointer_scale_milli: Some(if target == C { 800 } else { 1500 }),
        pause_edge_while_modifier_held: false,
        suppress_edges: None,
    }
}

#[test]
fn three_node_pointer_owned_policy_holds_across_return_multihop_and_blend() {
    let source_policy_b = pointer_policy_for_target(B);
    let source_policy_c = pointer_policy_for_target(C);
    assert_eq!(source_policy_b.pointer_scale_milli(), 1500);
    assert_eq!(source_policy_c.pointer_scale_milli(), 800);

    let mut a = source_with_target(B, 7);
    let mut b = accept_target_at(B, A, 7);
    let now = Instant::now();
    let mut push_b = EdgePush::begin(Side::Right, source_policy_b.edge_push_px(), 0, now);
    assert!(!push_b.motion(119, 0, now));
    assert!(push_b.motion(1, 0, now), "A's 120px push applies on B");

    // B -> C handoff carries A's policy resolved for C (0.8x scale, same 120px push).
    assert_eq!(
        target_edge_decision(Some(Side::Left), true, Side::Right, A, C),
        EdgeDecision::RequestHandoff
    );
    let (_, old_b) = a
        .replace_outbound(C, 8, 1_100, TTL_MS)
        .expect("A retargets B -> C");
    assert!(b.clear_inbound_if(A, old_b.epoch).is_some());
    let mut c = accept_target_at(C, A, 8);
    let mut push_c = EdgePush::begin(Side::Right, source_policy_c.edge_push_px(), 0, now);
    assert!(
        !push_c.motion(119, 0, now),
        "0.8x pointer scaling must not weaken the raw push barrier"
    );
    assert!(push_c.motion(1, 0, now), "A's 120px push applies on C");
    assert!(c.clear_inbound_if(A, 8).is_some());

    // C -> B -> A return keeps A's push policy and restores B's scale.
    let (_, old_c) = a
        .replace_outbound(B, 10, 1_300, TTL_MS)
        .expect("A retargets C -> B");
    assert_eq!(old_c.target, C);
    assert!(b.accept_claim(B, A, 10, 1_300, TTL_MS).is_ok());
    assert!(b.clear_inbound_if(A, 10).is_some());
    let released = a
        .clear_outbound_if(B, 10)
        .expect("return to source releases A's outbound");
    assert_eq!(released.target, B);

    // Held left button suppresses the edge action at every segment.
    let held = EdgePush::begin(Side::Right, source_policy_b.edge_push_px(), 1, now);
    assert!(held.suppressed(), "remote left-button drag must not cross");

    // BlendConcurrent keeps B's inbound lease while B's own mouse is active.
    let mut b_blend = LeaseBook::with_conflict_mode(ConflictMode::BlendConcurrent);
    b_blend
        .accept_claim(B, A, 12, 1_400, TTL_MS)
        .expect("B accepts A in parallel mode");
    let revoked = b_blend.revoke_inbounds_for_local_activity(
        ConflictMode::BlendConcurrent,
        false,
        true,
        true,
        1_500,
        2_000,
    );
    assert!(revoked.is_empty(), "parallel mode keeps A's lease");
    assert!(b_blend.inbound_for(A).is_some());

    // A live policy update changes the barrier threshold mid-attempt.
    let mut live = EdgePush::begin(Side::Right, 120, 0, now);
    assert!(!live.motion(70, 0, now));
    live.set_threshold(60);
    assert!(
        live.crossed(),
        "refreshed threshold applies to pending push"
    );
}

#[test]
fn handoff_reject_requires_the_full_target_correlation() {
    let pending = TargetHandoff {
        next: C,
        epoch: 7,
        handoff_id: 21,
        deadline_ms: 2_000,
    };
    let peers = |transport_peer, owner, local, from, to| RejectPeers {
        transport_peer,
        owner,
        local,
        from,
        to,
    };
    assert!(pending.matches_reject(peers(A, A, B, B, C), 7, 21));
    assert!(!pending.matches_reject(peers(B, A, B, B, C), 7, 21));
    assert!(!pending.matches_reject(peers(A, A, B, C, C), 7, 21));
    assert!(!pending.matches_reject(peers(A, A, B, B, D), 7, 21));
    assert!(!pending.matches_reject(peers(A, A, B, B, C), 8, 21));
    assert!(!pending.matches_reject(peers(A, A, B, B, C), 7, 22));
}

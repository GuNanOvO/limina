//! Outbound lease negotiation. A claim is only provisional until the target
//! acknowledges it; local input and the capture grab stay local until then.
//! These tests drive the production `LeaseBook` instead of a local model.
//! `Runtime::outbound_active` is private to the binary, so the forward/grab
//! gate is asserted through the lease state and `project_focus`.

use limina_node::focus::project_focus;
use limina_node::input_state::{
    CaptureIntent, LeaseBook, OutboundLease, OutboundState, RejectReason, capture_desired,
};
use limina_proto::PeerId;

const A: PeerId = PeerId([0xaa; 16]);
const B: PeerId = PeerId([0xbb; 16]);
const C: PeerId = PeerId([0xcc; 16]);
const TTL_MS: u64 = 300_000;
const LOCAL_GENERATION: u64 = 11;

fn begin(book: &mut LeaseBook, target: PeerId, epoch: u64, now_ms: u64) -> OutboundLease {
    book.begin_outbound(target, epoch, now_ms, TTL_MS)
        .expect("claim starts")
}

#[test]
fn provisional_claim_does_not_grab_or_forward_until_ack() {
    let mut book = LeaseBook::new();
    let provisional = begin(&mut book, B, 7, 1_000);
    assert_eq!(provisional.state, OutboundState::Provisional);
    assert!(!provisional.is_active());

    let projection = project_focus(
        A,
        LOCAL_GENERATION,
        book.outbound(),
        book.inbounds().first().copied(),
    );
    assert!(projection.is_local(A));
    assert_eq!(projection.epoch, LOCAL_GENERATION);
    assert!(projection.outbound.is_none());
    assert!(!capture_desired(CaptureIntent::On, projection.owner, A));

    let active = book
        .activate_outbound(B, 7, 1_100, TTL_MS)
        .expect("matching ack activates the claim");
    assert_eq!(active.state, OutboundState::Active);
    assert!(active.is_active());
    assert_eq!(active.expires_at_ms, 1_100 + TTL_MS);

    let projection = project_focus(
        A,
        LOCAL_GENERATION,
        book.outbound(),
        book.inbounds().first().copied(),
    );
    assert_eq!(projection.owner, B);
    assert_eq!(projection.epoch, 7);
    assert_eq!(projection.outbound, Some(B));
    assert!(capture_desired(CaptureIntent::On, projection.owner, A));
}

#[test]
fn stale_or_wrong_ack_does_not_activate_the_claim() {
    let mut book = LeaseBook::new();
    begin(&mut book, B, 7, 1_000);

    assert!(book.activate_outbound(B, 6, 1_100, TTL_MS).is_none());
    assert!(book.activate_outbound(C, 7, 1_100, TTL_MS).is_none());

    let pending = book.outbound().expect("claim remains pending");
    assert_eq!(pending.target, B);
    assert_eq!(pending.epoch, 7);
    assert_eq!(pending.state, OutboundState::Provisional);
    assert!(project_focus(A, LOCAL_GENERATION, book.outbound(), None).is_local(A));
}

#[test]
fn stale_reject_does_not_cancel_until_target_and_epoch_match() {
    let mut book = LeaseBook::new();
    begin(&mut book, B, 7, 1_000);
    book.record_rejection(B, 7, "NoLease");

    assert!(book.clear_outbound_if(B, 6).is_none());
    assert!(book.clear_outbound_if(C, 7).is_none());
    assert!(book.outbound().is_some());
    assert!(project_focus(A, LOCAL_GENERATION, book.outbound(), None).is_local(A));

    let released = book
        .clear_outbound_if(B, 7)
        .expect("matching reject cancels the claim");
    assert_eq!(released.target, B);
    assert!(book.outbound().is_none());
    assert_eq!(book.rejection(), Some((B, 7, "NoLease")));
    assert!(project_focus(A, LOCAL_GENERATION, book.outbound(), None).is_local(A));
}

#[test]
fn a_live_claim_blocks_a_second_outbound_until_it_expires() {
    let mut book = LeaseBook::new();
    begin(&mut book, B, 7, 1_000);

    assert_eq!(
        book.begin_outbound(C, 8, 1_100, TTL_MS),
        Err(RejectReason::LeaseBusy)
    );
    assert_eq!(book.outbound().expect("original claim").target, B);

    let replacement = book
        .begin_outbound(C, 9, 1_000 + TTL_MS, TTL_MS)
        .expect("an expired claim is replaceable");
    assert_eq!(replacement.target, C);
    assert_eq!(replacement.state, OutboundState::Provisional);
}

#[test]
fn applied_input_refreshes_only_the_matching_active_lease() {
    let mut book = LeaseBook::new();
    begin(&mut book, B, 7, 1_000);
    book.activate_outbound(B, 7, 1_000, 1_000)
        .expect("ack activates");

    book.refresh_outbound(B, 7, 1_500, 1_000);
    assert_eq!(book.outbound().expect("active lease").expires_at_ms, 2_500);

    book.refresh_outbound(B, 6, 1_600, 1_000);
    book.refresh_outbound(C, 7, 1_700, 1_000);
    assert_eq!(book.outbound().expect("active lease").expires_at_ms, 2_500);
}

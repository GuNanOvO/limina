//! Target-side lease behavior: one inbound source, capture-off acceptance,
//! local-input preemption, reciprocal arbitration, disconnect cleanup, and the
//! input gate. Everything drives the production `LeaseBook` and `input_state`
//! policy functions rather than a copy of the runtime handlers.

use limina_node::focus::project_focus;
use limina_node::input_state::{
    CaptureIntent, InputOrigin, LeaseBook, NetworkPresence, PlatformSession, RejectReason,
    edge_allowed, inbound_allowed,
};
use limina_proto::PeerId;

const A: PeerId = PeerId([0xaa; 16]);
const B: PeerId = PeerId([0xbb; 16]);
const C: PeerId = PeerId([0xcc; 16]);
const TTL_MS: u64 = 300_000;
const LOCAL_GENERATION: u64 = 11;

fn accept(book: &mut LeaseBook, local: PeerId, source: PeerId, epoch: u64, now_ms: u64) {
    book.accept_claim(local, source, epoch, now_ms, TTL_MS)
        .expect("claim accepted");
}

#[test]
fn capture_off_target_accepts_inbound_and_can_return_it() {
    let mut target = LeaseBook::new();
    let inbound = target
        .accept_claim(B, A, 7, 1_000, TTL_MS)
        .expect("capture-off target accepts relayed input")
        .inbound;
    assert_eq!(inbound.source, A);
    assert_eq!(target.inbound_allows(A, 7, 1_001), Ok(inbound));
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
        edge_allowed(
            NetworkPresence::Active,
            CaptureIntent::Off,
            InputOrigin::LocalPhysical
        ),
        Err(RejectReason::CaptureOff)
    );

    let returned = target
        .clear_inbound_if(A, 7)
        .expect("the target can return the lease");
    assert_eq!(returned, inbound);
    assert!(target.inbounds().first().copied().is_none());
    assert_eq!(
        target.inbound_allows(A, 7, 1_002),
        Err(RejectReason::NoLease)
    );
    assert!(target.clear_inbound_if(A, 7).is_none());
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
fn local_input_preempts_only_inbound_and_never_takes_over_the_source() {
    let mut target = LeaseBook::new();
    accept(&mut target, B, A, 7, 1_000);
    assert!(target.outbound().is_none());

    let revoked = target
        .revoke_inbound_for_local_input(1_100, 50)
        .expect("local input preempts the inbound lease");
    assert_eq!(revoked.source, A);
    assert_eq!(revoked.epoch, 7);
    assert!(target.inbounds().first().copied().is_none());
    assert_eq!(
        target.inbound_allows(A, 7, 1_101),
        Err(RejectReason::NoLease)
    );
    assert_eq!(target.cooldown_until_ms(), Some(1_150));
    target.record_rejection(A, 7, "LocalInput");
    assert_eq!(target.rejection(), Some((A, 7, "LocalInput")));
    assert!(target.outbound().is_none());
    assert!(
        project_focus(
            B,
            LOCAL_GENERATION,
            target.outbound(),
            target.inbounds().first().copied()
        )
        .is_local(B)
    );

    let mut source = LeaseBook::new();
    source
        .begin_outbound(B, 7, 1_000, TTL_MS)
        .expect("outbound claim");
    source
        .activate_outbound(B, 7, 1_000, TTL_MS)
        .expect("ack activates");
    assert!(source.outbound().expect("active outbound").is_active());
    let released = source
        .clear_outbound_if(B, 7)
        .expect("the source clears its own outbound");
    assert_eq!(released.target, B);
    assert!(source.outbound().is_none());
    assert!(
        target.outbound().is_none(),
        "preemption must not fabricate an outbound lease on the target"
    );

    assert_eq!(
        target.accept_claim(B, A, 8, 1_149, TTL_MS),
        Err(RejectReason::Cooldown)
    );
    assert!(target.accept_claim(B, A, 8, 1_150, TTL_MS).is_ok());
}

#[test]
fn first_input_after_ack_requires_the_matching_source_and_epoch() {
    let mut target = LeaseBook::new();
    accept(&mut target, B, A, 7, 1_000);

    let mut source = LeaseBook::new();
    source
        .begin_outbound(B, 7, 1_000, TTL_MS)
        .expect("outbound claim");
    let active = source
        .activate_outbound(B, 7, 1_050, TTL_MS)
        .expect("ack activates");
    assert!(active.is_active());

    assert!(
        target.inbound_allows(A, 7, 1_051).is_ok(),
        "the first frame after the ack is accepted"
    );
    assert_eq!(
        target.inbound_allows(A, 6, 1_051),
        Err(RejectReason::NoLease),
        "a stale epoch is rejected, not silently dropped"
    );
    assert_eq!(
        target.inbound_allows(C, 7, 1_051),
        Err(RejectReason::SourceMismatch)
    );
    assert_eq!(
        LeaseBook::new().inbound_allows(A, 7, 1_051),
        Err(RejectReason::NoLease)
    );

    target.clear_inbound_if(A, 7);
    assert_eq!(
        target.inbound_allows(A, 7, 1_052),
        Err(RejectReason::NoLease)
    );
}

fn reciprocal_books() -> (LeaseBook, LeaseBook) {
    let mut a = LeaseBook::new();
    let mut b = LeaseBook::new();
    a.begin_outbound(B, 7, 1_000, TTL_MS).expect("A claims B");
    b.begin_outbound(A, 7, 1_000, TTL_MS).expect("B claims A");
    (a, b)
}

#[test]
fn reciprocal_claims_converge_on_the_smaller_peer_for_both_orders() {
    for a_first in [true, false] {
        let (mut a, mut b) = reciprocal_books();
        let at_a;
        let at_b;
        if a_first {
            at_a = a.accept_claim(A, B, 7, 1_010, TTL_MS);
            at_b = b.accept_claim(B, A, 7, 1_010, TTL_MS);
        } else {
            at_b = b.accept_claim(B, A, 7, 1_010, TTL_MS);
            at_a = a.accept_claim(A, B, 7, 1_010, TTL_MS);
        }

        assert_eq!(
            at_a.expect_err("the larger peer refuses the reciprocal claim"),
            RejectReason::Reciprocal
        );
        let accepted = at_b.expect("the smaller peer accepts the reciprocal claim");
        assert_eq!(accepted.inbound.source, A);
        assert_eq!(
            accepted
                .cancelled_outbound
                .expect("own outbound cancelled")
                .target,
            A
        );

        assert!(a.inbounds().first().copied().is_none());
        assert_eq!(a.outbound().expect("A keeps its outbound").target, B);
        assert!(b.outbound().is_none());
        assert_eq!(
            b.inbounds()
                .first()
                .copied()
                .expect("B keeps A's inbound")
                .source,
            A
        );

        a.activate_outbound(B, 7, 1_100, TTL_MS)
            .expect("B acknowledges A's claim");
        assert_eq!(
            project_focus(
                A,
                LOCAL_GENERATION,
                a.outbound(),
                a.inbounds().first().copied()
            )
            .owner,
            B
        );
        assert!(
            project_focus(
                B,
                LOCAL_GENERATION,
                b.outbound(),
                b.inbounds().first().copied()
            )
            .is_local(B)
        );
    }
}

#[test]
fn a_second_source_gets_lease_busy_and_the_first_keeps_the_target() {
    let mut target = LeaseBook::new();
    accept(&mut target, B, C, 3, 1_000);

    assert_eq!(
        target.accept_claim(B, A, 4, 1_010, TTL_MS),
        Err(RejectReason::LeaseBusy)
    );
    assert_eq!(
        target
            .inbounds()
            .first()
            .copied()
            .expect("C keeps the lease")
            .source,
        C
    );
    assert_eq!(
        target.inbound_allows(A, 4, 1_011),
        Err(RejectReason::SourceMismatch)
    );
}

#[test]
fn disconnect_clears_only_leases_touching_that_peer() {
    let mut book = LeaseBook::new();
    book.begin_outbound(B, 7, 1_000, TTL_MS)
        .expect("outbound claim");
    book.activate_outbound(B, 7, 1_000, TTL_MS)
        .expect("ack activates");
    // Role exclusivity: a node operating a target cannot also be a target.
    assert_eq!(
        book.accept_claim(A, C, 3, 1_000, TTL_MS),
        Err(RejectReason::LeaseBusy)
    );

    let outbound = book.outbound().expect("outbound to B");
    let cleared = book
        .clear_outbound_if(outbound.target, outbound.epoch)
        .expect("B's disconnect clears the outbound");
    assert_eq!(cleared.target, B);
    assert!(book.outbound().is_none());

    accept(&mut book, A, C, 3, 1_100);
    assert_eq!(
        book.inbounds()
            .first()
            .copied()
            .expect("C's inbound")
            .source,
        C
    );
    assert_eq!(
        book.inbound_allows(B, 7, 1_100),
        Err(RejectReason::SourceMismatch),
        "reconnect must not recreate a lease for the disconnected peer"
    );
    assert!(book.inbound_allows(C, 3, 1_100).is_ok());

    let inbound = book.inbounds().first().copied().expect("inbound from C");
    book.clear_inbound_if(inbound.source, inbound.epoch)
        .expect("C's disconnect clears the inbound");
    assert!(book.inbounds().first().copied().is_none());
    assert!(book.outbound().is_none());
    assert_eq!(book.inbound_allows(C, 3, 1_200), Err(RejectReason::NoLease));
    assert_eq!(book.inbound_allows(B, 7, 1_200), Err(RejectReason::NoLease));
    assert!(
        project_focus(
            A,
            LOCAL_GENERATION,
            book.outbound(),
            book.inbounds().first().copied()
        )
        .is_local(A)
    );
}

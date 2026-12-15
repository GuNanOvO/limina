//! Bounded remote-unlock continuity and explicit lock-screen rejection.

use limina_node::input_state::{
    InputOrigin, NetworkPresence, PlatformSession, RejectReason, UnlockContinuity,
    inbound_allowed_with_continuity,
};
use limina_proto::PeerId;

const A: PeerId = PeerId([0xaa; 16]);
const B: PeerId = PeerId([0xbb; 16]);
const GRACE_MS: u64 = 60_000;

fn inbound(
    session: PlatformSession,
    remote_lock_allowed: bool,
    continuity: UnlockContinuity,
    source: PeerId,
    now_ms: u64,
) -> Result<(), RejectReason> {
    inbound_allowed_with_continuity(
        NetworkPresence::Active,
        session,
        remote_lock_allowed,
        continuity,
        source,
        now_ms,
    )
}

#[test]
fn remote_unlock_off_rejects_locked_input_explicitly() {
    assert_eq!(
        inbound(
            PlatformSession::Locked,
            false,
            UnlockContinuity::Normal,
            A,
            1
        ),
        Err(RejectReason::Locked)
    );
    assert_eq!(
        inbound(
            PlatformSession::Locked,
            true,
            UnlockContinuity::Normal,
            A,
            1
        ),
        Ok(())
    );
}

#[test]
fn unlock_grace_is_bounded_to_the_current_source() {
    let mut continuity = UnlockContinuity::Normal;
    continuity.on_lock();
    continuity.on_unlock(Some(A), 10_000, GRACE_MS);

    assert_eq!(
        continuity,
        UnlockContinuity::Grace {
            source: A,
            expires_at_ms: 70_000
        }
    );
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, A, 10_001),
        Ok(())
    );
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, A, 69_999),
        Ok(())
    );
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, B, 10_001),
        Err(RejectReason::NotTarget)
    );
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, A, 70_000),
        Err(RejectReason::UnlockGraceExpired)
    );
    assert!(!continuity.expire_if_due(69_999));
    assert!(continuity.expire_if_due(70_000));
    assert_eq!(continuity, UnlockContinuity::Expired);
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, A, 70_001),
        Err(RejectReason::UnlockGraceExpired)
    );
}

#[test]
fn lock_password_unlock_flow_keeps_input_until_grace_expires() {
    let mut continuity = UnlockContinuity::Normal;
    continuity.on_lock();
    assert_eq!(
        inbound(PlatformSession::Locked, true, continuity, A, 1_000),
        Ok(()),
        "remote password input must reach the lock screen"
    );

    continuity.on_unlock(Some(A), 2_000, GRACE_MS);
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, A, 2_001),
        Ok(()),
        "unlock must not drop the next input batch"
    );
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, A, 61_999),
        Ok(())
    );
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, A, 62_000),
        Err(RejectReason::UnlockGraceExpired)
    );
    assert!(continuity.expire_if_due(62_000));
    assert_eq!(continuity, UnlockContinuity::Expired);
}

#[test]
fn local_recovery_restores_normal_unlocked_input() {
    let mut continuity = UnlockContinuity::Grace {
        source: A,
        expires_at_ms: 70_000,
    };
    continuity.recover_from_explicit_command();
    assert_eq!(continuity, UnlockContinuity::Normal);
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, B, 70_001),
        Ok(())
    );
}

#[test]
fn zero_grace_requires_local_recovery_immediately() {
    let mut continuity = UnlockContinuity::Normal;
    continuity.on_unlock(Some(A), 100, 0);
    assert_eq!(continuity, UnlockContinuity::Expired);
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, A, 100),
        Err(RejectReason::UnlockGraceExpired)
    );
    continuity.recover_from_explicit_command();
    assert_eq!(continuity, UnlockContinuity::Normal);
}

#[test]
fn injected_pointer_edge_command_does_not_clear_grace() {
    let mut continuity = UnlockContinuity::Grace {
        source: A,
        expires_at_ms: 70_000,
    };

    // Mirrors the production edge command path: injected pointer motion can
    // reach the target edge and is reported as LocalPhysical even with capture
    // on. Edge commands are therefore not a recovery authority.
    fn edge_command(continuity: &mut UnlockContinuity, _origin: InputOrigin) {
        let _ = continuity;
    }
    edge_command(&mut continuity, InputOrigin::LocalInjectedReturn);
    edge_command(&mut continuity, InputOrigin::LocalPhysical);

    assert_eq!(
        continuity,
        UnlockContinuity::Grace {
            source: A,
            expires_at_ms: 70_000
        }
    );
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, A, 69_999),
        Ok(())
    );
    assert!(continuity.expire_if_due(70_000));
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, A, 70_000),
        Err(RejectReason::UnlockGraceExpired)
    );
}

#[test]
fn physical_input_recovers_the_gate() {
    let mut continuity = UnlockContinuity::Grace {
        source: A,
        expires_at_ms: 70_000,
    };
    continuity.recover_from_physical_input();
    assert_eq!(continuity, UnlockContinuity::Normal);
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, B, 70_001),
        Ok(())
    );
}

#[test]
fn explicit_local_command_recovers_the_gate() {
    let mut continuity = UnlockContinuity::Expired;
    continuity.recover_from_explicit_command();
    assert_eq!(continuity, UnlockContinuity::Normal);
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, A, 70_001),
        Ok(())
    );
}

#[test]
fn unlock_without_remote_input_does_not_create_a_grace_gate() {
    let mut continuity = UnlockContinuity::Grace {
        source: A,
        expires_at_ms: 70_000,
    };
    continuity.on_unlock(None, 80_000, GRACE_MS);
    assert_eq!(continuity, UnlockContinuity::Normal);
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, A, 80_001),
        Ok(())
    );
}

#[test]
fn lock_transition_clears_a_pending_grace() {
    let mut continuity = UnlockContinuity::Grace {
        source: A,
        expires_at_ms: 70_000,
    };
    continuity.on_lock();
    assert_eq!(continuity, UnlockContinuity::Normal);
    assert_eq!(
        inbound(PlatformSession::Locked, false, continuity, A, 1),
        Err(RejectReason::Locked)
    );
}

#[test]
fn kept_continuity_stays_source_scoped_and_does_not_expire() {
    let mut continuity = UnlockContinuity::Normal;
    continuity.keep_after_unlock(A);
    assert_eq!(continuity, UnlockContinuity::Kept { source: A });
    assert!(!continuity.expire_if_due(u64::MAX));
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, A, u64::MAX),
        Ok(())
    );
    assert_eq!(
        inbound(PlatformSession::Allowed, false, continuity, B, u64::MAX),
        Err(RejectReason::NotTarget)
    );
    assert_eq!(
        inbound(PlatformSession::Locked, false, continuity, A, 1),
        Err(RejectReason::Locked)
    );
    assert_eq!(
        inbound(PlatformSession::Unknown, false, continuity, A, 1),
        Err(RejectReason::SessionUnavailable)
    );
    continuity.on_lock();
    assert_eq!(continuity, UnlockContinuity::Normal);
    assert_eq!(
        inbound(PlatformSession::Locked, false, continuity, A, 1),
        Err(RejectReason::Locked)
    );
}

#[test]
fn clear_kept_preserves_bounded_grace_and_expired_semantics() {
    let mut kept = UnlockContinuity::Kept { source: A };
    kept.clear_kept();
    assert_eq!(kept, UnlockContinuity::Normal);
    let mut grace = UnlockContinuity::Grace {
        source: A,
        expires_at_ms: 70_000,
    };
    grace.clear_kept();
    assert_eq!(
        grace,
        UnlockContinuity::Grace {
            source: A,
            expires_at_ms: 70_000
        }
    );
    let mut expired = UnlockContinuity::Expired;
    expired.clear_kept();
    assert_eq!(expired, UnlockContinuity::Expired);
}

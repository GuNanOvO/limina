//! Remote-unlock policy: a validated password unlock returns the target to
//! normal unlocked sharing without a post-unlock grace window or source lock.

use limina_config::ConflictMode;
use limina_node::input_state::{
    CaptureIntent, LeaseBook, NetworkPresence, PlatformSession, RejectReason, inbound_allowed,
    inbound_verdict,
};
use limina_node::session::{
    LogindPolicy, LogindState, SessionGate, logind_policy, remote_lock_input_allowed,
};
use limina_proto::PeerId;

const P: PeerId = PeerId([0x70; 16]);
const I: PeerId = PeerId([0x11; 16]);
const W: PeerId = PeerId([0x77; 16]);
const UID: u32 = 1000;
const TTL_MS: u64 = 600_000;

fn logind(locked: bool) -> LogindState {
    LogindState {
        locked: Some(locked),
        active: Some(true),
        active_uid: Some(UID),
    }
}

#[test]
fn locked_session_requires_remote_lock_opt_in_and_other_states_fail_closed() {
    assert_eq!(logind_policy(&logind(true), UID), LogindPolicy::Locked);
    assert!(!remote_lock_input_allowed(&logind(true), UID, false));
    assert!(remote_lock_input_allowed(&logind(true), UID, true));

    for session in [
        PlatformSession::Inactive,
        PlatformSession::Unknown,
        PlatformSession::Blocked,
    ] {
        for remote_lock_allowed in [false, true] {
            assert!(!inbound_allowed(
                NetworkPresence::Active,
                session,
                remote_lock_allowed
            ));
            assert!(!inbound_allowed(
                NetworkPresence::Away,
                session,
                remote_lock_allowed
            ));
            assert!(!inbound_allowed(
                NetworkPresence::Left,
                session,
                remote_lock_allowed
            ));
            assert!(!inbound_allowed(
                NetworkPresence::Closed,
                session,
                remote_lock_allowed
            ));
        }
    }
    assert_eq!(
        inbound_verdict(NetworkPresence::Active, PlatformSession::Locked, false),
        Err(RejectReason::Locked)
    );
    assert_eq!(
        inbound_verdict(NetworkPresence::Active, PlatformSession::Allowed, false),
        Ok(())
    );
}

#[test]
fn remote_unlock_allows_all_members_and_keeps_capture_off_after_long_wait() {
    let mut gate = SessionGate {
        capture_intent: CaptureIntent::On,
        platform_session: PlatformSession::Allowed,
        ..SessionGate::default()
    };
    let mut leases = LeaseBook::with_conflict_mode(ConflictMode::BlendConcurrent);

    // P locks: capture is forced off and fail-closed, but remote unlock is
    // explicitly enabled so the paired source I can enter the lock screen.
    gate.capture_intent = CaptureIntent::Off;
    gate.platform_session = PlatformSession::Locked;
    gate.logind_lockdown = true;
    gate.remote_lock_allowed = remote_lock_input_allowed(&logind(true), UID, true);
    assert_eq!(gate.capture_intent, CaptureIntent::Off);
    assert!(gate.inbound_allowed(NetworkPresence::Active));

    // I crosses into P and enters the password. The claim was accepted while
    // locked and remains valid after the session becomes unlocked.
    let now = 1_000;
    leases
        .accept_claim(P, I, 10, now, TTL_MS)
        .expect("remote-unlock source claim");
    assert_eq!(
        leases.inbound_allows(I, 10, now + 1),
        Ok(leases.inbound_for(I).expect("I holds the lease"))
    );

    gate.platform_session = PlatformSession::Allowed;
    gate.logind_lockdown = false;
    gate.remote_lock_allowed = remote_lock_input_allowed(&logind(false), UID, true);
    assert_eq!(gate.capture_intent, CaptureIntent::Off);
    assert!(!gate.capture_desired(P, P));
    assert!(gate.inbound_allowed(NetworkPresence::Active));

    // More than the old 60-second grace window passes. No expiry gate or
    // unlock-source restriction exists: the active lease, returning to I and
    // re-entering P, and a third member W all continue normally.
    let much_later = now + 121_000;
    assert!(leases.inbound_allows(I, 10, much_later).is_ok());
    assert!(gate.inbound_allowed(NetworkPresence::Active));

    leases
        .clear_inbound_if(I, 10)
        .expect("I returns to its own edge");
    leases
        .accept_claim(P, I, 11, much_later + 1, TTL_MS)
        .expect("I re-enters P after a long wait");

    leases
        .accept_claim(P, W, 20, much_later + 2, TTL_MS)
        .expect("third member W can enter P too");
    assert!(leases.inbound_allows(I, 11, much_later + 3).is_ok());
    assert!(leases.inbound_allows(W, 20, much_later + 3).is_ok());
    assert_eq!(gate.capture_intent, CaptureIntent::Off);
    assert!(!gate.capture_desired(P, P));

    // A real lock clears local authority again, but a later valid password
    // unlock again admits every authenticated member without a timer.
    gate.platform_session = PlatformSession::Locked;
    gate.logind_lockdown = true;
    gate.capture_intent = CaptureIntent::Off;
    gate.remote_lock_allowed = remote_lock_input_allowed(&logind(true), UID, true);
    assert!(gate.inbound_allowed(NetworkPresence::Active));
    gate.apply_logind_policy(LogindPolicy::Allow);
    gate.logind_lockdown = false;
    gate.remote_lock_allowed = remote_lock_input_allowed(&logind(false), UID, true);
    assert!(gate.inbound_allowed(NetworkPresence::Active));
    assert_eq!(gate.capture_intent, CaptureIntent::Off);
}

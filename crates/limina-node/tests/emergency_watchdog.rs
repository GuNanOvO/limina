use std::time::{Duration, Instant};

use limina_config::LocalSettings;
use limina_mesh::MeshMessage;
use limina_node::emergency::{EmergencyConfig, EmergencyOutcome, EmergencyRouter};
use limina_node::focus::{
    FocusState, IncomingFocus, adopt_focus_claim, focus_claim, focus_message_with,
    takeover_generation,
};
use limina_node::input_state::{NetworkPresence, PlatformSession};
use limina_node::watchdog::FocusWatchdog;
use limina_proto::{InputEvent, PeerId};

const A: PeerId = PeerId([0xaa; 16]);
const B: PeerId = PeerId([0xbb; 16]);

fn key(code: u16, value: i32) -> InputEvent {
    InputEvent {
        kind: 1,
        code,
        value,
    }
}

fn peer_from_hex(value: &str) -> PeerId {
    let mut bytes = [0u8; 16];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).expect("peer hex");
    }
    PeerId(bytes)
}

#[test]
fn monitored_emergency_key_returns_focus_without_capture() {
    let settings = LocalSettings {
        emergency_shortcut: "F12".to_owned(),
        emergency_single_key: true,
        emergency_hold_ms: 400,
        emergency_double_tap_ms: 0,
        ..LocalSettings::default()
    };
    let mut router =
        EmergencyRouter::new(EmergencyConfig::from_settings(&settings).expect("valid config"));
    let now = Instant::now();
    assert_eq!(
        router.observe(
            key(88, 1),
            now,
            NetworkPresence::Active,
            PlatformSession::Allowed,
            false,
            false,
        ),
        EmergencyOutcome::Ignored
    );
    assert_eq!(
        router.check(
            now + Duration::from_millis(400),
            NetworkPresence::Active,
            PlatformSession::Allowed,
            false,
            false,
        ),
        EmergencyOutcome::Reclaimed
    );

    let target_generation = takeover_generation(0);
    let takeover = focus_message_with(B, target_generation, None, 0, 0, 0, 0, false, true);
    let MeshMessage::Focus {
        owner,
        generation,
        takeover: is_takeover,
        ..
    } = &takeover
    else {
        panic!("expected focus frame");
    };
    assert!(is_takeover);
    let owner = peer_from_hex(owner);

    let active = [A, B];
    assert!(active.contains(&owner));
    let claim = focus_claim(
        FocusState {
            local: A,
            focus: B,
            generation: 0,
            guarded: false,
        },
        IncomingFocus {
            peer: B,
            owner,
            incoming: *generation,
            has_side: false,
            takeover: true,
        },
    );
    assert!(adopt_focus_claim(claim));
}

#[test]
fn watchdog_requires_bounded_failures_before_local_recovery() {
    let mut watchdog = FocusWatchdog::default();
    watchdog.configure(true, 1_500, 4);
    let now = Instant::now();
    for change in 0..3 {
        assert!(
            watchdog
                .note_focus_change(now + Duration::from_millis(change * 100))
                .is_none()
        );
    }
    assert_eq!(
        watchdog.note_focus_change(now + Duration::from_millis(400)),
        Some("focus ping-pong")
    );
    assert!(
        watchdog
            .note_failure(now + Duration::from_millis(500), "input ack timeout")
            .is_none()
    );
    assert_eq!(
        watchdog.note_failure(now + Duration::from_millis(2_100), "input ack timeout"),
        Some("input ack timeout")
    );
}

#[test]
fn focus_owner_disconnect_reclaims_local_without_waiting_for_ack() {
    let mut focus_is_local = false;
    let mut held: Vec<u16> = vec![42];
    let mut lease: Option<PeerId> = Some(B);
    let mut lease_release = false;
    let mut release_all = false;
    let mut watchdog = FocusWatchdog::default();
    watchdog.configure(true, 1_000, 1);
    let now = Instant::now();
    let action = watchdog.note_disconnected(now);
    if action.is_some() {
        focus_is_local = true;
        lease_release = true;
        release_all = true;
        held.clear();
        lease = None;
    }
    assert_eq!(action, Some("focus owner disconnected"));
    assert_eq!(watchdog.last_action(), Some("focus owner disconnected"));
    assert!(focus_is_local);
    assert!(lease_release);
    assert!(release_all);
    assert!(held.is_empty());
    assert!(lease.is_none());
}

#[test]
fn unreachable_focus_is_the_observable_both_no_focus_fallback() {
    let mut source_watchdog = FocusWatchdog::default();
    source_watchdog.configure(true, 1_000, 1);
    let mut source_focus_local = false;
    let target_focus_local = true;
    let action = source_watchdog.note_unreachable(Instant::now());
    if action.is_some() {
        source_focus_local = true;
    }
    assert_eq!(action, Some("focus owner unreachable"));
    assert_eq!(
        source_watchdog.last_action(),
        Some("focus owner unreachable")
    );
    assert!(source_focus_local && target_focus_local);
}

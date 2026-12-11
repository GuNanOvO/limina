
use std::time::{Duration, Instant};

use limina_config::LocalSettings;
use limina_mesh::MeshMessage;
use limina_node::emergency::{EmergencyConfig, EmergencyGesture};
use limina_node::focus::{
    FocusState, IncomingFocus, adopt_focus_claim, focus_claim, focus_message_with,
    takeover_generation,
};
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
    let mut gesture = EmergencyGesture::new(
        EmergencyConfig::from_settings(&settings).expect("valid emergency config"),
    );
    let now = Instant::now();
    assert!(!gesture.observe(key(88, 1), now));
    assert!(gesture.check(now + Duration::from_millis(400)));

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

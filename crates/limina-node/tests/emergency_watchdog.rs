//! Emergency gesture and watchdog recovery signals. These tests drive the
//! production `EmergencyRouter` and `FocusWatchdog`; no daemon, mesh, or
//! hardware is involved.

use std::time::{Duration, Instant};

use limina_config::{EmergencyTriggerMode, LocalSettings};
use limina_node::emergency::{EmergencyConfig, EmergencyOutcome, EmergencyRouter};
use limina_node::input_state::{NetworkPresence, PlatformSession};
use limina_node::watchdog::FocusWatchdog;
use limina_proto::InputEvent;

fn key(code: u16, value: i32) -> InputEvent {
    InputEvent {
        kind: 1,
        code,
        value,
    }
}

#[test]
fn monitored_emergency_key_reclaims_after_hold() {
    let settings = LocalSettings {
        emergency_shortcut: "F12".to_owned(),
        emergency_single_key: true,
        emergency_trigger_mode: EmergencyTriggerMode::Hold,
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
fn disconnect_and_unreachable_are_reported_once_per_window() {
    let mut watchdog = FocusWatchdog::default();
    watchdog.configure(true, 1_000, 1);
    let now = Instant::now();

    assert_eq!(
        watchdog.note_disconnected(now),
        Some("focus owner disconnected")
    );
    assert_eq!(watchdog.last_action(), Some("focus owner disconnected"));
    assert!(
        watchdog
            .note_unreachable(now + Duration::from_millis(500))
            .is_none()
    );
    assert_eq!(
        watchdog.note_unreachable(now + Duration::from_millis(1_100)),
        Some("focus owner unreachable")
    );
    assert_eq!(watchdog.last_action(), Some("focus owner unreachable"));
}

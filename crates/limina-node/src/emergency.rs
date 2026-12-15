//! Configurable emergency-focus gesture over the read-only local monitor.
//! The monitor is independent of input capture, so a target that is currently
//! receiving remote input can still ask for its focus and injected state back.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use limina_config::{EmergencyTriggerMode, LocalSettings};
use limina_input::shortcuts::{Shortcut, is_modifier_key, parse_shortcut};
use limina_proto::InputEvent;

use crate::input_state::{NetworkPresence, PlatformSession};

const EVENT_KEY: u16 = 1;
const FALLBACK_SHORTCUT: &str = "Ctrl+Alt+Shift+F12";

#[derive(Debug, Clone)]
pub struct EmergencyConfig {
    pub shortcut: Shortcut,
    pub single_key: bool,
    pub trigger_mode: Option<EmergencyTriggerMode>,
    pub tap_count: u32,
    pub hold: Duration,
    pub double_tap: Duration,
    pub allow_inactive: bool,
}

impl EmergencyConfig {
    pub fn from_settings(settings: &LocalSettings) -> Result<Self, String> {
        let fallback = settings.emergency_shortcut.trim().is_empty();
        let input = if fallback && settings.emergency_single_key {
            "F12"
        } else if fallback {
            FALLBACK_SHORTCUT
        } else {
            settings.emergency_shortcut.trim()
        };
        let shortcut = parse_shortcut(input).map_err(|err| err.to_string())?;
        if settings.emergency_single_key && shortcut.keys.len() != 1 {
            return Err("single-key emergency requires one key".to_owned());
        }
        if !(2..=5).contains(&settings.emergency_tap_count) {
            return Err("emergency tap count must be 2..=5".to_owned());
        }
        Ok(Self {
            shortcut,
            single_key: settings.emergency_single_key,
            trigger_mode: settings.emergency_trigger_mode,
            tap_count: settings.emergency_tap_count,
            hold: Duration::from_millis(settings.emergency_hold_ms),
            double_tap: Duration::from_millis(settings.emergency_double_tap_ms),
            allow_inactive: settings.emergency_allow_inactive,
        })
    }

    pub fn uses_single_key(&self) -> bool {
        if self.trigger_mode.is_some() {
            self.shortcut.keys.len() == 1
        } else {
            self.single_key || (self.shortcut.keys.len() == 1 && is_modifier_key(self.shortcut.key))
        }
    }
}

#[derive(Debug)]
pub struct EmergencyGesture {
    config: EmergencyConfig,
    held: BTreeSet<u16>,
    chord_started: Option<Instant>,
    chord_active: bool,
    last_press: Option<Instant>,
    tap_progress: u32,
    fired: bool,
}

impl EmergencyGesture {
    pub fn new(config: EmergencyConfig) -> Self {
        Self {
            config,
            held: BTreeSet::new(),
            chord_started: None,
            chord_active: false,
            last_press: None,
            tap_progress: 0,
            fired: false,
        }
    }

    pub fn config(&self) -> &EmergencyConfig {
        &self.config
    }

    fn fires_on_press(&self) -> bool {
        match self.config.trigger_mode {
            Some(EmergencyTriggerMode::Press) => true,
            Some(_) => false,
            None => !self.config.uses_single_key(),
        }
    }

    pub fn consumes(&self, event: &InputEvent) -> bool {
        if event.kind != EVENT_KEY || event.value == 0 || !self.fires_on_press() {
            return false;
        }
        if self.config.uses_single_key() {
            return event.code == self.config.shortcut.key;
        }
        event.code == self.config.shortcut.key
            && self
                .config
                .shortcut
                .matches(event.code, |code| self.held.contains(&code))
    }

    fn chord_matches(&self) -> bool {
        self.config
            .shortcut
            .matches_held(|code| self.held.contains(&code))
    }

    fn fire(&mut self) -> bool {
        self.fired = true;
        self.chord_started = None;
        self.last_press = None;
        self.tap_progress = 0;
        true
    }

    fn note_tap(&mut self, now: Instant) -> bool {
        if self.config.double_tap.is_zero() {
            return false;
        }
        if self
            .last_press
            .is_some_and(|last| now.saturating_duration_since(last) <= self.config.double_tap)
        {
            self.tap_progress = self.tap_progress.saturating_add(1);
        } else {
            self.tap_progress = 1;
        }
        self.last_press = Some(now);
        if self.tap_progress >= self.config.tap_count {
            self.fire()
        } else {
            false
        }
    }

    pub fn observe(&mut self, event: InputEvent, now: Instant) -> bool {
        if event.kind != EVENT_KEY {
            return false;
        }
        let pressed = event.value != 0;
        if !pressed {
            self.held.remove(&event.code);
            if self.config.shortcut.keys.contains(&event.code)
                || (!self.config.uses_single_key() && !self.chord_matches())
            {
                self.chord_started = None;
                self.chord_active = false;
            }
            if !self
                .config
                .shortcut
                .keys
                .iter()
                .any(|code| self.held.contains(code))
            {
                self.fired = false;
            }
            return false;
        }
        if event.value == 2 {
            return false;
        }
        self.held.insert(event.code);
        if self.fired {
            return false;
        }
        let single = self.config.uses_single_key();
        let matched = if single {
            event.code == self.config.shortcut.key
        } else {
            self.chord_matches()
        };
        if !matched {
            return false;
        }
        match self.config.trigger_mode {
            Some(EmergencyTriggerMode::Press) => self.fire(),
            Some(EmergencyTriggerMode::Hold) => {
                if self.config.hold.is_zero() {
                    return false;
                }
                if single {
                    self.chord_started.get_or_insert(now);
                } else if !self.chord_active {
                    self.chord_active = true;
                    self.chord_started.get_or_insert(now);
                }
                false
            }
            Some(EmergencyTriggerMode::MultiTap) => {
                if single {
                    self.note_tap(now)
                } else if !self.chord_active {
                    self.chord_active = true;
                    self.note_tap(now)
                } else {
                    false
                }
            }
            None if single => {
                // Legacy single-key behavior: firing on a deliberate hold
                // and/or double tap remains available together.
                if !self.config.double_tap.is_zero() {
                    if self.last_press.is_some_and(|last| {
                        now.saturating_duration_since(last) <= self.config.double_tap
                    }) {
                        self.last_press = None;
                        self.chord_started = None;
                        return self.fire();
                    }
                    self.last_press = Some(now);
                }
                if !self.config.hold.is_zero() {
                    self.chord_started.get_or_insert(now);
                }
                false
            }
            None => self.fire(),
        }
    }

    pub fn check(&mut self, now: Instant) -> bool {
        if self.fired {
            return false;
        }
        let Some(started) = self.chord_started else {
            return false;
        };
        if self.config.hold.is_zero() {
            return false;
        }
        if now.saturating_duration_since(started) >= self.config.hold {
            self.fire()
        } else {
            false
        }
    }

    pub fn reset(&mut self) {
        self.held.clear();
        self.chord_started = None;
        self.chord_active = false;
        self.last_press = None;
        self.tap_progress = 0;
        self.fired = false;
    }
}

/// The local emergency runtime contract: when the gesture fires, produce
/// one of three outcomes. The policy is deliberately independent of capture
/// and of `focus_lock`; a target being operated remotely can always ask for
/// its focus back locally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmergencyOutcome {
    Ignored,
    Refused,
    Reclaimed,
}

pub const EMERGENCY_COOLDOWN: Duration = Duration::from_secs(2);

/// The runtime-facing state machine. Keeping the gate here makes the
/// capture-off, away/locked, focus-lock, and rate-limit rules testable without
/// constructing a full daemon.
#[derive(Debug)]
pub struct EmergencyRouter {
    gesture: EmergencyGesture,
    allow_inactive: bool,
    last_trigger: Option<Instant>,
}

impl EmergencyRouter {
    pub fn new(config: EmergencyConfig) -> Self {
        Self {
            allow_inactive: config.allow_inactive,
            gesture: EmergencyGesture::new(config),
            last_trigger: None,
        }
    }

    pub fn config(&self) -> &EmergencyConfig {
        self.gesture.config()
    }

    pub fn observe(
        &mut self,
        event: InputEvent,
        now: Instant,
        presence: NetworkPresence,
        session: PlatformSession,
        focus_local: bool,
        lease_active: bool,
    ) -> EmergencyOutcome {
        let fired = self.gesture.observe(event, now);
        self.finish(fired, now, presence, session, focus_local, lease_active)
    }

    pub fn check(
        &mut self,
        now: Instant,
        presence: NetworkPresence,
        session: PlatformSession,
        focus_local: bool,
        lease_active: bool,
    ) -> EmergencyOutcome {
        let fired = self.gesture.check(now);
        self.finish(fired, now, presence, session, focus_local, lease_active)
    }

    pub fn consumes(&self, event: &InputEvent) -> bool {
        self.gesture.consumes(event)
    }

    pub fn reset(&mut self) {
        self.gesture.reset();
    }

    fn finish(
        &mut self,
        fired: bool,
        now: Instant,
        presence: NetworkPresence,
        session: PlatformSession,
        focus_local: bool,
        lease_active: bool,
    ) -> EmergencyOutcome {
        if !fired {
            return EmergencyOutcome::Ignored;
        }
        if !emergency_permitted(presence, session, self.allow_inactive) {
            self.gesture.reset();
            return EmergencyOutcome::Refused;
        }
        if focus_local && !lease_active {
            return EmergencyOutcome::Ignored;
        }
        if self
            .last_trigger
            .is_some_and(|last| now.saturating_duration_since(last) < EMERGENCY_COOLDOWN)
        {
            self.gesture.reset();
            return EmergencyOutcome::Refused;
        }
        self.last_trigger = Some(now);
        EmergencyOutcome::Reclaimed
    }
}

/// Away and locked sessions fail closed unless the user opted in. Left/closed
/// networks stay local as well. `focus_lock` is intentionally not a parameter:
/// it gates edge handoff, never local self-recovery.
pub fn emergency_permitted(
    presence: NetworkPresence,
    session: PlatformSession,
    allow_inactive: bool,
) -> bool {
    (presence == NetworkPresence::Active && session == PlatformSession::Allowed) || allow_inactive
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_state::{NetworkPresence, PlatformSession};
    use limina_config::LocalSettings;

    fn settings(shortcut: &str) -> LocalSettings {
        LocalSettings {
            emergency_shortcut: shortcut.to_owned(),
            ..Default::default()
        }
    }

    fn key(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: EVENT_KEY,
            code,
            value,
        }
    }

    #[test]
    fn chord_fires_immediately_and_single_key_uses_hold_or_double_tap() {
        let mut gesture = EmergencyGesture::new(
            EmergencyConfig::from_settings(&settings("Ctrl+Alt+K")).expect("config"),
        );
        let now = Instant::now();
        assert!(!gesture.observe(key(29, 1), now));
        assert!(!gesture.observe(key(56, 1), now));
        assert!(gesture.observe(key(37, 1), now));

        let mut single = settings("F12");
        single.emergency_single_key = true;
        single.emergency_double_tap_ms = 0;
        single.emergency_hold_ms = 500;
        let mut gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&single).expect("config"));
        let now = Instant::now();
        assert!(!gesture.observe(key(88, 1), now));
        assert!(!gesture.check(now + Duration::from_millis(499)));
        assert!(gesture.check(now + Duration::from_millis(500)));

        let mut single = settings("F12");
        single.emergency_single_key = true;
        single.emergency_hold_ms = 5000;
        single.emergency_double_tap_ms = 300;
        let mut gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&single).expect("config"));
        let now = Instant::now();
        assert!(!gesture.observe(key(88, 1), now));
        assert!(!gesture.observe(key(88, 0), now));
        assert!(gesture.observe(key(88, 1), now + Duration::from_millis(100)));
    }

    #[test]
    fn single_key_hold_triggers_without_capture() {
        let mut single = settings("F12");
        single.emergency_single_key = true;
        single.emergency_double_tap_ms = 0;
        single.emergency_hold_ms = 400;
        let mut gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&single).expect("config"));
        let now = Instant::now();
        assert!(!gesture.observe(key(88, 1), now));
        assert!(!gesture.observe(key(88, 2), now));
        assert!(gesture.check(now + Duration::from_millis(400)));
    }

    #[test]
    fn default_fallback_keeps_chord_press_without_implicit_right_shift() {
        let mut gesture = EmergencyGesture::new(
            EmergencyConfig::from_settings(&LocalSettings::default()).expect("config"),
        );
        let now = Instant::now();
        assert!(!gesture.observe(key(29, 1), now));
        assert!(!gesture.observe(key(56, 1), now));
        assert!(!gesture.observe(key(42, 1), now));
        assert!(gesture.observe(key(88, 1), now));
        gesture.reset();
        assert!(!gesture.observe(key(54, 1), now));
        assert!(!gesture.check(now + Duration::from_secs(3)));
    }

    #[test]
    fn modifier_only_chord_multi_tap_requires_both_modifiers() {
        let mut local = settings("Ctrl+Shift");
        local.emergency_trigger_mode = Some(EmergencyTriggerMode::MultiTap);
        local.emergency_tap_count = 2;
        local.emergency_hold_ms = 0;
        local.emergency_double_tap_ms = 350;
        let mut gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&local).expect("config"));
        let now = Instant::now();
        assert!(!gesture.observe(key(29, 1), now));
        assert!(!gesture.observe(key(29, 0), now));
        assert!(!gesture.observe(key(29, 1), now + Duration::from_millis(30)));
        assert!(!gesture.observe(key(29, 0), now + Duration::from_millis(40)));
        assert!(!gesture.observe(key(29, 1), now + Duration::from_millis(50)));
        assert!(!gesture.observe(key(42, 1), now + Duration::from_millis(60)));
        assert!(!gesture.observe(key(42, 0), now + Duration::from_millis(70)));
        assert!(!gesture.observe(key(29, 0), now + Duration::from_millis(80)));
        assert!(!gesture.observe(key(29, 1), now + Duration::from_millis(90)));
        assert!(!gesture.observe(key(29, 0), now + Duration::from_millis(95)));
        assert!(!gesture.observe(key(29, 1), now + Duration::from_millis(100)));
        assert!(gesture.observe(key(42, 1), now + Duration::from_millis(150)));
    }

    #[test]
    fn incomplete_chord_does_not_fire_and_either_modifier_side_matches() {
        let mut gesture = EmergencyGesture::new(
            EmergencyConfig::from_settings(&settings("Ctrl+Alt+K")).expect("config"),
        );
        let now = Instant::now();
        assert!(!gesture.observe(key(29, 1), now));
        assert!(!gesture.observe(key(56, 1), now));
        assert!(!gesture.check(now + Duration::from_millis(5000)));
        gesture.reset();
        assert!(!gesture.observe(key(97, 1), now));
        assert!(!gesture.observe(key(100, 1), now));
        assert!(gesture.observe(key(37, 1), now + Duration::from_millis(1)));
    }

    #[test]
    fn emergency_key_is_consumed_only_for_a_matching_gesture() {
        let mut gesture = EmergencyGesture::new(
            EmergencyConfig::from_settings(&settings("Ctrl+Alt+K")).expect("config"),
        );
        assert!(!gesture.consumes(&key(37, 1)));
        let now = Instant::now();
        assert!(!gesture.observe(key(29, 1), now));
        assert!(!gesture.observe(key(56, 1), now));
        assert!(gesture.consumes(&key(37, 1)));
        assert!(!gesture.consumes(&key(88, 1)));
    }

    #[test]
    fn single_modifier_rshift_hold_800_triggers() {
        let mut local = settings("RShift");
        local.emergency_trigger_mode = Some(EmergencyTriggerMode::Hold);
        local.emergency_hold_ms = 800;
        local.emergency_double_tap_ms = 0;
        let mut gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&local).expect("config"));
        let now = Instant::now();
        assert!(!gesture.observe(key(54, 1), now));
        assert!(!gesture.check(now + Duration::from_millis(799)));
        assert!(gesture.check(now + Duration::from_millis(800)));
    }

    #[test]
    fn single_modifier_rshift_multi_tap_three_taps_triggers() {
        let mut local = settings("RShift");
        local.emergency_trigger_mode = Some(EmergencyTriggerMode::MultiTap);
        local.emergency_tap_count = 3;
        local.emergency_hold_ms = 0;
        local.emergency_double_tap_ms = 350;
        let mut gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&local).expect("config"));
        let now = Instant::now();
        assert!(!gesture.observe(key(54, 1), now));
        assert!(!gesture.observe(key(54, 0), now));
        assert!(!gesture.observe(key(54, 1), now + Duration::from_millis(100)));
        assert!(!gesture.observe(key(54, 0), now + Duration::from_millis(100)));
        assert!(gesture.observe(key(54, 1), now + Duration::from_millis(200)));
    }

    #[test]
    fn ctrl_alt_f12_hold_1000_and_chord_multi_tap() {
        let mut local = settings("Ctrl+Alt+F12");
        local.emergency_trigger_mode = Some(EmergencyTriggerMode::Hold);
        local.emergency_hold_ms = 1000;
        local.emergency_double_tap_ms = 0;
        let mut gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&local).expect("config"));
        let now = Instant::now();
        assert!(!gesture.observe(key(29, 1), now));
        assert!(!gesture.observe(key(56, 1), now));
        assert!(!gesture.observe(key(88, 1), now));
        assert!(!gesture.check(now + Duration::from_millis(999)));
        assert!(gesture.check(now + Duration::from_millis(1000)));

        let mut local = settings("Ctrl+Alt+K");
        local.emergency_trigger_mode = Some(EmergencyTriggerMode::MultiTap);
        local.emergency_tap_count = 2;
        local.emergency_hold_ms = 0;
        local.emergency_double_tap_ms = 350;
        let mut gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&local).expect("config"));
        let now = Instant::now();
        for code in [29, 56, 37] {
            assert!(!gesture.observe(key(code, 1), now));
        }
        for code in [37, 56, 29] {
            assert!(!gesture.observe(key(code, 0), now));
        }
        assert!(!gesture.observe(key(29, 1), now + Duration::from_millis(100)));
        assert!(!gesture.observe(key(56, 1), now + Duration::from_millis(100)));
        assert!(gesture.observe(key(37, 1), now + Duration::from_millis(100)));
    }

    #[test]
    fn press_mode_allows_single_keys_and_chords_together() {
        let mut local = settings("F12");
        local.emergency_trigger_mode = Some(EmergencyTriggerMode::Press);
        let mut gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&local).expect("config"));
        let now = Instant::now();
        assert!(gesture.observe(key(88, 1), now));
        assert!(!gesture.observe(key(88, 2), now));
        assert!(!gesture.observe(key(88, 0), now));

        let mut local = settings("Ctrl+Alt+K");
        local.emergency_trigger_mode = Some(EmergencyTriggerMode::Press);
        let mut gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&local).expect("config"));
        assert!(!gesture.observe(key(29, 1), now));
        assert!(!gesture.observe(key(56, 1), now));
        assert!(gesture.observe(key(37, 1), now));
    }

    #[test]
    fn zero_durations_disable_timing_gestures() {
        let mut local = settings("RShift");
        local.emergency_trigger_mode = Some(EmergencyTriggerMode::Hold);
        local.emergency_hold_ms = 0;
        local.emergency_double_tap_ms = 0;
        local.validate().expect("zero durations are valid");
        let mut gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&local).expect("config"));
        let now = Instant::now();
        assert!(!gesture.observe(key(54, 1), now));
        assert!(!gesture.check(now + Duration::from_secs(10)));

        let mut local = settings("RShift");
        local.emergency_trigger_mode = Some(EmergencyTriggerMode::MultiTap);
        local.emergency_double_tap_ms = 0;
        let mut gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&local).expect("config"));
        let now = Instant::now();
        assert!(!gesture.observe(key(54, 1), now));
        assert!(!gesture.observe(key(54, 0), now));
        assert!(!gesture.observe(key(54, 1), now + Duration::from_millis(10)));
    }

    #[test]
    fn delayed_modes_do_not_consume_unfired_presses() {
        let mut local = settings("RShift");
        local.emergency_trigger_mode = Some(EmergencyTriggerMode::Hold);
        let gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&local).expect("config"));
        assert!(!gesture.consumes(&key(54, 1)));
        assert!(!gesture.consumes(&key(54, 0)));

        let mut local = settings("RShift");
        local.emergency_trigger_mode = Some(EmergencyTriggerMode::MultiTap);
        let gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&local).expect("config"));
        assert!(!gesture.consumes(&key(54, 1)));

        let mut local = settings("RShift");
        local.emergency_trigger_mode = Some(EmergencyTriggerMode::Press);
        let gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&local).expect("config"));
        assert!(gesture.consumes(&key(54, 1)));
        assert!(!gesture.consumes(&key(54, 0)));

        let mut local = settings("Ctrl+Alt+K");
        local.emergency_trigger_mode = Some(EmergencyTriggerMode::Hold);
        let gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&local).expect("config"));
        assert!(!gesture.consumes(&key(37, 1)));
    }

    #[test]
    fn hold_chord_cancels_when_either_side_modifier_is_released() {
        let mut local = settings("Ctrl+Alt+K");
        local.emergency_trigger_mode = Some(EmergencyTriggerMode::Hold);
        local.emergency_hold_ms = 1000;
        let mut gesture =
            EmergencyGesture::new(EmergencyConfig::from_settings(&local).expect("config"));
        let now = Instant::now();
        assert!(!gesture.observe(key(97, 1), now));
        assert!(!gesture.observe(key(100, 1), now));
        assert!(!gesture.observe(key(37, 1), now));
        assert!(!gesture.check(now + Duration::from_millis(500)));
        assert!(!gesture.observe(key(97, 0), now + Duration::from_millis(600)));
        assert!(!gesture.check(now + Duration::from_millis(1000)));
    }

    #[test]
    fn router_refuses_away_and_locked_but_allows_explicit_opt_in() {
        let config = EmergencyConfig::from_settings(&settings("F12")).expect("config");
        let mut router = EmergencyRouter::new(config);
        let now = Instant::now();
        let press = key(88, 1);
        assert_eq!(
            router.observe(
                press,
                now,
                NetworkPresence::Away,
                PlatformSession::Allowed,
                false,
                false,
            ),
            EmergencyOutcome::Refused
        );
        router.reset();
        assert_eq!(
            router.observe(
                press,
                now,
                NetworkPresence::Active,
                PlatformSession::Locked,
                false,
                false,
            ),
            EmergencyOutcome::Refused
        );

        let mut allowed = settings("F12");
        allowed.emergency_allow_inactive = true;
        let mut router =
            EmergencyRouter::new(EmergencyConfig::from_settings(&allowed).expect("config"));
        assert_eq!(
            router.observe(
                press,
                now,
                NetworkPresence::Away,
                PlatformSession::Locked,
                false,
                false,
            ),
            EmergencyOutcome::Reclaimed
        );
    }

    #[test]
    fn router_fires_without_capture_and_ignores_focus_lock() {
        // There is no capture argument: the router is driven by the read-only
        // monitor, so capture-off cannot disable the escape. `focus_lock` is
        // likewise absent from this policy and can only gate edge handoff.
        let mut router =
            EmergencyRouter::new(EmergencyConfig::from_settings(&settings("F12")).expect("config"));
        assert_eq!(
            router.observe(
                key(88, 1),
                Instant::now(),
                NetworkPresence::Active,
                PlatformSession::Allowed,
                false,
                false,
            ),
            EmergencyOutcome::Reclaimed
        );
    }

    #[test]
    fn router_rate_limits_and_ignores_idle_local_focus() {
        let mut router =
            EmergencyRouter::new(EmergencyConfig::from_settings(&settings("F12")).expect("config"));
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
            EmergencyOutcome::Reclaimed
        );
        router.reset();
        assert_eq!(
            router.observe(
                key(88, 1),
                now + Duration::from_millis(500),
                NetworkPresence::Active,
                PlatformSession::Allowed,
                false,
                false,
            ),
            EmergencyOutcome::Refused
        );
        router.reset();
        assert_eq!(
            router.observe(
                key(88, 1),
                now + EMERGENCY_COOLDOWN,
                NetworkPresence::Active,
                PlatformSession::Allowed,
                true,
                false,
            ),
            EmergencyOutcome::Ignored
        );
    }

    #[test]
    fn inactive_allowance_is_explicit() {
        let settings = LocalSettings {
            emergency_allow_inactive: true,
            ..Default::default()
        };
        assert!(
            EmergencyConfig::from_settings(&settings)
                .expect("config")
                .allow_inactive
        );
    }
}

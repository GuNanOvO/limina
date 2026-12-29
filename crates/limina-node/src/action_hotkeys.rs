//! Local physical action-hotkey parsing, validation, and detection.
//!
//! Shortcuts can be keyboard chords or standalone mouse side buttons. The
//! detector consumes only the matched physical events and never grants trust
//! or bypasses target admission, lock-screen, or session gates.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use std::collections::{BTreeSet, HashSet};

use limina_input::shortcuts::{
    Shortcut, is_modifier_key, is_safe_single_key, parse_shortcut, shortcuts_conflict,
};
use limina_layout::Topology;
use limina_proto::{
    ActionHotkeyBinding, HotkeyAction, InputEvent, MAX_ACTION_HOTKEYS, NodePresence, PeerId,
};

const EVENT_SYN: u16 = 0;
const EVENT_KEY: u16 = 1;

/// A single chord's local press/release latch shared by the edge-suppress
/// toggle and the action-hotkey path.
#[derive(Debug, Default)]
pub(crate) struct LocalChordToggle {
    held: BTreeSet<u16>,
    blocked: BTreeSet<u16>,
    duplicate_release: BTreeSet<u16>,
    fired: bool,
}

impl LocalChordToggle {
    pub(crate) fn reset(&mut self) {
        self.held.clear();
        self.blocked.clear();
        self.duplicate_release.clear();
        self.fired = false;
    }

    /// Returns `(consume, trigger)` for one physical key event.
    pub(crate) fn observe(&mut self, event: &InputEvent, shortcut: &Shortcut) -> (bool, bool) {
        if event.kind != EVENT_KEY {
            return (false, false);
        }
        if event.value == 0 {
            self.held.remove(&event.code);
            let consumed = if self.blocked.remove(&event.code) {
                self.duplicate_release.insert(event.code);
                if self.blocked.is_empty() {
                    self.fired = false;
                }
                true
            } else {
                self.duplicate_release.remove(&event.code)
            };
            return (consumed, false);
        }
        if event.value != 1 {
            return (self.blocked.contains(&event.code), false);
        }
        self.duplicate_release.remove(&event.code);
        if !self.held.insert(event.code) {
            return (self.blocked.contains(&event.code), false);
        }
        if self.blocked.contains(&event.code) {
            return (true, false);
        }
        if !self.fired
            && shortcut.keys.contains(&event.code)
            && shortcut.matches_held(|code| self.held.contains(&code))
        {
            self.fired = true;
            self.blocked.insert(event.code);
            return (true, true);
        }
        (false, false)
    }
}

/// Parsed and validated action hotkeys.
#[derive(Debug, Clone, Default)]
pub struct ActionHotkeyRules {
    rules: Vec<(Shortcut, HotkeyAction)>,
}

impl ActionHotkeyRules {
    /// Parse bindings and reject unsafe, reserved, duplicate, or conflicting
    /// shortcuts. Emergency and edge-suppress chords always win.
    pub fn parse(
        bindings: &[ActionHotkeyBinding],
        emergency: &Shortcut,
        suppress: &Shortcut,
    ) -> Result<Self, String> {
        if bindings.len() > MAX_ACTION_HOTKEYS {
            return Err(format!(
                "at most {MAX_ACTION_HOTKEYS} action hotkeys are allowed"
            ));
        }
        let mut rules: Vec<(Shortcut, HotkeyAction)> = Vec::with_capacity(bindings.len());
        for binding in bindings {
            let input = binding.shortcut.trim();
            if input.is_empty() || input.len() > 128 || input.chars().any(char::is_control) {
                return Err("action hotkey shortcut must be 1..=128 visible characters".to_owned());
            }
            let shortcut = parse_shortcut(input)
                .map_err(|err| format!("action hotkey shortcut is invalid: {err}"))?;
            if let Some(reason) = shortcut.reserved_reason() {
                return Err(format!("action hotkey `{input}` is reserved: {reason}"));
            }
            if shortcut.keys.iter().all(|code| is_modifier_key(*code)) {
                return Err(format!(
                    "action hotkey `{input}` must include a non-modifier key"
                ));
            }
            if shortcut.keys.len() == 1 && !is_safe_single_key(&shortcut) {
                return Err(format!(
                    "action hotkey `{input}` is a forbidden single-key shortcut; use a modifier combination or a safe key"
                ));
            }
            if shortcuts_conflict(&shortcut, emergency) {
                return Err(format!(
                    "action hotkey `{input}` cannot match or override the emergency shortcut"
                ));
            }
            if shortcuts_conflict(&shortcut, suppress) {
                return Err(format!(
                    "action hotkey `{input}` cannot match or override the edge suppress shortcut"
                ));
            }
            if rules
                .iter()
                .any(|(existing, _)| existing.same_chord(&shortcut))
            {
                return Err(format!(
                    "action hotkey `{input}` duplicates another shortcut"
                ));
            }
            if rules
                .iter()
                .any(|(_, action)| action.same_action(&binding.action))
            {
                return Err(format!(
                    "action hotkey `{input}` duplicates another binding for the same action"
                ));
            }
            let mut action = binding.action.clone();
            if let HotkeyAction::JumpPeer { peer_id } = &mut action {
                let normalized = peer_id.trim().to_ascii_lowercase();
                if normalized.len() != 32
                    || !normalized.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Err(
                        "action hotkey jump_peer peer_id must be 32 hex characters".to_owned()
                    );
                }
                *peer_id = normalized;
            }
            rules.push((shortcut, action));
        }
        Ok(Self { rules })
    }
}

/// Per-target match result while filtering one physical input stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyMatch {
    pub consumed: bool,
    pub action: Option<HotkeyAction>,
}

/// Stateful detector for local physical events. It latches held keys so a
/// duplicated monitor/capture observation cannot fire or forward twice.
#[derive(Debug, Default)]
pub struct ActionHotkeyDetector {
    rules: Vec<(Shortcut, HotkeyAction)>,
    monitor_held: BTreeSet<u16>,
    capture_held: BTreeSet<u16>,
    blocked: BTreeSet<u16>,
    duplicate_release: BTreeSet<u16>,
    buffered: Vec<InputEvent>,
    buffered_keys: BTreeSet<u16>,
    flushed: BTreeSet<u16>,
}

impl ActionHotkeyDetector {
    pub fn configure(&mut self, rules: ActionHotkeyRules) {
        self.rules = rules.rules;
        self.reset();
    }

    pub fn reset(&mut self) {
        self.monitor_held.clear();
        self.capture_held.clear();
        self.blocked.clear();
        self.duplicate_release.clear();
        self.buffered.clear();
        self.buffered_keys.clear();
        self.flushed.clear();
    }

    fn matching_rule(&self, code: u16, held: &BTreeSet<u16>) -> Option<(Vec<u16>, HotkeyAction)> {
        if is_modifier_key(code) {
            return None;
        }
        self.rules
            .iter()
            .filter(|(shortcut, _)| {
                shortcut.keys.contains(&code)
                    && shortcut.matches_held(|required| held.contains(&required))
            })
            .max_by_key(|(shortcut, _)| shortcut.keys.len())
            .map(|(shortcut, action)| (shortcut.keys.clone(), action.clone()))
    }

    fn modifier_in_rules(&self, code: u16) -> bool {
        is_modifier_key(code)
            && self
                .rules
                .iter()
                .any(|(shortcut, _)| shortcut.keys.contains(&code))
    }

    fn block_chord(&mut self, keys: &[u16]) {
        for code in keys {
            if !self.flushed.contains(code) {
                self.blocked.insert(*code);
            }
        }
        self.buffered
            .retain(|event| !self.blocked.contains(&event.code));
        self.buffered_keys
            .retain(|code| !self.blocked.contains(code));
    }

    fn flush_buffered(&mut self, output: &mut Vec<InputEvent>) {
        output.append(&mut self.buffered);
        self.flushed.extend(self.buffered_keys.iter().copied());
        self.buffered_keys.clear();
    }

    fn release(&mut self, capture: bool, code: u16) -> (HotkeyMatch, bool) {
        if capture {
            self.capture_held.remove(&code);
        } else {
            self.monitor_held.remove(&code);
        }
        let was_buffered = self.buffered_keys.remove(&code);
        let was_flushed = self.flushed.remove(&code);
        if self.blocked.remove(&code) {
            self.duplicate_release.insert(code);
            return (
                HotkeyMatch {
                    consumed: true,
                    action: None,
                },
                false,
            );
        }
        (
            HotkeyMatch {
                consumed: self.duplicate_release.remove(&code),
                action: None,
            },
            (was_buffered || was_flushed) && !self.buffered.is_empty(),
        )
    }

    fn press(&mut self, event: &InputEvent, capture: bool) -> (HotkeyMatch, bool) {
        self.duplicate_release.remove(&event.code);
        let newly_held = if capture {
            self.capture_held.insert(event.code)
        } else {
            self.monitor_held.insert(event.code)
        };
        if self.blocked.contains(&event.code) {
            return (
                HotkeyMatch {
                    consumed: true,
                    action: None,
                },
                false,
            );
        }
        if !newly_held {
            return (
                HotkeyMatch {
                    consumed: capture
                        && (self.buffered_keys.contains(&event.code)
                            || self.flushed.contains(&event.code)),
                    action: None,
                },
                false,
            );
        }
        let matched = if capture {
            self.matching_rule(event.code, &self.capture_held)
        } else {
            self.matching_rule(event.code, &self.monitor_held)
        };
        if let Some((keys, action)) = matched {
            self.block_chord(&keys);
            return (
                HotkeyMatch {
                    consumed: true,
                    action: Some(action),
                },
                false,
            );
        }
        if capture && self.modifier_in_rules(event.code) {
            if self.buffered_keys.insert(event.code) {
                self.buffered.push(*event);
            }
            return (
                HotkeyMatch {
                    consumed: true,
                    action: None,
                },
                false,
            );
        }
        (
            HotkeyMatch {
                consumed: false,
                action: None,
            },
            capture && !self.buffered.is_empty(),
        )
    }

    fn observe_stream(&mut self, event: &InputEvent, capture: bool) -> (HotkeyMatch, bool) {
        if event.kind != EVENT_KEY {
            return (
                HotkeyMatch {
                    consumed: false,
                    action: None,
                },
                capture && event.kind != EVENT_SYN && !self.buffered.is_empty(),
            );
        }
        if event.value == 0 {
            return self.release(capture, event.code);
        }
        if event.value != 1 {
            return (
                HotkeyMatch {
                    consumed: self.blocked.contains(&event.code),
                    action: None,
                },
                false,
            );
        }
        self.press(event, capture)
    }

    /// Observe one physical event from the local monitor stream.
    pub fn observe(&mut self, event: &InputEvent) -> HotkeyMatch {
        self.observe_stream(event, false).0
    }

    /// Remove consumed/buffered physical events from a capture frame and
    /// return triggered actions in event order.
    pub fn filter_events(&mut self, events: &mut Vec<InputEvent>) -> Vec<HotkeyAction> {
        let input = std::mem::take(events);
        let mut output = Vec::with_capacity(input.len() + self.buffered.len());
        let mut actions = Vec::new();
        for event in input {
            let (observed, flush) = self.observe_stream(&event, true);
            if flush {
                self.flush_buffered(&mut output);
            }
            if let Some(action) = observed.action {
                actions.push(action);
            }
            if !observed.consumed {
                output.push(event);
            }
        }
        if output.iter().all(|event| event.kind == 0) {
            output.clear();
        }
        *events = output;
        actions
    }
}

const MOUSE_BACK: u16 = 0x113;
const MOUSE_FORWARD: u16 = 0x114;

/// Mouse side buttons that local action bindings consume while input stays
/// local on Windows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActionSideButtons {
    pub mouse_back: bool,
    pub mouse_forward: bool,
}

pub fn configured_side_buttons(bindings: &[ActionHotkeyBinding]) -> ActionSideButtons {
    let mut buttons = ActionSideButtons::default();
    for binding in bindings {
        let Ok(shortcut) = parse_shortcut(binding.shortcut.trim()) else {
            continue;
        };
        let [code] = shortcut.keys.as_slice() else {
            continue;
        };
        if is_modifier_key(*code) {
            continue;
        }
        match *code {
            MOUSE_BACK => buttons.mouse_back = true,
            MOUSE_FORWARD => buttons.mouse_forward = true,
            _ => {}
        }
    }
    buttons
}

/// Deterministic sorted online peers excluding the local node. A peer must be
/// connected and, when topology is known, explicitly Active (skipping Away,
/// Unreachable, Left, and closed nodes).
pub fn online_peers(
    local: PeerId,
    connected: &HashSet<PeerId>,
    topology: Option<&Topology>,
) -> Vec<PeerId> {
    let mut peers: Vec<PeerId> = connected
        .iter()
        .copied()
        .filter(|peer| *peer != local)
        .filter(|peer| {
            topology.is_none_or(|topology| topology.presence(*peer) == Some(NodePresence::Active))
        })
        .collect();
    peers.sort_by_key(|peer| peer.0);
    peers
}

/// Pick the next peer in the deterministic cycle, wrapping after the current
/// target and starting from the first online peer when local.
pub fn next_peer(online: &[PeerId], current: Option<PeerId>) -> Option<PeerId> {
    if online.is_empty() {
        return None;
    }
    match current.and_then(|current| online.iter().position(|peer| *peer == current)) {
        Some(index) => online.get((index + 1) % online.len()).copied(),
        None => online.first().copied(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn must<T, E>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(_) => panic!("expected Ok"),
        }
    }

    fn shortcut(text: &str) -> Shortcut {
        must(parse_shortcut(text))
    }

    fn key(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: EVENT_KEY,
            code,
            value,
        }
    }

    #[test]
    fn side_button_bindings_parse_and_unsafe_single_keys_are_rejected() {
        let emergency = shortcut("LCtrl+LAlt+LShift+F12");
        let suppress = shortcut("LCtrl+LAlt+LShift+Pause");
        let rules = must(ActionHotkeyRules::parse(
            &[
                ActionHotkeyBinding {
                    shortcut: "MouseBack".to_owned(),
                    action: HotkeyAction::ToggleGameMode,
                },
                ActionHotkeyBinding {
                    shortcut: "MouseForward".to_owned(),
                    action: HotkeyAction::ToggleEdgeSuppress,
                },
                ActionHotkeyBinding {
                    shortcut: "Alt+MouseBack".to_owned(),
                    action: HotkeyAction::NextPeer,
                },
            ],
            &emergency,
            &suppress,
        ));
        let mut detector = ActionHotkeyDetector::default();
        detector.configure(rules);
        assert_eq!(
            detector.observe(&key(0x113, 1)).action,
            Some(HotkeyAction::ToggleGameMode)
        );

        for bad in ["a", "BTN_LEFT", "BTN_RIGHT", "BTN_MIDDLE", "MouseLeft"] {
            let result = ActionHotkeyRules::parse(
                &[ActionHotkeyBinding {
                    shortcut: bad.to_owned(),
                    action: HotkeyAction::ReturnHome,
                }],
                &emergency,
                &suppress,
            );
            assert!(
                result.is_err(),
                "{bad} must not be a single-key action hotkey"
            );
        }
    }

    #[test]
    fn emergency_conflict_and_duplicates_are_rejected() {
        let emergency = shortcut("LCtrl+LAlt+LShift+F12");
        let suppress = shortcut("LCtrl+LAlt+LShift+Pause");
        for conflicting in ["LCtrl+LAlt+LShift+F12", "Ctrl+Alt+Shift+F12"] {
            assert!(
                ActionHotkeyRules::parse(
                    &[ActionHotkeyBinding {
                        shortcut: conflicting.to_owned(),
                        action: HotkeyAction::NextPeer,
                    }],
                    &emergency,
                    &suppress,
                )
                .is_err(),
                "emergency conflict must be rejected"
            );
        }
        assert!(
            ActionHotkeyRules::parse(
                &[ActionHotkeyBinding {
                    shortcut: "LCtrl+LAlt+LShift+Pause".to_owned(),
                    action: HotkeyAction::NextPeer,
                }],
                &emergency,
                &suppress,
            )
            .is_err()
        );
        assert!(
            ActionHotkeyRules::parse(
                &[
                    ActionHotkeyBinding {
                        shortcut: "Alt+MouseBack".to_owned(),
                        action: HotkeyAction::NextPeer,
                    },
                    ActionHotkeyBinding {
                        shortcut: "MouseBack+Alt".to_owned(),
                        action: HotkeyAction::ReturnHome,
                    },
                ],
                &emergency,
                &suppress,
            )
            .is_err()
        );
        assert!(
            ActionHotkeyRules::parse(
                &[
                    ActionHotkeyBinding {
                        shortcut: "Alt+MouseBack".to_owned(),
                        action: HotkeyAction::NextPeer,
                    },
                    ActionHotkeyBinding {
                        shortcut: "F8".to_owned(),
                        action: HotkeyAction::NextPeer,
                    },
                ],
                &emergency,
                &suppress,
            )
            .is_err()
        );
    }

    #[test]
    fn detector_fires_once_and_consumes_press_and_release_even_when_observed_twice() {
        let emergency = shortcut("LCtrl+LAlt+LShift+F12");
        let suppress = shortcut("LCtrl+LAlt+LShift+Pause");
        let rules = must(ActionHotkeyRules::parse(
            &[ActionHotkeyBinding {
                shortcut: "MouseBack".to_owned(),
                action: HotkeyAction::ToggleGameMode,
            }],
            &emergency,
            &suppress,
        ));
        let mut detector = ActionHotkeyDetector::default();
        detector.configure(rules);

        let press = key(0x113, 1);
        let first = detector.observe(&press);
        assert!(first.consumed);
        assert_eq!(first.action, Some(HotkeyAction::ToggleGameMode));
        let duplicate = detector.observe(&press);
        assert!(duplicate.consumed);
        assert!(duplicate.action.is_none());
        assert!(detector.observe(&key(0x113, 0)).consumed);
        assert!(
            detector.observe(&key(0x113, 0)).consumed,
            "duplicate release from a second observation stream stays local"
        );
        assert!(
            !detector.observe(&key(0x113, 0)).consumed,
            "the duplicate-release latch clears after the second release"
        );

        let mut events = vec![key(0x113, 1), key(0x113, 0)];
        let actions = detector.filter_events(&mut events);
        assert_eq!(actions, vec![HotkeyAction::ToggleGameMode]);
        assert!(events.is_empty());
    }

    #[test]
    fn modifier_chord_leaks_no_press_or_release_and_non_match_flushes_in_order() {
        let emergency = shortcut("LCtrl+LAlt+LShift+F12");
        let suppress = shortcut("LCtrl+LAlt+LShift+Pause");
        let rules = must(ActionHotkeyRules::parse(
            &[ActionHotkeyBinding {
                shortcut: "LCtrl+MouseBack".to_owned(),
                action: HotkeyAction::ToggleEdgeSuppress,
            }],
            &emergency,
            &suppress,
        ));
        let mut detector = ActionHotkeyDetector::default();
        detector.configure(rules);
        let syn = InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        };
        let mut frame = vec![key(29, 1), syn];
        assert!(detector.filter_events(&mut frame).is_empty());
        assert!(
            frame.is_empty(),
            "modifier press must be buffered: {frame:?}"
        );

        let mut frame = vec![key(0x113, 1), syn];
        assert_eq!(
            detector.filter_events(&mut frame),
            vec![HotkeyAction::ToggleEdgeSuppress]
        );
        assert!(frame.is_empty(), "matched chord must not leak: {frame:?}");

        let mut frame = vec![key(0x113, 0), syn];
        assert!(detector.filter_events(&mut frame).is_empty());
        assert!(
            frame.is_empty(),
            "chord release must be swallowed: {frame:?}"
        );
        let mut frame = vec![key(29, 0), syn];
        assert!(detector.filter_events(&mut frame).is_empty());
        assert!(
            frame.is_empty(),
            "modifier release must be swallowed: {frame:?}"
        );

        let mut frame = vec![key(29, 1), syn];
        assert!(detector.filter_events(&mut frame).is_empty());
        assert!(frame.is_empty());
        let mut frame = vec![key(30, 1), syn];
        assert!(detector.filter_events(&mut frame).is_empty());
        assert_eq!(frame, vec![key(29, 1), key(30, 1), syn]);
        let mut frame = vec![key(30, 0), key(29, 0), syn];
        assert!(detector.filter_events(&mut frame).is_empty());
        assert_eq!(frame, vec![key(30, 0), key(29, 0), syn]);
    }

    #[test]
    fn wheel_and_pointer_frames_flush_buffered_modifiers_without_orphan_taps() {
        let emergency = shortcut("LCtrl+LAlt+LShift+F12");
        let suppress = shortcut("LCtrl+LAlt+LShift+Pause");
        let syn = InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        };
        let wheel = InputEvent {
            kind: 2,
            code: 11,
            value: 1,
        };
        let rules = must(ActionHotkeyRules::parse(
            &[
                ActionHotkeyBinding {
                    shortcut: "LCtrl+MouseBack".to_owned(),
                    action: HotkeyAction::ToggleGameMode,
                },
                ActionHotkeyBinding {
                    shortcut: "LShift+MouseBack".to_owned(),
                    action: HotkeyAction::ToggleEdgeSuppress,
                },
            ],
            &emergency,
            &suppress,
        ));
        for (modifier, label) in [(29u16, "LCtrl+wheel"), (42, "LShift+wheel")] {
            let mut detector = ActionHotkeyDetector::default();
            detector.configure(rules.clone());
            let mut frame = vec![key(modifier, 1), syn];
            assert!(detector.filter_events(&mut frame).is_empty(), "{label}");
            assert!(frame.is_empty(), "{label}: modifier must stay buffered");
            let mut frame = vec![wheel, syn];
            assert!(detector.filter_events(&mut frame).is_empty(), "{label}");
            assert_eq!(
                frame,
                vec![key(modifier, 1), wheel, syn],
                "{label}: modifier must precede the wheel event"
            );
            let mut frame = vec![key(modifier, 0), syn];
            assert!(detector.filter_events(&mut frame).is_empty(), "{label}");
            assert_eq!(
                frame,
                vec![key(modifier, 0), syn],
                "{label}: release must not replay the buffered press"
            );
        }

        let mut same_frame = ActionHotkeyDetector::default();
        same_frame.configure(rules);
        let mut frame = vec![key(29, 1), wheel, syn];
        assert!(same_frame.filter_events(&mut frame).is_empty());
        assert_eq!(frame, vec![key(29, 1), wheel, syn]);
        let mut release = vec![key(29, 0), syn];
        assert!(same_frame.filter_events(&mut release).is_empty());
        assert_eq!(release, vec![key(29, 0), syn]);

        let mut pointer = ActionHotkeyDetector::default();
        pointer.configure(must(ActionHotkeyRules::parse(
            &[ActionHotkeyBinding {
                shortcut: "LCtrl+MouseBack".to_owned(),
                action: HotkeyAction::ToggleGameMode,
            }],
            &emergency,
            &suppress,
        )));
        let dx = InputEvent {
            kind: 2,
            code: 0,
            value: 5,
        };
        let dy = InputEvent {
            kind: 2,
            code: 1,
            value: -2,
        };
        let mut frame = vec![key(29, 1), syn];
        assert!(pointer.filter_events(&mut frame).is_empty());
        assert!(frame.is_empty());
        let mut frame = vec![dx, dy, syn];
        assert!(pointer.filter_events(&mut frame).is_empty());
        assert_eq!(frame, vec![key(29, 1), dx, dy, syn]);
        let mut frame = vec![dx, syn];
        assert!(pointer.filter_events(&mut frame).is_empty());
        assert_eq!(
            frame,
            vec![dx, syn],
            "already flushed modifier must not be re-emitted"
        );
        let mut frame = vec![key(29, 0), syn];
        assert!(pointer.filter_events(&mut frame).is_empty());
        assert_eq!(frame, vec![key(29, 0), syn]);
    }

    #[test]
    fn releasing_flushed_modifier_flushes_other_buffered_modifier_in_order() {
        let emergency = shortcut("LCtrl+LAlt+LShift+F12");
        let suppress = shortcut("LCtrl+LAlt+LShift+Pause");
        let rules = must(ActionHotkeyRules::parse(
            &[ActionHotkeyBinding {
                shortcut: "LCtrl+LAlt+MouseBack".to_owned(),
                action: HotkeyAction::ToggleGameMode,
            }],
            &emergency,
            &suppress,
        ));
        let mut detector = ActionHotkeyDetector::default();
        detector.configure(rules);
        let syn = InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        };
        let wheel = InputEvent {
            kind: 2,
            code: 11,
            value: 1,
        };
        let ctrl_down = key(29, 1);
        let ctrl_up = key(29, 0);
        let alt_down = key(56, 1);
        let alt_up = key(56, 0);
        let mut frame = vec![ctrl_down, syn];
        assert!(detector.filter_events(&mut frame).is_empty());
        assert!(frame.is_empty(), "LCtrl must buffer for chord detection");
        let mut frame = vec![wheel, syn];
        assert!(detector.filter_events(&mut frame).is_empty());
        assert_eq!(frame, vec![ctrl_down, wheel, syn]);
        let mut frame = vec![alt_down, syn];
        assert!(detector.filter_events(&mut frame).is_empty());
        assert!(frame.is_empty(), "LAlt must buffer for chord detection");
        let mut frame = vec![ctrl_up, syn];
        assert!(detector.filter_events(&mut frame).is_empty());
        assert_eq!(
            frame,
            vec![alt_down, ctrl_up, syn],
            "buffered LAlt must be emitted before the flushed LCtrl release"
        );
        let mut frame = vec![alt_up, syn];
        assert!(detector.filter_events(&mut frame).is_empty());
        assert_eq!(
            frame,
            vec![alt_up, syn],
            "LAlt release must not replay an orphan press"
        );
    }

    #[test]
    fn chord_after_flushed_modifier_matches_and_releases_the_modifier() {
        let emergency = shortcut("LCtrl+LAlt+LShift+F12");
        let suppress = shortcut("LCtrl+LAlt+LShift+Pause");
        let rules = must(ActionHotkeyRules::parse(
            &[ActionHotkeyBinding {
                shortcut: "LCtrl+MouseBack".to_owned(),
                action: HotkeyAction::ToggleGameMode,
            }],
            &emergency,
            &suppress,
        ));
        let mut detector = ActionHotkeyDetector::default();
        detector.configure(rules);
        let syn = InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        };
        let wheel = InputEvent {
            kind: 2,
            code: 11,
            value: 1,
        };
        let mut frame = vec![key(29, 1), syn];
        assert!(detector.filter_events(&mut frame).is_empty());
        let mut frame = vec![wheel, syn];
        assert!(detector.filter_events(&mut frame).is_empty());
        assert_eq!(frame, vec![key(29, 1), wheel, syn]);
        let mut frame = vec![key(0x113, 1), syn];
        assert_eq!(
            detector.filter_events(&mut frame),
            vec![HotkeyAction::ToggleGameMode],
            "held modifier must still complete the chord"
        );
        assert!(frame.is_empty());
        let mut frame = vec![key(0x113, 0), key(29, 0), syn];
        assert!(detector.filter_events(&mut frame).is_empty());
        assert_eq!(
            frame,
            vec![key(29, 0), syn],
            "forwarded modifier must be released while the trigger stays consumed"
        );
    }

    #[test]
    fn overlapping_action_chords_choose_the_most_specific_in_either_order() {
        let emergency = shortcut("LCtrl+LAlt+LShift+F12");
        let suppress = shortcut("LCtrl+LAlt+LShift+Pause");
        for reversed in [false, true] {
            let mut bindings = vec![
                ActionHotkeyBinding {
                    shortcut: "MouseBack".to_owned(),
                    action: HotkeyAction::ToggleGameMode,
                },
                ActionHotkeyBinding {
                    shortcut: "LAlt+MouseBack".to_owned(),
                    action: HotkeyAction::NextPeer,
                },
            ];
            if reversed {
                bindings.reverse();
            }
            let rules = must(ActionHotkeyRules::parse(&bindings, &emergency, &suppress));
            let mut detector = ActionHotkeyDetector::default();
            detector.configure(rules);
            let syn = InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            };
            let mut modifier = vec![key(56, 1), syn];
            assert!(detector.filter_events(&mut modifier).is_empty());
            assert!(modifier.is_empty());
            let mut chord = vec![key(0x113, 1), syn];
            assert_eq!(
                detector.filter_events(&mut chord),
                vec![HotkeyAction::NextPeer],
                "reversed={reversed}"
            );
            assert!(chord.is_empty());
            let mut releases = vec![key(0x113, 0), key(56, 0), syn];
            assert!(detector.filter_events(&mut releases).is_empty());
            assert!(releases.is_empty());
        }
    }

    #[test]
    fn duplicate_monitor_and_capture_observations_fire_once_and_swallow_releases() {
        let emergency = shortcut("LCtrl+LAlt+LShift+F12");
        let suppress = shortcut("LCtrl+LAlt+LShift+Pause");
        let rules = must(ActionHotkeyRules::parse(
            &[ActionHotkeyBinding {
                shortcut: "LCtrl+MouseBack".to_owned(),
                action: HotkeyAction::ToggleGameMode,
            }],
            &emergency,
            &suppress,
        ));
        let mut detector = ActionHotkeyDetector::default();
        detector.configure(rules);
        let syn = InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        };
        assert!(detector.observe(&key(29, 1)).action.is_none());
        let mut capture = vec![key(29, 1), syn];
        assert!(detector.filter_events(&mut capture).is_empty());
        assert!(capture.is_empty(), "{capture:?}");
        assert_eq!(
            detector.observe(&key(0x113, 1)).action,
            Some(HotkeyAction::ToggleGameMode)
        );
        let mut capture = vec![key(0x113, 1), syn];
        assert!(detector.filter_events(&mut capture).is_empty());
        assert!(capture.is_empty(), "{capture:?}");
        assert!(detector.observe(&key(0x113, 0)).consumed);
        let mut capture = vec![key(0x113, 0), syn];
        assert!(detector.filter_events(&mut capture).is_empty());
        assert!(capture.is_empty(), "{capture:?}");
        assert!(detector.observe(&key(29, 0)).consumed);
        let mut capture = vec![key(29, 0), syn];
        assert!(detector.filter_events(&mut capture).is_empty());
        assert!(capture.is_empty(), "{capture:?}");
    }

    #[test]
    fn local_chord_toggle_swallows_duplicate_press_and_release_observation() {
        let shortcut = shortcut("LCtrl+MouseBack");
        let mut local = LocalChordToggle::default();
        assert_eq!(local.observe(&key(29, 1), &shortcut), (false, false));
        assert_eq!(local.observe(&key(29, 1), &shortcut), (false, false));
        assert_eq!(local.observe(&key(0x113, 1), &shortcut), (true, true));
        assert_eq!(local.observe(&key(0x113, 1), &shortcut), (true, false));
        assert_eq!(local.observe(&key(0x113, 0), &shortcut), (true, false));
        assert_eq!(
            local.observe(&key(0x113, 0), &shortcut),
            (true, false),
            "duplicate release from the second observation stream stays local"
        );
        assert_eq!(local.observe(&key(0x113, 0), &shortcut), (false, false));
        assert_eq!(local.observe(&key(29, 0), &shortcut), (false, false));
    }

    #[test]
    fn configured_action_side_buttons_only_match_single_button_bindings() {
        let bindings = vec![
            ActionHotkeyBinding {
                shortcut: "MouseBack".to_owned(),
                action: HotkeyAction::ToggleGameMode,
            },
            ActionHotkeyBinding {
                shortcut: "LAlt+MouseForward".to_owned(),
                action: HotkeyAction::ReturnHome,
            },
        ];
        assert_eq!(
            configured_side_buttons(&bindings),
            ActionSideButtons {
                mouse_back: true,
                mouse_forward: false,
            }
        );
        let forward = vec![ActionHotkeyBinding {
            shortcut: "MouseForward".to_owned(),
            action: HotkeyAction::ToggleCapture,
        }];
        assert_eq!(
            configured_side_buttons(&forward),
            ActionSideButtons {
                mouse_back: false,
                mouse_forward: true,
            }
        );
    }

    #[test]
    fn modifier_only_action_bindings_are_rejected() {
        let emergency = shortcut("RShift");
        let suppress = shortcut("LCtrl+LAlt+LShift+Pause");
        for bad in ["LCtrl", "Ctrl", "Ctrl+Shift", "LCtrl+LAlt+LShift"] {
            let result = ActionHotkeyRules::parse(
                &[ActionHotkeyBinding {
                    shortcut: bad.to_owned(),
                    action: HotkeyAction::NextPeer,
                }],
                &emergency,
                &suppress,
            );
            assert!(result.is_err(), "{bad} must be rejected as modifier-only");
        }
    }

    #[test]
    fn next_peer_skips_offline_and_away_in_deterministic_order() {
        let local = PeerId([1; 16]);
        let b = PeerId([3; 16]);
        let c = PeerId([2; 16]);
        let away = PeerId([4; 16]);
        let offline = PeerId([5; 16]);
        let mut connected = HashSet::new();
        for peer in [local, b, c, away] {
            connected.insert(peer);
        }
        let mut announce = limina_layout::Topology::empty(local, "local").announcement();
        announce.nodes.extend([
            limina_proto::TopologyNode {
                peer: c,
                name: "c".to_owned(),
                x: 1,
                y: 0,
                presence: NodePresence::Active,
                hidden_outputs: Vec::new(),
            },
            limina_proto::TopologyNode {
                peer: b,
                name: "b".to_owned(),
                x: 2,
                y: 0,
                presence: NodePresence::Active,
                hidden_outputs: Vec::new(),
            },
            limina_proto::TopologyNode {
                peer: away,
                name: "away".to_owned(),
                x: 3,
                y: 0,
                presence: NodePresence::Away,
                hidden_outputs: Vec::new(),
            },
        ]);
        let topology = must(limina_layout::Topology::from_announcement(announce));

        let online = online_peers(local, &connected, Some(&topology));
        assert_eq!(online, vec![c, b]);
        assert_eq!(next_peer(&online, Some(c)), Some(b));
        assert_eq!(next_peer(&online, Some(b)), Some(c));
        assert_eq!(next_peer(&online, Some(away)), Some(c));
        assert_eq!(next_peer(&online, Some(local)), Some(c));
        assert_eq!(next_peer(&online, Some(offline)), Some(c));
        assert_eq!(next_peer(&[], Some(c)), None);
    }
}

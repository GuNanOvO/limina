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

use limina_input::shortcuts::{Shortcut, is_safe_single_key, parse_shortcut, shortcuts_conflict};
use limina_layout::Topology;
use limina_proto::{
    ActionHotkeyBinding, HotkeyAction, InputEvent, MAX_ACTION_HOTKEYS, NodePresence, PeerId,
};

const EVENT_KEY: u16 = 1;

/// A single chord's local press/release latch shared by the edge-suppress
/// toggle and the action-hotkey path.
#[derive(Debug, Default)]
pub(crate) struct LocalChordToggle {
    held: BTreeSet<u16>,
    blocked: BTreeSet<u16>,
    fired: bool,
}

impl LocalChordToggle {
    pub(crate) fn reset(&mut self) {
        self.held.clear();
        self.blocked.clear();
        self.fired = false;
    }

    /// Returns `(consume, trigger)` for one physical key event.
    pub(crate) fn observe(&mut self, event: &InputEvent, shortcut: &Shortcut) -> (bool, bool) {
        if event.kind != EVENT_KEY {
            return (false, false);
        }
        if event.value == 0 {
            self.held.remove(&event.code);
            let consumed = self.blocked.remove(&event.code);
            if consumed && self.blocked.is_empty() {
                self.fired = false;
            }
            return (consumed, false);
        }
        if event.value != 1 {
            return (self.blocked.contains(&event.code), false);
        }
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
    held: BTreeSet<u16>,
    blocked: BTreeSet<u16>,
    duplicate_release: BTreeSet<u16>,
}

impl ActionHotkeyDetector {
    pub fn configure(&mut self, rules: ActionHotkeyRules) {
        self.rules = rules.rules;
        self.reset();
    }

    pub fn reset(&mut self) {
        self.held.clear();
        self.blocked.clear();
        self.duplicate_release.clear();
    }

    pub fn observe(&mut self, event: &InputEvent) -> HotkeyMatch {
        if event.kind != EVENT_KEY {
            return HotkeyMatch {
                consumed: false,
                action: None,
            };
        }
        if event.value == 1 {
            self.duplicate_release.remove(&event.code);
        }
        if event.value == 0 {
            self.held.remove(&event.code);
            let was_blocked = self.blocked.remove(&event.code);
            if was_blocked {
                self.duplicate_release.insert(event.code);
                return HotkeyMatch {
                    consumed: true,
                    action: None,
                };
            }
            return HotkeyMatch {
                consumed: self.duplicate_release.remove(&event.code),
                action: None,
            };
        }
        if event.value != 1 {
            return HotkeyMatch {
                consumed: self.blocked.contains(&event.code),
                action: None,
            };
        }
        if !self.held.insert(event.code) {
            return HotkeyMatch {
                consumed: self.blocked.contains(&event.code),
                action: None,
            };
        }
        if self.blocked.contains(&event.code) {
            return HotkeyMatch {
                consumed: true,
                action: None,
            };
        }
        let action = self
            .rules
            .iter()
            .find(|(shortcut, _)| {
                shortcut.keys.contains(&event.code)
                    && shortcut.matches_held(|code| self.held.contains(&code))
            })
            .map(|(_, action)| action.clone());
        if action.is_some() {
            self.blocked.insert(event.code);
        }
        HotkeyMatch {
            consumed: action.is_some(),
            action,
        }
    }

    /// Remove consumed physical events from a frame and return triggered
    /// actions in event order.
    pub fn filter_events(&mut self, events: &mut Vec<InputEvent>) -> Vec<HotkeyAction> {
        let mut actions = Vec::new();
        events.retain_mut(|event| {
            let observed = self.observe(event);
            if let Some(action) = observed.action {
                actions.push(action);
            }
            !observed.consumed
        });
        actions
    }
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

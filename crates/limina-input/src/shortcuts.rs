//! Receiver-local blocked-shortcut parsing and filtering.

use std::collections::BTreeSet;
use std::fmt;

use limina_proto::InputEvent as WireEvent;

use crate::{EV_KEY, HeldInput};

const MOD_CTRL: u8 = 1 << 0;
const MOD_SHIFT: u8 = 1 << 1;
const MOD_ALT: u8 = 1 << 2;
const MOD_SUPER: u8 = 1 << 3;

/// Required modifiers for a shortcut.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModifierMask(u8);

impl ModifierMask {
    pub const CTRL: Self = Self(MOD_CTRL);
    pub const SHIFT: Self = Self(MOD_SHIFT);
    pub const ALT: Self = Self(MOD_ALT);
    pub const SUPER: Self = Self(MOD_SUPER);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// One blocked key press, optionally requiring modifier keys to be held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shortcut {
    pub modifiers: ModifierMask,
    pub key: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutError {
    pub input: String,
    pub reason: &'static str,
}

impl fmt::Display for ShortcutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid shortcut `{}`: {}", self.input, self.reason)
    }
}

impl std::error::Error for ShortcutError {}

/// Parse `Power`, `Super+L`, `Ctrl+Alt+Delete`, and similar strings.
pub fn parse_shortcut(input: &str) -> Result<Shortcut, ShortcutError> {
    let mut parts: Vec<&str> = input.split('+').map(str::trim).collect();
    if parts.iter().any(|part| part.is_empty()) {
        return Err(ShortcutError {
            input: input.to_owned(),
            reason: "empty component",
        });
    }
    let key_name = parts.pop().ok_or_else(|| ShortcutError {
        input: input.to_owned(),
        reason: "missing key",
    })?;
    let mut modifiers = ModifierMask::empty();
    for part in parts {
        let modifier = match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => ModifierMask::CTRL,
            "shift" => ModifierMask::SHIFT,
            "alt" | "option" => ModifierMask::ALT,
            "super" | "meta" | "win" | "command" | "cmd" => ModifierMask::SUPER,
            _ => {
                return Err(ShortcutError {
                    input: input.to_owned(),
                    reason: "unknown modifier",
                });
            }
        };
        modifiers = modifiers.union(modifier);
    }
    let key = limina_proto::keymap::evdev_from_name(key_name).ok_or_else(|| ShortcutError {
        input: input.to_owned(),
        reason: "unknown key",
    })?;
    if modifier_bit(key) != 0 {
        return Err(ShortcutError {
            input: input.to_owned(),
            reason: "main key must not be a modifier",
        });
    }
    Ok(Shortcut { modifiers, key })
}

/// Receive-side filter that drops matching presses and their paired releases.
#[derive(Debug, Default)]
pub struct ShortcutFilter {
    rules: Vec<Shortcut>,
    held: HeldInput,
    blocked: BTreeSet<u16>,
}

impl ShortcutFilter {
    pub fn new(rules: Vec<Shortcut>) -> Self {
        Self {
            rules,
            held: HeldInput::default(),
            blocked: BTreeSet::new(),
        }
    }

    pub fn rules(&self) -> &[Shortcut] {
        &self.rules
    }

    pub fn set_rules(&mut self, rules: Vec<Shortcut>) {
        self.rules = rules;
        // Keep `blocked` latched: a key whose press was dropped must still
        // have its matching release dropped, even if the rule was edited
        // while it was held.
    }

    /// Reset remote held/blocked state after a focus release or peer change.
    pub fn reset(&mut self) {
        self.held = HeldInput::default();
        self.blocked.clear();
    }

    pub fn filter(&mut self, events: &[WireEvent]) -> Vec<WireEvent> {
        let mut out = Vec::with_capacity(events.len());
        for event in events {
            if event.kind != EV_KEY {
                out.push(*event);
                continue;
            }
            let was_blocked = self.blocked.contains(&event.code);
            if event.value == 0 {
                self.blocked.remove(&event.code);
                if !was_blocked {
                    self.held.observe(event);
                    out.push(*event);
                }
                continue;
            }
            if was_blocked {
                continue;
            }
            if event.value == 1 && self.matches(event.code) {
                self.blocked.insert(event.code);
                continue;
            }
            self.held.observe(event);
            out.push(*event);
        }
        out
    }

    fn matches(&self, key: u16) -> bool {
        let held = self.held_mask();
        self.rules
            .iter()
            .any(|rule| rule.key == key && held.contains(rule.modifiers))
    }

    fn held_mask(&self) -> ModifierMask {
        let mut mask = ModifierMask::empty();
        for code in self.held.keys() {
            mask = mask.union(ModifierMask(modifier_bit(code)));
        }
        mask
    }
}

fn modifier_bit(code: u16) -> u8 {
    match code {
        29 | 97 => MOD_CTRL,
        42 | 54 => MOD_SHIFT,
        56 | 100 => MOD_ALT,
        125 | 126 => MOD_SUPER,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SYN_REPORT, is_button};

    fn key(code: u16, value: i32) -> WireEvent {
        WireEvent {
            kind: EV_KEY,
            code,
            value,
        }
    }

    fn codes(events: &[WireEvent]) -> Vec<(u16, i32)> {
        events
            .iter()
            .filter(|event| event.kind == EV_KEY)
            .map(|event| (event.code, event.value))
            .collect()
    }

    #[test]
    fn parses_single_keys_and_chords_with_aliases() {
        assert_eq!(
            parse_shortcut("Power").expect("power"),
            Shortcut {
                modifiers: ModifierMask::empty(),
                key: 116,
            }
        );
        assert_eq!(
            parse_shortcut("Super+L").expect("super l").modifiers,
            ModifierMask::SUPER
        );
        assert_eq!(
            parse_shortcut(" ctrl + alt + delete ").expect("cad").key,
            111
        );
        assert!(parse_shortcut("Ctrl+Shift").is_err());
        assert!(parse_shortcut("Ctrl+Nope").is_err());
        assert!(parse_shortcut("Ctrl++L").is_err());
    }

    #[test]
    fn blocks_press_and_release_for_a_single_key() {
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("Power").expect("rule")]);
        let forwarded = filter.filter(&[key(116, 1), key(116, 0), key(30, 1), key(30, 0)]);
        assert_eq!(codes(&forwarded), vec![(30, 1), (30, 0)]);
    }

    #[test]
    fn blocks_a_chord_without_latching_modifiers_release_first() {
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("Super+L").expect("rule")]);
        let forwarded = filter.filter(&[
            key(125, 1),
            key(38, 1),
            key(125, 0),
            key(38, 0),
            key(30, 1),
            key(30, 0),
        ]);
        assert_eq!(
            codes(&forwarded),
            vec![(125, 1), (125, 0), (30, 1), (30, 0)]
        );
    }

    #[test]
    fn blocks_repeated_main_key_and_release_after_modifier_first() {
        let mut filter =
            ShortcutFilter::new(vec![parse_shortcut("Ctrl+Alt+Delete").expect("rule")]);
        let forwarded = filter.filter(&[
            key(29, 1),
            key(56, 1),
            key(111, 1),
            key(111, 2),
            key(29, 0),
            key(111, 0),
            key(56, 0),
        ]);
        assert_eq!(codes(&forwarded), vec![(29, 1), (56, 1), (29, 0), (56, 0)]);
    }

    #[test]
    fn required_modifiers_are_a_subset_but_missing_ones_do_not_match() {
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("Super+L").expect("rule")]);
        let forwarded = filter.filter(&[key(125, 1), key(29, 1), key(38, 1), key(38, 0)]);
        assert_eq!(codes(&forwarded), vec![(125, 1), (29, 1)]);

        let mut filter = ShortcutFilter::new(vec![parse_shortcut("Super+L").expect("rule")]);
        let forwarded = filter.filter(&[key(125, 1), key(38, 1), key(38, 0)]);
        assert_eq!(codes(&forwarded), vec![(125, 1)]);
    }

    #[test]
    fn reset_and_rule_update_preserve_the_blocked_latch() {
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("Power").expect("rule")]);
        assert!(filter.filter(&[key(116, 1)]).is_empty());
        filter.set_rules(Vec::new());
        // The already-dropped press still owns its release.
        assert!(filter.filter(&[key(116, 0)]).is_empty());
        assert_eq!(codes(&filter.filter(&[key(116, 1)])), vec![(116, 1)]);

        let mut filter = ShortcutFilter::new(vec![parse_shortcut("Power").expect("rule")]);
        assert!(filter.filter(&[key(116, 1)]).is_empty());
        filter.reset();
        assert!(
            filter.filter(&[key(116, 1)]).is_empty(),
            "rules survive reset"
        );
        filter.set_rules(Vec::new());
        assert!(filter.filter(&[key(116, 1)]).is_empty());
        assert!(filter.filter(&[key(116, 0)]).is_empty());
    }

    #[test]
    fn sync_events_pass_even_when_a_key_was_blocked() {
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("Power").expect("rule")]);
        let sync = WireEvent {
            kind: 0,
            code: SYN_REPORT,
            value: 0,
        };
        assert_eq!(filter.filter(&[key(116, 1), sync]), vec![sync]);
    }

    #[test]
    fn mouse_buttons_can_be_blocked_by_their_evdev_names() {
        // Mouse buttons are not currently in the text vocabulary; keep the
        // matcher honest by constructing the rule directly.
        let mut filter = ShortcutFilter::new(vec![Shortcut {
            modifiers: ModifierMask::empty(),
            key: 0x110,
        }]);
        assert!(is_button(0x110));
        assert!(filter.filter(&[key(0x110, 1)]).is_empty());
    }
}

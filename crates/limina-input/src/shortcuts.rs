//! Receiver-local blocked-shortcut parsing and filtering.
//! Filters are applied only to input injected by a remote peer; the local
//! physical keyboard and pointer bypass this path.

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

/// One blocked chord: every key must be held together, and the final key
/// press is the one dropped from the remote stream. `key` remains the
/// terminal non-modifier key for diagnostics and backwards compatibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    pub modifiers: ModifierMask,
    pub key: u16,
    pub keys: Vec<u16>,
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

/// Parse `Power`, `Super+L`, `Ctrl+Alt+Delete`, or an arbitrary simultaneous
/// chord such as `a+b+c`. Component order is preserved for display; matching
/// and conflict checks compare the key set order-independently.
pub fn parse_shortcut(input: &str) -> Result<Shortcut, ShortcutError> {
    Shortcut::parse(input)
}

impl Shortcut {
    pub fn parse(input: &str) -> Result<Self, ShortcutError> {
        let parts: Vec<&str> = input.split('+').map(str::trim).collect();
        if parts.is_empty() || parts.iter().any(|part| part.is_empty()) {
            return Err(ShortcutError {
                input: input.to_owned(),
                reason: "empty component",
            });
        }
        if parts.len() > 8 {
            return Err(ShortcutError {
                input: input.to_owned(),
                reason: "chord has too many keys",
            });
        }
        let mut keys = Vec::with_capacity(parts.len());
        let mut modifiers = ModifierMask::empty();
        let mut terminal = None;
        for part in parts {
            let code = if let Some(code) = modifier_code(part) {
                modifiers = modifiers.union(ModifierMask(modifier_bit(code)));
                code
            } else {
                let code =
                    limina_proto::keymap::evdev_from_name(part).ok_or_else(|| ShortcutError {
                        input: input.to_owned(),
                        reason: "unknown key",
                    })?;
                terminal = Some(code);
                code
            };
            if keys.contains(&code) {
                return Err(ShortcutError {
                    input: input.to_owned(),
                    reason: "duplicate key",
                });
            }
            keys.push(code);
        }
        let Some(key) = terminal else {
            if !keys.is_empty() && keys.iter().all(|code| modifier_bit(*code) != 0) {
                return Ok(Self {
                    modifiers,
                    key: *keys.last().expect("nonempty modifier chord"),
                    keys,
                });
            }
            return Err(ShortcutError {
                input: input.to_owned(),
                reason: "chord must include a non-modifier key",
            });
        };
        Ok(Self {
            modifiers,
            key,
            keys,
        })
    }

    /// Stable, order-preserving text representation.
    pub fn chord(&self) -> String {
        self.keys
            .iter()
            .map(|code| key_name(*code).unwrap_or("Unknown").to_owned())
            .collect::<Vec<_>>()
            .join("+")
    }

    pub fn same_chord(&self, other: &Self) -> bool {
        let mut mine = self.keys.clone();
        let mut theirs = other.keys.clone();
        mine.sort_unstable();
        theirs.sort_unstable();
        mine == theirs
    }

    /// Reserved keys are accepted by the parser so old settings remain
    /// readable, but the daemon refuses to create a filter for them.
    pub fn reserved_reason(&self) -> Option<&'static str> {
        let has = |code: u16| self.keys.contains(&code);
        if has(116) {
            return Some("Power is reserved by the system");
        }
        if has(142) || has(143) || has(205) {
            return Some("Sleep/WakeUp/Suspend is reserved by the system");
        }
        if has(99) {
            return Some("SysRq/Print Screen is reserved by the system");
        }
        let ctrl = has(29) || has(97);
        let alt = has(56) || has(100);
        if ctrl && alt && (has(111) || has(14)) {
            return Some("Ctrl+Alt+Delete/Backspace is reserved by the system");
        }
        if ctrl && alt && (59..=68).any(has) || ctrl && alt && (has(87) || has(88)) {
            return Some("Ctrl+Alt+F1..F12 is reserved by the system");
        }
        None
    }

    pub fn matches(&self, key: u16, is_held: impl Fn(u16) -> bool) -> bool {
        if self.keys.len() == 1 && modifier_bit(self.key) != 0 {
            return self.key == key;
        }
        if self.keys.iter().all(|code| modifier_bit(*code) != 0) {
            let key_bit = modifier_bit(key);
            if key_bit == 0 || (key_bit & self.modifiers.0) == 0 {
                return false;
            }
            let family_held = |mask: u8| match mask {
                MOD_CTRL => is_held(29) || is_held(97) || key_bit == MOD_CTRL,
                MOD_SHIFT => is_held(42) || is_held(54) || key_bit == MOD_SHIFT,
                MOD_ALT => is_held(56) || is_held(100) || key_bit == MOD_ALT,
                MOD_SUPER => is_held(125) || is_held(126) || key_bit == MOD_SUPER,
                _ => false,
            };
            return [MOD_CTRL, MOD_SHIFT, MOD_ALT, MOD_SUPER]
                .into_iter()
                .filter(|mask| self.modifiers.0 & *mask != 0)
                .all(family_held);
        }
        modifier_bit(key) == 0
            && self.keys.iter().all(|code| {
                *code == key
                    || match modifier_bit(*code) {
                        MOD_CTRL => is_held(29) || is_held(97),
                        MOD_SHIFT => is_held(42) || is_held(54),
                        MOD_ALT => is_held(56) || is_held(100),
                        MOD_SUPER => is_held(125) || is_held(126),
                        _ => is_held(*code),
                    }
            })
    }

    /// Match against the exact set of currently held keys. Unlike `matches`,
    /// the key being evaluated is not implicitly treated as held.
    pub fn matches_held(&self, is_held: impl Fn(u16) -> bool) -> bool {
        if self.keys.len() == 1 && modifier_bit(self.key) != 0 {
            return is_held(self.key);
        }
        if self.keys.iter().all(|code| modifier_bit(*code) != 0) {
            let family_held = |mask: u8| match mask {
                MOD_CTRL => is_held(29) || is_held(97),
                MOD_SHIFT => is_held(42) || is_held(54),
                MOD_ALT => is_held(56) || is_held(100),
                MOD_SUPER => is_held(125) || is_held(126),
                _ => false,
            };
            return [MOD_CTRL, MOD_SHIFT, MOD_ALT, MOD_SUPER]
                .into_iter()
                .filter(|mask| self.modifiers.0 & *mask != 0)
                .all(family_held);
        }
        is_held(self.key)
            && self.keys.iter().all(|code| {
                *code == self.key
                    || match modifier_bit(*code) {
                        MOD_CTRL => is_held(29) || is_held(97),
                        MOD_SHIFT => is_held(42) || is_held(54),
                        MOD_ALT => is_held(56) || is_held(100),
                        MOD_SUPER => is_held(125) || is_held(126),
                        _ => is_held(*code),
                    }
            })
    }
}

pub fn is_modifier_key(code: u16) -> bool {
    modifier_bit(code) != 0
}

/// Single-key shortcuts are safe only for function keys or system/media keys.
/// Letters, digits, Space, Enter, Backspace, Tab, Escape, arrows, mouse
/// buttons, and lone modifiers must be combined with a modifier instead.
pub fn is_safe_single_key(shortcut: &Shortcut) -> bool {
    if shortcut.keys.len() != 1 {
        return false;
    }
    if modifier_bit(shortcut.keys[0]) != 0 {
        return true;
    }
    let Some(name) = key_name(shortcut.keys[0]) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    let function_key = name
        .strip_prefix('f')
        .and_then(|digits| digits.parse::<u8>().ok())
        .is_some_and(|number| (1..=24).contains(&number));
    let system_key = matches!(
        name.as_str(),
        "capslock"
            | "numlock"
            | "scrolllock"
            | "printscreen"
            | "pause"
            | "menu"
            | "mute"
            | "volumedown"
            | "volumeup"
            | "nextsong"
            | "playpause"
            | "prevsong"
            | "stopcd"
    );
    function_key || system_key
}

/// True when one chord equals or covers the other closely enough to shadow it
/// in the remote-input shortcut filter.
pub fn shortcuts_conflict(first: &Shortcut, second: &Shortcut) -> bool {
    fn equivalent(left: u16, right: u16) -> bool {
        left == right || (modifier_bit(left) != 0 && modifier_bit(left) == modifier_bit(right))
    }
    fn covers(outer: &Shortcut, inner: &Shortcut) -> bool {
        outer
            .keys
            .iter()
            .all(|key| inner.keys.iter().any(|other| equivalent(*key, *other)))
    }
    covers(first, second) || covers(second, first)
}

fn modifier_code(name: &str) -> Option<u16> {
    match name.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "leftctrl" | "leftcontrol" => Some(29),
        "rctrl" | "rightctrl" | "rightcontrol" => Some(97),
        "shift" | "leftshift" => Some(42),
        "rshift" | "rightshift" => Some(54),
        "alt" | "option" | "leftalt" => Some(56),
        "ralt" | "rightalt" => Some(100),
        "super" | "meta" | "win" | "command" | "cmd" | "leftmeta" | "leftsuper" => Some(125),
        "rsuper" | "rightmeta" | "rightsuper" => Some(126),
        _ => None,
    }
}

pub const KEY_NAMES: &[&str] = &[
    "esc",
    "1",
    "2",
    "3",
    "4",
    "5",
    "6",
    "7",
    "8",
    "9",
    "0",
    "minus",
    "equal",
    "backspace",
    "tab",
    "q",
    "w",
    "e",
    "r",
    "t",
    "y",
    "u",
    "i",
    "o",
    "p",
    "leftbrace",
    "rightbrace",
    "enter",
    "a",
    "s",
    "d",
    "f",
    "g",
    "h",
    "j",
    "k",
    "l",
    "semicolon",
    "apostrophe",
    "grave",
    "backslash",
    "z",
    "x",
    "c",
    "v",
    "b",
    "n",
    "m",
    "comma",
    "period",
    "slash",
    "kpasterisk",
    "space",
    "capslock",
    "f1",
    "f2",
    "f3",
    "f4",
    "f5",
    "f6",
    "f7",
    "f8",
    "f9",
    "f10",
    "numlock",
    "scrolllock",
    "kp7",
    "kp8",
    "kp9",
    "kpminus",
    "kp4",
    "kp5",
    "kp6",
    "kpplus",
    "kp1",
    "kp2",
    "kp3",
    "kp0",
    "kpdot",
    "f11",
    "f12",
    "kpenter",
    "kpslash",
    "printscreen",
    "home",
    "up",
    "pageup",
    "left",
    "right",
    "end",
    "down",
    "pagedown",
    "insert",
    "delete",
    "mute",
    "volumedown",
    "volumeup",
    "power",
    "kpequal",
    "pause",
    "menu",
    "nextsong",
    "playpause",
    "prevsong",
    "stopcd",
    "f13",
    "f14",
    "f15",
    "f16",
    "f17",
    "f18",
    "f19",
    "f20",
    "f21",
    "f22",
    "f23",
    "f24",
];

pub fn key_name(code: u16) -> Option<&'static str> {
    match code {
        29 => return Some("Ctrl"),
        97 => return Some("RCtrl"),
        42 => return Some("Shift"),
        54 => return Some("RShift"),
        56 => return Some("Alt"),
        100 => return Some("RAlt"),
        125 => return Some("Super"),
        126 => return Some("RSuper"),
        _ => {}
    }
    KEY_NAMES
        .iter()
        .copied()
        .find(|name| limina_proto::keymap::evdev_from_name(name) == Some(code))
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
        self.filter_with_trigger(events).0
    }

    /// Like `filter`, but also reports whether a configured chord reached its
    /// terminal key press in this batch. Used for an explicit one-shot toggle
    /// whose triggering chord must still be hidden from the target application.
    pub fn filter_with_trigger(&mut self, events: &[WireEvent]) -> (Vec<WireEvent>, bool) {
        let mut out = Vec::with_capacity(events.len());
        let mut triggered = false;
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
                triggered = true;
                continue;
            }
            self.held.observe(event);
            out.push(*event);
        }
        (out, triggered)
    }

    fn matches(&self, key: u16) -> bool {
        self.rules
            .iter()
            .any(|rule| rule.matches(key, |code| self.held.contains_key(code)))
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

    #[test]
    fn filter_with_trigger_blocks_terminal_press_and_release_once() {
        let rule = parse_shortcut("Ctrl+Alt+Shift+F11").expect("rule");
        let mut filter = ShortcutFilter::new(vec![rule]);
        let press = |kind: u16, code: u16, value: i32| WireEvent { kind, code, value };
        let events = vec![
            press(1, 29, 1),
            press(1, 56, 1),
            press(1, 42, 1),
            press(1, 87, 1),
        ];
        let (filtered, triggered) = filter.filter_with_trigger(&events);
        assert!(triggered);
        assert!(
            !filtered
                .iter()
                .any(|event| event.code == 87 && event.value == 1)
        );
        let (filtered, triggered) = filter.filter_with_trigger(&[press(1, 87, 0)]);
        assert!(!triggered);
        assert!(filtered.is_empty());
        assert!(filtered.is_empty());
    }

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
                keys: vec![116],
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
        assert_eq!(
            parse_shortcut("RShift").expect("rshift"),
            Shortcut {
                modifiers: ModifierMask::SHIFT,
                key: 54,
                keys: vec![54],
            }
        );
        assert_eq!(
            parse_shortcut("RCtrl").expect("rctrl"),
            Shortcut {
                modifiers: ModifierMask::CTRL,
                key: 97,
                keys: vec![97],
            }
        );
        assert_eq!(
            parse_shortcut("Ctrl+Shift")
                .expect("modifier chord")
                .chord(),
            "Ctrl+Shift"
        );
        assert!(parse_shortcut("Ctrl+Nope").is_err());
        assert!(parse_shortcut("Ctrl++L").is_err());
    }

    #[test]
    fn blocks_single_modifier_shortcuts() {
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("RShift").expect("rule")]);
        let forwarded = filter.filter(&[key(54, 1), key(54, 0), key(42, 1), key(42, 0)]);
        assert_eq!(codes(&forwarded), vec![(42, 1), (42, 0)]);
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
    fn arbitrary_chords_match_and_serialize_order_independently() {
        let chord = parse_shortcut("a+b+c").expect("three-key chord");
        assert_eq!(chord.keys, vec![30, 48, 46]);
        assert_eq!(chord.chord(), "a+b+c");
        let reordered = parse_shortcut("c+a+b").expect("reordered");
        assert!(chord.same_chord(&reordered));
        assert!(!chord.same_chord(&parse_shortcut("a+b").expect("shorter")));
        let mut filter = ShortcutFilter::new(vec![chord]);
        let forwarded = filter.filter(&[
            key(30, 1),
            key(48, 1),
            key(46, 1),
            key(46, 0),
            key(30, 0),
            key(48, 0),
        ]);
        assert_eq!(codes(&forwarded), vec![(30, 1), (48, 1), (30, 0), (48, 0)]);

        let mut reversed = ShortcutFilter::new(vec![parse_shortcut("a+b+c").expect("chord")]);
        let forwarded = reversed.filter(&[
            key(46, 1),
            key(48, 1),
            key(30, 1),
            key(30, 0),
            key(46, 0),
            key(48, 0),
        ]);
        assert_eq!(codes(&forwarded), vec![(46, 1), (48, 1), (46, 0), (48, 0)]);
    }

    #[test]
    fn reserved_combinations_are_flagged_without_breaking_parsing() {
        for input in [
            "Power",
            "SysRq",
            "Ctrl+Alt+Delete",
            "Ctrl+Alt+F1",
            "Ctrl+Alt+F11",
            "Ctrl+Alt+F12",
        ] {
            let shortcut = parse_shortcut(input).expect(input);
            assert!(shortcut.reserved_reason().is_some(), "{input}");
        }
        assert!(
            parse_shortcut("Ctrl+Alt+K")
                .expect("safe")
                .reserved_reason()
                .is_none()
        );
        assert!(
            parse_shortcut("a+b+c")
                .expect("safe")
                .reserved_reason()
                .is_none()
        );
        assert!(parse_shortcut("Ctrl+Shift").is_ok());
        assert!(parse_shortcut("a+a").is_err());
    }

    #[test]
    fn modifier_only_chords_match_both_sides_when_complete() {
        let chord = parse_shortcut("Ctrl+Shift").expect("modifier chord");
        assert!(!chord.matches(54, |_| false));
        assert!(chord.matches(54, |code| code == 97));
        assert!(chord.matches(42, |code| code == 29));
        assert!(!chord.matches(42, |_| false));
        assert!(!chord.matches(30, |code| code == 29 || code == 42));
        assert!(!chord.matches_held(|code| code == 97));
        assert!(chord.matches_held(|code| code == 97 || code == 54));
        assert!(!chord.matches_held(|code| code == 30));
    }

    #[test]
    fn mouse_buttons_can_be_blocked_by_their_evdev_names() {
        // Mouse buttons are not currently in the text vocabulary; keep the
        // matcher honest by constructing the rule directly.
        let mut filter = ShortcutFilter::new(vec![Shortcut {
            modifiers: ModifierMask::empty(),
            key: 0x110,
            keys: vec![0x110],
        }]);
        assert!(is_button(0x110));
        assert!(filter.filter(&[key(0x110, 1)]).is_empty());
    }
    #[test]
    fn standard_modifier_rules_match_either_side() {
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("Ctrl+K").expect("rule")]);
        let forwarded = filter.filter(&[key(97, 1), key(37, 1), key(37, 0), key(97, 0)]);
        assert_eq!(codes(&forwarded), vec![(97, 1), (97, 0)]);
    }

    #[test]
    fn modifier_order_never_blocks_the_modifier_itself() {
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("a+Ctrl").expect("rule")]);
        let forwarded = filter.filter(&[key(29, 1), key(30, 1), key(30, 0), key(29, 0)]);
        assert_eq!(codes(&forwarded), vec![(29, 1), (29, 0)]);
    }

    #[test]
    fn single_key_safety_rejects_dangerous_keys_and_allows_function_or_system_keys() {
        for input in [
            "a",
            "1",
            "space",
            "enter",
            "backspace",
            "tab",
            "esc",
            "up",
            "down",
            "left",
            "right",
        ] {
            let shortcut = parse_shortcut(input).expect(input);
            assert!(
                !is_safe_single_key(&shortcut),
                "{input} must not be single-key safe"
            );
        }
        for input in [
            "f1",
            "f12",
            "f24",
            "capslock",
            "mute",
            "volumeup",
            "printscreen",
            "RShift",
        ] {
            let shortcut = parse_shortcut(input).expect(input);
            assert!(is_safe_single_key(&shortcut), "{input} should be safe");
        }
        let combo = parse_shortcut("Ctrl+Alt+K").expect("combo");
        assert!(!is_safe_single_key(&combo));
        assert!(!is_safe_single_key(
            &parse_shortcut("Ctrl+K").expect("combo")
        ));
    }

    #[test]
    fn chord_conflicts_cover_equal_and_covering_shortcuts() {
        let emergency = parse_shortcut("Ctrl+Alt+Shift+F12").expect("emergency");
        for blocking in [
            "Ctrl+Alt+Shift+F12",
            "F12",
            "Alt+F12",
            "Ctrl+Alt+Shift+F12+Tab",
        ] {
            let rule = parse_shortcut(blocking).expect(blocking);
            assert!(
                shortcuts_conflict(&rule, &emergency),
                "{blocking} must conflict"
            );
        }
        assert!(
            shortcuts_conflict(
                &parse_shortcut("RCtrl+Alt+Shift+F12").expect("right ctrl"),
                &emergency
            ),
            "right/left modifier families must conflict"
        );
        assert!(shortcuts_conflict(
            &parse_shortcut("Ctrl+Alt+Shift+F12").expect("left ctrl"),
            &parse_shortcut("RCtrl+Alt+Shift+F12").expect("right ctrl")
        ));
        assert!(!shortcuts_conflict(
            &parse_shortcut("Ctrl+Shift+A").expect("safe"),
            &emergency
        ));
        assert!(!shortcuts_conflict(
            &parse_shortcut("Ctrl+Alt+K").expect("safe"),
            &emergency
        ));
    }
}

//! Receiver-local blocked-shortcut parsing and filtering.
//! Filters are applied only to input injected by a remote peer; the local
//! physical keyboard and pointer bypass this path.

use std::collections::BTreeSet;
use std::fmt;

use limina_proto::InputEvent as WireEvent;

use crate::{EV_KEY, HeldInput};

const MOD_LCTRL: u8 = 1 << 0;
const MOD_RCTRL: u8 = 1 << 1;
const MOD_LSHIFT: u8 = 1 << 2;
const MOD_RSHIFT: u8 = 1 << 3;
const MOD_LALT: u8 = 1 << 4;
const MOD_RALT: u8 = 1 << 5;
const MOD_LSUPER: u8 = 1 << 6;
const MOD_RSUPER: u8 = 1 << 7;

/// Required physical modifier keys for a shortcut. Left and right sides are
/// distinct keys; no matcher ever collapses a pair into a modifier family.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModifierMask(u8);

impl ModifierMask {
    pub const LCTRL: Self = Self(MOD_LCTRL);
    pub const RCTRL: Self = Self(MOD_RCTRL);
    pub const LSHIFT: Self = Self(MOD_LSHIFT);
    pub const RSHIFT: Self = Self(MOD_RSHIFT);
    pub const LALT: Self = Self(MOD_LALT);
    pub const RALT: Self = Self(MOD_RALT);
    pub const LSUPER: Self = Self(MOD_LSUPER);
    pub const RSUPER: Self = Self(MOD_RSUPER);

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
        if ctrl && alt && ((59..=68).any(has) || has(87) || has(88)) {
            return Some("Ctrl+Alt+F1..F12 is reserved by the system");
        }
        None
    }

    pub fn matches(&self, key: u16, is_held: impl Fn(u16) -> bool) -> bool {
        self.keys.contains(&key) && self.keys.iter().all(|code| *code == key || is_held(*code))
    }

    /// Match when every required physical key is currently held. Evaluation
    /// order is irrelevant; callers supply the live held-key set.
    pub fn matches_held(&self, is_held: impl Fn(u16) -> bool) -> bool {
        self.keys.iter().all(|code| is_held(*code))
    }
}

pub fn is_modifier_key(code: u16) -> bool {
    modifier_bit(code) != 0
}

/// Single-key shortcuts are safe only for function keys, system/media keys,
/// and mouse side buttons. Letters, digits, Space, Enter, Backspace, Tab,
/// Escape, arrows, left/right/middle mouse buttons, and lone modifiers must
/// be combined with a modifier instead.
pub fn is_safe_single_key(shortcut: &Shortcut) -> bool {
    if shortcut.keys.len() != 1 {
        return false;
    }
    if modifier_bit(shortcut.keys[0]) != 0 {
        return true;
    }
    if matches!(shortcut.keys[0], 0x113 | 0x114) {
        return true;
    }
    if matches!(shortcut.keys[0], 0x110..=0x112) {
        return false;
    }
    let Some(name) = key_name(shortcut.keys[0]) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    if name == "power" || name == "116" {
        return false;
    }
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
    fn covers(outer: &Shortcut, inner: &Shortcut) -> bool {
        outer.keys.iter().all(|key| inner.keys.contains(key))
    }
    covers(first, second) || covers(second, first)
}

fn modifier_code(name: &str) -> Option<u16> {
    match name.trim().to_ascii_lowercase().as_str() {
        "lctrl" | "leftctrl" | "leftcontrol" | "ctrl" | "control" => Some(29),
        "rctrl" | "rightctrl" | "rightcontrol" => Some(97),
        "lshift" | "leftshift" | "shift" => Some(42),
        "rshift" | "rightshift" => Some(54),
        "lalt" | "leftalt" | "alt" | "option" => Some(56),
        "ralt" | "rightalt" => Some(100),
        "lsuper" | "leftmeta" | "leftsuper" | "super" | "meta" | "win" | "command" | "cmd" => {
            Some(125)
        }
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
    "102nd",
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
    "MouseBack",
    "MouseForward",
];

pub fn key_name(code: u16) -> Option<&'static str> {
    match code {
        29 => return Some("LCtrl"),
        97 => return Some("RCtrl"),
        42 => return Some("LShift"),
        54 => return Some("RShift"),
        56 => return Some("LAlt"),
        100 => return Some("RAlt"),
        125 => return Some("LSuper"),
        126 => return Some("RSuper"),
        86 => return Some("102nd"),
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
        self.rules
            .iter()
            .any(|rule| rule.matches(key, |code| self.held.contains_key(code)))
    }
}

fn modifier_bit(code: u16) -> u8 {
    match code {
        29 => MOD_LCTRL,
        97 => MOD_RCTRL,
        42 => MOD_LSHIFT,
        54 => MOD_RSHIFT,
        56 => MOD_LALT,
        100 => MOD_RALT,
        125 => MOD_LSUPER,
        126 => MOD_RSUPER,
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
        assert!(parse_shortcut("Power").is_err());
        assert_eq!(
            parse_shortcut("F12").expect("f12"),
            Shortcut {
                modifiers: ModifierMask::empty(),
                key: 88,
                keys: vec![88],
            }
        );
        assert_eq!(
            parse_shortcut("Super+L").expect("super l").modifiers,
            ModifierMask::LSUPER
        );
        assert_eq!(
            parse_shortcut(" ctrl + alt + delete ").expect("cad").key,
            111
        );
        assert_eq!(
            parse_shortcut("RShift").expect("rshift"),
            Shortcut {
                modifiers: ModifierMask::RSHIFT,
                key: 54,
                keys: vec![54],
            }
        );
        assert_eq!(
            parse_shortcut("RCtrl").expect("rctrl"),
            Shortcut {
                modifiers: ModifierMask::RCTRL,
                key: 97,
                keys: vec![97],
            }
        );
        assert_eq!(
            parse_shortcut("Ctrl+Shift")
                .expect("modifier chord")
                .chord(),
            "LCtrl+LShift"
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
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("F12").expect("rule")]);
        let forwarded = filter.filter(&[key(88, 1), key(88, 0), key(30, 1), key(30, 0)]);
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
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("F12").expect("rule")]);
        assert!(filter.filter(&[key(88, 1)]).is_empty());
        filter.set_rules(Vec::new());
        // The already-dropped press still owns its release.
        assert!(filter.filter(&[key(88, 0)]).is_empty());
        assert_eq!(codes(&filter.filter(&[key(88, 1)])), vec![(88, 1)]);

        let mut filter = ShortcutFilter::new(vec![parse_shortcut("F12").expect("rule")]);
        assert!(filter.filter(&[key(88, 1)]).is_empty());
        filter.reset();
        assert!(
            filter.filter(&[key(88, 1)]).is_empty(),
            "rules survive reset"
        );
        filter.set_rules(Vec::new());
        assert!(filter.filter(&[key(88, 1)]).is_empty());
        assert!(filter.filter(&[key(88, 0)]).is_empty());
    }

    #[test]
    fn sync_events_pass_even_when_a_key_was_blocked() {
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("F12").expect("rule")]);
        let sync = WireEvent {
            kind: 0,
            code: SYN_REPORT,
            value: 0,
        };
        assert_eq!(filter.filter(&[key(88, 1), sync]), vec![sync]);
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
        assert!(parse_shortcut("Power").is_err());
        for input in [
            "SysRq",
            "LCtrl+LAlt+Delete",
            "LCtrl+LAlt+F1",
            "LCtrl+LAlt+F11",
            "LCtrl+LAlt+F12",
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
    fn modifier_only_chords_match_only_exact_physical_keys() {
        let chord = parse_shortcut("LCtrl+LShift").expect("modifier chord");
        assert!(!chord.matches(42, |_| false));
        assert!(chord.matches(42, |code| code == 29));
        assert!(chord.matches(29, |code| code == 42));
        assert!(!chord.matches(54, |code| code == 29));
        assert!(!chord.matches(29, |code| code == 97));
        assert!(!chord.matches(30, |code| code == 29 || code == 42));
        assert!(!chord.matches_held(|code| code == 97 || code == 54));
        assert!(chord.matches_held(|code| code == 29 || code == 42));
        assert!(!chord.matches_held(|code| code == 30));
    }

    #[test]
    fn mouse_buttons_can_be_blocked_by_their_evdev_names() {
        let mut filter = ShortcutFilter::new(vec![Shortcut {
            modifiers: ModifierMask::empty(),
            key: 0x110,
            keys: vec![0x110],
        }]);
        assert!(is_button(0x110));
        assert!(filter.filter(&[key(0x110, 1)]).is_empty());
    }

    #[test]
    fn side_buttons_parse_to_evdev_codes_and_block_matching_input() {
        let back = parse_shortcut("MouseBack").expect("back");
        let forward = parse_shortcut("MouseForward").expect("forward");
        assert_eq!(back.key, 0x113);
        assert_eq!(forward.key, 0x114);
        assert_eq!(key_name(0x113), Some("MouseBack"));
        assert_eq!(key_name(0x114), Some("MouseForward"));
        assert!(back.chord().starts_with("MouseBack"));
        assert!(is_safe_single_key(&back));
        assert!(is_safe_single_key(&forward));

        let mut filter = ShortcutFilter::new(vec![forward]);
        let forwarded = filter.filter(&[key(0x114, 1), key(0x114, 0), key(0x113, 1)]);
        assert_eq!(codes(&forwarded), vec![(0x113, 1)]);
    }
    #[test]
    fn right_ctrl_k_requires_the_right_ctrl_physical_key() {
        for (modifier, blocked) in [(29u16, false), (97u16, true)] {
            let mut filter = ShortcutFilter::new(vec![parse_shortcut("RCtrl+K").expect("rule")]);
            let forwarded =
                filter.filter(&[key(modifier, 1), key(37, 1), key(37, 0), key(modifier, 0)]);
            let visible = codes(&forwarded);
            if blocked {
                assert_eq!(visible, vec![(modifier, 1), (modifier, 0)]);
            } else {
                assert_eq!(
                    visible,
                    vec![(modifier, 1), (37, 1), (37, 0), (modifier, 0)]
                );
            }
        }
    }

    #[test]
    fn left_and_right_ctrl_chord_requires_both_physical_keys() {
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("LCtrl+RCtrl").expect("rule")]);
        let forwarded = filter.filter(&[key(29, 1), key(29, 0), key(97, 1), key(97, 0)]);
        assert_eq!(
            codes(&forwarded),
            vec![(29, 1), (29, 0), (97, 1), (97, 0)],
            "one side alone must not trigger a two-side physical chord"
        );
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("LCtrl+RCtrl").expect("rule")]);
        let forwarded = filter.filter(&[key(29, 1), key(97, 1), key(97, 0), key(29, 0)]);
        assert_eq!(codes(&forwarded), vec![(29, 1), (29, 0)]);
    }

    #[test]
    fn left_and_right_shift_are_independent_and_never_conflict() {
        let left = parse_shortcut("LShift").expect("left");
        let right = parse_shortcut("RShift").expect("right");
        assert!(!shortcuts_conflict(&left, &right));
        assert!(left.matches_held(|code| code == 42));
        assert!(!left.matches_held(|code| code == 54));
    }

    #[test]
    fn standard_modifier_rules_do_not_match_the_opposite_side() {
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("LCtrl+K").expect("rule")]);
        let forwarded = filter.filter(&[key(97, 1), key(37, 1), key(37, 0), key(97, 0)]);
        assert_eq!(codes(&forwarded), vec![(97, 1), (37, 1), (37, 0), (97, 0)]);
    }

    #[test]
    fn modifier_order_never_blocks_the_modifier_itself() {
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("a+LCtrl").expect("rule")]);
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
            "MouseBack",
            "MouseForward",
        ] {
            let shortcut = parse_shortcut(input).expect(input);
            assert!(is_safe_single_key(&shortcut), "{input} should be safe");
        }
        for code in [0x110u16, 0x111, 0x112] {
            let shortcut = Shortcut {
                modifiers: ModifierMask::empty(),
                key: code,
                keys: vec![code],
            };
            assert!(
                !is_safe_single_key(&shortcut),
                "pointer button {code:#x} must not be single-key safe"
            );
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
            !shortcuts_conflict(
                &parse_shortcut("RCtrl+Alt+Shift+F12").expect("right ctrl"),
                &emergency
            ),
            "left and right Ctrl are independent physical keys"
        );
        assert!(!shortcuts_conflict(
            &parse_shortcut("LCtrl+Alt+Shift+F12").expect("left ctrl"),
            &parse_shortcut("RCtrl+Alt+Shift+F12").expect("right ctrl")
        ));
        assert!(!shortcuts_conflict(
            &parse_shortcut("LCtrl+LShift+A").expect("safe"),
            &emergency
        ));
        assert!(!shortcuts_conflict(
            &parse_shortcut("Ctrl+Alt+K").expect("safe"),
            &emergency
        ));
    }
}

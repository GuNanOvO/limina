use std::collections::BTreeSet;
use std::sync::LazyLock;
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{
    Action, ActionHotkeyRow, DeviceDirectory, Model, ReceiverSettings, ShortcutCapture,
    ShortcutRow, ShortcutSettingsTab, action_hotkey_label, pretty_key,
    shortcut_row_errors_with_emergency,
};
use crate::ui::AgentApp;
use crate::ui::icons::{self, Glyph};
use crate::ui::theme::*;

pub(crate) const KEY_UNIT: f32 = 41.0;
const KEY_GAP: f32 = 2.0;
const STANDARD_KEYBOARD_UNITS: f32 = 23.0;
const MIN_MODULAR_UNIT: f32 = 28.0;
const MAX_KEYS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PickerTier {
    /// Spacious independent window showing the full 104-key board.
    DedicatedWindow,
    /// Horizontal scrolling layout for narrower fallback editors.
    ModalScroll,
    /// Narrow fallback split into physical function blocks.
    ModularTabs,
}

/// Select the adaptive keyboard presentation from the usable width.
/// Platform-specific gating lives in the shell capability state instead of
/// sniffing environment variables here.
pub(crate) fn select_picker_tier(available_width: f32) -> PickerTier {
    if available_width < 560.0 {
        PickerTier::ModularTabs
    } else if available_width >= STANDARD_KEYBOARD_UNITS * 40.0 {
        PickerTier::DedicatedWindow
    } else {
        PickerTier::ModalScroll
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyBlock {
    Main,
    Navigation,
    Keypad,
    Media,
}

#[derive(Debug)]
pub(crate) struct VirtualKey {
    pub(crate) name: &'static str,
    pub(crate) legend: &'static str,
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) block: KeyBlock,
}

impl VirtualKey {
    fn new(name: &'static str, x: f32, y: f32, width: f32, height: f32, block: KeyBlock) -> Self {
        Self {
            name,
            legend: keycap_legend(name),
            x,
            y,
            width,
            height,
            block,
        }
    }
}

const LETTER_LEGENDS: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const DIGIT_LEGENDS: &str = "0123456789";

/// Compact single-line legend painted inside a physical keycap. Full readable
/// names (including side and numpad prefixes) stay in [`pretty_key`] for
/// previews and tooltips.
pub(crate) fn keycap_legend(name: &str) -> &'static str {
    let lower = name.trim().to_ascii_lowercase();
    let super_legend = |left: bool| if left { "LWin" } else { "RWin" };
    match lower.as_str() {
        "ctrl" | "control" | "lctrl" | "leftctrl" | "leftcontrol" => "LCtrl",
        "rctrl" | "rightctrl" | "rightcontrol" => "RCtrl",
        "shift" | "lshift" | "leftshift" => "LShift",
        "rshift" | "rightshift" => "RShift",
        "alt" | "option" | "lalt" | "leftalt" => "LAlt",
        "ralt" | "rightalt" => "RAlt",
        "super" | "meta" | "leftmeta" | "leftsuper" | "command" | "cmd" | "win" | "lsuper"
        | "lwin" => super_legend(true),
        "rsuper" | "rightmeta" | "rightsuper" | "rwin" => super_legend(false),
        "esc" | "escape" => "Esc",
        "tab" => "Tab",
        "capslock" | "caps" => "Caps",
        "backspace" => "Bksp",
        "enter" | "return" => "Enter",
        "space" => "Space",
        "printscreen" | "print" | "sysrq" => "Prt",
        "mouseback" => "Back",
        "mouseforward" => "Fwd",
        "scrolllock" => "Scr",
        "pause" => "Pau",
        "insert" | "ins" => "Ins",
        "delete" | "del" => "Del",
        "home" => "Home",
        "end" => "End",
        "pageup" | "pgup" => "PgUp",
        "pagedown" | "pgdn" => "PgDn",
        "up" => "↑",
        "down" => "↓",
        "left" => "←",
        "right" => "→",
        "menu" => "Menu",
        "numlock" => "Num",
        "kp0" => "0",
        "kp1" => "1",
        "kp2" => "2",
        "kp3" => "3",
        "kp4" => "4",
        "kp5" => "5",
        "kp6" => "6",
        "kp7" => "7",
        "kp8" => "8",
        "kp9" => "9",
        "kpasterisk" => "*",
        "kpslash" => "/",
        "kpminus" => "-",
        "kpplus" => "+",
        "kpdot" => ".",
        "kpenter" => "Ent",
        "kpequal" => "=",
        "mute" => "Mute",
        "volumedown" => "Vol-",
        "volumeup" => "Vol+",
        "playpause" => "Play",
        "stopcd" => "Stop",
        "prevsong" | "previoustrack" => "Prev",
        "nextsong" | "nexttrack" => "Next",
        "leftbrace" | "[" => "[",
        "rightbrace" | "]" => "]",
        "backslash" | "\\" => "\\",
        "semicolon" | ";" => ";",
        "apostrophe" | "'" => "'",
        "grave" | "backtick" | "`" => "`",
        "comma" | "," => ",",
        "period" | "dot" | "." => ".",
        "slash" | "/" => "/",
        "minus" => "-",
        "equal" => "=",
        "102nd" | "iso102" => "<>",
        "f1" => "F1",
        "f2" => "F2",
        "f3" => "F3",
        "f4" => "F4",
        "f5" => "F5",
        "f6" => "F6",
        "f7" => "F7",
        "f8" => "F8",
        "f9" => "F9",
        "f10" => "F10",
        "f11" => "F11",
        "f12" => "F12",
        "f13" => "F13",
        "f14" => "F14",
        "f15" => "F15",
        "f16" => "F16",
        "f17" => "F17",
        "f18" => "F18",
        "f19" => "F19",
        "f20" => "F20",
        "f21" => "F21",
        "f22" => "F22",
        "f23" => "F23",
        "f24" => "F24",
        other if other.len() == 1 => {
            let byte = other.as_bytes()[0];
            if byte.is_ascii_lowercase() {
                let index = usize::from(byte - b'a');
                &LETTER_LEGENDS[index..index + 1]
            } else if byte.is_ascii_digit() {
                let index = usize::from(byte - b'0');
                &DIGIT_LEGENDS[index..index + 1]
            } else {
                "?"
            }
        }
        _ => "?",
    }
}

fn push_key(
    keys: &mut Vec<VirtualKey>,
    name: &'static str,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    block: KeyBlock,
) {
    keys.push(VirtualKey::new(name, x, y, width, height, block));
}

fn row(
    keys: &mut Vec<VirtualKey>,
    y: f32,
    x: &mut f32,
    names: &[(&'static str, f32)],
    block: KeyBlock,
) {
    for (name, width) in names {
        push_key(keys, name, *x, y, *width, 1.0, block);
        *x += *width;
    }
}

fn build_standard_layout() -> Vec<VirtualKey> {
    let mut keys = Vec::with_capacity(104);
    // Function row (13): Esc + F1–F12.
    let mut x = 0.0;
    push_key(&mut keys, "esc", x, 0.0, 1.0, 1.0, KeyBlock::Main);
    x = 1.5;
    for index in 1..=12 {
        let name = match index {
            1 => "f1",
            2 => "f2",
            3 => "f3",
            4 => "f4",
            5 => "f5",
            6 => "f6",
            7 => "f7",
            8 => "f8",
            9 => "f9",
            10 => "f10",
            11 => "f11",
            _ => "f12",
        };
        push_key(&mut keys, name, x, 0.0, 1.0, 1.0, KeyBlock::Main);
        x += 1.0;
        if matches!(index, 4 | 8) {
            x += 0.5;
        }
    }
    // Typing rows.
    let mut x = 0.0;
    row(
        &mut keys,
        1.0,
        &mut x,
        &[
            ("grave", 1.0),
            ("1", 1.0),
            ("2", 1.0),
            ("3", 1.0),
            ("4", 1.0),
            ("5", 1.0),
            ("6", 1.0),
            ("7", 1.0),
            ("8", 1.0),
            ("9", 1.0),
            ("0", 1.0),
            ("minus", 1.0),
            ("equal", 1.0),
            ("backspace", 2.0),
        ],
        KeyBlock::Main,
    );
    debug_assert!((x - 15.0).abs() < f32::EPSILON);
    let mut x = 0.0;
    row(
        &mut keys,
        2.0,
        &mut x,
        &[
            ("tab", 1.5),
            ("q", 1.0),
            ("w", 1.0),
            ("e", 1.0),
            ("r", 1.0),
            ("t", 1.0),
            ("y", 1.0),
            ("u", 1.0),
            ("i", 1.0),
            ("o", 1.0),
            ("p", 1.0),
            ("leftbrace", 1.0),
            ("rightbrace", 1.0),
            ("backslash", 1.5),
        ],
        KeyBlock::Main,
    );
    let mut x = 0.0;
    row(
        &mut keys,
        3.0,
        &mut x,
        &[
            ("capslock", 1.75),
            ("a", 1.0),
            ("s", 1.0),
            ("d", 1.0),
            ("f", 1.0),
            ("g", 1.0),
            ("h", 1.0),
            ("j", 1.0),
            ("k", 1.0),
            ("l", 1.0),
            ("semicolon", 1.0),
            ("apostrophe", 1.0),
            ("enter", 2.25),
        ],
        KeyBlock::Main,
    );
    let mut x = 0.0;
    row(
        &mut keys,
        4.0,
        &mut x,
        &[
            ("lshift", 2.25),
            ("z", 1.0),
            ("x", 1.0),
            ("c", 1.0),
            ("v", 1.0),
            ("b", 1.0),
            ("n", 1.0),
            ("m", 1.0),
            ("comma", 1.0),
            ("period", 1.0),
            ("slash", 1.0),
            ("rshift", 2.75),
        ],
        KeyBlock::Main,
    );
    let mut x = 0.0;
    row(
        &mut keys,
        5.0,
        &mut x,
        &[
            ("lctrl", 1.25),
            ("lsuper", 1.25),
            ("lalt", 1.25),
            ("space", 6.25),
            ("ralt", 1.25),
            ("rsuper", 1.25),
            ("menu", 1.25),
            ("rctrl", 1.25),
        ],
        KeyBlock::Main,
    );
    // Navigation/system cluster (13 keys) aligned to a true ANSI 104 layout.
    let nav_x = 15.5;
    let mut x = nav_x;
    row(
        &mut keys,
        0.0,
        &mut x,
        &[("printscreen", 1.0), ("scrolllock", 1.0), ("pause", 1.0)],
        KeyBlock::Navigation,
    );
    let mut x = nav_x;
    row(
        &mut keys,
        1.0,
        &mut x,
        &[("insert", 1.0), ("home", 1.0), ("pageup", 1.0)],
        KeyBlock::Navigation,
    );
    let mut x = nav_x;
    row(
        &mut keys,
        2.0,
        &mut x,
        &[("delete", 1.0), ("end", 1.0), ("pagedown", 1.0)],
        KeyBlock::Navigation,
    );
    push_key(
        &mut keys,
        "up",
        nav_x + 1.0,
        4.0,
        1.0,
        1.0,
        KeyBlock::Navigation,
    );
    let mut x = nav_x;
    row(
        &mut keys,
        5.0,
        &mut x,
        &[("left", 1.0), ("down", 1.0), ("right", 1.0)],
        KeyBlock::Navigation,
    );
    // Keypad cluster (17 keys): NumLock starts on the typing row, bottom
    // aligns with the main space row at y = 5 (bottom edge y = 6).
    let kp_x = 19.0;
    let mut x = kp_x;
    row(
        &mut keys,
        1.0,
        &mut x,
        &[
            ("numlock", 1.0),
            ("kpslash", 1.0),
            ("kpasterisk", 1.0),
            ("kpminus", 1.0),
        ],
        KeyBlock::Keypad,
    );
    for (row_index, names) in [
        ["kp7", "kp8", "kp9"],
        ["kp4", "kp5", "kp6"],
        ["kp1", "kp2", "kp3"],
    ]
    .into_iter()
    .enumerate()
    {
        let mut x = kp_x;
        row(
            &mut keys,
            2.0 + row_index as f32,
            &mut x,
            &names.map(|name| (name, 1.0)),
            KeyBlock::Keypad,
        );
    }
    push_key(
        &mut keys,
        "kpplus",
        kp_x + 3.0,
        2.0,
        1.0,
        2.0,
        KeyBlock::Keypad,
    );
    push_key(
        &mut keys,
        "kpenter",
        kp_x + 3.0,
        4.0,
        1.0,
        2.0,
        KeyBlock::Keypad,
    );
    push_key(&mut keys, "kp0", kp_x, 5.0, 2.0, 1.0, KeyBlock::Keypad);
    push_key(
        &mut keys,
        "kpdot",
        kp_x + 2.0,
        5.0,
        1.0,
        1.0,
        KeyBlock::Keypad,
    );
    debug_assert_eq!(keys.len(), 104);
    keys
}

fn build_auxiliary_layout() -> Vec<VirtualKey> {
    let mut keys = Vec::with_capacity(21);
    let mut x = 0.0;
    row(
        &mut keys,
        0.0,
        &mut x,
        &[
            ("mute", 1.5),
            ("volumedown", 1.5),
            ("volumeup", 1.5),
            ("playpause", 1.75),
            ("stopcd", 1.5),
            ("prevsong", 1.5),
            ("nextsong", 1.5),
        ],
        KeyBlock::Media,
    );
    let mut x = 0.0;
    row(
        &mut keys,
        2.0,
        &mut x,
        &[("mouseback", 1.5), ("mouseforward", 1.5)],
        KeyBlock::Media,
    );
    let mut x = 0.0;
    for index in 13..=24 {
        let name: &'static str = match index {
            13 => "f13",
            14 => "f14",
            15 => "f15",
            16 => "f16",
            17 => "f17",
            18 => "f18",
            19 => "f19",
            20 => "f20",
            21 => "f21",
            22 => "f22",
            23 => "f23",
            _ => "f24",
        };
        push_key(&mut keys, name, x, 1.0, 1.0, 1.0, KeyBlock::Media);
        x += 1.0;
    }
    keys
}

pub(crate) fn standard_keyboard() -> &'static [VirtualKey] {
    static KEYS: LazyLock<Vec<VirtualKey>> = LazyLock::new(build_standard_layout);
    &KEYS
}

pub(crate) fn auxiliary_keyboard() -> &'static [VirtualKey] {
    static KEYS: LazyLock<Vec<VirtualKey>> = LazyLock::new(build_auxiliary_layout);
    &KEYS
}

pub(crate) fn is_reserved_key(name: &str) -> bool {
    limina_input::shortcuts::parse_shortcut(name)
        .ok()
        .and_then(|shortcut| shortcut.reserved_reason())
        .is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShortcutTarget {
    Emergency,
    Suppress,
    Actions(usize),
    Blocked(usize),
}

impl ShortcutTarget {
    fn capture_row(self) -> usize {
        match self {
            Self::Suppress => 1,
            Self::Emergency => 0,
            Self::Actions(row) | Self::Blocked(row) => row,
        }
    }

    fn default_tokens(self) -> Vec<String> {
        let chord = match self {
            Self::Emergency => "LCtrl+LAlt+LShift+F12",
            Self::Suppress => crate::model::DEFAULT_EDGE_SUPPRESS_SHORTCUT,
            Self::Actions(_) | Self::Blocked(_) => "",
        };
        chord
            .split('+')
            .filter(|token| !token.trim().is_empty())
            .map(canonical_token)
            .collect()
    }
}

fn canonical_token(token: &str) -> String {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    limina_input::shortcuts::parse_shortcut(trimmed)
        .ok()
        .and_then(|shortcut| limina_input::shortcuts::key_name(shortcut.key))
        .map_or_else(|| trimmed.to_owned(), str::to_owned)
}

fn row_tokens(row: &ShortcutRow) -> Vec<String> {
    row.chord()
        .split('+')
        .map(canonical_token)
        .filter(|token| !token.is_empty())
        .collect()
}

fn target_tokens(model: &Model, target: ShortcutTarget) -> Vec<String> {
    match target {
        ShortcutTarget::Emergency => row_tokens(&model.draft.receiver.emergency_shortcut),
        ShortcutTarget::Suppress => row_tokens(&model.draft.receiver.edge_suppress_shortcut),
        ShortcutTarget::Actions(row) => model
            .draft
            .receiver
            .action_hotkeys
            .get(row)
            .map(|entry| row_tokens(&entry.shortcut))
            .unwrap_or_default(),
        ShortcutTarget::Blocked(row) => model
            .draft
            .receiver
            .blocked_shortcuts
            .get(row)
            .map(row_tokens)
            .unwrap_or_default(),
    }
}

fn apply_target_tokens(model: &mut Model, target: ShortcutTarget, tokens: &[String]) {
    let row = ShortcutRow::from_chord(&tokens.join("+"));
    match target {
        ShortcutTarget::Emergency => {
            model.draft.receiver.emergency_shortcut = row;
            model.draft.receiver.emergency_single_key =
                crate::model::shortcut_is_single_key(&tokens.join("+"));
        }
        ShortcutTarget::Suppress => {
            model.draft.receiver.edge_suppress_shortcut = row;
        }
        ShortcutTarget::Actions(index) => {
            if let Some(entry) = model.draft.receiver.action_hotkeys.get_mut(index) {
                entry.shortcut = row;
            }
        }
        ShortcutTarget::Blocked(index) => {
            if let Some(entry) = model.draft.receiver.blocked_shortcuts.get_mut(index) {
                *entry = row;
            }
        }
    }
}

fn active_target(model: &Model) -> Option<ShortcutTarget> {
    if let Some(capture) = model.shortcut_capture.as_ref() {
        if model.shortcuts_tab == ShortcutSettingsTab::Actions {
            Some(ShortcutTarget::Actions(capture.row))
        } else {
            Some(ShortcutTarget::Blocked(capture.row))
        }
    } else if let Some(capture) = model.emergency_capture.as_ref() {
        if capture.row == 1 {
            Some(ShortcutTarget::Suppress)
        } else {
            Some(ShortcutTarget::Emergency)
        }
    } else {
        None
    }
}

fn open_capture_state(model: &mut Model, target: ShortcutTarget, tokens: Vec<String>) {
    let capture = ShortcutCapture {
        row: target.capture_row(),
        slot: 0,
        filter: String::new(),
        captured: tokens,
    };
    model.shortcut_recording = false;
    model.shortcut_text_focused = false;
    model.raw_shortcut_events.clear();
    match target {
        ShortcutTarget::Emergency | ShortcutTarget::Suppress => {
            model.shortcut_capture = None;
            model.emergency_capture = Some(capture);
        }
        ShortcutTarget::Actions(_) | ShortcutTarget::Blocked(_) => {
            model.emergency_capture = None;
            model.shortcut_capture = Some(capture);
        }
    }
}

#[cfg(test)]
fn start_capture(model: &mut Model, target: ShortcutTarget) {
    if model.shortcut_edit_backup.is_some()
        || model.shortcut_capture.is_some()
        || model.emergency_capture.is_some()
    {
        close_capture(model);
    }
    let tokens = target_tokens(model, target);
    model.shortcut_edit_backup = Some(model.draft.receiver.clone());
    open_capture_state(model, target, tokens);
}

#[cfg(test)]
fn begin_add_blocked_row(model: &mut Model) -> usize {
    if model.shortcut_edit_backup.is_some()
        || model.shortcut_capture.is_some()
        || model.emergency_capture.is_some()
    {
        close_capture(model);
    }
    let backup = model.draft.receiver.clone();
    let row = model.draft.receiver.blocked_shortcuts.len();
    model
        .draft
        .receiver
        .blocked_shortcuts
        .push(ShortcutRow::from_chord(""));
    model.shortcut_edit_backup = Some(backup);
    open_capture_state(model, ShortcutTarget::Blocked(row), Vec::new());
    row
}

fn reset_capture_runtime(model: &mut Model) {
    model.shortcut_capture = None;
    model.emergency_capture = None;
    model.shortcut_recording = false;
    model.shortcut_text_focused = false;
    model.raw_shortcut_events.clear();
}

fn close_capture(model: &mut Model) {
    reset_capture_runtime(model);
    if let Some(backup) = model.shortcut_edit_backup.take() {
        restore_shortcut_fields(&mut model.draft.receiver, &backup);
    }
}

/// Start a fresh shortcut editing session from the settings page. The caller
/// may already have captured a draft snapshot; otherwise one is taken now.
pub(crate) fn prepare_shortcut_session(model: &mut Model) {
    if model.shortcut_snapshot.is_none() {
        model.shortcut_snapshot = Some(model.draft.receiver.clone());
    }
    reset_capture_runtime(model);
    model.shortcut_edit_backup = None;
    model.shortcuts_tab = ShortcutSettingsTab::Emergency;
    let blocked_len = model.draft.receiver.blocked_shortcuts.len();
    model.shortcut_blocked_row = (blocked_len > 0).then_some(0);
    model.shortcuts_window_open = true;
}

/// Cancel the shortcut editor session and restore the pre-edit draft.
pub(crate) fn cancel_shortcut_window(model: &mut Model) {
    reset_capture_runtime(model);
    model.shortcut_edit_backup = None;
    if let Some(snapshot) = model.shortcut_snapshot.take() {
        restore_shortcut_fields(&mut model.draft.receiver, &snapshot);
    }
    model.shortcuts_window_open = false;
    model.shortcut_blocked_row = None;
}

fn reset_shortcut_window(model: &mut Model, actions: &UnboundedSender<Action>) {
    reset_capture_runtime(model);
    model.shortcut_edit_backup = None;
    let defaults = ReceiverSettings::default();
    restore_shortcut_fields(&mut model.draft.receiver, &defaults);
    if let Ok(mut patch) = model.draft.receiver.emergency_patch() {
        patch.blocked_shortcuts = Some(Vec::new());
        let _ = actions.send(Action::UpdateSettings(patch));
    }
    model.shortcut_snapshot = None;
    model.shortcut_blocked_row = None;
    model.shortcuts_window_open = false;
}

fn save_shortcut_window(model: &mut Model, actions: &UnboundedSender<Action>) -> bool {
    let validation = shortcut_validation(model);
    if !validation.can_save() {
        return false;
    }
    let Ok(mut patch) = model.draft.receiver.emergency_patch() else {
        return false;
    };
    patch.blocked_shortcuts = Some(
        model
            .draft
            .receiver
            .blocked_shortcuts
            .iter()
            .map(ShortcutRow::chord)
            .collect(),
    );
    reset_capture_runtime(model);
    model.shortcut_edit_backup = None;
    let _ = actions.send(Action::UpdateSettings(patch));
    model.shortcut_snapshot = None;
    model.shortcut_blocked_row = None;
    model.shortcuts_window_open = false;
    true
}

fn switch_shortcut_tab(model: &mut Model, tab: ShortcutSettingsTab) {
    if model.shortcuts_tab == tab {
        return;
    }
    reset_capture_runtime(model);
    if model.shortcut_snapshot.is_some() {
        model.shortcut_edit_backup = None;
    }
    model.shortcuts_tab = tab;
    match tab {
        ShortcutSettingsTab::Blocked => {
            let len = model.draft.receiver.blocked_shortcuts.len();
            model.shortcut_blocked_row = if len == 0 {
                None
            } else {
                Some(
                    model
                        .shortcut_blocked_row
                        .filter(|&row| row < len)
                        .unwrap_or(0),
                )
            };
        }
        ShortcutSettingsTab::Actions => {
            let len = model.draft.receiver.action_hotkeys.len();
            model.shortcut_blocked_row = if len == 0 {
                None
            } else {
                Some(
                    model
                        .shortcut_blocked_row
                        .filter(|&row| row < len)
                        .unwrap_or(0),
                )
            };
        }
        _ => {}
    }
}

fn select_blocked_row(model: &mut Model, row: usize) {
    if row >= model.draft.receiver.blocked_shortcuts.len() {
        return;
    }
    if model.shortcut_blocked_row != Some(row) {
        reset_capture_runtime(model);
        model.shortcut_blocked_row = Some(row);
    }
}

fn add_blocked_row(model: &mut Model) {
    reset_capture_runtime(model);
    let row = model.draft.receiver.blocked_shortcuts.len();
    model
        .draft
        .receiver
        .blocked_shortcuts
        .push(ShortcutRow::from_chord(""));
    model.shortcut_blocked_row = Some(row);
    if model.shortcut_snapshot.is_some() {
        model.shortcut_edit_backup = None;
    }
}

fn action_options(
    model: &Model,
    current: &limina_proto::HotkeyAction,
    used: &[limina_proto::HotkeyAction],
) -> Vec<limina_proto::HotkeyAction> {
    let mut ids: BTreeSet<String> = model
        .server
        .status
        .peers
        .iter()
        .map(|peer| peer.peer_id.trim().to_ascii_lowercase())
        .filter(|peer_id| !peer_id.is_empty())
        .collect();
    if let limina_proto::HotkeyAction::JumpPeer { peer_id } = current {
        ids.insert(peer_id.trim().to_ascii_lowercase());
    }
    let mut options = vec![
        limina_proto::HotkeyAction::NextPeer,
        limina_proto::HotkeyAction::ReturnHome,
        limina_proto::HotkeyAction::ToggleEdgeSuppress,
        limina_proto::HotkeyAction::ToggleCapture,
        limina_proto::HotkeyAction::ToggleGameMode,
    ];
    options.extend(
        ids.into_iter()
            .map(|peer_id| limina_proto::HotkeyAction::JumpPeer { peer_id }),
    );
    options.retain(|candidate| !used.iter().any(|existing| existing.same_action(candidate)));
    options
}

fn used_actions_except(model: &Model, skip: Option<usize>) -> Vec<limina_proto::HotkeyAction> {
    model
        .draft
        .receiver
        .action_hotkeys
        .iter()
        .enumerate()
        .filter(|(index, _)| Some(*index) != skip)
        .map(|(_, entry)| entry.action.clone())
        .collect()
}

fn select_action_row(model: &mut Model, row: usize) {
    if row >= model.draft.receiver.action_hotkeys.len() {
        return;
    }
    if model.shortcut_blocked_row != Some(row) {
        reset_capture_runtime(model);
        model.shortcut_blocked_row = Some(row);
    }
}

fn add_action_row(model: &mut Model) {
    reset_capture_runtime(model);
    let used = used_actions_except(model, None);
    let options = action_options(model, &limina_proto::HotkeyAction::NextPeer, &used);
    let preferred = options
        .iter()
        .position(|action| *action == limina_proto::HotkeyAction::ToggleGameMode)
        .unwrap_or(0);
    let Some(action) = options.get(preferred).cloned() else {
        return;
    };
    let row = model.draft.receiver.action_hotkeys.len();
    model.draft.receiver.action_hotkeys.push(ActionHotkeyRow {
        shortcut: ShortcutRow::from_chord(""),
        action,
    });
    model.shortcut_blocked_row = Some(row);
    if model.shortcut_snapshot.is_some() {
        model.shortcut_edit_backup = None;
    }
    open_capture_state(model, ShortcutTarget::Actions(row), Vec::new());
}

fn remove_action_row(model: &mut Model, row: usize) {
    if model.shortcut_edit_backup.is_some() {
        close_capture(model);
    } else {
        reset_capture_runtime(model);
    }
    if row < model.draft.receiver.action_hotkeys.len() {
        model.draft.receiver.action_hotkeys.remove(row);
    }
    let len = model.draft.receiver.action_hotkeys.len();
    model.shortcut_blocked_row = if len == 0 {
        None
    } else {
        Some(row.min(len - 1))
    };
}

fn draw_action_hotkey_rows(ui: &mut egui::Ui, model: &mut Model) {
    let count = model.draft.receiver.action_hotkeys.len();
    let active_row = model.shortcut_blocked_row;
    let names = DeviceDirectory::from_status(&model.server.status);
    let mut edit_row: Option<usize> = None;
    let mut remove_row: Option<usize> = None;
    for row in 0..count {
        let tokens = target_tokens(model, ShortcutTarget::Actions(row));
        let current = model.draft.receiver.action_hotkeys[row].action.clone();
        let current_label = action_hotkey_label(&current, &names);
        let used = used_actions_except(model, Some(row));
        let options: Vec<(limina_proto::HotkeyAction, String)> =
            action_options(model, &current, &used)
                .into_iter()
                .map(|action| {
                    let label = action_hotkey_label(&action, &names);
                    (action, label)
                })
                .collect();
        let mut chosen = current.clone();
        let highlighted = active_row == Some(row);
        egui::Frame::new()
            .fill(if highlighted {
                accent_soft()
            } else {
                card_bg()
            })
            .stroke(egui::Stroke::new(
                if highlighted { 2.0_f32 } else { 1.0_f32 },
                if highlighted { accent() } else { border() },
            ))
            .corner_radius(CORNER_RADIUS)
            .inner_margin(egui::Margin::symmetric(SPACE_3 as i8, SPACE_2 as i8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    if tokens.is_empty() {
                        ui.label(type_text(
                            TypeRole::BodyMuted,
                            t(Key::SettingsShortcutNoSelection),
                        ));
                    } else {
                        for token in &tokens {
                            let label = pretty_key(token);
                            if draw_keycap_pill(ui, &label, true).clicked() {
                                edit_row = Some(row);
                            }
                        }
                    }
                    egui::ComboBox::from_id_salt(("action-hotkey-action", row))
                        .selected_text(current_label.clone())
                        .show_ui(ui, |ui| {
                            for (option, label) in &options {
                                if ui.selectable_label(chosen == *option, label).clicked() {
                                    chosen = option.clone();
                                }
                            }
                        });
                    if AgentApp::icon_button(ui, Glyph::Wrench, t(Key::SettingsShortcutsEdit))
                        .clicked()
                    {
                        edit_row = Some(row);
                    }
                    if AgentApp::icon_button(ui, Glyph::Trash, t(Key::SettingsShortcutRemove))
                        .clicked()
                    {
                        remove_row = Some(row);
                    }
                });
            });
        if chosen != current
            && let Some(entry) = model.draft.receiver.action_hotkeys.get_mut(row)
        {
            entry.action = chosen;
        }
        ui.add_space(SPACE_1);
    }
    if let Some(row) = remove_row {
        remove_action_row(model, row);
    } else if let Some(row) = edit_row {
        select_action_row(model, row);
    }
    let used = used_actions_except(model, None);
    let can_add = count < limina_proto::MAX_ACTION_HOTKEYS
        && !action_options(model, &limina_proto::HotkeyAction::NextPeer, &used).is_empty();
    if can_add
        && AgentApp::secondary_button_width_enabled(
            ui,
            icons::with_text(Glyph::Add, t(Key::SettingsShortcutsAddAction)),
            ControlWidth::Wide,
            true,
        )
        .clicked()
    {
        add_action_row(model);
    }
}

fn remove_blocked_row(model: &mut Model, row: usize) {
    if model.shortcut_edit_backup.is_some() {
        close_capture(model);
    } else {
        reset_capture_runtime(model);
    }
    if row < model.draft.receiver.blocked_shortcuts.len() {
        model.draft.receiver.blocked_shortcuts.remove(row);
    }
    let len = model.draft.receiver.blocked_shortcuts.len();
    model.shortcut_blocked_row = if len == 0 {
        None
    } else {
        Some(row.min(len - 1))
    };
}

fn ensure_session_capture(model: &mut Model) -> Option<ShortcutTarget> {
    let target = match model.shortcuts_tab {
        ShortcutSettingsTab::Emergency => ShortcutTarget::Emergency,
        ShortcutSettingsTab::Suppress => ShortcutTarget::Suppress,
        ShortcutSettingsTab::Actions => {
            let len = model.draft.receiver.action_hotkeys.len();
            if len == 0 {
                model.shortcut_blocked_row = None;
                return None;
            }
            let row = model
                .shortcut_blocked_row
                .filter(|&row| row < len)
                .unwrap_or(0);
            model.shortcut_blocked_row = Some(row);
            ShortcutTarget::Actions(row)
        }
        ShortcutSettingsTab::Blocked => {
            let len = model.draft.receiver.blocked_shortcuts.len();
            if len == 0 {
                model.shortcut_blocked_row = None;
                return None;
            }
            let row = model
                .shortcut_blocked_row
                .filter(|&row| row < len)
                .unwrap_or(0);
            model.shortcut_blocked_row = Some(row);
            ShortcutTarget::Blocked(row)
        }
    };
    if active_target(model) != Some(target) {
        reset_capture_runtime(model);
        let tokens = target_tokens(model, target);
        open_capture_state(model, target, tokens);
    }
    Some(target)
}

fn take_capture(model: &mut Model, target: ShortcutTarget) -> Option<ShortcutCapture> {
    match target {
        ShortcutTarget::Emergency | ShortcutTarget::Suppress => model.emergency_capture.take(),
        ShortcutTarget::Actions(_) | ShortcutTarget::Blocked(_) => model.shortcut_capture.take(),
    }
}

fn store_capture(model: &mut Model, target: ShortcutTarget, capture: ShortcutCapture) {
    match target {
        ShortcutTarget::Emergency | ShortcutTarget::Suppress => {
            model.emergency_capture = Some(capture);
        }
        ShortcutTarget::Actions(_) | ShortcutTarget::Blocked(_) => {
            model.shortcut_capture = Some(capture);
        }
    }
}

fn candidate_error(model: &Model, target: ShortcutTarget) -> Option<String> {
    match target {
        ShortcutTarget::Emergency => model.draft.receiver.emergency_settings_error(),
        ShortcutTarget::Suppress => model.draft.receiver.edge_suppress_settings_error(),
        ShortcutTarget::Actions(index) => model
            .draft
            .receiver
            .action_hotkey_row_errors()
            .get(index)
            .cloned()
            .flatten(),
        ShortcutTarget::Blocked(index) => {
            let emergency = model.draft.receiver.emergency_shortcut.chord();
            let row_error = shortcut_row_errors_with_emergency(
                &model.draft.receiver.blocked_shortcuts,
                Some(&emergency),
            )
            .get(index)
            .cloned()
            .flatten();
            if row_error.is_some() {
                return row_error;
            }
            let row = model.draft.receiver.blocked_shortcuts.get(index)?;
            let blocked = limina_input::shortcuts::parse_shortcut(&row.chord());
            let suppress = limina_input::shortcuts::parse_shortcut(
                &model.draft.receiver.edge_suppress_shortcut.chord(),
            );
            if let (Ok(blocked), Ok(suppress)) = (blocked, suppress)
                && limina_input::shortcuts::shortcuts_conflict(&blocked, &suppress)
            {
                return Some(t(Key::SettingsShortcutsErrorSuppressBlockedConflict).to_owned());
            }
            None
        }
    }
}

fn pressed_storage_id() -> egui::Id {
    egui::Id::new("shortcut-virtual-pressed-keys")
}

fn pressed_keys(ctx: &egui::Context) -> Vec<String> {
    ctx.data(|data| {
        data.get_temp::<Vec<String>>(pressed_storage_id())
            .unwrap_or_default()
    })
}

fn drain_raw_keys(model: &mut Model, capture: &mut ShortcutCapture, ctx: &egui::Context) -> bool {
    if !model.shortcut_recording {
        model.raw_shortcut_events.clear();
        return false;
    }
    let events: Vec<(String, bool)> = std::mem::take(&mut model.raw_shortcut_events);
    if events.is_empty() {
        return false;
    }
    let mut pressed: Vec<String> = pressed_keys(ctx);
    let mut changed = false;
    for (raw_name, down) in events {
        let name = canonical_token(&raw_name);
        if down {
            if !pressed.contains(&name) {
                if pressed.is_empty() {
                    capture.captured.clear();
                }
                pressed.push(name);
            }
        } else {
            pressed.retain(|held| held != &name);
            ctx.data_mut(|data| data.insert_temp(pressed_storage_id(), pressed.clone()));
            continue;
        }
        let live: Vec<String> = pressed
            .iter()
            .filter(|name| !is_reserved_key(name))
            .take(MAX_KEYS)
            .cloned()
            .collect();
        if capture.captured != live {
            capture.captured = live;
            changed = true;
        }
        ctx.data_mut(|data| data.insert_temp(pressed_storage_id(), pressed.clone()));
    }
    changed
}

fn keycap_font() -> egui::FontId {
    egui::FontId::new(
        TypeRole::Caption.spec().size,
        egui::FontFamily::Proportional,
    )
}

fn draw_keycap(
    ui: &mut egui::Ui,
    key: &VirtualKey,
    origin: egui::Pos2,
    unit: f32,
    node_scale: f32,
    selected: bool,
    pressed: bool,
) -> bool {
    let rect = egui::Rect::from_min_size(
        origin + egui::vec2(key.x * unit, key.y * unit),
        egui::vec2(
            (key.width * unit - KEY_GAP).max(8.0) * node_scale,
            (key.height * unit - KEY_GAP).max(8.0) * node_scale,
        ),
    );
    let reserved = is_reserved_key(key.name);
    let sense = if reserved {
        egui::Sense::hover()
    } else {
        egui::Sense::click()
    };
    let response = ui
        .interact(rect, ui.id().with(("vk", key.name)), sense)
        .on_hover_text(pretty_key(key.name));
    let hovered = !reserved && response.hovered();
    let (fill, stroke_color, stroke_width, text_color) = if reserved {
        (disabled_bg(), border(), 1.0_f32, disabled_text())
    } else if selected {
        (accent_soft(), accent(), 2.0_f32, ink())
    } else if pressed {
        (card_bg(), accent_dark(), 2.0_f32, ink())
    } else if hovered {
        (hover_bg(), muted_tone(), 1.0_f32, ink())
    } else {
        (card_bg(), border(), 1.0_f32, ink())
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        CORNER_RADIUS,
        fill,
        egui::Stroke::new(stroke_width, stroke_color),
        egui::StrokeKind::Inside,
    );
    let font = keycap_font();
    let text_width = (rect.width() - 6.0).max(0.0);
    let text_height = (rect.height() - 2.0).max(0.0);
    let mut galley = painter.layout_no_wrap(key.legend.to_owned(), font.clone(), text_color);
    if text_width > 0.0
        && text_height > 0.0
        && (galley.size().x > text_width || galley.size().y > text_height)
    {
        let scale = (text_width / galley.size().x.max(0.01))
            .min(text_height / galley.size().y.max(0.01))
            .clamp(0.0, 1.0);
        let size = (font.size * scale).clamp(11.5, font.size);
        galley = painter.layout_no_wrap(
            key.legend.to_owned(),
            egui::FontId::new(size, egui::FontFamily::Proportional),
            text_color,
        );
    }
    let text_pos = rect.center() - galley.size() * 0.5;
    painter.galley(text_pos, galley, text_color);
    response.clicked()
}

fn keys_bounds(keys: &[VirtualKey], filter_block: Option<KeyBlock>) -> Option<(f32, f32, f32)> {
    let mut min_x = f32::INFINITY;
    let mut max_x = 0.0_f32;
    let mut max_y = 0.0_f32;
    let mut any = false;
    for key in keys
        .iter()
        .filter(|key| filter_block.is_none_or(|block| key.block == block))
    {
        any = true;
        min_x = min_x.min(key.x);
        max_x = max_x.max(key.x + key.width);
        max_y = max_y.max(key.y + key.height);
    }
    any.then_some((min_x, max_x - min_x, max_y))
}

type KeyboardOutcome = (Option<&'static str>, egui::Rect);

fn draw_keyboard(
    ui: &mut egui::Ui,
    keys: &[VirtualKey],
    unit: f32,
    selected: &[String],
    pressed: &[String],
    filter_block: Option<KeyBlock>,
) -> KeyboardOutcome {
    let Some((min_x, width_units, height_units)) = keys_bounds(keys, filter_block) else {
        return (None, egui::Rect::NOTHING);
    };
    let width = width_units * unit;
    let height = height_units * unit;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let origin = rect.min - egui::vec2(min_x * unit, 0.0);
    let mut clicked = None;
    for key in keys
        .iter()
        .filter(|key| filter_block.is_none_or(|block| key.block == block))
    {
        let is_selected = selected
            .iter()
            .any(|token| token.eq_ignore_ascii_case(key.name));
        let is_pressed = pressed
            .iter()
            .any(|token| token.eq_ignore_ascii_case(key.name));
        if draw_keycap(ui, key, origin, unit, 1.0, is_selected, is_pressed) {
            clicked = Some(key.name);
        }
    }
    (clicked, rect)
}

fn draw_auxiliary_section(
    ui: &mut egui::Ui,
    id_salt: &str,
    unit: f32,
    selected: &[String],
    pressed: &[String],
    horizontal_scroll: bool,
) -> (Option<&'static str>, egui::Rect) {
    ui.add_space(SPACE_2);
    let mut clicked = None;
    let response =
        egui::CollapsingHeader::new(type_text(TypeRole::Caption, t(Key::SettingsShortcutAux)))
            .icon(icons::collapsing_icon)
            .id_salt((id_salt, "aux-keys"))
            .default_open(false)
            .show(ui, |ui| {
                if horizontal_scroll {
                    egui::ScrollArea::horizontal()
                        .id_salt((id_salt, "aux-keys-scroll"))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let (key_clicked, _) = draw_keyboard(
                                ui,
                                auxiliary_keyboard(),
                                unit,
                                selected,
                                pressed,
                                None,
                            );
                            if key_clicked.is_some() {
                                clicked = key_clicked;
                            }
                        });
                } else {
                    let (key_clicked, _) =
                        draw_keyboard(ui, auxiliary_keyboard(), unit, selected, pressed, None);
                    if key_clicked.is_some() {
                        clicked = key_clicked;
                    }
                }
            });
    (clicked, response.header_response.rect)
}

fn apply_key_click(capture: &mut ShortcutCapture, name: &str) {
    if is_reserved_key(name) {
        return;
    }
    let token = canonical_token(name);
    if let Some(position) = capture
        .captured
        .iter()
        .position(|existing| canonical_token(existing) == token)
    {
        capture.captured.remove(position);
    } else if capture.captured.len() < MAX_KEYS {
        capture.captured.push(token);
    }
}

fn draw_keycap_pill(ui: &mut egui::Ui, text: &str, interactive: bool) -> egui::Response {
    let font = egui::FontId::new(TypeRole::Caption.spec().size, semibold_family());
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, ink());
    let padding = egui::vec2(SPACE_2, 4.0);
    let size = galley.size() + padding * 2.0;
    let sense = if interactive {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let hovered = interactive && response.hovered();
    let stroke_color = if hovered { error_tone() } else { accent() };
    let fill = if hovered { hover_bg() } else { card_bg() };
    ui.painter().rect(
        rect,
        CORNER_RADIUS,
        fill,
        egui::Stroke::new(1.0_f32, stroke_color),
        egui::StrokeKind::Inside,
    );
    let text_pos = rect.center() - galley.size() * 0.5;
    ui.painter()
        .galley(text_pos, galley, if hovered { error_tone() } else { ink() });
    if interactive {
        response.on_hover_text(t(Key::SettingsShortcutRemove))
    } else {
        response
    }
}

fn paint_recording_status(ui: &mut egui::Ui, recording: bool, text: &str) {
    if recording {
        let time = ui.input(|input| input.time);
        let phase = ((time * 4.0).sin() * 0.5 + 0.5) as f32;
        let (dot_rect, dot_response) =
            ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
        let _ = dot_response.on_hover_text(t(Key::SettingsShortcutCaptured));
        let center = dot_rect.center();
        ui.painter().circle_filled(center, 4.0, accent());
        let color = accent();
        ui.painter().circle_stroke(
            center,
            4.0 + 2.5 * phase,
            egui::Stroke::new(
                1.0_f32,
                egui::Color32::from_rgba_unmultiplied(
                    color.r(),
                    color.g(),
                    color.b(),
                    ((1.0 - phase) * 180.0) as u8,
                ),
            ),
        );
        ui.ctx().request_repaint_after(Duration::from_millis(33));
    }
    ui.label(
        egui::RichText::new(text)
            .family(semibold_family())
            .size(LABEL_SIZE)
            .color(if recording { accent() } else { ink() }),
    );
}

fn preview_status_text(recording: bool) -> &'static str {
    if recording {
        t(Key::SettingsShortcutRecordingTitle)
    } else {
        t(Key::SettingsShortcutCurrentTitle)
    }
}

fn draw_preview_card(
    ui: &mut egui::Ui,
    model: &mut Model,
    target: ShortcutTarget,
    capture: &mut ShortcutCapture,
    initial_error: Option<&String>,
    recording: bool,
) -> bool {
    let mut changed = false;
    let border_color = if initial_error.is_some() {
        error_tone()
    } else if recording {
        accent()
    } else {
        border()
    };
    let stroke_width = if initial_error.is_some() || recording {
        2.0_f32
    } else {
        1.0_f32
    };
    let wide = ui.available_width() >= 620.0;
    egui::Frame::new()
        .fill(canvas())
        .stroke(egui::Stroke::new(stroke_width, border_color))
        .corner_radius(CORNER_RADIUS)
        .inner_margin(egui::Margin::same(SPACE_3 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let status_text = preview_status_text(recording);
            if wide {
                ui.horizontal(|ui| {
                    paint_recording_status(ui, recording, status_text);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if capture.captured.is_empty() {
                            ui.label(type_text(
                                TypeRole::BodyMuted,
                                t(Key::SettingsShortcutNoSelection),
                            ));
                        } else {
                            let mut remove_index = None;
                            for (index, token) in capture.captured.iter().enumerate().rev() {
                                let label = pretty_key(token);
                                if draw_keycap_pill(ui, &label, true).clicked() {
                                    remove_index = Some(index);
                                }
                            }
                            if let Some(index) = remove_index {
                                capture.captured.remove(index);
                                changed = true;
                            }
                        }
                    });
                });
            } else {
                ui.horizontal_wrapped(|ui| {
                    paint_recording_status(ui, recording, status_text);
                    if capture.captured.is_empty() {
                        ui.label(type_text(
                            TypeRole::BodyMuted,
                            t(Key::SettingsShortcutNoSelection),
                        ));
                    } else {
                        let mut remove_index = None;
                        for (index, token) in capture.captured.iter().enumerate() {
                            let label = pretty_key(token);
                            if draw_keycap_pill(ui, &label, true).clicked() {
                                remove_index = Some(index);
                            }
                        }
                        if let Some(index) = remove_index {
                            capture.captured.remove(index);
                            changed = true;
                        }
                    }
                });
            }
            ui.add_space(SPACE_2);
            ui.horizontal_wrapped(|ui| {
                let recording_label = if recording {
                    icons::with_text(Glyph::Pause, t(Key::SettingsShortcutRecordStop))
                } else {
                    icons::with_text(Glyph::Play, t(Key::SettingsShortcutRecordStart))
                };
                if AgentApp::primary_button_width_enabled(
                    ui,
                    recording_label,
                    ControlWidth::Wide,
                    true,
                )
                .clicked()
                {
                    model.shortcut_recording = !model.shortcut_recording;
                    model.raw_shortcut_events.clear();
                    ui.ctx().data_mut(|data| {
                        data.insert_temp(pressed_storage_id(), Vec::<String>::new());
                    });
                    if model.shortcut_recording {
                        model.shortcut_text_focused = false;
                    }
                }
                if AgentApp::secondary_button_width_enabled(
                    ui,
                    t(Key::SettingsShortcutClear),
                    ControlWidth::Regular,
                    true,
                )
                .clicked()
                {
                    capture.captured.clear();
                    changed = true;
                }
                if AgentApp::secondary_button_width_enabled(
                    ui,
                    t(Key::SettingsShortcutRestoreItem),
                    ControlWidth::Wide,
                    true,
                )
                .clicked()
                {
                    capture.captured = target.default_tokens();
                    changed = true;
                }
            });
            if changed {
                apply_target_tokens(model, target, &capture.captured);
            }
            if let Some(error) = candidate_error(model, target) {
                ui.add_space(SPACE_1);
                ui.label(type_text(TypeRole::Caption, error).color(error_tone()));
            } else if let Some(error) = initial_error {
                ui.add_space(SPACE_1);
                ui.label(type_text(TypeRole::Caption, error).color(error_tone()));
            }
            if capture.captured.len() >= MAX_KEYS {
                ui.add_space(SPACE_1);
                ui.label(
                    type_text(TypeRole::Caption, t(Key::SettingsShortcutMaxKeys))
                        .color(error_tone()),
                );
            }
        });
    changed
}

fn draw_keyboard_section(ui: &mut egui::Ui, capture: &mut ShortcutCapture, id_salt: &str) -> bool {
    let mut changed = false;
    let pressed = pressed_keys(ui.ctx());
    let available = ui.available_width();
    match select_picker_tier(available) {
        PickerTier::DedicatedWindow => {
            let unit = (available / STANDARD_KEYBOARD_UNITS).clamp(32.0, KEY_UNIT);
            let (key_clicked, _) = draw_keyboard(
                ui,
                standard_keyboard(),
                unit,
                &capture.captured,
                &pressed,
                None,
            );
            if let Some(name) = key_clicked {
                apply_key_click(capture, name);
                changed = true;
            }
            let (clicked, _) =
                draw_auxiliary_section(ui, id_salt, unit, &capture.captured, &pressed, false);
            if let Some(name) = clicked {
                apply_key_click(capture, name);
                changed = true;
            }
        }
        PickerTier::ModalScroll => {
            let mut jump: Option<f32> = None;
            ui.horizontal_wrapped(|ui| {
                for (label_key, units) in [
                    (Key::SettingsShortcutKeyboardMain, 0.0_f32),
                    (Key::SettingsShortcutKeyboardNav, 15.5),
                    (Key::SettingsShortcutKeyboardKeypad, 19.0),
                ] {
                    if AgentApp::compact_button(ui, t(label_key)).clicked() {
                        jump = Some(units * KEY_UNIT);
                    }
                }
            });
            let mut scroll = egui::ScrollArea::horizontal()
                .id_salt((id_salt, "scroll"))
                .auto_shrink([false, false]);
            if let Some(offset) = jump {
                scroll = scroll.horizontal_scroll_offset(offset);
            }
            scroll.show(ui, |ui| {
                let (key_clicked, _) = draw_keyboard(
                    ui,
                    standard_keyboard(),
                    KEY_UNIT,
                    &capture.captured,
                    &pressed,
                    None,
                );
                if let Some(name) = key_clicked {
                    apply_key_click(capture, name);
                    changed = true;
                }
            });
            let (clicked, _) =
                draw_auxiliary_section(ui, id_salt, KEY_UNIT, &capture.captured, &pressed, true);
            if let Some(name) = clicked {
                apply_key_click(capture, name);
                changed = true;
            }
        }
        PickerTier::ModularTabs => {
            let block_id = egui::Id::new((id_salt, "keyboard-block"));
            let mut block = ui.ctx().data(|data| {
                data.get_temp::<KeyBlock>(block_id)
                    .unwrap_or(KeyBlock::Main)
            });
            ui.horizontal_wrapped(|ui| {
                for (candidate, label_key) in [
                    (KeyBlock::Main, Key::SettingsShortcutKeyboardMain),
                    (KeyBlock::Navigation, Key::SettingsShortcutKeyboardNav),
                    (KeyBlock::Keypad, Key::SettingsShortcutKeyboardKeypad),
                    (KeyBlock::Media, Key::SettingsShortcutKeyboardMedia),
                ] {
                    if AgentApp::choice(ui, block == candidate, t(label_key)).clicked() {
                        block = candidate;
                    }
                }
            });
            ui.ctx().data_mut(|data| data.insert_temp(block_id, block));
            ui.add_space(SPACE_2);
            if block == KeyBlock::Media {
                egui::ScrollArea::horizontal()
                    .id_salt((id_salt, "aux-block-scroll"))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let (key_clicked, _) = draw_keyboard(
                            ui,
                            auxiliary_keyboard(),
                            KEY_UNIT,
                            &capture.captured,
                            &pressed,
                            None,
                        );
                        if let Some(name) = key_clicked {
                            apply_key_click(capture, name);
                            changed = true;
                        }
                    });
            } else {
                let filter = Some(block);
                let width_units = keys_bounds(standard_keyboard(), filter)
                    .map(|(_, width, _)| width)
                    .unwrap_or(1.0);
                let available = ui.available_width();
                let fitted = available / width_units.max(1.0);
                let unit = if fitted >= MIN_MODULAR_UNIT {
                    fitted.min(KEY_UNIT)
                } else {
                    MIN_MODULAR_UNIT
                };
                if unit * width_units <= available + 0.5 {
                    let (key_clicked, _) = draw_keyboard(
                        ui,
                        standard_keyboard(),
                        unit,
                        &capture.captured,
                        &pressed,
                        filter,
                    );
                    if let Some(name) = key_clicked {
                        apply_key_click(capture, name);
                        changed = true;
                    }
                } else {
                    egui::ScrollArea::horizontal()
                        .id_salt((id_salt, "block-scroll"))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let (key_clicked, _) = draw_keyboard(
                                ui,
                                standard_keyboard(),
                                unit,
                                &capture.captured,
                                &pressed,
                                filter,
                            );
                            if let Some(name) = key_clicked {
                                apply_key_click(capture, name);
                                changed = true;
                            }
                        });
                }
            }
        }
    }
    changed
}

fn edit_capture(
    ui: &mut egui::Ui,
    model: &mut Model,
    target: ShortcutTarget,
    capture: &mut ShortcutCapture,
    id_salt: &str,
) {
    let raw_changed = drain_raw_keys(model, capture, ui.ctx());
    if raw_changed {
        apply_target_tokens(model, target, &capture.captured);
    }
    let pressed_before = pressed_keys(ui.ctx());
    let window_focused = ui
        .ctx()
        .input(|input| input.viewport().focused != Some(false));
    if (!model.shortcut_recording || !window_focused) && !pressed_before.is_empty() {
        ui.ctx()
            .data_mut(|data| data.insert_temp(pressed_storage_id(), Vec::<String>::new()));
    }
    let initial_error = candidate_error(model, target);
    let recording = model.shortcut_recording;
    let changed = draw_preview_card(
        ui,
        model,
        target,
        capture,
        initial_error.as_ref(),
        recording,
    );
    if changed {
        apply_target_tokens(model, target, &capture.captured);
    }
    ui.add_space(SPACE_3);
    if draw_keyboard_section(ui, capture, id_salt) {
        apply_target_tokens(model, target, &capture.captured);
    }
}

fn shortcut_editor_tabs(ui: &mut egui::Ui, model: &mut Model) -> Option<egui::Id> {
    let mut first = None;
    ui.horizontal_wrapped(|ui| {
        for (tab, label_key) in [
            (
                ShortcutSettingsTab::Emergency,
                Key::SettingsShortcutsTabEmergency,
            ),
            (
                ShortcutSettingsTab::Suppress,
                Key::SettingsShortcutsTabSuppress,
            ),
            (
                ShortcutSettingsTab::Actions,
                Key::SettingsShortcutsTabActions,
            ),
            (
                ShortcutSettingsTab::Blocked,
                Key::SettingsShortcutsTabBlocked,
            ),
        ] {
            let response = AgentApp::choice(ui, model.shortcuts_tab == tab, t(label_key));
            if first.is_none() {
                first = Some(response.id);
            }
            if response.clicked() {
                switch_shortcut_tab(model, tab);
            }
        }
    });
    first
}

fn shortcut_tab_options(ui: &mut egui::Ui, model: &mut Model) -> bool {
    let mut text_focused = false;
    match model.shortcuts_tab {
        ShortcutSettingsTab::Emergency => {
            let mut mode = model.draft.receiver.emergency_trigger_mode.clone();
            AgentApp::setting_row(ui, t(Key::SettingsEmergencyTriggerMode), |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (value, text) in [
                        ("press", t(Key::SettingsEmergencyModePress)),
                        ("hold", t(Key::SettingsEmergencyModeHold)),
                        ("multi_tap", t(Key::SettingsEmergencyModeMultiTap)),
                    ] {
                        if AgentApp::choice(ui, mode == value, text).clicked() {
                            mode = value.to_owned();
                        }
                    }
                });
            });
            model.draft.receiver.emergency_trigger_mode = mode;
            match model.draft.receiver.emergency_trigger_mode.as_str() {
                "hold" => {
                    AgentApp::setting_row(ui, t(Key::SettingsEmergencyHoldMs), |ui| {
                        let response = ui.add(
                            egui::DragValue::new(&mut model.draft.receiver.emergency_hold_ms)
                                .range(300..=3000)
                                .speed(50.0)
                                .suffix(" ms"),
                        );
                        if response.has_focus() {
                            text_focused = true;
                        }
                    });
                }
                "multi_tap" => {
                    AgentApp::setting_row(ui, t(Key::SettingsEmergencyTapCount), |ui| {
                        let response = ui.add(
                            egui::DragValue::new(&mut model.draft.receiver.emergency_tap_count)
                                .range(2..=5),
                        );
                        if response.has_focus() {
                            text_focused = true;
                        }
                    });
                    AgentApp::setting_row(ui, t(Key::SettingsEmergencyDoubleTapMs), |ui| {
                        let response = ui.add(
                            egui::DragValue::new(&mut model.draft.receiver.emergency_double_tap_ms)
                                .range(100..=1000)
                                .speed(25.0)
                                .suffix(" ms"),
                        );
                        if response.has_focus() {
                            text_focused = true;
                        }
                    });
                }
                _ => {}
            }
            AgentApp::checkbox(
                ui,
                &mut model.draft.receiver.emergency_allow_inactive,
                t(Key::SettingsEmergencyAllowInactive),
            );
        }
        ShortcutSettingsTab::Suppress => {
            ui.add(
                egui::Label::new(type_text(
                    TypeRole::BodyMuted,
                    t(Key::SettingsEdgeSuppressShortcutHint),
                ))
                .wrap(),
            );
        }
        ShortcutSettingsTab::Actions => {
            draw_action_hotkey_rows(ui, model);
        }
        ShortcutSettingsTab::Blocked => {
            let count = model.draft.receiver.blocked_shortcuts.len();
            let active_row = model.shortcut_blocked_row;
            let mut edit_row: Option<usize> = None;
            let mut remove_row: Option<usize> = None;
            for row in 0..count {
                let tokens = target_tokens(model, ShortcutTarget::Blocked(row));
                let highlighted = active_row == Some(row);
                egui::Frame::new()
                    .fill(if highlighted {
                        accent_soft()
                    } else {
                        card_bg()
                    })
                    .stroke(egui::Stroke::new(
                        if highlighted { 2.0_f32 } else { 1.0_f32 },
                        if highlighted { accent() } else { border() },
                    ))
                    .corner_radius(CORNER_RADIUS)
                    .inner_margin(egui::Margin::symmetric(SPACE_3 as i8, SPACE_2 as i8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            if tokens.is_empty() {
                                ui.label(type_text(
                                    TypeRole::BodyMuted,
                                    t(Key::SettingsShortcutNoSelection),
                                ));
                            } else {
                                for token in &tokens {
                                    let label = pretty_key(token);
                                    if draw_keycap_pill(ui, &label, true).clicked() {
                                        edit_row = Some(row);
                                    }
                                }
                            }
                            if AgentApp::icon_button(
                                ui,
                                Glyph::Wrench,
                                t(Key::SettingsShortcutsEdit),
                            )
                            .clicked()
                            {
                                edit_row = Some(row);
                            }
                            if AgentApp::icon_button(
                                ui,
                                Glyph::Trash,
                                t(Key::SettingsShortcutRemove),
                            )
                            .clicked()
                            {
                                remove_row = Some(row);
                            }
                        });
                    });
                ui.add_space(SPACE_1);
            }
            if let Some(row) = remove_row {
                remove_blocked_row(model, row);
            } else if let Some(row) = edit_row {
                select_blocked_row(model, row);
            }
            if AgentApp::secondary_button_width_enabled(
                ui,
                icons::with_text(Glyph::Add, t(Key::SettingsShortcutAdd)),
                ControlWidth::Wide,
                true,
            )
            .clicked()
            {
                add_blocked_row(model);
            }
        }
    }
    text_focused
}

fn shortcut_editor_body(ui: &mut egui::Ui, model: &mut Model, id_salt: &str) {
    shortcut_editor_tabs(ui, model);
    ui.add_space(SPACE_3);
    let text_focused = shortcut_tab_options(ui, model);
    model.shortcut_text_focused = text_focused;
    ui.add_space(SPACE_3);
    let Some(target) = ensure_session_capture(model) else {
        ui.label(type_text(
            TypeRole::BodyMuted,
            t(Key::SettingsShortcutNoSelection),
        ));
        return;
    };
    let Some(mut capture) = take_capture(model, target) else {
        return;
    };
    edit_capture(ui, model, target, &mut capture, id_salt);
    store_capture(model, target, capture);
}

struct ShortcutValidation {
    emergency_error: Option<String>,
    suppress_error: Option<String>,
    action_error: Option<String>,
    blocked_error: Option<String>,
    blocked_ok: bool,
}

impl ShortcutValidation {
    fn messages(&self) -> Vec<&str> {
        let mut messages = Vec::new();
        if let Some(error) = self.emergency_error.as_deref() {
            messages.push(error);
        }
        if let Some(error) = self.suppress_error.as_deref() {
            messages.push(error);
        }
        if let Some(error) = self.action_error.as_deref() {
            messages.push(error);
        }
        if let Some(error) = self.blocked_error.as_deref() {
            messages.push(error);
        }
        messages
    }

    fn can_save(&self) -> bool {
        self.emergency_error.is_none()
            && self.suppress_error.is_none()
            && self.action_error.is_none()
            && self.blocked_ok
    }
}

fn shortcut_validation(model: &Model) -> ShortcutValidation {
    let emergency_chord = model.draft.receiver.emergency_shortcut.chord();
    let errors = shortcut_row_errors_with_emergency(
        &model.draft.receiver.blocked_shortcuts,
        Some(&emergency_chord),
    );
    let blocked_ok = errors.iter().all(Option::is_none);
    let blocked_error = if blocked_ok {
        None
    } else if let Some(error) = errors.iter().flatten().next() {
        Some(error.clone())
    } else {
        Some(t(Key::SettingsShortcutFixBeforeSave).to_owned())
    };
    let action_error = model.draft.receiver.action_hotkeys_settings_error();
    ShortcutValidation {
        emergency_error: model.draft.receiver.emergency_settings_error(),
        suppress_error: model.draft.receiver.edge_suppress_settings_error(),
        action_error,
        blocked_error,
        blocked_ok,
    }
}

fn restore_shortcut_fields(target: &mut ReceiverSettings, source: &ReceiverSettings) {
    target.blocked_shortcuts = source.blocked_shortcuts.clone();
    target.action_hotkeys = source.action_hotkeys.clone();
    target.emergency_shortcut = source.emergency_shortcut.clone();
    target.edge_suppress_shortcut = source.edge_suppress_shortcut.clone();
    target.emergency_single_key = source.emergency_single_key;
    target.emergency_trigger_mode = source.emergency_trigger_mode.clone();
    target.emergency_tap_count = source.emergency_tap_count;
    target.emergency_hold_ms = source.emergency_hold_ms;
    target.emergency_double_tap_ms = source.emergency_double_tap_ms;
    target.emergency_allow_inactive = source.emergency_allow_inactive;
}

#[derive(Default)]
struct ShortcutFooterAction {
    reset: bool,
    cancel: bool,
    save: bool,
    cancel_id: Option<egui::Id>,
}

fn shortcut_footer(ui: &mut egui::Ui, model: &Model) -> ShortcutFooterAction {
    let validation = shortcut_validation(model);
    let messages = validation.messages();
    if !messages.is_empty() {
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            for error in &messages {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(*error)
                            .size(SECONDARY_SIZE)
                            .color(error_tone()),
                    )
                    .wrap(),
                );
            }
        });
        ui.add_space(SPACE_1);
    }
    let can_save = validation.can_save();
    let mut action = ShortcutFooterAction::default();
    let available = ui.available_width();
    let reset_button = |ui: &mut egui::Ui| {
        AgentApp::secondary_button_width_enabled(
            ui,
            t(Key::SettingsShortcutsReset),
            ControlWidth::Wide,
            true,
        )
    };
    let cancel_button = |ui: &mut egui::Ui| {
        AgentApp::secondary_button_width_enabled(
            ui,
            t(Key::CommonCancel),
            ControlWidth::Regular,
            true,
        )
    };
    let save_button = |ui: &mut egui::Ui| {
        AgentApp::primary_button_width_enabled(
            ui,
            t(Key::SettingsShortcutSave),
            ControlWidth::Wide,
            can_save,
        )
        .on_hover_text(t(Key::SettingsShortcutConfirm))
    };
    if available < 470.0 {
        ui.horizontal_wrapped(|ui| {
            if reset_button(ui).clicked() {
                action.reset = true;
            }
            let cancel = cancel_button(ui);
            action.cancel_id = Some(cancel.id);
            if cancel.clicked() {
                action.cancel = true;
            }
            if save_button(ui).clicked() {
                action.save = true;
            }
        });
    } else {
        ui.horizontal(|ui| {
            if reset_button(ui).clicked() {
                action.reset = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if save_button(ui).clicked() {
                    action.save = true;
                }
                let cancel = cancel_button(ui);
                action.cancel_id = Some(cancel.id);
                if cancel.clicked() {
                    action.cancel = true;
                }
            });
        });
    }
    action
}

fn apply_shortcut_footer_action(
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    action: ShortcutFooterAction,
) {
    if action.reset {
        reset_shortcut_window(model, actions);
    } else if action.cancel {
        cancel_shortcut_window(model);
    } else if action.save {
        let _ = save_shortcut_window(model, actions);
    }
}

fn shortcut_title_bar(ui: &mut egui::Ui, ctx: &egui::Context, model: &mut Model, maximized: bool) {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), 36.0),
        egui::Sense::click_and_drag(),
    );
    ui.painter().rect_filled(rect, 0.0, topbar());
    ui.painter().rect_filled(
        egui::Rect::from_min_size(
            egui::pos2(rect.left() + 4.0, rect.center().y - 7.0),
            egui::vec2(2.0, 14.0),
        ),
        1.0,
        accent(),
    );
    let title = format!("Limina · {}", t(Key::SettingsShortcutsModalTitle));
    let galley = ui.painter().layout_no_wrap(
        title,
        egui::FontId::new(LABEL_SIZE, semibold_family()),
        ink(),
    );
    ui.painter().galley(
        egui::pos2(rect.left() + 10.0, rect.center().y - galley.size().y / 2.0),
        galley,
        ink(),
    );
    let button = 36.0;
    let close_rect = egui::Rect::from_min_size(
        egui::pos2(rect.right() - button, rect.top()),
        egui::vec2(button, button),
    );
    let maximize_rect = close_rect.translate(egui::vec2(-button, 0.0));
    let minimize_rect = maximize_rect.translate(egui::vec2(-button, 0.0));
    let controls_left = minimize_rect.left();
    if response.drag_started()
        && response
            .interact_pointer_pos()
            .is_none_or(|pos| pos.x < controls_left)
    {
        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
    let _ = response.on_hover_text(t(Key::SettingsShortcutChildWindow));
    let close = ui.interact(
        close_rect,
        egui::Id::new("shortcut-window-close"),
        egui::Sense::click(),
    );
    let maximize = ui.interact(
        maximize_rect,
        egui::Id::new("shortcut-window-maximize"),
        egui::Sense::click(),
    );
    let minimize = ui.interact(
        minimize_rect,
        egui::Id::new("shortcut-window-minimize"),
        egui::Sense::click(),
    );
    close.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, t(Key::TitleWindowClose))
    });
    maximize.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            t(if maximized {
                Key::TitleWindowRestore
            } else {
                Key::TitleWindowMaximize
            }),
        )
    });
    minimize.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, t(Key::TitleWindowMinimize))
    });
    let button_stroke = |response: &egui::Response| {
        egui::Stroke::new(
            1.5_f32,
            if response.hovered() || response.has_focus() {
                ink()
            } else {
                muted_tone()
            },
        )
    };
    if maximize.hovered() || maximize.has_focus() {
        ui.painter()
            .rect_filled(maximize_rect, RECT_RADIUS, hover_bg());
    }
    if minimize.hovered() || minimize.has_focus() {
        ui.painter()
            .rect_filled(minimize_rect, RECT_RADIUS, hover_bg());
    }
    let active = close.hovered() || close.has_focus();
    if active {
        ui.painter()
            .rect_filled(close_rect, RECT_RADIUS, window_close_hover_bg());
    }
    paint_focus_ring(ui, &close);
    paint_focus_ring(ui, &maximize);
    paint_focus_ring(ui, &minimize);
    let close_stroke = if active {
        egui::Stroke::new(1.5_f32, on_window_close_hover())
    } else {
        egui::Stroke::new(1.5_f32, ink())
    };
    let close_center = close_rect.center();
    ui.painter().line_segment(
        [
            egui::pos2(close_center.x - 5.0, close_center.y - 5.0),
            egui::pos2(close_center.x + 5.0, close_center.y + 5.0),
        ],
        close_stroke,
    );
    ui.painter().line_segment(
        [
            egui::pos2(close_center.x + 5.0, close_center.y - 5.0),
            egui::pos2(close_center.x - 5.0, close_center.y + 5.0),
        ],
        close_stroke,
    );
    let maximize_center = maximize_rect.center();
    if maximized {
        let back = egui::Rect::from_min_size(
            egui::pos2(maximize_center.x - 4.0, maximize_center.y - 5.0),
            egui::vec2(7.0, 7.0),
        );
        let front = egui::Rect::from_min_size(
            egui::pos2(maximize_center.x - 2.0, maximize_center.y - 2.0),
            egui::vec2(7.0, 7.0),
        );
        ui.painter().rect_stroke(
            back,
            0.0,
            button_stroke(&maximize),
            egui::StrokeKind::Inside,
        );
        ui.painter().rect_stroke(
            front,
            0.0,
            button_stroke(&maximize),
            egui::StrokeKind::Inside,
        );
    } else {
        let frame = egui::Rect::from_center_size(maximize_center, egui::vec2(9.0, 9.0));
        ui.painter().rect_stroke(
            frame,
            0.0,
            button_stroke(&maximize),
            egui::StrokeKind::Inside,
        );
    }
    let minimize_center = minimize_rect.center();
    ui.painter().line_segment(
        [
            egui::pos2(minimize_center.x - 5.0, minimize_center.y),
            egui::pos2(minimize_center.x + 5.0, minimize_center.y),
        ],
        button_stroke(&minimize),
    );
    let activated = |response: &egui::Response| {
        response.clicked()
            || (response.has_focus()
                && ui.input(|input| {
                    input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
                }))
    };
    if activated(&minimize) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
    }
    if activated(&maximize) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
    }
    if activated(&close) {
        cancel_shortcut_window(model);
    }
}

/// Paint the independent shortcut editor window. The window uses a self-drawn
/// title bar and footer so every platform gets the same decoration-free chrome.
pub(crate) fn shortcut_child_editor(
    ctx: &egui::Context,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    modifier_mask: u8,
    focused: bool,
    maximized: bool,
) {
    crate::platform::store_shortcut_modifier_mask(ctx, modifier_mask);
    egui::TopBottomPanel::top("shortcut-window-titlebar")
        .exact_height(36.0)
        .show_separator_line(false)
        .frame(
            egui::Frame::NONE
                .fill(topbar())
                .inner_margin(egui::Margin::same(0)),
        )
        .show(ctx, |ui| shortcut_title_bar(ui, ctx, model, maximized));
    let footer = egui::TopBottomPanel::bottom("shortcut-window-footer")
        .show_separator_line(false)
        .frame(
            egui::Frame::NONE
                .fill(canvas())
                .inner_margin(egui::Margin::symmetric(SPACE_4 as i8, SPACE_3 as i8)),
        )
        .show(ctx, |ui| {
            ui.set_width(ui.available_width());
            shortcut_footer(ui, model)
        });
    apply_shortcut_footer_action(model, actions, footer.inner);
    egui::CentralPanel::default()
        .frame(
            egui::Frame::NONE
                .fill(canvas())
                .inner_margin(egui::Margin::symmetric(SPACE_4 as i8, SPACE_3 as i8)),
        )
        .show(ctx, |ui| {
            if !model.shortcuts_window_open {
                return;
            }
            egui::ScrollArea::vertical()
                .id_salt("shortcut-child-body")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    shortcut_editor_body(ui, model, "shortcut-child-editor");
                });
        });
    AgentApp::paint_window_frame(ctx, focused);
}

/// Fallback editor shown inside the main window only when the shell cannot
/// create the independent shortcut window or the display is too small.
pub(crate) fn shortcut_settings_modal(
    ctx: &egui::Context,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
) {
    use crate::ui::theme::{reset_initial_focus, set_modal_focus_trap};
    if !model.shortcuts_window_open
        || model.shortcut_child_active
        || model.shortcut_window_available
    {
        return;
    }
    let available_width = (ctx.screen_rect().width() - 72.0).max(200.0);
    let tier = select_picker_tier(available_width);
    let desired = if tier == PickerTier::DedicatedWindow {
        980.0
    } else {
        760.0
    };
    let width = modal_content_width(ctx, desired);
    let screen_height = ctx.screen_rect().height();
    let mut first_focus = None;
    let mut action = ShortcutFooterAction::default();
    let modal = egui::Modal::new(egui::Id::new("shortcut-settings-modal"))
        .backdrop_color(scrim())
        .frame(modal_frame().inner_margin(egui::Margin::symmetric(16, 14)))
        .show(ctx, |ui| {
            ui.set_width(width);
            ui.label(type_text(
                TypeRole::ModalTitle,
                t(Key::SettingsShortcutsModalTitle),
            ));
            ui.add_space(SPACE_2);
            first_focus = shortcut_editor_tabs(ui, model);
            ui.add_space(SPACE_2);
            let body_max_height = (screen_height - 200.0).max(160.0);
            egui::ScrollArea::vertical()
                .id_salt("shortcut-modal-body")
                .max_height(body_max_height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    shortcut_editor_body(ui, model, "shortcut-modal-editor");
                });
            ui.add_space(SPACE_2);
            action = shortcut_footer(ui, model);
        });
    if let (Some(first), Some(last)) = (first_focus, action.cancel_id) {
        set_modal_focus_trap(ctx, modal.response.layer_id, first, last);
    }
    if modal.should_close() || ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        action.cancel = true;
    }
    if action.reset || action.cancel || action.save {
        apply_shortcut_footer_action(model, actions, action);
        reset_initial_focus(ctx, "shortcut-settings-modal");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::View;

    fn overlaps(a: &VirtualKey, b: &VirtualKey) -> bool {
        let ax = a.x;
        let ay = a.y;
        let aw = a.width - KEY_GAP / KEY_UNIT;
        let ah = a.height - KEY_GAP / KEY_UNIT;
        let bx = b.x;
        let by = b.y;
        let bw = b.width - KEY_GAP / KEY_UNIT;
        let bh = b.height - KEY_GAP / KEY_UNIT;
        ax < bx + bw && bx < ax + aw && ay < by + bh && by < ay + ah
    }

    fn key<'a>(keys: &'a [VirtualKey], name: &str) -> &'a VirtualKey {
        keys.iter()
            .find(|key| key.name == name)
            .unwrap_or_else(|| panic!("missing key {name}"))
    }

    #[test]
    fn standard_keyboard_is_104_parseable_non_overlapping_keys() {
        let keys = standard_keyboard();
        assert_eq!(keys.len(), 104);
        for key in keys {
            limina_input::shortcuts::parse_shortcut(key.name)
                .unwrap_or_else(|_| panic!("unparseable physical key {}", key.name));
            assert!(key.width >= 1.0);
            assert!(
                key.width * KEY_UNIT - KEY_GAP >= 36.0,
                "{} too narrow",
                key.name
            );
        }
        for (index, first) in keys.iter().enumerate() {
            for second in &keys[index + 1..] {
                assert!(
                    !overlaps(first, second),
                    "{} overlaps {}",
                    first.name,
                    second.name
                );
            }
        }
        for block in [KeyBlock::Main, KeyBlock::Navigation, KeyBlock::Keypad] {
            assert!(keys.iter().any(|key| key.block == block));
        }
    }

    #[test]
    fn standard_keyboard_matches_true_ansi_104_layout() {
        let keys = standard_keyboard();
        for name in ["grave", "tab", "capslock", "lshift", "lctrl"] {
            assert!(key(keys, name).y >= 1.0 && key(keys, name).y <= 5.0);
        }
        assert_eq!(key(keys, "esc").y, 0.0);
        assert_eq!(key(keys, "f12").y, 0.0);
        for name in ["printscreen", "scrolllock", "pause"] {
            assert_eq!(key(keys, name).y, 0.0, "{name}");
        }
        for name in ["insert", "home", "pageup"] {
            assert_eq!(key(keys, name).y, 1.0, "{name}");
        }
        for name in ["delete", "end", "pagedown"] {
            assert_eq!(key(keys, name).y, 2.0, "{name}");
        }
        assert_eq!(key(keys, "up").y, 4.0);
        for name in ["left", "down", "right"] {
            assert_eq!(key(keys, name).y, 5.0, "{name}");
        }
        assert_eq!(key(keys, "numlock").y, 1.0);
        assert_eq!(key(keys, "kp7").y, 2.0);
        assert_eq!(key(keys, "kp4").y, 3.0);
        assert_eq!(key(keys, "kp1").y, 4.0);
        assert_eq!(key(keys, "kpplus").y, 2.0);
        assert_eq!(key(keys, "kpplus").height, 2.0);
        assert_eq!(key(keys, "kpenter").y, 4.0);
        assert_eq!(key(keys, "kpenter").height, 2.0);
        assert_eq!(key(keys, "kp0").y, 5.0);
        assert_eq!(key(keys, "kpdot").y, 5.0);
        let main_bottom = keys
            .iter()
            .filter(|key| key.block == KeyBlock::Main)
            .map(|key| key.y + key.height)
            .fold(0.0_f32, f32::max);
        let nav_bottom = keys
            .iter()
            .filter(|key| key.block == KeyBlock::Navigation)
            .map(|key| key.y + key.height)
            .fold(0.0_f32, f32::max);
        let keypad_bottom = keys
            .iter()
            .filter(|key| key.block == KeyBlock::Keypad)
            .map(|key| key.y + key.height)
            .fold(0.0_f32, f32::max);
        assert_eq!(main_bottom, 6.0);
        assert_eq!(nav_bottom, 6.0);
        assert_eq!(keypad_bottom, 6.0);
    }

    #[test]
    fn auxiliary_keyboard_covers_media_and_f13_to_f24() {
        let keys = auxiliary_keyboard();
        assert_eq!(keys.len(), 21);
        for key in keys {
            limina_input::shortcuts::parse_shortcut(key.name)
                .unwrap_or_else(|_| panic!("unparseable auxiliary key {}", key.name));
            assert!(
                !is_reserved_key(key.name),
                "{} should be selectable",
                key.name
            );
        }
        for required in [
            "mute",
            "volumedown",
            "volumeup",
            "playpause",
            "f13",
            "f24",
            "mouseback",
            "mouseforward",
        ] {
            assert!(keys.iter().any(|key| key.name == required), "{required}");
        }
        for name in [
            "mute",
            "volumedown",
            "volumeup",
            "playpause",
            "stopcd",
            "prevsong",
            "nextsong",
        ] {
            let width = key(keys, name).width;
            assert!(
                (1.5..=2.0).contains(&width),
                "{name} width {width} should be 1.5–2u"
            );
        }
    }

    #[test]
    fn keycap_legend_keeps_full_names_separate_and_compact() {
        assert_eq!(keycap_legend("lctrl"), "LCtrl");
        assert_eq!(keycap_legend("rctrl"), "RCtrl");
        assert_eq!(keycap_legend("lshift"), "LShift");
        assert_eq!(keycap_legend("rshift"), "RShift");
        assert_eq!(keycap_legend("backspace"), "Bksp");
        assert_eq!(keycap_legend("enter"), "Enter");
        assert_eq!(keycap_legend("printscreen"), "Prt");
        assert_eq!(keycap_legend("scrolllock"), "Scr");
        assert_eq!(keycap_legend("pause"), "Pau");
        assert_eq!(keycap_legend("pageup"), "PgUp");
        assert_eq!(keycap_legend("pagedown"), "PgDn");
        assert_eq!(keycap_legend("up"), "↑");
        assert_eq!(keycap_legend("kpenter"), "Ent");
        assert_eq!(keycap_legend("kp0"), "0");
        assert_eq!(keycap_legend("playpause"), "Play");
        assert_eq!(keycap_legend("stopcd"), "Stop");
        assert_eq!(keycap_legend("lsuper"), "LWin");
        assert_eq!(keycap_legend("rsuper"), "RWin");
        assert_eq!(keycap_legend("q"), "Q");
        assert_eq!(keycap_legend("f12"), "F12");
        assert_eq!(pretty_key("kpenter"), "Num Enter");
        assert_eq!(pretty_key("pageup"), "PageUp");
    }

    #[test]
    fn adaptive_tier_selection_matches_window_budgets() {
        assert_eq!(select_picker_tier(1050.0), PickerTier::DedicatedWindow);
        assert_eq!(select_picker_tier(920.0), PickerTier::DedicatedWindow);
        assert_eq!(select_picker_tier(919.0), PickerTier::ModalScroll);
        assert_eq!(select_picker_tier(700.0), PickerTier::ModalScroll);
        assert_eq!(select_picker_tier(560.0), PickerTier::ModalScroll);
        assert_eq!(select_picker_tier(559.0), PickerTier::ModularTabs);
    }

    #[test]
    fn toggling_enforces_reserved_and_eight_key_limit() {
        assert!(is_reserved_key("printscreen"));
        let mut capture = ShortcutCapture {
            row: 0,
            slot: 0,
            filter: String::new(),
            captured: Vec::new(),
        };
        for key in ["lctrl", "lshift", "lalt", "a", "b", "c", "d", "e"] {
            apply_key_click(&mut capture, key);
        }
        assert_eq!(capture.captured.len(), 8);
        apply_key_click(&mut capture, "f");
        assert_eq!(capture.captured.len(), 8);
        apply_key_click(&mut capture, "a");
        assert_eq!(capture.captured.len(), 7);
        apply_key_click(&mut capture, "printscreen");
        assert!(!capture.captured.iter().any(|key| key == "printscreen"));
    }

    #[test]
    fn strict_right_ctrl_chord_does_not_match_left_ctrl() {
        let shortcut = limina_input::shortcuts::parse_shortcut("RCtrl+K").expect("chord");
        assert!(shortcut.matches(37, |code| code == 97));
        assert!(!shortcut.matches(37, |code| code == 29));
        let both = limina_input::shortcuts::parse_shortcut("LCtrl+RCtrl").expect("both");
        assert!(!both.matches_held(|code| code == 29));
        assert!(both.matches_held(|code| code == 29 || code == 97));
    }

    #[test]
    fn raw_recording_queue_is_order_independent_and_cancel_rolls_back() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut model = Model::default();
        let original = model.draft.receiver.emergency_shortcut.chord();
        start_capture(&mut model, ShortcutTarget::Emergency);
        model.shortcut_recording = true;
        let mut capture = model.emergency_capture.take().expect("capture");
        model.raw_shortcut_events = vec![
            ("lshift".to_owned(), true),
            ("lctrl".to_owned(), true),
            ("lalt".to_owned(), true),
            ("f12".to_owned(), true),
        ];
        assert!(drain_raw_keys(&mut model, &mut capture, &ctx));
        model.raw_shortcut_events = vec![
            ("f12".to_owned(), false),
            ("lalt".to_owned(), false),
            ("lctrl".to_owned(), false),
            ("lshift".to_owned(), false),
        ];
        drain_raw_keys(&mut model, &mut capture, &ctx);
        assert_eq!(
            capture.captured,
            vec!["LShift", "LCtrl", "LAlt", "f12"],
            "recorded chord must survive releases"
        );
        apply_target_tokens(&mut model, ShortcutTarget::Emergency, &capture.captured);
        let parsed = limina_input::shortcuts::parse_shortcut(
            &model.draft.receiver.emergency_shortcut.chord(),
        )
        .expect("recorded chord");
        assert!(parsed.matches_held(|code| [29, 42, 56, 88].contains(&code)));
        assert_eq!(candidate_error(&model, ShortcutTarget::Emergency), None);
        model.emergency_capture = Some(capture);
        close_capture(&mut model);
        assert_eq!(model.draft.receiver.emergency_shortcut.chord(), original);
        assert!(model.shortcut_edit_backup.is_none());
    }

    #[test]
    fn clicking_virtual_keycap_toggles_the_draft_chord() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut model = Model::default();
        start_capture(&mut model, ShortcutTarget::Emergency);
        let mut capture = model.emergency_capture.take().expect("capture");
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100.0, 800.0));
        let mut frame = |events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.set_width(960.0);
                        edit_capture(
                            ui,
                            &mut model,
                            ShortcutTarget::Emergency,
                            &mut capture,
                            "click-keyboard-test",
                        );
                    });
                },
            )
        };
        let output = frame(Vec::new());
        let mut centers = Vec::new();
        fn visit(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    text.pos + text.galley.size() / 2.0,
                )),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        visit(shape, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &output.shapes {
            visit(&clipped.shape, &mut centers);
        }
        let q = centers
            .iter()
            .filter(|(text, _)| text == "Q")
            .map(|(_, center)| *center)
            .next()
            .expect("virtual Q keycap");
        frame(vec![egui::Event::PointerMoved(q)]);
        frame(vec![egui::Event::PointerButton {
            pos: q,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        }]);
        frame(vec![egui::Event::PointerButton {
            pos: q,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        }]);
        drop(frame);
        assert!(
            model
                .draft
                .receiver
                .emergency_shortcut
                .chord()
                .split('+')
                .any(|key| key == "q"),
            "clicked keycap should be added to draft: {}",
            model.draft.receiver.emergency_shortcut.chord()
        );
        close_capture(&mut model);
    }

    #[test]
    fn all_104_and_19_keycaps_render_single_line_inside_bounds() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut standard_rect = egui::Rect::NOTHING;
        let mut auxiliary_rect = egui::Rect::NOTHING;
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    standard_rect =
                        draw_keyboard(ui, standard_keyboard(), KEY_UNIT, &[], &[], None).1;
                    ui.add_space(SPACE_2);
                    auxiliary_rect =
                        draw_keyboard(ui, auxiliary_keyboard(), KEY_UNIT, &[], &[], None).1;
                });
            },
        );
        let mut texts = Vec::new();
        fn visit(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2, egui::Vec2, usize)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    text.pos + text.galley.size() / 2.0,
                    text.galley.size(),
                    text.galley.rows.len(),
                )),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        visit(shape, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &output.shapes {
            visit(&clipped.shape, &mut texts);
        }
        let mut expected = Vec::new();
        for (keys, keyboard_rect) in [
            (standard_keyboard(), standard_rect),
            (auxiliary_keyboard(), auxiliary_rect),
        ] {
            for key in keys {
                let rect = egui::Rect::from_min_size(
                    keyboard_rect.min + egui::vec2(key.x * KEY_UNIT, key.y * KEY_UNIT),
                    egui::vec2(
                        (key.width * KEY_UNIT - KEY_GAP).max(8.0),
                        (key.height * KEY_UNIT - KEY_GAP).max(8.0),
                    ),
                );
                expected.push((key, rect));
            }
        }
        assert_eq!(expected.len(), 125);
        for (key, rect) in &expected {
            let matched = texts.iter().find(|(text, center, _, _)| {
                text == key.legend && (*center - rect.center()).length() < 2.0
            });
            let (_, _, size, rows) = matched.unwrap_or_else(|| {
                panic!(
                    "missing keycap text {:?} for {} near {:?}",
                    key.legend,
                    key.name,
                    rect.center()
                )
            });
            assert_eq!(*rows, 1, "{} must render on one line", key.name);
            assert!(
                size.x <= rect.width() - 6.0 + 0.01,
                "{} text width {} exceeds inner width {}",
                key.name,
                size.x,
                rect.width() - 6.0
            );
            assert!(
                size.y <= rect.height() - 2.0 + 0.01,
                "{} text height {} exceeds inner height {}",
                key.name,
                size.y,
                rect.height() - 2.0
            );
        }
    }

    #[test]
    fn auxiliary_header_stays_below_keyboard_rect() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut keyboard_bottom = 0.0_f32;
        let mut header_top = 0.0_f32;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let (_, keyboard_rect) =
                        draw_keyboard(ui, standard_keyboard(), KEY_UNIT, &[], &[], None);
                    keyboard_bottom = keyboard_rect.bottom();
                    let (_, header_rect) =
                        draw_auxiliary_section(ui, "aux-header-test", KEY_UNIT, &[], &[], true);
                    header_top = header_rect.top();
                });
            },
        );
        assert!(
            header_top >= keyboard_bottom,
            "media header top {header_top} must stay below keyboard bottom {keyboard_bottom}"
        );
    }

    #[test]
    fn child_editor_renders_full_keyboard_without_horizontal_overflow() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let mut model = Model {
            shortcuts_window_open: true,
            shortcut_snapshot: Some(ReceiverSettings::default()),
            ..Default::default()
        };
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(960.0, 620.0),
                )),
                ..Default::default()
            },
            |ctx| shortcut_child_editor(ctx, &mut model, &actions, 0, true, false),
        );
        crate::ui::assert_text_fits_horizontally(&output, "shortcut child 960x620");
        assert_eq!(
            select_picker_tier(928.0),
            PickerTier::DedicatedWindow,
            "child content width selects the full 104-key dedicated layout"
        );
        cancel_shortcut_window(&mut model);
    }

    #[test]
    fn shortcut_modal_tabs_fit_minimum_540_viewport() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        for tab in [
            ShortcutSettingsTab::Emergency,
            ShortcutSettingsTab::Suppress,
            ShortcutSettingsTab::Blocked,
        ] {
            let mut model = Model {
                view: View::Settings,
                shortcuts_window_open: true,
                shortcuts_tab: tab,
                shortcut_snapshot: Some(ReceiverSettings::default()),
                shortcut_window_available: false,
                ..Default::default()
            };
            model
                .draft
                .receiver
                .blocked_shortcuts
                .push(ShortcutRow::from_chord("LCtrl+LAlt+Q"));
            model.shortcut_blocked_row = Some(0);
            let mut output = None;
            for _ in 0..2 {
                output = Some(ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(540.0, 560.0),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        shortcut_settings_modal(ctx, &mut model, &actions);
                    },
                ));
            }
            crate::ui::assert_text_fits_horizontally(
                output.as_ref().expect("shortcut modal frame"),
                "shortcut modal 540",
            );
        }
    }

    #[test]
    fn modifier_tokens_toggle_case_insensitively() {
        let mut model = Model::default();
        start_capture(&mut model, ShortcutTarget::Emergency);
        let capture = model.emergency_capture.as_mut().expect("capture");
        assert_eq!(capture.captured, vec!["LCtrl", "LAlt", "LShift", "f12"]);
        apply_key_click(capture, "lctrl");
        assert_eq!(capture.captured, vec!["LAlt", "LShift", "f12"]);
        apply_key_click(capture, "LCTRL");
        assert_eq!(capture.captured.len(), 4);
        assert!(capture.captured.iter().any(|token| token == "LCtrl"));
        close_capture(&mut model);
    }

    #[test]
    fn adding_and_cancelling_blocked_row_restores_prior_structure() {
        let mut model = Model::default();
        let row = begin_add_blocked_row(&mut model);
        assert_eq!(row, 0);
        assert_eq!(model.draft.receiver.blocked_shortcuts.len(), 1);
        assert!(model.shortcut_capture.is_some());
        close_capture(&mut model);
        assert!(model.draft.receiver.blocked_shortcuts.is_empty());
        assert!(model.shortcut_edit_backup.is_none());
        assert!(model.shortcut_capture.is_none());
    }

    #[test]
    fn restarting_capture_never_overwrites_original_backup_with_live_edit() {
        let mut model = Model::default();
        let original = model.draft.receiver.emergency_shortcut.chord();
        start_capture(&mut model, ShortcutTarget::Emergency);
        let changed = vec!["LCtrl".to_owned()];
        apply_target_tokens(&mut model, ShortcutTarget::Emergency, &changed);
        start_capture(&mut model, ShortcutTarget::Emergency);
        close_capture(&mut model);
        assert_eq!(model.draft.receiver.emergency_shortcut.chord(), original);
    }

    #[test]
    fn blocked_candidate_reports_edge_pause_conflict_live() {
        let mut model = Model::default();
        let suppress = model.draft.receiver.edge_suppress_shortcut.chord();
        model.draft.receiver.blocked_shortcuts = vec![ShortcutRow::from_chord(&suppress)];
        start_capture(&mut model, ShortcutTarget::Blocked(0));
        assert!(
            candidate_error(&model, ShortcutTarget::Blocked(0)).is_some(),
            "a blocked shortcut matching edge pause must fail live validation"
        );
        close_capture(&mut model);
    }

    #[test]
    fn live_candidate_reports_cross_role_conflicts() {
        let mut model = Model::default();
        model.draft.receiver.emergency_shortcut = ShortcutRow::from_chord("LCtrl+LAlt+F12");
        start_capture(&mut model, ShortcutTarget::Suppress);
        apply_target_tokens(
            &mut model,
            ShortcutTarget::Suppress,
            &["LCtrl".to_owned(), "LAlt".to_owned(), "F12".to_owned()],
        );
        assert!(
            candidate_error(&model, ShortcutTarget::Suppress)
                .is_some_and(|error| !error.is_empty()),
            "same chord across emergency and suppress must surface a live error"
        );
        close_capture(&mut model);
    }

    #[test]
    fn capture_start_canonicalizes_legacy_chords() {
        let mut model = Model::default();
        model.draft.receiver.emergency_shortcut = ShortcutRow::from_chord("Ctrl+Alt+Shift+F12");
        start_capture(&mut model, ShortcutTarget::Emergency);
        let capture = model.emergency_capture.as_ref().expect("capture");
        assert_eq!(capture.captured, vec!["LCtrl", "LAlt", "LShift", "f12"]);
        close_capture(&mut model);
        assert!(model.emergency_capture.is_none());
        assert!(!model.shortcut_recording);
    }

    #[test]
    fn footer_save_rejects_invalid_and_cancel_restores_snapshot() {
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let mut model = Model::default();
        let original = model.draft.receiver.emergency_shortcut.chord();
        prepare_shortcut_session(&mut model);
        model.draft.receiver.emergency_shortcut = ShortcutRow::from_chord("");
        cancel_shortcut_window(&mut model);
        assert_eq!(model.draft.receiver.emergency_shortcut.chord(), original);
        assert!(!model.shortcuts_window_open);
        assert!(model.shortcut_snapshot.is_none());

        prepare_shortcut_session(&mut model);
        model.draft.receiver.emergency_shortcut = ShortcutRow::from_chord("LCtrl+Q");
        assert!(save_shortcut_window(&mut model, &actions));
        assert!(!model.shortcuts_window_open);
        let action = received.try_recv().expect("UpdateSettings action");
        assert!(matches!(action, Action::UpdateSettings(_)));
    }

    #[test]
    fn action_picker_skips_used_actions_and_uses_peer_fallback() {
        let fixed = [
            limina_proto::HotkeyAction::ToggleGameMode,
            limina_proto::HotkeyAction::NextPeer,
            limina_proto::HotkeyAction::ReturnHome,
            limina_proto::HotkeyAction::ToggleEdgeSuppress,
            limina_proto::HotkeyAction::ToggleCapture,
        ];
        let mut model = Model::default();
        model.draft.receiver.action_hotkeys = fixed
            .iter()
            .map(|action| ActionHotkeyRow {
                shortcut: ShortcutRow::default(),
                action: action.clone(),
            })
            .collect();
        let used = used_actions_except(&model, None);
        assert!(
            action_options(&model, &limina_proto::HotkeyAction::NextPeer, &used).is_empty(),
            "no used action may be offered again"
        );
        let before = model.draft.receiver.action_hotkeys.len();
        add_action_row(&mut model);
        assert_eq!(model.draft.receiver.action_hotkeys.len(), before);

        model.server.status.peers.push(limina_ipc::PeerView {
            peer_id: "02".repeat(16),
            name: "Desk".to_owned(),
            address: None,
            pinned_address: None,
            connected: true,
            app_version: None,
            rtt_ms: None,
            rttvar_ms: None,
        });
        let used = used_actions_except(&model, None);
        assert_eq!(
            action_options(&model, &limina_proto::HotkeyAction::NextPeer, &used),
            vec![limina_proto::HotkeyAction::JumpPeer {
                peer_id: "02".repeat(16),
            }]
        );
        add_action_row(&mut model);
        assert_eq!(model.draft.receiver.action_hotkeys.len(), before + 1);
        assert_eq!(
            model.draft.receiver.action_hotkeys[before].action,
            limina_proto::HotkeyAction::JumpPeer {
                peer_id: "02".repeat(16),
            }
        );
    }

    #[test]
    fn auxiliary_keyboard_exposes_mouse_side_buttons() {
        let names: Vec<&str> = auxiliary_keyboard().iter().map(|key| key.name).collect();
        assert!(names.contains(&"mouseback"));
        assert!(names.contains(&"mouseforward"));
        assert_eq!(keycap_legend("MouseBack"), "Back");
        assert_eq!(keycap_legend("MouseForward"), "Fwd");
    }

    #[test]
    fn actions_tab_supports_action_rows_and_renders_at_minimum_width() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let mut model = Model {
            view: View::Settings,
            shortcuts_window_open: true,
            shortcuts_tab: ShortcutSettingsTab::Actions,
            shortcut_snapshot: Some(ReceiverSettings::default()),
            shortcut_window_available: false,
            ..Default::default()
        };
        add_action_row(&mut model);
        assert_eq!(model.draft.receiver.action_hotkeys.len(), 1);
        let target = ShortcutTarget::Actions(0);
        apply_target_tokens(&mut model, target, &["MouseForward".to_owned()]);
        assert_eq!(
            model.draft.receiver.action_hotkeys[0].shortcut.chord(),
            "MouseForward"
        );
        assert!(candidate_error(&model, target).is_none());
        let mut output = None;
        for _ in 0..2 {
            output = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(540.0, 560.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    shortcut_settings_modal(ctx, &mut model, &actions);
                },
            ));
        }
        crate::ui::assert_text_fits_horizontally(
            output.as_ref().expect("actions modal frame"),
            "actions tab 540",
        );
        assert!(save_shortcut_window(&mut model, &actions));
        let action = received.try_recv().expect("UpdateSettings action");
        match action {
            Action::UpdateSettings(patch) => {
                let bindings = patch.action_hotkeys.expect("action hotkeys persisted");
                assert_eq!(bindings.len(), 1);
                assert_eq!(bindings[0].shortcut, "MouseForward");
            }
            _ => panic!("expected UpdateSettings"),
        }
    }
}

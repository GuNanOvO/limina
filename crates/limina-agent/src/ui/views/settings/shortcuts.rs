use std::sync::LazyLock;

use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{
    Action, Model, ReceiverSettings, ShortcutCapture, ShortcutRow, View, pretty_key,
    shortcut_row_errors_with_emergency,
};
use crate::ui::theme::*;
use crate::ui::{AgentApp, ShortcutSettingsTab};

pub(crate) const KEY_UNIT: f32 = 38.0;
const KEY_GAP: f32 = 2.0;
const MAX_KEYS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PickerTier {
    /// Spacious 960×480-style panel showing the full 104-key board.
    DedicatedWindow,
    /// Main-window modal with horizontal scrolling and jump anchors.
    ModalScroll,
    /// Narrow fallback split into physical function blocks.
    ModularTabs,
}

/// Select the adaptive keyboard presentation from the usable width and
/// platform multi-window support. Wayland compositors fall back to scrolling.
pub(crate) fn select_picker_tier(available_width: f32, wayland: bool) -> PickerTier {
    if available_width < 560.0 {
        PickerTier::ModularTabs
    } else if !wayland && available_width >= 920.0 {
        PickerTier::DedicatedWindow
    } else {
        PickerTier::ModalScroll
    }
}

fn wayland_environment() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some() && std::env::var_os("DISPLAY").is_none()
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
    label: String,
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
            label: pretty_key(name),
            x,
            y,
            width,
            height,
            block,
        }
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
    // Navigation/system cluster (13 keys).
    let nav_x = 15.5;
    for (row_index, names) in [
        ["printscreen", "scrolllock", "pause"],
        ["insert", "home", "pageup"],
        ["delete", "end", "pagedown"],
    ]
    .into_iter()
    .enumerate()
    {
        for (column, name) in names.into_iter().enumerate() {
            push_key(
                &mut keys,
                name,
                nav_x + column as f32,
                row_index as f32,
                1.0,
                1.0,
                KeyBlock::Navigation,
            );
        }
    }
    push_key(
        &mut keys,
        "up",
        nav_x + 1.0,
        3.0,
        1.0,
        1.0,
        KeyBlock::Navigation,
    );
    push_key(
        &mut keys,
        "left",
        nav_x,
        4.0,
        1.0,
        1.0,
        KeyBlock::Navigation,
    );
    push_key(
        &mut keys,
        "down",
        nav_x + 1.0,
        4.0,
        1.0,
        1.0,
        KeyBlock::Navigation,
    );
    push_key(
        &mut keys,
        "right",
        nav_x + 2.0,
        4.0,
        1.0,
        1.0,
        KeyBlock::Navigation,
    );
    // Real 4×5 numpad cluster (17 keys including NumLock).
    let kp_x = 19.0;
    let mut x = kp_x;
    row(
        &mut keys,
        0.0,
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
            1.0 + row_index as f32,
            &mut x,
            &names.map(|name| (name, 1.0)),
            KeyBlock::Keypad,
        );
    }
    push_key(
        &mut keys,
        "kpplus",
        kp_x + 3.0,
        1.0,
        1.0,
        2.0,
        KeyBlock::Keypad,
    );
    push_key(
        &mut keys,
        "kpenter",
        kp_x + 3.0,
        3.0,
        1.0,
        2.0,
        KeyBlock::Keypad,
    );
    push_key(&mut keys, "kp0", kp_x, 4.0, 2.0, 1.0, KeyBlock::Keypad);
    push_key(
        &mut keys,
        "kpdot",
        kp_x + 2.0,
        4.0,
        1.0,
        1.0,
        KeyBlock::Keypad,
    );
    debug_assert_eq!(keys.len(), 104);
    keys
}

fn build_auxiliary_layout() -> Vec<VirtualKey> {
    let mut keys = Vec::with_capacity(19);
    let mut x = 0.0;
    row(
        &mut keys,
        0.0,
        &mut x,
        &[
            ("mute", 1.0),
            ("volumedown", 1.0),
            ("volumeup", 1.0),
            ("prevsong", 1.0),
            ("playpause", 1.0),
            ("nextsong", 1.0),
            ("stopcd", 1.0),
        ],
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
    Blocked(usize),
}

impl ShortcutTarget {
    fn capture_row(self) -> usize {
        match self {
            Self::Suppress => 1,
            Self::Emergency => 0,
            Self::Blocked(row) => row,
        }
    }

    fn default_tokens(self) -> Vec<String> {
        let chord = match self {
            Self::Emergency => "LCtrl+LAlt+LShift+F12",
            Self::Suppress => crate::model::DEFAULT_EDGE_SUPPRESS_SHORTCUT,
            Self::Blocked(_) => "",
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
        ShortcutTarget::Blocked(index) => {
            if let Some(entry) = model.draft.receiver.blocked_shortcuts.get_mut(index) {
                *entry = row;
            }
        }
    }
}

fn active_target(model: &Model) -> Option<ShortcutTarget> {
    if let Some(capture) = model.shortcut_capture.as_ref() {
        Some(ShortcutTarget::Blocked(capture.row))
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
        ShortcutTarget::Blocked(_) => {
            model.emergency_capture = None;
            model.shortcut_capture = Some(capture);
        }
    }
}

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
        let restore = |target: &mut ReceiverSettings| {
            target.blocked_shortcuts = backup.blocked_shortcuts.clone();
            target.emergency_shortcut = backup.emergency_shortcut.clone();
            target.edge_suppress_shortcut = backup.edge_suppress_shortcut.clone();
            target.emergency_single_key = backup.emergency_single_key;
            target.emergency_trigger_mode = backup.emergency_trigger_mode.clone();
            target.emergency_tap_count = backup.emergency_tap_count;
            target.emergency_hold_ms = backup.emergency_hold_ms;
            target.emergency_double_tap_ms = backup.emergency_double_tap_ms;
            target.emergency_allow_inactive = backup.emergency_allow_inactive;
        };
        restore(&mut model.draft.receiver);
    }
}

fn commit_capture(model: &mut Model) {
    reset_capture_runtime(model);
    model.shortcut_edit_backup = None;
}

fn candidate_error(model: &Model, target: ShortcutTarget) -> Option<String> {
    match target {
        ShortcutTarget::Emergency => model.draft.receiver.emergency_settings_error(),
        ShortcutTarget::Suppress => model.draft.receiver.edge_suppress_settings_error(),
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

fn chord_caption(tokens: &[String]) -> String {
    if tokens.is_empty() {
        "…".to_owned()
    } else {
        tokens
            .iter()
            .map(|token| pretty_key(token))
            .collect::<Vec<_>>()
            .join(" + ")
    }
}

fn pressed_storage_id() -> egui::Id {
    egui::Id::new("shortcut-virtual-pressed-keys")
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
    let mut pressed: Vec<String> = ctx.data(|data| {
        data.get_temp::<Vec<String>>(pressed_storage_id())
            .unwrap_or_default()
    });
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
    let response = if reserved {
        ui.allocate_rect(rect, egui::Sense::hover())
    } else {
        ui.allocate_rect(rect, egui::Sense::click())
    };
    let hovered = !reserved && response.hovered();
    let (fill, stroke_color, stroke_width, text_color) = if reserved {
        (disabled_bg(), border(), 1.0_f32, disabled_text())
    } else if selected {
        (accent_soft(), accent(), 2.0_f32, ink())
    } else if pressed {
        (card_bg(), accent_dark(), 2.0_f32, ink())
    } else if hovered {
        (hover_bg(), accent_dark(), 1.0_f32, ink())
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
    let font = egui::FontId::new(
        TypeRole::Caption.spec().size,
        egui::FontFamily::Proportional,
    );
    let galley = painter.layout(key.label.clone(), font, text_color, rect.width() - 4.0);
    let text_pos = rect.center() - galley.size() * 0.5;
    painter.galley(text_pos, galley, text_color);
    response.clicked()
}

fn draw_keyboard(
    ui: &mut egui::Ui,
    keys: &[VirtualKey],
    unit: f32,
    selected: &[String],
    pressed: &[String],
    filter_block: Option<KeyBlock>,
) -> Option<&'static str> {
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
    if !any {
        return None;
    }
    let width = (max_x - min_x) * unit;
    let height = max_y * unit;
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
    clicked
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

fn edit_capture(
    ui: &mut egui::Ui,
    model: &mut Model,
    target: ShortcutTarget,
    capture: &mut ShortcutCapture,
    id_salt: &str,
) -> Option<bool> {
    // Returns Some(confirmed) when editing finished, None while open.
    let raw_changed = drain_raw_keys(model, capture, ui.ctx());
    if raw_changed {
        apply_target_tokens(model, target, &capture.captured);
    }
    let pressed_before: Vec<String> = ui.ctx().data(|data| {
        data.get_temp::<Vec<String>>(pressed_storage_id())
            .unwrap_or_default()
    });
    let window_focused = ui
        .ctx()
        .input(|input| input.viewport().focused != Some(false));
    if (!model.shortcut_recording || !window_focused) && !pressed_before.is_empty() {
        ui.ctx()
            .data_mut(|data| data.insert_temp(pressed_storage_id(), Vec::<String>::new()));
    }
    let mut confirmed = false;
    let mut cancel = false;
    let error = candidate_error(model, target);
    let mut changed = false;
    egui::Frame::new()
        .fill(canvas())
        .stroke(egui::Stroke::new(1.0_f32, border()))
        .corner_radius(CORNER_RADIUS)
        .inner_margin(egui::Margin::same(SPACE_3 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(label(t(Key::SettingsShortcutCaptured)));
                if capture.captured.is_empty() {
                    ui.label(type_text(
                        TypeRole::BodyMuted,
                        t(Key::SettingsShortcutNoSelection),
                    ));
                } else {
                    for token in &capture.captured {
                        egui::Frame::new()
                            .fill(card_bg())
                            .stroke(egui::Stroke::new(1.0_f32, accent()))
                            .corner_radius(CORNER_RADIUS)
                            .inner_margin(egui::Margin::symmetric(SPACE_2 as i8, 3))
                            .show(ui, |ui| {
                                ui.label(type_text(TypeRole::Body, pretty_key(token)));
                            });
                    }
                }
            });
            if capture.captured.len() >= MAX_KEYS {
                ui.label(
                    type_text(TypeRole::Caption, t(Key::SettingsShortcutMaxKeys))
                        .color(error_tone()),
                );
            }
            ui.horizontal_wrapped(|ui| {
                if AgentApp::compact_button(ui, t(Key::SettingsShortcutClear)).clicked() {
                    capture.captured.clear();
                    changed = true;
                }
                if AgentApp::compact_button(ui, t(Key::SettingsShortcutsReset)).clicked() {
                    capture.captured = target.default_tokens();
                    changed = true;
                }
                let recording_text = if model.shortcut_recording {
                    t(Key::SettingsShortcutRecordStop)
                } else {
                    t(Key::SettingsShortcutRecordStart)
                };
                if AgentApp::compact_button(ui, recording_text).clicked() {
                    model.shortcut_recording = !model.shortcut_recording;
                    model.raw_shortcut_events.clear();
                    if !model.shortcut_recording {
                        ui.ctx().data_mut(|data| {
                            data.insert_temp(pressed_storage_id(), Vec::<String>::new());
                        });
                    }
                }
                let can_confirm = !capture.captured.is_empty() && error.is_none();
                if AgentApp::primary_button_width_enabled(
                    ui,
                    t(Key::SettingsShortcutConfirm),
                    ControlWidth::Wide,
                    can_confirm,
                )
                .clicked()
                {
                    confirmed = true;
                }
                if AgentApp::ghost_button(ui, t(Key::CommonCancel)).clicked() {
                    cancel = true;
                }
            });
            if let Some(error) = error.as_ref() {
                ui.label(type_text(TypeRole::Caption, error).color(error_tone()));
            }
            ui.add_space(SPACE_2);
            let available = ui.available_width();
            let child_window = ui.ctx().data(|data| {
                data.get_temp::<bool>(egui::Id::new("limina-shortcut-child-window"))
                    .unwrap_or(false)
            });
            let tier = if child_window && available >= 23.0 * KEY_UNIT {
                PickerTier::DedicatedWindow
            } else {
                select_picker_tier(available, wayland_environment())
            };
            let pressed = ui.ctx().data(|data| {
                data.get_temp::<Vec<String>>(pressed_storage_id())
                    .unwrap_or_default()
            });
            let full_unit = if available >= 23.0 * KEY_UNIT {
                KEY_UNIT
            } else {
                available / 23.0
            };
            match tier {
                PickerTier::DedicatedWindow => {
                    if let Some(name) = draw_keyboard(
                        ui,
                        standard_keyboard(),
                        full_unit.max(30.0),
                        &capture.captured,
                        &pressed,
                        None,
                    ) {
                        apply_key_click(capture, name);
                        changed = true;
                    }
                    ui.add_space(SPACE_2);
                    egui::CollapsingHeader::new(type_text(
                        TypeRole::Caption,
                        t(Key::SettingsShortcutAux),
                    ))
                    .id_salt((id_salt, "aux-keys"))
                    .default_open(false)
                    .show(ui, |ui| {
                        if let Some(name) = draw_keyboard(
                            ui,
                            auxiliary_keyboard(),
                            KEY_UNIT,
                            &capture.captured,
                            &pressed,
                            None,
                        ) {
                            apply_key_click(capture, name);
                            changed = true;
                        }
                    });
                }
                PickerTier::ModalScroll => {
                    let mut jump: Option<f32> = None;
                    ui.horizontal_wrapped(|ui| {
                        for (label_key, units) in [
                            (Key::SettingsShortcutKeyboardMain, 0.0_f32),
                            (Key::SettingsShortcutKeyboardNav, 15.0),
                            (Key::SettingsShortcutKeyboardKeypad, 18.5),
                        ] {
                            if AgentApp::compact_button(ui, t(label_key)).clicked() {
                                jump = Some(units * KEY_UNIT);
                            }
                        }
                    });
                    let mut scroll = egui::ScrollArea::horizontal().id_salt((id_salt, "scroll"));
                    if let Some(offset) = jump {
                        scroll = scroll.horizontal_scroll_offset(offset);
                    }
                    scroll.show(ui, |ui| {
                        if let Some(name) = draw_keyboard(
                            ui,
                            standard_keyboard(),
                            KEY_UNIT,
                            &capture.captured,
                            &pressed,
                            None,
                        ) {
                            apply_key_click(capture, name);
                            changed = true;
                        }
                    });
                    ui.add_space(SPACE_2);
                    egui::CollapsingHeader::new(type_text(
                        TypeRole::Caption,
                        t(Key::SettingsShortcutAux),
                    ))
                    .id_salt((id_salt, "aux-keys"))
                    .default_open(false)
                    .show(ui, |ui| {
                        if let Some(name) = draw_keyboard(
                            ui,
                            auxiliary_keyboard(),
                            KEY_UNIT,
                            &capture.captured,
                            &pressed,
                            None,
                        ) {
                            apply_key_click(capture, name);
                            changed = true;
                        }
                    });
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
                    let keys: &[VirtualKey] = if block == KeyBlock::Media {
                        auxiliary_keyboard()
                    } else {
                        standard_keyboard()
                    };
                    let visible: Vec<&VirtualKey> =
                        keys.iter().filter(|key| key.block == block).collect();
                    let min_x = visible
                        .iter()
                        .map(|key| key.x)
                        .fold(f32::INFINITY, f32::min);
                    let max_x = visible
                        .iter()
                        .map(|key| key.x + key.width)
                        .fold(0.0_f32, f32::max);
                    let width_units = max_x - min_x;
                    let unit = (ui.available_width() / width_units.max(1.0)).clamp(26.0, KEY_UNIT);
                    if let Some(name) =
                        draw_keyboard(ui, keys, unit, &capture.captured, &pressed, Some(block))
                    {
                        apply_key_click(capture, name);
                        changed = true;
                    }
                }
            }
        });
    if changed {
        apply_target_tokens(model, target, &capture.captured);
    }
    if confirmed || cancel {
        if confirmed && !cancel {
            commit_capture(model);
        } else {
            close_capture(model);
        }
        return Some(confirmed && !cancel);
    }
    None
}

fn render_active_capture_impl(
    ui: &mut egui::Ui,
    model: &mut Model,
    expected: Option<ShortcutTarget>,
    child_window: bool,
) {
    let Some(target) = active_target(model) else {
        return;
    };
    if expected.is_some_and(|expected| expected != target) {
        return;
    }
    if model.shortcut_child_active && !child_window {
        ui.label(type_text(
            TypeRole::BodyMuted,
            t(Key::SettingsShortcutChildWindow),
        ));
        return;
    }
    let mut capture = match target {
        ShortcutTarget::Emergency | ShortcutTarget::Suppress => {
            let Some(capture) = model.emergency_capture.take() else {
                return;
            };
            capture
        }
        ShortcutTarget::Blocked(_) => {
            let Some(capture) = model.shortcut_capture.take() else {
                return;
            };
            capture
        }
    };
    let id_salt = if child_window {
        "shortcut-child-keyboard"
    } else {
        "shortcut-virtual-keyboard"
    };
    let finished = edit_capture(ui, model, target, &mut capture, id_salt);
    if finished.is_none() {
        match target {
            ShortcutTarget::Emergency | ShortcutTarget::Suppress => {
                model.emergency_capture = Some(capture);
            }
            ShortcutTarget::Blocked(_) => {
                model.shortcut_capture = Some(capture);
            }
        }
    }
}

fn render_active_capture(ui: &mut egui::Ui, model: &mut Model, expected: Option<ShortcutTarget>) {
    render_active_capture_impl(ui, model, expected, false);
}

/// Cancel the active shortcut edit and restore the pre-edit draft. Used when
/// the shell closes the dedicated shortcut window.
pub(crate) fn cancel_shortcut_capture(model: &mut Model) {
    close_capture(model);
}

/// Paint the dedicated 960×480 shortcut editor window. This is the tier-1
/// path; the main-window modal falls back here only when no separate native
/// window is available.
pub(crate) fn shortcut_child_editor(ctx: &egui::Context, model: &mut Model) {
    let child_key = egui::Id::new("limina-shortcut-child-window");
    ctx.data_mut(|data| data.insert_temp(child_key, true));
    egui::CentralPanel::default()
        .frame(
            egui::Frame::NONE
                .fill(canvas())
                .inner_margin(egui::Margin::same(SPACE_4 as i8)),
        )
        .show(ctx, |ui| {
            if active_target(model).is_none() {
                ui.label(type_text(
                    TypeRole::BodyMuted,
                    t(Key::SettingsShortcutChildWindow),
                ));
                return;
            }
            let content_width = ui.available_width();
            ui.vertical(|ui| {
                ui.set_width(content_width);
                render_active_capture_impl(ui, model, None, true);
            });
        });
}

fn shortcut_modal_tab_emergency(ui: &mut egui::Ui, model: &mut Model) {
    ui.label(label(t(Key::SettingsEmergencyFocus)));
    ui.add_space(SPACE_1);
    let tokens = target_tokens(model, ShortcutTarget::Emergency);
    ui.horizontal_wrapped(|ui| {
        ui.label(type_text(TypeRole::Body, chord_caption(&tokens)));
        if AgentApp::compact_button(ui, t(Key::SettingsShortcutsEdit)).clicked() {
            start_capture(model, ShortcutTarget::Emergency);
        }
    });
    ui.add_space(SPACE_2);
    let mut mode = model.draft.receiver.emergency_trigger_mode.clone();
    ui.horizontal_wrapped(|ui| {
        ui.label(label(t(Key::SettingsEmergencyTriggerMode)));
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
    model.draft.receiver.emergency_trigger_mode = mode;
    match model.draft.receiver.emergency_trigger_mode.as_str() {
        "hold" => {
            ui.horizontal_wrapped(|ui| {
                ui.label(label(t(Key::SettingsEmergencyHoldMs)));
                ui.add(
                    egui::DragValue::new(&mut model.draft.receiver.emergency_hold_ms)
                        .range(300..=3000)
                        .speed(50.0)
                        .suffix(" ms"),
                );
            });
        }
        "multi_tap" => {
            ui.horizontal_wrapped(|ui| {
                ui.label(label(t(Key::SettingsEmergencyTapCount)));
                ui.add(
                    egui::DragValue::new(&mut model.draft.receiver.emergency_tap_count)
                        .range(2..=5),
                );
            });
            ui.horizontal_wrapped(|ui| {
                ui.label(label(t(Key::SettingsEmergencyDoubleTapMs)));
                ui.add(
                    egui::DragValue::new(&mut model.draft.receiver.emergency_double_tap_ms)
                        .range(100..=1000)
                        .speed(25.0)
                        .suffix(" ms"),
                );
            });
        }
        _ => {}
    }
    AgentApp::checkbox(
        ui,
        &mut model.draft.receiver.emergency_allow_inactive,
        t(Key::SettingsEmergencyAllowInactive),
    );
    ui.add_space(SPACE_2);
    render_active_capture(ui, model, Some(ShortcutTarget::Emergency));
}

fn shortcut_modal_tab_suppress(ui: &mut egui::Ui, model: &mut Model) {
    ui.label(label(t(Key::SettingsEdgeSuppressShortcut)));
    ui.add_space(SPACE_1);
    ui.label(type_text(
        TypeRole::BodyMuted,
        t(Key::SettingsEdgeSuppressShortcutHint),
    ));
    ui.add_space(SPACE_2);
    let tokens = target_tokens(model, ShortcutTarget::Suppress);
    ui.horizontal_wrapped(|ui| {
        ui.label(type_text(TypeRole::Body, chord_caption(&tokens)));
        if AgentApp::compact_button(ui, t(Key::SettingsShortcutsEdit)).clicked() {
            start_capture(model, ShortcutTarget::Suppress);
        }
    });
    ui.add_space(SPACE_2);
    render_active_capture(ui, model, Some(ShortcutTarget::Suppress));
}

fn shortcut_modal_tab_blocked(ui: &mut egui::Ui, model: &mut Model) {
    ui.label(label(t(Key::SettingsBlockedShortcuts)));
    ui.add_space(SPACE_2);
    let active_row = model.shortcut_capture.as_ref().map(|capture| capture.row);
    let count = model.draft.receiver.blocked_shortcuts.len();
    let mut edit_row: Option<usize> = None;
    let mut remove_row: Option<usize> = None;
    for row in 0..count {
        let tokens = target_tokens(model, ShortcutTarget::Blocked(row));
        let highlighted = active_row == Some(row);
        let mut frame = egui::Frame::new()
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
            .inner_margin(egui::Margin::symmetric(SPACE_3 as i8, SPACE_2 as i8));
        if highlighted {
            frame = frame.stroke(egui::Stroke::new(2.0_f32, accent()));
        }
        frame.show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(type_text(TypeRole::Body, chord_caption(&tokens)));
                if AgentApp::compact_button(ui, t(Key::SettingsShortcutsEdit)).clicked() {
                    edit_row = Some(row);
                }
                if AgentApp::compact_button(ui, t(Key::SettingsShortcutRemove)).clicked() {
                    remove_row = Some(row);
                }
            });
        });
        ui.add_space(SPACE_1);
    }
    if let Some(row) = remove_row {
        if active_row.is_some() || model.shortcut_edit_backup.is_some() {
            close_capture(model);
        }
        if row < model.draft.receiver.blocked_shortcuts.len() {
            model.draft.receiver.blocked_shortcuts.remove(row);
        }
    }
    if let Some(row) = edit_row {
        start_capture(model, ShortcutTarget::Blocked(row));
    }
    if AgentApp::compact_button(ui, t(Key::SettingsShortcutAdd)).clicked() {
        begin_add_blocked_row(model);
    }
    ui.add_space(SPACE_2);
    render_active_capture(ui, model, None);
}

const SHORTCUT_MODAL_OUTER_MARGIN: f32 = 12.0;
const SHORTCUT_MODAL_FRAME_MARGIN: f32 = 14.0;
const SHORTCUT_FOOTER_ERROR_CUSHION: f32 = 24.0;
const SHORTCUT_FOOTER_BUTTON_HEIGHT: f32 = ControlSize::Standard.height();

fn shortcut_modal_inner_height(screen_height: f32) -> f32 {
    (screen_height - 2.0 * SHORTCUT_MODAL_OUTER_MARGIN - 2.0 * SHORTCUT_MODAL_FRAME_MARGIN)
        .max(160.0)
}

fn shortcut_modal_body_height(screen_height: f32, header_height: f32, footer_height: f32) -> f32 {
    (shortcut_modal_inner_height(screen_height) - header_height - footer_height).max(160.0)
}

struct ShortcutValidation {
    emergency_error: Option<String>,
    suppress_error: Option<String>,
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
        if let Some(error) = self.blocked_error.as_deref() {
            messages.push(error);
        }
        messages
    }

    fn can_save(&self, model: &Model) -> bool {
        self.emergency_error.is_none()
            && self.suppress_error.is_none()
            && self.blocked_ok
            && model.shortcut_capture.is_none()
            && model.emergency_capture.is_none()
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
    ShortcutValidation {
        emergency_error: model.draft.receiver.emergency_settings_error(),
        suppress_error: model.draft.receiver.edge_suppress_settings_error(),
        blocked_error,
        blocked_ok,
    }
}

fn restore_shortcut_fields(target: &mut ReceiverSettings, source: &ReceiverSettings) {
    target.blocked_shortcuts = source.blocked_shortcuts.clone();
    target.emergency_shortcut = source.emergency_shortcut.clone();
    target.edge_suppress_shortcut = source.edge_suppress_shortcut.clone();
    target.emergency_single_key = source.emergency_single_key;
    target.emergency_trigger_mode = source.emergency_trigger_mode.clone();
    target.emergency_tap_count = source.emergency_tap_count;
    target.emergency_hold_ms = source.emergency_hold_ms;
    target.emergency_double_tap_ms = source.emergency_double_tap_ms;
    target.emergency_allow_inactive = source.emergency_allow_inactive;
}

fn shortcut_footer_buttons_height(ui: &egui::Ui, width: f32) -> f32 {
    let text_width = |text: &str| {
        ui.painter()
            .layout_no_wrap(
                text.to_owned(),
                egui::FontId::new(BODY_SIZE, semibold_family()),
                ink(),
            )
            .size()
            .x
    };
    let reset = ControlWidth::Wide
        .resolve(width)
        .max(text_width(t(Key::SettingsShortcutsReset)));
    let save = ControlWidth::Wide
        .resolve(width)
        .max(text_width(t(Key::SettingsShortcutSave)));
    let cancel = ControlWidth::Regular
        .resolve(width)
        .max(text_width(t(Key::CommonCancel)) + 28.0);
    let mut rows = 1usize;
    let mut used = 0.0_f32;
    for width_value in [reset, save, cancel] {
        if used > 0.0 && used + 8.0 + width_value > width {
            rows += 1;
            used = width_value;
        } else {
            if used > 0.0 {
                used += 8.0;
            }
            used += width_value;
        }
    }
    rows as f32 * SHORTCUT_FOOTER_BUTTON_HEIGHT + (rows.saturating_sub(1) as f32) * 10.0
}

fn measure_shortcut_errors_height(
    painter: &egui::Painter,
    messages: &[&str],
    max_width: f32,
) -> f32 {
    let font = egui::FontId::proportional(SECONDARY_SIZE);
    let mut total = 0.0;
    for (index, message) in messages.iter().enumerate() {
        let galley = painter.layout((*message).to_owned(), font.clone(), error_tone(), max_width);
        total += galley.size().y;
        if index > 0 {
            total += 4.0;
        }
    }
    total
}

fn modal_choice(ui: &mut egui::Ui, selected: bool, text: &str) -> egui::Response {
    AgentApp::choice(ui, selected, text)
}

pub(crate) fn shortcut_settings_modal(
    ctx: &egui::Context,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    open: &mut bool,
    tab: &mut ShortcutSettingsTab,
    snapshot: &mut Option<ReceiverSettings>,
) {
    use crate::ui::theme::{reset_initial_focus, set_modal_focus_trap};
    if !*open {
        snapshot.take();
        close_capture(model);
        reset_initial_focus(ctx, "shortcut-settings-modal");
        return;
    }
    if model.view != View::Settings {
        *open = false;
        snapshot.take();
        close_capture(model);
        reset_initial_focus(ctx, "shortcut-settings-modal");
        return;
    }
    let available_width = (ctx.screen_rect().width() - 72.0).max(200.0);
    let tier = select_picker_tier(available_width, wayland_environment());
    let desired = if tier == PickerTier::DedicatedWindow {
        980.0
    } else {
        760.0
    };
    let width = modal_content_width(ctx, desired);
    let screen_height = ctx.screen_rect().height();
    let mut cancel = false;
    let mut save = false;
    let mut reset = false;
    let mut first_focus = None;
    let mut last_focus = None;
    let modal = egui::Modal::new(egui::Id::new("shortcut-settings-modal"))
        .backdrop_color(theme_scrim())
        .frame(modal_frame().inner_margin(egui::Margin::symmetric(16, 14)))
        .show(ctx, |ui| {
            ui.set_width(width);
            let header_top = ui.cursor().top();
            ui.label(type_text(
                TypeRole::ModalTitle,
                t(Key::SettingsShortcutsModalTitle),
            ));
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let emergency_tab = modal_choice(
                    ui,
                    *tab == ShortcutSettingsTab::Emergency,
                    t(Key::SettingsShortcutsTabEmergency),
                );
                first_focus = Some(emergency_tab.id);
                if emergency_tab.clicked() {
                    *tab = ShortcutSettingsTab::Emergency;
                    close_capture(model);
                }
                if modal_choice(
                    ui,
                    *tab == ShortcutSettingsTab::Suppress,
                    t(Key::SettingsShortcutsTabSuppress),
                )
                .clicked()
                {
                    *tab = ShortcutSettingsTab::Suppress;
                    close_capture(model);
                }
                if modal_choice(
                    ui,
                    *tab == ShortcutSettingsTab::Blocked,
                    t(Key::SettingsShortcutsTabBlocked),
                )
                .clicked()
                {
                    *tab = ShortcutSettingsTab::Blocked;
                    close_capture(model);
                }
            });
            ui.add_space(6.0);
            let header_height = ui.cursor().top() - header_top;
            let reserve_validation = shortcut_validation(model);
            let reserve_messages = reserve_validation.messages();
            let error_height =
                measure_shortcut_errors_height(ui.painter(), &reserve_messages, width)
                    + SHORTCUT_FOOTER_ERROR_CUSHION;
            let buttons_height = shortcut_footer_buttons_height(ui, width);
            let footer_height = error_height + 8.0 + buttons_height;
            let body_max_height =
                shortcut_modal_body_height(screen_height, header_height, footer_height);
            egui::ScrollArea::vertical()
                .id_salt("shortcut-modal-body")
                .max_height(body_max_height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.set_width((width - 4.0).max(200.0));
                    match *tab {
                        ShortcutSettingsTab::Emergency => shortcut_modal_tab_emergency(ui, model),
                        ShortcutSettingsTab::Suppress => shortcut_modal_tab_suppress(ui, model),
                        ShortcutSettingsTab::Blocked => shortcut_modal_tab_blocked(ui, model),
                    }
                });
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
            }
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if AgentApp::secondary_button_width_enabled(
                    ui,
                    t(Key::SettingsShortcutsReset),
                    ControlWidth::Wide,
                    true,
                )
                .clicked()
                {
                    reset = true;
                }
                let can_save = validation.can_save(model);
                if AgentApp::primary_button_width_enabled(
                    ui,
                    t(Key::SettingsShortcutSave),
                    ControlWidth::Wide,
                    can_save,
                )
                .clicked()
                {
                    save = true;
                }
                let cancel_button = AgentApp::secondary_button_width_enabled(
                    ui,
                    t(Key::CommonCancel),
                    ControlWidth::Regular,
                    true,
                );
                last_focus = Some(cancel_button.id);
                if cancel_button.clicked() {
                    cancel = true;
                }
            });
        });
    if let (Some(first), Some(last)) = (first_focus, last_focus) {
        set_modal_focus_trap(ctx, modal.response.layer_id, first, last);
    }
    let escape = ctx.input(|input| input.key_pressed(egui::Key::Escape));
    if escape && active_target(model).is_some() {
        close_capture(model);
    } else if modal.should_close() || escape {
        cancel = true;
    }
    if reset {
        close_capture(model);
        let defaults = ReceiverSettings::default();
        restore_shortcut_fields(&mut model.draft.receiver, &defaults);
        if let Ok(mut patch) = model.draft.receiver.emergency_patch() {
            patch.blocked_shortcuts = Some(Vec::new());
            let _ = actions.send(Action::UpdateSettings(patch));
        }
        snapshot.take();
        *open = false;
        reset_initial_focus(ctx, "shortcut-settings-modal");
        return;
    }
    if cancel {
        close_capture(model);
        if let Some(restore) = snapshot.take() {
            restore_shortcut_fields(&mut model.draft.receiver, &restore);
        }
        *open = false;
        reset_initial_focus(ctx, "shortcut-settings-modal");
    }
    if save && let Ok(mut patch) = model.draft.receiver.emergency_patch() {
        let blocked = model
            .draft
            .receiver
            .blocked_shortcuts
            .iter()
            .map(ShortcutRow::chord)
            .collect();
        patch.blocked_shortcuts = Some(blocked);
        close_capture(model);
        let _ = actions.send(Action::UpdateSettings(patch));
        snapshot.take();
        *open = false;
        reset_initial_focus(ctx, "shortcut-settings-modal");
    }
}

fn theme_scrim() -> egui::Color32 {
    scrim()
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn auxiliary_keyboard_covers_media_and_f13_to_f24() {
        let keys = auxiliary_keyboard();
        assert_eq!(keys.len(), 19);
        for key in keys {
            limina_input::shortcuts::parse_shortcut(key.name)
                .unwrap_or_else(|_| panic!("unparseable auxiliary key {}", key.name));
            assert!(
                !is_reserved_key(key.name),
                "{} should be selectable",
                key.name
            );
        }
        for required in ["mute", "volumedown", "volumeup", "playpause", "f13", "f24"] {
            assert!(keys.iter().any(|key| key.name == required), "{required}");
        }
    }

    #[test]
    fn adaptive_tier_selection_matches_window_budgets() {
        assert_eq!(
            select_picker_tier(1050.0, false),
            PickerTier::DedicatedWindow
        );
        assert_eq!(select_picker_tier(1050.0, true), PickerTier::ModalScroll);
        assert_eq!(select_picker_tier(700.0, false), PickerTier::ModalScroll);
        assert_eq!(select_picker_tier(559.0, false), PickerTier::ModularTabs);
        assert_eq!(select_picker_tier(559.0, true), PickerTier::ModularTabs);
        assert_eq!(select_picker_tier(560.0, false), PickerTier::ModalScroll);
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
                        let _ = edit_capture(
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
    fn child_editor_renders_full_keyboard_without_horizontal_overflow() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut model = Model::default();
        start_capture(&mut model, ShortcutTarget::Emergency);
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(960.0, 480.0),
                )),
                ..Default::default()
            },
            |ctx| shortcut_child_editor(ctx, &mut model),
        );
        crate::ui::assert_text_fits_horizontally(&output, "shortcut child 960x480");
        assert_eq!(
            select_picker_tier(928.0, false),
            PickerTier::DedicatedWindow,
            "child content width selects the full 104-key dedicated layout"
        );
        close_capture(&mut model);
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
                ..Default::default()
            };
            model
                .draft
                .receiver
                .blocked_shortcuts
                .push(ShortcutRow::from_chord("LCtrl+LAlt+Q"));
            let mut open = true;
            let mut current_tab = tab;
            let mut snapshot = None;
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
                        shortcut_settings_modal(
                            ctx,
                            &mut model,
                            &actions,
                            &mut open,
                            &mut current_tab,
                            &mut snapshot,
                        );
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
}

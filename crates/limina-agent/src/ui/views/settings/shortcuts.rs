use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{
    Action, Model, ReceiverSettings, ShortcutCapture, ShortcutRow, View, pretty_key,
    shortcut_row_errors_with_emergency,
};
use crate::ui::theme::*;
use crate::ui::{AgentApp, ShortcutSettingsTab};

fn shortcut_slot_button(ui: &mut egui::Ui, text: String, active: bool) -> egui::Response {
    let mut button = egui::Button::new(egui::RichText::new(text).size(SECONDARY_SIZE))
        .corner_radius(0)
        .min_size(egui::vec2(42.0, 30.0));
    if active {
        button = button
            .fill(accent_soft())
            .stroke(egui::Stroke::new(2.0_f32, accent()));
    }
    let response = ui.add(button);
    paint_focus_ring(ui, &response);
    response
}

fn chord_preview(keys: &[String]) -> String {
    if keys.is_empty() {
        "…".to_owned()
    } else {
        keys.iter()
            .map(|key| pretty_key(key))
            .collect::<Vec<_>>()
            .join(" + ")
    }
}

fn shortcut_key_name(key: egui::Key) -> Option<&'static str> {
    use egui::Key;
    Some(match key {
        Key::A => "a",
        Key::B => "b",
        Key::C => "c",
        Key::D => "d",
        Key::E => "e",
        Key::F => "f",
        Key::G => "g",
        Key::H => "h",
        Key::I => "i",
        Key::J => "j",
        Key::K => "k",
        Key::L => "l",
        Key::M => "m",
        Key::N => "n",
        Key::O => "o",
        Key::P => "p",
        Key::Q => "q",
        Key::R => "r",
        Key::S => "s",
        Key::T => "t",
        Key::U => "u",
        Key::V => "v",
        Key::W => "w",
        Key::X => "x",
        Key::Y => "y",
        Key::Z => "z",
        Key::Num0 => "0",
        Key::Num1 => "1",
        Key::Num2 => "2",
        Key::Num3 => "3",
        Key::Num4 => "4",
        Key::Num5 => "5",
        Key::Num6 => "6",
        Key::Num7 => "7",
        Key::Num8 => "8",
        Key::Num9 => "9",
        Key::F1 => "f1",
        Key::F2 => "f2",
        Key::F3 => "f3",
        Key::F4 => "f4",
        Key::F5 => "f5",
        Key::F6 => "f6",
        Key::F7 => "f7",
        Key::F8 => "f8",
        Key::F9 => "f9",
        Key::F10 => "f10",
        Key::F11 => "f11",
        Key::F12 => "f12",
        Key::F13 => "f13",
        Key::F14 => "f14",
        Key::F15 => "f15",
        Key::F16 => "f16",
        Key::F17 => "f17",
        Key::F18 => "f18",
        Key::F19 => "f19",
        Key::F20 => "f20",
        Key::F21 => "f21",
        Key::F22 => "f22",
        Key::F23 => "f23",
        Key::F24 => "f24",
        Key::Escape => "esc",
        Key::Tab => "tab",
        Key::Backspace => "backspace",
        Key::Enter => "enter",
        Key::Space => "space",
        Key::Insert => "insert",
        Key::Delete => "delete",
        Key::Home => "home",
        Key::End => "end",
        Key::PageUp => "pageup",
        Key::PageDown => "pagedown",
        Key::ArrowUp => "up",
        Key::ArrowDown => "down",
        Key::ArrowLeft => "left",
        Key::ArrowRight => "right",
        Key::Minus => "minus",
        Key::Equals => "equal",
        Key::Comma => "comma",
        Key::Period => "period",
        Key::Slash => "slash",
        Key::Backslash => "backslash",
        Key::Semicolon => "semicolon",
        Key::Quote => "apostrophe",
        Key::Backtick => "grave",
        Key::OpenBracket => "leftbrace",
        Key::CloseBracket => "rightbrace",
        _ => return None,
    })
}

fn modifier_slots(modifiers: egui::Modifiers) -> Vec<String> {
    let mut slots = Vec::new();
    if modifiers.ctrl {
        slots.push("Ctrl".to_owned());
    }
    if modifiers.shift {
        slots.push("Shift".to_owned());
    }
    if modifiers.alt {
        slots.push("Alt".to_owned());
    }
    if modifiers.mac_cmd {
        slots.push("Super".to_owned());
    }
    slots
}

fn modifier_family(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "lctrl" | "leftctrl" | "leftcontrol" | "rctrl" | "rightctrl"
        | "rightcontrol" => Some("ctrl"),
        "shift" | "lshift" | "leftshift" | "rshift" | "rightshift" => Some("shift"),
        "alt" | "option" | "lalt" | "leftalt" | "ralt" | "rightalt" => Some("alt"),
        "super" | "meta" | "win" | "command" | "cmd" | "lwin" | "lsuper" | "leftmeta"
        | "leftsuper" | "rsuper" | "rwin" | "rightmeta" | "rightsuper" => Some("super"),
        _ => None,
    }
}

fn modifier_transitions(previous: egui::Modifiers, current: egui::Modifiers) -> Vec<&'static str> {
    let mut names = Vec::new();
    if current.ctrl && !previous.ctrl {
        names.push("leftctrl");
    }
    if current.shift && !previous.shift {
        names.push("leftshift");
    }
    if current.alt && !previous.alt {
        names.push("leftalt");
    }
    if current.mac_cmd && !previous.mac_cmd {
        names.push("leftsuper");
    }
    names
}

fn capture_press(
    capture: &mut ShortcutCapture,
    key: egui::Key,
    physical_key: Option<egui::Key>,
    modifiers: egui::Modifiers,
) {
    let mut additions = modifier_slots(modifiers);
    let physical = physical_key.unwrap_or(key);
    if let Some(name) = shortcut_key_name(physical) {
        if !additions.iter().any(|slot| slot == name) {
            additions.push(name.to_owned());
        }
    }
    for name in additions {
        if let Some(family) = modifier_family(&name) {
            if capture
                .captured
                .iter()
                .any(|slot| modifier_family(slot) == Some(family))
            {
                continue;
            }
        }
        if !capture.captured.iter().any(|slot| slot == &name) {
            capture.captured.push(name);
        }
    }
}

fn newly_pressed_side_modifiers(previous: u8, current: u8) -> Vec<&'static str> {
    crate::platform::SHORTCUT_MODIFIER_NAMES
        .iter()
        .enumerate()
        .filter(|(index, _)| current & (1 << index) != 0 && previous & (1 << index) == 0)
        .map(|(_, name)| *name)
        .collect()
}

fn candidate_matches(name: &str, needle: &str) -> bool {
    if needle.is_empty()
        || name.to_ascii_lowercase().contains(needle)
        || pretty_key(name).to_ascii_lowercase().contains(needle)
    {
        return true;
    }
    let aliases = match name {
        "leftctrl" => "lctrl leftcontrol",
        "rctrl" => "rightctrl rightcontrol",
        "leftshift" => "lshift",
        "rshift" => "rightshift",
        "leftalt" => "lalt",
        "ralt" => "rightalt",
        "leftsuper" => "lwin lsuper super meta win command cmd",
        "rsuper" => "rwin rightmeta rightsuper",
        _ => return false,
    };
    aliases
        .split_whitespace()
        .any(|alias| alias.contains(needle))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CandidateGroup {
    Modifiers,
    Letters,
    Function,
    Navigation,
    Keypad,
    Media,
}

impl CandidateGroup {
    const ORDER: [Self; 6] = [
        Self::Modifiers,
        Self::Letters,
        Self::Function,
        Self::Navigation,
        Self::Keypad,
        Self::Media,
    ];

    fn of(name: &str) -> Self {
        if crate::platform::SHORTCUT_MODIFIER_NAMES.contains(&name) {
            return Self::Modifiers;
        }
        if name.starts_with('f')
            && name.len() > 1
            && name[1..].bytes().all(|byte| byte.is_ascii_digit())
        {
            return Self::Function;
        }
        if name.starts_with("kp") || name == "numlock" {
            return Self::Keypad;
        }
        if matches!(
            name,
            "mute"
                | "volumedown"
                | "volumeup"
                | "power"
                | "pause"
                | "menu"
                | "nextsong"
                | "playpause"
                | "prevsong"
                | "stopcd"
                | "scrolllock"
        ) {
            return Self::Media;
        }
        if matches!(
            name,
            "esc"
                | "backspace"
                | "tab"
                | "enter"
                | "space"
                | "capslock"
                | "printscreen"
                | "home"
                | "up"
                | "pageup"
                | "left"
                | "right"
                | "end"
                | "down"
                | "pagedown"
                | "insert"
                | "delete"
        ) {
            return Self::Navigation;
        }
        Self::Letters
    }

    fn label(self) -> Key {
        match self {
            Self::Modifiers => Key::SettingsShortcutGroupModifiers,
            Self::Letters => Key::SettingsShortcutGroupLetters,
            Self::Function => Key::SettingsShortcutGroupFunction,
            Self::Navigation => Key::SettingsShortcutGroupNavigation,
            Self::Keypad => Key::SettingsShortcutGroupKeypad,
            Self::Media => Key::SettingsShortcutGroupMedia,
        }
    }
}

fn shortcut_candidate_groups(filter: &str) -> Vec<(CandidateGroup, Vec<&'static str>)> {
    let candidates = shortcut_candidate_names(filter);
    CandidateGroup::ORDER
        .into_iter()
        .filter_map(|group| {
            let names: Vec<&'static str> = candidates
                .iter()
                .copied()
                .filter(|name| CandidateGroup::of(name) == group)
                .collect();
            (!names.is_empty()).then_some((group, names))
        })
        .collect()
}

fn shortcut_candidate_names(filter: &str) -> Vec<&'static str> {
    let needle = filter.trim().to_ascii_lowercase();
    let mut names = crate::platform::SHORTCUT_MODIFIER_NAMES.to_vec();
    names.extend_from_slice(limina_input::shortcuts::KEY_NAMES);
    names
        .into_iter()
        .filter(|name| candidate_matches(name, &needle))
        .collect()
}

fn record_precise_modifier(captured: &mut Vec<String>, name: &str) {
    if let Some(family) = modifier_family(name) {
        if let Some(existing) = captured
            .iter_mut()
            .find(|slot| modifier_family(slot) == Some(family))
        {
            *existing = name.to_owned();
            return;
        }
    }
    if !captured.iter().any(|slot| slot.eq_ignore_ascii_case(name)) {
        captured.push(name.to_owned());
    }
}

fn candidate_choice(captured: &[String], name: &str) -> Vec<String> {
    let mut choice = captured.to_vec();
    if modifier_family(name).is_some() {
        record_precise_modifier(&mut choice, name);
    } else if !choice.iter().any(|slot| slot.eq_ignore_ascii_case(name)) {
        choice.push(name.to_owned());
    }
    choice
}

fn consume_escape_presses(ui: &egui::Ui) -> bool {
    let pressed = ui.input(|input| input.key_pressed(egui::Key::Escape));
    if pressed {
        ui.input_mut(|input| {
            input.events.retain(|event| {
                !matches!(
                    event,
                    egui::Event::Key {
                        key: egui::Key::Escape,
                        pressed: true,
                        ..
                    }
                )
            });
        });
    }
    pressed
}

fn capture_widget(
    ui: &mut egui::Ui,
    capture: &mut ShortcutCapture,
    id_salt: &'static str,
) -> (Option<Vec<String>>, bool) {
    let modifiers_id = egui::Id::new((
        "shortcut-capture-modifiers",
        id_salt,
        capture.row,
        capture.slot,
    ));
    let side_modifiers_id = egui::Id::new((
        "shortcut-capture-side-modifiers",
        id_salt,
        capture.row,
        capture.slot,
    ));
    let filter_id = egui::Id::new((
        "shortcut-capture-filter",
        id_salt,
        capture.row,
        capture.slot,
    ));
    let filter_focus_id = egui::Id::new((
        "shortcut-capture-filter-focus",
        id_salt,
        capture.row,
        capture.slot,
    ));
    let mut chosen: Option<Vec<String>> = None;
    let mut finish = false;
    if consume_escape_presses(ui) {
        finish = true;
    }
    egui::Frame::new()
        .fill(accent_soft())
        .stroke(egui::Stroke::new(1.5_f32, accent()))
        .corner_radius(0)
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            let window_focused = ui
                .ctx()
                .input(|input| input.viewport().focused != Some(false));
            let filter_focused = ui.ctx().memory(|memory| memory.has_focus(filter_id))
                && ui
                    .ctx()
                    .data(|data| data.get_temp::<bool>(filter_focus_id).unwrap_or(false));
            let raw_side_mask = crate::platform::shortcut_modifier_mask(ui.ctx());
            let previous_side_mask = ui.ctx().data_mut(|data| {
                let previous = data
                    .get_temp::<u8>(side_modifiers_id)
                    .unwrap_or(raw_side_mask);
                data.insert_temp(side_modifiers_id, raw_side_mask);
                previous
            });
            if !finish {
                if !window_focused {
                    ui.label(secondary(t(Key::SettingsShortcutWindowInactive)));
                    capture.captured.clear();
                    let current = ui.input(|input| input.modifiers);
                    ui.ctx()
                        .data_mut(|data| data.insert_temp(modifiers_id, current));
                } else if filter_focused {
                    let current = ui.input(|input| input.modifiers);
                    ui.ctx()
                        .data_mut(|data| data.insert_temp(modifiers_id, current));
                } else {
                    let current = ui.input(|input| input.modifiers);
                    let previous = ui.ctx().data_mut(|data| {
                        let previous = data
                            .get_temp::<egui::Modifiers>(modifiers_id)
                            .unwrap_or(current);
                        data.insert_temp(modifiers_id, current);
                        previous
                    });
                    let events = ui.input(|input| {
                        input
                            .events
                            .iter()
                            .filter_map(|event| {
                                if let egui::Event::Key {
                                    key,
                                    physical_key,
                                    pressed,
                                    modifiers,
                                    ..
                                } = event
                                {
                                    Some((*key, *physical_key, *pressed, *modifiers))
                                } else {
                                    None
                                }
                            })
                            .collect::<Vec<_>>()
                    });
                    let mut had_key_event = false;
                    for (key, physical_key, pressed, modifiers) in events {
                        had_key_event = true;
                        if pressed {
                            if key == egui::Key::Escape {
                                finish = true;
                                break;
                            }
                            capture_press(capture, key, physical_key, modifiers);
                        } else if !capture.captured.is_empty() {
                            chosen = Some(capture.captured.clone());
                            finish = true;
                            break;
                        }
                    }
                    if !finish {
                        let new_side =
                            newly_pressed_side_modifiers(previous_side_mask, raw_side_mask);
                        for name in &new_side {
                            record_precise_modifier(&mut capture.captured, name);
                        }
                        if !had_key_event {
                            for name in modifier_transitions(previous, current) {
                                if let Some(family) = modifier_family(name) {
                                    if capture
                                        .captured
                                        .iter()
                                        .any(|slot| modifier_family(slot) == Some(family))
                                    {
                                        continue;
                                    }
                                }
                                if !capture.captured.iter().any(|slot| slot == name) {
                                    capture.captured.push(name.to_owned());
                                }
                            }
                        }
                        let was_active = previous.any() || previous_side_mask != 0;
                        let now_active = current.any() || raw_side_mask != 0;
                        if !capture.captured.is_empty()
                            && !now_active
                            && (was_active || !new_side.is_empty())
                        {
                            chosen = Some(capture.captured.clone());
                            finish = true;
                        }
                    }
                }
            }
            ui.horizontal_wrapped(|ui| {
                ui.label(secondary(t(Key::SettingsShortcutsListening)));
            });
            ui.horizontal_wrapped(|ui| {
                ui.label(secondary(t(Key::SettingsShortcutCaptured)));
                if capture.captured.is_empty() {
                    ui.label(semibold("…", BODY_SIZE));
                } else {
                    for name in &capture.captured {
                        egui::Frame::new()
                            .fill(card_bg())
                            .stroke(egui::Stroke::new(1.5_f32, accent()))
                            .corner_radius(0)
                            .inner_margin(egui::Margin::symmetric(7, 3))
                            .show(ui, |ui| {
                                ui.label(semibold(pretty_key(name), BODY_SIZE));
                            });
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.label(secondary(t(Key::SettingsShortcutsPreview)));
                ui.label(semibold(chord_preview(&capture.captured), BODY_SIZE));
            });
            let mut picked: Option<&'static str> = None;
            let candidate_header = egui::CollapsingHeader::new(semibold(
                t(Key::SettingsShortcutKeyList),
                SECONDARY_SIZE,
            ))
            .id_salt((
                "shortcut-candidate-panel",
                id_salt,
                capture.row,
                capture.slot,
            ))
            .default_open(false)
            .show(ui, |ui| {
                let filter_response = ui.add(
                    egui::TextEdit::singleline(&mut capture.filter)
                        .id(filter_id)
                        .hint_text(t(Key::SettingsShortcutFilter))
                        .desired_width(ui.available_width()),
                );
                let filter_focused = filter_response.has_focus();
                ui.ctx().data_mut(|data| {
                    data.insert_temp(filter_focus_id, filter_focused);
                });
                ui.add_space(4.0);
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                    let groups = shortcut_candidate_groups(&capture.filter);
                    if groups.is_empty() {
                        ui.label(secondary(t(Key::SettingsShortcutNoMatches)));
                    } else {
                        for (group_index, (group, names)) in groups.into_iter().enumerate() {
                            if group_index > 0 {
                                ui.add_space(6.0);
                            }
                            ui.label(semibold(t(group.label()), SECONDARY_SIZE));
                            ui.horizontal_wrapped(|ui| {
                                for name in names {
                                    let response = AgentApp::borderless_button_wrapped(
                                        ui,
                                        egui::RichText::new(pretty_key(name)).size(SECONDARY_SIZE),
                                        egui::vec2(46.0, 28.0),
                                    );
                                    paint_focus_ring(ui, &response);
                                    if response.clicked() {
                                        picked = Some(name);
                                    }
                                }
                            });
                        }
                    }
                });
            });
            if candidate_header.fully_closed() || candidate_header.body_response.is_none() {
                ui.ctx()
                    .data_mut(|data| data.insert_temp(filter_focus_id, false));
            }
            if let Some(name) = picked {
                chosen = Some(candidate_choice(&capture.captured, name));
                finish = true;
            }
            if AgentApp::borderless_button(
                ui,
                egui::RichText::new(t(Key::SettingsShortcutCancel)).size(SECONDARY_SIZE),
                egui::vec2(0.0, 28.0),
            )
            .clicked()
            {
                finish = true;
            }
        });
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_millis(50));
    if finish || chosen.is_some() {
        ui.ctx().data_mut(|data| {
            data.remove_temp::<egui::Modifiers>(modifiers_id);
            data.remove_temp::<u8>(side_modifiers_id);
            data.remove_temp::<bool>(filter_focus_id);
        });
    }
    (chosen, finish)
}

pub(super) fn capture_panel(ui: &mut egui::Ui, model: &mut Model) {
    if let Some(mut capture) = model.shortcut_capture.take() {
        if capture.row >= model.draft.receiver.blocked_shortcuts.len()
            || capture.slot
                >= model.draft.receiver.blocked_shortcuts[capture.row]
                    .slots
                    .len()
        {
            return;
        }
        let (chosen, finish) = capture_widget(ui, &mut capture, "blocked-shortcut");
        if let Some(keys) = chosen {
            if let Some(row) = model.draft.receiver.blocked_shortcuts.get_mut(capture.row) {
                row.apply_capture(capture.slot, &keys);
            }
        }
        if !finish {
            model.shortcut_capture = Some(capture);
        }
    }
}

fn apply_emergency_capture(model: &mut Model, slot: usize, keys: &[String]) {
    if slot < model.draft.receiver.emergency_shortcut.slots.len() {
        model
            .draft
            .receiver
            .emergency_shortcut
            .apply_capture(slot, keys);
    } else {
        model.draft.receiver.emergency_shortcut =
            crate::model::ShortcutRow::from_chord(&keys.join("+"));
    }
    model.draft.receiver.emergency_single_key =
        crate::model::shortcut_is_single_key(&model.draft.receiver.emergency_shortcut.chord());
}

pub(super) fn emergency_capture_panel(ui: &mut egui::Ui, model: &mut Model) -> bool {
    let Some(mut capture) = model.emergency_capture.take() else {
        return false;
    };
    let (chosen, finish) = capture_widget(ui, &mut capture, "emergency-shortcut");
    let mut changed = false;
    if let Some(keys) = chosen {
        apply_emergency_capture(model, capture.slot, &keys);
        changed = true;
    }
    if !finish {
        model.emergency_capture = Some(capture);
    }
    changed
}

fn apply_suppress_capture(model: &mut Model, slot: usize, keys: &[String]) {
    if slot < model.draft.receiver.edge_suppress_shortcut.slots.len() {
        model
            .draft
            .receiver
            .edge_suppress_shortcut
            .apply_capture(slot, keys);
    } else {
        model.draft.receiver.edge_suppress_shortcut =
            crate::model::ShortcutRow::from_chord(&keys.join("+"));
    }
}

fn suppress_capture_panel(ui: &mut egui::Ui, model: &mut Model) {
    if let Some(mut capture) = model.emergency_capture.take() {
        let (chosen, finish) = capture_widget(ui, &mut capture, "suppress-shortcut");
        if let Some(keys) = chosen {
            apply_suppress_capture(model, capture.slot, &keys);
        }
        if !finish {
            model.emergency_capture = Some(capture);
        }
    }
}

fn suppress_modal_tab(ui: &mut egui::Ui, model: &mut Model) {
    ui.label(label(t(Key::SettingsEdgeSuppressShortcut)));
    ui.add_space(4.0);
    ui.label(muted(
        t(Key::SettingsEdgeSuppressShortcutHint),
        SECONDARY_SIZE,
    ));
    ui.add_space(6.0);
    let mut start_slot: Option<usize> = None;
    let mut remove_slot: Option<usize> = None;
    let mut add_slot = false;
    let active_slot = model.emergency_capture.as_ref().map(|capture| capture.slot);
    let slot_count = model.draft.receiver.edge_suppress_shortcut.slots.len();
    ui.horizontal_wrapped(|ui| {
        ui.label(muted(t(Key::SettingsEmergencyShortcut), SECONDARY_SIZE));
        for (slot_index, slot) in model
            .draft
            .receiver
            .edge_suppress_shortcut
            .slots
            .iter()
            .enumerate()
        {
            if slot_index > 0 {
                ui.label(semibold("+", 12.0));
            }
            let text = if slot.trim().is_empty() {
                "…".to_owned()
            } else {
                pretty_key(slot)
            };
            if shortcut_slot_button(ui, text, active_slot == Some(slot_index)).clicked() {
                start_slot = Some(slot_index);
            }
            if slot_count > 1
                && AgentApp::borderless_button(
                    ui,
                    egui::RichText::new("×").size(SECONDARY_SIZE),
                    egui::vec2(20.0, 28.0),
                )
                .on_hover_text(t(Key::SettingsShortcutRemove))
                .clicked()
            {
                remove_slot = Some(slot_index);
            }
        }
        if AgentApp::borderless_button(
            ui,
            egui::RichText::new("+").size(14.0),
            egui::vec2(26.0, 28.0),
        )
        .on_hover_text(t(Key::SettingsEmergencyCapture))
        .clicked()
        {
            add_slot = true;
        }
    });
    if add_slot {
        let slots = &mut model.draft.receiver.edge_suppress_shortcut.slots;
        slots.push(String::new());
        start_slot = Some(slots.len() - 1);
    }
    if let Some(slot) = remove_slot {
        model
            .draft
            .receiver
            .edge_suppress_shortcut
            .remove_slot(slot);
        if let Some(capture) = model.emergency_capture.as_mut() {
            if capture.slot == slot {
                model.emergency_capture = None;
            } else if capture.slot > slot {
                capture.slot -= 1;
            }
        }
    }
    if let Some(slot) = start_slot {
        model.emergency_capture = Some(ShortcutCapture {
            row: 0,
            slot,
            filter: String::new(),
            captured: Vec::new(),
        });
        model.shortcut_capture = None;
    }
    if model.emergency_capture.is_some() {
        suppress_capture_panel(ui, model);
    }
    ui.add_space(6.0);
    ui.label(secondary(format!(
        "{}: {}",
        t(Key::SettingsShortcutsPreview),
        chord_preview(&model.draft.receiver.edge_suppress_shortcut.slots),
    )));
}

const SHORTCUT_MODAL_OUTER_MARGIN: f32 = 12.0;
const SHORTCUT_MODAL_FRAME_MARGIN: f32 = 14.0;
const SHORTCUT_FOOTER_ERROR_CUSHION: f32 = 24.0;
const SHORTCUT_FOOTER_BUTTON_HEIGHT: f32 = 40.0;

fn shortcut_modal_inner_height(screen_height: f32) -> f32 {
    (screen_height - 2.0 * SHORTCUT_MODAL_OUTER_MARGIN - 2.0 * SHORTCUT_MODAL_FRAME_MARGIN)
        .max(160.0)
}

fn shortcut_modal_body_height(screen_height: f32, header_height: f32, footer_height: f32) -> f32 {
    (shortcut_modal_inner_height(screen_height) - header_height - footer_height).max(160.0)
}

fn wrapped_row_count(widths: &[f32], max_width: f32, spacing: f32) -> usize {
    let mut rows = 1usize;
    let mut used = 0.0_f32;
    for width in widths {
        if used > 0.0 && used + spacing + width > max_width {
            rows += 1;
            used = *width;
        } else {
            if used > 0.0 {
                used += spacing;
            }
            used += *width;
        }
    }
    rows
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
    let reset = text_width(t(Key::SettingsShortcutsReset)).max(150.0);
    let save = text_width(t(Key::SettingsShortcutSave)).max(150.0);
    let cancel = (text_width(t(Key::CommonCancel)) + 28.0).max(48.0);
    let rows = wrapped_row_count(&[reset, save, cancel], width, 8.0);
    rows as f32 * SHORTCUT_FOOTER_BUTTON_HEIGHT + (rows.saturating_sub(1) as f32) * 10.0
}

pub(crate) fn shortcut_settings_modal(
    ctx: &egui::Context,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    open: &mut bool,
    tab: &mut ShortcutSettingsTab,
    snapshot: &mut Option<ReceiverSettings>,
) {
    if !*open {
        snapshot.take();
        reset_initial_focus(ctx, "shortcut-settings-modal");
        return;
    }
    if model.view != View::Settings {
        *open = false;
        snapshot.take();
        model.shortcut_capture = None;
        model.emergency_capture = None;
        reset_initial_focus(ctx, "shortcut-settings-modal");
        return;
    }
    let width = modal_content_width(ctx, 760.0);
    let screen_height = ctx.screen_rect().height();
    let mut cancel = false;
    let mut save = false;
    let mut reset = false;
    let mut first_focus = None;
    let mut last_focus = None;
    let modal = egui::Modal::new(egui::Id::new("shortcut-settings-modal"))
        .backdrop_color(shadow_tone())
        .frame(modal_frame().inner_margin(egui::Margin::symmetric(16, 14)))
        .show(ctx, |ui| {
            ui.set_width(width);
            let header_top = ui.cursor().top();
            ui.label(display(t(Key::SettingsShortcutsModalTitle), 24.0));
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let emergency_tab = AgentApp::choice(
                    ui,
                    *tab == ShortcutSettingsTab::Emergency,
                    t(Key::SettingsShortcutsTabEmergency),
                );
                first_focus = Some(emergency_tab.id);
                request_initial_focus(ctx, "shortcut-settings-modal", &emergency_tab);
                if emergency_tab.clicked() {
                    *tab = ShortcutSettingsTab::Emergency;
                    model.shortcut_capture = None;
                    model.emergency_capture = None;
                }
                if AgentApp::choice(
                    ui,
                    *tab == ShortcutSettingsTab::Suppress,
                    t(Key::SettingsShortcutsTabSuppress),
                )
                .clicked()
                {
                    *tab = ShortcutSettingsTab::Suppress;
                    model.shortcut_capture = None;
                    model.emergency_capture = None;
                }
                if AgentApp::choice(
                    ui,
                    *tab == ShortcutSettingsTab::Blocked,
                    t(Key::SettingsShortcutsTabBlocked),
                )
                .clicked()
                {
                    *tab = ShortcutSettingsTab::Blocked;
                    model.shortcut_capture = None;
                    model.emergency_capture = None;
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
                        ShortcutSettingsTab::Emergency => {
                            emergency_modal_tab(ui, model);
                        }
                        ShortcutSettingsTab::Suppress => {
                            suppress_modal_tab(ui, model);
                        }
                        ShortcutSettingsTab::Blocked => {
                            blocked_modal_tab(ui, model);
                        }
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
                if AgentApp::secondary_button(ui, t(Key::SettingsShortcutsReset), 150.0).clicked() {
                    reset = true;
                }
                let can_save = validation.can_save(model);
                if AgentApp::primary_button_enabled(
                    ui,
                    t(Key::SettingsShortcutSave),
                    150.0,
                    can_save,
                )
                .clicked()
                {
                    save = true;
                }
                let cancel_button = AgentApp::ghost_button(ui, t(Key::CommonCancel));
                last_focus = Some(cancel_button.id);
                if cancel_button.clicked() {
                    cancel = true;
                }
            });
        });
    if let (Some(first), Some(last)) = (first_focus, last_focus) {
        set_modal_focus_trap(ctx, modal.response.layer_id, first, last);
    }
    if modal.should_close() || ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        cancel = true;
    }
    if reset {
        let defaults = ReceiverSettings::default();
        restore_shortcut_fields(&mut model.draft.receiver, &defaults);
        model.shortcut_capture = None;
        model.emergency_capture = None;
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
        if let Some(restore) = snapshot.take() {
            restore_shortcut_fields(&mut model.draft.receiver, &restore);
        }
        model.shortcut_capture = None;
        model.emergency_capture = None;
        *open = false;
        reset_initial_focus(ctx, "shortcut-settings-modal");
    }
    if save {
        if let Ok(mut patch) = model.draft.receiver.emergency_patch() {
            let blocked = model
                .draft
                .receiver
                .blocked_shortcuts
                .iter()
                .map(ShortcutRow::chord)
                .collect();
            patch.blocked_shortcuts = Some(blocked);
            model.shortcut_capture = None;
            model.emergency_capture = None;
            let _ = actions.send(Action::UpdateSettings(patch));
            snapshot.take();
            *open = false;
            reset_initial_focus(ctx, "shortcut-settings-modal");
        }
    }
}

fn emergency_modal_tab(ui: &mut egui::Ui, model: &mut Model) {
    ui.label(label(t(Key::SettingsEmergencyFocus)));
    ui.add_space(6.0);
    let mut start_slot: Option<usize> = None;
    let mut remove_slot: Option<usize> = None;
    let mut add_slot = false;
    let active_slot = model.emergency_capture.as_ref().map(|capture| capture.slot);
    let slot_count = model.draft.receiver.emergency_shortcut.slots.len();
    ui.horizontal_wrapped(|ui| {
        ui.label(muted(t(Key::SettingsEmergencyShortcut), SECONDARY_SIZE));
        for (slot_index, slot) in model
            .draft
            .receiver
            .emergency_shortcut
            .slots
            .iter()
            .enumerate()
        {
            if slot_index > 0 {
                ui.label(semibold("+", 12.0));
            }
            let text = if slot.trim().is_empty() {
                "…".to_owned()
            } else {
                pretty_key(slot)
            };
            if shortcut_slot_button(ui, text, active_slot == Some(slot_index)).clicked() {
                start_slot = Some(slot_index);
            }
            if slot_count > 1
                && AgentApp::borderless_button(
                    ui,
                    egui::RichText::new("×").size(SECONDARY_SIZE),
                    egui::vec2(20.0, 28.0),
                )
                .on_hover_text(t(Key::SettingsShortcutRemove))
                .clicked()
            {
                remove_slot = Some(slot_index);
            }
        }
        if AgentApp::borderless_button(
            ui,
            egui::RichText::new("+").size(14.0),
            egui::vec2(26.0, 28.0),
        )
        .on_hover_text(t(Key::SettingsEmergencyCapture))
        .clicked()
        {
            add_slot = true;
        }
    });
    if add_slot {
        let slots = &mut model.draft.receiver.emergency_shortcut.slots;
        slots.push(String::new());
        start_slot = Some(slots.len() - 1);
    }
    if let Some(slot) = remove_slot {
        model.draft.receiver.emergency_shortcut.remove_slot(slot);
        if let Some(capture) = model.emergency_capture.as_mut() {
            if capture.slot == slot {
                model.emergency_capture = None;
            } else if capture.slot > slot {
                capture.slot -= 1;
            }
        }
    }
    if let Some(slot) = start_slot {
        model.emergency_capture = Some(ShortcutCapture {
            row: 0,
            slot,
            filter: String::new(),
            captured: Vec::new(),
        });
        model.shortcut_capture = None;
    }
    if model.emergency_capture.is_some() {
        emergency_capture_panel(ui, model);
    }
    model.draft.receiver.emergency_single_key =
        crate::model::shortcut_is_single_key(&model.draft.receiver.emergency_shortcut.chord());
    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(muted(t(Key::SettingsEmergencyTriggerMode), SECONDARY_SIZE));
        let mode_label = match model.draft.receiver.emergency_trigger_mode.as_str() {
            "hold" => t(Key::SettingsEmergencyModeHold),
            "multi_tap" => t(Key::SettingsEmergencyModeMultiTap),
            _ => t(Key::SettingsEmergencyModePress),
        };
        let mut selected = model.draft.receiver.emergency_trigger_mode.clone();
        ui.scope(|ui| {
            AgentApp::style_combo(ui);
            egui::ComboBox::from_id_salt("shortcut-emergency-trigger-mode")
                .selected_text(mode_label)
                .width(150.0)
                .show_ui(ui, |ui| {
                    AgentApp::style_combo(ui);
                    for (value, label) in [
                        ("press", t(Key::SettingsEmergencyModePress)),
                        ("hold", t(Key::SettingsEmergencyModeHold)),
                        ("multi_tap", t(Key::SettingsEmergencyModeMultiTap)),
                    ] {
                        ui.selectable_value(&mut selected, value.to_owned(), label);
                    }
                });
        });
        if selected != model.draft.receiver.emergency_trigger_mode {
            model.draft.receiver.emergency_trigger_mode = selected;
        }
    });
    ui.horizontal(|ui| {
        ui.label(muted(t(Key::SettingsEmergencyTapCount), SECONDARY_SIZE));
        ui.add(egui::DragValue::new(&mut model.draft.receiver.emergency_tap_count).range(2..=5));
    });
    ui.horizontal(|ui| {
        ui.label(muted(t(Key::SettingsEmergencyHoldMs), SECONDARY_SIZE));
        ui.add(
            egui::DragValue::new(&mut model.draft.receiver.emergency_hold_ms)
                .range(300..=3000)
                .speed(50.0)
                .suffix(" ms"),
        );
    });
    ui.horizontal(|ui| {
        ui.label(muted(t(Key::SettingsEmergencyDoubleTapMs), SECONDARY_SIZE));
        ui.add(
            egui::DragValue::new(&mut model.draft.receiver.emergency_double_tap_ms)
                .range(100..=1000)
                .speed(25.0)
                .suffix(" ms"),
        );
    });
    AgentApp::checkbox(
        ui,
        &mut model.draft.receiver.emergency_allow_inactive,
        t(Key::SettingsEmergencyAllowInactive),
    );
    ui.add_space(4.0);
    ui.label(secondary(format!(
        "{}: {} · {}",
        t(Key::SettingsShortcutsPreview),
        chord_preview(&model.draft.receiver.emergency_shortcut.slots),
        match model.draft.receiver.emergency_trigger_mode.as_str() {
            "hold" => t(Key::SettingsEmergencyModeHold),
            "multi_tap" => t(Key::SettingsEmergencyModeMultiTap),
            _ => t(Key::SettingsEmergencyModePress),
        }
    )));
}

fn blocked_modal_tab(ui: &mut egui::Ui, model: &mut Model) {
    ui.label(label(t(Key::SettingsBlockedShortcuts)));
    ui.add_space(6.0);
    if model.shortcut_capture.is_some() {
        capture_panel(ui, model);
        ui.add_space(6.0);
    }
    let emergency_chord = model.draft.receiver.emergency_shortcut.chord();
    let errors = shortcut_row_errors_with_emergency(
        &model.draft.receiver.blocked_shortcuts,
        Some(&emergency_chord),
    );
    let active = model
        .shortcut_capture
        .as_ref()
        .map(|capture| (capture.row, capture.slot));
    let mut start_capture: Option<(usize, usize)> = None;
    let mut remove_row: Option<usize> = None;
    let mut remove_slot: Option<(usize, usize)> = None;
    let mut add_row = false;
    for (row_index, row) in model
        .draft
        .receiver
        .blocked_shortcuts
        .iter_mut()
        .enumerate()
    {
        egui::Frame::new()
            .fill(canvas())
            .stroke(egui::Stroke::new(1.0_f32, muted_tone()))
            .corner_radius(0)
            .inner_margin(egui::Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(muted(format!("{}", row_index + 1), SECONDARY_SIZE));
                    for (slot_index, slot) in row.slots.iter().enumerate() {
                        if slot_index > 0 {
                            ui.label(semibold("+", 12.0));
                        }
                        let text = if slot.trim().is_empty() {
                            "…".to_owned()
                        } else {
                            pretty_key(slot)
                        };
                        if shortcut_slot_button(ui, text, active == Some((row_index, slot_index)))
                            .clicked()
                        {
                            start_capture = Some((row_index, slot_index));
                        }
                        if AgentApp::borderless_button(
                            ui,
                            egui::RichText::new("×").size(SECONDARY_SIZE),
                            egui::vec2(20.0, 28.0),
                        )
                        .on_hover_text(t(Key::SettingsShortcutRemove))
                        .clicked()
                        {
                            remove_slot = Some((row_index, slot_index));
                        }
                    }
                    if AgentApp::borderless_button(
                        ui,
                        egui::RichText::new("+").size(14.0),
                        egui::vec2(26.0, 28.0),
                    )
                    .on_hover_text(t(Key::SettingsShortcutCapture))
                    .clicked()
                    {
                        row.slots.push(String::new());
                        start_capture = Some((row_index, row.slots.len() - 1));
                    }
                    if AgentApp::borderless_button(
                        ui,
                        egui::RichText::new("×").size(13.0),
                        egui::vec2(26.0, 28.0),
                    )
                    .on_hover_text(t(Key::SettingsShortcutRemove))
                    .clicked()
                    {
                        remove_row = Some(row_index);
                    }
                });
                if let Some(error) = errors.get(row_index).and_then(|error| error.as_ref()) {
                    ui.label(
                        egui::RichText::new(error)
                            .size(SECONDARY_SIZE)
                            .color(error_tone()),
                    );
                }
            });
        ui.add_space(4.0);
    }
    if let Some((row_index, slot_index)) = remove_slot {
        if let Some(row) = model.draft.receiver.blocked_shortcuts.get_mut(row_index) {
            row.remove_slot(slot_index);
        }
        if let Some(capture) = model.shortcut_capture.as_mut() {
            if capture.row == row_index {
                if capture.slot == slot_index {
                    model.shortcut_capture = None;
                } else if capture.slot > slot_index {
                    capture.slot -= 1;
                }
            }
        }
    }
    if let Some(index) = remove_row {
        if index < model.draft.receiver.blocked_shortcuts.len() {
            model.draft.receiver.blocked_shortcuts.remove(index);
        }
        model.shortcut_capture = None;
    }
    if AgentApp::secondary_button(ui, t(Key::SettingsShortcutAdd), 150.0).clicked() {
        add_row = true;
    }
    if add_row {
        model
            .draft
            .receiver
            .blocked_shortcuts
            .push(ShortcutRow::default());
        start_capture = Some((model.draft.receiver.blocked_shortcuts.len() - 1, 0));
    }
    if let Some((row, slot)) = start_capture {
        model.shortcut_capture = Some(ShortcutCapture {
            row,
            slot,
            filter: String::new(),
            captured: Vec::new(),
        });
        model.emergency_capture = None;
    }
    ui.add_space(6.0);
    let preview = model
        .draft
        .receiver
        .blocked_shortcuts
        .iter()
        .map(|row| chord_preview(&row.slots))
        .collect::<Vec<_>>()
        .join(" · ");
    ui.label(secondary(format!(
        "{}: {}",
        t(Key::SettingsShortcutsPreview),
        if preview.is_empty() { "—" } else { &preview }
    )));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_modal_opens_with_initial_focus_and_clamped_width() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut model = Model {
            view: View::Settings,
            ..Default::default()
        };
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let mut open = true;
        let mut tab = ShortcutSettingsTab::Emergency;
        let mut snapshot = Some(model.draft.receiver.clone());
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(700.0, 640.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input.clone(), |ctx| {
            shortcut_settings_modal(
                ctx,
                &mut model,
                &actions,
                &mut open,
                &mut tab,
                &mut snapshot,
            );
        });
        let _ = ctx.run(input, |ctx| {
            shortcut_settings_modal(
                ctx,
                &mut model,
                &actions,
                &mut open,
                &mut tab,
                &mut snapshot,
            );
        });
        let focused = ctx.memory(|memory| memory.focused());
        assert!(focused.is_some(), "modal should focus its first control");
        let response = ctx
            .read_response(focused.expect("focused"))
            .expect("focused widget response");
        assert!(
            response.has_focus(),
            "initial focus must stick on the modal control"
        );
    }

    #[test]
    fn captured_keys_and_modifiers_become_chord_components() {
        assert_eq!(shortcut_key_name(egui::Key::A), Some("a"));
        assert_eq!(shortcut_key_name(egui::Key::Delete), Some("delete"));
        assert_eq!(shortcut_key_name(egui::Key::F12), Some("f12"));
        assert_eq!(shortcut_key_name(egui::Key::Copy), None);
        let modifiers = egui::Modifiers {
            ctrl: true,
            shift: true,
            alt: false,
            mac_cmd: false,
            command: false,
        };
        assert_eq!(modifier_slots(modifiers), vec!["Ctrl", "Shift"]);
        assert_eq!(pretty_key("leftbrace"), "[");
        assert_eq!(pretty_key("pageup"), "PageUp");
        assert_eq!(pretty_key("leftctrl"), "LCtrl");
        assert_eq!(pretty_key("rctrl"), "RCtrl");
        assert_eq!(pretty_key("leftshift"), "LShift");
        assert_eq!(pretty_key("rshift"), "RShift");
        assert_eq!(pretty_key("leftalt"), "LAlt");
        assert_eq!(pretty_key("ralt"), "RAlt");
        assert_eq!(pretty_key("leftsuper"), "Win");
        assert_eq!(pretty_key("rsuper"), "RWin");
    }

    #[test]
    fn pressed_keys_fill_multiple_slots_in_one_capture() {
        let modifiers = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };
        let mut capture = ShortcutCapture {
            row: 0,
            slot: 0,
            filter: String::new(),
            captured: Vec::new(),
        };
        capture_press(&mut capture, egui::Key::A, None, modifiers);
        capture_press(&mut capture, egui::Key::B, None, modifiers);
        capture_press(&mut capture, egui::Key::C, None, modifiers);
        assert_eq!(capture.captured, vec!["Ctrl", "a", "b", "c"]);
        let mut shifted = ShortcutCapture {
            row: 0,
            slot: 0,
            filter: String::new(),
            captured: Vec::new(),
        };
        capture_press(
            &mut shifted,
            egui::Key::Exclamationmark,
            Some(egui::Key::Num1),
            egui::Modifiers {
                shift: true,
                ..Default::default()
            },
        );
        assert_eq!(shifted.captured, vec!["Shift", "1"]);

        let mut modifier_only = ShortcutCapture {
            row: 0,
            slot: 0,
            filter: String::new(),
            captured: Vec::new(),
        };
        for name in modifier_transitions(egui::Modifiers::NONE, modifiers) {
            modifier_only.captured.push(name.to_owned());
        }
        assert_eq!(modifier_only.captured, vec!["leftctrl"]);
        capture_press(&mut modifier_only, egui::Key::A, None, modifiers);
        assert_eq!(modifier_only.captured, vec!["leftctrl", "a"]);
    }

    #[test]
    fn modifier_transitions_capture_standalone_modifiers() {
        let ctrl = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        let alt = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        let super_key = egui::Modifiers {
            mac_cmd: true,
            ..Default::default()
        };
        assert_eq!(
            modifier_transitions(egui::Modifiers::NONE, ctrl),
            vec!["leftctrl"]
        );
        assert_eq!(
            modifier_transitions(ctrl, egui::Modifiers::NONE),
            Vec::<&'static str>::new()
        );
        assert_eq!(
            modifier_transitions(egui::Modifiers::NONE, shift),
            vec!["leftshift"]
        );
        assert_eq!(
            modifier_transitions(egui::Modifiers::NONE, alt),
            vec!["leftalt"]
        );
        assert_eq!(
            modifier_transitions(egui::Modifiers::NONE, super_key),
            vec!["leftsuper"]
        );
    }

    #[test]
    fn winit_side_modifier_events_are_recorded_as_precise_modifiers() {
        use winit::event::ElementState;
        use winit::keyboard::{KeyCode, PhysicalKey};

        let cases = [
            (KeyCode::ShiftRight, "rshift"),
            (KeyCode::ControlLeft, "leftctrl"),
            (KeyCode::AltRight, "ralt"),
            (KeyCode::SuperLeft, "leftsuper"),
            (KeyCode::SuperRight, "rsuper"),
        ];
        for (key, expected) in cases {
            let ctx = egui::Context::default();
            AgentApp::install_style(&ctx);
            let mut model = Model::default();
            model.draft.receiver.blocked_shortcuts = vec![crate::model::ShortcutRow::default()];
            model.shortcut_capture = Some(ShortcutCapture {
                row: 0,
                slot: 0,
                filter: String::new(),
                captured: Vec::new(),
            });
            crate::platform::store_shortcut_modifier_mask(&ctx, 0);
            let render = |ctx: &egui::Context, model: &mut Model| {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(540.0, 560.0),
                    )),
                    ..Default::default()
                };
                let _ = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        capture_panel(ui, model);
                    });
                });
            };
            render(&ctx, &mut model);
            let pressed = crate::platform::update_shortcut_modifier_mask(
                0,
                PhysicalKey::Code(key),
                ElementState::Pressed,
            );
            crate::platform::store_shortcut_modifier_mask(&ctx, pressed);
            render(&ctx, &mut model);
            assert!(
                model.shortcut_capture.is_some(),
                "{expected} must stay active while held"
            );
            let released = crate::platform::update_shortcut_modifier_mask(
                pressed,
                PhysicalKey::Code(key),
                ElementState::Released,
            );
            crate::platform::store_shortcut_modifier_mask(&ctx, released);
            render(&ctx, &mut model);
            assert!(
                model.shortcut_capture.is_none(),
                "{expected} should finish on release"
            );
            assert_eq!(
                model.draft.receiver.blocked_shortcuts[0].slots[0], expected,
                "{key:?} must record its exact side"
            );
        }
    }

    #[test]
    fn modifier_only_capture_completes_on_release() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut model = Model::default();
        model.draft.receiver.blocked_shortcuts = vec![crate::model::ShortcutRow::default()];
        model.shortcut_capture = Some(ShortcutCapture {
            row: 0,
            slot: 0,
            filter: String::new(),
            captured: Vec::new(),
        });
        let render = |model: &mut Model, modifiers: egui::Modifiers| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(540.0, 560.0),
                )),
                modifiers,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    capture_panel(ui, model);
                });
            });
        };
        render(&mut model, egui::Modifiers::NONE);
        render(
            &mut model,
            egui::Modifiers {
                ctrl: true,
                ..Default::default()
            },
        );
        assert!(model.shortcut_capture.is_some());
        render(&mut model, egui::Modifiers::NONE);
        assert!(model.shortcut_capture.is_none());
        assert_eq!(
            model.draft.receiver.blocked_shortcuts[0].slots[0],
            "leftctrl"
        );
        assert_eq!(
            model.draft.receiver.blocked_shortcuts[0].chord(),
            "leftctrl"
        );
    }

    #[test]
    fn escape_cancels_active_capture_and_is_consumed() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut model = Model::default();
        model.draft.receiver.blocked_shortcuts = vec![crate::model::ShortcutRow::default()];
        model.shortcut_capture = Some(ShortcutCapture {
            row: 0,
            slot: 0,
            filter: String::new(),
            captured: Vec::new(),
        });
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(540.0, 560.0),
            )),
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                capture_panel(ui, &mut model);
            });
        });
        assert!(model.shortcut_capture.is_none());
        assert!(
            !ctx.input(|input| input.key_pressed(egui::Key::Escape)),
            "capture must consume Escape so the modal stays open"
        );
    }

    #[test]
    fn emergency_capture_edits_only_the_selected_slot() {
        let mut model = Model::default();
        model.draft.receiver.emergency_shortcut =
            crate::model::ShortcutRow::from_chord("Ctrl+Alt+F12");
        apply_emergency_capture(&mut model, 1, &["Shift".to_owned()]);
        assert_eq!(
            model.draft.receiver.emergency_shortcut.chord(),
            "Ctrl+Shift+F12"
        );
    }

    #[test]
    fn side_modifier_edges_require_a_new_down_transition() {
        let left_ctrl = 1 << 0;
        let right_ctrl = 1 << 1;
        assert_eq!(
            newly_pressed_side_modifiers(0, left_ctrl | right_ctrl),
            vec!["leftctrl", "rctrl"]
        );
        assert!(
            newly_pressed_side_modifiers(left_ctrl | right_ctrl, left_ctrl | right_ctrl).is_empty()
        );
        assert!(newly_pressed_side_modifiers(left_ctrl | right_ctrl, 0).is_empty());
    }

    #[test]
    fn precise_side_modifier_replaces_generic_family_slot() {
        let mut captured = vec!["Ctrl".to_owned(), "a".to_owned()];
        record_precise_modifier(&mut captured, "rctrl");
        assert_eq!(captured, vec!["rctrl".to_owned(), "a".to_owned()]);
        record_precise_modifier(&mut captured, "rshift");
        assert_eq!(
            captured,
            vec!["rctrl".to_owned(), "a".to_owned(), "rshift".to_owned()]
        );
    }

    #[test]
    fn candidate_choice_preserves_captured_modifiers_and_deduplicates_families() {
        assert_eq!(
            candidate_choice(&["Ctrl".to_owned()], "a"),
            vec!["Ctrl".to_owned(), "a".to_owned()]
        );
        assert_eq!(
            candidate_choice(&["Ctrl".to_owned()], "rctrl"),
            vec!["rctrl".to_owned()]
        );
        assert_eq!(
            candidate_choice(&["Ctrl".to_owned(), "a".to_owned()], "b"),
            vec!["Ctrl".to_owned(), "a".to_owned(), "b".to_owned()]
        );
    }

    #[test]
    fn filter_matches_raw_and_physical_key_names() {
        assert!(shortcut_candidate_names("f1").contains(&"f1"));
        assert!(shortcut_candidate_names("PageUp").contains(&"pageup"));
        assert!(shortcut_candidate_names("not-a-key").is_empty());
        assert!(shortcut_candidate_names("lctrl").contains(&"leftctrl"));
        assert!(shortcut_candidate_names("win").contains(&"leftsuper"));
        assert!(shortcut_candidate_names("rwin").contains(&"rsuper"));
    }

    #[test]
    fn grouped_candidates_preserve_every_key_and_category() {
        let flat = shortcut_candidate_names("");
        let groups = shortcut_candidate_groups("");
        let grouped: Vec<_> = groups
            .iter()
            .flat_map(|(_, names)| names.iter().copied())
            .collect();
        assert_eq!(grouped.len(), flat.len());
        for (group, names) in &groups {
            assert!(!names.is_empty());
            assert!(names.iter().all(|name| CandidateGroup::of(name) == *group));
        }
        assert!(
            groups
                .iter()
                .any(|(group, _)| *group == CandidateGroup::Function)
        );
        assert!(
            groups
                .iter()
                .any(|(group, _)| *group == CandidateGroup::Keypad)
        );
        assert!(
            groups
                .iter()
                .any(|(group, _)| *group == CandidateGroup::Media)
        );
        let filtered = shortcut_candidate_groups("rshift");
        assert_eq!(filtered.len(), 1);
        assert!(filtered[0].1.contains(&"rshift"));
    }

    fn collect_text_shapes(
        shape: &egui::Shape,
        clip: egui::Rect,
        out: &mut Vec<(String, egui::Rect, egui::Rect)>,
    ) {
        match shape {
            egui::Shape::Text(text) => {
                let rect = text.visual_bounding_rect();
                out.push((text.galley.text().to_owned(), rect, clip));
            }
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_text_shapes(shape, clip, out);
                }
            }
            _ => {}
        }
    }

    fn modal_text_shapes(output: &egui::FullOutput) -> Vec<(String, egui::Rect, egui::Rect)> {
        let mut out = Vec::new();
        for clipped in &output.shapes {
            collect_text_shapes(&clipped.shape, clipped.clip_rect, &mut out);
        }
        out
    }

    fn rect_within(outer: egui::Rect, inner: egui::Rect) -> bool {
        inner.min.x >= outer.min.x - 1.0
            && inner.min.y >= outer.min.y - 1.0
            && inner.max.x <= outer.max.x + 1.0
            && inner.max.y <= outer.max.y + 1.0
    }

    fn render_modal(
        ctx: &egui::Context,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
        open: &mut bool,
        tab: &mut ShortcutSettingsTab,
        snapshot: &mut Option<ReceiverSettings>,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(540.0, 560.0));
        render_modal_on_screen(ctx, model, actions, open, tab, snapshot, events, screen)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_modal_on_screen(
        ctx: &egui::Context,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
        open: &mut bool,
        tab: &mut ShortcutSettingsTab,
        snapshot: &mut Option<ReceiverSettings>,
        events: Vec<egui::Event>,
        screen: egui::Rect,
    ) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                shortcut_settings_modal(ctx, model, actions, open, tab, snapshot);
            },
        )
    }

    #[test]
    fn shortcut_modal_layout_helpers_fit_minimum_window() {
        let inner = shortcut_modal_inner_height(560.0);
        let body = shortcut_modal_body_height(560.0, 80.0, 130.0);
        assert!(body >= 160.0, "body was {body}");
        assert!(80.0 + body + 130.0 <= inner);
        assert_eq!(shortcut_modal_body_height(560.0, 400.0, 400.0), 160.0);
        assert_eq!(wrapped_row_count(&[150.0, 150.0, 60.0], 400.0, 8.0), 1);
        assert_eq!(wrapped_row_count(&[150.0, 150.0, 60.0], 300.0, 8.0), 2);
    }

    #[test]
    fn shortcut_filter_focus_does_not_record_typed_keys() {
        crate::i18n::set_lang(crate::i18n::Lang::En);
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let filter_id = egui::Id::new(("shortcut-capture-filter", "focus-test", 0, 0));
        let focus_id = egui::Id::new(("shortcut-capture-filter-focus", "focus-test", 0, 0));
        ctx.memory_mut(|memory| memory.request_focus(filter_id));
        ctx.data_mut(|data| data.insert_temp(focus_id, true));
        let mut capture = ShortcutCapture {
            row: 0,
            slot: 0,
            filter: String::new(),
            captured: Vec::new(),
        };
        let mut result = None;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(540.0, 560.0),
                )),
                events: vec![egui::Event::Key {
                    key: egui::Key::F5,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    result = Some(capture_widget(ui, &mut capture, "focus-test"));
                });
            },
        );
        let (chosen, finish) = result.expect("capture frame");
        assert!(chosen.is_none());
        assert!(!finish);
        assert!(
            capture.captured.is_empty(),
            "typing while the filter is focused must not record a shortcut: {:?}",
            capture.captured
        );
    }

    #[test]
    fn shortcut_modal_stays_fully_visible_at_minimum_window_and_scaled_dpi() {
        crate::i18n::set_lang(crate::i18n::Lang::En);
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(540.0, 560.0));
        for ppp in [1.0_f32, 1.25, 1.5] {
            ctx.set_pixels_per_point(ppp);
            for tab_value in [
                ShortcutSettingsTab::Emergency,
                ShortcutSettingsTab::Suppress,
                ShortcutSettingsTab::Blocked,
            ] {
                let mut model = Model {
                    view: View::Settings,
                    ..Default::default()
                };
                model.draft.receiver.emergency_shortcut = ShortcutRow::from_chord("a");
                model.emergency_capture = None;
                model.shortcut_capture = None;
                match tab_value {
                    ShortcutSettingsTab::Emergency => {
                        model.emergency_capture = Some(ShortcutCapture {
                            row: 0,
                            slot: 0,
                            filter: String::new(),
                            captured: Vec::new(),
                        });
                    }
                    ShortcutSettingsTab::Suppress => {
                        model.emergency_capture = Some(ShortcutCapture {
                            row: 0,
                            slot: 0,
                            filter: String::new(),
                            captured: Vec::new(),
                        });
                    }
                    ShortcutSettingsTab::Blocked => {
                        model.draft.receiver.blocked_shortcuts = vec![ShortcutRow::default()];
                        model.shortcut_capture = Some(ShortcutCapture {
                            row: 0,
                            slot: 0,
                            filter: String::new(),
                            captured: Vec::new(),
                        });
                    }
                }
                let mut open = true;
                let mut tab = tab_value;
                let mut snapshot = Some(model.draft.receiver.clone());
                let mut output = None;
                for _ in 0..2 {
                    output = Some(render_modal(
                        &ctx,
                        &mut model,
                        &actions,
                        &mut open,
                        &mut tab,
                        &mut snapshot,
                        Vec::new(),
                    ));
                }
                let output = output.expect("shortcut modal frame");
                let shapes = modal_text_shapes(&output);
                let expected = [
                    t(Key::SettingsShortcutsModalTitle).to_owned(),
                    t(Key::SettingsShortcutsReset).to_owned(),
                    t(Key::SettingsShortcutSave).to_owned(),
                    t(Key::CommonCancel).to_owned(),
                ];
                for expected_text in &expected {
                    let (_, rect, clip) = shapes
                        .iter()
                        .find(|(text, _, _)| text == expected_text)
                        .unwrap_or_else(|| {
                            panic!(
                                "{expected_text:?} missing at {tab_value:?}/{ppp}: {:?}",
                                shapes
                                    .iter()
                                    .map(|(text, _, _)| text.as_str())
                                    .collect::<Vec<_>>()
                            )
                        });
                    assert!(
                        rect_within(screen, *rect),
                        "{expected_text:?} offscreen at {tab_value:?}/{ppp}: {rect:?}"
                    );
                    assert!(
                        rect_within(*clip, *rect),
                        "{expected_text:?} clipped at {tab_value:?}/{ppp}: {rect:?} vs {clip:?}"
                    );
                }
                let error = model
                    .draft
                    .receiver
                    .emergency_settings_error()
                    .expect("invalid emergency shortcut error");
                let error_shape = shapes
                    .iter()
                    .find(|(text, _, _)| text == &error)
                    .expect("shortcut error must be visible");
                assert!(
                    rect_within(screen, error_shape.1),
                    "error offscreen: {:?}",
                    error_shape.1
                );
                assert!(
                    shapes
                        .iter()
                        .any(|(text, _, _)| text == t(Key::SettingsShortcutsModalTitle)),
                    "modal title must remain visible"
                );
                assert!(
                    shapes
                        .iter()
                        .any(|(text, _, _)| text == t(Key::SettingsShortcutKeyList)),
                    "collapsible key list toggle must be visible at {tab_value:?}/{ppp}: {:?}",
                    shapes
                        .iter()
                        .map(|(text, _, _)| text.as_str())
                        .collect::<Vec<_>>()
                );
                assert!(
                    !shapes
                        .iter()
                        .any(|(text, _, _)| text == t(Key::SettingsShortcutFilter)),
                    "candidate panel must start compact/collapsed"
                );
            }
        }
        ctx.set_pixels_per_point(1.0);
    }

    #[test]
    fn shift_escape_while_recording_exits_recording_without_closing_modal() {
        crate::i18n::set_lang(crate::i18n::Lang::En);
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let mut model = Model {
            view: View::Settings,
            ..Default::default()
        };
        model.draft.receiver.blocked_shortcuts = vec![ShortcutRow::default()];
        model.shortcut_capture = Some(ShortcutCapture {
            row: 0,
            slot: 0,
            filter: String::new(),
            captured: Vec::new(),
        });
        let mut open = true;
        let mut tab = ShortcutSettingsTab::Blocked;
        let mut snapshot = Some(model.draft.receiver.clone());
        let _ = render_modal(
            &ctx,
            &mut model,
            &actions,
            &mut open,
            &mut tab,
            &mut snapshot,
            Vec::new(),
        );
        let output = render_modal(
            &ctx,
            &mut model,
            &actions,
            &mut open,
            &mut tab,
            &mut snapshot,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    shift: true,
                    ..Default::default()
                },
            }],
        );
        assert!(model.shortcut_capture.is_none(), "recording should stop");
        assert!(open, "Shift+Esc must not close the shortcut modal");
        assert!(snapshot.is_some(), "unsaved snapshot must be kept");
        let shapes = modal_text_shapes(&output);
        assert!(
            shapes
                .iter()
                .any(|(text, _, _)| text == t(Key::SettingsShortcutsModalTitle)),
            "modal must stay rendered after Shift+Esc"
        );
    }

    #[test]
    fn opening_candidate_list_after_add_slot_does_not_freeze() {
        crate::i18n::set_lang(crate::i18n::Lang::En);
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let mut model = Model {
            view: View::Settings,
            ..Default::default()
        };
        let mut open = true;
        let mut tab = ShortcutSettingsTab::Emergency;
        let mut snapshot = Some(model.draft.receiver.clone());
        let _ = render_modal_frame(
            &ctx,
            &mut model,
            &actions,
            &mut open,
            &mut tab,
            &mut snapshot,
            Vec::new(),
        );
        let _ = render_modal_frame(
            &ctx,
            &mut model,
            &actions,
            &mut open,
            &mut tab,
            &mut snapshot,
            Vec::new(),
        );
        let plus_pos = stable_modal_center(
            &ctx,
            &mut model,
            &actions,
            &mut open,
            &mut tab,
            &mut snapshot,
            |shapes| {
                shapes
                    .iter()
                    .filter(|(text, _, _)| text == "+")
                    .map(|(_, rect, _)| rect.center())
                    .max_by(|a, b| a.x.total_cmp(&b.x))
            },
            "emergency shortcut add button",
        );
        click_modal_at(
            &ctx,
            &mut model,
            &actions,
            &mut open,
            &mut tab,
            &mut snapshot,
            plus_pos,
        );
        let _ = render_modal_frame(
            &ctx,
            &mut model,
            &actions,
            &mut open,
            &mut tab,
            &mut snapshot,
            Vec::new(),
        );
        assert!(
            model.emergency_capture.is_some(),
            "plus must start shortcut capture"
        );
        let list_pos = stable_modal_center(
            &ctx,
            &mut model,
            &actions,
            &mut open,
            &mut tab,
            &mut snapshot,
            |shapes| {
                shapes
                    .iter()
                    .find(|(text, _, _)| text == t(Key::SettingsShortcutKeyList))
                    .map(|(_, rect, _)| rect.center())
            },
            "shortcut key list toggle",
        );
        click_modal_at(
            &ctx,
            &mut model,
            &actions,
            &mut open,
            &mut tab,
            &mut snapshot,
            list_pos,
        );
        let mut output = None;
        for _ in 0..8 {
            output = Some(render_modal_frame(
                &ctx,
                &mut model,
                &actions,
                &mut open,
                &mut tab,
                &mut snapshot,
                Vec::new(),
            ));
        }
        let shapes = modal_text_shapes(&output.expect("key list frames"));
        assert!(
            shapes
                .iter()
                .any(|(text, _, _)| text == t(Key::SettingsShortcutFilter)),
            "key list should open and stay interactive"
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn stable_modal_center(
        ctx: &egui::Context,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
        open: &mut bool,
        tab: &mut ShortcutSettingsTab,
        snapshot: &mut Option<ReceiverSettings>,
        find: impl Fn(&[(String, egui::Rect, egui::Rect)]) -> Option<egui::Pos2>,
        label: &str,
    ) -> egui::Pos2 {
        let mut previous = None;
        for _ in 0..10 {
            let output = render_modal_frame(ctx, model, actions, open, tab, snapshot, Vec::new());
            let shapes = modal_text_shapes(&output);
            let center = find(&shapes).unwrap_or_else(|| panic!("{label} missing"));
            if previous == Some(center) {
                return center;
            }
            previous = Some(center);
        }
        panic!("{label} layout never stabilized");
    }

    #[allow(clippy::too_many_arguments)]
    fn render_modal_frame(
        ctx: &egui::Context,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
        open: &mut bool,
        tab: &mut ShortcutSettingsTab,
        snapshot: &mut Option<ReceiverSettings>,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 900.0));
        let output =
            render_modal_on_screen(ctx, model, actions, open, tab, snapshot, events, screen);
        enforce_modal_focus_trap(ctx);
        output
    }

    #[allow(clippy::too_many_arguments)]
    fn click_modal_at(
        ctx: &egui::Context,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
        open: &mut bool,
        tab: &mut ShortcutSettingsTab,
        snapshot: &mut Option<ReceiverSettings>,
        pos: egui::Pos2,
    ) {
        let modifiers = egui::Modifiers::default();
        let _ = render_modal_frame(
            ctx,
            model,
            actions,
            open,
            tab,
            snapshot,
            vec![egui::Event::PointerMoved(pos)],
        );
        let _ = render_modal_frame(
            ctx,
            model,
            actions,
            open,
            tab,
            snapshot,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers,
            }],
        );
        let _ = render_modal_frame(
            ctx,
            model,
            actions,
            open,
            tab,
            snapshot,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            }],
        );
    }

    #[test]
    fn cancel_rolls_back_only_shortcut_fields_and_keeps_other_draft_edits() {
        crate::i18n::set_lang(crate::i18n::Lang::En);
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let mut model = Model {
            view: View::Settings,
            ..Default::default()
        };
        let snapshot_receiver = model.draft.receiver.clone();
        let mut open = true;
        let mut tab = ShortcutSettingsTab::Emergency;
        let mut snapshot = Some(snapshot_receiver.clone());
        model.draft.receiver.emergency_shortcut = ShortcutRow::from_chord("Ctrl+Alt+F11");
        model.draft.receiver.blocked_shortcuts = vec![ShortcutRow::default()];
        model.draft.receiver.visual_cues = true;
        model.draft.receiver.conflict_mode = "blend".to_owned();
        model.draft.receiver.watchdog_timeout_ms = 4321;
        let _ = render_modal(
            &ctx,
            &mut model,
            &actions,
            &mut open,
            &mut tab,
            &mut snapshot,
            Vec::new(),
        );
        let _ = render_modal(
            &ctx,
            &mut model,
            &actions,
            &mut open,
            &mut tab,
            &mut snapshot,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(!open, "Cancel should close the modal");
        assert!(snapshot.is_none());
        assert_eq!(
            model.draft.receiver.emergency_shortcut,
            snapshot_receiver.emergency_shortcut
        );
        assert_eq!(
            model.draft.receiver.blocked_shortcuts,
            snapshot_receiver.blocked_shortcuts
        );
        assert!(model.draft.receiver.visual_cues);
        assert_eq!(model.draft.receiver.conflict_mode, "blend");
        assert_eq!(model.draft.receiver.watchdog_timeout_ms, 4321);
    }

    #[test]
    fn candidate_list_is_complete_and_side_specific() {
        let names = shortcut_candidate_names("");
        for index in 1..=24 {
            assert!(
                names.contains(&format!("f{index}").as_str()),
                "missing f{index}"
            );
        }
        for expected in [
            "space",
            "enter",
            "delete",
            "up",
            "down",
            "left",
            "right",
            "leftctrl",
            "rctrl",
            "leftshift",
            "rshift",
            "leftalt",
            "ralt",
            "leftsuper",
            "rsuper",
        ] {
            assert!(names.contains(&expected), "missing {expected}");
        }
        assert!(
            names.len() > 40,
            "candidate list must not be truncated to 40 entries"
        );
    }
}

use eframe::egui;
use limina_ipc::SettingsPatch;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, Lang, set_lang, t};
use crate::model::{Action, Model, ShortcutCapture, ShortcutRow, shortcut_row_errors};
use crate::settings::Settings;

use super::super::AgentApp;
use super::super::theme::*;

fn pretty_key(name: &str) -> String {
    match name.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "leftctrl" => "Ctrl".to_owned(),
        "rctrl" | "rightctrl" => "RCtrl".to_owned(),
        "shift" | "leftshift" => "Shift".to_owned(),
        "rshift" | "rightshift" => "RShift".to_owned(),
        "alt" | "leftalt" => "Alt".to_owned(),
        "ralt" | "rightalt" => "RAlt".to_owned(),
        "super" | "leftmeta" | "leftsuper" | "command" => "Super".to_owned(),
        "rsuper" | "rightmeta" | "rightsuper" => "RSuper".to_owned(),
        "leftbrace" => "[".to_owned(),
        "rightbrace" => "]".to_owned(),
        "backslash" => "\\".to_owned(),
        "semicolon" => ";".to_owned(),
        "apostrophe" => "'".to_owned(),
        "grave" | "backtick" => "`".to_owned(),
        "comma" => ",".to_owned(),
        "period" => ".".to_owned(),
        "slash" => "/".to_owned(),
        "minus" => "-".to_owned(),
        "equal" => "=".to_owned(),
        "space" => "Space".to_owned(),
        "esc" | "escape" => "Esc".to_owned(),
        "enter" | "return" => "Enter".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "tab" => "Tab".to_owned(),
        "delete" | "del" => "Delete".to_owned(),
        "insert" | "ins" => "Insert".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "pageup" | "pgup" => "PageUp".to_owned(),
        "pagedown" | "pgdn" => "PageDown".to_owned(),
        "up" => "Up".to_owned(),
        "down" => "Down".to_owned(),
        "left" => "Left".to_owned(),
        "right" => "Right".to_owned(),
        other if other.chars().count() == 1 => other.to_ascii_uppercase(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        }
    }
}

fn capability_label(value: limina_ipc::Support) -> &'static str {
    match value {
        limina_ipc::Support::Available => t(Key::CapabilitiesAvailable),
        limina_ipc::Support::Limited => t(Key::CapabilitiesLimited),
        limina_ipc::Support::Unsupported => t(Key::CapabilitiesUnsupported),
        limina_ipc::Support::Unverified => t(Key::CapabilitiesUnverified),
    }
}

fn capability_platform(value: limina_ipc::Platform) -> &'static str {
    match value {
        limina_ipc::Platform::Linux => t(Key::CapabilitiesLinux),
        limina_ipc::Platform::Windows => t(Key::CapabilitiesWindows),
        limina_ipc::Platform::MacOs => t(Key::CapabilitiesMacos),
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
        if !capture.captured.iter().any(|slot| slot == &name) {
            capture.captured.push(name);
        }
    }
}

fn shortcut_candidate_names(filter: &str) -> Vec<&'static str> {
    let needle = filter.trim().to_ascii_lowercase();
    let mut names = vec!["Ctrl", "Shift", "Alt", "Super"];
    names.extend_from_slice(limina_input::shortcuts::KEY_NAMES);
    names
        .into_iter()
        .filter(|name| {
            needle.is_empty()
                || name.to_ascii_lowercase().contains(&needle)
                || pretty_key(name).to_ascii_lowercase().contains(&needle)
        })
        .take(40)
        .collect()
}

impl AgentApp {
    pub(crate) fn settings_view(
        ui: &mut egui::Ui,
        model: &mut Model,
        settings: &mut Settings,
        actions: &UnboundedSender<Action>,
    ) {
        ui.add_space(20.0);
        ui.label(display(t(Key::SettingsTitle), 29.0));
        ui.add_space(6.0);
        ui.label(muted(t(Key::SettingsDescription), 13.0));
        ui.add_space(18.0);

        let mut changed = false;
        let mut autostart_error = None;
        egui::Frame::new()
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.5_f32, INK))
            .corner_radius(0)
            .inner_margin(egui::Margin::same(18))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(label(t(Key::SettingsStartup)));
                ui.add_space(6.0);
                if Self::checkbox(ui, &mut settings.autostart, t(Key::SettingsAutostart)).changed()
                {
                    if let Err(err) = settings.set_autostart(settings.autostart) {
                        autostart_error = Some(err.to_string());
                    }
                    changed = true;
                }
                ui.add_space(8.0);
                if Self::checkbox(ui, &mut settings.auto_resume, t(Key::SettingsAutoResume))
                    .changed()
                {
                    changed = true;
                }
                ui.add_space(12.0);
                ui.label(label(t(Key::SettingsLanguage)));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if Self::choice(ui, settings.lang() == Lang::Zh, "简体中文").clicked() {
                        settings.language = "zh".to_owned();
                        set_lang(Lang::Zh);
                        let _ = actions.send(Action::LanguageChanged);
                        changed = true;
                    }
                    if Self::choice(ui, settings.lang() == Lang::En, "English").clicked() {
                        settings.language = "en".to_owned();
                        set_lang(Lang::En);
                        let _ = actions.send(Action::LanguageChanged);
                        changed = true;
                    }
                });
                ui.add_space(12.0);
                ui.label(muted(t(Key::SettingsAutostartNote), 10.0));
                if let Some(error) = autostart_error.as_ref() {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(error).size(10.0).color(ERROR));
                }
            });
        if changed {
            settings.apply_language();
            let _ = settings.save();
        }
        ui.add_space(14.0);
        egui::Frame::new()
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.5_f32, INK))
            .corner_radius(0)
            .inner_margin(egui::Margin::same(18))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(label(t(Key::CapabilitiesTitle)));
                ui.add_space(4.0);
                ui.label(muted(t(Key::CapabilitiesDescription), 10.0));
                ui.add_space(8.0);
                for row in limina_ipc::capability_matrix() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(semibold(capability_platform(row.platform), 11.0));
                        ui.label(muted(
                            format!(
                                "{}: {} | {}: {} | {}: {}",
                                t(Key::CapabilitiesDesktop),
                                capability_label(row.ordinary_desktop),
                                t(Key::CapabilitiesLock),
                                capability_label(row.lock_screen),
                                t(Key::CapabilitiesUac),
                                capability_label(row.uac_secure_desktop)
                            ),
                            10.0,
                        ));
                        let supported = [
                            row.ordinary_desktop,
                            row.lock_screen,
                            row.uac_secure_desktop,
                        ]
                        .iter()
                        .any(|state| *state != limina_ipc::Support::Unsupported);
                        if supported && !row.hardware_verified {
                            ui.label(muted(
                                format!("({})", t(Key::CapabilitiesHardwarePending)),
                                9.0,
                            ));
                        }
                    });
                }
                ui.add_space(6.0);
                ui.label(muted(t(Key::CapabilitiesNote), 10.0));
            });
        ui.add_space(14.0);
        let online = model.link_error.is_none() && !model.status.role.is_empty();
        egui::Frame::new()
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.5_f32, INK))
            .corner_radius(0)
            .inner_margin(egui::Margin::same(18))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(label(t(Key::SettingsReceiver)));
                ui.add_space(6.0);
                ui.add_enabled_ui(online, |ui| {
                    let mut focus_lock = model.receiver.focus_lock;
                    if Self::checkbox(ui, &mut focus_lock, t(Key::SettingsFocusLock)).changed() {
                        model.receiver.focus_lock = focus_lock;
                        let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                            focus_lock: Some(focus_lock),
                            ..Default::default()
                        }));
                    }
                    ui.label(muted(t(Key::SettingsFocusLockHint), 10.0));
                    ui.add_space(10.0);
                    let mut remote_unlock = model.receiver.remote_unlock;
                    if Self::checkbox(ui, &mut remote_unlock, t(Key::SettingsRemoteUnlock))
                        .changed()
                    {
                        model.receiver.remote_unlock = remote_unlock;
                        let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                            remote_unlock: Some(remote_unlock),
                            ..Default::default()
                        }));
                    }
                    ui.label(muted(t(Key::SettingsRemoteUnlockHint), 10.0));
                    ui.add_space(10.0);
                    ui.label(label(t(Key::SettingsBlockedShortcuts)));
                    ui.add_space(2.0);
                    ui.label(muted(t(Key::SettingsShortcutRemoteOnly), 10.0));
                    ui.add_space(6.0);
                    let mut start_capture: Option<(usize, usize)> = None;
                    let mut remove_row: Option<usize> = None;
                    let errors = shortcut_row_errors(&model.receiver.blocked_shortcuts);
                    for (row_index, row) in model.receiver.blocked_shortcuts.iter_mut().enumerate()
                    {
                        egui::Frame::new()
                            .fill(CANVAS)
                            .stroke(egui::Stroke::new(1.0_f32, MUTED))
                            .corner_radius(0)
                            .inner_margin(egui::Margin::symmetric(8, 6))
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(muted(format!("{}", row_index + 1), 10.0));
                                    for (slot_index, slot) in row.slots.iter().enumerate() {
                                        let text = if slot.trim().is_empty() {
                                            "…".to_owned()
                                        } else {
                                            pretty_key(slot)
                                        };
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    egui::RichText::new(text).size(12.0),
                                                )
                                                .corner_radius(0)
                                                .min_size(egui::vec2(34.0, 28.0)),
                                            )
                                            .clicked()
                                        {
                                            start_capture = Some((row_index, slot_index));
                                        }
                                    }
                                    if ui
                                        .add(
                                            egui::Button::new(egui::RichText::new("+").size(14.0))
                                                .frame(false)
                                                .min_size(egui::vec2(24.0, 28.0)),
                                        )
                                        .on_hover_text(t(Key::SettingsShortcutCapture))
                                        .clicked()
                                    {
                                        row.slots.push(String::new());
                                        start_capture = Some((row_index, row.slots.len() - 1));
                                    }
                                    if ui
                                        .add(
                                            egui::Button::new(egui::RichText::new("×").size(13.0))
                                                .frame(false)
                                                .min_size(egui::vec2(24.0, 28.0)),
                                        )
                                        .on_hover_text(t(Key::SettingsShortcutRemove))
                                        .clicked()
                                    {
                                        remove_row = Some(row_index);
                                    }
                                });
                                if let Some(error) =
                                    errors.get(row_index).and_then(|error| error.as_ref())
                                {
                                    ui.label(egui::RichText::new(error).size(10.0).color(ERROR));
                                }
                            });
                        ui.add_space(4.0);
                    }
                    if let Some(index) = remove_row {
                        model.receiver.blocked_shortcuts.remove(index);
                        model.shortcut_capture = None;
                    }
                    if Self::secondary_button(ui, t(Key::SettingsShortcutAdd), 140.0).clicked() {
                        model
                            .receiver
                            .blocked_shortcuts
                            .push(ShortcutRow::default());
                        start_capture = Some((model.receiver.blocked_shortcuts.len() - 1, 0));
                    }
                    if let Some((row, slot)) = start_capture {
                        model.shortcut_capture = Some(ShortcutCapture {
                            row,
                            slot,
                            filter: String::new(),
                            captured: Vec::new(),
                        });
                    }
                    if let Some(mut capture) = model.shortcut_capture.take() {
                        let mut chosen: Option<Vec<String>> = None;
                        let mut finish = false;
                        if capture.row >= model.receiver.blocked_shortcuts.len()
                            || capture.slot
                                >= model.receiver.blocked_shortcuts[capture.row].slots.len()
                        {
                            finish = true;
                        } else {
                            egui::Frame::new()
                                .fill(egui::Color32::from_rgb(251, 244, 245))
                                .stroke(egui::Stroke::new(1.5_f32, ACCENT))
                                .corner_radius(0)
                                .inner_margin(egui::Margin::same(10))
                                .show(ui, |ui| {
                                    ui.label(semibold(t(Key::SettingsShortcutCapture), 12.0));
                                    ui.add_space(4.0);
                                    let filter_response = ui.add(
                                        egui::TextEdit::singleline(&mut capture.filter)
                                            .hint_text(t(Key::SettingsShortcutFilter))
                                            .desired_width(f32::INFINITY),
                                    );
                                    if !filter_response.has_focus() {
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
                                                        Some((
                                                            *key,
                                                            *physical_key,
                                                            *pressed,
                                                            *modifiers,
                                                        ))
                                                    } else {
                                                        None
                                                    }
                                                })
                                                .collect::<Vec<_>>()
                                        });
                                        for (key, physical_key, pressed, modifiers) in events {
                                            if pressed {
                                                if key == egui::Key::Escape {
                                                    finish = true;
                                                    break;
                                                }
                                                capture_press(
                                                    &mut capture,
                                                    key,
                                                    physical_key,
                                                    modifiers,
                                                );
                                            } else if !capture.captured.is_empty() {
                                                chosen = Some(capture.captured.clone());
                                                finish = true;
                                                break;
                                            }
                                        }
                                    }
                                    if !capture.captured.is_empty() {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(muted(t(Key::SettingsShortcutCaptured), 10.0));
                                            for name in &capture.captured {
                                                ui.label(semibold(pretty_key(name), 12.0));
                                            }
                                        });
                                        ui.add_space(4.0);
                                    }
                                    ui.label(muted(t(Key::SettingsShortcutPhysical), 9.5));
                                    ui.add_space(6.0);
                                    egui::ScrollArea::vertical()
                                        .max_height(128.0)
                                        .show(ui, |ui| {
                                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                                            ui.horizontal_wrapped(|ui| {
                                                for name in
                                                    shortcut_candidate_names(&capture.filter)
                                                {
                                                    if ui
                                                        .add(
                                                            egui::Button::new(
                                                                egui::RichText::new(pretty_key(
                                                                    name,
                                                                ))
                                                                .size(11.0),
                                                            )
                                                            .frame(false)
                                                            .min_size(egui::vec2(42.0, 24.0)),
                                                        )
                                                        .clicked()
                                                    {
                                                        chosen = Some(vec![name.to_owned()]);
                                                        finish = true;
                                                    }
                                                }
                                            });
                                        });
                                    if Self::ghost_button(ui, t(Key::SettingsShortcutCancel))
                                        .clicked()
                                    {
                                        finish = true;
                                    }
                                });
                        }
                        if let Some(keys) = chosen {
                            if let Some(row) = model.receiver.blocked_shortcuts.get_mut(capture.row)
                            {
                                row.apply_capture(capture.slot, &keys);
                            }
                        }
                        if !finish {
                            model.shortcut_capture = Some(capture);
                        }
                    }
                    let errors = shortcut_row_errors(&model.receiver.blocked_shortcuts);
                    let valid = errors.iter().all(Option::is_none);
                    if !valid {
                        ui.add_space(4.0);
                        ui.label(muted(t(Key::SettingsShortcutFixBeforeSave), 10.0));
                    }
                    ui.add_space(6.0);
                    if Self::primary_button_enabled(
                        ui,
                        t(Key::SettingsShortcutSave),
                        150.0,
                        online && valid && model.shortcut_capture.is_none(),
                    )
                    .clicked()
                    {
                        let shortcuts = model
                            .receiver
                            .blocked_shortcuts
                            .iter()
                            .map(ShortcutRow::chord)
                            .collect();
                        model.shortcut_capture = None;
                        let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                            blocked_shortcuts: Some(shortcuts),
                            ..Default::default()
                        }));
                    }
                    ui.add_space(6.0);
                    ui.label(muted(t(Key::SettingsBlockedShortcutsHint), 10.0));
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.label(muted(t(Key::SettingsCornerDeadzone), 11.0));
                        let mut deadzone = model.receiver.corner_deadzone_px;
                        if ui
                            .add(
                                egui::DragValue::new(&mut deadzone)
                                    .range(0..=512)
                                    .suffix(" px"),
                            )
                            .changed()
                        {
                            model.receiver.corner_deadzone_px = deadzone;
                            let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                                corner_deadzone_px: Some(deadzone),
                                ..Default::default()
                            }));
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label(muted(t(Key::SettingsEdgeDwell), 11.0));
                        let mut dwell = model.receiver.edge_dwell_ms;
                        if ui
                            .add(
                                egui::DragValue::new(&mut dwell)
                                    .range(0..=5000)
                                    .suffix(" ms"),
                            )
                            .changed()
                        {
                            model.receiver.edge_dwell_ms = dwell;
                            let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                                edge_dwell_ms: Some(dwell),
                                ..Default::default()
                            }));
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label(muted(t(Key::SettingsPointerScale), 11.0));
                        let mut milli = model.receiver.pointer_scale_milli;
                        if ui
                            .add(
                                egui::DragValue::new(&mut milli)
                                    .range(100..=4000)
                                    .speed(10.0)
                                    .custom_formatter(|value, _| format!("{:.2}×", value / 1000.0))
                                    .custom_parser(|text| {
                                        text.trim_end_matches('×')
                                            .trim()
                                            .parse::<f64>()
                                            .ok()
                                            .map(|value| value * 1000.0)
                                    }),
                            )
                            .changed()
                        {
                            model.receiver.pointer_scale_milli = milli;
                            let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                                pointer_scale_milli: Some(milli),
                                ..Default::default()
                            }));
                        }
                    });
                });
                if !online {
                    ui.add_space(6.0);
                    ui.label(muted(t(Key::SettingsReceiverOffline), 10.0));
                }
                if let Some(error) = model.error.as_ref() {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(error).size(10.0).color(ERROR));
                }
            });
        if model.status.capture != "on" {
            ui.add_space(10.0);
            ui.label(muted(t(Key::SettingsSuspendedNote), 11.0));
        }
        if let Some(notice) = model.notice.as_ref() {
            ui.add_space(8.0);
            ui.label(muted(notice, 11.0));
        }
        ui.add_space(10.0);
        ui.label(muted(
            i18n::format(Key::SettingsVersion, &[("version", VERSION)]),
            10.0,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }

    #[test]
    fn filter_matches_raw_and_physical_key_names() {
        assert!(shortcut_candidate_names("f1").contains(&"f1"));
        assert!(shortcut_candidate_names("PageUp").contains(&"pageup"));
        assert!(shortcut_candidate_names("not-a-key").is_empty());
    }
}

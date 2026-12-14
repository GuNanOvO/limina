use eframe::egui;

use crate::i18n::{Key, t};
use crate::model::{Model, ShortcutCapture};
use crate::ui::AgentApp;
use crate::ui::theme::*;

pub(super) fn pretty_key(name: &str) -> String {
    match name.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" => "Ctrl".to_owned(),
        "lctrl" | "leftctrl" | "leftcontrol" => "LCtrl".to_owned(),
        "rctrl" | "rightctrl" | "rightcontrol" => "RCtrl".to_owned(),
        "shift" => "Shift".to_owned(),
        "lshift" | "leftshift" => "LShift".to_owned(),
        "rshift" | "rightshift" => "RShift".to_owned(),
        "alt" | "option" => "Alt".to_owned(),
        "lalt" | "leftalt" => "LAlt".to_owned(),
        "ralt" | "rightalt" => "RAlt".to_owned(),
        "super" | "meta" | "leftmeta" | "leftsuper" | "command" | "cmd" | "win" | "lsuper"
        | "lwin" => "Win".to_owned(),
        "rsuper" | "rightmeta" | "rightsuper" | "rwin" => "RWin".to_owned(),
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

const SIDE_MODIFIER_NAMES: [&str; 8] = [
    "leftctrl",
    "rctrl",
    "leftshift",
    "rshift",
    "leftalt",
    "ralt",
    "leftsuper",
    "rsuper",
];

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

fn shortcut_candidate_names(filter: &str) -> Vec<&'static str> {
    let needle = filter.trim().to_ascii_lowercase();
    let mut names = SIDE_MODIFIER_NAMES.to_vec();
    names.extend_from_slice(limina_input::shortcuts::KEY_NAMES);
    names
        .into_iter()
        .filter(|name| candidate_matches(name, &needle))
        .collect()
}

pub(super) fn capture_panel(ui: &mut egui::Ui, model: &mut Model) {
    if let Some(mut capture) = model.shortcut_capture.take() {
        let modifiers_id = egui::Id::new(("shortcut-capture-modifiers", capture.row, capture.slot));
        let mut chosen: Option<Vec<String>> = None;
        let mut finish = false;
        if capture.row >= model.receiver.blocked_shortcuts.len()
            || capture.slot >= model.receiver.blocked_shortcuts[capture.row].slots.len()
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
                    if filter_response.has_focus() {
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
                                capture_press(&mut capture, key, physical_key, modifiers);
                            } else if !capture.captured.is_empty() {
                                chosen = Some(capture.captured.clone());
                                finish = true;
                                break;
                            }
                        }
                        if !finish && !had_key_event {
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
                            if !capture.captured.is_empty() && previous.any() && current.is_none() {
                                chosen = Some(capture.captured.clone());
                                finish = true;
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
                            let candidates = shortcut_candidate_names(&capture.filter);
                            if candidates.is_empty() {
                                ui.label(muted(t(Key::SettingsShortcutNoMatches), 11.0));
                            } else {
                                ui.horizontal_wrapped(|ui| {
                                    for name in candidates {
                                        if AgentApp::borderless_button(
                                            ui,
                                            egui::RichText::new(pretty_key(name)).size(11.0),
                                            egui::vec2(42.0, 24.0),
                                        )
                                        .clicked()
                                        {
                                            chosen = Some(vec![name.to_owned()]);
                                            finish = true;
                                        }
                                    }
                                });
                            }
                        });
                    if AgentApp::ghost_button(ui, t(Key::SettingsShortcutCancel)).clicked() {
                        finish = true;
                    }
                });
        }
        let mut applied = false;
        if let Some(keys) = chosen {
            if let Some(row) = model.receiver.blocked_shortcuts.get_mut(capture.row) {
                row.apply_capture(capture.slot, &keys);
            }
            applied = true;
        }
        if finish || applied {
            ui.ctx().data_mut(|data| {
                data.remove_temp::<egui::Modifiers>(modifiers_id);
            });
        }
        if !finish {
            model.shortcut_capture = Some(capture);
        }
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
    fn modifier_only_capture_completes_on_release() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut model = Model::default();
        model.receiver.blocked_shortcuts = vec![crate::model::ShortcutRow::default()];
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
        assert_eq!(model.receiver.blocked_shortcuts[0].slots[0], "leftctrl");
        assert_eq!(model.receiver.blocked_shortcuts[0].chord(), "leftctrl");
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

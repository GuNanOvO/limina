use eframe::egui;
use limina_ipc::SettingsPatch;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{Action, Model, ShortcutCapture, ShortcutRow, shortcut_row_errors};
use crate::ui::AgentApp;
use crate::ui::theme::*;

use super::shortcuts::{capture_panel, pretty_key};

pub(super) fn section(
    ui: &mut egui::Ui,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    online: bool,
) {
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
                if AgentApp::checkbox(ui, &mut focus_lock, t(Key::SettingsFocusLock)).changed() {
                    model.receiver.focus_lock = focus_lock;
                    let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                        focus_lock: Some(focus_lock),
                        ..Default::default()
                    }));
                }
                ui.label(muted(t(Key::SettingsFocusLockHint), 10.0));
                ui.add_space(10.0);
                let mut remote_unlock = model.receiver.remote_unlock;
                if AgentApp::checkbox(ui, &mut remote_unlock, t(Key::SettingsRemoteUnlock))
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
                let mut remove_slot: Option<(usize, usize)> = None;
                let errors = shortcut_row_errors(&model.receiver.blocked_shortcuts);
                for (row_index, row) in model.receiver.blocked_shortcuts.iter_mut().enumerate() {
                    egui::Frame::new()
                        .fill(CANVAS)
                        .stroke(egui::Stroke::new(1.0_f32, MUTED))
                        .corner_radius(0)
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(muted(format!("{}", row_index + 1), 10.0));
                                for (slot_index, slot) in row.slots.iter().enumerate() {
                                    if slot_index > 0 {
                                        ui.label(semibold("+", 12.0));
                                    }
                                    let text = if slot.trim().is_empty() {
                                        "…".to_owned()
                                    } else {
                                        pretty_key(slot)
                                    };
                                    if ui
                                        .add(
                                            egui::Button::new(egui::RichText::new(text).size(12.0))
                                                .corner_radius(0)
                                                .min_size(egui::vec2(34.0, 28.0)),
                                        )
                                        .clicked()
                                    {
                                        start_capture = Some((row_index, slot_index));
                                    }
                                    if AgentApp::borderless_button(
                                        ui,
                                        egui::RichText::new("×").size(11.0),
                                        egui::vec2(18.0, 28.0),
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
                                    egui::vec2(24.0, 28.0),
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
                                    egui::vec2(24.0, 28.0),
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
                if let Some((row_index, slot_index)) = remove_slot {
                    if let Some(row) = model.receiver.blocked_shortcuts.get_mut(row_index) {
                        row.remove_slot(slot_index);
                    }
                    let mut clear_capture = false;
                    if let Some(capture) = model.shortcut_capture.as_mut() {
                        if capture.row == row_index {
                            if capture.slot == slot_index {
                                clear_capture = true;
                            } else if capture.slot > slot_index {
                                capture.slot -= 1;
                            }
                        }
                    }
                    if clear_capture {
                        model.shortcut_capture = None;
                    }
                }
                if let Some(index) = remove_row {
                    model.receiver.blocked_shortcuts.remove(index);
                    model.shortcut_capture = None;
                }
                if AgentApp::secondary_button(ui, t(Key::SettingsShortcutAdd), 140.0).clicked() {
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
                capture_panel(ui, model);
                let errors = shortcut_row_errors(&model.receiver.blocked_shortcuts);
                let valid = errors.iter().all(Option::is_none);
                if !valid {
                    ui.add_space(4.0);
                    ui.label(muted(t(Key::SettingsShortcutFixBeforeSave), 10.0));
                }
                ui.add_space(6.0);
                if AgentApp::primary_button_enabled(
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
}

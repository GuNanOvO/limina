use limina_ipc::SettingsPatch;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{Action, ControlBackend, Model, ReceiverSettings, pretty_key};
use crate::ui::AgentApp;
use crate::ui::theme::*;

fn send_conflict_watchdog_patch(model: &Model, actions: &UnboundedSender<Action>) {
    if let Ok(patch) = model.draft.receiver.conflict_watchdog_patch() {
        let _ = actions.send(Action::UpdateSettings(patch));
    }
}

/// Remote unlock is available on Linux and (via the installed service's
/// privileged helper) on Windows.
pub(super) fn remote_unlock_visible(_windows: bool) -> bool {
    true
}

pub(super) fn admin_windows_visible(windows: bool) -> bool {
    windows
}

/// Windows portable mode has no LocalSystem service to launch the privileged
/// input mode, so do not present those controls as functional.
pub(super) fn privileged_controls_available(windows: bool, service_backed: bool) -> bool {
    !windows || service_backed
}

pub(super) fn conflict_and_watchdog_section(
    ui: &mut egui::Ui,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    online: bool,
) {
    egui::Frame::new()
        .fill(card_bg())
        .stroke(egui::Stroke::new(1.0_f32, divider()))
        .corner_radius(0)
        .inner_margin(egui::Margin::same(18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(label(t(Key::SettingsInputPolicy)));
            ui.add_space(6.0);
            ui.add_enabled_ui(online, |ui| {
                ui.label(muted(t(Key::SettingsConflictHint), SECONDARY_SIZE));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(muted(t(Key::SettingsConflictMode), SECONDARY_SIZE));
                    let mode_label = if model.draft.receiver.conflict_mode == "blend" {
                        t(Key::SettingsConflictBlend)
                    } else {
                        t(Key::SettingsConflictExclusive)
                    };
                    let mut selected = model.draft.receiver.conflict_mode.clone();
                    ui.scope(|ui| {
                        AgentApp::style_combo(ui);
                        egui::ComboBox::from_id_salt("conflict-mode")
                            .selected_text(mode_label)
                            .width(150.0)
                            .show_ui(ui, |ui| {
                                AgentApp::style_combo(ui);
                                for (value, label) in [
                                    ("exclusive", t(Key::SettingsConflictExclusive)),
                                    ("blend", t(Key::SettingsConflictBlend)),
                                ] {
                                    ui.selectable_value(&mut selected, value.to_owned(), label);
                                }
                            });
                    });
                    if selected != model.draft.receiver.conflict_mode {
                        model.draft.receiver.conflict_mode = selected;
                        send_conflict_watchdog_patch(model, actions);
                    }
                });
                let mut pointer_preempts = model.draft.receiver.conflict_pointer_preempts;
                if AgentApp::checkbox(
                    ui,
                    &mut pointer_preempts,
                    t(Key::SettingsConflictPointerPreempts),
                )
                .changed()
                {
                    model.draft.receiver.conflict_pointer_preempts = pointer_preempts;
                    send_conflict_watchdog_patch(model, actions);
                }
                ui.label(muted(
                    t(Key::SettingsConflictPointerPreemptsHint),
                    SECONDARY_SIZE,
                ));
                ui.horizontal(|ui| {
                    ui.label(muted(t(Key::SettingsConflictCooldown), SECONDARY_SIZE));
                    let mut cooldown = model.draft.receiver.conflict_cooldown_ms;
                    if ui
                        .add(
                            egui::DragValue::new(&mut cooldown)
                                .range(0..=10_000)
                                .speed(50.0)
                                .suffix(" ms"),
                        )
                        .changed()
                    {
                        model.draft.receiver.conflict_cooldown_ms = cooldown;
                        send_conflict_watchdog_patch(model, actions);
                    }
                });
                ui.label(muted(t(Key::SettingsConflictCooldownHint), SECONDARY_SIZE));
                ui.add_space(8.0);
                let mut watchdog_enabled = model.draft.receiver.watchdog_enabled;
                if AgentApp::checkbox(ui, &mut watchdog_enabled, t(Key::SettingsWatchdogToggle))
                    .changed()
                {
                    model.draft.receiver.watchdog_enabled = watchdog_enabled;
                    send_conflict_watchdog_patch(model, actions);
                }
                ui.label(muted(t(Key::SettingsWatchdogHint), SECONDARY_SIZE));
                ui.horizontal(|ui| {
                    ui.label(muted(t(Key::SettingsWatchdogTimeout), SECONDARY_SIZE));
                    let mut timeout = model.draft.receiver.watchdog_timeout_ms;
                    if ui
                        .add(
                            egui::DragValue::new(&mut timeout)
                                .range(500..=60_000)
                                .speed(100.0)
                                .suffix(" ms"),
                        )
                        .changed()
                    {
                        model.draft.receiver.watchdog_timeout_ms = timeout;
                        send_conflict_watchdog_patch(model, actions);
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(muted(t(Key::SettingsWatchdogThreshold), SECONDARY_SIZE));
                    let mut threshold = model.draft.receiver.watchdog_threshold;
                    if ui
                        .add(
                            egui::DragValue::new(&mut threshold)
                                .range(1..=100)
                                .speed(1.0),
                        )
                        .changed()
                    {
                        model.draft.receiver.watchdog_threshold = threshold;
                        send_conflict_watchdog_patch(model, actions);
                    }
                });
                if let Some(error) = model.draft.receiver.conflict_watchdog_settings_error() {
                    ui.label(
                        egui::RichText::new(error)
                            .size(SECONDARY_SIZE)
                            .color(error_tone()),
                    );
                }
                ui.add_space(6.0);
                if AgentApp::secondary_button_enabled(
                    ui,
                    t(Key::SettingsShortcutsReset),
                    160.0,
                    online,
                )
                .clicked()
                {
                    let defaults = ReceiverSettings::default();
                    model.draft.receiver.conflict_mode = defaults.conflict_mode;
                    model.draft.receiver.conflict_cooldown_ms = defaults.conflict_cooldown_ms;
                    model.draft.receiver.conflict_pointer_preempts =
                        defaults.conflict_pointer_preempts;
                    model.draft.receiver.watchdog_enabled = defaults.watchdog_enabled;
                    model.draft.receiver.watchdog_timeout_ms = defaults.watchdog_timeout_ms;
                    model.draft.receiver.watchdog_threshold = defaults.watchdog_threshold;
                    send_conflict_watchdog_patch(model, actions);
                }
            });
            if !online {
                ui.add_space(6.0);
                ui.label(muted(t(Key::SettingsReceiverOffline), SECONDARY_SIZE));
            }
        });
}

pub(super) fn security_section(
    ui: &mut egui::Ui,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    online: bool,
) {
    egui::Frame::new()
        .fill(card_bg())
        .stroke(egui::Stroke::new(1.0_f32, divider()))
        .corner_radius(0)
        .inner_margin(egui::Margin::same(18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(label(t(Key::SettingsGroupSecurity)));
            ui.add_space(6.0);
            ui.add_enabled_ui(online, |ui| {
                let windows = cfg!(windows);
                let service_backed = model.control_backend == Some(ControlBackend::Service);
                if !privileged_controls_available(windows, service_backed) {
                    ui.label(muted(
                        t(Key::SettingsWindowsPrivilegedRequiresService),
                        SECONDARY_SIZE,
                    ));
                } else {
                    if admin_windows_visible(windows) {
                        let mut allow_admin_windows = model.draft.receiver.allow_admin_windows;
                        if AgentApp::checkbox(
                            ui,
                            &mut allow_admin_windows,
                            t(Key::SettingsAdminWindows),
                        )
                        .changed()
                        {
                            model.draft.receiver.allow_admin_windows = allow_admin_windows;
                            if !allow_admin_windows {
                                model.draft.receiver.remote_unlock = false;
                                model.draft.receiver.remote_unlock_keep_after_unlock = false;
                            }
                            let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                                allow_admin_windows: Some(allow_admin_windows),
                                remote_unlock: (!allow_admin_windows).then_some(false),
                                remote_unlock_keep_after_unlock: (!allow_admin_windows)
                                    .then_some(false),
                                ..Default::default()
                            }));
                        }
                        ui.label(muted(t(Key::SettingsAdminWindowsHint), SECONDARY_SIZE));
                        ui.add_space(10.0);
                    }
                    if remote_unlock_visible(windows) {
                        let remote_unlock_enabled =
                            !windows || model.draft.receiver.allow_admin_windows;
                        let mut remote_unlock = model.draft.receiver.remote_unlock;
                        let changed = ui
                            .add_enabled_ui(remote_unlock_enabled, |ui| {
                                AgentApp::checkbox(
                                    ui,
                                    &mut remote_unlock,
                                    t(Key::SettingsRemoteUnlock),
                                )
                                .changed()
                            })
                            .inner;
                        if changed {
                            model.draft.receiver.remote_unlock = remote_unlock;
                            let mut patch = SettingsPatch {
                                remote_unlock: Some(remote_unlock),
                                ..Default::default()
                            };
                            if !remote_unlock {
                                model.draft.receiver.remote_unlock_keep_after_unlock = false;
                                patch.remote_unlock_keep_after_unlock = Some(false);
                            }
                            let _ = actions.send(Action::UpdateSettings(patch));
                        }
                        if windows && !model.draft.receiver.allow_admin_windows {
                            ui.label(muted(
                                t(Key::SettingsRemoteUnlockRequiresAdmin),
                                SECONDARY_SIZE,
                            ));
                        } else {
                            ui.label(muted(t(Key::SettingsRemoteUnlockHint), SECONDARY_SIZE));
                        }
                        let continuation_enabled = remote_unlock_enabled && remote_unlock;
                        let mut keep_after_unlock =
                            model.draft.receiver.remote_unlock_keep_after_unlock;
                        let keep_changed = ui
                            .add_enabled_ui(continuation_enabled, |ui| {
                                AgentApp::checkbox(
                                    ui,
                                    &mut keep_after_unlock,
                                    t(Key::SettingsRemoteUnlockKeep),
                                )
                                .changed()
                            })
                            .inner;
                        if keep_changed {
                            model.draft.receiver.remote_unlock_keep_after_unlock =
                                keep_after_unlock;
                            let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                                remote_unlock_keep_after_unlock: Some(keep_after_unlock),
                                ..Default::default()
                            }));
                        }
                        let mut grace_ms = model.draft.receiver.remote_unlock_grace_ms;
                        let grace_changed = ui
                            .add_enabled_ui(continuation_enabled, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(muted(
                                        t(Key::SettingsRemoteUnlockGrace),
                                        SECONDARY_SIZE,
                                    ));
                                    ui.add(
                                        egui::DragValue::new(&mut grace_ms)
                                            .range(0..=300_000)
                                            .speed(1000.0)
                                            .suffix(" ms"),
                                    )
                                    .changed()
                                })
                                .inner
                            })
                            .inner;
                        if grace_changed {
                            model.draft.receiver.remote_unlock_grace_ms = grace_ms;
                            let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                                remote_unlock_grace_ms: Some(grace_ms),
                                ..Default::default()
                            }));
                        }
                        ui.label(muted(t(Key::SettingsRemoteUnlockGraceHint), SECONDARY_SIZE));
                    }
                }
            });
            if !online {
                ui.add_space(6.0);
                ui.label(muted(t(Key::SettingsReceiverOffline), SECONDARY_SIZE));
            }
        });
}

fn summary_chord(row: &crate::model::ShortcutRow) -> String {
    let chord = row.chord();
    if chord.is_empty() {
        return "…".to_owned();
    }
    chord
        .split('+')
        .map(|part| pretty_key(part.trim()))
        .collect::<Vec<_>>()
        .join(" + ")
}

pub(super) fn sharing_shortcuts_section(
    ui: &mut egui::Ui,
    model: &mut Model,
    _actions: &UnboundedSender<Action>,
    online: bool,
    shortcuts_modal_open: &mut bool,
    shortcut_snapshot: &mut Option<ReceiverSettings>,
) {
    egui::Frame::new()
        .fill(card_bg())
        .stroke(egui::Stroke::new(1.0_f32, divider()))
        .corner_radius(0)
        .inner_margin(egui::Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(label(t(Key::SettingsGroupSharing)));
            ui.add_space(6.0);
            ui.label(semibold(t(Key::SettingsEmergencyFocus), BODY_SIZE));
            let emergency = summary_chord(&model.draft.receiver.emergency_shortcut);
            let trigger = match model.draft.receiver.emergency_trigger_mode.as_str() {
                "hold" => t(Key::SettingsEmergencyModeHold),
                "multi_tap" => t(Key::SettingsEmergencyModeMultiTap),
                _ => t(Key::SettingsEmergencyModePress),
            };
            ui.label(secondary(format!(
                "{}: {emergency} · {trigger}",
                t(Key::SettingsEmergencyShortcut)
            )));
            let blocked = model.draft.receiver.blocked_shortcuts.len();
            ui.label(secondary(format!(
                "{}: {blocked}",
                t(Key::SettingsBlockedShortcuts)
            )));
            ui.label(secondary(t(Key::SettingsShortcutsSummary)));
            ui.add_space(8.0);
            if AgentApp::secondary_button_enabled(ui, t(Key::SettingsShortcutsEdit), 170.0, online)
                .clicked()
            {
                if !*shortcuts_modal_open {
                    *shortcut_snapshot = Some(model.draft.receiver.clone());
                }
                *shortcuts_modal_open = true;
            }
            if !*shortcuts_modal_open {
                model.shortcut_capture = None;
                model.emergency_capture = None;
            }
            if !online {
                ui.add_space(6.0);
                ui.label(muted(t(Key::SettingsReceiverOffline), SECONDARY_SIZE));
            }
        });
}

pub(super) fn advanced_boundary_section(
    ui: &mut egui::Ui,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    online: bool,
) {
    egui::Frame::new()
        .fill(card_bg())
        .stroke(egui::Stroke::new(1.0_f32, divider()))
        .corner_radius(0)
        .inner_margin(egui::Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(label(t(Key::SettingsAdvancedBoundary)));
            ui.add_space(6.0);
            ui.add_enabled_ui(online, |ui| {
                ui.horizontal(|ui| {
                    ui.label(muted(t(Key::SettingsCornerDeadzone), SECONDARY_SIZE));
                    let mut deadzone = model.draft.receiver.corner_deadzone_px;
                    if ui
                        .add(
                            egui::DragValue::new(&mut deadzone)
                                .range(0..=128)
                                .suffix(" px"),
                        )
                        .changed()
                    {
                        model.draft.receiver.corner_deadzone_px = deadzone;
                        let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                            corner_deadzone_px: Some(deadzone),
                            ..Default::default()
                        }));
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(muted(t(Key::SettingsEdgeDwell), SECONDARY_SIZE));
                    let mut dwell = model.draft.receiver.edge_dwell_ms;
                    if ui
                        .add(
                            egui::DragValue::new(&mut dwell)
                                .range(0..=5000)
                                .suffix(" ms"),
                        )
                        .changed()
                    {
                        model.draft.receiver.edge_dwell_ms = dwell;
                        let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                            edge_dwell_ms: Some(dwell),
                            ..Default::default()
                        }));
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(muted(t(Key::SettingsPointerScale), SECONDARY_SIZE));
                    let mut milli = model.draft.receiver.pointer_scale_milli;
                    if ui
                        .add(
                            egui::DragValue::new(&mut milli)
                                .range(200..=5000)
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
                        model.draft.receiver.pointer_scale_milli = milli;
                        let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                            pointer_scale_milli: Some(milli),
                            ..Default::default()
                        }));
                    }
                });
                if let Some(error) = model.draft.receiver.boundary_settings_error() {
                    ui.label(
                        egui::RichText::new(error)
                            .size(SECONDARY_SIZE)
                            .color(error_tone()),
                    );
                }
                ui.add_space(6.0);
                if AgentApp::secondary_button_enabled(
                    ui,
                    t(Key::SettingsShortcutsReset),
                    160.0,
                    online,
                )
                .clicked()
                {
                    let defaults = ReceiverSettings::default();
                    model.draft.receiver.corner_deadzone_px = defaults.corner_deadzone_px;
                    model.draft.receiver.edge_dwell_ms = defaults.edge_dwell_ms;
                    model.draft.receiver.pointer_scale_milli = defaults.pointer_scale_milli;
                    let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                        corner_deadzone_px: Some(defaults.corner_deadzone_px),
                        edge_dwell_ms: Some(defaults.edge_dwell_ms),
                        pointer_scale_milli: Some(defaults.pointer_scale_milli),
                        ..Default::default()
                    }));
                }
            });
            if !online {
                ui.add_space(6.0);
                ui.label(muted(t(Key::SettingsReceiverOffline), SECONDARY_SIZE));
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_shape_text(shape: &egui::Shape, texts: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_shape_text(shape, texts);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn remote_unlock_and_admin_window_visibility() {
        assert!(remote_unlock_visible(false));
        assert!(remote_unlock_visible(true));
        assert!(!admin_windows_visible(false));
        assert!(admin_windows_visible(true));
        assert!(privileged_controls_available(false, false));
        assert!(privileged_controls_available(true, true));
        assert!(!privileged_controls_available(true, false));
    }

    #[test]
    fn receiver_section_shows_platform_security_controls() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut model = Model::default();
        if cfg!(windows) {
            model.control_backend = Some(ControlBackend::Service);
        }
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 2000.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    security_section(ui, &mut model, &actions, true);
                });
            },
        );
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_shape_text(&clipped.shape, &mut texts);
        }
        let remote_visible = texts
            .iter()
            .any(|text| text.contains(t(Key::SettingsRemoteUnlock)));
        assert!(remote_visible);
        let admin_visible = texts
            .iter()
            .any(|text| text.contains(t(Key::SettingsAdminWindows)));
        assert_eq!(admin_visible, admin_windows_visible(cfg!(windows)));
    }
}

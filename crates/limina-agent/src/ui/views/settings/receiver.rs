use limina_ipc::SettingsPatch;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{Action, ControlBackend, Model, ReceiverSettings, pretty_key};
use crate::ui::AgentApp;
use crate::ui::icons::{self, Glyph};
use crate::ui::theme::*;

fn send_conflict_watchdog_patch(model: &Model, actions: &UnboundedSender<Action>) {
    if let Ok(patch) = model.draft.receiver.conflict_watchdog_patch() {
        let _ = actions.send(Action::UpdateSettings(patch));
    }
}

const DRAG_COMMIT_DEBOUNCE_SECS: f64 = 0.1;

fn drag_value_commit(ui: &egui::Ui, response: &egui::Response, value: u64) -> Option<u64> {
    let key = egui::Id::new(("limina-drag-value-commit", response.id));
    let now = ui.input(|input| input.time);
    let mut pending = ui.ctx().data(|data| data.get_temp::<(u64, f64, f64)>(key));
    if pending.is_some_and(|(_, _, last_seen)| now - last_seen > 0.25) {
        ui.ctx()
            .data_mut(|data| data.remove_temp::<(u64, f64, f64)>(key));
        pending = None;
    }
    if response.changed() {
        let entry = (value, now, now);
        ui.ctx().data_mut(|data| data.insert_temp(key, entry));
        pending = Some(entry);
    } else if let Some((pending_value, changed_at, _)) = pending {
        let entry = (pending_value, changed_at, now);
        ui.ctx().data_mut(|data| data.insert_temp(key, entry));
        pending = Some(entry);
    }
    let (pending_value, changed_at, _) = pending?;
    let finish = response.drag_stopped()
        || response.lost_focus()
        || now - changed_at >= DRAG_COMMIT_DEBOUNCE_SECS;
    if finish {
        ui.ctx()
            .data_mut(|data| data.remove_temp::<(u64, f64, f64)>(key));
        Some(pending_value)
    } else {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs_f64(
                (changed_at + DRAG_COMMIT_DEBOUNCE_SECS - now).max(0.0),
            ));
        None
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
    card_frame()
        .inner_margin(egui::Margin::same(SPACE_4 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            icons::label(
                ui,
                Glyph::Crosshair,
                t(Key::SettingsInputPolicy),
                LABEL_SIZE,
                egui::FontId::new(LABEL_SIZE, semibold_family()),
                muted_tone(),
            );
            ui.add_space(6.0);
            ui.add_enabled_ui(online, |ui| {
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
                            .icon(icons::combo_icon)
                            .show_ui(ui, |ui| {
                                AgentApp::style_combo(ui);
                                for (value, label) in [
                                    ("exclusive", t(Key::SettingsConflictExclusive)),
                                    ("blend", t(Key::SettingsConflictBlend)),
                                ] {
                                    if AgentApp::choice(ui, selected == value, label).clicked() {
                                        selected = value.to_owned();
                                    }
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
                ui.horizontal(|ui| {
                    ui.label(muted(t(Key::SettingsConflictCooldown), SECONDARY_SIZE));
                    let mut cooldown = model.draft.receiver.conflict_cooldown_ms;
                    let response = ui.add(
                        egui::DragValue::new(&mut cooldown)
                            .range(0..=10_000)
                            .speed(50.0)
                            .suffix(" ms"),
                    );
                    if response.changed() {
                        model.draft.receiver.conflict_cooldown_ms = cooldown;
                    }
                    if let Some(committed) = drag_value_commit(ui, &response, cooldown) {
                        model.draft.receiver.conflict_cooldown_ms = committed;
                        send_conflict_watchdog_patch(model, actions);
                    }
                });
                ui.add_space(8.0);
                let mut watchdog_enabled = model.draft.receiver.watchdog_enabled;
                if AgentApp::checkbox(ui, &mut watchdog_enabled, t(Key::SettingsWatchdogToggle))
                    .changed()
                {
                    model.draft.receiver.watchdog_enabled = watchdog_enabled;
                    send_conflict_watchdog_patch(model, actions);
                }
                ui.horizontal(|ui| {
                    ui.label(muted(t(Key::SettingsWatchdogTimeout), SECONDARY_SIZE));
                    let mut timeout = model.draft.receiver.watchdog_timeout_ms;
                    let response = ui.add(
                        egui::DragValue::new(&mut timeout)
                            .range(500..=60_000)
                            .speed(100.0)
                            .suffix(" ms"),
                    );
                    if response.changed() {
                        model.draft.receiver.watchdog_timeout_ms = timeout;
                    }
                    if let Some(committed) = drag_value_commit(ui, &response, timeout) {
                        model.draft.receiver.watchdog_timeout_ms = committed;
                        send_conflict_watchdog_patch(model, actions);
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(muted(t(Key::SettingsWatchdogThreshold), SECONDARY_SIZE));
                    let mut threshold = model.draft.receiver.watchdog_threshold;
                    let response = ui.add(
                        egui::DragValue::new(&mut threshold)
                            .range(1..=100)
                            .speed(1.0),
                    );
                    if response.changed() {
                        model.draft.receiver.watchdog_threshold = threshold;
                    }
                    if let Some(committed) = drag_value_commit(ui, &response, u64::from(threshold))
                    {
                        model.draft.receiver.watchdog_threshold = committed as u32;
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
            ui.add_space(10.0);
            let mut visual_cues = model.draft.receiver.visual_cues;
            let visual_changed = ui
                .add_enabled_ui(online, |ui| {
                    AgentApp::checkbox(ui, &mut visual_cues, t(Key::SettingsVisualCues)).changed()
                })
                .inner;
            if visual_changed {
                model.draft.receiver.visual_cues = visual_cues;
                let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                    visual_cues: Some(visual_cues),
                    ..Default::default()
                }));
            }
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
    card_frame()
        .inner_margin(egui::Margin::same(SPACE_4 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            icons::label(
                ui,
                Glyph::Lock,
                t(Key::SettingsGroupSecurity),
                LABEL_SIZE,
                egui::FontId::new(LABEL_SIZE, semibold_family()),
                muted_tone(),
            );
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
                            }
                            let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                                allow_admin_windows: Some(allow_admin_windows),
                                remote_unlock: (!allow_admin_windows).then_some(false),
                                ..Default::default()
                            }));
                        }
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
                            let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                                remote_unlock: Some(remote_unlock),
                                ..Default::default()
                            }));
                        }
                        if windows && !model.draft.receiver.allow_admin_windows {
                            ui.label(muted(
                                t(Key::SettingsRemoteUnlockRequiresAdmin),
                                SECONDARY_SIZE,
                            ));
                        }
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
    card_frame()
        .inner_margin(egui::Margin::same(SPACE_4 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            icons::label(
                ui,
                Glyph::Networks,
                t(Key::SettingsGroupSharing),
                LABEL_SIZE,
                egui::FontId::new(LABEL_SIZE, semibold_family()),
                muted_tone(),
            );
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
            let suppress = crate::model::edge_suppress_shortcut_label(&model.server.status);
            ui.label(secondary(format!(
                "{}: {suppress}",
                t(Key::SettingsEdgeSuppressShortcut)
            )));
            let blocked = model.draft.receiver.blocked_shortcuts.len();
            ui.label(secondary(format!(
                "{}: {blocked}",
                t(Key::SettingsBlockedShortcuts)
            )));
            ui.add_space(8.0);
            if AgentApp::secondary_button_width_enabled(
                ui,
                t(Key::SettingsShortcutsEdit),
                ControlWidth::Wide,
                online,
            )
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
    card_frame()
        .inner_margin(egui::Margin::same(SPACE_4 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            icons::label(
                ui,
                Glyph::Settings,
                t(Key::SettingsAdvancedBoundary),
                LABEL_SIZE,
                egui::FontId::new(LABEL_SIZE, semibold_family()),
                muted_tone(),
            );
            ui.add_space(6.0);
            ui.add_enabled_ui(online, |ui| {
                let mut deadzone = model.draft.receiver.corner_deadzone_px;
                let mut deadzone_committed = None;
                AgentApp::setting_row(ui, t(Key::SettingsCornerDeadzone), |ui| {
                    let response = ui.add(
                        egui::DragValue::new(&mut deadzone)
                            .range(0..=128)
                            .suffix(" px"),
                    );
                    if response.changed() {
                        model.draft.receiver.corner_deadzone_px = deadzone;
                    }
                    deadzone_committed = drag_value_commit(ui, &response, u64::from(deadzone));
                });
                if let Some(committed) = deadzone_committed {
                    model.draft.receiver.corner_deadzone_px = committed as u16;
                    let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                        corner_deadzone_px: Some(committed as u16),
                        ..Default::default()
                    }));
                }
                let mut push = model.draft.receiver.edge_push_px;
                let mut push_changed = false;
                AgentApp::setting_row(ui, t(Key::SettingsEdgePush), |ui| {
                    ui.horizontal(|ui| {
                        for (value, label) in [
                            (0, t(Key::SettingsEdgePushOff)),
                            (
                                limina_config::DEFAULT_EDGE_PUSH_PX,
                                t(Key::SettingsEdgePushMedium),
                            ),
                            (
                                limina_config::EDGE_PUSH_STRONG_PX,
                                t(Key::SettingsEdgePushStrong),
                            ),
                        ] {
                            if AgentApp::choice(ui, push == value, label).clicked() {
                                push = value;
                                push_changed = true;
                            }
                        }
                    });
                });
                if push_changed && limina_config::EDGE_PUSH_LEVELS.contains(&push) {
                    model.draft.receiver.edge_push_px = push;
                    let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                        edge_push_px: Some(push),
                        ..Default::default()
                    }));
                }
                let mut dwell = model.draft.receiver.edge_dwell_ms;
                let mut dwell_committed = None;
                AgentApp::setting_row(ui, t(Key::SettingsEdgeDwell), |ui| {
                    let response = ui.add(
                        egui::DragValue::new(&mut dwell)
                            .range(0..=5000)
                            .suffix(" ms"),
                    );
                    if response.changed() {
                        model.draft.receiver.edge_dwell_ms = dwell;
                    }
                    dwell_committed = drag_value_commit(ui, &response, dwell);
                });
                if let Some(committed) = dwell_committed {
                    model.draft.receiver.edge_dwell_ms = committed;
                    let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                        edge_dwell_ms: Some(committed),
                        ..Default::default()
                    }));
                }
                let peers = model.server.status.peers.clone();
                if !peers.is_empty() {
                    ui.add_space(SPACE_1);
                    ui.label(label(t(Key::SettingsPeerPointerScale)));
                    for peer in peers {
                        ui.horizontal(|ui| {
                            ui.label(peer.name);
                            let mut enabled = model
                                .draft
                                .receiver
                                .peer_pointer_scales
                                .contains_key(&peer.peer_id);
                            if AgentApp::checkbox(
                                ui,
                                &mut enabled,
                                t(Key::SettingsPeerPointerOverride),
                            )
                            .changed()
                            {
                                if enabled {
                                    model.draft.receiver.peer_pointer_scales.insert(
                                        peer.peer_id.clone(),
                                        model.draft.receiver.pointer_scale_milli,
                                    );
                                } else {
                                    model
                                        .draft
                                        .receiver
                                        .peer_pointer_scales
                                        .remove(&peer.peer_id);
                                }
                                let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                                    peer_pointer_scales: Some(
                                        model.draft.receiver.peer_pointer_scales.clone(),
                                    ),
                                    ..Default::default()
                                }));
                            }
                            if enabled {
                                let mut milli = model
                                    .draft
                                    .receiver
                                    .peer_pointer_scales
                                    .get(&peer.peer_id)
                                    .copied()
                                    .unwrap_or(model.draft.receiver.pointer_scale_milli);
                                let response = ui.add(
                                    egui::DragValue::new(&mut milli)
                                        .range(200..=5000)
                                        .speed(10.0)
                                        .custom_formatter(|value, _| {
                                            format!("{:.2}×", value / 1000.0)
                                        })
                                        .custom_parser(|text| {
                                            text.trim_end_matches('×')
                                                .trim()
                                                .parse::<f64>()
                                                .ok()
                                                .map(|value| value * 1000.0)
                                        }),
                                );
                                if response.changed() {
                                    model
                                        .draft
                                        .receiver
                                        .peer_pointer_scales
                                        .insert(peer.peer_id.clone(), milli);
                                }
                                if let Some(committed) =
                                    drag_value_commit(ui, &response, u64::from(milli))
                                {
                                    model
                                        .draft
                                        .receiver
                                        .peer_pointer_scales
                                        .insert(peer.peer_id.clone(), committed as u16);
                                    let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                                        peer_pointer_scales: Some(
                                            model.draft.receiver.peer_pointer_scales.clone(),
                                        ),
                                        ..Default::default()
                                    }));
                                }
                            }
                        });
                    }
                }
                ui.horizontal(|ui| {
                    ui.label(muted(t(Key::SettingsPointerScale), SECONDARY_SIZE));
                    let mut milli = model.draft.receiver.pointer_scale_milli;
                    let response = ui.add(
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
                    );
                    if response.changed() {
                        model.draft.receiver.pointer_scale_milli = milli;
                    }
                    if let Some(committed) = drag_value_commit(ui, &response, u64::from(milli)) {
                        model.draft.receiver.pointer_scale_milli = committed as u16;
                        let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                            pointer_scale_milli: Some(committed as u16),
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
                    model.draft.receiver.edge_push_px = defaults.edge_push_px;
                    model.draft.receiver.pointer_scale_milli = defaults.pointer_scale_milli;
                    model.draft.receiver.peer_pointer_scales = defaults.peer_pointer_scales.clone();
                    let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                        corner_deadzone_px: Some(defaults.corner_deadzone_px),
                        edge_dwell_ms: Some(defaults.edge_dwell_ms),
                        edge_push_px: Some(defaults.edge_push_px),
                        pointer_scale_milli: Some(defaults.pointer_scale_milli),
                        peer_pointer_scales: Some(defaults.peer_pointer_scales.clone()),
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

    fn drag_commit_frame(
        ctx: &egui::Context,
        value: &mut u64,
        commits: &mut Vec<u64>,
        events: Vec<egui::Event>,
        time: f64,
    ) {
        let drag_rect = egui::Rect::from_min_size(egui::pos2(20.0, 30.0), egui::vec2(140.0, 30.0));
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(300.0, 160.0),
                )),
                events,
                time: Some(time),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let response = ui.put(
                        drag_rect,
                        egui::DragValue::new(value).range(0..=10_000).speed(50.0),
                    );
                    if let Some(committed) = drag_value_commit(ui, &response, *value) {
                        commits.push(committed);
                    }
                });
            },
        );
    }

    #[test]
    fn drag_value_commits_once_after_drag_stops() {
        let ctx = egui::Context::default();
        let mut value = 1000_u64;
        let mut commits = Vec::new();
        let pos = egui::pos2(40.0, 50.0);
        let modifiers = egui::Modifiers::default();
        drag_commit_frame(
            &ctx,
            &mut value,
            &mut commits,
            vec![egui::Event::PointerMoved(pos)],
            0.0,
        );
        drag_commit_frame(
            &ctx,
            &mut value,
            &mut commits,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers,
                },
            ],
            0.01,
        );
        for step in 1..=4 {
            drag_commit_frame(
                &ctx,
                &mut value,
                &mut commits,
                vec![egui::Event::PointerMoved(
                    pos + egui::vec2(step as f32 * 8.0, 0.0),
                )],
                0.02 + step as f64 * 0.01,
            );
            assert!(commits.is_empty(), "dragging must not send IPC");
        }
        drag_commit_frame(
            &ctx,
            &mut value,
            &mut commits,
            vec![egui::Event::PointerButton {
                pos: pos + egui::vec2(32.0, 0.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            }],
            0.07,
        );
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0], value);
        assert!(value > 1000);
        drag_commit_frame(&ctx, &mut value, &mut commits, vec![], 0.20);
        assert_eq!(commits.len(), 1);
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

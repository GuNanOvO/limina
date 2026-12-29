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
const SETTING_FIELD_WIDTH: f32 = 96.0;
const SETTING_COMBO_WIDTH: f32 = 160.0;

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

/// Fixed-width Compact numeric field used by every advanced setting row.
fn compact_drag_value(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    text_color: egui::Color32,
    add: impl FnOnce(&mut egui::Ui) -> egui::Response,
) -> egui::Response {
    ui.push_id(id_salt, |ui| {
        ui.spacing_mut().interact_size =
            egui::vec2(SETTING_FIELD_WIDTH, ControlSize::Compact.height());
        ui.spacing_mut().button_padding = ControlSize::Compact.padding();
        let visuals = ui.visuals_mut();
        visuals.override_text_color = Some(text_color);
        visuals.widgets.inactive.fg_stroke.color = text_color;
        visuals.widgets.hovered.fg_stroke.color = text_color;
        visuals.widgets.active.fg_stroke.color = text_color;
        add(ui)
    })
    .inner
}

fn speed_drag_value(value: &mut u16, speed: f64) -> egui::DragValue<'_> {
    egui::DragValue::new(value)
        .range(200..=5000)
        .speed(speed)
        .suffix("×")
        .custom_formatter(|value, _| format!("{:.2}", value / 1000.0))
        .custom_parser(|text| {
            text.trim_end_matches('×')
                .trim()
                .parse::<f64>()
                .ok()
                .map(|value| value * 1000.0)
        })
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
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        icons::label(
            ui,
            Glyph::Crosshair,
            t(Key::SettingsInputPolicy),
            LABEL_SIZE,
            egui::FontId::new(LABEL_SIZE, semibold_family()),
            muted_tone(),
        );
        ui.add_space(SPACE_2);
        ui.add_enabled_ui(online, |ui| {
            let mode_label = if model.draft.receiver.conflict_mode == "blend" {
                t(Key::SettingsConflictBlend)
            } else {
                t(Key::SettingsConflictExclusive)
            };
            let mut selected = model.draft.receiver.conflict_mode.clone();
            AgentApp::setting_row(ui, t(Key::SettingsConflictMode), |ui| {
                ui.scope(|ui| {
                    AgentApp::style_combo(ui);
                    ui.spacing_mut().button_padding = ControlSize::Standard.padding();
                    ui.spacing_mut().interact_size.y = ControlSize::Standard.height();
                    egui::ComboBox::from_id_salt("conflict-mode")
                        .selected_text(mode_label)
                        .width(SETTING_COMBO_WIDTH)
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
            });
            if selected != model.draft.receiver.conflict_mode {
                model.draft.receiver.conflict_mode = selected;
                send_conflict_watchdog_patch(model, actions);
            }
            ui.add_space(SPACE_2);
            let mut pointer_preempts = model.draft.receiver.conflict_pointer_preempts;
            let pointer_changed =
                AgentApp::setting_row(ui, t(Key::SettingsConflictPointerPreempts), |ui| {
                    AgentApp::compact_checkbox(
                        ui,
                        &mut pointer_preempts,
                        t(Key::SettingsConflictPointerPreempts),
                    )
                    .changed()
                });
            if pointer_changed {
                model.draft.receiver.conflict_pointer_preempts = pointer_preempts;
                send_conflict_watchdog_patch(model, actions);
            }
            ui.add_space(SPACE_2);
            let mut cooldown = model.draft.receiver.conflict_cooldown_ms;
            let mut cooldown_committed = None;
            AgentApp::setting_row(ui, t(Key::SettingsConflictCooldown), |ui| {
                let response = compact_drag_value(ui, "conflict-cooldown", ink(), |ui| {
                    ui.add(
                        egui::DragValue::new(&mut cooldown)
                            .range(0..=10_000)
                            .speed(50.0)
                            .suffix(" ms"),
                    )
                });
                if response.changed() {
                    model.draft.receiver.conflict_cooldown_ms = cooldown;
                }
                cooldown_committed = drag_value_commit(ui, &response, cooldown);
            });
            if let Some(committed) = cooldown_committed {
                model.draft.receiver.conflict_cooldown_ms = committed;
                send_conflict_watchdog_patch(model, actions);
            }

            ui.add_space(SPACE_3);
            let divider_rect = ui
                .allocate_space(egui::vec2(ui.available_width(), HAIRLINE))
                .1;
            ui.painter().rect_filled(divider_rect, 0.0, divider());
            ui.add_space(SPACE_3);

            let mut watchdog_enabled = model.draft.receiver.watchdog_enabled;
            let watchdog_changed =
                AgentApp::setting_row(ui, t(Key::SettingsWatchdogToggle), |ui| {
                    AgentApp::compact_checkbox(
                        ui,
                        &mut watchdog_enabled,
                        t(Key::SettingsWatchdogToggle),
                    )
                    .changed()
                });
            if watchdog_changed {
                model.draft.receiver.watchdog_enabled = watchdog_enabled;
                send_conflict_watchdog_patch(model, actions);
            }
            ui.add_space(SPACE_2);
            ui.add_enabled_ui(watchdog_enabled, |ui| {
                let mut timeout = model.draft.receiver.watchdog_timeout_ms;
                let mut timeout_committed = None;
                AgentApp::setting_row(ui, t(Key::SettingsWatchdogTimeout), |ui| {
                    let response = compact_drag_value(ui, "watchdog-timeout", ink(), |ui| {
                        ui.add(
                            egui::DragValue::new(&mut timeout)
                                .range(500..=60_000)
                                .speed(100.0)
                                .suffix(" ms"),
                        )
                    });
                    if response.changed() {
                        model.draft.receiver.watchdog_timeout_ms = timeout;
                    }
                    timeout_committed = drag_value_commit(ui, &response, timeout);
                });
                if let Some(committed) = timeout_committed {
                    model.draft.receiver.watchdog_timeout_ms = committed;
                    send_conflict_watchdog_patch(model, actions);
                }
                ui.add_space(SPACE_2);
                let mut threshold = model.draft.receiver.watchdog_threshold;
                let mut threshold_committed = None;
                AgentApp::setting_row(ui, t(Key::SettingsWatchdogThreshold), |ui| {
                    let response = compact_drag_value(ui, "watchdog-threshold", ink(), |ui| {
                        ui.add(
                            egui::DragValue::new(&mut threshold)
                                .range(1..=100)
                                .speed(1.0),
                        )
                    });
                    if response.changed() {
                        model.draft.receiver.watchdog_threshold = threshold;
                    }
                    threshold_committed = drag_value_commit(ui, &response, u64::from(threshold));
                });
                if let Some(committed) = threshold_committed {
                    model.draft.receiver.watchdog_threshold = committed as u32;
                    send_conflict_watchdog_patch(model, actions);
                }
            });
            if let Some(error) = model.draft.receiver.conflict_watchdog_settings_error() {
                ui.add_space(SPACE_2);
                ui.label(
                    egui::RichText::new(error)
                        .size(SECONDARY_SIZE)
                        .color(error_tone()),
                );
            }
            ui.add_space(SPACE_3);
            AgentApp::aligned_row(ui, ControlSize::Compact.height(), |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if AgentApp::compact_button(ui, t(Key::SettingsResetSharingDefaults)).clicked()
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
            });
        });
        if !online {
            ui.add_space(SPACE_2);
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
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        icons::label(
            ui,
            Glyph::Lock,
            t(Key::SettingsGroupSecurity),
            LABEL_SIZE,
            egui::FontId::new(LABEL_SIZE, semibold_family()),
            muted_tone(),
        );
        ui.add_space(SPACE_2);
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
                    ui.add_space(SPACE_3);
                }
                if remote_unlock_visible(windows) {
                    let remote_unlock_enabled =
                        !windows || model.draft.receiver.allow_admin_windows;
                    let mut remote_unlock = model.draft.receiver.remote_unlock;
                    let changed = ui
                        .add_enabled_ui(remote_unlock_enabled, |ui| {
                            AgentApp::checkbox(ui, &mut remote_unlock, t(Key::SettingsRemoteUnlock))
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
            ui.add_space(SPACE_2);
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
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        icons::label(
            ui,
            Glyph::Keyboard,
            t(Key::SettingsGroupSharing),
            LABEL_SIZE,
            egui::FontId::new(LABEL_SIZE, semibold_family()),
            muted_tone(),
        );
        ui.add_space(SPACE_2);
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
        ui.add_space(SPACE_2);
        if AgentApp::secondary_button_width_enabled(
            ui,
            icons::with_text(Glyph::Keyboard, t(Key::SettingsShortcutsEdit)),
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
            ui.add_space(SPACE_2);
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
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        icons::label(
            ui,
            Glyph::Mouse,
            t(Key::SettingsAdvancedBoundary),
            LABEL_SIZE,
            egui::FontId::new(LABEL_SIZE, semibold_family()),
            muted_tone(),
        );
        ui.add_space(SPACE_2);
        ui.add_enabled_ui(online, |ui| {
            let current_preset = limina_config::edge_feel_preset(
                model.draft.receiver.edge_push_px,
                model.draft.receiver.edge_dwell_ms,
                model.draft.receiver.corner_deadzone_px,
            );
            AgentApp::setting_row(ui, t(Key::SettingsEdgePreset), |ui| {
                ui.horizontal(|ui| {
                    for (preset, label) in [
                        (
                            limina_config::EdgeFeelPreset::Responsive,
                            t(Key::SettingsEdgePresetResponsive),
                        ),
                        (
                            limina_config::EdgeFeelPreset::Standard,
                            t(Key::SettingsEdgePresetStandard),
                        ),
                        (
                            limina_config::EdgeFeelPreset::AntiMisclick,
                            t(Key::SettingsEdgePresetAntiMisclick),
                        ),
                    ] {
                        if AgentApp::choice(ui, current_preset == preset, label).clicked()
                            && let Some((push, dwell, deadzone)) =
                                limina_config::edge_feel_preset_values(preset)
                        {
                            model.draft.receiver.edge_push_px = push;
                            model.draft.receiver.edge_dwell_ms = dwell;
                            model.draft.receiver.corner_deadzone_px = deadzone;
                            let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                                edge_push_px: Some(push),
                                edge_dwell_ms: Some(dwell),
                                corner_deadzone_px: Some(deadzone),
                                ..Default::default()
                            }));
                        }
                    }
                    if current_preset == limina_config::EdgeFeelPreset::Custom {
                        ui.label(muted(t(Key::SettingsEdgePresetCustom), SECONDARY_SIZE));
                    }
                });
            });
            ui.add_space(SPACE_2);
            let mut pause_modifier = model.draft.receiver.pause_edge_while_modifier_held;
            if AgentApp::checkbox(ui, &mut pause_modifier, t(Key::SettingsPauseEdgeModifier))
                .changed()
            {
                model.draft.receiver.pause_edge_while_modifier_held = pause_modifier;
                let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                    pause_edge_while_modifier_held: Some(pause_modifier),
                    ..Default::default()
                }));
            }
            if cfg!(target_os = "linux") {
                let mut capture_touchpad = model.draft.receiver.capture_linux_touchpad;
                if AgentApp::checkbox(
                    ui,
                    &mut capture_touchpad,
                    t(Key::SettingsCaptureLinuxTouchpad),
                )
                .changed()
                {
                    model.draft.receiver.capture_linux_touchpad = capture_touchpad;
                    let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                        capture_linux_touchpad: Some(capture_touchpad),
                        ..Default::default()
                    }));
                }
            }
            if cfg!(windows) {
                let mut ignore_injected = model.draft.receiver.ignore_third_party_injected_input;
                if AgentApp::checkbox(
                    ui,
                    &mut ignore_injected,
                    t(Key::SettingsIgnoreThirdPartyInjected),
                )
                .changed()
                {
                    model.draft.receiver.ignore_third_party_injected_input = ignore_injected;
                    let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                        ignore_third_party_injected_input: Some(ignore_injected),
                        ..Default::default()
                    }));
                }
            }
            ui.add_space(SPACE_2);
            let mut milli = model.draft.receiver.pointer_scale_milli;
            let mut speed_committed = None;
            AgentApp::setting_row(ui, t(Key::SettingsPointerScale), |ui| {
                let response = compact_drag_value(ui, "pointer-scale", ink(), |ui| {
                    ui.add(speed_drag_value(&mut milli, 10.0))
                });
                if response.changed() {
                    model.draft.receiver.pointer_scale_milli = milli;
                }
                speed_committed = drag_value_commit(ui, &response, u64::from(milli));
            });
            if let Some(committed) = speed_committed {
                model.draft.receiver.pointer_scale_milli = committed as u16;
                let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                    pointer_scale_milli: Some(committed as u16),
                    ..Default::default()
                }));
            }
            let peers = model.server.status.peers.clone();
            if !peers.is_empty() {
                ui.add_space(SPACE_2);
                ui.label(label(t(Key::SettingsPeerPointerScale)));
                ui.add_space(SPACE_1);
                for peer in peers {
                    let peer_id = peer.peer_id.clone();
                    let pointer_overridden = model
                        .draft
                        .receiver
                        .peer_pointer_scales
                        .contains_key(&peer_id);
                    let scroll_overridden = model
                        .draft
                        .receiver
                        .peer_scroll_scales
                        .contains_key(&peer_id);
                    let natural_overridden = model
                        .draft
                        .receiver
                        .peer_natural_scroll
                        .contains_key(&peer_id);
                    let overridden = pointer_overridden || scroll_overridden || natural_overridden;
                    let mut peer_milli = model
                        .draft
                        .receiver
                        .peer_pointer_scales
                        .get(&peer_id)
                        .copied()
                        .unwrap_or(model.draft.receiver.pointer_scale_milli);
                    let mut scroll_milli = model
                        .draft
                        .receiver
                        .peer_scroll_scales
                        .get(&peer_id)
                        .copied()
                        .unwrap_or(1000);
                    let pointer_color = if pointer_overridden {
                        ink()
                    } else {
                        muted_tone()
                    };
                    let scroll_color = if scroll_overridden {
                        ink()
                    } else {
                        muted_tone()
                    };
                    let mut pointer_committed = None;
                    let mut scroll_committed = None;
                    let mut reset_clicked = false;
                    let natural_label = t(Key::SettingsPeerNaturalScroll);
                    let mut peer_natural = model
                        .draft
                        .receiver
                        .peer_natural_scroll
                        .get(&peer_id)
                        .copied()
                        .unwrap_or(false);
                    let mut natural_changed = false;
                    AgentApp::setting_row(ui, &peer.name, |ui| {
                        if overridden {
                            if AgentApp::icon_button(
                                ui,
                                Glyph::Refresh,
                                t(Key::SettingsPeerPointerReset),
                            )
                            .clicked()
                            {
                                reset_clicked = true;
                            }
                        } else {
                            ui.add_space(ControlSize::Compact.height());
                        }
                        ui.add_space(SPACE_2);
                        let scroll_response = compact_drag_value(
                            ui,
                            ("peer-scroll-scale", peer_id.as_str()),
                            scroll_color,
                            |ui| ui.add(speed_drag_value(&mut scroll_milli, 5.0)),
                        )
                        .on_hover_text(t(Key::SettingsPeerScrollScale));
                        if scroll_response.changed() {
                            model
                                .draft
                                .receiver
                                .peer_scroll_scales
                                .insert(peer_id.clone(), scroll_milli);
                        }
                        scroll_committed =
                            drag_value_commit(ui, &scroll_response, u64::from(scroll_milli));
                        ui.add_space(SPACE_2);
                        let pointer_response = compact_drag_value(
                            ui,
                            ("peer-pointer-scale", peer_id.as_str()),
                            pointer_color,
                            |ui| ui.add(speed_drag_value(&mut peer_milli, 5.0)),
                        );
                        if pointer_response.changed() {
                            model
                                .draft
                                .receiver
                                .peer_pointer_scales
                                .insert(peer_id.clone(), peer_milli);
                        }
                        pointer_committed =
                            drag_value_commit(ui, &pointer_response, u64::from(peer_milli));
                        ui.add_space(SPACE_2);
                        natural_changed =
                            AgentApp::compact_checkbox(ui, &mut peer_natural, natural_label)
                                .on_hover_text(natural_label)
                                .changed();
                    });
                    if reset_clicked {
                        model.draft.receiver.peer_pointer_scales.remove(&peer_id);
                        model.draft.receiver.peer_scroll_scales.remove(&peer_id);
                        model.draft.receiver.peer_natural_scroll.remove(&peer_id);
                        let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                            peer_pointer_scales: Some(
                                model.draft.receiver.peer_pointer_scales.clone(),
                            ),
                            peer_scroll_scales: Some(
                                model.draft.receiver.peer_scroll_scales.clone(),
                            ),
                            peer_natural_scroll: Some(
                                model.draft.receiver.peer_natural_scroll.clone(),
                            ),
                            ..Default::default()
                        }));
                    } else {
                        let mut patch = SettingsPatch::default();
                        let mut changed = false;
                        if let Some(committed) = pointer_committed {
                            model
                                .draft
                                .receiver
                                .peer_pointer_scales
                                .insert(peer_id.clone(), committed as u16);
                            patch.peer_pointer_scales =
                                Some(model.draft.receiver.peer_pointer_scales.clone());
                            changed = true;
                        }
                        if let Some(committed) = scroll_committed {
                            model
                                .draft
                                .receiver
                                .peer_scroll_scales
                                .insert(peer_id.clone(), committed as u16);
                            patch.peer_scroll_scales =
                                Some(model.draft.receiver.peer_scroll_scales.clone());
                            changed = true;
                        }
                        if natural_changed {
                            if peer_natural {
                                model
                                    .draft
                                    .receiver
                                    .peer_natural_scroll
                                    .insert(peer_id.clone(), true);
                            } else {
                                model.draft.receiver.peer_natural_scroll.remove(&peer_id);
                            }
                            patch.peer_natural_scroll =
                                Some(model.draft.receiver.peer_natural_scroll.clone());
                            changed = true;
                        }
                        if changed {
                            let _ = actions.send(Action::UpdateSettings(patch));
                        }
                    }
                    ui.add_space(SPACE_2);
                }
            }
            ui.add_space(SPACE_2);
            let mut deadzone = model.draft.receiver.corner_deadzone_px;
            let mut deadzone_committed = None;
            AgentApp::setting_row(ui, t(Key::SettingsCornerDeadzone), |ui| {
                let response = compact_drag_value(ui, "corner-deadzone", ink(), |ui| {
                    ui.add(
                        egui::DragValue::new(&mut deadzone)
                            .range(0..=128)
                            .suffix(" px"),
                    )
                });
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
            ui.add_space(SPACE_2);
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
                    ]
                    .into_iter()
                    .rev()
                    {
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
            ui.add_space(SPACE_2);
            let mut dwell = model.draft.receiver.edge_dwell_ms;
            let mut dwell_committed = None;
            AgentApp::setting_row(ui, t(Key::SettingsEdgeDwell), |ui| {
                let response = compact_drag_value(ui, "edge-dwell", ink(), |ui| {
                    ui.add(
                        egui::DragValue::new(&mut dwell)
                            .range(0..=5000)
                            .suffix(" ms"),
                    )
                });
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
            if let Some(error) = model.draft.receiver.boundary_settings_error() {
                ui.add_space(SPACE_2);
                ui.label(
                    egui::RichText::new(error)
                        .size(SECONDARY_SIZE)
                        .color(error_tone()),
                );
            }
            ui.add_space(SPACE_3);
            AgentApp::aligned_row(ui, ControlSize::Compact.height(), |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if AgentApp::compact_button(ui, t(Key::SettingsResetEdgeMouseDefaults))
                        .clicked()
                    {
                        let defaults = ReceiverSettings::default();
                        model.draft.receiver.corner_deadzone_px = defaults.corner_deadzone_px;
                        model.draft.receiver.edge_dwell_ms = defaults.edge_dwell_ms;
                        model.draft.receiver.edge_push_px = defaults.edge_push_px;
                        model.draft.receiver.pointer_scale_milli = defaults.pointer_scale_milli;
                        model.draft.receiver.peer_pointer_scales =
                            defaults.peer_pointer_scales.clone();
                        model.draft.receiver.peer_scroll_scales =
                            defaults.peer_scroll_scales.clone();
                        model.draft.receiver.peer_natural_scroll =
                            defaults.peer_natural_scroll.clone();
                        let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                            corner_deadzone_px: Some(defaults.corner_deadzone_px),
                            edge_dwell_ms: Some(defaults.edge_dwell_ms),
                            edge_push_px: Some(defaults.edge_push_px),
                            pointer_scale_milli: Some(defaults.pointer_scale_milli),
                            peer_pointer_scales: Some(defaults.peer_pointer_scales.clone()),
                            peer_scroll_scales: Some(defaults.peer_scroll_scales.clone()),
                            peer_natural_scroll: Some(defaults.peer_natural_scroll.clone()),
                            ..Default::default()
                        }));
                    }
                });
            });
        });
        if !online {
            ui.add_space(SPACE_2);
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

    fn collect_text_rects(
        shape: &egui::Shape,
        texts: &mut Vec<(String, egui::Rect, egui::Color32)>,
    ) {
        match shape {
            egui::Shape::Text(text) => texts.push((
                text.galley.text().to_owned(),
                egui::Rect::from_min_size(text.pos, text.galley.size()),
                text.fallback_color,
            )),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_text_rects(shape, texts);
                }
            }
            _ => {}
        }
    }

    fn collect_rects(shape: &egui::Shape, rects: &mut Vec<egui::Rect>) {
        match shape {
            egui::Shape::Rect(rect) => rects.push(rect.rect),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_rects(shape, rects);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn per_device_speed_rows_fit_card_and_edit_without_checkbox() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let peer_a = "aa".repeat(16);
        let peer_b = "bb".repeat(16);
        let mut model = Model::default();
        model.server.status.peers = vec![
            limina_ipc::PeerView {
                peer_id: peer_a.clone(),
                name: "Workstation".to_owned(),
                address: None,
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            },
            limina_ipc::PeerView {
                peer_id: peer_b.clone(),
                name: "Laptop".to_owned(),
                address: None,
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            },
        ];
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1400.0));
        let render =
            |ctx: &egui::Context, model: &mut Model, events: Vec<egui::Event>, time: f64| {
                ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        time: Some(time),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                ui.set_width(560.0);
                                advanced_boundary_section(ui, model, &actions, true);
                            });
                        });
                    },
                )
            };
        let output = render(&ctx, &mut model, Vec::new(), 0.0);
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_text_rects(&clipped.shape, &mut texts);
        }
        assert!(
            !texts
                .iter()
                .any(|(text, _, _)| text.contains(t(Key::SettingsPeerPointerOverride))),
            "per-device speed must not require a Custom checkbox"
        );
        let mut speeds: Vec<_> = texts
            .iter()
            .filter(|(text, _, _)| text == "1.00×")
            .collect();
        speeds.sort_by(|a, b| {
            let a_top = a.1.top().round() as i32;
            let b_top = b.1.top().round() as i32;
            a_top
                .cmp(&b_top)
                .then_with(|| a.1.left().total_cmp(&b.1.left()))
        });
        assert_eq!(
            speeds.len(),
            5,
            "global pointer plus per-device pointer and scroll fields"
        );
        let card_inner_right = 560.0 - SPACE_4;
        for (_, rect, _color) in &speeds {
            assert!(
                rect.right() <= card_inner_right + 1.0,
                "speed field is clipped by the card: {rect:?} > {card_inner_right}"
            );
            assert!(rect.left() >= SPACE_4 - 1.0);
        }
        assert_eq!(speeds[0].2, ink());
        for (_, _, color) in &speeds[1..] {
            assert_eq!(*color, muted_tone());
        }
        assert!(
            speeds[1].1.left() < speeds[2].1.left(),
            "per-device pointer speed sits left of scroll speed"
        );
        assert!(
            !texts
                .iter()
                .any(|(text, _, _)| text.contains(Glyph::Refresh.ch())),
            "no reset control should appear before an override exists"
        );

        let modifiers = egui::Modifiers::default();
        let drag = |ctx: &egui::Context, model: &mut Model, center: egui::Pos2, start: f64| {
            let _ = render(ctx, model, vec![egui::Event::PointerMoved(center)], start);
            let _ = render(
                ctx,
                model,
                vec![
                    egui::Event::PointerMoved(center),
                    egui::Event::PointerButton {
                        pos: center,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers,
                    },
                ],
                start + 0.01,
            );
            for step in 1..=4 {
                let _ = render(
                    ctx,
                    model,
                    vec![egui::Event::PointerMoved(
                        center + egui::vec2(step as f32 * 10.0, 0.0),
                    )],
                    start + 0.01 + f64::from(step) * 0.01,
                );
            }
            let _ = render(
                ctx,
                model,
                vec![egui::Event::PointerButton {
                    pos: center + egui::vec2(40.0, 0.0),
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers,
                }],
                start + 0.06,
            );
        };
        drag(&ctx, &mut model, speeds[1].1.center(), 0.01);
        assert!(
            model
                .draft
                .receiver
                .peer_pointer_scales
                .contains_key(&peer_a),
            "dragging pointer speed should create a per-device override"
        );
        drag(&ctx, &mut model, speeds[2].1.center(), 0.08);
        assert!(
            model
                .draft
                .receiver
                .peer_scroll_scales
                .contains_key(&peer_a),
            "dragging scroll speed should create a per-device override"
        );

        let output = render(&ctx, &mut model, Vec::new(), 0.20);
        let mut rects = Vec::new();
        for clipped in &output.shapes {
            collect_rects(&clipped.shape, &mut rects);
        }
        let peer_row_center_y = speeds[1].1.center().y;
        let mut natural_toggles: Vec<_> = rects
            .into_iter()
            .filter(|rect| {
                (rect.width() - 20.0).abs() < 1.5
                    && (rect.height() - 20.0).abs() < 1.5
                    && (rect.center().y - peer_row_center_y).abs() < 2.5
                    && rect.left() < speeds[1].1.left()
            })
            .collect();
        natural_toggles.sort_by(|a, b| a.left().total_cmp(&b.left()));
        assert!(
            !natural_toggles.is_empty(),
            "natural scroll toggle should sit in the peer row left of the speed fields"
        );
        let natural_rect = natural_toggles[0];
        assert!(
            natural_rect.left() >= SPACE_4 - 1.0 && natural_rect.right() <= card_inner_right + 1.0,
            "natural toggle is clipped by the card: {natural_rect:?}"
        );
        let natural_center = natural_rect.center();
        let _ = render(
            &ctx,
            &mut model,
            vec![egui::Event::PointerMoved(natural_center)],
            0.21,
        );
        let _ = render(
            &ctx,
            &mut model,
            vec![
                egui::Event::PointerMoved(natural_center),
                egui::Event::PointerButton {
                    pos: natural_center,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers,
                },
            ],
            0.22,
        );
        let _ = render(
            &ctx,
            &mut model,
            vec![egui::Event::PointerButton {
                pos: natural_center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            }],
            0.23,
        );
        assert_eq!(
            model.draft.receiver.peer_natural_scroll.get(&peer_a),
            Some(&true),
            "clicking natural scroll should override only that peer"
        );

        let output = render(&ctx, &mut model, Vec::new(), 0.30);
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_text_rects(&clipped.shape, &mut texts);
        }
        let reset = texts
            .iter()
            .find(|(text, _, _)| text.contains(Glyph::Refresh.ch()))
            .map(|(_, rect, _)| rect.center())
            .expect("Reset control should appear for an overridden peer");
        let _ = render(
            &ctx,
            &mut model,
            vec![egui::Event::PointerMoved(reset)],
            0.31,
        );
        let _ = render(
            &ctx,
            &mut model,
            vec![
                egui::Event::PointerMoved(reset),
                egui::Event::PointerButton {
                    pos: reset,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers,
                },
            ],
            0.32,
        );
        let _ = render(
            &ctx,
            &mut model,
            vec![egui::Event::PointerButton {
                pos: reset,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            }],
            0.33,
        );
        assert!(
            !model
                .draft
                .receiver
                .peer_pointer_scales
                .contains_key(&peer_a)
                && !model
                    .draft
                    .receiver
                    .peer_scroll_scales
                    .contains_key(&peer_a)
                && !model
                    .draft
                    .receiver
                    .peer_natural_scroll
                    .contains_key(&peer_a),
            "clicking reset should clear all per-device overrides for that peer"
        );
    }

    #[test]
    fn watchdog_disabled_keeps_timeout_and_threshold_read_only() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let mut model = Model::default();
        model.draft.receiver.watchdog_enabled = false;
        model.draft.receiver.watchdog_timeout_ms = 2000;
        model.draft.receiver.watchdog_threshold = 6;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1200.0));
        let render =
            |ctx: &egui::Context, model: &mut Model, events: Vec<egui::Event>, time: f64| {
                ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        time: Some(time),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                ui.set_width(560.0);
                                conflict_and_watchdog_section(ui, model, &actions, true);
                            });
                        });
                    },
                )
            };
        let output = render(&ctx, &mut model, Vec::new(), 0.0);
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_text_rects(&clipped.shape, &mut texts);
        }
        let timeout_center = texts
            .iter()
            .find(|(text, _, _)| text == "2000 ms")
            .map(|(_, rect, _)| rect.center())
            .expect("watchdog timeout field exists");
        let modifiers = egui::Modifiers::default();
        let _ = render(
            &ctx,
            &mut model,
            vec![egui::Event::PointerMoved(timeout_center)],
            0.01,
        );
        let _ = render(
            &ctx,
            &mut model,
            vec![
                egui::Event::PointerMoved(timeout_center),
                egui::Event::PointerButton {
                    pos: timeout_center,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers,
                },
            ],
            0.02,
        );
        for step in 1..=3 {
            let _ = render(
                &ctx,
                &mut model,
                vec![egui::Event::PointerMoved(
                    timeout_center + egui::vec2(step as f32 * 12.0, 0.0),
                )],
                0.02 + f64::from(step) * 0.01,
            );
        }
        let _ = render(
            &ctx,
            &mut model,
            vec![egui::Event::PointerButton {
                pos: timeout_center + egui::vec2(36.0, 0.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            }],
            0.06,
        );
        assert_eq!(model.draft.receiver.watchdog_timeout_ms, 2000);
        assert_eq!(model.draft.receiver.watchdog_threshold, 6);
    }
}

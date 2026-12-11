use eframe::egui;
use limina_ipc::SettingsPatch;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, Lang, set_lang, t};
use crate::model::{Action, Model, parse_shortcuts};
use crate::settings::Settings;

use super::super::AgentApp;
use super::super::theme::*;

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
                if ui
                    .checkbox(&mut settings.autostart, t(Key::SettingsAutostart))
                    .changed()
                {
                    if let Err(err) = settings.set_autostart(settings.autostart) {
                        autostart_error = Some(err.to_string());
                    }
                    changed = true;
                }
                ui.add_space(8.0);
                if ui
                    .checkbox(&mut settings.auto_resume, t(Key::SettingsAutoResume))
                    .changed()
                {
                    changed = true;
                }
                ui.add_space(12.0);
                ui.label(label(t(Key::SettingsLanguage)));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .selectable_label(settings.lang() == Lang::Zh, "简体中文")
                        .clicked()
                    {
                        settings.language = "zh".to_owned();
                        set_lang(Lang::Zh);
                        let _ = actions.send(Action::LanguageChanged);
                        changed = true;
                    }
                    if ui
                        .selectable_label(settings.lang() == Lang::En, "English")
                        .clicked()
                    {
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
                    if ui
                        .checkbox(&mut focus_lock, t(Key::SettingsFocusLock))
                        .changed()
                    {
                        model.receiver.focus_lock = focus_lock;
                        let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                            focus_lock: Some(focus_lock),
                            ..Default::default()
                        }));
                    }
                    ui.add_space(10.0);
                    let mut remote_unlock = model.receiver.remote_unlock;
                    if ui
                        .checkbox(&mut remote_unlock, t(Key::SettingsRemoteUnlock))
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
                    ui.add_space(4.0);
                    egui::Frame::new()
                        .fill(CANVAS)
                        .stroke(egui::Stroke::new(1.5_f32, INK))
                        .corner_radius(0)
                        .inner_margin(egui::Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            let response = ui.add(
                                egui::TextEdit::singleline(&mut model.receiver.blocked_shortcuts)
                                    .hint_text(
                                        egui::RichText::new(t(
                                            Key::SettingsBlockedShortcutsExample,
                                        ))
                                        .color(MUTED),
                                    )
                                    .frame(false)
                                    .desired_width(f32::INFINITY),
                            );
                            if response.lost_focus() {
                                let shortcuts = parse_shortcuts(&model.receiver.blocked_shortcuts);
                                let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                                    blocked_shortcuts: Some(shortcuts),
                                    ..Default::default()
                                }));
                            }
                        });
                    ui.add_space(4.0);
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
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            if Self::secondary_button(ui, t(Key::NavStatus), 100.0).clicked() {
                let _ = actions.send(Action::Show);
            }
            if Self::ghost_button(ui, t(Key::CommonClose)).clicked() {
                let _ = actions.send(Action::Suspend);
                let _ = actions.send(Action::Hide);
            }
        });
        if !model.status.enabled {
            ui.add_space(10.0);
            ui.label(muted(t(Key::SettingsSuspendedNote), 11.0));
        }
        ui.add_space(10.0);
        ui.label(muted(
            i18n::format(Key::SettingsVersion, &[("version", VERSION)]),
            10.0,
        ));
    }
}

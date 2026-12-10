use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Lang, set_lang, t, tr};
use crate::model::{Action, Model};
use crate::settings::Settings;

use super::super::AgentApp;
use super::super::theme::*;

impl AgentApp {
    pub(crate) fn settings_view(
        ui: &mut egui::Ui,
        model: &Model,
        settings: &mut Settings,
        actions: &UnboundedSender<Action>,
    ) {
        ui.add_space(20.0);
        ui.label(display("Settings", 29.0));
        ui.add_space(6.0);
        ui.label(muted(
            "Control how Limina starts and how it resumes capture.",
            13.0,
        ));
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
                ui.label(label(tr("STARTUP", "启动")));
                ui.add_space(6.0);
                if ui
                    .checkbox(&mut settings.autostart, t("Start Limina at login"))
                    .changed()
                {
                    if let Err(err) = settings.set_autostart(settings.autostart) {
                        autostart_error = Some(err.to_string());
                    }
                    changed = true;
                }
                ui.add_space(8.0);
                if ui
                    .checkbox(&mut settings.auto_resume, t("Resume capture on launch"))
                    .changed()
                {
                    changed = true;
                }
                ui.add_space(12.0);
                ui.label(label(tr("LANGUAGE", "语言")));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .selectable_label(settings.lang() == Lang::Zh, "简体中文")
                        .clicked()
                    {
                        settings.language = "zh".to_owned();
                        set_lang(Lang::Zh);
                        changed = true;
                    }
                    if ui
                        .selectable_label(settings.lang() == Lang::En, "English")
                        .clicked()
                    {
                        settings.language = "en".to_owned();
                        set_lang(Lang::En);
                        changed = true;
                    }
                });
                ui.add_space(12.0);
                ui.label(muted(
                    "Autostart launches the tray and edge bridge only. The privileged daemon/helper stay off until explicit setup or a manual start.",
                    10.0,
                ));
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
        ui.horizontal(|ui| {
            if Self::secondary_button(ui, "Status", 100.0).clicked() {
                let _ = actions.send(Action::Show);
            }
            if Self::ghost_button(ui, "Close").clicked() {
                let _ = actions.send(Action::Suspend);
                let _ = actions.send(Action::Hide);
            }
        });
        if !model.status.enabled {
            ui.add_space(10.0);
            ui.label(muted(
                "Capture is suspended. Resume from Status after closing Settings.",
                11.0,
            ));
        }
        ui.add_space(10.0);
        ui.label(muted(format!("Limina v{VERSION}"), 10.0));
    }
}

use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, Lang, set_lang, t};
use crate::model::Action;
use crate::settings::Settings;
use crate::ui::AgentApp;
use crate::ui::theme::*;

pub(super) fn section(
    ui: &mut egui::Ui,
    settings: &mut Settings,
    actions: &UnboundedSender<Action>,
) -> bool {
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
            if AgentApp::checkbox(ui, &mut settings.autostart, t(Key::SettingsAutostart)).changed()
            {
                if let Err(err) = settings.set_autostart(settings.autostart) {
                    autostart_error = Some(err.to_string());
                }
                changed = true;
            }
            ui.add_space(8.0);
            if AgentApp::checkbox(ui, &mut settings.auto_resume, t(Key::SettingsAutoResume))
                .changed()
            {
                changed = true;
            }
            ui.add_space(12.0);
            ui.label(label(t(Key::SettingsLanguage)));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if AgentApp::choice(ui, settings.lang() == Lang::Zh, "简体中文").clicked() {
                    settings.language = "zh".to_owned();
                    set_lang(Lang::Zh);
                    let _ = actions.send(Action::LanguageChanged);
                    changed = true;
                }
                if AgentApp::choice(ui, settings.lang() == Lang::En, "English").clicked() {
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
    changed
}

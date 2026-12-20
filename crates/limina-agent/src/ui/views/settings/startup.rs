use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, Lang, set_lang, t};
use crate::model::Action;
use crate::settings::{CloseBehavior, Settings, ThemePreference};
use crate::ui::AgentApp;
use crate::ui::icons::{self, Glyph};
use crate::ui::theme::*;

pub(super) fn section(
    ui: &mut egui::Ui,
    settings: &mut Settings,
    actions: &UnboundedSender<Action>,
) -> bool {
    let mut changed = false;
    card_frame()
        .inner_margin(egui::Margin::same(SPACE_4 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            icons::label(
                ui,
                Glyph::Settings,
                t(Key::SettingsGroupGeneral),
                LABEL_SIZE,
                egui::FontId::new(LABEL_SIZE, semibold_family()),
                muted_tone(),
            );
            ui.add_space(6.0);
            let mut autostart = settings.autostart;
            if AgentApp::checkbox(ui, &mut autostart, t(Key::SettingsAutostart)).changed() {
                match settings.set_autostart(autostart) {
                    Ok(()) => changed = true,
                    Err(_) => ui.ctx().request_repaint(),
                }
            }
            ui.add_space(8.0);
            if AgentApp::checkbox(ui, &mut settings.auto_resume, t(Key::SettingsAutoResume))
                .changed()
            {
                changed = true;
            }
            ui.add_space(SPACE_3);
            AgentApp::setting_row(ui, t(Key::SettingsCloseBehavior), |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (behavior, key) in [
                        (CloseBehavior::Hide, Key::SettingsCloseHide),
                        (CloseBehavior::Ask, Key::SettingsCloseAsk),
                        (CloseBehavior::Quit, Key::SettingsCloseQuit),
                    ] {
                        if AgentApp::choice(ui, settings.close_behavior == behavior, t(key))
                            .clicked()
                            && settings.close_behavior != behavior
                        {
                            settings.close_behavior = behavior;
                            changed = true;
                        }
                    }
                });
            });
            ui.add_space(SPACE_3);
            AgentApp::setting_row(ui, t(Key::SettingsTheme), |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (preference, key) in [
                        (ThemePreference::System, Key::SettingsThemeSystem),
                        (ThemePreference::Light, Key::SettingsThemeLight),
                        (ThemePreference::Dark, Key::SettingsThemeDark),
                    ] {
                        if AgentApp::choice(ui, settings.theme == preference, t(key)).clicked()
                            && settings.theme != preference
                        {
                            settings.theme = preference;
                            changed = true;
                        }
                    }
                });
            });
            ui.add_space(SPACE_3);
            AgentApp::setting_row(ui, t(Key::SettingsLanguage), |ui| {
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
            });
            ui.add_space(14.0);
            if crate::ui::modals::danger_button_width(ui, t(Key::DialogQuit), ControlWidth::Wide)
                .clicked()
            {
                let _ = actions.send(Action::RequestExit);
            }
            if settings.autostart_error.is_some() {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(t(Key::SettingsAutostartFailed))
                        .size(SECONDARY_SIZE)
                        .color(error_tone()),
                );
            }
        });
    changed
}

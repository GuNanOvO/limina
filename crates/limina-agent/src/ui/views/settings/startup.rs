use limina_ipc::SettingsPatch;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, Lang, set_lang, t};
use crate::model::{Action, Model};
use crate::settings::{CloseBehavior, Settings, ThemePreference};
use crate::ui::AgentApp;
use crate::ui::icons::{self, Glyph};
use crate::ui::theme::*;
use limina_proto::ClipboardMode;

pub(super) fn section(
    ui: &mut egui::Ui,
    model: &mut Model,
    settings: &mut Settings,
    actions: &UnboundedSender<Action>,
    online: bool,
) -> bool {
    let mut changed = false;
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        icons::label(
            ui,
            Glyph::Palette,
            t(Key::SettingsGroupGeneral),
            LABEL_SIZE,
            egui::FontId::new(LABEL_SIZE, semibold_family()),
            muted_tone(),
        );
        ui.add_space(SPACE_2);
        let mut autostart = settings.autostart;
        if AgentApp::checkbox(ui, &mut autostart, t(Key::SettingsAutostart)).changed() {
            match settings.set_autostart(autostart) {
                Ok(()) => changed = true,
                Err(_) => ui.ctx().request_repaint(),
            }
        }
        ui.add_space(SPACE_2);
        if AgentApp::checkbox(ui, &mut settings.auto_resume, t(Key::SettingsAutoResume)).changed() {
            changed = true;
        }
        ui.add_space(SPACE_2);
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
        ui.add_space(SPACE_3);
        let hard_disabled = model.server.status.clipboard_hard_disabled;
        let mut clipboard_mode = model.draft.receiver.clipboard_mode;
        let clipboard_label = match clipboard_mode {
            ClipboardMode::All => t(Key::SettingsClipboardModeAll),
            ClipboardMode::TextAndImage => t(Key::SettingsClipboardModeTextImage),
            ClipboardMode::Off => t(Key::SettingsClipboardModeOff),
        };
        AgentApp::setting_row(ui, t(Key::SettingsClipboardMode), |ui| {
            ui.add_enabled_ui(online && !hard_disabled, |ui| {
                ui.scope(|ui| {
                    AgentApp::style_combo(ui);
                    ui.spacing_mut().button_padding = ControlSize::Standard.padding();
                    ui.spacing_mut().interact_size.y = ControlSize::Standard.height();
                    egui::ComboBox::from_id_salt("clipboard-mode")
                        .selected_text(clipboard_label)
                        .width(160.0)
                        .icon(icons::combo_icon)
                        .show_ui(ui, |ui| {
                            AgentApp::style_combo(ui);
                            for (mode, label) in [
                                (ClipboardMode::All, t(Key::SettingsClipboardModeAll)),
                                (
                                    ClipboardMode::TextAndImage,
                                    t(Key::SettingsClipboardModeTextImage),
                                ),
                                (ClipboardMode::Off, t(Key::SettingsClipboardModeOff)),
                            ] {
                                if AgentApp::choice(ui, clipboard_mode == mode, label).clicked() {
                                    clipboard_mode = mode;
                                }
                            }
                        });
                });
            });
        });
        if clipboard_mode != model.draft.receiver.clipboard_mode {
            model.draft.receiver.clipboard_mode = clipboard_mode;
            let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                clipboard_mode: Some(clipboard_mode),
                ..Default::default()
            }));
        }
        if hard_disabled {
            ui.add_space(SPACE_1);
            ui.label(muted(t(Key::SettingsClipboardHardDisabled), SECONDARY_SIZE));
        }
        ui.add_space(SPACE_3);
        AgentApp::setting_row(ui, t(Key::SettingsCloseBehavior), |ui| {
            ui.horizontal_wrapped(|ui| {
                for (behavior, key) in [
                    (CloseBehavior::Hide, Key::SettingsCloseHide),
                    (CloseBehavior::Ask, Key::SettingsCloseAsk),
                    (CloseBehavior::Quit, Key::SettingsCloseQuit),
                ]
                .into_iter()
                .rev()
                {
                    if AgentApp::choice(ui, settings.close_behavior == behavior, t(key)).clicked()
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
                ]
                .into_iter()
                .rev()
                {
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
        if settings.autostart_error.is_some() {
            ui.add_space(SPACE_2);
            ui.label(
                egui::RichText::new(t(Key::SettingsAutostartFailed))
                    .size(SECONDARY_SIZE)
                    .color(error_tone()),
            );
        }
    });
    changed
}

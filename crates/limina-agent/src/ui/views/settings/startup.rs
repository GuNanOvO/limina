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
        ui.add_space(SPACE_2);
        let mut shake_to_locate = model.draft.receiver.shake_to_locate;
        let shake_changed = ui
            .add_enabled_ui(online, |ui| {
                AgentApp::checkbox(ui, &mut shake_to_locate, t(Key::SettingsShakeToLocate))
                    .changed()
            })
            .inner;
        if shake_changed {
            model.draft.receiver.shake_to_locate = shake_to_locate;
            let _ = actions.send(Action::UpdateSettings(SettingsPatch {
                shake_to_locate: Some(shake_to_locate),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Lang, text};
    use crate::model::{Action, Model};
    use crate::settings::Settings;
    use tokio::sync::mpsc::unbounded_channel;

    fn collect_text_centers(shape: &egui::Shape, texts: &mut Vec<(String, egui::Pos2)>) {
        match shape {
            egui::Shape::Text(text) => texts.push((
                icons::strip_label(text.galley.text()).to_owned(),
                text.pos + text.galley.size() / 2.0,
            )),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_text_centers(shape, texts);
                }
            }
            _ => {}
        }
    }

    fn frame(
        ctx: &egui::Context,
        screen: egui::Rect,
        model: &mut Model,
        settings: &mut Settings,
        actions: &UnboundedSender<Action>,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        let _ = section(ui, model, settings, actions, true);
                    });
                });
            },
        )
    }

    #[test]
    fn shake_to_locate_checkbox_sends_patch() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1800.0));
        let mut model = Model::default();
        let mut settings = Settings::default();
        let (actions, mut received) = unbounded_channel();
        let labels = [
            text(Lang::En, Key::SettingsShakeToLocate),
            text(Lang::Zh, Key::SettingsShakeToLocate),
        ];
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = frame(
                &ctx,
                screen,
                &mut model,
                &mut settings,
                &actions,
                Vec::new(),
            );
            centers.clear();
            for clipped in &output.shapes {
                collect_text_centers(&clipped.shape, &mut centers);
            }
        }
        let position = centers
            .iter()
            .find(|(label, _)| labels.contains(&label.as_str()))
            .map(|(_, center)| *center)
            .expect("shake-to-locate label");
        let modifiers = egui::Modifiers::default();
        let _ = frame(
            &ctx,
            screen,
            &mut model,
            &mut settings,
            &actions,
            vec![egui::Event::PointerMoved(position)],
        );
        let _ = frame(
            &ctx,
            screen,
            &mut model,
            &mut settings,
            &actions,
            vec![egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers,
            }],
        );
        let _ = frame(
            &ctx,
            screen,
            &mut model,
            &mut settings,
            &actions,
            vec![egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            }],
        );
        assert!(!model.draft.receiver.shake_to_locate);
        match received.try_recv() {
            Ok(Action::UpdateSettings(patch)) => {
                assert_eq!(patch.shake_to_locate, Some(false));
                assert_eq!(patch.visual_cues, None);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
}

use std::path::Path;

use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{Action, Model};

use super::super::AgentApp;
use super::super::icons::{self, Glyph};
use super::super::theme::*;

fn brand_texture(ctx: &egui::Context) -> egui::TextureHandle {
    let id = egui::Id::new("limina-about-icon");
    if let Some(texture) = ctx.data(|data| data.get_temp::<egui::TextureHandle>(id)) {
        return texture;
    }
    let icon = crate::tray::window_icon();
    let image = egui::ColorImage::from_rgba_unmultiplied(
        [icon.width as usize, icon.height as usize],
        &icon.rgba,
    );
    let texture = ctx.load_texture("limina-about-icon", image, egui::TextureOptions::LINEAR);
    ctx.data_mut(|data| data.insert_temp(id, texture.clone()));
    texture
}

pub(crate) fn about_view(
    ui: &mut egui::Ui,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    log_path: &Path,
) {
    ui.add_space(SPACE_5);
    ui.label(type_text(TypeRole::PageTitle, t(Key::AboutTitle)));
    ui.add_space(SPACE_2);
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let texture = brand_texture(ui.ctx());
            ui.image((texture.id(), egui::vec2(64.0, 64.0)));
            ui.add_space(SPACE_2);
            ui.vertical(|ui| {
                ui.label(type_text(TypeRole::SectionTitle, t(Key::AppTitle)));
                ui.label(body(t(Key::AboutDescription)));
                ui.add_space(SPACE_1);
                ui.label(secondary(i18n::format(
                    Key::AboutVersion,
                    &[("version", VERSION)],
                )));
            });
        });
        ui.add_space(SPACE_2);
        if AgentApp::secondary_button_width_enabled(
            ui,
            icons::with_text(Glyph::Copy, t(Key::AboutCopyVersion)),
            ControlWidth::Wide,
            true,
        )
        .clicked()
        {
            ui.ctx().copy_text(format!("Limina {VERSION}"));
            model.notice = Some(t(Key::AboutVersionCopied).to_owned());
        }
    });

    ui.add_space(SPACE_3);
    let check = model.update_check.clone();
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(label(t(Key::AboutUpdateTitle)));
        ui.add_space(SPACE_2);
        match &check {
            crate::update::UpdateCheckState::Idle => {}
            crate::update::UpdateCheckState::Checking => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(secondary(t(Key::AboutChecking)));
                });
            }
            crate::update::UpdateCheckState::UpToDate { latest } => {
                ui.label(body(i18n::format(
                    Key::AboutUpdateUpToDate,
                    &[("version", latest)],
                )));
            }
            crate::update::UpdateCheckState::Available { latest, url, notes } => {
                ui.label(semibold(
                    i18n::format(Key::AboutUpdateAvailable, &[("version", latest)]),
                    BODY_SIZE,
                ));
                if !notes.trim().is_empty() {
                    ui.add_space(SPACE_2);
                    ui.label(label(t(Key::AboutUpdateNotes)));
                    egui::Frame::new()
                        .fill(canvas())
                        .stroke(egui::Stroke::new(1.0_f32, border()))
                        .inner_margin(egui::Margin::same(SPACE_2 as i8))
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .max_height(150.0)
                                .show(ui, |ui| {
                                    ui.scope(|ui| {
                                        ui.style_mut().interaction.selectable_labels = true;
                                        ui.add(egui::Label::new(secondary(notes.clone())).wrap());
                                    });
                                });
                        });
                }
                ui.add_space(SPACE_2);
                if AgentApp::primary_button_width_enabled(
                    ui,
                    icons::with_text(Glyph::Download, t(Key::AboutOpenDownload)),
                    ControlWidth::Wide,
                    true,
                )
                .clicked()
                {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(url.clone()));
                }
            }
            crate::update::UpdateCheckState::Failed(error) => {
                ui.label(
                    egui::RichText::new(error)
                        .size(SECONDARY_SIZE)
                        .color(error_tone()),
                );
            }
        }
        ui.add_space(SPACE_2);
        let checking = matches!(check, crate::update::UpdateCheckState::Checking);
        if AgentApp::secondary_button_width_enabled(
            ui,
            icons::with_text(Glyph::Refresh, t(Key::AboutCheckUpdate)),
            ControlWidth::Wide,
            !checking,
        )
        .clicked()
        {
            let _ = actions.send(Action::CheckForUpdate);
        }
    });

    ui.add_space(SPACE_3);
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(label(t(Key::AboutLicenseTitle)));
        ui.add_space(SPACE_1);
        ui.label(body(t(Key::AboutLicenseDetail)));
    });

    ui.add_space(SPACE_3);
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(label(t(Key::AboutDiagnosticsTitle)));
        ui.add_space(SPACE_2);
        AgentApp::aligned_row_wrapped(ui, ControlSize::Standard.height(), |ui| {
            if AgentApp::secondary_button_width_enabled(
                ui,
                icons::with_text(Glyph::Wrench, t(Key::AboutOpenDiagnostics)),
                ControlWidth::Wide,
                true,
            )
            .clicked()
            {
                model.diagnostics_open = true;
                model.node_log_tail = None;
                model.node_log_loading = true;
                let _ = actions.send(Action::LoadNodeLog);
            }
            if AgentApp::secondary_button_width_enabled(
                ui,
                icons::with_text(Glyph::FolderOpen, t(Key::AboutOpenLogFolder)),
                ControlWidth::Wide,
                true,
            )
            .clicked()
            {
                let directory = log_path
                    .parent()
                    .filter(|path| !path.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                if let Err(err) = crate::platform::diagnostics::open_path(directory) {
                    model.error = Some(i18n::format(
                        Key::DiagnosticsOpenFailed,
                        &[("error", &err.to_string())],
                    ));
                }
            }
        });
    });

    ui.add_space(SPACE_3);
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(label(t(Key::AboutCreditsTitle)));
        ui.add_space(SPACE_1);
        ui.label(body(t(Key::AboutCredits)));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn about_frame(
        ctx: &egui::Context,
        screen: egui::Rect,
        model: &mut Model,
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
                        about_view(ui, model, actions, Path::new("limina-agent.log"));
                    });
                });
            },
        )
    }

    #[test]
    fn idle_about_check_update_is_manual_and_uses_full_version() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1100.0));
        let mut model = Model::default();
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = about_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers.clear();
            for clipped in &output.shapes {
                collect_text_centers(&clipped.shape, &mut centers);
            }
        }
        let texts: Vec<&str> = centers.iter().map(|(text, _)| text.as_str()).collect();
        assert!(texts.iter().any(|text| text.contains(VERSION)));
        let check = [
            i18n::text(i18n::Lang::En, Key::AboutCheckUpdate),
            i18n::text(i18n::Lang::Zh, Key::AboutCheckUpdate),
        ];
        let check_pos = centers
            .iter()
            .filter(|(text, _)| check.contains(&text.as_str()))
            .map(|(_, center)| *center)
            .next()
            .expect("About Check for updates button missing");
        assert!(
            received.try_recv().is_err(),
            "opening About must not start a network check"
        );
        let modifiers = egui::Modifiers::default();
        let _ = about_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(check_pos)],
        );
        let _ = about_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerButton {
                pos: check_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers,
            }],
        );
        let _ = about_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerButton {
                pos: check_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            }],
        );
        assert!(matches!(received.try_recv(), Ok(Action::CheckForUpdate)));
    }
}

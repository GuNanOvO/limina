mod receiver;
pub(crate) mod shortcuts;
mod startup;

use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{Action, Model, ReceiverSettings};
use crate::settings::Settings;

use super::super::AgentApp;
use super::super::icons::{self, Glyph};
use super::super::theme::*;

impl AgentApp {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn settings_view(
        ui: &mut egui::Ui,
        model: &mut Model,
        settings: &mut Settings,
        actions: &UnboundedSender<Action>,
        ctx: &egui::Context,
        system_dark: bool,
        shortcuts_modal_open: &mut bool,
        shortcut_snapshot: &mut Option<ReceiverSettings>,
    ) {
        ui.add_space(SPACE_5);
        ui.label(type_text(TypeRole::PageTitle, t(Key::SettingsTitle)));
        ui.add_space(SPACE_2);
        let online = model.link_error.is_none() && !model.server.status.local_peer_id.is_empty();

        if startup::section(ui, model, settings, actions, online) {
            settings.apply_language();
            AgentApp::apply_theme(ctx, settings.theme, system_dark);
            let _ = settings.save();
        }
        ui.add_space(SPACE_3);
        receiver::sharing_shortcuts_section(
            ui,
            model,
            actions,
            online,
            shortcuts_modal_open,
            shortcut_snapshot,
        );
        ui.add_space(SPACE_3);
        receiver::security_section(ui, model, actions, online);
        ui.add_space(SPACE_3);

        let advanced_key = egui::Id::new("limina-settings-advanced-open");
        let mut advanced_open = ui
            .ctx()
            .data(|data| data.get_temp::<bool>(advanced_key).unwrap_or(false));
        let header_height = ControlSize::Compact.height() + 2.0 * SPACE_2;
        let (header_rect, toggle) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), header_height),
            egui::Sense::click(),
        );
        toggle.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::Button,
                ui.is_enabled(),
                advanced_open,
                t(Key::SettingsGroupAdvanced),
            )
        });
        let painter = ui.painter();
        painter.rect_filled(header_rect, RECT_RADIUS, card_bg());
        let border_color = if toggle.hovered() || toggle.has_focus() {
            hover_border()
        } else {
            border()
        };
        painter.rect_stroke(
            header_rect,
            RECT_RADIUS,
            egui::Stroke::new(HAIRLINE, border_color),
            egui::StrokeKind::Inside,
        );
        let icons_left = header_rect.left() + SPACE_4;
        icons::paint(
            painter,
            egui::pos2(icons_left + icons::SIZE / 2.0, header_rect.center().y),
            Glyph::Settings,
            icons::SIZE,
            muted_tone(),
        );
        let title = painter.layout_no_wrap(
            t(Key::SettingsGroupAdvanced).to_owned(),
            egui::FontId::new(LABEL_SIZE, semibold_family()),
            muted_tone(),
        );
        painter.galley(
            egui::pos2(
                icons_left + icons::SIZE + SPACE_2,
                header_rect.center().y - title.size().y / 2.0,
            ),
            title,
            muted_tone(),
        );
        let caret = if advanced_open {
            Glyph::CaretUp
        } else {
            Glyph::CaretDown
        };
        icons::paint(
            painter,
            egui::pos2(
                header_rect.right() - SPACE_4 - icons::SMALL / 2.0,
                header_rect.center().y,
            ),
            caret,
            icons::SMALL,
            muted_tone(),
        );
        if toggle.has_focus() {
            crate::ui::theme::paint_focus_ring(ui, &toggle);
        }
        if toggle.clicked() {
            advanced_open = !advanced_open;
            ui.ctx()
                .data_mut(|data| data.insert_temp(advanced_key, advanced_open));
        }
        if advanced_open {
            ui.add_space(SPACE_3);
            receiver::conflict_and_watchdog_section(ui, model, actions, online);
            ui.add_space(SPACE_3);
            receiver::advanced_boundary_section(ui, model, actions, online);
        }
        if model.server.status.capture != "on" {
            ui.add_space(SPACE_3);
            if let Some(action) = AgentApp::notice_row(
                ui,
                TypeRole::BodyMuted,
                t(Key::SettingsSuspendedNote),
                online.then_some(t(Key::TrayResumeCapture)),
            ) && action.clicked()
            {
                let _ = actions.send(Action::Resume);
            }
        }
        ui.add_space(SPACE_3);
        AgentApp::aligned_row(ui, ControlSize::Standard.height(), |ui| {
            if crate::ui::modals::danger_button_width(
                ui,
                icons::with_text(Glyph::SignOut, t(Key::DialogQuit)),
                ControlWidth::Regular,
            )
            .clicked()
            {
                let _ = actions.send(Action::RequestExit);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_texts(shape: &egui::Shape, texts: &mut Vec<(String, egui::Rect)>) {
        match shape {
            egui::Shape::Text(text) => texts.push((
                text.galley.text().to_owned(),
                egui::Rect::from_min_size(text.pos, text.galley.size()),
            )),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_texts(shape, texts);
                }
            }
            _ => {}
        }
    }

    fn settings_frame(
        ctx: &egui::Context,
        screen: egui::Rect,
        model: &mut Model,
        settings: &mut Settings,
        actions: &UnboundedSender<Action>,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let mut shortcuts_open = false;
        let mut snapshot = None;
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        AgentApp::settings_view(
                            ui,
                            model,
                            settings,
                            actions,
                            ctx,
                            false,
                            &mut shortcuts_open,
                            &mut snapshot,
                        );
                    });
                });
            },
        )
    }

    #[test]
    fn advanced_options_expand_in_place_and_align_with_basic_cards() {
        crate::i18n::set_lang(crate::i18n::Lang::En);
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let mut model = Model::default();
        model.server.status.local_peer_id = "01".repeat(16);
        model.server.status.connected = true;
        model.server.status.capture = "on".to_owned();
        model.server.status.capture_effective = true;
        let mut settings = Settings::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 3200.0));

        let _ = settings_frame(
            &ctx,
            screen,
            &mut model,
            &mut settings,
            &actions,
            Vec::new(),
        );
        let output = settings_frame(
            &ctx,
            screen,
            &mut model,
            &mut settings,
            &actions,
            Vec::new(),
        );
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_texts(&clipped.shape, &mut texts);
        }
        let header_label = t(Key::SettingsGroupAdvanced);
        assert!(
            !texts
                .iter()
                .any(|(text, _)| text.contains(t(Key::SettingsAdvancedBoundary))),
            "advanced cards stay collapsed by default"
        );
        let header_center = texts
            .iter()
            .find(|(text, _)| text == header_label)
            .map(|(_, rect)| rect.center())
            .expect("advanced options header");

        let modifiers = egui::Modifiers::default();
        let _ = settings_frame(
            &ctx,
            screen,
            &mut model,
            &mut settings,
            &actions,
            vec![egui::Event::PointerMoved(header_center)],
        );
        let _ = settings_frame(
            &ctx,
            screen,
            &mut model,
            &mut settings,
            &actions,
            vec![
                egui::Event::PointerMoved(header_center),
                egui::Event::PointerButton {
                    pos: header_center,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers,
                },
            ],
        );
        let output = settings_frame(
            &ctx,
            screen,
            &mut model,
            &mut settings,
            &actions,
            vec![egui::Event::PointerButton {
                pos: header_center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            }],
        );
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_texts(&clipped.shape, &mut texts);
        }
        let boundary = texts
            .iter()
            .find(|(text, _)| text.contains(t(Key::SettingsAdvancedBoundary)))
            .expect("expanded boundary card");
        let input_policy = texts
            .iter()
            .find(|(text, _)| text.contains(t(Key::SettingsInputPolicy)))
            .expect("expanded input policy card");
        let general = texts
            .iter()
            .find(|(text, _)| text.contains(t(Key::SettingsGroupGeneral)))
            .expect("basic card header");
        assert!(
            (general.1.left() - boundary.1.left()).abs() <= 0.5,
            "advanced card is indented relative to basic card: basic={:?} advanced={:?}",
            general.1,
            boundary.1
        );
        assert!(
            (general.1.left() - input_policy.1.left()).abs() <= 0.5,
            "advanced input card is indented: basic={:?} advanced={:?}",
            general.1,
            input_policy.1
        );
    }
}

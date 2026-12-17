use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{Action, Model, View};

use super::AgentApp;
use super::theme::{
    BODY_SIZE, LABEL_SIZE, SECONDARY_SIZE, VERSION, accent, accent_dark, accent_soft, canvas,
    card_bg, display_family, divider, focus_ring, ink, muted_tone, on_accent, paint_focus_ring,
    semibold_family, topbar,
};

impl AgentApp {
    pub(crate) fn public_network_warning(
        ui: &mut egui::Ui,
        model: &Model,
        actions: &UnboundedSender<Action>,
    ) {
        if !model.public_network {
            return;
        }
        egui::Frame::new()
            .fill(card_bg())
            .stroke(egui::Stroke::new(1.5_f32, accent()))
            .corner_radius(0)
            .inner_margin(egui::Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    egui::RichText::new(t(Key::StatusPublicNetworkWarning))
                        .size(BODY_SIZE)
                        .color(ink()),
                );
                ui.add_space(8.0);
                if Self::secondary_button(ui, t(Key::StatusOpenNetworkSettings), 190.0).clicked() {
                    let _ = actions.send(Action::OpenNetworkSettings);
                }
            });
    }

    pub(crate) fn title_bar(
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        model: &Model,
        actions: &UnboundedSender<Action>,
        native_wayland: bool,
    ) {
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), 36.0),
            egui::Sense::click_and_drag(),
        );
        ui.painter().rect_filled(rect, 0.0, topbar());
        ui.painter().text(
            egui::pos2(rect.left() + 2.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            "LIMINA",
            egui::FontId::new(LABEL_SIZE, display_family()),
            ink(),
        );
        let mode = if !crate::model::service_online(model) {
            t(Key::TitleServiceOffline)
        } else if model.server.status.capture != "on" {
            t(Key::TitleCapturePaused)
        } else {
            t(Key::TitleSessionActive)
        };
        ui.painter().text(
            egui::pos2(rect.left() + 64.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            mode,
            egui::FontId::new(LABEL_SIZE, semibold_family()),
            muted_tone(),
        );
        if response.drag_started() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        ui.painter().text(
            egui::pos2(rect.right() - 118.0, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            i18n::format(Key::AppVersion, &[("version", VERSION)]),
            egui::FontId::new(SECONDARY_SIZE, semibold_family()),
            muted_tone(),
        );
        let button = 36.0;
        let close_rect = egui::Rect::from_min_size(
            egui::pos2(rect.right() - button, rect.top()),
            egui::vec2(button, button),
        );
        let min_rect = close_rect.translate(egui::vec2(-button, 0.0));
        let close = ui.interact(
            close_rect,
            egui::Id::new("window-close"),
            egui::Sense::click(),
        );
        let minimize = (!native_wayland && model.tray_available).then(|| {
            ui.interact(
                min_rect,
                egui::Id::new("window-minimize"),
                egui::Sense::click(),
            )
        });
        close.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                true,
                crate::i18n::text(crate::i18n::lang(), Key::TrayQuitAgent),
            )
        });
        if let Some(minimize) = minimize.as_ref() {
            minimize.widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Minimize")
            });
        }
        if close.hovered() || close.has_focus() {
            ui.painter().rect_filled(close_rect, 0.0, accent());
        }
        if minimize
            .as_ref()
            .is_some_and(|response| response.hovered() || response.has_focus())
        {
            ui.painter().rect_filled(min_rect, 0.0, ink());
        }
        paint_focus_ring(ui, &close);
        if let Some(minimize) = minimize.as_ref() {
            paint_focus_ring(ui, minimize);
        }
        let stroke = if close.hovered() || close.has_focus() {
            egui::Stroke::new(1.5_f32, canvas())
        } else {
            egui::Stroke::new(1.5_f32, ink())
        };
        let c = close_rect.center();
        ui.painter().line_segment(
            [
                egui::pos2(c.x - 5.0, c.y - 5.0),
                egui::pos2(c.x + 5.0, c.y + 5.0),
            ],
            stroke,
        );
        ui.painter().line_segment(
            [
                egui::pos2(c.x + 5.0, c.y - 5.0),
                egui::pos2(c.x - 5.0, c.y + 5.0),
            ],
            stroke,
        );
        if let Some(minimize) = minimize.as_ref() {
            let m = min_rect.center();
            ui.painter().line_segment(
                [egui::pos2(m.x - 5.0, m.y), egui::pos2(m.x + 5.0, m.y)],
                egui::Stroke::new(1.5_f32, if minimize.hovered() { canvas() } else { ink() }),
            );
        }
        ui.painter().line_segment(
            [
                egui::pos2(rect.left(), rect.bottom()),
                egui::pos2(rect.right(), rect.bottom()),
            ],
            egui::Stroke::new(1.0_f32, divider()),
        );
        if close.clicked() {
            let _ = actions.send(Action::RequestQuit);
        }
        if minimize.as_ref().is_some_and(|response| {
            response.clicked()
                || (response.has_focus()
                    && ui.input(|input| {
                        input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
                    }))
        }) {
            let _ = actions.send(Action::Minimize);
        }
        if close.has_focus()
            && ui.input(|input| {
                input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
            })
        {
            let _ = actions.send(Action::RequestQuit);
        }
    }
    pub(crate) fn card() -> egui::Frame {
        egui::Frame::new()
            .fill(card_bg())
            .stroke(egui::Stroke::new(1.0_f32, divider()))
            .corner_radius(0)
            .inner_margin(egui::Margin::symmetric(18, 16))
    }

    pub(crate) fn primary_button(
        ui: &mut egui::Ui,
        text: impl Into<String>,
        min_width: f32,
    ) -> egui::Response {
        Self::primary_button_enabled(ui, text, min_width, true)
    }

    pub(crate) fn primary_button_enabled(
        ui: &mut egui::Ui,
        text: impl Into<String>,
        min_width: f32,
        enabled: bool,
    ) -> egui::Response {
        let response = ui
            .scope(|ui| {
                let mut visuals = ui.visuals().clone();
                visuals.widgets.inactive.bg_fill = accent();
                visuals.widgets.inactive.weak_bg_fill = accent();
                visuals.widgets.inactive.bg_stroke = egui::Stroke::new(2.0_f32, accent());
                visuals.widgets.inactive.fg_stroke = egui::Stroke::new(2.0_f32, on_accent());
                visuals.widgets.hovered.bg_fill = ink();
                visuals.widgets.hovered.weak_bg_fill = ink();
                visuals.widgets.hovered.bg_stroke = egui::Stroke::new(2.0_f32, ink());
                visuals.widgets.hovered.fg_stroke = egui::Stroke::new(2.0_f32, canvas());
                visuals.widgets.active.bg_fill = accent_dark();
                visuals.widgets.active.weak_bg_fill = accent_dark();
                visuals.widgets.active.bg_stroke = egui::Stroke::new(3.0_f32, focus_ring());
                visuals.widgets.active.fg_stroke = egui::Stroke::new(2.0_f32, canvas());
                ui.style_mut().visuals = visuals;
                ui.add_enabled(
                    enabled,
                    egui::Button::new(
                        egui::RichText::new(text)
                            .family(semibold_family())
                            .size(BODY_SIZE),
                    )
                    .corner_radius(0)
                    .min_size(egui::vec2(min_width, 40.0)),
                )
            })
            .inner;
        paint_focus_ring(ui, &response);
        response
    }

    pub(crate) fn secondary_button(
        ui: &mut egui::Ui,
        text: impl Into<String>,
        min_width: f32,
    ) -> egui::Response {
        Self::secondary_button_enabled(ui, text, min_width, true)
    }

    pub(crate) fn secondary_button_enabled(
        ui: &mut egui::Ui,
        text: impl Into<String>,
        min_width: f32,
        enabled: bool,
    ) -> egui::Response {
        let response = ui.add_enabled(
            enabled,
            egui::Button::new(
                egui::RichText::new(text)
                    .family(semibold_family())
                    .size(BODY_SIZE),
            )
            .corner_radius(0)
            .min_size(egui::vec2(min_width, 40.0)),
        );
        paint_focus_ring(ui, &response);
        response
    }

    pub(crate) fn list_button(
        ui: &mut egui::Ui,
        text: impl Into<String>,
        selected: bool,
    ) -> egui::Response {
        let display = text.into();
        let response = ui
            .scope(|ui| {
                let mut visuals = ui.visuals().clone();
                visuals.selection.bg_fill = accent_soft();
                visuals.selection.stroke = egui::Stroke::new(2.0_f32, ink());
                visuals.widgets.inactive.bg_fill = card_bg();
                visuals.widgets.inactive.weak_bg_fill = card_bg();
                visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.5_f32, ink());
                visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.5_f32, ink());
                visuals.widgets.hovered.bg_fill = accent_soft();
                visuals.widgets.hovered.weak_bg_fill = accent_soft();
                visuals.widgets.hovered.bg_stroke = egui::Stroke::new(2.0_f32, accent());
                visuals.widgets.hovered.fg_stroke = egui::Stroke::new(2.0_f32, ink());
                visuals.widgets.active.bg_fill = accent_soft();
                visuals.widgets.active.weak_bg_fill = accent_soft();
                visuals.widgets.active.bg_stroke = egui::Stroke::new(3.0_f32, focus_ring());
                visuals.widgets.active.fg_stroke = egui::Stroke::new(2.0_f32, ink());
                ui.style_mut().visuals = visuals;
                let button = egui::Button::new(
                    egui::RichText::new(display)
                        .family(semibold_family())
                        .size(BODY_SIZE),
                )
                .selected(selected)
                .corner_radius(0)
                .min_size(egui::vec2(ui.available_width(), 40.0));
                let button = if selected {
                    button.stroke(egui::Stroke::new(3.0_f32, accent()))
                } else {
                    button
                };
                ui.add(button)
            })
            .inner;
        if selected {
            ui.painter().text(
                egui::pos2(response.rect.left() + 8.0, response.rect.center().y),
                egui::Align2::LEFT_CENTER,
                "✓",
                egui::FontId::proportional(BODY_SIZE),
                accent_dark(),
            );
        }
        paint_focus_ring(ui, &response);
        response
    }

    pub(crate) fn borderless_button(
        ui: &mut egui::Ui,
        text: egui::RichText,
        min_size: egui::Vec2,
    ) -> egui::Response {
        let response = ui
            .scope(|ui| {
                ui.style_mut().visuals = borderless_visuals(ui.visuals().clone());
                ui.spacing_mut().button_padding = egui::vec2(6.0, 3.0);
                ui.add(
                    egui::Button::new(text)
                        .frame_when_inactive(false)
                        .corner_radius(0)
                        .min_size(min_size),
                )
            })
            .inner;
        paint_focus_ring(ui, &response);
        response
    }

    pub(crate) fn style_combo(ui: &mut egui::Ui) {
        ui.style_mut().visuals = combo_visuals(ui.visuals().clone());
    }

    pub(crate) fn ghost_button(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
        let response = ui
            .scope(|ui| {
                let mut visuals = ui.visuals().clone();
                visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, muted_tone());
                visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, ink());
                visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, accent_dark());
                ui.style_mut().visuals = visuals;
                ui.add(
                    egui::Button::new(
                        egui::RichText::new(text)
                            .family(semibold_family())
                            .size(BODY_SIZE),
                    )
                    .frame(false)
                    .min_size(egui::vec2(0.0, 40.0)),
                )
            })
            .inner;
        paint_focus_ring(ui, &response);
        response
    }

    pub(crate) fn checkbox(ui: &mut egui::Ui, checked: &mut bool, text: &str) -> egui::Response {
        let font = egui::FontId::proportional(BODY_SIZE);
        let galley = ui
            .painter()
            .layout_no_wrap(text.to_owned(), font.clone(), ink());
        let width = ui.available_width();
        let height = (galley.size().y + 12.0).max(32.0);
        let (rect, mut response) =
            ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled(), *checked, text)
        });
        let box_rect = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 11.0, rect.center().y),
            egui::vec2(20.0, 20.0),
        );
        let hovered = response.hovered();
        let fill = if *checked {
            accent()
        } else if hovered {
            accent_soft()
        } else {
            card_bg()
        };
        let stroke_color = if *checked || hovered { accent() } else { ink() };
        let stroke_width: f32 = if *checked || hovered { 2.5 } else { 1.5 };
        let painter = ui.painter();
        painter.rect_filled(box_rect, 0.0, fill);
        painter.rect_stroke(
            box_rect,
            0.0,
            egui::Stroke::new(stroke_width, stroke_color),
            egui::StrokeKind::Inside,
        );
        if *checked {
            let points = vec![
                egui::pos2(box_rect.left() + 4.0, box_rect.center().y),
                egui::pos2(box_rect.left() + 8.5, box_rect.bottom() - 5.0),
                egui::pos2(box_rect.right() - 4.0, box_rect.top() + 5.0),
            ];
            painter.add(egui::Shape::line(
                points,
                egui::Stroke::new(2.5_f32, on_accent()),
            ));
        }
        painter.galley(
            egui::pos2(rect.left() + 30.0, rect.center().y - galley.size().y / 2.0),
            galley,
            ink(),
        );
        if response.has_focus() {
            ui.painter().rect_stroke(
                box_rect.expand(2.0),
                0.0,
                egui::Stroke::new(2.5_f32, focus_ring()),
                egui::StrokeKind::Inside,
            );
        }
        if response.clicked() {
            *checked = !*checked;
            response.mark_changed();
        }
        response
    }

    pub(crate) fn choice(ui: &mut egui::Ui, selected: bool, text: &str) -> egui::Response {
        let display = if selected {
            format!("✓ {text}")
        } else {
            text.to_owned()
        };
        let response = ui
            .scope(|ui| {
                let mut visuals = ui.visuals().clone();
                visuals.selection.bg_fill = accent_soft();
                visuals.selection.stroke = egui::Stroke::new(2.0_f32, ink());
                visuals.widgets.inactive.bg_fill = card_bg();
                visuals.widgets.inactive.weak_bg_fill = card_bg();
                visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.5_f32, ink());
                visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.5_f32, ink());
                visuals.widgets.hovered.bg_fill = accent_soft();
                visuals.widgets.hovered.weak_bg_fill = accent_soft();
                visuals.widgets.hovered.bg_stroke = egui::Stroke::new(2.0_f32, accent());
                visuals.widgets.hovered.fg_stroke = egui::Stroke::new(2.0_f32, ink());
                visuals.widgets.active.bg_fill = accent_soft();
                visuals.widgets.active.weak_bg_fill = accent_soft();
                visuals.widgets.active.bg_stroke = egui::Stroke::new(3.0_f32, focus_ring());
                visuals.widgets.active.fg_stroke = egui::Stroke::new(2.0_f32, ink());
                ui.style_mut().visuals = visuals;
                let button = egui::Button::new(
                    egui::RichText::new(display)
                        .family(semibold_family())
                        .size(BODY_SIZE),
                )
                .selected(selected)
                .corner_radius(0)
                .min_size(egui::vec2(56.0, 34.0));
                let button = if selected {
                    button.stroke(egui::Stroke::new(3.0_f32, accent()))
                } else {
                    button
                };
                ui.add(button)
            })
            .inner;
        paint_focus_ring(ui, &response);
        response
    }

    fn glyph_ems(ch: char) -> f32 {
        match ch as u32 {
            0x0300..=0x036F => 0.0,
            0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD => 1.0,
            _ => 0.58,
        }
    }

    fn estimated_width(text: &str, size: f32) -> f32 {
        text.chars().map(|ch| Self::glyph_ems(ch) * size).sum()
    }

    fn truncate_width(text: &str, max_width: f32, size: f32) -> String {
        if Self::estimated_width(text, size) <= max_width {
            return text.to_owned();
        }
        let ellipsis_width = size;
        let budget = (max_width - ellipsis_width).max(0.0);
        let mut out = String::new();
        let mut width = 0.0;
        for ch in text.chars() {
            let glyph_width = Self::glyph_ems(ch) * size;
            if width + glyph_width > budget {
                break;
            }
            out.push(ch);
            width += glyph_width;
        }
        out.push('…');
        out
    }

    pub(crate) fn status_row(ui: &mut egui::Ui, label_text: &str, value: &str, accent: bool) {
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 34.0), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        let label_budget = (width * 0.42).max(LABEL_SIZE * 4.0);
        let label_text = Self::truncate_width(label_text, label_budget, LABEL_SIZE);
        let label_width = Self::estimated_width(&label_text, LABEL_SIZE) + 12.0;
        let value_budget = (width - label_width).max(BODY_SIZE * 4.0);
        let value = Self::truncate_width(value, value_budget, BODY_SIZE);
        painter.text(
            egui::pos2(rect.left(), rect.center().y),
            egui::Align2::LEFT_CENTER,
            label_text,
            egui::FontId::new(LABEL_SIZE, semibold_family()),
            muted_tone(),
        );
        painter.text(
            egui::pos2(rect.right(), rect.center().y),
            egui::Align2::RIGHT_CENTER,
            value,
            egui::FontId::new(BODY_SIZE, semibold_family()),
            if accent { accent_dark() } else { ink() },
        );
        painter.line_segment(
            [
                egui::pos2(rect.left(), rect.bottom()),
                egui::pos2(rect.right(), rect.bottom()),
            ],
            egui::Stroke::new(1.0_f32, divider()),
        );
    }

    pub(crate) fn nav_tab(
        ui: &mut egui::Ui,
        text: &str,
        active: bool,
        width: f32,
    ) -> egui::Response {
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(width, 40.0), egui::Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::Button, ui.is_enabled(), active, text)
        });
        let painter = ui.painter();
        if active {
            painter.rect_filled(rect, 0.0, accent_soft());
        } else if response.hovered() {
            painter.rect_filled(rect, 0.0, canvas());
        }
        let color = if active || response.hovered() || response.has_focus() {
            ink()
        } else {
            muted_tone()
        };
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            text,
            egui::FontId::new(
                BODY_SIZE,
                if active {
                    semibold_family()
                } else {
                    egui::FontFamily::Proportional
                },
            ),
            color,
        );
        if active {
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(rect.left(), rect.bottom() - 3.0),
                    rect.right_bottom(),
                ),
                0.0,
                accent(),
            );
        }
        paint_focus_ring(ui, &response);
        response
    }

    fn nav_tab_width(ui: &egui::Ui, text: &str) -> f32 {
        let galley = ui.painter().layout_no_wrap(
            text.to_owned(),
            egui::FontId::new(BODY_SIZE, semibold_family()),
            ink(),
        );
        (galley.size().x.ceil() + 16.0).max(52.0)
    }

    pub(crate) fn nav_bar(ui: &mut egui::Ui, model: &Model, actions: &UnboundedSender<Action>) {
        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, 0.0, topbar());
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let status_text = t(Key::NavStatus);
            let status = Self::nav_tab(
                ui,
                status_text,
                model.view == View::Status,
                Self::nav_tab_width(ui, status_text),
            );
            if status.clicked() {
                let _ = actions.send(Action::Show);
            }
            let layout_text = t(Key::NavLayout);
            let layout = Self::nav_tab(
                ui,
                layout_text,
                model.view == View::Layout,
                Self::nav_tab_width(ui, layout_text),
            );
            if layout.clicked() {
                let _ = actions.send(Action::ShowLayout);
            }
            let networks_text = t(Key::NavNetworks);
            let networks = Self::nav_tab(
                ui,
                networks_text,
                model.view == View::Networks,
                Self::nav_tab_width(ui, networks_text),
            );
            if networks.clicked() {
                let _ = actions.send(Action::ShowNetworks);
            }
            let settings_text = t(Key::NavSettings);
            let settings_tab = Self::nav_tab(
                ui,
                settings_text,
                model.view == View::Settings,
                Self::nav_tab_width(ui, settings_text),
            );
            if settings_tab.clicked() {
                let _ = actions.send(Action::ShowSettings);
            }
            let about_text = t(Key::NavAbout);
            let about = Self::nav_tab(
                ui,
                about_text,
                model.view == View::About,
                Self::nav_tab_width(ui, about_text),
            );
            if about.clicked() {
                let _ = actions.send(Action::ShowAbout);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(10.0);
                let ready =
                    model.link_error.is_none() && !model.server.status.local_peer_id.is_empty();
                let response = ui.label(
                    egui::RichText::new(t(if ready {
                        Key::NavDaemonOnline
                    } else {
                        Key::NavDaemonOffline
                    }))
                    .size(SECONDARY_SIZE)
                    .color(muted_tone()),
                );
                let dot = egui::pos2(response.rect.left() - 8.0, response.rect.center().y);
                let pulse = if ready {
                    0.6 + 0.4 * (ui.ctx().input(|i| i.time) as f32 * 2.0).sin().abs()
                } else {
                    1.0
                };
                if ready {
                    ui.painter()
                        .circle_filled(dot, 3.0, accent().gamma_multiply(pulse));
                } else {
                    ui.painter().rect_stroke(
                        egui::Rect::from_center_size(dot, egui::vec2(6.0, 6.0)),
                        0.0,
                        egui::Stroke::new(1.0_f32, muted_tone()),
                        egui::StrokeKind::Inside,
                    );
                }
            });
        });
    }
}

fn borderless_visuals(mut visuals: egui::Visuals) -> egui::Visuals {
    visuals.button_frame = true;
    visuals.widgets.inactive.bg_fill = canvas();
    visuals.widgets.inactive.weak_bg_fill = canvas();
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, ink());
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, ink());
    visuals.widgets.hovered.bg_fill = ink();
    visuals.widgets.hovered.weak_bg_fill = ink();
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.5_f32, ink());
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.5_f32, canvas());
    visuals.widgets.active.bg_fill = accent_dark();
    visuals.widgets.active.weak_bg_fill = accent_dark();
    visuals.widgets.active.bg_stroke = egui::Stroke::new(3.0_f32, focus_ring());
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.5_f32, canvas());
    visuals.widgets.open.bg_fill = ink();
    visuals.widgets.open.weak_bg_fill = ink();
    visuals.widgets.open.bg_stroke = egui::Stroke::new(1.5_f32, ink());
    visuals.widgets.open.fg_stroke = egui::Stroke::new(1.5_f32, canvas());
    visuals
}

fn combo_visuals(mut visuals: egui::Visuals) -> egui::Visuals {
    visuals = borderless_visuals(visuals);
    visuals.widgets.active.bg_stroke = egui::Stroke::new(3.0_f32, focus_ring());
    visuals.widgets.active.fg_stroke = egui::Stroke::new(2.0_f32, canvas());
    visuals.selection.bg_fill = accent_soft();
    visuals.selection.stroke = egui::Stroke::new(2.0_f32, ink());
    visuals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secondary_button_enabled_reflects_enabled_flag() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut enabled = None;
        let mut disabled = None;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(240.0, 120.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    enabled = Some(
                        AgentApp::secondary_button_enabled(ui, "Enabled", 80.0, true).enabled(),
                    );
                    disabled = Some(
                        AgentApp::secondary_button_enabled(ui, "Disabled", 80.0, false).enabled(),
                    );
                });
            },
        );
        assert_eq!(enabled, Some(true));
        assert_eq!(disabled, Some(false));
    }

    #[test]
    fn status_width_estimation_counts_full_width_cjk_as_two_half_width_cells() {
        let half = AgentApp::estimated_width("abcd", 10.0);
        let full = AgentApp::estimated_width("中文", 10.0);
        assert!((half - 23.2).abs() < 0.01);
        assert!((full - 20.0).abs() < 0.01);
        let truncated = AgentApp::truncate_width("中文中文中文", 30.0, 10.0);
        assert!(truncated.ends_with('…'));
        assert!(AgentApp::estimated_width(&truncated, 10.0) <= 30.0 + 0.01);
        let mixed = AgentApp::truncate_width("ab中文cd", 35.0, 10.0);
        assert!(AgentApp::estimated_width(&mixed, 10.0) <= 35.0 + 0.01);
    }

    #[test]
    fn english_navigation_tabs_fit_their_measured_labels() {
        use crate::i18n::{Key, Lang, text};
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let keys = [
            Key::NavStatus,
            Key::NavLayout,
            Key::NavNetworks,
            Key::NavSettings,
            Key::NavAbout,
        ];
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(540.0, 120.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut total = 0.0;
                    for key in keys {
                        let label = text(Lang::En, key);
                        let text_width = ui
                            .painter()
                            .layout_no_wrap(
                                label.to_owned(),
                                egui::FontId::new(BODY_SIZE, semibold_family()),
                                ink(),
                            )
                            .size()
                            .x;
                        let width = AgentApp::nav_tab_width(ui, label);
                        assert!(width >= text_width + 15.0, "{label} is clipped");
                        total += width;
                    }
                    assert!(
                        total + 4.0 * 2.0 <= 540.0,
                        "English navigation tabs overflow the minimum width"
                    );
                });
            },
        );
    }

    #[test]
    fn borderless_and_combo_hover_visuals_stay_contrasting() {
        for visuals in [
            borderless_visuals(egui::Visuals::light()),
            combo_visuals(egui::Visuals::light()),
        ] {
            for widget in [
                &visuals.widgets.inactive,
                &visuals.widgets.hovered,
                &visuals.widgets.active,
                &visuals.widgets.open,
            ] {
                assert_ne!(widget.weak_bg_fill, widget.fg_stroke.color);
                assert_ne!(widget.bg_fill, widget.fg_stroke.color);
            }
        }
    }
}

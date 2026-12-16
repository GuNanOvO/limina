use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{Action, Model, View};

use super::AgentApp;
use super::theme::{
    ACCENT, ACCENT_DARK, BODY_SIZE, CANVAS, INK, LABEL_SIZE, MUTED, SECONDARY_SIZE, VERSION,
    display_family, semibold_family,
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
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.5_f32, ACCENT))
            .corner_radius(0)
            .inner_margin(egui::Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    egui::RichText::new(t(Key::StatusPublicNetworkWarning))
                        .size(BODY_SIZE)
                        .color(INK),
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
        ui.painter().rect_filled(rect, 0.0, CANVAS);
        ui.painter().text(
            egui::pos2(rect.left() + 2.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            "LIMINA",
            egui::FontId::new(LABEL_SIZE, display_family()),
            INK,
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
            MUTED,
        );
        if response.drag_started() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        ui.painter().text(
            egui::pos2(rect.right() - 118.0, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            i18n::format(Key::AppVersion, &[("version", VERSION)]),
            egui::FontId::new(SECONDARY_SIZE, semibold_family()),
            MUTED,
        );
        let button = 32.0;
        let close_rect = egui::Rect::from_min_size(
            egui::pos2(rect.right() - button, rect.top() + 2.0),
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
        if close.hovered() {
            ui.painter().rect_filled(close_rect, 0.0, ACCENT);
        }
        if minimize.as_ref().is_some_and(|response| response.hovered()) {
            ui.painter().rect_filled(min_rect, 0.0, INK);
        }
        let stroke = if close.hovered() {
            egui::Stroke::new(1.5_f32, CANVAS)
        } else {
            egui::Stroke::new(1.5_f32, INK)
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
                egui::Stroke::new(1.5_f32, if minimize.hovered() { CANVAS } else { INK }),
            );
        }
        ui.painter().line_segment(
            [
                egui::pos2(rect.left(), rect.bottom()),
                egui::pos2(rect.right(), rect.bottom()),
            ],
            egui::Stroke::new(1.0_f32, INK),
        );
        if close.clicked() {
            let _ = actions.send(Action::RequestQuit);
        }
        if minimize.as_ref().is_some_and(|response| response.clicked()) {
            let _ = actions.send(Action::Minimize);
        }
    }
    pub(crate) fn card() -> egui::Frame {
        egui::Frame::new()
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.5_f32, INK))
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
        ui.scope(|ui| {
            let mut visuals = ui.visuals().clone();
            visuals.widgets.inactive.bg_fill = ACCENT;
            visuals.widgets.inactive.weak_bg_fill = ACCENT;
            visuals.widgets.inactive.bg_stroke = egui::Stroke::new(2.0_f32, ACCENT);
            visuals.widgets.inactive.fg_stroke = egui::Stroke::new(2.0_f32, INK);
            visuals.widgets.hovered.bg_fill = INK;
            visuals.widgets.hovered.weak_bg_fill = INK;
            visuals.widgets.hovered.bg_stroke = egui::Stroke::new(2.0_f32, INK);
            visuals.widgets.hovered.fg_stroke = egui::Stroke::new(2.0_f32, CANVAS);
            visuals.widgets.active.bg_fill = ACCENT_DARK;
            visuals.widgets.active.weak_bg_fill = ACCENT_DARK;
            visuals.widgets.active.bg_stroke = egui::Stroke::new(2.0_f32, ACCENT_DARK);
            visuals.widgets.active.fg_stroke = egui::Stroke::new(2.0_f32, CANVAS);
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
        .inner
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
    }

    pub(crate) fn list_button(
        ui: &mut egui::Ui,
        text: impl Into<String>,
        selected: bool,
    ) -> egui::Response {
        ui.scope(|ui| {
            let mut visuals = ui.visuals().clone();
            visuals.widgets.inactive.bg_fill = if selected { ACCENT } else { CANVAS };
            visuals.widgets.inactive.weak_bg_fill = if selected { ACCENT } else { CANVAS };
            visuals.widgets.inactive.bg_stroke =
                egui::Stroke::new(1.5_f32, if selected { ACCENT } else { INK });
            visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.5_f32, INK);
            visuals.widgets.hovered.bg_fill = INK;
            visuals.widgets.hovered.weak_bg_fill = INK;
            visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.5_f32, INK);
            visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.5_f32, CANVAS);
            visuals.widgets.active.bg_fill = ACCENT_DARK;
            visuals.widgets.active.weak_bg_fill = ACCENT_DARK;
            visuals.widgets.active.bg_stroke = egui::Stroke::new(2.0_f32, ACCENT_DARK);
            visuals.widgets.active.fg_stroke = egui::Stroke::new(2.0_f32, CANVAS);
            ui.style_mut().visuals = visuals;
            ui.add(
                egui::Button::new(
                    egui::RichText::new(text)
                        .family(semibold_family())
                        .size(BODY_SIZE),
                )
                .corner_radius(0)
                .min_size(egui::vec2(ui.available_width(), 40.0)),
            )
        })
        .inner
    }

    pub(crate) fn borderless_button(
        ui: &mut egui::Ui,
        text: egui::RichText,
        min_size: egui::Vec2,
    ) -> egui::Response {
        ui.scope(|ui| {
            ui.style_mut().visuals = borderless_visuals(ui.visuals().clone());
            ui.spacing_mut().button_padding = egui::vec2(6.0, 3.0);
            ui.add(
                egui::Button::new(text)
                    .frame_when_inactive(false)
                    .corner_radius(0)
                    .min_size(min_size),
            )
        })
        .inner
    }

    pub(crate) fn style_combo(ui: &mut egui::Ui) {
        ui.style_mut().visuals = combo_visuals(ui.visuals().clone());
    }

    pub(crate) fn ghost_button(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
        ui.scope(|ui| {
            let mut visuals = ui.visuals().clone();
            visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, MUTED);
            visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, INK);
            visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, ACCENT_DARK);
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
        .inner
    }

    pub(crate) fn checkbox(ui: &mut egui::Ui, checked: &mut bool, text: &str) -> egui::Response {
        ui.scope(|ui| {
            let mut visuals = ui.visuals().clone();
            visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(251, 244, 245);
            visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(251, 244, 245);
            visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.5_f32, ACCENT);
            visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.5_f32, INK);
            visuals.widgets.active.bg_fill = egui::Color32::from_rgb(251, 244, 245);
            visuals.widgets.active.weak_bg_fill = egui::Color32::from_rgb(251, 244, 245);
            visuals.widgets.active.bg_stroke = egui::Stroke::new(1.5_f32, ACCENT);
            visuals.widgets.active.fg_stroke = egui::Stroke::new(1.5_f32, INK);
            ui.style_mut().visuals = visuals;
            ui.add(egui::Checkbox::new(checked, text))
        })
        .inner
    }

    pub(crate) fn choice(ui: &mut egui::Ui, selected: bool, text: &str) -> egui::Response {
        ui.scope(|ui| {
            let mut visuals = ui.visuals().clone();
            visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(251, 244, 245);
            visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(251, 244, 245);
            visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
            visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, INK);
            ui.style_mut().visuals = visuals;
            ui.selectable_label(selected, text)
        })
        .inner
    }

    fn truncate_chars(text: &str, max_chars: usize) -> String {
        if text.chars().count() <= max_chars {
            return text.to_owned();
        }
        let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }

    pub(crate) fn status_row(ui: &mut egui::Ui, label_text: &str, value: &str, accent: bool) {
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 34.0), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        let label_max = ((width * 0.42) / (LABEL_SIZE * 0.62)).floor().max(4.0) as usize;
        let label_text = Self::truncate_chars(label_text, label_max);
        let label_width = label_text.chars().count() as f32 * LABEL_SIZE * 0.62 + 12.0;
        let value_max = (((width - label_width).max(BODY_SIZE * 2.0)) / (BODY_SIZE * 0.58))
            .floor()
            .max(4.0) as usize;
        let value = Self::truncate_chars(value, value_max);
        painter.text(
            egui::pos2(rect.left(), rect.center().y),
            egui::Align2::LEFT_CENTER,
            label_text,
            egui::FontId::new(LABEL_SIZE, semibold_family()),
            MUTED,
        );
        painter.text(
            egui::pos2(rect.right(), rect.center().y),
            egui::Align2::RIGHT_CENTER,
            value,
            egui::FontId::new(BODY_SIZE, semibold_family()),
            if accent { ACCENT_DARK } else { INK },
        );
        painter.line_segment(
            [
                egui::pos2(rect.left(), rect.bottom()),
                egui::pos2(rect.right(), rect.bottom()),
            ],
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(232, 227, 227)),
        );
    }

    pub(crate) fn nav_tab(
        ui: &mut egui::Ui,
        text: &str,
        active: bool,
        width: f32,
    ) -> egui::Response {
        ui.scope(|ui| {
            let mut visuals = ui.visuals().clone();
            visuals.widgets.inactive.fg_stroke =
                egui::Stroke::new(1.0_f32, if active { INK } else { MUTED });
            visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, ACCENT_DARK);
            visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, ACCENT_DARK);
            ui.style_mut().visuals = visuals;
            ui.add(
                egui::Button::new(
                    egui::RichText::new(text)
                        .family(semibold_family())
                        .size(BODY_SIZE),
                )
                .frame(false)
                .min_size(egui::vec2(width, 32.0)),
            )
        })
        .inner
    }

    pub(crate) fn nav_bar(ui: &mut egui::Ui, model: &Model, actions: &UnboundedSender<Action>) {
        let nav = ui.horizontal(|ui| {
            let status = Self::nav_tab(ui, t(Key::NavStatus), model.view == View::Status, 66.0);
            if status.clicked() {
                let _ = actions.send(Action::Show);
            }
            if model.view == View::Status {
                let rect = status.rect;
                ui.painter().line_segment(
                    [
                        egui::pos2(rect.left(), rect.bottom() - 1.0),
                        egui::pos2(rect.right(), rect.bottom() - 1.0),
                    ],
                    egui::Stroke::new(3.0_f32, ACCENT),
                );
            }
            let layout = Self::nav_tab(ui, t(Key::NavLayout), model.view == View::Layout, 98.0);
            if layout.clicked() {
                let _ = actions.send(Action::ShowLayout);
            }
            if model.view == View::Layout {
                let rect = layout.rect;
                ui.painter().line_segment(
                    [
                        egui::pos2(rect.left(), rect.bottom() - 1.0),
                        egui::pos2(rect.right(), rect.bottom() - 1.0),
                    ],
                    egui::Stroke::new(3.0_f32, ACCENT),
                );
            }
            let networks =
                Self::nav_tab(ui, t(Key::NavNetworks), model.view == View::Networks, 98.0);
            if networks.clicked() {
                let _ = actions.send(Action::ShowNetworks);
            }
            if model.view == View::Networks {
                let rect = networks.rect;
                ui.painter().line_segment(
                    [
                        egui::pos2(rect.left(), rect.bottom() - 1.0),
                        egui::pos2(rect.right(), rect.bottom() - 1.0),
                    ],
                    egui::Stroke::new(3.0_f32, ACCENT),
                );
            }
            let settings_tab =
                Self::nav_tab(ui, t(Key::NavSettings), model.view == View::Settings, 64.0);
            if settings_tab.clicked() {
                let _ = actions.send(Action::ShowSettings);
            }
            if model.view == View::Settings {
                let rect = settings_tab.rect;
                ui.painter().line_segment(
                    [
                        egui::pos2(rect.left(), rect.bottom() - 1.0),
                        egui::pos2(rect.right(), rect.bottom() - 1.0),
                    ],
                    egui::Stroke::new(3.0_f32, ACCENT),
                );
            }
            let about = Self::nav_tab(ui, t(Key::NavAbout), model.view == View::About, 64.0);
            if about.clicked() {
                let _ = actions.send(Action::ShowAbout);
            }
            if model.view == View::About {
                let rect = about.rect;
                ui.painter().line_segment(
                    [
                        egui::pos2(rect.left(), rect.bottom() - 1.0),
                        egui::pos2(rect.right(), rect.bottom() - 1.0),
                    ],
                    egui::Stroke::new(3.0_f32, ACCENT),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let ready = model.link_error.is_none() && !model.server.status.role.is_empty();
                let response = ui.label(
                    egui::RichText::new(t(if ready {
                        Key::NavDaemonOnline
                    } else {
                        Key::NavDaemonOffline
                    }))
                    .size(SECONDARY_SIZE)
                    .color(MUTED),
                );
                let dot = egui::pos2(response.rect.left() - 8.0, response.rect.center().y);
                let pulse = if ready {
                    0.6 + 0.4 * (ui.ctx().input(|i| i.time) as f32 * 2.0).sin().abs()
                } else {
                    1.0
                };
                if ready {
                    ui.painter()
                        .circle_filled(dot, 3.0, ACCENT.gamma_multiply(pulse));
                } else {
                    ui.painter().rect_stroke(
                        egui::Rect::from_center_size(dot, egui::vec2(6.0, 6.0)),
                        0.0,
                        egui::Stroke::new(1.0_f32, MUTED),
                        egui::StrokeKind::Inside,
                    );
                }
            });
        });
        ui.add_space(6.0);
        let rect = nav.response.rect;
        ui.painter().line_segment(
            [
                egui::pos2(rect.left(), rect.bottom() + 6.0),
                egui::pos2(rect.right(), rect.bottom() + 6.0),
            ],
            egui::Stroke::new(1.0_f32, INK),
        );
        ui.add_space(10.0);
    }
}

fn borderless_visuals(mut visuals: egui::Visuals) -> egui::Visuals {
    visuals.button_frame = true;
    visuals.widgets.inactive.bg_fill = CANVAS;
    visuals.widgets.inactive.weak_bg_fill = CANVAS;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, INK);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, INK);
    visuals.widgets.hovered.bg_fill = INK;
    visuals.widgets.hovered.weak_bg_fill = INK;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.5_f32, INK);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.5_f32, CANVAS);
    visuals.widgets.active.bg_fill = ACCENT_DARK;
    visuals.widgets.active.weak_bg_fill = ACCENT_DARK;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.5_f32, ACCENT_DARK);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.5_f32, CANVAS);
    visuals.widgets.open.bg_fill = INK;
    visuals.widgets.open.weak_bg_fill = INK;
    visuals.widgets.open.bg_stroke = egui::Stroke::new(1.5_f32, INK);
    visuals.widgets.open.fg_stroke = egui::Stroke::new(1.5_f32, CANVAS);
    visuals
}

fn combo_visuals(mut visuals: egui::Visuals) -> egui::Visuals {
    visuals = borderless_visuals(visuals);
    visuals.widgets.active.bg_stroke = egui::Stroke::new(2.0_f32, ACCENT_DARK);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(2.0_f32, CANVAS);
    visuals.selection.bg_fill = ACCENT;
    visuals.selection.stroke = egui::Stroke::new(1.5_f32, INK);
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

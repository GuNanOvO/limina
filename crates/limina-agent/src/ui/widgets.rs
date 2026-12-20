use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{Action, Model, View, close_action};
use crate::settings::CloseBehavior;

use super::AgentApp;
use super::icons::{self, Glyph};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlTone {
    Primary,
    Secondary,
    Ghost,
}

use super::theme::{
    BODY_SIZE, CORNER_RADIUS, ControlSize, ControlWidth, LABEL_SIZE, RECT_RADIUS, SECONDARY_SIZE,
    TypeRole, VERSION, accent, accent_dark, accent_soft, border as border_tone, canvas, card_bg,
    card_frame, display_family, divider, ellipsize_galley, focus_ring, hover_bg, ink, muted_tone,
    on_accent, paint_focus_ring, semibold_family, topbar, type_text,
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
            .stroke(egui::Stroke::new(1.0_f32, accent()))
            .corner_radius(CORNER_RADIUS)
            .inner_margin(egui::Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    egui::RichText::new(t(Key::StatusPublicNetworkWarning))
                        .size(BODY_SIZE)
                        .color(ink()),
                );
                ui.add_space(8.0);
                if Self::secondary_button_width_enabled(
                    ui,
                    t(Key::StatusOpenNetworkSettings),
                    ControlWidth::Wide,
                    true,
                )
                .clicked()
                {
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
        close_behavior: CloseBehavior,
    ) {
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), 36.0),
            egui::Sense::click_and_drag(),
        );
        ui.painter().rect_filled(rect, 0.0, topbar());
        let brand_galley = ui.painter().layout_no_wrap(
            "LIMINA".to_owned(),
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
        let has_minimize = !native_wayland;
        let button = 36.0;
        let controls_width = button * if has_minimize { 2.0 } else { 1.0 };
        let brand_left = rect.left() + 10.0;
        ui.painter().rect_filled(
            egui::Rect::from_min_size(
                egui::pos2(rect.left() + 4.0, rect.center().y - 7.0),
                egui::vec2(2.0, 14.0),
            ),
            1.0,
            accent(),
        );
        ui.painter().galley(
            egui::pos2(brand_left, rect.center().y - brand_galley.size().y / 2.0),
            brand_galley.clone(),
            ink(),
        );
        let mode_left = brand_left + brand_galley.size().x + 12.0;
        let version_text = i18n::format(Key::AppVersion, &[("version", VERSION)]);
        let version_font = egui::FontId::new(SECONDARY_SIZE, semibold_family());
        let version_full =
            ui.painter()
                .layout_no_wrap(version_text.clone(), version_font.clone(), muted_tone());
        let controls_left = rect.right() - controls_width;
        let version_right = controls_left - 8.0;
        let version_left = version_right - version_full.size().x;
        let show_version = version_left >= mode_left + 16.0;
        if show_version {
            ui.painter().galley(
                egui::pos2(version_left, rect.center().y - version_full.size().y / 2.0),
                version_full,
                muted_tone(),
            );
        }
        let mode_available = ((if show_version {
            version_left
        } else {
            version_right
        }) - 8.0
            - mode_left)
            .max(0.0);
        if mode_available >= 8.0 {
            let mode_galley = ellipsize_galley(
                ui.painter(),
                mode,
                egui::FontId::new(LABEL_SIZE, semibold_family()),
                muted_tone(),
                mode_available,
            );
            let mode_painter = ui.painter().with_clip_rect(egui::Rect::from_min_max(
                egui::pos2(mode_left, rect.top()),
                egui::pos2(mode_left + mode_available, rect.bottom()),
            ));
            mode_painter.galley(
                egui::pos2(mode_left, rect.center().y - mode_galley.size().y / 2.0),
                mode_galley,
                muted_tone(),
            );
        }
        if response.drag_started() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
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
        let minimize = has_minimize.then(|| {
            ui.interact(
                min_rect,
                egui::Id::new("window-minimize"),
                egui::Sense::click(),
            )
        });
        close.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, t(Key::TitleWindowClose))
        });
        if let Some(minimize) = minimize.as_ref() {
            minimize.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Button,
                    true,
                    t(Key::TitleWindowMinimize),
                )
            });
        }
        if close.hovered() || close.has_focus() {
            ui.painter().rect_filled(close_rect, RECT_RADIUS, accent());
        }
        if minimize
            .as_ref()
            .is_some_and(|response| response.hovered() || response.has_focus())
        {
            ui.painter().rect_filled(min_rect, RECT_RADIUS, hover_bg());
        }
        paint_focus_ring(ui, &close);
        if let Some(minimize) = minimize.as_ref() {
            paint_focus_ring(ui, minimize);
        }
        let stroke = if close.hovered() || close.has_focus() {
            egui::Stroke::new(1.5_f32, on_accent())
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
                egui::Stroke::new(
                    1.5_f32,
                    if minimize.hovered() || minimize.has_focus() {
                        ink()
                    } else {
                        muted_tone()
                    },
                ),
            );
        }
        if close.clicked() {
            let _ = actions.send(close_action(
                close_behavior,
                model.tray_available,
                native_wayland,
            ));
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
            let _ = actions.send(close_action(
                close_behavior,
                model.tray_available,
                native_wayland,
            ));
        }
    }
    pub(crate) fn card() -> egui::Frame {
        card_frame().inner_margin(egui::Margin::same(crate::ui::theme::SPACE_4 as i8))
    }

    pub(crate) fn rename_input(
        ui: &mut egui::Ui,
        id: egui::Id,
        text: &mut String,
        width: f32,
    ) -> egui::Response {
        ui.add(
            egui::TextEdit::singleline(text)
                .id(id)
                .desired_width(width)
                .min_size(egui::vec2(width, ControlSize::Standard.height()))
                .char_limit(128),
        )
    }

    fn sized_button_text(
        icon: Option<Glyph>,
        label: &str,
        color: egui::Color32,
        size: ControlSize,
    ) -> egui::WidgetText {
        let font = egui::FontId::new(size.font_size(), semibold_family());
        match icon {
            Some(icon) => icons::labelled_tone(icon, color, label, size.icon_size(), font, color),
            None => egui::RichText::new(label)
                .family(semibold_family())
                .size(size.font_size())
                .color(color)
                .into(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn control_button(
        ui: &mut egui::Ui,
        text: impl Into<String>,
        size: ControlSize,
        tone: ControlTone,
        width: Option<ControlWidth>,
        fixed_width: f32,
        enabled: bool,
    ) -> egui::Response {
        let raw = text.into();
        let (icon, label) = icons::split_label(&raw);
        let label = label.to_owned();
        let color = match tone {
            ControlTone::Primary if enabled => on_accent(),
            ControlTone::Primary => muted_tone(),
            ControlTone::Secondary | ControlTone::Ghost => {
                if enabled {
                    ink()
                } else {
                    muted_tone()
                }
            }
        };
        let button_text = Self::sized_button_text(icon, &label, color, size);
        let min_width = if fixed_width > 0.0 {
            fixed_width
        } else {
            width.map_or(0.0, |bucket| bucket.resolve(ui.available_width()))
        };
        let previous_visuals = ui.visuals().clone();
        let previous_padding = ui.spacing().button_padding;
        let previous_interact = ui.style().spacing.interact_size.y;
        ui.spacing_mut().button_padding = size.padding();
        ui.style_mut().spacing.interact_size.y = size.height();
        if tone == ControlTone::Primary {
            let mut visuals = ui.visuals().clone();
            visuals.widgets.inactive.bg_fill = accent();
            visuals.widgets.inactive.weak_bg_fill = accent();
            visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, accent());
            visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, on_accent());
            visuals.widgets.hovered.bg_fill = accent_dark();
            visuals.widgets.hovered.weak_bg_fill = accent_dark();
            visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, accent_dark());
            visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, on_accent());
            visuals.widgets.active.bg_fill = accent_dark();
            visuals.widgets.active.weak_bg_fill = accent_dark();
            visuals.widgets.active.bg_stroke = egui::Stroke::new(2.0_f32, focus_ring());
            visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, on_accent());
            ui.style_mut().visuals = visuals;
        } else if tone == ControlTone::Ghost {
            let mut visuals = ui.visuals().clone();
            visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, muted_tone());
            visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, ink());
            visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, accent_dark());
            ui.style_mut().visuals = visuals;
        }
        let mut button = egui::Button::new(button_text)
            .corner_radius(CORNER_RADIUS)
            .min_size(egui::vec2(min_width, size.height()));
        if tone == ControlTone::Ghost {
            button = button.frame(false);
        }
        let response = ui.add_enabled(enabled, button);
        ui.spacing_mut().button_padding = previous_padding;
        ui.style_mut().spacing.interact_size.y = previous_interact;
        ui.style_mut().visuals = previous_visuals;
        response
            .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, &label));
        paint_focus_ring(ui, &response);
        response
    }

    pub(crate) fn compact_button(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
        Self::control_button(
            ui,
            text,
            ControlSize::Compact,
            ControlTone::Secondary,
            None,
            0.0,
            true,
        )
    }

    #[allow(dead_code)]
    pub(crate) fn standard_button(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
        Self::control_button(
            ui,
            text,
            ControlSize::Standard,
            ControlTone::Secondary,
            None,
            0.0,
            true,
        )
    }

    pub(crate) fn prominent_button(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
        Self::prominent_button_enabled(ui, text, true)
    }

    pub(crate) fn prominent_button_enabled(
        ui: &mut egui::Ui,
        text: impl Into<String>,
        enabled: bool,
    ) -> egui::Response {
        Self::control_button(
            ui,
            text,
            ControlSize::Prominent,
            ControlTone::Primary,
            Some(ControlWidth::Fill),
            0.0,
            enabled,
        )
    }

    pub(crate) fn primary_button_width_enabled(
        ui: &mut egui::Ui,
        text: impl Into<String>,
        width: ControlWidth,
        enabled: bool,
    ) -> egui::Response {
        Self::control_button(
            ui,
            text,
            ControlSize::Standard,
            ControlTone::Primary,
            Some(width),
            0.0,
            enabled,
        )
    }

    pub(crate) fn secondary_button_width_enabled(
        ui: &mut egui::Ui,
        text: impl Into<String>,
        width: ControlWidth,
        enabled: bool,
    ) -> egui::Response {
        Self::control_button(
            ui,
            text,
            ControlSize::Standard,
            ControlTone::Secondary,
            Some(width),
            0.0,
            enabled,
        )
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
        Self::control_button(
            ui,
            text,
            ControlSize::Standard,
            ControlTone::Primary,
            None,
            min_width,
            enabled,
        )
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
        Self::control_button(
            ui,
            text,
            ControlSize::Standard,
            ControlTone::Secondary,
            None,
            min_width,
            enabled,
        )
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
                visuals.selection.stroke = egui::Stroke::new(1.0_f32, accent());
                visuals.widgets.inactive.bg_fill = card_bg();
                visuals.widgets.inactive.weak_bg_fill = card_bg();
                visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, border_tone());
                visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, ink());
                visuals.widgets.hovered.bg_fill = hover_bg();
                visuals.widgets.hovered.weak_bg_fill = hover_bg();
                visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, accent());
                visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, ink());
                visuals.widgets.active.bg_fill = accent_soft();
                visuals.widgets.active.weak_bg_fill = accent_soft();
                visuals.widgets.active.bg_stroke = egui::Stroke::new(2.0_f32, focus_ring());
                visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, ink());
                ui.style_mut().visuals = visuals;
                let button_padding = ui.spacing().button_padding;
                ui.style_mut().spacing.button_padding =
                    egui::vec2(button_padding.x + 20.0, button_padding.y);
                let button = egui::Button::new(
                    egui::RichText::new(display)
                        .family(semibold_family())
                        .size(ControlSize::Standard.font_size()),
                )
                .selected(selected)
                .corner_radius(CORNER_RADIUS)
                .min_size(egui::vec2(
                    ui.available_width(),
                    ControlSize::Standard.height(),
                ));
                let button = if selected {
                    button.stroke(egui::Stroke::new(1.0_f32, accent()))
                } else {
                    button
                };
                ui.add(button)
            })
            .inner;
        if selected {
            icons::paint(
                ui.painter(),
                egui::pos2(response.rect.left() + 12.0, response.rect.center().y),
                Glyph::Check,
                icons::SMALL,
                accent_dark(),
            );
            ui.painter().rect_filled(
                egui::Rect::from_min_max(
                    response.rect.left_top(),
                    egui::pos2(response.rect.left() + 2.0, response.rect.bottom()),
                ),
                RECT_RADIUS,
                accent(),
            );
        }
        paint_focus_ring(ui, &response);
        response
    }

    pub(crate) fn style_combo(ui: &mut egui::Ui) {
        ui.style_mut().visuals = combo_visuals(ui.visuals().clone());
    }

    pub(crate) fn ghost_button(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
        Self::control_button(
            ui,
            text,
            ControlSize::Standard,
            ControlTone::Ghost,
            None,
            0.0,
            true,
        )
    }

    pub(crate) fn checkbox(ui: &mut egui::Ui, checked: &mut bool, text: &str) -> egui::Response {
        let font = egui::FontId::proportional(BODY_SIZE);
        let width = ui.available_width();
        let wrap_width = (width - 34.0).max(1.0);
        let job = egui::text::LayoutJob::simple(text.to_owned(), font, ink(), wrap_width);
        let galley = ui.painter().layout_job(job);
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
        let stroke_color = if *checked || hovered {
            accent()
        } else {
            border_tone()
        };
        let painter = ui.painter();
        painter.rect_filled(box_rect, RECT_RADIUS, fill);
        painter.rect_stroke(
            box_rect,
            RECT_RADIUS,
            egui::Stroke::new(1.0_f32, stroke_color),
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
                egui::Stroke::new(2.0_f32, on_accent()),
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
                RECT_RADIUS,
                egui::Stroke::new(2.0_f32, focus_ring()),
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
        let display = text.to_owned();
        let response = ui
            .scope(|ui| {
                let mut visuals = ui.visuals().clone();
                visuals.selection.bg_fill = accent_soft();
                visuals.selection.stroke = egui::Stroke::new(1.0_f32, accent());
                visuals.widgets.inactive.bg_fill = card_bg();
                visuals.widgets.inactive.weak_bg_fill = card_bg();
                visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, border_tone());
                visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, ink());
                visuals.widgets.hovered.bg_fill = hover_bg();
                visuals.widgets.hovered.weak_bg_fill = hover_bg();
                visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, accent());
                visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, ink());
                visuals.widgets.active.bg_fill = accent_soft();
                visuals.widgets.active.weak_bg_fill = accent_soft();
                visuals.widgets.active.bg_stroke = egui::Stroke::new(2.0_f32, focus_ring());
                visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, ink());
                ui.style_mut().visuals = visuals;
                ui.spacing_mut().button_padding = ControlSize::Standard.padding();
                ui.style_mut().spacing.interact_size.y = ControlSize::Standard.height();
                let button = egui::Button::new(
                    egui::RichText::new(display)
                        .family(semibold_family())
                        .size(ControlSize::Standard.font_size()),
                )
                .selected(selected)
                .corner_radius(CORNER_RADIUS)
                .min_size(egui::vec2(0.0, ControlSize::Standard.height()));
                let button = if selected {
                    button.stroke(egui::Stroke::new(1.0_f32, accent()))
                } else {
                    button
                };
                ui.add(button)
            })
            .inner;
        paint_focus_ring(ui, &response);
        response
    }

    /// Compact icon-only action (toast close, row remove) using the shared
    /// Compact control height and Phosphor glyphs.
    pub(crate) fn icon_button(ui: &mut egui::Ui, icon: Glyph, tooltip: &str) -> egui::Response {
        let size = ControlSize::Compact;
        let response = Self::control_button(
            ui,
            icon.ch(),
            size,
            ControlTone::Ghost,
            None,
            size.height(),
            true,
        );
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, tooltip));
        paint_focus_ring(ui, &response);
        response
    }

    /// Standard paragraph-with-inline-action row. Wide layouts keep the
    /// Compact button vertically centered on the right; under 520 px the
    /// button wraps below the prose with an 8 px gap.
    pub(crate) fn notice_row(
        ui: &mut egui::Ui,
        role: crate::ui::theme::TypeRole,
        text: impl Into<String>,
        action: Option<&str>,
    ) -> Option<egui::Response> {
        let text = text.into();
        let available = ui.available_width();
        let action_width = action.map(|action| {
            let (icon, label) = icons::split_label(action);
            let text_width = ui
                .painter()
                .layout_no_wrap(
                    label.to_owned(),
                    egui::FontId::new(ControlSize::Compact.font_size(), semibold_family()),
                    ink(),
                )
                .size()
                .x;
            text_width
                + if icon.is_some() {
                    ControlSize::Compact.icon_size() + 4.0
                } else {
                    0.0
                }
                + 2.0 * ControlSize::Compact.padding().x
                + 4.0
        });
        let stacked = available < 520.0
            || action.is_none()
            || action_width.is_some_and(|width| width + 160.0 > available);
        if stacked {
            crate::ui::theme::prose(ui, role, text);
            if let Some(action) = action {
                ui.add_space(crate::ui::theme::SPACE_2);
                return Some(Self::compact_button(ui, action));
            }
            return None;
        }
        let action = action.expect("checked above");
        let button_width = action_width.expect("action present");
        let reserved = button_width + 2.0 * crate::ui::theme::SPACE_2 + 4.0;
        let prose_width = (available - reserved).clamp(120.0, crate::ui::theme::PROSE_MAX_WIDTH);
        let mut action_response = None;
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(prose_width, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.set_width(prose_width);
                    ui.add(egui::Label::new(type_text(role, text)).wrap());
                },
            );
            ui.add_space(crate::ui::theme::SPACE_2);
            ui.allocate_ui_with_layout(
                egui::vec2(reserved, 26.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    action_response = Some(Self::compact_button(ui, action));
                },
            );
        });
        action_response
    }

    /// Shared entity header: SectionTitle name + muted status + Compact edit.
    pub(crate) fn entity_header_row(
        ui: &mut egui::Ui,
        name: &str,
        status: Option<(&str, egui::Color32)>,
        action: Option<&str>,
    ) -> Option<egui::Response> {
        let mut action_response = None;
        ui.horizontal_wrapped(|ui| {
            if let Some((status, color)) = status {
                ui.label(type_text(crate::ui::theme::TypeRole::Caption, status).color(color));
            }
            ui.label(type_text(crate::ui::theme::TypeRole::SectionTitle, name));
            if let Some(action) = action {
                action_response = Some(Self::compact_button(ui, action));
            }
        });
        action_response
    }

    /// Label column + right-aligned control row with one vertical rhythm.
    pub(crate) fn setting_row<R>(
        ui: &mut egui::Ui,
        label_text: &str,
        add_control: impl FnOnce(&mut egui::Ui) -> R,
    ) -> R {
        let available = ui.available_width();
        let label_width = (available * 0.42).clamp(96.0, 190.0);
        let mut result = None;
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(label_width, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.set_width(label_width);
                    ui.add(egui::Label::new(type_text(TypeRole::Label, label_text)).wrap());
                },
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                result = Some(add_control(ui));
            });
        });
        result.expect("setting row control executed")
    }

    pub(crate) fn status_row(ui: &mut egui::Ui, label_text: &str, value: &str, accent: bool) {
        let width = ui.available_width().max(1.0);
        let label_font = egui::FontId::new(LABEL_SIZE, semibold_family());
        let value_font = if numeric_value(value) {
            egui::FontId::new(BODY_SIZE, egui::FontFamily::Monospace)
        } else {
            egui::FontId::new(BODY_SIZE, semibold_family())
        };
        let value_color = if accent { accent_dark() } else { ink() };
        let gap = 12.0;
        let label_natural =
            ui.painter()
                .layout_no_wrap(label_text.to_owned(), label_font.clone(), muted_tone());
        let value_natural =
            ui.painter()
                .layout_no_wrap(value.to_owned(), value_font.clone(), value_color);
        let min_value = value_natural.size().x.min(96.0);
        let stacked =
            width < 150.0 || label_natural.size().x + gap + min_value > width && width < 300.0;
        if stacked {
            let label_galley =
                ellipsize_galley(ui.painter(), label_text, label_font, muted_tone(), width);
            let value_galley =
                ellipsize_galley(ui.painter(), value, value_font, value_color, width);
            let height = (label_galley.size().y + 4.0 + value_galley.size().y + 10.0).max(34.0);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
            let painter = ui.painter_at(rect);
            let label_y = rect.top() + 2.0;
            let label_size = label_galley.size();
            painter.galley(egui::pos2(rect.left(), label_y), label_galley, muted_tone());
            painter.galley(
                egui::pos2(rect.left(), label_y + label_size.y + 2.0),
                value_galley,
                value_color,
            );
            painter.line_segment(
                [
                    egui::pos2(rect.left(), rect.bottom()),
                    egui::pos2(rect.right(), rect.bottom()),
                ],
                egui::Stroke::new(1.0_f32, divider()),
            );
            return;
        }
        let label_budget = (width * 0.42).max(LABEL_SIZE * 4.0).min(width - gap);
        let label_galley = ellipsize_galley(
            ui.painter(),
            label_text,
            label_font,
            muted_tone(),
            label_budget,
        );
        let label_width = label_galley.size().x;
        let value_budget = (width - label_width - gap).max(0.0);
        let value_galley =
            ellipsize_galley(ui.painter(), value, value_font, value_color, value_budget);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 34.0), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        painter.galley(
            egui::pos2(rect.left(), rect.center().y - label_galley.size().y / 2.0),
            label_galley,
            muted_tone(),
        );
        painter.galley(
            egui::pos2(
                rect.right() - value_galley.size().x,
                rect.center().y - value_galley.size().y / 2.0,
            ),
            value_galley,
            value_color,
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
        icon: Glyph,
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
        painter.rect_filled(rect, 0.0, topbar());
        if active {
            painter.rect_filled(rect, RECT_RADIUS, accent_soft());
        } else if response.hovered() {
            painter.rect_filled(rect, RECT_RADIUS, hover_bg());
        }
        let color = if active || response.hovered() || response.has_focus() {
            ink()
        } else {
            muted_tone()
        };
        let icon_color = if active { accent() } else { color };
        let text_galley = ui.painter().layout_no_wrap(
            text.to_owned(),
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
        let gap = 4.0;
        let content = icons::SIZE + gap + text_galley.size().x;
        let content_left = rect.center().x - content / 2.0;
        icons::paint(
            painter,
            egui::pos2(content_left + icons::SIZE / 2.0, rect.center().y),
            icon,
            icons::SIZE,
            icon_color,
        );
        painter.galley(
            egui::pos2(
                content_left + icons::SIZE + gap,
                rect.center().y - text_galley.size().y / 2.0,
            ),
            text_galley,
            color,
        );
        if active {
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(rect.left() + 8.0, rect.bottom() - 2.0),
                    egui::pos2(rect.right() - 8.0, rect.bottom()),
                ),
                1.0,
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
        (galley.size().x.ceil() + icons::SIZE + 3.0 + 10.0).max(48.0)
    }

    pub(crate) fn nav_bar(ui: &mut egui::Ui, model: &Model, actions: &UnboundedSender<Action>) {
        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, 0.0, topbar());
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let status_text = t(Key::NavStatus);
            let status = Self::nav_tab(
                ui,
                Glyph::Status,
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
                Glyph::Layout,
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
                Glyph::Networks,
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
                Glyph::Settings,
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
                Glyph::About,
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
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, border_tone());
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, ink());
    visuals.widgets.hovered.bg_fill = hover_bg();
    visuals.widgets.hovered.weak_bg_fill = hover_bg();
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, accent());
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, ink());
    visuals.widgets.active.bg_fill = accent_soft();
    visuals.widgets.active.weak_bg_fill = accent_soft();
    visuals.widgets.active.bg_stroke = egui::Stroke::new(2.0_f32, focus_ring());
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, ink());
    visuals.widgets.open.bg_fill = hover_bg();
    visuals.widgets.open.weak_bg_fill = hover_bg();
    visuals.widgets.open.bg_stroke = egui::Stroke::new(1.0_f32, border_tone());
    visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0_f32, ink());
    visuals
}

fn combo_visuals(mut visuals: egui::Visuals) -> egui::Visuals {
    visuals = borderless_visuals(visuals);
    visuals.widgets.active.bg_stroke = egui::Stroke::new(2.0_f32, focus_ring());
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, ink());
    visuals.selection.bg_fill = accent_soft();
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, accent());
    visuals
}

/// Numeric facts (ports, versions, IDs, dimensions, rates) use tabular
/// monospace so digits stay aligned across rows.
fn numeric_value(value: &str) -> bool {
    value.chars().any(|ch| ch.is_ascii_digit())
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || " .:/-+%×°(),".contains(ch))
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
    fn checkbox_wraps_long_labels_and_grows_its_row() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let long = "这是一个很长的复选选项文字，用来确认窄宽度下会自动换行而不会伸出窗口边界";
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(240.0, 240.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(200.0);
                    let mut checked = false;
                    let response = AgentApp::checkbox(ui, &mut checked, long);
                    assert!(
                        response.rect.height() > 32.0,
                        "wrapped checkbox row should grow vertically: {:?}",
                        response.rect
                    );
                });
            },
        );
        crate::ui::assert_text_fits_horizontally(&output, "wrapped checkbox");
    }

    #[test]
    fn status_row_stacks_when_narrow_and_clips_measured_text() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(160.0, 220.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(140.0);
                    AgentApp::status_row(
                        ui,
                        "A very long status row label that should wrap",
                        "A very long device value that should never overflow",
                        true,
                    );
                });
            },
        );
        crate::ui::assert_text_fits_horizontally(&output, "narrow status row");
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
    fn icon_action_labels_stay_inside_their_button() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut button_rect = None;
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(320.0, 120.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let response = AgentApp::primary_button(
                        ui,
                        icons::with_text(Glyph::Play, "启动 Limina"),
                        160.0,
                    );
                    button_rect = Some(response.rect);
                });
            },
        );
        let button_rect = button_rect.expect("button rect");
        let mut label = None;
        for clipped in &output.shapes {
            if let egui::Shape::Text(text) = &clipped.shape
                && text.galley.text().ends_with("启动 Limina")
            {
                label = Some((text.galley.clone(), text.visual_bounding_rect()));
            }
        }
        let (label, label_rect) = label.expect("icon label");
        assert!(label.text().starts_with(Glyph::Play.ch()));
        assert!(
            label_rect.width() <= button_rect.width(),
            "label is clipped: {label_rect:?} vs button {button_rect:?}"
        );
        assert!(
            button_rect.contains_rect(label_rect),
            "label {label_rect:?} is outside its button {button_rect:?}"
        );
        let glyph = label
            .rows
            .iter()
            .flat_map(|row| row.glyphs.iter())
            .find(|glyph| glyph.chr == Glyph::Play.ch().chars().next().unwrap())
            .expect("icon glyph");
        assert!(
            glyph.advance_width > 4.0 && glyph.uv_rect.size.x > 0.0,
            "icon glyph has no visible outline: advance {} uv {:?}",
            glyph.advance_width,
            glyph.uv_rect
        );
    }

    #[test]
    fn numeric_facts_use_the_monospace_face() {
        for value in ["1920×1080", "v0.4.0", "60 Hz", "12 ms", "0a1b2c3d"] {
            assert!(numeric_value(value), "{value} should be numeric");
        }
        for value in ["Connected", "已连接", "Office"] {
            assert!(!numeric_value(value), "{value} should stay proportional");
        }
    }

    #[test]
    fn control_sizes_render_exact_heights() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(720.0, 320.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let compact = AgentApp::compact_button(ui, "Compact");
                    assert!(
                        (compact.rect.height() - ControlSize::Compact.height()).abs() < 0.5,
                        "compact height {}",
                        compact.rect.height()
                    );
                    let standard = AgentApp::standard_button(ui, "Standard");
                    assert!(
                        (standard.rect.height() - ControlSize::Standard.height()).abs() < 0.5,
                        "standard height {}",
                        standard.rect.height()
                    );
                    let prominent = AgentApp::prominent_button(ui, "Prominent");
                    assert!(
                        (prominent.rect.height() - ControlSize::Prominent.height()).abs() < 0.5,
                        "prominent height {}",
                        prominent.rect.height()
                    );
                });
            },
        );
    }

    #[test]
    fn notice_row_wraps_button_below_under_520_px() {
        for (width, expected_below) in [(460.0, true), (680.0, false)] {
            let ctx = egui::Context::default();
            AgentApp::install_style(&ctx);
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width + 40.0, 260.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.set_width(width);
                        let top = ui.cursor().top();
                        let action = AgentApp::notice_row(
                            ui,
                            TypeRole::BodyMuted,
                            "A long notice paragraph that needs to wrap across multiple lines at narrow widths.",
                            Some("Resume"),
                        )
                        .expect("notice action");
                        assert!(
                            (action.rect.height() - ControlSize::Compact.height()).abs() < 0.5
                        );
                        if expected_below {
                            assert!(
                                action.rect.top() > top + 20.0,
                                "narrow notice button should wrap below prose: top={} action={:?}",
                                top,
                                action.rect
                            );
                        } else {
                            assert!(
                                action.rect.top() < top + 24.0,
                                "wide notice button should stay on the prose row: top={} action={:?}",
                                top,
                                action.rect
                            );
                        }
                    });
                },
            );
        }
    }

    #[test]
    fn notice_row_measures_long_localized_action_without_overlap() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut action_rect = None;
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600.0, 240.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(560.0);
                    let response = AgentApp::notice_row(
                        ui,
                        TypeRole::BodyMuted,
                        "A long notice paragraph that should wrap without colliding with the measured action button.",
                        Some("Resume sharing"),
                    )
                    .expect("notice action");
                    action_rect = Some(response.rect);
                });
            },
        );
        let action_rect = action_rect.expect("action rect");
        crate::ui::assert_text_fits_horizontally(&output, "notice row long action");
        fn visit(shape: &egui::Shape, prose_right: &mut f32, action: egui::Rect) {
            match shape {
                egui::Shape::Text(text) => {
                    if text.galley.text().starts_with("A long notice") {
                        let rect = text.visual_bounding_rect();
                        *prose_right = prose_right.max(rect.right());
                        assert!(
                            rect.right() <= action.left() + 1.0,
                            "prose overlaps measured action: {rect:?} vs {action:?}"
                        );
                    }
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        visit(shape, prose_right, action);
                    }
                }
                _ => {}
            }
        }
        let mut prose_right = 0.0_f32;
        for clipped in &output.shapes {
            visit(&clipped.shape, &mut prose_right, action_rect);
        }
        assert!(prose_right > 0.0, "prose text was rendered");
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

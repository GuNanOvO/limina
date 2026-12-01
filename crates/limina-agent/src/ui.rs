use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::model::{Action, Model, View, bind_address, grouped_code, peer_short, seed_layout};

const CANVAS: egui::Color32 = egui::Color32::from_rgb(255, 255, 255);
const INK: egui::Color32 = egui::Color32::from_rgb(17, 17, 17);
const MUTED: egui::Color32 = egui::Color32::from_rgb(92, 88, 88);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(199, 90, 107);
const ACCENT_DARK: egui::Color32 = egui::Color32::from_rgb(166, 66, 82);
const ERROR: egui::Color32 = egui::Color32::from_rgb(157, 38, 44);

fn semibold_family() -> egui::FontFamily {
    egui::FontFamily::Name(std::sync::Arc::from("inter-semibold"))
}

fn display_family() -> egui::FontFamily {
    egui::FontFamily::Name(std::sync::Arc::from("inter-display"))
}

fn semibold(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(text)
        .family(semibold_family())
        .size(size)
        .color(INK)
}

fn display(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(text)
        .family(display_family())
        .size(size)
        .color(INK)
}

fn muted(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(text).size(size).color(MUTED)
}

fn label(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text)
        .family(semibold_family())
        .size(10.0)
        .color(MUTED)
}

fn focus_title(model: &Model) -> String {
    if !model.status.enabled {
        "Limina is stopped".to_owned()
    } else if model.status.peer.is_some() {
        "Remote screen has input".to_owned()
    } else {
        "This screen has input".to_owned()
    }
}

fn focus_detail(model: &Model) -> String {
    if !model.status.enabled {
        "Capture and forwarding are off. Local input stays on this machine.".to_owned()
    } else if model.status.peer.is_some() {
        "Keyboard and pointer are on the paired screen. Use the edge to bring them back.".to_owned()
    } else {
        "Keyboard and pointer stay on this machine.".to_owned()
    }
}

pub struct AgentApp {
    model: Arc<Mutex<Model>>,
    actions: UnboundedSender<Action>,
    repaint: Arc<Mutex<Option<egui::Context>>>,
    socket: std::path::PathBuf,
    was_visible: bool,
    native_wayland: bool,
}

impl AgentApp {
    pub fn new(
        model: Arc<Mutex<Model>>,
        actions: UnboundedSender<Action>,
        repaint: Arc<Mutex<Option<egui::Context>>>,
        socket: std::path::PathBuf,
        initially_visible: bool,
        native_wayland: bool,
    ) -> Self {
        Self {
            model,
            actions,
            repaint,
            socket,
            was_visible: initially_visible,
            native_wayland,
        }
    }

    /// A window close is a hard local stop: release the helper's grabs before
    /// the process exits. Use a blocking Unix socket round trip so the daemon
    /// has actually acknowledged the suspend, not merely queued an action.
    fn suspend_now(&self) {
        use std::io::{Read, Write};
        let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&self.socket) else {
            return;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
        if stream.write_all(b"{\"cmd\":\"suspend\"}\n").is_err() {
            return;
        }
        let mut reply = [0u8; 1024];
        let _ = stream.read(&mut reply);
    }

    /// Install the visual system once, before the first frame.
    pub fn install_style(ctx: &egui::Context) {
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "inter".to_owned(),
            Arc::new(egui::FontData::from_static(include_bytes!(
                "../assets/Inter-Regular.ttf"
            ))),
        );
        fonts.font_data.insert(
            "inter-semibold".to_owned(),
            Arc::new(egui::FontData::from_static(include_bytes!(
                "../assets/Inter-SemiBold.ttf"
            ))),
        );
        fonts.font_data.insert(
            "inter-display".to_owned(),
            Arc::new(egui::FontData::from_static(include_bytes!(
                "../assets/Inter-Bold.ttf"
            ))),
        );
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            family.insert(0, "inter".to_owned());
        }
        fonts.families.insert(
            egui::FontFamily::Name(std::sync::Arc::from("inter-semibold")),
            vec!["inter-semibold".to_owned()],
        );
        fonts.families.insert(
            egui::FontFamily::Name(std::sync::Arc::from("inter-display")),
            vec!["inter-display".to_owned()],
        );
        ctx.set_fonts(fonts);

        ctx.set_visuals(Self::visuals());
        ctx.style_mut(|style| {
            style.spacing.item_spacing = egui::vec2(8.0, 10.0);
            style.spacing.button_padding = egui::vec2(14.0, 10.0);
            style.spacing.interact_size.y = 40.0;
            style.spacing.scroll = egui::style::ScrollStyle::solid();
            style.spacing.scroll.bar_width = 3.0;
            style.spacing.scroll.bar_inner_margin = 8.0;
            style.spacing.scroll.bar_outer_margin = 0.0;
            style.text_styles.insert(
                egui::TextStyle::Heading,
                egui::FontId::new(30.0, display_family()),
            );
            style.text_styles.insert(
                egui::TextStyle::Body,
                egui::FontId::new(14.0, egui::FontFamily::Proportional),
            );
            style.text_styles.insert(
                egui::TextStyle::Button,
                egui::FontId::new(14.0, semibold_family()),
            );
            style.text_styles.insert(
                egui::TextStyle::Small,
                egui::FontId::new(12.0, egui::FontFamily::Proportional),
            );
            style.text_styles.insert(
                egui::TextStyle::Monospace,
                egui::FontId::new(13.0, egui::FontFamily::Monospace),
            );
        });
    }

    fn visuals() -> egui::Visuals {
        let mut visuals = egui::Visuals::light();
        visuals.panel_fill = CANVAS;
        visuals.window_fill = CANVAS;
        visuals.extreme_bg_color = CANVAS;
        visuals.faint_bg_color = CANVAS;
        visuals.weak_text_color = Some(MUTED);
        visuals.selection.bg_fill = ACCENT;
        visuals.selection.stroke = egui::Stroke::new(1.0_f32, INK);
        visuals.hyperlink_color = ACCENT_DARK;
        visuals.window_corner_radius = egui::CornerRadius::same(0);
        visuals.menu_corner_radius = egui::CornerRadius::same(0);
        visuals.window_shadow = egui::Shadow::NONE;
        visuals.popup_shadow = egui::Shadow::NONE;
        for widget in [
            &mut visuals.widgets.noninteractive,
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
            &mut visuals.widgets.open,
        ] {
            widget.corner_radius = egui::CornerRadius::same(0);
        }
        visuals.widgets.noninteractive.bg_fill = CANVAS;
        visuals.widgets.noninteractive.weak_bg_fill = CANVAS;
        visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, INK);
        visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, INK);
        visuals.widgets.inactive.bg_fill = CANVAS;
        visuals.widgets.inactive.weak_bg_fill = CANVAS;
        visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.5_f32, INK);
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.5_f32, INK);
        visuals.widgets.hovered.bg_fill = INK;
        visuals.widgets.hovered.weak_bg_fill = INK;
        visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.5_f32, INK);
        visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.5_f32, CANVAS);
        visuals.widgets.active.bg_fill = ACCENT_DARK;
        visuals.widgets.active.weak_bg_fill = ACCENT_DARK;
        visuals.widgets.active.bg_stroke = egui::Stroke::new(2.0_f32, ACCENT_DARK);
        visuals.widgets.active.fg_stroke = egui::Stroke::new(2.0_f32, CANVAS);
        visuals.widgets.open.bg_fill = INK;
        visuals.widgets.open.weak_bg_fill = INK;
        visuals.widgets.open.bg_stroke = egui::Stroke::new(1.5_f32, INK);
        visuals.widgets.open.fg_stroke = egui::Stroke::new(1.5_f32, CANVAS);
        visuals
    }

    fn card() -> egui::Frame {
        egui::Frame::new()
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.5_f32, INK))
            .corner_radius(0)
            .inner_margin(egui::Margin::symmetric(18, 16))
    }

    fn primary_button(
        ui: &mut egui::Ui,
        text: impl Into<String>,
        min_width: f32,
    ) -> egui::Response {
        Self::primary_button_enabled(ui, text, min_width, true)
    }

    fn primary_button_enabled(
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
                        .size(14.0),
                )
                .corner_radius(0)
                .min_size(egui::vec2(min_width, 40.0)),
            )
        })
        .inner
    }

    fn secondary_button(
        ui: &mut egui::Ui,
        text: impl Into<String>,
        min_width: f32,
    ) -> egui::Response {
        ui.add(
            egui::Button::new(
                egui::RichText::new(text)
                    .family(semibold_family())
                    .size(13.0),
            )
            .corner_radius(0)
            .min_size(egui::vec2(min_width, 40.0)),
        )
    }

    fn list_button(ui: &mut egui::Ui, text: impl Into<String>, selected: bool) -> egui::Response {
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
                        .size(12.0),
                )
                .corner_radius(0)
                .min_size(egui::vec2(ui.available_width(), 40.0)),
            )
        })
        .inner
    }

    fn ghost_button(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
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
                        .size(13.0),
                )
                .frame(false)
                .min_size(egui::vec2(0.0, 40.0)),
            )
        })
        .inner
    }

    fn status_row(ui: &mut egui::Ui, label_text: &str, value: &str, accent: bool) {
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 30.0), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        painter.text(
            egui::pos2(rect.left(), rect.center().y),
            egui::Align2::LEFT_CENTER,
            label_text,
            egui::FontId::new(10.0, semibold_family()),
            MUTED,
        );
        painter.text(
            egui::pos2(rect.right(), rect.center().y),
            egui::Align2::RIGHT_CENTER,
            value,
            egui::FontId::new(13.0, semibold_family()),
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

    fn nav_tab(ui: &mut egui::Ui, text: &str, active: bool, width: f32) -> egui::Response {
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
                        .size(11.0),
                )
                .frame(false)
                .min_size(egui::vec2(width, 32.0)),
            )
        })
        .inner
    }

    fn nav_bar(ui: &mut egui::Ui, model: &Model, actions: &UnboundedSender<Action>) {
        let nav = ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("LIMINA")
                    .family(display_family())
                    .size(12.0)
                    .color(INK),
            );
            ui.add_space(18.0);
            let status = Self::nav_tab(ui, "Status", model.view == View::Status, 46.0);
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
                    egui::Stroke::new(2.0_f32, ACCENT),
                );
            }
            let layout = Self::nav_tab(ui, "Layout", model.view == View::Layout, 52.0);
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
                    egui::Stroke::new(2.0_f32, ACCENT),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let ready = model.link_error.is_none() && !model.status.role.is_empty();
                let response = ui.label(
                    egui::RichText::new(if ready {
                        "daemon online"
                    } else {
                        "daemon offline"
                    })
                    .size(10.0)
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

    fn focus_map(ui: &mut egui::Ui, model: &Model) {
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 150.0), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, CANVAS);
        painter.rect_stroke(
            rect,
            0.0,
            egui::Stroke::new(1.5_f32, INK),
            egui::StrokeKind::Inside,
        );
        let focus_peer = model.status.peer.as_deref();
        let remote_focus = focus_peer.is_some();
        let peer =
            focus_peer.or_else(|| model.status.peers.first().map(|peer| peer.peer_id.as_str()));
        let node_w = ((width - 112.0) / 2.0).clamp(120.0, 176.0);
        let node_h = 58.0;
        let y = rect.center().y - 2.0;
        let local = egui::Rect::from_min_size(
            egui::pos2(rect.left() + 24.0, y - node_h / 2.0),
            egui::vec2(node_w, node_h),
        );
        let remote = egui::Rect::from_min_size(
            egui::pos2(rect.right() - 24.0 - node_w, y - node_h / 2.0),
            egui::vec2(node_w, node_h),
        );
        let start = local.right_center();
        let end = remote.left_center();
        let time = ui.ctx().input(|i| i.time) as f32;
        if remote_focus {
            painter.line_segment([start, end], egui::Stroke::new(1.5_f32, INK));
            let t = (time * 0.55).fract();
            let p = start + (end - start) * t;
            painter.circle_filled(p, 4.0, ACCENT);
            let pulse = 2.5 + (time * 3.0).sin().abs() * 2.0;
            painter.circle_stroke(p, pulse, egui::Stroke::new(1.0_f32, ACCENT));
        } else {
            painter.add(egui::Shape::dashed_line(
                &[start, end],
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(190, 182, 182)),
                5.0,
                5.0,
            ));
        }

        Self::map_node(&painter, local, !remote_focus, "LOCAL NODE", "This screen");
        let remote_label = peer
            .map(|id| peer_short(Some(id)))
            .unwrap_or_else(|| "not paired".to_owned());
        Self::map_node(
            &painter,
            remote,
            remote_focus,
            if remote_focus {
                "PEER FOCUS"
            } else {
                "PEER STANDBY"
            },
            &remote_label,
        );

        let caption = if remote_focus {
            "INPUT ROUTED TO PAIRED MACHINE"
        } else {
            "INPUT STAYS ON THIS SCREEN"
        };
        painter.text(
            egui::pos2(rect.left() + 24.0, rect.top() + 16.0),
            egui::Align2::LEFT_TOP,
            caption,
            egui::FontId::new(10.0, semibold_family()),
            MUTED,
        );
        // Keep the active node visibly alive without a decorative glow.
        let active = if remote_focus { remote } else { local };
        let pulse = 1.2 + (time * 2.4).sin().abs() * 1.8;
        painter.rect_stroke(
            active.expand(4.0),
            0.0,
            egui::Stroke::new(pulse, ACCENT.gamma_multiply(0.8)),
            egui::StrokeKind::Outside,
        );
    }

    fn map_node(
        painter: &egui::Painter,
        rect: egui::Rect,
        active: bool,
        eyebrow: &str,
        value: &str,
    ) {
        let fill = if active { ACCENT } else { CANVAS };
        let text = INK;
        painter.rect_filled(rect, 0.0, fill);
        painter.rect_stroke(
            rect,
            0.0,
            egui::Stroke::new(1.5_f32, if active { ACCENT } else { INK }),
            egui::StrokeKind::Inside,
        );
        painter.text(
            egui::pos2(rect.left() + 10.0, rect.top() + 9.0),
            egui::Align2::LEFT_TOP,
            eyebrow,
            egui::FontId::new(10.0, semibold_family()),
            if active { INK } else { MUTED },
        );
        painter.text(
            egui::pos2(rect.left() + 10.0, rect.top() + 28.0),
            egui::Align2::LEFT_TOP,
            value,
            egui::FontId::new(14.0, semibold_family()),
            text,
        );
    }

    fn pair_map(ui: &mut egui::Ui) {
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 86.0), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, CANVAS);
        painter.rect_stroke(
            rect,
            0.0,
            egui::Stroke::new(1.5_f32, INK),
            egui::StrokeKind::Inside,
        );
        let node_w = ((width - 92.0) / 2.0).clamp(112.0, 160.0);
        let node_h = 42.0;
        let left = egui::Rect::from_min_size(
            egui::pos2(rect.left() + 20.0, rect.center().y - node_h / 2.0),
            egui::vec2(node_w, node_h),
        );
        let right = egui::Rect::from_min_size(
            egui::pos2(rect.right() - 20.0 - node_w, rect.center().y - node_h / 2.0),
            egui::vec2(node_w, node_h),
        );
        for (node, title) in [(left, "THIS  NODE"), (right, "OTHER  NODE")] {
            painter.rect_stroke(
                node,
                0.0,
                egui::Stroke::new(1.5_f32, INK),
                egui::StrokeKind::Inside,
            );
            painter.text(
                node.center(),
                egui::Align2::CENTER_CENTER,
                title,
                egui::FontId::new(10.0, semibold_family()),
                INK,
            );
        }
        let start = left.right_center();
        let end = right.left_center();
        painter.add(egui::Shape::dashed_line(
            &[start, end],
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(190, 182, 182)),
            5.0,
            5.0,
        ));
        let time = ui.ctx().input(|i| i.time) as f32;
        let t = (time * 0.7).fract();
        let dot = start + (end - start) * t;
        painter.circle_filled(dot, 3.5, ACCENT);
        painter.circle_stroke(
            dot,
            7.0,
            egui::Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.5)),
        );
    }

    fn status_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
        if model.link_error.is_some() && model.status.role.is_empty() {
            ui.add_space(24.0);
            ui.label(display("Daemon offline", 32.0));
            ui.add_space(6.0);
            ui.label(muted(
                "Start the local service, then retry. Pairing and layout controls stay available once it responds.",
                13.0,
            ));
            ui.add_space(20.0);
            egui::Frame::new()
                .fill(CANVAS)
                .stroke(egui::Stroke::new(1.5_f32, ERROR))
                .corner_radius(0)
                .inner_margin(egui::Margin::same(20))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(semibold("No daemon connection", 16.0));
                    ui.add_space(4.0);
                    if let Some(error) = model.link_error.as_ref() {
                        ui.label(muted(error, 11.0));
                        ui.add_space(12.0);
                    }
                    ui.horizontal_wrapped(|ui| {
                        if AgentApp::primary_button_enabled(ui, "Initialize", 130.0, !model.busy)
                            .clicked()
                        {
                            let _ = actions.send(Action::Initialize);
                        }
                        if Self::secondary_button(ui, "Retry", 80.0).clicked() {
                            let _ = actions.send(Action::Refresh);
                        }
                        if model.busy {
                            ui.spinner();
                        }
                    });
                    if let Some(error) = model.error.as_ref() {
                        ui.add_space(10.0);
                        ui.label(egui::RichText::new(error).size(11.0).color(ERROR));
                    }
                });
            return;
        }

        ui.add_space(20.0);
        ui.label(display(focus_title(model), 29.0));
        ui.add_space(6.0);
        ui.label(muted(focus_detail(model), 13.0));
        ui.add_space(12.0);
        Self::focus_map(ui, model);
        ui.add_space(14.0);

        Self::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            Self::status_row(
                ui,
                "CAPTURE",
                if model.status.enabled {
                    "active"
                } else {
                    "suspended"
                },
                !model.status.enabled,
            );
            Self::status_row(
                ui,
                "LINK",
                if model.status.connected {
                    "connected"
                } else {
                    "not connected"
                },
                model.status.connected,
            );
            Self::status_row(
                ui,
                "MACHINES",
                &format!("{} paired", model.status.peers.len()),
                false,
            );
            let peer = model
                .status
                .peer
                .as_deref()
                .or_else(|| model.status.peers.first().map(|peer| peer.peer_id.as_str()));
            Self::status_row(ui, "PEER", &peer_short(peer), false);
            let lock = if model.status.lock.is_empty() || model.status.lock == "Unknown" {
                "Not reported"
            } else {
                model.status.lock.as_str()
            };
            Self::status_row(ui, "LOCK", lock, false);
        });

        ui.add_space(14.0);
        let primary_width = ui.available_width();
        if !model.status.enabled {
            if Self::primary_button(ui, "Resume capture", primary_width).clicked() {
                let _ = actions.send(Action::Resume);
            }
        } else if Self::primary_button(ui, "Pair a device", primary_width).clicked() {
            let _ = actions.send(Action::Pair);
        }
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if model.status.enabled {
                if Self::secondary_button(ui, "Stop", 72.0).clicked() {
                    let _ = actions.send(Action::Suspend);
                }
                if Self::secondary_button(ui, "Reconnect", 112.0).clicked() {
                    let _ = actions.send(Action::Reconnect);
                }
            }
            if Self::secondary_button(ui, "Layout", 92.0).clicked() {
                let _ = actions.send(Action::ShowLayout);
            }
            if Self::ghost_button(ui, "Close").clicked() {
                let _ = actions.send(Action::Suspend);
                let _ = actions.send(Action::Hide);
            }
        });

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.label(label(if model.status.enabled {
                "EMERGENCY FOCUS"
            } else {
                "CAPTURE PAUSED"
            }));
            ui.label(
                egui::RichText::new(if model.status.enabled {
                    "Ctrl + Alt + Shift + F12"
                } else {
                    "Local input is not forwarded"
                })
                .family(semibold_family())
                .size(10.0)
                .color(MUTED),
            );
        });
        if let Some(error) = model.error.as_ref() {
            ui.add_space(14.0);
            ui.label(egui::RichText::new(error).size(11.0).color(ERROR));
        }
        if let Some(error) = model.link_error.as_ref() {
            ui.add_space(8.0);
            ui.label(muted(error, 10.0));
        }
        if let Some(notice) = model.notice.as_ref() {
            ui.add_space(10.0);
            ui.label(muted(notice, 11.0));
        }
    }

    fn pairing_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
        ui.horizontal(|ui| {
            if Self::ghost_button(ui, "Back").clicked() {
                let _ = actions.send(Action::Show);
            }
        });
        ui.add_space(18.0);
        ui.label(display("Pair a device", 32.0));
        ui.add_space(6.0);
        ui.label(muted(
            "Pair two equal nodes. One shows a code; the other enters it.",
            13.0,
        ));
        if model.pairing.is_none() {
            ui.add_space(14.0);
            Self::pair_map(ui);
            ui.add_space(16.0);
        } else {
            ui.add_space(14.0);
        }

        if let Some(pairing) = model.pairing.clone() {
            egui::Frame::new()
                .fill(ACCENT)
                .corner_radius(0)
                .inner_margin(egui::Margin::same(24))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        egui::RichText::new("SHOW THIS CODE ON THE OTHER NODE")
                            .family(semibold_family())
                            .size(11.0)
                            .color(INK),
                    );
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new(grouped_code(&pairing.code))
                            .monospace()
                            .size(40.0)
                            .color(INK),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "Listening on {}",
                            bind_address(&pairing.address)
                        ))
                        .size(11.0)
                        .color(INK),
                    );
                });
            ui.add_space(14.0);
            Self::pair_map(ui);
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if Self::secondary_button(ui, "Cancel", 100.0).clicked() {
                    let _ = actions.send(Action::Cancel);
                }
                ui.spinner();
                ui.label(muted("waiting for the other node…", 11.0));
            });
        } else {
            if Self::primary_button(ui, "Show a code here", 205.0).clicked() {
                let _ = actions.send(Action::StartPairing);
            }
            if model.busy {
                ui.spinner();
            }
            ui.add_space(18.0);
            ui.label(semibold("Or connect to another node", 13.0));
            ui.add_space(8.0);
            if Self::secondary_button(ui, "Scan LAN", 104.0).clicked() {
                let _ = actions.send(Action::Discover);
            }
            if model.discovery_busy {
                ui.spinner();
                ui.label(muted("searching…", 11.0));
            }
            for peer in &model.discovered {
                let address = format!("{}:{}", peer.address.ip(), peer.announcement.pair_port);
                let selected = model.address == address;
                if AgentApp::list_button(
                    ui,
                    format!("{}   {}", peer.announcement.name, address),
                    selected,
                )
                .clicked()
                {
                    model.address = address.clone();
                }
            }
            ui.add_space(18.0);
            ui.label(label("ADDRESS"));
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(CANVAS)
                .stroke(egui::Stroke::new(1.5_f32, INK))
                .corner_radius(0)
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut model.address)
                            .hint_text(egui::RichText::new("host:7382").color(MUTED))
                            .frame(false)
                            .desired_width(f32::INFINITY),
                    );
                });
            ui.add_space(12.0);
            ui.label(label("CODE"));
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(CANVAS)
                .stroke(egui::Stroke::new(1.5_f32, INK))
                .corner_radius(0)
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut model.code)
                            .hint_text(egui::RichText::new("1234 5678").color(MUTED))
                            .char_limit(12)
                            .font(egui::FontId::new(15.0, egui::FontFamily::Monospace))
                            .frame(false)
                            .desired_width(f32::INFINITY),
                    );
                    if response.changed() {
                        model.code.retain(|ch| ch.is_ascii_digit());
                        model.code.truncate(8);
                    }
                });
            ui.add_space(14.0);
            ui.horizontal_wrapped(|ui| {
                let ready = !model.address.trim().is_empty() && model.code.len() == 8;
                if AgentApp::primary_button_enabled(ui, "Pair", 92.0, ready && !model.busy)
                    .clicked()
                {
                    let _ = actions.send(Action::Submit {
                        address: model.address.trim().to_owned(),
                        code: model.code.clone(),
                    });
                }
                if Self::ghost_button(ui, "Cancel").clicked() {
                    let _ = actions.send(Action::Cancel);
                }
                if model.busy {
                    ui.spinner();
                }
            });
        }

        if let Some(error) = model.error.as_ref() {
            ui.add_space(14.0);
            ui.label(egui::RichText::new(error).size(11.0).color(ERROR));
        }
        if let Some(notice) = model.notice.as_ref() {
            ui.add_space(10.0);
            ui.label(muted(notice, 11.0));
        }
    }
}

fn side_label(side: &str) -> &str {
    match side {
        "left" => "Left edge",
        "right" => "Right edge",
        "top" => "Top edge",
        "bottom" => "Bottom edge",
        _ => "Unplaced",
    }
}

fn peer_by_id<'a>(model: &'a Model, peer_id: &str) -> Option<&'a limina_ipc::PeerView> {
    model
        .status
        .peers
        .iter()
        .find(|peer| peer.peer_id == peer_id)
}

fn peer_label(peer: &limina_ipc::PeerView) -> String {
    if peer.name.is_empty() || peer.name == "paired" {
        peer_short(Some(&peer.peer_id))
    } else {
        format!("{}  {}", peer.name, peer_short(Some(&peer.peer_id)))
    }
}

fn peer_chip_label(peer: &limina_ipc::PeerView) -> String {
    if peer.name.is_empty() || peer.name == "paired" {
        peer_short(Some(&peer.peer_id))
    } else {
        peer.name.clone()
    }
}

fn assigned_peer(model: &Model, side: &str) -> Option<String> {
    model
        .layout_sides
        .iter()
        .find(|(_, assigned)| assigned == side)
        .map(|(peer, _)| peer.clone())
}

fn assign_peer(model: &mut Model, side: &str, peer_id: String) {
    for (id, assigned) in &mut model.layout_sides {
        if *assigned == side {
            *assigned = String::new();
        }
        if *id == peer_id {
            *assigned = side.to_owned();
        }
    }
}

fn edge_row(ui: &mut egui::Ui, model: &mut Model, side: &'static str) {
    let current = assigned_peer(model, side);
    let current_label = current
        .as_deref()
        .and_then(|id| peer_by_id(model, id))
        .map(peer_chip_label)
        .unwrap_or_else(|| "Unassigned".to_owned());
    let connected = current
        .as_deref()
        .and_then(|id| peer_by_id(model, id))
        .is_some_and(|peer| peer.connected);
    let mut chosen: Option<String> = None;
    let row_width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(row_width, 44.0), egui::Sense::hover());
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink2(egui::vec2(0.0, 4.0)))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    child.add_sized(
        [80.0, 26.0],
        egui::Label::new(label(side_label(side).to_uppercase())).truncate(),
    );
    child.add_space(4.0);
    let combo_width = (row_width - 198.0).max(100.0);
    let response = egui::ComboBox::from_id_salt(format!("layout-side-{side}"))
        .selected_text(
            egui::RichText::new(current_label)
                .family(semibold_family())
                .size(12.0),
        )
        .width(combo_width)
        .height(220.0)
        .show_ui(&mut child, |ui| {
            if ui
                .selectable_label(current.is_none(), "Unassigned")
                .clicked()
            {
                chosen = Some(String::new());
            }
            for peer in &model.status.peers {
                let selected = current.as_deref() == Some(peer.peer_id.as_str());
                if ui.selectable_label(selected, peer_label(peer)).clicked() {
                    chosen = Some(peer.peer_id.clone());
                }
            }
        });
    let _ = response;
    child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        if current.is_some() {
            let pulse = 0.55 + 0.45 * (ui.ctx().input(|i| i.time) as f32 * 2.2).sin().abs();
            let (dot, _) = ui.allocate_exact_size(egui::vec2(6.0, 6.0), egui::Sense::hover());
            ui.painter().rect_filled(
                dot,
                0.0,
                if connected {
                    ACCENT.gamma_multiply(pulse)
                } else {
                    MUTED
                },
            );
        }
        ui.label(
            egui::RichText::new(if current.is_some() && !connected {
                "offline"
            } else if current.is_some() {
                "connected"
            } else {
                ""
            })
            .size(10.0)
            .color(if connected { ACCENT_DARK } else { MUTED }),
        );
    });
    ui.painter().line_segment(
        [
            egui::pos2(rect.left(), rect.bottom()),
            egui::pos2(rect.right(), rect.bottom()),
        ],
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(232, 227, 227)),
    );
    if let Some(peer_id) = chosen {
        assign_peer(model, side, peer_id);
    }
}

fn layout_center(ui: &mut egui::Ui, model: &Model) {
    let paired = model.status.peers.len();
    let pulse = 0.35 + 0.65 * (ui.ctx().input(|i| i.time) as f32 * 2.0).sin().abs();
    egui::Frame::new()
        .fill(INK)
        .corner_radius(0)
        .inner_margin(egui::Margin::symmetric(16, 18))
        .show(ui, |ui| {
            ui.set_width(124.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    egui::RichText::new("THIS SCREEN")
                        .family(semibold_family())
                        .size(10.0)
                        .color(egui::Color32::from_rgb(190, 184, 184)),
                );
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new("Local")
                        .family(display_family())
                        .size(21.0)
                        .color(CANVAS),
                );
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(format!(
                        "{paired} linked machine{}",
                        if paired == 1 { "" } else { "s" }
                    ))
                    .size(10.0)
                    .color(egui::Color32::from_rgb(190, 184, 184)),
                );
                ui.add_space(14.0);
                let (dot, _) = ui.allocate_exact_size(egui::vec2(24.0, 4.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(dot, 0.0, ACCENT.gamma_multiply(pulse));
            });
        });
}

fn layout_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
    ui.add_space(16.0);
    ui.label(display("Screen arrangement", 29.0));
    ui.add_space(6.0);
    ui.label(muted(
        "Moving the pointer across an assigned edge moves keyboard and pointer control.",
        13.0,
    ));
    ui.add_space(14.0);

    if !model.layout_seeded
        || model.layout_sides.len() != model.status.peers.len()
        || model.layout_revision_seen != model.status.layout_revision.unwrap_or(0)
    {
        seed_layout(model);
    }
    if model.status.peers.is_empty() {
        egui::Frame::new()
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.5_f32, INK))
            .corner_radius(0)
            .inner_margin(egui::Margin::same(20))
            .show(ui, |ui| {
                ui.label(semibold("No paired machines", 16.0));
                ui.add_space(4.0);
                ui.label(muted(
                    "Pair a machine first, then place it on an edge of this screen.",
                    12.0,
                ));
                ui.add_space(12.0);
                if AgentApp::primary_button(ui, "Pair a device", 170.0).clicked() {
                    let _ = actions.send(Action::Pair);
                }
            });
        return;
    }

    let edge_list = |ui: &mut egui::Ui, model: &mut Model| {
        ui.label(label("ASSIGNED EDGES"));
        ui.add_space(4.0);
        egui::Frame::new()
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.5_f32, INK))
            .corner_radius(0)
            .inner_margin(egui::Margin::symmetric(12, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                for side in ["top", "left", "right", "bottom"] {
                    edge_row(ui, model, side);
                }
            });
    };
    if ui.available_width() < 470.0 {
        layout_center(ui, model);
        ui.add_space(12.0);
        edge_list(ui, model);
    } else {
        ui.horizontal(|ui| {
            layout_center(ui, model);
            ui.add_space(14.0);
            ui.vertical(|ui| {
                edge_list(ui, model);
            });
        });
    }
    ui.add_space(12.0);
    let specs: Vec<String> = model
        .layout_sides
        .iter()
        .filter(|(_, side)| !side.is_empty())
        .map(|(peer, side)| format!("0:{side}:{peer}:0"))
        .collect();
    let has_duplicate = {
        let mut sides: Vec<&str> = model
            .layout_sides
            .iter()
            .map(|(_, side)| side.as_str())
            .filter(|side| !side.is_empty())
            .collect();
        sides.sort_unstable();
        sides.windows(2).any(|pair| pair[0] == pair[1])
    };
    if AgentApp::primary_button_enabled(
        ui,
        "Apply arrangement",
        190.0,
        !has_duplicate && !specs.is_empty(),
    )
    .clicked()
    {
        let _ = actions.send(Action::ApplyLayout(specs));
    }
    if has_duplicate {
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new("Each edge needs a different machine")
                .size(11.0)
                .color(ERROR),
        );
    }
    ui.add_space(8.0);
    ui.label(muted(
        "A machine can sit on only one edge. Unassigned edges do not trigger focus.",
        10.0,
    ));
    ui.add_space(12.0);
    egui::CollapsingHeader::new(
        egui::RichText::new("Advanced edge syntax")
            .family(semibold_family())
            .size(11.0)
            .color(MUTED),
    )
    .show(ui, |ui| {
        ui.label(muted("FROM:SIDE:PEER_HEX:TO, one edge per line", 10.0));
        egui::Frame::new()
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.5_f32, INK))
            .corner_radius(0)
            .inner_margin(egui::Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut model.layout_text)
                        .desired_rows(4)
                        .font(egui::FontId::new(12.0, egui::FontFamily::Monospace))
                        .frame(false)
                        .desired_width(f32::INFINITY),
                );
            });
        if AgentApp::secondary_button(ui, "Apply advanced text", 170.0).clicked() {
            let specs = model
                .layout_text
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            let _ = actions.send(Action::ApplyLayout(specs));
        }
    });
    if let Some(error) = model.error.as_ref() {
        ui.add_space(10.0);
        ui.label(egui::RichText::new(error).size(11.0).color(ERROR));
    }
    if let Some(notice) = model.notice.as_ref() {
        ui.add_space(8.0);
        ui.label(muted(notice, 11.0));
    }
}

impl eframe::App for AgentApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Ok(mut slot) = self.repaint.lock() {
            *slot = Some(ctx.clone());
        }
        let Ok(mut model) = self.model.lock() else {
            return;
        };
        if ctx.input(|input| input.viewport().close_requested()) {
            self.suspend_now();
            if self.native_wayland || !model.tray_available {
                // winit cannot hide or unminimize a Wayland toplevel. Quitting
                // is preferable to a permanently minimized or black window.
                std::process::exit(0);
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            model.visible = false;
        }
        if model.visible != self.was_visible {
            if model.visible {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                if !self.native_wayland {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                ctx.request_repaint();
            } else if !self.native_wayland {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
            self.was_visible = model.visible;
        }
        if !model.visible {
            return;
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(CANVAS)
                    .inner_margin(egui::Margin::same(28)),
            )
            .show(ctx, |ui| {
                if matches!(model.view, View::Status | View::Layout) {
                    Self::nav_bar(ui, &model, &self.actions);
                }
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    match model.view {
                        View::Pairing => Self::pairing_view(ui, &mut model, &self.actions),
                        View::Layout => layout_view(ui, &mut model, &self.actions),
                        View::Status => Self::status_view(ui, &mut model, &self.actions),
                    }
                });
            });
        drop(model);
        ctx.request_repaint_after(Duration::from_millis(33));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(id: &str, name: &str) -> limina_ipc::PeerView {
        limina_ipc::PeerView {
            peer_id: id.to_owned(),
            name: name.to_owned(),
            address: None,
            connected: false,
        }
    }

    #[test]
    fn assigning_a_peer_moves_it_without_duplicating_a_side() {
        let mut model = Model::default();
        model.status.peers = vec![
            peer("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "alpha"),
            peer("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "beta"),
        ];
        model.layout_sides = vec![
            (
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                "left".to_owned(),
            ),
            (
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
                "right".to_owned(),
            ),
        ];
        assign_peer(
            &mut model,
            "left",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
        );
        assert_eq!(model.layout_sides[0].1, "");
        assert_eq!(model.layout_sides[1].1, "left");
        assign_peer(&mut model, "left", String::new());
        assert_eq!(model.layout_sides[0].1, "");
        assert_eq!(model.layout_sides[1].1, "");
    }
}

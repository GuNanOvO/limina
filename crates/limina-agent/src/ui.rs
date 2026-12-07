use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Lang, set_lang, t, tr};
use crate::model::{Action, Model, View, bind_address, grouped_code, peer_short};
use crate::settings::Settings;

const CANVAS: egui::Color32 = egui::Color32::from_rgb(255, 255, 255);
const INK: egui::Color32 = egui::Color32::from_rgb(17, 17, 17);
const MUTED: egui::Color32 = egui::Color32::from_rgb(92, 88, 88);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(199, 90, 107);
const ACCENT_DARK: egui::Color32 = egui::Color32::from_rgb(166, 66, 82);
const ERROR: egui::Color32 = egui::Color32::from_rgb(157, 38, 44);
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn semibold_family() -> egui::FontFamily {
    egui::FontFamily::Name(std::sync::Arc::from("inter-semibold"))
}

fn display_family() -> egui::FontFamily {
    egui::FontFamily::Name(std::sync::Arc::from("inter-display"))
}

fn semibold(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(t(text.into()))
        .family(semibold_family())
        .size(size)
        .color(INK)
}

fn display(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(t(text.into()))
        .family(display_family())
        .size(size)
        .color(INK)
}

fn muted(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(t(text.into())).size(size).color(MUTED)
}

fn label(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(t(text.into()))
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
    settings: Settings,
    close_prompt: bool,
    quitting: bool,
    was_visible: bool,
    native_wayland: bool,
}

impl AgentApp {
    pub fn new(
        model: Arc<Mutex<Model>>,
        actions: UnboundedSender<Action>,
        repaint: Arc<Mutex<Option<egui::Context>>>,
        socket: std::path::PathBuf,
        settings: Settings,
        initially_visible: bool,
        native_wayland: bool,
    ) -> Self {
        Self {
            model,
            actions,
            repaint,
            socket,
            settings,
            close_prompt: false,
            quitting: false,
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

    fn shutdown_now(socket: std::path::PathBuf) {
        use std::io::{Read, Write};
        let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&socket) else {
            return;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        if stream.write_all(b"{\"cmd\":\"shutdown\"}\n").is_err() {
            return;
        }
        let mut reply = [0u8; 1024];
        let _ = stream.read(&mut reply);
    }

    fn close_dialog(&mut self, ctx: &egui::Context) {
        let tray = !self.native_wayland
            && self
                .model
                .lock()
                .map(|model| model.tray_available)
                .unwrap_or(false);
        let mut choice = None;
        let escape = ctx.input(|input| input.key_pressed(egui::Key::Escape));
        egui::Modal::new(egui::Id::new("close-limina-modal"))
            .frame(
                egui::Frame::new()
                    .fill(CANVAS)
                    .stroke(egui::Stroke::new(1.5_f32, INK))
                    .inner_margin(egui::Margin::same(20)),
            )
            .show(ctx, |ui| {
                ui.set_width(360.0);
                ui.label(display(tr("Close Limina?", "关闭 Limina？"), 24.0));
                ui.add_space(6.0);
                ui.label(muted(
                    "Quit stops the daemon and input helper. Keeping it in the tray leaves a background process.",
                    12.0,
                ));
                ui.add_space(16.0);
                ui.vertical(|ui| {
                    if AgentApp::primary_button(ui, "Quit Limina", 360.0).clicked() {
                        choice = Some(true);
                    }
                    if tray && Self::secondary_button(ui, "Keep in tray", 360.0).clicked() {
                        choice = Some(false);
                    }
                    if Self::ghost_button(ui, "Cancel").clicked() || escape {
                        self.close_prompt = false;
                    }
                });
            });
        match choice {
            Some(true) => {
                self.close_prompt = false;
                self.quitting = true;
                let socket = self.socket.clone();
                std::thread::spawn(move || {
                    Self::shutdown_now(socket);
                    let _ = std::process::Command::new("systemctl")
                        .args(["--user", "stop", "limina-bridge.service"])
                        .status();
                    std::process::exit(0);
                });
            }
            Some(false) => {
                self.suspend_now();
                let _ = self.actions.send(Action::Hide);
                self.close_prompt = false;
            }
            None => {}
        }
    }

    fn title_bar(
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
            egui::FontId::new(12.0, display_family()),
            INK,
        );
        let mode = if !model.status.enabled {
            tr("capture paused", "捕获已暂停")
        } else {
            tr("session active", "会话运行中")
        };
        ui.painter().text(
            egui::pos2(rect.left() + 64.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            mode,
            egui::FontId::new(10.0, semibold_family()),
            MUTED,
        );
        if response.drag_started() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        ui.painter().text(
            egui::pos2(rect.right() - 118.0, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            format!("v{VERSION}"),
            egui::FontId::new(9.0, semibold_family()),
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
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if minimize.as_ref().is_some_and(|response| response.clicked()) {
            let _ = actions.send(Action::Minimize);
        }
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
        let cjk_paths = [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        ];
        let cjk = cjk_paths.iter().find_map(|path| std::fs::read(path).ok());
        if let Some(bytes) = cjk {
            fonts.font_data.insert(
                "cjk".to_owned(),
                Arc::new(egui::FontData::from_owned(bytes)),
            );
        }
        fonts.families.insert(
            egui::FontFamily::Name(std::sync::Arc::from("inter-semibold")),
            vec!["inter-semibold".to_owned()],
        );
        fonts.families.insert(
            egui::FontFamily::Name(std::sync::Arc::from("inter-display")),
            vec!["inter-display".to_owned()],
        );
        if fonts.font_data.contains_key("cjk") {
            if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                family.insert(0, "inter".to_owned());
                family.push("cjk".to_owned());
            }
            for name in ["inter-semibold", "inter-display"] {
                if let Some(family) = fonts
                    .families
                    .get_mut(&egui::FontFamily::Name(std::sync::Arc::from(name)))
                {
                    family.push("cjk".to_owned());
                }
            }
        } else if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            family.insert(0, "inter".to_owned());
        }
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
                    egui::RichText::new(t(text.into()))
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
                egui::RichText::new(t(text.into()))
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
                    egui::RichText::new(t(text.into()))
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
                    egui::RichText::new(t(text.into()))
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
            t(label_text),
            egui::FontId::new(10.0, semibold_family()),
            MUTED,
        );
        painter.text(
            egui::pos2(rect.right(), rect.center().y),
            egui::Align2::RIGHT_CENTER,
            t(value),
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
                    egui::RichText::new(t(text))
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
            let settings_tab = Self::nav_tab(ui, "Settings", model.view == View::Settings, 62.0);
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
                    egui::Stroke::new(2.0_f32, ACCENT),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let ready = model.link_error.is_none() && !model.status.role.is_empty();
                let response = ui.label(
                    egui::RichText::new(t(if ready {
                        "daemon online"
                    } else {
                        "daemon offline"
                    }))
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
            t(caption),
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
            t(eyebrow),
            egui::FontId::new(10.0, semibold_family()),
            if active { INK } else { MUTED },
        );
        painter.text(
            egui::pos2(rect.left() + 10.0, rect.top() + 28.0),
            egui::Align2::LEFT_TOP,
            t(value),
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
                t(title),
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
                &format!("{} {}", model.status.peers.len(), tr("paired", "已配对")),
                false,
            );
            let network_name = model
                .status
                .active_network
                .as_deref()
                .and_then(|id| {
                    model
                        .status
                        .networks
                        .iter()
                        .find(|network| network.id == id)
                })
                .map(|network| network.name.clone())
                .unwrap_or_else(|| "none".to_owned());
            Self::status_row(ui, "NETWORK", &network_name, false);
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
        if model.status.active_network.is_none() {
            if Self::primary_button(ui, "Pair a device", primary_width).clicked() {
                let _ = actions.send(Action::Pair);
            }
        } else if !model.status.enabled {
            if Self::primary_button(ui, "Resume capture", primary_width).clicked() {
                let _ = actions.send(Action::Resume);
            }
        } else if Self::primary_button(ui, "Pair a device", primary_width).clicked() {
            let _ = actions.send(Action::Pair);
        }
        ui.add_space(6.0);
        let active_network = model
            .status
            .active_network
            .as_deref()
            .and_then(|id| {
                model
                    .status
                    .networks
                    .iter()
                    .find(|network| network.id == id)
            })
            .map(|network| (network.id.clone(), network.name.clone()));
        ui.horizontal_wrapped(|ui| {
            if model.status.enabled {
                if Self::secondary_button(ui, "Pause", 92.0).clicked() {
                    let _ = actions.send(Action::Suspend);
                }
                if Self::secondary_button(ui, "Reconnect", 112.0).clicked() {
                    let _ = actions.send(Action::Reconnect);
                }
            }
            if let Some((id, name)) = active_network.clone() {
                if Self::secondary_button(ui, "Leave network", 130.0).clicked() {
                    model.confirm = Some(crate::model::ConfirmKind::LeaveNetwork { id, name });
                }
                if Self::secondary_button(ui, "Close network", 130.0).clicked() {
                    model.confirm = Some(crate::model::ConfirmKind::CloseNetwork {
                        id: active_network
                            .as_ref()
                            .map(|value| value.0.clone())
                            .unwrap_or_default(),
                        name: active_network
                            .as_ref()
                            .map(|value| value.1.clone())
                            .unwrap_or_default(),
                    });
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

        let inactive: Vec<_> = model
            .status
            .networks
            .iter()
            .filter(|network| !network.active && !network.closed)
            .cloned()
            .collect();
        if !inactive.is_empty() {
            ui.add_space(10.0);
            ui.label(label("OTHER NETWORKS"));
            ui.add_space(4.0);
            for network in inactive {
                ui.horizontal(|ui| {
                    ui.label(semibold(&network.name, 12.0));
                    if Self::secondary_button(ui, "Activate", 86.0).clicked() {
                        let _ = actions.send(Action::NetworkActivate(network.id.clone()));
                    }
                });
            }
        }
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

    fn settings_view(
        ui: &mut egui::Ui,
        model: &Model,
        settings: &mut Settings,
        actions: &UnboundedSender<Action>,
    ) {
        ui.add_space(20.0);
        ui.label(display("Settings", 29.0));
        ui.add_space(6.0);
        ui.label(muted(
            "Control how Limina starts and how it resumes capture.",
            13.0,
        ));
        ui.add_space(18.0);

        let mut changed = false;
        let mut autostart_error = None;
        egui::Frame::new()
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.5_f32, INK))
            .corner_radius(0)
            .inner_margin(egui::Margin::same(18))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(label(tr("STARTUP", "启动")));
                ui.add_space(6.0);
                if ui
                    .checkbox(&mut settings.autostart, t("Start Limina at login"))
                    .changed()
                {
                    if let Err(err) = settings.set_autostart(settings.autostart) {
                        autostart_error = Some(err.to_string());
                    }
                    changed = true;
                }
                ui.add_space(8.0);
                if ui
                    .checkbox(&mut settings.auto_resume, t("Resume capture on launch"))
                    .changed()
                {
                    changed = true;
                }
                ui.add_space(12.0);
                ui.label(label(tr("LANGUAGE", "语言")));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .selectable_label(settings.lang() == Lang::Zh, "简体中文")
                        .clicked()
                    {
                        settings.language = "zh".to_owned();
                        set_lang(Lang::Zh);
                        changed = true;
                    }
                    if ui
                        .selectable_label(settings.lang() == Lang::En, "English")
                        .clicked()
                    {
                        settings.language = "en".to_owned();
                        set_lang(Lang::En);
                        changed = true;
                    }
                });
                ui.add_space(12.0);
                ui.label(muted(
                    "Autostart launches the tray and edge bridge only. The privileged daemon/helper stay off until explicit setup or a manual start.",
                    10.0,
                ));
                if let Some(error) = autostart_error.as_ref() {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(error).size(10.0).color(ERROR));
                }
            });
        if changed {
            settings.apply_language();
            let _ = settings.save();
        }
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            if Self::secondary_button(ui, "Status", 100.0).clicked() {
                let _ = actions.send(Action::Show);
            }
            if Self::ghost_button(ui, "Close").clicked() {
                let _ = actions.send(Action::Suspend);
                let _ = actions.send(Action::Hide);
            }
        });
        if !model.status.enabled {
            ui.add_space(10.0);
            ui.label(muted(
                "Capture is suspended. Resume from Status after closing Settings.",
                11.0,
            ));
        }
        ui.add_space(10.0);
        ui.label(muted(format!("Limina v{VERSION}"), 10.0));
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
            "Any member of the active network can show a code; the joiner enters it and is admitted to the whole network.",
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
                    if let Some(network) = pairing.network_name.as_deref() {
                        ui.label(
                            egui::RichText::new(format!("{}: {network}", tr("NETWORK", "网络")))
                                .size(10.0)
                                .color(INK),
                        );
                        ui.add_space(6.0);
                    }
                    ui.label(
                        egui::RichText::new(tr(
                            "SHOW THIS CODE ON THE OTHER NODE",
                            "在另一台设备上输入此配对码",
                        ))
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
                            "{} {}",
                            tr("Listening on", "监听于"),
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

fn peer_hex(peer: limina_proto::PeerId) -> String {
    let mut out = String::with_capacity(32);
    for byte in peer.0 {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn parse_peer_id(text: &str) -> Option<limina_proto::PeerId> {
    if text.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    for index in (0..text.len()).step_by(2) {
        id[index / 2] = u8::from_str_radix(&text[index..index + 2], 16).ok()?;
    }
    Some(limina_proto::PeerId(id))
}

fn topology_neighbour(
    topology: &limina_layout::Topology,
    from: limina_proto::PeerId,
    side: limina_proto::Side,
) -> Option<limina_proto::PeerId> {
    topology
        .edges()
        .iter()
        .find(|edge| edge.from == from && edge.side == side)
        .map(|edge| edge.to)
}

fn topology_label(topology: &limina_layout::Topology, peer: limina_proto::PeerId) -> String {
    let name = topology.node_name(peer).unwrap_or("node");
    let short = peer_short(Some(&peer_hex(peer)));
    if name == "paired" || name == "node" || name.is_empty() {
        short
    } else {
        format!("{name}  {short}")
    }
}

fn side_display(side: limina_proto::Side) -> &'static str {
    match side {
        limina_proto::Side::Left => tr("Left", "左"),
        limina_proto::Side::Right => tr("Right", "右"),
        limina_proto::Side::Top => tr("Top", "上"),
        limina_proto::Side::Bottom => tr("Bottom", "下"),
    }
}

fn layout_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
    ui.add_space(16.0);
    ui.label(display("Device topology", 29.0));
    ui.add_space(6.0);
    ui.label(muted(
        "Each machine is a device card. Its four sides show the neighbour on that edge; the list is shared by every member.",
        13.0,
    ));
    ui.add_space(12.0);
    let Some(active) = model.status.active_network.clone() else {
        egui::Frame::new()
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.5_f32, INK))
            .corner_radius(0)
            .inner_margin(egui::Margin::same(20))
            .show(ui, |ui| {
                ui.label(semibold("No active network", 16.0));
                ui.add_space(4.0);
                ui.label(muted(
                    "Pair a device to create a network, or activate a stored one below.",
                    12.0,
                ));
                ui.add_space(12.0);
                if AgentApp::primary_button(ui, "Pair a device", 170.0).clicked() {
                    let _ = actions.send(Action::Pair);
                }
                if AgentApp::secondary_button(ui, "New network", 130.0).clicked() {
                    let _ = actions.send(Action::NetworkCreate);
                }
            });
        network_switcher(ui, model, actions);
        return;
    };
    let Some(network) = model
        .status
        .networks
        .iter()
        .find(|network| network.id == active)
        .cloned()
    else {
        return;
    };
    let Some(announce) = model.status.topology.clone() else {
        ui.label(muted("Topology is not available yet.", 12.0));
        return;
    };
    let topology = match limina_layout::Topology::from_announcement(announce) {
        Ok(topology) => topology,
        Err(err) => {
            ui.label(egui::RichText::new(format!("Topology rejected: {err}")).color(ERROR));
            return;
        }
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(label("ACTIVE NETWORK"));
        ui.label(semibold(&network.name, 13.0));
        ui.label(muted(
            format!("{} {}", topology.nodes().len(), tr("members", "台设备")),
            11.0,
        ));
        if AgentApp::secondary_button(ui, "Reconnect", 100.0).clicked() {
            let _ = actions.send(Action::Reconnect);
        }
    });
    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        if AgentApp::secondary_button(ui, "Pair a device", 130.0).clicked() {
            let _ = actions.send(Action::Pair);
        }
        if AgentApp::secondary_button(ui, "New network", 116.0).clicked() {
            let _ = actions.send(Action::NetworkCreate);
        }
        if AgentApp::secondary_button(ui, "Leave network", 130.0).clicked() {
            model.confirm = Some(crate::model::ConfirmKind::LeaveNetwork {
                id: network.id.clone(),
                name: network.name.clone(),
            });
        }
        if AgentApp::secondary_button(ui, "Close network for everyone", 210.0).clicked() {
            model.confirm = Some(crate::model::ConfirmKind::CloseNetwork {
                id: network.id.clone(),
                name: network.name.clone(),
            });
        }
    });
    ui.add_space(14.0);
    ui.label(label("DEVICES"));
    ui.add_space(6.0);

    let local = parse_peer_id(&model.status.local_peer_id);
    topology_canvas(
        ui,
        &topology,
        &model.status.peer_outputs,
        local,
        actions,
        &mut model.error,
    );
    ui.add_space(10.0);
    let mut nodes = topology.nodes().to_vec();
    nodes.sort_by_key(|node| {
        (
            local != Some(node.peer),
            node.name.to_ascii_lowercase(),
            peer_hex(node.peer),
        )
    });
    let mut edit: Option<(
        limina_proto::PeerId,
        limina_proto::Side,
        Option<limina_proto::PeerId>,
    )> = None;
    for node in &nodes {
        let is_local = local == Some(node.peer);
        let connected = is_local
            || model
                .status
                .peers
                .iter()
                .any(|peer| peer.peer_id == peer_hex(node.peer) && peer.connected);
        egui::Frame::new()
            .fill(if is_local {
                egui::Color32::from_rgb(251, 244, 245)
            } else {
                CANVAS
            })
            .stroke(egui::Stroke::new(
                if is_local { 2.0_f32 } else { 1.2_f32 },
                if is_local { ACCENT } else { INK },
            ))
            .corner_radius(0)
            .inner_margin(egui::Margin::same(14))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let name = if node.name.is_empty() {
                        "node"
                    } else {
                        node.name.as_str()
                    };
                    ui.label(semibold(name, 15.0));
                    ui.label(muted(peer_short(Some(&peer_hex(node.peer))), 10.0));
                    if is_local {
                        ui.label(label(tr("THIS NODE", "本机")));
                    }
                    let status = if connected {
                        tr("online", "在线")
                    } else {
                        tr("offline", "离线")
                    };
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(muted(status, 10.0));
                    });
                });
                ui.add_space(6.0);
                egui::Grid::new(("device-sides", node.peer.0))
                    .num_columns(4)
                    .spacing(egui::vec2(8.0, 8.0))
                    .show(ui, |ui| {
                        for pair in [
                            [limina_proto::Side::Left, limina_proto::Side::Right],
                            [limina_proto::Side::Top, limina_proto::Side::Bottom],
                        ] {
                            for side in pair {
                                ui.label(label(side_display(side)));
                                let current = topology_neighbour(&topology, node.peer, side);
                                let current_label = current
                                    .map(|peer| topology_label(&topology, peer))
                                    .unwrap_or_else(|| t("Unassigned"));
                                egui::ComboBox::from_id_salt((
                                    "device-side",
                                    node.peer.0,
                                    side as u8,
                                ))
                                .selected_text(current_label.clone())
                                .width(175.0)
                                .show_ui(ui, |ui| {
                                    if ui
                                        .selectable_label(current.is_none(), t("Unassigned"))
                                        .clicked()
                                    {
                                        edit = Some((node.peer, side, None));
                                    }
                                    for other in &nodes {
                                        if other.peer == node.peer {
                                            continue;
                                        }
                                        if ui
                                            .selectable_label(
                                                current == Some(other.peer),
                                                topology_label(&topology, other.peer),
                                            )
                                            .clicked()
                                        {
                                            edit = Some((node.peer, side, Some(other.peer)));
                                        }
                                    }
                                });
                            }
                            ui.end_row();
                        }
                    });
            });
        ui.add_space(8.0);
    }

    if let Some((from, side, target)) = edit {
        let author = local.unwrap_or(from);
        let mut edited = topology.clone();
        if let Some(to) = target {
            let shapes = canvas_shapes(&nodes, &model.status.peer_outputs);
            let from_pos = edited
                .nodes()
                .iter()
                .find(|node| node.peer == from)
                .map(|node| (node.x, node.y));
            if let (Some(from_pos), Some(from_shape), Some(to_shape)) =
                (from_pos, shapes.get(&from.0), shapes.get(&to.0))
            {
                let (x, y) = side_aligned_position(
                    from_pos,
                    (from_shape.width, from_shape.height),
                    (to_shape.width, to_shape.height),
                    side,
                );
                let _ = edited.set_position(author, to, x, y);
            }
        }
        let result = match target {
            Some(to) => edited.set_edge(author, from, side, to).map(Some),
            None => edited.clear_edge(author, from, side),
        };
        match result {
            Ok(Some(announce)) => {
                let _ = actions.send(Action::SetTopology(announce));
            }
            Ok(None) => {}
            Err(err) => model.error = Some(format!("topology rejected: {err}")),
        }
    }

    ui.add_space(6.0);
    network_switcher(ui, model, actions);
    if let Some(error) = model.error.as_ref() {
        ui.add_space(10.0);
        ui.label(egui::RichText::new(error).size(11.0).color(ERROR));
    }
    if let Some(notice) = model.notice.as_ref() {
        ui.add_space(8.0);
        ui.label(muted(notice, 11.0));
    }
}

fn side_aligned_position(
    from: (i32, i32),
    from_size: (i32, i32),
    to_size: (i32, i32),
    side: limina_proto::Side,
) -> (i32, i32) {
    match side {
        limina_proto::Side::Right => (from.0 + from_size.0, from.1 + (from_size.1 - to_size.1) / 2),
        limina_proto::Side::Left => (from.0 - to_size.0, from.1 + (from_size.1 - to_size.1) / 2),
        limina_proto::Side::Bottom => {
            (from.0 + (from_size.0 - to_size.0) / 2, from.1 + from_size.1)
        }
        limina_proto::Side::Top => (from.0 + (from_size.0 - to_size.0) / 2, from.1 - to_size.1),
    }
}

#[derive(Clone, Debug)]
struct DeviceShape {
    outputs: Vec<(i32, i32, u16, u16)>,
    width: i32,
    height: i32,
}

#[derive(Clone, Debug)]
struct CanvasViewport {
    min_x: f32,
    min_y: f32,
    scale: f32,
    origin: egui::Pos2,
}

#[derive(Clone, Debug)]
struct CanvasDrag {
    peer: [u8; 16],
    start: egui::Pos2,
    pointer: egui::Pos2,
    viewport: CanvasViewport,
}

#[derive(Clone, Debug, Default)]
struct CanvasState {
    positions: BTreeMap<[u8; 16], egui::Pos2>,
    drag: Option<CanvasDrag>,
    pending: Option<CanvasPending>,
}

#[derive(Clone, Debug)]
struct CanvasPending {
    revision: u64,
    positions: BTreeMap<[u8; 16], egui::Pos2>,
    edges: Vec<(
        limina_proto::PeerId,
        limina_proto::Side,
        limina_proto::PeerId,
    )>,
    since: std::time::Instant,
}

fn canvas_shapes(
    nodes: &[limina_proto::TopologyNode],
    peer_outputs: &[limina_ipc::PeerOutputs],
) -> BTreeMap<[u8; 16], DeviceShape> {
    let mut shapes = BTreeMap::new();
    for node in nodes {
        let hex_peer = peer_hex(node.peer);
        let mut outputs: Vec<(i32, i32, u16, u16)> = peer_outputs
            .iter()
            .find(|report| report.peer_id == hex_peer)
            .map(|report| {
                report
                    .outputs
                    .iter()
                    .filter(|output| output.width > 0 && output.height > 0)
                    .map(|output| (output.x, output.y, output.width, output.height))
                    .collect()
            })
            .unwrap_or_default();
        if outputs.is_empty() {
            outputs.push((0, 0, 1920, 1080));
        }
        let min_x = outputs.iter().map(|(x, _, _, _)| *x).min().unwrap_or(0);
        let min_y = outputs.iter().map(|(_, y, _, _)| *y).min().unwrap_or(0);
        for output in &mut outputs {
            output.0 -= min_x;
            output.1 -= min_y;
        }
        let width = outputs
            .iter()
            .map(|(x, _, w, _)| x + i32::from(*w))
            .max()
            .unwrap_or(1920)
            .max(1);
        let height = outputs
            .iter()
            .map(|(_, y, _, h)| y + i32::from(*h))
            .max()
            .unwrap_or(1080)
            .max(1);
        shapes.insert(
            node.peer.0,
            DeviceShape {
                outputs,
                width,
                height,
            },
        );
    }
    shapes
}

fn canvas_viewport(
    rect: egui::Rect,
    positions: &BTreeMap<[u8; 16], egui::Pos2>,
    shapes: &BTreeMap<[u8; 16], DeviceShape>,
) -> CanvasViewport {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for (peer, position) in positions {
        let Some(shape) = shapes.get(peer) else {
            continue;
        };
        min_x = min_x.min(position.x);
        min_y = min_y.min(position.y);
        max_x = max_x.max(position.x + shape.width as f32);
        max_y = max_y.max(position.y + shape.height as f32);
    }
    if !min_x.is_finite() || max_x <= min_x || max_y <= min_y {
        return CanvasViewport {
            min_x: 0.0,
            min_y: 0.0,
            scale: 0.2,
            origin: rect.min + egui::vec2(28.0, 28.0),
        };
    }
    let scale = ((rect.width() - 56.0) / (max_x - min_x).max(1.0))
        .min((rect.height() - 64.0) / (max_y - min_y).max(1.0))
        .clamp(0.02, 0.45);
    let used_w = (max_x - min_x) * scale;
    let used_h = (max_y - min_y) * scale;
    CanvasViewport {
        min_x,
        min_y,
        scale,
        origin: egui::pos2(
            rect.left() + 28.0 + (rect.width() - 56.0 - used_w).max(0.0) / 2.0,
            rect.top() + 28.0 + (rect.height() - 64.0 - used_h).max(0.0) / 2.0,
        ),
    }
}

fn resolve_canvas_overlaps(
    positions: &mut BTreeMap<[u8; 16], egui::Pos2>,
    shapes: &BTreeMap<[u8; 16], DeviceShape>,
) {
    const GAP: f32 = 40.0;
    let peers: Vec<[u8; 16]> = positions.keys().copied().collect();
    for _ in 0..12 {
        let mut moved = false;
        for (index, a) in peers.iter().enumerate() {
            for b in peers.iter().skip(index + 1) {
                let (Some(pa), Some(pb), Some(sa), Some(sb)) = (
                    positions.get(a),
                    positions.get(b),
                    shapes.get(a),
                    shapes.get(b),
                ) else {
                    continue;
                };
                let overlap_x =
                    (pa.x + sa.width as f32).min(pb.x + sb.width as f32) - pa.x.max(pb.x);
                let overlap_y =
                    (pa.y + sa.height as f32).min(pb.y + sb.height as f32) - pa.y.max(pb.y);
                if overlap_x <= 0.0 || overlap_y <= 0.0 {
                    continue;
                }
                moved = true;
                let a_x = pa.x;
                let a_y = pa.y;
                if let Some(pb) = positions.get_mut(b) {
                    if overlap_x <= overlap_y {
                        if pb.x >= a_x {
                            pb.x += overlap_x + GAP;
                        } else {
                            pb.x -= overlap_x + GAP;
                        }
                    } else if pb.y >= a_y {
                        pb.y += overlap_y + GAP;
                    } else {
                        pb.y -= overlap_y + GAP;
                    }
                }
            }
        }
        if !moved {
            break;
        }
    }
}

fn topology_canvas(
    ui: &mut egui::Ui,
    topology: &limina_layout::Topology,
    peer_outputs: &[limina_ipc::PeerOutputs],
    local: Option<limina_proto::PeerId>,
    actions: &UnboundedSender<Action>,
    error: &mut Option<String>,
) {
    let nodes = topology.nodes().to_vec();
    if nodes.len() < 2 {
        return;
    }
    let shapes = canvas_shapes(&nodes, peer_outputs);
    let sizes: Vec<(limina_proto::PeerId, i32, i32)> = nodes
        .iter()
        .filter_map(|node| {
            shapes
                .get(&node.peer.0)
                .map(|shape| (node.peer, shape.width, shape.height))
        })
        .collect();

    let state_id = egui::Id::new("limina-layout-canvas-state");
    let mut state: CanvasState = ui.data(|data| data.get_temp(state_id)).unwrap_or_default();
    let mut positions = std::mem::take(&mut state.positions);
    let mut drag = state.drag.take();
    let mut pending = state.pending.take();

    if let Some(commit) = pending.as_ref() {
        if topology.revision() >= commit.revision || commit.since.elapsed() > Duration::from_secs(3)
        {
            pending = None;
        } else {
            positions = commit.positions.clone();
        }
    }
    if pending.is_none() {
        if drag.is_some() {
            // Keep the drag accumulator stable while the pointer is down.
        } else if nodes.iter().all(|node| node.x == 0 && node.y == 0) {
            positions.clear();
            let gap = 180;
            let total: i32 = nodes
                .iter()
                .filter_map(|node| shapes.get(&node.peer.0))
                .map(|shape| shape.width)
                .sum::<i32>()
                + gap * (nodes.len().saturating_sub(1) as i32);
            let max_h = nodes
                .iter()
                .filter_map(|node| shapes.get(&node.peer.0))
                .map(|shape| shape.height)
                .max()
                .unwrap_or(1080);
            let mut cursor = -total / 2;
            for node in &nodes {
                let shape = shapes.get(&node.peer.0);
                let width = shape.map(|shape| shape.width).unwrap_or(1920);
                let height = shape.map(|shape| shape.height).unwrap_or(1080);
                positions.insert(
                    node.peer.0,
                    egui::pos2(cursor as f32, ((max_h - height) / 2) as f32),
                );
                cursor += width + gap;
            }
        } else {
            for node in &nodes {
                positions.insert(node.peer.0, egui::pos2(node.x as f32, node.y as f32));
            }
        }
    }

    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), 300.0),
        egui::Sense::hover(),
    );
    let idle_viewport = canvas_viewport(rect, &positions, &shapes);
    let viewport = drag
        .as_ref()
        .map(|drag| drag.viewport.clone())
        .unwrap_or_else(|| idle_viewport.clone());
    let mut guide_x: Option<f32> = None;
    let mut guide_y: Option<f32> = None;
    let mut released = false;

    for node in &nodes {
        let Some(shape) = shapes.get(&node.peer.0) else {
            continue;
        };
        let Some(position) = positions.get(&node.peer.0).copied() else {
            continue;
        };
        let card = egui::Rect::from_min_size(
            viewport.origin
                + egui::vec2(
                    (position.x - viewport.min_x) * viewport.scale,
                    (position.y - viewport.min_y) * viewport.scale,
                ),
            egui::vec2(
                shape.width as f32 * viewport.scale,
                shape.height as f32 * viewport.scale,
            ),
        );
        let response = ui.interact(
            card,
            egui::Id::new(("topology-node", node.peer.0)),
            egui::Sense::drag(),
        );
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        }
        if response.drag_started() && drag.is_none() {
            pending = None;
            let pointer = response
                .interact_pointer_pos()
                .or_else(|| ui.input(|input| input.pointer.interact_pos()))
                .unwrap_or(card.center());
            drag = Some(CanvasDrag {
                peer: node.peer.0,
                start: position,
                pointer,
                viewport: idle_viewport.clone(),
            });
        }
        if response.dragged() {
            if let Some(current) = drag.as_mut() {
                if current.peer == node.peer.0 {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                    let pointer = response
                        .interact_pointer_pos()
                        .or_else(|| ui.input(|input| input.pointer.interact_pos()))
                        .unwrap_or(current.pointer);
                    let raw = current.start
                        + (pointer - current.pointer) / current.viewport.scale.max(0.02);
                    let snap = (10.0 / current.viewport.scale.max(0.02)).max(1.0);
                    let mut snapped = raw;
                    let mut best_dx = snap + 1.0;
                    let mut best_dy = snap + 1.0;
                    let mut best_x_line = raw.x;
                    let mut best_y_line = raw.y;
                    for other in &nodes {
                        if other.peer == node.peer {
                            continue;
                        }
                        let (Some(other_pos), Some(other_shape)) =
                            (positions.get(&other.peer.0), shapes.get(&other.peer.0))
                        else {
                            continue;
                        };
                        for candidate in [other_pos.x, other_pos.x + other_shape.width as f32] {
                            for target in [raw.x, raw.x + shape.width as f32] {
                                let distance = (candidate - target).abs();
                                if distance < best_dx {
                                    best_dx = distance;
                                    snapped.x = raw.x + candidate - target;
                                    best_x_line = candidate;
                                }
                            }
                        }
                        let center_x =
                            other_pos.x + other_shape.width as f32 / 2.0 - shape.width as f32 / 2.0;
                        let distance = (center_x - raw.x).abs();
                        if distance < best_dx {
                            best_dx = distance;
                            snapped.x = center_x;
                            best_x_line = other_pos.x + other_shape.width as f32 / 2.0;
                        }
                        for candidate in [other_pos.y, other_pos.y + other_shape.height as f32] {
                            for target in [raw.y, raw.y + shape.height as f32] {
                                let distance = (candidate - target).abs();
                                if distance < best_dy {
                                    best_dy = distance;
                                    snapped.y = raw.y + candidate - target;
                                    best_y_line = candidate;
                                }
                            }
                        }
                        let center_y = other_pos.y + other_shape.height as f32 / 2.0
                            - shape.height as f32 / 2.0;
                        let distance = (center_y - raw.y).abs();
                        if distance < best_dy {
                            best_dy = distance;
                            snapped.y = center_y;
                            best_y_line = other_pos.y + other_shape.height as f32 / 2.0;
                        }
                    }
                    positions.insert(node.peer.0, snapped);
                    if best_dx <= snap {
                        guide_x = Some(best_x_line);
                    }
                    if best_dy <= snap {
                        guide_y = Some(best_y_line);
                    }
                }
            }
        }
        if response.drag_stopped() && drag.as_ref().is_some_and(|drag| drag.peer == node.peer.0) {
            released = true;
        }
    }

    if drag.is_some() && !released && !ui.input(|input| input.pointer.any_down()) {
        // The window can lose the release event (focus change/overlay). Never
        // leave the viewport and drag accumulator frozen forever.
        drag = None;
    }
    if released {
        resolve_canvas_overlaps(&mut positions, &shapes);
        if let Some(min_x) = positions
            .values()
            .map(|position| position.x)
            .reduce(f32::min)
        {
            if let Some(min_y) = positions
                .values()
                .map(|position| position.y)
                .reduce(f32::min)
            {
                for position in positions.values_mut() {
                    position.x -= min_x;
                    position.y -= min_y;
                }
            }
        }
        let author = local.unwrap_or(nodes[0].peer);
        let mut edited = topology.clone();
        for node in &nodes {
            if let Some(position) = positions.get(&node.peer.0) {
                let x = position.x.round() as i32;
                let y = position.y.round() as i32;
                if let Err(err) = edited.set_position(author, node.peer, x, y) {
                    *error = Some(err.to_string());
                }
                positions.insert(node.peer.0, egui::pos2(x as f32, y as f32));
            }
        }
        let synced = match edited.sync_edges_from_positions(author, &sizes) {
            Ok(Some(announce)) => announce,
            Ok(None) => edited.announcement(),
            Err(err) => {
                *error = Some(err.to_string());
                edited.announcement()
            }
        };
        let pending_edges = synced
            .edges
            .iter()
            .map(|edge| (edge.from, edge.side, edge.to))
            .collect();
        pending = Some(CanvasPending {
            revision: synced.revision,
            positions: positions.clone(),
            edges: pending_edges,
            since: std::time::Instant::now(),
        });
        let _ = actions.send(Action::SetTopology(synced));
        drag = None;
    }

    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, egui::Color32::from_rgb(248, 245, 246));
    painter.rect_stroke(
        rect,
        0.0,
        egui::Stroke::new(1.0_f32, INK),
        egui::StrokeKind::Inside,
    );

    let active_peer = drag.as_ref().map(|drag| drag.peer);
    let mut order: Vec<usize> = (0..nodes.len()).collect();
    order.sort_by_key(|index| active_peer == Some(nodes[*index].peer.0));
    for index in order {
        let node = &nodes[index];
        let Some(shape) = shapes.get(&node.peer.0) else {
            continue;
        };
        let Some(position) = positions.get(&node.peer.0).copied() else {
            continue;
        };
        let card = egui::Rect::from_min_size(
            viewport.origin
                + egui::vec2(
                    (position.x - viewport.min_x) * viewport.scale,
                    (position.y - viewport.min_y) * viewport.scale,
                ),
            egui::vec2(
                shape.width as f32 * viewport.scale,
                shape.height as f32 * viewport.scale,
            ),
        );
        let active = local == Some(node.peer);
        let bezel = egui::Color32::from_rgb(42, 41, 45);
        painter.rect_filled(card, 2.0, bezel);
        for (ox, oy, ow, oh) in &shape.outputs {
            let output_rect = egui::Rect::from_min_size(
                card.min + egui::vec2(*ox as f32 * viewport.scale, *oy as f32 * viewport.scale),
                egui::vec2(
                    f32::from(*ow) * viewport.scale,
                    f32::from(*oh) * viewport.scale,
                ),
            )
            .shrink(4.0_f32.min(card.width() / 5.0).min(card.height() / 5.0));
            painter.rect_filled(
                output_rect,
                1.0,
                if active {
                    egui::Color32::from_rgb(255, 247, 249)
                } else {
                    egui::Color32::from_rgb(250, 249, 249)
                },
            );
            painter.rect_stroke(
                output_rect,
                1.0,
                egui::Stroke::new(1.0_f32, if active { ACCENT } else { MUTED }),
                egui::StrokeKind::Inside,
            );
        }
        painter.rect_stroke(
            card,
            2.0,
            egui::Stroke::new(
                if active { 2.0_f32 } else { 1.2_f32 },
                if active { ACCENT } else { INK },
            ),
            egui::StrokeKind::Inside,
        );
        painter.text(
            card.left_top() + egui::vec2(4.0, -17.0),
            egui::Align2::LEFT_TOP,
            topology_label(topology, node.peer),
            egui::FontId::new(11.0, semibold_family()),
            INK,
        );
        painter.text(
            card.left_bottom() + egui::vec2(5.0, -13.0),
            egui::Align2::LEFT_TOP,
            format!("{}×{}", shape.width, shape.height),
            egui::FontId::new(8.0, egui::FontFamily::Monospace),
            MUTED,
        );
        if card.height() > 52.0 {
            painter.text(
                card.left_top() + egui::vec2(6.0, 6.0),
                egui::Align2::LEFT_TOP,
                if active {
                    tr("THIS NODE", "本机").to_owned()
                } else {
                    peer_short(Some(&peer_hex(node.peer)))
                },
                egui::FontId::new(8.5, semibold_family()),
                MUTED,
            );
        }
    }

    let seams: Vec<(
        limina_proto::PeerId,
        limina_proto::Side,
        limina_proto::PeerId,
    )> = pending
        .as_ref()
        .map(|pending| pending.edges.clone())
        .unwrap_or_else(|| {
            topology
                .edges()
                .iter()
                .map(|edge| (edge.from, edge.side, edge.to))
                .collect()
        });
    for (from, side, to) in seams {
        let (Some(from_pos), Some(from_shape), Some(to_pos), Some(to_shape)) = (
            positions.get(&from.0),
            shapes.get(&from.0),
            positions.get(&to.0),
            shapes.get(&to.0),
        ) else {
            continue;
        };
        let (start, end) = match side {
            limina_proto::Side::Right | limina_proto::Side::Left => {
                let top = from_pos.y.max(to_pos.y);
                let bottom =
                    (from_pos.y + from_shape.height as f32).min(to_pos.y + to_shape.height as f32);
                let x = if side == limina_proto::Side::Right {
                    from_pos.x + from_shape.width as f32
                } else {
                    from_pos.x
                };
                (egui::pos2(x, top), egui::pos2(x, bottom))
            }
            limina_proto::Side::Top | limina_proto::Side::Bottom => {
                let left = from_pos.x.max(to_pos.x);
                let right =
                    (from_pos.x + from_shape.width as f32).min(to_pos.x + to_shape.width as f32);
                let y = if side == limina_proto::Side::Bottom {
                    from_pos.y + from_shape.height as f32
                } else {
                    from_pos.y
                };
                (egui::pos2(left, y), egui::pos2(right, y))
            }
        };
        if end.x <= start.x && end.y <= start.y {
            continue;
        }
        let screen = |point: egui::Pos2| {
            viewport.origin
                + egui::vec2(
                    (point.x - viewport.min_x) * viewport.scale,
                    (point.y - viewport.min_y) * viewport.scale,
                )
        };
        painter.line_segment(
            [screen(start), screen(end)],
            egui::Stroke::new(2.0_f32, ACCENT),
        );
    }

    if let Some(x) = guide_x {
        let line_x = viewport.origin.x + (x - viewport.min_x) * viewport.scale;
        painter.line_segment(
            [
                egui::pos2(line_x, rect.top() + 4.0),
                egui::pos2(line_x, rect.bottom() - 4.0),
            ],
            egui::Stroke::new(1.0_f32, ACCENT),
        );
    }
    if let Some(y) = guide_y {
        let line_y = viewport.origin.y + (y - viewport.min_y) * viewport.scale;
        painter.line_segment(
            [
                egui::pos2(rect.left() + 4.0, line_y),
                egui::pos2(rect.right() - 4.0, line_y),
            ],
            egui::Stroke::new(1.0_f32, ACCENT),
        );
    }

    ui.data_mut(|data| {
        data.insert_temp(
            state_id,
            CanvasState {
                positions,
                drag,
                pending,
            },
        );
    });
}

fn network_switcher(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
    let inactive: Vec<_> = model
        .status
        .networks
        .iter()
        .filter(|network| !network.active && !network.closed)
        .cloned()
        .collect();
    if inactive.is_empty() {
        return;
    }
    ui.add_space(16.0);
    ui.label(label("OTHER NETWORKS"));
    ui.add_space(4.0);
    for network in inactive {
        egui::Frame::new()
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.0_f32, MUTED))
            .corner_radius(0)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(semibold(&network.name, 12.0));
                    ui.label(muted(
                        format!(
                            "{} {} · {}",
                            network.members.len(),
                            tr("members", "台设备"),
                            tr("inactive", "未激活")
                        ),
                        10.0,
                    ));
                    if AgentApp::secondary_button(ui, "Activate", 86.0).clicked() {
                        let _ = actions.send(Action::NetworkActivate(network.id.clone()));
                    }
                });
            });
    }
}

fn network_confirm_dialog(
    ctx: &egui::Context,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
) {
    let Some(kind) = model.confirm.clone() else {
        return;
    };
    let (id, name, is_leave) = match &kind {
        crate::model::ConfirmKind::LeaveNetwork { id, name } => (id.clone(), name.clone(), true),
        crate::model::ConfirmKind::CloseNetwork { id, name } => (id.clone(), name.clone(), false),
    };
    let mut confirmed = false;
    let mut cancel = ctx.input(|input| input.key_pressed(egui::Key::Escape));
    egui::Modal::new(egui::Id::new("network-confirm-modal"))
        .frame(
            egui::Frame::new()
                .fill(CANVAS)
                .stroke(egui::Stroke::new(1.5_f32, INK))
                .inner_margin(egui::Margin::same(20)),
        )
        .show(ctx, |ui| {
            ui.set_width(380.0);
            ui.label(display(tr("Confirm network action", "确认网络操作"), 24.0));
            ui.add_space(6.0);
            ui.label(semibold(&name, 15.0));
            ui.add_space(4.0);
            ui.label(muted(
                if is_leave {
                    "This node leaves the active network and removes its local pairings for it. Other stored networks stay inactive."
                } else {
                    "This dissolves the network for every member. All members disconnect and the network id becomes a permanent tombstone."
                },
                12.0,
            ));
            ui.add_space(16.0);
            ui.vertical(|ui| {
                if AgentApp::primary_button(ui, "Confirm", 380.0).clicked() {
                    confirmed = true;
                }
                if AgentApp::ghost_button(ui, "Cancel").clicked() {
                    cancel = true;
                }
            });
        });
    if confirmed {
        if is_leave {
            let _ = actions.send(Action::NetworkLeave(id));
        } else {
            let _ = actions.send(Action::NetworkClose(id));
        }
        model.confirm = None;
    } else if cancel {
        model.confirm = None;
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
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_prompt = true;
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
        if !model.visible && self.native_wayland {
            // winit cannot hide/unminimize a native Wayland toplevel. Treat a
            // Hide request as the close prompt instead of freezing this frame.
            model.visible = true;
            self.was_visible = true;
            self.close_prompt = true;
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
                Self::title_bar(ui, ctx, &model, &self.actions, self.native_wayland);
                if matches!(model.view, View::Status | View::Layout | View::Settings) {
                    Self::nav_bar(ui, &model, &self.actions);
                }
                egui::ScrollArea::vertical()
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        match model.view {
                            View::Pairing => Self::pairing_view(ui, &mut model, &self.actions),
                            View::Layout => layout_view(ui, &mut model, &self.actions),
                            View::Settings => {
                                Self::settings_view(ui, &model, &mut self.settings, &self.actions)
                            }
                            View::Status => Self::status_view(ui, &mut model, &self.actions),
                        }
                    });
            });
        network_confirm_dialog(ctx, &mut model, &self.actions);
        if self.quitting {
            egui::Modal::new(egui::Id::new("quitting-modal"))
                .frame(
                    egui::Frame::new()
                        .fill(CANVAS)
                        .stroke(egui::Stroke::new(1.5_f32, INK))
                        .inner_margin(egui::Margin::same(20)),
                )
                .show(ctx, |ui| {
                    ui.set_width(300.0);
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(semibold("Stopping Limina…", 15.0));
                    });
                });
        }
        let busy = model.busy;
        drop(model);
        if self.close_prompt {
            self.close_dialog(ctx);
        }
        if self.quitting || busy {
            ctx.request_repaint_after(Duration::from_millis(100));
        } else {
            // The focus map is informational, not worth a continuous
            // software-GL repaint. It updates with the 900ms status poll and
            // with real input events.
            ctx.request_repaint_after(Duration::from_millis(900));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topology_hex_round_trips() {
        let peer = limina_proto::PeerId([0xab; 16]);
        let text = peer_hex(peer);
        assert_eq!(text.len(), 32);
        assert_eq!(parse_peer_id(&text), Some(peer));
    }
}

#[cfg(test)]
mod canvas_tests {
    use super::*;

    #[test]
    fn dropdown_alignment_places_target_flush() {
        let from = (100, 200);
        let from_size = (1920, 1080);
        let to_size = (1067, 1707);
        assert_eq!(
            side_aligned_position(from, from_size, to_size, limina_proto::Side::Right),
            (2020, 200 - (1707 - 1080) / 2)
        );
        assert_eq!(
            side_aligned_position(from, from_size, to_size, limina_proto::Side::Left),
            (100 - 1067, 200 - (1707 - 1080) / 2)
        );
        assert_eq!(
            side_aligned_position(from, from_size, to_size, limina_proto::Side::Bottom),
            (100 + (1920 - 1067) / 2, 1280)
        );
        assert_eq!(
            side_aligned_position(from, from_size, to_size, limina_proto::Side::Top),
            (100 + (1920 - 1067) / 2, 200 - 1707)
        );
    }

    #[test]
    fn overlapping_cards_are_pushed_apart() {
        let a = [1u8; 16];
        let b = [2u8; 16];
        let mut positions =
            BTreeMap::from([(a, egui::pos2(0.0, 0.0)), (b, egui::pos2(50.0, 50.0))]);
        let mut shapes = BTreeMap::new();
        for peer in [a, b] {
            shapes.insert(
                peer,
                DeviceShape {
                    outputs: vec![(0, 0, 100, 100)],
                    width: 100,
                    height: 100,
                },
            );
        }
        resolve_canvas_overlaps(&mut positions, &shapes);
        let pa = positions[&a];
        let pb = positions[&b];
        let overlap_x = (pa.x + 100.0).min(pb.x + 100.0) - pa.x.max(pb.x);
        let overlap_y = (pa.y + 100.0).min(pb.y + 100.0) - pa.y.max(pb.y);
        assert!(overlap_x <= 0.0 || overlap_y <= 0.0);
    }
}

#[cfg(test)]
mod canvas_drag_tests {
    use super::*;
    use limina_ipc::PeerOutputs;
    use limina_proto::{OutputAnnounce, PeerId};
    use tokio::sync::mpsc::unbounded_channel;

    fn output(id: u16, width: u16, height: u16) -> OutputAnnounce {
        OutputAnnounce {
            id,
            x: 0,
            y: 0,
            width,
            height,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }
    }

    #[test]
    fn dragging_a_card_commits_new_positions_and_edges() {
        let local = PeerId([1; 16]);
        let remote = PeerId([2; 16]);
        let mut topology = limina_layout::Topology::empty(local, "portrait");
        topology.upsert_node(remote, "landscape").expect("remote");
        let peer_outputs = vec![
            PeerOutputs {
                peer_id: "01".repeat(16),
                revision: 1,
                outputs: vec![output(0, 1067, 1707)],
            },
            PeerOutputs {
                peer_id: "02".repeat(16),
                revision: 1,
                outputs: vec![output(0, 1920, 1080)],
            },
        ];
        let (actions, mut received) = unbounded_channel();
        let mut error = None;
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 600.0));
        let mut run = |events: Vec<egui::Event>| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        topology_canvas(
                            ui,
                            &topology,
                            &peer_outputs,
                            Some(local),
                            &actions,
                            &mut error,
                        );
                    });
                },
            );
        };
        run(vec![egui::Event::PointerMoved(egui::pos2(260.0, 150.0))]);
        run(vec![egui::Event::PointerButton {
            pos: egui::pos2(260.0, 150.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        }]);
        run(vec![egui::Event::PointerMoved(egui::pos2(340.0, 150.0))]);
        run(vec![egui::Event::PointerMoved(egui::pos2(520.0, 150.0))]);
        run(vec![egui::Event::PointerButton {
            pos: egui::pos2(520.0, 150.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        }]);
        assert!(error.is_none(), "canvas error: {error:?}");
        let mut announcements = Vec::new();
        while let Ok(action) = received.try_recv() {
            if let crate::model::Action::SetTopology(announce) = action {
                announcements.push(announce);
            }
        }
        assert!(!announcements.is_empty(), "drag did not commit");
        let announce = announcements.last().unwrap();
        assert_eq!(announce.nodes.len(), 2);
        assert!(
            announce.edges.len() >= 2,
            "rearranged cards did not derive an edge: {:?}",
            announce.edges
        );
    }
}

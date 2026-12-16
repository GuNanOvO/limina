mod canvas;
mod modals;
mod theme;
pub(crate) mod views;
mod widgets;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{Action, FeedbackBanner, Model, View};
use crate::settings::Settings;

#[cfg(windows)]
use theme::WINDOW_BORDER;
use theme::{BODY_SIZE, CANVAS, ERROR, INK, semibold};

pub struct AgentApp {
    model: Arc<Mutex<Model>>,
    actions: UnboundedSender<Action>,
    log_path: std::path::PathBuf,
    close_prompt: bool,
    diagnostics_error: Option<String>,
    quitting: bool,
    was_visible: bool,
    native_wayland: bool,
}

impl AgentApp {
    pub fn new(
        model: Arc<Mutex<Model>>,
        actions: UnboundedSender<Action>,
        log_path: std::path::PathBuf,
        initially_visible: bool,
        native_wayland: bool,
    ) -> Self {
        Self {
            model,
            actions,
            log_path,
            close_prompt: false,
            diagnostics_error: None,
            quitting: false,
            was_visible: initially_visible,
            native_wayland,
        }
    }
}

impl AgentApp {
    fn feedback_banner(ui: &mut egui::Ui, model: &Model) {
        let Some(banner) = crate::model::feedback_banner(model) else {
            return;
        };
        let (text, color) = match banner {
            FeedbackBanner::Error(text) => (text, ERROR),
            FeedbackBanner::Notice(text) => (text, INK),
        };
        ui.add_space(8.0);
        egui::Frame::new()
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.5_f32, color))
            .corner_radius(0)
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new(text).size(BODY_SIZE).color(color));
            });
        ui.add_space(4.0);
    }
}

impl AgentApp {
    pub fn update(&mut self, ctx: &egui::Context, settings: &mut Settings, modifier_mask: u8) {
        crate::platform::store_shortcut_modifier_mask(ctx, modifier_mask);
        let Ok(mut model) = self.model.lock() else {
            return;
        };
        if ctx.input(|input| input.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            #[cfg(windows)]
            {
                // The custom title-bar close button sends RequestQuit; a
                // foreign WM_CLOSE here is the installer/Restart Manager or
                // session shutdown and must terminate the whole process.
                if !self.quitting {
                    self.quitting = true;
                    let _ = self.actions.send(Action::Quit);
                }
                ctx.request_repaint();
            }
            #[cfg(not(windows))]
            {
                self.close_prompt = true;
            }
        }
        if model.close_request {
            model.close_request = false;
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
            } else {
                // Windows hides the toplevel so the tray icon is the only
                // way back; Linux keeps its existing minimize behavior.
                #[cfg(windows)]
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                #[cfg(not(windows))]
                if !self.native_wayland {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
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
        // A frameless Windows window has no desktop-drawn edge or shadow;
        // a hairline outline keeps the white canvas distinct from the
        // background.
        #[cfg(windows)]
        let panel = egui::Frame::NONE
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.0_f32, WINDOW_BORDER))
            .inner_margin(egui::Margin::same(28));
        #[cfg(not(windows))]
        let panel = egui::Frame::NONE
            .fill(CANVAS)
            .inner_margin(egui::Margin::same(28));
        egui::CentralPanel::default().frame(panel).show(ctx, |ui| {
            Self::title_bar(ui, ctx, &model, &self.actions, self.native_wayland);
            if !matches!(model.view, View::Pairing) {
                Self::nav_bar(ui, &model, &self.actions);
            }
            Self::feedback_banner(ui, &model);
            egui::ScrollArea::vertical()
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    match model.view {
                        View::Pairing => Self::pairing_view(ui, &mut model, &self.actions),
                        View::Layout => views::layout::layout_view(ui, &mut model, &self.actions),
                        View::Networks => {
                            views::networks::networks_view(ui, &mut model, &self.actions)
                        }
                        View::Settings => {
                            Self::settings_view(ui, &mut model, settings, &self.actions)
                        }
                        View::About => {
                            views::about::about_view(ui, &mut model, &self.actions, &self.log_path)
                        }
                        View::Status => Self::status_view(ui, &mut model, &self.actions),
                    }
                });
        });
        modals::network_confirm_dialog(ctx, &mut model, &self.actions);
        modals::network_switcher_modal(ctx, &mut model, &self.actions);
        modals::diagnostics_dialog(&self.log_path, &mut self.diagnostics_error, ctx, &mut model);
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
                        ui.label(semibold(t(Key::AppStopping), 15.0));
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
        }
    }
}

#[cfg(test)]
pub(crate) fn assert_text_fits_horizontally(output: &egui::FullOutput, context: &str) {
    fn visit(shape: &egui::Shape, clip: egui::Rect, context: &str) {
        match shape {
            egui::Shape::Text(text) => {
                if text.galley.text().is_empty() {
                    return;
                }
                for section in &text.galley.job.sections {
                    let size = section.format.font_id.size;
                    assert!(
                        size >= 11.5,
                        "{context}: text {:?} is below the readable type floor: {size}",
                        text.galley.text()
                    );
                }
                let rect = text.visual_bounding_rect();
                assert!(
                    rect.left() >= clip.left() - 1.0 && rect.right() <= clip.right() + 1.0,
                    "{context}: text {:?} overflows horizontally: {rect:?} vs clip {clip:?}",
                    text.galley.text()
                );
            }
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    visit(shape, clip, context);
                }
            }
            _ => {}
        }
    }
    for clipped in &output.shapes {
        visit(&clipped.shape, clipped.clip_rect, context);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_ipc::LeaseView;

    fn run_view(ctx: &egui::Context, draw: impl FnOnce(&mut egui::Ui)) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(540.0, 560.0),
            )),
            ..Default::default()
        };
        let mut draw = Some(draw);
        ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if let Some(draw) = draw.take() {
                        draw(ui);
                    }
                });
            });
        })
    }

    fn strip_placeholders(text: &str) -> String {
        let mut output = String::with_capacity(text.len());
        let mut in_placeholder = false;
        for ch in text.chars() {
            match ch {
                '{' => in_placeholder = true,
                '}' => in_placeholder = false,
                _ if !in_placeholder => output.push(ch),
                _ => {}
            }
        }
        output.to_lowercase()
    }

    fn primary_locale_tables(text: &str) -> toml::value::Table {
        let value: toml::Value = toml::from_str(text).expect("parse locale");
        let root = value.as_table().expect("locale root table");
        [
            "app",
            "nav",
            "title",
            "tray",
            "common",
            "status",
            "layout",
            "pairing",
            "networks",
            "settings",
            "dialog",
            "network",
            "setup",
            "notice",
            "diagnostics",
            "about",
            "error",
        ]
        .iter()
        .filter_map(|name| {
            root.get(*name)
                .cloned()
                .map(|table| ((*name).to_owned(), table))
        })
        .collect()
    }

    #[test]
    fn primary_locale_tables_avoid_internal_jargon_and_capability_copy() {
        let en_text = include_str!("../../locales/en.toml");
        let zh_text = include_str!("../../locales/zh-CN.toml");
        let en_root: toml::Value = toml::from_str(en_text).expect("parse English locale");
        let zh_root: toml::Value = toml::from_str(zh_text).expect("parse Chinese locale");
        for root in [&en_root, &zh_root] {
            if let Some(legacy) = root.get("capabilities").and_then(toml::Value::as_table) {
                assert!(legacy.get("hardware_pending").is_none());
                assert!(legacy.get("title").is_none());
                assert!(legacy.get("note").is_none());
            }
        }
        let en = primary_locale_tables(en_text);
        let zh = primary_locale_tables(zh_text);
        let forbidden_en = [
            "daemon",
            "helper",
            "mesh",
            "peer",
            "node",
            "lease",
            "grace",
            "sudo",
            "pkexec",
            "controller",
            "receiver",
            "capabilities",
            "hardware pending",
            "device verification pending",
            "topology",
        ];
        let forbidden_zh = [
            "后台服务",
            "输入助手",
            "助手",
            "对端",
            "节点",
            "租约",
            "宽限",
            "拓扑",
            "控制端",
            "接收端",
            "sudo",
            "pkexec",
            "平台能力",
            "待实机验证",
        ];
        for (table_name, table) in &en {
            let values = table.as_table().expect("locale table");
            for (key, value) in values {
                let visible = strip_placeholders(value.as_str().expect("locale string"));
                for word in forbidden_en {
                    assert!(
                        !visible.contains(word),
                        "English {table_name}.{key} contains `{word}`: {visible}"
                    );
                }
            }
        }
        for (table_name, table) in &zh {
            let values = table.as_table().expect("locale table");
            for (key, value) in values {
                let visible = strip_placeholders(value.as_str().expect("locale string"));
                for word in forbidden_zh {
                    assert!(
                        !visible.contains(word),
                        "Chinese {table_name}.{key} contains `{word}`: {visible}"
                    );
                }
            }
        }
    }

    #[test]
    fn english_pairing_instruction_matches_chinese_direction() {
        let en =
            crate::i18n::text(crate::i18n::Lang::En, Key::PairingShowCode).to_ascii_lowercase();
        let zh = crate::i18n::text(crate::i18n::Lang::Zh, Key::PairingShowCode);
        assert!(en.contains("enter this code on the other device"));
        assert!(!en.contains("show this code on the other"));
        assert_eq!(zh, "在另一台设备上输入此配对码");
    }

    #[test]
    fn wayland_quit_detail_does_not_promise_tray_hide() {
        let en = crate::i18n::text(
            crate::i18n::Lang::En,
            crate::i18n::Key::DialogQuitDetailWayland,
        );
        let zh = crate::i18n::text(
            crate::i18n::Lang::Zh,
            crate::i18n::Key::DialogQuitDetailWayland,
        );
        assert!(!en.contains("Stay in tray"));
        assert!(en.contains("Cancel keeps Limina running"));
        assert!(!zh.contains("留在托盘或取消"));
        assert!(zh.contains("取消则保持 Limina 运行"));
    }

    #[test]
    fn narrow_scaled_status_and_settings_render() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        ctx.set_pixels_per_point(1.5);
        let (actions, _rx) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let mut model = Model::default();
        model.server.status.role = "local".to_owned();
        model.server.status.enabled = true;
        model.server.status.connected = true;
        model.server.status.presence = "active".to_owned();
        model.server.status.capture = "on".to_owned();
        model.server.status.capture_effective = true;
        model.server.status.session = "allowed".to_owned();
        model.server.status.remote_lock_allowed = true;
        model.server.status.unlock_grace = "grace".to_owned();
        model.server.status.unlock_grace_expires_in_ms = Some(30_000);
        model.server.status.lease = Some(LeaseView {
            target: "02020202020202020202020202020202".to_owned(),
            source: "01010101010101010101010101010101".to_owned(),
            epoch: 3,
            remaining_ms: 4_000,
            policy: "local_priority".to_owned(),
            state: Some("provisional".to_owned()),
        });
        let output = run_view(&ctx, |ui| {
            AgentApp::status_view(ui, &mut model, &actions);
        });
        assert_text_fits_horizontally(&output, "narrow status");
        model.draft.receiver.blocked_shortcuts =
            vec![crate::model::ShortcutRow::from_chord("Ctrl+Alt+a+b+c")];
        model.shortcut_capture = Some(crate::model::ShortcutCapture {
            row: 0,
            slot: 0,
            filter: String::new(),
            captured: Vec::new(),
        });
        let mut settings = Settings::default();
        let output = run_view(&ctx, |ui| {
            AgentApp::settings_view(ui, &mut model, &mut settings, &actions);
        });
        assert_text_fits_horizontally(&output, "narrow settings");
        model.shortcut_capture = Some(crate::model::ShortcutCapture {
            row: 0,
            slot: 0,
            filter: "not-a-key".to_owned(),
            captured: Vec::new(),
        });
        let output = run_view(&ctx, |ui| {
            AgentApp::settings_view(ui, &mut model, &mut settings, &actions);
        });
        assert_text_fits_horizontally(&output, "narrow settings capture");
    }

    #[test]
    fn public_network_warning_renders_on_status_and_pairing() {
        fn shape_has_text(shape: &egui::Shape, needle: &str) -> bool {
            match shape {
                egui::Shape::Text(text) => text.galley.text().contains(needle),
                egui::Shape::Vec(shapes) => {
                    shapes.iter().any(|shape| shape_has_text(shape, needle))
                }
                _ => false,
            }
        }
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _rx) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let mut model = Model {
            public_network: true,
            ..Default::default()
        };
        let warning = t(Key::StatusPublicNetworkWarning);
        let output = run_view(&ctx, |ui| {
            AgentApp::status_view(ui, &mut model, &actions);
        });
        assert!(
            output
                .shapes
                .iter()
                .any(|clipped| shape_has_text(&clipped.shape, warning)),
            "status view should show the public-network warning"
        );
        let output = run_view(&ctx, |ui| {
            AgentApp::pairing_view(ui, &mut model, &actions);
        });
        assert!(
            output
                .shapes
                .iter()
                .any(|clipped| shape_has_text(&clipped.shape, warning)),
            "pairing view should show the public-network warning"
        );
    }

    #[test]
    fn narrow_layout_pairing_and_diagnostics_text_fit() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _rx) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let mut model = Model::default();
        let local = limina_proto::PeerId([1; 16]);
        let topology = limina_layout::Topology::empty(local, "Studio").announcement();
        model.server.status.role = "local".to_owned();
        model.server.status.local_peer_id = crate::model::peer_hex(local);
        model.server.status.local_name = Some("Studio".to_owned());
        model.server.status.connected = true;
        model.server.status.active_network = Some("net-1".to_owned());
        model.server.status.networks = vec![limina_ipc::NetworkView {
            id: "net-1".to_owned(),
            name: "Home Studio".to_owned(),
            active: true,
            closed: false,
            membership_epoch: 1,
            members: Vec::new(),
            topology: Some(topology.clone()),
        }];
        model.server.status.topology = Some(topology);
        let output = run_view(&ctx, |ui| {
            views::layout::layout_view(ui, &mut model, &actions);
        });
        assert_text_fits_horizontally(&output, "narrow layout");

        let mut pairing = Model::default();
        let output = run_view(&ctx, |ui| {
            AgentApp::pairing_view(ui, &mut pairing, &actions);
        });
        assert_text_fits_horizontally(&output, "narrow pairing idle");

        let mut pairing = Model {
            pairing: Some(limina_ipc::PairingInfo {
                code: "12345678".to_owned(),
                address: "192.0.2.200:7382".to_owned(),
                network_id: None,
                network_name: Some("Home Studio network".to_owned()),
                expires_at_unix_ms: Some(u64::MAX),
                source: Some("192.0.2.201".to_owned()),
                single_use: true,
            }),
            ..Default::default()
        };
        let output = run_view(&ctx, |ui| {
            AgentApp::pairing_view(ui, &mut pairing, &actions);
        });
        assert_text_fits_horizontally(&output, "narrow pairing active");

        let mut diagnostics = Model {
            diagnostics_open: true,
            ..Default::default()
        };
        let mut diagnostics_error = None;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(540.0, 720.0),
            )),
            ..Default::default()
        };
        let log_path = std::path::Path::new("/tmp/limina.log");
        let mut render_diagnostics = || {
            ctx.run(input.clone(), |ctx| {
                modals::diagnostics_dialog(log_path, &mut diagnostics_error, ctx, &mut diagnostics);
            })
        };
        let _ = render_diagnostics();
        let output = render_diagnostics();
        assert_text_fits_horizontally(&output, "narrow diagnostics");
    }
}

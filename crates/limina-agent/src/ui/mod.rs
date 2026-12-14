mod canvas;
mod modals;
mod theme;
pub(crate) mod views;
mod widgets;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{Action, Model, View};
use crate::settings::Settings;

#[cfg(windows)]
use theme::WINDOW_BORDER;
use theme::{CANVAS, INK, semibold};

pub struct AgentApp {
    model: Arc<Mutex<Model>>,
    actions: UnboundedSender<Action>,
    repaint: Arc<Mutex<Option<egui::Context>>>,
    log_path: std::path::PathBuf,
    settings: Settings,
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
        repaint: Arc<Mutex<Option<egui::Context>>>,
        log_path: std::path::PathBuf,
        settings: Settings,
        initially_visible: bool,
        native_wayland: bool,
    ) -> Self {
        Self {
            model,
            actions,
            repaint,
            log_path,
            settings,
            close_prompt: false,
            diagnostics_error: None,
            quitting: false,
            was_visible: initially_visible,
            native_wayland,
        }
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
            if matches!(model.view, View::Status | View::Layout | View::Settings) {
                Self::nav_bar(ui, &model, &self.actions);
            }
            egui::ScrollArea::vertical()
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    match model.view {
                        View::Pairing => Self::pairing_view(ui, &mut model, &self.actions),
                        View::Layout => views::layout::layout_view(ui, &mut model, &self.actions),
                        View::Settings => {
                            Self::settings_view(ui, &mut model, &mut self.settings, &self.actions)
                        }
                        View::Status => Self::status_view(ui, &mut model, &self.actions),
                    }
                });
        });
        modals::network_confirm_dialog(ctx, &mut model, &self.actions);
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
    use limina_ipc::LeaseView;

    fn run_view(ctx: &egui::Context, draw: impl FnOnce(&mut egui::Ui)) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(540.0, 560.0),
            )),
            ..Default::default()
        };
        let mut draw = Some(draw);
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if let Some(draw) = draw.take() {
                        draw(ui);
                    }
                });
            });
        });
    }

    #[test]
    fn narrow_scaled_status_and_settings_render() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        ctx.set_pixels_per_point(1.5);
        let (actions, _rx) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let mut model = Model::default();
        model.status.role = "local".to_owned();
        model.status.enabled = true;
        model.status.connected = true;
        model.status.presence = "active".to_owned();
        model.status.capture = "on".to_owned();
        model.status.capture_effective = true;
        model.status.session = "allowed".to_owned();
        model.status.remote_lock_allowed = true;
        model.status.unlock_grace = "grace".to_owned();
        model.status.unlock_grace_expires_in_ms = Some(30_000);
        model.status.lease = Some(LeaseView {
            target: "02020202020202020202020202020202".to_owned(),
            source: "01010101010101010101010101010101".to_owned(),
            epoch: 3,
            remaining_ms: 4_000,
            policy: "local_priority".to_owned(),
            state: Some("provisional".to_owned()),
        });
        run_view(&ctx, |ui| {
            AgentApp::status_view(ui, &mut model, &actions);
        });
        model.receiver.blocked_shortcuts =
            vec![crate::model::ShortcutRow::from_chord("Ctrl+Alt+a+b+c")];
        model.shortcut_capture = Some(crate::model::ShortcutCapture {
            row: 0,
            slot: 0,
            filter: String::new(),
            captured: Vec::new(),
        });
        let mut settings = Settings::default();
        run_view(&ctx, |ui| {
            AgentApp::settings_view(ui, &mut model, &mut settings, &actions);
        });
        model.shortcut_capture = Some(crate::model::ShortcutCapture {
            row: 0,
            slot: 0,
            filter: "not-a-key".to_owned(),
            captured: Vec::new(),
        });
        run_view(&ctx, |ui| {
            AgentApp::settings_view(ui, &mut model, &mut settings, &actions);
        });
    }
}

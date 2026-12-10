use std::time::Duration;

use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::tr;
use crate::model::{Action, Model};

use super::AgentApp;
use super::theme::{CANVAS, INK, MUTED, display, label, muted, semibold};

impl AgentApp {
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

    pub(crate) fn close_dialog(&mut self, ctx: &egui::Context) {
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
}

pub(crate) fn network_switcher(
    ui: &mut egui::Ui,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
) {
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

pub(crate) fn network_confirm_dialog(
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

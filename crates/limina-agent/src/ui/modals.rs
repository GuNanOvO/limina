use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{Action, DeviceDirectory, Model};
use crate::platform;

use super::AgentApp;
use super::theme::{
    CANVAS, ERROR, INK, MUTED, VERSION, display, label, muted, semibold, semibold_family,
};

fn danger_button(ui: &mut egui::Ui, text: impl Into<String>, min_width: f32) -> egui::Response {
    ui.scope(|ui| {
        let mut visuals = ui.visuals().clone();
        visuals.widgets.inactive.bg_fill = CANVAS;
        visuals.widgets.inactive.weak_bg_fill = CANVAS;
        visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.5_f32, ERROR);
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.5_f32, ERROR);
        visuals.widgets.hovered.bg_fill = ERROR;
        visuals.widgets.hovered.weak_bg_fill = ERROR;
        visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.5_f32, ERROR);
        visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.5_f32, CANVAS);
        visuals.widgets.active.bg_fill = ERROR;
        visuals.widgets.active.weak_bg_fill = ERROR;
        visuals.widgets.active.bg_stroke = egui::Stroke::new(1.5_f32, ERROR);
        visuals.widgets.active.fg_stroke = egui::Stroke::new(1.5_f32, CANVAS);
        ui.style_mut().visuals = visuals;
        ui.add(
            egui::Button::new(
                egui::RichText::new(text)
                    .family(semibold_family())
                    .size(13.0),
            )
            .corner_radius(0)
            .min_size(egui::vec2(min_width, 40.0)),
        )
    })
    .inner
}

impl AgentApp {
    pub(crate) fn close_dialog(&mut self, ctx: &egui::Context) {
        let tray_available = self
            .model
            .lock()
            .map(|model| model.tray_available)
            .unwrap_or(false);
        let can_hide = tray_available && !self.native_wayland;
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
                ui.label(display(t(Key::DialogCloseTitle), 24.0));
                ui.add_space(6.0);
                let detail_key = if can_hide {
                    Key::DialogQuitDetail
                } else if tray_available {
                    Key::DialogQuitDetailWayland
                } else {
                    Key::DialogQuitDetailNoTray
                };
                ui.label(muted(t(detail_key), 12.0));
                if can_hide {
                    ui.add_space(4.0);
                    ui.label(muted(t(Key::DialogTrayDetail), 11.0));
                } else if tray_available {
                    ui.add_space(4.0);
                    ui.label(muted(t(Key::DialogWaylandDetail), 11.0));
                }
                ui.add_space(16.0);
                ui.vertical(|ui| {
                    if can_hide {
                        if AgentApp::primary_button(ui, t(Key::DialogKeepInTray), 360.0).clicked() {
                            choice = Some(false);
                        }
                    } else if AgentApp::primary_button(ui, t(Key::CommonCancel), 360.0).clicked()
                        || escape
                    {
                        self.close_prompt = false;
                    }
                    ui.add_space(4.0);
                    if danger_button(ui, t(Key::DialogQuit), 360.0).clicked() {
                        choice = Some(true);
                    }
                    if can_hide
                        && (Self::ghost_button(ui, t(Key::CommonCancel)).clicked() || escape)
                    {
                        self.close_prompt = false;
                    }
                });
            });
        match choice {
            Some(true) => {
                self.close_prompt = false;
                self.quitting = true;
                // Let the worker own shutdown so it can tear down the tray
                // before process::exit skips destructors.
                let _ = self.actions.send(Action::Quit);
            }
            Some(false) => {
                let _ = self.actions.send(Action::Hide);
                self.close_prompt = false;
            }
            None => {}
        }
    }
}

fn read_log_tail(path: &std::path::Path, max_bytes: u64, max_lines: usize) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let start = length.saturating_sub(max_bytes);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut bytes = Vec::with_capacity((length - start) as usize);
    file.read_to_end(&mut bytes).ok()?;
    Some(log_tail(&String::from_utf8_lossy(&bytes), max_lines))
}

fn log_tail(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

fn diagnostics_fields(
    status: &limina_ipc::Status,
    log_path: &std::path::Path,
) -> Vec<(String, String)> {
    let names = DeviceDirectory::from_status(status);
    let capture = format!(
        "{} ({})",
        status.capture,
        if status.capture_effective {
            t(Key::StatusEffectiveOn)
        } else {
            t(Key::StatusEffectiveOff)
        }
    );
    let lease = match status.lease.as_ref() {
        Some(lease) => i18n::format(
            Key::StatusLeaseValue,
            &[
                ("source", &names.label(&lease.source)),
                ("target", &names.label(&lease.target)),
                ("seconds", &(lease.remaining_ms / 1000).to_string()),
            ],
        ),
        None => t(Key::StatusLeaseNone).to_owned(),
    };
    let lock_grant = if status.remote_lock_allowed {
        t(Key::StatusGrantAllowed)
    } else {
        t(Key::StatusGrantDenied)
    };
    let network = status
        .active_network
        .as_deref()
        .and_then(|id| status.networks.iter().find(|network| network.id == id))
        .map(|network| i18n::display_network_name(&network.name).to_owned())
        .unwrap_or_else(|| t(Key::CommonNone).to_owned());
    vec![
        (
            t(Key::DiagnosticsVersion).to_owned(),
            format!("Limina {VERSION}"),
        ),
        (t(Key::DiagnosticsRole).to_owned(), status.role.clone()),
        (
            t(Key::DiagnosticsPresence).to_owned(),
            status.presence.clone(),
        ),
        (t(Key::DiagnosticsCapture).to_owned(), capture),
        (
            t(Key::DiagnosticsSession).to_owned(),
            status.session.clone(),
        ),
        (t(Key::DiagnosticsLease).to_owned(), lease),
        (
            t(Key::DiagnosticsLockGrant).to_owned(),
            lock_grant.to_owned(),
        ),
        (t(Key::DiagnosticsNetwork).to_owned(), network),
        (
            t(Key::DiagnosticsLog).to_owned(),
            log_path.display().to_string(),
        ),
    ]
}

fn diagnostics_summary(fields: &[(String, String)]) -> String {
    fields
        .iter()
        .map(|(label, value)| format!("{label}: {value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn diagnostics_dialog(
    log_path: &std::path::Path,
    diagnostics_error: &mut Option<String>,
    ctx: &egui::Context,
    model: &mut Model,
) {
    if !model.diagnostics_open {
        return;
    }
    let status = &model.status;
    let fields = diagnostics_fields(status, log_path);
    let summary = diagnostics_summary(&fields);
    let tail = read_log_tail(log_path, 64 * 1024, 160)
        .unwrap_or_else(|| t(Key::DiagnosticsNoLog).to_owned());
    let mut close = ctx.input(|input| input.key_pressed(egui::Key::Escape));
    egui::Modal::new(egui::Id::new("limina-diagnostics-modal"))
        .frame(
            egui::Frame::new()
                .fill(CANVAS)
                .stroke(egui::Stroke::new(1.5_f32, INK))
                .inner_margin(egui::Margin::same(20)),
        )
        .show(ctx, |ui| {
            ui.set_width(440.0);
            ui.label(display(t(Key::DiagnosticsTitle), 24.0));
            ui.add_space(6.0);
            ui.label(muted(t(Key::DiagnosticsDescription), 12.0));
            ui.add_space(10.0);
            egui::Grid::new("diagnostics-summary")
                .num_columns(2)
                .spacing(egui::vec2(10.0, 3.0))
                .show(ui, |ui| {
                    for (label_text, value) in &fields {
                        ui.label(muted(label_text, 10.0));
                        ui.label(semibold(value, 10.0));
                        ui.end_row();
                    }
                });
            ui.add_space(12.0);
            ui.label(label(t(Key::DiagnosticsRecentLog)));
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(CANVAS)
                .stroke(egui::Stroke::new(1.0_f32, INK))
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(220.0)
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(egui::RichText::new(&tail).monospace().size(10.0))
                                    .wrap(),
                            );
                        });
                });
            if let Some(error) = diagnostics_error.as_ref() {
                ui.add_space(6.0);
                ui.label(egui::RichText::new(error).size(10.0).color(ERROR));
            }
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                if AgentApp::primary_button(ui, t(Key::DiagnosticsCopy), 150.0).clicked() {
                    ctx.copy_text(format!("{summary}\n\n{tail}"));
                    model.notice = Some(t(Key::DiagnosticsCopied).to_owned());
                }
                if AgentApp::secondary_button(ui, t(Key::DiagnosticsOpenLogs), 160.0).clicked() {
                    *diagnostics_error = None;
                    let directory = log_path
                        .parent()
                        .filter(|path| !path.as_os_str().is_empty())
                        .unwrap_or_else(|| std::path::Path::new("."));
                    if let Err(err) = platform::diagnostics::open_path(directory) {
                        *diagnostics_error = Some(i18n::format(
                            Key::DiagnosticsOpenFailed,
                            &[("error", &err.to_string())],
                        ));
                    }
                }
                if AgentApp::ghost_button(ui, t(Key::DiagnosticsClose)).clicked() {
                    close = true;
                }
            });
        });
    if close {
        model.diagnostics_open = false;
        *diagnostics_error = None;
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
    ui.label(label(t(Key::NetworkOther)));
    ui.add_space(4.0);
    for network in inactive {
        egui::Frame::new()
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.0_f32, MUTED))
            .corner_radius(0)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(semibold(i18n::display_network_name(&network.name), 12.0));
                    let count = network.member_count().to_string();
                    ui.label(muted(
                        i18n::format(Key::NetworkMembersInactive, &[("count", count.as_str())]),
                        10.0,
                    ));
                    if AgentApp::secondary_button(ui, t(Key::CommonActivate), 86.0).clicked() {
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
            ui.label(display(t(Key::DialogConfirmNetwork), 24.0));
            ui.add_space(6.0);
            ui.label(semibold(&name, 15.0));
            ui.add_space(4.0);
            ui.label(muted(
                t(if is_leave {
                    Key::DialogLeaveDetail
                } else {
                    Key::DialogCloseDetail
                }),
                12.0,
            ));
            ui.add_space(16.0);
            ui.vertical(|ui| {
                if AgentApp::primary_button(ui, t(Key::DialogConfirm), 380.0).clicked() {
                    confirmed = true;
                }
                if AgentApp::ghost_button(ui, t(Key::CommonCancel)).clicked() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Lang, set_lang};

    #[test]
    fn diagnostics_tail_is_bounded_and_keeps_the_newest_lines() {
        let text = (0..200)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tail = log_tail(&text, 3);
        assert_eq!(tail, "line 197\nline 198\nline 199");
        assert_eq!(log_tail("only", 3), "only");
    }

    #[test]
    fn diagnostics_summary_uses_labeled_fields() {
        set_lang(Lang::En);
        let local = "01".repeat(16);
        let remote = "02".repeat(16);
        let status = limina_ipc::Status {
            role: "local".to_owned(),
            presence: "active".to_owned(),
            capture: "on".to_owned(),
            capture_effective: true,
            session: "allowed".to_owned(),
            local_peer_id: local.clone(),
            local_name: Some("Studio".to_owned()),
            peer: Some(remote.clone()),
            peers: vec![limina_ipc::PeerView {
                peer_id: remote.clone(),
                name: "Laptop".to_owned(),
                address: None,
                connected: true,
            }],
            lease: Some(limina_ipc::LeaseView {
                target: remote,
                source: local,
                epoch: 1,
                remaining_ms: 4_000,
                policy: "local_priority".to_owned(),
                state: Some("active".to_owned()),
            }),
            remote_lock_allowed: true,
            active_network: Some("net-1".to_owned()),
            networks: vec![limina_ipc::NetworkView {
                id: "net-1".to_owned(),
                name: "Home".to_owned(),
                active: true,
                closed: false,
                membership_epoch: 1,
                members: vec![],
                topology: None,
            }],
            ..Default::default()
        };
        let fields = diagnostics_fields(&status, std::path::Path::new("/tmp/limina.log"));
        let summary = diagnostics_summary(&fields);
        assert!(summary.lines().any(|line| line.ends_with(": local")));
        assert!(summary.lines().any(|line| line.ends_with(": active")));
        assert!(summary.lines().any(|line| line.contains("Studio → Laptop")));
        assert!(summary.lines().any(|line| line.ends_with(": Home")));
        assert!(!summary.contains("role="));
        assert!(!summary.contains("presence="));
        assert!(!summary.contains("effective="));
    }
}

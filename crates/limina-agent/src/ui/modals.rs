use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{Action, DeviceDirectory, Model, close_prompt_copy, input_policy_summary_label};
use crate::platform;

use super::views::status::{
    capture_label, effective_label, inbounds_label, lock_access_label, mesh_port_label,
    outbound_label, participation_label, peer_error_label, reject_label, session_label,
};

use super::AgentApp;
use super::icons::{self, Glyph};
use super::theme::{
    ControlSize, ControlWidth, SECONDARY_SIZE, SPACE_1, SPACE_2, SPACE_3, SPACE_4, TypeRole,
    VERSION, body, border, canvas, error_tone, label, modal_content_width, modal_frame, prose,
    request_initial_focus, reset_initial_focus, scrim, secondary, semibold, set_modal_focus_trap,
    success, type_text,
};

/// Convenience wrapper around the unified [`AgentApp::danger_button_width`].
pub(crate) fn danger_button_width(
    ui: &mut egui::Ui,
    text: impl Into<String>,
    width: ControlWidth,
) -> egui::Response {
    AgentApp::danger_button_width(ui, text, width)
}

/// Convenience wrapper around the unified [`AgentApp::danger_button`].
pub(crate) fn danger_button(
    ui: &mut egui::Ui,
    text: impl Into<String>,
    min_width: f32,
) -> egui::Response {
    AgentApp::danger_button(ui, text, min_width)
}

impl AgentApp {
    pub(crate) fn close_dialog(&mut self, ctx: &egui::Context) {
        let tray_available = self
            .model
            .lock()
            .map(|model| model.tray_available)
            .unwrap_or(false);
        let can_hide = tray_available && !self.native_wayland;
        let copy = close_prompt_copy(can_hide, tray_available);
        let mut choice = None;
        let mut first_focus = None;
        let mut last_focus = None;
        let width = modal_content_width(ctx, 360.0);
        let escape = ctx.input(|input| input.key_pressed(egui::Key::Escape));
        let modal = egui::Modal::new(egui::Id::new("close-limina-modal"))
            .frame(modal_frame())
            .backdrop_color(scrim())
            .show(ctx, |ui| {
                ui.set_width(width);
                ui.label(type_text(TypeRole::ModalTitle, t(Key::DialogCloseTitle)));
                ui.add_space(SPACE_2);
                prose(ui, TypeRole::Body, t(copy.detail));
                if let Some(secondary_key) = copy.secondary {
                    ui.add_space(SPACE_1);
                    ui.label(secondary(t(secondary_key)));
                }
                ui.add_space(SPACE_4);
                ui.vertical(|ui| {
                    if can_hide {
                        let first = AgentApp::primary_button(ui, t(Key::DialogKeepInTray), width);
                        first_focus = Some(first.id);
                        request_initial_focus(ctx, "close-limina-modal", &first);
                        if first.clicked() {
                            choice = Some(false);
                        }
                    } else {
                        let first = AgentApp::primary_button(ui, t(Key::CommonCancel), width);
                        first_focus = Some(first.id);
                        request_initial_focus(ctx, "close-limina-modal", &first);
                        if first.clicked() || escape {
                            self.close_prompt = false;
                        }
                    }
                    ui.add_space(SPACE_2);
                    let quit = danger_button(
                        ui,
                        icons::with_text(Glyph::SignOut, t(Key::DialogQuit)),
                        width,
                    );
                    if !can_hide {
                        last_focus = Some(quit.id);
                    }
                    if quit.clicked() {
                        choice = Some(true);
                    }
                    if can_hide {
                        ui.add_space(SPACE_2);
                        let cancel = AgentApp::secondary_button(ui, t(Key::CommonCancel), width);
                        last_focus = Some(cancel.id);
                        if cancel.clicked() || escape {
                            self.close_prompt = false;
                        }
                    }
                });
            });
        if let (Some(first), Some(last)) = (first_focus, last_focus) {
            set_modal_focus_trap(ctx, modal.response.layer_id, first, last);
        }
        if modal.should_close() {
            self.close_prompt = false;
        }
        if !self.close_prompt {
            reset_initial_focus(ctx, "close-limina-modal");
        }
        match choice {
            Some(true) => {
                self.close_prompt = false;
                // A live cross-screen lease needs the full-exit warning; the
                // worker checks it and either opens that modal or quits now.
                let _ = self.actions.send(Action::RequestExit);
            }
            Some(false) => {
                let _ = self.actions.send(Action::Hide);
                self.close_prompt = false;
            }
            None => {}
        }
    }
}

impl AgentApp {
    pub(crate) fn quit_confirm_dialog(&mut self, ctx: &egui::Context) {
        let mut confirm = false;
        let mut cancel = false;
        let mut first_focus = None;
        let mut last_focus = None;
        let width = modal_content_width(ctx, 360.0);
        let escape = ctx.input(|input| input.key_pressed(egui::Key::Escape));
        let modal = egui::Modal::new(egui::Id::new("quit-limina-confirm"))
            .frame(modal_frame())
            .backdrop_color(scrim())
            .show(ctx, |ui| {
                ui.set_width(width);
                ui.label(type_text(
                    TypeRole::ModalTitle,
                    t(Key::DialogQuitActiveTitle),
                ));
                ui.add_space(SPACE_2);
                prose(ui, TypeRole::Body, t(Key::DialogQuitActiveDetail));
                ui.add_space(SPACE_4);
                ui.vertical(|ui| {
                    let quit = danger_button(
                        ui,
                        icons::with_text(Glyph::SignOut, t(Key::DialogQuit)),
                        width,
                    );
                    first_focus = Some(quit.id);
                    request_initial_focus(ctx, "quit-limina-confirm", &quit);
                    if quit.clicked() {
                        confirm = true;
                    }
                    ui.add_space(SPACE_2);
                    let keep = AgentApp::secondary_button(ui, t(Key::CommonCancel), width);
                    last_focus = Some(keep.id);
                    if keep.clicked() || escape {
                        cancel = true;
                    }
                });
            });
        if let (Some(first), Some(last)) = (first_focus, last_focus) {
            set_modal_focus_trap(ctx, modal.response.layer_id, first, last);
        }
        if modal.should_close() {
            cancel = true;
        }
        if !cancel && !confirm {
            return;
        }
        reset_initial_focus(ctx, "quit-limina-confirm");
        if confirm {
            let _ = self.actions.send(Action::Quit { force: false });
        } else {
            let _ = self.actions.send(Action::DismissQuit);
        }
    }
}

fn diagnostics_fields(
    status: &limina_ipc::Status,
    link_error: Option<&str>,
    log_path: &std::path::Path,
) -> Vec<(String, String)> {
    let names = DeviceDirectory::from_status(status);
    let connection = link_error
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| t(Key::DiagnosticsConnected).to_owned());
    let outbound = outbound_label(status.outbound.as_ref(), &names);
    let inbound = inbounds_label(&status.inbounds, &names);
    let rejection = status
        .reject
        .as_ref()
        .map(|reject| reject_label(reject, &names))
        .unwrap_or_else(|| t(Key::CommonNone).to_owned());
    let network = status
        .active_network
        .as_deref()
        .and_then(|id| status.networks.iter().find(|network| network.id == id))
        .map(|network| i18n::display_network_name(&network.name).to_owned())
        .unwrap_or_else(|| t(Key::CommonNone).to_owned());
    let mut fields = vec![
        (
            t(Key::DiagnosticsVersion).to_owned(),
            format!("Limina {VERSION}"),
        ),
        (t(Key::DiagnosticsConnectionDetails).to_owned(), connection),
        (
            t(Key::DiagnosticsLastPeerError).to_owned(),
            status
                .last_peer_error
                .as_ref()
                .map(peer_error_label)
                .unwrap_or_else(|| t(Key::CommonNone).to_owned()),
        ),
        (
            t(Key::DiagnosticsSyncError).to_owned(),
            status
                .network_sync_error
                .as_ref()
                .map(|error| format!("{}: {}", error.code, error.detail))
                .unwrap_or_else(|| t(Key::CommonNone).to_owned()),
        ),
        (
            t(Key::DiagnosticsPresence).to_owned(),
            participation_label(&status.presence).to_owned(),
        ),
        (t(Key::DiagnosticsNetwork).to_owned(), network),
        (
            t(Key::DiagnosticsListenPort).to_owned(),
            mesh_port_label(status).unwrap_or_else(|| t(Key::CommonNotReported).to_owned()),
        ),
        (
            t(Key::DiagnosticsCaptureRequest).to_owned(),
            capture_label(&status.capture).to_owned(),
        ),
        (
            t(Key::DiagnosticsCaptureEffective).to_owned(),
            effective_label(status.capture_effective).to_owned(),
        ),
        (
            t(Key::DiagnosticsSession).to_owned(),
            session_label(&status.session).to_owned(),
        ),
        (t(Key::DiagnosticsOutbound).to_owned(), outbound),
        (t(Key::DiagnosticsInbound).to_owned(), inbound),
        (
            t(Key::DiagnosticsLockGrant).to_owned(),
            lock_access_label(status).to_owned(),
        ),
        (t(Key::DiagnosticsRecentRejection).to_owned(), rejection),
        (
            t(Key::DiagnosticsInputPolicy).to_owned(),
            input_policy_summary_label(status),
        ),
    ];
    if status.mesh_rtt_ms.is_some() || status.mesh_rttvar_ms.is_some() {
        fields.push((
            t(Key::DiagnosticsLinkRtt).to_owned(),
            rtt_value_label(status.mesh_rtt_ms),
        ));
        fields.push((
            t(Key::DiagnosticsLinkJitter).to_owned(),
            rtt_value_label(status.mesh_rttvar_ms),
        ));
    }
    fields.push((
        t(Key::DiagnosticsLog).to_owned(),
        log_path.display().to_string(),
    ));
    fields
}

fn rtt_value_label(value: Option<u32>) -> String {
    value.map_or_else(|| "—".to_owned(), |ms| format!("{ms} ms"))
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
    actions: &UnboundedSender<Action>,
) {
    if !model.diagnostics_open {
        reset_initial_focus(ctx, "limina-diagnostics-modal");
        return;
    }
    let width = modal_content_width(ctx, 440.0);
    if model.ensure_firewall_status() {
        ctx.request_repaint_after(std::time::Duration::from_millis(50));
    }
    let firewall_cmd = model.firewall_hint_command();
    let firewall_summary = model.firewall_status.as_ref().map(ToString::to_string);
    let status = &model.server.status;
    let mut fields = diagnostics_fields(status, model.link_error.as_deref(), log_path);
    if let Some(summary) = firewall_summary {
        fields.push((t(Key::DiagnosticsFirewall).to_owned(), summary));
    }
    let summary = diagnostics_summary(&fields);
    let tail = if model.local_log_loading {
        t(Key::DiagnosticsLogLoading).to_owned()
    } else {
        model
            .local_log_tail
            .clone()
            .unwrap_or_else(|| t(Key::DiagnosticsNoLog).to_owned())
    };
    let mut close = false;
    let mut first_focus = None;
    let mut last_focus = None;
    let modal = egui::Modal::new(egui::Id::new("limina-diagnostics-modal"))
        .frame(modal_frame())
        .backdrop_color(scrim())
        .show(ctx, |ui| {
            ui.set_width(width);
            let body_height = (ctx.screen_rect().height() - 96.0).max(220.0);
            egui::ScrollArea::vertical()
                .id_salt("diagnostics-modal-body")
                .max_height(body_height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.set_width((width - 4.0).max(200.0));
                    ui.label(type_text(TypeRole::ModalTitle, t(Key::DiagnosticsTitle)));
                    ui.add_space(SPACE_2);
                    prose(ui, TypeRole::Body, t(Key::DiagnosticsDescription));
                    ui.add_space(SPACE_3);
                    egui::Grid::new("diagnostics-summary")
                        .num_columns(2)
                        .spacing(egui::vec2(SPACE_3, SPACE_1))
                        .show(ui, |ui| {
                            for (label_text, value) in &fields {
                                ui.label(secondary(label_text));
                                ui.label(semibold(value, SECONDARY_SIZE));
                                ui.end_row();
                            }
                        });
                    ui.add_space(SPACE_3);
                    ui.label(label(t(Key::DiagnosticsRecentLog)));
                    ui.add_space(SPACE_1);
                    egui::Frame::new()
                        .fill(canvas())
                        .stroke(egui::Stroke::new(1.0_f32, border()))
                        .inner_margin(egui::Margin::same(SPACE_2 as i8))
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt("diagnostics-local-log")
                                .max_height(150.0)
                                .show(ui, |ui| {
                                    ui.scope(|ui| {
                                        ui.style_mut().interaction.selectable_labels = true;
                                        ui.add(
                                            egui::Label::new(type_text(TypeRole::MonoLog, &tail))
                                                .wrap(),
                                        );
                                    });
                                });
                        });
                    ui.add_space(SPACE_3);
                    ui.label(label(t(Key::DiagnosticsServiceLog)));
                    let service_tail = match model.node_log_tail.as_deref() {
                        Some(text) if text.trim().is_empty() => {
                            t(Key::DiagnosticsServiceLogEmpty).to_owned()
                        }
                        Some(text) => text.to_owned(),
                        None if model.node_log_loading => t(Key::DiagnosticsLogLoading).to_owned(),
                        None => t(Key::DiagnosticsNoServiceLog).to_owned(),
                    };
                    ui.add_space(SPACE_1);
                    egui::Frame::new()
                        .fill(canvas())
                        .stroke(egui::Stroke::new(1.0_f32, border()))
                        .inner_margin(egui::Margin::same(SPACE_2 as i8))
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt("diagnostics-service-log")
                                .max_height(110.0)
                                .show(ui, |ui| {
                                    ui.scope(|ui| {
                                        ui.style_mut().interaction.selectable_labels = true;
                                        ui.add(
                                            egui::Label::new(type_text(
                                                TypeRole::MonoLog,
                                                &service_tail,
                                            ))
                                            .wrap(),
                                        );
                                    });
                                });
                        });
                    if let Some(error) = diagnostics_error.as_ref() {
                        ui.add_space(SPACE_2);
                        ui.label(
                            egui::RichText::new(error)
                                .size(SECONDARY_SIZE)
                                .color(error_tone()),
                        );
                    }
                    ui.add_space(SPACE_3);
                    ui.horizontal(|ui| {
                        let copy = AgentApp::compact_button(
                            ui,
                            icons::with_text(Glyph::Copy, t(Key::DiagnosticsCopy)),
                        );
                        first_focus = Some(copy.id);
                        request_initial_focus(ctx, "limina-diagnostics-modal", &copy);
                        if copy.clicked() {
                            ctx.copy_text(format!(
                                "{summary}\n\n{}\n{tail}\n\n{}\n{service_tail}",
                                t(Key::DiagnosticsRecentLog),
                                t(Key::DiagnosticsServiceLog)
                            ));
                            model.notice = Some(t(Key::DiagnosticsCopied).to_owned());
                        }
                        if let Some(command) = firewall_cmd
                            && AgentApp::compact_button(
                                ui,
                                icons::with_text(Glyph::Copy, t(Key::DiagnosticsFirewallCopy)),
                            )
                            .clicked()
                        {
                            ctx.copy_text(command);
                            model.notice = Some(t(Key::DiagnosticsCopied).to_owned());
                        }
                        if AgentApp::compact_button(
                            ui,
                            icons::with_text(Glyph::Refresh, t(Key::DiagnosticsRefresh)),
                        )
                        .clicked()
                        {
                            model.local_log_loaded = false;
                            model.local_log_loading = true;
                            model.local_log_tail = None;
                            model.node_log_loading = true;
                            model.node_log_tail = None;
                            model.firewall_status = None;
                            model.firewall_probe = None;
                            let _ = actions.send(Action::LoadLocalLog(log_path.to_path_buf()));
                            let _ = actions.send(Action::LoadNodeLog);
                        }
                        if AgentApp::compact_button(
                            ui,
                            icons::with_text(Glyph::FolderOpen, t(Key::DiagnosticsOpenLogs)),
                        )
                        .clicked()
                        {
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
                        let close_button = AgentApp::compact_button(
                            ui,
                            icons::with_text(Glyph::Close, t(Key::DiagnosticsClose)),
                        );
                        last_focus = Some(close_button.id);
                        if close_button.clicked() {
                            close = true;
                        }
                    });
                });
        });
    if let (Some(first), Some(last)) = (first_focus, last_focus) {
        set_modal_focus_trap(ctx, modal.response.layer_id, first, last);
    }
    if modal.should_close() {
        close = true;
    }
    if close {
        model.diagnostics_open = false;
        *diagnostics_error = None;
        reset_initial_focus(ctx, "limina-diagnostics-modal");
    }
}

pub(crate) fn network_switcher_modal(
    ctx: &egui::Context,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
) {
    if !model.network_switcher_open {
        reset_initial_focus(ctx, "network-switcher-modal");
        return;
    }
    let width = modal_content_width(ctx, 360.0);
    let networks: Vec<_> = model
        .server
        .status
        .networks
        .iter()
        .filter(|network| !network.closed)
        .cloned()
        .collect();
    let mut activate: Option<String> = None;
    let mut close = false;
    let mut first_focus = None;
    let mut last_focus = None;
    let modal = egui::Modal::new(egui::Id::new("network-switcher-modal"))
        .frame(modal_frame())
        .backdrop_color(scrim())
        .show(ctx, |ui| {
            ui.set_width(width);
            ui.label(type_text(
                TypeRole::ModalTitle,
                t(Key::NetworksSelectorTitle),
            ));
            ui.add_space(SPACE_2);
            prose(ui, TypeRole::Body, t(Key::NetworksSelectorDescription));
            ui.add_space(SPACE_3);
            if networks.is_empty() {
                ui.label(body(t(Key::NetworksEmptyDetail)));
            } else {
                for network in &networks {
                    let active = network.active
                        || model.server.status.active_network.as_deref()
                            == Some(network.id.as_str());
                    AgentApp::aligned_row(ui, ControlSize::Compact.height(), |ui| {
                        ui.label(type_text(
                            TypeRole::SectionTitle,
                            i18n::display_network_name(&network.name),
                        ));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if active {
                                ui.label(
                                    type_text(TypeRole::Caption, t(Key::NetworksInUse))
                                        .color(success()),
                                );
                            } else {
                                let switch = AgentApp::compact_button(ui, t(Key::NetworksSwitch));
                                if first_focus.is_none() {
                                    request_initial_focus(ctx, "network-switcher-modal", &switch);
                                    first_focus = Some(switch.id);
                                }
                                if switch.clicked() {
                                    activate = Some(network.id.clone());
                                }
                            }
                        });
                    });
                    ui.add_space(SPACE_1);
                }
            }
            ui.add_space(SPACE_3);
            AgentApp::aligned_row(ui, ControlSize::Standard.height(), |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let cancel = AgentApp::secondary_button_width_enabled(
                        ui,
                        t(Key::CommonCancel),
                        ControlWidth::Regular,
                        true,
                    );
                    if first_focus.is_none() {
                        request_initial_focus(ctx, "network-switcher-modal", &cancel);
                        first_focus = Some(cancel.id);
                    }
                    last_focus = Some(cancel.id);
                    if cancel.clicked() {
                        close = true;
                    }
                });
            });
        });
    if let (Some(first), Some(last)) = (first_focus, last_focus) {
        set_modal_focus_trap(ctx, modal.response.layer_id, first, last);
    }
    if modal.should_close() {
        close = true;
    }
    if activate.is_some() || close {
        reset_initial_focus(ctx, "network-switcher-modal");
    }
    if let Some(id) = activate {
        let _ = actions.send(Action::NetworkActivate(id));
        model.network_switcher_open = false;
    } else if close {
        model.network_switcher_open = false;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NetworkConfirmCopy {
    pub title: Key,
    pub action: Key,
    pub detail: Key,
}

pub(crate) fn network_confirm_copy(is_leave: bool) -> NetworkConfirmCopy {
    if is_leave {
        NetworkConfirmCopy {
            title: Key::DialogLeaveTitle,
            action: Key::CommonLeaveNetwork,
            detail: Key::DialogLeaveDetail,
        }
    } else {
        NetworkConfirmCopy {
            title: Key::DialogDissolveTitle,
            action: Key::DialogDissolveEverywhere,
            detail: Key::DialogCloseDetail,
        }
    }
}

enum ConfirmSend {
    Leave(String),
    Close(String),
    Remove { network_id: String, peer_id: String },
    Away,
}

pub(crate) fn network_confirm_dialog(
    ctx: &egui::Context,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
) {
    let Some(kind) = model.confirm.clone() else {
        return;
    };
    let (title, action, detail, name, send) = match kind {
        crate::model::ConfirmKind::LeaveNetwork { id, name } => {
            let copy = network_confirm_copy(true);
            (
                copy.title,
                copy.action,
                t(copy.detail).to_owned(),
                name,
                ConfirmSend::Leave(id),
            )
        }
        crate::model::ConfirmKind::CloseNetwork { id, name } => {
            let copy = network_confirm_copy(false);
            (
                copy.title,
                copy.action,
                t(copy.detail).to_owned(),
                name,
                ConfirmSend::Close(id),
            )
        }
        crate::model::ConfirmKind::RemoveMember {
            network_id,
            network_name,
            peer_id,
            device_name,
        } => (
            Key::DialogRemoveMemberTitle,
            Key::DialogRemoveMemberAction,
            i18n::format(
                Key::DialogRemoveMemberDetail,
                &[("device", &device_name), ("network", &network_name)],
            ),
            network_name,
            ConfirmSend::Remove {
                network_id,
                peer_id,
            },
        ),
        crate::model::ConfirmKind::HeadlessAway { id: _, name } => (
            Key::DialogHeadlessTitle,
            Key::DialogHeadlessAwayAction,
            t(Key::DialogHeadlessDetail).to_owned(),
            name,
            ConfirmSend::Away,
        ),
        crate::model::ConfirmKind::HeadlessLeave { id, name } => (
            Key::DialogHeadlessTitle,
            Key::DialogHeadlessLeaveAction,
            t(Key::DialogHeadlessDetail).to_owned(),
            name,
            ConfirmSend::Leave(id),
        ),
    };
    let confirm_icon = match &send {
        ConfirmSend::Leave(_) => Glyph::SignOut,
        ConfirmSend::Close(_) | ConfirmSend::Remove { .. } => Glyph::Trash,
        ConfirmSend::Away => Glyph::Pause,
    };
    let width = modal_content_width(ctx, 380.0);
    let mut confirmed = false;
    let mut cancel = false;
    let mut first_focus = None;
    let mut last_focus = None;
    let modal = egui::Modal::new(egui::Id::new("network-confirm-modal"))
        .frame(modal_frame())
        .backdrop_color(scrim())
        .show(ctx, |ui| {
            ui.set_width(width);
            ui.label(type_text(TypeRole::ModalTitle, t(title)));
            ui.add_space(SPACE_2);
            ui.label(type_text(TypeRole::SectionTitle, &name));
            ui.add_space(SPACE_1);
            prose(ui, TypeRole::Body, detail);
            ui.add_space(SPACE_4);
            ui.vertical(|ui| {
                let confirm = danger_button(ui, icons::with_text(confirm_icon, t(action)), width);
                first_focus = Some(confirm.id);
                request_initial_focus(ctx, "network-confirm-modal", &confirm);
                if confirm.clicked() {
                    confirmed = true;
                }
                ui.add_space(SPACE_2);
                let cancel_button = AgentApp::secondary_button(ui, t(Key::CommonCancel), width);
                last_focus = Some(cancel_button.id);
                if cancel_button.clicked() {
                    cancel = true;
                }
            });
        });
    if let (Some(first), Some(last)) = (first_focus, last_focus) {
        set_modal_focus_trap(ctx, modal.response.layer_id, first, last);
    }
    if modal.should_close() {
        cancel = true;
    }
    if confirmed || cancel {
        reset_initial_focus(ctx, "network-confirm-modal");
    }
    if confirmed {
        match send {
            ConfirmSend::Leave(id) => {
                let _ = actions.send(Action::NetworkLeave(id));
            }
            ConfirmSend::Close(id) => {
                let _ = actions.send(Action::NetworkClose(id));
            }
            ConfirmSend::Remove {
                network_id,
                peer_id,
            } => {
                let _ = actions.send(Action::NetworkRemoveMember {
                    network_id,
                    peer_id,
                });
            }
            ConfirmSend::Away => {
                let _ = actions.send(Action::Away);
            }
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
    fn diagnostics_dialog_renders_cached_local_log_without_reading_disk_each_frame() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let dir = tempfile::tempdir().expect("temporary log directory");
        let log_path = dir.path().join("local.log");
        std::fs::write(&log_path, "disk-marker").expect("write log fixture");
        let (actions, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut model = Model {
            diagnostics_open: true,
            local_log_loaded: true,
            local_log_tail: Some("cached-marker".to_owned()),
            ..Default::default()
        };
        let mut error = None;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(540.0, 1_600.0),
            )),
            ..Default::default()
        };
        let mut render = || {
            ctx.run(input.clone(), |ctx| {
                diagnostics_dialog(&log_path, &mut error, ctx, &mut model, &actions);
            })
        };
        let _ = render();
        let _ = render();
        assert_eq!(model.local_log_tail.as_deref(), Some("cached-marker"));
        assert!(model.local_log_loaded);
        assert!(receiver.try_recv().is_err(), "cached log must not reload");
    }

    #[test]
    fn network_confirmation_copy_names_the_specific_action() {
        let leave = network_confirm_copy(true);
        assert_eq!(leave.title, Key::DialogLeaveTitle);
        assert_eq!(leave.action, Key::CommonLeaveNetwork);
        assert_eq!(leave.detail, Key::DialogLeaveDetail);
        assert_eq!(crate::i18n::text(Lang::En, leave.action), "Leave network");
        assert_eq!(crate::i18n::text(Lang::En, leave.title), "Leave network?");

        let close = network_confirm_copy(false);
        assert_eq!(close.title, Key::DialogDissolveTitle);
        assert_eq!(close.action, Key::DialogDissolveEverywhere);
        assert_eq!(close.detail, Key::DialogCloseDetail);
        assert_eq!(
            crate::i18n::text(Lang::En, close.title),
            "Dissolve network?"
        );
        assert_eq!(
            crate::i18n::text(Lang::En, close.action),
            "Dissolve everywhere"
        );
    }

    #[test]
    fn diagnostics_summary_uses_labeled_fields() {
        set_lang(Lang::En);
        let local = "01".repeat(16);
        let remote = "02".repeat(16);
        let tablet = "03".repeat(16);
        let lease = limina_ipc::LeaseView {
            target: remote.clone(),
            source: local.clone(),
            epoch: 1,
            remaining_ms: 4_000,
            policy: "local_priority".to_owned(),
            state: "active".to_owned(),
        };
        let status = limina_ipc::Status {
            presence: "active".to_owned(),
            capture: "on".to_owned(),
            capture_effective: true,
            session: "allowed".to_owned(),
            local_peer_id: local.clone(),
            local_name: Some("Studio".to_owned()),
            peer: Some(remote.clone()),
            peers: vec![
                limina_ipc::PeerView {
                    peer_id: remote.clone(),
                    name: "Laptop".to_owned(),
                    address: None,
                    pinned_address: None,
                    connected: true,
                    app_version: None,
                    rtt_ms: None,
                    rttvar_ms: None,
                },
                limina_ipc::PeerView {
                    peer_id: tablet.clone(),
                    name: "Tablet".to_owned(),
                    address: None,
                    pinned_address: None,
                    connected: true,
                    app_version: None,
                    rtt_ms: None,
                    rttvar_ms: None,
                },
            ],
            outbound: Some(lease),
            inbounds: vec![
                limina_ipc::LeaseView {
                    source: remote.clone(),
                    target: local.clone(),
                    epoch: 9,
                    remaining_ms: 2_000,
                    policy: "local_priority".to_owned(),
                    state: "provisional".to_owned(),
                },
                limina_ipc::LeaseView {
                    source: tablet.clone(),
                    target: local.clone(),
                    epoch: 10,
                    remaining_ms: 3_000,
                    policy: "blend".to_owned(),
                    state: "active".to_owned(),
                },
            ],
            reject: Some(limina_ipc::RejectView {
                peer: remote,
                epoch: 2,
                reason: "LeaseBusy".to_owned(),
            }),
            remote_lock_allowed: true,
            active_network: Some("net-1".to_owned()),
            last_peer_error: Some(limina_proto::LastPeerError {
                code: limina_proto::PeerErrorCode::NetworkMismatch,
                peer_id: Some("02020202020202020202020202020202".to_owned()),
                peer_version: Some("0.4.0".to_owned()),
                local_version: "0.4.0".to_owned(),
                timestamp_ms: 1,
            }),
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
        let fields = diagnostics_fields(
            &status,
            Some("connection refused at /run/limina/control.sock"),
            std::path::Path::new("/tmp/limina.log"),
        );
        let summary = diagnostics_summary(&fields);
        let value_for = |key: Key| -> Option<String> {
            let labels = [
                crate::i18n::text(Lang::En, key),
                crate::i18n::text(Lang::Zh, key),
            ];
            summary.lines().find_map(|line| {
                labels.iter().find_map(|label| {
                    line.strip_prefix(&format!("{label}: "))
                        .map(ToOwned::to_owned)
                })
            })
        };
        for key in [
            Key::DiagnosticsConnectionDetails,
            Key::DiagnosticsLastPeerError,
            Key::DiagnosticsSyncError,
            Key::DiagnosticsCaptureRequest,
            Key::DiagnosticsCaptureEffective,
            Key::DiagnosticsOutbound,
            Key::DiagnosticsInbound,
            Key::DiagnosticsLockGrant,
            Key::DiagnosticsRecentRejection,
            Key::DiagnosticsInputPolicy,
            Key::DiagnosticsSession,
        ] {
            assert!(
                value_for(key).is_some(),
                "missing diagnostics field {key:?}"
            );
        }
        assert_eq!(
            value_for(Key::DiagnosticsConnectionDetails).as_deref(),
            Some("connection refused at /run/limina/control.sock")
        );
        let peer_error = value_for(Key::DiagnosticsLastPeerError).expect("peer error");
        assert!(
            peer_error.contains("0.4.0"),
            "peer error details: {peer_error}"
        );
        assert!(
            peer_error.contains("Network mismatch") || peer_error.contains("网络不匹配"),
            "peer error reason: {peer_error}"
        );
        assert!(
            value_for(Key::DiagnosticsOutbound)
                .expect("outbound")
                .contains("Laptop")
        );
        let inbound = value_for(Key::DiagnosticsInbound).expect("inbound");
        assert!(inbound.contains("Laptop"), "inbound details: {inbound}");
        assert!(inbound.contains("Tablet"), "inbound details: {inbound}");
        assert!(
            value_for(Key::DiagnosticsRecentRejection)
                .expect("rejection")
                .contains("Laptop")
        );
        let active_labels = [
            crate::i18n::text(Lang::En, Key::StatusParticipatingActive),
            crate::i18n::text(Lang::Zh, Key::StatusParticipatingActive),
        ];
        assert!(summary.lines().any(|line| {
            active_labels
                .iter()
                .any(|label| line.ends_with(&format!(": {label}")))
        }));
        assert!(summary.lines().any(|line| line.ends_with(": Home")));
        assert!(!summary.contains("role="));
        assert!(!summary.contains("presence="));
        assert!(!summary.contains("effective="));

        let connected = diagnostics_fields(&status, None, std::path::Path::new("/tmp/limina.log"));
        let connected = diagnostics_summary(&connected);
        let expected_connected = [
            crate::i18n::text(Lang::En, Key::DiagnosticsConnected),
            crate::i18n::text(Lang::Zh, Key::DiagnosticsConnected),
        ];
        assert!(connected.lines().any(|line| {
            expected_connected
                .iter()
                .any(|value| line.ends_with(&format!(": {value}")))
        }));
    }

    #[test]
    fn diagnostics_fields_show_mesh_rtt_when_reported() {
        set_lang(Lang::En);
        let log_path = std::path::Path::new("/tmp/limina.log");
        let mut status = limina_ipc::Status::default();
        let absent = diagnostics_fields(&status, None, log_path);
        assert!(
            !absent
                .iter()
                .any(|(label, _)| label == crate::i18n::text(Lang::En, Key::DiagnosticsLinkRtt))
        );
        assert!(
            !absent
                .iter()
                .any(|(label, _)| label == crate::i18n::text(Lang::En, Key::DiagnosticsLinkJitter))
        );

        status.mesh_rtt_ms = Some(18);
        status.mesh_rttvar_ms = Some(4);
        let fields = diagnostics_fields(&status, None, log_path);
        let summary = diagnostics_summary(&fields);
        assert!(
            summary.contains(&format!(
                "{}: 18 ms",
                crate::i18n::text(Lang::En, Key::DiagnosticsLinkRtt)
            )),
            "summary: {summary}"
        );
        assert!(
            summary.contains(&format!(
                "{}: 4 ms",
                crate::i18n::text(Lang::En, Key::DiagnosticsLinkJitter)
            )),
            "summary: {summary}"
        );

        status.mesh_rttvar_ms = None;
        let fields = diagnostics_fields(&status, None, log_path);
        let summary = diagnostics_summary(&fields);
        assert!(summary.contains(&format!(
            "{}: —",
            crate::i18n::text(Lang::En, Key::DiagnosticsLinkJitter)
        )));
    }

    fn collect_modal_shapes(
        shape: &egui::Shape,
        texts: &mut Vec<(String, egui::Rect)>,
        rects: &mut Vec<egui::epaint::RectShape>,
    ) {
        match shape {
            egui::Shape::Text(text) => texts.push((
                text.galley.text().to_owned(),
                egui::Rect::from_min_size(text.pos, text.galley.size()),
            )),
            egui::Shape::Rect(rect) => rects.push(rect.clone()),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_modal_shapes(shape, texts, rects);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn network_switcher_cancel_is_bounded_with_padding_and_hover() {
        set_lang(Lang::En);
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut model = Model {
            network_switcher_open: true,
            ..Default::default()
        };
        model.server.status.networks = vec![
            limina_ipc::NetworkView {
                id: "net-1".to_owned(),
                name: "Home".to_owned(),
                active: true,
                closed: false,
                membership_epoch: 1,
                members: Vec::new(),
                topology: None,
            },
            limina_ipc::NetworkView {
                id: "net-2".to_owned(),
                name: "Office".to_owned(),
                active: false,
                closed: false,
                membership_epoch: 1,
                members: Vec::new(),
                topology: None,
            },
        ];
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(540.0, 560.0));
        let render = |ctx: &egui::Context, model: &mut Model, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| network_switcher_modal(ctx, model, &actions),
            )
        };
        let _ = render(&ctx, &mut model, Vec::new());
        let output = render(&ctx, &mut model, Vec::new());
        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for clipped in &output.shapes {
            collect_modal_shapes(&clipped.shape, &mut texts, &mut rects);
        }
        let cancel_label = crate::i18n::text(Lang::En, Key::CommonCancel);
        let label = texts
            .iter()
            .find(|(text, _)| text == cancel_label)
            .map(|(_, rect)| *rect)
            .expect("Cancel label");
        let button = rects
            .iter()
            .filter(|rect| {
                rect.rect.contains(label.center())
                    && (rect.rect.height() - ControlSize::Standard.height()).abs() < 0.5
            })
            .min_by(|a, b| a.rect.width().total_cmp(&b.rect.width()))
            .expect("Cancel button rect");
        assert!(
            button.rect.width() >= 112.0,
            "Cancel button collapsed: {:?}",
            button.rect
        );
        assert!(
            label.left() - button.rect.left() >= 2.0 * ControlSize::Standard.padding().x - 2.0,
            "Cancel label lacks horizontal padding: label={label:?} button={:?}",
            button.rect
        );
        let _ = render(
            &ctx,
            &mut model,
            vec![egui::Event::PointerMoved(button.rect.center())],
        );
        let hovered = render(
            &ctx,
            &mut model,
            vec![egui::Event::PointerMoved(button.rect.center())],
        );
        let mut hovered_rects = Vec::new();
        let mut hovered_texts = Vec::new();
        for clipped in &hovered.shapes {
            collect_modal_shapes(&clipped.shape, &mut hovered_texts, &mut hovered_rects);
        }
        let hover = crate::ui::theme::hover_bg();
        let [hover_r, hover_g, hover_b, _] = hover.to_array();
        let matches_hover = |fill: egui::Color32| {
            let [r, g, b, a] = fill.to_array();
            if a == 0 {
                return false;
            }
            let scale = f32::from(a) / 255.0;
            (f32::from(r) - f32::from(hover_r) * scale).abs() <= 2.0
                && (f32::from(g) - f32::from(hover_g) * scale).abs() <= 2.0
                && (f32::from(b) - f32::from(hover_b) * scale).abs() <= 2.0
        };
        assert!(
            hovered_rects.iter().any(|rect| {
                rect.rect.contains(button.rect.center())
                    && matches_hover(rect.fill)
                    && rect.rect.width() >= 112.0
            }),
            "Cancel button must show a hover background: button={:?} nearby={:?}",
            button.rect,
            hovered_rects
                .iter()
                .filter(|rect| rect.rect.intersects(button.rect))
                .map(|rect| (rect.rect, rect.fill))
                .collect::<Vec<_>>()
        );
    }
}

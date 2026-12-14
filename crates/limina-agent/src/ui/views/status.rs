use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{
    Action, DeviceDirectory, Model, editable_local_device_name, emergency_summary_label,
    input_policy_summary_label, local_device_label, normalized_device_name,
};

use super::super::AgentApp;
use super::super::theme::*;

fn focus_title(model: &Model) -> Key {
    if model.status.session == "blocked" {
        Key::StatusTitleBlocked
    } else if model.status.capture != "on" {
        Key::StatusTitleCaptureOff
    } else if model.status.peer.is_some() {
        Key::StatusTitleRemote
    } else {
        Key::StatusTitleThisScreen
    }
}

fn focus_detail(model: &Model) -> Key {
    if model.status.session == "blocked" {
        Key::StatusBlockedDetail
    } else if model.status.capture != "on" {
        Key::StatusDetailCaptureOff
    } else if model.status.peer.is_some() {
        Key::StatusDetailRemote
    } else {
        Key::StatusDetailThisScreen
    }
}

fn participation_label(value: &str) -> &'static str {
    match value {
        "active" => t(Key::StatusParticipatingActive),
        "away" => t(Key::StatusParticipatingAway),
        "left" => t(Key::StatusParticipatingLeft),
        "closed" => t(Key::StatusParticipatingClosed),
        _ => t(Key::CommonNotReported),
    }
}

fn capture_label(value: &str) -> &'static str {
    if value == "on" {
        t(Key::StatusCaptureOn)
    } else {
        t(Key::StatusCaptureOff)
    }
}

fn effective_label(value: bool) -> &'static str {
    if value {
        t(Key::StatusEffectiveOn)
    } else {
        t(Key::StatusEffectiveOff)
    }
}

fn session_label(value: &str) -> &'static str {
    match value {
        "allowed" => t(Key::StatusSessionAllowed),
        "locked" => t(Key::StatusSessionLocked),
        "inactive" => t(Key::StatusSessionInactive),
        "blocked" => t(Key::StatusSessionBlocked),
        _ => t(Key::StatusSessionUnknown),
    }
}

fn lease_state_label(state: Option<&str>) -> &'static str {
    match state {
        Some("active") => t(Key::StatusLeaseStateActive),
        Some("provisional") => t(Key::StatusLeaseStateProvisional),
        None | Some(_) => t(Key::CommonNotReported),
    }
}

fn legacy_lease_label(lease: &limina_ipc::LeaseView, names: &DeviceDirectory) -> String {
    i18n::format(
        Key::StatusLeaseValue,
        &[
            ("source", &names.label(&lease.source)),
            ("target", &names.label(&lease.target)),
            ("seconds", &(lease.remaining_ms / 1000).to_string()),
        ],
    )
}

fn lease_peer_label(
    peer: &str,
    state: Option<&str>,
    remaining_ms: u64,
    key: Key,
    names: &DeviceDirectory,
) -> String {
    i18n::format(
        key,
        &[
            ("peer", &names.label(peer)),
            ("state", lease_state_label(state)),
            ("seconds", &(remaining_ms / 1000).to_string()),
        ],
    )
}

fn outbound_label(lease: Option<&limina_ipc::LeaseView>, names: &DeviceDirectory) -> String {
    match lease {
        Some(lease) => lease_peer_label(
            &lease.target,
            lease.state.as_deref(),
            lease.remaining_ms,
            Key::StatusOutboundValue,
            names,
        ),
        None => t(Key::StatusLeaseNone).to_owned(),
    }
}

fn inbound_label(lease: Option<&limina_ipc::LeaseView>, names: &DeviceDirectory) -> String {
    match lease {
        Some(lease) => lease_peer_label(
            &lease.source,
            lease.state.as_deref(),
            lease.remaining_ms,
            Key::StatusInboundValue,
            names,
        ),
        None => t(Key::StatusLeaseNone).to_owned(),
    }
}

fn reject_reason_label(reason: &str) -> String {
    let key = match reason {
        "Away" => Key::StatusRejectAway,
        "Locked" => Key::StatusRejectLocked,
        "NoLease" => Key::StatusRejectNoLease,
        "LeaseBusy" => Key::StatusRejectBusy,
        "Cooldown" => Key::StatusRejectCooldown,
        "FocusLock" => Key::StatusRejectFocusLock,
        "Unreachable" => Key::StatusRejectUnreachable,
        "CaptureOff" => Key::StatusRejectCaptureOff,
        "LeaseExpired" => Key::StatusRejectExpired,
        "SourceMismatch" => Key::StatusRejectSourceMismatch,
        "NotTarget" => Key::StatusRejectNotTarget,
        "SessionUnavailable" => Key::StatusRejectSession,
        "UnlockGraceExpired" => Key::StatusRejectGrace,
        "InvalidInput" => Key::StatusRejectInvalid,
        "LocalInput" => Key::StatusRejectLocalInput,
        _ => return reason.to_owned(),
    };
    t(key).to_owned()
}

fn reject_label(reject: &limina_ipc::RejectView, names: &DeviceDirectory) -> String {
    i18n::format(
        Key::StatusRejectValue,
        &[
            ("peer", &names.label(&reject.peer)),
            ("reason", &reject_reason_label(&reject.reason)),
        ],
    )
}

fn device_name_control(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
    if let Some(mut draft) = model.device_name_draft.clone() {
        let mut submit = false;
        let mut cancel = false;
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            ui.label(muted(t(Key::StatusDevice), 10.0));
            let response = ui.add(
                egui::TextEdit::singleline(&mut draft)
                    .desired_width(180.0)
                    .char_limit(128),
            );
            changed = response.changed();
            if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                submit = true;
            }
            if AgentApp::primary_button(ui, t(Key::CommonSave), 72.0).clicked() {
                submit = true;
            }
            if AgentApp::ghost_button(ui, t(Key::CommonCancel)).clicked() {
                cancel = true;
            }
        });
        if changed {
            model.device_name_draft = Some(draft.clone());
        }
        if submit {
            match normalized_device_name(&draft) {
                Ok(name) => {
                    model.device_name_draft = Some(draft);
                    let _ = actions.send(Action::SetDeviceName(name));
                }
                Err(error) => {
                    model.device_name_draft = Some(draft);
                    model.error = Some(error);
                }
            }
        } else if cancel {
            model.device_name_draft = None;
            model.error = None;
        }
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.label(muted(t(Key::StatusDevice), 10.0));
            ui.label(semibold(local_device_label(&model.status), 13.0));
            if AgentApp::secondary_button(ui, t(Key::CommonRename), 86.0).clicked() {
                model.device_name_draft = Some(editable_local_device_name(&model.status));
                model.error = None;
            }
        });
    }
}

fn lock_grant_label(status: &limina_ipc::Status) -> String {
    let base = if status.remote_lock_allowed {
        t(Key::StatusGrantAllowed)
    } else {
        t(Key::StatusGrantDenied)
    };
    let grace = match status.unlock_grace.as_str() {
        "grace" => i18n::format(
            Key::StatusGraceActive,
            &[(
                "seconds",
                &status
                    .unlock_grace_expires_in_ms
                    .unwrap_or(0)
                    .div_ceil(1000)
                    .to_string(),
            )],
        ),
        "expired" => t(Key::StatusGraceExpired).to_owned(),
        _ => t(Key::StatusGraceNone).to_owned(),
    };
    format!("{base} · {grace}")
}

impl AgentApp {
    pub(crate) fn focus_map(ui: &mut egui::Ui, model: &Model) {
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

        let local_label = local_device_label(&model.status);
        Self::map_node(
            &painter,
            local,
            !remote_focus,
            t(Key::StatusLocalNode),
            &local_label,
        );
        let names = DeviceDirectory::from_status(&model.status);
        let remote_label = peer
            .map(|id| names.label(id))
            .unwrap_or_else(|| t(Key::StatusNotPaired).to_owned());
        Self::map_node(
            &painter,
            remote,
            remote_focus,
            t(if remote_focus {
                Key::StatusPeerFocus
            } else {
                Key::StatusPeerStandby
            }),
            &remote_label,
        );

        let caption = if model.status.capture != "on" {
            Key::StatusInputNotForwarded
        } else if remote_focus {
            Key::StatusInputRouted
        } else {
            Key::StatusInputLocal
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

    pub(crate) fn map_node(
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

    pub(crate) fn status_view(
        ui: &mut egui::Ui,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
    ) {
        if model.link_error.is_some() && model.status.role.is_empty() {
            ui.add_space(24.0);
            ui.label(display(t(Key::StatusDaemonOfflineTitle), 32.0));
            ui.add_space(6.0);
            ui.label(muted(t(Key::StatusDaemonOfflineDetail), 13.0));
            ui.add_space(20.0);
            egui::Frame::new()
                .fill(CANVAS)
                .stroke(egui::Stroke::new(1.5_f32, ERROR))
                .corner_radius(0)
                .inner_margin(egui::Margin::same(20))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(semibold(t(Key::StatusNoDaemonConnection), 16.0));
                    ui.add_space(4.0);
                    if let Some(error) = model.link_error.as_ref() {
                        ui.label(muted(error, 11.0));
                        ui.add_space(12.0);
                    }
                    ui.horizontal_wrapped(|ui| {
                        if AgentApp::primary_button_enabled(
                            ui,
                            t(Key::StatusInitialize),
                            130.0,
                            !model.busy,
                        )
                        .clicked()
                        {
                            let _ = actions.send(Action::Initialize);
                        }
                        if Self::secondary_button(ui, t(Key::StatusRetry), 80.0).clicked() {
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
            ui.add_space(10.0);
            if Self::secondary_button(ui, t(Key::StatusDiagnostics), 140.0).clicked() {
                model.diagnostics_open = true;
            }
            return;
        }

        ui.add_space(20.0);
        ui.horizontal(|ui| {
            ui.label(display(t(focus_title(model)), 29.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if Self::secondary_button(ui, t(Key::StatusDiagnostics), 96.0).clicked() {
                    model.diagnostics_open = true;
                }
            });
        });
        ui.add_space(6.0);
        ui.label(muted(t(focus_detail(model)), 13.0));
        if model.status.session == "blocked" {
            if let Some(reason) = model.status.capture_block_reason.as_deref() {
                ui.add_space(4.0);
                ui.label(muted(
                    i18n::format(Key::StatusBlockedReason, &[("reason", reason)]),
                    12.0,
                ));
            }
        }
        ui.add_space(12.0);
        Self::focus_map(ui, model);
        ui.add_space(14.0);
        let names = DeviceDirectory::from_status(&model.status);

        Self::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            device_name_control(ui, model, actions);
            ui.add_space(4.0);
            Self::status_row(
                ui,
                t(Key::StatusParticipation),
                participation_label(&model.status.presence),
                model.status.presence == "active",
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
                .map(|network| i18n::display_network_name(&network.name).to_owned())
                .unwrap_or_else(|| t(Key::CommonNone).to_owned());
            Self::status_row(
                ui,
                t(Key::StatusNetwork),
                &network_name,
                model.status.active_network.is_some(),
            );
            Self::status_row(
                ui,
                t(Key::StatusCaptureIntent),
                capture_label(&model.status.capture),
                model.status.capture == "on",
            );
            Self::status_row(
                ui,
                t(Key::StatusCaptureEffective),
                effective_label(model.status.capture_effective),
                model.status.capture_effective,
            );
            Self::status_row(
                ui,
                t(Key::StatusInputPolicy),
                &input_policy_summary_label(&model.status),
                false,
            );
            let has_directional_lease =
                model.status.outbound.is_some() || model.status.inbound.is_some();
            if has_directional_lease {
                Self::status_row(
                    ui,
                    t(Key::StatusOutbound),
                    &outbound_label(model.status.outbound.as_ref(), &names),
                    model.status.outbound.is_some(),
                );
                Self::status_row(
                    ui,
                    t(Key::StatusInbound),
                    &inbound_label(model.status.inbound.as_ref(), &names),
                    model.status.inbound.is_some(),
                );
            } else if let Some(lease) = model.status.lease.as_ref() {
                Self::status_row(
                    ui,
                    t(Key::StatusLease),
                    &legacy_lease_label(lease, &names),
                    true,
                );
            } else {
                Self::status_row(
                    ui,
                    t(Key::StatusOutbound),
                    &outbound_label(None, &names),
                    false,
                );
                Self::status_row(
                    ui,
                    t(Key::StatusInbound),
                    &inbound_label(None, &names),
                    false,
                );
            }
            if let Some(reject) = model.status.reject.as_ref() {
                Self::status_row(
                    ui,
                    t(Key::StatusReject),
                    &reject_label(reject, &names),
                    true,
                );
            }
            Self::status_row(
                ui,
                t(Key::StatusLockGrant),
                &lock_grant_label(&model.status),
                model.status.remote_lock_allowed,
            );
            Self::status_row(
                ui,
                t(Key::StatusSession),
                session_label(&model.status.session),
                model.status.session == "allowed",
            );
            let count = model
                .status
                .topology
                .as_ref()
                .map_or_else(
                    || model.status.peers.len() + 1,
                    |topology| topology.nodes.len(),
                )
                .to_string();
            Self::status_row(
                ui,
                t(Key::StatusMachines),
                &i18n::format(Key::CommonPaired, &[("count", count.as_str())]),
                false,
            );
        });
        ui.add_space(14.0);
        let primary_width = ui.available_width();
        if model.status.active_network.is_some()
            && model.status.capture != "on"
            && Self::primary_button(ui, t(Key::StatusResumeCapture), primary_width).clicked()
        {
            let _ = actions.send(Action::Resume);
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
            .map(|network| {
                (
                    network.id.clone(),
                    i18n::display_network_name(&network.name).to_owned(),
                )
            });
        ui.horizontal_wrapped(|ui| {
            if model.status.capture == "on"
                && Self::secondary_button(ui, t(Key::StatusPause), 104.0).clicked()
            {
                let _ = actions.send(Action::Suspend);
            }
            if model.status.outbound.is_some()
                && Self::secondary_button(ui, t(Key::CommonReturnLocal), 130.0).clicked()
            {
                let _ = actions.send(Action::ReleaseTarget);
            }
            if let Some((id, name)) = active_network.clone() {
                if model.status.presence == "away" {
                    if Self::secondary_button(ui, t(Key::StatusResumeNetwork), 124.0).clicked() {
                        let _ = actions.send(Action::ResumeNetwork);
                    }
                } else if model.status.presence == "active"
                    && Self::secondary_button(ui, t(Key::StatusAway), 118.0).clicked()
                {
                    let _ = actions.send(Action::Away);
                }
                if Self::secondary_button(ui, t(Key::CommonReconnect), 112.0).clicked() {
                    let _ = actions.send(Action::Reconnect);
                }
                if Self::secondary_button(ui, t(Key::CommonLeaveNetwork), 130.0).clicked() {
                    model.confirm = Some(crate::model::ConfirmKind::LeaveNetwork { id, name });
                }
                if Self::secondary_button(ui, t(Key::CommonCloseNetwork), 130.0).clicked() {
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
            ui.label(label(t(Key::StatusOtherNetworks)));
            ui.add_space(4.0);
            for network in inactive {
                ui.horizontal(|ui| {
                    ui.label(semibold(i18n::display_network_name(&network.name), 12.0));
                    if Self::secondary_button(ui, t(Key::CommonActivate), 86.0).clicked() {
                        let _ = actions.send(Action::NetworkActivate(network.id.clone()));
                    }
                });
            }
        }
        ui.add_space(12.0);
        ui.horizontal_wrapped(|ui| {
            if model.status.capture != "on" {
                ui.label(label(t(Key::StatusCapturePausedLabel)));
            }
            ui.label(label(t(Key::StatusEmergencyFocus)));
            ui.label(
                egui::RichText::new(emergency_summary_label(&model.status))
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Lang, set_lang};

    #[test]
    fn blocked_session_is_labeled_like_the_daemon_state() {
        set_lang(Lang::En);
        assert_eq!(session_label("blocked"), "blocked");
        set_lang(Lang::Zh);
        assert_eq!(session_label("blocked"), "已阻止");
    }

    #[test]
    fn blocked_session_overrides_the_hero_and_surfaces_the_reason() {
        set_lang(Lang::En);
        let mut model = Model::default();
        model.status.session = "blocked".to_owned();
        model.status.capture_block_reason =
            Some("foreground window has higher integrity".to_owned());
        assert_eq!(focus_title(&model), Key::StatusTitleBlocked);
        assert_eq!(focus_detail(&model), Key::StatusBlockedDetail);
        assert_eq!(
            i18n::format(
                Key::StatusBlockedReason,
                &[("reason", "foreground window has higher integrity")]
            ),
            "Reason: foreground window has higher integrity"
        );
    }

    #[test]
    fn focus_lock_reject_label_refers_to_edge_handoff() {
        set_lang(Lang::En);
        assert_eq!(reject_reason_label("FocusLock"), "edge switching blocked");
        set_lang(Lang::Zh);
        assert_eq!(reject_reason_label("FocusLock"), "边缘切换已阻止");
    }

    #[test]
    fn status_rows_resolve_device_names() {
        set_lang(Lang::En);
        let local = "01".repeat(16);
        let remote = "02".repeat(16);
        let status = limina_ipc::Status {
            local_peer_id: local.clone(),
            local_name: Some("Studio".to_owned()),
            peers: vec![limina_ipc::PeerView {
                peer_id: remote.clone(),
                name: "Laptop".to_owned(),
                address: None,
                connected: true,
            }],
            ..Default::default()
        };
        let names = DeviceDirectory::from_status(&status);
        let reject = limina_ipc::RejectView {
            peer: remote.clone(),
            epoch: 1,
            reason: "LeaseBusy".to_owned(),
        };
        let text = reject_label(&reject, &names);
        assert!(text.contains("Laptop"));
        assert!(!text.contains("02020202"));
        let lease = limina_ipc::LeaseView {
            source: local,
            target: remote,
            epoch: 1,
            remaining_ms: 4_000,
            policy: "local_priority".to_owned(),
            state: Some("active".to_owned()),
        };
        let text = legacy_lease_label(&lease, &names);
        assert!(text.contains("Studio"));
        assert!(text.contains("Laptop"));
        assert!(!text.contains("01010101"));
    }

    #[test]
    fn focus_title_tracks_capture_and_remote_focus() {
        let mut model = Model::default();
        assert_eq!(focus_title(&model), Key::StatusTitleCaptureOff);
        model.status.capture = "on".to_owned();
        assert_eq!(focus_title(&model), Key::StatusTitleThisScreen);
        model.status.peer = Some("02020202020202020202020202020202".to_owned());
        assert_eq!(focus_title(&model), Key::StatusTitleRemote);
        model.status.capture = "off".to_owned();
        assert_eq!(focus_title(&model), Key::StatusTitleCaptureOff);
    }
}

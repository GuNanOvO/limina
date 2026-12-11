use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{Action, Model, peer_short};

use super::super::AgentApp;
use super::super::theme::*;

fn focus_title(model: &Model) -> Key {
    if !model.status.enabled {
        Key::StatusTitleStopped
    } else if model.status.peer.is_some() {
        Key::StatusTitleRemote
    } else {
        Key::StatusTitleThisScreen
    }
}

fn focus_detail(model: &Model) -> Key {
    if !model.status.enabled {
        Key::StatusDetailStopped
    } else if model.status.peer.is_some() {
        Key::StatusDetailRemote
    } else {
        Key::StatusDetailThisScreen
    }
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

        Self::map_node(
            &painter,
            local,
            !remote_focus,
            t(Key::StatusLocalNode),
            t(Key::StatusThisScreen),
        );
        let remote_label = peer
            .map(|id| peer_short(Some(id)))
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

        let caption = if remote_focus {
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
            return;
        }

        ui.add_space(20.0);
        ui.label(display(t(focus_title(model)), 29.0));
        ui.add_space(6.0);
        ui.label(muted(t(focus_detail(model)), 13.0));
        ui.add_space(12.0);
        Self::focus_map(ui, model);
        ui.add_space(14.0);

        Self::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            Self::status_row(
                ui,
                t(Key::StatusCapture),
                t(if model.status.enabled {
                    Key::StatusActive
                } else {
                    Key::StatusSuspended
                }),
                !model.status.enabled,
            );
            Self::status_row(
                ui,
                t(Key::StatusLink),
                t(if model.status.connected {
                    Key::StatusConnected
                } else {
                    Key::StatusNotConnected
                }),
                model.status.connected,
            );
            let count = model.status.peers.len().to_string();
            Self::status_row(
                ui,
                t(Key::StatusMachines),
                &i18n::format(Key::CommonPaired, &[("count", count.as_str())]),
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
                .map(|network| i18n::display_network_name(&network.name).to_owned())
                .unwrap_or_else(|| t(Key::CommonNone).to_owned());
            Self::status_row(ui, t(Key::StatusNetwork), &network_name, false);
            let peer = model
                .status
                .peer
                .as_deref()
                .or_else(|| model.status.peers.first().map(|peer| peer.peer_id.as_str()));
            Self::status_row(ui, t(Key::StatusPeer), &peer_short(peer), false);
            let lock = if model.status.lock.is_empty() || model.status.lock == "Unknown" {
                t(Key::CommonNotReported)
            } else {
                model.status.lock.as_str()
            };
            Self::status_row(ui, t(Key::StatusLock), lock, false);
        });

        ui.add_space(14.0);
        let primary_width = ui.available_width();
        if model.status.active_network.is_none() {
            if Self::primary_button(ui, t(Key::CommonPairDevice), primary_width).clicked() {
                let _ = actions.send(Action::Pair);
            }
        } else if !model.status.enabled {
            if Self::primary_button(ui, t(Key::StatusResumeCapture), primary_width).clicked() {
                let _ = actions.send(Action::Resume);
            }
        } else if Self::primary_button(ui, t(Key::CommonPairDevice), primary_width).clicked() {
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
            .map(|network| {
                (
                    network.id.clone(),
                    i18n::display_network_name(&network.name).to_owned(),
                )
            });
        ui.horizontal_wrapped(|ui| {
            if model.status.enabled {
                if Self::secondary_button(ui, t(Key::StatusPause), 92.0).clicked() {
                    let _ = actions.send(Action::Suspend);
                }
                if Self::secondary_button(ui, t(Key::CommonReconnect), 112.0).clicked() {
                    let _ = actions.send(Action::Reconnect);
                }
            }
            if let Some((id, name)) = active_network.clone() {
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
            if Self::secondary_button(ui, t(Key::StatusLayout), 92.0).clicked() {
                let _ = actions.send(Action::ShowLayout);
            }
            if Self::ghost_button(ui, t(Key::CommonClose)).clicked() {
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
        ui.horizontal(|ui| {
            ui.label(label(t(if model.status.enabled {
                Key::StatusEmergencyFocus
            } else {
                Key::StatusCapturePausedLabel
            })));
            ui.label(
                egui::RichText::new(t(if model.status.enabled {
                    Key::StatusHotkey
                } else {
                    Key::StatusInputNotForwarded
                }))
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

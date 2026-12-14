use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{Action, Model, peer_short};

use super::super::AgentApp;
use super::super::canvas::{canvas_shapes, side_aligned_position, topology_canvas};
use super::super::modals::network_switcher;
use super::super::theme::*;

pub(crate) fn peer_hex(peer: limina_proto::PeerId) -> String {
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

/// The control shown on a device card. Only a connected remote device is a
/// valid manual target; the active outbound target offers the return action
/// instead. Another active outbound still shows the control button so the
/// daemon can explain the refusal.
fn manual_control_action(
    is_local: bool,
    connected: bool,
    outbound: Option<&str>,
    peer: &str,
) -> Option<Action> {
    if is_local || !connected {
        return None;
    }
    if outbound == Some(peer) {
        Some(Action::ReleaseTarget)
    } else {
        Some(Action::Operate(peer.to_owned()))
    }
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

pub(crate) fn topology_name(
    topology: &limina_layout::Topology,
    peer: limina_proto::PeerId,
) -> String {
    let raw = topology.node_name(peer).unwrap_or("node");
    let name = if raw == "paired" || raw == "node" || raw.is_empty() {
        t(Key::CommonUnnamedDevice)
    } else {
        i18n::display_device_name(raw)
    };
    let mut short: String = name.chars().take(24).collect();
    if name.chars().count() > 24 {
        short.push('…');
    }
    short
}

pub(crate) fn topology_label(
    topology: &limina_layout::Topology,
    peer: limina_proto::PeerId,
) -> String {
    let raw = topology.node_name(peer).unwrap_or("node");
    let name = if raw == "paired" || raw == "node" || raw.is_empty() {
        t(Key::CommonUnnamedDevice)
    } else {
        i18n::display_device_name(raw)
    };
    let short = peer_short(Some(&peer_hex(peer)));
    i18n::format(
        Key::LayoutNodeLabel,
        &[("name", name), ("id", short.as_str())],
    )
}

fn side_display(side: limina_proto::Side) -> Key {
    match side {
        limina_proto::Side::Left => Key::CommonSideLeft,
        limina_proto::Side::Right => Key::CommonSideRight,
        limina_proto::Side::Top => Key::CommonSideTop,
        limina_proto::Side::Bottom => Key::CommonSideBottom,
    }
}
pub(crate) fn layout_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
    ui.add_space(16.0);
    ui.label(display(t(Key::LayoutTitle), 29.0));
    ui.add_space(6.0);
    ui.label(muted(t(Key::LayoutDescription), 13.0));
    ui.add_space(12.0);
    let Some(active) = model.status.active_network.clone() else {
        egui::Frame::new()
            .fill(CANVAS)
            .stroke(egui::Stroke::new(1.5_f32, INK))
            .corner_radius(0)
            .inner_margin(egui::Margin::same(20))
            .show(ui, |ui| {
                ui.label(semibold(t(Key::LayoutNoActiveNetwork), 16.0));
                ui.add_space(4.0);
                ui.label(muted(t(Key::LayoutNoActiveNetworkDetail), 12.0));
                ui.add_space(12.0);
                if AgentApp::primary_button(ui, t(Key::CommonAddDevice), 150.0).clicked() {
                    let _ = actions.send(Action::Pair);
                }
                if AgentApp::secondary_button(ui, t(Key::CommonNewNetwork), 130.0).clicked() {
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
        ui.label(muted(t(Key::LayoutTopologyUnavailable), 12.0));
        return;
    };
    let topology = match limina_layout::Topology::from_announcement(announce) {
        Ok(topology) => topology,
        Err(err) => {
            ui.label(
                egui::RichText::new(i18n::format(
                    Key::LayoutTopologyRejected,
                    &[("error", &err.to_string())],
                ))
                .color(ERROR),
            );
            return;
        }
    };
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(label(t(Key::LayoutActiveNetwork)));
        ui.add_space(3.0);
        ui.label(display(i18n::display_network_name(&network.name), 18.0));
        let count = topology.nodes().len().to_string();
        ui.label(muted(
            i18n::format(Key::CommonMembers, &[("count", count.as_str())]),
            12.0,
        ));
        if AgentApp::secondary_button(ui, t(Key::CommonReconnect), 100.0).clicked() {
            let _ = actions.send(Action::Reconnect);
        }
    });
    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        if AgentApp::secondary_button(ui, t(Key::CommonAddDevice), 130.0).clicked() {
            let _ = actions.send(Action::Pair);
        }
        if AgentApp::secondary_button(ui, t(Key::CommonNewNetwork), 116.0).clicked() {
            let _ = actions.send(Action::NetworkCreate);
        }
        if AgentApp::secondary_button(ui, t(Key::CommonLeaveNetwork), 130.0).clicked() {
            model.confirm = Some(crate::model::ConfirmKind::LeaveNetwork {
                id: network.id.clone(),
                name: i18n::display_network_name(&network.name).to_owned(),
            });
        }
        if AgentApp::secondary_button(ui, t(Key::CommonCloseNetworkEveryone), 210.0).clicked() {
            model.confirm = Some(crate::model::ConfirmKind::CloseNetwork {
                id: network.id.clone(),
                name: i18n::display_network_name(&network.name).to_owned(),
            });
        }
    });
    ui.add_space(14.0);
    ui.label(label(t(Key::LayoutDevices)));
    ui.add_space(6.0);

    let local = parse_peer_id(&model.status.local_peer_id);
    topology_canvas(
        ui,
        &topology,
        &network.id,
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
            i18n::display_device_name(&node.name).to_ascii_lowercase(),
            peer_hex(node.peer),
        )
    });
    let mut copied_id: Option<String> = None;
    let mut edit: Option<(
        limina_proto::PeerId,
        limina_proto::Side,
        Option<limina_proto::PeerId>,
    )> = None;
    for node in &nodes {
        let is_local = local == Some(node.peer);
        let connected = (is_local
            || model
                .status
                .peers
                .iter()
                .any(|peer| peer.peer_id == peer_hex(node.peer) && peer.connected))
            && node.presence == limina_proto::NodePresence::Active;
        let available = node.presence == limina_proto::NodePresence::Active;
        let full_id = peer_hex(node.peer);
        egui::Frame::new()
            .fill(if !available {
                egui::Color32::from_rgb(238, 236, 237)
            } else if is_local {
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
                        t(Key::LayoutNodeFallback)
                    } else {
                        i18n::display_device_name(&node.name)
                    };
                    ui.label(semibold(name, 16.0));
                    let id = ui
                        .add(
                            egui::Label::new(muted(peer_short(Some(&full_id)), 12.0))
                                .sense(egui::Sense::click()),
                        )
                        .on_hover_text(format!("{} · {}", full_id, t(Key::CommonCopyId)));
                    if id.clicked() {
                        copied_id = Some(full_id.clone());
                    }
                    if is_local {
                        ui.label(label(t(Key::CommonThisNode)));
                    }
                    let status = if connected {
                        t(Key::CommonOnline)
                    } else {
                        t(Key::CommonOffline)
                    };
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(muted(status, 12.0));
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
                                ui.label(label(t(side_display(side))));
                                let current = topology_neighbour(&topology, node.peer, side);
                                let current_label = current
                                    .map(|peer| topology_label(&topology, peer))
                                    .unwrap_or_else(|| t(Key::CommonUnassigned).to_owned());
                                ui.scope(|ui| {
                                    AgentApp::style_combo(ui);
                                    egui::ComboBox::from_id_salt((
                                        "device-side",
                                        node.peer.0,
                                        side as u8,
                                    ))
                                    .selected_text(current_label.clone())
                                    .width(175.0)
                                    .show_ui(ui, |ui| {
                                        AgentApp::style_combo(ui);
                                        if ui
                                            .selectable_label(
                                                current.is_none(),
                                                t(Key::CommonUnassigned),
                                            )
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
                                });
                            }
                            ui.end_row();
                        }
                    });
                if let Some(action) = manual_control_action(
                    is_local,
                    connected,
                    model
                        .status
                        .outbound
                        .as_ref()
                        .map(|lease| lease.target.as_str()),
                    &full_id,
                ) {
                    ui.add_space(8.0);
                    let label = if matches!(action, Action::ReleaseTarget) {
                        t(Key::CommonReturnLocal)
                    } else {
                        t(Key::CommonControlDevice)
                    };
                    if AgentApp::secondary_button(ui, label, 168.0).clicked() {
                        let _ = actions.send(action);
                    }
                }
            });
        ui.add_space(8.0);
    }

    if let Some(id) = copied_id {
        ui.ctx().copy_text(id);
        model.notice = Some(t(Key::CommonCopied).to_owned());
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
            Err(err) => {
                model.error = Some(i18n::format(
                    Key::ErrorTopologyRejected,
                    &[("error", &err.to_string())],
                ));
            }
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

    #[test]
    fn manual_control_action_tracks_connection_and_outbound_target() {
        let peer = "00112233445566778899aabbccddeeff";
        assert!(manual_control_action(true, true, None, peer).is_none());
        assert!(manual_control_action(false, false, None, peer).is_none());

        match manual_control_action(false, true, None, peer) {
            Some(Action::Operate(target)) => assert_eq!(target, peer),
            other => panic!("unexpected action: {other:?}"),
        }
        match manual_control_action(false, true, Some(peer), peer) {
            Some(Action::ReleaseTarget) => {}
            other => panic!("unexpected action: {other:?}"),
        }
        // Another active outbound still offers the control button so the
        // daemon can explain the refusal.
        match manual_control_action(false, true, Some("ffffffffffffffffffffffffffffffff"), peer) {
            Some(Action::Operate(target)) => assert_eq!(target, peer),
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn manual_target_controls_are_localized() {
        for lang in [i18n::Lang::En, i18n::Lang::Zh] {
            assert!(!i18n::text(lang, Key::CommonControlDevice).is_empty());
            assert!(!i18n::text(lang, Key::CommonReturnLocal).is_empty());
        }
        assert_ne!(
            i18n::text(i18n::Lang::En, Key::CommonControlDevice),
            i18n::text(i18n::Lang::Zh, Key::CommonControlDevice)
        );
        assert_ne!(
            i18n::text(i18n::Lang::En, Key::CommonReturnLocal),
            i18n::text(i18n::Lang::Zh, Key::CommonReturnLocal)
        );
    }
}

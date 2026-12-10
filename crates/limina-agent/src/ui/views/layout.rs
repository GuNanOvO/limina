use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{t, tr};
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

pub(crate) fn topology_label(
    topology: &limina_layout::Topology,
    peer: limina_proto::PeerId,
) -> String {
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
pub(crate) fn layout_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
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

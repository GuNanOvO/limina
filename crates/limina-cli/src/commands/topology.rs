use std::path::Path;
use std::process::ExitCode;

use limina_ipc::{Command, PeerOutputs, Status};
use limina_layout::{LayoutError, Topology};
use limina_proto::{
    LayoutAnnounce, LayoutEdge, OutputAnnounce, PeerId, Side, TopologyAnnounce, TopologyNode,
};

use crate::cli::{SideArg, TopologyCommand};
use crate::support::{
    fail, fail_for, fail_json_value, fail_reply_for, fetch_status_detailed, hex, json_or_fail,
    output_scale_label, parse_peer_id, print_reply, send, send_and_print, send_reply, short_id,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LayoutHint {
    from_output: u16,
    to_output: u16,
}

fn layout_hint(from_output: Option<u16>, to_output: Option<u16>) -> Option<LayoutHint> {
    if from_output.is_none() && to_output.is_none() {
        None
    } else {
        Some(LayoutHint {
            from_output: from_output.unwrap_or(0),
            to_output: to_output.unwrap_or(0),
        })
    }
}

#[derive(Debug, Clone, Copy)]
enum TopologyEdit {
    Link,
    Unlink,
}

pub(crate) fn topology_command(socket: &Path, action: TopologyCommand) -> ExitCode {
    match action {
        TopologyCommand::Move {
            name_or_id,
            x,
            y,
            json,
        } => move_topology_node(socket, &name_or_id, x, y, json),
        TopologyCommand::Show { json } => match fetch_status_detailed(socket) {
            Ok(status) => {
                if json {
                    json_or_fail(&topology_json(&status))
                } else {
                    match print_topology(&status) {
                        Ok(()) => ExitCode::SUCCESS,
                        Err(err) => fail(err),
                    }
                }
            }
            Err(err) => err.exit(json),
        },
        TopologyCommand::Link {
            name_or_id,
            side,
            from_output,
            to_output,
            json,
        } => edit_topology(
            socket,
            &name_or_id,
            Some(side.proto()),
            TopologyEdit::Link,
            layout_hint(from_output, to_output),
            json,
        ),
        TopologyCommand::Unlink {
            name_or_id,
            side,
            json,
        } => edit_topology(
            socket,
            &name_or_id,
            side.map(SideArg::proto),
            TopologyEdit::Unlink,
            None,
            json,
        ),
    }
}

fn topology_json(status: &Status) -> serde_json::Value {
    serde_json::json!({
        "active_network": status.active_network,
        "networks": status.networks,
        "topology": status.topology,
        "layout": status.layout,
        "peer_outputs": status.peer_outputs,
    })
}

fn print_topology(status: &Status) -> Result<(), String> {
    for line in topology_lines(status)? {
        println!("{line}");
    }
    Ok(())
}

fn topology_lines(status: &Status) -> Result<Vec<String>, String> {
    let network = status
        .active_network
        .as_deref()
        .ok_or_else(|| "no active network".to_owned())?;
    let name = status
        .networks
        .iter()
        .find(|view| view.id.eq_ignore_ascii_case(network))
        .map(|view| view.name.trim())
        .filter(|name| !name.is_empty());
    let mut lines = Vec::new();
    match name {
        Some(name) => lines.push(format!("network: {name} [{}]", short_id(network))),
        None => lines.push(format!("network: {}", short_id(network))),
    }
    let topology = status
        .topology
        .as_ref()
        .ok_or_else(|| "active network has no topology".to_owned())?;
    lines.push(format!("revision: {}", topology.revision));
    let local = parse_peer_id(&status.local_peer_id);
    if topology.nodes.is_empty() {
        lines.push("nodes: none".to_owned());
    } else {
        lines.push("nodes:".to_owned());
        for node in &topology.nodes {
            let is_local = local == Some(node.peer);
            let marker = if is_local { "*" } else { " " };
            let name = if node.name.trim().is_empty() {
                short_peer(node.peer)
            } else {
                node.name.trim().to_owned()
            };
            let this_device = if is_local { " (this device)" } else { "" };
            let outputs = node_outputs_summary(status, node.peer);
            lines.push(format!(
                "  {marker} {name} [{}] ({}, {}){this_device} outputs: {outputs}",
                short_peer(node.peer),
                node.x,
                node.y
            ));
        }
    }
    if topology.edges.is_empty() {
        lines.push("edges: none".to_owned());
    } else {
        lines.push("edges:".to_owned());
        for edge in &topology.edges {
            lines.push(format!(
                "  {} {:<6} -> {}",
                short_node_label(topology, edge.from),
                edge.side.as_str(),
                short_node_label(topology, edge.to)
            ));
        }
    }
    Ok(lines)
}

fn node_outputs_summary(status: &Status, peer: PeerId) -> String {
    let local = parse_peer_id(&status.local_peer_id);
    let outputs = if local == Some(peer) {
        status
            .layout
            .as_ref()
            .map(|layout| layout.outputs.as_slice())
            .or_else(|| peer_outputs_for(status, peer))
    } else {
        peer_outputs_for(status, peer)
    };
    let Some(outputs) = outputs else {
        return "none".to_owned();
    };
    if outputs.is_empty() {
        return "none".to_owned();
    }
    outputs
        .iter()
        .map(|output| {
            format!(
                "{} ({}x{}@{})",
                output.id,
                output.width,
                output.height,
                output_scale_label(output.scale_milli)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn peer_outputs_for(status: &Status, peer: PeerId) -> Option<&[OutputAnnounce]> {
    let peer_id = hex(&peer.0);
    status
        .peer_outputs
        .iter()
        .find(|view| view.peer_id.eq_ignore_ascii_case(&peer_id))
        .map(|view| view.outputs.as_slice())
}

fn move_topology_node(socket: &Path, name_or_id: &str, x: i32, y: i32, json: bool) -> ExitCode {
    let status = match fetch_status_detailed(socket) {
        Ok(status) => status,
        Err(err) => return err.exit(json),
    };
    let Some(network) = status.active_network.clone() else {
        return fail_for(json, "no active network");
    };
    let local = match parse_peer_id(&status.local_peer_id) {
        Some(peer) => peer,
        None => {
            return fail_for(
                json,
                format!(
                    "daemon reported an invalid local peer id: {}",
                    status.local_peer_id
                ),
            );
        }
    };
    let Some(topology) = status.topology.as_ref() else {
        return fail_for(json, "active network has no topology");
    };
    let base_revision = topology.revision;
    let target = match resolve_node(topology, name_or_id) {
        Ok(node) => node.peer,
        Err(err) => return fail_for(json, err),
    };
    let updated = match plan_topology_move(topology, local, target, x, y) {
        Ok(topology) => topology,
        Err(err) => return fail_for(json, err),
    };
    send_reply(
        socket,
        &Command::SetTopology {
            topology: updated,
            expected_network_id: Some(network),
            expected_revision: Some(base_revision),
        },
        json,
    )
}

fn plan_topology_move(
    topology: &TopologyAnnounce,
    local: PeerId,
    target: PeerId,
    x: i32,
    y: i32,
) -> Result<TopologyAnnounce, String> {
    let mut graph = Topology::from_announcement(topology.clone()).map_err(invalid_topology)?;
    if !graph.contains(local) {
        return Err(format!(
            "local peer {} is not in the active topology",
            hex(&local.0)
        ));
    }
    match graph
        .set_position(local, target, x, y)
        .map_err(|err| layout_error_text(&err))?
    {
        Some(updated) => Ok(updated),
        None => Ok(topology.clone()),
    }
}

fn edit_topology(
    socket: &Path,
    name_or_id: &str,
    side: Option<Side>,
    edit: TopologyEdit,
    hint: Option<LayoutHint>,
    json: bool,
) -> ExitCode {
    let status = match fetch_status_detailed(socket) {
        Ok(status) => status,
        Err(err) => return err.exit(json),
    };
    let Some(network) = status.active_network.clone() else {
        return fail_for(json, "no active network");
    };
    let local = match parse_peer_id(&status.local_peer_id) {
        Some(peer) => peer,
        None => {
            return fail_for(
                json,
                format!(
                    "daemon reported an invalid local peer id: {}",
                    status.local_peer_id
                ),
            );
        }
    };
    let Some(topology) = status.topology.as_ref() else {
        return fail_for(json, "active network has no topology");
    };
    let base_revision = topology.revision;
    let target = match resolve_node(topology, name_or_id) {
        Ok(node) => node.peer,
        Err(err) => return fail_for(json, err),
    };
    if target == local {
        return fail_for(json, "cannot edit a link from the local node to itself");
    }
    let side = match side {
        Some(side) => side,
        None => match edit {
            TopologyEdit::Unlink => match unique_unlink_side(topology, local, target) {
                Ok(side) => side,
                Err(err) => return fail_for(json, err),
            },
            TopologyEdit::Link => return fail_for(json, "--side is required for link"),
        },
    };
    // Validate and build the projected local layout before changing the
    // network topology, so a bad output hint cannot leave a half-applied edit.
    let (topology, hinted) = match plan_topology_edit(&status, local, target, side, edit, hint) {
        Ok(plan) => plan,
        Err(err) => return fail_for(json, err),
    };
    let command = Command::SetTopology {
        topology,
        expected_network_id: Some(network),
        expected_revision: Some(base_revision),
    };
    let Some(layout) = hinted else {
        return send_reply(socket, &command, json);
    };
    if json {
        return match send(socket, &command) {
            Ok(reply) if reply.ok => match send(socket, &Command::Layout { announce: layout }) {
                Ok(layout_reply) if layout_reply.ok => json_or_fail(&serde_json::json!({
                    "ok": true,
                    "topology": reply,
                    "layout": layout_reply,
                })),
                Ok(layout_reply) => fail_json_value(&serde_json::json!({
                    "ok": false,
                    "message": format!(
                        "topology updated, but layout update failed: {}",
                        layout_reply.message
                    ),
                    "topology": reply,
                    "layout": layout_reply,
                })),
                Err(err) => fail_json_value(&serde_json::json!({
                    "ok": false,
                    "message": format!("topology updated, but layout update failed: {err}"),
                    "topology": reply,
                })),
            },
            Ok(reply) => fail_reply_for(&reply, true),
            Err(err) => fail_for(true, format!("set topology failed: {err}")),
        };
    }
    match send(socket, &command) {
        Ok(reply) if reply.ok => {
            print_reply(&reply);
            send_layout(socket, layout)
        }
        Ok(reply) => {
            print_reply(&reply);
            ExitCode::FAILURE
        }
        Err(err) => fail(format!("set topology failed: {err}")),
    }
}

fn plan_topology_edit(
    status: &Status,
    local: PeerId,
    target: PeerId,
    side: Side,
    edit: TopologyEdit,
    hint: Option<LayoutHint>,
) -> Result<(TopologyAnnounce, Option<LayoutAnnounce>), String> {
    let topology = status
        .topology
        .as_ref()
        .ok_or_else(|| "active network has no topology".to_owned())?;
    let hinted = match hint {
        Some(hint) => {
            let Some(layout) = status.layout.as_ref() else {
                return Err(
                    "output hints require a local layout, but the daemon reported none".to_owned(),
                );
            };
            Some(hinted_layout(
                layout,
                &status.peer_outputs,
                target,
                side,
                hint,
            )?)
        }
        None => None,
    };
    let updated = match edit {
        TopologyEdit::Link => {
            let (from_output, to_output) = hint
                .map(|hint| (hint.from_output, hint.to_output))
                .unwrap_or((0, 0));
            link_topology_outputs(topology, local, target, side, from_output, to_output)?
        }
        TopologyEdit::Unlink => unlink_topology(topology, local, target, side)?,
    };
    Ok((updated, hinted))
}

fn send_layout(socket: &Path, announce: LayoutAnnounce) -> ExitCode {
    match send(socket, &Command::Layout { announce }) {
        Ok(reply) if reply.ok => {
            print_reply(&reply);
            ExitCode::SUCCESS
        }
        Ok(reply) => {
            eprintln!(
                "limina: topology updated, but layout update failed: {}",
                reply.message
            );
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("limina: topology updated, but layout update failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn hinted_layout(
    layout: &LayoutAnnounce,
    peer_outputs: &[PeerOutputs],
    target: PeerId,
    side: Side,
    hint: LayoutHint,
) -> Result<LayoutAnnounce, String> {
    if !layout
        .outputs
        .iter()
        .any(|output| output.id == hint.from_output)
    {
        return Err(format!(
            "local output {} is not reported by the daemon; available: {}",
            hint.from_output,
            output_id_list(&layout.outputs)
        ));
    }
    let target_id = hex(&target.0);
    let Some(peer) = peer_outputs.iter().find(|view| view.peer_id == target_id) else {
        return Err(format!(
            "no output geometry reported for peer {target_id}; peers with geometry: {}",
            peer_id_list(peer_outputs)
        ));
    };
    if !peer
        .outputs
        .iter()
        .any(|output| output.id == hint.to_output)
    {
        return Err(format!(
            "peer {target_id} has no output {}; available: {}",
            hint.to_output,
            output_id_list(&peer.outputs)
        ));
    }
    let mut edges: Vec<LayoutEdge> = layout
        .edges
        .iter()
        .filter(|edge| !(edge.from_output == hint.from_output && edge.side == side))
        .cloned()
        .collect();
    edges.push(LayoutEdge {
        from_output: hint.from_output,
        side,
        to_peer: target,
        to_output: hint.to_output,
    });
    Ok(LayoutAnnounce {
        revision: layout.revision,
        outputs: layout.outputs.clone(),
        edges,
    })
}

fn output_id_list(outputs: &[OutputAnnounce]) -> String {
    if outputs.is_empty() {
        return "none".to_owned();
    }
    outputs
        .iter()
        .map(|output| output.id.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn peer_id_list(peer_outputs: &[PeerOutputs]) -> String {
    if peer_outputs.is_empty() {
        return "none".to_owned();
    }
    peer_outputs
        .iter()
        .map(|view| view.peer_id.clone())
        .collect::<Vec<_>>()
        .join(", ")
}

fn resolve_node<'a>(
    topology: &'a TopologyAnnounce,
    needle: &str,
) -> Result<&'a TopologyNode, String> {
    let needle = needle.trim();
    let named: Vec<&TopologyNode> = topology
        .nodes
        .iter()
        .filter(|node| node.name.trim().eq_ignore_ascii_case(needle))
        .collect();
    match named.len() {
        1 => return Ok(named[0]),
        count if count > 1 => {
            return Err(format!(
                "ambiguous peer name {needle:?}; candidates: {}",
                candidate_list(named)
            ));
        }
        _ => {}
    }
    let prefix = needle.to_ascii_lowercase();
    if !prefix.is_empty() && prefix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        let matched: Vec<&TopologyNode> = topology
            .nodes
            .iter()
            .filter(|node| hex(&node.peer.0).starts_with(&prefix))
            .collect();
        match matched.len() {
            1 => return Ok(matched[0]),
            count if count > 1 => {
                return Err(format!(
                    "ambiguous peer id prefix {needle:?}; candidates: {}",
                    candidate_list(matched)
                ));
            }
            _ => {}
        }
    }
    Err(format!(
        "unknown peer {needle:?}; candidates: {}",
        candidate_list(&topology.nodes)
    ))
}

fn unique_unlink_side(
    topology: &TopologyAnnounce,
    local: PeerId,
    target: PeerId,
) -> Result<Side, String> {
    let mut sides: Vec<Side> = Vec::new();
    for edge in &topology.edges {
        if edge.from == local && edge.to == target && !sides.contains(&edge.side) {
            sides.push(edge.side);
        }
    }
    match sides.as_slice() {
        [side] => Ok(*side),
        [] => Err(format!(
            "no link configured between this device and {}",
            node_label(topology, target)
        )),
        _ => Err(format!(
            "multiple links exist between this device and {} on sides {}; specify --side",
            node_label(topology, target),
            sides
                .iter()
                .map(|side| side.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn candidate_list<'a>(nodes: impl IntoIterator<Item = &'a TopologyNode>) -> String {
    let candidates: Vec<String> = nodes
        .into_iter()
        .map(|node| format!("{} ({})", node.name, short_peer(node.peer)))
        .collect();
    if candidates.is_empty() {
        "none".to_owned()
    } else {
        candidates.join(", ")
    }
}

fn invalid_topology(err: LayoutError) -> String {
    format!("invalid topology: {}", layout_error_text(&err))
}

fn layout_error_text(err: &LayoutError) -> String {
    match err {
        LayoutError::StaleRevision => "the topology revision is stale".to_owned(),
        LayoutError::DuplicateOutput(id) => format!("output {id} is listed more than once"),
        LayoutError::UnknownOutput(id) => format!("output {id} is not reported by the daemon"),
        LayoutError::DuplicateEdge { from_output, side } => format!(
            "output {from_output} has more than one link on the {} side",
            side.as_str()
        ),
        LayoutError::RevisionOverflow => "the layout revision overflowed".to_owned(),
        LayoutError::TooManyNodes => "the topology has an invalid node count".to_owned(),
        LayoutError::EmptyNodeName => "the topology has a node with an empty name".to_owned(),
        LayoutError::NodeNameTooLong => "the topology has a node name that is too long".to_owned(),
        LayoutError::DuplicateNode(peer) => {
            format!("the topology lists peer {} more than once", hex(&peer.0))
        }
        LayoutError::UnknownNode(peer) => {
            format!("peer {} is not in the active topology", hex(&peer.0))
        }
        LayoutError::SelfEdge(peer) => {
            format!("the topology links peer {} to itself", hex(&peer.0))
        }
        LayoutError::DuplicateSide(peer, side) => format!(
            "peer {} has more than one link on the {} side",
            hex(&peer.0),
            side.as_str()
        ),
        LayoutError::MissingReciprocal(peer, side) => format!(
            "peer {} has no reciprocal link on the {} side",
            hex(&peer.0),
            side.as_str()
        ),
        LayoutError::DuplicateNeighbour(from, to) => format!(
            "the topology links peer {} to {} more than once",
            hex(&from.0),
            hex(&to.0)
        ),
        LayoutError::TopologyRevisionOverflow => {
            "the topology revision is at its maximum".to_owned()
        }
    }
}

#[cfg(test)]
fn link_topology(
    topology: &TopologyAnnounce,
    local: PeerId,
    target: PeerId,
    side: Side,
) -> Result<TopologyAnnounce, String> {
    link_topology_outputs(topology, local, target, side, 0, 0)
}

fn link_topology_outputs(
    topology: &TopologyAnnounce,
    local: PeerId,
    target: PeerId,
    side: Side,
    from_output: u16,
    to_output: u16,
) -> Result<TopologyAnnounce, String> {
    if local == target {
        return Err("cannot link a node to itself".to_owned());
    }
    let mut graph = Topology::from_announcement(topology.clone()).map_err(invalid_topology)?;
    if !graph.contains(local) {
        return Err(format!(
            "local peer {} is not in the active topology",
            hex(&local.0)
        ));
    }
    if !graph.contains(target) {
        return Err(format!(
            "peer {} is not in the active topology",
            hex(&target.0)
        ));
    }
    graph
        .set_edge_outputs(local, local, from_output, side, target, to_output)
        .map_err(|err| layout_error_text(&err))
}

fn unlink_topology(
    topology: &TopologyAnnounce,
    local: PeerId,
    target: PeerId,
    side: Side,
) -> Result<TopologyAnnounce, String> {
    if local == target {
        return Err("cannot unlink a node from itself".to_owned());
    }
    let mut graph = Topology::from_announcement(topology.clone()).map_err(invalid_topology)?;
    if !graph.contains(target) {
        return Err(format!(
            "peer {} is not in the active topology",
            hex(&target.0)
        ));
    }
    let Some(existing) = graph
        .edges()
        .iter()
        .find(|edge| edge.from == local && edge.side == side && edge.to == target)
        .or_else(|| {
            graph
                .edges()
                .iter()
                .find(|edge| edge.from == local && edge.side == side)
        })
        .copied()
    else {
        return Err(format!(
            "no link configured on the {} side for {}",
            side.as_str(),
            node_label(topology, target)
        ));
    };
    if existing.to != target {
        return Err(format!(
            "the {} side is linked to {}, not {}",
            side.as_str(),
            node_label(topology, existing.to),
            node_label(topology, target)
        ));
    }
    let Some(updated) = graph
        .clear_edge_output(local, local, existing.from_output, side)
        .map_err(|err| layout_error_text(&err))?
    else {
        return Err(format!(
            "no link configured on the {} side for {}",
            side.as_str(),
            node_label(topology, target)
        ));
    };
    Ok(updated)
}

fn node_label(topology: &TopologyAnnounce, peer: PeerId) -> String {
    topology
        .nodes
        .iter()
        .find(|node| node.peer == peer)
        .map(|node| format!("{} ({})", node.name, hex(&peer.0)))
        .unwrap_or_else(|| hex(&peer.0))
}

fn short_node_label(topology: &TopologyAnnounce, peer: PeerId) -> String {
    match topology.nodes.iter().find(|node| node.peer == peer) {
        Some(node) => format!("{} [{}]", node.name, short_peer(peer)),
        None => short_peer(peer),
    }
}

fn short_peer(peer: PeerId) -> String {
    let mut id = hex(&peer.0);
    id.truncate(8);
    id
}

pub(crate) fn edge_command(socket: &Path, side: SideArg, along: u16) -> ExitCode {
    let mut command = side.wire();
    if let Command::Edge { x, y, .. } = &mut command {
        match side {
            SideArg::Left | SideArg::Right => *y = along.min(1000) as i32,
            SideArg::Top | SideArg::Bottom => *x = along.min(1000) as i32,
        }
    }
    send_and_print(socket, &command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::CommandLine;
    use crate::test_support::{
        layout_hint_fixture, parse_cli, peer, topology_edge, topology_graph,
    };
    use limina_proto::TopologyEdge;

    #[test]
    fn parses_topology_commands_and_sides() {
        assert!(matches!(
            parse_cli(&["limina", "topology", "show"]),
            CommandLine::Topology {
                action: TopologyCommand::Show { json: false }
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "topology", "show", "--json"]),
            CommandLine::Topology {
                action: TopologyCommand::Show { json: true }
            }
        ));
        let CommandLine::Topology {
            action:
                TopologyCommand::Link {
                    name_or_id,
                    side,
                    from_output,
                    to_output,
                    json: false,
                },
        } = parse_cli(&[
            "limina",
            "topology",
            "link",
            "desk",
            "--side",
            "right",
            "--from-output",
            "0",
            "--to-output",
            "1",
        ])
        else {
            panic!("topology link");
        };
        assert_eq!(name_or_id, "desk");
        assert_eq!(side, SideArg::Right);
        assert_eq!(from_output, Some(0));
        assert_eq!(to_output, Some(1));
        assert!(matches!(
            parse_cli(&["limina", "topology", "link", "desk", "--side", "left"]),
            CommandLine::Topology {
                action: TopologyCommand::Link {
                    from_output: None,
                    to_output: None,
                    ..
                }
            }
        ));
        let CommandLine::Topology {
            action:
                TopologyCommand::Unlink {
                    name_or_id,
                    side,
                    json,
                },
        } = parse_cli(&["limina", "topology", "unlink", "desk", "--side", "bottom"])
        else {
            panic!("topology unlink");
        };
        assert_eq!(name_or_id, "desk");
        assert_eq!(side, Some(SideArg::Bottom));
        assert!(!json);
        assert!(matches!(
            parse_cli(&["limina", "topology", "unlink", "desk"]),
            CommandLine::Topology {
                action: TopologyCommand::Unlink { side: None, .. }
            }
        ));
        for (text, expected) in [
            ("left", SideArg::Left),
            ("right", SideArg::Right),
            ("top", SideArg::Top),
            ("bottom", SideArg::Bottom),
        ] {
            let command = parse_cli(&["limina", "topology", "link", "desk", "--side", text]);
            let CommandLine::Topology {
                action: TopologyCommand::Link { side, .. },
            } = command
            else {
                panic!("topology link side");
            };
            assert_eq!(side, expected);
        }
    }

    #[test]
    fn topology_lines_mark_local_device_and_list_output_resolutions() {
        let local = peer(1);
        let target = peer(2);
        let mut graph = topology_graph();
        graph.edges = vec![
            topology_edge(local, Side::Right, target, 0, 0),
            topology_edge(target, Side::Left, local, 0, 0),
        ];
        let network_id = "0123456789abcdef0123456789abcdef".to_owned();
        let output = |id, width, height| OutputAnnounce {
            id,
            x: 0,
            y: 0,
            width,
            height,
            scale_milli: 1500,
            seat: "seat0".to_owned(),
        };
        let status = Status {
            local_peer_id: hex(&local.0),
            active_network: Some(network_id.clone()),
            networks: vec![limina_ipc::NetworkView {
                id: network_id,
                name: "Home".to_owned(),
                active: true,
                closed: false,
                membership_epoch: 1,
                members: Vec::new(),
                topology: None,
            }],
            topology: Some(graph),
            layout: Some(LayoutAnnounce {
                revision: 1,
                outputs: vec![output(0, 1920, 1080), output(1, 2560, 1440)],
                edges: Vec::new(),
            }),
            peer_outputs: vec![PeerOutputs {
                peer_id: hex(&target.0),
                revision: 1,
                outputs: vec![output(0, 1280, 720)],
            }],
            ..Status::default()
        };
        let lines = topology_lines(&status).expect("topology lines");
        let text = lines.join("\n");
        assert!(text.contains("network: Home"));
        let local_line = lines
            .iter()
            .find(|line| line.contains("local") && line.contains("(0, 0)"))
            .expect("local node line");
        assert!(local_line.contains('*'));
        assert!(local_line.contains("(this device)"));
        assert!(local_line.contains("0 (1920x1080@150%)"));
        assert!(local_line.contains("1 (2560x1440@150%)"));
        let desk_line = lines
            .iter()
            .find(|line| line.contains("desk") && line.contains("(1920, 0)"))
            .expect("desk node line");
        assert!(!desk_line.contains('*'));
        assert!(desk_line.contains("0 (1280x720@150%)"));
        let tablet_line = lines
            .iter()
            .find(|line| line.contains("tablet"))
            .expect("tablet node line");
        assert!(tablet_line.contains("outputs: none"));

        let no_network = Status {
            active_network: None,
            ..status
        };
        assert!(
            topology_lines(&no_network)
                .expect_err("no active network")
                .contains("no active network")
        );
    }

    #[test]
    fn layout_hint_defaults_missing_outputs_to_zero() {
        assert_eq!(layout_hint(None, None), None);
        assert_eq!(
            layout_hint(Some(2), None),
            Some(LayoutHint {
                from_output: 2,
                to_output: 0,
            })
        );
        assert_eq!(
            layout_hint(None, Some(3)),
            Some(LayoutHint {
                from_output: 0,
                to_output: 3,
            })
        );
        assert_eq!(
            layout_hint(Some(2), Some(3)),
            Some(LayoutHint {
                from_output: 2,
                to_output: 3,
            })
        );
    }

    #[test]
    fn hinted_layout_replaces_the_local_edge_and_preserves_the_rest() {
        let (layout, peer_outputs) = layout_hint_fixture();
        let updated = hinted_layout(
            &layout,
            &peer_outputs,
            peer(2),
            Side::Right,
            LayoutHint {
                from_output: 0,
                to_output: 1,
            },
        )
        .expect("hinted layout");
        assert_eq!(updated.revision, layout.revision);
        assert_eq!(updated.outputs, layout.outputs);
        assert_eq!(
            updated.edges,
            vec![
                LayoutEdge {
                    from_output: 1,
                    side: Side::Left,
                    to_peer: peer(0xab),
                    to_output: 0,
                },
                LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: peer(2),
                    to_output: 1,
                },
            ]
        );
    }

    #[test]
    fn hinted_layout_validates_local_and_remote_outputs() {
        let (layout, peer_outputs) = layout_hint_fixture();
        let err = hinted_layout(
            &layout,
            &peer_outputs,
            peer(2),
            Side::Right,
            LayoutHint {
                from_output: 9,
                to_output: 0,
            },
        )
        .expect_err("missing local output");
        assert!(err.contains("local output 9"));
        assert!(err.contains("0, 1"));

        let err = hinted_layout(
            &layout,
            &[],
            peer(2),
            Side::Right,
            LayoutHint {
                from_output: 0,
                to_output: 0,
            },
        )
        .expect_err("missing peer geometry");
        assert!(err.contains("no output geometry"));
        assert!(err.contains(&hex(&peer(2).0)));

        let err = hinted_layout(
            &layout,
            &peer_outputs,
            peer(2),
            Side::Right,
            LayoutHint {
                from_output: 0,
                to_output: 9,
            },
        )
        .expect_err("missing remote output");
        assert!(err.contains("has no output 9"));
        assert!(err.contains("0, 1"));
    }

    #[test]
    fn unknown_output_hints_are_rejected_before_topology_edits() {
        let (layout, peer_outputs) = layout_hint_fixture();
        // A half-edge would fail canonical topology validation, so an
        // "invalid topology" error would prove the edit was attempted before
        // the output hint gate.
        let mut malformed = topology_graph();
        malformed.edges = vec![topology_edge(peer(1), Side::Right, peer(2), 0, 0)];
        let status = Status {
            topology: Some(malformed),
            layout: Some(layout),
            peer_outputs,
            ..Status::default()
        };
        let err = plan_topology_edit(
            &status,
            peer(1),
            peer(2),
            Side::Right,
            TopologyEdit::Link,
            Some(LayoutHint {
                from_output: 9,
                to_output: 0,
            }),
        )
        .expect_err("unknown local output");
        assert!(err.contains("local output 9"));
        assert!(!err.contains("invalid topology"));

        let err = plan_topology_edit(
            &status,
            peer(1),
            peer(2),
            Side::Right,
            TopologyEdit::Link,
            Some(LayoutHint {
                from_output: 0,
                to_output: 9,
            }),
        )
        .expect_err("unknown remote output");
        assert!(err.contains("has no output 9"));
        assert!(!err.contains("invalid topology"));
    }

    #[test]
    fn move_topology_preserves_nodes_edges_and_alignment() {
        let local = peer(1);
        let target = peer(2);
        let mut graph = topology_graph();
        graph.edges = vec![
            topology_edge(local, Side::Right, target, 0, 0),
            topology_edge(target, Side::Left, local, 0, 0),
        ];
        let updated = plan_topology_move(&graph, local, target, 3200, -450).expect("move");
        assert_eq!(updated.revision, graph.revision + 1);
        assert_eq!(updated.author, local);
        assert_eq!(updated.aligned, graph.aligned);
        assert_eq!(updated.edges, graph.edges);
        assert_eq!(updated.nodes.len(), graph.nodes.len());
        let moved = updated
            .nodes
            .iter()
            .find(|node| node.peer == target)
            .expect("moved node");
        assert_eq!((moved.x, moved.y), (3200, -450));
        for original in &graph.nodes {
            if original.peer != target {
                let now = updated
                    .nodes
                    .iter()
                    .find(|node| node.peer == original.peer)
                    .expect("preserved node");
                assert_eq!(now, original);
            }
        }
        let unchanged = plan_topology_move(&graph, local, target, 1920, 0).expect("no-op move");
        assert_eq!(unchanged, graph);
        let local_moved = plan_topology_move(&graph, local, local, -10, 20).expect("local move");
        assert_eq!(
            local_moved
                .nodes
                .iter()
                .find(|node| node.peer == local)
                .expect("local")
                .x,
            -10
        );
    }

    #[test]
    fn move_topology_reports_unknown_stale_and_invalid_geometry_errors() {
        let local = peer(1);
        let graph = topology_graph();
        let err = plan_topology_move(&graph, local, peer(0xee), 1, 2).expect_err("unknown peer");
        assert!(err.contains("not in the active topology"));
        let stale = layout_error_text(&LayoutError::StaleRevision);
        assert!(stale.contains("stale"));

        let mut malformed = graph.clone();
        malformed.edges = vec![topology_edge(local, Side::Right, peer(2), 0, 0)];
        let err = plan_topology_move(&malformed, local, peer(2), 100, 100).expect_err("bad edges");
        assert!(err.contains("invalid topology"));
        assert!(err.contains("reciprocal"));

        let mut no_local = graph;
        no_local.nodes.retain(|node| node.peer != local);
        let err = plan_topology_move(&no_local, local, peer(2), 100, 100)
            .expect_err("missing local node");
        assert!(err.contains("local peer"));
    }

    #[test]
    fn resolves_exact_names_full_ids_and_short_prefixes() {
        let graph = topology_graph();
        assert_eq!(resolve_node(&graph, "desk").expect("name").peer, peer(2));
        assert_eq!(
            resolve_node(&graph, "DESK")
                .expect("case-insensitive name")
                .peer,
            peer(2)
        );
        assert_eq!(
            resolve_node(&graph, &hex(&peer(0xab).0))
                .expect("full id")
                .peer,
            peer(0xab)
        );
        assert_eq!(
            resolve_node(&graph, "ab").expect("short prefix").peer,
            peer(0xab)
        );
        let upper = hex(&peer(0xab).0)[..4].to_ascii_uppercase();
        assert_eq!(
            resolve_node(&graph, &upper).expect("uppercase prefix").peer,
            peer(0xab)
        );
    }

    #[test]
    fn rejects_ambiguous_names_with_candidates() {
        let mut graph = topology_graph();
        graph.nodes[3].name = "desk".to_owned();
        let err = resolve_node(&graph, "desk").expect_err("ambiguous name");
        assert!(err.contains("ambiguous"));
        assert!(err.contains(&short_peer(peer(2))));
        assert!(err.contains(&short_peer(peer(0xac))));
        assert!(!err.contains(&hex(&peer(2).0)));
    }

    #[test]
    fn rejects_ambiguous_short_ids_with_candidates() {
        let graph = topology_graph();
        let err = resolve_node(&graph, "a").expect_err("ambiguous prefix");
        assert!(err.contains("ambiguous"));
        assert!(err.contains(&short_peer(peer(0xab))));
        assert!(err.contains(&short_peer(peer(0xac))));
    }

    #[test]
    fn rejects_unknown_peers_and_lists_candidates() {
        let graph = topology_graph();
        let err = resolve_node(&graph, "phone").expect_err("unknown name");
        assert!(err.contains("unknown"));
        assert!(err.contains("desk"));
        assert!(err.contains(&short_peer(peer(2))));
        assert!(!err.contains(&hex(&peer(2).0)));
        let err = resolve_node(&graph, "ffff").expect_err("unknown prefix");
        assert!(err.contains("unknown"));
        assert!(err.contains("tablet"));
    }

    #[test]
    fn unlink_side_is_optional_only_when_the_neighbor_link_is_unique() {
        let local = peer(1);
        let target = peer(2);
        let other = peer(0xab);
        let mut graph = topology_graph();
        graph.edges = vec![
            topology_edge(local, Side::Right, target, 0, 0),
            topology_edge(target, Side::Left, local, 0, 0),
            topology_edge(local, Side::Top, other, 0, 0),
            topology_edge(other, Side::Bottom, local, 0, 0),
        ];
        assert_eq!(
            unique_unlink_side(&graph, local, target).expect("unique side"),
            Side::Right
        );
        let err = unique_unlink_side(&graph, local, peer(0xac)).expect_err("no link");
        assert!(err.contains("no link"));
        assert!(err.contains("watch"));

        let mut ambiguous = graph.clone();
        ambiguous
            .edges
            .push(topology_edge(local, Side::Left, target, 0, 0));
        let err = unique_unlink_side(&ambiguous, local, target).expect_err("multiple sides");
        assert!(err.contains("multiple links"));
        assert!(err.contains("--side"));
        assert!(err.contains("right"));
        assert!(err.contains("left"));
    }

    #[test]
    fn link_replaces_conflicting_and_duplicate_edges() {
        let local = peer(1);
        let target = peer(2);
        let other = peer(0xab);
        let other2 = peer(0xac);
        let mut graph = topology_graph();
        graph.edges = vec![
            TopologyEdge {
                from: local,
                side: Side::Left,
                to: other,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: other,
                side: Side::Right,
                to: local,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: target,
                side: Side::Right,
                to: other2,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: other2,
                side: Side::Left,
                to: target,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: local,
                side: Side::Bottom,
                to: target,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: target,
                side: Side::Top,
                to: local,

                from_output: 0,
                to_output: 0,
            },
        ];
        let updated = link_topology(&graph, local, target, Side::Left).expect("link");
        assert_eq!(
            updated.edges,
            vec![
                TopologyEdge {
                    from: local,
                    side: Side::Left,
                    to: target,

                    from_output: 0,
                    to_output: 0,
                },
                TopologyEdge {
                    from: target,
                    side: Side::Right,
                    to: local,

                    from_output: 0,
                    to_output: 0,
                },
            ]
        );
        assert_eq!(updated.author, local);
        assert_eq!(updated.revision, graph.revision + 1);
        assert_eq!(updated.nodes, graph.nodes);
        assert!(updated.aligned);
    }

    #[test]
    fn link_preserves_unrelated_edges() {
        let local = peer(1);
        let target = peer(2);
        let other = peer(0xab);
        let mut graph = topology_graph();
        graph.edges = vec![
            TopologyEdge {
                from: local,
                side: Side::Top,
                to: other,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: other,
                side: Side::Bottom,
                to: local,

                from_output: 0,
                to_output: 0,
            },
        ];
        let updated = link_topology(&graph, local, target, Side::Right).expect("link");
        assert_eq!(updated.edges.len(), 4);
        for edge in [
            TopologyEdge {
                from: local,
                side: Side::Top,
                to: other,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: other,
                side: Side::Bottom,
                to: local,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: local,
                side: Side::Right,
                to: target,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: target,
                side: Side::Left,
                to: local,

                from_output: 0,
                to_output: 0,
            },
        ] {
            assert!(updated.edges.contains(&edge));
        }
        assert_eq!(updated.author, local);
        assert_eq!(updated.revision, graph.revision + 1);
    }

    #[test]
    fn link_rejects_self_edges_and_unknown_nodes() {
        let graph = topology_graph();
        assert!(link_topology(&graph, peer(1), peer(1), Side::Left).is_err());
        assert!(link_topology(&graph, peer(1), peer(3), Side::Left).is_err());
        assert!(link_topology(&graph, peer(3), peer(1), Side::Left).is_err());
    }

    #[test]
    fn link_and_unlink_reject_malformed_topologies() {
        let local = peer(1);
        let target = peer(2);
        let other = peer(0xab);
        let base = topology_graph();

        let mut half_edge = base.clone();
        half_edge.edges = vec![topology_edge(local, Side::Right, target, 0, 0)];
        let err = link_topology_outputs(&half_edge, local, target, Side::Left, 0, 0)
            .expect_err("half-edge");
        assert!(err.contains("invalid topology"));
        assert!(err.contains("reciprocal"));
        assert!(unlink_topology(&half_edge, local, target, Side::Left).is_err());

        let mut duplicate_side = base.clone();
        duplicate_side.edges = vec![
            topology_edge(local, Side::Right, target, 0, 0),
            topology_edge(target, Side::Left, local, 0, 0),
            topology_edge(local, Side::Right, other, 0, 0),
            topology_edge(other, Side::Left, local, 0, 0),
        ];
        let err = link_topology_outputs(&duplicate_side, local, target, Side::Left, 0, 0)
            .expect_err("duplicate side");
        assert!(err.contains("invalid topology"));
        assert!(err.contains("more than one link"));
        assert!(err.contains("right"));

        let mut self_edge = base.clone();
        self_edge.edges = vec![topology_edge(local, Side::Right, local, 0, 0)];
        let err = link_topology_outputs(&self_edge, local, target, Side::Left, 0, 0)
            .expect_err("self edge");
        assert!(err.contains("invalid topology"));
        assert!(err.contains("to itself"));

        let mut duplicate_neighbour = base.clone();
        duplicate_neighbour.edges = vec![
            topology_edge(local, Side::Right, target, 0, 0),
            topology_edge(target, Side::Left, local, 0, 0),
            topology_edge(local, Side::Top, target, 0, 0),
            topology_edge(target, Side::Bottom, local, 0, 0),
        ];
        let err = link_topology_outputs(&duplicate_neighbour, local, target, Side::Left, 0, 0)
            .expect_err("duplicate neighbour");
        assert!(err.contains("invalid topology"));
        assert!(err.contains("more than once"));
        assert!(err.contains(&hex(&local.0)));
        assert!(err.contains(&hex(&target.0)));

        let mut duplicate_output_side = base.clone();
        duplicate_output_side.edges = vec![
            topology_edge(local, Side::Right, target, 2, 7),
            topology_edge(target, Side::Left, local, 7, 2),
            topology_edge(local, Side::Right, other, 2, 0),
            topology_edge(other, Side::Left, local, 0, 2),
        ];
        let err = link_topology_outputs(&duplicate_output_side, local, target, Side::Left, 0, 0)
            .expect_err("duplicate side at output 2");
        assert!(err.contains("invalid topology"));
        assert!(err.contains("more than one link"));
        assert!(err.contains("right"));
    }

    #[test]
    fn unlink_removes_only_the_reciprocal_pair() {
        let local = peer(1);
        let target = peer(2);
        let other = peer(0xab);
        let mut graph = topology_graph();
        graph.edges = vec![
            TopologyEdge {
                from: local,
                side: Side::Right,
                to: target,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: target,
                side: Side::Left,
                to: local,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: local,
                side: Side::Top,
                to: other,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: other,
                side: Side::Bottom,
                to: local,

                from_output: 0,
                to_output: 0,
            },
        ];
        let updated = unlink_topology(&graph, local, target, Side::Right).expect("unlink");
        assert_eq!(
            updated.edges,
            vec![
                TopologyEdge {
                    from: local,
                    side: Side::Top,
                    to: other,

                    from_output: 0,
                    to_output: 0,
                },
                TopologyEdge {
                    from: other,
                    side: Side::Bottom,
                    to: local,

                    from_output: 0,
                    to_output: 0,
                },
            ]
        );
        assert_eq!(updated.author, local);
        assert_eq!(updated.revision, graph.revision + 1);
    }

    #[test]
    fn unlink_rejects_missing_or_mismatched_links() {
        let local = peer(1);
        let target = peer(2);
        let other = peer(0xab);
        let graph = topology_graph();
        let err = unlink_topology(&graph, local, target, Side::Left).expect_err("missing link");
        assert!(err.contains("no link"));
        assert!(err.contains("desk"));
        let mut graph = topology_graph();
        graph.edges = vec![
            TopologyEdge {
                from: local,
                side: Side::Left,
                to: other,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: other,
                side: Side::Right,
                to: local,

                from_output: 0,
                to_output: 0,
            },
        ];
        let err = unlink_topology(&graph, local, target, Side::Left).expect_err("other link");
        assert!(err.contains("linked to"));
        assert!(err.contains("tablet"));
        assert!(err.contains("desk"));
    }

    #[test]
    fn link_uses_requested_outputs_on_both_reciprocal_edges() {
        let graph = topology_graph();
        let local = peer(1);
        let target = peer(2);
        let updated =
            link_topology_outputs(&graph, local, target, Side::Right, 3, 7).expect("link");
        let forward = updated
            .edges
            .iter()
            .find(|edge| edge.from == local && edge.to == target)
            .expect("forward");
        assert_eq!(forward.from_output, 3);
        assert_eq!(forward.to_output, 7);
        let back = updated
            .edges
            .iter()
            .find(|edge| edge.from == target && edge.to == local)
            .expect("back");
        assert_eq!(back.from_output, 7);
        assert_eq!(back.to_output, 3);
        assert_eq!(updated.author, local);
        assert_eq!(updated.revision, graph.revision + 1);
    }

    #[test]
    fn link_and_unlink_preserve_non_primary_output_slots() {
        let local = peer(1);
        let target = peer(2);
        let other = peer(0xab);
        let mut graph = topology_graph();
        graph.edges = vec![
            topology_edge(local, Side::Top, other, 5, 9),
            topology_edge(other, Side::Bottom, local, 9, 5),
        ];
        let linked = link_topology_outputs(&graph, local, target, Side::Right, 3, 7).expect("link");
        let forward = linked
            .edges
            .iter()
            .find(|edge| edge.from == local && edge.to == target)
            .expect("forward");
        assert_eq!(forward.from_output, 3);
        assert_eq!(forward.to_output, 7);
        let back = linked
            .edges
            .iter()
            .find(|edge| edge.from == target && edge.to == local)
            .expect("back");
        assert_eq!(back.from_output, 7);
        assert_eq!(back.to_output, 3);
        assert!(
            linked
                .edges
                .contains(&topology_edge(local, Side::Top, other, 5, 9))
        );
        assert!(
            linked
                .edges
                .contains(&topology_edge(other, Side::Bottom, local, 9, 5))
        );

        let unlinked = unlink_topology(&linked, local, target, Side::Right).expect("unlink");
        assert_eq!(
            unlinked.edges,
            vec![
                topology_edge(local, Side::Top, other, 5, 9),
                topology_edge(other, Side::Bottom, local, 9, 5),
            ]
        );
        assert_eq!(unlinked.author, local);
        assert_eq!(unlinked.revision, linked.revision + 1);
    }
}

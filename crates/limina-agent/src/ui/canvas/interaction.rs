use std::collections::BTreeMap;

use tokio::sync::mpsc::UnboundedSender;

use crate::model::{Action, topology_edit_action};

use super::geometry::{CanvasViewport, DeviceShape, resolve_canvas_overlaps};
use super::state::{CanvasDrag, CanvasPending, CanvasSeen, CanvasUndo, merge_undo_topology};

pub(super) struct DragOutcome {
    pub(super) guide_x: Option<f32>,
    pub(super) guide_y: Option<f32>,
    pub(super) released: bool,
    pub(super) hovered: Option<[u8; 16]>,
}
struct SnapResult {
    position: egui::Pos2,
    guide_x: Option<f32>,
    guide_y: Option<f32>,
}

fn drag_scale(scale: f32) -> f32 {
    scale.max(0.02)
}

fn snap_distance(scale: f32) -> f32 {
    (10.0 / drag_scale(scale)).max(1.0)
}

fn snap_position(
    raw: egui::Pos2,
    peer: limina_proto::PeerId,
    shape: &DeviceShape,
    topology: &limina_layout::Topology,
    positions: &BTreeMap<[u8; 16], egui::Pos2>,
    shapes: &BTreeMap<[u8; 16], DeviceShape>,
    snap: f32,
) -> SnapResult {
    let mut snapped = raw;
    let mut best_dx = snap + 1.0;
    let mut best_dy = snap + 1.0;
    let mut best_x_line = raw.x;
    let mut best_y_line = raw.y;
    for other in topology.nodes() {
        if other.peer == peer {
            continue;
        }
        let (Some(other_pos), Some(other_shape)) =
            (positions.get(&other.peer.0), shapes.get(&other.peer.0))
        else {
            continue;
        };
        for candidate in [other_pos.x, other_pos.x + other_shape.width as f32] {
            for target in [raw.x, raw.x + shape.width as f32] {
                let distance = (candidate - target).abs();
                if distance < best_dx {
                    best_dx = distance;
                    snapped.x = raw.x + candidate - target;
                    best_x_line = candidate;
                }
            }
        }
        let center_x = other_pos.x + other_shape.width as f32 / 2.0 - shape.width as f32 / 2.0;
        let distance = (center_x - raw.x).abs();
        if distance < best_dx {
            best_dx = distance;
            snapped.x = center_x;
            best_x_line = other_pos.x + other_shape.width as f32 / 2.0;
        }
        for candidate in [other_pos.y, other_pos.y + other_shape.height as f32] {
            for target in [raw.y, raw.y + shape.height as f32] {
                let distance = (candidate - target).abs();
                if distance < best_dy {
                    best_dy = distance;
                    snapped.y = raw.y + candidate - target;
                    best_y_line = candidate;
                }
            }
        }
        let center_y = other_pos.y + other_shape.height as f32 / 2.0 - shape.height as f32 / 2.0;
        let distance = (center_y - raw.y).abs();
        if distance < best_dy {
            best_dy = distance;
            snapped.y = center_y;
            best_y_line = other_pos.y + other_shape.height as f32 / 2.0;
        }
    }
    SnapResult {
        position: snapped,
        guide_x: (best_dx <= snap).then_some(best_x_line),
        guide_y: (best_dy <= snap).then_some(best_y_line),
    }
}

pub(super) fn drag_nodes(
    ui: &mut egui::Ui,
    topology: &limina_layout::Topology,
    shapes: &BTreeMap<[u8; 16], DeviceShape>,
    positions: &mut BTreeMap<[u8; 16], egui::Pos2>,
    (idle_viewport, viewport): (&CanvasViewport, &CanvasViewport),
    drag: &mut Option<CanvasDrag>,
    pending: &mut Option<CanvasPending>,
) -> DragOutcome {
    let mut guide_x: Option<f32> = None;
    let mut guide_y: Option<f32> = None;
    let mut released = false;
    let mut hovered = None;
    let names = crate::model::DeviceDirectory::from_topology(topology);

    for node in topology.nodes() {
        let Some(shape) = shapes.get(&node.peer.0) else {
            continue;
        };
        let Some(position) = positions.get(&node.peer.0).copied() else {
            continue;
        };
        let card = viewport.card_rect(position, shape);
        let response = ui.interact(
            card,
            egui::Id::new(("topology-node", node.peer.0)),
            egui::Sense::click_and_drag(),
        );
        response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                true,
                crate::model::peer_hex(node.peer),
            )
        });
        if response.has_focus() {
            ui.painter().rect_stroke(
                card.expand(2.0),
                0.0,
                egui::Stroke::new(2.5_f32, crate::ui::theme::focus_ring()),
                egui::StrokeKind::Inside,
            );
        }
        if response.hovered() {
            hovered = Some(node.peer.0);
        }
        if response.drag_started() && drag.is_none() {
            *pending = None;
            let pointer = response
                .interact_pointer_pos()
                .or_else(|| ui.input(|input| input.pointer.interact_pos()))
                .unwrap_or(card.center());
            *drag = Some(CanvasDrag {
                peer: node.peer.0,
                start: position,
                pointer,
                viewport: idle_viewport.clone(),
            });
        }
        if response.dragged() {
            if let Some(current) = drag.as_mut() {
                if current.peer == node.peer.0 {
                    let pointer = response
                        .interact_pointer_pos()
                        .or_else(|| ui.input(|input| input.pointer.interact_pos()))
                        .unwrap_or(current.pointer);
                    let raw = current.start
                        + (pointer - current.pointer) / drag_scale(current.viewport.scale());
                    let snapped = snap_position(
                        raw,
                        node.peer,
                        shape,
                        topology,
                        positions,
                        shapes,
                        snap_distance(current.viewport.scale()),
                    );
                    positions.insert(node.peer.0, snapped.position);
                    if let Some(x) = snapped.guide_x {
                        guide_x = Some(x);
                    }
                    if let Some(y) = snapped.guide_y {
                        guide_y = Some(y);
                    }
                }
            }
        }
        if response.drag_stopped() && drag.as_ref().is_some_and(|drag| drag.peer == node.peer.0) {
            released = true;
        }
        if response.hovered() {
            let full_name = names.label(&crate::ui::views::layout::peer_hex(node.peer));
            let resolution = format!("{}×{}", shape.width, shape.height);
            let _ = response.on_hover_ui(|ui| {
                ui.label(crate::ui::theme::semibold(
                    full_name,
                    crate::ui::theme::BODY_SIZE,
                ));
                ui.label(crate::ui::theme::secondary(resolution));
            });
        }
    }

    if drag.is_some() && !released && !ui.input(|input| input.pointer.any_down()) {
        // The window can lose the release event (focus change/overlay). Never
        // leave the viewport and drag accumulator frozen forever.
        *drag = None;
    }
    if drag.is_some() && ui.input(|input| input.pointer.any_down()) {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
    } else if hovered.is_some() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }

    DragOutcome {
        guide_x,
        guide_y,
        released,
        hovered,
    }
}

pub(super) struct CanvasRelease<'a> {
    pub(super) nodes: &'a [limina_proto::TopologyNode],
    pub(super) topology: &'a limina_layout::Topology,
    pub(super) network: &'a str,
    pub(super) shapes: &'a BTreeMap<[u8; 16], DeviceShape>,
    pub(super) local: Option<limina_proto::PeerId>,
    pub(super) actions: &'a UnboundedSender<Action>,
}

pub(super) fn commit_positions(
    release: &CanvasRelease<'_>,
    positions: &mut BTreeMap<[u8; 16], egui::Pos2>,
    error: &mut Option<String>,
) -> (CanvasUndo, CanvasSeen, CanvasPending) {
    resolve_canvas_overlaps(positions, release.shapes);
    if let Some(min_x) = positions
        .values()
        .map(|position| position.x)
        .reduce(f32::min)
    {
        if let Some(min_y) = positions
            .values()
            .map(|position| position.y)
            .reduce(f32::min)
        {
            for position in positions.values_mut() {
                position.x -= min_x;
                position.y -= min_y;
            }
        }
    }
    let author = release.local.unwrap_or(release.nodes[0].peer);
    let mut edited = release.topology.clone();
    for node in release.nodes {
        if let Some(position) = positions.get(&node.peer.0) {
            let x = position.x.round() as i32;
            let y = position.y.round() as i32;
            if let Err(err) = edited.set_position(author, node.peer, x, y) {
                *error = Some(crate::ui::views::layout::layout_error_message(&err).to_owned());
            }
            positions.insert(node.peer.0, egui::pos2(x as f32, y as f32));
        }
    }
    let node_outputs: Vec<(limina_proto::PeerId, Vec<limina_proto::OutputAnnounce>)> = release
        .nodes
        .iter()
        .filter_map(|node| {
            let shape = release.shapes.get(&node.peer.0)?;
            let outputs = shape
                .ids
                .iter()
                .zip(shape.outputs.iter())
                .map(|(id, (x, y, width, height))| limina_proto::OutputAnnounce {
                    id: *id,
                    x: *x,
                    y: *y,
                    width: *width,
                    height: *height,
                    scale_milli: 1000,
                    seat: "seat0".to_owned(),
                })
                .collect();
            Some((node.peer, outputs))
        })
        .collect();
    let synced = match edited.sync_edges_from_outputs(author, &node_outputs) {
        Ok(Some(announce)) => announce,
        Ok(None) => edited.announcement(),
        Err(err) => {
            *error = Some(crate::ui::views::layout::layout_error_message(&err).to_owned());
            edited.announcement()
        }
    };
    let nodes: Vec<[u8; 16]> = release.nodes.iter().map(|node| node.peer.0).collect();
    let undo = CanvasUndo {
        topology: merge_undo_topology(&synced, &release.topology.announcement()),
        network: release.network.to_owned(),
        revision: synced.revision,
        nodes: nodes.clone(),
    };
    let pending_edges = synced
        .edges
        .iter()
        .map(|edge| (edge.from, edge.side, edge.to))
        .collect();
    let seen = CanvasSeen {
        network: release.network.to_owned(),
        revision: synced.revision,
        nodes: nodes.clone(),
        topology: synced.clone(),
    };
    let pending = CanvasPending {
        revision: synced.revision,
        positions: positions.clone(),
        edges: pending_edges,
        since: std::time::Instant::now(),
    };
    let _ = release.actions.send(topology_edit_action(
        synced,
        release.network,
        release.topology.revision(),
    ));
    (undo, seen, pending)
}
#[cfg(test)]
mod tests {
    use super::*;
    use limina_proto::{PeerId, Side, TopologyEdge, TopologyNode};
    use tokio::sync::mpsc::UnboundedReceiver;
    use tokio::sync::mpsc::unbounded_channel;

    fn peer(value: u8) -> PeerId {
        PeerId([value; 16])
    }

    fn shape(width: i32, height: i32) -> DeviceShape {
        DeviceShape {
            outputs: vec![(0, 0, width.max(0) as u16, height.max(0) as u16)],
            ids: vec![0],
            width,
            height,
        }
    }

    fn topology_with(peers: &[PeerId]) -> limina_layout::Topology {
        let mut topology = limina_layout::Topology::empty(peers[0], "local");
        for (index, peer) in peers.iter().enumerate().skip(1) {
            topology
                .upsert_node(*peer, format!("peer-{index}"))
                .expect("node");
        }
        topology
    }

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 1e-4,
            "expected {expected}, got {actual}"
        );
    }

    fn canvas_release<'a>(
        nodes: &'a [TopologyNode],
        topology: &'a limina_layout::Topology,
        shapes: &'a BTreeMap<[u8; 16], DeviceShape>,
        network: &'a str,
        local: Option<PeerId>,
        actions: &'a UnboundedSender<Action>,
    ) -> CanvasRelease<'a> {
        CanvasRelease {
            nodes,
            topology,
            network,
            shapes,
            local,
            actions,
        }
    }

    fn expect_topology_action(
        received: &mut UnboundedReceiver<Action>,
    ) -> (limina_proto::TopologyAnnounce, String, u64) {
        match received.try_recv().expect("topology action") {
            Action::SetTopology {
                topology,
                expected_network_id,
                expected_revision,
            } => (topology, expected_network_id, expected_revision),
            _ => panic!("expected a topology edit action"),
        }
    }

    #[test]
    fn drag_scale_and_snap_distance_clamp_degenerate_scales() {
        assert_eq!(drag_scale(-1.0), 0.02);
        assert_eq!(drag_scale(0.0), 0.02);
        assert_eq!(drag_scale(f32::NAN), 0.02);
        assert_eq!(drag_scale(0.25), 0.25);

        assert_close(snap_distance(0.2), 50.0);
        assert_close(snap_distance(0.0), 500.0);
        assert_close(snap_distance(-1.0), 500.0);
        assert_close(snap_distance(f32::NAN), 500.0);
        assert_close(snap_distance(f32::INFINITY), 1.0);
        assert_close(snap_distance(100.0), 1.0);
        assert!(snap_distance(f32::NAN).is_finite());
    }

    #[test]
    fn snap_position_aligns_edges_and_reports_the_guide_line() {
        let dragged = peer(1);
        let other = peer(2);
        let topology = topology_with(&[dragged, other]);
        let shapes = BTreeMap::from([(dragged.0, shape(100, 100)), (other.0, shape(100, 100))]);

        let positions = BTreeMap::from([(other.0, egui::pos2(300.0, 200.0))]);
        let result = snap_position(
            egui::pos2(302.0, 500.0),
            dragged,
            &shapes[&dragged.0],
            &topology,
            &positions,
            &shapes,
            10.0,
        );
        assert_close(result.position.x, 300.0);
        assert_close(result.position.y, 500.0);
        assert_eq!(result.guide_x, Some(300.0));
        assert_eq!(result.guide_y, None);

        let positions = BTreeMap::from([(other.0, egui::pos2(0.0, 200.0))]);
        let result = snap_position(
            egui::pos2(-103.0, 500.0),
            dragged,
            &shapes[&dragged.0],
            &topology,
            &positions,
            &shapes,
            10.0,
        );
        assert_close(result.position.x, -100.0);
        assert_eq!(result.guide_x, Some(0.0));
        assert_eq!(result.guide_y, None);

        let positions = BTreeMap::from([(other.0, egui::pos2(200.0, 0.0))]);
        let result = snap_position(
            egui::pos2(500.0, -103.0),
            dragged,
            &shapes[&dragged.0],
            &topology,
            &positions,
            &shapes,
            10.0,
        );
        assert_close(result.position.x, 500.0);
        assert_close(result.position.y, -100.0);
        assert_eq!(result.guide_x, None);
        assert_eq!(result.guide_y, Some(0.0));
    }

    #[test]
    fn snap_position_centers_against_a_wider_card() {
        let dragged = peer(1);
        let other = peer(2);
        let topology = topology_with(&[dragged, other]);
        let shapes = BTreeMap::from([(dragged.0, shape(60, 60)), (other.0, shape(100, 100))]);
        let positions = BTreeMap::from([(other.0, egui::pos2(300.0, 200.0))]);
        let result = snap_position(
            egui::pos2(322.0, 222.0),
            dragged,
            &shapes[&dragged.0],
            &topology,
            &positions,
            &shapes,
            10.0,
        );
        assert_close(result.position.x, 320.0);
        assert_close(result.position.y, 220.0);
        assert_eq!(result.guide_x, Some(350.0));
        assert_eq!(result.guide_y, Some(250.0));
    }

    #[test]
    fn snap_position_uses_snap_boundary_and_nearest_candidate() {
        let dragged = peer(1);
        let other = peer(2);
        let topology = topology_with(&[dragged, other]);
        let shapes = BTreeMap::from([(dragged.0, shape(100, 100)), (other.0, shape(100, 100))]);
        let positions = BTreeMap::from([(other.0, egui::pos2(300.0, 200.0))]);

        let at_boundary = snap_position(
            egui::pos2(310.0, 500.0),
            dragged,
            &shapes[&dragged.0],
            &topology,
            &positions,
            &shapes,
            10.0,
        );
        assert_close(at_boundary.position.x, 300.0);
        assert_eq!(at_boundary.guide_x, Some(300.0));

        let past_boundary = snap_position(
            egui::pos2(311.0, 500.0),
            dragged,
            &shapes[&dragged.0],
            &topology,
            &positions,
            &shapes,
            10.0,
        );
        assert_close(past_boundary.position.x, 311.0);
        assert_eq!(past_boundary.guide_x, None);

        let third = peer(3);
        let topology = topology_with(&[dragged, other, third]);
        let positions = BTreeMap::from([
            (other.0, egui::pos2(300.0, 200.0)),
            (third.0, egui::pos2(330.0, 200.0)),
        ]);
        let shapes = BTreeMap::from([
            (dragged.0, shape(100, 100)),
            (other.0, shape(100, 100)),
            (third.0, shape(100, 100)),
        ]);
        let nearest = snap_position(
            egui::pos2(326.0, 500.0),
            dragged,
            &shapes[&dragged.0],
            &topology,
            &positions,
            &shapes,
            10.0,
        );
        assert_close(nearest.position.x, 330.0);
        assert_eq!(nearest.guide_x, Some(330.0));
    }

    #[test]
    fn snap_position_skips_missing_neighbors_and_handles_zero_sized_cards() {
        let dragged = peer(1);
        let other = peer(2);
        let absent = peer(3);
        let topology = topology_with(&[dragged, other, absent]);
        let shapes = BTreeMap::from([(dragged.0, shape(0, 0)), (other.0, shape(100, 100))]);
        let positions = BTreeMap::from([(other.0, egui::pos2(100.0, 100.0))]);
        let result = snap_position(
            egui::pos2(101.0, 101.0),
            dragged,
            &shapes[&dragged.0],
            &topology,
            &positions,
            &shapes,
            10.0,
        );
        assert_close(result.position.x, 100.0);
        assert_close(result.position.y, 100.0);
        assert_eq!(result.guide_x, Some(100.0));
        assert_eq!(result.guide_y, Some(100.0));
    }

    #[test]
    fn commit_positions_normalizes_rounds_and_emits_one_revisioned_edit() {
        let local = peer(1);
        let remote = peer(2);
        let mut topology = limina_layout::Topology::empty(local, "local");
        topology.upsert_node(remote, "remote").expect("remote");
        let base_revision = topology.revision();
        let nodes = topology.nodes().to_vec();
        let shapes = BTreeMap::from([
            (
                local.0,
                DeviceShape {
                    outputs: vec![(0, 0, 100, 100)],
                    ids: vec![3],
                    width: 100,
                    height: 100,
                },
            ),
            (
                remote.0,
                DeviceShape {
                    outputs: vec![(0, 0, 200, 150)],
                    ids: vec![7],
                    width: 200,
                    height: 150,
                },
            ),
        ]);
        let mut positions = BTreeMap::from([
            (local.0, egui::pos2(10.4, -20.6)),
            (remote.0, egui::pos2(200.6, 30.4)),
        ]);
        let (actions, mut received) = unbounded_channel();
        let release = canvas_release(&nodes, &topology, &shapes, "net", Some(local), &actions);
        let mut error = None;
        let (undo, seen, pending) = commit_positions(&release, &mut positions, &mut error);
        assert!(error.is_none(), "commit error: {error:?}");

        assert_eq!(positions[&local.0], egui::pos2(0.0, 0.0));
        assert_eq!(positions[&remote.0], egui::pos2(190.0, 51.0));

        let (announce, network, expected_revision) = expect_topology_action(&mut received);
        assert_eq!(network, "net");
        assert_eq!(expected_revision, base_revision);
        assert_eq!(announce.author, local);
        assert_eq!(announce.revision, base_revision + 2);
        let announced_positions: Vec<_> = announce
            .nodes
            .iter()
            .map(|node| (node.peer, node.x, node.y))
            .collect();
        assert_eq!(announced_positions, [(local, 0, 0), (remote, 190, 51)]);
        assert_eq!(
            announce.edges,
            [
                TopologyEdge {
                    from: local,
                    side: Side::Right,
                    to: remote,
                    from_output: 3,
                    to_output: 7,
                },
                TopologyEdge {
                    from: remote,
                    side: Side::Left,
                    to: local,
                    from_output: 7,
                    to_output: 3,
                },
            ]
        );

        assert_eq!(
            pending.edges,
            [(local, Side::Right, remote), (remote, Side::Left, local)]
        );
        assert_eq!(pending.revision, announce.revision);
        assert_eq!(pending.positions, positions);
        assert_eq!(seen.network, "net");
        assert_eq!(seen.revision, announce.revision);
        assert_eq!(seen.topology, announce);
        assert_eq!(undo.network, "net");
        assert_eq!(undo.revision, announce.revision);
        assert_eq!(undo.nodes, [local.0, remote.0]);
        assert_eq!(undo.topology.revision, announce.revision + 1);
        assert!(
            undo.topology
                .nodes
                .iter()
                .all(|node| node.x == 0 && node.y == 0)
        );
        assert!(undo.topology.edges.is_empty());
    }

    #[test]
    fn commit_positions_separates_overlapping_cards_before_commit() {
        let local = peer(1);
        let remote = peer(2);
        let topology = topology_with(&[local, remote]);
        let base_revision = topology.revision();
        let nodes = topology.nodes().to_vec();
        let shapes = BTreeMap::from([(local.0, shape(100, 100)), (remote.0, shape(100, 100))]);
        let mut positions = BTreeMap::from([
            (local.0, egui::pos2(0.0, 0.0)),
            (remote.0, egui::pos2(10.0, 10.0)),
        ]);
        let (actions, mut received) = unbounded_channel();
        let release = canvas_release(&nodes, &topology, &shapes, "net", Some(local), &actions);
        let mut error = None;
        let (_, _, pending) = commit_positions(&release, &mut positions, &mut error);
        assert!(error.is_none(), "commit error: {error:?}");
        assert_eq!(positions[&remote.0], egui::pos2(140.0, 10.0));
        assert_eq!(pending.positions[&remote.0], egui::pos2(140.0, 10.0));

        let (announce, _, expected_revision) = expect_topology_action(&mut received);
        assert_eq!(expected_revision, base_revision);
        let remote_node = announce
            .nodes
            .iter()
            .find(|node| node.peer == remote)
            .expect("remote node");
        assert_eq!((remote_node.x, remote_node.y), (140, 10));
    }

    #[test]
    fn commit_positions_falls_back_to_the_first_node_when_local_is_unknown() {
        let local = peer(1);
        let remote = peer(2);
        let topology = topology_with(&[local, remote]);
        let nodes = topology.nodes().to_vec();
        let shapes = BTreeMap::from([(local.0, shape(100, 100)), (remote.0, shape(100, 100))]);
        let positions = BTreeMap::from([
            (local.0, egui::pos2(0.0, 0.0)),
            (remote.0, egui::pos2(500.0, 0.0)),
        ]);

        let (actions, mut received) = unbounded_channel();
        let mut first_positions = positions.clone();
        let release = canvas_release(&nodes, &topology, &shapes, "net", None, &actions);
        let mut error = None;
        commit_positions(&release, &mut first_positions, &mut error);
        assert!(error.is_none(), "commit error: {error:?}");
        let (announce, _, _) = expect_topology_action(&mut received);
        assert_eq!(announce.author, local);

        let (actions, mut received) = unbounded_channel();
        let mut second_positions = positions;
        let release = canvas_release(&nodes, &topology, &shapes, "net", Some(remote), &actions);
        commit_positions(&release, &mut second_positions, &mut error);
        assert!(error.is_none(), "commit error: {error:?}");
        let (announce, _, _) = expect_topology_action(&mut received);
        assert_eq!(announce.author, remote);
    }
}

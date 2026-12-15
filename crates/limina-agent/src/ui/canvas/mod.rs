mod geometry;
mod interaction;
mod paint;
mod state;

use std::time::Duration;

use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::model::Action;

pub(crate) use geometry::{canvas_shapes, side_aligned_position};

use geometry::canvas_viewport;
use interaction::{CanvasRelease, commit_positions, drag_nodes};
use state::{CanvasState, observe_topology};

pub(crate) fn topology_canvas(
    ui: &mut egui::Ui,
    topology: &limina_layout::Topology,
    network: &str,
    peer_outputs: &[limina_ipc::PeerOutputs],
    local: Option<limina_proto::PeerId>,
    actions: &UnboundedSender<Action>,
    error: &mut Option<String>,
) {
    let nodes = topology.nodes().to_vec();
    if nodes.len() < 2 {
        return;
    }
    let shapes = canvas_shapes(&nodes, peer_outputs);
    let sizes: Vec<(limina_proto::PeerId, i32, i32)> = nodes
        .iter()
        .filter_map(|node| {
            shapes
                .get(&node.peer.0)
                .map(|shape| (node.peer, shape.width, shape.height))
        })
        .collect();

    let state_id = egui::Id::new("limina-layout-canvas-state");
    let mut state: CanvasState = ui.data(|data| data.get_temp(state_id)).unwrap_or_default();
    let mut positions = std::mem::take(&mut state.positions);
    let mut drag = state.drag.take();
    let mut pending = state.pending.take();
    let mut seen = state.seen.take();
    let mut undo_after = observe_topology(&mut seen, state.undo.take(), network, topology);

    if let Some(commit) = pending.as_ref() {
        if topology.revision() >= commit.revision || commit.since.elapsed() > Duration::from_secs(3)
        {
            pending = None;
        } else {
            positions = commit.positions.clone();
        }
    }
    if pending.is_none() {
        if drag.is_some() {
            // Keep the drag accumulator stable while the pointer is down.
        } else if nodes.iter().all(|node| node.x == 0 && node.y == 0) {
            positions.clear();
            let gap = 180;
            let total: i32 = nodes
                .iter()
                .filter_map(|node| shapes.get(&node.peer.0))
                .map(|shape| shape.width)
                .sum::<i32>()
                + gap * (nodes.len().saturating_sub(1) as i32);
            let max_h = nodes
                .iter()
                .filter_map(|node| shapes.get(&node.peer.0))
                .map(|shape| shape.height)
                .max()
                .unwrap_or(1080);
            let mut cursor = -total / 2;
            for node in &nodes {
                let shape = shapes.get(&node.peer.0);
                let width = shape.map(|shape| shape.width).unwrap_or(1920);
                let height = shape.map(|shape| shape.height).unwrap_or(1080);
                positions.insert(
                    node.peer.0,
                    egui::pos2(cursor as f32, ((max_h - height) / 2) as f32),
                );
                cursor += width + gap;
            }
        } else {
            for node in &nodes {
                positions.insert(node.peer.0, egui::pos2(node.x as f32, node.y as f32));
            }
        }
    }

    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), 380.0),
        egui::Sense::hover(),
    );
    let idle_viewport = canvas_viewport(rect, &positions, &shapes);
    let viewport = drag
        .as_ref()
        .map(|drag| drag.viewport.clone())
        .unwrap_or_else(|| idle_viewport.clone());

    let outcome = drag_nodes(
        ui,
        &nodes,
        &shapes,
        &mut positions,
        (&idle_viewport, &viewport),
        &mut drag,
        &mut pending,
    );
    if outcome.released {
        let release = CanvasRelease {
            nodes: &nodes,
            topology,
            network,
            shapes: &shapes,
            sizes: &sizes,
            local,
            actions,
        };
        let (undo, released_seen, released_pending) =
            commit_positions(&release, &mut positions, error);
        undo_after = Some(undo);
        seen = Some(released_seen);
        pending = Some(released_pending);
        drag = None;
    }

    let painter = ui.painter_at(rect);
    paint::paint_background(&painter, rect);
    let active_peer = drag.as_ref().map(|drag| drag.peer);
    let hovered_peer = if active_peer.is_some() {
        None
    } else {
        outcome.hovered
    };
    paint::paint_nodes(
        &painter,
        &nodes,
        topology,
        &shapes,
        &positions,
        &viewport,
        (active_peer, local, hovered_peer),
    );
    let seams = paint::seam_edges(
        topology,
        &nodes,
        &positions,
        drag.as_ref(),
        pending.as_ref(),
        &sizes,
    );
    paint::paint_seams(&painter, &seams, &positions, &shapes, &viewport);
    paint::paint_guides(&painter, rect, &viewport, outcome.guide_x, outcome.guide_y);
    if drag.is_none() && undo_after.is_some() {
        paint::undo_button(ui, rect, &mut undo_after, &mut pending, actions);
    }

    ui.data_mut(|data| {
        data.insert_temp(
            state_id,
            CanvasState {
                positions,
                drag,
                pending,
                undo: undo_after,
                seen,
            },
        );
    });
}

#[cfg(test)]
mod canvas_tests {
    use std::collections::BTreeMap;

    use super::geometry::{DeviceShape, resolve_canvas_overlaps};
    use super::*;

    #[test]
    fn dropdown_alignment_places_target_flush() {
        let from = (100, 200);
        let from_size = (1920, 1080);
        let to_size = (1067, 1707);
        assert_eq!(
            side_aligned_position(from, from_size, to_size, limina_proto::Side::Right),
            (2020, 200 - (1707 - 1080) / 2)
        );
        assert_eq!(
            side_aligned_position(from, from_size, to_size, limina_proto::Side::Left),
            (100 - 1067, 200 - (1707 - 1080) / 2)
        );
        assert_eq!(
            side_aligned_position(from, from_size, to_size, limina_proto::Side::Bottom),
            (100 + (1920 - 1067) / 2, 1280)
        );
        assert_eq!(
            side_aligned_position(from, from_size, to_size, limina_proto::Side::Top),
            (100 + (1920 - 1067) / 2, 200 - 1707)
        );
    }

    #[test]
    fn device_label_origin_stays_inside_safe_top_padding() {
        let card = egui::Rect::from_min_size(egui::pos2(40.0, 80.0), egui::vec2(220.0, 120.0));
        let origin = super::paint::node_label_origin(card);
        assert!(origin.y >= card.top() + 6.0);
        assert!(origin.y < card.bottom());
        assert!(origin.x >= card.left() + 20.0);
        assert!(origin.x < card.right());
    }

    #[test]
    fn overlapping_cards_are_pushed_apart() {
        let a = [1u8; 16];
        let b = [2u8; 16];
        let mut positions =
            BTreeMap::from([(a, egui::pos2(0.0, 0.0)), (b, egui::pos2(50.0, 50.0))]);
        let mut shapes = BTreeMap::new();
        for peer in [a, b] {
            shapes.insert(
                peer,
                DeviceShape {
                    outputs: vec![(0, 0, 100, 100)],
                    width: 100,
                    height: 100,
                },
            );
        }
        resolve_canvas_overlaps(&mut positions, &shapes);
        let pa = positions[&a];
        let pb = positions[&b];
        let overlap_x = (pa.x + 100.0).min(pb.x + 100.0) - pa.x.max(pb.x);
        let overlap_y = (pa.y + 100.0).min(pb.y + 100.0) - pa.y.max(pb.y);
        assert!(overlap_x <= 0.0 || overlap_y <= 0.0);
    }
}

#[cfg(test)]
mod canvas_drag_tests {
    use super::state::observe_topology;
    use super::*;
    use crate::ui::AgentApp;
    use limina_ipc::PeerOutputs;
    use limina_proto::{OutputAnnounce, PeerId};
    use tokio::sync::mpsc::unbounded_channel;

    fn output(id: u16, width: u16, height: u16) -> OutputAnnounce {
        OutputAnnounce {
            id,
            x: 0,
            y: 0,
            width,
            height,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }
    }

    #[test]
    fn dragging_a_card_commits_new_positions_and_edges() {
        let local = PeerId([1; 16]);
        let remote = PeerId([2; 16]);
        let mut topology = limina_layout::Topology::empty(local, "portrait");
        topology.upsert_node(remote, "landscape").expect("remote");
        let peer_outputs = vec![
            PeerOutputs {
                peer_id: "01".repeat(16),
                revision: 1,
                outputs: vec![output(0, 1067, 1707)],
            },
            PeerOutputs {
                peer_id: "02".repeat(16),
                revision: 1,
                outputs: vec![output(0, 1920, 1080)],
            },
        ];
        let (actions, mut received) = unbounded_channel();
        let mut error = None;
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 600.0));
        let mut canvas_height = 0.0;
        let mut run = |events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let top = ui.cursor().top();
                        topology_canvas(
                            ui,
                            &topology,
                            "test",
                            &peer_outputs,
                            Some(local),
                            &actions,
                            &mut error,
                        );
                        canvas_height = ui.cursor().top() - top;
                    });
                },
            )
        };
        run(vec![egui::Event::PointerMoved(egui::pos2(260.0, 150.0))]);
        let hover_output = run(vec![egui::Event::PointerMoved(egui::pos2(260.0, 150.0))]);
        assert_eq!(
            hover_output.platform_output.cursor_icon,
            egui::CursorIcon::Grab,
            "hovering a canvas card should advertise draggability"
        );
        run(vec![egui::Event::PointerButton {
            pos: egui::pos2(260.0, 150.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        }]);
        run(vec![egui::Event::PointerMoved(egui::pos2(340.0, 150.0))]);
        run(vec![egui::Event::PointerMoved(egui::pos2(520.0, 150.0))]);
        run(vec![egui::Event::PointerButton {
            pos: egui::pos2(520.0, 150.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        }]);
        assert!(
            canvas_height >= 380.0,
            "canvas must reserve its 380 px height for the device list, got {canvas_height}"
        );
        assert!(error.is_none(), "canvas error: {error:?}");
        let mut announcements = Vec::new();
        while let Ok(action) = received.try_recv() {
            if let crate::model::Action::SetTopology(announce) = action {
                announcements.push(announce);
            }
        }
        assert!(!announcements.is_empty(), "drag did not commit");
        let announce = announcements.last().unwrap();
        assert_eq!(announce.nodes.len(), 2);
        assert!(
            announce.edges.len() >= 2,
            "rearranged cards did not derive an edge: {:?}",
            announce.edges
        );
    }

    #[test]
    fn daemon_topology_changes_become_undoable() {
        let local = limina_proto::PeerId([1; 16]);
        let other = limina_proto::PeerId([2; 16]);
        let third = limina_proto::PeerId([3; 16]);
        let mut first = limina_layout::Topology::empty(local, "local");
        first.upsert_node(other, "other").expect("other");
        let mut seen = None;
        assert!(observe_topology(&mut seen, None, "home", &first).is_none());

        let before = first.announcement();
        let mut placed = first.clone();
        placed.upsert_node(third, "third").expect("third");
        placed
            .set_edge(local, local, limina_proto::Side::Right, third)
            .expect("placement edge");
        let undo = observe_topology(&mut seen, None, "home", &placed).expect("undo");
        assert_eq!(undo.network, "home");
        assert_eq!(undo.revision, placed.revision());
        assert_eq!(undo.topology.nodes.len(), placed.nodes().len());
        assert!(
            undo.topology
                .nodes
                .iter()
                .any(|node| node.peer == third && node.x == 0 && node.y == 0)
        );
        assert!(undo.topology.edges.is_empty());
        assert_eq!(before.nodes.len(), 2);
        assert_eq!(placed.edges().len(), 2);
        assert!(observe_topology(&mut seen, Some(undo), "office", &placed).is_none());
    }
}

mod geometry;
mod interaction;
mod paint;
mod state;

use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::Action;

pub(crate) use geometry::{canvas_shapes, side_aligned_position};

use geometry::canvas_viewport;
use interaction::{CanvasRelease, commit_positions, drag_nodes};
use state::{CanvasState, observe_topology};

fn toggle_hidden_output_action(
    topology: &limina_layout::Topology,
    local: Option<limina_proto::PeerId>,
    network: &str,
    peer: limina_proto::PeerId,
    output: u16,
    was_hidden: bool,
) -> Result<Option<Action>, limina_layout::LayoutError> {
    let base_revision = topology.revision();
    let Some(node) = topology.nodes().iter().find(|node| node.peer == peer) else {
        return Err(limina_layout::LayoutError::UnknownNode(peer));
    };
    let mut hidden: Vec<u16> = node
        .hidden_outputs
        .iter()
        .copied()
        .filter(|id| *id != output)
        .collect();
    if !was_hidden {
        hidden.push(output);
        hidden.sort_unstable();
        hidden.dedup();
    }
    let mut edited = topology.clone();
    Ok(edited
        .set_hidden_outputs(local.unwrap_or(peer), peer, &hidden)?
        .map(|announce| crate::model::topology_edit_action(announce, network, base_revision)))
}

#[derive(Clone, Copy)]
pub(crate) struct CanvasResetTarget<'a> {
    pub(crate) network: &'a str,
    pub(crate) revision: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct CanvasEpoch<'a> {
    pub(crate) network: &'a str,
    pub(crate) reset_generation: u64,
    pub(crate) reset_target: Option<CanvasResetTarget<'a>>,
}

fn peer_output_inventory(
    nodes: &[limina_proto::TopologyNode],
    peer_outputs: &[limina_ipc::PeerOutputs],
) -> Vec<(limina_proto::PeerId, Vec<limina_proto::OutputAnnounce>)> {
    nodes
        .iter()
        .filter_map(|node| {
            let hex = crate::model::peer_hex(node.peer);
            peer_outputs
                .iter()
                .find(|report| report.peer_id == hex)
                .map(|report| (node.peer, report.outputs.clone()))
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn topology_canvas(
    ui: &mut egui::Ui,
    topology: &limina_layout::Topology,
    network: &str,
    peer_outputs: &[limina_ipc::PeerOutputs],
    local: Option<limina_proto::PeerId>,
    actions: &UnboundedSender<Action>,
    error: &mut Option<String>,
) {
    topology_canvas_with_reset(
        ui,
        topology,
        CanvasEpoch {
            network,
            reset_generation: 0,
            reset_target: None,
        },
        peer_outputs,
        local,
        actions,
        error,
    );
}

pub(crate) fn topology_canvas_with_reset(
    ui: &mut egui::Ui,
    topology: &limina_layout::Topology,
    epoch: CanvasEpoch<'_>,
    peer_outputs: &[limina_ipc::PeerOutputs],
    local: Option<limina_proto::PeerId>,
    actions: &UnboundedSender<Action>,
    error: &mut Option<String>,
) {
    let CanvasEpoch {
        network,
        reset_generation,
        reset_target,
    } = epoch;
    let state_id = egui::Id::new("limina-layout-canvas-state");
    let mut state: CanvasState = ui.data(|data| data.get_temp(state_id)).unwrap_or_default();
    let network_changed = state.network.as_deref() != Some(network);
    let generation_changed = state.reset_generation != reset_generation;
    let reset_applies = match reset_target {
        None => true,
        Some(target) => {
            state.network.as_deref() == Some(target.network)
                && state
                    .base_revision
                    .is_none_or(|base_revision| base_revision == target.revision)
        }
    };
    if network_changed || (generation_changed && reset_applies) {
        let stale_preview =
            state.network.is_some() && (state.pending.is_some() || state.drag.is_some());
        state = CanvasState {
            network: Some(network.to_owned()),
            reset_generation,
            base_revision: Some(topology.revision()),
            ..Default::default()
        };
        if stale_preview && (network_changed || error.is_none()) {
            *error = Some(t(Key::ErrorTopologyChanged).to_owned());
        }
    } else if generation_changed {
        // A stale rejection targets an older base revision; keep a newer local
        // preview while acknowledging the generation so it is not revisited.
        state.reset_generation = reset_generation;
    }
    let nodes = topology.nodes().to_vec();
    if nodes.len() < 2 {
        let stale_preview = state.pending.is_some() || state.drag.is_some() || state.undo.is_some();
        state = CanvasState {
            network: Some(network.to_owned()),
            reset_generation,
            base_revision: Some(topology.revision()),
            ..Default::default()
        };
        if stale_preview && error.is_none() {
            *error = Some(t(Key::ErrorTopologyChanged).to_owned());
        }
        ui.data_mut(|data| data.insert_temp(state_id, state));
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
        topology,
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
    let seams = if drag.is_some() {
        let outputs = peer_output_inventory(&nodes, peer_outputs);
        paint::seam_edges_with_outputs(
            topology,
            &nodes,
            &positions,
            drag.as_ref(),
            pending.as_ref(),
            &sizes,
            &outputs,
        )
    } else {
        paint::seam_edges(topology, &nodes, &positions, None, pending.as_ref(), &sizes)
    };
    paint::paint_seams(&painter, &seams, &positions, &shapes, &viewport);
    paint::paint_guides(&painter, rect, &viewport, outcome.guide_x, outcome.guide_y);
    if drag.is_none()
        && let Some((peer, output, hidden)) =
            paint::paint_eye_controls(ui, &painter, &nodes, &shapes, &positions, &viewport)
    {
        match toggle_hidden_output_action(topology, local, network, peer, output, hidden) {
            Ok(Some(action)) => {
                let _ = actions.send(action);
            }
            Ok(None) => {}
            Err(err) => {
                *error = Some(crate::ui::views::layout::layout_error_message(&err).to_owned());
            }
        }
    }
    if drag.is_none() && undo_after.is_some() {
        paint::undo_button(
            ui,
            rect,
            &mut undo_after,
            &mut pending,
            network,
            topology.revision(),
            actions,
        );
    }

    let base_revision = if pending.is_some() || drag.is_some() {
        state.base_revision.or(Some(topology.revision()))
    } else {
        Some(topology.revision())
    };
    ui.data_mut(|data| {
        data.insert_temp(
            state_id,
            CanvasState {
                network: Some(network.to_owned()),
                reset_generation,
                base_revision,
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
    fn device_resolution_hides_on_short_or_narrow_cards() {
        let resolution = egui::vec2(70.0, 14.0);
        assert!(super::paint::show_card_resolution(
            54.0, 120.0, resolution, 24.0, 36.0
        ));
        assert!(!super::paint::show_card_resolution(
            53.0, 120.0, resolution, 24.0, 36.0
        ));
        assert!(!super::paint::show_card_resolution(
            120.0, 75.0, resolution, 24.0, 36.0
        ));
        assert!(!super::paint::show_card_resolution(
            120.0, 120.0, resolution, 32.0, 33.0
        ));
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
                    ids: vec![0],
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
    use std::collections::BTreeMap;

    use super::state::{CanvasPending, CanvasState, CanvasUndo, observe_topology};
    use super::*;
    use crate::ui::AgentApp;
    use crate::ui::views::layout::peer_hex;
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
    fn multi_device_canvas_text_stays_inside_card_inner_clip_at_minimum_width() {
        let local = PeerId([1; 16]);
        let names = [
            "客厅超长中文工作站名称用于验证省略号",
            "Portrait workstation with a very long descriptive name",
            "书房",
            "会议室显示屏",
        ];
        let mut topology = limina_layout::Topology::empty(local, names[0]);
        let peers = [local, PeerId([2; 16]), PeerId([3; 16]), PeerId([4; 16])];
        for (peer, name) in peers.iter().zip(names).skip(1) {
            topology.upsert_node(*peer, name).expect("remote node");
        }
        topology
            .set_edge(local, local, limina_proto::Side::Right, peers[1])
            .expect("edge");
        let peer_outputs = vec![
            PeerOutputs {
                peer_id: peer_hex(local),
                revision: 1,
                outputs: vec![output(0, 1920, 1080)],
            },
            PeerOutputs {
                peer_id: peer_hex(peers[1]),
                revision: 1,
                outputs: vec![output(0, 1067, 1707)],
            },
            PeerOutputs {
                peer_id: peer_hex(peers[2]),
                revision: 1,
                outputs: vec![output(0, 2560, 1440)],
            },
            PeerOutputs {
                peer_id: peer_hex(peers[3]),
                revision: 1,
                outputs: vec![output(0, 3840, 2160)],
            },
        ];
        let (actions, _received) = unbounded_channel();
        let mut error = None;
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(540.0, 560.0));
        let mut output = None;
        for _ in 0..2 {
            output = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.set_width(500.0);
                        topology_canvas(
                            ui,
                            &topology,
                            "net",
                            &peer_outputs,
                            Some(local),
                            &actions,
                            &mut error,
                        );
                    });
                },
            ));
        }
        assert!(error.is_none(), "canvas error: {error:?}");
        let output = output.expect("canvas frame");
        crate::ui::assert_text_fits_horizontally(&output, "four-device canvas");
        fn collect_texts(shape: &egui::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_texts(shape, texts);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_texts(&clipped.shape, &mut texts);
        }
        assert!(
            texts.iter().any(|text| text.ends_with('…')),
            "long canvas names must be visibly ellipsized, got {texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|text| text == names[0] || text == names[1]),
            "untruncated long names must not be painted even under clipping: {texts:?}"
        );
    }

    #[test]
    fn dragging_a_card_commits_new_positions_and_edges() {
        let local = PeerId([1; 16]);
        let remote = PeerId([2; 16]);
        let mut topology = limina_layout::Topology::empty(local, "portrait");
        topology.upsert_node(remote, "landscape").expect("remote");
        let base_revision = topology.revision();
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
            if let crate::model::Action::SetTopology {
                topology: announce,
                expected_network_id,
                expected_revision,
            } = action
            {
                announcements.push((announce, expected_network_id, expected_revision));
            }
        }
        assert!(!announcements.is_empty(), "drag did not commit");
        let (announce, network, revision) = announcements.last().unwrap();
        assert_eq!(network, "test");
        assert_eq!(*revision, base_revision);
        assert_eq!(announce.nodes.len(), 2);
        assert!(
            announce.edges.len() >= 2,
            "rearranged cards did not derive an edge: {:?}",
            announce.edges
        );
    }

    #[test]
    fn hidden_output_toggle_sends_topology_edits_for_both_directions() {
        let local = PeerId([1; 16]);
        let remote = PeerId([2; 16]);
        let mut topology = limina_layout::Topology::empty(local, "local");
        topology.upsert_node(remote, "remote").expect("remote");
        let base = topology.revision();
        let hide = toggle_hidden_output_action(&topology, Some(local), "home", remote, 2, false)
            .expect("hide plan")
            .expect("hide action");
        let announce = match hide {
            crate::model::Action::SetTopology {
                topology,
                expected_network_id,
                expected_revision,
            } => {
                assert_eq!(expected_network_id, "home");
                assert_eq!(expected_revision, base);
                topology
            }
            _ => panic!("hide action was not a topology edit"),
        };
        assert_eq!(
            announce
                .nodes
                .iter()
                .find(|node| node.peer == remote)
                .expect("remote node")
                .hidden_outputs,
            vec![2]
        );
        let shown = limina_layout::Topology::from_announcement(announce).expect("valid topology");
        let show_base = shown.revision();
        let show = toggle_hidden_output_action(&shown, Some(local), "home", remote, 2, true)
            .expect("show plan")
            .expect("show action");
        match show {
            crate::model::Action::SetTopology {
                topology,
                expected_revision,
                ..
            } => {
                assert_eq!(expected_revision, show_base);
                assert!(
                    topology
                        .nodes
                        .iter()
                        .find(|node| node.peer == remote)
                        .expect("remote node")
                        .hidden_outputs
                        .is_empty()
                );
            }
            _ => panic!("show action was not a topology edit"),
        }
    }

    #[test]
    fn undo_action_uses_current_network_and_base_revision() {
        let local = PeerId([1; 16]);
        let topology = limina_layout::Topology::empty(local, "portrait").announcement();
        let undo = CanvasUndo {
            topology,
            network: "home".to_owned(),
            revision: 4,
            nodes: Vec::new(),
        };
        match paint::undo_action(undo, "home", 7) {
            crate::model::Action::SetTopology {
                expected_network_id,
                expected_revision,
                ..
            } => {
                assert_eq!(expected_network_id, "home");
                assert_eq!(expected_revision, 7);
            }
            _ => panic!("undo action was not a topology edit"),
        }
    }

    #[test]
    fn network_switch_and_rejection_clear_stale_canvas_preview() {
        let local = PeerId([1; 16]);
        let remote = PeerId([2; 16]);
        let mut topology = limina_layout::Topology::empty(local, "local");
        topology.upsert_node(remote, "remote").expect("remote");
        let (actions, _received) = unbounded_channel();
        let mut error = None;
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 600.0));
        let state_id = egui::Id::new("limina-layout-canvas-state");
        let run = |network: &str,
                   reset_generation: u64,
                   reset_target: Option<(&str, u64)>,
                   error: &mut Option<String>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        topology_canvas_with_reset(
                            ui,
                            &topology,
                            CanvasEpoch {
                                network,
                                reset_generation,
                                reset_target: reset_target.map(|(network, revision)| {
                                    CanvasResetTarget { network, revision }
                                }),
                            },
                            &[],
                            Some(local),
                            &actions,
                            error,
                        );
                    });
                },
            )
        };
        run("home", 0, None, &mut error);
        let mut state: CanvasState = ctx
            .data(|data| data.get_temp(state_id))
            .expect("canvas state");
        state.pending = Some(CanvasPending {
            revision: topology.revision().saturating_add(1),
            positions: BTreeMap::new(),
            edges: Vec::new(),
            since: std::time::Instant::now(),
        });
        state.undo = Some(CanvasUndo {
            topology: topology.announcement(),
            network: "home".to_owned(),
            revision: topology.revision(),
            nodes: Vec::new(),
        });
        ctx.data_mut(|data| data.insert_temp(state_id, state));

        error = None;
        run("office", 0, None, &mut error);
        let state: CanvasState = ctx
            .data(|data| data.get_temp(state_id))
            .expect("switched canvas state");
        assert!(state.pending.is_none());
        assert!(state.undo.is_none());
        assert!(state.drag.is_none());
        assert_eq!(state.network.as_deref(), Some("office"));
        assert_eq!(error.as_deref(), Some(t(Key::ErrorTopologyChanged)));

        let mut state = state;
        state.pending = Some(CanvasPending {
            revision: topology.revision().saturating_add(1),
            positions: BTreeMap::new(),
            edges: Vec::new(),
            since: std::time::Instant::now(),
        });
        ctx.data_mut(|data| data.insert_temp(state_id, state));
        error = Some("localized rejection".to_owned());
        run("office", 1, None, &mut error);
        let state: CanvasState = ctx
            .data(|data| data.get_temp(state_id))
            .expect("rejected canvas state");
        assert!(state.pending.is_none());
        assert_eq!(error.as_deref(), Some("localized rejection"));

        let mut state = state;
        state.base_revision = Some(2);
        state.reset_generation = 1;
        state.pending = Some(CanvasPending {
            revision: 3,
            positions: BTreeMap::new(),
            edges: Vec::new(),
            since: std::time::Instant::now(),
        });
        ctx.data_mut(|data| data.insert_temp(state_id, state));
        error = None;
        run("office", 2, Some(("office", 1)), &mut error);
        let state: CanvasState = ctx
            .data(|data| data.get_temp(state_id))
            .expect("newer preview state");
        assert!(
            state.pending.is_some(),
            "a rejection for an older base must not clear a newer preview"
        );
        assert_eq!(state.reset_generation, 2);
        assert!(error.is_none());
        run("office", 3, Some(("office", 2)), &mut error);
        let state: CanvasState = ctx
            .data(|data| data.get_temp(state_id))
            .expect("matching rejection state");
        assert!(state.pending.is_none());
        assert_eq!(error.as_deref(), Some(t(Key::ErrorTopologyChanged)));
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

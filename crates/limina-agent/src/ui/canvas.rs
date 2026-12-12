use std::collections::BTreeMap;
use std::time::Duration;

use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{Action, peer_short};

use super::theme::*;
use super::views::layout::{peer_hex, topology_name};

pub(crate) fn side_aligned_position(
    from: (i32, i32),
    from_size: (i32, i32),
    to_size: (i32, i32),
    side: limina_proto::Side,
) -> (i32, i32) {
    match side {
        limina_proto::Side::Right => (from.0 + from_size.0, from.1 + (from_size.1 - to_size.1) / 2),
        limina_proto::Side::Left => (from.0 - to_size.0, from.1 + (from_size.1 - to_size.1) / 2),
        limina_proto::Side::Bottom => {
            (from.0 + (from_size.0 - to_size.0) / 2, from.1 + from_size.1)
        }
        limina_proto::Side::Top => (from.0 + (from_size.0 - to_size.0) / 2, from.1 - to_size.1),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DeviceShape {
    pub(crate) outputs: Vec<(i32, i32, u16, u16)>,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

#[derive(Clone, Debug)]
pub(crate) struct CanvasViewport {
    min_x: f32,
    min_y: f32,
    scale: f32,
    origin: egui::Pos2,
}

#[derive(Clone, Debug)]
pub(crate) struct CanvasDrag {
    peer: [u8; 16],
    start: egui::Pos2,
    pointer: egui::Pos2,
    viewport: CanvasViewport,
}

#[derive(Clone, Debug)]
pub(crate) struct CanvasUndo {
    topology: limina_proto::TopologyAnnounce,
    network: String,
    revision: u64,
    nodes: Vec<[u8; 16]>,
}

#[derive(Clone, Debug)]
pub(crate) struct CanvasSeen {
    network: String,
    revision: u64,
    nodes: Vec<[u8; 16]>,
    topology: limina_proto::TopologyAnnounce,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CanvasState {
    positions: BTreeMap<[u8; 16], egui::Pos2>,
    drag: Option<CanvasDrag>,
    pending: Option<CanvasPending>,
    undo: Option<CanvasUndo>,
    seen: Option<CanvasSeen>,
}

#[derive(Clone, Debug)]
pub(crate) struct CanvasPending {
    revision: u64,
    positions: BTreeMap<[u8; 16], egui::Pos2>,
    edges: Vec<(
        limina_proto::PeerId,
        limina_proto::Side,
        limina_proto::PeerId,
    )>,
    since: std::time::Instant,
}

pub(crate) fn canvas_shapes(
    nodes: &[limina_proto::TopologyNode],
    peer_outputs: &[limina_ipc::PeerOutputs],
) -> BTreeMap<[u8; 16], DeviceShape> {
    let mut shapes = BTreeMap::new();
    for node in nodes {
        let hex_peer = peer_hex(node.peer);
        let mut outputs: Vec<(i32, i32, u16, u16)> = peer_outputs
            .iter()
            .find(|report| report.peer_id == hex_peer)
            .map(|report| {
                report
                    .outputs
                    .iter()
                    .filter(|output| output.width > 0 && output.height > 0)
                    .map(|output| (output.x, output.y, output.width, output.height))
                    .collect()
            })
            .unwrap_or_default();
        if outputs.is_empty() {
            outputs.push((0, 0, 1920, 1080));
        }
        let min_x = outputs.iter().map(|(x, _, _, _)| *x).min().unwrap_or(0);
        let min_y = outputs.iter().map(|(_, y, _, _)| *y).min().unwrap_or(0);
        for output in &mut outputs {
            output.0 -= min_x;
            output.1 -= min_y;
        }
        let width = outputs
            .iter()
            .map(|(x, _, w, _)| x + i32::from(*w))
            .max()
            .unwrap_or(1920)
            .max(1);
        let height = outputs
            .iter()
            .map(|(_, y, _, h)| y + i32::from(*h))
            .max()
            .unwrap_or(1080)
            .max(1);
        shapes.insert(
            node.peer.0,
            DeviceShape {
                outputs,
                width,
                height,
            },
        );
    }
    shapes
}

pub(crate) fn canvas_viewport(
    rect: egui::Rect,
    positions: &BTreeMap<[u8; 16], egui::Pos2>,
    shapes: &BTreeMap<[u8; 16], DeviceShape>,
) -> CanvasViewport {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for (peer, position) in positions {
        let Some(shape) = shapes.get(peer) else {
            continue;
        };
        min_x = min_x.min(position.x);
        min_y = min_y.min(position.y);
        max_x = max_x.max(position.x + shape.width as f32);
        max_y = max_y.max(position.y + shape.height as f32);
    }
    if !min_x.is_finite() || max_x <= min_x || max_y <= min_y {
        return CanvasViewport {
            min_x: 0.0,
            min_y: 0.0,
            scale: 0.2,
            origin: rect.min + egui::vec2(28.0, 28.0),
        };
    }
    let scale = ((rect.width() - 56.0) / (max_x - min_x).max(1.0))
        .min((rect.height() - 64.0) / (max_y - min_y).max(1.0))
        .clamp(0.02, 0.45);
    let used_w = (max_x - min_x) * scale;
    let used_h = (max_y - min_y) * scale;
    CanvasViewport {
        min_x,
        min_y,
        scale,
        origin: egui::pos2(
            rect.left() + 28.0 + (rect.width() - 56.0 - used_w).max(0.0) / 2.0,
            rect.top() + 28.0 + (rect.height() - 64.0 - used_h).max(0.0) / 2.0,
        ),
    }
}

pub(crate) fn resolve_canvas_overlaps(
    positions: &mut BTreeMap<[u8; 16], egui::Pos2>,
    shapes: &BTreeMap<[u8; 16], DeviceShape>,
) {
    const GAP: f32 = 40.0;
    let peers: Vec<[u8; 16]> = positions.keys().copied().collect();
    for _ in 0..12 {
        let mut moved = false;
        for (index, a) in peers.iter().enumerate() {
            for b in peers.iter().skip(index + 1) {
                let (Some(pa), Some(pb), Some(sa), Some(sb)) = (
                    positions.get(a),
                    positions.get(b),
                    shapes.get(a),
                    shapes.get(b),
                ) else {
                    continue;
                };
                let overlap_x =
                    (pa.x + sa.width as f32).min(pb.x + sb.width as f32) - pa.x.max(pb.x);
                let overlap_y =
                    (pa.y + sa.height as f32).min(pb.y + sb.height as f32) - pa.y.max(pb.y);
                if overlap_x <= 0.0 || overlap_y <= 0.0 {
                    continue;
                }
                moved = true;
                let a_x = pa.x;
                let a_y = pa.y;
                if let Some(pb) = positions.get_mut(b) {
                    if overlap_x <= overlap_y {
                        if pb.x >= a_x {
                            pb.x += overlap_x + GAP;
                        } else {
                            pb.x -= overlap_x + GAP;
                        }
                    } else if pb.y >= a_y {
                        pb.y += overlap_y + GAP;
                    } else {
                        pb.y -= overlap_y + GAP;
                    }
                }
            }
        }
        if !moved {
            break;
        }
    }
}

fn dashed_rect(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let points = [
        (rect.left_top(), rect.right_top()),
        (rect.right_top(), rect.right_bottom()),
        (rect.right_bottom(), rect.left_bottom()),
        (rect.left_bottom(), rect.left_top()),
    ];
    for (start, end) in points {
        painter.add(egui::Shape::dashed_line(
            &[start, end],
            egui::Stroke::new(1.0_f32, color),
            5.0,
            4.0,
        ));
    }
}

fn merge_undo_topology(
    current: &limina_proto::TopologyAnnounce,
    previous: &limina_proto::TopologyAnnounce,
) -> limina_proto::TopologyAnnounce {
    let current_peers: std::collections::HashSet<limina_proto::PeerId> =
        current.nodes.iter().map(|node| node.peer).collect();
    let previous_positions: std::collections::HashMap<limina_proto::PeerId, (i32, i32)> = previous
        .nodes
        .iter()
        .map(|node| (node.peer, (node.x, node.y)))
        .collect();
    let mut nodes = current.nodes.clone();
    for node in &mut nodes {
        let (x, y) = previous_positions
            .get(&node.peer)
            .copied()
            .unwrap_or((0, 0));
        node.x = x;
        node.y = y;
    }
    let edges = previous
        .edges
        .iter()
        .filter(|edge| current_peers.contains(&edge.from) && current_peers.contains(&edge.to))
        .cloned()
        .collect();
    limina_proto::TopologyAnnounce {
        revision: current.revision.saturating_add(1),
        author: current.author,
        nodes,
        edges,
        aligned: previous.aligned,
    }
}

fn observe_topology(
    seen: &mut Option<CanvasSeen>,
    undo: Option<CanvasUndo>,
    network: &str,
    topology: &limina_layout::Topology,
) -> Option<CanvasUndo> {
    let nodes: Vec<[u8; 16]> = topology.nodes().iter().map(|node| node.peer.0).collect();
    let mut undo = undo.filter(|undo| {
        undo.network == network && undo.revision == topology.revision() && undo.nodes == nodes
    });
    if let Some(previous) = seen.as_ref().filter(|seen| seen.network == network) {
        if previous.revision != topology.revision() || previous.nodes != nodes {
            undo = Some(CanvasUndo {
                topology: merge_undo_topology(&topology.announcement(), &previous.topology),
                network: network.to_owned(),
                revision: topology.revision(),
                nodes: nodes.clone(),
            });
        }
    } else {
        undo = None;
    }
    *seen = Some(CanvasSeen {
        network: network.to_owned(),
        revision: topology.revision(),
        nodes,
        topology: topology.announcement(),
    });
    undo
}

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
    let current_nodes: Vec<[u8; 16]> = nodes.iter().map(|node| node.peer.0).collect();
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
    let mut guide_x: Option<f32> = None;
    let mut guide_y: Option<f32> = None;
    let mut released = false;

    for node in &nodes {
        let Some(shape) = shapes.get(&node.peer.0) else {
            continue;
        };
        let Some(position) = positions.get(&node.peer.0).copied() else {
            continue;
        };
        let card = egui::Rect::from_min_size(
            viewport.origin
                + egui::vec2(
                    (position.x - viewport.min_x) * viewport.scale,
                    (position.y - viewport.min_y) * viewport.scale,
                ),
            egui::vec2(
                shape.width as f32 * viewport.scale,
                shape.height as f32 * viewport.scale,
            ),
        );
        let response = ui.interact(
            card,
            egui::Id::new(("topology-node", node.peer.0)),
            egui::Sense::drag(),
        );
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        }
        if response.drag_started() && drag.is_none() {
            pending = None;
            let pointer = response
                .interact_pointer_pos()
                .or_else(|| ui.input(|input| input.pointer.interact_pos()))
                .unwrap_or(card.center());
            drag = Some(CanvasDrag {
                peer: node.peer.0,
                start: position,
                pointer,
                viewport: idle_viewport.clone(),
            });
        }
        if response.dragged() {
            if let Some(current) = drag.as_mut() {
                if current.peer == node.peer.0 {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                    let pointer = response
                        .interact_pointer_pos()
                        .or_else(|| ui.input(|input| input.pointer.interact_pos()))
                        .unwrap_or(current.pointer);
                    let raw = current.start
                        + (pointer - current.pointer) / current.viewport.scale.max(0.02);
                    let snap = (10.0 / current.viewport.scale.max(0.02)).max(1.0);
                    let mut snapped = raw;
                    let mut best_dx = snap + 1.0;
                    let mut best_dy = snap + 1.0;
                    let mut best_x_line = raw.x;
                    let mut best_y_line = raw.y;
                    for other in &nodes {
                        if other.peer == node.peer {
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
                        let center_x =
                            other_pos.x + other_shape.width as f32 / 2.0 - shape.width as f32 / 2.0;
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
                        let center_y = other_pos.y + other_shape.height as f32 / 2.0
                            - shape.height as f32 / 2.0;
                        let distance = (center_y - raw.y).abs();
                        if distance < best_dy {
                            best_dy = distance;
                            snapped.y = center_y;
                            best_y_line = other_pos.y + other_shape.height as f32 / 2.0;
                        }
                    }
                    positions.insert(node.peer.0, snapped);
                    if best_dx <= snap {
                        guide_x = Some(best_x_line);
                    }
                    if best_dy <= snap {
                        guide_y = Some(best_y_line);
                    }
                }
            }
        }
        if response.drag_stopped() && drag.as_ref().is_some_and(|drag| drag.peer == node.peer.0) {
            released = true;
        }
    }

    if drag.is_some() && !released && !ui.input(|input| input.pointer.any_down()) {
        // The window can lose the release event (focus change/overlay). Never
        // leave the viewport and drag accumulator frozen forever.
        drag = None;
    }
    if released {
        resolve_canvas_overlaps(&mut positions, &shapes);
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
        let author = local.unwrap_or(nodes[0].peer);
        let mut edited = topology.clone();
        for node in &nodes {
            if let Some(position) = positions.get(&node.peer.0) {
                let x = position.x.round() as i32;
                let y = position.y.round() as i32;
                if let Err(err) = edited.set_position(author, node.peer, x, y) {
                    *error = Some(err.to_string());
                }
                positions.insert(node.peer.0, egui::pos2(x as f32, y as f32));
            }
        }
        let synced = match edited.sync_edges_from_positions(author, &sizes) {
            Ok(Some(announce)) => announce,
            Ok(None) => edited.announcement(),
            Err(err) => {
                *error = Some(err.to_string());
                edited.announcement()
            }
        };
        undo_after = Some(CanvasUndo {
            topology: merge_undo_topology(&synced, &topology.announcement()),
            network: network.to_owned(),
            revision: synced.revision,
            nodes: current_nodes.clone(),
        });
        let pending_edges = synced
            .edges
            .iter()
            .map(|edge| (edge.from, edge.side, edge.to))
            .collect();
        seen = Some(CanvasSeen {
            network: network.to_owned(),
            revision: synced.revision,
            nodes: current_nodes.clone(),
            topology: synced.clone(),
        });
        pending = Some(CanvasPending {
            revision: synced.revision,
            positions: positions.clone(),
            edges: pending_edges,
            since: std::time::Instant::now(),
        });
        let _ = actions.send(Action::SetTopology(synced));
        drag = None;
    }

    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, egui::Color32::from_rgb(248, 245, 246));
    painter.rect_stroke(
        rect,
        0.0,
        egui::Stroke::new(1.0_f32, INK),
        egui::StrokeKind::Inside,
    );

    let active_peer = drag.as_ref().map(|drag| drag.peer);
    let mut order: Vec<usize> = (0..nodes.len()).collect();
    order.sort_by_key(|index| active_peer == Some(nodes[*index].peer.0));
    for index in order {
        let node = &nodes[index];
        let Some(shape) = shapes.get(&node.peer.0) else {
            continue;
        };
        let Some(position) = positions.get(&node.peer.0).copied() else {
            continue;
        };
        let card = egui::Rect::from_min_size(
            viewport.origin
                + egui::vec2(
                    (position.x - viewport.min_x) * viewport.scale,
                    (position.y - viewport.min_y) * viewport.scale,
                ),
            egui::vec2(
                shape.width as f32 * viewport.scale,
                shape.height as f32 * viewport.scale,
            ),
        );
        let active = local == Some(node.peer);
        let dimmed = matches!(
            node.presence,
            limina_proto::NodePresence::Away | limina_proto::NodePresence::Unreachable
        );
        let bezel = if dimmed {
            egui::Color32::from_rgb(118, 116, 120)
        } else {
            egui::Color32::from_rgb(42, 41, 45)
        };
        painter.rect_filled(card, 2.0, bezel);
        let placed = topology
            .edges()
            .iter()
            .any(|edge| edge.from == node.peer || edge.to == node.peer);
        if !placed {
            dashed_rect(&painter, card.shrink(3.0), MUTED);
        }
        for (ox, oy, ow, oh) in &shape.outputs {
            let output_rect = egui::Rect::from_min_size(
                card.min + egui::vec2(*ox as f32 * viewport.scale, *oy as f32 * viewport.scale),
                egui::vec2(
                    f32::from(*ow) * viewport.scale,
                    f32::from(*oh) * viewport.scale,
                ),
            )
            .shrink(4.0_f32.min(card.width() / 5.0).min(card.height() / 5.0));
            painter.rect_filled(
                output_rect,
                1.0,
                if dimmed {
                    egui::Color32::from_rgb(222, 220, 222)
                } else if active {
                    egui::Color32::from_rgb(255, 247, 249)
                } else {
                    egui::Color32::from_rgb(250, 249, 249)
                },
            );
            painter.rect_stroke(
                output_rect,
                1.0,
                egui::Stroke::new(1.0_f32, if active && !dimmed { ACCENT } else { MUTED }),
                egui::StrokeKind::Inside,
            );
        }
        painter.rect_stroke(
            card,
            2.0,
            egui::Stroke::new(
                if active { 2.0_f32 } else { 1.2_f32 },
                if active && !dimmed {
                    ACCENT
                } else if dimmed {
                    MUTED
                } else {
                    INK
                },
            ),
            egui::StrokeKind::Inside,
        );
        painter.text(
            card.left_top() + egui::vec2(4.0, -17.0),
            egui::Align2::LEFT_TOP,
            topology_name(topology, node.peer),
            egui::FontId::new(14.0, semibold_family()),
            if dimmed { MUTED } else { INK },
        );
        painter.text(
            card.left_bottom() + egui::vec2(5.0, -13.0),
            egui::Align2::LEFT_TOP,
            format!("{}×{}", shape.width, shape.height),
            egui::FontId::new(11.5, egui::FontFamily::Monospace),
            MUTED,
        );
        if card.height() > 52.0 {
            painter.text(
                card.left_top() + egui::vec2(6.0, 6.0),
                egui::Align2::LEFT_TOP,
                if active {
                    t(Key::CommonThisNode).to_owned()
                } else {
                    peer_short(Some(&peer_hex(node.peer)))
                },
                egui::FontId::new(11.5, semibold_family()),
                MUTED,
            );
        }
    }

    let seams: Vec<(
        limina_proto::PeerId,
        limina_proto::Side,
        limina_proto::PeerId,
    )> = if let Some(drag) = drag.as_ref() {
        let mut preview = topology.clone();
        for node in &nodes {
            if let Some(position) = positions.get(&node.peer.0) {
                let _ = preview.set_position(
                    limina_proto::PeerId(drag.peer),
                    node.peer,
                    position.x.round() as i32,
                    position.y.round() as i32,
                );
            }
        }
        match preview.sync_edges_from_positions(limina_proto::PeerId(drag.peer), &sizes) {
            Ok(Some(announce)) => announce
                .edges
                .iter()
                .map(|edge| (edge.from, edge.side, edge.to))
                .collect(),
            Ok(None) => preview
                .edges()
                .iter()
                .map(|edge| (edge.from, edge.side, edge.to))
                .collect(),
            Err(_) => Vec::new(),
        }
    } else {
        pending
            .as_ref()
            .map(|pending| pending.edges.clone())
            .unwrap_or_else(|| {
                topology
                    .edges()
                    .iter()
                    .map(|edge| (edge.from, edge.side, edge.to))
                    .collect()
            })
    };
    for (from, side, to) in seams {
        let (Some(from_pos), Some(from_shape), Some(to_pos), Some(to_shape)) = (
            positions.get(&from.0),
            shapes.get(&from.0),
            positions.get(&to.0),
            shapes.get(&to.0),
        ) else {
            continue;
        };
        let (start, end) = match side {
            limina_proto::Side::Right | limina_proto::Side::Left => {
                let top = from_pos.y.max(to_pos.y);
                let bottom =
                    (from_pos.y + from_shape.height as f32).min(to_pos.y + to_shape.height as f32);
                let x = if side == limina_proto::Side::Right {
                    from_pos.x + from_shape.width as f32
                } else {
                    from_pos.x
                };
                (egui::pos2(x, top), egui::pos2(x, bottom))
            }
            limina_proto::Side::Top | limina_proto::Side::Bottom => {
                let left = from_pos.x.max(to_pos.x);
                let right =
                    (from_pos.x + from_shape.width as f32).min(to_pos.x + to_shape.width as f32);
                let y = if side == limina_proto::Side::Bottom {
                    from_pos.y + from_shape.height as f32
                } else {
                    from_pos.y
                };
                (egui::pos2(left, y), egui::pos2(right, y))
            }
        };
        if end.x <= start.x && end.y <= start.y {
            continue;
        }
        let screen = |point: egui::Pos2| {
            viewport.origin
                + egui::vec2(
                    (point.x - viewport.min_x) * viewport.scale,
                    (point.y - viewport.min_y) * viewport.scale,
                )
        };
        painter.line_segment(
            [screen(start), screen(end)],
            egui::Stroke::new(2.0_f32, ACCENT),
        );
    }

    if let Some(x) = guide_x {
        let line_x = viewport.origin.x + (x - viewport.min_x) * viewport.scale;
        painter.line_segment(
            [
                egui::pos2(line_x, rect.top() + 4.0),
                egui::pos2(line_x, rect.bottom() - 4.0),
            ],
            egui::Stroke::new(1.0_f32, ACCENT),
        );
    }
    if let Some(y) = guide_y {
        let line_y = viewport.origin.y + (y - viewport.min_y) * viewport.scale;
        painter.line_segment(
            [
                egui::pos2(rect.left() + 4.0, line_y),
                egui::pos2(rect.right() - 4.0, line_y),
            ],
            egui::Stroke::new(1.0_f32, ACCENT),
        );
    }

    if drag.is_none() && undo_after.is_some() {
        let button_rect = egui::Rect::from_min_size(
            egui::pos2(rect.right() - 92.0, rect.top() + 8.0),
            egui::vec2(84.0, 24.0),
        );
        // Paint the button in a child UI so it does not move the parent
        // cursor back to the top of the canvas. `Ui::put` allocates in the
        // parent layout; after the canvas that would place the device list
        // over the graph.
        let mut undo_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("canvas-undo")
                .max_rect(button_rect)
                .layout(egui::Layout::centered_and_justified(
                    egui::Direction::TopDown,
                )),
        );
        if undo_ui.add(egui::Button::new(t(Key::CommonUndo))).clicked() {
            if let Some(previous) = undo_after.take() {
                let _ = actions.send(Action::SetTopology(previous.topology));
            }
            pending = None;
        }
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
            let _ = ctx.run(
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
            );
        };
        run(vec![egui::Event::PointerMoved(egui::pos2(260.0, 150.0))]);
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

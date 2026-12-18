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
                        + (pointer - current.pointer) / current.viewport.scale().max(0.02);
                    let snap = (10.0 / current.viewport.scale().max(0.02)).max(1.0);
                    let mut snapped = raw;
                    let mut best_dx = snap + 1.0;
                    let mut best_dy = snap + 1.0;
                    let mut best_x_line = raw.x;
                    let mut best_y_line = raw.y;
                    for other in topology.nodes() {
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
    pub(super) sizes: &'a [(limina_proto::PeerId, i32, i32)],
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

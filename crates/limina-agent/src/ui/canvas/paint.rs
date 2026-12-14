use std::collections::BTreeMap;

use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{Action, peer_short};

use super::super::theme::*;
use super::super::views::layout::{peer_hex, topology_name};
use super::geometry::{CanvasViewport, DeviceShape};
use super::state::{CanvasDrag, CanvasPending, CanvasUndo};

pub(super) fn paint_background(painter: &egui::Painter, rect: egui::Rect) {
    painter.rect_filled(rect, 0.0, egui::Color32::from_rgb(248, 245, 246));
    painter.rect_stroke(
        rect,
        0.0,
        egui::Stroke::new(1.0_f32, INK),
        egui::StrokeKind::Inside,
    );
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

pub(super) fn paint_nodes(
    painter: &egui::Painter,
    nodes: &[limina_proto::TopologyNode],
    topology: &limina_layout::Topology,
    shapes: &BTreeMap<[u8; 16], DeviceShape>,
    positions: &BTreeMap<[u8; 16], egui::Pos2>,
    viewport: &CanvasViewport,
    (active_peer, local): (Option<[u8; 16]>, Option<limina_proto::PeerId>),
) {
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
        let card = viewport.card_rect(position, shape);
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
            dashed_rect(painter, card.shrink(3.0), MUTED);
        }
        for (ox, oy, ow, oh) in &shape.outputs {
            let output_rect = egui::Rect::from_min_size(
                card.min + egui::vec2(*ox as f32 * viewport.scale(), *oy as f32 * viewport.scale()),
                egui::vec2(
                    f32::from(*ow) * viewport.scale(),
                    f32::from(*oh) * viewport.scale(),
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
}

pub(super) fn seam_edges(
    topology: &limina_layout::Topology,
    nodes: &[limina_proto::TopologyNode],
    positions: &BTreeMap<[u8; 16], egui::Pos2>,
    drag: Option<&CanvasDrag>,
    pending: Option<&CanvasPending>,
    sizes: &[(limina_proto::PeerId, i32, i32)],
) -> Vec<(
    limina_proto::PeerId,
    limina_proto::Side,
    limina_proto::PeerId,
)> {
    if let Some(drag) = drag {
        let mut preview = topology.clone();
        for node in nodes {
            if let Some(position) = positions.get(&node.peer.0) {
                let _ = preview.set_position(
                    limina_proto::PeerId(drag.peer),
                    node.peer,
                    position.x.round() as i32,
                    position.y.round() as i32,
                );
            }
        }
        match preview.sync_edges_from_positions(limina_proto::PeerId(drag.peer), sizes) {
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
            .map(|pending| pending.edges.clone())
            .unwrap_or_else(|| {
                topology
                    .edges()
                    .iter()
                    .map(|edge| (edge.from, edge.side, edge.to))
                    .collect()
            })
    }
}

pub(super) fn paint_seams(
    painter: &egui::Painter,
    seams: &[(
        limina_proto::PeerId,
        limina_proto::Side,
        limina_proto::PeerId,
    )],
    positions: &BTreeMap<[u8; 16], egui::Pos2>,
    shapes: &BTreeMap<[u8; 16], DeviceShape>,
    viewport: &CanvasViewport,
) {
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
                let x = if side == &limina_proto::Side::Right {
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
                let y = if side == &limina_proto::Side::Bottom {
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
        painter.line_segment(
            [viewport.screen(start), viewport.screen(end)],
            egui::Stroke::new(2.0_f32, ACCENT),
        );
    }
}

pub(super) fn paint_guides(
    painter: &egui::Painter,
    rect: egui::Rect,
    viewport: &CanvasViewport,
    guide_x: Option<f32>,
    guide_y: Option<f32>,
) {
    if let Some(x) = guide_x {
        let line_x = viewport.screen_x(x);
        painter.line_segment(
            [
                egui::pos2(line_x, rect.top() + 4.0),
                egui::pos2(line_x, rect.bottom() - 4.0),
            ],
            egui::Stroke::new(1.0_f32, ACCENT),
        );
    }
    if let Some(y) = guide_y {
        let line_y = viewport.screen_y(y);
        painter.line_segment(
            [
                egui::pos2(rect.left() + 4.0, line_y),
                egui::pos2(rect.right() - 4.0, line_y),
            ],
            egui::Stroke::new(1.0_f32, ACCENT),
        );
    }
}

pub(super) fn undo_button(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    undo: &mut Option<CanvasUndo>,
    pending: &mut Option<CanvasPending>,
    actions: &UnboundedSender<Action>,
) {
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
        if let Some(previous) = undo.take() {
            let _ = actions.send(Action::SetTopology(previous.topology));
        }
        *pending = None;
    }
}

use std::collections::BTreeMap;

use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{Action, topology_edit_action};

use super::super::theme::*;
use super::super::views::layout::topology_name;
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

pub(super) const NODE_LABEL_TOP_PADDING: f32 = 8.0;
pub(super) const NODE_LABEL_LEFT_PADDING: f32 = 24.0;

pub(super) fn node_label_origin(card: egui::Rect) -> egui::Pos2 {
    egui::pos2(
        card.left() + NODE_LABEL_LEFT_PADDING,
        card.top() + NODE_LABEL_TOP_PADDING,
    )
}

fn paint_grip_dots(painter: &egui::Painter, card: egui::Rect, color: egui::Color32) {
    let start = card.left_top() + egui::vec2(9.0, 10.0);
    for row in 0..3 {
        for column in 0..2 {
            painter.circle_filled(
                start + egui::vec2(column as f32 * 4.0, row as f32 * 4.0),
                1.2,
                color,
            );
        }
    }
}

pub(super) fn paint_nodes(
    painter: &egui::Painter,
    nodes: &[limina_proto::TopologyNode],
    topology: &limina_layout::Topology,
    shapes: &BTreeMap<[u8; 16], DeviceShape>,
    positions: &BTreeMap<[u8; 16], egui::Pos2>,
    viewport: &CanvasViewport,
    (active_peer, local, hovered_peer): (
        Option<[u8; 16]>,
        Option<limina_proto::PeerId>,
        Option<[u8; 16]>,
    ),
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
        let dragging = active_peer == Some(node.peer.0);
        let hovered = hovered_peer == Some(node.peer.0);
        let dimmed = matches!(
            node.presence,
            limina_proto::NodePresence::Away | limina_proto::NodePresence::Unreachable
        );
        if dragging {
            let shadow = card.translate(egui::vec2(4.0, 5.0));
            painter.rect_filled(shadow.expand(2.0), 3.0, egui::Color32::from_black_alpha(36));
        }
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
        if !placed || dimmed {
            dashed_rect(
                painter,
                card.shrink(3.0),
                egui::Color32::from_rgb(225, 220, 224),
            );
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
        let label_band_height = (card.height() - 8.0).clamp(0.0, 24.0);
        let label_band_width = (card.width() - 8.0).max(0.0);
        if label_band_width > 0.0 && label_band_height > 0.0 {
            painter.rect_filled(
                egui::Rect::from_min_size(
                    card.min + egui::vec2(4.0, 4.0),
                    egui::vec2(label_band_width, label_band_height),
                ),
                1.0,
                if dimmed {
                    egui::Color32::from_rgb(238, 236, 237)
                } else {
                    egui::Color32::from_rgb(255, 255, 255)
                },
            );
        }
        let normal_border = if active {
            egui::Stroke::new(
                if active && !dimmed { 2.0_f32 } else { 1.2_f32 },
                if active && !dimmed {
                    ACCENT
                } else if dimmed {
                    MUTED
                } else {
                    INK
                },
            )
        } else if dimmed {
            egui::Stroke::new(1.2_f32, MUTED)
        } else {
            egui::Stroke::new(1.2_f32, INK)
        };
        let border = if dragging {
            egui::Stroke::new(2.4_f32, ACCENT_DARK)
        } else if hovered {
            egui::Stroke::new(2.0_f32, ACCENT_DARK)
        } else {
            normal_border
        };
        painter.rect_stroke(card, 2.0, border, egui::StrokeKind::Inside);
        paint_grip_dots(
            painter,
            card,
            if dragging || hovered { ACCENT } else { MUTED },
        );
        painter.text(
            node_label_origin(card),
            egui::Align2::LEFT_TOP,
            topology_name(topology, node.peer),
            egui::FontId::new(BODY_SIZE, semibold_family()),
            if dimmed { MUTED } else { INK },
        );
        painter.text(
            card.left_bottom() + egui::vec2(5.0, -13.0),
            egui::Align2::LEFT_TOP,
            format!("{}×{}", shape.width, shape.height),
            egui::FontId::new(SECONDARY_SIZE, egui::FontFamily::Monospace),
            MUTED,
        );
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

pub(super) fn undo_action(undo: CanvasUndo, network: &str, base_revision: u64) -> Action {
    topology_edit_action(undo.topology, network, base_revision)
}

pub(super) fn undo_button(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    undo: &mut Option<CanvasUndo>,
    pending: &mut Option<CanvasPending>,
    network: &str,
    base_revision: u64,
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
            let _ = actions.send(undo_action(previous, network, base_revision));
        }
        *pending = None;
    }
}

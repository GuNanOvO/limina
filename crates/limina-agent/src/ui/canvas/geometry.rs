use std::collections::BTreeMap;

use super::super::views::layout::peer_hex;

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
    pub(crate) ids: Vec<u16>,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

#[derive(Clone, Debug)]
pub(super) struct CanvasViewport {
    min_x: f32,
    min_y: f32,
    scale: f32,
    origin: egui::Pos2,
}

impl CanvasViewport {
    pub(super) fn scale(&self) -> f32 {
        self.scale
    }

    pub(super) fn screen(&self, point: egui::Pos2) -> egui::Pos2 {
        self.origin
            + egui::vec2(
                (point.x - self.min_x) * self.scale,
                (point.y - self.min_y) * self.scale,
            )
    }

    pub(super) fn screen_x(&self, x: f32) -> f32 {
        self.origin.x + (x - self.min_x) * self.scale
    }

    pub(super) fn screen_y(&self, y: f32) -> f32 {
        self.origin.y + (y - self.min_y) * self.scale
    }

    pub(super) fn card_rect(&self, position: egui::Pos2, shape: &DeviceShape) -> egui::Rect {
        egui::Rect::from_min_size(
            self.screen(position),
            egui::vec2(
                shape.width as f32 * self.scale,
                shape.height as f32 * self.scale,
            ),
        )
    }
}

pub(crate) fn canvas_shapes(
    nodes: &[limina_proto::TopologyNode],
    peer_outputs: &[limina_ipc::PeerOutputs],
) -> BTreeMap<[u8; 16], DeviceShape> {
    let mut shapes = BTreeMap::new();
    for node in nodes {
        let hex_peer = peer_hex(node.peer);
        let mut records: Vec<(u16, i32, i32, u16, u16)> = peer_outputs
            .iter()
            .find(|report| report.peer_id == hex_peer)
            .map(|report| {
                report
                    .outputs
                    .iter()
                    .filter(|output| output.width > 0 && output.height > 0)
                    .map(|output| (output.id, output.x, output.y, output.width, output.height))
                    .collect()
            })
            .unwrap_or_default();
        if records.is_empty() {
            records.push((0, 0, 0, 1920, 1080));
        }
        let min_x = records.iter().map(|(_, x, _, _, _)| *x).min().unwrap_or(0);
        let min_y = records.iter().map(|(_, _, y, _, _)| *y).min().unwrap_or(0);
        let ids = records.iter().map(|(id, _, _, _, _)| *id).collect();
        let outputs: Vec<(i32, i32, u16, u16)> = records
            .into_iter()
            .map(|(_, x, y, width, height)| (x - min_x, y - min_y, width, height))
            .collect();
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
                ids,
                width,
                height,
            },
        );
    }
    shapes
}

pub(super) fn canvas_viewport(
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

pub(super) fn resolve_canvas_overlaps(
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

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
#[cfg(test)]
mod tests {
    use super::*;
    use limina_proto::{NodePresence, OutputAnnounce, Side, TopologyNode};

    fn peer(value: u8) -> limina_proto::PeerId {
        limina_proto::PeerId([value; 16])
    }

    fn node(peer: limina_proto::PeerId) -> TopologyNode {
        TopologyNode {
            peer,
            name: format!("node-{}", peer.0[0]),
            x: 0,
            y: 0,
            presence: NodePresence::Active,
            hidden_outputs: Vec::new(),
        }
    }

    fn shape(width: i32, height: i32) -> DeviceShape {
        DeviceShape {
            outputs: vec![(0, 0, width.max(0) as u16, height.max(0) as u16)],
            ids: vec![0],
            width,
            height,
        }
    }

    fn output(id: u16, x: i32, y: i32, width: u16, height: u16) -> OutputAnnounce {
        OutputAnnounce {
            id,
            x,
            y,
            width,
            height,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }
    }

    fn report(peer: limina_proto::PeerId, outputs: Vec<OutputAnnounce>) -> limina_ipc::PeerOutputs {
        limina_ipc::PeerOutputs {
            peer_id: crate::model::peer_hex(peer),
            revision: 1,
            outputs,
        }
    }

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 1e-4,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn side_aligned_position_places_target_flush_on_each_side() {
        let from = (10, 20);
        let from_size = (100, 50);
        let to_size = (40, 30);
        assert_eq!(
            side_aligned_position(from, from_size, to_size, Side::Right),
            (110, 30)
        );
        assert_eq!(
            side_aligned_position(from, from_size, to_size, Side::Left),
            (-30, 30)
        );
        assert_eq!(
            side_aligned_position(from, from_size, to_size, Side::Bottom),
            (40, 70)
        );
        assert_eq!(
            side_aligned_position(from, from_size, to_size, Side::Top),
            (40, -10)
        );
    }

    #[test]
    fn viewport_transforms_points_and_card_rectangles() {
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 500.0));
        let peer = peer(1);
        let positions = BTreeMap::from([(peer.0, egui::pos2(100.0, 200.0))]);
        let shapes = BTreeMap::from([(peer.0, shape(400, 300))]);
        let viewport = canvas_viewport(rect, &positions, &shapes);

        assert_close(viewport.scale(), 0.45);
        let origin = viewport.screen(egui::pos2(100.0, 200.0));
        assert_close(origin.x, 410.0);
        assert_close(origin.y, 178.5);
        let shifted = viewport.screen(egui::pos2(300.0, 300.0));
        assert_close(shifted.x, 500.0);
        assert_close(shifted.y, 223.5);
        assert_close(viewport.screen_x(100.0), 410.0);
        assert_close(viewport.screen_y(200.0), 178.5);

        let card = viewport.card_rect(egui::pos2(100.0, 200.0), &shapes[&peer.0]);
        assert_close(card.min.x, 410.0);
        assert_close(card.min.y, 178.5);
        assert_close(card.width(), 180.0);
        assert_close(card.height(), 135.0);
    }

    #[test]
    fn viewport_clamps_scale_and_centers_content() {
        let peer = peer(1);
        let positions = BTreeMap::from([(peer.0, egui::Pos2::ZERO)]);

        let huge = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(10_000.0, 10_000.0));
        let shapes = BTreeMap::from([(peer.0, shape(100, 100))]);
        let viewport = canvas_viewport(huge, &positions, &shapes);
        assert_close(viewport.scale(), 0.45);
        assert_close(viewport.screen_x(0.0), 4977.5);
        assert_close(viewport.screen_y(0.0), 4973.5);

        let tiny = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(20.0, 10.0));
        let shapes = BTreeMap::from([(peer.0, shape(1000, 1000))]);
        let viewport = canvas_viewport(tiny, &positions, &shapes);
        assert_close(viewport.scale(), 0.02);
        assert_close(viewport.screen_x(0.0), 38.0);
        assert_close(viewport.screen_y(0.0), 48.0);
        assert!(viewport.screen(egui::pos2(1000.0, 1000.0)).x.is_finite());

        let square = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(2000.0, 2000.0));
        let shapes = BTreeMap::from([(peer.0, shape(10_000, 10_000))]);
        let viewport = canvas_viewport(square, &positions, &shapes);
        assert_close(viewport.scale(), 0.1936);
        assert_close(viewport.screen_x(0.0), 32.0);
        assert_close(viewport.screen_y(0.0), 28.0);
    }

    #[test]
    fn viewport_falls_back_when_bounds_are_missing_or_degenerate() {
        let rect = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(500.0, 400.0));
        let empty_positions = BTreeMap::new();
        let empty_shapes = BTreeMap::new();
        let viewport = canvas_viewport(rect, &empty_positions, &empty_shapes);
        assert_close(viewport.scale(), 0.2);
        assert_eq!(viewport.screen_x(0.0), 38.0);
        assert_eq!(viewport.screen_y(0.0), 48.0);

        let peer = peer(1);
        let positions = BTreeMap::from([(peer.0, egui::pos2(5.0, 7.0))]);
        assert_close(
            canvas_viewport(rect, &positions, &empty_shapes).scale(),
            0.2,
        );
        for (width, height) in [(0, 100), (100, 0), (-100, 100), (100, -100)] {
            let shapes = BTreeMap::from([(peer.0, shape(width, height))]);
            let viewport = canvas_viewport(rect, &positions, &shapes);
            assert_close(viewport.scale(), 0.2);
            assert!(viewport.screen_x(0.0).is_finite());
            assert!(viewport.screen_y(0.0).is_finite());
        }

        let nan_positions = BTreeMap::from([(peer.0, egui::pos2(f32::NAN, f32::NAN))]);
        let shapes = BTreeMap::from([(peer.0, shape(100, 100))]);
        assert_close(canvas_viewport(rect, &nan_positions, &shapes).scale(), 0.2);

        let zero_rect = egui::Rect::from_min_size(egui::pos2(5.0, 5.0), egui::Vec2::ZERO);
        let viewport = canvas_viewport(zero_rect, &positions, &shapes);
        assert_close(viewport.scale(), 0.02);
        assert_close(viewport.screen_x(5.0), 33.0);
        assert_close(viewport.screen_y(7.0), 33.0);

        let negative_rect = egui::Rect::from_min_max(egui::pos2(10.0, 10.0), egui::pos2(5.0, 5.0));
        let viewport = canvas_viewport(negative_rect, &positions, &shapes);
        assert_close(viewport.scale(), 0.02);
        assert!(viewport.screen_x(0.0).is_finite());
        assert!(viewport.screen_y(0.0).is_finite());
    }

    #[test]
    fn viewport_ignores_nan_positions_when_valid_bounds_exist() {
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 500.0));
        let valid = peer(1);
        let nan = peer(2);
        let positions = BTreeMap::from([
            (valid.0, egui::Pos2::ZERO),
            (nan.0, egui::pos2(f32::NAN, f32::NAN)),
        ]);
        let shapes = BTreeMap::from([(valid.0, shape(100, 100)), (nan.0, shape(100, 100))]);
        let viewport = canvas_viewport(rect, &positions, &shapes);
        assert_close(viewport.scale(), 0.45);
        assert_close(viewport.screen_x(0.0), 477.5);
        assert_close(viewport.screen_y(0.0), 223.5);
    }

    #[test]
    fn canvas_shapes_normalizes_outputs_and_falls_back_per_device() {
        let local = peer(1);
        let remote = peer(2);
        let unplugged = peer(3);
        let nodes = [node(local), node(remote), node(unplugged)];
        let reports = vec![
            report(
                local,
                vec![
                    output(4, 100, 50, 800, 600),
                    output(7, 0, 0, 1920, 0),
                    output(9, -20, 200, 640, 480),
                ],
            ),
            report(remote, vec![output(0, 0, 0, 0, 1080)]),
            report(peer(4), vec![output(1, 0, 0, 10, 10)]),
        ];
        let shapes = canvas_shapes(&nodes, &reports);
        assert_eq!(shapes.len(), 3);

        let local_shape = &shapes[&local.0];
        assert_eq!(local_shape.ids, [4, 9]);
        assert_eq!(
            local_shape.outputs,
            [(120, 0, 800, 600), (0, 150, 640, 480)]
        );
        assert_eq!((local_shape.width, local_shape.height), (920, 630));

        let remote_shape = &shapes[&remote.0];
        assert_eq!(remote_shape.ids, [0]);
        assert_eq!(remote_shape.outputs, [(0, 0, 1920, 1080)]);
        assert_eq!((remote_shape.width, remote_shape.height), (1920, 1080));

        let unplugged_shape = &shapes[&unplugged.0];
        assert_eq!(unplugged_shape.outputs, [(0, 0, 1920, 1080)]);
        assert_eq!(
            (unplugged_shape.width, unplugged_shape.height),
            (1920, 1080)
        );
    }

    #[test]
    fn overlap_resolution_leaves_touching_and_unmeasured_cards_alone() {
        let a = peer(1);
        let b = peer(2);
        let c = peer(3);
        let mut positions = BTreeMap::from([
            (a.0, egui::pos2(0.0, 0.0)),
            (b.0, egui::pos2(100.0, 0.0)),
            (c.0, egui::pos2(50.0, 50.0)),
        ]);
        let shapes = BTreeMap::from([(a.0, shape(100, 100)), (b.0, shape(100, 100))]);
        resolve_canvas_overlaps(&mut positions, &shapes);
        assert_eq!(positions[&a.0], egui::pos2(0.0, 0.0));
        assert_eq!(positions[&b.0], egui::pos2(100.0, 0.0));
        assert_eq!(positions[&c.0], egui::pos2(50.0, 50.0));
    }

    #[test]
    fn overlap_resolution_pushes_along_the_smaller_axis() {
        let a = peer(1);
        let b = peer(2);
        let shapes = BTreeMap::from([(a.0, shape(100, 100)), (b.0, shape(100, 100))]);

        let mut positions =
            BTreeMap::from([(a.0, egui::pos2(0.0, 0.0)), (b.0, egui::pos2(90.0, 10.0))]);
        resolve_canvas_overlaps(&mut positions, &shapes);
        assert_eq!(positions[&b.0], egui::pos2(140.0, 10.0));

        let mut positions =
            BTreeMap::from([(a.0, egui::pos2(0.0, 0.0)), (b.0, egui::pos2(10.0, 90.0))]);
        resolve_canvas_overlaps(&mut positions, &shapes);
        assert_eq!(positions[&b.0], egui::pos2(10.0, 140.0));

        let mut positions =
            BTreeMap::from([(a.0, egui::pos2(0.0, 0.0)), (b.0, egui::pos2(10.0, 10.0))]);
        resolve_canvas_overlaps(&mut positions, &shapes);
        assert_eq!(positions[&b.0], egui::pos2(140.0, 10.0));

        let mut positions = BTreeMap::from([
            (a.0, egui::pos2(100.0, 100.0)),
            (b.0, egui::pos2(90.0, 90.0)),
        ]);
        resolve_canvas_overlaps(&mut positions, &shapes);
        assert_eq!(positions[&b.0], egui::pos2(-40.0, 90.0));
    }

    #[test]
    fn overlap_resolution_separates_a_three_card_pile() {
        let peers = [peer(1), peer(2), peer(3)];
        let mut positions = BTreeMap::from(peers.map(|peer| (peer.0, egui::Pos2::ZERO)));
        let shapes = BTreeMap::from(peers.map(|peer| (peer.0, shape(100, 100))));
        resolve_canvas_overlaps(&mut positions, &shapes);
        for (index, a) in peers.iter().enumerate() {
            for b in peers.iter().skip(index + 1) {
                let pa = positions[&a.0];
                let pb = positions[&b.0];
                let overlap_x = (pa.x + 100.0).min(pb.x + 100.0) - pa.x.max(pb.x);
                let overlap_y = (pa.y + 100.0).min(pb.y + 100.0) - pa.y.max(pb.y);
                assert!(
                    overlap_x <= 0.0 || overlap_y <= 0.0,
                    "cards {a:?} and {b:?} still overlap"
                );
            }
        }
    }

    #[test]
    fn overlap_resolution_ignores_zero_sized_cards() {
        let a = peer(1);
        let b = peer(2);
        let shapes = BTreeMap::from([(a.0, shape(0, 0)), (b.0, shape(100, 100))]);
        let mut positions =
            BTreeMap::from([(a.0, egui::pos2(0.0, 0.0)), (b.0, egui::pos2(50.0, 50.0))]);
        resolve_canvas_overlaps(&mut positions, &shapes);
        assert_eq!(positions[&a.0], egui::pos2(0.0, 0.0));
        assert_eq!(positions[&b.0], egui::pos2(50.0, 50.0));
    }
}

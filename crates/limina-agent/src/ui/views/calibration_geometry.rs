//! Pure overlay geometry for four-edge seam calibration.
//!
//! Handles never span the screen: each seam owns a short inward tick, an
//! edge-anchored grip, and a compact label chip. Label placement resolves
//! same-seam endpoint crowding, same-side multi-seam stacking, and adjacent
//! corner collisions while hit testing partitions corner overlap along the
//! 45-degree diagonal.

use egui::{Pos2, Rect, pos2, vec2};
use limina_proto::Side;

pub(crate) const EDGE_BAND_THICKNESS: f32 = 7.0;
pub(crate) const PROTECTED_BAND_THICKNESS: f32 = 5.0;
pub(crate) const HANDLE_TICK_DEPTH: f32 = 32.0;
pub(crate) const LABEL_HEIGHT: f32 = 20.0;
pub(crate) const LABEL_BASE_DEPTH: f32 = 44.0;
pub(crate) const LABEL_GAP: f32 = 8.0;
pub(crate) const MIN_HIT_WIDTH: f32 = 48.0;
pub(crate) const MIN_HIT_HEIGHT: f32 = 32.0;
const LABEL_EDGE_MARGIN: f32 = 4.0;
const MAX_LABEL_LAYERS: u8 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HandleKind {
    Start,
    End,
}

#[derive(Debug, Clone)]
pub(crate) struct SeamLayoutInput<'a> {
    pub side: Side,
    pub start: f32,
    pub end: f32,
    pub label_start: &'a str,
    pub label_end: &'a str,
    pub active: Option<HandleKind>,
    pub hovered: Option<HandleKind>,
}

#[derive(Debug, Clone)]
pub(crate) struct HandleGeometry {
    pub kind: HandleKind,
    pub side: Side,
    pub label: String,
    pub layer: u8,
    pub tick_line: [Pos2; 2],
    pub grip_rect: Rect,
    pub label_rect: Rect,
    pub hit_rect: Rect,
}

#[derive(Debug, Clone)]
pub(crate) struct SeamLayout {
    pub band_rect: Rect,
    pub protected_rects: Vec<Rect>,
    pub start_handle: HandleGeometry,
    pub end_handle: HandleGeometry,
}

#[derive(Debug, Clone)]
pub(crate) struct OutputLayout {
    pub seams: Vec<SeamLayout>,
}

impl OutputLayout {
    pub(crate) fn handles(&self) -> impl Iterator<Item = (usize, &HandleGeometry)> {
        self.seams
            .iter()
            .enumerate()
            .flat_map(|(index, seam)| [(index, &seam.start_handle), (index, &seam.end_handle)])
    }

    pub(crate) fn hit_test(&self, rect: Rect, pos: Pos2) -> Option<(usize, HandleKind)> {
        let candidates: Vec<(usize, &HandleGeometry)> = self
            .handles()
            .filter(|(_, handle)| handle.hit_rect.contains(pos))
            .collect();
        if candidates.len() <= 1 {
            return candidates
                .first()
                .map(|(index, handle)| (*index, handle.kind));
        }
        let vertical = candidates
            .iter()
            .filter(|(_, handle)| matches!(handle.side, Side::Left | Side::Right))
            .copied()
            .min_by_key(|(index, handle)| {
                (
                    if handle.side == Side::Left {
                        (pos.x - rect.left()).abs() as i32
                    } else {
                        (rect.right() - pos.x).abs() as i32
                    },
                    handle.layer,
                    *index,
                )
            });
        let horizontal = candidates
            .iter()
            .filter(|(_, handle)| matches!(handle.side, Side::Top | Side::Bottom))
            .copied()
            .min_by_key(|(index, handle)| {
                (
                    if handle.side == Side::Top {
                        (pos.y - rect.top()).abs() as i32
                    } else {
                        (rect.bottom() - pos.y).abs() as i32
                    },
                    handle.layer,
                    *index,
                )
            });
        match (vertical, horizontal) {
            (Some(v), Some(h)) => {
                let dx = match v.1.side {
                    Side::Left => (pos.x - rect.left()).max(0.0),
                    Side::Right => (rect.right() - pos.x).max(0.0),
                    _ => f32::MAX,
                };
                let dy = match h.1.side {
                    Side::Top => (pos.y - rect.top()).max(0.0),
                    Side::Bottom => (rect.bottom() - pos.y).max(0.0),
                    _ => f32::MAX,
                };
                if dx < dy {
                    Some((v.0, v.1.kind))
                } else {
                    Some((h.0, h.1.kind))
                }
            }
            (Some(v), None) => Some((v.0, v.1.kind)),
            (None, Some(h)) => Some((h.0, h.1.kind)),
            (None, None) => None,
        }
    }
}

pub(crate) fn label_width(text: &str) -> f32 {
    let mut width = 0.0_f32;
    for ch in text.chars() {
        width += if ch.is_ascii() { 6.8 } else { 11.5 };
    }
    (width + 10.0).max(28.0)
}

pub(crate) fn label_size(text: &str) -> egui::Vec2 {
    vec2(label_width(text), LABEL_HEIGHT)
}

fn along_value(rect: Rect, side: Side, value: f32) -> f32 {
    let value = value.clamp(0.0, 1.0);
    match side {
        Side::Left | Side::Right => rect.top() + rect.height() * value,
        Side::Top | Side::Bottom => rect.left() + rect.width() * value,
    }
}

fn along_margin(size: egui::Vec2, side: Side) -> f32 {
    let along_extent = match side {
        Side::Left | Side::Right => size.y,
        Side::Top | Side::Bottom => size.x,
    };
    along_extent * 0.5 + LABEL_EDGE_MARGIN
}

fn clamp_along(rect: Rect, side: Side, size: egui::Vec2, along: f32) -> f32 {
    let margin = along_margin(size, side);
    let (min, max) = match side {
        Side::Left | Side::Right => (rect.top() + margin, rect.bottom() - margin),
        Side::Top | Side::Bottom => (rect.left() + margin, rect.right() - margin),
    };
    if min <= max {
        along.clamp(min, max)
    } else {
        (min + max) * 0.5
    }
}

fn label_rect(rect: Rect, side: Side, size: egui::Vec2, along: f32, depth: f32) -> Rect {
    let center = match side {
        Side::Left => pos2(rect.left() + depth, along),
        Side::Right => pos2(rect.right() - depth, along),
        Side::Top => pos2(along, rect.top() + depth),
        Side::Bottom => pos2(along, rect.bottom() - depth),
    };
    Rect::from_center_size(center, size)
}

fn normal_extent(label_size: egui::Vec2, side: Side) -> f32 {
    match side {
        Side::Left | Side::Right => label_size.x,
        Side::Top | Side::Bottom => label_size.y,
    }
}

fn depth_layer_step(size: egui::Vec2, side: Side) -> f32 {
    normal_extent(size, side) + LABEL_GAP - 2.0
}

fn overlaps(a: Rect, b: Rect) -> bool {
    let width = (a.right().min(b.right()) - a.left().max(b.left())).max(0.0);
    let height = (a.bottom().min(b.bottom()) - a.top().max(b.top())).max(0.0);
    width * height > 0.01
}

fn band_rect(rect: Rect, side: Side, start: f32, end: f32, thickness: f32) -> Rect {
    let start = start.clamp(0.0, 1.0);
    let end = end.clamp(start, 1.0);
    let thickness = thickness.min(rect.width().min(rect.height())).max(1.0);
    match side {
        Side::Left => Rect::from_min_max(
            pos2(rect.left(), along_value(rect, side, start)),
            pos2(rect.left() + thickness, along_value(rect, side, end)),
        ),
        Side::Right => Rect::from_min_max(
            pos2(rect.right() - thickness, along_value(rect, side, start)),
            pos2(rect.right(), along_value(rect, side, end)),
        ),
        Side::Top => Rect::from_min_max(
            pos2(along_value(rect, side, start), rect.top()),
            pos2(along_value(rect, side, end), rect.top() + thickness),
        ),
        Side::Bottom => Rect::from_min_max(
            pos2(along_value(rect, side, start), rect.bottom() - thickness),
            pos2(along_value(rect, side, end), rect.bottom()),
        ),
    }
}

fn grip_rect(rect: Rect, side: Side, along: f32) -> Rect {
    let half = 11.0_f32;
    match side {
        Side::Left => Rect::from_min_max(
            pos2(rect.left(), (along - half).max(rect.top())),
            pos2(rect.left() + 10.0, (along + half).min(rect.bottom())),
        ),
        Side::Right => Rect::from_min_max(
            pos2(rect.right() - 10.0, (along - half).max(rect.top())),
            pos2(rect.right(), (along + half).min(rect.bottom())),
        ),
        Side::Top => Rect::from_min_max(
            pos2((along - half).max(rect.left()), rect.top()),
            pos2((along + half).min(rect.right()), rect.top() + 10.0),
        ),
        Side::Bottom => Rect::from_min_max(
            pos2((along - half).max(rect.left()), rect.bottom() - 10.0),
            pos2((along + half).min(rect.right()), rect.bottom()),
        ),
    }
}

fn tick_line(rect: Rect, side: Side, along: f32) -> [Pos2; 2] {
    let along = clamp_along_line(rect, side, along);
    match side {
        Side::Left => [
            pos2(rect.left(), along),
            pos2((rect.left() + HANDLE_TICK_DEPTH).min(rect.right()), along),
        ],
        Side::Right => [
            pos2(rect.right(), along),
            pos2((rect.right() - HANDLE_TICK_DEPTH).max(rect.left()), along),
        ],
        Side::Top => [
            pos2(along, rect.top()),
            pos2(along, (rect.top() + HANDLE_TICK_DEPTH).min(rect.bottom())),
        ],
        Side::Bottom => [
            pos2(along, rect.bottom()),
            pos2(along, (rect.bottom() - HANDLE_TICK_DEPTH).max(rect.top())),
        ],
    }
}

fn clamp_along_line(rect: Rect, side: Side, along: f32) -> f32 {
    match side {
        Side::Left | Side::Right => along.clamp(rect.top(), rect.bottom()),
        Side::Top | Side::Bottom => along.clamp(rect.left(), rect.right()),
    }
}

fn ensure_hit_size(rect: Rect, mut hit: Rect, side: Side, along: f32) -> Rect {
    let normal_min = match side {
        Side::Left => rect.left() + MIN_HIT_WIDTH.min(rect.width()),
        Side::Right => rect.right() - MIN_HIT_WIDTH.min(rect.width()),
        Side::Top => rect.top() + MIN_HIT_HEIGHT.min(rect.height()),
        Side::Bottom => rect.bottom() - MIN_HIT_HEIGHT.min(rect.height()),
    };
    match side {
        Side::Left => hit.max.x = hit.max.x.max(normal_min),
        Side::Right => hit.min.x = hit.min.x.min(normal_min),
        Side::Top => hit.max.y = hit.max.y.max(normal_min),
        Side::Bottom => hit.min.y = hit.min.y.min(normal_min),
    }
    if hit.width() < MIN_HIT_WIDTH {
        let half = MIN_HIT_WIDTH * 0.5;
        let center = along.clamp(rect.left() + half, rect.right() - half);
        hit.min.x = (center - half).max(rect.left());
        hit.max.x = (center + half).min(rect.right());
    }
    if hit.height() < MIN_HIT_HEIGHT {
        let half = MIN_HIT_HEIGHT * 0.5;
        let center = along.clamp(rect.top() + half, rect.bottom() - half);
        hit.min.y = (center - half).max(rect.top());
        hit.max.y = (center + half).min(rect.bottom());
    }
    hit.intersect(rect)
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    Rect::from_min_max(
        pos2(a.min.x.min(b.min.x), a.min.y.min(b.min.y)),
        pos2(a.max.x.max(b.max.x), a.max.y.max(b.max.y)),
    )
}

fn along_min(rect: Rect, side: Side, size: egui::Vec2) -> f32 {
    let margin = along_margin(size, side);
    match side {
        Side::Left | Side::Right => rect.top() + margin,
        Side::Top | Side::Bottom => rect.left() + margin,
    }
}

fn along_max(rect: Rect, side: Side, size: egui::Vec2) -> f32 {
    let margin = along_margin(size, side);
    match side {
        Side::Left | Side::Right => rect.bottom() - margin,
        Side::Top | Side::Bottom => rect.right() - margin,
    }
}

pub(crate) fn layout_output(rect: Rect, inputs: &[SeamLayoutInput<'_>]) -> OutputLayout {
    struct Pending {
        seam: usize,
        kind: HandleKind,
        side: Side,
        anchor: f32,
        along: f32,
        size: egui::Vec2,
        label: String,
    }

    let mut pending: Vec<Pending> = Vec::with_capacity(inputs.len() * 2);
    for (seam, input) in inputs.iter().enumerate() {
        // Highlight changes only paint style; label layers stay stable so hit
        // testing and rendering use identical geometry on every frame.
        let _ = (input.active, input.hovered);
        let start_size = label_size(input.label_start);
        let end_size = label_size(input.label_end);
        let anchor_start = clamp_along(
            rect,
            input.side,
            start_size,
            along_value(rect, input.side, input.start),
        );
        let anchor_end = clamp_along(
            rect,
            input.side,
            end_size,
            along_value(rect, input.side, input.end),
        );
        let mut start = anchor_start;
        let mut end = anchor_end;
        let start_extent = match input.side {
            Side::Left | Side::Right => start_size.y,
            Side::Top | Side::Bottom => start_size.x,
        };
        let end_extent = match input.side {
            Side::Left | Side::Right => end_size.y,
            Side::Top | Side::Bottom => end_size.x,
        };
        let needed = (start_extent + end_extent) * 0.5 + LABEL_GAP;
        if end - start < needed {
            let shift = (needed - (end - start)) * 0.5;
            start -= shift;
            end += shift;
        }
        start = clamp_along(rect, input.side, start_size, start);
        end = clamp_along(rect, input.side, end_size, end);
        if end - start < needed {
            let start_min = along_min(rect, input.side, start_size);
            let end_max = along_max(rect, input.side, end_size);
            if end_max - start_min >= needed {
                if start - start_min <= end_max - end {
                    end = start + needed;
                    if end > end_max {
                        end = end_max;
                        start = end - needed;
                    }
                } else {
                    start = end - needed;
                    if start < start_min {
                        start = start_min;
                        end = start + needed;
                    }
                }
            }
        }
        pending.push(Pending {
            seam,
            kind: HandleKind::Start,
            side: input.side,
            anchor: anchor_start,
            along: start,
            size: start_size,
            label: input.label_start.to_owned(),
        });
        pending.push(Pending {
            seam,
            kind: HandleKind::End,
            side: input.side,
            anchor: anchor_end,
            along: end,
            size: end_size,
            label: input.label_end.to_owned(),
        });
    }

    pending.sort_by_key(|item| (item.seam, matches!(item.kind, HandleKind::End)));

    let mut resolved: Vec<Vec<Option<HandleGeometry>>> =
        inputs.iter().map(|_| vec![None, None]).collect();
    let mut placed_labels: Vec<Rect> = Vec::with_capacity(pending.len());
    for item in pending {
        let step = depth_layer_step(item.size, item.side);
        let mut chosen: Option<(u8, Rect)> = None;
        for layer in 0..=MAX_LABEL_LAYERS {
            let depth = LABEL_BASE_DEPTH + f32::from(layer) * step;
            let candidate = label_rect(rect, item.side, item.size, item.along, depth);
            let within_screen = candidate.min.x >= rect.left() - 0.01
                && candidate.max.x <= rect.right() + 0.01
                && candidate.min.y >= rect.top() - 0.01
                && candidate.max.y <= rect.bottom() + 0.01;
            if !within_screen {
                continue;
            }
            if !placed_labels
                .iter()
                .any(|existing| overlaps(*existing, candidate))
            {
                chosen = Some((layer, candidate));
                break;
            }
        }
        let (layer, label_rect) = chosen.unwrap_or_else(|| {
            let depth = LABEL_BASE_DEPTH
                + f32::from(MAX_LABEL_LAYERS) * depth_layer_step(item.size, item.side);
            (
                MAX_LABEL_LAYERS,
                label_rect(rect, item.side, item.size, item.along, depth),
            )
        });
        placed_labels.push(label_rect);
        let grip = grip_rect(rect, item.side, item.anchor);
        let tick = tick_line(rect, item.side, item.anchor);
        let tick_bounds = Rect::from_min_max(
            pos2(tick[0].x.min(tick[1].x), tick[0].y.min(tick[1].y)),
            pos2(tick[0].x.max(tick[1].x), tick[0].y.max(tick[1].y)),
        );
        let hit = ensure_hit_size(
            rect,
            union_rect(union_rect(grip, tick_bounds), label_rect),
            item.side,
            item.anchor,
        );
        let geometry = HandleGeometry {
            kind: item.kind,
            side: item.side,
            label: item.label,
            layer,
            tick_line: tick,
            grip_rect: grip,
            label_rect,
            hit_rect: hit,
        };
        let slot = match item.kind {
            HandleKind::Start => 0,
            HandleKind::End => 1,
        };
        if let Some(seam) = resolved.get_mut(item.seam)
            && let Some(entry) = seam.get_mut(slot)
        {
            *entry = Some(geometry);
        }
    }

    let seams = inputs
        .iter()
        .enumerate()
        .map(|(index, input)| {
            let band = band_rect(
                rect,
                input.side,
                input.start,
                input.end,
                EDGE_BAND_THICKNESS,
            );
            let mut protected = Vec::new();
            if input.start > 0.001 {
                protected.push(band_rect(
                    rect,
                    input.side,
                    0.0,
                    input.start,
                    PROTECTED_BAND_THICKNESS,
                ));
            }
            if input.end < 0.999 {
                protected.push(band_rect(
                    rect,
                    input.side,
                    input.end,
                    1.0,
                    PROTECTED_BAND_THICKNESS,
                ));
            }
            let mut handles = resolved[index].clone();
            let start_handle = handles[0].take().expect("resolved start handle");
            let end_handle = handles[1].take().expect("resolved end handle");
            SeamLayout {
                band_rect: band,
                protected_rects: protected,
                start_handle,
                end_handle,
            }
        })
        .collect();
    OutputLayout { seams }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(rect: Rect, inputs: &[SeamLayoutInput<'_>]) -> OutputLayout {
        layout_output(rect, inputs)
    }

    fn assert_labels_disjoint(layout: &OutputLayout) {
        let rects: Vec<Rect> = layout.handles().map(|(_, h)| h.label_rect).collect();
        for (i, a) in rects.iter().enumerate() {
            for b in rects.iter().skip(i + 1) {
                let intersection = a.intersect(*b);
                assert!(
                    intersection.width() <= 0.01 || intersection.height() <= 0.01,
                    "labels overlap: {a:?} {b:?}"
                );
            }
        }
    }

    fn assert_hit_targets(layout: &OutputLayout, rect: Rect) {
        for (_, handle) in layout.handles() {
            assert!(
                handle.hit_rect.width() >= MIN_HIT_WIDTH - 0.01,
                "hit width {} < 48 for {:?}",
                handle.hit_rect.width(),
                handle
            );
            assert!(
                handle.hit_rect.height() >= MIN_HIT_HEIGHT - 0.01,
                "hit height {} < 32 for {:?}",
                handle.hit_rect.height(),
                handle
            );
            assert!(rect.contains(handle.hit_rect.min));
            assert!(rect.contains(handle.hit_rect.max));
            let edge = match handle.side {
                Side::Left => (handle.hit_rect.min.x - rect.left()).abs(),
                Side::Right => (rect.right() - handle.hit_rect.max.x).abs(),
                Side::Top => (handle.hit_rect.min.y - rect.top()).abs(),
                Side::Bottom => (rect.bottom() - handle.hit_rect.max.y).abs(),
            };
            assert!(edge < 0.01, "hit rect must start at the screen edge");
        }
    }

    #[test]
    fn four_edges_at_corners_produce_short_disjoint_handles() {
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0));
        let inputs = [
            SeamLayoutInput {
                side: Side::Left,
                start: 0.0,
                end: 1.0,
                label_start: "L-Top",
                label_end: "L-Bottom",
                active: None,
                hovered: None,
            },
            SeamLayoutInput {
                side: Side::Right,
                start: 0.0,
                end: 1.0,
                label_start: "R-Top",
                label_end: "R-Bottom",
                active: None,
                hovered: None,
            },
            SeamLayoutInput {
                side: Side::Top,
                start: 0.0,
                end: 1.0,
                label_start: "T-Left",
                label_end: "T-Right",
                active: None,
                hovered: None,
            },
            SeamLayoutInput {
                side: Side::Bottom,
                start: 0.0,
                end: 1.0,
                label_start: "B-Left",
                label_end: "B-Right",
                active: None,
                hovered: None,
            },
        ];
        let output = layout(rect, &inputs);
        assert_eq!(output.seams.len(), 4);
        assert_labels_disjoint(&output);
        assert_hit_targets(&output, rect);
        for seam in &output.seams {
            for handle in [&seam.start_handle, &seam.end_handle] {
                let (a, b) = (handle.tick_line[0], handle.tick_line[1]);
                let length = (b - a).length();
                assert!((28.0..=36.0).contains(&length), "tick length {length}");
            }
        }
        // All labels stay near their edges, never central/full-screen lines.
        for (_, handle) in output.handles() {
            assert!(handle.label_rect.width() <= 120.0);
        }
    }

    #[test]
    fn same_side_multiple_seams_stack_inward_layers() {
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0));
        let inputs = [
            SeamLayoutInput {
                side: Side::Top,
                start: 0.25,
                end: 0.75,
                label_start: "T-Left",
                label_end: "T-Right",
                active: None,
                hovered: None,
            },
            SeamLayoutInput {
                side: Side::Top,
                start: 0.25,
                end: 0.75,
                label_start: "T-Left",
                label_end: "T-Right",
                active: None,
                hovered: None,
            },
        ];
        let output = layout(rect, &inputs);
        assert_labels_disjoint(&output);
        assert_hit_targets(&output, rect);
        let layers: Vec<u8> = output.handles().map(|(_, h)| h.layer).collect();
        assert!(layers.iter().any(|layer| *layer >= 1));
    }

    #[test]
    fn close_endpoints_shift_outward_and_stay_disjoint() {
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0));
        let inputs = [SeamLayoutInput {
            side: Side::Bottom,
            start: 0.48,
            end: 0.52,
            label_start: "B-Left",
            label_end: "B-Right",
            active: None,
            hovered: None,
        }];
        let output = layout(rect, &inputs);
        assert_labels_disjoint(&output);
        assert_hit_targets(&output, rect);
        let seam = &output.seams[0];
        assert!(seam.start_handle.label_rect.right() <= seam.end_handle.label_rect.left() + 0.01);
    }

    #[test]
    fn corner_hit_test_uses_45_degree_diagonal() {
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0));
        let inputs = [
            SeamLayoutInput {
                side: Side::Left,
                start: 0.0,
                end: 1.0,
                label_start: "L-Top",
                label_end: "L-Bottom",
                active: None,
                hovered: None,
            },
            SeamLayoutInput {
                side: Side::Top,
                start: 0.0,
                end: 1.0,
                label_start: "T-Left",
                label_end: "T-Right",
                active: None,
                hovered: None,
            },
        ];
        let output = layout(rect, &inputs);
        let left = output.hit_test(rect, pos2(10.0, 20.0)).expect("left hit");
        assert_eq!(left.0, 0);
        assert_eq!(left.1, HandleKind::Start);
        let top = output.hit_test(rect, pos2(20.0, 10.0)).expect("top hit");
        assert_eq!(top.0, 1);
        assert_eq!(top.1, HandleKind::Start);
        // The hit target reaches the screen edge at x = 0 and y = 0.
        let edge_left = output
            .hit_test(rect, pos2(0.0, 10.0))
            .expect("edge left hit");
        assert_eq!(edge_left.0, 0);
        let edge_top = output
            .hit_test(rect, pos2(10.0, 0.0))
            .expect("edge top hit");
        assert_eq!(edge_top.0, 1);
    }

    #[test]
    fn highlighting_does_not_move_handles_or_labels() {
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0));
        let make = |active: Option<HandleKind>, hovered: Option<HandleKind>| {
            [
                SeamLayoutInput {
                    side: Side::Top,
                    start: 0.2,
                    end: 0.8,
                    label_start: "T-Left",
                    label_end: "T-Right",
                    active,
                    hovered,
                },
                SeamLayoutInput {
                    side: Side::Top,
                    start: 0.2,
                    end: 0.8,
                    label_start: "T-Left",
                    label_end: "T-Right",
                    active: None,
                    hovered: None,
                },
            ]
        };
        let plain = layout(rect, &make(None, None));
        let highlighted = layout(rect, &make(Some(HandleKind::Start), None));
        for (left, right) in plain.handles().zip(highlighted.handles()) {
            assert_eq!(left.1.layer, right.1.layer);
            assert_eq!(left.1.label_rect, right.1.label_rect);
            assert_eq!(left.1.hit_rect, right.1.hit_rect);
        }
    }
}

//! Pure overlay geometry for four-edge seam calibration.
//!
//! Handles never span the screen: each seam owns a short inward tick, an
//! edge-docked grip, and a compact label chip. True endpoint coordinates stay
//! pinned to the full screen edge while label placement independently resolves
//! same-seam crowding, same-side multi-seam stacking, corner collisions, and
//! top action-bar avoidance. Hit testing partitions corner overlap along the
//! 45-degree diagonal.

use egui::{Pos2, Rect, pos2, vec2};
use limina_proto::Side;

pub(crate) const EDGE_BAND_THICKNESS: f32 = 6.0;
pub(crate) const EDGE_BAND_ACTIVE_THICKNESS: f32 = 8.0;
pub(crate) const SELECTED_FILL_DEPTH: f32 = 16.0;
pub(crate) const PROTECTED_BAND_THICKNESS: f32 = 4.0;
pub(crate) const HANDLE_TICK_DEPTH: f32 = 32.0;
pub(crate) const HANDLE_TICK_GAP: f32 = 6.0;
pub(crate) const LABEL_HEIGHT: f32 = 20.0;
pub(crate) const LABEL_GAP: f32 = 8.0;
pub(crate) const MIN_HIT_WIDTH: f32 = 48.0;
pub(crate) const MIN_HIT_HEIGHT: f32 = 32.0;
const LABEL_EDGE_MARGIN: f32 = 4.0;
const MAX_LABEL_LAYERS: u8 = 12;
const TRACK_STEP: f32 = EDGE_BAND_THICKNESS + 2.0;
const LABEL_OUTER_DEPTH: f32 = HANDLE_TICK_DEPTH + HANDLE_TICK_GAP;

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
    pub label_start_size: Option<egui::Vec2>,
    pub label_end_size: Option<egui::Vec2>,
    pub active: Option<HandleKind>,
    pub hovered: Option<HandleKind>,
}

#[derive(Debug, Clone)]
pub(crate) struct HandleGeometry {
    pub kind: HandleKind,
    pub side: Side,
    pub label: String,
    pub layer: u8,
    pub true_along: f32,
    pub anchor: Pos2,
    pub tick_line: [Pos2; 2],
    pub label_guide: Option<[Pos2; 2]>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub grip_rect: Rect,
    pub label_rect: Rect,
    pub hit_rect: Rect,
    pub is_at_edge_vertex: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct SeamLayout {
    pub track: u8,
    pub band_rect: Rect,
    pub band_active_rect: Rect,
    pub selected_fill_rect: Rect,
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
    (width + 12.0).max(28.0)
}

pub(crate) fn label_size(text: &str) -> egui::Vec2 {
    vec2(label_width(text), LABEL_HEIGHT)
}

fn along_limits(rect: Rect, side: Side) -> (f32, f32) {
    match side {
        Side::Left | Side::Right => (rect.top(), rect.bottom()),
        Side::Top | Side::Bottom => (rect.left(), rect.right()),
    }
}

fn along_value(rect: Rect, side: Side, value: f32) -> f32 {
    let value = value.clamp(0.0, 1.0);
    if value <= 0.0 {
        return match side {
            Side::Left | Side::Right => rect.top(),
            Side::Top | Side::Bottom => rect.left(),
        };
    }
    if value >= 1.0 {
        return match side {
            Side::Left | Side::Right => rect.bottom(),
            Side::Top | Side::Bottom => rect.right(),
        };
    }
    match side {
        Side::Left | Side::Right => rect.top() + rect.height() * value,
        Side::Top | Side::Bottom => rect.left() + rect.width() * value,
    }
}

fn point_at(rect: Rect, side: Side, depth: f32, along: f32) -> Pos2 {
    match side {
        Side::Left => pos2(rect.left() + depth, along),
        Side::Right => pos2(rect.right() - depth, along),
        Side::Top => pos2(along, rect.top() + depth),
        Side::Bottom => pos2(along, rect.bottom() - depth),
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
    let (edge_min, edge_max) = along_limits(rect, side);
    let (min, max) = (edge_min + margin, edge_max - margin);
    if min <= max {
        along.clamp(min, max)
    } else {
        (min + max) * 0.5
    }
}

fn normal_extent(label_size: egui::Vec2, side: Side) -> f32 {
    match side {
        Side::Left | Side::Right => label_size.x,
        Side::Top | Side::Bottom => label_size.y,
    }
}

fn depth_layer_step(size: egui::Vec2, side: Side) -> f32 {
    normal_extent(size, side) + LABEL_GAP
}

fn label_outer_depth(size: egui::Vec2, side: Side, layer: u8) -> f32 {
    LABEL_OUTER_DEPTH + f32::from(layer) * depth_layer_step(size, side)
}

fn label_center_depth(size: egui::Vec2, side: Side, layer: u8) -> f32 {
    label_outer_depth(size, side, layer) + normal_extent(size, side) * 0.5
}

fn label_rect(rect: Rect, side: Side, size: egui::Vec2, along: f32, layer: u8) -> Rect {
    let center = point_at(rect, side, label_center_depth(size, side, layer), along);
    Rect::from_center_size(center, size)
}

fn overlaps(a: Rect, b: Rect) -> bool {
    let width = (a.right().min(b.right()) - a.left().max(b.left())).max(0.0);
    let height = (a.bottom().min(b.bottom()) - a.top().max(b.top())).max(0.0);
    width * height > 0.01
}

fn band_rect(rect: Rect, side: Side, start: f32, end: f32, thickness: f32, offset: f32) -> Rect {
    let start = start.clamp(0.0, 1.0);
    let end = end.clamp(start, 1.0);
    let max_depth = rect.width().min(rect.height()).max(0.0);
    let depth0 = offset.clamp(0.0, max_depth);
    let depth1 = (offset + thickness).clamp(depth0, max_depth);
    let along_start = along_value(rect, side, start);
    let along_end = along_value(rect, side, end);
    match side {
        Side::Left => Rect::from_min_max(
            pos2(rect.left() + depth0, along_start),
            pos2(rect.left() + depth1, along_end),
        ),
        Side::Right => Rect::from_min_max(
            pos2(rect.right() - depth1, along_start),
            pos2(rect.right() - depth0, along_end),
        ),
        Side::Top => Rect::from_min_max(
            pos2(along_start, rect.top() + depth0),
            pos2(along_end, rect.top() + depth1),
        ),
        Side::Bottom => Rect::from_min_max(
            pos2(along_start, rect.bottom() - depth1),
            pos2(along_end, rect.bottom() - depth0),
        ),
    }
}

fn grip_rect(rect: Rect, side: Side, along: f32) -> Rect {
    let half = 7.0_f32;
    let depth = 12.0_f32;
    let (edge_min, edge_max) = along_limits(rect, side);
    let (min_along, max_along) = if along <= edge_min + 0.01 {
        (edge_min, (edge_min + half * 2.0).min(edge_max))
    } else if along >= edge_max - 0.01 {
        ((edge_max - half * 2.0).max(edge_min), edge_max)
    } else {
        ((along - half).max(edge_min), (along + half).min(edge_max))
    };
    let p0 = point_at(rect, side, 0.0, min_along);
    let p1 = point_at(rect, side, depth, max_along);
    Rect::from_min_max(
        pos2(p0.x.min(p1.x), p0.y.min(p1.y)),
        pos2(p0.x.max(p1.x), p0.y.max(p1.y)),
    )
}

fn tick_line(rect: Rect, side: Side, along: f32) -> [Pos2; 2] {
    let along = clamp_along_line(rect, side, along);
    [
        point_at(rect, side, 0.0, along),
        point_at(rect, side, HANDLE_TICK_DEPTH, along),
    ]
}

fn clamp_along_line(rect: Rect, side: Side, along: f32) -> f32 {
    let (min, max) = along_limits(rect, side);
    along.clamp(min, max)
}

fn ensure_hit_size(rect: Rect, mut hit: Rect, side: Side, along: f32) -> Rect {
    let (normal_min, along_min) = match side {
        Side::Left | Side::Right => (MIN_HIT_WIDTH, MIN_HIT_HEIGHT),
        Side::Top | Side::Bottom => (MIN_HIT_HEIGHT, MIN_HIT_WIDTH),
    };
    match side {
        Side::Left => {
            hit.max.x = hit.max.x.max((rect.left() + normal_min).min(rect.right()));
        }
        Side::Right => {
            hit.min.x = hit.min.x.min((rect.right() - normal_min).max(rect.left()));
        }
        Side::Top => {
            hit.max.y = hit.max.y.max((rect.top() + normal_min).min(rect.bottom()));
        }
        Side::Bottom => {
            hit.min.y = hit.min.y.min((rect.bottom() - normal_min).max(rect.top()));
        }
    }
    let (limit_min, limit_max, current_min, current_max, vertical) = match side {
        Side::Left | Side::Right => (rect.top(), rect.bottom(), hit.min.y, hit.max.y, true),
        Side::Top | Side::Bottom => (rect.left(), rect.right(), hit.min.x, hit.max.x, false),
    };
    if current_max - current_min < along_min {
        let half = along_min * 0.5;
        let low = (limit_min + half).min(limit_max);
        let high = (limit_max - half).max(limit_min);
        let center = along.clamp(low.min(high), high.max(low));
        let min = (center - half).max(limit_min);
        let max = (center + half).min(limit_max);
        if vertical {
            hit.min.y = min;
            hit.max.y = max;
        } else {
            hit.min.x = min;
            hit.max.x = max;
        }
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
    let (min, _) = along_limits(rect, side);
    min + margin
}

fn along_max(rect: Rect, side: Side, size: egui::Vec2) -> f32 {
    let margin = along_margin(size, side);
    let (_, max) = along_limits(rect, side);
    max - margin
}

fn side_key(side: Side) -> u8 {
    match side {
        Side::Left => 0,
        Side::Right => 1,
        Side::Top => 2,
        Side::Bottom => 3,
    }
}

pub(crate) fn layout_output(
    rect: Rect,
    inputs: &[SeamLayoutInput<'_>],
    top_avoid: Option<Rect>,
) -> OutputLayout {
    struct Pending {
        seam: usize,
        kind: HandleKind,
        side: Side,
        true_along: f32,
        true_px: f32,
        label_px: f32,
        size: egui::Vec2,
        label: String,
    }

    let mut pending: Vec<Pending> = Vec::with_capacity(inputs.len() * 2);
    let mut tracks = vec![0_u8; inputs.len()];
    let mut next_track = [0_u8; 4];
    for (seam, input) in inputs.iter().enumerate() {
        // Highlight changes only paint style; label layers stay stable so hit
        // testing and rendering use identical geometry on every frame.
        let _ = (input.active, input.hovered);
        let track_slot = &mut next_track[usize::from(side_key(input.side))];
        tracks[seam] = *track_slot;
        *track_slot = track_slot.saturating_add(1);

        let start_size = input
            .label_start_size
            .unwrap_or_else(|| label_size(input.label_start));
        let end_size = input
            .label_end_size
            .unwrap_or_else(|| label_size(input.label_end));
        let start_value = input.start.clamp(0.0, 1.0);
        let end_value = input.end.clamp(0.0, 1.0);
        let true_start = along_value(rect, input.side, start_value);
        let true_end = along_value(rect, input.side, end_value);
        let anchor_start = clamp_along(rect, input.side, start_size, true_start);
        let anchor_end = clamp_along(rect, input.side, end_size, true_end);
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
            true_along: start_value,
            true_px: true_start,
            label_px: start,
            size: start_size,
            label: input.label_start.to_owned(),
        });
        pending.push(Pending {
            seam,
            kind: HandleKind::End,
            side: input.side,
            true_along: end_value,
            true_px: true_end,
            label_px: end,
            size: end_size,
            label: input.label_end.to_owned(),
        });
    }

    pending.sort_by_key(|item| (item.seam, matches!(item.kind, HandleKind::End)));

    let mut resolved: Vec<Vec<Option<HandleGeometry>>> =
        inputs.iter().map(|_| vec![None, None]).collect();
    let mut placed_labels: Vec<Rect> = Vec::with_capacity(pending.len());
    for item in pending {
        let mut chosen: Option<(u8, Rect)> = None;
        for layer in 0..=MAX_LABEL_LAYERS {
            let candidate = label_rect(rect, item.side, item.size, item.label_px, layer);
            let within_screen = candidate.min.x >= rect.left() - 0.01
                && candidate.max.x <= rect.right() + 0.01
                && candidate.min.y >= rect.top() - 0.01
                && candidate.max.y <= rect.bottom() + 0.01;
            if !within_screen {
                continue;
            }
            if item.side == Side::Top
                && top_avoid.is_some_and(|bar| overlaps(bar.expand(4.0), candidate))
            {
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
            (
                MAX_LABEL_LAYERS,
                label_rect(rect, item.side, item.size, item.label_px, MAX_LABEL_LAYERS),
            )
        });
        placed_labels.push(label_rect);
        let grip = grip_rect(rect, item.side, item.true_px);
        let tick = tick_line(rect, item.side, item.true_px);
        let tick_bounds = Rect::from_min_max(
            pos2(tick[0].x.min(tick[1].x), tick[0].y.min(tick[1].y)),
            pos2(tick[0].x.max(tick[1].x), tick[0].y.max(tick[1].y)),
        );
        let outer_point = point_at(
            rect,
            item.side,
            label_outer_depth(item.size, item.side, layer),
            item.label_px,
        );
        let label_guide = ((item.label_px - item.true_px).abs() > 0.5 || layer > 0)
            .then_some([tick[1], outer_point]);
        let hit = ensure_hit_size(
            rect,
            union_rect(union_rect(grip, tick_bounds), label_rect),
            item.side,
            item.true_px,
        );
        let geometry = HandleGeometry {
            kind: item.kind,
            side: item.side,
            label: item.label,
            layer,
            true_along: item.true_along,
            anchor: tick[0],
            tick_line: tick,
            label_guide,
            grip_rect: grip,
            label_rect,
            hit_rect: hit,
            is_at_edge_vertex: item.true_along <= 1e-4 || item.true_along >= 1.0 - 1e-4,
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
            let track = tracks[index];
            let offset = f32::from(track) * TRACK_STEP;
            let start = input.start.clamp(0.0, 1.0);
            let end = input.end.clamp(start, 1.0);
            let band = band_rect(rect, input.side, start, end, EDGE_BAND_THICKNESS, offset);
            let band_active = band_rect(
                rect,
                input.side,
                start,
                end,
                EDGE_BAND_ACTIVE_THICKNESS,
                offset,
            );
            let selected_fill =
                band_rect(rect, input.side, start, end, SELECTED_FILL_DEPTH, offset);
            let mut protected = Vec::new();
            if start > 0.001 {
                protected.push(band_rect(
                    rect,
                    input.side,
                    0.0,
                    start,
                    PROTECTED_BAND_THICKNESS,
                    offset,
                ));
            }
            if end < 0.999 {
                protected.push(band_rect(
                    rect,
                    input.side,
                    end,
                    1.0,
                    PROTECTED_BAND_THICKNESS,
                    offset,
                ));
            }
            let mut handles = resolved[index].clone();
            let start_handle = handles[0].take().expect("resolved start handle");
            let end_handle = handles[1].take().expect("resolved end handle");
            SeamLayout {
                track,
                band_rect: band,
                band_active_rect: band_active,
                selected_fill_rect: selected_fill,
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
    use limina_proto::Side;

    fn input<'a>(
        side: Side,
        start: f32,
        end: f32,
        label_start: &'a str,
        label_end: &'a str,
    ) -> SeamLayoutInput<'a> {
        SeamLayoutInput {
            side,
            start,
            end,
            label_start,
            label_end,
            label_start_size: None,
            label_end_size: None,
            active: None,
            hovered: None,
        }
    }

    fn layout(rect: Rect, inputs: &[SeamLayoutInput<'_>]) -> OutputLayout {
        layout_output(rect, inputs, None)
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
            input(Side::Left, 0.0, 1.0, "L-Top", "L-Bottom"),
            input(Side::Right, 0.0, 1.0, "R-Top", "R-Bottom"),
            input(Side::Top, 0.0, 1.0, "T-Left", "T-Right"),
            input(Side::Bottom, 0.0, 1.0, "B-Left", "B-Right"),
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
        for (_, handle) in output.handles() {
            assert!(handle.label_rect.width() <= 120.0);
        }
    }

    #[test]
    fn same_side_multiple_seams_stack_inward_layers_and_tracks() {
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0));
        let inputs = [
            input(Side::Top, 0.25, 0.75, "T-Left", "T-Right"),
            input(Side::Top, 0.25, 0.75, "T-Left", "T-Right"),
        ];
        let output = layout(rect, &inputs);
        assert_labels_disjoint(&output);
        assert_hit_targets(&output, rect);
        let layers: Vec<u8> = output.handles().map(|(_, h)| h.layer).collect();
        assert!(layers.iter().any(|layer| *layer >= 1));
        assert_eq!(output.seams[0].track, 0);
        assert_eq!(output.seams[1].track, 1);
        assert!(
            output.seams[1].band_rect.top() > output.seams[0].band_rect.top() + 1.0,
            "same-side seams must use distinct band tracks"
        );
    }

    #[test]
    fn vertex_endpoints_anchor_exactly_at_screen_edges() {
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0));
        let inputs = [
            input(Side::Left, 0.0, 1.0, "L-Top", "L-Bottom"),
            input(Side::Right, 0.0, 1.0, "R-Top", "R-Bottom"),
            input(Side::Top, 0.0, 1.0, "T-Left", "T-Right"),
            input(Side::Bottom, 0.0, 1.0, "B-Left", "B-Right"),
        ];
        let output = layout(rect, &inputs);
        for seam in &output.seams {
            let start = &seam.start_handle;
            let end = &seam.end_handle;
            assert!(start.is_at_edge_vertex);
            assert!(end.is_at_edge_vertex);
            assert_eq!(start.true_along, 0.0);
            assert_eq!(end.true_along, 1.0);
            match seam.start_handle.side {
                Side::Left => {
                    assert_eq!(start.tick_line[0], pos2(rect.left(), rect.top()));
                    assert_eq!(end.tick_line[0], pos2(rect.left(), rect.bottom()));
                }
                Side::Right => {
                    assert_eq!(start.tick_line[0], pos2(rect.right(), rect.top()));
                    assert_eq!(end.tick_line[0], pos2(rect.right(), rect.bottom()));
                }
                Side::Top => {
                    assert_eq!(start.tick_line[0], pos2(rect.left(), rect.top()));
                    assert_eq!(end.tick_line[0], pos2(rect.right(), rect.top()));
                }
                Side::Bottom => {
                    assert_eq!(start.tick_line[0], pos2(rect.left(), rect.bottom()));
                    assert_eq!(end.tick_line[0], pos2(rect.right(), rect.bottom()));
                }
            }
            assert!(start.grip_rect.contains(start.anchor));
            assert!(end.grip_rect.contains(end.anchor));
            assert!(
                start.label_guide.is_some(),
                "corner labels moved inward need a guide line"
            );
            assert!(end.label_guide.is_some());
        }
        assert_labels_disjoint(&output);
    }

    #[test]
    fn measured_label_sizes_keep_left_right_ticks_clear_of_chips() {
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0));
        let inputs = [
            SeamLayoutInput {
                label_start_size: Some(vec2(92.0, LABEL_HEIGHT)),
                label_end_size: Some(vec2(76.0, LABEL_HEIGHT)),
                ..input(Side::Left, 0.2, 0.8, "Left top", "Left bottom")
            },
            SeamLayoutInput {
                label_start_size: Some(vec2(92.0, LABEL_HEIGHT)),
                label_end_size: Some(vec2(76.0, LABEL_HEIGHT)),
                ..input(Side::Right, 0.2, 0.8, "Right top", "Right bottom")
            },
        ];
        let output = layout(rect, &inputs);
        for (_, handle) in output.handles() {
            let tick_bounds = Rect::from_min_max(
                pos2(
                    handle.tick_line[0].x.min(handle.tick_line[1].x),
                    handle.tick_line[0].y.min(handle.tick_line[1].y),
                ),
                pos2(
                    handle.tick_line[0].x.max(handle.tick_line[1].x),
                    handle.tick_line[0].y.max(handle.tick_line[1].y),
                ),
            );
            let gap = match handle.side {
                Side::Left => handle.label_rect.left() - tick_bounds.right(),
                Side::Right => tick_bounds.left() - handle.label_rect.right(),
                Side::Top => handle.label_rect.top() - tick_bounds.bottom(),
                Side::Bottom => tick_bounds.top() - handle.label_rect.bottom(),
            };
            assert!(gap >= 4.0, "tick/label gap {gap} too small");
        }
    }

    #[test]
    fn top_labels_avoid_the_action_bar() {
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0));
        let avoid = Rect::from_min_size(pos2(400.0, 12.0), vec2(480.0, 48.0));
        let inputs = [
            input(Side::Top, 0.42, 0.58, "T-Left", "T-Right"),
            input(Side::Bottom, 0.42, 0.58, "B-Left", "B-Right"),
        ];
        let output = layout_output(rect, &inputs, Some(avoid));
        let mut checked = 0;
        for (_, handle) in output.handles() {
            if handle.side == Side::Top {
                checked += 1;
                assert!(
                    !overlaps(avoid.expand(4.0), handle.label_rect),
                    "top label overlaps action bar: {:?}",
                    handle.label_rect
                );
                assert!(handle.layer >= 1, "bar avoidance must push labels inward");
            }
        }
        assert_eq!(checked, 2);
    }

    #[test]
    fn close_endpoints_shift_outward_and_stay_disjoint() {
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0));
        let inputs = [input(Side::Bottom, 0.48, 0.52, "B-Left", "B-Right")];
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
            input(Side::Left, 0.0, 1.0, "L-Top", "L-Bottom"),
            input(Side::Top, 0.0, 1.0, "T-Left", "T-Right"),
        ];
        let output = layout(rect, &inputs);
        let left = output.hit_test(rect, pos2(10.0, 20.0)).expect("left hit");
        assert_eq!(left.0, 0);
        assert_eq!(left.1, HandleKind::Start);
        let top = output.hit_test(rect, pos2(20.0, 10.0)).expect("top hit");
        assert_eq!(top.0, 1);
        assert_eq!(top.1, HandleKind::Start);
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
                    active,
                    hovered,
                    ..input(Side::Top, 0.2, 0.8, "T-Left", "T-Right")
                },
                input(Side::Top, 0.2, 0.8, "T-Left", "T-Right"),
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

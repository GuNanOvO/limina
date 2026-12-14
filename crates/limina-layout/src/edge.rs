//! Shared output-edge geometry.

use limina_proto::{OutputAnnounce, Side};

/// Shared perpendicular extent of two outputs that touch on `side`.
/// Returns global coordinates on the perpendicular axis. A two-pixel seam
/// tolerance absorbs compositor rounding; no overlap means the outputs are
/// diagonal neighbours and cannot be crossed directly.
pub fn edge_overlap(from: &OutputAnnounce, side: Side, to: &OutputAnnounce) -> Option<(i32, i32)> {
    const TOLERANCE: i32 = 2;
    let from_right = from.x + i32::from(from.width);
    let from_bottom = from.y + i32::from(from.height);
    let to_right = to.x + i32::from(to.width);
    let to_bottom = to.y + i32::from(to.height);
    let (touches, from_start, from_end, to_start, to_end) = match side {
        Side::Right => (
            (to.x - from_right).abs() <= TOLERANCE,
            from.y,
            from_bottom,
            to.y,
            to_bottom,
        ),
        Side::Left => (
            (from.x - to_right).abs() <= TOLERANCE,
            from.y,
            from_bottom,
            to.y,
            to_bottom,
        ),
        Side::Bottom => (
            (to.y - from_bottom).abs() <= TOLERANCE,
            from.x,
            from_right,
            to.x,
            to_right,
        ),
        Side::Top => (
            (from.y - to_bottom).abs() <= TOLERANCE,
            from.x,
            from_right,
            to.x,
            to_right,
        ),
    };
    if !touches {
        return None;
    }
    let start = from_start.max(to_start);
    let end = from_end.min(to_end);
    (end > start).then_some((start, end))
}

/// Perpendicular projection overlap of two outputs, ignoring any gap along
/// `side`. Used when an intermediate node is skipped or removed and the
/// survivors were never adjacent.
pub(crate) fn perpendicular_overlap(
    from: &OutputAnnounce,
    side: Side,
    to: &OutputAnnounce,
) -> Option<(i32, i32)> {
    let (from_start, from_end, to_start, to_end) = match side {
        Side::Left | Side::Right => (
            from.y,
            from.y + i32::from(from.height),
            to.y,
            to.y + i32::from(to.height),
        ),
        Side::Top | Side::Bottom => (
            from.x,
            from.x + i32::from(from.width),
            to.x,
            to.x + i32::from(to.width),
        ),
    };
    let start = from_start.max(to_start);
    let end = from_end.min(to_end);
    (end > start).then_some((start, end))
}

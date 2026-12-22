//! Pending edge-coordinate tracking for live compositor position updates.
//!
//! The compositor reports the real cursor position while a push barrier or
//! dwell is waiting, so commit-time seam resolution uses the final crossing
//! point rather than the first edge-contact point.

use limina_proto::Side;

use crate::runtime::edge::EdgeCoordinator;

/// Update the coordinate of any pending edge action that belongs to this
/// output side.
pub(crate) fn on_edge_position(
    edge: &mut EdgeCoordinator,
    output: u16,
    side: Side,
    along: u16,
    position: Option<i32>,
) {
    let update = |pending_output: u16,
                  pending_side: Side,
                  pending_along: &mut u16,
                  pending_position: &mut Option<i32>| {
        if pending_output != output || pending_side != side {
            return;
        }
        *pending_along = along;
        if position.is_some() {
            *pending_position = position;
        }
    };
    if let Some(pending) = edge.pending_edge.as_mut() {
        update(
            pending.output,
            pending.side,
            &mut pending.along,
            &mut pending.position,
        );
    }
    if let Some(pending) = edge.pending_push.as_mut() {
        update(
            pending.output,
            pending.side,
            &mut pending.along,
            &mut pending.position,
        );
    }
    if let Some(pending) = edge.pending_remote_push.as_mut() {
        update(
            pending.output,
            pending.side,
            &mut pending.along,
            &mut pending.position,
        );
    }
    if edge
        .handoff_probe
        .as_ref()
        .is_some_and(|(_, _, probe_output, probe_side)| {
            *probe_output == output && *probe_side == side
        })
    {
        edge.handoff_probe_edge = Some((output, side, along, position));
    }
}

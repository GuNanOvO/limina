//! Pure cross-screen calibration ray propagation.
//!
//! A ray is the normalized coordinate that a pointer would occupy on a target
//! output after crossing same-host output adjacency and calibrated topology
//! seams. Propagation ends at protected dead zones and is cycle-safe.

use std::collections::{HashMap, HashSet, VecDeque};

use limina_proto::{OutputAnnounce, PeerId, SeamEnd, SeamKey, Side, TopologyEdge};

/// Highest normalized coordinate on an output edge.
pub const NORM_MAX: u16 = 1000;

/// Normalized calibration range for one seam. `u0..=u1` is measured on the
/// canonical first endpoint of the [`SeamKey`] and `v0..=v1` on the second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RayRange {
    pub u0: u16,
    pub u1: u16,
    pub v0: u16,
    pub v1: u16,
}

/// Active pointer and the output that owns it, in normalized coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivePointer {
    pub owner_peer: PeerId,
    pub owner_output: u16,
    pub x_norm: u16,
    pub y_norm: u16,
}

/// Ray coordinates reaching one target screen, sorted and deduplicated.
/// Horizontal rays are normalized y values; vertical rays are normalized x
/// values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenRays {
    pub horizontal: Vec<u16>,
    pub vertical: Vec<u16>,
}

const FULL_RANGE: RayRange = RayRange {
    u0: 0,
    u1: NORM_MAX,
    v0: 0,
    v1: NORM_MAX,
};

/// Two-pixel seam tolerance, matching the shared output geometry helpers.
const TOUCH_TOLERANCE: i64 = 2;

#[derive(Clone, Copy)]
enum Axis {
    Horizontal,
    Vertical,
}

impl Axis {
    const fn accepts(self, side: Side) -> bool {
        match self {
            Self::Horizontal => matches!(side, Side::Left | Side::Right),
            Self::Vertical => matches!(side, Side::Top | Side::Bottom),
        }
    }
}

/// Propagate the active pointer across same-host output adjacency and
/// topology seams, returning the rays that reach the target screen.
pub fn screen_rays(
    edges: &[TopologyEdge],
    drafts: &HashMap<SeamKey, RayRange>,
    layouts: &HashMap<PeerId, Vec<OutputAnnounce>>,
    pointer: &ActivePointer,
    target_peer: PeerId,
    target_output: u16,
) -> ScreenRays {
    let propagator = Propagator {
        edges,
        drafts,
        layouts,
        target_peer,
        target_output,
    };
    let mut horizontal = propagator.rays(
        Axis::Horizontal,
        pointer.owner_peer,
        pointer.owner_output,
        pointer.y_norm,
    );
    let mut vertical = propagator.rays(
        Axis::Vertical,
        pointer.owner_peer,
        pointer.owner_output,
        pointer.x_norm,
    );
    horizontal.sort_unstable();
    horizontal.dedup();
    vertical.sort_unstable();
    vertical.dedup();
    ScreenRays {
        horizontal,
        vertical,
    }
}

struct Propagator<'a> {
    edges: &'a [TopologyEdge],
    drafts: &'a HashMap<SeamKey, RayRange>,
    layouts: &'a HashMap<PeerId, Vec<OutputAnnounce>>,
    target_peer: PeerId,
    target_output: u16,
}

impl Propagator<'_> {
    fn rays(&self, axis: Axis, seed_peer: PeerId, seed_output: u16, seed_coord: u16) -> Vec<u16> {
        let mut rays = Vec::new();
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        visited.insert((seed_peer, seed_output));
        if (seed_peer, seed_output) == (self.target_peer, self.target_output) {
            rays.push(seed_coord);
        }
        queue.push_back((seed_peer, seed_output, seed_coord));

        while let Some((peer, output, coord)) = queue.pop_front() {
            for edge in self.edges {
                if edge.from != peer || edge.from_output != output || !axis.accepts(edge.side) {
                    continue;
                }
                let from_end = SeamEnd {
                    peer,
                    output,
                    side: edge.side,
                };
                let to_end = SeamEnd {
                    peer: edge.to,
                    output: edge.to_output,
                    side: edge.side.opposite(),
                };
                let key = SeamKey::new(from_end, to_end);
                let range = self.drafts.get(&key).copied().unwrap_or(FULL_RANGE);
                let (from_range, to_range) = side_ranges(&key, from_end, range);
                let Some(mapped) = map_coordinate(coord, from_range, to_range) else {
                    continue;
                };
                enqueue(
                    &mut visited,
                    &mut queue,
                    &mut rays,
                    (edge.to, edge.to_output),
                    mapped,
                    self.target_peer,
                    self.target_output,
                );
            }

            let Some(outputs) = self.layouts.get(&peer) else {
                continue;
            };
            let Some(current) = outputs.iter().find(|candidate| candidate.id == output) else {
                continue;
            };
            for neighbor in outputs {
                if neighbor.id == output {
                    continue;
                }
                let Some(mapped) = same_host_coordinate(axis, current, coord, neighbor) else {
                    continue;
                };
                enqueue(
                    &mut visited,
                    &mut queue,
                    &mut rays,
                    (peer, neighbor.id),
                    mapped,
                    self.target_peer,
                    self.target_output,
                );
            }
        }
        rays
    }
}

fn enqueue(
    visited: &mut HashSet<(PeerId, u16)>,
    queue: &mut VecDeque<(PeerId, u16, u16)>,
    rays: &mut Vec<u16>,
    node: (PeerId, u16),
    coord: u16,
    target_peer: PeerId,
    target_output: u16,
) {
    if !visited.insert(node) {
        return;
    }
    if node == (target_peer, target_output) {
        rays.push(coord);
    }
    queue.push_back((node.0, node.1, coord));
}

fn side_ranges(key: &SeamKey, from: SeamEnd, range: RayRange) -> ((u16, u16), (u16, u16)) {
    if key.first == from {
        ((range.u0, range.u1), (range.v0, range.v1))
    } else {
        ((range.v0, range.v1), (range.u0, range.u1))
    }
}

fn map_coordinate(coord: u16, from: (u16, u16), to: (u16, u16)) -> Option<u16> {
    let (from_start, from_end) = from;
    let (to_start, to_end) = to;
    if from_start >= from_end || to_start > to_end {
        return None;
    }
    if coord < from_start || coord > from_end {
        return None;
    }
    let numerator = i64::from(coord - from_start) * i64::from(to_end - to_start);
    let denominator = i64::from(from_end - from_start);
    let mapped = i64::from(to_start) + (numerator + denominator / 2) / denominator;
    Some(mapped.clamp(0, i64::from(NORM_MAX)) as u16)
}

fn same_host_coordinate(
    axis: Axis,
    current: &OutputAnnounce,
    coord: u16,
    neighbor: &OutputAnnounce,
) -> Option<u16> {
    if current.width == 0 || current.height == 0 || neighbor.width == 0 || neighbor.height == 0 {
        return None;
    }
    let (
        current_cross_start,
        current_cross_extent,
        current_perp_start,
        current_perp_extent,
        neighbor_cross_start,
        neighbor_cross_extent,
        neighbor_perp_start,
        neighbor_perp_extent,
    ) = match axis {
        Axis::Horizontal => (
            i64::from(current.x),
            i64::from(current.width),
            i64::from(current.y),
            i64::from(current.height),
            i64::from(neighbor.x),
            i64::from(neighbor.width),
            i64::from(neighbor.y),
            i64::from(neighbor.height),
        ),
        Axis::Vertical => (
            i64::from(current.y),
            i64::from(current.height),
            i64::from(current.x),
            i64::from(current.width),
            i64::from(neighbor.y),
            i64::from(neighbor.height),
            i64::from(neighbor.x),
            i64::from(neighbor.width),
        ),
    };

    let touches = ((neighbor_cross_start - (current_cross_start + current_cross_extent)).abs()
        <= TOUCH_TOLERANCE)
        || ((current_cross_start - (neighbor_cross_start + neighbor_cross_extent)).abs()
            <= TOUCH_TOLERANCE);
    if !touches {
        return None;
    }

    let overlap_start = current_perp_start.max(neighbor_perp_start);
    let overlap_end =
        (current_perp_start + current_perp_extent).min(neighbor_perp_start + neighbor_perp_extent);
    if overlap_start >= overlap_end {
        return None;
    }

    let normalized = i64::from(coord.min(NORM_MAX));
    let offset = (normalized * current_perp_extent + i64::from(NORM_MAX) / 2) / i64::from(NORM_MAX);
    let point = current_perp_start + offset;
    if point < neighbor_perp_start || point > neighbor_perp_start + neighbor_perp_extent {
        return None;
    }

    let mapped = ((point - neighbor_perp_start) * i64::from(NORM_MAX) + neighbor_perp_extent / 2)
        / neighbor_perp_extent;
    Some(mapped.clamp(0, i64::from(NORM_MAX)) as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(id: u8) -> PeerId {
        PeerId([id; 16])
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

    fn link(
        from: PeerId,
        from_output: u16,
        side: Side,
        to: PeerId,
        to_output: u16,
    ) -> [TopologyEdge; 2] {
        [
            TopologyEdge {
                from,
                side,
                to,
                from_output,
                to_output,
            },
            TopologyEdge {
                from: to,
                side: side.opposite(),
                to: from,
                from_output: to_output,
                to_output: from_output,
            },
        ]
    }

    fn edges(pairs: &[[TopologyEdge; 2]]) -> Vec<TopologyEdge> {
        pairs.iter().flatten().copied().collect()
    }

    fn seam_key(first: (PeerId, u16, Side), second: (PeerId, u16, Side)) -> SeamKey {
        SeamKey::new(
            SeamEnd {
                peer: first.0,
                output: first.1,
                side: first.2,
            },
            SeamEnd {
                peer: second.0,
                output: second.1,
                side: second.2,
            },
        )
    }

    fn layouts(entries: &[(PeerId, Vec<OutputAnnounce>)]) -> HashMap<PeerId, Vec<OutputAnnounce>> {
        entries.iter().cloned().collect()
    }

    fn active(owner_peer: PeerId, owner_output: u16, x_norm: u16, y_norm: u16) -> ActivePointer {
        ActivePointer {
            owner_peer,
            owner_output,
            x_norm,
            y_norm,
        }
    }

    #[test]
    fn local_dual_screen_propagates_with_continuous_geometry() {
        let a = peer(1);
        let layouts = layouts(&[(
            a,
            vec![output(0, 0, 0, 1920, 1080), output(1, 1920, 0, 1920, 1080)],
        )]);
        let drafts = HashMap::new();
        let edges = Vec::new();

        let pointer = active(a, 0, 500, 250);
        let owner = screen_rays(&edges, &drafts, &layouts, &pointer, a, 0);
        assert_eq!(
            owner,
            ScreenRays {
                horizontal: vec![250],
                vertical: vec![500],
            }
        );

        let other = screen_rays(&edges, &drafts, &layouts, &pointer, a, 1);
        assert_eq!(other.horizontal, vec![250]);
        assert!(other.vertical.is_empty());

        // The same-host link is traversable in the opposite direction.
        let pointer = active(a, 1, 500, 750);
        let left = screen_rays(&edges, &drafts, &layouts, &pointer, a, 0);
        assert_eq!(left.horizontal, vec![750]);
        assert!(left.vertical.is_empty());
    }

    #[test]
    fn left_right_single_hop_crosses_peer_edge() {
        let (a, b) = (peer(1), peer(2));
        let edges = edges(&[link(a, 0, Side::Right, b, 0)]);
        let layouts = layouts(&[
            (a, vec![output(0, 0, 0, 1920, 1080)]),
            (b, vec![output(0, 0, 0, 1920, 1080)]),
        ]);
        let drafts = HashMap::new();

        let pointer = active(a, 0, 400, 640);
        let right = screen_rays(&edges, &drafts, &layouts, &pointer, b, 0);
        assert_eq!(right.horizontal, vec![640]);
        assert!(right.vertical.is_empty());

        // The reciprocal edge carries the ray back across the left side.
        let pointer = active(b, 0, 400, 222);
        let left = screen_rays(&edges, &drafts, &layouts, &pointer, a, 0);
        assert_eq!(left.horizontal, vec![222]);
        assert!(left.vertical.is_empty());
    }

    #[test]
    fn asymmetric_seam_range_maps_both_directions() {
        let (a, b) = (peer(1), peer(2));
        let edges = edges(&[link(a, 0, Side::Right, b, 0)]);
        let key = seam_key((a, 0, Side::Right), (b, 0, Side::Left));
        let drafts = HashMap::from([(
            key,
            RayRange {
                u0: 200,
                u1: 800,
                v0: 0,
                v1: 1000,
            },
        )]);
        let layouts = HashMap::new();

        let a_to_b = screen_rays(&edges, &drafts, &layouts, &active(a, 0, 0, 350), b, 0);
        assert_eq!(a_to_b.horizontal, vec![250]);

        let b_to_a = screen_rays(&edges, &drafts, &layouts, &active(b, 0, 0, 750), a, 0);
        assert_eq!(b_to_a.horizontal, vec![650]);

        assert_eq!(
            screen_rays(&edges, &drafts, &layouts, &active(a, 0, 0, 200), b, 0).horizontal,
            vec![0]
        );
        assert_eq!(
            screen_rays(&edges, &drafts, &layouts, &active(a, 0, 0, 800), b, 0).horizontal,
            vec![1000]
        );
    }

    #[test]
    fn dead_zone_blocks_mapping_but_keeps_inclusive_edges() {
        let (a, b) = (peer(1), peer(2));
        let edges = edges(&[link(a, 0, Side::Right, b, 0)]);
        let key = seam_key((a, 0, Side::Right), (b, 0, Side::Left));
        let drafts = HashMap::from([(
            key,
            RayRange {
                u0: 200,
                u1: 800,
                v0: 100,
                v1: 900,
            },
        )]);
        let layouts = HashMap::new();

        for coord in [0, 199, 801, 1000] {
            let rays = screen_rays(&edges, &drafts, &layouts, &active(a, 0, 0, coord), b, 0);
            assert!(
                rays.horizontal.is_empty(),
                "coord {coord} should be blocked"
            );
        }

        assert_eq!(
            screen_rays(&edges, &drafts, &layouts, &active(a, 0, 0, 200), b, 0).horizontal,
            vec![100]
        );
        assert_eq!(
            screen_rays(&edges, &drafts, &layouts, &active(a, 0, 0, 800), b, 0).horizontal,
            vec![900]
        );

        for coord in [99, 901] {
            let rays = screen_rays(&edges, &drafts, &layouts, &active(b, 0, 0, coord), a, 0);
            assert!(
                rays.horizontal.is_empty(),
                "reverse coord {coord} should be blocked"
            );
        }
        let reverse = screen_rays(&edges, &drafts, &layouts, &active(b, 0, 0, 500), a, 0);
        assert_eq!(reverse.horizontal, vec![500]);
    }

    #[test]
    fn three_screen_row_chain_crosses_two_peer_edges() {
        let (a, b, c) = (peer(1), peer(2), peer(3));
        let edges = edges(&[link(a, 0, Side::Right, b, 0), link(b, 0, Side::Right, c, 0)]);
        let drafts = HashMap::new();
        let layouts = HashMap::new();
        let pointer = active(a, 0, 0, 400);

        let rays = screen_rays(&edges, &drafts, &layouts, &pointer, c, 0);
        assert_eq!(rays.horizontal, vec![400]);
        assert!(rays.vertical.is_empty());
    }

    #[test]
    fn l_shaped_three_screen_propagation_stays_on_axis() {
        let (a, b, c) = (peer(1), peer(2), peer(3));
        let edges = edges(&[
            link(a, 0, Side::Right, b, 0),
            link(b, 0, Side::Bottom, c, 0),
        ]);
        let drafts = HashMap::new();
        let layouts = HashMap::new();
        let pointer = active(b, 0, 300, 700);

        let left = screen_rays(&edges, &drafts, &layouts, &pointer, a, 0);
        assert_eq!(left.horizontal, vec![700]);
        assert!(left.vertical.is_empty());

        let below = screen_rays(&edges, &drafts, &layouts, &pointer, c, 0);
        assert!(below.horizontal.is_empty());
        assert_eq!(below.vertical, vec![300]);

        let center = screen_rays(&edges, &drafts, &layouts, &pointer, b, 0);
        assert_eq!(
            center,
            ScreenRays {
                horizontal: vec![700],
                vertical: vec![300],
            }
        );
    }

    #[test]
    fn ring_topology_terminates_without_duplicate_rays() {
        let (a, b, c, d) = (peer(1), peer(2), peer(3), peer(4));
        let edges = edges(&[
            link(a, 0, Side::Right, b, 0),
            link(b, 0, Side::Right, c, 0),
            link(c, 0, Side::Right, d, 0),
            link(d, 0, Side::Right, a, 0),
        ]);
        let drafts = HashMap::new();
        let layouts = HashMap::new();
        let pointer = active(a, 0, 0, 500);

        let rays = screen_rays(&edges, &drafts, &layouts, &pointer, c, 0);
        assert_eq!(rays.horizontal, vec![500]);

        let owner = screen_rays(&edges, &drafts, &layouts, &pointer, a, 0);
        assert_eq!(owner.horizontal, vec![500]);
    }

    #[test]
    fn same_host_dual_screen_connects_on_to_remote_screen() {
        let (a, b) = (peer(1), peer(2));
        let layouts = layouts(&[
            (
                a,
                vec![output(0, 0, 0, 1920, 1080), output(1, 1920, 0, 1920, 1080)],
            ),
            (b, vec![output(0, 0, 0, 1920, 1080)]),
        ]);
        let edges = edges(&[link(a, 1, Side::Right, b, 0)]);
        let key = seam_key((a, 1, Side::Right), (b, 0, Side::Left));
        let drafts = HashMap::from([(
            key,
            RayRange {
                u0: 200,
                u1: 800,
                v0: 0,
                v1: 1000,
            },
        )]);
        let pointer = active(a, 0, 600, 350);

        let local = screen_rays(&edges, &drafts, &layouts, &pointer, a, 1);
        assert_eq!(local.horizontal, vec![350]);
        assert!(local.vertical.is_empty());

        // The seam is checked on A/1, not on the pointer owner A/0.
        let remote = screen_rays(&edges, &drafts, &layouts, &pointer, b, 0);
        assert_eq!(remote.horizontal, vec![250]);
        assert!(remote.vertical.is_empty());
    }

    #[test]
    fn missing_and_invalid_data_do_not_panic() {
        let (a, b) = (peer(1), peer(2));
        let pointer = active(a, 0, 500, 500);
        let no_edges = Vec::new();
        let no_drafts = HashMap::new();
        let no_layouts = HashMap::new();

        let owner = screen_rays(&no_edges, &no_drafts, &no_layouts, &pointer, a, 0);
        assert_eq!(
            owner,
            ScreenRays {
                horizontal: vec![500],
                vertical: vec![500],
            }
        );

        let edges = edges(&[link(a, 0, Side::Right, b, 0)]);
        let remote = screen_rays(&edges, &no_drafts, &no_layouts, &pointer, b, 0);
        assert_eq!(remote.horizontal, vec![500]);

        let key = seam_key((a, 0, Side::Right), (b, 0, Side::Left));
        for range in [
            RayRange {
                u0: 800,
                u1: 200,
                v0: 0,
                v1: 1000,
            },
            RayRange {
                u0: 500,
                u1: 500,
                v0: 0,
                v1: 1000,
            },
            RayRange {
                u0: 0,
                u1: 1000,
                v0: 900,
                v1: 100,
            },
        ] {
            let drafts = HashMap::from([(key.clone(), range)]);
            let rays = screen_rays(&edges, &drafts, &no_layouts, &pointer, b, 0);
            assert!(
                rays.horizontal.is_empty(),
                "invalid range {range:?} must not map"
            );
        }

        let layouts = layouts(&[(
            a,
            vec![
                output(0, 0, 0, 0, 0),
                output(1, 1, 1, 0, 0),
                output(2, i32::MAX, i32::MAX, u16::MAX, u16::MAX),
            ],
        )]);
        let rays = screen_rays(&no_edges, &no_drafts, &layouts, &pointer, a, 1);
        assert!(rays.horizontal.is_empty());
        assert!(rays.vertical.is_empty());

        let self_edge = vec![TopologyEdge {
            from: a,
            side: Side::Right,
            to: a,
            from_output: 0,
            to_output: 0,
        }];
        let rays = screen_rays(&self_edge, &no_drafts, &no_layouts, &pointer, a, 0);
        assert_eq!(
            rays,
            ScreenRays {
                horizontal: vec![500],
                vertical: vec![500],
            }
        );
    }
}

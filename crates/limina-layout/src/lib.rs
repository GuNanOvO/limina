//! N-machine layout graph and edge resolution.
//! Layout is advisory: it maps a controller-side edge to a peer/output. It
//! never grants focus; the session state machine still owns that decision.

#![forbid(unsafe_code)]

pub use limina_proto::{
    LayoutAnnounce, LayoutEdge, NodePresence, OutputAnnounce, PeerId, Side, TopologyAnnounce,
    TopologyEdge, TopologyNode,
};

pub mod calibration;
mod edge;
mod layout;
pub mod ray;
mod topology;

pub use calibration::*;
pub use edge::*;
pub use layout::*;
pub use ray::*;
pub use topology::*;

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(value: u8) -> PeerId {
        PeerId([value; 16])
    }

    fn output(id: u16) -> OutputAnnounce {
        OutputAnnounce {
            id,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }
    }

    fn edge(from: u16, side: Side, to: u8) -> LayoutEdge {
        LayoutEdge {
            from_output: from,
            side,
            to_peer: peer(to),
            to_output: 0,
        }
    }

    #[test]
    fn resolves_and_rejects_ambiguous_edges() {
        let mut layout = Layout::new();
        layout
            .apply(LayoutAnnounce {
                revision: 1,
                outputs: vec![output(0), output(1)],
                edges: vec![edge(0, Side::Right, 2), edge(1, Side::Left, 3)],
            })
            .expect("layout");
        assert_eq!(layout.resolve(0, Side::Right), Some((peer(2), 0)));
        assert_eq!(layout.resolve(1, Side::Left), Some((peer(3), 0)));
        assert_eq!(layout.resolve(1, Side::Right), None);
        assert_eq!(
            layout.apply(LayoutAnnounce {
                revision: 1,
                outputs: vec![output(0)],
                edges: Vec::new(),
            }),
            Err(LayoutError::StaleRevision)
        );
        layout
            .apply(LayoutAnnounce {
                revision: 2,
                outputs: vec![output(0)],
                edges: vec![edge(0, Side::Right, 2), edge(0, Side::Right, 3)],
            })
            .expect("two neighbours share a side");
        assert_eq!(layout.resolve_all(0, Side::Right).count(), 2);
        assert!(matches!(
            layout.apply(LayoutAnnounce {
                revision: 3,
                outputs: vec![output(0)],
                edges: vec![edge(0, Side::Right, 2), edge(0, Side::Right, 2)],
            }),
            Err(LayoutError::DuplicateEdge { .. })
        ));
    }

    #[test]
    fn topology_edges_are_bilateral_and_project_locally() {
        let local = peer(1);
        let other = peer(2);
        let mut topology = Topology::empty(local, "one");
        topology.upsert_node(other, "two").expect("add");
        let announce = topology
            .set_edge(local, local, Side::Right, other)
            .expect("edge");
        assert_eq!(topology.edges().len(), 2);
        assert_eq!(
            topology
                .edges()
                .iter()
                .find(|edge| edge.from == other)
                .map(|edge| edge.side),
            Some(Side::Left)
        );
        let layout = topology.local_layout(local);
        assert_eq!(layout.edges.len(), 1);
        assert_eq!(layout.edges[0].to_peer, other);
        assert_eq!(layout.edges[0].side, Side::Right);
        assert_eq!(announce.author, local);
    }

    #[test]
    fn topology_reassigns_a_side_atomically() {
        let a = peer(1);
        let b = peer(2);
        let c = peer(3);
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("b");
        topology.upsert_node(c, "c").expect("c");
        topology.set_edge(a, a, Side::Right, b).expect("b edge");
        let announce = topology.set_edge(a, a, Side::Right, c).expect("c edge");
        assert_eq!(announce.edges.len(), 2);
        assert_eq!(topology.edges()[0].from, a);
        assert_eq!(topology.edges()[0].side, Side::Right);
        assert_eq!(topology.edges()[0].to, c);
        assert_eq!(topology.edges()[1].from, c);
        assert_eq!(topology.edges()[1].side, Side::Left);
    }

    #[test]
    fn topology_allows_multiple_edges_between_the_same_nodes() {
        let a = peer(1);
        let b = peer(2);
        let half = TopologyAnnounce {
            revision: 1,
            author: a,
            nodes: vec![
                TopologyNode {
                    peer: a,
                    name: "a".into(),
                    x: 0,
                    y: 0,

                    presence: Default::default(),
                    hidden_outputs: Vec::new(),
                },
                TopologyNode {
                    peer: b,
                    name: "b".into(),
                    x: 0,
                    y: 0,

                    presence: Default::default(),
                    hidden_outputs: Vec::new(),
                },
            ],
            edges: vec![TopologyEdge {
                from: a,
                side: Side::Right,
                to: b,

                from_output: 0,
                to_output: 0,
            }],
            aligned: false,
            alignments: Vec::new(),
        };
        assert!(matches!(
            Topology::from_announcement(half),
            Err(LayoutError::MissingReciprocal(..))
        ));

        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("add");
        topology.set_edge(a, a, Side::Right, b).expect("right");
        assert!(topology.set_edge(a, a, Side::Left, b).is_ok());
        assert_eq!(topology.edges().len(), 4);
    }

    #[test]
    fn topology_concurrent_revisions_converge_by_author() {
        let a = peer(1);
        let b = peer(2);
        let mut x = Topology::empty(a, "a");
        x.upsert_node(b, "b").expect("add");
        let mut y = x.clone();
        let from_x = x.set_edge(a, a, Side::Right, b).expect("x");
        let from_y = y.set_edge(b, b, Side::Right, a).expect("y");
        assert_eq!(from_x.revision, from_y.revision);
        // y's author id is larger, so both sides adopt it.
        x.apply(from_y).expect("adopt y");
        assert_eq!(x.edges(), y.edges());
        assert!(y.apply(from_x).is_err());
    }

    #[test]
    fn parses_edge_specs() {
        let edges = parse_edge_specs(&["0:right:01010101010101010101010101010101:0".to_owned()])
            .expect("parse");
        assert_eq!(edges[0].side, Side::Right);
        assert!(parse_edge_specs(&["0:diagonal:01:0".to_owned()]).is_err());
    }

    #[test]
    fn local_set_stamps_revisions() {
        let mut layout = Layout::new();
        layout
            .set(vec![output(0)], vec![edge(0, Side::Right, 2)])
            .expect("first");
        assert_eq!(layout.revision(), 1);
        layout.set(vec![output(0)], vec![]).expect("second");
        assert_eq!(layout.revision(), 2);
        assert_eq!(layout.announcement().revision, 2);
    }

    #[test]
    fn rejects_unknown_outputs() {
        let mut layout = Layout::new();
        assert_eq!(
            layout.apply(LayoutAnnounce {
                revision: 1,
                outputs: vec![output(0)],
                edges: vec![edge(1, Side::Left, 2)],
            }),
            Err(LayoutError::UnknownOutput(1))
        );
    }

    #[test]
    fn accepts_remote_output_ids() {
        let mut layout = Layout::new();
        layout
            .apply(LayoutAnnounce {
                revision: 1,
                outputs: vec![output(0)],
                edges: vec![LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: peer(2),
                    to_output: 7,
                }],
            })
            .expect("remote output ids are valid");
        assert_eq!(layout.resolve(0, Side::Right).map(|edge| edge.1), Some(7));
    }
}

#[cfg(test)]
mod overlap_tests {
    use super::*;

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

    #[test]
    fn shared_edge_reports_perpendicular_intersection() {
        let left = output(0, 0, 0, 1920, 1080);
        let right = output(1, 1920, 200, 1920, 1080);
        assert_eq!(edge_overlap(&left, Side::Right, &right), Some((200, 1080)));
        assert_eq!(edge_overlap(&right, Side::Left, &left), Some((200, 1080)));
        let below = output(2, 0, 1080, 1920, 1080);
        assert_eq!(edge_overlap(&left, Side::Bottom, &below), Some((0, 1920)));
    }

    #[test]
    fn return_mapping_inverts_proportional_portrait_ultrawide_scale() {
        let portrait = output(0, 0, 0, 1080, 1920);
        let ultrawide = output(1, 1080, 0, 3440, 1440);
        for step in 0..=20 {
            let target_y = i32::from(step as u16) * 1440 / 20;
            let expected = target_y * 1920 / 1440;
            let mapped = map_overlap_position(&portrait, Side::Right, &ultrawide, target_y)
                .expect("portrait/ultrawide overlap");
            assert!(
                (mapped - expected).abs() <= 1,
                "step {step}: target y {target_y} mapped to {mapped}, expected {expected}"
            );
        }
    }

    #[test]
    fn return_mapping_preserves_vertical_offset_and_clamps_outside_overlap() {
        let upper = output(0, 0, 200, 1920, 1080);
        let lower = output(1, 1920, 0, 1920, 1080);
        for step in 0..=20 {
            let target_y = i32::from(step as u16) * 1080 / 20;
            let expected = 200 + target_y.clamp(0, 1080);
            let mapped = map_overlap_position(&upper, Side::Right, &lower, target_y)
                .expect("offset screens overlap");
            assert!(
                (mapped - expected).abs() <= 1,
                "step {step}: target y {target_y} mapped to {mapped}, expected {expected}"
            );
        }
        assert_eq!(
            map_overlap_position(&upper, Side::Right, &lower, 2000),
            Some(1280)
        );
        assert_eq!(
            map_overlap_position(&lower, Side::Left, &upper, -50),
            Some(0)
        );
    }

    #[test]
    fn return_mapping_round_trips_one_hundred_times_without_drift() {
        let portrait = output(0, 0, 0, 1080, 1920);
        let ultrawide = output(1, 1080, 0, 3440, 1440);
        let mut target_y = 700;
        for step in 0..100 {
            let source_y = map_overlap_position(&portrait, Side::Right, &ultrawide, target_y)
                .expect("forward");
            let back =
                map_overlap_position(&ultrawide, Side::Left, &portrait, source_y).expect("back");
            assert!(
                (back - target_y).abs() <= 2,
                "round trip {step}: {target_y} -> {source_y} -> {back}"
            );
            target_y = back;
        }
        assert_eq!(target_y, 700);
    }

    #[test]
    fn return_mapping_handles_horizontal_overlap() {
        let upper = output(0, 0, 0, 1920, 1080);
        let lower = output(1, 200, 1080, 1920, 1080);
        for step in 0..=20 {
            let target_x = 200 + i32::from(step as u16) * 1920 / 20;
            let expected = target_x - 200;
            let mapped = map_overlap_position(&upper, Side::Bottom, &lower, target_x)
                .expect("horizontal overlap");
            assert!(
                (mapped - expected).abs() <= 1,
                "step {step}: target x {target_x} mapped to {mapped}, expected {expected}"
            );
        }
    }

    #[test]
    fn diagonal_or_detached_outputs_do_not_share_an_edge() {
        let left = output(0, 0, 0, 1920, 1080);
        let diagonal = output(1, 1920, 1081, 1920, 1080);
        assert_eq!(edge_overlap(&left, Side::Right, &diagonal), None);
        let detached = output(2, 1930, 0, 1920, 1080);
        assert_eq!(edge_overlap(&left, Side::Right, &detached), None);
    }
}

#[cfg(test)]
mod position_edges_tests {
    use super::*;

    fn peer(value: u8) -> PeerId {
        PeerId([value; 16])
    }

    fn setup() -> (Topology, PeerId, PeerId) {
        let a = peer(1);
        let b = peer(2);
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("add b");
        (topology, a, b)
    }

    fn sync(topology: &mut Topology, a: PeerId, b: PeerId) {
        topology
            .sync_edges_from_positions(a, &[(a, 1000, 800), (b, 1000, 800)])
            .expect("sync");
    }

    fn sides(topology: &Topology) -> Vec<(u8, Side, u8)> {
        let mut sides: Vec<(u8, Side, u8)> = topology
            .edges()
            .iter()
            .map(|edge| (edge.from.0[0], edge.side, edge.to.0[0]))
            .collect();
        sides.sort_by_key(|edge| (edge.0, edge.1 as u8));
        sides
    }

    #[test]
    fn derives_all_four_cardinal_directions() {
        for (dx, dy, expected) in [
            (1100, 0, vec![(1, Side::Right, 2), (2, Side::Left, 1)]),
            (-1100, 0, vec![(1, Side::Left, 2), (2, Side::Right, 1)]),
            (0, 900, vec![(1, Side::Bottom, 2), (2, Side::Top, 1)]),
            (0, -900, vec![(1, Side::Top, 2), (2, Side::Bottom, 1)]),
        ] {
            let (mut topology, a, b) = setup();
            topology.set_position(a, a, 0, 0).expect("a");
            topology.set_position(a, b, dx, dy).expect("b");
            sync(&mut topology, a, b);
            assert_eq!(sides(&topology), expected, "delta {dx},{dy}");
        }
    }

    #[test]
    fn moving_a_node_replaces_the_old_edge() {
        let (mut topology, a, b) = setup();
        topology.set_position(a, a, 0, 0).expect("a");
        topology.set_position(a, b, 1100, 0).expect("right");
        sync(&mut topology, a, b);
        assert_eq!(sides(&topology).len(), 2);

        topology.set_position(a, b, -1100, 0).expect("left");
        sync(&mut topology, a, b);
        assert_eq!(
            sides(&topology),
            vec![(1, Side::Left, 2), (2, Side::Right, 1)]
        );
    }

    #[test]
    fn three_nodes_form_a_symmetric_chain() {
        let a = peer(1);
        let b = peer(2);
        let c = peer(3);
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("b");
        topology.upsert_node(c, "c").expect("c");
        topology.set_position(a, a, 0, 0).expect("a");
        topology.set_position(a, b, 1100, 0).expect("b");
        topology.set_position(a, c, 2200, 0).expect("c");
        topology
            .sync_edges_from_positions(a, &[(a, 1000, 800), (b, 1000, 800), (c, 1000, 800)])
            .expect("sync");
        assert_eq!(
            sides(&topology),
            vec![
                (1, Side::Right, 2),
                (2, Side::Left, 1),
                (2, Side::Right, 3),
                (3, Side::Left, 2),
            ]
        );
    }

    #[test]
    fn diagonal_nodes_have_no_edge() {
        let (mut topology, a, b) = setup();
        topology.set_position(a, a, 0, 0).expect("a");
        topology.set_position(a, b, 1100, 900).expect("b");
        sync(&mut topology, a, b);
        assert!(sides(&topology).is_empty());
    }
    #[test]
    fn topology_presence_keeps_home_and_projects_per_output_edges() {
        let local = peer(1);
        let other = peer(2);
        let mut topology = Topology::empty(local, "one");
        topology.upsert_node(other, "two").expect("add");
        topology
            .set_edge_outputs(local, local, 1, Side::Right, other, 2)
            .expect("edge");
        topology
            .set_presence(other, NodePresence::Away)
            .expect("away")
            .expect("changed");
        assert_eq!(topology.nodes().len(), 2);
        assert_eq!(topology.presence(other), Some(NodePresence::Away));

        let outputs = vec![
            OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            },
            OutputAnnounce {
                id: 1,
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            },
        ];
        let away_layout = topology.local_layout_with_outputs(local, &outputs);
        assert!(
            away_layout.edges.is_empty(),
            "away nodes stay in the home graph but are not routable"
        );
        topology
            .set_presence(other, NodePresence::Active)
            .expect("resume")
            .expect("changed");
        let layout = topology.local_layout_with_outputs(local, &outputs);
        assert_eq!(layout.edges.len(), 1);
        assert_eq!(layout.edges[0].from_output, 1);
        assert_eq!(layout.edges[0].to_output, 2);
        assert_eq!(layout.edges[0].to_peer, other);
    }

    #[test]
    fn geometric_preview_is_explicit_and_does_not_mutate() {
        let (mut topology, a, b) = setup();
        topology.set_position(a, a, 0, 0).expect("a");
        topology.set_position(a, b, 1100, 0).expect("b");
        let preview = topology
            .preview_geometric(a, &[(a, 1000, 800), (b, 1000, 800)])
            .expect("preview")
            .expect("edges");
        assert_eq!(preview.edges.len(), 2);
        assert!(topology.edges().is_empty(), "preview must not mutate");
    }

    #[test]
    fn leaving_node_bridges_non_adjacent_neighbours_but_not_diagonals() {
        let a = peer(1);
        let b = peer(2);
        let c = peer(3);
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("b");
        topology.upsert_node(c, "c").expect("c");
        topology.set_position(a, a, 0, 0).expect("a");
        topology.set_position(a, b, 1920, 0).expect("b");
        topology.set_position(a, c, 3840, 0).expect("c");
        topology.set_edge(a, a, Side::Right, b).expect("a-b");
        topology.set_edge(a, b, Side::Right, c).expect("b-c");
        topology.remove_node(b).expect("remove");
        assert_eq!(
            topology
                .edges()
                .iter()
                .map(|edge| (edge.from, edge.side, edge.to))
                .collect::<Vec<_>>(),
            vec![(a, Side::Right, c), (c, Side::Left, a)]
        );
        assert_eq!(
            topology
                .nodes()
                .iter()
                .find(|node| node.peer == c)
                .map(|node| (node.x, node.y)),
            Some((1920, 0)),
            "trailing neighbour contracts by the removed node's width"
        );

        let mut diagonal = Topology::empty(a, "a");
        diagonal.upsert_node(b, "b").expect("b");
        diagonal.upsert_node(c, "c").expect("c");
        diagonal.set_position(a, a, 0, 0).expect("a");
        diagonal.set_position(a, b, 1920, 0).expect("b");
        diagonal.set_position(a, c, 3840, 1080).expect("c");
        diagonal.set_edge(a, a, Side::Right, b).expect("a-b");
        diagonal.set_edge(a, b, Side::Right, c).expect("b-c");
        diagonal.remove_node(b).expect("remove");
        assert!(
            diagonal.edges().is_empty(),
            "a diagonal detour must stay a hole"
        );
        assert_eq!(
            diagonal
                .nodes()
                .iter()
                .find(|node| node.peer == c)
                .map(|node| (node.x, node.y)),
            Some((3840, 1080)),
            "a hole leaves trailing geometry in place"
        );
    }

    #[test]
    fn two_by_two_outputs_route_distinct_edges_and_destinations() {
        let local = peer(1);
        let right_top = peer(2);
        let right_bottom = peer(3);
        let below = peer(4);
        let mut topology = Topology::empty(local, "local");
        for peer in [right_top, right_bottom, below] {
            topology.upsert_node(peer, "peer").expect("node");
        }
        topology
            .set_edge_outputs(local, local, 0, Side::Right, right_top, 2)
            .expect("top right");
        topology
            .set_edge_outputs(local, local, 1, Side::Right, right_bottom, 3)
            .expect("bottom right");
        topology
            .set_edge_outputs(local, local, 2, Side::Bottom, below, 0)
            .expect("below");
        let outputs = vec![
            OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "s".into(),
            },
            OutputAnnounce {
                id: 1,
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "s".into(),
            },
            OutputAnnounce {
                id: 2,
                x: 0,
                y: 1080,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "s".into(),
            },
            OutputAnnounce {
                id: 3,
                x: 1920,
                y: 1080,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "s".into(),
            },
        ];
        let mut layout = Layout::new();
        layout
            .apply(topology.local_layout_with_outputs(local, &outputs))
            .expect("layout");
        assert_eq!(layout.resolve(0, Side::Right), Some((right_top, 2)));
        assert_eq!(layout.resolve(1, Side::Right), Some((right_bottom, 3)));
        assert_eq!(layout.resolve(2, Side::Bottom), Some((below, 0)));
        assert_eq!(layout.resolve(3, Side::Right), None);
    }
    #[test]
    fn canvas_sync_never_flattens_output_specific_edges() {
        let local = peer(1);
        let other = peer(2);
        let mut topology = Topology::empty(local, "one");
        topology.upsert_node(other, "two").expect("add");
        topology
            .set_edge_outputs(local, local, 1, Side::Right, other, 3)
            .expect("edge");
        topology.set_position(local, local, 0, 0).expect("local");
        topology.set_position(local, other, 1920, 0).expect("other");
        let before = topology.announcement();
        let changed = topology
            .sync_edges_from_positions(local, &[(local, 1920, 1080), (other, 1920, 1080)])
            .expect("sync");
        assert!(changed.is_none());
        assert_eq!(topology.announcement().edges, before.edges);
    }
    #[test]
    fn removing_a_triangle_member_never_resurrects_it() {
        let a = peer(1);
        let b = peer(2);
        let c = peer(3);
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("b");
        topology.upsert_node(c, "c").expect("c");
        topology.set_edge(a, a, Side::Right, b).expect("a-b");
        topology.set_edge(a, b, Side::Right, c).expect("b-c");
        topology.set_edge(a, a, Side::Bottom, c).expect("a-c");
        topology.remove_node(b).expect("remove still succeeds");
        assert!(!topology.nodes().iter().any(|node| node.peer == b));
        assert!(
            !topology
                .edges()
                .iter()
                .any(|edge| edge.from == b || edge.to == b)
        );
    }
    #[test]
    fn unplaced_leave_chain_leaves_a_hole() {
        let a = peer(1);
        let b = peer(2);
        let c = peer(3);
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("b");
        topology.upsert_node(c, "c").expect("c");
        topology.set_edge(a, a, Side::Right, b).expect("a-b");
        topology.set_edge(a, b, Side::Right, c).expect("b-c");
        topology.remove_node(b).expect("remove");
        assert!(
            topology.edges().is_empty(),
            "unknown geometry must not become a detour"
        );
        assert_eq!(topology.nodes().len(), 2);
        assert!(
            topology
                .nodes()
                .iter()
                .all(|node| node.x == 0 && node.y == 0),
            "an unplaced hole must not contract trailing geometry"
        );
    }
}

#[cfg(test)]
mod failover_tests {
    use super::*;

    fn peer(value: u8) -> PeerId {
        PeerId([value; 16])
    }

    fn local_outputs(x: i32, y: i32) -> Vec<OutputAnnounce> {
        vec![OutputAnnounce {
            id: 0,
            x,
            y,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }]
    }

    fn chain(peers: &[PeerId], positions: &[(i32, i32)], side: Side) -> Topology {
        assert_eq!(peers.len(), positions.len());
        let author = peers[0];
        let mut topology = Topology::empty(author, "n0");
        for (index, peer) in peers.iter().enumerate().skip(1) {
            topology
                .upsert_node(*peer, format!("n{index}"))
                .expect("add node");
        }
        for (peer, (x, y)) in peers.iter().zip(positions) {
            topology
                .set_position(author, *peer, *x, *y)
                .expect("position");
        }
        for pair in peers.windows(2) {
            topology
                .set_edge(author, pair[0], side, pair[1])
                .expect("chain edge");
        }
        topology
    }

    fn position(topology: &Topology, peer: PeerId) -> (i32, i32) {
        topology
            .nodes()
            .iter()
            .find(|node| node.peer == peer)
            .map(|node| (node.x, node.y))
            .expect("node present")
    }

    #[test]
    fn failover_skips_away_and_unreachable_then_restores_active() {
        let (a, b, c) = (peer(1), peer(2), peer(3));
        let mut topology = chain(&[a, b, c], &[(0, 0), (1920, 0), (3840, 0)], Side::Right);
        let stored_edges = topology.edges().to_vec();
        let outputs = local_outputs(0, 0);
        for presence in [NodePresence::Away, NodePresence::Unreachable] {
            topology
                .set_presence(b, presence)
                .expect("presence")
                .expect("changed");
            let layout = topology.local_layout_with_outputs(a, &outputs);
            assert_eq!(
                layout.edges,
                vec![LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: c,
                    to_output: 0,
                }],
                "{presence:?} intermediate must fail over to the next active node"
            );
            assert_eq!(
                topology.edges(),
                stored_edges.as_slice(),
                "failover must not mutate stored edges"
            );
        }
        topology
            .set_presence(b, NodePresence::Active)
            .expect("presence")
            .expect("changed");
        let layout = topology.local_layout_with_outputs(a, &outputs);
        assert_eq!(
            layout.edges,
            vec![LayoutEdge {
                from_output: 0,
                side: Side::Right,
                to_peer: b,
                to_output: 0,
            }],
            "a restored node must be routed to directly again"
        );
        assert_eq!(topology.edges(), stored_edges.as_slice());
    }

    #[test]
    fn failover_skips_two_consecutive_inactive_nodes() {
        let (a, b, c, d) = (peer(1), peer(2), peer(3), peer(4));
        let mut topology = chain(
            &[a, b, c, d],
            &[(0, 0), (1920, 0), (3840, 0), (5760, 0)],
            Side::Right,
        );
        topology
            .set_presence(b, NodePresence::Away)
            .expect("b away");
        topology
            .set_presence(c, NodePresence::Unreachable)
            .expect("c unreachable");
        let layout = topology.local_layout_with_outputs(a, &local_outputs(0, 0));
        assert_eq!(
            layout.edges,
            vec![LayoutEdge {
                from_output: 0,
                side: Side::Right,
                to_peer: d,
                to_output: 0,
            }]
        );

        let mut diagonal = chain(
            &[a, b, c, d],
            &[(0, 0), (1920, 0), (3840, 0), (5760, 1080)],
            Side::Right,
        );
        diagonal
            .set_presence(b, NodePresence::Away)
            .expect("b away");
        diagonal
            .set_presence(c, NodePresence::Unreachable)
            .expect("c unreachable");
        let layout = diagonal.local_layout_with_outputs(a, &local_outputs(0, 0));
        assert!(
            layout.edges.is_empty(),
            "a candidate with no perpendicular overlap must not be reached"
        );
    }

    #[test]
    fn failover_covers_all_four_directions() {
        let cases = [
            (Side::Right, [(0, 0), (1920, 0), (3840, 0)], (0, 0)),
            (Side::Left, [(3840, 0), (1920, 0), (0, 0)], (3840, 0)),
            (Side::Bottom, [(0, 0), (0, 1080), (0, 2160)], (0, 0)),
            (Side::Top, [(0, 2160), (0, 1080), (0, 0)], (0, 2160)),
        ];
        for (side, positions, (ox, oy)) in cases {
            let (a, b, c) = (peer(1), peer(2), peer(3));
            let mut topology = chain(&[a, b, c], &positions, side);
            topology.set_presence(b, NodePresence::Away).expect("away");
            let layout = topology.local_layout_with_outputs(a, &local_outputs(ox, oy));
            assert_eq!(
                layout.edges,
                vec![LayoutEdge {
                    from_output: 0,
                    side,
                    to_peer: c,
                    to_output: 0,
                }],
                "side {side:?}"
            );
        }
    }

    #[test]
    fn cyclic_inactive_chain_terminates_without_an_edge() {
        let (a, b, c) = (peer(1), peer(2), peer(3));
        let announce = TopologyAnnounce {
            revision: 1,
            author: a,
            nodes: vec![
                TopologyNode {
                    peer: a,
                    name: "a".into(),
                    x: 0,
                    y: 0,
                    presence: NodePresence::Active,
                    hidden_outputs: Vec::new(),
                },
                TopologyNode {
                    peer: b,
                    name: "b".into(),
                    x: 1920,
                    y: 0,
                    presence: NodePresence::Away,
                    hidden_outputs: Vec::new(),
                },
                TopologyNode {
                    peer: c,
                    name: "c".into(),
                    x: 3840,
                    y: 0,
                    presence: NodePresence::Unreachable,
                    hidden_outputs: Vec::new(),
                },
            ],
            edges: vec![
                TopologyEdge {
                    from: a,
                    side: Side::Right,
                    to: b,
                    from_output: 0,
                    to_output: 0,
                },
                TopologyEdge {
                    from: b,
                    side: Side::Left,
                    to: a,
                    from_output: 0,
                    to_output: 0,
                },
                TopologyEdge {
                    from: b,
                    side: Side::Right,
                    to: c,
                    from_output: 0,
                    to_output: 0,
                },
                TopologyEdge {
                    from: c,
                    side: Side::Left,
                    to: b,
                    from_output: 0,
                    to_output: 0,
                },
                TopologyEdge {
                    from: c,
                    side: Side::Right,
                    to: a,
                    from_output: 0,
                    to_output: 0,
                },
                TopologyEdge {
                    from: a,
                    side: Side::Left,
                    to: c,
                    from_output: 0,
                    to_output: 0,
                },
            ],
            aligned: false,
            alignments: Vec::new(),
        };
        let topology = Topology::from_announcement(announce).expect("cyclic graph");
        let layout = topology.local_layout_with_outputs(a, &local_outputs(0, 0));
        assert!(layout.edges.is_empty(), "a cycle must emit no edge");
    }

    #[test]
    fn removal_bridges_and_contracts_trailing_chain_in_all_directions() {
        let cases = [
            (
                Side::Right,
                [(0, 0), (1920, 0), (3840, 0), (5760, 0)],
                (1920, 0),
                (3840, 0),
            ),
            (
                Side::Left,
                [(5760, 0), (3840, 0), (1920, 0), (0, 0)],
                (3840, 0),
                (1920, 0),
            ),
            (
                Side::Bottom,
                [(0, 0), (0, 1080), (0, 2160), (0, 3240)],
                (0, 1080),
                (0, 2160),
            ),
            (
                Side::Top,
                [(0, 3240), (0, 2160), (0, 1080), (0, 0)],
                (0, 2160),
                (0, 1080),
            ),
        ];
        for (side, positions, expected_c, expected_d) in cases {
            let (a, b, c, d) = (peer(1), peer(2), peer(3), peer(4));
            let mut topology = chain(&[a, b, c, d], &positions, side);
            topology.remove_node(b).expect("remove");
            let bridged = topology
                .edges()
                .iter()
                .map(|edge| (edge.from, edge.side, edge.to))
                .collect::<Vec<_>>();
            assert!(
                bridged.contains(&(a, side, c)) && bridged.contains(&(c, side.opposite(), a)),
                "side {side:?} must bridge a-c, got {bridged:?}"
            );
            assert!(
                bridged.contains(&(c, side, d)) && bridged.contains(&(d, side.opposite(), c)),
                "side {side:?} must keep c-d, got {bridged:?}"
            );
            assert_eq!(position(&topology, a), positions[0], "side {side:?}");
            assert_eq!(position(&topology, c), expected_c, "side {side:?}");
            assert_eq!(position(&topology, d), expected_d, "side {side:?}");
        }
    }
}

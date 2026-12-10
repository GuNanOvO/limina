//! Multi-screen re-layout: topology positions project into the local edge
//! map used by the runtime, while internal seams between remote machines stay
//! invisible to this node.

use limina_layout::{Layout, Topology};
use limina_proto::{PeerId, Side};

const LOCAL: PeerId = PeerId([0xa1; 16]);
const MIDDLE: PeerId = PeerId([0xb2; 16]);
const FAR: PeerId = PeerId([0xc3; 16]);

fn landscape(peer: PeerId) -> (PeerId, i32, i32) {
    (peer, 1920, 1080)
}

fn portrait(peer: PeerId) -> (PeerId, i32, i32) {
    (peer, 1080, 1920)
}

fn chain() -> Topology {
    let mut topology = Topology::empty(LOCAL, "local");
    topology.upsert_node(MIDDLE, "middle").expect("middle");
    topology.upsert_node(FAR, "far").expect("far");
    topology
}

fn pair() -> Topology {
    let mut topology = Topology::empty(LOCAL, "local");
    topology.upsert_node(MIDDLE, "middle").expect("middle");
    topology
}

fn sides(topology: &Topology) -> Vec<(u8, Side, u8)> {
    let mut edges: Vec<(u8, Side, u8)> = topology
        .edges()
        .iter()
        .map(|edge| (edge.from.0[0], edge.side, edge.to.0[0]))
        .collect();
    edges.sort_by_key(|edge| (edge.0, edge.1 as u8));
    edges
}

fn place(topology: &mut Topology, peer: PeerId, x: i32, y: i32) {
    topology
        .set_position(LOCAL, peer, x, y)
        .expect("known peer position");
}

#[test]
fn portrait_and_landscape_offsets_choose_cardinal_sides() {
    let mut topology = pair();
    let sizes = [portrait(LOCAL), landscape(MIDDLE)];

    // A portrait desktop immediately right of a landscape one: their heights
    // overlap, so the pair is horizontal at the portrait's outer right edge.
    place(&mut topology, LOCAL, 0, 0);
    place(&mut topology, MIDDLE, 1080, 0);
    topology
        .sync_edges_from_positions(LOCAL, &sizes)
        .expect("sync right");
    assert_eq!(
        sides(&topology),
        vec![(0xa1, Side::Right, 0xb2), (0xb2, Side::Left, 0xa1)]
    );

    // Shifted below-right, the rectangles meet only at a corner, so no
    // perpendicular overlap exists and no crossable edge is derived.
    place(&mut topology, MIDDLE, 1080, 1920);
    topology
        .sync_edges_from_positions(LOCAL, &sizes)
        .expect("sync diagonal");
    assert!(topology.edges().is_empty());

    // Directly below the portrait, the shared horizontal extent is the
    // portrait width and the pair becomes vertical.
    place(&mut topology, MIDDLE, 0, 1920);
    topology
        .sync_edges_from_positions(LOCAL, &sizes)
        .expect("sync below");
    assert_eq!(
        sides(&topology),
        vec![(0xa1, Side::Bottom, 0xb2), (0xb2, Side::Top, 0xa1)]
    );

    // Moving above the portrait uses the opposite cardinal side.
    place(&mut topology, MIDDLE, 0, -1080);
    topology
        .sync_edges_from_positions(LOCAL, &sizes)
        .expect("sync above");
    assert_eq!(
        sides(&topology),
        vec![(0xa1, Side::Top, 0xb2), (0xb2, Side::Bottom, 0xa1)]
    );
}

#[test]
fn three_screen_chain_projects_only_local_edges() {
    let mut topology = chain();
    let sizes = [landscape(LOCAL), landscape(MIDDLE), landscape(FAR)];
    place(&mut topology, LOCAL, 0, 0);
    place(&mut topology, MIDDLE, 1920, 0);
    place(&mut topology, FAR, 3840, 0);
    topology
        .sync_edges_from_positions(LOCAL, &sizes)
        .expect("sync chain");

    assert_eq!(
        sides(&topology),
        vec![
            (0xa1, Side::Right, 0xb2),
            (0xb2, Side::Left, 0xa1),
            (0xb2, Side::Right, 0xc3),
            (0xc3, Side::Left, 0xb2),
        ]
    );
    // The B-C seam is internal from A's point of view.
    assert!(
        !topology.edges().iter().any(
            |edge| edge.from == LOCAL && edge.to == FAR || edge.from == FAR && edge.to == LOCAL
        )
    );

    let local_announce = topology.local_layout(LOCAL);
    assert_eq!(local_announce.revision, topology.revision());
    assert_eq!(local_announce.edges.len(), 1);
    assert_eq!(local_announce.edges[0].from_output, 0);
    assert_eq!(local_announce.edges[0].side, Side::Right);
    assert_eq!(local_announce.edges[0].to_peer, MIDDLE);
    assert_eq!(local_announce.edges[0].to_output, 0);

    let mut layout = Layout::new();
    layout.apply(local_announce).expect("local layout");
    assert_eq!(layout.resolve(0, Side::Right), Some((MIDDLE, 0)));
    assert_eq!(layout.resolve(0, Side::Left), None);
    assert_eq!(layout.resolve(0, Side::Bottom), None);
    assert_eq!(layout.resolve(0, Side::Top), None);
    // The internal seam is not addressable as an external edge.
    assert!(!layout.edges().iter().any(|edge| edge.to_peer == FAR));

    // Middle and far nodes each see only their own external edges.
    let middle = topology.local_layout(MIDDLE);
    assert_eq!(middle.edges.len(), 2);
    assert_eq!(middle.edges[0].side, Side::Left);
    assert_eq!(middle.edges[0].to_peer, LOCAL);
    assert_eq!(middle.edges[1].side, Side::Right);
    assert_eq!(middle.edges[1].to_peer, FAR);
    let far = topology.local_layout(FAR);
    assert_eq!(far.edges.len(), 1);
    assert_eq!(far.edges[0].side, Side::Left);
    assert_eq!(far.edges[0].to_peer, MIDDLE);
}

#[test]
fn relayout_keeps_local_mapping_correct_when_middle_moves() {
    let mut topology = chain();
    let sizes = [landscape(LOCAL), landscape(MIDDLE), landscape(FAR)];
    place(&mut topology, LOCAL, 0, 0);
    place(&mut topology, MIDDLE, 1920, 0);
    place(&mut topology, FAR, 3840, 0);
    topology
        .sync_edges_from_positions(LOCAL, &sizes)
        .expect("sync chain");
    assert_eq!(topology.local_layout(LOCAL).edges.len(), 1);

    // Rotate the chain: the middle screen now sits below the local one and
    // the far screen to its right. The local projection must follow.
    place(&mut topology, MIDDLE, 0, 1080);
    place(&mut topology, FAR, 1920, 1080);
    topology
        .sync_edges_from_positions(LOCAL, &sizes)
        .expect("sync rotated");
    assert_eq!(
        sides(&topology),
        vec![
            (0xa1, Side::Bottom, 0xb2),
            (0xb2, Side::Right, 0xc3),
            (0xb2, Side::Top, 0xa1),
            (0xc3, Side::Left, 0xb2),
        ]
    );

    let local_announce = topology.local_layout(LOCAL);
    assert_eq!(local_announce.edges.len(), 1);
    assert_eq!(local_announce.edges[0].side, Side::Bottom);
    assert_eq!(local_announce.edges[0].to_peer, MIDDLE);

    let mut layout = Layout::new();
    layout.apply(local_announce).expect("local layout");
    assert_eq!(layout.resolve(0, Side::Bottom), Some((MIDDLE, 0)));
    assert_eq!(layout.resolve(0, Side::Right), None);
    assert!(layout.edges().iter().all(|edge| edge.to_peer != FAR));

    // A later move reclaims the vertical side without leaking the internal
    // middle-far link into the local map.
    place(&mut topology, MIDDLE, 1920, 0);
    place(&mut topology, FAR, 3840, 0);
    topology
        .sync_edges_from_positions(LOCAL, &sizes)
        .expect("sync back");
    let local_announce = topology.local_layout(LOCAL);
    assert_eq!(local_announce.edges.len(), 1);
    assert_eq!(local_announce.edges[0].side, Side::Right);
    assert_eq!(local_announce.edges[0].to_peer, MIDDLE);
}

#[test]
fn topology_revision_advances_with_each_relayout() {
    let mut topology = pair();
    let sizes = [landscape(LOCAL), landscape(MIDDLE)];
    place(&mut topology, MIDDLE, 1920, 0);
    let first = topology
        .sync_edges_from_positions(LOCAL, &sizes)
        .expect("sync")
        .expect("edges changed");
    assert_eq!(first.revision, topology.revision());

    // Re-running the same layout is a no-op and does not burn a revision.
    assert!(
        topology
            .sync_edges_from_positions(LOCAL, &sizes)
            .expect("same sync")
            .is_none()
    );
    assert_eq!(topology.revision(), first.revision);

    // Moving the node rewrites the local edge map at a newer revision.
    place(&mut topology, MIDDLE, 0, 1080);
    let second = topology
        .sync_edges_from_positions(LOCAL, &sizes)
        .expect("moved sync")
        .expect("edges changed");
    assert!(second.revision > first.revision);
    assert_eq!(topology.local_layout(LOCAL).edges[0].side, Side::Bottom);
}

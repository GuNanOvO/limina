use limina_layout::{OutputAnnounce, PeerId, Side, Topology};

fn peer(byte: u8) -> PeerId {
    PeerId([byte; 16])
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

#[test]
fn one_remote_output_can_border_two_local_outputs() {
    let a = peer(1);
    let b = peer(2);
    let mut topology = Topology::empty(a, "a");
    topology.upsert_node(b, "b").expect("b");
    topology
        .set_edge_outputs(a, a, 0, Side::Top, b, 0)
        .expect("first seam");
    topology
        .set_edge_outputs(a, a, 1, Side::Top, b, 0)
        .expect("second seam on the same remote edge");
    assert_eq!(topology.edges().len(), 4);
    assert_eq!(
        topology
            .edges()
            .iter()
            .filter(|edge| edge.from == b && edge.side == Side::Bottom)
            .count(),
        2
    );
}

#[test]
fn setting_the_same_seam_twice_is_idempotent() {
    let a = peer(1);
    let b = peer(2);
    let mut topology = Topology::empty(a, "a");
    topology.upsert_node(b, "b").expect("b");
    topology
        .set_edge_outputs(a, a, 0, Side::Right, b, 0)
        .expect("seam");
    topology
        .set_edge_outputs(a, a, 0, Side::Right, b, 0)
        .expect("idempotent seam");
    assert_eq!(topology.edges().len(), 2);
}

#[test]
fn geometric_sync_derives_two_top_seams_under_a_centered_display() {
    let a = peer(1);
    let b = peer(2);
    let mut topology = Topology::empty(a, "a");
    topology.upsert_node(b, "b").expect("b");
    topology.set_position(a, a, 0, 0).expect("a pos");
    topology.set_position(a, b, 960, -1080).expect("b pos");
    let outputs = [
        (
            a,
            vec![output(0, 0, 0, 1920, 1080), output(1, 1920, 0, 1920, 1080)],
        ),
        (b, vec![output(0, 0, 0, 3840, 1080)]),
    ];
    let announce = topology
        .sync_edges_from_outputs(a, &outputs)
        .expect("geometry")
        .expect("edges");
    let top: Vec<_> = announce
        .edges
        .iter()
        .filter(|edge| edge.from == a && edge.side == Side::Top)
        .collect();
    assert_eq!(top.len(), 2, "{:?}", announce.edges);
    assert!(top.iter().any(|edge| edge.from_output == 0));
    assert!(top.iter().any(|edge| edge.from_output == 1));
    assert!(top.iter().all(|edge| edge.to == b && edge.to_output == 0));
    assert_eq!(
        announce
            .edges
            .iter()
            .filter(|edge| edge.from == b && edge.side == Side::Bottom)
            .count(),
        2
    );
}

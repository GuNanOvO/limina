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

fn calibration(a: PeerId, b: PeerId) -> limina_layout::SeamCalibration {
    let key = limina_layout::SeamKey::new(
        limina_layout::SeamEnd {
            peer: a,
            output: 0,
            side: Side::Top,
        },
        limina_layout::SeamEnd {
            peer: b,
            output: 0,
            side: Side::Bottom,
        },
    );
    let geometry = limina_layout::GeometryFingerprint::new(
        "network",
        &output(0, 0, 0, 1920, 1080),
        &output(0, 960, 1080, 3840, 1080),
    );
    limina_layout::SeamCalibration::new(key, geometry, 100.0, 900.0, 200.0, 800.0)
        .expect("calibration")
}

#[test]
fn geometric_sync_does_not_skip_an_intermediate_display() {
    let a = peer(1);
    let b = peer(2);
    let c = peer(3);
    let mut topology = Topology::empty(a, "a");
    topology.upsert_node(b, "b").expect("b node");
    topology.upsert_node(c, "c").expect("c node");
    let outputs = [
        (a, vec![output(0, 0, 0, 1000, 1000)]),
        (b, vec![output(0, 1100, 0, 1000, 1000)]),
        (c, vec![output(0, 2300, 0, 1000, 1000)]),
    ];
    let announce = topology
        .sync_edges_from_outputs(a, &outputs)
        .expect("geometry")
        .expect("edges");
    let has_right_link = |from: PeerId, to: PeerId| {
        announce
            .edges
            .iter()
            .any(|edge| edge.from == from && edge.side == Side::Right && edge.to == to)
    };
    assert!(has_right_link(a, b), "{:?}", announce.edges);
    assert!(has_right_link(b, c), "{:?}", announce.edges);
    assert!(
        !announce
            .edges
            .iter()
            .any(|edge| (edge.from == a && edge.to == c) || (edge.from == c && edge.to == a)),
        "sync must not connect across the middle display: {:?}",
        announce.edges
    );
    assert_eq!(announce.edges.len(), 4, "{:?}", announce.edges);
}

#[test]
fn calibration_round_trips_and_survives_edge_clear_until_member_removed() {
    let a = peer(1);
    let b = peer(2);
    let mut topology = Topology::empty(a, "a");
    topology.upsert_node(b, "b").expect("b");
    topology
        .set_edge_outputs(a, a, 0, Side::Top, b, 0)
        .expect("seam");
    let calibration = calibration(a, b);
    let key = calibration.key.clone();
    let announce = topology
        .set_calibration(a, calibration)
        .expect("set calibration");
    assert_eq!(announce.alignments.len(), 1);
    let decoded = Topology::from_announcement(announce).expect("valid topology");
    assert!(decoded.calibration(&key).is_some());
    topology
        .clear_edge_output(a, a, 0, Side::Top)
        .expect("clear seam");
    assert!(
        topology.calibration(&key).is_some(),
        "historical seam calibration must survive edge changes for later failover"
    );
    topology.remove_node(b).expect("remove member");
    assert!(topology.calibrations().is_empty());
}

#[test]
fn calibration_for_missing_seam_between_known_members_is_preserved() {
    let a = peer(1);
    let b = peer(2);
    let mut topology = Topology::empty(a, "a");
    topology.upsert_node(b, "b").expect("b");
    let calibration = calibration(a, b);
    let key = calibration.key.clone();
    topology
        .set_calibration(a, calibration)
        .expect("non-static failover calibration is accepted");
    assert!(topology.calibration(&key).is_some());
}

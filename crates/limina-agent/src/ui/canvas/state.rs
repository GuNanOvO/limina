use std::collections::{BTreeMap, HashMap, HashSet};

use super::geometry::CanvasViewport;

#[derive(Clone, Debug)]
pub(super) struct CanvasDrag {
    pub(super) peer: [u8; 16],
    pub(super) start: egui::Pos2,
    pub(super) pointer: egui::Pos2,
    pub(super) viewport: CanvasViewport,
}

#[derive(Clone, Debug)]
pub(super) struct CanvasUndo {
    pub(super) topology: limina_proto::TopologyAnnounce,
    pub(super) network: String,
    pub(super) revision: u64,
    pub(super) nodes: Vec<[u8; 16]>,
}

#[derive(Clone, Debug)]
pub(super) struct CanvasSeen {
    pub(super) network: String,
    pub(super) revision: u64,
    pub(super) nodes: Vec<[u8; 16]>,
    pub(super) topology: limina_proto::TopologyAnnounce,
}

#[derive(Clone, Debug, Default)]
pub(super) struct CanvasState {
    pub(super) network: Option<String>,
    pub(super) reset_generation: u64,
    pub(super) base_revision: Option<u64>,
    pub(super) positions: BTreeMap<[u8; 16], egui::Pos2>,
    pub(super) drag: Option<CanvasDrag>,
    pub(super) pending: Option<CanvasPending>,
    pub(super) undo: Option<CanvasUndo>,
    pub(super) seen: Option<CanvasSeen>,
}

#[derive(Clone, Debug)]
pub(super) struct CanvasPending {
    pub(super) revision: u64,
    pub(super) positions: BTreeMap<[u8; 16], egui::Pos2>,
    pub(super) edges: Vec<(
        limina_proto::PeerId,
        limina_proto::Side,
        limina_proto::PeerId,
    )>,
    pub(super) since: std::time::Instant,
}

pub(super) fn merge_undo_topology(
    current: &limina_proto::TopologyAnnounce,
    previous: &limina_proto::TopologyAnnounce,
) -> limina_proto::TopologyAnnounce {
    let current_peers: HashSet<limina_proto::PeerId> =
        current.nodes.iter().map(|node| node.peer).collect();
    let previous_positions: HashMap<limina_proto::PeerId, (i32, i32)> = previous
        .nodes
        .iter()
        .map(|node| (node.peer, (node.x, node.y)))
        .collect();
    let mut nodes = current.nodes.clone();
    for node in &mut nodes {
        let (x, y) = previous_positions
            .get(&node.peer)
            .copied()
            .unwrap_or((0, 0));
        node.x = x;
        node.y = y;
    }
    let edges = previous
        .edges
        .iter()
        .filter(|edge| current_peers.contains(&edge.from) && current_peers.contains(&edge.to))
        .cloned()
        .collect();
    let alignments = previous
        .alignments
        .iter()
        .filter(|calibration| {
            current_peers.contains(&calibration.key.first.peer)
                && current_peers.contains(&calibration.key.second.peer)
        })
        .cloned()
        .collect();
    limina_proto::TopologyAnnounce {
        revision: current.revision.saturating_add(1),
        author: current.author,
        nodes,
        edges,
        aligned: previous.aligned,
        alignments,
    }
}

pub(super) fn observe_topology(
    seen: &mut Option<CanvasSeen>,
    undo: Option<CanvasUndo>,
    network: &str,
    topology: &limina_layout::Topology,
) -> Option<CanvasUndo> {
    let nodes: Vec<[u8; 16]> = topology.nodes().iter().map(|node| node.peer.0).collect();
    let mut undo = undo.filter(|undo| {
        undo.network == network && undo.revision == topology.revision() && undo.nodes == nodes
    });
    if let Some(previous) = seen.as_ref().filter(|seen| seen.network == network) {
        if previous.revision != topology.revision() || previous.nodes != nodes {
            undo = Some(CanvasUndo {
                topology: merge_undo_topology(&topology.announcement(), &previous.topology),
                network: network.to_owned(),
                revision: topology.revision(),
                nodes: nodes.clone(),
            });
        }
    } else {
        undo = None;
    }
    *seen = Some(CanvasSeen {
        network: network.to_owned(),
        revision: topology.revision(),
        nodes,
        topology: topology.announcement(),
    });
    undo
}
#[cfg(test)]
mod tests {
    use super::*;
    use limina_proto::{
        GeometryFingerprint, NodePresence, OutputFingerprint, PeerId, SeamCalibration, SeamEnd,
        SeamKey, Side, TopologyAnnounce, TopologyEdge, TopologyNode,
    };

    fn peer(value: u8) -> PeerId {
        PeerId([value; 16])
    }

    fn node(peer: PeerId, x: i32, y: i32) -> TopologyNode {
        TopologyNode {
            peer,
            name: format!("node-{}", peer.0[0]),
            x,
            y,
            presence: NodePresence::Active,
            hidden_outputs: Vec::new(),
        }
    }

    fn edge(from: PeerId, side: Side, to: PeerId) -> TopologyEdge {
        TopologyEdge {
            from,
            side,
            to,
            from_output: 0,
            to_output: 0,
        }
    }

    fn announce(
        revision: u64,
        author: PeerId,
        nodes: Vec<TopologyNode>,
        edges: Vec<TopologyEdge>,
    ) -> TopologyAnnounce {
        TopologyAnnounce {
            revision,
            author,
            nodes,
            edges,
            aligned: false,
            alignments: Vec::new(),
        }
    }

    fn calibration() -> SeamCalibration {
        SeamCalibration {
            key: SeamKey {
                first: SeamEnd {
                    peer: peer(1),
                    output: 0,
                    side: Side::Right,
                },
                second: SeamEnd {
                    peer: peer(2),
                    output: 0,
                    side: Side::Left,
                },
            },
            geometry: GeometryFingerprint {
                network_id: "home".to_owned(),
                first: OutputFingerprint {
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                },
                second: OutputFingerprint {
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                },
            },
            u0: 100.0,
            u1: 900.0,
            v0: 100.0,
            v1: 900.0,
        }
    }

    #[test]
    fn merge_undo_topology_restores_positions_and_keeps_current_peers() {
        let first = peer(1);
        let second = peer(2);
        let third = peer(3);
        let absent = peer(4);
        let current = announce(
            5,
            first,
            vec![
                node(first, 10, 20),
                node(second, 30, 40),
                node(third, 50, 60),
            ],
            vec![edge(first, Side::Right, second)],
        );
        let mut previous = announce(
            4,
            second,
            vec![
                node(first, -1, -2),
                node(second, -3, -4),
                node(absent, 99, 99),
            ],
            vec![
                edge(first, Side::Right, second),
                edge(second, Side::Right, third),
                edge(third, Side::Right, absent),
            ],
        );
        previous.aligned = true;
        let calibration = calibration();
        let mut removed_endpoint = calibration.clone();
        removed_endpoint.key = SeamKey {
            first: SeamEnd {
                peer: second,
                output: 0,
                side: Side::Right,
            },
            second: SeamEnd {
                peer: absent,
                output: 0,
                side: Side::Left,
            },
        };
        previous.alignments = vec![calibration.clone(), removed_endpoint];

        let merged = merge_undo_topology(&current, &previous);
        assert_eq!(merged.revision, 6);
        assert_eq!(merged.author, first);
        assert!(merged.aligned);
        assert_eq!(merged.alignments, [calibration]);
        let positions: Vec<_> = merged
            .nodes
            .iter()
            .map(|node| (node.peer, node.x, node.y))
            .collect();
        assert_eq!(
            positions,
            [(first, -1, -2), (second, -3, -4), (third, 0, 0)]
        );
        assert_eq!(
            merged.edges,
            [
                edge(first, Side::Right, second),
                edge(second, Side::Right, third)
            ]
        );
    }

    #[test]
    fn merge_undo_topology_removed_member_calibration_stays_valid() {
        let first = peer(1);
        let second = peer(2);
        let absent = peer(4);
        let current = announce(
            5,
            first,
            vec![node(first, 0, 0), node(second, 100, 0)],
            vec![
                edge(first, Side::Right, second),
                edge(second, Side::Left, first),
            ],
        );
        let mut previous = announce(
            4,
            second,
            vec![
                node(first, 0, 0),
                node(second, 100, 0),
                node(absent, 200, 0),
            ],
            vec![
                edge(first, Side::Right, second),
                edge(second, Side::Left, first),
            ],
        );
        let kept = calibration();
        let mut removed = calibration();
        removed.key = SeamKey {
            first: SeamEnd {
                peer: second,
                output: 0,
                side: Side::Right,
            },
            second: SeamEnd {
                peer: absent,
                output: 0,
                side: Side::Left,
            },
        };
        previous.alignments = vec![kept.clone(), removed];
        let merged = merge_undo_topology(&current, &previous);
        assert_eq!(merged.alignments, [kept]);
        limina_layout::Topology::from_announcement(merged).expect("merged topology validates");
    }

    #[test]
    fn merge_undo_topology_saturates_the_revision() {
        let first = peer(1);
        let current = announce(u64::MAX - 1, first, vec![node(first, 1, 2)], Vec::new());
        let previous = announce(1, first, vec![node(first, 3, 4)], Vec::new());
        let merged = merge_undo_topology(&current, &previous);
        assert_eq!(merged.revision, u64::MAX);
        assert_eq!((merged.nodes[0].x, merged.nodes[0].y), (3, 4));
    }

    #[test]
    fn observe_topology_reports_undo_only_for_changed_snapshots_on_same_network() {
        let local = peer(1);
        let remote = peer(2);
        let mut base = limina_layout::Topology::empty(local, "local");
        base.upsert_node(remote, "remote").expect("remote");
        let base_revision = base.revision();
        let mut seen = None;
        assert!(observe_topology(&mut seen, None, "home", &base).is_none());
        let seen_state = seen.as_ref().expect("seen");
        assert_eq!(seen_state.network, "home");
        assert_eq!(seen_state.revision, base_revision);
        assert_eq!(seen_state.nodes, [local.0, remote.0]);

        let valid_undo = CanvasUndo {
            topology: base.announcement(),
            network: "home".to_owned(),
            revision: base_revision,
            nodes: vec![local.0, remote.0],
        };
        let kept = observe_topology(&mut seen, Some(valid_undo), "home", &base)
            .expect("matching undo is kept");
        assert_eq!(kept.revision, base_revision);
        assert_eq!(kept.network, "home");

        let stale_undo = CanvasUndo {
            topology: base.announcement(),
            network: "home".to_owned(),
            revision: base_revision,
            nodes: Vec::new(),
        };
        assert!(observe_topology(&mut seen, Some(stale_undo), "home", &base).is_none());

        let mut moved = base.clone();
        moved.set_position(local, local, 10, 20).expect("position");
        let undo = observe_topology(&mut seen, None, "home", &moved).expect("changed snapshot");
        assert_eq!(undo.revision, moved.revision());
        assert_eq!(undo.topology.revision, moved.revision() + 1);
        let old_positions: Vec<_> = undo
            .topology
            .nodes
            .iter()
            .map(|node| (node.peer, node.x, node.y))
            .collect();
        assert_eq!(old_positions, [(local, 0, 0), (remote, 0, 0)]);
        assert!(undo.topology.edges.is_empty());

        assert!(observe_topology(&mut seen, Some(undo), "office", &moved).is_none());
        assert_eq!(seen.as_ref().expect("switched seen").network, "office");
    }

    #[test]
    fn observe_topology_detects_membership_change_at_same_revision() {
        let local = peer(1);
        let remote = peer(2);
        let base = limina_layout::Topology::empty(local, "local");
        let mut seen = None;
        assert!(observe_topology(&mut seen, None, "home", &base).is_none());

        let mut announcement = base.announcement();
        announcement.nodes.push(node(remote, 0, 0));
        let changed = limina_layout::Topology::from_announcement(announcement)
            .expect("same-revision membership change");
        let undo = observe_topology(&mut seen, None, "home", &changed)
            .expect("membership change is undoable");
        assert_eq!(undo.revision, base.revision());
        assert_eq!(undo.topology.revision, base.revision() + 1);
        assert_eq!(undo.topology.nodes.len(), 2);
        assert!(undo.topology.edges.is_empty());
    }

    #[test]
    fn canvas_state_default_starts_without_preview_or_history() {
        let state = CanvasState::default();
        assert!(state.network.is_none());
        assert_eq!(state.reset_generation, 0);
        assert!(state.base_revision.is_none());
        assert!(state.positions.is_empty());
        assert!(state.drag.is_none());
        assert!(state.pending.is_none());
        assert!(state.undo.is_none());
        assert!(state.seen.is_none());
    }
}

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
    limina_proto::TopologyAnnounce {
        revision: current.revision.saturating_add(1),
        author: current.author,
        nodes,
        edges,
        aligned: previous.aligned,
        alignments: previous.alignments.clone(),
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

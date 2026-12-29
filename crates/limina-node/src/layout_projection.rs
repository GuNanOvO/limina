//! Pure topology-to-layout projection using the live online peer set.

use std::collections::{HashMap, HashSet};

use limina_layout::Topology;
use limina_proto::{
    LayoutAnnounce, NodePresence, OutputAnnounce, PeerId, SeamCalibration, SeamKey,
    TopologyAnnounce, TopologyEdge,
};

fn default_outputs() -> Vec<OutputAnnounce> {
    vec![OutputAnnounce {
        id: 0,
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        scale_milli: 1000,
        seat: "seat0".to_owned(),
    }]
}

fn online_inputs(
    local: PeerId,
    local_outputs: &[OutputAnnounce],
    connected: &HashSet<PeerId>,
    peer_outputs: &HashMap<PeerId, (u64, Vec<OutputAnnounce>)>,
) -> (HashSet<PeerId>, HashMap<PeerId, Vec<OutputAnnounce>>) {
    let mut online = connected.clone();
    online.insert(local);
    let mut outputs_by_peer = HashMap::with_capacity(peer_outputs.len() + 1);
    for (peer, (_, outputs)) in peer_outputs {
        if *peer != local {
            outputs_by_peer.insert(*peer, outputs.clone());
        }
    }
    outputs_by_peer.insert(local, local_outputs.to_vec());
    (online, outputs_by_peer)
}

pub(crate) struct Projection {
    pub(crate) announcement: LayoutAnnounce,
    pub(crate) unresolved_warning: bool,
}

pub(crate) fn project(
    topology: &Topology,
    local: PeerId,
    graph_outputs: &[OutputAnnounce],
    connected: &HashSet<PeerId>,
    peer_outputs: &HashMap<PeerId, (u64, Vec<OutputAnnounce>)>,
) -> Projection {
    let local_outputs = if graph_outputs.is_empty() {
        default_outputs()
    } else {
        graph_outputs.to_vec()
    };
    let (online, outputs_by_peer) = online_inputs(local, &local_outputs, connected, peer_outputs);
    let announcement =
        topology.local_layout_for_online(local, &local_outputs, &online, &outputs_by_peer);
    let output_ids: HashSet<u16> = local_outputs.iter().map(|output| output.id).collect();
    let effective = topology.effective_edges_for_online(&online, &outputs_by_peer);
    let missing_topology_output = effective
        .iter()
        .any(|edge| edge.from == local && !output_ids.contains(&edge.from_output));
    let online_nodes: Vec<&_> = topology
        .nodes()
        .iter()
        .filter(|node| node.presence == NodePresence::Active && online.contains(&node.peer))
        .collect();
    let local_visible = online_nodes
        .iter()
        .filter(|node| node.peer == local)
        .any(|node| node_has_visible_output(node, &outputs_by_peer));
    let remote_visible = online_nodes
        .iter()
        .filter(|node| node.peer != local)
        .any(|node| node_has_visible_output(node, &outputs_by_peer));
    let empty_seams =
        online_nodes.len() > 1 && announcement.edges.is_empty() && local_visible && remote_visible;
    Projection {
        announcement,
        unresolved_warning: missing_topology_output || empty_seams,
    }
}

fn node_has_visible_output(
    node: &limina_proto::TopologyNode,
    outputs_by_peer: &HashMap<PeerId, Vec<OutputAnnounce>>,
) -> bool {
    match outputs_by_peer
        .get(&node.peer)
        .filter(|outputs| !outputs.is_empty())
    {
        Some(outputs) => outputs
            .iter()
            .any(|output| !node.hidden_outputs.contains(&output.id)),
        None => !node.hidden_outputs.contains(&0),
    }
}

pub(crate) fn install_persisted_alignments(
    topology: &mut Topology,
    local: PeerId,
    calibrations: Vec<SeamCalibration>,
) -> bool {
    if calibrations.is_empty() {
        return false;
    }
    if topology
        .set_calibrations(local, calibrations.clone())
        .is_ok()
    {
        return true;
    }
    let mut changed = false;
    for calibration in calibrations {
        if topology.calibration(&calibration.key).is_none()
            && topology.set_calibration(local, calibration).is_ok()
        {
            changed = true;
        }
    }
    changed
}

pub(crate) fn seam_endpoints_active(topology: &Topology, seam: &SeamKey) -> bool {
    seam.first.peer != seam.second.peer
        && seam.first.side.opposite() == seam.second.side
        && [seam.first.peer, seam.second.peer].into_iter().all(|peer| {
            topology
                .nodes()
                .iter()
                .find(|node| node.peer == peer)
                .is_some_and(|node| node.presence == NodePresence::Active)
        })
}

pub(crate) fn merge_state_alignments(
    state: &limina_node::network::NetworkState,
    topology: &mut TopologyAnnounce,
) {
    let current = state
        .topology()
        .map(|topology| topology.calibrations().to_vec())
        .unwrap_or_default();
    merge_alignments(topology, &current);
    if let Some(network) = state.active()
        && let Err(err) =
            crate::alignment_store::persist_alignments_for(state.store().path(), network, topology)
    {
        tracing::warn!(%err, "snapshot topology alignments could not be persisted");
    }
}

pub(crate) fn merge_alignments(topology: &mut TopologyAnnounce, current: &[SeamCalibration]) {
    let nodes: HashSet<PeerId> = topology.nodes.iter().map(|node| node.peer).collect();
    let mut seen = HashSet::new();
    let mut alignments = Vec::new();
    for calibration in topology.alignments.iter().chain(current) {
        if !nodes.contains(&calibration.key.first.peer)
            || !nodes.contains(&calibration.key.second.peer)
        {
            continue;
        }
        if seen.insert(calibration.key.clone()) {
            alignments.push(calibration.clone());
            if alignments.len() >= limina_layout::MAX_STORED_ALIGNMENTS {
                break;
            }
        }
    }
    topology.alignments = alignments;
}

pub(crate) fn effective_edges_for_runtime(
    local: PeerId,
    layout: &std::sync::Arc<std::sync::Mutex<limina_layout::Layout>>,
    network_state: &std::sync::Arc<std::sync::Mutex<limina_node::network::NetworkState>>,
    connected: &HashSet<PeerId>,
    peer_outputs: &HashMap<PeerId, (u64, Vec<OutputAnnounce>)>,
) -> Vec<TopologyEdge> {
    let outputs = layout
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .outputs()
        .to_vec();
    let state = network_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state
        .topology()
        .map(|topology| effective_edges(topology, local, &outputs, connected, peer_outputs))
        .unwrap_or_default()
}

pub(crate) fn effective_edges(
    topology: &Topology,
    local: PeerId,
    local_outputs: &[OutputAnnounce],
    connected: &HashSet<PeerId>,
    peer_outputs: &HashMap<PeerId, (u64, Vec<OutputAnnounce>)>,
) -> Vec<TopologyEdge> {
    let local_outputs = if local_outputs.is_empty() {
        default_outputs()
    } else {
        local_outputs.to_vec()
    };
    let (online, outputs_by_peer) = online_inputs(local, &local_outputs, connected, peer_outputs);
    topology.effective_edges_for_online(&online, &outputs_by_peer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_layout::{SeamEnd, SeamKey, Side};
    use limina_proto::{GeometryFingerprint, OutputAnnounce};

    fn output() -> OutputAnnounce {
        OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }
    }

    #[test]
    fn persisted_alignment_import_skips_invalid_entries() {
        let a = PeerId([1; 16]);
        let b = PeerId([2; 16]);
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("b");
        let geometry = GeometryFingerprint::new("net", &output(), &output());
        let valid_key = SeamKey::new(
            SeamEnd {
                peer: a,
                output: 0,
                side: Side::Right,
            },
            SeamEnd {
                peer: b,
                output: 0,
                side: Side::Left,
            },
        );
        let valid = SeamCalibration::new(
            valid_key.clone(),
            geometry.clone(),
            100.0,
            900.0,
            100.0,
            900.0,
        )
        .expect("valid calibration");
        let invalid_key = SeamKey::new(
            SeamEnd {
                peer: a,
                output: 1,
                side: Side::Bottom,
            },
            SeamEnd {
                peer: b,
                output: 1,
                side: Side::Top,
            },
        );
        let invalid = SeamCalibration {
            key: invalid_key,
            geometry,
            u0: 0.0,
            u1: 1.0,
            v0: 0.0,
            v1: 1.0,
        };
        assert!(install_persisted_alignments(
            &mut topology,
            a,
            vec![invalid, valid]
        ));
        assert!(topology.calibration(&valid_key).is_some());
        assert_eq!(topology.calibrations().len(), 1);
    }

    #[test]
    fn all_hidden_outputs_do_not_raise_unresolved_layout_warning() {
        let a = PeerId([1; 16]);
        let b = PeerId([2; 16]);
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("b");
        topology.set_position(a, a, 0, 0).expect("a");
        topology.set_position(a, b, 1000, 0).expect("b");
        let connected: HashSet<PeerId> = [b].into_iter().collect();
        let mut peer_outputs = HashMap::new();
        peer_outputs.insert(b, (1, vec![output()]));
        let local_outputs = vec![output()];

        let projection = project(&topology, a, &local_outputs, &connected, &peer_outputs);
        assert!(!projection.unresolved_warning);
        assert!(!projection.announcement.edges.is_empty());

        topology
            .set_hidden_outputs(a, a, &[0])
            .expect("hide local")
            .expect("changed");
        let projection = project(&topology, a, &local_outputs, &connected, &peer_outputs);
        assert!(!projection.unresolved_warning);
        assert!(projection.announcement.edges.is_empty());

        topology
            .set_hidden_outputs(a, a, &[])
            .expect("show local")
            .expect("changed");
        topology
            .set_hidden_outputs(a, b, &[0])
            .expect("hide remote")
            .expect("changed");
        let projection = project(&topology, a, &local_outputs, &connected, &peer_outputs);
        assert!(!projection.unresolved_warning);
        assert!(projection.announcement.edges.is_empty());
    }
}

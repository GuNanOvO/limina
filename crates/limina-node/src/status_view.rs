//! Status projections shared by the runtime, control, and pairing services.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use limina_config::{NetworkStore, PeerRecord, PeerStore};
use limina_ipc::{NetworkView, PeerOutputs, PeerView, Status};
use limina_node::hex;
use limina_node::network::NetworkState;
use limina_proto::{OutputAnnounce, PeerId};

pub(crate) fn peer_views(store: &PeerStore, connected: &HashSet<PeerId>) -> Vec<PeerView> {
    store
        .iter()
        .map(|record| PeerView {
            peer_id: hex(&record.peer_id.0),
            name: record.name.clone(),
            address: record.address.clone(),
            connected: connected.contains(&record.peer_id),
        })
        .collect()
}

pub(crate) fn peer_view(record: &PeerRecord, connected: &HashSet<PeerId>) -> PeerView {
    PeerView {
        peer_id: hex(&record.peer_id.0),
        name: record.name.clone(),
        address: record.address.clone(),
        connected: connected.contains(&record.peer_id),
    }
}

pub(crate) fn network_views(
    networks: &NetworkStore,
    store: &Arc<Mutex<PeerStore>>,
    connected: &HashSet<PeerId>,
    active: Option<&str>,
) -> Vec<NetworkView> {
    let store = store.lock().expect("peer store mutex");
    networks
        .iter()
        .map(|network| NetworkView {
            id: network.id.clone(),
            name: network.name.clone(),
            active: active == Some(network.id.as_str()),
            closed: network.closed,
            membership_epoch: network.membership_epoch,
            members: store
                .iter_network(&network.id)
                .map(|record| peer_view(record, connected))
                .collect(),
            topology: network.topology.clone(),
        })
        .collect()
}

pub(crate) fn refresh_network_status(
    status: &Arc<Mutex<Status>>,
    networks: &Arc<Mutex<NetworkState>>,
    store: &Arc<Mutex<PeerStore>>,
    connected: &HashSet<PeerId>,
) {
    let state = networks.lock().expect("network state mutex");
    let active = state.active().map(ToOwned::to_owned);
    let topology = state.topology().map(|topology| topology.announcement());
    let views = network_views(state.store(), store, connected, active.as_deref());
    let active_peers = active
        .as_deref()
        .map(|id| {
            store
                .lock()
                .expect("peer store mutex")
                .iter_network(id)
                .map(|record| peer_view(record, connected))
                .collect()
        })
        .unwrap_or_default();
    if let Ok(mut status) = status.lock() {
        status.active_network = active;
        status.networks = views;
        status.topology = topology;
        status.peers = active_peers;
        status.connected = !connected.is_empty();
    }
}

pub(crate) fn refresh_peer_views(status: &Arc<Mutex<Status>>, store: &PeerStore) {
    if let Ok(mut status) = status.lock() {
        let previous = status.peers.clone();
        status.peers = store
            .iter()
            .map(|record| PeerView {
                peer_id: hex(&record.peer_id.0),
                name: record.name.clone(),
                address: record.address.clone(),
                connected: previous
                    .iter()
                    .find(|view| view.peer_id == hex(&record.peer_id.0))
                    .is_some_and(|view| view.connected),
            })
            .collect();
    }
}

pub(crate) fn publish_peer_outputs(
    status: &Arc<Mutex<Status>>,
    peer_outputs: &HashMap<PeerId, (u64, Vec<OutputAnnounce>)>,
) {
    let mut views: Vec<PeerOutputs> = peer_outputs
        .iter()
        .map(|(peer, (revision, outputs))| PeerOutputs {
            peer_id: hex(&peer.0),
            revision: *revision,
            outputs: outputs.clone(),
        })
        .collect();
    views.sort_by(|a, b| a.peer_id.cmp(&b.peer_id));
    if let Ok(mut status) = status.lock() {
        status.peer_outputs = views;
    }
}

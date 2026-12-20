//! Status projections shared by the runtime, control, and pairing services.

use crate::status_feed::StatusFeed;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use limina_config::{NetworkStore, PeerRecord, PeerStore};
use limina_ipc::{NetworkView, PeerOutputs, PeerView};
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
    let store = store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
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
                .map(|record| {
                    let connected =
                        active == Some(network.id.as_str()) && connected.contains(&record.peer_id);
                    PeerView {
                        peer_id: hex(&record.peer_id.0),
                        name: record.name.clone(),
                        address: record.address.clone(),
                        connected,
                    }
                })
                .collect(),
            topology: network.topology.clone(),
        })
        .collect()
}

pub(crate) fn refresh_network_status(
    status: &Arc<StatusFeed>,
    networks: &Arc<Mutex<NetworkState>>,
    store: &Arc<Mutex<PeerStore>>,
    connected: &HashSet<PeerId>,
) {
    let state = networks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let active = state.active().map(ToOwned::to_owned);
    let topology = state.topology().map(|topology| topology.announcement());
    let active_members: HashSet<PeerId> = active
        .as_deref()
        .map(|id| {
            store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter_network(id)
                .map(|record| record.peer_id)
                .collect()
        })
        .unwrap_or_default();
    // Online state belongs to the active network only. A peer id that also
    // exists in a dormant network must not appear connected there.
    let active_connected: HashSet<PeerId> = connected
        .iter()
        .filter(|peer| active_members.contains(peer))
        .copied()
        .collect();
    let views = network_views(state.store(), store, &active_connected, active.as_deref());
    let active_peers = active
        .as_deref()
        .map(|id| {
            store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter_network(id)
                .map(|record| peer_view(record, &active_connected))
                .collect()
        })
        .unwrap_or_default();
    if let Ok(mut status) = status.lock() {
        status.active_network = active;
        status.networks = views;
        status.topology = topology;
        status.peers = active_peers;
        status.connected = !active_connected.is_empty();
    }
    status.mark_dirty();
}

pub(crate) fn publish_peer_outputs(
    status: &Arc<StatusFeed>,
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
    status.mark_dirty();
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_config::{NetworkStore, PeerStore};
    use limina_ipc::Status;

    #[test]
    fn connected_status_is_scoped_to_the_active_network() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = PeerId([0x11; 16]);
        let peer_tls =
            limina_tls::TlsIdentity::from_ed25519_key([0x22; 32]).expect("peer tls identity");
        let (peer, _) = limina_tls::verify_self_signed_ed25519_cert(peer_tls.cert_der())
            .expect("peer identity");
        let peer_cert = peer_tls.cert_der().to_vec();
        let mut networks = NetworkState::load(
            NetworkStore::load(dir.path().join("networks.toml")).expect("nets"),
            local,
        )
        .expect("network state");
        let home = networks.create_active("home").expect("home");
        let office = "office-id".to_owned();
        networks
            .join(
                &office,
                "office",
                limina_layout::Topology::empty(local, "local").announcement(),
            )
            .expect("office");
        assert_ne!(home, office);
        let store = Arc::new(Mutex::new(
            PeerStore::load(dir.path().join("peers.toml")).expect("peers"),
        ));
        for network in [&home, &office] {
            store
                .lock()
                .expect("peer store")
                .upsert(
                    PeerRecord::new_with_cert(peer, "peer", peer_cert.clone())
                        .expect("record")
                        .with_network(network.clone())
                        .expect("membership"),
                )
                .expect("store peer");
        }
        let status = Arc::new(StatusFeed::new(Status::default()));
        let networks = Arc::new(Mutex::new(networks));
        let connected = HashSet::from([peer]);
        refresh_network_status(&status, &networks, &store, &connected);
        let status = status.lock().expect("status");
        assert!(status.connected);
        assert_eq!(status.active_network.as_deref(), Some(home.as_str()));
        let active_peer = status
            .peers
            .iter()
            .find(|view| view.peer_id == hex(&peer.0))
            .expect("active peer");
        assert!(active_peer.connected);
        let dormant = status
            .networks
            .iter()
            .find(|view| view.id == office)
            .expect("dormant network");
        assert!(
            dormant.members.iter().all(|member| !member.connected),
            "dormant network members must not inherit active online state"
        );
    }
}

//! Status projections shared by the runtime, control, and pairing services.

use crate::input_telemetry::InputTelemetry;
use crate::runtime::network_state::NetworkRuntimeState;
use crate::status_feed::StatusFeed;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use limina_config::{NetworkStore, PeerRecord, PeerStore};
use limina_ipc::{NetworkView, PeerOutputs, PeerView};
use limina_node::hex;
use limina_node::network::NetworkState;
use limina_proto::{OutputAnnounce, PeerId};

fn live_peer_fields(
    peer: PeerId,
    versions: Option<&HashMap<PeerId, String>>,
    rtt: Option<&HashMap<PeerId, (u32, u32)>>,
) -> (Option<String>, Option<u32>, Option<u32>) {
    let app_version = versions.and_then(|map| map.get(&peer).cloned());
    let (rtt_ms, rttvar_ms) = rtt
        .and_then(|map| map.get(&peer).copied())
        .map_or((None, None), |(srtt, rttvar)| (Some(srtt), Some(rttvar)));
    (app_version, rtt_ms, rttvar_ms)
}

fn peer_view_live(
    record: &PeerRecord,
    connected: bool,
    versions: Option<&HashMap<PeerId, String>>,
    rtt: Option<&HashMap<PeerId, (u32, u32)>>,
) -> PeerView {
    let (app_version, rtt_ms, rttvar_ms) = live_peer_fields(record.peer_id, versions, rtt);
    PeerView {
        peer_id: hex(&record.peer_id.0),
        name: record.name.clone(),
        address: record.address.clone(),
        pinned_address: record.pinned_address.clone(),
        connected,
        app_version,
        rtt_ms,
        rttvar_ms,
    }
}

pub(crate) fn peer_views(store: &PeerStore, connected: &HashSet<PeerId>) -> Vec<PeerView> {
    store
        .iter()
        .map(|record| peer_view_live(record, connected.contains(&record.peer_id), None, None))
        .collect()
}

fn network_views_live(
    networks: &NetworkStore,
    store: &Arc<Mutex<PeerStore>>,
    connected: &HashSet<PeerId>,
    active: Option<&str>,
    versions: Option<&HashMap<PeerId, String>>,
    rtt: Option<&HashMap<PeerId, (u32, u32)>>,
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
                    peer_view_live(record, connected, versions, rtt)
                })
                .collect(),
            topology: network.topology.clone(),
        })
        .collect()
}

pub(crate) fn network_views(
    networks: &NetworkStore,
    store: &Arc<Mutex<PeerStore>>,
    connected: &HashSet<PeerId>,
    active: Option<&str>,
) -> Vec<NetworkView> {
    network_views_live(networks, store, connected, active, None, None)
}

fn overlay_peer_live(
    peer: &mut PeerView,
    versions: &HashMap<PeerId, String>,
    rtt: &HashMap<PeerId, (u32, u32)>,
) {
    let Some(peer_id) = limina_proto::parse_peer_id_hex(&peer.peer_id) else {
        return;
    };
    peer.app_version = versions.get(&peer_id).cloned();
    if let Some((srtt, rttvar)) = rtt.get(&peer_id).copied() {
        peer.rtt_ms = Some(srtt);
        peer.rttvar_ms = Some(rttvar);
    } else {
        peer.rtt_ms = None;
        peer.rttvar_ms = None;
    }
}

fn existing_live_maps(
    status: &limina_ipc::Status,
) -> (HashMap<PeerId, String>, HashMap<PeerId, (u32, u32)>) {
    let mut versions = HashMap::new();
    let mut rtt = HashMap::new();
    let peers = status.peers.iter().chain(
        status
            .networks
            .iter()
            .flat_map(|network| network.members.iter()),
    );
    for peer in peers {
        let Some(peer_id) = limina_proto::parse_peer_id_hex(&peer.peer_id) else {
            continue;
        };
        if let Some(version) = peer.app_version.as_ref() {
            versions.insert(peer_id, version.clone());
        }
        if let (Some(srtt), Some(rttvar)) = (peer.rtt_ms, peer.rttvar_ms) {
            rtt.insert(peer_id, (srtt, rttvar));
        }
    }
    (versions, rtt)
}

pub(crate) fn project_peer_live(
    status: &mut limina_ipc::Status,
    versions: &HashMap<PeerId, String>,
    rtt: &HashMap<PeerId, (u32, u32)>,
) {
    for peer in &mut status.peers {
        overlay_peer_live(peer, versions, rtt);
    }
    for network in &mut status.networks {
        for member in &mut network.members {
            overlay_peer_live(member, versions, rtt);
        }
    }
}

pub(crate) fn refresh_runtime_network_status(
    status: &Arc<StatusFeed>,
    network: &NetworkRuntimeState,
    telemetry: &InputTelemetry,
) {
    refresh_network_status_live(
        status,
        &network.network_state,
        &network.peer_store,
        &network.connected,
        Some(&network.peer_app_versions),
        Some(&telemetry.mesh_rtt),
    );
}

pub(crate) fn refresh_network_status(
    status: &Arc<StatusFeed>,
    networks: &Arc<Mutex<NetworkState>>,
    store: &Arc<Mutex<PeerStore>>,
    connected: &HashSet<PeerId>,
) {
    refresh_network_status_live(status, networks, store, connected, None, None);
}

fn refresh_network_status_live(
    status: &Arc<StatusFeed>,
    networks: &Arc<Mutex<NetworkState>>,
    store: &Arc<Mutex<PeerStore>>,
    connected: &HashSet<PeerId>,
    versions: Option<&HashMap<PeerId, String>>,
    rtt: Option<&HashMap<PeerId, (u32, u32)>>,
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
    let mut views = network_views_live(
        state.store(),
        store,
        &active_connected,
        active.as_deref(),
        versions,
        rtt,
    );
    let mut active_peers = active
        .as_deref()
        .map(|id| {
            store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter_network(id)
                .map(|record| {
                    peer_view_live(
                        record,
                        active_connected.contains(&record.peer_id),
                        versions,
                        rtt,
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if let Ok(mut status) = status.lock() {
        if versions.is_none() && rtt.is_none() {
            let (versions, rtt) = existing_live_maps(&status);
            for peer in &mut active_peers {
                overlay_peer_live(peer, &versions, &rtt);
            }
            for network in &mut views {
                for member in &mut network.members {
                    overlay_peer_live(member, &versions, &rtt);
                }
            }
        }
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
    fn live_peer_projection_uses_each_peers_version_and_rtt() {
        let first = PeerId([0x21; 16]);
        let second = PeerId([0x22; 16]);
        let mut status = Status {
            peers: vec![
                PeerView {
                    peer_id: hex(&first.0),
                    name: "first".to_owned(),
                    address: None,
                    pinned_address: None,
                    connected: true,
                    app_version: None,
                    rtt_ms: None,
                    rttvar_ms: None,
                },
                PeerView {
                    peer_id: hex(&second.0),
                    name: "second".to_owned(),
                    address: None,
                    pinned_address: None,
                    connected: true,
                    app_version: None,
                    rtt_ms: None,
                    rttvar_ms: None,
                },
            ],
            ..Status::default()
        };
        let versions = HashMap::from([(first, "0.4.0".to_owned()), (second, "0.5.0".to_owned())]);
        let rtt = HashMap::from([(first, (12, 3)), (second, (48, 9))]);
        project_peer_live(&mut status, &versions, &rtt);
        assert_eq!(status.peers[0].app_version.as_deref(), Some("0.4.0"));
        assert_eq!(status.peers[0].rtt_ms, Some(12));
        assert_eq!(status.peers[0].rttvar_ms, Some(3));
        assert_eq!(status.peers[1].app_version.as_deref(), Some("0.5.0"));
        assert_eq!(status.peers[1].rtt_ms, Some(48));
        assert_eq!(status.peers[1].rttvar_ms, Some(9));
    }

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

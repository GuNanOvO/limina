//! Network, topology, and discovery state owned by the runtime.

use super::network::AUTHORITATIVE_TOMBSTONE_EPOCH;
use super::*;
use limina_proto::{LayoutAnnounce, OutputAnnounce};

fn project_layout_locked(
    state: &NetworkState,
    graph: &mut Layout,
    local: PeerId,
    connected: &HashSet<PeerId>,
    peer_outputs: &HashMap<PeerId, (u64, Vec<OutputAnnounce>)>,
) -> Option<(LayoutAnnounce, bool)> {
    let projection = {
        let topology = state.topology()?;
        crate::layout_projection::project(topology, local, graph.outputs(), connected, peer_outputs)
    };
    graph
        .set(
            projection.announcement.outputs,
            projection.announcement.edges,
        )
        .ok()?;
    Some((graph.announcement(), projection.unresolved_warning))
}

pub(super) fn project_layout_from_topology(
    state: &NetworkState,
    layout: &Arc<Mutex<Layout>>,
    local: PeerId,
) -> Option<LayoutAnnounce> {
    let mut graph = layout
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    project_layout_locked(state, &mut graph, local, &HashSet::new(), &HashMap::new())
        .map(|(announcement, _)| announcement)
}

pub(super) fn sync_layout_from_topology(network: &NetworkRuntimeState, status: &Arc<StatusFeed>) {
    let mut graph = network
        .layout
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let projected = {
        let state = network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        project_layout_locked(
            &state,
            &mut graph,
            network.local,
            &network.connected,
            &network.peer_outputs,
        )
    };
    drop(graph);
    let Some((announcement, unresolved_warning)) = projected else {
        return;
    };
    if let Ok(mut status) = status.lock() {
        status.layout_revision = Some(announcement.revision);
        status.layout = Some(announcement);
        // Only clear a dropped-edge/topology warning when the projection has
        // actually restored the seam graph on the current outputs.
        if !unresolved_warning {
            status.layout_warning = None;
        }
    }
}

pub(crate) struct NetworkRuntimeState {
    pub(crate) peer_store: Arc<Mutex<PeerStore>>,
    pub(super) layout: Arc<Mutex<Layout>>,
    pub(super) local: PeerId,
    pub(super) name: String,
    pub(crate) network_state: Arc<Mutex<NetworkState>>,
    pub(super) identity: Arc<Identity>,
    pub(super) pairing: Arc<PairingService>,
    pub(super) peer_outputs: HashMap<PeerId, (u64, Vec<OutputAnnounce>)>,
    pub(super) discovery_announcement: Option<Arc<Mutex<limina_discovery::Announcement>>>,
    pub(super) away_network: Option<String>,
    /// Cached from `network_state.active()` so the per-event pointer and edge
    /// paths do not take the network-state mutex.
    pub(super) active_network: Option<String>,
    pub(crate) network_presence: NetworkPresence,
    pub(crate) connected: HashSet<PeerId>,
    pub(super) outputs_revision: u64,
    pub(crate) peer_app_versions: HashMap<PeerId, String>,
}

impl NetworkRuntimeState {
    pub(crate) fn clear_connected(&mut self) {
        self.connected.clear();
        self.peer_app_versions.clear();
    }
    /// Refresh the cached active network from the shared network state.
    /// Call after any mutation that activates, joins, leaves, or closes a
    /// network when not already followed by `refresh_discovery_announcement`.
    pub(super) fn sync_active_network(&mut self) {
        self.active_network = self
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active()
            .map(ToOwned::to_owned);
    }

    pub(super) fn active_network(&self) -> Option<&str> {
        self.active_network.as_deref()
    }

    pub(super) fn refresh_discovery_announcement(&mut self) {
        let (network_id, network_name) = {
            let state = self
                .network_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let network_id = state.active().map(ToOwned::to_owned);
            let network_name = network_id.as_ref().and_then(|id| {
                state
                    .store()
                    .get(id)
                    .map(|record| limina_node::naming::network_display_name(Some(&record.name)))
            });
            (network_id, network_name)
        };
        self.active_network = network_id.clone();
        let Some(shared) = self.discovery_announcement.as_ref() else {
            return;
        };
        if let Ok(mut announcement) = shared.lock() {
            announcement.name = self.name.clone();
            announcement.network_id = network_id;
            announcement.network_name = network_name;
        }
    }

    pub(super) fn clear_discovery_announcement_network(&mut self) {
        self.sync_active_network();
        let Some(shared) = self.discovery_announcement.as_ref() else {
            return;
        };
        if let Ok(mut announcement) = shared.lock() {
            announcement.network_id = None;
            announcement.network_name = None;
        }
    }

    pub(super) fn closed_network_tombstones(&self) -> Vec<MeshMessage> {
        let state = self
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .store()
            .iter()
            .filter(|network| network.closed)
            .map(|network| MeshMessage::NetworkClosed {
                network: network.id.clone(),
                epoch: AUTHORITATIVE_TOMBSTONE_EPOCH,
                by: hex(&self.local.0),
            })
            .collect()
    }
}
pub(crate) fn hex_decode(text: &str) -> Option<Vec<u8>> {
    limina_proto::decode_hex(text)
}

fn address_port(address: &str) -> Option<u16> {
    address
        .parse::<std::net::SocketAddr>()
        .ok()
        .map(|address| address.port())
        .or_else(|| {
            address
                .rsplit_once(':')
                .and_then(|(_, port)| port.parse().ok())
        })
}

pub(crate) fn member_info(record: &PeerRecord) -> MemberInfo {
    let session_port = if record.session_port != 0 {
        record.session_port
    } else {
        record
            .address
            .as_deref()
            .and_then(address_port)
            .unwrap_or(SESSION_PORT)
    };
    MemberInfo {
        peer_id: hex(&record.peer_id.0),
        name: record.name.clone(),
        address: record.address.clone(),
        cert: Some(hex(&record.cert)),
        session_port,
    }
}

pub(crate) fn member_record(info: &MemberInfo, network: &str) -> Option<PeerRecord> {
    let peer_id = parse_peer(&info.peer_id)?;
    let cert = info.cert.as_deref().and_then(hex_decode)?;
    let (cert_peer, _) = limina_tls::verify_self_signed_ed25519_cert(&cert).ok()?;
    if cert_peer != peer_id {
        return None;
    }
    let session_port = if info.session_port != 0 {
        info.session_port
    } else {
        info.address
            .as_deref()
            .and_then(address_port)
            .unwrap_or(SESSION_PORT)
    };
    let record = PeerRecord::new_with_cert(peer_id, info.name.clone(), cert)
        .ok()?
        .with_session_port(session_port);
    let record = match info.address.as_ref() {
        Some(address) => record.with_address(address.clone()).ok()?,
        None => record,
    };
    record.with_network(network).ok()
}

pub(crate) fn build_snapshot(
    networks: &Arc<Mutex<NetworkState>>,
    store: &Arc<Mutex<PeerStore>>,
    local: PeerId,
    local_name: &str,
    cert: &[u8],
    local_session_port: u16,
) -> Option<MeshMessage> {
    let state = networks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let network = state.active()?.to_owned();
    let topology = state.topology().map(|topology| topology.announcement());
    let epoch = state
        .store()
        .get(&network)
        .map(|record| record.membership_epoch)
        .unwrap_or(1);
    let mut members = Vec::new();
    members.push(MemberInfo {
        peer_id: hex(&local.0),
        name: local_name.to_owned(),
        address: None,
        cert: Some(hex(cert)),
        session_port: local_session_port,
    });
    for record in store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter_network(&network)
    {
        if record.peer_id != local {
            members.push(member_info(record));
        }
    }
    let network_name = state
        .store()
        .get(&network)
        .map(|record| record.name.clone());
    let removed_members = state.removed_members_ordered();
    tracing::info!(%network, members=members.len(), tombstones=removed_members.len(), "network snapshot built");
    Some(MeshMessage::NetworkSnapshot {
        network,
        network_name,
        removed_members,
        epoch,
        members,
        topology,
    })
}

#[cfg(test)]
mod tests {
    use super::hex_decode;

    #[test]
    fn hex_decode_rejects_multibyte_utf8_without_panicking() {
        let mixed = "中文中文中文中文中文中文中文中文中文中文中";
        assert_eq!(hex_decode(mixed), None);
        assert_eq!(hex_decode("00ff10"), Some(vec![0x00, 0xff, 0x10]));
        assert_eq!(hex_decode("0"), None);
        assert_eq!(hex_decode("zz"), None);
    }
}

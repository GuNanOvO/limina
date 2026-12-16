//! Network, topology, and discovery state owned by the runtime.

use super::network::AUTHORITATIVE_TOMBSTONE_EPOCH;
use super::*;

pub(super) struct NetworkRuntimeState {
    pub(super) peer_store: Arc<Mutex<PeerStore>>,
    pub(super) layout: Arc<Mutex<Layout>>,
    pub(super) layout_path: PathBuf,
    pub(super) local: PeerId,
    pub(super) name: String,
    pub(super) network_state: Arc<Mutex<NetworkState>>,
    pub(super) identity: Arc<Identity>,
    pub(super) pairing: Arc<PairingService>,
    pub(super) peer_outputs: HashMap<PeerId, (u64, Vec<OutputAnnounce>)>,
    pub(super) discovery_announcement: Option<Arc<Mutex<limina_discovery::Announcement>>>,
    pub(super) away_network: Option<String>,
    pub(super) network_presence: NetworkPresence,
    pub(super) connected: HashSet<PeerId>,
}

impl NetworkRuntimeState {
    pub(super) fn refresh_discovery_announcement(&self) {
        let Some(shared) = self.discovery_announcement.as_ref() else {
            return;
        };
        let (network_id, network_name) = {
            let state = self.network_state.lock().expect("network state mutex");
            let network_id = state.active().map(ToOwned::to_owned);
            let network_name = network_id.as_ref().and_then(|id| {
                state
                    .store()
                    .get(id)
                    .map(|record| limina_node::naming::network_display_name(Some(&record.name)))
            });
            (network_id, network_name)
        };
        if let Ok(mut announcement) = shared.lock() {
            announcement.name = self.name.clone();
            announcement.network_id = network_id;
            announcement.network_name = network_name;
        }
    }

    pub(super) fn clear_discovery_announcement_network(&self) {
        let Some(shared) = self.discovery_announcement.as_ref() else {
            return;
        };
        if let Ok(mut announcement) = shared.lock() {
            announcement.network_id = None;
            announcement.network_name = None;
        }
    }

    pub(super) fn closed_network_tombstones(&self) -> Vec<MeshMessage> {
        let state = self.network_state.lock().expect("network state mutex");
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

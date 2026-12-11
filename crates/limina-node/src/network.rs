//! Durable multi-network state. A node can keep any number of networks, but
//! only the active one is materialized in the mesh. Closed networks remain as
//! tombstones so stale invitations cannot resurrect them.

use getrandom::getrandom;
use limina_config::{
    NEW_NETWORK_NAME, NetworkRecord, NetworkStore, PeerStore, UNNAMED_DEVICE_NAME,
    is_legacy_placeholder_name,
};
use limina_layout::Topology;
use limina_proto::{PeerId, Side, TopologyAnnounce};

pub struct NetworkState {
    store: NetworkStore,
    local: PeerId,
    local_name: String,
    topology: Option<Topology>,
}

impl NetworkState {
    pub fn load(store: NetworkStore, local: PeerId) -> Result<Self, Box<dyn std::error::Error>> {
        let topology = match store.active_record() {
            Some(record) => record
                .topology
                .clone()
                .and_then(|announce| Topology::from_announcement(announce).ok()),
            None => None,
        };
        Ok(Self {
            store,
            local,
            local_name: "node".to_owned(),
            topology,
        })
    }

    pub fn store(&self) -> &NetworkStore {
        &self.store
    }

    pub fn active(&self) -> Option<&str> {
        self.store.active()
    }

    pub fn topology(&self) -> Option<&Topology> {
        self.topology.as_ref()
    }

    pub fn create(&mut self, name: &str) -> Result<(String, bool), Box<dyn std::error::Error>> {
        let id = random_network_id()?;
        let topology = Topology::empty(self.local, &self.local_name);
        let mut record = NetworkRecord::new(id.clone(), name)?;
        record.topology = Some(topology.announcement());
        self.store.upsert(record)?;
        let active = self.store.active().is_none();
        if active {
            self.store.set_active(Some(id.clone()))?;
            self.topology = Some(topology);
        }
        Ok((id, active))
    }

    pub fn create_active(&mut self, name: &str) -> Result<String, Box<dyn std::error::Error>> {
        let (id, _) = self.create(name)?;
        if self.store.active() != Some(id.as_str()) {
            let topology = self
                .store
                .get(&id)
                .and_then(|record| record.topology.clone())
                .and_then(|announce| Topology::from_announcement(announce).ok())
                .unwrap_or_else(|| Topology::empty(self.local, &self.local_name));
            self.store.set_active(Some(id.clone()))?;
            self.topology = Some(topology);
            self.persist_topology()?;
        }
        Ok(id)
    }

    pub fn ensure_active(&mut self, name: &str) -> Result<String, Box<dyn std::error::Error>> {
        if let Some(id) = self.store.active().map(ToOwned::to_owned) {
            if self.topology.is_none() {
                self.topology = Some(Topology::empty(self.local, &self.local_name));
                self.persist_topology()?;
            }
            return Ok(id);
        }
        let existing = self
            .store
            .iter()
            .find(|network| !network.closed)
            .map(|network| network.id.clone());
        if let Some(id) = existing {
            self.activate(&id)?;
            return Ok(id);
        }
        self.create_active(name)
    }

    pub fn activate(&mut self, id: &str) -> Result<(), Box<dyn std::error::Error>> {
        let record = self.store.get(id).ok_or("unknown network")?;
        if record.closed {
            return Err("network is closed".into());
        }
        let topology = record
            .topology
            .clone()
            .and_then(|announce| Topology::from_announcement(announce).ok())
            .unwrap_or_else(|| Topology::empty(self.local, &self.local_name));
        self.store.set_active(Some(id.to_owned()))?;
        self.topology = Some(topology);
        self.persist_topology()?;
        Ok(())
    }

    /// Store a joined network. If there is no active network it becomes active;
    /// otherwise it is kept dormant so capture never spans two networks.
    pub fn join(
        &mut self,
        id: &str,
        name: &str,
        topology: TopologyAnnounce,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        if self.store.get(id).is_some_and(|network| network.closed) {
            return Err("network is closed".into());
        }
        let mut record = NetworkRecord::new(id, name)?;
        record.topology = Some(topology.clone());
        record.membership_epoch = record.membership_epoch.max(1);
        self.store.upsert(record)?;
        if self.store.active().is_none() {
            self.store.set_active(Some(id.to_owned()))?;
            self.topology = Some(Topology::from_announcement(topology)?);
            return Ok(true);
        }
        Ok(false)
    }

    /// Remove the active network from this node. Other networks stay dormant.
    pub fn leave_active(&mut self) -> Result<Option<String>, Box<dyn std::error::Error>> {
        let Some(id) = self.store.active().map(ToOwned::to_owned) else {
            return Ok(None);
        };
        self.topology = None;
        self.store.remove(&id)?;
        Ok(Some(id))
    }

    pub fn close_active(
        &mut self,
        epoch: u64,
    ) -> Result<Option<String>, Box<dyn std::error::Error>> {
        let Some(id) = self.store.active().map(ToOwned::to_owned) else {
            return Ok(None);
        };
        self.topology = None;
        self.store.mark_closed(&id, epoch)?;
        Ok(Some(id))
    }

    pub fn close_remote(&mut self, id: &str, epoch: u64) -> Result<(), Box<dyn std::error::Error>> {
        let was_active = self.store.active() == Some(id);
        self.store.mark_closed(id, epoch)?;
        if was_active {
            self.topology = None;
        }
        Ok(())
    }

    pub fn apply_topology(
        &mut self,
        announce: TopologyAnnounce,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let Some(topology) = self.topology.as_mut() else {
            return Ok(false);
        };
        match topology.apply(announce) {
            Ok(()) => {
                self.persist_topology()?;
                Ok(true)
            }
            Err(limina_layout::LayoutError::StaleRevision) => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    pub fn replace_topology(
        &mut self,
        announcement: TopologyAnnounce,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let topology = Topology::from_announcement(announcement)?;
        self.topology = Some(topology);
        self.persist_topology()?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn set_edge(
        &mut self,
        from: PeerId,
        side: Side,
        to: PeerId,
    ) -> Result<Option<TopologyAnnounce>, Box<dyn std::error::Error>> {
        let Some(topology) = self.topology.as_mut() else {
            return Ok(None);
        };
        let announce = topology.set_edge(self.local, from, side, to)?;
        self.persist_topology()?;
        Ok(Some(announce))
    }

    /// Attach a newly admitted node to a free side so the default graph stays
    /// connected. The operator can move it later; extra nodes stay unplaced.
    pub fn place_new_member(
        &mut self,
        peer: PeerId,
    ) -> Result<Option<TopologyAnnounce>, Box<dyn std::error::Error>> {
        let Some(topology) = self.topology.as_mut() else {
            return Ok(None);
        };
        if topology
            .edges()
            .iter()
            .any(|edge| edge.from == peer || edge.to == peer)
        {
            return Ok(None);
        }
        let nodes: Vec<PeerId> = topology.nodes().iter().map(|node| node.peer).collect();
        for from in
            std::iter::once(self.local).chain(nodes.into_iter().filter(|id| *id != self.local))
        {
            for side in [Side::Right, Side::Left, Side::Bottom, Side::Top] {
                let occupied = topology
                    .edges()
                    .iter()
                    .any(|edge| edge.from == from && edge.side == side);
                if !occupied {
                    let announce = topology.set_edge(self.local, from, side, peer)?;
                    self.persist_topology()?;
                    return Ok(Some(announce));
                }
            }
        }
        Ok(None)
    }

    pub fn add_member(
        &mut self,
        peer: PeerId,
        name: &str,
    ) -> Result<Option<TopologyAnnounce>, Box<dyn std::error::Error>> {
        let local = self.local;
        let changed = {
            let Some(topology) = self.topology.as_mut() else {
                return Ok(None);
            };
            let announce = topology.upsert_node(peer, name)?;
            if announce.is_some() {
                topology.set_author(local);
                Some(topology.announcement())
            } else {
                None
            }
        };
        if changed.is_some() {
            self.bump_membership()?;
            self.persist_topology()?;
        }
        Ok(changed)
    }

    pub fn remove_member(
        &mut self,
        peer: PeerId,
    ) -> Result<Option<TopologyAnnounce>, Box<dyn std::error::Error>> {
        let local = self.local;
        let changed = {
            let Some(topology) = self.topology.as_mut() else {
                return Ok(None);
            };
            let announce = topology.remove_node(peer)?;
            if announce.is_some() {
                topology.set_author(local);
                Some(topology.announcement())
            } else {
                None
            }
        };
        if changed.is_some() {
            self.bump_membership()?;
            self.persist_topology()?;
        }
        Ok(changed)
    }

    /// Separate stored display labels from old hostname-derived network names
    /// and placeholder member names. This is a migration, not an ownership or
    /// authorization decision.
    pub fn migrate_names(&mut self, device_name: &str) -> Result<(), Box<dyn std::error::Error>> {
        let ids: Vec<String> = self
            .store
            .iter()
            .map(|network| network.id.clone())
            .collect();
        for id in ids {
            if let Some(mut record) = self.store.get(&id).cloned() {
                if record.name == device_name || is_legacy_placeholder_name(&record.name) {
                    record.name = NEW_NETWORK_NAME.to_owned();
                    self.store.upsert(record)?;
                }
            }
        }
        let mut changed = false;
        if let Some(topology) = self.topology.as_mut() {
            let nodes: Vec<(PeerId, String)> = topology
                .nodes()
                .iter()
                .map(|node| (node.peer, node.name.clone()))
                .collect();
            for (peer, name) in nodes {
                if is_legacy_placeholder_name(&name)
                    && topology.upsert_node(peer, UNNAMED_DEVICE_NAME)?.is_some()
                {
                    changed = true;
                }
            }
        }
        if changed {
            self.persist_topology()?;
        }
        Ok(())
    }

    pub fn set_local_name(&mut self, name: &str) {
        self.local_name = name.to_owned();
        let local = self.local;
        let changed = {
            let Some(topology) = self.topology.as_mut() else {
                return;
            };
            match topology.upsert_node(local, name) {
                Ok(Some(_)) => {
                    topology.set_author(local);
                    true
                }
                _ => false,
            }
        };
        if changed {
            let _ = self.persist_topology();
        }
    }

    /// Build a topology for the pre-network peer store. This preserves the old
    /// point-to-point layout while introducing the network abstraction.
    pub fn migrate_legacy(
        &mut self,
        peers: &PeerStore,
        layout: Option<&limina_proto::LayoutAnnounce>,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let id = create_legacy_id();
        let mut topology = Topology::empty(self.local, &self.local_name);
        for peer in peers.iter() {
            topology.upsert_node(peer.peer_id, &peer.name)?;
        }
        if let Some(layout) = layout {
            for edge in layout.edges.iter().filter(|edge| edge.from_output == 0) {
                if edge.to_peer != self.local && topology.contains(edge.to_peer) {
                    let _ = topology.set_edge(self.local, self.local, edge.side, edge.to_peer);
                }
            }
        }
        let mut record = NetworkRecord::new(id.clone(), "Legacy")?;
        record.topology = Some(topology.announcement());
        self.store.upsert(record)?;
        self.store.set_active(Some(id.clone()))?;
        self.topology = Some(topology);
        Ok(id)
    }

    fn bump_membership(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let Some(id) = self.store.active().map(ToOwned::to_owned) else {
            return Ok(());
        };
        if let Some(mut record) = self.store.get(&id).cloned() {
            record.membership_epoch = record.membership_epoch.saturating_add(1);
            self.store.upsert(record)?;
        }
        Ok(())
    }

    fn persist_topology(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let Some(id) = self.store.active().map(ToOwned::to_owned) else {
            return Ok(());
        };
        let Some(topology) = self.topology.as_ref() else {
            return Ok(());
        };
        let mut record = self
            .store
            .get(&id)
            .cloned()
            .ok_or("active network disappeared")?;
        record.topology = Some(topology.announcement());
        self.store.upsert(record)?;
        Ok(())
    }
}

fn create_legacy_id() -> String {
    limina_config::LEGACY_NETWORK.to_owned()
}

fn random_network_id() -> Result<String, Box<dyn std::error::Error>> {
    let mut bytes = [0u8; 16];
    getrandom(&mut bytes).map_err(|_| "random source failed")?;
    let mut out = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        write!(out, "{byte:02x}")?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creating_and_switching_keeps_one_active() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = PeerId([1; 16]);
        let store = NetworkStore::load(dir.path().join("networks.toml")).expect("load");
        let mut state = NetworkState::load(store, local).expect("state");
        let first = state.create_active("one").expect("first");
        let second = state.create_active("two").expect("second");
        assert_eq!(state.active(), Some(second.as_str()));
        state.activate(&first).expect("activate");
        assert_eq!(state.active(), Some(first.as_str()));
        state.leave_active().expect("leave");
        assert_eq!(state.active(), None);
    }

    #[test]
    fn topology_uses_signed_pairing_name_over_unsigned_hello() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = PeerId([1; 16]);
        let other = PeerId([2; 16]);
        let store = NetworkStore::load(dir.path().join("networks.toml")).expect("load");
        let mut state = NetworkState::load(store, local).expect("state");
        state.create_active("home").expect("network");
        let name = crate::naming::trusted_peer_name(Some("Studio"), Some("Other"));
        state.add_member(other, &name).expect("member");
        assert_eq!(
            state.topology().expect("topology").node_name(other),
            Some("Studio")
        );
    }

    #[test]
    fn old_network_and_member_names_are_not_device_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = PeerId([1; 16]);
        let path = dir.path().join("networks.toml");
        let store = NetworkStore::load(&path).expect("load");
        let mut state = NetworkState::load(store, local).expect("state");
        let id = state.create_active("device-name").expect("network");
        state.add_member(PeerId([2; 16]), "paired").expect("member");
        state.migrate_names("device-name").expect("migrate");
        assert_eq!(
            state.store().get(&id).expect("network").name,
            NEW_NETWORK_NAME
        );
        assert!(
            state
                .topology()
                .expect("topology")
                .nodes()
                .iter()
                .all(|node| node.name != "paired")
        );
    }

    #[test]
    fn topology_persists_through_reload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = PeerId([1; 16]);
        let other = PeerId([2; 16]);
        let path = dir.path().join("networks.toml");
        let store = NetworkStore::load(&path).expect("load");
        let mut state = NetworkState::load(store, local).expect("state");
        let id = state.create_active("one").expect("network");
        state.add_member(other, "two").expect("member");
        state.set_edge(local, Side::Right, other).expect("edge");
        drop(state);
        let store = NetworkStore::load(&path).expect("reload");
        let state = NetworkState::load(store, local).expect("state");
        assert_eq!(state.active(), Some(id.as_str()));
        assert_eq!(state.topology().expect("topology").edges().len(), 2);
    }
}

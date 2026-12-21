//! Durable multi-network state. A node can keep any number of networks, but
//! only the active one is materialized in the mesh. Closed networks remain as
//! tombstones so stale invitations cannot resurrect them.

use getrandom::getrandom;
use limina_config::{NetworkRecord, NetworkStore};
use limina_layout::Topology;
use limina_proto::{NodePresence, PeerId, Side, TopologyAnnounce};

#[derive(Clone)]
pub struct NetworkState {
    store: NetworkStore,
    local: PeerId,
    local_name: String,
    topology: Option<Topology>,
    /// Tombstone peers in removal order (oldest first). The bounded tail is
    /// kept so eviction drops the earliest removals rather than peer-id order.
    removed_members: Vec<PeerId>,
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
        let removed_members = store
            .active_record()
            .map(|record| record.removed_members.clone())
            .unwrap_or_default();
        Ok(Self {
            store,
            local,
            local_name: "node".to_owned(),
            topology,
            removed_members,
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

    pub fn removed_members(&self) -> std::collections::HashSet<PeerId> {
        self.removed_members.iter().copied().collect()
    }

    /// Tombstones in removal order, bounded to the newest entries.
    pub fn removed_members_ordered(&self) -> Vec<PeerId> {
        let skip = self
            .removed_members
            .len()
            .saturating_sub(limina_mesh::MAX_NETWORK_TOMBSTONES);
        self.removed_members.iter().skip(skip).copied().collect()
    }

    fn record_removed_member(&mut self, peer: PeerId) -> bool {
        if self.removed_members.contains(&peer) {
            false
        } else {
            self.removed_members.push(peer);
            true
        }
    }

    /// Persist the current network record set (used after a failed
    /// cross-store transaction restores the in-memory snapshot).
    pub fn persist_store(&self) -> Result<(), Box<dyn std::error::Error>> {
        self.store.persist().map_err(Into::into)
    }

    fn lock_state(&self) -> Result<limina_config::ConfigStateLock, Box<dyn std::error::Error>> {
        Ok(limina_config::lock_config_state(self.store.path())?)
    }

    /// Persist a tombstone while the caller already holds the config-state
    /// lock. Returning the store error is essential: a snapshot that could not
    /// durably record the removal must be rejected, not silently accepted.
    pub fn remember_removed_member(
        &mut self,
        peer: PeerId,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !self.record_removed_member(peer) {
            return Ok(());
        }
        self.persist_removed_members()
    }

    pub fn clear_removed_member(&mut self, peer: PeerId) -> Result<(), Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
        let before = self.removed_members.len();
        self.removed_members.retain(|item| *item != peer);
        if self.removed_members.len() != before {
            self.persist_removed_members()?;
        }
        Ok(())
    }

    fn persist_removed_members(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let Some(id) = self.store.active().map(ToOwned::to_owned) else {
            return Ok(());
        };
        let Some(mut record) = self.store.get(&id).cloned() else {
            return Ok(());
        };
        let excess = self
            .removed_members
            .len()
            .saturating_sub(limina_mesh::MAX_NETWORK_TOMBSTONES);
        if excess > 0 {
            self.removed_members.drain(..excess);
        }
        record.removed_members = self.removed_members.clone();
        self.store.upsert(record)?;
        Ok(())
    }

    pub fn create(&mut self, name: &str) -> Result<(String, bool), Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
        let id = random_network_id()?;
        let topology = Topology::empty(self.local, &self.local_name);
        let mut record = NetworkRecord::new(id.clone(), name)?;
        record.topology = Some(topology.announcement());
        self.store.upsert(record)?;
        let active = self.store.active().is_none();
        if active {
            self.store.set_active(Some(id.clone()))?;
            self.topology = Some(topology);
            self.removed_members.clear();
        }
        Ok((id, active))
    }

    pub fn create_active(&mut self, name: &str) -> Result<String, Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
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
            self.removed_members = self
                .store
                .get(&id)
                .map(|record| record.removed_members.clone())
                .unwrap_or_default();
            self.persist_topology()?;
        }
        Ok(id)
    }

    pub fn ensure_active(&mut self, name: &str) -> Result<String, Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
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
        let _lock = self.lock_state()?;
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
        self.removed_members = self
            .store
            .get(id)
            .map(|record| record.removed_members.clone())
            .unwrap_or_default();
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
        let _lock = self.lock_state()?;
        let existing = self.store.get(id).cloned();
        if existing.as_ref().is_some_and(|network| network.closed) {
            return Err("network is closed".into());
        }
        let mut record = NetworkRecord::new(id, name)?;
        record.membership_epoch = existing
            .as_ref()
            .map(|network| network.membership_epoch)
            .unwrap_or(1)
            .max(1);
        record.removed_members = existing
            .as_ref()
            .map(|network| network.removed_members.clone())
            .unwrap_or_default();
        // Re-joining an existing open network preserves its topology; the
        // invitation's bootstrap topology is only used for a new network.
        record.topology = if self.store.active() == Some(id) {
            self.topology
                .as_ref()
                .map(Topology::announcement)
                .or_else(|| {
                    existing
                        .as_ref()
                        .and_then(|network| network.topology.clone())
                })
                .or(Some(topology.clone()))
        } else {
            existing
                .as_ref()
                .and_then(|network| network.topology.clone())
                .or(Some(topology.clone()))
        };
        self.store.upsert(record)?;
        if self.store.active().is_none() {
            self.store.set_active(Some(id.to_owned()))?;
            let stored = self.store.get(id).expect("network joined above").clone();
            self.topology = stored
                .topology
                .map(Topology::from_announcement)
                .transpose()?;
            self.removed_members = stored.removed_members.clone();
            return Ok(true);
        }
        Ok(false)
    }

    /// Remove any known non-closed network. Dormant networks do not touch the
    /// active topology; the active network clears the materialized topology.
    pub fn leave_network(&mut self, id: &str) -> Result<bool, Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
        let Some(record) = self.store.get(id) else {
            return Ok(false);
        };
        if record.closed {
            return Ok(false);
        }
        let previous_topology = self.topology.clone();
        let previous_removed = self.removed_members.clone();
        if self.store.active() == Some(id) {
            self.topology = None;
            self.removed_members.clear();
        }
        match self.store.remove(id) {
            Ok(removed) => Ok(removed),
            Err(err) => {
                self.topology = previous_topology;
                self.removed_members = previous_removed;
                Err(err.into())
            }
        }
    }

    /// Close any known non-closed network with a closed tombstone. Dormant
    /// closure leaves the active topology intact.
    pub fn close_network(
        &mut self,
        id: &str,
        epoch: u64,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
        let Some(record) = self.store.get(id) else {
            return Ok(false);
        };
        if record.closed {
            return Ok(false);
        }
        let previous_topology = self.topology.clone();
        let previous_removed = self.removed_members.clone();
        if self.store.active() == Some(id) {
            self.topology = None;
            self.removed_members.clear();
        }
        if let Err(err) = self.store.mark_closed(id, epoch) {
            self.topology = previous_topology;
            self.removed_members = previous_removed;
            return Err(err.into());
        }
        Ok(true)
    }

    /// Rename a stored, non-closed network while preserving its identity and
    /// activation state. Returns the normalized display name.
    pub fn rename(
        &mut self,
        id: &str,
        raw_name: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
        if raw_name.chars().any(char::is_control) {
            return Err("network name must be 1-128 bytes without control characters".into());
        }
        let name = raw_name.trim();
        if name.is_empty() || name.len() > 128 {
            return Err("network name must be 1-128 bytes without control characters".into());
        }
        let Some(mut record) = self.store.get(id).cloned() else {
            return Err("unknown network".into());
        };
        if record.closed {
            return Err("network is closed".into());
        }
        if record.name == name {
            return Ok(name.to_owned());
        }
        record.name = name.to_owned();
        self.store.upsert(record)?;
        Ok(name.to_owned())
    }

    /// Remove the active network from this node. Other networks stay dormant.
    pub fn leave_active(&mut self) -> Result<Option<String>, Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
        let Some(id) = self.store.active().map(ToOwned::to_owned) else {
            return Ok(None);
        };
        let previous_topology = self.topology.clone();
        let previous_removed = self.removed_members.clone();
        self.topology = None;
        self.removed_members.clear();
        if let Err(err) = self.store.remove(&id) {
            self.topology = previous_topology;
            self.removed_members = previous_removed;
            return Err(err.into());
        }
        Ok(Some(id))
    }

    pub fn close_active(
        &mut self,
        epoch: u64,
    ) -> Result<Option<String>, Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
        let Some(id) = self.store.active().map(ToOwned::to_owned) else {
            return Ok(None);
        };
        let previous_topology = self.topology.clone();
        let previous_removed = self.removed_members.clone();
        self.topology = None;
        self.removed_members.clear();
        if let Err(err) = self.store.mark_closed(&id, epoch) {
            self.topology = previous_topology;
            self.removed_members = previous_removed;
            return Err(err.into());
        }
        Ok(Some(id))
    }

    pub fn close_remote(&mut self, id: &str, epoch: u64) -> Result<(), Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
        let was_active = self.store.active() == Some(id);
        self.store.mark_closed(id, epoch)?;
        if was_active {
            self.topology = None;
            self.removed_members.clear();
        }
        Ok(())
    }

    pub fn membership_epoch(&self) -> u64 {
        self.store
            .active()
            .and_then(|id| self.store.get(id))
            .map(|record| record.membership_epoch)
            .unwrap_or(1)
    }

    pub fn raise_membership_epoch(&mut self, epoch: u64) -> Result<(), Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
        let Some(id) = self.store.active().map(ToOwned::to_owned) else {
            return Ok(());
        };
        if let Some(mut record) = self.store.get(&id).cloned()
            && record.membership_epoch < epoch
        {
            record.membership_epoch = epoch;
            self.store.upsert(record)?;
        }
        Ok(())
    }

    pub fn set_presence(
        &mut self,
        peer: PeerId,
        presence: NodePresence,
    ) -> Result<Option<TopologyAnnounce>, Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
        let Some(topology) = self.topology.as_mut() else {
            return Ok(None);
        };
        let changed = topology.set_presence(peer, presence)?;
        if changed.is_some() {
            topology.set_author(self.local);
            let announcement = topology.announcement();
            self.persist_topology()?;
            return Ok(Some(announcement));
        }
        Ok(None)
    }

    pub fn set_local_presence(
        &mut self,
        presence: NodePresence,
    ) -> Result<Option<TopologyAnnounce>, Box<dyn std::error::Error>> {
        let local = self.local;
        self.set_presence(local, presence)
    }

    /// Apply a remote snapshot topology only when it belongs to the current
    /// membership epoch or a newer one. A higher epoch may shrink membership.
    pub fn apply_remote_topology(
        &mut self,
        announce: TopologyAnnounce,
        epoch: u64,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
        let current = self.membership_epoch();
        if epoch < current {
            return Ok(false);
        }
        if epoch == current {
            let current_nodes: std::collections::HashSet<PeerId> = self
                .topology
                .as_ref()
                .map(|topology| topology.nodes().iter().map(|node| node.peer).collect())
                .unwrap_or_default();
            let incoming_nodes: std::collections::HashSet<PeerId> =
                announce.nodes.iter().map(|node| node.peer).collect();
            if current_nodes != incoming_nodes {
                return Ok(false);
            }
            return self.apply_topology(announce);
        }
        if epoch > current {
            // A newer membership epoch supersedes the local LWW revision:
            // leave/quit must be able to shrink an established graph even
            // when the surviving snapshot carries a lower topology revision.
            self.replace_topology(announce)?;
            self.raise_membership_epoch(epoch)?;
            return Ok(true);
        }
        self.apply_topology(announce)
    }

    pub fn apply_topology(
        &mut self,
        announce: TopologyAnnounce,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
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
        let _lock = self.lock_state()?;
        let topology = Topology::from_announcement(announcement)?;
        let previous = self.topology.replace(topology);
        if let Err(err) = self.persist_topology() {
            self.topology = previous;
            return Err(err);
        }
        Ok(())
    }

    /// Attach a newly admitted node from geometry alone. It is placed flush
    /// with a free side of an existing node and only edges that overlap are
    /// committed. Existing manual edges are preserved; if no free
    /// non-overlapping slot exists, the member stays a visible hole.
    pub fn place_new_member(
        &mut self,
        peer: PeerId,
    ) -> Result<Option<TopologyAnnounce>, Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
        let local = self.local;
        let Some(mut topology) = self.topology.clone() else {
            return Ok(None);
        };
        if topology
            .edges()
            .iter()
            .any(|edge| edge.from == peer || edge.to == peer)
        {
            return Ok(None);
        }
        let nodes = topology.nodes().to_vec();
        let sizes: Vec<(PeerId, i32, i32)> = nodes
            .iter()
            .map(|node| (node.peer, 1920, 1080))
            .chain(std::iter::once((peer, 1920, 1080)))
            .collect();
        let anchors: Vec<PeerId> = std::iter::once(local)
            .chain(nodes.iter().map(|node| node.peer).filter(|id| *id != local))
            .collect();
        for anchor in anchors {
            let Some(node) = nodes.iter().find(|node| node.peer == anchor).cloned() else {
                continue;
            };
            for side in [Side::Right, Side::Left, Side::Bottom, Side::Top] {
                if topology
                    .edges()
                    .iter()
                    .any(|edge| edge.from == anchor && edge.from_output == 0 && edge.side == side)
                {
                    continue;
                }
                let (x, y) = side_aligned_position((node.x, node.y), side);
                let overlaps = nodes.iter().any(|other| {
                    other.peer != peer
                        && rectangles_overlap((x, y, 1920, 1080), (other.x, other.y, 1920, 1080))
                });
                if overlaps {
                    continue;
                }
                let mut geometry = topology.clone();
                geometry.set_position(local, peer, x, y)?;
                let suggested: Vec<limina_proto::TopologyEdge> = geometry
                    .sync_edges_from_positions(local, &sizes)?
                    .map(|announce| {
                        announce
                            .edges
                            .into_iter()
                            .filter(|edge| edge.from == peer)
                            .collect()
                    })
                    .unwrap_or_default();
                if suggested.is_empty() {
                    continue;
                }
                let mut candidate = topology.clone();
                candidate.set_position(local, peer, x, y)?;
                let mut added = 0;
                for edge in suggested {
                    let other = edge.to;
                    if edge.from != peer
                        || candidate.edges().iter().any(|existing| {
                            existing.from == other
                                && existing.from_output == edge.to_output
                                && existing.side == edge.side.opposite()
                        })
                    {
                        continue;
                    }
                    if candidate
                        .set_edge_outputs(
                            local,
                            peer,
                            edge.from_output,
                            edge.side,
                            other,
                            edge.to_output,
                        )
                        .is_ok()
                    {
                        added += 1;
                    }
                }
                if added > 0 {
                    topology = candidate;
                    let announce = topology.announcement();
                    self.topology = Some(topology);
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
        let _lock = self.lock_state()?;
        let before = self.removed_members.len();
        self.removed_members.retain(|item| *item != peer);
        let was_removed = self.removed_members.len() != before;
        let local = self.local;
        let changed = {
            let Some(topology) = self.topology.as_mut() else {
                if was_removed {
                    self.persist_removed_members()?;
                }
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
            self.persist_removed_members()?;
            self.bump_membership()?;
            self.persist_topology()?;
        } else if was_removed {
            self.persist_removed_members()?;
        }
        Ok(changed)
    }

    pub fn remove_member(
        &mut self,
        peer: PeerId,
    ) -> Result<Option<TopologyAnnounce>, Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
        let local = self.local;
        let changed = {
            let Some(topology) = self.topology.as_mut() else {
                if self.record_removed_member(peer) {
                    self.persist_removed_members()?;
                    self.bump_membership()?;
                }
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
        if let Some(announcement) = changed.as_ref() {
            if !announcement.nodes.iter().any(|node| node.peer == peer) {
                self.record_removed_member(peer);
            }
            self.persist_removed_members()?;
            self.bump_membership()?;
            self.persist_topology()?;
        } else if self.record_removed_member(peer) {
            // A store-only member (for example a stale membership without a
            // topology node) still needs a durable tombstone and an epoch bump
            // so the removal can propagate to peers.
            self.persist_removed_members()?;
            self.bump_membership()?;
        }
        Ok(changed)
    }

    /// Apply an authoritative newer membership list when the snapshot omits
    /// topology. Existing topology nodes are pruned, missing members are added
    /// unplaced, local name/presence are synchronized, and the membership epoch
    /// advances to the sender's epoch without an extra local bump.
    pub fn reconcile_remote_members(
        &mut self,
        epoch: u64,
        member_names: &std::collections::HashMap<PeerId, String>,
        local_name: &str,
        local_presence: NodePresence,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
        if epoch < self.membership_epoch() {
            return Ok(false);
        }
        let local = self.local;
        let mut next = self
            .topology
            .clone()
            .unwrap_or_else(|| Topology::empty(local, local_name));
        let removed_nodes: Vec<PeerId> = next
            .nodes()
            .iter()
            .map(|node| node.peer)
            .filter(|peer| !member_names.contains_key(peer))
            .collect();
        for peer in removed_nodes {
            let _ = next.remove_node(peer)?;
        }
        for (peer, name) in member_names {
            let _ = next.upsert_node(*peer, name.clone())?;
        }
        let _ = next.upsert_node(local, local_name)?;
        let _ = next.set_presence(local, local_presence)?;
        next.set_author(local);
        let previous = self.topology.replace(next);
        if let Err(err) = self.persist_topology() {
            self.topology = previous;
            return Err(err);
        }
        if epoch > self.membership_epoch() {
            self.raise_membership_epoch(epoch)?;
        }
        Ok(true)
    }

    pub fn set_local_name(&mut self, name: &str) -> Result<(), Box<dyn std::error::Error>> {
        let _lock = self.lock_state()?;
        self.set_local_name_locked(name)
    }

    /// Caller holds the config-state lock (or is already inside a persistence
    /// helper). Keeping this separate avoids nested file locks on the async
    /// runtime and makes persistence failures visible.
    pub fn set_local_name_locked(&mut self, name: &str) -> Result<(), Box<dyn std::error::Error>> {
        let previous_name = self.local_name.clone();
        let previous_topology = self.topology.clone();
        self.local_name = name.to_owned();
        let local = self.local;
        let changed = {
            let Some(topology) = self.topology.as_mut() else {
                return Ok(());
            };
            match topology.upsert_node(local, name) {
                Ok(Some(_)) => {
                    topology.set_author(local);
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    self.local_name = previous_name;
                    self.topology = previous_topology;
                    return Err(err.into());
                }
            }
        };
        if changed && let Err(err) = self.persist_topology() {
            self.local_name = previous_name;
            self.topology = previous_topology;
            return Err(err);
        }
        Ok(())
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

fn side_aligned_position(from: (i32, i32), side: Side) -> (i32, i32) {
    const WIDTH: i32 = 1920;
    const HEIGHT: i32 = 1080;
    match side {
        Side::Right => (from.0 + WIDTH, from.1),
        Side::Left => (from.0 - WIDTH, from.1),
        Side::Bottom => (from.0, from.1 + HEIGHT),
        Side::Top => (from.0, from.1 - HEIGHT),
    }
}

fn rectangles_overlap(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3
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
    use limina_config::{PeerRecord, PeerStore};

    #[test]
    fn concurrent_peer_and_network_transactions_keep_membership_consistent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let peers_path = dir.path().join("peers.toml");
        let networks_path = dir.path().join("networks.toml");
        let local = PeerId([0; 16]);
        let network = "office";
        {
            let mut networks = NetworkStore::load(&networks_path).expect("networks");
            networks.ensure(network, "Office").expect("ensure");
            let mut record = networks.get(network).expect("record").clone();
            record.topology = Some(Topology::empty(local, "local").announcement());
            networks.upsert(record).expect("save topology");
            networks
                .set_active(Some(network.to_owned()))
                .expect("active");
        }
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for worker in 1..=8u8 {
            let peers_path = peers_path.clone();
            let networks_path = networks_path.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || -> Result<(), String> {
                barrier.wait();
                let tls = limina_tls::TlsIdentity::from_ed25519_key([worker; 32])
                    .map_err(|err| err.to_string())?;
                let (peer, _) = limina_tls::verify_self_signed_ed25519_cert(tls.cert_der())
                    .map_err(|err| err.to_string())?;
                let cert = tls.cert_der().to_vec();
                let name = format!("peer-{worker:02}");
                for _ in 0..20 {
                    let _lock = limina_config::lock_config_state(&peers_path)
                        .map_err(|err| err.to_string())?;
                    let mut peers = PeerStore::load(&peers_path).map_err(|err| err.to_string())?;
                    let mut state = NetworkState::load(
                        NetworkStore::load(&networks_path).map_err(|err| err.to_string())?,
                        local,
                    )
                    .map_err(|err| err.to_string())?;
                    let record = PeerRecord::new_with_cert(peer, name.clone(), cert.clone())
                        .map_err(|err| err.to_string())?
                        .with_network(network)
                        .map_err(|err| err.to_string())?;
                    peers.upsert(record).map_err(|err| err.to_string())?;
                    state
                        .add_member(peer, &name)
                        .map_err(|err| err.to_string())?;
                }
                Ok(())
            }));
        }
        for handle in handles {
            handle.join().expect("join").expect("worker result");
        }
        let peers = PeerStore::load(&peers_path).expect("peers");
        let state =
            NetworkState::load(NetworkStore::load(&networks_path).expect("networks"), local)
                .expect("state");
        let members: std::collections::HashSet<PeerId> = peers
            .iter_network(network)
            .map(|peer| peer.peer_id)
            .collect();
        assert_eq!(members.len(), 8);
        let topology_members: std::collections::HashSet<PeerId> = state
            .topology()
            .expect("topology")
            .nodes()
            .iter()
            .map(|node| node.peer)
            .collect();
        let mut expected = members;
        expected.insert(local);
        assert_eq!(topology_members, expected);
    }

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
    fn topology_uses_authenticated_announced_name() {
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
            Some("Other")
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
        let mut topology = state.topology().expect("topology").clone();
        let announce = topology
            .set_edge(local, local, Side::Right, other)
            .expect("edge");
        state.replace_topology(announce).expect("persist edge");
        drop(state);
        let store = NetworkStore::load(&path).expect("reload");
        let state = NetworkState::load(store, local).expect("state");
        assert_eq!(state.active(), Some(id.as_str()));
        assert_eq!(state.topology().expect("topology").edges().len(), 2);
    }
    #[test]
    fn presence_retains_home_and_newer_epoch_can_shrink() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = PeerId([1; 16]);
        let other = PeerId([2; 16]);
        let store = NetworkStore::load(dir.path().join("networks.toml")).expect("load");
        let mut state = NetworkState::load(store, local).expect("state");
        state.create_active("home").expect("network");
        state.add_member(other, "other").expect("member");
        let presence_announce = state
            .set_presence(other, NodePresence::Away)
            .expect("presence")
            .expect("changed");
        assert_eq!(
            presence_announce.author, local,
            "presence topology must be authored by the sender"
        );
        assert_eq!(
            state.topology().expect("topology").presence(other),
            Some(NodePresence::Away)
        );
        let established = state.topology().expect("topology").announcement();
        let epoch = state.membership_epoch();
        let shrunk = limina_layout::Topology::empty(local, "local").announcement();
        assert!(
            !state
                .apply_remote_topology(shrunk.clone(), epoch)
                .expect("same epoch shrink rejected")
        );
        assert_eq!(state.topology().expect("topology").nodes().len(), 2);
        assert!(
            state
                .apply_remote_topology(shrunk, epoch + 1)
                .expect("newer epoch")
        );
        assert_eq!(state.topology().expect("topology").nodes().len(), 1);
        assert!(
            !state
                .apply_remote_topology(established, epoch)
                .expect("stale epoch")
        );
        assert_eq!(state.topology().expect("topology").nodes().len(), 1);
    }

    #[test]
    fn placement_connects_only_a_free_geometric_slot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = PeerId([1; 16]);
        let other = PeerId([2; 16]);
        let third = PeerId([3; 16]);
        let store = NetworkStore::load(dir.path().join("networks.toml")).expect("load");
        let mut state = NetworkState::load(store, local).expect("state");
        state.create_active("home").expect("network");
        state.add_member(other, "other").expect("member");
        let placed = state
            .place_new_member(other)
            .expect("place")
            .expect("edges");
        assert!(
            placed
                .edges
                .iter()
                .any(|edge| edge.from == local && edge.to == other)
        );
        let before = state.topology().expect("topology").edges().to_vec();
        state.add_member(third, "third").expect("member");
        let _ = state.place_new_member(third).expect("place third");
        let after = state.topology().expect("topology").edges();
        assert!(
            before.iter().all(|edge| after.contains(edge)),
            "placing a new member must not rewrite existing edges"
        );
    }
    #[test]
    fn rename_normalizes_and_preserves_network_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = PeerId([1; 16]);
        let other = PeerId([2; 16]);
        let path = dir.path().join("networks.toml");
        let store = NetworkStore::load(&path).expect("load");
        let mut state = NetworkState::load(store, local).expect("state");
        let home = state.create_active("home").expect("home");
        state.add_member(other, "other").expect("member");
        let topology = state.topology().expect("topology").announcement();
        let second = state.create("second").expect("second").0;
        let before = state.store().get(&home).cloned().expect("record");
        let epoch = before.membership_epoch;
        let topology_before = state.topology().expect("topology").announcement();

        assert_eq!(
            state.rename(&second, "  Office  ").expect("rename dormant"),
            "Office"
        );
        assert_eq!(state.active(), Some(home.as_str()));
        assert_eq!(
            state.topology().expect("topology").announcement(),
            topology_before
        );
        assert_eq!(
            state.rename(&home, " Home 2 ").expect("rename active"),
            "Home 2"
        );
        let renamed = state.store().get(&home).expect("renamed record");
        assert_eq!(renamed.name, "Home 2");
        assert_eq!(renamed.id, before.id);
        assert_eq!(renamed.closed, before.closed);
        assert_eq!(renamed.membership_epoch, epoch);
        assert_eq!(renamed.topology, before.topology);
        assert_eq!(renamed.removed_members, before.removed_members);
        assert_eq!(state.active(), Some(home.as_str()));
        assert_eq!(state.topology().expect("topology").announcement(), topology);
        drop(state);

        let store = NetworkStore::load(&path).expect("reload");
        let state = NetworkState::load(store, local).expect("state reload");
        assert_eq!(
            state.store().get(&home).map(|record| record.name.as_str()),
            Some("Home 2")
        );
        assert_eq!(
            state
                .store()
                .get(&second)
                .map(|record| record.name.as_str()),
            Some("Office")
        );
        assert_eq!(state.active(), Some(home.as_str()));
        drop((state, dir));
    }

    #[test]
    fn rename_rolls_back_memory_when_persistence_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("networks.toml");
        let local = PeerId([1; 16]);
        let store = NetworkStore::load(&path).expect("load");
        let mut state = NetworkState::load(store, local).expect("state");
        let id = state.create_active("home").expect("network");
        std::fs::remove_file(&path).expect("remove persisted store");
        std::fs::create_dir(&path).expect("block store path with directory");
        let err = state.rename(&id, "Office").expect_err("save failure");
        assert!(!err.to_string().is_empty());
        assert_eq!(
            state.store().get(&id).map(|record| record.name.as_str()),
            Some("home")
        );
        assert_eq!(state.active(), Some(id.as_str()));
    }

    #[test]
    fn rename_rejects_invalid_unknown_and_closed_networks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = PeerId([1; 16]);
        let store = NetworkStore::load(dir.path().join("networks.toml")).expect("load");
        let mut state = NetworkState::load(store, local).expect("state");
        let id = state.create_active("home").expect("network");
        let original = state.store().get(&id).expect("record").clone();
        let too_long = "a".repeat(129);
        for invalid in ["", "   ", "bad\nname", "bad\tname", too_long.as_str()] {
            assert!(state.rename(&id, invalid).is_err(), "accepted {invalid:?}");
            assert_eq!(state.store().get(&id).expect("record").name, original.name);
        }
        assert!(state.rename("missing", "Home 2").is_err());
        state.close_network(&id, 2).expect("close");
        let err = state.rename(&id, "Home 2").expect_err("closed rejected");
        assert!(err.to_string().contains("closed"));
        let closed = state.store().get(&id).expect("closed record");
        assert_eq!(closed.name, original.name);
        assert!(closed.closed);
    }

    #[test]
    fn join_preserves_existing_epoch_and_rejects_tombstones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = PeerId([1; 16]);
        let removed = PeerId([2; 16]);
        let mut store = NetworkStore::load(dir.path().join("networks.toml")).expect("load");
        let mut record = NetworkRecord::new("home", "home").expect("record");
        record.membership_epoch = 7;
        record.removed_members = vec![removed];
        store.upsert(record).expect("seed network");
        store
            .set_active(Some("home".to_owned()))
            .expect("activate seeded network");
        let mut state = NetworkState::load(store, local).expect("state");
        let id = "home".to_owned();
        let topology = limina_layout::Topology::empty(local, "node").announcement();
        let rejoined = state.join(&id, "home", topology).expect("rejoin open");
        assert!(!rejoined, "active network stays active");
        let preserved = state.store().get(&id).expect("record");
        assert_eq!(preserved.membership_epoch, 7);
        assert_eq!(preserved.removed_members, vec![removed]);
        state.close_network(&id, 8).expect("close");
        let err = state
            .join(&id, "home", Topology::empty(local, "node").announcement())
            .expect_err("closed network must reject rejoin");
        assert!(err.to_string().contains("closed"));
        let closed = state.store().get(&id).expect("tombstone");
        assert!(closed.closed);
        assert_eq!(closed.membership_epoch, 8);
        assert_eq!(state.active(), None);
    }

    #[test]
    fn joining_dormant_open_network_restores_members_and_topology() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = PeerId([1; 16]);
        let removed = PeerId([2; 16]);
        let mut store = NetworkStore::load(dir.path().join("networks.toml")).expect("load");
        let old_topology = Topology::empty(local, "old-node").announcement();
        let mut record = NetworkRecord::new("home", "home").expect("record");
        record.membership_epoch = 5;
        record.removed_members = vec![removed];
        record.topology = Some(old_topology.clone());
        store.upsert(record).expect("seed dormant network");
        let mut state = NetworkState::load(store, local).expect("state");
        assert_eq!(state.active(), None);

        let incoming = Topology::empty(local, "new-node").announcement();
        assert!(state.join("home", "home", incoming).expect("join dormant"));
        assert_eq!(state.active(), Some("home"));
        let removed_members = state.removed_members();
        assert_eq!(removed_members.len(), 1);
        assert!(removed_members.contains(&removed));
        assert_eq!(
            state.topology().expect("topology").announcement(),
            old_topology
        );
        let stored = state.store().get("home").expect("record");
        assert_eq!(stored.membership_epoch, 5);
        assert_eq!(stored.removed_members, vec![removed]);
        assert_eq!(stored.topology.as_ref(), Some(&old_topology));
    }

    #[test]
    fn tombstone_eviction_keeps_newest_removals_not_smallest_peer_ids() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = PeerId([255; 16]);
        let mut store = NetworkStore::load(dir.path().join("networks.toml")).expect("load");
        let mut record = NetworkRecord::new("home", "home").expect("record");
        let oldest: Vec<PeerId> = (0..limina_mesh::MAX_NETWORK_TOMBSTONES)
            .map(|byte| PeerId([byte as u8; 16]))
            .collect();
        record.removed_members = oldest.clone();
        store.upsert(record).expect("seed network");
        store.set_active(Some("home".to_owned())).expect("activate");
        let mut state = NetworkState::load(store, local).expect("state");
        let newest = PeerId([200; 16]);
        state
            .remember_removed_member(newest)
            .expect("persist newest tombstone");
        let stored = state.store().get("home").expect("record");
        assert_eq!(
            stored.removed_members.len(),
            limina_mesh::MAX_NETWORK_TOMBSTONES
        );
        assert!(!stored.removed_members.contains(&oldest[0]));
        assert_eq!(stored.removed_members.first().copied(), Some(oldest[1]));
        assert_eq!(stored.removed_members.last().copied(), Some(newest));
        let ordered = state.removed_members_ordered();
        assert_eq!(ordered, stored.removed_members);
        assert!(state.removed_members().contains(&newest));
    }

    #[test]
    fn remove_member_without_topology_records_tombstone_and_bumps_epoch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = PeerId([1; 16]);
        let removed = PeerId([2; 16]);
        let mut store = NetworkStore::load(dir.path().join("networks.toml")).expect("load");
        let mut record = NetworkRecord::new("home", "home").expect("record");
        record.membership_epoch = 3;
        store.upsert(record).expect("seed network");
        store.set_active(Some("home".to_owned())).expect("activate");
        let mut state = NetworkState::load(store, local).expect("state");
        assert!(state.topology().is_none());
        assert!(state.remove_member(removed).expect("remove").is_none());
        let stored = state.store().get("home").expect("record");
        assert_eq!(stored.membership_epoch, 4);
        assert!(stored.removed_members.contains(&removed));
        assert!(state.removed_members().contains(&removed));
    }

    #[test]
    fn reconcile_remote_members_refreshes_existing_node_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = PeerId([1; 16]);
        let other = PeerId([2; 16]);
        let mut store = NetworkStore::load(dir.path().join("networks.toml")).expect("load");
        let mut topology = Topology::empty(local, "local");
        topology.upsert_node(other, "old-name").expect("node");
        let mut record = NetworkRecord::new("home", "home").expect("record");
        record.membership_epoch = 3;
        record.topology = Some(topology.announcement());
        store.upsert(record).expect("seed network");
        store.set_active(Some("home".to_owned())).expect("activate");
        let mut state = NetworkState::load(store, local).expect("state");
        let mut names = std::collections::HashMap::new();
        names.insert(local, "local".to_owned());
        names.insert(other, "new-name".to_owned());
        assert!(
            state
                .reconcile_remote_members(4, &names, "local", NodePresence::Active)
                .expect("reconcile")
        );
        let node = state
            .topology()
            .expect("topology")
            .nodes()
            .iter()
            .find(|node| node.peer == other)
            .expect("other node");
        assert_eq!(node.name, "new-name");
    }
}

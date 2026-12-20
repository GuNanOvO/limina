use super::*;
use crate::identity::{hex_decode, hex_encode, write_private};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRecord {
    pub peer_id: PeerId,
    pub name: String,
    pub cert: Vec<u8>,
    pub address: Option<String>,
    /// Last announced mesh/session listener port for this peer, independent of
    /// the routing address hint. Zero means unknown.
    pub session_port: u16,
    /// Network this membership belongs to.
    pub network_id: String,
}

fn validate_network_id(network_id: &str) -> Result<(), ConfigError> {
    let network_id = network_id.trim();
    if network_id.is_empty() || network_id.len() > 64 || network_id == INACTIVE_NETWORK {
        return Err(ConfigError::InvalidNetworkId);
    }
    Ok(())
}

fn validate_peer_certificate(peer_id: PeerId, cert: &[u8]) -> Result<(), ConfigError> {
    if cert.is_empty() || cert.len() > 4096 {
        return Err(ConfigError::InvalidCertificate);
    }
    let (cert_peer, _) = limina_tls::verify_self_signed_ed25519_cert(cert)
        .map_err(|_| ConfigError::InvalidCertificate)?;
    if cert_peer != peer_id {
        return Err(ConfigError::InvalidCertificate);
    }
    Ok(())
}

impl PeerRecord {
    pub fn new_with_cert(
        peer_id: PeerId,
        name: impl Into<String>,
        cert: Vec<u8>,
    ) -> Result<Self, ConfigError> {
        let name = name.into();
        let name = name.trim();
        if name.is_empty() || name.len() > MAX_PEER_NAME {
            return Err(ConfigError::InvalidPeerName);
        }
        validate_peer_certificate(peer_id, &cert)?;
        Ok(Self {
            peer_id,
            name: name.to_owned(),
            cert,
            address: None,
            session_port: 0,
            network_id: String::new(),
        })
    }

    /// Record the controller's last known address for this peer. The address
    /// is a routing hint, never an authentication fact.
    pub fn with_address(mut self, address: impl Into<String>) -> Result<Self, ConfigError> {
        let address = address.into();
        let address = address.trim();
        if address.is_empty() || address.len() > MAX_PEER_ADDRESS {
            return Err(ConfigError::InvalidPeerAddress);
        }
        self.address = Some(address.to_owned());
        if self.session_port == 0 {
            self.session_port = address_port(address).unwrap_or(0);
        }
        Ok(self)
    }

    /// Record the peer's announced session listener port. This is a routing
    /// hint like the address; certificate pinning remains authoritative.
    pub fn with_session_port(mut self, port: u16) -> Self {
        self.session_port = port;
        self
    }

    pub fn with_network(mut self, network_id: impl Into<String>) -> Result<Self, ConfigError> {
        let network_id = network_id.into();
        validate_network_id(&network_id)?;
        self.network_id = network_id.trim().to_owned();
        Ok(self)
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct StoreFile {
    #[serde(default)]
    schema_version: u32,
    #[serde(default)]
    peers: Vec<StoredPeer>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredPeer {
    peer_id: String,
    name: String,
    cert: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    address: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    session_port: u16,
    network_id: String,
}

fn is_zero(value: &u16) -> bool {
    *value == 0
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

#[derive(Clone)]
pub struct PeerStore {
    path: PathBuf,
    peers: Vec<PeerRecord>,
}

impl PeerStore {
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        let path = path.into();
        let parent_exists = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .is_none_or(Path::exists);
        if !parent_exists {
            return Ok(Self {
                path,
                peers: Vec::new(),
            });
        }
        let _lock = lock_config_state(&path)?;
        if !path.exists() {
            return Ok(Self {
                path,
                peers: Vec::new(),
            });
        }
        let text = fs::read_to_string(&path)?;
        let file: StoreFile = parse_config_toml(&path, &text)?;
        let mut peers = Vec::with_capacity(file.peers.len());
        for stored in file.peers {
            let bytes = hex_decode(&stored.peer_id)?;
            if bytes.len() != 16 {
                return Err(ConfigError::InvalidHex);
            }
            let mut id = [0u8; 16];
            id.copy_from_slice(&bytes);
            let cert = hex_decode(&stored.cert)?;
            let mut record = PeerRecord::new_with_cert(PeerId(id), stored.name, cert)?;
            if let Some(address) = stored.address {
                record = record.with_address(address)?;
            }
            if stored.session_port != 0 {
                record = record.with_session_port(stored.session_port);
            }
            let record = record.with_network(stored.network_id)?;
            peers.push(record);
        }
        Ok(Self { path, peers })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get_in(&self, network: &str, peer_id: PeerId) -> Option<&PeerRecord> {
        self.peers
            .iter()
            .find(|peer| peer.network_id == network && peer.peer_id == peer_id)
    }

    pub fn contains_in(&self, network: &str, peer_id: PeerId) -> bool {
        self.get_in(network, peer_id).is_some()
    }

    pub fn iter(&self) -> impl Iterator<Item = &PeerRecord> {
        self.peers.iter()
    }

    /// Records belonging to one network. Inactive networks are stored but must
    /// not be dialed or pinned by the active mesh.
    pub fn iter_network(&self, network: &str) -> impl Iterator<Item = &PeerRecord> {
        self.peers
            .iter()
            .filter(move |peer| peer.network_id == network)
    }

    pub fn targets_network(&self, network: &str) -> impl Iterator<Item = &PeerRecord> {
        self.iter_network(network)
            .filter(|peer| peer.address.is_some())
    }

    pub fn remove_network(&mut self, network: &str) -> Result<usize, ConfigError> {
        let _lock = self.lock()?;
        let previous = self.peers.clone();
        let before = self.peers.len();
        self.peers.retain(|peer| peer.network_id != network);
        let removed = before - self.peers.len();
        if removed > 0 {
            if let Err(err) = self.save() {
                self.peers = previous;
                return Err(err);
            }
        }
        Ok(removed)
    }

    /// Merge a validated snapshot member into the peer store under the config
    /// lock. A valid certificate matching `peer_id` may refresh name, address,
    /// session port, and certificate for the same `(network, peer_id)`. When the
    /// peer is directly connected, preserve the verified direct address rather
    /// than letting stale gossip overwrite it.
    pub fn merge_snapshot_peer(
        &mut self,
        record: PeerRecord,
        preserve_address: bool,
    ) -> Result<bool, ConfigError> {
        validate_network_id(&record.network_id)?;
        validate_peer_certificate(record.peer_id, &record.cert)?;
        let _lock = self.lock()?;
        let disk = PeerStore::load(&self.path)?;
        let disk_peers = disk.peers.clone();
        self.peers = disk.peers;
        if let Some(existing) = self
            .peers
            .iter_mut()
            .find(|peer| peer.peer_id == record.peer_id && peer.network_id == record.network_id)
        {
            let mut changed = false;
            if existing.cert != record.cert {
                existing.cert = record.cert.clone();
                changed = true;
            }
            if existing.name != record.name {
                existing.name = record.name.clone();
                changed = true;
            }
            let preserve_connected_endpoint = preserve_address && existing.address.is_some();
            if !preserve_connected_endpoint
                && existing.session_port != record.session_port
                && record.session_port != 0
            {
                existing.session_port = record.session_port;
                changed = true;
            }
            if let Some(address) = record.address
                && (!preserve_address || existing.address.is_none())
                && existing.address.as_deref() != Some(address.as_str())
            {
                existing.address = Some(address);
                changed = true;
            }
            if changed && let Err(err) = self.save() {
                self.peers = disk_peers;
                return Err(err);
            }
            return Ok(changed);
        }
        self.peers.push(record);
        if let Err(err) = self.save() {
            self.peers.pop();
            return Err(err);
        }
        Ok(true)
    }

    /// Merge a record after re-reading the pinned store, so a concurrently
    /// running CLI pairing is not overwritten by this process's stale copy.
    /// Add a gossip-discovered membership only when the pin is absent. This
    /// insert-only path never replaces an existing certificate or address.
    pub fn insert_if_absent(&mut self, record: PeerRecord) -> Result<bool, ConfigError> {
        validate_network_id(&record.network_id)?;
        validate_peer_certificate(record.peer_id, &record.cert)?;
        let _lock = self.lock()?;
        let disk = PeerStore::load(&self.path)?;
        self.peers = disk.peers;
        if self.contains_in(&record.network_id, record.peer_id) {
            return Ok(false);
        }
        self.peers.push(record);
        if let Err(err) = self.save() {
            self.peers.pop();
            return Err(err);
        }
        Ok(true)
    }

    pub fn upsert_reloading(&mut self, record: PeerRecord) -> Result<(), ConfigError> {
        validate_network_id(&record.network_id)?;
        validate_peer_certificate(record.peer_id, &record.cert)?;
        let _lock = self.lock()?;
        let disk = PeerStore::load(&self.path)?;
        self.peers = disk.peers;
        self.upsert_locked(record)
    }

    pub fn upsert(&mut self, record: PeerRecord) -> Result<(), ConfigError> {
        validate_network_id(&record.network_id)?;
        validate_peer_certificate(record.peer_id, &record.cert)?;
        let _lock = self.lock()?;
        self.upsert_locked(record)
    }

    fn upsert_locked(&mut self, record: PeerRecord) -> Result<(), ConfigError> {
        let previous = self.peers.clone();
        if let Some(existing) = self
            .peers
            .iter_mut()
            .find(|peer| peer.peer_id == record.peer_id && peer.network_id == record.network_id)
        {
            *existing = record;
        } else {
            self.peers.push(record);
        }
        if let Err(err) = self.save() {
            self.peers = previous;
            return Err(err);
        }
        Ok(())
    }

    pub fn remove_in(&mut self, network: &str, peer_id: PeerId) -> Result<bool, ConfigError> {
        let _lock = self.lock()?;
        let previous = self.peers.clone();
        let before = self.peers.len();
        self.peers
            .retain(|peer| !(peer.network_id == network && peer.peer_id == peer_id));
        let removed = self.peers.len() != before;
        if removed {
            if let Err(err) = self.save() {
                self.peers = previous;
                return Err(err);
            }
        }
        Ok(removed)
    }

    fn lock(&self) -> Result<ConfigStateLock, ConfigError> {
        lock_config_state(&self.path)
    }

    pub fn persist(&self) -> Result<(), ConfigError> {
        self.save()
    }

    fn save(&self) -> Result<(), ConfigError> {
        let mut peers: Vec<&PeerRecord> = self.peers.iter().collect();
        peers.sort_by_key(|peer| peer.peer_id.0);
        let file = StoreFile {
            schema_version: CONFIG_SCHEMA_VERSION,
            peers: peers
                .into_iter()
                .map(|peer| StoredPeer {
                    peer_id: hex_encode(&peer.peer_id.0),
                    name: peer.name.clone(),
                    cert: hex_encode(&peer.cert),
                    address: peer.address.clone(),
                    session_port: peer.session_port,
                    network_id: peer.network_id.clone(),
                })
                .collect(),
        };
        let text = encode_config_toml(&self.path, &file)?;
        write_private(&self.path, text.as_bytes())
    }
}

/// TOML integers are signed 64-bit, while authoritative tombstones use
/// `u64::MAX` on the wire. Persist ordinary epochs as integers and values
/// above `i64::MAX` as decimal strings so one closed network cannot make the
/// whole store unwritable.
mod epoch_serde {
    use serde::de::{self, Visitor};
    use serde::{Deserializer, Serializer};
    use std::fmt;

    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        if *value <= i64::MAX as u64 {
            serializer.serialize_u64(*value)
        } else {
            serializer.serialize_str(&value.to_string())
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        struct EpochVisitor;
        impl Visitor<'_> for EpochVisitor {
            type Value = u64;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a u64 epoch or decimal string")
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<u64, E> {
                Ok(value)
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<u64, E> {
                u64::try_from(value).map_err(E::custom)
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<u64, E> {
                value.parse::<u64>().map_err(E::custom)
            }
        }
        deserializer.deserialize_any(EpochVisitor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkRecord {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub closed: bool,
    #[serde(default, with = "epoch_serde")]
    pub membership_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<TopologyAnnounce>,
    /// Members removed from this network, used to prevent stale same-epoch
    /// snapshots from resurrecting a departed member.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_members: Vec<PeerId>,
}

impl NetworkRecord {
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Result<Self, ConfigError> {
        let id = id.into();
        let name = name.into();
        if id.is_empty()
            || id.len() > 64
            || id == INACTIVE_NETWORK
            || id.chars().any(char::is_whitespace)
        {
            return Err(ConfigError::InvalidNetworkId);
        }
        let name = name.trim();
        if name.is_empty() || name.len() > 128 {
            return Err(ConfigError::InvalidNetworkName);
        }
        Ok(Self {
            id,
            name: name.to_owned(),
            closed: false,
            membership_epoch: 1,
            topology: None,
            removed_members: Vec::new(),
        })
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct NetworksFile {
    #[serde(default)]
    schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active: Option<String>,
    #[serde(default)]
    networks: Vec<NetworkRecord>,
}

/// Durable set of networks. At most one is active. Closed networks remain as
/// tombstones so a stale invitation or snapshot cannot resurrect them.
#[derive(Clone)]
pub struct NetworkStore {
    path: PathBuf,
    active: Option<String>,
    networks: Vec<NetworkRecord>,
}

impl NetworkStore {
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        let path = path.into();
        let parent_exists = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .is_none_or(Path::exists);
        if !parent_exists {
            return Ok(Self {
                path,
                active: None,
                networks: Vec::new(),
            });
        }
        let _lock = lock_config_state(&path)?;
        if !path.exists() {
            return Ok(Self {
                path,
                active: None,
                networks: Vec::new(),
            });
        }
        let text = fs::read_to_string(&path)?;
        let file: NetworksFile = parse_config_toml(&path, &text)?;
        let mut store = Self {
            path,
            active: file.active,
            networks: file.networks,
        };
        store.validate()?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn active(&self) -> Option<&str> {
        self.active.as_deref()
    }

    pub fn active_record(&self) -> Option<&NetworkRecord> {
        self.active.as_deref().and_then(|id| self.get(id))
    }

    pub fn get(&self, id: &str) -> Option<&NetworkRecord> {
        self.networks.iter().find(|network| network.id == id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &NetworkRecord> {
        self.networks.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.networks.is_empty()
    }

    pub fn set_active(&mut self, id: Option<String>) -> Result<(), ConfigError> {
        let _lock = lock_config_state(&self.path)?;
        if let Some(id) = id.as_deref() {
            let network = self.get(id).ok_or(ConfigError::UnknownNetwork)?;
            if network.closed {
                return Err(ConfigError::NetworkClosed);
            }
        }
        let previous = self.active.clone();
        self.active = id;
        if let Err(err) = self.save() {
            self.active = previous;
            return Err(err);
        }
        Ok(())
    }

    pub fn ensure(
        &mut self,
        id: impl Into<String>,
        name: impl Into<String>,
    ) -> Result<&mut NetworkRecord, ConfigError> {
        let id = id.into();
        if self.get(&id).is_none() {
            self.networks.push(NetworkRecord::new(id.clone(), name)?);
        }
        Ok(self
            .networks
            .iter_mut()
            .find(|network| network.id == id)
            .expect("network inserted"))
    }

    pub fn upsert(&mut self, record: NetworkRecord) -> Result<(), ConfigError> {
        let _lock = lock_config_state(&self.path)?;
        if record.id.is_empty() || record.id.len() > 64 || record.id == INACTIVE_NETWORK {
            return Err(ConfigError::InvalidNetworkId);
        }
        if let Some(index) = self
            .networks
            .iter()
            .position(|network| network.id == record.id)
        {
            let previous = std::mem::replace(&mut self.networks[index], record);
            if let Err(err) = self.save() {
                self.networks[index] = previous;
                return Err(err);
            }
        } else {
            self.networks.push(record);
            if let Err(err) = self.save() {
                self.networks.pop();
                return Err(err);
            }
        }
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> Result<bool, ConfigError> {
        let _lock = lock_config_state(&self.path)?;
        let previous = self.networks.clone();
        let previous_active = self.active.clone();
        let before = self.networks.len();
        self.networks.retain(|network| network.id != id);
        let removed = self.networks.len() != before;
        if self.active.as_deref() == Some(id) {
            self.active = None;
        }
        if removed && let Err(err) = self.save() {
            self.networks = previous;
            self.active = previous_active;
            return Err(err);
        }
        Ok(removed)
    }

    pub fn mark_closed(&mut self, id: &str, epoch: u64) -> Result<(), ConfigError> {
        let _lock = lock_config_state(&self.path)?;
        let index = self
            .networks
            .iter()
            .position(|network| network.id == id)
            .ok_or(ConfigError::UnknownNetwork)?;
        let previous = self.networks[index].clone();
        let previous_active = self.active.clone();
        let network = &mut self.networks[index];
        network.closed = true;
        network.membership_epoch = network.membership_epoch.max(epoch);
        network.topology = None;
        if self.active.as_deref() == Some(id) {
            self.active = None;
        }
        if let Err(err) = self.save() {
            self.networks[index] = previous;
            self.active = previous_active;
            return Err(err);
        }
        Ok(())
    }

    fn validate(&mut self) -> Result<(), ConfigError> {
        let mut ids = std::collections::HashSet::new();
        for network in &self.networks {
            if network.id.is_empty()
                || network.id.len() > 64
                || network.id == INACTIVE_NETWORK
                || network.id.chars().any(char::is_whitespace)
            {
                return Err(ConfigError::InvalidNetworkId);
            }
            if !ids.insert(network.id.as_str()) {
                return Err(ConfigError::DuplicateNetwork);
            }
        }
        if let Some(active) = self.active.as_deref() {
            let valid = self.get(active).is_some_and(|network| !network.closed);
            if !valid {
                // A tombstone or a missing id must not become an active
                // capture network after an interrupted write.
                self.active = None;
            }
        }
        Ok(())
    }

    pub fn persist(&self) -> Result<(), ConfigError> {
        self.save()
    }

    fn save(&self) -> Result<(), ConfigError> {
        let mut networks: Vec<&NetworkRecord> = self.networks.iter().collect();
        networks.sort_by(|left, right| left.id.cmp(&right.id));
        let file = NetworksFile {
            schema_version: CONFIG_SCHEMA_VERSION,
            active: self.active.clone(),
            networks: networks.into_iter().cloned().collect(),
        };
        let text = encode_config_toml(&self.path, &file)?;
        write_private(&self.path, text.as_bytes())
    }
}

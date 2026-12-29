use std::cmp::Ordering;
use std::net::Ipv6Addr;

use super::*;
use crate::identity::{hex_decode, hex_encode, write_private};

pub const MAX_PEER_CANDIDATES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointSource {
    Pinned,
    Learned,
    Discovered,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerEndpoint {
    pub address: String,
    pub source: EndpointSource,
    #[serde(default)]
    pub last_seen_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_rtt_ms: Option<u32>,
}

impl PeerEndpoint {
    pub fn new(
        address: impl Into<String>,
        source: EndpointSource,
        last_seen_ms: u64,
        last_rtt_ms: Option<u32>,
    ) -> Result<Self, ConfigError> {
        Ok(Self {
            address: normalize_peer_address(&address.into())?,
            source,
            last_seen_ms,
            last_rtt_ms,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRecord {
    pub peer_id: PeerId,
    pub name: String,
    pub cert: Vec<u8>,
    pub address: Option<String>,
    pub pinned_address: Option<String>,
    pub candidate_addresses: Vec<PeerEndpoint>,
    /// Last announced mesh/session listener port for this peer, independent of
    /// the routing address hint. Zero means unknown.
    pub session_port: u16,
    /// Network this membership belongs to.
    pub network_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerDialTarget {
    pub peer_id: PeerId,
    pub addresses: Vec<String>,
    pub pinned: bool,
}

fn validate_network_id(network_id: &str) -> Result<(), ConfigError> {
    let network_id = network_id.trim();
    if network_id.is_empty() || network_id.len() > 64 || network_id == INACTIVE_NETWORK {
        return Err(ConfigError::InvalidNetworkId);
    }
    Ok(())
}

fn valid_peer_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|port| port != 0)
}

fn valid_peer_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    !host.is_empty()
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

/// Normalize and validate a peer connection address in `host:port` or
/// `[IPv6]:port` form.
pub fn normalize_peer_address(value: &str) -> Result<String, ConfigError> {
    let address = value.trim();
    if address.is_empty()
        || address.len() > MAX_PEER_ADDRESS
        || address.chars().any(char::is_control)
        || address.chars().any(char::is_whitespace)
    {
        return Err(ConfigError::InvalidPeerAddress);
    }
    let valid = if let Some(rest) = address.strip_prefix('[') {
        rest.split_once("]:")
            .is_some_and(|(host, port)| host.parse::<Ipv6Addr>().is_ok() && valid_peer_port(port))
    } else {
        let mut parts = address.split(':');
        matches!(
            (parts.next(), parts.next(), parts.next()),
            (Some(host), Some(port), None)
                if valid_peer_host(host) && valid_peer_port(port)
        )
    };
    if !valid {
        return Err(ConfigError::InvalidPeerAddress);
    }
    Ok(address.to_owned())
}

fn endpoint_source_rank(source: EndpointSource) -> u8 {
    match source {
        EndpointSource::Pinned => 0,
        EndpointSource::Learned => 1,
        EndpointSource::Discovered => 2,
    }
}

fn compare_candidate_order(a: &PeerEndpoint, b: &PeerEndpoint) -> Ordering {
    let a_pinned = if a.source == EndpointSource::Pinned {
        0
    } else {
        1
    };
    let b_pinned = if b.source == EndpointSource::Pinned {
        0
    } else {
        1
    };
    a_pinned
        .cmp(&b_pinned)
        .then_with(|| a.last_rtt_ms.is_none().cmp(&b.last_rtt_ms.is_none()))
        .then_with(|| {
            a.last_rtt_ms
                .unwrap_or(u32::MAX)
                .cmp(&b.last_rtt_ms.unwrap_or(u32::MAX))
        })
        .then_with(|| endpoint_source_rank(a.source).cmp(&endpoint_source_rank(b.source)))
        .then_with(|| b.last_seen_ms.cmp(&a.last_seen_ms))
        .then_with(|| a.address.cmp(&b.address))
}

fn merge_option_rtt(left: Option<u32>, right: Option<u32>) -> Option<u32> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn merge_endpoint_into(target: &mut PeerEndpoint, incoming: &PeerEndpoint) {
    if endpoint_source_rank(incoming.source) < endpoint_source_rank(target.source) {
        target.source = incoming.source;
    }
    if incoming.last_seen_ms > target.last_seen_ms {
        target.last_seen_ms = incoming.last_seen_ms;
        if incoming.last_rtt_ms.is_some() {
            target.last_rtt_ms = incoming.last_rtt_ms;
        }
    } else if incoming.last_seen_ms == target.last_seen_ms {
        target.last_rtt_ms = merge_option_rtt(target.last_rtt_ms, incoming.last_rtt_ms);
    } else if target.last_rtt_ms.is_none() {
        target.last_rtt_ms = incoming.last_rtt_ms;
    }
}

fn sanitize_candidates(
    candidates: Vec<PeerEndpoint>,
    pinned: Option<&str>,
) -> Result<Vec<PeerEndpoint>, ConfigError> {
    let pinned = pinned.map(normalize_peer_address).transpose()?;
    let pinned_ref = pinned.as_deref();
    let mut deduped: Vec<PeerEndpoint> = Vec::with_capacity(candidates.len() + 1);
    for mut endpoint in candidates {
        endpoint.address = normalize_peer_address(&endpoint.address)?;
        if endpoint.source == EndpointSource::Pinned
            && pinned_ref != Some(endpoint.address.as_str())
        {
            endpoint.source = EndpointSource::Learned;
        }
        if let Some(existing) = deduped
            .iter_mut()
            .find(|existing| existing.address == endpoint.address)
        {
            merge_endpoint_into(existing, &endpoint);
        } else {
            deduped.push(endpoint);
        }
    }
    if let Some(pin) = pinned_ref {
        if let Some(existing) = deduped.iter_mut().find(|endpoint| endpoint.address == pin) {
            existing.source = EndpointSource::Pinned;
        } else {
            deduped.push(PeerEndpoint {
                address: pin.to_owned(),
                source: EndpointSource::Pinned,
                last_seen_ms: 0,
                last_rtt_ms: None,
            });
        }
    }
    deduped.sort_by(compare_candidate_order);
    deduped.truncate(MAX_PEER_CANDIDATES);
    Ok(deduped)
}

fn merge_candidates(
    existing: &[PeerEndpoint],
    incoming: &[PeerEndpoint],
    pinned: Option<&str>,
) -> Result<Vec<PeerEndpoint>, ConfigError> {
    let mut combined = Vec::with_capacity(existing.len() + incoming.len() + 1);
    combined.extend(existing.iter().cloned());
    combined.extend(incoming.iter().cloned());
    sanitize_candidates(combined, pinned)
}

fn push_dial_address(addresses: &mut Vec<String>, value: &str) {
    if addresses.len() >= MAX_PEER_CANDIDATES {
        return;
    }
    let Ok(address) = normalize_peer_address(value) else {
        return;
    };
    if addresses.iter().any(|existing| existing == &address) {
        return;
    }
    addresses.push(address);
}

fn build_dial_candidates(
    pinned: Option<&str>,
    candidates: &[PeerEndpoint],
    legacy_address: Option<&str>,
) -> Vec<String> {
    let mut ordered = candidates.to_vec();
    ordered.sort_by(compare_candidate_order);
    let mut addresses = Vec::with_capacity(MAX_PEER_CANDIDATES);
    if let Some(pinned) = pinned {
        push_dial_address(&mut addresses, pinned);
    }
    for endpoint in &ordered {
        push_dial_address(&mut addresses, &endpoint.address);
    }
    if let Some(address) = legacy_address {
        push_dial_address(&mut addresses, address);
    }
    addresses
}

fn sync_preferred_address(record: &mut PeerRecord) {
    if let Some(pinned) = &record.pinned_address {
        record.address = Some(pinned.clone());
    } else if let Some(top) = record.candidate_addresses.first() {
        record.address = Some(top.address.clone());
    }
}

fn normalize_record_endpoints(record: &mut PeerRecord) -> Result<(), ConfigError> {
    if let Some(address) = record.address.as_deref() {
        record.address = Some(normalize_peer_address(address)?);
    }
    if let Some(pinned) = record.pinned_address.as_deref() {
        record.pinned_address = Some(normalize_peer_address(pinned)?);
    }
    let candidates = std::mem::take(&mut record.candidate_addresses);
    record.candidate_addresses = sanitize_candidates(candidates, record.pinned_address.as_deref())?;
    if record.pinned_address.is_some() || record.address.is_none() {
        sync_preferred_address(record);
    }
    if record.session_port == 0
        && let Some(address) = record.address.as_deref()
    {
        record.session_port = address_port(address).unwrap_or(0);
    }
    Ok(())
}

fn apply_pinned_address(record: &mut PeerRecord, raw: Option<&str>) -> Result<bool, ConfigError> {
    let normalized = raw.map(normalize_peer_address).transpose()?;
    let mut candidates = record.candidate_addresses.clone();
    for endpoint in &mut candidates {
        if endpoint.source == EndpointSource::Pinned {
            endpoint.source = EndpointSource::Learned;
        }
    }
    let pinned = match normalized {
        Some(address) => {
            if let Some(existing) = candidates
                .iter_mut()
                .find(|endpoint| endpoint.address == address)
            {
                existing.source = EndpointSource::Pinned;
            } else {
                candidates.push(PeerEndpoint {
                    address: address.clone(),
                    source: EndpointSource::Pinned,
                    last_seen_ms: 0,
                    last_rtt_ms: None,
                });
            }
            Some(address)
        }
        None => None,
    };
    let candidates = sanitize_candidates(candidates, pinned.as_deref())?;
    let mut address = record.address.clone();
    let mut session_port = record.session_port;
    if let Some(pin) = &pinned {
        address = Some(pin.clone());
        if session_port == 0 {
            session_port = address_port(pin).unwrap_or(0);
        }
    } else if let Some(top) = candidates.first() {
        address = Some(top.address.clone());
    }
    let changed = record.pinned_address != pinned
        || record.address != address
        || record.candidate_addresses != candidates
        || record.session_port != session_port;
    if changed {
        record.pinned_address = pinned;
        record.address = address;
        record.candidate_addresses = candidates;
        record.session_port = session_port;
    }
    Ok(changed)
}

fn apply_record_endpoint(
    record: &mut PeerRecord,
    mut endpoint: PeerEndpoint,
) -> Result<bool, ConfigError> {
    endpoint.address = normalize_peer_address(&endpoint.address)?;
    let previous_address = record.address.clone();
    let previous_port = record.session_port;
    let candidates = merge_candidates(
        &record.candidate_addresses,
        std::slice::from_ref(&endpoint),
        record.pinned_address.as_deref(),
    )?;
    let mut address = if let Some(pinned) = &record.pinned_address {
        Some(pinned.clone())
    } else {
        candidates
            .first()
            .map(|candidate| candidate.address.clone())
    };
    if address.is_none() {
        address = previous_address.clone();
    }
    let mut session_port = previous_port;
    if session_port == 0
        && let Some(address) = address.as_deref()
    {
        session_port = address_port(address).unwrap_or(0);
    }
    let changed = record.address != address
        || record.candidate_addresses != candidates
        || record.session_port != session_port;
    if changed {
        record.address = address;
        record.candidate_addresses = candidates;
        record.session_port = session_port;
    }
    Ok(changed)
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
            pinned_address: None,
            candidate_addresses: Vec::new(),
            session_port: 0,
            network_id: String::new(),
        })
    }

    /// Record the controller's last known address for this peer. The address
    /// is a routing hint, never an authentication fact.
    pub fn with_address(mut self, address: impl Into<String>) -> Result<Self, ConfigError> {
        let address = normalize_peer_address(&address.into())?;
        if self.session_port == 0 {
            self.session_port = address_port(&address).unwrap_or(0);
        }
        self.address = Some(address);
        Ok(self)
    }

    /// Pin a preferred connection address for this peer. The pinned endpoint
    /// always heads the candidate list and becomes the preferred address.
    pub fn with_pinned_address(mut self, address: impl Into<String>) -> Result<Self, ConfigError> {
        let address = address.into();
        apply_pinned_address(&mut self, Some(address.as_str()))?;
        Ok(self)
    }

    /// Deterministic ordered dialing candidates: pinned address first, then
    /// candidates by policy, then the legacy preferred address as fallback.
    pub fn dial_candidate_addresses(&self) -> Vec<String> {
        build_dial_candidates(
            self.pinned_address.as_deref(),
            &self.candidate_addresses,
            self.address.as_deref(),
        )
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pinned_address: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    candidate_addresses: Vec<PeerEndpoint>,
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
            if let Some(pinned) = stored.pinned_address {
                record.pinned_address = Some(normalize_peer_address(&pinned)?);
            }
            record.candidate_addresses =
                sanitize_candidates(stored.candidate_addresses, record.pinned_address.as_deref())?;
            sync_preferred_address(&mut record);
            if stored.session_port != 0 {
                record = record.with_session_port(stored.session_port);
            }
            if record.session_port == 0
                && let Some(address) = record.address.as_deref()
            {
                record.session_port = address_port(address).unwrap_or(0);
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

    /// Dial target candidates for one network: every peer with at least one
    /// usable address, ordered pinned-first with bounded fallback candidates.
    pub fn dial_targets_network(&self, network: &str) -> Vec<PeerDialTarget> {
        self.iter_network(network)
            .filter_map(|record| {
                let addresses = record.dial_candidate_addresses();
                if addresses.is_empty() {
                    None
                } else {
                    Some(PeerDialTarget {
                        peer_id: record.peer_id,
                        addresses,
                        pinned: record.pinned_address.is_some(),
                    })
                }
            })
            .collect()
    }

    pub fn remove_network(&mut self, network: &str) -> Result<usize, ConfigError> {
        let _lock = self.lock()?;
        let disk = PeerStore::load(&self.path)?;
        self.peers = disk.peers;
        let previous = self.peers.clone();
        let before = self.peers.len();
        self.peers.retain(|peer| peer.network_id != network);
        let removed = before - self.peers.len();
        if removed > 0
            && let Err(err) = self.save()
        {
            self.peers = previous;
            return Err(err);
        }
        Ok(removed)
    }

    /// Merge a validated snapshot member into the peer store under the config
    /// lock. A valid certificate matching `peer_id` may refresh name, address,
    /// session port, and certificate for the same `(network, peer_id)`. When the
    /// peer is directly connected, preserve the verified direct address rather
    /// than letting stale gossip overwrite it. User pins are never replaced,
    /// cleared, or created by gossip, and candidate endpoints are merged.
    pub fn merge_snapshot_peer(
        &mut self,
        record: PeerRecord,
        preserve_address: bool,
    ) -> Result<bool, ConfigError> {
        validate_network_id(&record.network_id)?;
        validate_peer_certificate(record.peer_id, &record.cert)?;
        let mut record = record;
        record.pinned_address = None;
        normalize_record_endpoints(&mut record)?;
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
            let existing_pinned = existing.pinned_address.clone();
            let merged_candidates = merge_candidates(
                &existing.candidate_addresses,
                &record.candidate_addresses,
                existing_pinned.as_deref(),
            )?;
            let preserve_connected_endpoint = preserve_address && existing.address.is_some();
            if !preserve_connected_endpoint
                && existing.session_port != record.session_port
                && record.session_port != 0
            {
                existing.session_port = record.session_port;
                changed = true;
            }
            let mut address = existing.address.clone();
            if let Some(pinned) = &existing_pinned {
                address = Some(pinned.clone());
            } else {
                if !preserve_connected_endpoint && let Some(record_address) = &record.address {
                    address = Some(record_address.clone());
                }
                if address.is_none() {
                    address = merged_candidates
                        .first()
                        .map(|endpoint| endpoint.address.clone());
                }
            }
            if existing.candidate_addresses != merged_candidates {
                existing.candidate_addresses = merged_candidates;
                changed = true;
            }
            if existing.address != address {
                existing.address = address;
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
        let mut record = record;
        let _lock = self.lock()?;
        let disk = PeerStore::load(&self.path)?;
        self.peers = disk.peers;
        if self.contains_in(&record.network_id, record.peer_id) {
            return Ok(false);
        }
        normalize_record_endpoints(&mut record)?;
        self.peers.push(record);
        if let Err(err) = self.save() {
            self.peers.pop();
            return Err(err);
        }
        Ok(true)
    }

    pub fn upsert_reloading(&mut self, record: PeerRecord) -> Result<(), ConfigError> {
        self.upsert(record)
    }

    pub fn upsert(&mut self, mut record: PeerRecord) -> Result<(), ConfigError> {
        validate_network_id(&record.network_id)?;
        validate_peer_certificate(record.peer_id, &record.cert)?;
        normalize_record_endpoints(&mut record)?;
        let _lock = self.lock()?;
        let disk = PeerStore::load(&self.path)?;
        self.peers = disk.peers;
        self.upsert_locked(record)
    }

    fn upsert_locked(&mut self, record: PeerRecord) -> Result<(), ConfigError> {
        let previous = self.peers.clone();
        if let Some(existing) = self
            .peers
            .iter_mut()
            .find(|peer| peer.peer_id == record.peer_id && peer.network_id == record.network_id)
        {
            let existing_pin = existing.pinned_address.clone();
            let existing_address = existing.address.clone();
            let existing_candidates = existing.candidate_addresses.clone();
            let target_pin = existing_pin.or_else(|| record.pinned_address.clone());
            let merged_candidates = merge_candidates(
                &existing_candidates,
                &record.candidate_addresses,
                target_pin.as_deref(),
            )?;
            let mut merged_record = record;
            merged_record.pinned_address = target_pin;
            merged_record.candidate_addresses = merged_candidates;
            if let Some(pinned) = &merged_record.pinned_address {
                merged_record.address = Some(pinned.clone());
                if merged_record.session_port == 0 {
                    merged_record.session_port = address_port(pinned).unwrap_or(0);
                }
            } else if merged_record.address.is_none() {
                merged_record.address = merged_record
                    .candidate_addresses
                    .first()
                    .map(|endpoint| endpoint.address.clone())
                    .or(existing_address);
            }
            *existing = merged_record;
        } else {
            self.peers.push(record);
        }
        if let Err(err) = self.save() {
            self.peers = previous;
            return Err(err);
        }
        Ok(())
    }

    /// Persist or clear a user-pinned connection address for one peer. The
    /// address is normalized and kept at the head of the candidate list.
    pub fn set_pinned_address(
        &mut self,
        network: &str,
        peer_id: PeerId,
        address: Option<&str>,
    ) -> Result<bool, ConfigError> {
        let _lock = self.lock()?;
        let disk = PeerStore::load(&self.path)?;
        self.peers = disk.peers;
        let previous = self.peers.clone();
        let Some(record) = self
            .peers
            .iter_mut()
            .find(|peer| peer.network_id == network && peer.peer_id == peer_id)
        else {
            return Ok(false);
        };
        if !apply_pinned_address(record, address)? {
            return Ok(false);
        }
        if let Err(err) = self.save() {
            self.peers = previous;
            return Err(err);
        }
        Ok(true)
    }

    /// Record or refresh a learned/discovered endpoint with optional success
    /// timestamp and RTT, preserving any user pin and persisting under the
    /// config lock. Returns false when the peer is absent or nothing changed.
    pub fn record_endpoint(
        &mut self,
        network: &str,
        peer_id: PeerId,
        endpoint: PeerEndpoint,
    ) -> Result<bool, ConfigError> {
        let _lock = self.lock()?;
        let disk = PeerStore::load(&self.path)?;
        self.peers = disk.peers;
        let previous = self.peers.clone();
        let Some(record) = self
            .peers
            .iter_mut()
            .find(|peer| peer.network_id == network && peer.peer_id == peer_id)
        else {
            return Ok(false);
        };
        if !apply_record_endpoint(record, endpoint)? {
            return Ok(false);
        }
        if let Err(err) = self.save() {
            self.peers = previous;
            return Err(err);
        }
        Ok(true)
    }

    /// Convenience wrapper for a direct connection: records a learned endpoint
    /// at the supplied timestamp without inventing an RTT measurement.
    pub fn record_connected_endpoint(
        &mut self,
        network: &str,
        peer_id: PeerId,
        address: &str,
        last_seen_ms: u64,
    ) -> Result<bool, ConfigError> {
        let endpoint = PeerEndpoint::new(address, EndpointSource::Learned, last_seen_ms, None)?;
        self.record_endpoint(network, peer_id, endpoint)
    }

    pub fn remove_in(&mut self, network: &str, peer_id: PeerId) -> Result<bool, ConfigError> {
        let _lock = self.lock()?;
        let disk = PeerStore::load(&self.path)?;
        self.peers = disk.peers;
        let previous = self.peers.clone();
        let before = self.peers.len();
        self.peers
            .retain(|peer| !(peer.network_id == network && peer.peer_id == peer_id));
        let removed = self.peers.len() != before;
        if removed && let Err(err) = self.save() {
            self.peers = previous;
            return Err(err);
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
        let stored = peers
            .into_iter()
            .map(|peer| -> Result<StoredPeer, ConfigError> {
                let address = peer
                    .address
                    .as_deref()
                    .map(normalize_peer_address)
                    .transpose()?;
                let pinned_address = peer
                    .pinned_address
                    .as_deref()
                    .map(normalize_peer_address)
                    .transpose()?;
                let candidate_addresses = sanitize_candidates(
                    peer.candidate_addresses.clone(),
                    pinned_address.as_deref(),
                )?;
                Ok(StoredPeer {
                    peer_id: hex_encode(&peer.peer_id.0),
                    name: peer.name.clone(),
                    cert: hex_encode(&peer.cert),
                    address,
                    pinned_address,
                    candidate_addresses,
                    session_port: peer.session_port,
                    network_id: peer.network_id.clone(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let file = StoreFile {
            schema_version: CONFIG_SCHEMA_VERSION,
            peers: stored,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(
        address: &str,
        source: EndpointSource,
        last_seen_ms: u64,
        last_rtt_ms: Option<u32>,
    ) -> PeerEndpoint {
        PeerEndpoint {
            address: address.to_owned(),
            source,
            last_seen_ms,
            last_rtt_ms,
        }
    }

    #[test]
    fn candidate_order_dedups_caps_and_keeps_pinned_first() {
        let mut candidates = vec![
            endpoint("192.0.2.10:1", EndpointSource::Discovered, 10, None),
            endpoint("192.0.2.11:1", EndpointSource::Learned, 20, Some(40)),
            endpoint("192.0.2.12:1", EndpointSource::Learned, 30, Some(10)),
            endpoint("192.0.2.13:1", EndpointSource::Learned, 300, None),
            endpoint("192.0.2.14:1", EndpointSource::Discovered, 500, None),
            endpoint("192.0.2.12:1", EndpointSource::Learned, 400, Some(5)),
        ];
        for index in 0..8u8 {
            candidates.push(endpoint(
                &format!("198.51.100.{}:1", index + 1),
                EndpointSource::Discovered,
                u64::from(index),
                None,
            ));
        }
        let ordered = sanitize_candidates(candidates, Some("203.0.113.9:1")).expect("candidates");
        assert_eq!(ordered.len(), MAX_PEER_CANDIDATES);
        assert_eq!(ordered[0].address, "203.0.113.9:1");
        assert_eq!(ordered[0].source, EndpointSource::Pinned);
        assert_eq!(ordered[1].address, "192.0.2.12:1");
        assert_eq!(ordered[1].last_rtt_ms, Some(5));
        assert_eq!(ordered[1].last_seen_ms, 400);
        assert_eq!(ordered[2].address, "192.0.2.11:1");
        assert_eq!(ordered[3].address, "192.0.2.13:1");
        assert_eq!(ordered[4].address, "192.0.2.14:1");
        assert!(
            ordered
                .iter()
                .filter(|candidate| candidate.address == "192.0.2.12:1")
                .count()
                == 1
        );
        assert!(ordered.iter().all(|candidate| {
            candidate.source != EndpointSource::Pinned || candidate.address == "203.0.113.9:1"
        }));
    }

    #[test]
    fn candidate_merge_upgrades_source_and_preserves_best_measurements() {
        let existing = vec![
            endpoint("192.0.2.20:1", EndpointSource::Discovered, 100, Some(80)),
            endpoint("192.0.2.21:1", EndpointSource::Learned, 50, Some(30)),
        ];
        let incoming = vec![
            endpoint("192.0.2.20:1", EndpointSource::Learned, 200, Some(20)),
            endpoint("192.0.2.21:1", EndpointSource::Discovered, 40, None),
            endpoint("192.0.2.22:1", EndpointSource::Discovered, 10, None),
        ];
        let merged = merge_candidates(&existing, &incoming, None).expect("merge");
        assert_eq!(merged.len(), 3);
        let first = &merged[0];
        assert_eq!(first.address, "192.0.2.20:1");
        assert_eq!(first.source, EndpointSource::Learned);
        assert_eq!(first.last_seen_ms, 200);
        assert_eq!(first.last_rtt_ms, Some(20));
        let second = &merged[1];
        assert_eq!(second.address, "192.0.2.21:1");
        assert_eq!(second.source, EndpointSource::Learned);
        assert_eq!(second.last_rtt_ms, Some(30));
        assert_eq!(merged[2].address, "192.0.2.22:1");
        assert_eq!(merged[2].source, EndpointSource::Discovered);
    }

    #[test]
    fn dial_candidates_prefer_pin_then_rtt_then_legacy_and_cap() {
        let mut candidates = vec![
            endpoint("192.0.2.10:1", EndpointSource::Discovered, 10, None),
            endpoint("192.0.2.11:1", EndpointSource::Learned, 20, Some(40)),
            endpoint("192.0.2.12:1", EndpointSource::Learned, 30, Some(10)),
            endpoint("192.0.2.13:1", EndpointSource::Learned, 300, None),
            endpoint("203.0.113.9:1", EndpointSource::Learned, 500, Some(2)),
        ];
        candidates.push(endpoint(
            "203.0.113.9:1",
            EndpointSource::Learned,
            501,
            Some(2),
        ));
        for index in 0..8u8 {
            candidates.push(endpoint(
                &format!("198.51.100.{}:1", index + 1),
                EndpointSource::Discovered,
                u64::from(index),
                None,
            ));
        }
        let ordered =
            build_dial_candidates(Some("203.0.113.9:1"), &candidates, Some("192.0.2.12:1"));
        assert_eq!(ordered.len(), MAX_PEER_CANDIDATES);
        assert_eq!(ordered[0], "203.0.113.9:1");
        assert_eq!(ordered[1], "192.0.2.12:1");
        assert_eq!(ordered[2], "192.0.2.11:1");
        assert_eq!(ordered[3], "192.0.2.13:1");
        assert_eq!(ordered[4], "192.0.2.10:1");
        assert_eq!(ordered[5], "198.51.100.8:1");
        assert_eq!(ordered[7], "198.51.100.6:1");
        assert_eq!(
            ordered
                .iter()
                .filter(|address| address.as_str() == "203.0.113.9:1")
                .count(),
            1
        );

        let fallback = build_dial_candidates(
            None,
            &[
                endpoint("192.0.2.30:1", EndpointSource::Learned, 10, Some(15)),
                endpoint("192.0.2.20:1", EndpointSource::Discovered, 5, None),
            ],
            Some("192.0.2.99:1"),
        );
        assert_eq!(
            fallback,
            vec![
                "192.0.2.30:1".to_owned(),
                "192.0.2.20:1".to_owned(),
                "192.0.2.99:1".to_owned(),
            ]
        );
        let legacy_only = build_dial_candidates(None, &[], Some("192.0.2.99:1"));
        assert_eq!(legacy_only, vec!["192.0.2.99:1".to_owned()]);
    }

    #[test]
    fn endpoint_source_serializes_snake_case_and_defaults_fields() {
        let value = toml::Value::try_from(PeerEndpoint {
            address: "192.0.2.30:1".to_owned(),
            source: EndpointSource::Discovered,
            last_seen_ms: 0,
            last_rtt_ms: None,
        })
        .expect("toml value");
        let table = value.as_table().expect("endpoint table");
        assert_eq!(
            table.get("source").and_then(toml::Value::as_str),
            Some("discovered")
        );
        assert_eq!(
            table.get("last_seen_ms").and_then(toml::Value::as_integer),
            Some(0)
        );
        assert!(!table.contains_key("last_rtt_ms"));
    }
}

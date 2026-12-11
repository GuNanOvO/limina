//! Local identity, pinned peers, and the per-boot enable permit.

#![forbid(unsafe_code)]

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use ed25519_dalek::{Signer, SigningKey};
use fs2::FileExt;
use limina_proto::{PeerId, TopologyAnnounce, peer_id_from_public_key};
use limina_tls::TlsIdentity;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const IDENTITY_FILE: &str = "identity.key";
const PEERS_FILE: &str = "peers.toml";
const NETWORKS_FILE: &str = "networks.toml";
pub const LEGACY_NETWORK: &str = "legacy";
pub const INACTIVE_NETWORK: &str = "__inactive__";
const ENABLED_FILE: &str = "enabled";
const TLS_CERT_FILE: &str = "tls.cert";
const TLS_KEY_FILE: &str = "tls.key";
pub const MAX_PEER_NAME: usize = 128;
const MAX_PEER_ADDRESS: usize = 256;

#[derive(Debug)]
pub enum ConfigError {
    Io(io::Error),
    TomlDe(toml::de::Error),
    TomlSer(toml::ser::Error),
    Random,
    InvalidHex,
    InvalidKey,
    InvalidPeerName,
    MissingHome,
    MissingRuntime,
    MissingBootId,
    InvalidPermit,
    InvalidCertificate,
    InvalidPeerAddress,
    InvalidNetworkId,
    InvalidNetworkName,
    DuplicateNetwork,
    UnknownNetwork,
    NetworkClosed,
    Tls(limina_tls::TlsError),
    InvalidSettings(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::TomlDe(err) => write!(f, "peer store parse error: {err}"),
            Self::TomlSer(err) => write!(f, "peer store encode error: {err}"),
            Self::Random => f.write_str("could not obtain randomness"),
            Self::InvalidHex => f.write_str("invalid hexadecimal data"),
            Self::InvalidKey => f.write_str("identity key must be 32 bytes"),
            Self::InvalidPeerName => f.write_str("peer name must be 1..=128 bytes"),
            Self::MissingHome => f.write_str("HOME is not set"),
            Self::MissingRuntime => f.write_str("XDG_RUNTIME_DIR is not set"),
            Self::MissingBootId => f.write_str("boot id is empty"),
            Self::InvalidPermit => f.write_str("invalid enable permit"),
            Self::InvalidCertificate => f.write_str("invalid pinned certificate"),
            Self::InvalidPeerAddress => f.write_str("peer address must be 1..=256 bytes"),
            Self::InvalidNetworkId => f.write_str("network id must be 1..=64 bytes"),
            Self::InvalidNetworkName => f.write_str("network name must be 1..=128 bytes"),
            Self::DuplicateNetwork => f.write_str("duplicate network id"),
            Self::UnknownNetwork => f.write_str("unknown network"),
            Self::NetworkClosed => f.write_str("network is closed"),
            Self::Tls(err) => write!(f, "TLS setup error: {err}"),
            Self::InvalidSettings(reason) => write!(f, "invalid local settings: {reason}"),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::TomlDe(err) => Some(err),
            Self::TomlSer(err) => Some(err),
            Self::Tls(err) => Some(err),
            _ => None,
        }
    }
}

impl PartialEq for ConfigError {
    fn eq(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

impl Eq for ConfigError {}

impl From<io::Error> for ConfigError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<toml::de::Error> for ConfigError {
    fn from(value: toml::de::Error) -> Self {
        Self::TomlDe(value)
    }
}

impl From<toml::ser::Error> for ConfigError {
    fn from(value: toml::ser::Error) -> Self {
        Self::TomlSer(value)
    }
}

impl From<limina_tls::TlsError> for ConfigError {
    fn from(value: limina_tls::TlsError) -> Self {
        Self::Tls(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl Paths {
    pub fn from_env() -> Result<Self, ConfigError> {
        #[cfg(unix)]
        let config_base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .ok_or(ConfigError::MissingHome)?;
        #[cfg(not(unix))]
        let config_base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))
            .ok_or(ConfigError::MissingHome)?;
        #[cfg(unix)]
        let runtime_base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .ok_or(ConfigError::MissingRuntime)?;
        #[cfg(not(unix))]
        let runtime_base = std::env::var_os("XDG_RUNTIME_DIR")
            .or_else(|| std::env::var_os("TEMP"))
            .or_else(|| std::env::var_os("TMP"))
            .map(PathBuf::from)
            .ok_or(ConfigError::MissingRuntime)?;
        Ok(Self::from_dirs(
            config_base.join("limina"),
            runtime_base.join("limina"),
        ))
    }

    pub fn from_dirs(config_dir: impl Into<PathBuf>, runtime_dir: impl Into<PathBuf>) -> Self {
        Self {
            config_dir: config_dir.into(),
            runtime_dir: runtime_dir.into(),
        }
    }

    pub fn identity_path(&self) -> PathBuf {
        self.config_dir.join(IDENTITY_FILE)
    }

    pub fn peers_path(&self) -> PathBuf {
        self.config_dir.join(PEERS_FILE)
    }

    pub fn permit_path(&self) -> PathBuf {
        self.runtime_dir.join(ENABLED_FILE)
    }

    pub fn layout_path(&self) -> PathBuf {
        self.config_dir.join("layout.json")
    }

    pub fn networks_path(&self) -> PathBuf {
        self.config_dir.join(NETWORKS_FILE)
    }

    pub fn settings_path(&self) -> PathBuf {
        self.config_dir.join(SETTINGS_FILE)
    }
}

/// Receiver-local preferences. This file is never synchronized to peers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalSettings {
    pub blocked_shortcuts: Vec<String>,
    pub corner_deadzone_px: u16,
    pub edge_dwell_ms: u64,
    pub pointer_scale: f64,
    pub focus_lock: bool,
    /// User-owned device display name. `None` derives from the host name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    /// Allow the current focus owner to inject input while this target user's
    /// session is locked. Local-only and off by default.
    pub remote_unlock: bool,
    /// Bounded continuation for the current remote-unlock source after the
    /// session becomes unlocked. Zero requires local recovery immediately.
    #[serde(default = "default_remote_unlock_grace_ms")]
    pub remote_unlock_grace_ms: u64,
    #[serde(default)]
    pub emergency_shortcut: String,
    #[serde(default)]
    pub emergency_single_key: bool,
    #[serde(default = "default_emergency_hold_ms")]
    pub emergency_hold_ms: u64,
    #[serde(default = "default_emergency_double_tap_ms")]
    pub emergency_double_tap_ms: u64,
    #[serde(default)]
    pub emergency_allow_inactive: bool,
    /// Watchdog configuration.
    #[serde(default)]
    pub watchdog_enabled: bool,
    #[serde(default = "default_watchdog_timeout_ms")]
    pub watchdog_timeout_ms: u64,
    #[serde(default = "default_watchdog_threshold")]
    pub watchdog_threshold: u32,
    pub conflict_cooldown_ms: u64,
    pub conflict_pointer_preempts: bool,
}

const SETTINGS_FILE: &str = "settings.toml";
const MAX_BLOCKED_SHORTCUTS: usize = 64;
const MAX_SHORTCUT_LEN: usize = 64;

pub use limina_proto::{NEW_NETWORK_NAME, UNNAMED_DEVICE_NAME};

/// Names written by older pairing code. They are migration markers, not
/// meaningful device names.
pub fn is_legacy_placeholder_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("paired")
        || name.eq_ignore_ascii_case("node")
        || name.eq_ignore_ascii_case("limina")
}

fn default_pointer_scale() -> f64 {
    1.0
}

fn default_remote_unlock_grace_ms() -> u64 {
    60_000
}

fn default_emergency_hold_ms() -> u64 {
    1200
}

fn default_emergency_double_tap_ms() -> u64 {
    350
}

fn default_watchdog_timeout_ms() -> u64 {
    3000
}

fn default_watchdog_threshold() -> u32 {
    3
}

impl Default for LocalSettings {
    fn default() -> Self {
        Self {
            blocked_shortcuts: Vec::new(),
            corner_deadzone_px: 0,
            edge_dwell_ms: 0,
            pointer_scale: default_pointer_scale(),
            focus_lock: false,
            device_name: None,
            remote_unlock: false,
            remote_unlock_grace_ms: default_remote_unlock_grace_ms(),
            emergency_shortcut: String::new(),
            emergency_single_key: false,
            emergency_hold_ms: default_emergency_hold_ms(),
            emergency_double_tap_ms: default_emergency_double_tap_ms(),
            emergency_allow_inactive: false,
            watchdog_enabled: false,
            watchdog_timeout_ms: default_watchdog_timeout_ms(),
            watchdog_threshold: default_watchdog_threshold(),
            conflict_cooldown_ms: 1500,
            conflict_pointer_preempts: false,
        }
    }
}

impl LocalSettings {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(ConfigError::Io(err)),
        };
        let settings: Self = toml::from_str(&text)?;
        settings.validate()?;
        Ok(settings)
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), ConfigError> {
        self.validate()?;
        let text = toml::to_string_pretty(self)?;
        write_private(path.as_ref(), text.as_bytes())?;
        Ok(())
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if !self.pointer_scale.is_finite() || self.pointer_scale < 0.1 || self.pointer_scale > 4.0 {
            return Err(ConfigError::InvalidSettings(
                "pointer_scale must be between 0.1 and 4.0".to_owned(),
            ));
        }
        if self.corner_deadzone_px > 512 {
            return Err(ConfigError::InvalidSettings(
                "corner_deadzone_px must be <= 512".to_owned(),
            ));
        }
        if self.edge_dwell_ms > 5000 {
            return Err(ConfigError::InvalidSettings(
                "edge_dwell_ms must be <= 5000".to_owned(),
            ));
        }
        if let Some(name) = self.device_name.as_ref() {
            let name = name.trim();
            if name.is_empty() || name.len() > MAX_PEER_NAME || name.chars().any(char::is_control) {
                return Err(ConfigError::InvalidSettings(
                    "device_name must be 1..=128 visible bytes".to_owned(),
                ));
            }
        }
        if self.remote_unlock_grace_ms > 300_000 {
            return Err(ConfigError::InvalidSettings(
                "remote_unlock_grace_ms must be <= 300000".to_owned(),
            ));
        }
        let shortcut = self.emergency_shortcut.trim();
        if shortcut.len() > 128 || shortcut.chars().any(char::is_control) {
            return Err(ConfigError::InvalidSettings(
                "emergency_shortcut must be <= 128 visible characters".to_owned(),
            ));
        }
        if !(250..=5000).contains(&self.emergency_hold_ms) {
            return Err(ConfigError::InvalidSettings(
                "emergency_hold_ms must be 250..=5000".to_owned(),
            ));
        }
        if !(100..=1000).contains(&self.emergency_double_tap_ms) {
            return Err(ConfigError::InvalidSettings(
                "emergency_double_tap_ms must be 100..=1000".to_owned(),
            ));
        }
        if !(500..=60_000).contains(&self.watchdog_timeout_ms) {
            return Err(ConfigError::InvalidSettings(
                "watchdog_timeout_ms must be 500..=60000".to_owned(),
            ));
        }
        if !(1..=100).contains(&self.watchdog_threshold) {
            return Err(ConfigError::InvalidSettings(
                "watchdog_threshold must be 1..=100".to_owned(),
            ));
        }
        if self.conflict_cooldown_ms > 10_000 {
            return Err(ConfigError::InvalidSettings(
                "conflict_cooldown_ms must be <= 10000".to_owned(),
            ));
        }
        if self.blocked_shortcuts.len() > MAX_BLOCKED_SHORTCUTS {
            return Err(ConfigError::InvalidSettings(format!(
                "at most {MAX_BLOCKED_SHORTCUTS} blocked shortcuts are allowed"
            )));
        }
        for shortcut in &self.blocked_shortcuts {
            if shortcut.is_empty() || shortcut.len() > MAX_SHORTCUT_LEN {
                return Err(ConfigError::InvalidSettings(
                    "blocked shortcut must be 1..=64 bytes".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// Long-lived Ed25519 identity. The secret is only loaded from a private file.
pub struct Identity {
    signing: SigningKey,
    peer_id: PeerId,
    tls: TlsIdentity,
}

impl Identity {
    pub fn load_or_create(config_dir: &Path) -> Result<Self, ConfigError> {
        ensure_private_dir(config_dir)?;
        let path = config_dir.join(IDENTITY_FILE);
        let signing = if path.exists() {
            let text = fs::read_to_string(&path)?;
            let bytes = hex_decode(text.trim())?;
            if bytes.len() != 32 {
                return Err(ConfigError::InvalidKey);
            }
            let mut seed = [0u8; 32];
            seed.copy_from_slice(&bytes);
            let signing = SigningKey::from_bytes(&seed);
            seed.fill(0);
            set_private_mode(&path, 0o600)?;
            signing
        } else {
            let mut seed = Zeroizing::new([0u8; 32]);
            getrandom::getrandom(&mut seed[..]).map_err(|_| ConfigError::Random)?;
            let signing = SigningKey::from_bytes(&seed);
            let mut serialized = hex_encode(seed.as_ref()).into_bytes();
            serialized.push(b'\n');
            write_private(&path, &serialized)?;
            serialized.fill(0);
            signing
        };
        let peer_id = derive_peer_id(&signing.verifying_key().to_bytes());
        let tls = load_or_create_tls(config_dir)?;
        Ok(Self {
            signing,
            peer_id,
            tls,
        })
    }

    pub fn peer_id(&self) -> PeerId {
        self.peer_id
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.signing.verifying_key().to_bytes()
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.signing.sign(message).to_bytes()
    }

    pub fn tls(&self) -> &TlsIdentity {
        &self.tls
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("peer_id", &self.peer_id)
            .finish_non_exhaustive()
    }
}

fn derive_peer_id(public_key: &[u8; 32]) -> PeerId {
    peer_id_from_public_key(public_key)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRecord {
    pub peer_id: PeerId,
    pub name: String,
    pub uid: Option<u32>,
    pub cert: Option<Vec<u8>>,
    pub address: Option<String>,
    /// Network this membership belongs to. Older stores migrate to `legacy`.
    pub network_id: String,
}

impl PeerRecord {
    pub fn new(
        peer_id: PeerId,
        name: impl Into<String>,
        uid: Option<u32>,
    ) -> Result<Self, ConfigError> {
        Self::new_with_cert(peer_id, name, uid, None)
    }

    pub fn new_with_cert(
        peer_id: PeerId,
        name: impl Into<String>,
        uid: Option<u32>,
        cert: Option<Vec<u8>>,
    ) -> Result<Self, ConfigError> {
        let name = name.into();
        let name = name.trim();
        if name.is_empty() || name.len() > MAX_PEER_NAME {
            return Err(ConfigError::InvalidPeerName);
        }
        if let Some(cert) = cert.as_ref() {
            if cert.is_empty() || cert.len() > 4096 {
                return Err(ConfigError::InvalidCertificate);
            }
        }
        Ok(Self {
            peer_id,
            name: name.to_owned(),
            uid,
            cert,
            address: None,
            network_id: LEGACY_NETWORK.to_owned(),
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
        Ok(self)
    }

    pub fn with_network(mut self, network_id: impl Into<String>) -> Result<Self, ConfigError> {
        let network_id = network_id.into();
        let network_id = network_id.trim();
        if network_id.is_empty() || network_id.len() > 64 || network_id == INACTIVE_NETWORK {
            return Err(ConfigError::InvalidPeerAddress);
        }
        self.network_id = network_id.to_owned();
        Ok(self)
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct StoreFile {
    #[serde(default)]
    peers: Vec<StoredPeer>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredPeer {
    peer_id: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cert: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    address: Option<String>,
    #[serde(default = "legacy_network")]
    network_id: String,
}

fn legacy_network() -> String {
    LEGACY_NETWORK.to_owned()
}

pub struct PeerStore {
    path: PathBuf,
    peers: Vec<PeerRecord>,
}

impl PeerStore {
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        let path = path.into();
        if !path.exists() {
            return Ok(Self {
                path,
                peers: Vec::new(),
            });
        }
        let text = fs::read_to_string(&path)?;
        let file: StoreFile = toml::from_str(&text)?;
        let mut peers = Vec::with_capacity(file.peers.len());
        for stored in file.peers {
            let bytes = hex_decode(&stored.peer_id)?;
            if bytes.len() != 16 {
                return Err(ConfigError::InvalidHex);
            }
            let mut id = [0u8; 16];
            id.copy_from_slice(&bytes);
            let cert = match stored.cert {
                Some(cert) => Some(hex_decode(&cert)?),
                None => None,
            };
            let name = if is_legacy_placeholder_name(stored.name.trim()) {
                UNNAMED_DEVICE_NAME.to_owned()
            } else {
                stored.name
            };
            let record = PeerRecord::new_with_cert(PeerId(id), name, stored.uid, cert)?;
            let record = match stored.address {
                Some(address) => record.with_address(address)?,
                None => record,
            };
            let record = record.with_network(stored.network_id)?;
            peers.push(record);
        }
        Ok(Self { path, peers })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Compatibility lookup across all networks. Network-aware callers must
    /// use `get_in`, because the same peer may belong to several networks.
    pub fn get(&self, peer_id: PeerId) -> Option<&PeerRecord> {
        self.peers.iter().find(|peer| peer.peer_id == peer_id)
    }

    pub fn get_in(&self, network: &str, peer_id: PeerId) -> Option<&PeerRecord> {
        self.peers
            .iter()
            .find(|peer| peer.network_id == network && peer.peer_id == peer_id)
    }

    pub fn contains(&self, peer_id: PeerId) -> bool {
        self.get(peer_id).is_some()
    }

    pub fn contains_in(&self, network: &str, peer_id: PeerId) -> bool {
        self.get_in(network, peer_id).is_some()
    }

    pub fn iter(&self) -> impl Iterator<Item = &PeerRecord> {
        self.peers.iter()
    }

    /// Pinned peers that can be dialed for a session: certificate and a
    /// session endpoint are both required. Addresses are routing hints, never
    /// authentication facts.
    pub fn targets(&self) -> impl Iterator<Item = &PeerRecord> {
        self.peers
            .iter()
            .filter(|peer| peer.cert.is_some() && peer.address.is_some())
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
            .filter(|peer| peer.cert.is_some() && peer.address.is_some())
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

    /// Merge a record after re-reading the pinned store, so a concurrently
    /// running CLI pairing is not overwritten by this process's stale copy.
    /// Add a gossip-discovered membership only when the pin is absent. A
    /// snapshot must never replace a certificate or address that the local
    /// node learned through explicit pairing.
    pub fn insert_if_absent(&mut self, record: PeerRecord) -> Result<bool, ConfigError> {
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
        let _lock = self.lock()?;
        let disk = PeerStore::load(&self.path)?;
        self.peers = disk.peers;
        self.upsert_locked(record)
    }

    pub fn upsert(&mut self, record: PeerRecord) -> Result<(), ConfigError> {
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

    pub fn remove(&mut self, peer_id: PeerId) -> Result<bool, ConfigError> {
        let _lock = self.lock()?;
        let previous = self.peers.clone();
        let before = self.peers.len();
        self.peers.retain(|peer| peer.peer_id != peer_id);
        let removed = self.peers.len() != before;
        if removed {
            if let Err(err) = self.save() {
                self.peers = previous;
                return Err(err);
            }
        }
        Ok(removed)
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

    fn lock(&self) -> Result<File, ConfigError> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                ensure_private_dir(parent)?;
            }
        }
        let lock_path = self.path.with_extension("lock");
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(lock_path)?;
        file.lock_exclusive()?;
        Ok(file)
    }

    fn save(&self) -> Result<(), ConfigError> {
        let mut peers: Vec<&PeerRecord> = self.peers.iter().collect();
        peers.sort_by_key(|peer| peer.peer_id.0);
        let file = StoreFile {
            peers: peers
                .into_iter()
                .map(|peer| StoredPeer {
                    peer_id: hex_encode(&peer.peer_id.0),
                    name: peer.name.clone(),
                    uid: peer.uid,
                    cert: peer.cert.as_deref().map(hex_encode),
                    address: peer.address.clone(),
                    network_id: peer.network_id.clone(),
                })
                .collect(),
        };
        let text = toml::to_string_pretty(&file)?;
        write_private(&self.path, text.as_bytes())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkRecord {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub closed: bool,
    #[serde(default)]
    pub membership_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<TopologyAnnounce>,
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
        })
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct NetworksFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active: Option<String>,
    #[serde(default)]
    networks: Vec<NetworkRecord>,
}

/// Durable set of networks. At most one is active. Closed networks remain as
/// tombstones so a stale invitation or snapshot cannot resurrect them.
pub struct NetworkStore {
    path: PathBuf,
    active: Option<String>,
    networks: Vec<NetworkRecord>,
}

impl NetworkStore {
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        let path = path.into();
        if !path.exists() {
            return Ok(Self {
                path,
                active: None,
                networks: Vec::new(),
            });
        }
        let text = fs::read_to_string(&path)?;
        let file: NetworksFile = toml::from_str(&text)?;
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
        if let Some(id) = id.as_deref() {
            let network = self.get(id).ok_or(ConfigError::UnknownNetwork)?;
            if network.closed {
                return Err(ConfigError::NetworkClosed);
            }
        }
        self.active = id;
        self.save()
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
        if record.id.is_empty() || record.id.len() > 64 || record.id == INACTIVE_NETWORK {
            return Err(ConfigError::InvalidNetworkId);
        }
        if let Some(existing) = self
            .networks
            .iter_mut()
            .find(|network| network.id == record.id)
        {
            *existing = record;
        } else {
            self.networks.push(record);
        }
        self.save()
    }

    pub fn remove(&mut self, id: &str) -> Result<bool, ConfigError> {
        let before = self.networks.len();
        self.networks.retain(|network| network.id != id);
        let removed = self.networks.len() != before;
        if self.active.as_deref() == Some(id) {
            self.active = None;
        }
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    pub fn mark_closed(&mut self, id: &str, epoch: u64) -> Result<(), ConfigError> {
        let network = self
            .networks
            .iter_mut()
            .find(|network| network.id == id)
            .ok_or(ConfigError::UnknownNetwork)?;
        network.closed = true;
        network.membership_epoch = network.membership_epoch.max(epoch);
        network.topology = None;
        if self.active.as_deref() == Some(id) {
            self.active = None;
        }
        self.save()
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

    fn save(&self) -> Result<(), ConfigError> {
        let mut networks: Vec<&NetworkRecord> = self.networks.iter().collect();
        networks.sort_by(|left, right| left.id.cmp(&right.id));
        let file = NetworksFile {
            active: self.active.clone(),
            networks: networks.into_iter().cloned().collect(),
        };
        let text = toml::to_string_pretty(&file)?;
        write_private(&self.path, text.as_bytes())
    }
}

/// A token that exists only in the current boot's runtime directory. The
/// boot id guards against a stale runtime directory after a reboot.
#[derive(Debug, Clone)]
pub struct BootPermit {
    path: PathBuf,
}

impl BootPermit {
    pub fn new(runtime_dir: impl Into<PathBuf>) -> Self {
        Self {
            path: runtime_dir.into().join(ENABLED_FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn enable(&self, uid: u32, boot_id: &str) -> Result<(), ConfigError> {
        if boot_id.is_empty() || boot_id.chars().any(char::is_whitespace) {
            return Err(ConfigError::InvalidPermit);
        }
        let contents = format!("{uid} {boot_id}\n");
        write_private(&self.path, contents.as_bytes())
    }

    pub fn is_enabled(&self, uid: u32, boot_id: &str) -> bool {
        let Ok(contents) = fs::read_to_string(&self.path) else {
            return false;
        };
        let mut fields = contents.split_whitespace();
        let (Some(stored_uid), Some(stored_boot), None) =
            (fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        stored_uid.parse::<u32>() == Ok(uid) && stored_boot == boot_id
    }

    pub fn disable(&self) -> Result<(), ConfigError> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(ConfigError::Io(err)),
        }
    }
}

pub fn boot_id() -> Result<String, ConfigError> {
    #[cfg(target_os = "linux")]
    {
        let id = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        let id = id.trim();
        if id.is_empty() {
            return Err(ConfigError::MissingBootId);
        }
        Ok(id.to_owned())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(ConfigError::MissingBootId)
    }
}

fn load_or_create_tls(config_dir: &Path) -> Result<TlsIdentity, ConfigError> {
    let cert_path = config_dir.join(TLS_CERT_FILE);
    let key_path = config_dir.join(TLS_KEY_FILE);
    if cert_path.exists() && key_path.exists() {
        let cert = fs::read(&cert_path)?;
        let key = fs::read(&key_path)?;
        set_private_mode(&key_path, 0o600)?;
        return Ok(TlsIdentity::from_parts(cert, key));
    }
    let tls = TlsIdentity::generate()?;
    write_private(&cert_path, tls.cert_der())?;
    write_private(&key_path, tls.key_der())?;
    Ok(tls)
}

fn ensure_private_dir(path: &Path) -> Result<(), ConfigError> {
    fs::create_dir_all(path)?;
    set_private_mode(path, 0o700)?;
    Ok(())
}

fn write_private(path: &Path, contents: &[u8]) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_private_dir(parent)?;
        }
    }
    let temp = path.with_extension("tmp");
    let _ = fs::remove_file(&temp);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    file.write_all(contents)?;
    file.sync_all()?;
    fs::rename(&temp, path)?;
    set_private_mode(path, 0o600)?;
    Ok(())
}

fn set_private_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn hex_decode(input: &str) -> Result<Vec<u8>, ConfigError> {
    if input.len() % 2 != 0 {
        return Err(ConfigError::InvalidHex);
    }
    let mut output = Vec::with_capacity(input.len() / 2);
    let bytes = input.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let high = hex_nibble(bytes[index])?;
        let low = hex_nibble(bytes[index + 1])?;
        output.push((high << 4) | low);
        index += 2;
    }
    Ok(output)
}

fn hex_nibble(byte: u8) -> Result<u8, ConfigError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(ConfigError::InvalidHex),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_private_mode(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(path).expect("metadata").mode() & 0o777, 0o600);
        }
        #[cfg(not(unix))]
        {
            assert!(path.exists());
        }
    }

    #[test]
    fn identity_is_stable_and_private() {
        let dir = tempfile::tempdir().expect("tempdir");
        let identity = Identity::load_or_create(dir.path()).expect("create");
        let peer = identity.peer_id();
        let public = identity.public_key();
        let signature = identity.sign(b"hello");
        assert_eq!(signature.len(), 64);
        drop(identity);

        let loaded = Identity::load_or_create(dir.path()).expect("load");
        assert_eq!(loaded.peer_id(), peer);
        assert_eq!(loaded.public_key(), public);
        let path = dir.path().join(IDENTITY_FILE);
        assert_private_mode(&path);
        assert_eq!(fs::read_to_string(&path).expect("read").trim().len(), 64);
    }

    #[test]
    fn tls_identity_is_stable_and_private() {
        let dir = tempfile::tempdir().expect("tempdir");
        let identity = Identity::load_or_create(dir.path()).expect("create");
        let pin = identity.tls().fingerprint();
        drop(identity);
        let loaded = Identity::load_or_create(dir.path()).expect("load");
        assert_eq!(loaded.tls().fingerprint(), pin);
        assert_private_mode(&dir.path().join(TLS_KEY_FILE));
        assert!(!loaded.tls().cert_der().is_empty());
    }

    #[test]
    fn identities_differ_across_directories() {
        let first = tempfile::tempdir().expect("first");
        let second = tempfile::tempdir().expect("second");
        let a = Identity::load_or_create(first.path()).expect("a");
        let b = Identity::load_or_create(second.path()).expect("b");
        assert_ne!(a.peer_id(), b.peer_id());
    }

    #[test]
    fn peer_store_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let mut store = PeerStore::load(&path).expect("empty");
        assert_eq!(store.iter().count(), 0);
        let first = PeerRecord::new_with_cert(
            PeerId([1; 16]),
            " laptop ",
            Some(1000),
            Some(vec![1, 2, 3, 4]),
        )
        .expect("record")
        .with_address("192.0.2.2:7381")
        .expect("address");
        let second = PeerRecord::new(PeerId([2; 16]), "desktop", None).expect("record");
        store.upsert(first.clone()).expect("upsert first");
        store.upsert(second.clone()).expect("upsert second");
        assert!(store.contains(first.peer_id));
        assert_eq!(store.get(first.peer_id), Some(&first));
        assert_private_mode(&path);

        let mut loaded = PeerStore::load(&path).expect("load");
        assert_eq!(loaded.iter().count(), 2);
        assert_eq!(loaded.get(second.peer_id), Some(&second));
        assert_eq!(
            loaded
                .get(first.peer_id)
                .and_then(|peer| peer.cert.as_ref()),
            Some(&vec![1, 2, 3, 4])
        );
        assert_eq!(
            loaded
                .get(first.peer_id)
                .and_then(|peer| peer.address.as_deref()),
            Some("192.0.2.2:7381")
        );
        assert!(loaded.remove(first.peer_id).expect("remove"));
        assert!(!loaded.contains(first.peer_id));
        assert!(!loaded.remove(first.peer_id).expect("remove missing"));

        let reloaded = PeerStore::load(&path).expect("reload");
        assert_eq!(reloaded.iter().count(), 1);
        assert!(reloaded.contains(second.peer_id));
    }

    #[test]
    fn upsert_reloading_preserves_external_pairs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let mut first = PeerStore::load(&path).expect("first");
        let mut external = PeerStore::load(&path).expect("external");
        external
            .upsert(PeerRecord::new(PeerId([2; 16]), "external", None).expect("record"))
            .expect("external upsert");
        first
            .upsert_reloading(PeerRecord::new(PeerId([1; 16]), "local", None).expect("record"))
            .expect("reloading upsert");
        assert!(first.contains(PeerId([1; 16])));
        assert!(first.contains(PeerId([2; 16])));
    }

    #[test]
    fn peer_name_is_validated() {
        assert_eq!(
            PeerRecord::new(PeerId([1; 16]), "   ", None).err(),
            Some(ConfigError::InvalidPeerName)
        );
        assert_eq!(
            PeerRecord::new(PeerId([1; 16]), "x".repeat(129), None).err(),
            Some(ConfigError::InvalidPeerName)
        );
    }

    #[test]
    fn boot_permit_is_bound_to_uid_and_boot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let permit = BootPermit::new(dir.path());
        assert!(!permit.is_enabled(1000, "boot-a"));
        permit.enable(1000, "boot-a").expect("enable");
        assert!(permit.is_enabled(1000, "boot-a"));
        assert!(!permit.is_enabled(1001, "boot-a"));
        assert!(!permit.is_enabled(1000, "boot-b"));
        assert_private_mode(permit.path());
        permit.disable().expect("disable");
        assert!(!permit.is_enabled(1000, "boot-a"));
        permit.disable().expect("idempotent disable");
    }

    #[test]
    fn malformed_permit_is_disabled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let permit = BootPermit::new(dir.path());
        fs::write(permit.path(), b"garbage\n").expect("write");
        assert!(!permit.is_enabled(1000, "boot-a"));
        assert_eq!(
            permit.enable(1000, "bad boot"),
            Err(ConfigError::InvalidPermit)
        );
    }

    #[test]
    fn gossip_cannot_replace_an_existing_pin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let mut store = PeerStore::load(&path).expect("load");
        let peer = PeerId([9; 16]);
        let explicit = PeerRecord::new_with_cert(peer, "trusted", None, Some(vec![1, 2, 3]))
            .expect("record")
            .with_network("one")
            .expect("network");
        store.upsert(explicit).expect("explicit");
        let gossip = PeerRecord::new_with_cert(peer, "evil", None, Some(vec![9, 9, 9]))
            .expect("record")
            .with_network("one")
            .expect("network");
        assert!(!store.insert_if_absent(gossip).expect("gossip"));
        assert_eq!(store.get_in("one", peer).expect("record").name, "trusted");
    }

    #[test]
    fn same_peer_can_join_two_networks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let mut store = PeerStore::load(&path).expect("load");
        let peer = PeerId([7; 16]);
        store
            .upsert(
                PeerRecord::new(peer, "same", None)
                    .expect("record")
                    .with_network("one")
                    .expect("network"),
            )
            .expect("first");
        store
            .upsert(
                PeerRecord::new(peer, "same", None)
                    .expect("record")
                    .with_network("two")
                    .expect("network"),
            )
            .expect("second");
        assert!(store.contains_in("one", peer));
        assert!(store.contains_in("two", peer));
        store.remove_in("one", peer).expect("remove");
        assert!(!store.contains_in("one", peer));
        assert!(store.contains_in("two", peer));
    }

    #[test]
    fn network_tombstone_survives_reload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("networks.toml");
        let mut store = NetworkStore::load(&path).expect("load");
        store.ensure("one", "One").expect("network");
        store.set_active(Some("one".to_owned())).expect("active");
        store.mark_closed("one", 2).expect("close");
        assert!(store.active().is_none());
        assert!(store.get("one").is_some_and(|network| network.closed));
        drop(store);
        let reloaded = NetworkStore::load(&path).expect("reload");
        assert!(reloaded.active().is_none());
        assert!(reloaded.get("one").is_some_and(|network| network.closed));
    }

    #[test]
    fn legacy_placeholder_peer_names_migrate_to_unnamed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let id = "aa".repeat(16);
        std::fs::write(
            &path,
            format!(
                "[[peers]]\npeer_id = \"{id}\"\nname = \"paired\"\nnetwork_id = \"legacy\"\n\
                 [[peers]]\npeer_id = \"{id2}\"\nname = \"node\"\nnetwork_id = \"legacy\"\n",
                id2 = "bb".repeat(16)
            ),
        )
        .expect("write peers");
        let store = PeerStore::load(&path).expect("load peers");
        assert_eq!(store.iter().count(), 2);
        assert!(store.iter().all(|peer| peer.name == UNNAMED_DEVICE_NAME));
    }

    #[test]
    fn local_settings_remote_unlock_defaults_off() {
        let defaults = LocalSettings::default();
        assert!(!defaults.remote_unlock);
        assert_eq!(defaults.remote_unlock_grace_ms, 60_000);
        assert!(defaults.emergency_shortcut.is_empty());
        assert!(!defaults.emergency_single_key);
        assert_eq!(defaults.emergency_hold_ms, 1200);
        assert_eq!(defaults.emergency_double_tap_ms, 350);
        assert!(!defaults.emergency_allow_inactive);
        assert!(!defaults.watchdog_enabled);
        assert_eq!(defaults.watchdog_timeout_ms, 3000);
        assert_eq!(defaults.watchdog_threshold, 3);
        assert_eq!(defaults.conflict_cooldown_ms, 1500);
        assert!(!defaults.conflict_pointer_preempts);
    }

    #[test]
    fn old_settings_without_grace_get_the_bounded_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "remote_unlock = true\n").expect("write");
        let settings = LocalSettings::load(&path).expect("load");
        assert_eq!(settings.remote_unlock_grace_ms, 60_000);
    }

    #[test]
    fn local_settings_round_trip_and_validate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        let settings = LocalSettings {
            blocked_shortcuts: vec!["Super+L".to_owned(), "Power".to_owned()],
            corner_deadzone_px: 32,
            edge_dwell_ms: 250,
            pointer_scale: 1.5,
            focus_lock: true,
            device_name: Some("Desk".to_owned()),
            remote_unlock: true,
            remote_unlock_grace_ms: 60_000,
            emergency_shortcut: "Ctrl+Alt+Shift+F12".to_owned(),
            emergency_single_key: false,
            emergency_hold_ms: 1200,
            emergency_double_tap_ms: 350,
            emergency_allow_inactive: true,
            watchdog_enabled: true,
            watchdog_timeout_ms: 3000,
            watchdog_threshold: 3,
            conflict_cooldown_ms: 1500,
            conflict_pointer_preempts: false,
        };
        settings.save(&path).expect("save settings");
        assert_eq!(LocalSettings::load(&path).expect("load settings"), settings);

        let invalid = LocalSettings {
            pointer_scale: 0.0,
            ..LocalSettings::default()
        };
        assert!(matches!(
            invalid.validate(),
            Err(ConfigError::InvalidSettings(_))
        ));
        let invalid = LocalSettings {
            corner_deadzone_px: 513,
            ..LocalSettings::default()
        };
        assert!(matches!(
            invalid.validate(),
            Err(ConfigError::InvalidSettings(_))
        ));
    }

    #[test]
    fn paths_point_at_expected_files() {
        let paths = Paths::from_dirs("/config/limina", "/runtime/limina");
        assert_eq!(
            paths.identity_path(),
            Path::new("/config/limina/identity.key")
        );
        assert_eq!(paths.peers_path(), Path::new("/config/limina/peers.toml"));
        assert_eq!(paths.permit_path(), Path::new("/runtime/limina/enabled"));
        assert_eq!(
            paths.settings_path(),
            Path::new("/config/limina/settings.toml")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn boot_id_is_available_on_linux() {
        let id = boot_id().expect("boot id");
        assert!(!id.is_empty());
        assert!(!id.chars().any(char::is_whitespace));
    }
}

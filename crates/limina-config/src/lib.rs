//! Local identity, pinned peers, and the per-boot enable permit.

#![forbid(unsafe_code)]

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use ed25519_dalek::{Signer, SigningKey};
use fs2::FileExt;
use limina_proto::{PeerId, peer_id_from_public_key};
use limina_tls::TlsIdentity;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const IDENTITY_FILE: &str = "identity.key";
const PEERS_FILE: &str = "peers.toml";
const ENABLED_FILE: &str = "enabled";
const TLS_CERT_FILE: &str = "tls.cert";
const TLS_KEY_FILE: &str = "tls.key";
const MAX_PEER_NAME: usize = 128;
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
    Tls(limina_tls::TlsError),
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
            Self::Tls(err) => write!(f, "TLS setup error: {err}"),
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
        let config_base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .ok_or(ConfigError::MissingHome)?;
        let runtime_base = std::env::var_os("XDG_RUNTIME_DIR")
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
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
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
            let record = PeerRecord::new_with_cert(PeerId(id), stored.name, stored.uid, cert)?;
            let record = match stored.address {
                Some(address) => record.with_address(address)?,
                None => record,
            };
            peers.push(record);
        }
        Ok(Self { path, peers })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self, peer_id: PeerId) -> Option<&PeerRecord> {
        self.peers.iter().find(|peer| peer.peer_id == peer_id)
    }

    pub fn contains(&self, peer_id: PeerId) -> bool {
        self.get(peer_id).is_some()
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

    /// Merge a record after re-reading the pinned store, so a concurrently
    /// running CLI pairing is not overwritten by this process's stale copy.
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
            .find(|peer| peer.peer_id == record.peer_id)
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

    fn lock(&self) -> Result<File, ConfigError> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                ensure_private_dir(parent)?;
            }
        }
        let lock_path = self.path.with_extension("lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(lock_path)?;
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
                })
                .collect(),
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
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let id = id.trim();
    if id.is_empty() {
        return Err(ConfigError::MissingBootId);
    }
    Ok(id.to_owned())
}

fn load_or_create_tls(config_dir: &Path) -> Result<TlsIdentity, ConfigError> {
    let cert_path = config_dir.join(TLS_CERT_FILE);
    let key_path = config_dir.join(TLS_KEY_FILE);
    if cert_path.exists() && key_path.exists() {
        let cert = fs::read(&cert_path)?;
        let key = fs::read(&key_path)?;
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600))?;
        return Ok(TlsIdentity::from_parts(cert, key));
    }
    let tls = TlsIdentity::generate()?;
    write_private(&cert_path, tls.cert_der())?;
    write_private(&key_path, tls.key_der())?;
    Ok(tls)
}

fn ensure_private_dir(path: &Path) -> Result<(), ConfigError> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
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
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    file.write_all(contents)?;
    file.sync_all()?;
    fs::rename(&temp, path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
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
    use std::os::unix::fs::MetadataExt;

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
        assert_eq!(fs::metadata(&path).expect("metadata").mode() & 0o777, 0o600);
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
        assert_eq!(
            fs::metadata(dir.path().join(TLS_KEY_FILE))
                .expect("tls key metadata")
                .mode()
                & 0o777,
            0o600
        );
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
        assert_eq!(fs::metadata(&path).expect("metadata").mode() & 0o777, 0o600);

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
        assert_eq!(
            fs::metadata(permit.path()).expect("metadata").mode() & 0o777,
            0o600
        );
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
    fn paths_point_at_expected_files() {
        let paths = Paths::from_dirs("/config/limina", "/runtime/limina");
        assert_eq!(
            paths.identity_path(),
            Path::new("/config/limina/identity.key")
        );
        assert_eq!(paths.peers_path(), Path::new("/config/limina/peers.toml"));
        assert_eq!(paths.permit_path(), Path::new("/runtime/limina/enabled"));
    }

    #[test]
    fn boot_id_is_available_on_linux() {
        let id = boot_id().expect("boot id");
        assert!(!id.is_empty());
        assert!(!id.chars().any(char::is_whitespace));
    }
}

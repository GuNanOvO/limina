//! Local identity, pinned peers, and the per-boot enable permit.

#![cfg_attr(not(target_os = "windows"), forbid(unsafe_code))]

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
pub const INACTIVE_NETWORK: &str = "__inactive__";
const ENABLED_FILE: &str = "enabled";
const TLS_CERT_FILE: &str = "tls.cert";
const STATE_LOCK_FILE: &str = "state.lock";
/// Current on-disk schema for peers, networks, and local settings.
pub const CONFIG_SCHEMA_VERSION: u32 = 2;
pub const MAX_PEER_NAME: usize = 128;
const MAX_PEER_ADDRESS: usize = 256;

#[derive(Debug)]
pub enum ConfigError {
    Io(io::Error),
    TomlDe {
        path: PathBuf,
        err: Box<toml::de::Error>,
    },
    TomlSer {
        path: PathBuf,
        err: toml::ser::Error,
    },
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
    UnsupportedSchemaVersion {
        path: PathBuf,
        found: Option<String>,
        expected: u32,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::TomlDe { path, err } => {
                write!(f, "invalid TOML in {}: {err}", path.display())
            }
            Self::TomlSer { path, err } => {
                write!(f, "cannot encode TOML for {}: {err}", path.display())
            }
            Self::Random => f.write_str("could not obtain randomness"),
            Self::InvalidHex => f.write_str("invalid hexadecimal data"),
            Self::InvalidKey => f.write_str("identity key must be 32 bytes"),
            Self::InvalidPeerName => f.write_str("peer name must be 1..=128 bytes"),
            Self::MissingHome => {
                f.write_str("no configuration directory is set (XDG_CONFIG_HOME, HOME, APPDATA, or USERPROFILE)")
            }
            Self::MissingRuntime => {
                f.write_str("no runtime directory is set (XDG_RUNTIME_DIR, LOCALAPPDATA, TEMP, or TMP)")
            }
            Self::MissingBootId => f.write_str("boot id is empty"),
            Self::InvalidPermit => f.write_str("invalid enable permit"),
            Self::InvalidCertificate => write!(
                f,
                "invalid pinned certificate or stale TLS key state; run `limina reset` to clear it"
            ),
            Self::InvalidPeerAddress => {
                f.write_str("peer address must be host:port or [IPv6]:port, 1..=256 bytes")
            }
            Self::InvalidNetworkId => f.write_str("network id must be 1..=64 bytes"),
            Self::InvalidNetworkName => f.write_str("network name must be 1..=128 bytes"),
            Self::DuplicateNetwork => f.write_str("duplicate network id"),
            Self::UnknownNetwork => f.write_str("unknown network"),
            Self::NetworkClosed => f.write_str("network is closed"),
            Self::Tls(err) => write!(f, "TLS setup error: {err}"),
            Self::InvalidSettings(reason) => write!(f, "invalid local settings: {reason}"),
            Self::UnsupportedSchemaVersion {
                path,
                found,
                expected,
            } => match found {
                Some(found) => write!(
                    f,
                    "unsupported config schema_version {found} in {}; expected schema_version {expected}; run `limina reset` to clear old configuration",
                    path.display()
                ),
                None => write!(
                    f,
                    "missing config schema_version in {}; expected schema_version {expected}; run `limina reset` to clear old configuration",
                    path.display()
                ),
            },
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::TomlDe { err, .. } => Some(err.as_ref()),
            Self::TomlSer { err, .. } => Some(err),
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

impl From<limina_tls::TlsError> for ConfigError {
    fn from(value: limina_tls::TlsError) -> Self {
        Self::Tls(value)
    }
}

fn schema_value_text(value: &toml::Value) -> String {
    match value {
        toml::Value::String(text) => format!("{text:?}"),
        toml::Value::Integer(value) => value.to_string(),
        toml::Value::Float(value) => value.to_string(),
        toml::Value::Boolean(value) => value.to_string(),
        toml::Value::Datetime(value) => value.to_string(),
        toml::Value::Array(_) => "array".to_owned(),
        toml::Value::Table(_) => "table".to_owned(),
    }
}

pub(crate) fn parse_config_toml<T: serde::de::DeserializeOwned>(
    path: &Path,
    text: &str,
) -> Result<T, ConfigError> {
    #[derive(Deserialize, Default)]
    struct SchemaProbe {
        #[serde(default)]
        schema_version: Option<toml::Value>,
    }
    let probe: SchemaProbe = toml::from_str(text).map_err(|err| ConfigError::TomlDe {
        path: path.to_path_buf(),
        err: Box::new(err),
    })?;
    let current = probe
        .schema_version
        .as_ref()
        .and_then(toml::Value::as_integer)
        == Some(i64::from(CONFIG_SCHEMA_VERSION));
    if !current {
        return Err(ConfigError::UnsupportedSchemaVersion {
            path: path.to_path_buf(),
            found: probe.schema_version.as_ref().map(schema_value_text),
            expected: CONFIG_SCHEMA_VERSION,
        });
    }
    toml::from_str(text).map_err(|err| ConfigError::TomlDe {
        path: path.to_path_buf(),
        err: Box::new(err),
    })
}

pub(crate) fn encode_config_toml<T: Serialize>(
    path: &Path,
    value: &T,
) -> Result<String, ConfigError> {
    toml::to_string_pretty(value).map_err(|err| ConfigError::TomlSer {
        path: path.to_path_buf(),
        err,
    })
}

mod alignment;
mod identity;
mod paths;
mod peers;
mod settings;

pub use alignment::*;
pub use identity::*;
pub use paths::*;
pub use peers::*;
pub use settings::*;

#[cfg(test)]
mod tests {
    use super::*;

    fn test_tls_identity(seed: u8) -> TlsIdentity {
        TlsIdentity::from_ed25519_key([seed; 32]).expect("Ed25519 TLS identity")
    }

    fn test_peer_material(seed: u8) -> (PeerId, Vec<u8>) {
        let identity = test_tls_identity(seed);
        let (peer_id, _) = limina_tls::verify_self_signed_ed25519_cert(identity.cert_der())
            .expect("valid Ed25519 certificate");
        (peer_id, identity.cert_der().to_vec())
    }

    fn test_record(seed: u8, name: &str) -> PeerRecord {
        let (peer_id, cert) = test_peer_material(seed);
        PeerRecord::new_with_cert(peer_id, name, cert).expect("peer record")
    }

    fn test_cert_hex(cert: &[u8]) -> String {
        cert.iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    }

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
        let peer = identity.peer_id();
        let public = identity.public_key();
        let (cert_peer, cert_public) =
            limina_tls::verify_self_signed_ed25519_cert(identity.tls().cert_der())
                .expect("Ed25519 certificate");
        assert_eq!(cert_peer, peer);
        assert_eq!(cert_public, public);
        drop(identity);
        let loaded = Identity::load_or_create(dir.path()).expect("load");
        assert_eq!(loaded.tls().fingerprint(), pin);
        assert_private_mode(&dir.path().join(TLS_CERT_FILE));
        assert!(!dir.path().join("tls.key").exists());
        assert!(!loaded.tls().cert_der().is_empty());
    }

    #[test]
    fn saving_stores_writes_current_schema_version() {
        let dir = tempfile::tempdir().expect("tempdir");

        let peers_path = dir.path().join("peers.toml");
        let mut peers = PeerStore::load(&peers_path).expect("empty peers");
        peers
            .upsert(
                test_record(1, "desktop")
                    .with_network("office")
                    .expect("network"),
            )
            .expect("upsert");
        let text = fs::read_to_string(&peers_path).expect("peers text");
        assert!(
            text.contains(&format!("schema_version = {CONFIG_SCHEMA_VERSION}")),
            "{text}"
        );

        let networks_path = dir.path().join("networks.toml");
        let mut networks = NetworkStore::load(&networks_path).expect("empty networks");
        networks.ensure("office", "Office").expect("ensure network");
        networks
            .set_active(Some("office".to_owned()))
            .expect("save network");
        let text = fs::read_to_string(&networks_path).expect("networks text");
        assert!(
            text.contains(&format!("schema_version = {CONFIG_SCHEMA_VERSION}")),
            "{text}"
        );

        let settings_path = dir.path().join("settings.toml");
        let settings = LocalSettings::default();
        settings.save(&settings_path).expect("save settings");
        let text = fs::read_to_string(&settings_path).expect("settings text");
        assert!(
            text.contains(&format!("schema_version = {CONFIG_SCHEMA_VERSION}")),
            "{text}"
        );
    }

    #[test]
    fn concurrent_peer_and_network_transactions_never_tear_or_corrupt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let peers_path = dir.path().join("peers.toml");
        let networks_path = dir.path().join("networks.toml");
        let network = "office";
        {
            let mut networks = NetworkStore::load(&networks_path).expect("networks");
            networks.ensure(network, "Office").expect("ensure");
            let record = networks.get(network).expect("record").clone();
            networks.upsert(record).expect("save");
        }
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for worker in 0..8u8 {
            let peers_path = peers_path.clone();
            let networks_path = networks_path.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || -> Result<(), ConfigError> {
                barrier.wait();
                for iteration in 0..25u8 {
                    let _lock = lock_config_state(&peers_path)?;
                    let mut peers = PeerStore::load(&peers_path)?;
                    let (peer, cert) = test_peer_material(worker);
                    let record = PeerRecord::new_with_cert(peer, format!("worker-{worker}"), cert)?
                        .with_network(network)?;
                    peers.upsert(record)?;
                    let mut networks = NetworkStore::load(&networks_path)?;
                    let mut network_record = networks.get(network).expect("network").clone();
                    network_record.name = format!("Office-{worker}-{iteration}");
                    networks.upsert(network_record)?;
                }
                Ok(())
            }));
        }
        for handle in handles {
            handle.join().expect("worker join").expect("worker result");
        }
        let peers = PeerStore::load(&peers_path).expect("final peers");
        let networks = NetworkStore::load(&networks_path).expect("final networks");
        assert_eq!(peers.iter_network(network).count(), 8);
        assert!(networks.get(network).is_some());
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
        let first = test_record(1, " laptop ")
            .with_address("192.0.2.2:29381")
            .expect("address")
            .with_network("home")
            .expect("network");
        let second = test_record(2, "desktop")
            .with_network("home")
            .expect("network");
        store.upsert(first.clone()).expect("upsert first");
        store.upsert(second.clone()).expect("upsert second");
        assert!(store.contains_in("home", first.peer_id));
        assert_eq!(store.get_in("home", first.peer_id), Some(&first));
        assert_private_mode(&path);

        let mut loaded = PeerStore::load(&path).expect("load");
        assert_eq!(loaded.iter_network("home").count(), 2);
        assert_eq!(loaded.get_in("home", second.peer_id), Some(&second));
        assert_eq!(
            loaded
                .get_in("home", first.peer_id)
                .map(|peer| peer.cert.as_slice()),
            Some(first.cert.as_slice())
        );
        assert_eq!(
            loaded
                .get_in("home", first.peer_id)
                .and_then(|peer| peer.address.as_deref()),
            Some("192.0.2.2:29381")
        );
        assert!(loaded.remove_in("home", first.peer_id).expect("remove"));
        assert!(!loaded.contains_in("home", first.peer_id));
        assert!(
            !loaded
                .remove_in("home", first.peer_id)
                .expect("remove missing")
        );

        let reloaded = PeerStore::load(&path).expect("reload");
        assert_eq!(reloaded.iter_network("home").count(), 1);
        assert!(reloaded.contains_in("home", second.peer_id));
    }

    #[test]
    fn upsert_reloading_preserves_external_pairs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let mut first = PeerStore::load(&path).expect("first");
        let mut external = PeerStore::load(&path).expect("external");
        let (external_peer, external_cert) = test_peer_material(2);
        external
            .upsert(
                PeerRecord::new_with_cert(external_peer, "external", external_cert)
                    .expect("record")
                    .with_network("home")
                    .expect("network"),
            )
            .expect("external upsert");
        let (local_peer, local_cert) = test_peer_material(1);
        first
            .upsert_reloading(
                PeerRecord::new_with_cert(local_peer, "local", local_cert)
                    .expect("record")
                    .with_network("home")
                    .expect("network"),
            )
            .expect("reloading upsert");
        assert!(first.contains_in("home", local_peer));
        assert!(first.contains_in("home", external_peer));
    }

    #[test]
    fn peer_name_is_validated() {
        let (peer, cert) = test_peer_material(1);
        assert_eq!(
            PeerRecord::new_with_cert(peer, "   ", cert.clone()).err(),
            Some(ConfigError::InvalidPeerName)
        );
        assert_eq!(
            PeerRecord::new_with_cert(peer, "x".repeat(129), cert).err(),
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
    fn snapshot_merge_refreshes_metadata_but_preserves_connected_address() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let mut store = PeerStore::load(&path).expect("load");
        let (peer, cert) = test_peer_material(0x71);
        let original = PeerRecord::new_with_cert(peer, "old", cert.clone())
            .expect("record")
            .with_address("198.51.100.10:29381")
            .expect("old address")
            .with_session_port(29381)
            .with_network("home")
            .expect("network");
        store.upsert(original).expect("upsert");
        let refreshed = PeerRecord::new_with_cert(peer, "new", cert)
            .expect("record")
            .with_address("198.51.100.20:29382")
            .expect("new address")
            .with_session_port(29382)
            .with_network("home")
            .expect("network");
        assert!(
            store
                .merge_snapshot_peer(refreshed.clone(), true)
                .expect("merge connected")
        );
        let kept = store.get_in("home", peer).expect("kept record");
        assert_eq!(kept.name, "new");
        assert_eq!(kept.session_port, 29381);
        assert_eq!(kept.address.as_deref(), Some("198.51.100.10:29381"));

        assert!(
            store
                .merge_snapshot_peer(refreshed.clone(), false)
                .expect("merge offline")
        );
        let updated = store.get_in("home", peer).expect("updated record");
        assert_eq!(updated.address.as_deref(), Some("198.51.100.20:29382"));
        assert!(
            !store
                .merge_snapshot_peer(refreshed, false)
                .expect("no-op merge")
        );
    }

    #[test]
    fn upsert_and_load_share_preferred_address_normalization() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let (peer, cert) = test_peer_material(0x72);
        let mut store = PeerStore::load(&path).expect("load");
        let mut first = PeerRecord::new_with_cert(peer, "peer", cert.clone())
            .expect("record")
            .with_address("192.0.2.99:29381")
            .expect("legacy address")
            .with_network("home")
            .expect("network");
        first.candidate_addresses = vec![
            PeerEndpoint::new("198.51.100.20:29381", EndpointSource::Learned, 20, Some(20))
                .expect("candidate 20"),
            PeerEndpoint::new("198.51.100.10:29381", EndpointSource::Learned, 30, Some(10))
                .expect("candidate 10"),
        ];
        store.upsert(first).expect("first upsert");
        let stored = store.get_in("home", peer).expect("stored").clone();
        assert_eq!(stored.address.as_deref(), Some("198.51.100.10:29381"));
        assert_eq!(
            stored
                .candidate_addresses
                .first()
                .map(|c| c.address.as_str()),
            Some("198.51.100.10:29381")
        );
        let loaded = PeerStore::load(&path).expect("load");
        assert_eq!(loaded.get_in("home", peer), Some(&stored));

        let mut second = PeerRecord::new_with_cert(peer, "peer", cert)
            .expect("record")
            .with_address("192.0.2.98:29381")
            .expect("legacy address")
            .with_network("home")
            .expect("network");
        second.candidate_addresses = vec![
            PeerEndpoint::new("198.51.100.5:29381", EndpointSource::Learned, 40, Some(1))
                .expect("candidate 5"),
        ];
        store.upsert(second).expect("second upsert");
        let merged = store.get_in("home", peer).expect("merged").clone();
        assert_eq!(merged.address.as_deref(), Some("198.51.100.5:29381"));
        assert_eq!(
            merged
                .candidate_addresses
                .first()
                .map(|c| c.address.as_str()),
            Some("198.51.100.5:29381")
        );
        let reloaded = PeerStore::load(&path).expect("reload");
        assert_eq!(reloaded.get_in("home", peer), Some(&merged));

        let pinned = PeerRecord::new_with_cert(
            peer,
            "peer",
            store.get_in("home", peer).expect("record").cert.clone(),
        )
        .expect("record")
        .with_address("192.0.2.97:29381")
        .expect("legacy address")
        .with_pinned_address("203.0.113.5:29381")
        .expect("pin")
        .with_network("home")
        .expect("network");
        store.upsert(pinned).expect("pinned upsert");
        let after_pin = store.get_in("home", peer).expect("pinned record").clone();
        assert_eq!(
            after_pin.pinned_address.as_deref(),
            Some("203.0.113.5:29381")
        );
        assert_eq!(after_pin.address.as_deref(), Some("203.0.113.5:29381"));
        let reloaded_pin = PeerStore::load(&path).expect("reload pinned");
        assert_eq!(reloaded_pin.get_in("home", peer), Some(&after_pin));
    }

    #[test]
    fn insert_if_absent_strips_incoming_pins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let (peer, cert) = test_peer_material(0x73);
        let mut store = PeerStore::load(&path).expect("load");
        let mut gossip = PeerRecord::new_with_cert(peer, "gossip", cert)
            .expect("record")
            .with_address("198.51.100.10:29381")
            .expect("address")
            .with_network("home")
            .expect("network");
        gossip.pinned_address = Some("203.0.113.9:29381".to_owned());
        gossip.candidate_addresses = vec![
            PeerEndpoint::new("203.0.113.9:29381", EndpointSource::Pinned, 10, Some(5))
                .expect("pinned candidate"),
            PeerEndpoint::new("198.51.100.10:29381", EndpointSource::Learned, 5, Some(20))
                .expect("learned candidate"),
        ];
        assert!(store.insert_if_absent(gossip).expect("insert gossip"));
        let stored = store.get_in("home", peer).expect("stored").clone();
        assert_eq!(stored.pinned_address, None);
        assert!(
            stored
                .candidate_addresses
                .iter()
                .all(|candidate| candidate.source != EndpointSource::Pinned)
        );
        let loaded = PeerStore::load(&path).expect("load");
        assert_eq!(loaded.get_in("home", peer), Some(&stored));
        assert_eq!(
            loaded
                .get_in("home", peer)
                .and_then(|record| record.pinned_address.as_deref()),
            None
        );
    }

    #[test]
    fn gossip_cannot_replace_an_existing_pin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let mut store = PeerStore::load(&path).expect("load");
        let (peer, cert) = test_peer_material(9);
        let explicit = PeerRecord::new_with_cert(peer, "trusted", cert.clone())
            .expect("record")
            .with_pinned_address("203.0.113.10:29381")
            .expect("pin")
            .with_network("one")
            .expect("network");
        store.upsert(explicit).expect("explicit");
        let before = fs::read(&path).expect("read store before gossip");
        let gossip = PeerRecord::new_with_cert(peer, "evil", cert)
            .expect("record")
            .with_address("198.51.100.20:29381")
            .expect("address")
            .with_pinned_address("203.0.113.66:29381")
            .expect("gossip pin")
            .with_network("one")
            .expect("network");
        assert!(!store.insert_if_absent(gossip).expect("gossip"));
        let record = store.get_in("one", peer).expect("record");
        assert_eq!(record.name, "trusted");
        assert_eq!(record.pinned_address.as_deref(), Some("203.0.113.10:29381"));
        assert_eq!(record.address.as_deref(), Some("203.0.113.10:29381"));
        assert_eq!(
            fs::read(&path).expect("read store after gossip"),
            before,
            "insert_if_absent must not rewrite an existing pin"
        );
    }

    #[test]
    fn same_peer_can_join_two_networks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let mut store = PeerStore::load(&path).expect("load");
        let (peer, cert) = test_peer_material(7);
        store
            .upsert(
                PeerRecord::new_with_cert(peer, "same", cert.clone())
                    .expect("record")
                    .with_network("one")
                    .expect("network"),
            )
            .expect("first");
        store
            .upsert(
                PeerRecord::new_with_cert(peer, "same", cert)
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
    fn max_tombstone_epoch_round_trips_and_allows_activation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("networks.toml");
        let mut store = NetworkStore::load(&path).expect("load");
        store.ensure("closed", "Closed").expect("network");
        store
            .mark_closed("closed", u64::MAX)
            .expect("authoritative tombstone must persist");
        store.ensure("open", "Open").expect("open network");
        store
            .set_active(Some("open".to_owned()))
            .expect("activation must survive a max-epoch tombstone");
        assert_eq!(store.active(), Some("open"));
        drop(store);
        let reloaded = NetworkStore::load(&path).expect("reload");
        assert_eq!(reloaded.active(), Some("open"));
        assert_eq!(
            reloaded
                .get("closed")
                .map(|network| network.membership_epoch),
            Some(u64::MAX)
        );
    }

    #[test]
    fn placeholder_looking_peer_names_are_preserved() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let (first_peer, first_cert) = test_peer_material(0x10);
        let (second_peer, second_cert) = test_peer_material(0x11);
        std::fs::write(
            &path,
            format!(
                "schema_version = 2\n[[peers]]\npeer_id = \"{}\"\nname = \"node\"\ncert = \"{}\"\nnetwork_id = \"office\"\n\
                 [[peers]]\npeer_id = \"{}\"\nname = \"limina\"\ncert = \"{}\"\nnetwork_id = \"office\"\n",
                test_cert_hex(&first_peer.0),
                test_cert_hex(&first_cert),
                test_cert_hex(&second_peer.0),
                test_cert_hex(&second_cert),
            ),
        )
        .expect("write peers");
        let store = PeerStore::load(&path).expect("load peers");
        assert_eq!(store.iter().count(), 2);
        let names: Vec<&str> = store.iter().map(|peer| peer.name.as_str()).collect();
        assert_eq!(names, ["node", "limina"]);
    }

    #[test]
    fn peer_store_rejects_empty_or_missing_network_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let mut store = PeerStore::load(&path).expect("empty store");
        assert_eq!(
            test_record(1, "peer").with_network("").err(),
            Some(ConfigError::InvalidNetworkId)
        );
        let err = store
            .upsert(test_record(1, "peer"))
            .expect_err("empty network id must fail");
        assert_eq!(err, ConfigError::InvalidNetworkId);

        let (peer, cert) = test_peer_material(0x12);
        std::fs::write(
            &path,
            format!(
                "schema_version = 2\n[[peers]]\npeer_id = \"{}\"\nname = \"peer\"\ncert = \"{}\"\n",
                test_cert_hex(&peer.0),
                test_cert_hex(&cert),
            ),
        )
        .expect("write peer without network");
        let err = PeerStore::load(&path)
            .map(|_| ())
            .expect_err("missing network id must fail");
        assert!(err.to_string().contains("network_id"), "{err}");
    }

    #[test]
    fn legacy_peer_records_load_without_endpoint_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let (peer, cert) = test_peer_material(0x80);
        fs::write(
            &path,
            format!(
                "schema_version = 2\n[[peers]]\npeer_id = \"{}\"\nname = \"legacy\"\ncert = \"{}\"\naddress = \"198.51.100.10:29381\"\nnetwork_id = \"home\"\n",
                test_cert_hex(&peer.0),
                test_cert_hex(&cert),
            ),
        )
        .expect("write legacy peers");
        let store = PeerStore::load(&path).expect("load legacy peers");
        let record = store.get_in("home", peer).expect("legacy record");
        assert_eq!(record.address.as_deref(), Some("198.51.100.10:29381"));
        assert_eq!(record.pinned_address, None);
        assert!(record.candidate_addresses.is_empty());

        store.persist().expect("persist migrated peers");
        let text = fs::read_to_string(&path).expect("read persisted peers");
        assert!(!text.contains("pinned_address"), "{text}");
        assert!(!text.contains("candidate_addresses"), "{text}");
    }

    #[test]
    fn pinned_address_survives_snapshot_merge_upsert_and_upsert_reloading() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let (peer, cert) = test_peer_material(0x81);
        let pin = "198.51.100.10:29381";
        let mut store = PeerStore::load(&path).expect("load");
        store
            .upsert(
                PeerRecord::new_with_cert(peer, "peer", cert.clone())
                    .expect("record")
                    .with_address("198.51.100.9:29381")
                    .expect("address")
                    .with_network("home")
                    .expect("network"),
            )
            .expect("upsert base");
        assert!(
            store
                .set_pinned_address("home", peer, Some(pin))
                .expect("pin")
        );
        let pinned = store.get_in("home", peer).expect("pinned record");
        assert_eq!(pinned.pinned_address.as_deref(), Some(pin));
        assert_eq!(pinned.address.as_deref(), Some(pin));
        assert_eq!(
            pinned.candidate_addresses.first().map(|item| item.source),
            Some(EndpointSource::Pinned)
        );

        let mut snapshot = PeerRecord::new_with_cert(peer, "renamed", cert.clone())
            .expect("snapshot record")
            .with_address("198.51.100.20:29382")
            .expect("address")
            .with_network("home")
            .expect("network");
        snapshot.pinned_address = Some("203.0.113.66:29381".to_owned());
        snapshot.candidate_addresses = vec![
            PeerEndpoint::new(
                "198.51.100.20:29382",
                EndpointSource::Learned,
                200,
                Some(12),
            )
            .expect("snapshot candidate"),
        ];
        assert!(
            store
                .merge_snapshot_peer(snapshot, false)
                .expect("merge snapshot")
        );
        let merged = store.get_in("home", peer).expect("merged record");
        assert_eq!(merged.name, "renamed");
        assert_eq!(merged.pinned_address.as_deref(), Some(pin));
        assert_eq!(merged.address.as_deref(), Some(pin));
        assert_eq!(
            merged
                .candidate_addresses
                .first()
                .map(|item| item.address.as_str()),
            Some(pin)
        );
        assert!(
            merged
                .candidate_addresses
                .iter()
                .any(|item| item.address == "198.51.100.20:29382")
        );

        let mut upsert = PeerRecord::new_with_cert(peer, "renamed", cert.clone())
            .expect("upsert record")
            .with_address("198.51.100.30:29383")
            .expect("address")
            .with_network("home")
            .expect("network");
        upsert.candidate_addresses = vec![
            PeerEndpoint::new(
                "198.51.100.30:29383",
                EndpointSource::Discovered,
                300,
                Some(40),
            )
            .expect("upsert candidate"),
        ];
        store.upsert(upsert).expect("upsert");
        let after_upsert = store.get_in("home", peer).expect("upserted");
        assert_eq!(after_upsert.pinned_address.as_deref(), Some(pin));
        assert_eq!(after_upsert.address.as_deref(), Some(pin));
        assert_eq!(
            after_upsert
                .candidate_addresses
                .first()
                .map(|item| item.address.as_str()),
            Some(pin)
        );
        assert!(
            after_upsert
                .candidate_addresses
                .iter()
                .any(|item| item.address == "198.51.100.30:29383")
        );

        let mut reloading = PeerStore::load(&path).expect("reloading store");
        let mut incoming = PeerRecord::new_with_cert(peer, "renamed", cert)
            .expect("incoming record")
            .with_address("198.51.100.40:29384")
            .expect("address")
            .with_network("home")
            .expect("network");
        incoming.candidate_addresses = vec![
            PeerEndpoint::new(
                "198.51.100.40:29384",
                EndpointSource::Learned,
                400,
                Some(15),
            )
            .expect("reloading candidate"),
        ];
        reloading
            .upsert_reloading(incoming)
            .expect("reloading upsert");
        let after_reload = reloading
            .get_in("home", peer)
            .expect("remaining pinned record");
        assert_eq!(after_reload.pinned_address.as_deref(), Some(pin));
        assert_eq!(after_reload.address.as_deref(), Some(pin));
        assert!(
            after_reload
                .candidate_addresses
                .iter()
                .any(|item| item.address == "198.51.100.40:29384")
        );

        let persisted = PeerStore::load(&path).expect("persisted store");
        let record = persisted.get_in("home", peer).expect("persisted record");
        assert_eq!(record.pinned_address.as_deref(), Some(pin));
        assert_eq!(record.address.as_deref(), Some(pin));
    }

    #[test]
    fn set_and_clear_pin_syncs_preferred_address_and_persists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let (peer, cert) = test_peer_material(0x82);
        let mut store = PeerStore::load(&path).expect("load");
        store
            .upsert(
                PeerRecord::new_with_cert(peer, "peer", cert)
                    .expect("record")
                    .with_network("home")
                    .expect("network"),
            )
            .expect("upsert");
        store
            .record_connected_endpoint("home", peer, "198.51.100.40:29381", 100)
            .expect("connected endpoint");
        store
            .record_endpoint(
                "home",
                peer,
                PeerEndpoint::new("198.51.100.50:29381", EndpointSource::Learned, 200, Some(8))
                    .expect("fast candidate"),
            )
            .expect("record fast");
        store
            .record_endpoint(
                "home",
                peer,
                PeerEndpoint::new("198.51.100.60:29381", EndpointSource::Discovered, 300, None)
                    .expect("discovered candidate"),
            )
            .expect("record discovered");
        let before_pin = store.get_in("home", peer).expect("before pin");
        assert_eq!(before_pin.address.as_deref(), Some("198.51.100.50:29381"));
        assert_eq!(before_pin.candidate_addresses.len(), 3);

        let built = test_record(0x86, "built")
            .with_pinned_address(" 203.0.113.7:29381 ")
            .expect("builder pin");
        assert_eq!(built.pinned_address.as_deref(), Some("203.0.113.7:29381"));
        assert_eq!(built.address.as_deref(), Some("203.0.113.7:29381"));
        assert_eq!(
            built
                .candidate_addresses
                .first()
                .map(|item| (item.address.as_str(), item.source)),
            Some(("203.0.113.7:29381", EndpointSource::Pinned))
        );

        assert!(
            store
                .set_pinned_address("home", peer, Some("  198.51.100.70:29381  "))
                .expect("set pin")
        );
        let pinned = store.get_in("home", peer).expect("pinned record");
        assert_eq!(
            pinned.pinned_address.as_deref(),
            Some("198.51.100.70:29381")
        );
        assert_eq!(pinned.address.as_deref(), Some("198.51.100.70:29381"));
        assert_eq!(
            pinned
                .candidate_addresses
                .first()
                .map(|item| { (item.address.as_str(), item.source) }),
            Some(("198.51.100.70:29381", EndpointSource::Pinned))
        );
        let text = fs::read_to_string(&path).expect("persisted text");
        assert!(
            text.contains("pinned_address = \"198.51.100.70:29381\""),
            "{text}"
        );
        assert!(text.contains("candidate_addresses"), "{text}");
        assert!(text.contains("source = \"pinned\""), "{text}");

        let reloaded = PeerStore::load(&path).expect("reload pinned");
        let reloaded_record = reloaded.get_in("home", peer).expect("reloaded record");
        assert_eq!(
            reloaded_record.pinned_address.as_deref(),
            Some("198.51.100.70:29381")
        );
        assert_eq!(
            reloaded_record.address.as_deref(),
            Some("198.51.100.70:29381")
        );

        assert!(
            store
                .set_pinned_address("home", peer, Some("198.51.100.80:29381"))
                .expect("change pin")
        );
        let changed = store.get_in("home", peer).expect("changed pin");
        assert_eq!(
            changed.pinned_address.as_deref(),
            Some("198.51.100.80:29381")
        );
        assert_eq!(changed.address.as_deref(), Some("198.51.100.80:29381"));
        assert_eq!(
            changed
                .candidate_addresses
                .first()
                .map(|item| item.address.as_str()),
            Some("198.51.100.80:29381")
        );
        assert_eq!(
            changed
                .candidate_addresses
                .iter()
                .find(|item| item.address == "198.51.100.70:29381")
                .map(|item| item.source),
            Some(EndpointSource::Learned)
        );

        assert!(
            store
                .set_pinned_address("home", peer, None)
                .expect("clear pin")
        );
        let cleared = store.get_in("home", peer).expect("cleared pin");
        assert_eq!(cleared.pinned_address, None);
        assert!(
            cleared
                .candidate_addresses
                .iter()
                .all(|item| item.source != EndpointSource::Pinned)
        );
        assert_eq!(
            cleared.address,
            cleared
                .candidate_addresses
                .first()
                .map(|item| item.address.clone())
        );
        let reloaded = PeerStore::load(&path).expect("reload cleared");
        let reloaded_record = reloaded.get_in("home", peer).expect("cleared record");
        assert_eq!(reloaded_record.pinned_address, None);
        assert_eq!(reloaded_record.address, cleared.address);
    }

    #[test]
    fn record_endpoint_dedups_sorts_bounds_and_preserves_pin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let (peer, cert) = test_peer_material(0x83);
        let mut store = PeerStore::load(&path).expect("load");
        store
            .upsert(
                PeerRecord::new_with_cert(peer, "peer", cert)
                    .expect("record")
                    .with_network("home")
                    .expect("network"),
            )
            .expect("upsert");
        let pin = "203.0.113.5:29381";
        store
            .set_pinned_address("home", peer, Some(pin))
            .expect("pin");
        for index in 1..=10u8 {
            let address = format!("198.51.100.{index}:29381");
            let rtt = Some(u32::from(11 - index) * 10);
            store
                .record_endpoint(
                    "home",
                    peer,
                    PeerEndpoint::new(
                        &address,
                        EndpointSource::Learned,
                        u64::from(index) * 10,
                        rtt,
                    )
                    .expect("candidate"),
                )
                .expect("record candidate");
        }
        store
            .record_endpoint(
                "home",
                peer,
                PeerEndpoint::new("198.51.100.1:29381", EndpointSource::Learned, 999, Some(1))
                    .expect("duplicate candidate"),
            )
            .expect("record duplicate");
        let record = store.get_in("home", peer).expect("record");
        assert_eq!(record.pinned_address.as_deref(), Some(pin));
        assert_eq!(record.address.as_deref(), Some(pin));
        assert_eq!(record.candidate_addresses.len(), MAX_PEER_CANDIDATES);
        assert_eq!(
            record
                .candidate_addresses
                .first()
                .map(|item| { (item.address.as_str(), item.source) }),
            Some((pin, EndpointSource::Pinned))
        );
        assert_eq!(
            record
                .candidate_addresses
                .get(1)
                .map(|item| { (item.address.as_str(), item.last_rtt_ms) }),
            Some(("198.51.100.1:29381", Some(1)))
        );
        assert_eq!(
            record
                .candidate_addresses
                .iter()
                .filter(|item| item.address == "198.51.100.1:29381")
                .count(),
            1
        );
        assert!(
            !record
                .candidate_addresses
                .iter()
                .any(|item| item.address == "198.51.100.2:29381")
        );
        let persisted = PeerStore::load(&path).expect("persisted store");
        let persisted_record = persisted.get_in("home", peer).expect("persisted record");
        assert_eq!(
            persisted_record.candidate_addresses,
            record.candidate_addresses
        );
    }

    #[test]
    fn peer_store_dial_targets_order_pin_candidates_and_legacy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let (peer, cert) = test_peer_material(0x87);
        let (other, other_cert) = test_peer_material(0x88);
        let mut store = PeerStore::load(&path).expect("load");
        store
            .upsert(
                PeerRecord::new_with_cert(peer, "peer", cert)
                    .expect("record")
                    .with_address("198.51.100.10:29381")
                    .expect("address")
                    .with_network("home")
                    .expect("network"),
            )
            .expect("upsert");
        store
            .set_pinned_address("home", peer, Some("203.0.113.10:29381"))
            .expect("pin");
        store
            .record_endpoint(
                "home",
                peer,
                PeerEndpoint::new(
                    "198.51.100.20:29381",
                    EndpointSource::Learned,
                    100,
                    Some(20),
                )
                .expect("learned"),
            )
            .expect("record learned");
        store
            .record_endpoint(
                "home",
                peer,
                PeerEndpoint::new("198.51.100.30:29381", EndpointSource::Discovered, 200, None)
                    .expect("discovered"),
            )
            .expect("record discovered");
        store
            .upsert(
                PeerRecord::new_with_cert(other, "other", other_cert.clone())
                    .expect("record")
                    .with_address("198.51.100.40:29381")
                    .expect("address")
                    .with_network("home")
                    .expect("network"),
            )
            .expect("upsert other");
        store
            .upsert(
                PeerRecord::new_with_cert(other, "other", other_cert)
                    .expect("record")
                    .with_network("other")
                    .expect("network"),
            )
            .expect("upsert other network");

        let targets = store.dial_targets_network("home");
        assert_eq!(targets.len(), 2);
        let peer_target = targets
            .iter()
            .find(|target| target.peer_id == peer)
            .expect("peer target");
        assert!(peer_target.pinned);
        assert_eq!(
            peer_target.addresses,
            vec![
                "203.0.113.10:29381".to_owned(),
                "198.51.100.20:29381".to_owned(),
                "198.51.100.30:29381".to_owned(),
            ]
        );
        let other_target = targets
            .iter()
            .find(|target| target.peer_id == other)
            .expect("other target");
        assert!(!other_target.pinned);
        assert_eq!(
            other_target.addresses,
            vec!["198.51.100.40:29381".to_owned()]
        );
        assert_eq!(
            store
                .targets_network("home")
                .filter(|record| record.peer_id == other)
                .count(),
            1
        );
    }

    #[test]
    fn invalid_peer_addresses_are_rejected() {
        for valid in [
            "192.0.2.10:29381",
            "[2001:db8::1]:29381",
            "desk.local:1",
            "desk_host:65535",
        ] {
            assert_eq!(
                normalize_peer_address(&format!(" {valid} ")).expect("valid address"),
                valid
            );
        }
        for invalid in [
            "desk",
            "desk:",
            ":29381",
            "desk:0",
            "desk:65536",
            "desk:99999",
            "2001:db8::1:29381",
            "[2001:db8::1]",
            "[]:1",
            "desk:1:2",
            "bad address:1",
        ] {
            assert_eq!(
                normalize_peer_address(invalid),
                Err(ConfigError::InvalidPeerAddress),
                "address must be rejected: {invalid:?}"
            );
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let (peer, cert) = test_peer_material(0x84);
        assert_eq!(
            PeerRecord::new_with_cert(peer, "peer", cert.clone())
                .expect("record")
                .with_address("bad\naddress")
                .err(),
            Some(ConfigError::InvalidPeerAddress)
        );
        assert_eq!(
            PeerRecord::new_with_cert(peer, "peer", cert.clone())
                .expect("record")
                .with_address("x".repeat(MAX_PEER_ADDRESS + 1))
                .err(),
            Some(ConfigError::InvalidPeerAddress)
        );
        assert_eq!(
            PeerRecord::new_with_cert(peer, "peer", cert.clone())
                .expect("record")
                .with_pinned_address("bad\taddress")
                .err(),
            Some(ConfigError::InvalidPeerAddress)
        );
        assert_eq!(
            PeerEndpoint::new("bad\raddress", EndpointSource::Learned, 1, Some(1)).err(),
            Some(ConfigError::InvalidPeerAddress)
        );

        let mut store = PeerStore::load(&path).expect("load");
        store
            .upsert(
                PeerRecord::new_with_cert(peer, "peer", cert.clone())
                    .expect("record")
                    .with_address("198.51.100.10:29381")
                    .expect("address")
                    .with_network("home")
                    .expect("network"),
            )
            .expect("upsert");
        let before = fs::read(&path).expect("read before invalid");
        assert_eq!(
            store
                .set_pinned_address("home", peer, Some("bad\u{7}address"))
                .expect_err("control char pin"),
            ConfigError::InvalidPeerAddress
        );
        assert_eq!(
            store
                .set_pinned_address("home", peer, Some(""))
                .expect_err("empty pin"),
            ConfigError::InvalidPeerAddress
        );
        assert_eq!(
            store
                .record_connected_endpoint("home", peer, "bad\naddress", 10)
                .expect_err("control char endpoint"),
            ConfigError::InvalidPeerAddress
        );
        let unchanged = store.get_in("home", peer).expect("unchanged");
        assert_eq!(unchanged.pinned_address, None);
        assert!(unchanged.candidate_addresses.is_empty());
        assert_eq!(unchanged.address.as_deref(), Some("198.51.100.10:29381"));
        assert_eq!(fs::read(&path).expect("read after invalid"), before);

        fs::write(
            &path,
            format!(
                "schema_version = 2\n[[peers]]\npeer_id = \"{}\"\nname = \"peer\"\ncert = \"{}\"\nnetwork_id = \"home\"\npinned_address = \"bad\\u0007address\"\n",
                test_cert_hex(&peer.0),
                test_cert_hex(&cert),
            ),
        )
        .expect("write invalid pin");
        assert_eq!(
            PeerStore::load(&path).err(),
            Some(ConfigError::InvalidPeerAddress)
        );
    }

    #[test]
    fn endpoint_mutations_reload_concurrent_store_changes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let (peer_a, cert_a) = test_peer_material(0x91);
        let (peer_b, cert_b) = test_peer_material(0x92);
        let mut store_a = PeerStore::load(&path).expect("a load");
        store_a
            .upsert(
                PeerRecord::new_with_cert(peer_a, "a", cert_a.clone())
                    .expect("a record")
                    .with_address("192.0.2.10:29381")
                    .expect("a address")
                    .with_network("home")
                    .expect("a network"),
            )
            .expect("a seed");
        let mut store_b = PeerStore::load(&path).expect("b load");
        store_b
            .upsert(
                PeerRecord::new_with_cert(peer_b, "b", cert_b)
                    .expect("b record")
                    .with_address("192.0.2.20:29381")
                    .expect("b address")
                    .with_network("home")
                    .expect("b network"),
            )
            .expect("b seed");
        store_b
            .set_pinned_address("home", peer_b, Some("203.0.113.20:29381"))
            .expect("b pin");

        store_a
            .set_pinned_address("home", peer_a, Some("203.0.113.10:29381"))
            .expect("a pin");
        let reloaded = PeerStore::load(&path).expect("reload after a pin");
        let record_a = reloaded.get_in("home", peer_a).expect("a record");
        assert_eq!(
            record_a.pinned_address.as_deref(),
            Some("203.0.113.10:29381")
        );
        let record_b = reloaded.get_in("home", peer_b).expect("b record");
        assert_eq!(
            record_b.pinned_address.as_deref(),
            Some("203.0.113.20:29381")
        );

        store_b
            .upsert(
                PeerRecord::new_with_cert(peer_a, "a renamed", cert_a)
                    .expect("changed a record")
                    .with_address("192.0.2.11:29381")
                    .expect("changed a address")
                    .with_network("home")
                    .expect("changed a network"),
            )
            .expect("b update a");
        store_a
            .record_endpoint(
                "home",
                peer_a,
                PeerEndpoint::new("198.51.100.90:29381", EndpointSource::Learned, 500, Some(7))
                    .expect("endpoint"),
            )
            .expect("a record endpoint");
        let reloaded = PeerStore::load(&path).expect("reload after a endpoint");
        let record_a = reloaded.get_in("home", peer_a).expect("a final record");
        assert_eq!(record_a.name, "a renamed");
        assert_eq!(
            record_a.pinned_address.as_deref(),
            Some("203.0.113.10:29381")
        );
        assert_eq!(record_a.address.as_deref(), Some("203.0.113.10:29381"));
        assert!(
            record_a
                .candidate_addresses
                .iter()
                .any(|candidate| candidate.address == "198.51.100.90:29381")
        );
        assert!(reloaded.contains_in("home", peer_b));
        assert_eq!(
            reloaded
                .get_in("home", peer_b)
                .and_then(|record| record.pinned_address.as_deref()),
            Some("203.0.113.20:29381")
        );
    }

    #[test]
    fn endpoint_rtt_merge_respects_timestamp_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let (peer, cert) = test_peer_material(0x93);
        let mut store = PeerStore::load(&path).expect("load");
        store
            .upsert(
                PeerRecord::new_with_cert(peer, "peer", cert)
                    .expect("record")
                    .with_network("home")
                    .expect("network"),
            )
            .expect("seed");
        let address = "198.51.100.10:29381";
        store
            .record_endpoint(
                "home",
                peer,
                PeerEndpoint::new(address, EndpointSource::Learned, 200, Some(20))
                    .expect("newer endpoint"),
            )
            .expect("record newer");
        store
            .record_endpoint(
                "home",
                peer,
                PeerEndpoint::new(address, EndpointSource::Learned, 100, Some(5))
                    .expect("older endpoint"),
            )
            .expect("record older");
        let record = store.get_in("home", peer).expect("record after older");
        let candidate = record
            .candidate_addresses
            .iter()
            .find(|candidate| candidate.address == address)
            .expect("candidate");
        assert_eq!(candidate.last_seen_ms, 200);
        assert_eq!(candidate.last_rtt_ms, Some(20));

        store
            .record_endpoint(
                "home",
                peer,
                PeerEndpoint::new(address, EndpointSource::Learned, 200, Some(12))
                    .expect("same timestamp endpoint"),
            )
            .expect("record same timestamp");
        let record = store.get_in("home", peer).expect("record after same");
        let candidate = record
            .candidate_addresses
            .iter()
            .find(|candidate| candidate.address == address)
            .expect("candidate");
        assert_eq!(candidate.last_rtt_ms, Some(12));

        store
            .record_endpoint(
                "home",
                peer,
                PeerEndpoint::new(address, EndpointSource::Learned, 300, Some(30))
                    .expect("latest endpoint"),
            )
            .expect("record latest");
        let record = store.get_in("home", peer).expect("record after latest");
        let candidate = record
            .candidate_addresses
            .iter()
            .find(|candidate| candidate.address == address)
            .expect("candidate");
        assert_eq!(candidate.last_seen_ms, 300);
        assert_eq!(candidate.last_rtt_ms, Some(30));
    }

    #[test]
    fn endpoint_mutations_roll_back_when_persist_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let (peer, cert) = test_peer_material(0x85);
        let mut store = PeerStore::load(&path).expect("load");
        store
            .upsert(
                PeerRecord::new_with_cert(peer, "peer", cert)
                    .expect("record")
                    .with_address("198.51.100.10:29381")
                    .expect("address")
                    .with_network("home")
                    .expect("network"),
            )
            .expect("upsert");
        let before = store.get_in("home", peer).expect("before").clone();
        fs::remove_file(&path).expect("remove peers file");
        fs::create_dir(&path).expect("replace with directory");

        assert!(matches!(
            store.set_pinned_address("home", peer, Some("203.0.113.5:29381")),
            Err(ConfigError::Io(_))
        ));
        assert_eq!(store.get_in("home", peer), Some(&before));

        let endpoint =
            PeerEndpoint::new("198.51.100.20:29381", EndpointSource::Learned, 10, Some(5))
                .expect("endpoint");
        assert!(matches!(
            store.record_endpoint("home", peer, endpoint),
            Err(ConfigError::Io(_))
        ));
        assert_eq!(store.get_in("home", peer), Some(&before));
        fs::remove_dir(&path).expect("remove blocker directory");
    }

    #[test]
    fn local_settings_clipboard_defaults_and_validation() {
        let defaults = LocalSettings::default();
        assert_eq!(defaults.clipboard_mode, limina_proto::ClipboardMode::All);
        assert_eq!(defaults.clipboard_auto_file_mib, 128);
        assert_eq!(defaults.clipboard_max_file_mib, 2048);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        let settings = LocalSettings {
            clipboard_mode: limina_proto::ClipboardMode::TextAndImage,
            clipboard_auto_file_mib: 0,
            ..LocalSettings::default()
        };
        settings.save(&path).expect("save");
        let loaded = LocalSettings::load(&path).expect("load");
        assert_eq!(
            loaded.clipboard_mode,
            limina_proto::ClipboardMode::TextAndImage
        );
        assert_eq!(loaded.clipboard_auto_file_mib, 0);
        for (auto, max) in [(513, 2048), (128, 15), (128, 16_385), (129, 128)] {
            let invalid = LocalSettings {
                clipboard_auto_file_mib: auto,
                clipboard_max_file_mib: max,
                ..LocalSettings::default()
            };
            assert!(
                matches!(invalid.validate(), Err(ConfigError::InvalidSettings(_))),
                "auto={auto} max={max}"
            );
        }
        let valid = LocalSettings {
            clipboard_auto_file_mib: 512,
            clipboard_max_file_mib: 512,
            ..LocalSettings::default()
        };
        valid.validate().expect("valid boundary");
    }

    #[test]
    fn local_settings_remote_unlock_defaults_off() {
        let defaults = LocalSettings::default();
        assert!(!defaults.remote_unlock);
        assert!(!defaults.allow_admin_windows);
        assert!(!defaults.remote_sas);
        assert!(defaults.emergency_shortcut.is_empty());
        assert!(!defaults.emergency_single_key);
        assert_eq!(defaults.emergency_hold_ms, 1200);
        assert_eq!(defaults.emergency_double_tap_ms, 350);
        assert!(!defaults.emergency_allow_inactive);
        assert!(defaults.watchdog_enabled);
        assert_eq!(defaults.watchdog_timeout_ms, 2000);
        assert_eq!(defaults.watchdog_threshold, 6);
        assert_eq!(defaults.conflict_cooldown_ms, 1500);
        assert!(!defaults.conflict_pointer_preempts);
        assert_eq!(defaults.conflict_mode, ConflictMode::LocalExclusive);
        assert_eq!(defaults.corner_deadzone_px, 28);
        assert_eq!(defaults.edge_push_px, 60);
    }

    #[test]
    fn legacy_settings_without_watchdog_fields_enable_new_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "schema_version = 2\nremote_unlock = true\n").expect("write");
        let settings = LocalSettings::load(&path).expect("load");
        assert!(settings.watchdog_enabled);
        assert_eq!(settings.watchdog_timeout_ms, 2000);
        assert_eq!(settings.watchdog_threshold, 6);
        assert_eq!(settings.conflict_mode, ConflictMode::LocalExclusive);
    }

    #[test]
    fn missing_trigger_mode_defaults_to_press() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        std::fs::write(
            &path,
            "schema_version = 2\nemergency_shortcut = \"F12\"\nemergency_single_key = true\n",
        )
        .expect("write");
        let settings = LocalSettings::load(&path).expect("load");
        assert_eq!(settings.emergency_trigger_mode, EmergencyTriggerMode::Press);
        assert_eq!(settings.emergency_tap_count, 2);
        std::fs::write(
            &path,
            "schema_version = 2\nemergency_shortcut = \"RShift\"\n",
        )
        .expect("write");
        let settings = LocalSettings::load(&path).expect("load");
        assert_eq!(settings.emergency_trigger_mode, EmergencyTriggerMode::Press);
        assert_eq!(
            EmergencyTriggerMode::parse("multi-tap"),
            Some(EmergencyTriggerMode::MultiTap)
        );
    }

    #[test]
    fn conflict_mode_defaults_and_explicit_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "schema_version = 2\nconflict_cooldown_ms = 1500\n").expect("write");
        let defaults = LocalSettings::load(&path).expect("load defaults");
        assert_eq!(defaults.conflict_mode, ConflictMode::LocalExclusive);

        for rejected in [
            "blend_concurrent",
            "blend-concurrent",
            "local_exclusive",
            "local-exclusive",
            "invalid",
        ] {
            std::fs::write(
                &path,
                format!("schema_version = 2\nconflict_mode = \"{rejected}\"\n"),
            )
            .expect("write");
            assert!(
                LocalSettings::load(&path).is_err(),
                "conflict mode {rejected} must be rejected"
            );
        }

        std::fs::write(&path, "schema_version = 2\nconflict_mode = \"blend\"\n").expect("write");
        let loaded = LocalSettings::load(&path).expect("load blend");
        assert_eq!(loaded.conflict_mode, ConflictMode::BlendConcurrent);

        let settings = LocalSettings {
            conflict_mode: ConflictMode::BlendConcurrent,
            ..LocalSettings::default()
        };
        settings.save(&path).expect("save mixed case");
        let loaded = LocalSettings::load(&path).expect("load saved");
        assert_eq!(loaded.conflict_mode, ConflictMode::BlendConcurrent);
        assert_eq!(
            ConflictMode::parse("exclusive"),
            Some(ConflictMode::LocalExclusive)
        );
        assert_eq!(
            ConflictMode::parse("blend"),
            Some(ConflictMode::BlendConcurrent)
        );
        assert_eq!(ConflictMode::parse("invalid"), None);
    }

    #[test]
    fn explicit_watchdog_disable_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        let settings = LocalSettings {
            watchdog_enabled: false,
            ..LocalSettings::default()
        };
        settings.save(&path).expect("save");
        let loaded = LocalSettings::load(&path).expect("load");
        assert!(!loaded.watchdog_enabled);
        assert_eq!(loaded.watchdog_timeout_ms, 2000);
        assert_eq!(loaded.watchdog_threshold, 6);
    }

    #[test]
    fn local_settings_round_trip_and_validate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        let settings = LocalSettings {
            blocked_shortcuts: vec!["LSuper+L".to_owned(), "RCtrl+Q".to_owned()],
            corner_deadzone_px: 32,
            edge_dwell_ms: 250,
            edge_push_px: 120,
            pointer_scale: 1.5,
            peer_pointer_scales: std::collections::BTreeMap::from([("0a".repeat(16), 1500)]),
            peer_scroll_scales: std::collections::BTreeMap::from([
                ("0a".repeat(16), 750),
                ("0b".repeat(16), 1500),
            ]),
            peer_natural_scroll: std::collections::BTreeMap::from([("0b".repeat(16), true)]),
            edge_suppress_shortcut: "LCtrl+LAlt+LShift+F11".to_owned(),
            action_hotkeys: Vec::new(),
            device_name: Some("Desk".to_owned()),
            remote_unlock: true,
            allow_admin_windows: true,
            visual_cues: false,
            shake_to_locate: true,
            remote_sas: true,
            emergency_shortcut: "LCtrl+LAlt+LShift+F12".to_owned(),
            emergency_single_key: false,
            emergency_hold_ms: 1200,
            emergency_double_tap_ms: 350,
            emergency_allow_inactive: true,
            emergency_trigger_mode: EmergencyTriggerMode::MultiTap,
            emergency_tap_count: 3,
            watchdog_enabled: true,
            watchdog_timeout_ms: 3000,
            watchdog_threshold: 3,
            conflict_cooldown_ms: 1500,
            conflict_pointer_preempts: false,
            conflict_mode: ConflictMode::BlendConcurrent,
            clipboard_mode: limina_proto::ClipboardMode::TextAndImage,
            clipboard_auto_file_mib: 32,
            clipboard_max_file_mib: 4096,
            prevent_sleep_while_active: false,
            pause_edge_while_modifier_held: true,
            ignore_third_party_injected_input: true,
            capture_linux_touchpad: false,
        };
        settings.save(&path).expect("save settings");
        assert_eq!(LocalSettings::load(&path).expect("load settings"), settings);

        std::fs::write(
            &path,
            "schema_version = 2\nblocked_shortcuts = [\"Super+L\"]\nedge_suppress_shortcut = \"Ctrl+Alt+Shift+Pause\"\nemergency_shortcut = \"Ctrl+Alt+Shift+F12\"\n",
        )
        .expect("write legacy settings");
        let migrated = LocalSettings::load(&path).expect("migrate legacy settings");
        assert_eq!(migrated.blocked_shortcuts, vec!["LSuper+L"]);
        assert_eq!(migrated.edge_suppress_shortcut, "LCtrl+LAlt+LShift+Pause");
        assert_eq!(migrated.emergency_shortcut, "LCtrl+LAlt+LShift+F12");
        let rewritten = std::fs::read_to_string(&path).expect("rewritten config");
        assert!(rewritten.contains("LCtrl+LAlt+LShift+Pause"));
        assert!(!rewritten.contains("\"Ctrl+Alt+Shift"));
        assert!(!rewritten.contains("\"Super+L\""));

        let invalid = LocalSettings {
            peer_pointer_scales: std::collections::BTreeMap::from([(
                "not-a-peer".to_owned(),
                1500,
            )]),
            ..LocalSettings::default()
        };
        assert!(invalid.validate().is_err());
        for (milli, valid) in [(199, false), (200, true), (5000, true), (5001, false)] {
            let settings = LocalSettings {
                peer_scroll_scales: std::collections::BTreeMap::from([("0a".repeat(16), milli)]),
                ..LocalSettings::default()
            };
            assert_eq!(settings.validate().is_ok(), valid, "scroll scale {milli}");
        }
        let invalid_key = LocalSettings {
            peer_scroll_scales: std::collections::BTreeMap::from([("not-a-peer".to_owned(), 1000)]),
            ..LocalSettings::default()
        };
        assert!(invalid_key.validate().is_err());
        let invalid_natural = LocalSettings {
            peer_natural_scroll: std::collections::BTreeMap::from([(
                "not-a-peer".to_owned(),
                true,
            )]),
            ..LocalSettings::default()
        };
        assert!(invalid_natural.validate().is_err());
        let with_ui_peer = "0A".repeat(16);
        let uppercase = LocalSettings {
            peer_scroll_scales: std::collections::BTreeMap::from([(with_ui_peer.clone(), 1250)]),
            peer_natural_scroll: std::collections::BTreeMap::from([(with_ui_peer, true)]),
            ..LocalSettings::default()
        };
        assert!(uppercase.validate().is_err());
        uppercase
            .save(&path)
            .expect("save uppercase peer scroll settings");
        let loaded = LocalSettings::load(&path).expect("load normalized peer scroll settings");
        assert_eq!(
            loaded.peer_scroll_scales,
            std::collections::BTreeMap::from([("0a".repeat(16), 1250)])
        );
        assert_eq!(
            loaded.peer_natural_scroll,
            std::collections::BTreeMap::from([("0a".repeat(16), true)])
        );
        let invalid = LocalSettings {
            pointer_scale: 0.0,
            ..LocalSettings::default()
        };
        assert!(matches!(
            invalid.validate(),
            Err(ConfigError::InvalidSettings(_))
        ));
        let invalid = LocalSettings {
            remote_sas: true,
            ..LocalSettings::default()
        };
        assert!(invalid.validate().is_err());
        let invalid = LocalSettings {
            corner_deadzone_px: 513,
            ..LocalSettings::default()
        };
        assert!(matches!(
            invalid.validate(),
            Err(ConfigError::InvalidSettings(_))
        ));
        for bad_hold in [0, 299, 3001] {
            let invalid = LocalSettings {
                emergency_hold_ms: bad_hold,
                ..LocalSettings::default()
            };
            assert!(invalid.validate().is_err(), "hold {bad_hold} accepted");
        }
        let zero_disabled = LocalSettings {
            emergency_trigger_mode: EmergencyTriggerMode::Hold,
            emergency_hold_ms: 3000,
            emergency_double_tap_ms: 1000,
            emergency_tap_count: 5,
            ..LocalSettings::default()
        };
        zero_disabled.validate().expect("range endpoints accepted");
        for bad_double in [0, 99, 1001] {
            let invalid = LocalSettings {
                emergency_double_tap_ms: bad_double,
                ..LocalSettings::default()
            };
            assert!(
                invalid.validate().is_err(),
                "double tap {bad_double} accepted"
            );
        }
        for bad_pointer in [0.0, 0.19, 5.01] {
            let invalid = LocalSettings {
                pointer_scale: bad_pointer,
                ..LocalSettings::default()
            };
            assert!(
                invalid.validate().is_err(),
                "pointer scale {bad_pointer} accepted"
            );
        }
        for good_pointer in [0.2, 5.0] {
            let valid = LocalSettings {
                pointer_scale: good_pointer,
                ..LocalSettings::default()
            };
            valid.validate().expect("pointer boundary accepted");
        }
        for tap_count in [0, 1, 6] {
            let invalid = LocalSettings {
                emergency_tap_count: tap_count,
                ..LocalSettings::default()
            };
            assert!(
                invalid.validate().is_err(),
                "tap count {tap_count} accepted"
            );
        }
    }

    #[test]
    fn invalid_settings_ranges_are_rejected_on_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        std::fs::write(
            &path,
            concat!(
                "schema_version = 2\n",
                "pointer_scale = 0.15\n",
                "corner_deadzone_px = 256\n",
                "emergency_hold_ms = 0\n",
                "emergency_double_tap_ms = 0\n",
                "device_name = \"Studio\"\n",
                "blocked_shortcuts = [\"Alt+Tab\"]\n"
            ),
        )
        .expect("write invalid settings");
        let err = LocalSettings::load(&path).expect_err("invalid ranges must be rejected");
        assert!(
            matches!(err, ConfigError::InvalidSettings(_)),
            "unexpected error: {err}"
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

    #[test]
    fn schema_version_must_match_exact_current_version() {
        let dir = tempfile::tempdir().expect("tempdir");
        fn assert_rejected(
            name: &str,
            path: &Path,
            content: &str,
            load: impl Fn(&Path) -> Result<(), ConfigError>,
            expected: Option<&str>,
        ) {
            fs::write(path, content).expect("write config");
            let err = load(path).expect_err("invalid schema must be rejected");
            let text = err.to_string();
            assert!(text.contains("schema_version"), "{name}: {text}");
            assert!(
                text.contains(&path.display().to_string()),
                "{name}: missing path in {text}"
            );
            assert!(text.contains("limina reset"), "{name}: {text}");
            if let Some(expected) = expected {
                assert!(
                    text.contains(expected),
                    "{name}: expected {expected} in {text}"
                );
            }
            assert_eq!(fs::read_to_string(path).expect("read"), content);
            assert!(!matches!(err, ConfigError::Io(_)), "{name}: {text}");
        }
        fn check_store(dir: &Path, name: &str, load: impl Fn(&Path) -> Result<(), ConfigError>) {
            let old_path = dir.join(format!("{name}-old.toml"));
            assert_rejected(
                &format!("{name} old"),
                &old_path,
                "schema_version = 1\n",
                &load,
                Some("schema_version 1"),
            );
            let missing_path = dir.join(format!("{name}-missing.toml"));
            assert_rejected(&format!("{name} missing"), &missing_path, "", &load, None);
            let future_path = dir.join(format!("{name}-future.toml"));
            assert_rejected(
                &format!("{name} future"),
                &future_path,
                "schema_version = 99\n",
                &load,
                Some("schema_version 99"),
            );
            let string_path = dir.join(format!("{name}-string.toml"));
            assert_rejected(
                &format!("{name} non-u32 string"),
                &string_path,
                "schema_version = \"2\"\n",
                &load,
                Some("schema_version \"2\""),
            );
            let float_path = dir.join(format!("{name}-float.toml"));
            assert_rejected(
                &format!("{name} non-u32 float"),
                &float_path,
                "schema_version = 2.0\n",
                &load,
                Some("schema_version 2"),
            );
            let malformed_path = dir.join(format!("{name}-malformed.toml"));
            fs::write(&malformed_path, "schema_version = [\n").expect("write malformed");
            let err = load(&malformed_path).expect_err("malformed TOML must fail");
            let text = err.to_string();
            assert!(
                text.contains("invalid TOML in")
                    && text.contains(&malformed_path.display().to_string()),
                "{name} malformed TOML diagnostic lacks path: {text}"
            );
        }
        check_store(dir.path(), "peers", |path| {
            PeerStore::load(path).map(|_| ())
        });
        check_store(dir.path(), "networks", |path| {
            NetworkStore::load(path).map(|_| ())
        });
        check_store(dir.path(), "settings", |path| {
            LocalSettings::load(path).map(|_| ())
        });
    }

    #[test]
    fn stale_tls_key_or_invalid_certificate_is_rejected_without_overwrite() {
        let dir = tempfile::tempdir().expect("tempdir");
        let identity = Identity::load_or_create(dir.path()).expect("create identity");
        let cert_path = dir.path().join("tls.cert");
        let key_path = dir.path().join("tls.key");
        let original_cert = fs::read(&cert_path).expect("read cert");
        let peer = identity.peer_id();
        drop(identity);

        fs::write(&key_path, b"legacy-key").expect("write stale key");
        let err = Identity::load_or_create(dir.path()).expect_err("stale tls.key must fail");
        assert!(matches!(err, ConfigError::InvalidCertificate), "{err}");
        assert_eq!(fs::read(&cert_path).expect("read cert"), original_cert);
        assert_eq!(fs::read(&key_path).expect("read key"), b"legacy-key");

        fs::remove_file(&key_path).expect("remove stale key");
        fs::write(&cert_path, b"not-a-certificate").expect("write invalid cert");
        let err = Identity::load_or_create(dir.path()).expect_err("invalid cert must fail");
        assert!(matches!(err, ConfigError::InvalidCertificate), "{err}");
        assert_eq!(
            fs::read(&cert_path).expect("read cert"),
            b"not-a-certificate"
        );

        let other = TlsIdentity::from_ed25519_key([0x55; 32]).expect("other tls identity");
        fs::write(&cert_path, other.cert_der()).expect("write mismatched valid cert");
        let err = Identity::load_or_create(dir.path()).expect_err("mismatched cert must fail");
        assert!(matches!(err, ConfigError::InvalidCertificate), "{err}");
        assert_eq!(fs::read(&cert_path).expect("read cert"), other.cert_der());
        assert_ne!(identity_peer_from_cert(other.cert_der()), peer);
    }

    fn identity_peer_from_cert(cert: &[u8]) -> PeerId {
        limina_tls::verify_self_signed_ed25519_cert(cert)
            .expect("valid Ed25519 certificate")
            .0
    }

    fn peer_toml(peer: PeerId, cert: Option<&[u8]>) -> String {
        let cert_line = cert
            .map(|cert| {
                let hex = cert
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>();
                format!("cert = \"{hex}\"\n")
            })
            .unwrap_or_default();
        let peer_hex = peer
            .0
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        format!(
            "schema_version = 2\n[[peers]]\npeer_id = \"{peer_hex}\"\nname = \"peer\"\n{cert_line}network_id = \"office\"\n"
        )
    }

    #[test]
    fn peer_store_rejects_missing_or_mismatched_certificates_on_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (peer, _) = limina_tls::verify_self_signed_ed25519_cert(
            TlsIdentity::from_ed25519_key([0x61; 32])
                .expect("identity")
                .cert_der(),
        )
        .expect("cert peer");
        let missing_path = dir.path().join("peers-missing-cert.toml");
        fs::write(&missing_path, peer_toml(peer, None)).expect("write missing cert");
        let err = PeerStore::load(&missing_path)
            .map(|_| ())
            .expect_err("missing cert must fail");
        assert!(
            matches!(err, ConfigError::InvalidCertificate) || err.to_string().contains("cert"),
            "{err}"
        );

        let mismatched_path = dir.path().join("peers-mismatched-cert.toml");
        let other_cert = TlsIdentity::from_ed25519_key([0x62; 32])
            .expect("other identity")
            .cert_der()
            .to_vec();
        fs::write(&mismatched_path, peer_toml(peer, Some(&other_cert))).expect("write cert");
        let err = PeerStore::load(&mismatched_path)
            .map(|_| ())
            .expect_err("mismatched cert must fail");
        assert!(matches!(err, ConfigError::InvalidCertificate), "{err}");
    }

    #[test]
    fn peer_store_rejects_non_ed25519_certificate_on_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let peer = PeerId([0x63; 16]);
        let path = dir.path().join("peers-bad-cert.toml");
        fs::write(&path, peer_toml(peer, Some(&[1, 2, 3]))).expect("write bad cert");
        let err = PeerStore::load(&path)
            .map(|_| ())
            .expect_err("non-Ed25519 cert must fail");
        assert!(matches!(err, ConfigError::InvalidCertificate), "{err}");
    }

    #[test]
    fn peer_store_rejects_invalid_certificate_on_insert() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peers.toml");
        let mut store = PeerStore::load(&path).expect("empty store");
        let (other_peer, _) = test_peer_material(0x64);
        let mut mismatched = test_record(0x65, "peer");
        mismatched.peer_id = other_peer;
        let err = store
            .upsert(mismatched.with_network("office").expect("network"))
            .expect_err("mismatched cert insert must fail");
        assert!(matches!(err, ConfigError::InvalidCertificate), "{err}");

        let mut non_ed25519 = test_record(0x66, "peer");
        non_ed25519.cert = vec![1, 2, 3];
        let err = store
            .upsert(non_ed25519.with_network("office").expect("network"))
            .expect_err("non-Ed25519 cert insert must fail");
        assert!(matches!(err, ConfigError::InvalidCertificate), "{err}");

        let mut mismatched_absent = test_record(0x68, "peer");
        mismatched_absent.peer_id = other_peer;
        let err = store
            .insert_if_absent(mismatched_absent.with_network("office").expect("network"))
            .expect_err("mismatched cert insert_if_absent must fail");
        assert!(matches!(err, ConfigError::InvalidCertificate), "{err}");

        let mut non_ed25519_reloading = test_record(0x69, "peer");
        non_ed25519_reloading.cert = vec![1, 2, 3];
        let err = store
            .upsert_reloading(
                non_ed25519_reloading
                    .with_network("office")
                    .expect("network"),
            )
            .expect_err("non-Ed25519 cert reloading upsert must fail");
        assert!(matches!(err, ConfigError::InvalidCertificate), "{err}");
        assert_eq!(store.iter().count(), 0);
    }
}

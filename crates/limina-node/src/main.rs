//! Symmetric Limina node daemon.
//! There is no controller/controlled role. Every node captures its local
//! physical keyboard and pointer, joins the full mesh, and sends input to the
//! node currently holding the logical focus. The focus node injects that input
//! and is the only node whose cursor moves.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use limina_config::{Identity, NetworkStore, Paths, PeerRecord, PeerStore};
mod network;
use limina_helper::HelperClient;
use limina_ipc::{Command, NetworkView, PairingInfo, PeerOutputs, PeerView, Reply, Status};
use limina_layout::Layout;
use limina_mesh::{MemberInfo, MeshEvent, MeshHandle, MeshMessage, start as start_mesh};
use limina_pair::{PairingCode, pair_controlled_with_network, pair_controller_with_port_network};
use limina_proto::Role;
use limina_proto::{
    InputBatch, InputEvent, LayoutAnnounce, LayoutEdge, OutputAnnounce, PeerId, Side,
    TopologyAnnounce,
};
use network::NetworkState;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

const CONTROL_CHANNEL: usize = 64;
const SESSION_PORT: u16 = 7381;

#[derive(Debug, Parser)]
#[command(name = "liminad", version, about = "Limina symmetric node daemon")]
struct Args {
    /// Mesh listener address.
    #[arg(long, default_value = "0.0.0.0:7381")]
    listen: String,
    /// Pairing listener address.
    #[arg(long, default_value = "0.0.0.0:7382")]
    pair_listen: String,
    /// Authenticated pointer-only UDP fast path bind port. 0 disables it.
    #[arg(long, default_value_t = limina_mesh::POINTER_UDP_PORT)]
    udp_port: u16,
    /// Port advertised to peers when the UDP bind is behind NAT/port
    /// forwarding. Defaults to the bound port.
    #[arg(long)]
    udp_advertise_port: Option<u16>,
    #[arg(long)]
    config_dir: Option<PathBuf>,
    #[arg(long)]
    runtime_dir: Option<PathBuf>,
    #[arg(long)]
    control_socket: Option<PathBuf>,
    #[arg(long)]
    helper_socket: Option<PathBuf>,
    #[arg(long)]
    target_uid: Option<u32>,
    /// Accepted for systemd unit compatibility; the symmetric node has no
    /// per-seat role yet.
    #[arg(long, default_value = "seat0")]
    seat: String,
    #[arg(long)]
    control_group: Option<String>,
    #[arg(long)]
    dry_run_input: bool,
    /// Stable display name used by discovery and pairing.
    #[arg(long)]
    name: Option<String>,
    /// Answer UDP discovery queries on port 7384.
    #[arg(long)]
    discovery: bool,
}

enum Event {
    EdgePrepare,
    InputDevicesUnavailable,
    WarpStarted {
        generation: u32,
    },
    WarpCompleted {
        generation: u32,
    },
    Edge {
        output: u16,
        side: Side,
        along: u16,
        reply: oneshot::Sender<Reply>,
    },
    OutputsReported {
        revision: u64,
        outputs: Vec<OutputAnnounce>,
    },
    PairDone,
    PeerPaired {
        peer: PeerId,
        network: String,
        inviter: bool,
    },
    NetworkPrepared {
        id: String,
    },
    NetworkCreate {
        name: Option<String>,
        reply: oneshot::Sender<Reply>,
    },
    NetworkActivate {
        id: String,
        reply: oneshot::Sender<Reply>,
    },
    NetworkLeave {
        network: String,
        reply: oneshot::Sender<Reply>,
    },
    NetworkClose {
        network: String,
        reply: oneshot::Sender<Reply>,
    },
    SetTopology {
        topology: TopologyAnnounce,
        reply: oneshot::Sender<Reply>,
    },
    TakeFocus {
        reply: oneshot::Sender<Reply>,
    },
    Reconnect {
        reply: oneshot::Sender<Reply>,
    },
    Suspend {
        reply: oneshot::Sender<Reply>,
    },
    Resume {
        reply: oneshot::Sender<Reply>,
    },
    Shutdown {
        reply: oneshot::Sender<Reply>,
    },
}

/// Local escape hatch for a single-keyboard setup: this chord is consumed by
/// the daemon on every node, including a non-focus source, and reclaims focus
/// locally with an explicit takeover.
#[derive(Default)]
struct FocusHotkey {
    ctrl: bool,
    alt: bool,
    shift: bool,
    f12_down: bool,
}

impl FocusHotkey {
    fn feed(&mut self, events: &[InputEvent]) -> bool {
        let mut trigger = false;
        for event in events {
            if event.kind != 1 {
                continue;
            }
            let pressed = event.value != 0;
            match event.code {
                29 | 97 => self.ctrl = pressed,  // KEY_LEFTCTRL / RIGHTCTRL
                56 | 100 => self.alt = pressed,  // KEY_LEFTALT / RIGHTALT
                42 | 54 => self.shift = pressed, // KEY_LEFTSHIFT / RIGHTSHIFT
                88 => {
                    // KEY_F12: trigger once on the initial press.
                    if event.value == 1 && !self.f12_down && self.ctrl && self.alt && self.shift {
                        trigger = true;
                    }
                    self.f12_down = pressed;
                }
                _ => {}
            }
        }
        trigger
    }
}

struct PairingService {
    identity: Arc<Identity>,
    store: Arc<Mutex<PeerStore>>,
    status: Arc<Mutex<Status>>,
    layout: Arc<Mutex<Layout>>,
    layout_path: PathBuf,
    local: PeerId,
    default_listen: String,
    session_port: u16,
    task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    events: mpsc::Sender<Event>,
    operation: Arc<tokio::sync::Mutex<()>>,
    networks: Arc<Mutex<NetworkState>>,
    local_name: String,
}

fn apply_default_layout(
    layout: &Arc<Mutex<Layout>>,
    layout_path: &std::path::Path,
    status: &Arc<Mutex<Status>>,
    local: PeerId,
    peer: PeerId,
) {
    let mut graph = layout.lock().expect("layout mutex");
    if !graph.edges().is_empty() {
        return;
    }
    let side = if local.0 < peer.0 {
        Side::Right
    } else {
        Side::Left
    };
    let outputs = if graph.outputs().is_empty() {
        vec![OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }]
    } else {
        graph.outputs().to_vec()
    };
    let edges = outputs
        .iter()
        .map(|output| LayoutEdge {
            from_output: output.id,
            side,
            to_peer: peer,
            to_output: 0,
        })
        .collect();
    if let Err(err) = graph.set(outputs, edges) {
        tracing::warn!(?err, "default layout rejected");
        return;
    }
    let announcement = graph.announcement();
    if let Err(err) = persist_layout(layout_path, &announcement) {
        tracing::warn!(%err, "default layout not persisted");
    }
    if let Ok(mut status) = status.lock() {
        status.layout_revision = Some(announcement.revision);
        status.layout = Some(announcement);
    }
}

impl PairingService {
    fn snapshot(&self) -> Option<Status> {
        self.status.lock().ok().map(|status| status.clone())
    }

    async fn abort(&self) {
        let task = self.task.lock().ok().and_then(|mut slot| slot.take());
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }

    async fn start(&self, listen: Option<&str>) -> Reply {
        let _operation = self.operation.lock().await;
        self.abort().await;
        let address: std::net::SocketAddr = match (listen.unwrap_or(&self.default_listen)).parse() {
            Ok(address) => address,
            Err(err) => return Reply::error(format!("invalid pairing address: {err}")),
        };
        let listener = match TcpListener::bind(address).await {
            Ok(listener) => listener,
            Err(err) => return Reply::error(format!("pairing listen failed: {err}")),
        };
        let actual = match listener.local_addr() {
            Ok(actual) => actual,
            Err(err) => return Reply::error(format!("pairing address failed: {err}")),
        };
        let (network_id, network_name) = {
            let mut networks = self.networks.lock().expect("network state mutex");
            let id = match networks.ensure_active(&self.local_name) {
                Ok(id) => id,
                Err(err) => return Reply::error(format!("network setup failed: {err}")),
            };
            let name = networks
                .store()
                .get(&id)
                .map(|network| network.name.clone())
                .unwrap_or_else(|| "Network".to_owned());
            (id, name)
        };
        let code = match PairingCode::generate() {
            Ok(code) => code,
            Err(err) => return Reply::error(format!("pairing code failed: {err}")),
        };
        let info = PairingInfo {
            code: code.to_string(),
            address: actual.to_string(),
            network_id: Some(network_id.clone()),
            network_name: Some(network_name.clone()),
        };
        let _ = self
            .events
            .send(Event::NetworkPrepared {
                id: network_id.clone(),
            })
            .await;
        refresh_network_status(&self.status, &self.networks, &self.store, &HashSet::new());
        if let Ok(mut status) = self.status.lock() {
            status.pairing = Some(info.clone());
            status.pairing_active = true;
            status.pairing_error = None;
            status.pairing_result = None;
        }
        let identity = self.identity.clone();
        let store = self.store.clone();
        let status = self.status.clone();
        let layout = self.layout.clone();
        let layout_path = self.layout_path.clone();
        let local = self.local;
        let events = self.events.clone();
        let session_port = self.session_port;
        let networks = self.networks.clone();
        let network_id_for_task = network_id.clone();
        let network_name_for_task = network_name.clone();
        let code_display = code.to_string();
        let task = tokio::spawn(async move {
            let accepted = tokio::time::timeout(Duration::from_secs(120), listener.accept()).await;
            let result = match accepted {
                Ok(Ok((mut stream, peer))) => {
                    let cert = identity.tls().cert_der().to_vec();
                    let handshake = tokio::time::timeout(
                        Duration::from_secs(15),
                        pair_controlled_with_network(
                            &mut stream,
                            &code,
                            identity.peer_id(),
                            cert,
                            identity.public_key(),
                            session_port,
                            network_id_for_task.clone(),
                            network_name_for_task.clone(),
                            |message| identity.sign(message),
                        ),
                    )
                    .await;
                    match handshake {
                        Ok(Ok(paired)) => {
                            let record = PeerRecord::new_with_cert(
                                paired.peer_id,
                                "paired",
                                None,
                                Some(paired.cert),
                            )
                            .and_then(|record| {
                                let port = if paired.session_port == 0 {
                                    SESSION_PORT
                                } else {
                                    paired.session_port
                                };
                                record
                                    .with_address(format!("{}:{port}", peer.ip()))
                                    .and_then(|record| {
                                        record.with_network(network_id_for_task.clone())
                                    })
                            });
                            match record {
                                Ok(record) => {
                                    let pinned = {
                                        let mut store = store.lock().expect("peer store mutex");
                                        let result = store.upsert_reloading(record);
                                        if result.is_ok() {
                                            refresh_peer_views(&status, &store);
                                        }
                                        result
                                    };
                                    match pinned {
                                        Ok(()) => {
                                            {
                                                let mut state =
                                                    networks.lock().expect("network state mutex");
                                                if state.active()
                                                    == Some(network_id_for_task.as_str())
                                                {
                                                    let _ =
                                                        state.add_member(paired.peer_id, "paired");
                                                    let _ = state.place_new_member(paired.peer_id);
                                                }
                                            }
                                            apply_default_layout(
                                                &layout,
                                                &layout_path,
                                                &status,
                                                local,
                                                paired.peer_id,
                                            );
                                            let _ = events
                                                .send(Event::PeerPaired {
                                                    peer: paired.peer_id,
                                                    network: network_id_for_task.clone(),
                                                    inviter: true,
                                                })
                                                .await;
                                            Ok(paired.peer_id)
                                        }
                                        Err(err) => Err(err.to_string()),
                                    }
                                }
                                Err(err) => Err(err.to_string()),
                            }
                        }
                        Ok(Err(err)) => Err(err.to_string()),
                        Err(_) => Err("pairing handshake timed out".to_owned()),
                    }
                }
                Ok(Err(err)) => Err(format!("pairing accept failed: {err}")),
                Err(_) => Err("pairing code expired".to_owned()),
            };
            if let Ok(mut status) = status.lock() {
                status.pairing = None;
                status.pairing_active = false;
                match &result {
                    Ok(peer) => {
                        status.pairing_result = Some(format!("paired peer {}", hex(&peer.0)));
                        status.pairing_error = None;
                    }
                    Err(err) => status.pairing_error = Some(err.clone()),
                }
            }
            let _ = events.send(Event::PairDone).await;
        });
        if let Ok(mut slot) = self.task.lock() {
            *slot = Some(task);
        }
        Reply::ok(format!("pairing code {code_display}"), self.snapshot())
    }

    async fn connect(&self, address: &str, code: &str, name: Option<&str>) -> Reply {
        let code = match PairingCode::new(code) {
            Ok(code) => code,
            Err(err) => return Reply::error(err.to_string()),
        };
        let mut stream = match tokio::time::timeout(
            Duration::from_secs(15),
            TcpStream::connect(address),
        )
        .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => return Reply::error(format!("connect failed: {err}")),
            Err(_) => return Reply::error("pairing connection timed out"),
        };
        let cert = self.identity.tls().cert_der().to_vec();
        let handshake = tokio::time::timeout(
            Duration::from_secs(15),
            pair_controller_with_port_network(
                &mut stream,
                &code,
                self.identity.peer_id(),
                cert,
                self.identity.public_key(),
                self.session_port,
                |message| self.identity.sign(message),
            ),
        )
        .await;
        match handshake {
            Ok(Ok(paired)) => {
                let host = address
                    .rsplit_once(':')
                    .map(|(host, _)| host)
                    .unwrap_or(address);
                if paired.network_id == limina_config::INACTIVE_NETWORK {
                    return Reply::error("inviter supplied the reserved inactive network id");
                }
                let network_id = if paired.network_id.is_empty() {
                    limina_config::LEGACY_NETWORK.to_owned()
                } else {
                    paired.network_id.clone()
                };
                let network_name = if paired.network_name.is_empty() {
                    format!("Network {}", short_network(&network_id))
                } else {
                    paired.network_name.clone()
                };
                let record = PeerRecord::new_with_cert(
                    paired.peer_id,
                    name.unwrap_or("paired"),
                    None,
                    Some(paired.cert),
                )
                .and_then(|record| {
                    record
                        .with_address(format!(
                            "{host}:{}",
                            if paired.session_port == 0 {
                                SESSION_PORT
                            } else {
                                paired.session_port
                            }
                        ))
                        .and_then(|record| record.with_network(network_id.clone()))
                });
                match record {
                    Ok(record) => {
                        {
                            let mut store = self.store.lock().expect("peer store mutex");
                            if let Err(err) = store.upsert_reloading(record) {
                                return Reply::error(format!("pin failed: {err}"));
                            }
                        }
                        let joined_active = {
                            let mut state = self.networks.lock().expect("network state mutex");
                            let mut topology =
                                limina_layout::Topology::empty(self.local, &self.local_name);
                            let joined_name = name.unwrap_or("paired");
                            let _ = topology.upsert_node(paired.peer_id, joined_name);
                            match state.join(&network_id, &network_name, topology.announcement()) {
                                Ok(active) => active,
                                Err(err) => {
                                    return Reply::error(format!("network join failed: {err}"));
                                }
                            }
                        };
                        refresh_network_status(
                            &self.status,
                            &self.networks,
                            &self.store,
                            &HashSet::new(),
                        );
                        if let Ok(mut status) = self.status.lock() {
                            status.pairing_error = None;
                            status.pairing_result = Some(format!(
                                "joined network {} with peer {}",
                                short_network(&network_id),
                                hex(&paired.peer_id.0)
                            ));
                        }
                        if joined_active {
                            apply_default_layout(
                                &self.layout,
                                &self.layout_path,
                                &self.status,
                                self.local,
                                paired.peer_id,
                            );
                        }
                        let _ = self
                            .events
                            .send(Event::PeerPaired {
                                peer: paired.peer_id,
                                network: network_id.clone(),
                                inviter: false,
                            })
                            .await;
                        Reply::ok(
                            format!("joined network with peer {}", hex(&paired.peer_id.0)),
                            self.snapshot(),
                        )
                    }
                    Err(err) => Reply::error(err.to_string()),
                }
            }
            Ok(Err(err)) => Reply::error(format!("pairing failed: {err}")),
            Err(_) => Reply::error("pairing handshake timed out"),
        }
    }

    async fn cancel(&self) {
        let _operation = self.operation.lock().await;
        self.abort().await;
        if let Ok(mut status) = self.status.lock() {
            status.pairing = None;
            status.pairing_active = false;
            status.pairing_error = None;
            status.pairing_result = None;
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn peer_views(store: &PeerStore, connected: &HashSet<PeerId>) -> Vec<PeerView> {
    store
        .iter()
        .map(|record| PeerView {
            peer_id: hex(&record.peer_id.0),
            name: record.name.clone(),
            address: record.address.clone(),
            connected: connected.contains(&record.peer_id),
        })
        .collect()
}

fn peer_view(record: &PeerRecord, connected: &HashSet<PeerId>) -> PeerView {
    PeerView {
        peer_id: hex(&record.peer_id.0),
        name: record.name.clone(),
        address: record.address.clone(),
        connected: connected.contains(&record.peer_id),
    }
}

fn network_views(
    networks: &NetworkStore,
    store: &Arc<Mutex<PeerStore>>,
    connected: &HashSet<PeerId>,
    active: Option<&str>,
) -> Vec<NetworkView> {
    let store = store.lock().expect("peer store mutex");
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
                .map(|record| peer_view(record, connected))
                .collect(),
            topology: network.topology.clone(),
        })
        .collect()
}

fn refresh_network_status(
    status: &Arc<Mutex<Status>>,
    networks: &Arc<Mutex<NetworkState>>,
    store: &Arc<Mutex<PeerStore>>,
    connected: &HashSet<PeerId>,
) {
    let state = networks.lock().expect("network state mutex");
    let active = state.active().map(ToOwned::to_owned);
    let topology = state.topology().map(|topology| topology.announcement());
    let views = network_views(state.store(), store, connected, active.as_deref());
    let active_peers = active
        .as_deref()
        .map(|id| {
            store
                .lock()
                .expect("peer store mutex")
                .iter_network(id)
                .map(|record| peer_view(record, connected))
                .collect()
        })
        .unwrap_or_default();
    if let Ok(mut status) = status.lock() {
        status.active_network = active;
        status.networks = views;
        status.topology = topology;
        status.peers = active_peers;
        status.connected = !connected.is_empty();
    }
}

fn refresh_peer_views(status: &Arc<Mutex<Status>>, store: &PeerStore) {
    if let Ok(mut status) = status.lock() {
        let previous = status.peers.clone();
        status.peers = store
            .iter()
            .map(|record| PeerView {
                peer_id: hex(&record.peer_id.0),
                name: record.name.clone(),
                address: record.address.clone(),
                connected: previous
                    .iter()
                    .find(|view| view.peer_id == hex(&record.peer_id.0))
                    .is_some_and(|view| view.connected),
            })
            .collect();
    }
}

fn short_network(id: &str) -> String {
    id.chars().take(8).collect()
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    let mut bytes = Vec::with_capacity(text.len() / 2);
    for index in (0..text.len()).step_by(2) {
        bytes.push(u8::from_str_radix(&text[index..index + 2], 16).ok()?);
    }
    Some(bytes)
}

fn member_info(record: &PeerRecord) -> MemberInfo {
    MemberInfo {
        peer_id: hex(&record.peer_id.0),
        name: record.name.clone(),
        address: record.address.clone(),
        cert: record.cert.as_deref().map(hex),
        session_port: record
            .address
            .as_deref()
            .and_then(|address| address.rsplit_once(':').map(|(_, port)| port))
            .and_then(|port| port.parse().ok())
            .unwrap_or(SESSION_PORT),
    }
}

fn member_record(info: &MemberInfo, network: &str) -> Option<PeerRecord> {
    let peer_id = parse_peer(&info.peer_id)?;
    let cert = info.cert.as_deref().and_then(hex_decode)?;
    let record = PeerRecord::new_with_cert(peer_id, info.name.clone(), None, Some(cert)).ok()?;
    let record = match info.address.as_ref() {
        Some(address) => record.with_address(address.clone()).ok()?,
        None => record,
    };
    record.with_network(network).ok()
}

fn build_snapshot(
    networks: &Arc<Mutex<NetworkState>>,
    store: &Arc<Mutex<PeerStore>>,
    local: PeerId,
    local_name: &str,
    cert: &[u8],
) -> Option<MeshMessage> {
    let state = networks.lock().expect("network state mutex");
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
        session_port: SESSION_PORT,
    });
    for record in store
        .lock()
        .expect("peer store mutex")
        .iter_network(&network)
    {
        if record.peer_id != local {
            members.push(member_info(record));
        }
    }
    tracing::info!(%network, members=members.len(), "network snapshot built");
    Some(MeshMessage::NetworkSnapshot {
        network,
        epoch,
        members,
        topology,
    })
}

fn valid_outputs(outputs: &[OutputAnnounce]) -> bool {
    outputs.len() <= 16
        && outputs.iter().all(|output| {
            output.width > 0
                && output.height > 0
                && output.width <= 32_000
                && output.height <= 32_000
        })
        && {
            let mut ids: Vec<u16> = outputs.iter().map(|output| output.id).collect();
            ids.sort_unstable();
            ids.dedup();
            ids.len() == outputs.len()
        }
}

fn publish_peer_outputs(
    status: &Arc<Mutex<Status>>,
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
}

fn local_outputs(layout: &Arc<Mutex<Layout>>) -> (u64, Vec<OutputAnnounce>) {
    let graph = layout.lock().expect("layout mutex");
    (graph.revision(), graph.outputs().to_vec())
}

fn remap_output_edges(outputs: &[OutputAnnounce], edges: &[LayoutEdge]) -> Vec<LayoutEdge> {
    let mut remapped = Vec::new();
    for output in outputs {
        let own: Vec<LayoutEdge> = edges
            .iter()
            .filter(|edge| edge.from_output == output.id)
            .cloned()
            .collect();
        if !own.is_empty() {
            remapped.extend(own);
        } else if output.id != 0 {
            // A topology names one edge per side for the primary output.
            // Every additional monitor inherits that side mapping until it
            // gets its own.
            remapped.extend(
                edges
                    .iter()
                    .filter(|edge| edge.from_output == 0)
                    .map(|edge| LayoutEdge {
                        from_output: output.id,
                        ..edge.clone()
                    }),
            );
        }
    }
    remapped
}

fn sync_layout_from_topology(
    networks: &Arc<Mutex<NetworkState>>,
    layout: &Arc<Mutex<Layout>>,
    layout_path: &Path,
    status: &Arc<Mutex<Status>>,
    local: PeerId,
) {
    let announcement = {
        let state = networks.lock().expect("network state mutex");
        state
            .topology()
            .map(|topology| topology.local_layout(local))
    };
    let Some(announcement) = announcement else {
        return;
    };
    let mut graph = layout.lock().expect("layout mutex");
    let outputs = if graph.outputs().is_empty() {
        announcement.outputs
    } else {
        graph.outputs().to_vec()
    };
    let edges = remap_output_edges(&outputs, &announcement.edges);
    if graph.set(outputs, edges).is_ok() {
        let announcement = graph.announcement();
        if let Err(err) = persist_layout(layout_path, &announcement) {
            tracing::warn!(%err, "layout projection not persisted");
        }
        if let Ok(mut status) = status.lock() {
            status.layout_revision = Some(announcement.revision);
            status.layout = Some(announcement);
        }
    }
}

fn load_layout(path: &std::path::Path) -> Layout {
    let mut layout = Layout::new();
    let Ok(text) = fs::read_to_string(path) else {
        return layout;
    };
    if let Ok(announce) = serde_json::from_str::<LayoutAnnounce>(&text) {
        if let Err(err) = layout.apply(announce) {
            tracing::warn!(?err, "persisted layout rejected");
        }
    }
    layout
}

fn persist_layout(path: &std::path::Path, announce: &LayoutAnnounce) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_vec_pretty(announce).map_err(io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, data)?;
    fs::rename(temporary, path)
}

fn gid_for_name(name: &str) -> Option<u32> {
    let groups = fs::read_to_string("/etc/group").ok()?;
    groups.lines().find_map(|line| {
        let mut fields = line.split(':');
        let entry = fields.next()?;
        fields.next()?;
        let gid = fields.next()?.parse().ok()?;
        (entry == name).then_some(gid)
    })
}

fn set_focus(
    status: &Arc<Mutex<Status>>,
    focus: PeerId,
    generation: u64,
    self_id: PeerId,
    persist: &Path,
) {
    if let Ok(mut status) = status.lock() {
        status.epoch = generation as u32;
        status.peer = (focus != self_id).then(|| hex(&focus.0));
        status.mode = if focus == self_id {
            "Focus: self".to_owned()
        } else {
            format!("Focus: {}", &hex(&focus.0)[..8])
        };
    }
    // Persist outside the async main loop. A synchronous disk write here
    // delayed focus/input processing on the handoff path.
    persist_focus(persist.to_path_buf(), generation);
}

fn persist_focus(path: PathBuf, generation: u64) {
    static PERSIST: std::sync::OnceLock<std::sync::mpsc::Sender<(PathBuf, u64)>> =
        std::sync::OnceLock::new();
    let tx = PERSIST.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(PathBuf, u64)>();
        let _ = std::thread::Builder::new()
            .name("limina-focus-persist".to_owned())
            .spawn(move || {
                while let Ok((path, generation)) = rx.recv() {
                    let _ = fs::write(path, generation.to_string());
                }
            });
        tx
    });
    let _ = tx.send((path, generation));
}

/// A fresh claim must outrun a peer whose wall clock is ahead. The generation
/// is only a logical ordering token; the margin is deliberately large enough
/// for normal NTP skew.
const FOCUS_TAKEOVER_MARGIN_MS: u64 = 600_000;

fn takeover_generation(current: u64) -> u64 {
    next_generation(current.saturating_add(FOCUS_TAKEOVER_MARGIN_MS))
}

fn focus_message(
    focus: PeerId,
    generation: u64,
    side: Option<Side>,
    along: u16,
    to_output: u16,
) -> MeshMessage {
    focus_message_with(
        focus, generation, side, along, to_output, 0, 0, false, false,
    )
}

#[allow(clippy::too_many_arguments)] // One privacy-preserving constructor for every Focus variant.
fn focus_message_with(
    focus: PeerId,
    generation: u64,
    side: Option<Side>,
    along: u16,
    to_output: u16,
    global_x: i32,
    global_y: i32,
    aligned: bool,
    takeover: bool,
) -> MeshMessage {
    MeshMessage::Focus {
        owner: hex(&focus.0),
        generation,
        side: side.map(|side| match side {
            Side::Left => "left".to_owned(),
            Side::Right => "right".to_owned(),
            Side::Top => "top".to_owned(),
            Side::Bottom => "bottom".to_owned(),
        }),
        along,
        to_output,
        global_x,
        global_y,
        aligned,
        takeover,
    }
}

#[derive(Debug)]
enum HelperCommand {
    Apply(InputBatch),
    ApplyNow(InputBatch),
    ReleaseAll,
    ReleaseLocal,
    ReleaseLocalAck(oneshot::Sender<bool>),
    PrepareLocal,
    GrabLocal,
    Shutdown,
    Warp {
        side: String,
        along: u16,
        generation: u32,
        output: (i32, i32, u16, u16),
        workspace: (i32, i32, u16, u16),
        entry: Option<(i32, i32)>,
    },
}

#[derive(Clone)]
struct HelperHandle {
    apply: mpsc::Sender<HelperCommand>,
    critical: mpsc::UnboundedSender<HelperCommand>,
    warp: mpsc::Sender<HelperCommand>,
}

fn helper_has_no_devices(err: &io::Error) -> bool {
    err.to_string().contains("no keyboard or pointer found")
}

fn helper_is_prewarming(err: &io::Error) -> bool {
    err.to_string().contains("capture prewarm in progress")
}

fn inbound_input_allowed(events: &[InputEvent]) -> bool {
    // EV_ABS is reserved for the explicit absolute-warp command created by
    // this node. Peer input may never address the warp device directly.
    events.iter().all(|event| matches!(event.kind, 0..=2))
}

fn coalesce_pointer_events(events: Vec<InputEvent>) -> Vec<InputEvent> {
    use std::collections::BTreeMap;
    let mut out = Vec::with_capacity(events.len());
    let mut relative: BTreeMap<u16, i32> = BTreeMap::new();
    let flush = |out: &mut Vec<InputEvent>, relative: &mut BTreeMap<u16, i32>| {
        if relative.is_empty() {
            return;
        }
        for (code, value) in std::mem::take(relative) {
            out.push(InputEvent {
                kind: 2,
                code,
                value,
            });
        }
        out.push(InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        });
    };
    for event in events {
        match event.kind {
            2 => *relative.entry(event.code).or_insert(0) += event.value,
            0 if relative.is_empty() => out.push(event),
            0 => {}
            _ => {
                flush(&mut out, &mut relative);
                out.push(event);
            }
        }
    }
    flush(&mut out, &mut relative);
    out
}

async fn apply_pending(helper: &mut HelperClient, pending: &mut Vec<InputEvent>) -> bool {
    if pending.is_empty() {
        return true;
    }
    let events = coalesce_pointer_events(std::mem::take(pending));
    helper
        .apply_fast(&InputBatch {
            epoch: 0,
            seq: 0,
            events,
        })
        .await
        .is_ok()
}

async fn helper_loop(
    path: PathBuf,
    input_tx: mpsc::Sender<InputEvent>,
    mut commands: mpsc::Receiver<HelperCommand>,
    mut critical: mpsc::UnboundedReceiver<HelperCommand>,
    mut warps: mpsc::Receiver<HelperCommand>,
    node_events: mpsc::Sender<Event>,
) {
    let mut capture_requested = false;
    loop {
        let mut helper = match HelperClient::connect(&path).await {
            Ok(helper) => helper,
            Err(err) => {
                tracing::warn!(%err, "helper connect failed; retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        if let Err(err) = helper.warmup().await {
            tracing::warn!(%err, "helper warmup failed; retrying");
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        // Capture is opt-in: at boot/login the daemon and helper may be
        // running before any GUI exists. A reconnect must, however, restore a
        // capture the user already requested.
        let mut events: Option<mpsc::Receiver<InputEvent>> = None;
        let mut captured = false;
        if capture_requested {
            match helper.grab().await {
                Ok(()) => {
                    captured = true;
                    events = helper.take_events();
                    if events.is_none() {
                        tracing::warn!("helper reconnect did not expose an event stream");
                        break;
                    }
                }
                Err(err) if helper_has_no_devices(&err) => {
                    tracing::info!("helper reconnect has no input devices yet");
                }
                Err(err) if helper_is_prewarming(&err) => {
                    tracing::info!("helper reconnect is prewarming capture");
                }
                Err(err) => {
                    tracing::warn!(%err, "helper reconnect grab failed");
                    break;
                }
            }
        } else if let Err(err) = helper.release().await {
            tracing::debug!(%err, "startup helper release was a no-op");
        }
        tracing::info!("helper connected; local capture requested={capture_requested}");
        let mut regrab = tokio::time::interval(Duration::from_millis(250));
        regrab.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut pending_apply: Vec<InputEvent> = Vec::new();
        loop {
            // Warp and critical control commands outrank both the apply
            // batch queue and local capture. The bounded apply channel only
            // runs when no critical command is waiting, so it cannot starve
            // release/grab during a handoff.
            tokio::select! {
                biased;
                command = warps.recv(), if critical.is_empty() => {
                    let Some(HelperCommand::Warp { side, along, generation, output, workspace, entry }) = command else {
                        return;
                    };
                    if !apply_pending(&mut helper, &mut pending_apply).await {
                        let _ = node_events
                            .send(Event::WarpCompleted { generation })
                            .await;
                        break;
                    }
                    // Suppress the entry edge before the cursor moves: the
                    // compositor can report the edge before this task would
                    // otherwise finish logging the warp.
                    let _ = node_events
                        .send(Event::WarpStarted {
                            generation,
                        })
                        .await;
                    let warp_started = Instant::now();
                    let warp_result = helper_warp(&mut helper, &side, along, output, workspace, entry).await;
                    let _ = node_events
                        .send(Event::WarpCompleted { generation })
                        .await;
                    if let Err(err) = warp_result {
                        // A warp failure must not tear down a healthy helper:
                        // keyboard/pointer input continues even if the
                        // compositor rejected this one placement.
                        tracing::warn!(%err, "edge warp failed");
                    } else {
                        tracing::info!(
                            elapsed_us = warp_started.elapsed().as_micros() as u64,
                            side,
                            "edge warp completed"
                        );
                    }
                }
                command = commands.recv(), if critical.is_empty() => {
                    match command {
                        Some(HelperCommand::ApplyNow(batch)) => {
                            let batch = InputBatch {
                                events: coalesce_pointer_events(batch.events),
                                ..batch
                            };
                            if helper.apply_fast(&batch).await.is_err() {
                                break;
                            }
                        }
                        Some(HelperCommand::Apply(batch)) => {
                            pending_apply.extend(batch.events);
                            // Drain all already-queued apply batches so a
                            // 1000Hz source becomes one coalesced frame, not
                            // one SYN per packet.
                            while let Ok(next) = commands.try_recv() {
                                match next {
                                    HelperCommand::Apply(batch)
                                    | HelperCommand::ApplyNow(batch) => {
                                        pending_apply.extend(batch.events);
                                    }
                                    _ => break,
                                }
                            }
                            if !apply_pending(&mut helper, &mut pending_apply).await {
                                break;
                            }
                        }
                        Some(command) => {
                            if !apply_pending(&mut helper, &mut pending_apply).await {
                                break;
                            }
                            match command {
                                HelperCommand::ReleaseAll => {
                                    if helper.release_all().await.is_err() {
                                        break;
                                    }
                                }
                                HelperCommand::PrepareLocal => {
                                    if !captured {
                                        if let Err(err) = helper.prepare().await {
                                            tracing::debug!(%err, "helper prepare failed");
                                        }
                                    }
                                }
                                HelperCommand::GrabLocal => {
                                    capture_requested = true;
                                    match helper.grab().await {
                                        Ok(()) => {
                                            captured = true;
                                            tracing::info!("local capture grabbed");
                                            if events.is_none() {
                                                events = helper.take_events();
                                            }
                                            if events.is_none() {
                                                tracing::warn!(
                                                    "helper grab succeeded without an event stream"
                                                );
                                                break;
                                            }
                                        }
                                        Err(err) if helper_has_no_devices(&err) => {
                                            captured = false;
                                            capture_requested = false;
                                            let _ = node_events
                                                .send(Event::InputDevicesUnavailable)
                                                .await;
                                        }
                                        Err(err) if helper_is_prewarming(&err) => {
                                            captured = false;
                                        }
                                        Err(_) => break,
                                    }
                                }
                                HelperCommand::ReleaseLocal => {
                                    capture_requested = false;
                                    captured = false;
                                    if let Some(rx) = events.as_mut() {
                                        while rx.try_recv().is_ok() {}
                                    }
                                    if helper.release().await.is_err() {
                                        break;
                                    }
                                }
                                HelperCommand::ReleaseLocalAck(ack) => {
                                    capture_requested = false;
                                    captured = false;
                                    if let Some(rx) = events.as_mut() {
                                        while rx.try_recv().is_ok() {}
                                    }
                                    let ok = helper.release().await.is_ok();
                                    let _ = ack.send(ok);
                                    if !ok {
                                        break;
                                    }
                                }
                                HelperCommand::Shutdown => {
                                    let _ = helper.shutdown().await;
                                    return;
                                }
                                HelperCommand::Warp { side, along, generation, output, workspace, entry } => {
                                    let _ = node_events
                                        .send(Event::WarpStarted {
                                            generation,
                                        })
                                        .await;
                                    let warp_started = Instant::now();
                                    let warp_result = helper_warp(&mut helper, &side, along, output, workspace, entry).await;
                                    let _ = node_events
                                        .send(Event::WarpCompleted { generation })
                                        .await;
                                    if let Err(err) = warp_result {
                                        tracing::warn!(%err, "edge warp failed");
                                    } else {
                                        tracing::info!(
                                            elapsed_us = warp_started.elapsed().as_micros() as u64,
                                            side,
                                            "edge warp completed"
                                        );
                                    }
                                }
                                HelperCommand::Apply(_) => {}
                                HelperCommand::ApplyNow(batch) => {
                                    let batch = InputBatch {
                                        events: coalesce_pointer_events(batch.events),
                                        ..batch
                                    };
                                    if helper.apply_fast(&batch).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                        None => return,
                    }
                }
                command = critical.recv() => {
                    let Some(command) = command else { return; };
                    if !apply_pending(&mut helper, &mut pending_apply).await {
                        break;
                    }
                    let ok = match command {
                        HelperCommand::ReleaseAll => helper.release_all().await.is_ok(),
                        HelperCommand::ReleaseLocal => {
                            capture_requested = false;
                            captured = false;
                            if let Some(rx) = events.as_mut() {
                                while rx.try_recv().is_ok() {}
                            }
                            helper.release().await.is_ok()
                        }
                        HelperCommand::ReleaseLocalAck(ack) => {
                            capture_requested = false;
                            captured = false;
                            if let Some(rx) = events.as_mut() {
                                while rx.try_recv().is_ok() {}
                            }
                            let ok = helper.release().await.is_ok();
                            let _ = ack.send(ok);
                            ok
                        }
                        HelperCommand::PrepareLocal => {
                            if !captured {
                                if let Err(err) = helper.prepare().await {
                                    tracing::debug!(%err, "helper prepare failed");
                                }
                            }
                            true
                        }
                        HelperCommand::GrabLocal => {
                            capture_requested = true;
                            match helper.grab().await {
                                Ok(()) => {
                                    captured = true;
                                    if events.is_none() {
                                        events = helper.take_events();
                                    }
                                    events.is_some()
                                }
                                Err(err) if helper_has_no_devices(&err) => {
                                    captured = false;
                                    capture_requested = false;
                                    let _ = node_events
                                        .send(Event::InputDevicesUnavailable)
                                        .await;
                                    true
                                }
                                Err(err) if helper_is_prewarming(&err) => {
                                    captured = false;
                                    true
                                }
                                Err(_) => false,
                            }
                        }
                        HelperCommand::Shutdown => {
                            let _ = helper.shutdown().await;
                            false
                        }
                        HelperCommand::Warp { side, along, generation, output, workspace, entry } => {
                            let _ = node_events
                                .send(Event::WarpStarted {
                                    generation,
                                })
                                .await;
                            let warp_started = Instant::now();
                            let ok = helper_warp(&mut helper, &side, along, output, workspace, entry).await.is_ok();
                            let _ = node_events
                                .send(Event::WarpCompleted { generation })
                                .await;
                            tracing::info!(
                                elapsed_us = warp_started.elapsed().as_micros() as u64,
                                side,
                                "edge warp completed"
                            );
                            ok
                        }
                        HelperCommand::Apply(_) => true,
                        HelperCommand::ApplyNow(batch) => {
                            let batch = InputBatch {
                                events: coalesce_pointer_events(batch.events),
                                ..batch
                            };
                            helper.apply_fast(&batch).await.is_ok()
                        }
                    };
                    if !ok {
                        break;
                    }
                }
                event = async {
                    match events.as_mut() {
                        Some(events) => events.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match event {
                        Some(event) => {
                            // Local capture must never block the control
                            // path. If the node is temporarily behind, drop a
                            // pointer frame rather than delaying release/warp.
                            if input_tx.try_send(event).is_err() {
                                tracing::debug!("local input queue full; dropping frame");
                            }
                        }
                        None => break,
                    }
                }
                _ = regrab.tick(), if capture_requested && !captured => {
                    match helper.grab().await {
                        Ok(()) => {
                            captured = true;
                            if events.is_none() {
                                events = helper.take_events();
                            }
                            if events.is_some() {
                                tracing::info!("local input devices appeared; grabbing");
                            } else {
                                break;
                            }
                        }
                        Err(err) if helper_has_no_devices(&err) => {
                            capture_requested = false;
                            let _ = node_events.send(Event::InputDevicesUnavailable).await;
                        }
                        Err(err) => tracing::warn!(%err, "helper re-grab failed"),
                    }
                }
            }
        }
        tracing::warn!("helper connection lost; reconnecting");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn workspace_geometry(layout: &Arc<Mutex<Layout>>) -> (i32, i32, u16, u16) {
    let graph = layout.lock().expect("layout mutex");
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    for output in graph.outputs() {
        min_x = min_x.min(output.x);
        min_y = min_y.min(output.y);
        max_x = max_x.max(output.x + i32::from(output.width));
        max_y = max_y.max(output.y + i32::from(output.height));
    }
    if max_x <= min_x || max_y <= min_y {
        return (0, 0, 1920, 1080);
    }
    (
        min_x,
        min_y,
        (max_x - min_x).clamp(1, i32::from(u16::MAX)) as u16,
        (max_y - min_y).clamp(1, i32::from(u16::MAX)) as u16,
    )
}

fn output_rect(layout: &Arc<Mutex<Layout>>, output: u16) -> Option<(i32, i32, u16, u16)> {
    layout
        .lock()
        .expect("layout mutex")
        .outputs()
        .iter()
        .find(|candidate| candidate.id == output)
        .map(|output| (output.x, output.y, output.width, output.height))
}

fn warp_entry_position(side: &str, along: u16, width: u16, height: u16) -> Option<(i32, i32)> {
    const INSET: i32 = 8;
    let w = i32::from(width.max(2 * INSET as u16 + 1));
    let h = i32::from(height.max(2 * INSET as u16 + 1));
    let along = i32::from(along.min(1000));
    let position = |extent: i32| (along * extent / 1000).clamp(INSET, extent - INSET - 1);
    // Eight logical pixels stay clear of KWin's 1px edge trigger zone after
    // the 0..32767 rounding, and leave room at corners.
    Some(match side {
        "right" => (INSET, position(h)),
        "left" => (w - INSET - 1, position(h)),
        "top" => (position(w), h - INSET - 1),
        "bottom" => (position(w), INSET),
        _ => return None,
    })
}

fn absolute_warp_position(
    side: &str,
    along: u16,
    output: (i32, i32, u16, u16),
    workspace: (i32, i32, u16, u16),
    entry: Option<(i32, i32)>,
) -> Option<(i32, i32)> {
    const MAX: i32 = 32_767;
    let (output_x, output_y, output_width, output_height) = output;
    let (workspace_x, workspace_y, workspace_width, workspace_height) = workspace;
    let (x, y) = match entry {
        Some(entry) => (
            entry.0.clamp(0, i32::from(output_width.max(1)) - 1),
            entry.1.clamp(0, i32::from(output_height.max(1)) - 1),
        ),
        None => warp_entry_position(side, along, output_width, output_height)?,
    };
    let global_x = output_x + x - workspace_x;
    let global_y = output_y + y - workspace_y;
    let w = i32::from(workspace_width.max(17) - 1);
    let h = i32::from(workspace_height.max(17) - 1);
    Some((
        (global_x * MAX / w).clamp(0, MAX),
        (global_y * MAX / h).clamp(0, MAX),
    ))
}

fn relative_warp_slam(side: &str) -> Option<(i32, i32)> {
    Some(match side {
        "right" => (-32_767, 0),
        "left" => (32_767, 0),
        "top" => (0, 32_767),
        "bottom" => (0, -32_767),
        _ => return None,
    })
}

async fn helper_warp(
    helper: &mut HelperClient,
    side: &str,
    along: u16,
    output: (i32, i32, u16, u16),
    workspace: (i32, i32, u16, u16),
    entry: Option<(i32, i32)>,
) -> std::io::Result<()> {
    let Some((abs_x, abs_y)) = absolute_warp_position(side, along, output, workspace, entry) else {
        return Ok(());
    };
    let result = helper
        .apply(&InputBatch {
            epoch: 0,
            seq: 0,
            events: vec![
                InputEvent {
                    kind: 3,
                    code: 0,
                    value: abs_x,
                },
                InputEvent {
                    kind: 3,
                    code: 1,
                    value: abs_y,
                },
                InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                },
            ],
        })
        .await;
    if result.is_err() {
        // Last-resort fallback: the relative pointer is always available, so
        // slam it into the requested target edge. This loses the along-edge
        // position but keeps the handoff usable without an ABS device.
        let Some((dx, dy)) = relative_warp_slam(side) else {
            return Ok(());
        };
        helper
            .apply(&InputBatch {
                epoch: 0,
                seq: 0,
                events: vec![
                    InputEvent {
                        kind: 2,
                        code: 0,
                        value: dx,
                    },
                    InputEvent {
                        kind: 2,
                        code: 1,
                        value: dy,
                    },
                    InputEvent {
                        kind: 0,
                        code: 0,
                        value: 0,
                    },
                ],
            })
            .await?;
    }
    Ok(())
}

async fn send_helper(helper: &Option<HelperHandle>, command: HelperCommand) -> bool {
    let Some(helper) = helper else {
        return false;
    };
    // The main loop must never block on a full helper queue: a helper
    // restart or a burst of input would otherwise stall focus handling.
    // Focus/edge commands use an unbounded critical queue; input batches
    // are droppable and must never delay those commands.
    match command {
        HelperCommand::Apply(batch) => {
            let has_key = batch.events.iter().any(|event| event.kind == 1);
            if helper.apply.try_send(HelperCommand::Apply(batch)).is_err() {
                if has_key {
                    // A dropped key event can leave a key/button down.
                    let _ = helper.critical.send(HelperCommand::ReleaseAll);
                } else {
                    // Pure pointer motion is safely droppable; releasing
                    // keys on every overloaded mouse frame caused visible
                    // stutter in normal use.
                    tracing::debug!("input queue full; dropping pointer batch");
                }
                false
            } else {
                true
            }
        }
        // Warp is the handoff critical path. Keep it out of the FIFO so
        // queued approach/prepare work cannot delay it by a second. The
        // queue is bounded: a peer alternating sides must not grow it
        // without limit.
        warp @ HelperCommand::Warp { .. } => {
            if helper.warp.try_send(warp).is_err() {
                tracing::warn!("warp queue full; dropping warp");
                false
            } else {
                true
            }
        }
        command => helper.critical.send(command).is_ok(),
    }
}

async fn set_local_capture(
    helper: &Option<HelperHandle>,
    capture: &mut bool,
    desired: bool,
    enabled: bool,
) {
    let desired = desired && enabled;
    if desired && !*capture {
        send_helper(helper, HelperCommand::GrabLocal).await;
        *capture = true;
    } else if !desired && *capture {
        send_helper(helper, HelperCommand::ReleaseAll).await;
        send_helper(helper, HelperCommand::ReleaseLocal).await;
        *capture = false;
    }
}

struct FocusClaim {
    takeover: bool,
    guarded: bool,
    direct_edge: bool,
    stale_owner_claim: bool,
    from_current_owner: bool,
    incoming: u64,
    generation: u64,
    owner_before_focus: bool,
}

fn adopt_focus_claim(claim: FocusClaim) -> bool {
    (claim.takeover || !claim.guarded || claim.direct_edge)
        && !claim.stale_owner_claim
        && (claim.takeover
            || claim.from_current_owner
            || claim.direct_edge
            || claim.incoming > claim.generation
            || (claim.incoming == claim.generation && claim.owner_before_focus))
}

fn next_generation(current: u64) -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    current.max(now).saturating_add(1)
}

fn parse_peer(text: &str) -> Option<PeerId> {
    if text.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    for (index, slot) in id.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(PeerId(id))
}

#[allow(clippy::too_many_arguments)]
async fn serve_control(
    socket: PathBuf,
    control_group: Option<String>,
    allowed_uid: u32,
    status: Arc<Mutex<Status>>,
    layout: Arc<Mutex<Layout>>,
    layout_path: PathBuf,
    pairing: Arc<PairingService>,
    events: mpsc::Sender<Event>,
) {
    if let Some(parent) = socket.parent() {
        let _ = fs::create_dir_all(parent);
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o755));
    }
    let _ = fs::remove_file(&socket);
    let listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(err) => {
            tracing::error!(%err, "control socket bind failed");
            return;
        }
    };
    let mode = if control_group.is_some() {
        0o660
    } else {
        0o600
    };
    let _ = fs::set_permissions(&socket, fs::Permissions::from_mode(mode));
    if let Some(group) = control_group.as_deref() {
        if let Some(gid) = gid_for_name(group) {
            let _ = std::os::unix::fs::chown(&socket, None, Some(gid));
        }
    }
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(%err, "control accept failed");
                continue;
            }
        };
        let Ok(cred) = stream.peer_cred() else {
            continue;
        };
        if cred.uid() != 0 && cred.uid() != allowed_uid {
            tracing::warn!(uid = cred.uid(), "control uid rejected");
            continue;
        }
        let status = status.clone();
        let layout = layout.clone();
        let layout_path = layout_path.clone();
        let pairing = pairing.clone();
        let events = events.clone();
        tokio::spawn(async move {
            if let Err(err) =
                handle_control(stream, status, layout, layout_path, pairing, events).await
            {
                tracing::debug!(%err, "control connection failed");
            }
        });
    }
}

async fn handle_control(
    stream: UnixStream,
    status: Arc<Mutex<Status>>,
    layout: Arc<Mutex<Layout>>,
    layout_path: PathBuf,
    pairing: Arc<PairingService>,
    events: mpsc::Sender<Event>,
) -> io::Result<()> {
    // Keep the control connection alive. The desktop bridge deliberately uses
    // one long-lived socket for Approach/Edge; closing after one request made
    // every edge hint pay a reconnect.
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        if line.len() > 64 * 1024 {
            write_reply(&mut write, &Reply::error("command too large")).await?;
            return Ok(());
        }
        let command: Command = match serde_json::from_str(line.trim()) {
            Ok(command) => command,
            Err(err) => {
                write_reply(&mut write, &Reply::error(format!("invalid command: {err}"))).await?;
                return Ok(());
            }
        };
        let reply = match command {
            Command::Status => Reply::ok("status", status.lock().ok().map(|status| status.clone())),
            Command::PairStart { listen } => pairing.start(listen.as_deref()).await,
            Command::PairConnect {
                connect,
                code,
                name,
            } => pairing.connect(&connect, &code, name.as_deref()).await,
            Command::PairCancel => {
                pairing.cancel().await;
                Reply::ok("pairing cancelled", pairing.snapshot())
            }
            Command::ReportOutputs { outputs } => {
                let mut graph = layout.lock().expect("layout mutex");
                if graph.outputs() == outputs.as_slice() {
                    // KWin can re-report identical geometry on cursor movement.
                    // Do not bump the revision or synchronously rewrite disk.
                    Reply::ok("outputs unchanged", None)
                } else {
                    let edges = remap_output_edges(&outputs, graph.edges());
                    match graph.set(outputs, edges) {
                        Ok(()) => {
                            let announcement = graph.announcement();
                            let _ = persist_layout(&layout_path, &announcement);
                            if let Ok(mut status) = status.lock() {
                                status.layout_revision = Some(announcement.revision);
                                status.layout = Some(announcement.clone());
                            }
                            let _ = events.try_send(Event::OutputsReported {
                                revision: announcement.revision,
                                outputs: announcement.outputs,
                            });
                            Reply::ok("outputs updated", None)
                        }
                        Err(err) => Reply::error(format!("outputs rejected: {err:?}")),
                    }
                }
            }
            Command::Layout { announce } => {
                let mut graph = layout.lock().expect("layout mutex");
                match graph.set(announce.outputs, announce.edges) {
                    Ok(()) => {
                        let announcement = graph.announcement();
                        if let Err(err) = persist_layout(&layout_path, &announcement) {
                            Reply::error(format!("layout not persisted: {err}"))
                        } else {
                            if let Ok(mut status) = status.lock() {
                                status.layout_revision = Some(announcement.revision);
                                status.layout = Some(announcement);
                            }
                            Reply::ok(format!("layout revision {}", graph.revision()), None)
                        }
                    }
                    Err(err) => Reply::error(format!("layout rejected: {err:?}")),
                }
            }
            Command::NetworkCreate { name } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::NetworkCreate { name, reply: tx })
                    .await
                    .is_err()
                {
                    Reply::error("daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
                }
            }
            Command::NetworkActivate { id } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::NetworkActivate { id, reply: tx })
                    .await
                    .is_err()
                {
                    Reply::error("daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
                }
            }
            Command::NetworkLeave { network } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::NetworkLeave { network, reply: tx })
                    .await
                    .is_err()
                {
                    Reply::error("daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
                }
            }
            Command::NetworkClose { network } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::NetworkClose { network, reply: tx })
                    .await
                    .is_err()
                {
                    Reply::error("daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
                }
            }
            Command::SetTopology { topology } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::SetTopology {
                        topology,
                        reply: tx,
                    })
                    .await
                    .is_err()
                {
                    Reply::error("daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
                }
            }
            Command::TakeFocus => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::TakeFocus { reply: tx }).await.is_err() {
                    Reply::error("daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
                }
            }
            Command::Reconnect => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::Reconnect { reply: tx }).await.is_err() {
                    Reply::error("daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
                }
            }
            Command::Suspend => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::Suspend { reply: tx }).await.is_err() {
                    Reply::error("daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
                }
            }
            Command::Resume => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::Resume { reply: tx }).await.is_err() {
                    Reply::error("daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
                }
            }
            Command::Shutdown => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::Shutdown { reply: tx }).await.is_err() {
                    Reply::error("daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
                }
            }
            Command::EdgePrepare => {
                let _ = events.send(Event::EdgePrepare).await;
                Reply::ok("edge approach acknowledged", None)
            }
            command @ Command::Edge { .. } => {
                let (side, along) = match (command.side(), command.along()) {
                    (Some(side), Some(along)) => (side, along),
                    _ => {
                        write_reply(&mut write, &Reply::error("invalid edge hint")).await?;
                        return Ok(());
                    }
                };
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::Edge {
                        output: command.output(),
                        side,
                        along,
                        reply: tx,
                    })
                    .await
                    .is_err()
                {
                    Reply::error("daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
                }
            }
        };
        write_reply(&mut write, &reply).await?;
    }
}

async fn write_reply<W: tokio::io::AsyncWrite + Unpin>(
    stream: &mut W,
    reply: &Reply,
) -> io::Result<()> {
    let mut line = serde_json::to_vec(reply).map_err(io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line).await?;
    stream.flush().await
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
    let args = Args::parse();
    run(args).await
}

async fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let paths = match (&args.config_dir, &args.runtime_dir) {
        (Some(config), Some(runtime)) => Paths::from_dirs(config, runtime),
        (None, None) => Paths::from_env()?,
        _ => return Err("--config-dir and --runtime-dir must be used together".into()),
    };
    fs::create_dir_all(&paths.config_dir)?;
    let _ = fs::set_permissions(&paths.config_dir, fs::Permissions::from_mode(0o700));
    fs::create_dir_all(&paths.runtime_dir)?;
    let identity = Arc::new(Identity::load_or_create(&paths.config_dir)?);
    let store = Arc::new(Mutex::new(PeerStore::load(paths.peers_path())?));
    let layout_path = paths.layout_path();
    let layout = Arc::new(Mutex::new(load_layout(&layout_path)));
    let local = identity.peer_id();
    let daemon_uid = libc_getuid();
    let uid = args.target_uid.unwrap_or(daemon_uid);
    let name = args
        .name
        .clone()
        .unwrap_or_else(|| std::env::var("HOSTNAME").unwrap_or_else(|_| "limina".to_owned()));
    let mut network_state = NetworkState::load(NetworkStore::load(paths.networks_path())?, local)?;
    {
        let peers = store.lock().expect("peer store mutex");
        if network_state.store().is_empty() && peers.iter().next().is_some() {
            let legacy_layout = layout.lock().expect("layout mutex").announcement();
            network_state.migrate_legacy(&peers, Some(&legacy_layout))?;
        }
    }
    if let Some(topology) = network_state.topology() {
        let announcement = topology.local_layout(local);
        let _ = layout.lock().expect("layout mutex").apply(announcement);
    }
    network_state.set_local_name(&name);
    let network_state = Arc::new(Mutex::new(network_state));
    let initial_peers = peer_views(&store.lock().expect("peer store mutex"), &HashSet::new());
    let initial_layout = layout.lock().expect("layout mutex").announcement();
    let (initial_active, initial_networks, initial_topology) = {
        let state = network_state.lock().expect("network state mutex");
        let active = state.active().map(ToOwned::to_owned);
        let networks = network_views(state.store(), &store, &HashSet::new(), active.as_deref());
        let topology = state.topology().map(|topology| topology.announcement());
        (active, networks, topology)
    };
    let status = Arc::new(Mutex::new(Status {
        role: "node".to_owned(),
        local_peer_id: hex(&local.0),
        mode: "Focus: self".to_owned(),
        lock: "Unknown".to_owned(),
        peer: None,
        epoch: 0,
        enabled: false,
        connected: false,
        armed: false,
        arm_required: false,
        layout_revision: Some(initial_layout.revision),
        session_target: None,
        auto_enable: true,
        remote_unlock: false,
        require_arm: false,
        seat: "seat0".to_owned(),
        peers: initial_peers,
        layout: Some(initial_layout),
        active_network: initial_active,
        networks: initial_networks,
        topology: initial_topology,
        peer_outputs: Vec::new(),
        pairing_active: false,
        pairing: None,
        pairing_error: None,
        pairing_result: None,
    }));
    let (events_tx, mut events_rx) = mpsc::channel::<Event>(CONTROL_CHANNEL);
    let mut peer_outputs: HashMap<PeerId, (u64, Vec<OutputAnnounce>)> = HashMap::new();
    {
        let (revision, outputs) = local_outputs(&layout);
        peer_outputs.insert(local, (revision, outputs));
        publish_peer_outputs(&status, &peer_outputs);
    }
    let pairing = Arc::new(PairingService {
        identity: identity.clone(),
        store: store.clone(),
        status: status.clone(),
        layout: layout.clone(),
        layout_path: layout_path.clone(),
        local,
        default_listen: args.pair_listen.clone(),
        session_port: args
            .listen
            .parse::<std::net::SocketAddr>()
            .map(|a| a.port())
            .unwrap_or(SESSION_PORT),
        task: Arc::new(Mutex::new(None)),
        events: events_tx.clone(),
        operation: Arc::new(tokio::sync::Mutex::new(())),
        networks: network_state.clone(),
        local_name: name.clone(),
    });
    let socket = args
        .control_socket
        .clone()
        .unwrap_or_else(|| paths.runtime_dir.join("control.sock"));
    tokio::spawn(serve_control(
        socket,
        args.control_group.clone(),
        uid,
        status.clone(),
        layout.clone(),
        layout_path.clone(),
        pairing.clone(),
        events_tx.clone(),
    ));

    let listen: std::net::SocketAddr = args.listen.parse()?;
    if args.discovery {
        let pair_port = args
            .pair_listen
            .parse::<std::net::SocketAddr>()
            .map(|address| address.port())
            .unwrap_or(7382);
        let announcement = limina_discovery::Announcement::new(
            identity.peer_id(),
            Role::Controlled,
            name.clone(),
            listen.port(),
        )
        .with_pair_port(pair_port);
        match limina_discovery::bind(limina_discovery::DISCOVERY_PORT).await {
            Ok(socket) => {
                tokio::spawn(async move {
                    if let Err(err) = limina_discovery::serve(socket, announcement).await {
                        tracing::warn!(%err, "discovery responder stopped");
                    }
                });
            }
            Err(err) => tracing::warn!(%err, "discovery port unavailable"),
        }
    }
    let active_network_for_mesh = network_state
        .lock()
        .expect("network state mutex")
        .active()
        .unwrap_or("__inactive__")
        .to_owned();
    let (mesh_tx, mut mesh_rx) = mpsc::channel::<MeshEvent>(1024);
    let mesh: MeshHandle = start_mesh(
        identity.clone(),
        name.clone(),
        active_network_for_mesh.clone(),
        store.clone(),
        listen,
        args.udp_port,
        args.udp_advertise_port,
        mesh_tx,
    )
    .await?;

    let (input_tx, mut input_rx) = mpsc::channel::<InputEvent>(1024);
    let (helper_tx, helper_rx) = mpsc::channel::<HelperCommand>(1024);
    let (helper_critical_tx, helper_critical_rx) = mpsc::unbounded_channel::<HelperCommand>();
    let (helper_warp_tx, helper_warp_rx) = mpsc::channel::<HelperCommand>(4);
    let helper = if args.dry_run_input {
        None
    } else if let Some(path) = args.helper_socket.clone() {
        let input_tx = input_tx.clone();
        tokio::spawn(helper_loop(
            path,
            input_tx,
            helper_rx,
            helper_critical_rx,
            helper_warp_rx,
            events_tx.clone(),
        ));
        Some(HelperHandle {
            apply: helper_tx,
            critical: helper_critical_tx,
            warp: helper_warp_tx,
        })
    } else {
        None
    };

    // Keep the input sender alive even with no helper; otherwise the receiver
    // becomes permanently ready with None and can starve the focus timers.
    let _input_keepalive = input_tx;
    let mut focus = local;
    let focus_generation_path = paths.config_dir.join("focus.generation");
    let mut generation = fs::read_to_string(&focus_generation_path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0u64);
    let mut focus_initialized = false;
    let mut force_focus_takeover = false;
    let mut connected: HashSet<PeerId> = HashSet::new();
    let mut seq = 0u32;
    let mut pending: Vec<InputEvent> = Vec::new();
    let mut last_input: HashMap<PeerId, (u32, u32)> = HashMap::new();
    let mut watchdog = tokio::time::interval(Duration::from_secs(5));
    let mut focus_announce = tokio::time::interval(Duration::from_millis(200));
    let mut outputs_announce = tokio::time::interval(Duration::from_secs(5));
    outputs_announce.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut edge_suppressed_until: Option<Instant> = None;
    let mut last_warp: Option<(Instant, String)> = None;
    let mut warp_pending = false;
    let mut deferred_pointer: Vec<InputEvent> = Vec::new();
    let mut early_pointer: Vec<(u32, Instant, Vec<InputEvent>)> = Vec::new();
    let mut focus_guard_until: Option<Instant> = None;
    let mut focus_hotkey = FocusHotkey::default();
    // Safe boot state: no capture and no forwarding until the user explicitly
    // presses Resume. This prevents a headless/background daemon from stealing
    // input before the GUI exists.
    let mut session_enabled = false;
    let mut local_capture = false;
    let mut shutdown_requested = false;

    loop {
        tokio::select! {
            _ = watchdog.tick() => {
                let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
            }
            _ = focus_announce.tick() => {
                early_pointer.retain(|(_, at, _)| at.elapsed() < Duration::from_millis(100));
                mesh.broadcast(focus_message(focus, generation, None, 0, 0)).await;
            }
            _ = outputs_announce.tick() => {
                let (revision, outputs) = local_outputs(&layout);
                mesh.broadcast(MeshMessage::Outputs {
                    peer: hex(&local.0),
                    revision,
                    outputs,
                })
                .await;
            }
            event = events_rx.recv() => {
                let Some(event) = event else { break; };
                match event {
                    Event::EdgePrepare => {
                        if warp_pending
                            || edge_suppressed_until.is_some_and(|until| Instant::now() < until)
                        {
                            continue;
                        }
                        if session_enabled && focus == local {
                            let active = network_state
                                .lock()
                                .expect("network state mutex")
                                .active()
                                .is_some();
                            if active {
                                tracing::info!("edge approach: preparing local devices");
                                send_helper(&helper, HelperCommand::PrepareLocal).await;
                            }
                        }
                    }
                    Event::InputDevicesUnavailable => {
                        // Stop the 15s regrab loop from repeatedly scanning an
                        // input-less machine. A later focus transition will
                        // request capture again if devices appear.
                        local_capture = false;
                    }
                    Event::WarpStarted { generation: warp_generation } => {
                        // Suppress only the side the warp lands on, briefly.
                        // Resetting three times for 120ms made rapid return
                        // crossings hit a locked edge.
                        if focus == local && warp_generation == generation as u32 {
                            // Suppress every edge on the target briefly. At a
                            // corner the compositor may report the
                            // perpendicular edge first, so suppressing only
                            // the side opposite the source is not enough.
                            edge_suppressed_until =
                                Some(Instant::now() + Duration::from_millis(80));
                        }
                    }
                    Event::WarpCompleted { generation: warp_generation } => {
                        if focus == local && warp_generation == generation as u32 {
                            warp_pending = false;
                            if !deferred_pointer.is_empty() {
                                let events = std::mem::take(&mut deferred_pointer);
                                send_helper(
                                    &helper,
                                    HelperCommand::ApplyNow(InputBatch {
                                        epoch: generation as u32,
                                        seq: 0,
                                        events,
                                    }),
                                )
                                .await;
                            }
                        }
                    }
                    Event::Edge { output, side, along, reply } => {
                        let edge_started = Instant::now();
                        if !session_enabled {
                            let _ = reply.send(Reply::error("capture is suspended"));
                            continue;
                        }
                        if edge_suppressed_until.is_some_and(|until| Instant::now() < until) {
                            let _ = reply.send(Reply::error("entry edge suppressed"));
                            continue;
                        }
                        if focus != local {
                            let _ = reply.send(Reply::error("this node does not hold focus"));
                            continue;
                        }
                        let target = layout
                            .lock()
                            .expect("layout mutex")
                            .resolve(output, side);
                        let Some((target, target_output)) = target else {
                            let _ = reply.send(Reply::error("no peer on that edge"));
                            continue;
                        };
                        if target == local || !connected.contains(&target) {
                            let _ = reply.send(Reply::error("edge peer is not connected"));
                            continue;
                        }
                        // A new outgoing edge invalidates any warp still in
                        // flight for the old direction.
                        warp_pending = false;
                        deferred_pointer.clear();
                        // Input already queued before the handoff belongs to
                        // the old local cursor. Forwarding it after warp makes
                        // the target overshoot and can immediately re-trigger
                        // the entry edge; drop the stale frames.
                        pending.clear();
                        while input_rx.try_recv().is_ok() {}
                        let (source_x, source_y, aligned) = {
                            let state = network_state
                                .lock()
                                .expect("network state mutex");
                            state
                                .topology()
                                .and_then(|topology| {
                                    topology
                                        .nodes()
                                        .iter()
                                        .find(|node| node.peer == local)
                                        .map(|node| (node.x, node.y, topology.aligned()))
                                })
                                .unwrap_or((0, 0, false))
                        };
                        let source_output =
                            output_rect(&layout, output).unwrap_or_else(|| workspace_geometry(&layout));
                        let local_x = i32::from(along.min(1000))
                            * i32::from(source_output.2)
                            / 1000;
                        let local_y = i32::from(along.min(1000))
                            * i32::from(source_output.3)
                            / 1000;
                        let global_x = source_x + source_output.0 + local_x;
                        let global_y = source_y + source_output.1 + local_y;
                        focus = target;
                        generation = next_generation(generation);
                        focus_guard_until = Some(Instant::now() + Duration::from_millis(40));
                        let message = focus_message_with(
                            focus,
                            generation,
                            Some(side),
                            along,
                            target_output,
                            global_x,
                            global_y,
                            aligned,
                            false,
                        );
                        mesh.broadcast(message).await;
                        send_helper(&helper, HelperCommand::ReleaseAll).await;
                        set_local_capture(&helper, &mut local_capture, true, session_enabled).await;
                        set_focus(&status, focus, generation, local, &focus_generation_path);
                        tracing::info!(
                            elapsed_us = edge_started.elapsed().as_micros() as u64,
                            side = side.as_str(),
                            "edge switch completed"
                        );
                        let _ = reply.send(Reply::ok("focus moved", None));
                    }
                    Event::OutputsReported { revision, outputs } => {
                        peer_outputs.insert(local, (revision, outputs.clone()));
                        publish_peer_outputs(&status, &peer_outputs);
                        mesh.broadcast(MeshMessage::Outputs {
                            peer: hex(&local.0),
                            revision,
                            outputs,
                        })
                        .await;
                    }
                    Event::PairDone => mesh.reload(),
                    Event::PeerPaired {
                        peer,
                        network,
                        inviter,
                    } => {
                        tracing::info!(peer=%hex(&peer.0), %network, inviter, "peer paired event");
                        if inviter {
                            // Pairing may finish after the operator switched
                            // networks. Do not touch the new active network.
                            let active = network_state
                                .lock()
                                .expect("network state mutex")
                                .active()
                                .map(ToOwned::to_owned);
                            if active.as_deref() == Some(network.as_str()) {
                                if mesh.network() != network {
                                    mesh.set_network(network.clone());
                                    mesh.reconnect();
                                }
                                if let Some(snapshot) = build_snapshot(
                                    &network_state,
                                    &store,
                                    local,
                                    &name,
                                    identity.tls().cert_der(),
                                ) {
                                    mesh.broadcast(snapshot.clone()).await;
                                    mesh.send(peer, snapshot).await;
                                }
                            }
                        } else {
                            let active = network_state
                                .lock()
                                .expect("network state mutex")
                                .active()
                                .map(ToOwned::to_owned);
                            if active.as_deref() == Some(network.as_str())
                                && mesh.network() != network
                            {
                                mesh.set_network(network.clone());
                                mesh.reconnect();
                            }
                        }
                        refresh_network_status(
                            &status,
                            &network_state,
                            &store,
                            &connected,
                        );
                        sync_layout_from_topology(
                            &network_state,
                            &layout,
                            &layout_path,
                            &status,
                            local,
                        );
                    }
                    Event::NetworkPrepared { id } => {
                        let active = network_state
                            .lock()
                            .expect("network state mutex")
                            .active()
                            .map(ToOwned::to_owned);
                        if active.as_deref() == Some(id.as_str()) {
                            if mesh.network() != id {
                                force_focus_takeover = true;
                                mesh.set_network(id.clone());
                                mesh.reconnect();
                                connected.clear();
                            }
                            refresh_network_status(
                                &status,
                                &network_state,
                                &store,
                                &connected,
                            );
                            sync_layout_from_topology(
                                &network_state,
                                &layout,
                                &layout_path,
                                &status,
                                local,
                            );
                        }
                    }
                    Event::NetworkCreate { name, reply } => {
                        let name = name.unwrap_or_else(|| {
                            format!("Network {}", network_state
                                .lock()
                                .expect("network state mutex")
                                .store()
                                .iter()
                                .count() + 1)
                        });
                        let created = network_state
                            .lock()
                            .expect("network state mutex")
                            .create(&name);
                        match created {
                            Ok((id, active)) => {
                                if active {
                                    mesh.set_network(id.clone());
                                    mesh.reconnect();
                                }
                                refresh_network_status(
                                    &status,
                                    &network_state,
                                    &store,
                                    &connected,
                                );
                                sync_layout_from_topology(
                                    &network_state,
                                    &layout,
                                    &layout_path,
                                    &status,
                                    local,
                                );
                                let _ = reply.send(Reply::ok(
                                    if active {
                                        format!("network {name} created and active")
                                    } else {
                                        format!("network {name} created inactive")
                                    },
                                    None,
                                ));
                            }
                            Err(err) => {
                                let _ = reply.send(Reply::error(err.to_string()));
                            }
                        }
                    }
                    Event::NetworkActivate { id, reply } => {
                        let already_active = network_state
                            .lock()
                            .expect("network state mutex")
                            .active()
                            .map(ToOwned::to_owned)
                            == Some(id.clone());
                        if already_active {
                            let _ = reply.send(Reply::ok("network already active", None));
                            continue;
                        }
                        session_enabled = false;
                        if let Ok(mut status) = status.lock() {
                            status.enabled = false;
                        }
                        send_helper(&helper, HelperCommand::ReleaseAll).await;
                        send_helper(&helper, HelperCommand::ReleaseLocal).await;
                        local_capture = false;
                        focus = local;
                        generation = takeover_generation(generation);
                        set_focus(&status, local, generation, local, &focus_generation_path);
                        let activated = {
                            let mut state =
                                network_state.lock().expect("network state mutex");
                            state.activate(&id)
                        };
                        match activated {
                            Ok(()) => {
                                force_focus_takeover = true;
                                mesh.set_network(id.clone());
                                mesh.reconnect();
                                connected.clear();
                                last_input.clear();
                                refresh_network_status(
                                    &status,
                                    &network_state,
                                    &store,
                                    &connected,
                                );
                                sync_layout_from_topology(
                                    &network_state,
                                    &layout,
                                    &layout_path,
                                    &status,
                                    local,
                                );
                                let _ = reply.send(Reply::ok(
                                    format!("network {id} activated"),
                                    None,
                                ));
                            }
                            Err(err) => {
                                let _ = reply.send(Reply::error(err.to_string()));
                            }
                        }
                    }
                    Event::NetworkLeave { network, reply } => {
                        let active = network_state
                            .lock()
                            .expect("network state mutex")
                            .active()
                            .map(ToOwned::to_owned);
                        if active.as_deref() != Some(network.as_str()) {
                            let _ = reply.send(Reply::error(
                                "requested network is no longer active",
                            ));
                            continue;
                        }
                        let epoch = network_state
                            .lock()
                            .expect("network state mutex")
                            .store()
                            .get(&network)
                            .map(|record| record.membership_epoch)
                            .unwrap_or(1);
                        mesh.broadcast(MeshMessage::NetworkMemberLeft {
                            network: network.clone(),
                            epoch,
                            peer: hex(&local.0),
                        })
                        .await;
                        session_enabled = false;
                        if let Ok(mut status) = status.lock() {
                            status.enabled = false;
                        }
                        send_helper(&helper, HelperCommand::ReleaseAll).await;
                        send_helper(&helper, HelperCommand::ReleaseLocal).await;
                        local_capture = false;
                        focus = local;
                        generation = takeover_generation(generation);
                        set_focus(&status, local, generation, local, &focus_generation_path);
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        let _ = network_state
                            .lock()
                            .expect("network state mutex")
                            .leave_active();
                        {
                            let mut store = store.lock().expect("peer store mutex");
                            let _ = store.remove_network(&network);
                        }
                        connected.clear();
                        last_input.clear();
                        mesh.set_network("__inactive__");
                        mesh.reconnect();
                        refresh_network_status(
                            &status,
                            &network_state,
                            &store,
                            &connected,
                        );
                        let _ = reply.send(Reply::ok(
                            format!("left network {network}"),
                            None,
                        ));
                    }
                    Event::NetworkClose { network, reply } => {
                        let active = network_state
                            .lock()
                            .expect("network state mutex")
                            .active()
                            .map(ToOwned::to_owned);
                        if active.as_deref() != Some(network.as_str()) {
                            let _ = reply.send(Reply::error(
                                "requested network is no longer active",
                            ));
                            continue;
                        }
                        let epoch = network_state
                            .lock()
                            .expect("network state mutex")
                            .store()
                            .get(&network)
                            .map(|record| record.membership_epoch + 1)
                            .unwrap_or(2);
                        mesh.broadcast(MeshMessage::NetworkClosed {
                            network: network.clone(),
                            epoch,
                            by: hex(&local.0),
                        })
                        .await;
                        session_enabled = false;
                        if let Ok(mut status) = status.lock() {
                            status.enabled = false;
                        }
                        send_helper(&helper, HelperCommand::ReleaseAll).await;
                        send_helper(&helper, HelperCommand::ReleaseLocal).await;
                        local_capture = false;
                        focus = local;
                        generation = takeover_generation(generation);
                        set_focus(&status, local, generation, local, &focus_generation_path);
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        let _ = network_state
                            .lock()
                            .expect("network state mutex")
                            .close_active(epoch);
                        {
                            let mut store = store.lock().expect("peer store mutex");
                            let _ = store.remove_network(&network);
                        }
                        connected.clear();
                        last_input.clear();
                        mesh.set_network("__inactive__");
                        mesh.reconnect();
                        refresh_network_status(
                            &status,
                            &network_state,
                            &store,
                            &connected,
                        );
                        let _ = reply.send(Reply::ok(
                            format!("network {network} closed"),
                            None,
                        ));
                    }
                    Event::SetTopology { topology, reply } => {
                        let active = network_state
                            .lock()
                            .expect("network state mutex")
                            .active()
                            .map(ToOwned::to_owned);
                        let Some(network) = active else {
                            let _ = reply.send(Reply::error("no active network"));
                            continue;
                        };
                        let allowed: std::collections::HashSet<PeerId> = {
                            let store = store.lock().expect("peer store mutex");
                            std::iter::once(local)
                                .chain(store.iter_network(&network).map(|peer| peer.peer_id))
                                .collect()
                        };
                        let nodes: std::collections::HashSet<PeerId> =
                            topology.nodes.iter().map(|node| node.peer).collect();
                        if nodes != allowed {
                            let _ = reply.send(Reply::error(
                                "topology must include exactly the active network members",
                            ));
                            continue;
                        }
                        let mut topology = topology;
                        topology.author = local;
                        let current_revision = network_state
                            .lock()
                            .expect("network state mutex")
                            .topology()
                            .map(|graph| graph.revision())
                            .unwrap_or(0);
                        if topology.revision <= current_revision {
                            topology.revision = current_revision.saturating_add(1);
                        }
                        let stored = {
                            let mut state =
                                network_state.lock().expect("network state mutex");
                            state.replace_topology(topology.clone())
                        };
                        match stored {
                            Ok(()) => {
                                mesh.broadcast(MeshMessage::Topology {
                                    network: network.clone(),
                                    topology,
                                })
                                .await;
                                refresh_network_status(
                                    &status,
                                    &network_state,
                                    &store,
                                    &connected,
                                );
                                sync_layout_from_topology(
                                    &network_state,
                                    &layout,
                                    &layout_path,
                                    &status,
                                    local,
                                );
                                let _ = reply.send(Reply::ok("topology updated", None));
                            }
                            Err(err) => {
                                let _ = reply.send(Reply::error(err.to_string()));
                            }
                        }
                    }
                    Event::Reconnect { reply } => {
                        force_focus_takeover = true;
                        connected.clear();
                        last_input.clear();
                        focus = local;
                        generation = takeover_generation(generation);
                        set_focus(&status, local, generation, local, &focus_generation_path);
                        send_helper(&helper, HelperCommand::ReleaseAll).await;
                        local_capture = false;
                        mesh.reconnect();
                        refresh_network_status(
                            &status,
                            &network_state,
                            &store,
                            &connected,
                        );
                        let _ = reply.send(Reply::ok("mesh reconnect requested", None));
                    }
                    Event::Suspend { reply } => {
                        if !session_enabled {
                            let _ = reply.send(Reply::ok("capture already suspended", None));
                            continue;
                        }
                        session_enabled = false;
                        if let Ok(mut status) = status.lock() {
                            status.enabled = false;
                        }
                        // Release injected keys/buttons before dropping the
                        // grab, then release the physical devices. Both use the
                        // critical FIFO so a queued Apply cannot re-press a key.
                        send_helper(&helper, HelperCommand::ReleaseAll).await;
                        if helper.is_some() {
                            let (ack_tx, ack_rx) = oneshot::channel();
                            send_helper(&helper, HelperCommand::ReleaseLocalAck(ack_tx)).await;
                            let _ = tokio::time::timeout(Duration::from_millis(250), ack_rx).await;
                        } else {
                            send_helper(&helper, HelperCommand::ReleaseLocal).await;
                        }
                        local_capture = false;
                        focus_hotkey = FocusHotkey::default();
                        let _ = reply.send(Reply::ok("capture suspended", None));
                    }
                    Event::Resume { reply } => {
                        if network_state
                            .lock()
                            .expect("network state mutex")
                            .active()
                            .is_none()
                        {
                            let _ = reply.send(Reply::error("no active network"));
                            continue;
                        }
                        session_enabled = true;
                        focus_hotkey = FocusHotkey::default();
                        set_local_capture(&helper, &mut local_capture, focus != local, session_enabled).await;
                        if let Ok(mut status) = status.lock() {
                            status.enabled = true;
                        }
                        let _ = reply.send(Reply::ok("capture resumed", None));
                    }
                    Event::Shutdown { reply } => {
                        session_enabled = false;
                        if let Ok(mut status) = status.lock() {
                            status.enabled = false;
                        }
                        send_helper(&helper, HelperCommand::Shutdown).await;
                        let _ = reply.send(Reply::ok("limina stopped", None));
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        shutdown_requested = true;
                    }
                    Event::TakeFocus { reply } => {
                        if network_state
                            .lock()
                            .expect("network state mutex")
                            .active()
                            .is_none()
                        {
                            let _ = reply.send(Reply::error("no active network"));
                            continue;
                        }
                        focus = local;
                        generation = takeover_generation(generation);
                        focus_guard_until = Some(Instant::now() + Duration::from_millis(40));
                        send_helper(&helper, HelperCommand::ReleaseAll).await;
                        set_local_capture(&helper, &mut local_capture, false, session_enabled).await;
                        let message = focus_message_with(focus, generation, None, 0, 0, 0, 0, false, true);
                        mesh.broadcast(message).await;
                        set_focus(&status, focus, generation, local, &focus_generation_path);
                        let _ = reply.send(Reply::ok("focus claimed", None));
                    }
                }
                if shutdown_requested {
                    return Ok(());
                }
            }
            event = mesh_rx.recv() => {
                let Some(event) = event else { break; };
                match event {
                    MeshEvent::Connected {
                        peer,
                        name: peer_name,
                        network,
                    } => {
                        let active = network_state
                            .lock()
                            .expect("network state mutex")
                            .active()
                            .map(ToOwned::to_owned);
                        let member = store
                            .lock()
                            .expect("peer store mutex")
                            .contains_in(&network, peer);
                        if active.as_deref() != Some(network.as_str()) || !member {
                            tracing::warn!(peer=%hex(&peer.0), %network, "ignoring stale connected event");
                            continue;
                        }
                        tracing::info!(peer=%hex(&peer.0), "mesh connected");
                        connected.insert(peer);
                        last_input.remove(&peer);
                        {
                            let (revision, outputs) = local_outputs(&layout);
                            mesh.broadcast(MeshMessage::Outputs {
                                peer: hex(&local.0),
                                revision,
                                outputs,
                            })
                            .await;
                        }
                        let named = {
                            let mut state =
                                network_state.lock().expect("network state mutex");
                            state.add_member(peer, &peer_name)
                        };
                        let active_network = network_state
                            .lock()
                            .expect("network state mutex")
                            .active()
                            .map(ToOwned::to_owned);
                        if let (Ok(Some(topology)), Some(network)) = (named, active_network) {
                            mesh.broadcast(MeshMessage::Topology { network, topology })
                                .await;
                        }
                        refresh_network_status(
                            &status,
                            &network_state,
                            &store,
                            &connected,
                        );
                        if let Some(snapshot) = build_snapshot(
                            &network_state,
                            &store,
                            local,
                            &name,
                            identity.tls().cert_der(),
                        ) {
                            mesh.send(peer, snapshot).await;
                        }
                        if !focus_initialized {
                            focus_initialized = true;
                            let mut lowest = local;
                            for peer in &connected {
                                if peer.0 < lowest.0 {
                                    lowest = *peer;
                                }
                            }
                            let owner_changed = lowest != focus;
                            focus = lowest;
                            // Always stamp the first claim after a daemon start.
                            // Sending generation 0 lets a peer with an older claim
                            // keep focus indefinitely across restarts.
                            generation = takeover_generation(generation);
                            focus_guard_until = Some(Instant::now() + Duration::from_millis(40));
                            if owner_changed {
                                send_helper(&helper, HelperCommand::ReleaseAll).await;
                            }
                            let message = focus_message(focus, generation, None, 0, 0);
                            mesh.broadcast(message).await;
                            set_focus(&status, focus, generation, local, &focus_generation_path);
                            set_local_capture(&helper, &mut local_capture, focus != local, session_enabled).await;
                        } else {
                            mesh.send(peer, focus_message(focus, generation, None, 0, 0)).await;
                        }
                        if force_focus_takeover && focus == local {
                            // A reconnect/activate reset focus locally. A normal
                            // claim is rejected by a peer that still believes it
                            // owns focus, so publish an explicit takeover.
                            mesh.broadcast(focus_message_with(
                                local,
                                generation,
                                None,
                                0,
                                0,
                                0,
                                0,
                                false,
                                true,
                            ))
                            .await;
                            force_focus_takeover = false;
                        }
                        set_local_capture(&helper, &mut local_capture, focus != local, session_enabled).await;
                    }
                    MeshEvent::Disconnected { peer, network } => {
                        let active = network_state
                            .lock()
                            .expect("network state mutex")
                            .active()
                            .map(ToOwned::to_owned);
                        if active.as_deref() != Some(network.as_str()) {
                            continue;
                        }
                        tracing::info!(peer=%hex(&peer.0), "mesh disconnected");
                        connected.remove(&peer);
                        last_input.remove(&peer);
                        warp_pending = false;
                        deferred_pointer.clear();
                        refresh_network_status(
                            &status,
                            &network_state,
                            &store,
                            &connected,
                        );
                        // A source that disappears can leave a held key or
                        // button in the local injector; always release them.
                        send_helper(&helper, HelperCommand::ReleaseAll).await;
                        if focus == peer {
                            let mut lowest = local;
                            for peer in &connected {
                                if peer.0 < lowest.0 {
                                    lowest = *peer;
                                }
                            }
                            focus = lowest;
                            generation = next_generation(generation);
                            focus_guard_until = Some(Instant::now() + Duration::from_millis(40));
                            mesh.broadcast(focus_message(focus, generation, None, 0, 0)).await;
                            send_helper(&helper, HelperCommand::ReleaseAll).await;
                            set_focus(&status, focus, generation, local, &focus_generation_path);
                        }
                        set_local_capture(&helper, &mut local_capture, focus != local, session_enabled).await;
                    }
                    MeshEvent::Pointer {
                        peer,
                        network,
                        epoch,
                        seq,
                        events,
                    } => {
                        let active = network_state
                            .lock()
                            .expect("network state mutex")
                            .active()
                            .map(ToOwned::to_owned);
                        if active.as_deref() != Some(network.as_str())
                            || !connected.contains(&peer)
                            || focus != local
                            || events.len() > 64
                            || events
                                .iter()
                                .any(|event| event.kind != 0 && event.kind != 2)
                        {
                            continue;
                        }
                        if epoch != generation as u32 {
                            // UDP can arrive before the reliable TCP Focus
                            // message that establishes the new epoch. Hold it
                            // briefly instead of dropping the first motion.
                            if let Some(entry) = early_pointer
                                .iter_mut()
                                .find(|(candidate, _, _)| *candidate == epoch)
                            {
                                let room = 2048usize.saturating_sub(entry.2.len());
                                entry.2.extend(events.into_iter().take(room));
                            } else if early_pointer.len() < 16 {
                                early_pointer.push((epoch, Instant::now(), events));
                            }
                            continue;
                        }
                        // UDP has its own replay window and relative motion is
                        // additive; the strict TCP sequence ordering below
                        // must not discard an out-of-order UDP frame. Doing so
                        // drops real relative displacement.
                        if warp_pending {
                            let room = 2048usize.saturating_sub(deferred_pointer.len());
                            deferred_pointer.extend(events.into_iter().take(room));
                            continue;
                        }
                        send_helper(
                            &helper,
                            HelperCommand::Apply(InputBatch {
                                epoch,
                                seq: seq as u32,
                                events,
                            }),
                        )
                        .await;
                    }
                    MeshEvent::Message {
                        peer,
                        network,
                        message,
                    } => {
                        // Events can be queued behind a network switch or a
                        // replaced session. Only a currently connected peer in
                        // the active network may drive focus, input, or membership.
                        let active = network_state
                            .lock()
                            .expect("network state mutex")
                            .active()
                            .map(ToOwned::to_owned);
                        if active.as_deref() != Some(network.as_str())
                            || !connected.contains(&peer)
                        {
                            continue;
                        }
                        match message {
                            MeshMessage::Input { source, epoch, seq, events } => {
                                let Some(source) = parse_peer(&source) else { continue; };
                                if source != peer
                                    || focus != local
                                    || epoch != generation as u32
                                    || events.len() > 512
                                    || !inbound_input_allowed(&events)
                                {
                                    continue;
                                }
                                if warp_pending
                                    && events.iter().all(|event| event.kind == 0 || event.kind == 2)
                                {
                                    let room = 2048usize.saturating_sub(deferred_pointer.len());
                                    deferred_pointer.extend(events.into_iter().take(room));
                                    continue;
                                }
                                let last = last_input.entry(source).or_insert((epoch, 0));
                                if last.0 == epoch && seq <= last.1 {
                                    continue;
                                }
                                *last = (epoch, seq);
                                send_helper(&helper, HelperCommand::Apply(InputBatch { epoch, seq, events })).await;
                            }
                            MeshMessage::Focus { owner, generation: incoming, side, along, to_output, global_x, global_y, aligned, takeover } => {
                                let Some(owner) = parse_peer(&owner) else { continue; };
                                let active = network_state
                                    .lock()
                                    .expect("network state mutex")
                                    .active()
                                    .map(ToOwned::to_owned);
                                let owner_member = active.as_deref().is_some_and(|network| {
                                    owner == local
                                        || (connected.contains(&owner)
                                            && store
                                                .lock()
                                                .expect("peer store mutex")
                                                .contains_in(network, owner))
                                });
                                if !owner_member {
                                    continue;
                                }
                                // A takeover may only name the sender or the
                                // receiver; arbitrary third-party seizures are
                                // rejected.
                                if takeover && owner != peer && owner != local {
                                    continue;
                                }
                                let guarded = focus_guard_until
                                    .is_some_and(|until| Instant::now() < until);
                                // The focus owner is the only node whose edge
                                // script may originate a handoff. A non-owner
                                // can keep reporting a stale edge for a few
                                // frames after losing focus; accepting those
                                // claims causes a ping-pong loop.
                                // A target may still believe it owns a
                                // remote focus when the return edge arrives.
                                // An edge claim that names this node as the
                                // new owner is authoritative regardless of the
                                // old local focus bit; otherwise the return
                                // crossing is rejected and the two nodes
                                // disagree about ownership.
                                let direct_edge_claim = owner == local
                                    && side.is_some()
                                    && (focus == local || peer == focus);
                                // A newer remote claim must be able to break a
                                // split where both nodes believe they hold
                                // focus; only an older/equal claim is stale.
                                let stale_owner_claim = focus == local
                                    && owner != local
                                    && !takeover
                                    && incoming < generation;
                                // A handoff from the peer that currently owns
                                // focus is authoritative even when clock skew
                                // makes its generation look older. Without
                                // this, source and target can both believe they
                                // are the owner and inputs stop crossing.
                                // An explicit takeover bypasses both the
                                // stale-owner and guard checks; it is how the
                                // operator recovers when both sides disagree.
                                let from_current_owner = peer == focus && side.is_some();
                                let adopt = adopt_focus_claim(FocusClaim {
                                    takeover,
                                    guarded,
                                    direct_edge: direct_edge_claim,
                                    stale_owner_claim,
                                    from_current_owner,
                                    incoming,
                                    generation,
                                    owner_before_focus: owner != focus && owner.0 < focus.0,
                                });
                                if adopt {
                                    // For an edge handoff or a claim from the
                                    // current owner, the peer's generation is
                                    // authoritative even if local logical-clock
                                    // skew made it numerically smaller. Without
                                    // this, the target drops every pointer UDP
                                    // packet until the 1s focus announcement.
                                    // A successfully adopted claim defines the
                                    // epoch the peers will use for pointer UDP.
                                    // Align unconditionally, even if the peer's
                                    // logical clock is numerically behind.
                                    generation = incoming;
                                    let owner_changed = focus != owner;
                                    focus = owner;
                                    if focus != local || side.is_none() {
                                        warp_pending = false;
                                        deferred_pointer.clear();
                                    }
                                    if focus != local {
                                        last_warp = None;
                                    }
                                    if owner_changed {
                                        // If set_local_capture is about to
                                        // release a live grab, it already
                                        // queues ReleaseAll. Remote->remote
                                        // changes still need an explicit one.
                                        let will_release = local_capture
                                            && (focus == local || !session_enabled);
                                        if !will_release {
                                            send_helper(&helper, HelperCommand::ReleaseAll).await;
                                        }
                                        focus_guard_until =
                                            Some(Instant::now() + Duration::from_millis(40));
                                    }
                                    if focus == local {
                                        // Old local frames must not be applied
                                        // after the target warp.
                                        pending.clear();
                                        while input_rx.try_recv().is_ok() {}
                                    }
                                    set_focus(&status, focus, generation, local, &focus_generation_path);
                                    set_local_capture(&helper, &mut local_capture, focus != local, session_enabled).await;
                                    if focus == local {
                                        // A peer can enter an edge of a node that
                                        // already owns focus (for example the
                                        // first crossing after a manual takeover).
                                        // Warp on every edge-side handoff, not only
                                        // when the local focus bit changed.
                                        if let Some(side) = side.as_deref() {
                                            // A warp leaves the target cursor
                                            // on the outer pixel. KWin can
                                            // emit one delayed entry edge after
                                            // the compositor catches up; a 40ms
                                            // guard is too short under load and
                                            // causes a ping-pong crossing.
                                            // The entry edge can arrive after the
                                            // warp. Suppress it even when the
                                            // warp itself is de-duplicated;
                                            // otherwise a queued target edge
                                            // immediately bounces focus back.
                                            let duplicate_warp = last_warp.as_ref().is_some_and(
                                                |(at, previous)| {
                                                    *previous == side
                                                        && at.elapsed()
                                                            < Duration::from_millis(40)
                                                },
                                            );
                                            if !duplicate_warp {
                                                deferred_pointer.clear();
                                                let workspace = workspace_geometry(&layout);
                                                let output = output_rect(&layout, to_output)
                                                    .unwrap_or(workspace);
                                                let entry = if aligned {
                                                    let (node_x, node_y) = {
                                                        let state = network_state
                                                            .lock()
                                                            .expect("network state mutex");
                                                        state
                                                            .topology()
                                                            .and_then(|topology| {
                                                                topology
                                                                    .nodes()
                                                                    .iter()
                                                                    .find(|node| node.peer == local)
                                                                    .map(|node| (node.x, node.y))
                                                            })
                                                            .unwrap_or((0, 0))
                                                    };
                                                    let width = i32::from(output.2.max(17));
                                                    let height = i32::from(output.3.max(17));
                                                    match side {
                                                        "right" => Some((
                                                            8,
                                                            (global_y - node_y - output.1)
                                                                .clamp(8, height - 9),
                                                        )),
                                                        "left" => Some((
                                                            width - 9,
                                                            (global_y - node_y - output.1)
                                                                .clamp(8, height - 9),
                                                        )),
                                                        "top" => Some((
                                                            (global_x - node_x - output.0)
                                                                .clamp(8, width - 9),
                                                            height - 9,
                                                        )),
                                                        "bottom" => Some((
                                                            (global_x - node_x - output.0)
                                                                .clamp(8, width - 9),
                                                            8,
                                                        )),
                                                        _ => None,
                                                    }
                                                } else {
                                                    None
                                                };
                                                let queued = send_helper(
                                                    &helper,
                                                    HelperCommand::Warp {
                                                        side: side.to_owned(),
                                                        along,
                                                        generation: generation as u32,
                                                        output,
                                                        workspace,
                                                        entry,
                                                    },
                                                )
                                                .await;
                                                warp_pending = queued;
                                                if queued {
                                                    last_warp = Some((
                                                        Instant::now(),
                                                        side.to_owned(),
                                                    ));
                                                } else {
                                                    tracing::warn!(
                                                        "warp not queued; cursor stays on the source edge"
                                                    );
                                                }
                                            } else {
                                                edge_suppressed_until = Some(
                                                    Instant::now() + Duration::from_millis(80),
                                                );
                                            }
                                        }
                                    }
                                    // Replay pointer packets that arrived
                                    // before the TCP Focus message established
                                    // this epoch.
                                    if focus == local {
                                    let expected = generation as u32;
                                    let mut early = Vec::new();
                                    let mut remaining = Vec::new();
                                    for (epoch, at, events) in early_pointer.drain(..) {
                                        if epoch == expected {
                                            early.extend(events);
                                        } else {
                                            remaining.push((epoch, at, events));
                                        }
                                    }
                                    early_pointer = remaining;
                                    if !early.is_empty() {
                                        if warp_pending {
                                            let room =
                                                2048usize.saturating_sub(deferred_pointer.len());
                                            deferred_pointer.extend(early.into_iter().take(room));
                                        } else {
                                            send_helper(
                                                &helper,
                                                HelperCommand::ApplyNow(InputBatch {
                                                    epoch: expected,
                                                    seq: 0,
                                                    events: early,
                                                }),
                                            )
                                            .await;
                                        }
                                    }
                                    }
                                }
                            }
                            MeshMessage::Placement { .. } => {
                                // Legacy placement gossip was a remote layout
                                // mutation channel. Topology is authoritative now.
                            }
                            MeshMessage::NetworkSnapshot {
                                network,
                                members,
                                topology,
                                ..
                            } => {
                                tracing::info!(peer=%hex(&peer.0), %network, members=members.len(), "network snapshot received");
                                let active = network_state
                                    .lock()
                                    .expect("network state mutex")
                                    .active()
                                    .map(ToOwned::to_owned);
                                if active.as_deref() != Some(network.as_str())
                                    || !limina_mesh::validate_snapshot(&members)
                                {
                                    tracing::warn!(peer=%hex(&peer.0), active=?active, %network, "snapshot rejected by network/validation");
                                    continue;
                                }
                                let sender_is_member = store
                                    .lock()
                                    .expect("peer store mutex")
                                    .contains_in(&network, peer);
                                if !sender_is_member {
                                    tracing::warn!(peer=%hex(&peer.0), %network, "snapshot sender not a member");
                                    continue;
                                }
                                for info in &members {
                                    if info.peer_id == hex(&local.0) {
                                        continue;
                                    }
                                    let Some(record) = member_record(info, &network) else {
                                        continue;
                                    };
                                    let mut store = store.lock().expect("peer store mutex");
                                    if !store.contains_in(&network, record.peer_id) {
                                        let _ = store.insert_if_absent(record);
                                    }
                                }
                                if let Some(topology) = topology {
                                    let allowed: std::collections::HashSet<PeerId> = {
                                        let store = store.lock().expect("peer store mutex");
                                        std::iter::once(local)
                                            .chain(
                                                store
                                                    .iter_network(&network)
                                                    .map(|peer| peer.peer_id),
                                            )
                                            .collect()
                                    };
                                    let nodes: std::collections::HashSet<PeerId> =
                                        topology.nodes.iter().map(|node| node.peer).collect();
                                    // A newly joined node starts with a two-node
                                    // topology of its own. Never let that
                                    // smaller snapshot overwrite an established
                                    // network merely because its author id wins
                                    // the revision tie.
                                    let state = network_state.lock().expect("network state mutex");
                                    let current_nodes: std::collections::HashSet<PeerId> = state
                                        .topology()
                                        .map(|graph| {
                                            graph.nodes().iter().map(|node| node.peer).collect()
                                        })
                                        .unwrap_or_default();
                                    let grow_only =
                                        current_nodes.iter().all(|node| nodes.contains(node));
                                    drop(state);
                                    if nodes.is_subset(&allowed) && grow_only {
                                        let mut state =
                                            network_state.lock().expect("network state mutex");
                                        let _ = state.apply_topology(topology);
                                        let _ = state.add_member(local, &name);
                                    }
                                }
                                refresh_network_status(
                                    &status,
                                    &network_state,
                                    &store,
                                    &connected,
                                );
                                sync_layout_from_topology(
                                    &network_state,
                                    &layout,
                                    &layout_path,
                                    &status,
                                    local,
                                );
                                mesh.reload();
                            }
                            MeshMessage::NetworkMemberJoined {
                                network,
                                inviter,
                                member,
                                ..
                            } => {
                                let active = network_state
                                    .lock()
                                    .expect("network state mutex")
                                    .active()
                                    .map(ToOwned::to_owned);
                                if active.as_deref() != Some(network.as_str()) {
                                    continue;
                                }
                                let sender = parse_peer(&inviter);
                                if sender != Some(peer) {
                                    continue;
                                }
                                let inviter_is_member = store
                                    .lock()
                                    .expect("peer store mutex")
                                    .contains_in(&network, peer);
                                if !inviter_is_member {
                                    continue;
                                }
                                if member.peer_id == hex(&local.0) {
                                    continue;
                                }
                                let Some(record) = member_record(&member, &network) else {
                                    continue;
                                };
                                {
                                    let mut store = store.lock().expect("peer store mutex");
                                    if store.contains_in(&network, record.peer_id) {
                                        continue;
                                    }
                                    let _ = store.insert_if_absent(record);
                                }
                                {
                                    let mut state =
                                        network_state.lock().expect("network state mutex");
                                    let _ = state.add_member(
                                        parse_peer(&member.peer_id).unwrap_or(peer),
                                        &member.name,
                                    );
                                }
                                refresh_network_status(
                                    &status,
                                    &network_state,
                                    &store,
                                    &connected,
                                );
                                sync_layout_from_topology(
                                    &network_state,
                                    &layout,
                                    &layout_path,
                                    &status,
                                    local,
                                );
                                mesh.reload();
                            }
                            MeshMessage::NetworkMemberLeft {
                                network,
                                peer: left,
                                ..
                            } => {
                                let Some(left) = parse_peer(&left) else { continue; };
                                if left != peer {
                                    continue;
                                }
                                let active = network_state
                                    .lock()
                                    .expect("network state mutex")
                                    .active()
                                    .map(ToOwned::to_owned);
                                if active.as_deref() != Some(network.as_str()) {
                                    continue;
                                }
                                {
                                    let mut store = store.lock().expect("peer store mutex");
                                    let _ = store.remove_in(&network, left);
                                }
                                {
                                    let mut state =
                                        network_state.lock().expect("network state mutex");
                                    let _ = state.remove_member(left);
                                }
                                connected.remove(&left);
                                last_input.remove(&left);
                                peer_outputs.remove(&left);
                                publish_peer_outputs(&status, &peer_outputs);
                                send_helper(&helper, HelperCommand::ReleaseAll).await;
                                if focus == left {
                                    focus = local;
                                    generation = takeover_generation(generation);
                                    focus_guard_until =
                                        Some(Instant::now() + Duration::from_millis(40));
                                    mesh.broadcast(focus_message(
                                        focus,
                                        generation,
                                        None,
                                        0,
                                        0,
                                    ))
                                    .await;
                                    set_focus(
                                        &status,
                                        focus,
                                        generation,
                                        local,
                                        &focus_generation_path,
                                    );
                                    set_local_capture(
                                        &helper,
                                        &mut local_capture,
                                        focus != local,
                                        session_enabled,
                                    )
                                    .await;
                                }
                                refresh_network_status(
                                    &status,
                                    &network_state,
                                    &store,
                                    &connected,
                                );
                                sync_layout_from_topology(
                                    &network_state,
                                    &layout,
                                    &layout_path,
                                    &status,
                                    local,
                                );
                                mesh.reload();
                            }
                            MeshMessage::NetworkClosed { network, epoch, by } => {
                                let Some(sender) = parse_peer(&by) else { continue; };
                                if sender != peer {
                                    continue;
                                }
                                let is_member = store
                                    .lock()
                                    .expect("peer store mutex")
                                    .contains_in(&network, sender);
                                if !is_member {
                                    continue;
                                }
                                let active = network_state
                                    .lock()
                                    .expect("network state mutex")
                                    .active()
                                    .map(ToOwned::to_owned);
                                if active.as_deref() != Some(network.as_str()) {
                                    continue;
                                }
                                session_enabled = false;
                                if let Ok(mut status) = status.lock() {
                                    status.enabled = false;
                                    status.pairing_error = Some(format!(
                                        "network closed by {}",
                                        hex(&sender.0)
                                    ));
                                }
                                send_helper(&helper, HelperCommand::ReleaseAll).await;
                                send_helper(&helper, HelperCommand::ReleaseLocal).await;
                                local_capture = false;
                                focus = local;
                                generation = takeover_generation(generation);
                                set_focus(
                                    &status,
                                    local,
                                    generation,
                                    local,
                                    &focus_generation_path,
                                );
                                {
                                    let mut store = store.lock().expect("peer store mutex");
                                    let _ = store.remove_network(&network);
                                }
                                {
                                    let mut state =
                                        network_state.lock().expect("network state mutex");
                                    let _ = state.close_remote(&network, epoch);
                                }
                                connected.clear();
                                last_input.clear();
                                mesh.set_network("__inactive__");
                                mesh.reconnect();
                                refresh_network_status(
                                    &status,
                                    &network_state,
                                    &store,
                                    &connected,
                                );
                            }
                            MeshMessage::Outputs { peer: reported, revision, outputs } => {
                                let Some(reported_peer) = parse_peer(&reported) else { continue; };
                                if reported_peer != peer
                                    || !connected.contains(&peer)
                                    || !valid_outputs(&outputs)
                                {
                                    continue;
                                }
                                let active_member = network_state
                                    .lock()
                                    .expect("network state mutex")
                                    .active()
                                    .map(ToOwned::to_owned)
                                    .is_some_and(|network| {
                                        store
                                            .lock()
                                            .expect("peer store mutex")
                                            .contains_in(&network, peer)
                                    });
                                if !active_member {
                                    continue;
                                }
                                let replace = peer_outputs
                                    .get(&peer)
                                    .is_none_or(|(known, _)| revision >= *known);
                                if replace {
                                    peer_outputs.insert(peer, (revision, outputs));
                                    publish_peer_outputs(&status, &peer_outputs);
                                }
                            }
                            MeshMessage::Topology { network, topology } => {
                                let active = network_state
                                    .lock()
                                    .expect("network state mutex")
                                    .active()
                                    .map(ToOwned::to_owned);
                                if active.as_deref() != Some(network.as_str())
                                    || topology.author != peer
                                {
                                    continue;
                                }
                                let allowed: std::collections::HashSet<PeerId> = {
                                    let store = store.lock().expect("peer store mutex");
                                    if !store.contains_in(&network, peer) {
                                        continue;
                                    }
                                    std::iter::once(local)
                                        .chain(
                                            store
                                                .iter_network(&network)
                                                .map(|record| record.peer_id),
                                        )
                                        .collect()
                                };
                                if !topology.nodes.iter().all(|node| allowed.contains(&node.peer)) {
                                    continue;
                                }
                                let applied = {
                                    let mut state =
                                        network_state.lock().expect("network state mutex");
                                    state.apply_topology(topology).is_ok()
                                };
                                if applied {
                                    refresh_network_status(
                                        &status,
                                        &network_state,
                                        &store,
                                        &connected,
                                    );
                                    sync_layout_from_topology(
                                        &network_state,
                                        &layout,
                                        &layout_path,
                                        &status,
                                        local,
                                    );
                                }
                            }
                            MeshMessage::Ping | MeshMessage::Hello { .. } => {}
                        }
                    }
                }
            }
            event = input_rx.recv() => {
                let Some(event) = event else {
                    continue;
                };
                pending.push(event);
                // EV_SYN(0)/SYN_REPORT(0) ends an input frame.
                let frame_end = pending.last().is_some_and(|event| event.kind == 0 && event.code == 0);
                if !frame_end { continue; }
                let events = std::mem::take(&mut pending);
                seq = seq.wrapping_add(1);
                // Track the chord in both focus states; otherwise key releases
                // while local leave stale modifiers and a later bare F12 seizes
                // focus.
                let emergency = focus_hotkey.feed(&events);
                if !session_enabled {
                    continue;
                }
                if focus != local && emergency {
                    // The source is non-focus, so its helper is already
                    // forwarding this frame. Consume the chord locally and
                    // take focus back with an explicit takeover.
                    focus = local;
                    generation = takeover_generation(generation);
                    focus_guard_until = Some(Instant::now() + Duration::from_millis(40));
                    send_helper(&helper, HelperCommand::ReleaseAll).await;
                    set_local_capture(&helper, &mut local_capture, false, session_enabled).await;
                    mesh.broadcast(focus_message_with(local, generation, None, 0, 0, 0, 0, false, true))
                        .await;
                    set_focus(&status, local, generation, local, &focus_generation_path);
                    continue;
                }
                if focus == local {
                    send_helper(
                        &helper,
                        HelperCommand::Apply(InputBatch {
                            epoch: generation as u32,
                            seq,
                            events,
                        }),
                    )
                    .await;
                } else if !events.is_empty()
                    && events.iter().all(|event| event.kind == 0 || event.kind == 2)
                {
                    mesh.send_pointer(
                        focus,
                        InputBatch {
                            epoch: generation as u32,
                            seq,
                            events,
                        },
                    )
                    .await;
                } else {
                    mesh.send(
                        focus,
                        MeshMessage::Input {
                            source: hex(&local.0),
                            epoch: generation as u32,
                            seq,
                            events,
                        },
                    )
                    .await;
                }
            }
        }
    }
    Ok(())
}

// `#![forbid(unsafe_code)]` is deliberate for the daemon; fetch the uid through
// a safe helper instead of introducing raw libc calls.
fn libc_getuid() -> u32 {
    let uid = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("Uid:"))
                .and_then(|fields| fields.split_whitespace().next())
                .and_then(|uid| uid.parse().ok())
        });
    uid.unwrap_or(0)
}

#[cfg(test)]
mod focus_hotkey_tests {
    use super::*;

    fn key(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: 1,
            code,
            value,
        }
    }

    #[test]
    fn ctrl_alt_shift_f12_claims_focus() {
        let mut hotkey = FocusHotkey::default();
        assert!(!hotkey.feed(&[key(29, 1)]));
        assert!(!hotkey.feed(&[key(56, 1)]));
        assert!(!hotkey.feed(&[key(42, 1)]));
        assert!(hotkey.feed(&[key(88, 1)]));
        assert!(!hotkey.feed(&[key(88, 1)]));
    }

    #[test]
    fn incomplete_chord_does_not_trigger() {
        let mut hotkey = FocusHotkey::default();
        assert!(!hotkey.feed(&[key(29, 1), key(56, 1), key(88, 1)]));
    }
}

#[cfg(test)]
mod focus_claim_tests {
    use super::{FocusClaim, adopt_focus_claim};

    #[test]
    fn direct_edge_claim_wins_even_when_old_generation_is_equal() {
        assert!(adopt_focus_claim(FocusClaim {
            takeover: false,
            guarded: true,
            direct_edge: true,
            stale_owner_claim: false,
            from_current_owner: false,
            incoming: 7,
            generation: 7,
            owner_before_focus: false,
        }));
    }

    #[test]
    fn stale_owner_claim_is_rejected() {
        assert!(!adopt_focus_claim(FocusClaim {
            takeover: false,
            guarded: false,
            direct_edge: false,
            stale_owner_claim: true,
            from_current_owner: true,
            incoming: 99,
            generation: 1,
            owner_before_focus: true,
        }));
    }

    #[test]
    fn guard_rejects_non_edge_claim() {
        assert!(!adopt_focus_claim(FocusClaim {
            takeover: false,
            guarded: true,
            direct_edge: false,
            stale_owner_claim: false,
            from_current_owner: true,
            incoming: 99,
            generation: 1,
            owner_before_focus: true,
        }));
    }

    #[test]
    fn takeover_bypasses_guard() {
        assert!(adopt_focus_claim(FocusClaim {
            takeover: true,
            guarded: true,
            direct_edge: false,
            stale_owner_claim: false,
            from_current_owner: false,
            incoming: 1,
            generation: 99,
            owner_before_focus: false,
        }));
    }
}

#[cfg(test)]
mod pointer_coalesce_tests {
    use super::coalesce_pointer_events;
    use limina_proto::InputEvent;

    fn rel(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: 2,
            code,
            value,
        }
    }
    fn sync() -> InputEvent {
        InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        }
    }
    fn key(value: i32) -> InputEvent {
        InputEvent {
            kind: 1,
            code: 30,
            value,
        }
    }

    #[test]
    fn relative_frames_merge_but_keys_keep_boundaries() {
        let out = coalesce_pointer_events(vec![
            rel(0, 2),
            rel(1, 3),
            sync(),
            rel(0, 4),
            sync(),
            key(1),
            sync(),
            rel(1, -1),
            sync(),
        ]);
        assert_eq!(
            out,
            vec![
                rel(0, 6),
                rel(1, 3),
                sync(),
                key(1),
                sync(),
                rel(1, -1),
                sync()
            ]
        );
    }
}

#[cfg(test)]
mod warp_tests {
    use super::{absolute_warp_position, relative_warp_slam, warp_entry_position};

    fn warp(side: &str, along: u16, width: u16, height: u16) -> Option<(i32, i32)> {
        absolute_warp_position(
            side,
            along,
            (0, 0, width, height),
            (0, 0, width, height),
            None,
        )
    }

    #[test]
    fn entry_edge_stays_clear_of_trigger_zone() {
        assert_eq!(warp("right", 0, 1920, 1080), Some((136, 242)));
        assert_eq!(warp("left", 500, 1920, 1080), Some((32_630, 16_398)));
        assert_eq!(warp("top", 0, 1920, 1080), Some((136, 32_524)));
        assert_eq!(warp("bottom", 1000, 1920, 1080), Some((32_630, 242)));
        assert_eq!(warp("sideways", 0, 1920, 1080), None);
    }

    #[test]
    fn target_output_origin_is_applied_before_workspace_mapping() {
        assert_eq!(
            absolute_warp_position(
                "right",
                500,
                (1920, 0, 1920, 1080),
                (0, 0, 3840, 1080),
                None
            ),
            Some((16_456, 16_398))
        );
    }

    #[test]
    fn aligned_entry_overrides_proportional_position() {
        assert_eq!(warp("right", 500, 1920, 1080,).map(|_| ()), Some(()));
        assert_eq!(
            super::absolute_warp_position(
                "right",
                500,
                (0, 0, 1920, 1080),
                (0, 0, 1920, 1080),
                Some((100, 200)),
            ),
            Some((1_707, 6_073))
        );
    }

    #[test]
    fn proportional_mapping_matches_center_on_landscape_and_portrait() {
        assert_eq!(
            warp_entry_position("right", 500, 1920, 1080).unwrap().1,
            540
        );
        assert_eq!(
            warp_entry_position("right", 500, 1080, 1920).unwrap().1,
            960
        );
        assert_eq!(
            warp_entry_position("bottom", 500, 1920, 1080).unwrap().0,
            960
        );
    }

    #[test]
    fn relative_fallback_moves_toward_opposite_edge() {
        assert_eq!(relative_warp_slam("right"), Some((-32_767, 0)));
        assert_eq!(relative_warp_slam("left"), Some((32_767, 0)));
        assert_eq!(relative_warp_slam("top"), Some((0, 32_767)));
        assert_eq!(relative_warp_slam("bottom"), Some((0, -32_767)));
    }

    #[test]
    fn degenerate_extents_do_not_panic() {
        assert!(warp("right", 0, 1, 1).is_some());
        assert!(warp("top", 1000, 4, 4).is_some());
    }

    #[test]
    fn along_stays_inside_selected_edge() {
        let (_, y) = warp("right", 5000, 1920, 1080).unwrap();
        assert!(y > 32_000);
        let (x, _) = warp("bottom", 5000, 1920, 1080).unwrap();
        assert!(x > 32_000);
    }
}

#[cfg(test)]
mod inbound_input_tests {
    use super::inbound_input_allowed;
    use limina_proto::InputEvent;

    fn event(kind: u16) -> InputEvent {
        InputEvent {
            kind,
            code: 0,
            value: 0,
        }
    }

    #[test]
    fn peer_events_cannot_address_the_warp_device() {
        assert!(inbound_input_allowed(&[event(0), event(1), event(2)]));
        assert!(!inbound_input_allowed(&[event(3)]));
        assert!(!inbound_input_allowed(&[event(1), event(3)]));
    }
}

#[cfg(test)]
mod output_remap_tests {
    use super::remap_output_edges;
    use limina_proto::{LayoutEdge, OutputAnnounce, PeerId, Side};

    fn output(id: u16) -> OutputAnnounce {
        OutputAnnounce {
            id,
            x: i32::from(id) * 1920,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }
    }

    fn edge(from: u16) -> LayoutEdge {
        LayoutEdge {
            from_output: from,
            side: Side::Right,
            to_peer: PeerId([7; 16]),
            to_output: 0,
        }
    }

    #[test]
    fn new_outputs_inherit_edges_from_output_zero() {
        let outputs = [output(0), output(1)];
        let edges = remap_output_edges(&outputs, &[edge(0), edge(2)]);
        assert_eq!(edges.len(), 2);
        assert_eq!(edges[0].from_output, 0);
        assert_eq!(edges[1].from_output, 1);
        assert!(edges.iter().all(|edge| edge.from_output != 2));
    }

    #[test]
    fn output_specific_edges_are_preserved() {
        let outputs = [output(1)];
        let edges = remap_output_edges(&outputs, &[edge(1)]);
        assert_eq!(edges, vec![edge(1)]);
    }
}

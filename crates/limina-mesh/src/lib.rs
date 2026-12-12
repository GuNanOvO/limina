//! Symmetric full-mesh transport for Limina nodes.
//! Every node listens and dials peers that have an address. Duplicate
//! connections are collapsed deterministically: the connection initiated by
//! the lower peer id wins, so both ends keep the same socket. The transport
//! only carries JSON messages; input/focus policy lives in liminad.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use limina_config::{Identity, PeerStore};
use limina_proto::{
    ClipboardMessage, InputBatch, InputEvent, OutputAnnounce, PeerId, TopologyAnnounce,
};
use limina_tls::{
    accept, client_config, client_peer_fingerprint, client_udp_key, connect, fingerprint,
    server_config, server_peer_fingerprint, server_udp_key,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

mod udp;

pub const MESH_PORT: u16 = 7381;
pub const POINTER_UDP_PORT: u16 = udp::UDP_PORT;
pub const MESH_VERSION: u16 = 7;
const LINE_LIMIT: usize = 512 * 1024;
const MAX_NETWORK_MEMBERS: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemberInfo {
    pub peer_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// Hex-encoded DER certificate used as the TLS pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert: Option<String>,
    #[serde(default)]
    pub session_port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum MeshMessage {
    Hello {
        version: u16,
        peer_id: String,
        name: String,
        #[serde(default)]
        network_id: String,
        #[serde(default)]
        udp_port: u16,
    },
    Input {
        source: String,
        epoch: u32,
        seq: u32,
        events: Vec<InputEvent>,
    },
    InputRejected {
        source: String,
        epoch: u32,
        seq: u32,
        reason: String,
    },
    LeaseClaim {
        target: String,
        source: String,
        epoch: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        side: Option<String>,
        #[serde(default)]
        along: u16,
        #[serde(default)]
        to_output: u16,
        #[serde(default)]
        global_x: i32,
        #[serde(default)]
        global_y: i32,
        #[serde(default)]
        aligned: bool,
    },
    LeaseAck {
        target: String,
        source: String,
        epoch: u64,
    },
    LeaseReject {
        target: String,
        source: String,
        epoch: u64,
        reason: String,
    },
    LeaseRelease {
        target: String,
        source: String,
        epoch: u64,
    },
    /// The current target asks the source to retarget its session to `to`.
    LeaseHandoff {
        owner: String,
        from: String,
        to: String,
        epoch: u64,
        handoff_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        side: Option<String>,
        #[serde(default)]
        along: u16,
        #[serde(default)]
        to_output: u16,
        #[serde(default)]
        global_x: i32,
        #[serde(default)]
        global_y: i32,
        #[serde(default)]
        aligned: bool,
    },
    /// The source declined a handoff request; the old target keeps its lease.
    LeaseHandoffReject {
        owner: String,
        from: String,
        to: String,
        epoch: u64,
        handoff_id: u64,
        reason: String,
    },
    InputApplied {
        target: String,
        source: String,
        epoch: u64,
        seq: u32,
    },
    Heartbeat {
        target: String,
        source: String,
        epoch: u64,
    },
    Focus {
        owner: String,
        generation: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        side: Option<String>,
        #[serde(default)]
        along: u16,
        #[serde(default)]
        to_output: u16,
        #[serde(default)]
        global_x: i32,
        #[serde(default)]
        global_y: i32,
        #[serde(default)]
        aligned: bool,
        #[serde(default)]
        takeover: bool,
    },
    /// A node's chosen side for a peer, used to repair stale/mirrored layouts.
    Placement {
        from: String,
        side: String,
    },
    /// A member admitted a new node. Only members may attest joins.
    NetworkMemberJoined {
        network: String,
        epoch: u64,
        inviter: String,
        member: MemberInfo,
    },
    /// The named peer is temporarily away but remains a member.
    NetworkMemberPresence {
        network: String,
        epoch: u64,
        peer: String,
        away: bool,
    },
    /// The named peer left voluntarily. Peers never kick each other.
    NetworkMemberLeft {
        network: String,
        epoch: u64,
        peer: String,
    },
    /// Any member may dissolve a network. Tombstones prevent resurrection.
    NetworkClosed {
        network: String,
        epoch: u64,
        by: String,
    },
    /// Full membership and topology snapshot sent after a mesh handshake.
    NetworkSnapshot {
        network: String,
        epoch: u64,
        members: Vec<MemberInfo>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        topology: Option<TopologyAnnounce>,
    },
    /// Authoritative topology proposal; LWW by (revision, author).
    Topology {
        network: String,
        topology: TopologyAnnounce,
    },
    /// One node's current monitor geometry. Advisory metadata, not topology.
    Outputs {
        peer: String,
        #[serde(default)]
        revision: u64,
        #[serde(default)]
        outputs: Vec<OutputAnnounce>,
    },
    /// Chunked clipboard data. Always uses the reliable TCP line channel;
    /// never the UDP pointer fast path.
    Clipboard {
        message: ClipboardMessage,
    },
    Ping,
}

#[derive(Debug, Clone)]
pub enum MeshEvent {
    Connected {
        peer: PeerId,
        name: String,
        network: String,
    },
    Disconnected {
        peer: PeerId,
        network: String,
    },
    Message {
        peer: PeerId,
        network: String,
        message: MeshMessage,
    },
    Pointer {
        peer: PeerId,
        network: String,
        epoch: u32,
        seq: u64,
        events: Vec<InputEvent>,
    },
}

#[derive(Debug)]
pub enum MeshError {
    Io(io::Error),
    Tls(limina_tls::TlsError),
    Config(limina_config::ConfigError),
    Protocol(String),
}

impl fmt::Display for MeshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "mesh I/O: {err}"),
            Self::Tls(err) => write!(f, "mesh TLS: {err}"),
            Self::Config(err) => write!(f, "mesh config: {err}"),
            Self::Protocol(err) => write!(f, "mesh protocol: {err}"),
        }
    }
}

impl std::error::Error for MeshError {}

impl From<io::Error> for MeshError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<limina_tls::TlsError> for MeshError {
    fn from(value: limina_tls::TlsError) -> Self {
        Self::Tls(value)
    }
}

impl From<limina_config::ConfigError> for MeshError {
    fn from(value: limina_config::ConfigError) -> Self {
        Self::Config(value)
    }
}

enum Command {
    Send(PeerId, MeshMessage),
    Broadcast(MeshMessage),
    Reload,
    Reconnect,
    SetNetwork(String),
}

#[derive(Clone)]
pub struct MeshHandle {
    local: PeerId,
    name: Arc<Mutex<String>>,
    network: Arc<Mutex<String>>,
    commands: mpsc::UnboundedSender<Command>,
    pointer: mpsc::Sender<(PeerId, InputBatch)>,
}

impl MeshHandle {
    pub fn local(&self) -> PeerId {
        self.local
    }

    pub async fn send(&self, target: PeerId, message: MeshMessage) {
        let _ = self.commands.send(Command::Send(target, message));
    }

    pub async fn broadcast(&self, message: MeshMessage) {
        let _ = self.commands.send(Command::Broadcast(message));
    }

    /// Send pointer-only input over the authenticated UDP fast path. The mesh
    /// writer falls back to TCP when no UDP session is available.
    pub async fn send_pointer(&self, target: PeerId, batch: InputBatch) {
        let _ = self.pointer.try_send((target, batch));
    }

    pub fn reload(&self) {
        let _ = self.commands.send(Command::Reload);
    }

    pub fn reconnect(&self) {
        let _ = self.commands.send(Command::Reconnect);
    }

    /// Switch the active network. Existing sessions are dropped; the dialer
    /// picks up only peers in the new network on its next tick.
    pub fn set_network(&self, network: impl Into<String>) {
        let network = normalize_network(&network.into()).to_owned();
        *self.network.lock().expect("mesh network mutex") = network.clone();
        let _ = self.commands.send(Command::SetNetwork(network));
    }

    pub fn network(&self) -> String {
        self.network.lock().expect("mesh network mutex").clone()
    }

    /// Update the name advertised by future handshakes. Call reconnect for
    /// existing sessions; this is a display name, never an authentication fact.
    pub fn set_name(&self, name: &str) {
        *self.name.lock().expect("mesh name mutex") = name.to_owned();
    }
}

fn coalesce_pointer_events(events: &[InputEvent]) -> Vec<InputEvent> {
    use std::collections::BTreeMap;
    let mut relative: BTreeMap<u16, i32> = BTreeMap::new();
    let mut out = Vec::with_capacity(8);
    for event in events {
        match event.kind {
            2 => *relative.entry(event.code).or_insert(0) += event.value,
            0 => {}
            _ => {
                // Pointer batches should be pure REL/SYN, but preserve any
                // unexpected event rather than silently losing it.
                out.push(*event);
            }
        }
    }
    for (code, value) in relative {
        out.push(InputEvent {
            kind: 2,
            code,
            value,
        });
    }
    if !out.is_empty() {
        out.push(InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        });
    }
    out
}

fn reliable_message(message: &MeshMessage) -> bool {
    match message {
        MeshMessage::Input { .. } | MeshMessage::Ping => false,
        MeshMessage::InputRejected { .. }
        | MeshMessage::LeaseClaim { .. }
        | MeshMessage::LeaseAck { .. }
        | MeshMessage::LeaseReject { .. }
        | MeshMessage::LeaseRelease { .. }
        | MeshMessage::LeaseHandoff { .. }
        | MeshMessage::LeaseHandoffReject { .. } => true,
        MeshMessage::InputApplied { .. } | MeshMessage::Heartbeat { .. } => false,
        MeshMessage::Focus { side: Some(_), .. }
        | MeshMessage::Focus { takeover: true, .. }
        | MeshMessage::NetworkClosed { .. }
        | MeshMessage::NetworkMemberPresence { .. }
        | MeshMessage::NetworkMemberLeft { .. }
        | MeshMessage::NetworkMemberJoined { .. }
        | MeshMessage::NetworkSnapshot { .. }
        | MeshMessage::Topology { .. }
        | MeshMessage::Clipboard { .. } => true,
        _ => false,
    }
}

fn normalize_network(network: &str) -> &str {
    if network.is_empty() {
        limina_config::LEGACY_NETWORK
    } else {
        network
    }
}

pub fn validate_snapshot(members: &[MemberInfo]) -> bool {
    members.len() <= MAX_NETWORK_MEMBERS
}

struct Session {
    id: u64,
    outgoing: bool,
    writer: mpsc::Sender<MeshMessage>,
    control: mpsc::UnboundedSender<MeshMessage>,
    bulk: mpsc::Sender<MeshMessage>,
    udp_addr: Option<std::net::SocketAddr>,
    udp_key: Option<[u8; 32]>,
    udp_replay: udp::ReplayWindow,
    stop: oneshot::Sender<()>,
}

type Sessions = Arc<Mutex<HashMap<PeerId, Session>>>;

fn hello(local: PeerId, name: &str, network: &str, udp_port: u16) -> MeshMessage {
    MeshMessage::Hello {
        version: MESH_VERSION,
        peer_id: hex(&local.0),
        name: name.to_owned(),
        network_id: network.to_owned(),
        udp_port,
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

fn parse_peer_id(text: &str) -> Option<PeerId> {
    if text.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    for (index, slot) in id.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(PeerId(id))
}

/// Encode the largest prefix of `batch` that fits in `limit`. Returns the
/// bytes and the number of messages consumed; the caller must retain the tail.
fn encode_batch(batch: &[MeshMessage], limit: usize) -> (Vec<u8>, usize) {
    let mut bytes = Vec::new();
    let mut consumed = 0;
    for message in batch {
        let Ok(mut line) = serde_json::to_vec(message) else {
            consumed += 1;
            continue;
        };
        line.push(b'\n');
        if line.len() > limit {
            consumed += 1;
            continue;
        }
        if bytes.len() + line.len() > limit {
            break;
        }
        bytes.extend_from_slice(&line);
        consumed += 1;
    }
    (bytes, consumed)
}

async fn write_line<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    message: &MeshMessage,
) -> io::Result<()> {
    let mut line = serde_json::to_vec(message).map_err(io::Error::other)?;
    line.push(b'\n');
    writer.write_all(&line).await
}

async fn read_line<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> io::Result<Option<String>> {
    let mut line = String::new();
    let read = reader.read_line(&mut line).await?;
    if read == 0 {
        return Ok(None);
    }
    if line.len() > LINE_LIMIT {
        return Err(io::Error::other("mesh line too large"));
    }
    Ok(Some(line))
}

fn select_session(local: PeerId, peer: PeerId, outgoing: bool, existing: Option<&Session>) -> bool {
    let prefer_outgoing = local.0 < peer.0;
    match existing {
        None => true,
        Some(existing) => outgoing == prefer_outgoing && existing.outgoing != prefer_outgoing,
    }
}

#[allow(clippy::too_many_arguments)]
async fn install_session(
    local: PeerId,
    peer: PeerId,
    name: String,
    network: &str,
    live_network: &Arc<Mutex<String>>,
    outgoing: bool,
    writer: mpsc::Sender<MeshMessage>,
    control: mpsc::UnboundedSender<MeshMessage>,
    bulk: mpsc::Sender<MeshMessage>,
    udp_addr: Option<std::net::SocketAddr>,
    udp_key: Option<[u8; 32]>,
    stop: oneshot::Sender<()>,
    sessions: &Sessions,
    events: &mpsc::Sender<MeshEvent>,
    next_id: &Arc<AtomicU64>,
) -> Option<u64> {
    if live_network.lock().expect("mesh network mutex").as_str() != network {
        return None;
    }
    let id = next_id.fetch_add(1, Ordering::Relaxed);
    let replaced = {
        let mut sessions = sessions.lock().expect("mesh sessions mutex");
        let replace = select_session(local, peer, outgoing, sessions.get(&peer));
        if !replace {
            return None;
        }
        let previous = sessions.remove(&peer);
        sessions.insert(
            peer,
            Session {
                id,
                outgoing,
                writer,
                control,
                bulk,
                udp_addr,
                udp_key,
                udp_replay: udp::ReplayWindow::default(),
                stop,
            },
        );
        previous.map(|session| session.stop)
    };
    if let Some(stop) = replaced {
        let _ = stop.send(());
    }
    // Re-check after insertion: SetNetwork may have drained the map between
    // the first check and this insertion.
    if live_network.lock().expect("mesh network mutex").as_str() != network {
        let removed = {
            let mut sessions = sessions.lock().expect("mesh sessions mutex");
            let removed = sessions.get(&peer).is_some_and(|session| session.id == id);
            if removed {
                if let Some(session) = sessions.remove(&peer) {
                    let _ = session.stop.send(());
                }
            }
            removed
        };
        let _ = removed;
        return None;
    }
    let _ = events
        .send(MeshEvent::Connected {
            peer,
            name,
            network: network.to_owned(),
        })
        .await;
    Some(id)
}

#[allow(clippy::too_many_arguments)]
async fn handle_stream<S>(
    stream: S,
    local: PeerId,
    local_name: &Arc<Mutex<String>>,
    network: &str,
    live_network: &Arc<Mutex<String>>,
    expected: Option<PeerId>,
    outgoing: bool,
    peer_addr: std::net::SocketAddr,
    local_udp_port: u16,
    udp_key: Option<[u8; 32]>,
    sessions: Sessions,
    events: mpsc::Sender<MeshEvent>,
    next_id: Arc<AtomicU64>,
    cert_fingerprint: Option<[u8; 32]>,
) -> Result<(), MeshError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (read, write) = tokio::io::split(stream);
    let mut reader = BufReader::new(read);
    let mut writer = write;
    let local_name = local_name.lock().expect("mesh name mutex").clone();
    write_line(
        &mut writer,
        &hello(local, &local_name, network, local_udp_port),
    )
    .await
    .map_err(MeshError::Io)?;
    writer.flush().await?;

    let Some(line) = read_line(&mut reader).await? else {
        return Ok(());
    };
    let message: MeshMessage =
        serde_json::from_str(line.trim()).map_err(|err| MeshError::Protocol(err.to_string()))?;
    let (peer, name, udp_port) = match message {
        MeshMessage::Hello {
            version,
            peer_id,
            name,
            network_id,
            udp_port,
        } => {
            if version != MESH_VERSION {
                return Err(MeshError::Protocol("mesh version mismatch".to_owned()));
            }
            if normalize_network(&network_id) != network {
                return Err(MeshError::Protocol("mesh network mismatch".to_owned()));
            }
            let peer = parse_peer_id(&peer_id)
                .ok_or_else(|| MeshError::Protocol("bad peer id".to_owned()))?;
            if expected.is_some_and(|expected| expected != peer) {
                return Err(MeshError::Protocol("peer id does not match pin".to_owned()));
            }
            (peer, name, udp_port)
        }
        _ => return Err(MeshError::Protocol("expected mesh hello".to_owned())),
    };
    let _ = cert_fingerprint;
    let udp_addr = if udp_port == 0 {
        None
    } else {
        Some(std::net::SocketAddr::new(peer_addr.ip(), udp_port))
    };

    let (tx, mut rx) = mpsc::channel::<MeshMessage>(256);
    // Control messages must not sit behind a burst of pointer frames.
    let (control_tx, mut control_rx) = mpsc::unbounded_channel::<MeshMessage>();
    // Bulk clipboard traffic must not sit in the control queue ahead of
    // keyboard/button events. It gets its own bounded lane below realtime
    // control and pointer frames.
    let (bulk_tx, mut bulk_rx) = mpsc::channel::<MeshMessage>(1024);
    let (stop_tx, mut stop_rx) = oneshot::channel();
    let id = install_session(
        local,
        peer,
        name,
        network,
        live_network,
        outgoing,
        tx.clone(),
        control_tx,
        bulk_tx,
        udp_addr,
        udp_key,
        stop_tx,
        &sessions,
        &events,
        &next_id,
    )
    .await;
    let Some(id) = id else {
        return Ok(());
    };

    let write_sessions = sessions.clone();
    let write_events = events.clone();
    let write_network = network.to_owned();
    let write_task = tokio::spawn(async move {
        let mut heartbeat = tokio::time::interval(Duration::from_secs(2));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut backlog: VecDeque<MeshMessage> = VecDeque::new();
        'write: loop {
            let first = if let Some(message) = backlog.pop_front() {
                message
            } else {
                tokio::select! {
                    biased;
                    message = control_rx.recv() => {
                        let Some(message) = message else { break; };
                        message
                    }
                    message = rx.recv() => {
                        let Some(message) = message else { break; };
                        message
                    }
                    _ = heartbeat.tick() => MeshMessage::Ping,
                }
            };
            let mut batch = Vec::with_capacity(16);
            batch.push(first);
            // Coalesce whatever is already queued. A single TLS write/flush
            // for a burst is much cheaper than one syscall round trip per
            // pointer frame, and it keeps a slow peer from filling the session
            // queue with tiny messages.
            while batch.len() < 64 {
                if let Some(message) = backlog.pop_front() {
                    batch.push(message);
                    continue;
                }
                if let Ok(message) = control_rx.try_recv() {
                    batch.push(message);
                    continue;
                }
                match rx.try_recv() {
                    Ok(message) => {
                        batch.push(message);
                        continue;
                    }
                    Err(mpsc::error::TryRecvError::Empty) => {}
                    Err(mpsc::error::TryRecvError::Disconnected) => break 'write,
                }
                match bulk_rx.try_recv() {
                    Ok(message) => batch.push(message),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => break 'write,
                }
            }
            let (bytes, consumed) = encode_batch(&batch, LINE_LIMIT);
            if consumed < batch.len() {
                // Never drop dequeued messages: a clipboard chunk that crossed
                // the byte budget must be written on the next iteration.
                let tail: Vec<MeshMessage> = batch.drain(consumed..).collect();
                for message in tail.into_iter().rev() {
                    if backlog.len() >= 2048 {
                        tracing::warn!(peer = %hex(&peer.0), "mesh writer backlog full; dropping message");
                    } else {
                        backlog.push_front(message);
                    }
                }
            }
            if bytes.is_empty() {
                continue;
            }
            let result = async {
                tokio::time::timeout(Duration::from_secs(5), writer.write_all(&bytes)).await??;
                tokio::time::timeout(Duration::from_secs(5), writer.flush()).await??;
                Ok::<(), std::io::Error>(())
            }
            .await;
            if let Err(err) = result {
                tracing::warn!(peer = %hex(&peer.0), %err, "mesh write failed");
                let removed = {
                    let mut sessions = write_sessions.lock().expect("mesh sessions mutex");
                    let removed = sessions.get(&peer).is_some_and(|session| session.id == id);
                    if removed {
                        sessions.remove(&peer);
                    }
                    removed
                };
                if removed {
                    let _ = write_events
                        .send(MeshEvent::Disconnected {
                            peer,
                            network: write_network.clone(),
                        })
                        .await;
                }
                break;
            }
        }
    });

    loop {
        let read = tokio::select! {
            _ = &mut stop_rx => break,
            read = tokio::time::timeout(Duration::from_secs(6), read_line(&mut reader)) => read,
        };
        let line = match read {
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None)) => break,
            Ok(Err(err)) => {
                tracing::warn!(peer = %hex(&peer.0), %err, "mesh read failed");
                break;
            }
            Err(_) => {
                tracing::warn!(peer = %hex(&peer.0), "mesh peer timed out");
                break;
            }
        };
        let message: MeshMessage = match serde_json::from_str(line.trim()) {
            Ok(message) => message,
            Err(err) => {
                tracing::warn!(peer = %hex(&peer.0), %err, "mesh message decode failed");
                break;
            }
        };
        let _ = events
            .send(MeshEvent::Message {
                peer,
                network: network.to_owned(),
                message,
            })
            .await;
    }
    write_task.abort();
    let removed = {
        let mut sessions = sessions.lock().expect("mesh sessions mutex");
        let removed = sessions.get(&peer).is_some_and(|session| session.id == id);
        if removed {
            sessions.remove(&peer);
        }
        removed
    };
    if removed {
        let _ = events
            .send(MeshEvent::Disconnected {
                peer,
                network: network.to_owned(),
            })
            .await;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn dial_peer(
    target: PeerId,
    network: String,
    live_network: Arc<Mutex<String>>,
    address: String,
    name: String,
    identity: Arc<Identity>,
    store: Arc<Mutex<PeerStore>>,
    sessions: Sessions,
    events: mpsc::Sender<MeshEvent>,
    next_id: Arc<AtomicU64>,
    local_name: Arc<Mutex<String>>,
    local: PeerId,
    local_udp_port: u16,
) {
    let cert = {
        let store = store.lock().expect("peer store mutex");
        store
            .get_in(&network, target)
            .and_then(|record| record.cert.clone())
    };
    let Some(cert) = cert else {
        return;
    };
    let Ok(mut resolved) = tokio::net::lookup_host(&address).await else {
        tracing::warn!(%address, "mesh peer hostname resolution failed");
        return;
    };
    let Some(address) = resolved.next() else {
        tracing::warn!(%address, "mesh peer hostname resolved to no address");
        return;
    };
    let Ok(tcp) = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(address)).await
    else {
        return;
    };
    let Ok(tcp) = tcp else {
        return;
    };
    let _ = tcp.set_nodelay(true);
    let Ok(config) = client_config(identity.tls(), fingerprint(&cert)) else {
        return;
    };
    let Ok(tls) =
        tokio::time::timeout(Duration::from_secs(5), connect(tcp, Arc::new(config))).await
    else {
        return;
    };
    let Ok(tls) = tls else {
        return;
    };
    let pin = client_peer_fingerprint(&tls).ok();
    let udp_key = client_udp_key(&tls).ok();
    let _ = handle_stream(
        tls,
        local,
        &local_name,
        &network,
        &live_network,
        Some(target),
        true,
        address,
        local_udp_port,
        udp_key,
        sessions,
        events,
        next_id,
        pin,
    )
    .await;
    let _ = name;
}

/// Start the symmetric listener, dialer, and session manager.
#[allow(clippy::too_many_arguments)]
pub async fn start(
    identity: Arc<Identity>,
    name: String,
    active_network: String,
    store: Arc<Mutex<PeerStore>>,
    listen: std::net::SocketAddr,
    udp_port: u16,
    udp_advertise_port: Option<u16>,
    events: mpsc::Sender<MeshEvent>,
) -> Result<MeshHandle, MeshError> {
    let local = identity.peer_id();
    let network = Arc::new(Mutex::new(normalize_network(&active_network).to_owned()));
    let listener = TcpListener::bind(listen).await?;
    let udp_socket = match tokio::net::UdpSocket::bind((listen.ip(), udp_port)).await {
        Ok(socket) => Some(Arc::new(socket)),
        Err(err) => {
            tracing::warn!(%err, "mesh UDP bind failed; pointer fast path disabled");
            None
        }
    };
    let udp_advertise_port = udp_advertise_port.unwrap_or_else(|| {
        udp_socket
            .as_ref()
            .and_then(|socket| socket.local_addr().ok())
            .map(|addr| addr.port())
            .unwrap_or(0)
    });
    let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
    let next_id = Arc::new(AtomicU64::new(1));
    let in_flight: Arc<Mutex<HashSet<PeerId>>> = Arc::new(Mutex::new(HashSet::new()));
    let (commands, mut command_rx) = mpsc::unbounded_channel::<Command>();
    let (pointer_tx, mut pointer_rx) = mpsc::channel::<(PeerId, InputBatch)>(256);
    if let Some(socket) = udp_socket.clone() {
        let sessions = sessions.clone();
        let events = events.clone();
        let network = network.clone();
        tokio::spawn(async move {
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let (len, _from) = match socket.recv_from(&mut buffer).await {
                    Ok(value) => value,
                    Err(err) => {
                        tracing::debug!(%err, "mesh UDP receive failed");
                        continue;
                    }
                };
                let Some((sender, target)) = udp::sender(&buffer[..len]) else {
                    continue;
                };
                if target != local.0 {
                    continue;
                }
                let peer = PeerId(sender);
                let key = {
                    let sessions = sessions.lock().expect("mesh sessions mutex");
                    let Some(session) = sessions.get(&peer) else {
                        continue;
                    };
                    let Some(key) = session.udp_key else {
                        continue;
                    };
                    key
                };
                let Some(packet) = udp::open(&key, &buffer[..len]) else {
                    continue;
                };
                if packet.sender != sender || packet.target != local.0 {
                    continue;
                }
                {
                    let mut sessions = sessions.lock().expect("mesh sessions mutex");
                    let Some(session) = sessions.get_mut(&peer) else {
                        continue;
                    };
                    if !session.udp_replay.accept(packet.seq) {
                        continue;
                    }
                }
                tracing::trace!(peer=%hex(&sender), seq = packet.seq, count = packet.events.len(), "pointer udp received");
                let network_name = network.lock().expect("mesh network mutex").clone();
                let _ = events
                    .send(MeshEvent::Pointer {
                        peer,
                        network: network_name,
                        epoch: packet.epoch,
                        seq: packet.seq,
                        events: packet.events,
                    })
                    .await;
            }
        });
    }

    {
        let pointer_sessions = sessions.clone();
        let pointer_local = local;
        let pointer_socket = udp_socket.clone();
        tokio::spawn(async move {
            let mut carried: VecDeque<(PeerId, InputBatch)> = VecDeque::new();
            loop {
                let (target, mut batch) = if let Some(item) = carried.pop_front() {
                    item
                } else {
                    let Some(item) = pointer_rx.recv().await else {
                        break;
                    };
                    item
                };
                // Drain already-queued pointer batches. A 1kHz mouse can
                // otherwise put 1000 tiny UDP datagrams on the wire; merging
                // their relative deltas is lossless and keeps control input
                // separate.
                while let Ok((next_target, next)) = pointer_rx.try_recv() {
                    if next_target == target && next.epoch == batch.epoch {
                        batch.events.extend(next.events);
                        batch.seq = next.seq;
                    } else {
                        carried.push_back((next_target, next));
                    }
                    if batch.events.len() >= 512 {
                        break;
                    }
                }
                let events = coalesce_pointer_events(&batch.events);
                if events.is_empty() {
                    continue;
                }
                batch.events = events;
                let session = pointer_sessions
                    .lock()
                    .expect("mesh sessions mutex")
                    .get(&target)
                    .map(|session| (session.udp_addr, session.udp_key, session.writer.clone()));
                let Some((udp_addr, udp_key, writer)) = session else {
                    continue;
                };
                let mut sent = false;
                if let (Some(socket), Some(addr), Some(key)) =
                    (pointer_socket.as_ref(), udp_addr, udp_key)
                {
                    let packet = udp::PointerDatagram {
                        sender: pointer_local.0,
                        target: target.0,
                        epoch: batch.epoch,
                        seq: batch.seq as u64,
                        events: batch.events.clone(),
                    };
                    if let Some(bytes) = udp::seal(&key, &packet) {
                        sent = socket.send_to(&bytes, addr).await.is_ok();
                        tracing::trace!(%addr, bytes = bytes.len(), "pointer udp sent");
                    }
                }
                if !sent {
                    let _ = writer.try_send(MeshMessage::Input {
                        source: hex(&pointer_local.0),
                        epoch: batch.epoch,
                        seq: batch.seq,
                        events: batch.events,
                    });
                }
            }
        });
    }

    let local_name = Arc::new(Mutex::new(name.clone()));
    let handle = MeshHandle {
        local,
        name: local_name.clone(),
        network: network.clone(),
        commands: commands.clone(),
        pointer: pointer_tx,
    };

    {
        let sessions = sessions.clone();
        let events = events.clone();
        let identity = identity.clone();
        let next_id = next_id.clone();
        let local_name = local_name.clone();
        let store = store.clone();
        let network = network.clone();
        tokio::spawn(async move {
            loop {
                let (tcp, peer_addr) = match listener.accept().await {
                    Ok((tcp, peer)) => {
                        let _ = tcp.set_nodelay(true);
                        (tcp, peer)
                    }
                    Err(err) => {
                        tracing::warn!(%err, "mesh accept failed");
                        continue;
                    }
                };
                let sessions = sessions.clone();
                let events = events.clone();
                let identity = identity.clone();
                let next_id = next_id.clone();
                let local_name = local_name.clone();
                let store = store.clone();
                let network = network.clone();
                let local_udp_port = udp_advertise_port;
                tokio::spawn(async move {
                    #[allow(clippy::type_complexity)]
                    let (pins, known): (
                        Vec<[u8; 32]>,
                        HashMap<[u8; 32], (PeerId, String)>,
                    ) = {
                        // The listener rebuilds pins for every connection so a
                        // peer paired after startup can connect without restart.
                        let _ = &store;
                        let network = network.lock().expect("mesh network mutex").clone();
                        let pairs = store.lock().expect("peer store mutex");
                        let mut pins = Vec::new();
                        let mut known = HashMap::new();
                        for record in pairs.iter_network(&network) {
                            if let Some(cert) = record.cert.as_ref() {
                                let fp = fingerprint(cert);
                                pins.push(fp);
                                known.insert(fp, (record.peer_id, record.name.clone()));
                            }
                        }
                        (pins, known)
                    };
                    let Ok(config) = server_config(identity.tls(), &pins) else {
                        return;
                    };
                    let Ok(tls) =
                        tokio::time::timeout(Duration::from_secs(5), accept(tcp, Arc::new(config)))
                            .await
                    else {
                        return;
                    };
                    let Ok(tls) = tls else {
                        return;
                    };
                    let Ok(fp) = server_peer_fingerprint(&tls) else {
                        return;
                    };
                    let Some((expected, _name)) = known.get(&fp).cloned() else {
                        return;
                    };
                    let udp_key = server_udp_key(&tls).ok();
                    let active_network = network.lock().expect("mesh network mutex").clone();
                    let _ = handle_stream(
                        tls,
                        local,
                        &local_name,
                        &active_network,
                        &network,
                        Some(expected),
                        false,
                        peer_addr,
                        local_udp_port,
                        udp_key,
                        sessions,
                        events,
                        next_id,
                        Some(fp),
                    )
                    .await;
                });
            }
        });
    }

    {
        let sessions = sessions.clone();
        let events = events.clone();
        let identity = identity.clone();
        let next_id = next_id.clone();
        let store = store.clone();
        let in_flight = in_flight.clone();
        let local_name = local_name.clone();
        let network = network.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tick.tick().await;
                let active = network.lock().expect("mesh network mutex").clone();
                let targets: Vec<(PeerId, String, String)> = {
                    let store = store.lock().expect("peer store mutex");
                    store
                        .targets_network(&active)
                        .filter_map(|record| {
                            record.address.as_ref().map(|address| {
                                (record.peer_id, address.clone(), record.name.clone())
                            })
                        })
                        .collect()
                };
                for (target, address, _name) in targets {
                    // Both sides may dial. The session selector still keeps
                    // the deterministic lower-id outgoing session, but a
                    // one-way reachability failure no longer leaves the pair
                    // permanently disconnected.
                    if sessions
                        .lock()
                        .expect("mesh sessions mutex")
                        .contains_key(&target)
                    {
                        continue;
                    }
                    let mut flight = in_flight.lock().expect("mesh flight mutex");
                    if !flight.insert(target) {
                        continue;
                    }
                    drop(flight);
                    let sessions = sessions.clone();
                    let events = events.clone();
                    let identity = identity.clone();
                    let next_id = next_id.clone();
                    let in_flight = in_flight.clone();
                    let local_name = local_name.clone();
                    let store = store.clone();
                    let active = active.clone();
                    let live_network = network.clone();
                    tokio::spawn(async move {
                        dial_peer(
                            target,
                            active,
                            live_network,
                            address,
                            String::new(),
                            identity,
                            store,
                            sessions,
                            events,
                            next_id,
                            local_name,
                            local,
                            udp_advertise_port,
                        )
                        .await;
                        in_flight.lock().expect("mesh flight mutex").remove(&target);
                    });
                }
            }
        });
    }

    let command_network = network.clone();
    tokio::spawn(async move {
        while let Some(command) = command_rx.recv().await {
            match command {
                Command::Send(target, message) => {
                    let session = sessions
                        .lock()
                        .expect("mesh sessions mutex")
                        .get(&target)
                        .map(|session| {
                            (
                                session.writer.clone(),
                                session.control.clone(),
                                session.bulk.clone(),
                            )
                        });
                    if let Some((writer, control, bulk)) = session {
                        if matches!(message, MeshMessage::Clipboard { .. }) {
                            if bulk.try_send(message).is_err() {
                                tracing::debug!("mesh clipboard queue full; dropping message");
                            }
                        } else if reliable_message(&message) {
                            if control.send(message).is_err() {
                                tracing::debug!("mesh control queue closed");
                            }
                        } else if writer.try_send(message).is_err() {
                            tracing::debug!("mesh send queue full; dropping message");
                        }
                    }
                }
                Command::Broadcast(message) => {
                    let sessions_snapshot: Vec<_> = sessions
                        .lock()
                        .expect("mesh sessions mutex")
                        .values()
                        .map(|session| {
                            (
                                session.writer.clone(),
                                session.control.clone(),
                                session.bulk.clone(),
                            )
                        })
                        .collect();
                    let reliable = reliable_message(&message);
                    let clipboard = matches!(message, MeshMessage::Clipboard { .. });
                    for (writer, control, bulk) in sessions_snapshot {
                        if clipboard {
                            if bulk.try_send(message.clone()).is_err() {
                                tracing::debug!("mesh clipboard queue full; dropping message");
                            }
                        } else if reliable {
                            if control.send(message.clone()).is_err() {
                                tracing::debug!("mesh control queue closed");
                            }
                        } else if writer.try_send(message.clone()).is_err() {
                            tracing::debug!("mesh broadcast queue full; dropping message");
                        }
                    }
                }
                Command::Reload => {}
                Command::SetNetwork(next) => {
                    *command_network.lock().expect("mesh network mutex") =
                        normalize_network(&next).to_owned();
                    let dropped: Vec<_> = sessions
                        .lock()
                        .expect("mesh sessions mutex")
                        .drain()
                        .map(|(_, session)| (session.writer, session.stop))
                        .collect();
                    for (_, stop) in dropped {
                        let _ = stop.send(());
                    }
                }
                Command::Reconnect => {
                    let dropped: Vec<_> = sessions
                        .lock()
                        .expect("mesh sessions mutex")
                        .drain()
                        .map(|(_, session)| (session.writer, session.stop))
                        .collect();
                    for (_, stop) in dropped {
                        let _ = stop.send(());
                    }
                }
            }
        }
    });

    Ok(handle)
}

#[cfg(test)]
mod priority_tests {
    use super::{MeshMessage, coalesce_pointer_events, reliable_message};

    #[test]
    fn pointer_relative_deltas_coalesce_to_one_frame() {
        let events = vec![
            limina_proto::InputEvent {
                kind: 2,
                code: 0,
                value: 3,
            },
            limina_proto::InputEvent {
                kind: 2,
                code: 1,
                value: -2,
            },
            limina_proto::InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            },
            limina_proto::InputEvent {
                kind: 2,
                code: 0,
                value: 4,
            },
            limina_proto::InputEvent {
                kind: 2,
                code: 1,
                value: 5,
            },
            limina_proto::InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            },
        ];
        let out = coalesce_pointer_events(&events);
        assert_eq!(
            out,
            vec![
                limina_proto::InputEvent {
                    kind: 2,
                    code: 0,
                    value: 7
                },
                limina_proto::InputEvent {
                    kind: 2,
                    code: 1,
                    value: 3
                },
                limina_proto::InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0
                },
            ]
        );
    }

    #[test]
    fn input_is_not_reliable_control() {
        assert!(!reliable_message(&MeshMessage::Input {
            source: "00".repeat(16),
            epoch: 1,
            seq: 1,
            events: Vec::new(),
        }));
    }

    #[test]
    fn edge_focus_and_topology_use_control_queue() {
        assert!(reliable_message(&MeshMessage::Focus {
            owner: "00".repeat(16),
            generation: 1,
            side: Some("right".to_owned()),
            along: 500,
            to_output: 0,
            global_x: 0,
            global_y: 0,
            aligned: false,
            takeover: false,
        }));
        assert!(reliable_message(&MeshMessage::NetworkClosed {
            network: "legacy".to_owned(),
            epoch: 1,
            by: "00".repeat(16),
        }));
    }
    #[test]
    fn lease_handoff_messages_use_control_queue() {
        assert!(reliable_message(&MeshMessage::LeaseHandoff {
            owner: "00".repeat(16),
            from: "01".repeat(16),
            to: "02".repeat(16),
            epoch: 7,
            handoff_id: 11,
            side: None,
            along: 0,
            to_output: 0,
            global_x: 0,
            global_y: 0,
            aligned: false,
        }));
        assert!(reliable_message(&MeshMessage::LeaseHandoffReject {
            owner: "00".repeat(16),
            from: "01".repeat(16),
            to: "02".repeat(16),
            epoch: 7,
            handoff_id: 11,
            reason: "not-current-target".to_owned(),
        }));
    }
}

#[cfg(test)]
mod wire_golden_tests {
    use super::{MemberInfo, MeshMessage, encode_batch};
    use limina_proto::{
        ClipboardChunk, ClipboardMessage, InputEvent, OutputAnnounce, PeerId, Side,
        TopologyAnnounce, TopologyEdge, TopologyNode,
    };

    fn peer(byte: u8) -> String {
        format!("{byte:02x}").repeat(16)
    }

    fn topology() -> TopologyAnnounce {
        TopologyAnnounce {
            revision: 3,
            author: PeerId([4; 16]),
            nodes: vec![TopologyNode {
                peer: PeerId([4; 16]),
                name: "desk".to_owned(),
                x: 0,
                y: 0,

                presence: Default::default(),
            }],
            edges: vec![TopologyEdge {
                from: PeerId([4; 16]),
                side: Side::Right,
                to: PeerId([5; 16]),

                from_output: 0,
                to_output: 0,
            }],
            aligned: true,
        }
    }

    fn round_trip_json(message: &MeshMessage, golden: &str) {
        let encoded = serde_json::to_string(message).expect("encode");
        assert_eq!(encoded, golden, "serialized mesh JSON drifted");
        let decoded: MeshMessage = serde_json::from_str(golden).expect("decode golden mesh JSON");
        assert_eq!(
            &decoded, message,
            "golden mesh JSON decoded to another value"
        );
    }

    #[test]
    fn hello_json_matches_golden() {
        round_trip_json(
            &MeshMessage::Hello {
                version: 7,
                peer_id: peer(1),
                name: "desk".to_owned(),
                network_id: "home".to_owned(),
                udp_port: 7381,
            },
            concat!(
                r#"{"cmd":"hello","version":7,"peer_id":"01010101010101010101010101010101","#,
                r#""name":"desk","network_id":"home","udp_port":7381}"#,
            ),
        );
    }

    #[test]
    fn network_member_presence_json_matches_golden() {
        round_trip_json(
            &MeshMessage::NetworkMemberPresence {
                network: "home".to_owned(),
                epoch: 3,
                peer: peer(1),
                away: true,
            },
            concat!(
                r#"{"cmd":"network_member_presence","network":"home","epoch":3,"#,
                r#""peer":"01010101010101010101010101010101","away":true}"#,
            ),
        );
    }

    #[test]
    fn lease_claim_json_matches_golden() {
        round_trip_json(
            &MeshMessage::LeaseClaim {
                target: peer(3),
                source: peer(2),
                epoch: 7,
                side: Some("right".to_owned()),
                along: 500,
                to_output: 0,
                global_x: 960,
                global_y: 540,
                aligned: false,
            },
            concat!(
                r#"{"cmd":"lease_claim","target":"03030303030303030303030303030303","#,
                r#""source":"02020202020202020202020202020202","epoch":7,"side":"right","#,
                r#""along":500,"to_output":0,"global_x":960,"global_y":540,"aligned":false}"#,
            ),
        );
    }

    #[test]
    fn lease_handoff_json_matches_golden() {
        round_trip_json(
            &MeshMessage::LeaseHandoff {
                owner: peer(2),
                from: peer(3),
                to: peer(4),
                epoch: 7,
                handoff_id: 11,
                side: Some("right".to_owned()),
                along: 500,
                to_output: 1,
                global_x: 1920,
                global_y: 540,
                aligned: true,
            },
            concat!(
                r#"{"cmd":"lease_handoff","owner":"02020202020202020202020202020202","#,
                r#""from":"03030303030303030303030303030303","#,
                r#""to":"04040404040404040404040404040404","epoch":7,"handoff_id":11,"side":"right","#,
                r#""along":500,"to_output":1,"global_x":1920,"global_y":540,"aligned":true}"#,
            ),
        );
    }

    #[test]
    fn lease_handoff_defaults_optional_geometry() {
        let message: MeshMessage = serde_json::from_str(concat!(
            r#"{"cmd":"lease_handoff","owner":"02020202020202020202020202020202","#,
            r#""from":"03030303030303030303030303030303","#,
            r#""to":"04040404040404040404040404040404","epoch":7,"handoff_id":11}"#,
        ))
        .expect("lease handoff decode");
        assert_eq!(
            message,
            MeshMessage::LeaseHandoff {
                owner: peer(2),
                from: peer(3),
                to: peer(4),
                epoch: 7,
                handoff_id: 11,
                side: None,
                along: 0,
                to_output: 0,
                global_x: 0,
                global_y: 0,
                aligned: false,
            }
        );
    }

    #[test]
    fn lease_handoff_reject_json_matches_golden() {
        round_trip_json(
            &MeshMessage::LeaseHandoffReject {
                owner: peer(2),
                from: peer(3),
                to: peer(4),
                epoch: 7,
                handoff_id: 11,
                reason: "not-current-target".to_owned(),
            },
            concat!(
                r#"{"cmd":"lease_handoff_reject","owner":"02020202020202020202020202020202","#,
                r#""from":"03030303030303030303030303030303","#,
                r#""to":"04040404040404040404040404040404","epoch":7,"handoff_id":11,"#,
                r#""reason":"not-current-target"}"#,
            ),
        );
    }

    #[test]
    fn input_rejected_json_matches_golden() {
        round_trip_json(
            &MeshMessage::InputRejected {
                source: peer(2),
                epoch: 2,
                seq: 7,
                reason: "NoLease".to_owned(),
            },
            concat!(
                r#"{"cmd":"input_rejected","source":"02020202020202020202020202020202","#,
                r#""epoch":2,"seq":7,"reason":"NoLease"}"#,
            ),
        );
    }

    #[test]
    fn input_json_matches_golden() {
        round_trip_json(
            &MeshMessage::Input {
                source: peer(2),
                epoch: 2,
                seq: 7,
                events: vec![
                    InputEvent {
                        kind: 1,
                        code: 30,
                        value: 1,
                    },
                    InputEvent {
                        kind: 0,
                        code: 0,
                        value: 0,
                    },
                ],
            },
            concat!(
                r#"{"cmd":"input","source":"02020202020202020202020202020202","epoch":2,"seq":7,"#,
                r#""events":[{"kind":1,"code":30,"value":1},{"kind":0,"code":0,"value":0}]}"#,
            ),
        );
    }

    #[test]
    fn focus_json_matches_golden() {
        round_trip_json(
            &MeshMessage::Focus {
                owner: peer(3),
                generation: 4,
                side: Some("right".to_owned()),
                along: 500,
                to_output: 1,
                global_x: 1920,
                global_y: 540,
                aligned: true,
                takeover: true,
            },
            concat!(
                r#"{"cmd":"focus","owner":"03030303030303030303030303030303","generation":4,"#,
                r#""side":"right","along":500,"to_output":1,"global_x":1920,"global_y":540,"#,
                r#""aligned":true,"takeover":true}"#,
            ),
        );
    }

    #[test]
    fn topology_json_matches_golden() {
        round_trip_json(
            &MeshMessage::Topology {
                network: "home".to_owned(),
                topology: topology(),
            },
            concat!(
                r#"{"cmd":"topology","network":"home","topology":{"revision":3,"#,
                r#""author":[4,4,4,4,4,4,4,4,4,4,4,4,4,4,4,4],"#,
                r#""nodes":[{"peer":[4,4,4,4,4,4,4,4,4,4,4,4,4,4,4,4],"name":"desk","x":0,"y":0}],"#,
                r#""edges":[{"from":[4,4,4,4,4,4,4,4,4,4,4,4,4,4,4,4],"side":"Right","#,
                r#""to":[5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5]}],"aligned":true}}"#,
            ),
        );
    }

    #[test]
    fn network_snapshot_json_matches_golden() {
        round_trip_json(
            &MeshMessage::NetworkSnapshot {
                network: "home".to_owned(),
                epoch: 9,
                members: vec![MemberInfo {
                    peer_id: peer(1),
                    name: "desk".to_owned(),
                    address: Some("192.0.2.20:7381".to_owned()),
                    cert: Some("abcd".to_owned()),
                    session_port: 7382,
                }],
                topology: None,
            },
            concat!(
                r#"{"cmd":"network_snapshot","network":"home","epoch":9,"members":["#,
                r#"{"peer_id":"01010101010101010101010101010101","name":"desk","#,
                r#""address":"192.0.2.20:7381","cert":"abcd","session_port":7382}]}"#,
            ),
        );
    }

    #[test]
    fn outputs_json_matches_golden() {
        round_trip_json(
            &MeshMessage::Outputs {
                peer: peer(1),
                revision: 3,
                outputs: vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                    seat: "seat0".to_owned(),
                }],
            },
            concat!(
                r#"{"cmd":"outputs","peer":"01010101010101010101010101010101","revision":3,"#,
                r#""outputs":[{"id":0,"x":0,"y":0,"width":1920,"height":1080,"#,
                r#""scale_milli":1000,"seat":"seat0"}]}"#,
            ),
        );
    }

    #[test]
    fn legacy_hello_defaults_network_and_udp_port() {
        let message: MeshMessage = serde_json::from_str(concat!(
            r#"{"cmd":"hello","version":3,"peer_id":"01010101010101010101010101010101","#,
            r#""name":"old"}"#,
        ))
        .expect("legacy hello decode");
        assert_eq!(
            message,
            MeshMessage::Hello {
                version: 3,
                peer_id: peer(1),
                name: "old".to_owned(),
                network_id: String::new(),
                udp_port: 0,
            }
        );
    }

    #[test]
    fn legacy_focus_defaults_optional_fields() {
        let message: MeshMessage = serde_json::from_str(
            r#"{"cmd":"focus","owner":"03030303030303030303030303030303","generation":4}"#,
        )
        .expect("legacy focus decode");
        assert_eq!(
            message,
            MeshMessage::Focus {
                owner: peer(3),
                generation: 4,
                side: None,
                along: 0,
                to_output: 0,
                global_x: 0,
                global_y: 0,
                aligned: false,
                takeover: false,
            }
        );
    }

    #[test]
    fn legacy_topology_defaults_aligned_flag() {
        let message: MeshMessage = serde_json::from_str(concat!(
            r#"{"cmd":"topology","network":"legacy","topology":{"revision":1,"#,
            r#""author":[4,4,4,4,4,4,4,4,4,4,4,4,4,4,4,4],"nodes":[],"edges":[]}}"#,
        ))
        .expect("legacy topology decode");
        let MeshMessage::Topology { topology, .. } = message else {
            panic!("legacy topology decoded to another variant");
        };
        assert_eq!(topology.revision, 1);
        assert!(!topology.aligned);
    }

    #[test]
    fn legacy_snapshot_defaults_member_fields_and_topology() {
        let message: MeshMessage = serde_json::from_str(concat!(
            r#"{"cmd":"network_snapshot","network":"legacy","epoch":7,"members":["#,
            r#"{"peer_id":"01010101010101010101010101010101","name":"old"}]}"#,
        ))
        .expect("legacy snapshot decode");
        assert_eq!(
            message,
            MeshMessage::NetworkSnapshot {
                network: "legacy".to_owned(),
                epoch: 7,
                members: vec![MemberInfo {
                    peer_id: peer(1),
                    name: "old".to_owned(),
                    address: None,
                    cert: None,
                    session_port: 0,
                }],
                topology: None,
            }
        );
    }

    #[test]
    fn legacy_outputs_default_revision_and_outputs() {
        let message: MeshMessage =
            serde_json::from_str(r#"{"cmd":"outputs","peer":"01010101010101010101010101010101"}"#)
                .expect("legacy outputs decode");
        assert_eq!(
            message,
            MeshMessage::Outputs {
                peer: peer(1),
                revision: 0,
                outputs: Vec::new(),
            }
        );
    }

    #[test]
    fn encode_batch_retains_messages_that_exceed_the_byte_budget() {
        let batch: Vec<MeshMessage> = (0..5)
            .map(|index| MeshMessage::Clipboard {
                message: ClipboardMessage::Chunk(ClipboardChunk {
                    transfer_id: [index; 16],
                    offset: index as u32 * 1024,
                    data: vec![7; 1024],
                }),
            })
            .collect();
        let (bytes, consumed) = encode_batch(&batch, 3_000);
        assert!(consumed > 0);
        assert!(consumed < batch.len());
        assert!(!bytes.is_empty());
        let (tail_bytes, tail_consumed) = encode_batch(&batch[consumed..], 3_000);
        assert!(tail_consumed > 0);
        assert!(!tail_bytes.is_empty());
    }
    #[test]
    fn topology_presence_and_outputs_round_trip() {
        let mut announce = topology();
        announce.nodes[0].presence = limina_proto::NodePresence::Away;
        announce.edges[0].from_output = 2;
        announce.edges[0].to_output = 7;
        let message = MeshMessage::Topology {
            network: "home".to_owned(),
            topology: announce,
        };
        let encoded = serde_json::to_string(&message).expect("encode");
        assert!(encoded.contains(r#""presence":"away""#));
        assert!(encoded.contains(r#""from_output":2"#));
        assert!(encoded.contains(r#""to_output":7"#));
        let decoded: MeshMessage = serde_json::from_str(&encoded).expect("decode");
        assert_eq!(decoded, message);
    }
}

//! Symmetric full-mesh transport for Limina nodes.
//! Every node listens and dials peers that have an address. Duplicate
//! connections are collapsed deterministically: the connection initiated by
//! the lower peer id wins, so both ends keep the same socket. The transport
//! only carries JSON messages; input/focus policy lives in liminad.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use limina_config::{Identity, PeerStore};
use limina_proto::{InputEvent, PeerId};
use limina_tls::{
    accept, client_config, client_peer_fingerprint, connect, fingerprint, server_config,
    server_peer_fingerprint,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

pub const MESH_PORT: u16 = 7381;
pub const MESH_VERSION: u16 = 2;
const LINE_LIMIT: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum MeshMessage {
    Hello {
        version: u16,
        peer_id: String,
        name: String,
    },
    Input {
        source: String,
        epoch: u32,
        seq: u32,
        events: Vec<InputEvent>,
    },
    Focus {
        owner: String,
        generation: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        side: Option<String>,
        #[serde(default)]
        along: u16,
        #[serde(default)]
        takeover: bool,
    },
    /// A node's chosen side for a peer, used to repair stale/mirrored layouts.
    Placement {
        from: String,
        side: String,
    },
    Ping,
}

#[derive(Debug, Clone)]
pub enum MeshEvent {
    Connected { peer: PeerId, name: String },
    Disconnected { peer: PeerId },
    Message { peer: PeerId, message: MeshMessage },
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
}

#[derive(Clone)]
pub struct MeshHandle {
    local: PeerId,
    commands: mpsc::Sender<Command>,
}

impl MeshHandle {
    pub fn local(&self) -> PeerId {
        self.local
    }

    pub async fn send(&self, target: PeerId, message: MeshMessage) {
        let _ = self.commands.send(Command::Send(target, message)).await;
    }

    pub async fn broadcast(&self, message: MeshMessage) {
        let _ = self.commands.send(Command::Broadcast(message)).await;
    }

    pub fn reload(&self) {
        let _ = self.commands.try_send(Command::Reload);
    }

    pub fn reconnect(&self) {
        let _ = self.commands.try_send(Command::Reconnect);
    }
}

struct Session {
    id: u64,
    outgoing: bool,
    writer: mpsc::Sender<MeshMessage>,
}

type Sessions = Arc<Mutex<HashMap<PeerId, Session>>>;

fn hello(local: PeerId, name: &str) -> MeshMessage {
    MeshMessage::Hello {
        version: MESH_VERSION,
        peer_id: hex(&local.0),
        name: name.to_owned(),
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
    outgoing: bool,
    writer: mpsc::Sender<MeshMessage>,
    sessions: &Sessions,
    events: &mpsc::Sender<MeshEvent>,
    next_id: &Arc<AtomicU64>,
) -> Option<u64> {
    let id = next_id.fetch_add(1, Ordering::Relaxed);
    {
        let mut sessions = sessions.lock().expect("mesh sessions mutex");
        let replace = select_session(local, peer, outgoing, sessions.get(&peer));
        if !replace {
            return None;
        }
        sessions.insert(
            peer,
            Session {
                id,
                outgoing,
                writer,
            },
        );
    }
    let _ = events.send(MeshEvent::Connected { peer, name }).await;
    Some(id)
}

#[allow(clippy::too_many_arguments)]
async fn handle_stream<S>(
    stream: S,
    local: PeerId,
    local_name: &str,
    expected: Option<PeerId>,
    outgoing: bool,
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
    write_line(&mut writer, &hello(local, local_name))
        .await
        .map_err(MeshError::Io)?;
    writer.flush().await?;

    let Some(line) = read_line(&mut reader).await? else {
        return Ok(());
    };
    let message: MeshMessage =
        serde_json::from_str(line.trim()).map_err(|err| MeshError::Protocol(err.to_string()))?;
    let (peer, name) = match message {
        MeshMessage::Hello {
            version,
            peer_id,
            name,
        } => {
            if version != MESH_VERSION {
                return Err(MeshError::Protocol("mesh version mismatch".to_owned()));
            }
            let peer = parse_peer_id(&peer_id)
                .ok_or_else(|| MeshError::Protocol("bad peer id".to_owned()))?;
            if expected.is_some_and(|expected| expected != peer) {
                return Err(MeshError::Protocol("peer id does not match pin".to_owned()));
            }
            (peer, name)
        }
        _ => return Err(MeshError::Protocol("expected mesh hello".to_owned())),
    };
    let _ = cert_fingerprint;

    let (tx, mut rx) = mpsc::channel::<MeshMessage>(256);
    let id = install_session(
        local,
        peer,
        name,
        outgoing,
        tx.clone(),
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
    let write_task = tokio::spawn(async move {
        let mut heartbeat = tokio::time::interval(Duration::from_secs(3));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let message = tokio::select! {
                message = rx.recv() => {
                    let Some(message) = message else { break; };
                    message
                }
                _ = heartbeat.tick() => MeshMessage::Ping,
            };
            let result = async {
                tokio::time::timeout(Duration::from_secs(5), write_line(&mut writer, &message))
                    .await??;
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
                    let _ = write_events.send(MeshEvent::Disconnected { peer }).await;
                }
                break;
            }
        }
    });

    loop {
        let line = match tokio::time::timeout(Duration::from_secs(10), read_line(&mut reader)).await
        {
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
        let _ = events.send(MeshEvent::Message { peer, message }).await;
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
        let _ = events.send(MeshEvent::Disconnected { peer }).await;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn dial_peer(
    target: PeerId,
    address: String,
    name: String,
    identity: Arc<Identity>,
    store: Arc<Mutex<PeerStore>>,
    sessions: Sessions,
    events: mpsc::Sender<MeshEvent>,
    next_id: Arc<AtomicU64>,
    local_name: String,
    local: PeerId,
) {
    let cert = {
        let store = store.lock().expect("peer store mutex");
        store.get(target).and_then(|record| record.cert.clone())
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
    let _ = handle_stream(
        tls,
        local,
        &local_name,
        Some(target),
        true,
        sessions,
        events,
        next_id,
        pin,
    )
    .await;
    let _ = name;
}

/// Start the symmetric listener, dialer, and session manager.
pub async fn start(
    identity: Arc<Identity>,
    name: String,
    store: Arc<Mutex<PeerStore>>,
    listen: std::net::SocketAddr,
    events: mpsc::Sender<MeshEvent>,
) -> Result<MeshHandle, MeshError> {
    let local = identity.peer_id();
    let listener = TcpListener::bind(listen).await?;
    let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
    let next_id = Arc::new(AtomicU64::new(1));
    let in_flight: Arc<Mutex<HashSet<PeerId>>> = Arc::new(Mutex::new(HashSet::new()));
    let (commands, mut command_rx) = mpsc::channel::<Command>(256);
    let handle = MeshHandle {
        local,
        commands: commands.clone(),
    };

    {
        let sessions = sessions.clone();
        let events = events.clone();
        let identity = identity.clone();
        let next_id = next_id.clone();
        let local_name = name.clone();
        let store = store.clone();
        tokio::spawn(async move {
            loop {
                let (tcp, _) = match listener.accept().await {
                    Ok(value) => value,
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
                tokio::spawn(async move {
                    #[allow(clippy::type_complexity)]
                    let (pins, known): (
                        Vec<[u8; 32]>,
                        HashMap<[u8; 32], (PeerId, String)>,
                    ) = {
                        // The listener rebuilds pins for every connection so a
                        // peer paired after startup can connect without restart.
                        let _ = &store;
                        let pairs = store.lock().expect("peer store mutex");
                        let mut pins = Vec::new();
                        let mut known = HashMap::new();
                        for record in pairs.iter() {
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
                    let _ = handle_stream(
                        tls,
                        local,
                        &local_name,
                        Some(expected),
                        false,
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
        let local_name = name.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tick.tick().await;
                let targets: Vec<(PeerId, String, String)> = {
                    let store = store.lock().expect("peer store mutex");
                    store
                        .targets()
                        .filter_map(|record| {
                            record.address.as_ref().map(|address| {
                                (record.peer_id, address.clone(), record.name.clone())
                            })
                        })
                        .collect()
                };
                for (target, address, _name) in targets {
                    // One deterministic dialer per pair. The lower peer id
                    // dials; the higher listens. This prevents both sides from
                    // replacing each other's reciprocal connection.
                    if local.0 > target.0 {
                        continue;
                    }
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
                    tokio::spawn(async move {
                        dial_peer(
                            target,
                            address,
                            String::new(),
                            identity,
                            store,
                            sessions,
                            events,
                            next_id,
                            local_name,
                            local,
                        )
                        .await;
                        in_flight.lock().expect("mesh flight mutex").remove(&target);
                    });
                }
            }
        });
    }

    tokio::spawn(async move {
        while let Some(command) = command_rx.recv().await {
            match command {
                Command::Send(target, message) => {
                    let writer = sessions
                        .lock()
                        .expect("mesh sessions mutex")
                        .get(&target)
                        .map(|session| session.writer.clone());
                    if let Some(writer) = writer {
                        let _ = writer.send(message).await;
                    }
                }
                Command::Broadcast(message) => {
                    let writers: Vec<_> = sessions
                        .lock()
                        .expect("mesh sessions mutex")
                        .values()
                        .map(|session| session.writer.clone())
                        .collect();
                    for writer in writers {
                        let _ = writer.send(message.clone()).await;
                    }
                }
                Command::Reload => {}
                Command::Reconnect => {
                    let dropped: Vec<_> = sessions
                        .lock()
                        .expect("mesh sessions mutex")
                        .drain()
                        .map(|(_, session)| session.writer)
                        .collect();
                    drop(dropped);
                }
            }
        }
    });

    Ok(handle)
}

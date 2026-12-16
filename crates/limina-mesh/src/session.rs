use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use limina_config::{Identity, PeerStore};
use limina_proto::{InputBatch, PeerId};
use limina_tls::{
    accept, client_config_with_trusted_peer_ids, client_peer_certificate, client_udp_key, connect,
    fingerprint, server_config_with_trusted_peer_ids, server_peer_certificate, server_udp_key,
    verify_self_signed_ed25519_cert,
};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use crate::MESH_VERSION;
use crate::handle::{Command, MeshHandle};
use crate::protocol::{MeshError, MeshEvent, MeshMessage};
use crate::stream::{
    LINE_LIMIT, coalesce_pointer_events, encode_batch, hello, hex, normalize_network,
    parse_peer_id, read_line, reliable_message, write_line,
};
use crate::udp;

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

const INITIAL_ERROR_BACKOFF: Duration = Duration::from_millis(50);
const MAX_ERROR_BACKOFF: Duration = Duration::from_millis(500);
const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(1);

fn next_error_backoff(current: Duration) -> Duration {
    (current * 2).min(MAX_ERROR_BACKOFF)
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
    peer_addr: std::net::SocketAddr,
    announced_session_port: u16,
    writer: mpsc::Sender<MeshMessage>,
    control: mpsc::UnboundedSender<MeshMessage>,
    bulk: mpsc::Sender<MeshMessage>,
    udp_addr: Option<std::net::SocketAddr>,
    udp_key: Option<[u8; 32]>,
    peer_cert: Option<Vec<u8>>,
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
            address: peer_addr,
            session_port: announced_session_port,
            incoming: !outgoing,
            certificate: peer_cert,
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
    local_session_port: u16,
    udp_key: Option<[u8; 32]>,
    sessions: Sessions,
    events: mpsc::Sender<MeshEvent>,
    next_id: Arc<AtomicU64>,
    peer_cert: Option<Vec<u8>>,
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
        &hello(
            local,
            &local_name,
            network,
            local_udp_port,
            local_session_port,
        ),
    )
    .await
    .map_err(MeshError::Io)?;
    writer.flush().await?;

    let Some(line) = read_line(&mut reader).await? else {
        return Ok(());
    };
    let message: MeshMessage =
        serde_json::from_str(line.trim()).map_err(|err| MeshError::Protocol(err.to_string()))?;
    let (peer, name, udp_port, announced_session_port) = match message {
        MeshMessage::Hello {
            version,
            peer_id,
            name,
            network_id,
            udp_port,
            session_port,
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
            (peer, name, udp_port, session_port)
        }
        _ => return Err(MeshError::Protocol("expected mesh hello".to_owned())),
    };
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
        peer_addr,
        announced_session_port,
        tx.clone(),
        control_tx,
        bulk_tx,
        udp_addr,
        udp_key,
        peer_cert,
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
    let mut write_task = tokio::spawn(async move {
        let mut heartbeat = tokio::time::interval(Duration::from_secs(2));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut backlog: VecDeque<MeshMessage> = VecDeque::new();
        loop {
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
                    message = bulk_rx.recv() => {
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
                    Err(mpsc::error::TryRecvError::Disconnected) => break,
                }
                match bulk_rx.try_recv() {
                    Ok(message) => batch.push(message),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => break,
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

    let mut graceful_stop = false;
    loop {
        let read = tokio::select! {
            _ = &mut stop_rx => {
                graceful_stop = true;
                break;
            }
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
    if graceful_stop {
        // Network switches tear down sessions after enqueueing final
        // presence/topology control messages. Let the writer drain those
        // queues instead of aborting it and dropping the final messages.
        if tokio::time::timeout(Duration::from_secs(6), &mut write_task)
            .await
            .is_err()
        {
            write_task.abort();
        }
    } else {
        write_task.abort();
    }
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
    local_session_port: u16,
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
    let Ok(resolved) = tokio::net::lookup_host(&address).await else {
        tracing::warn!(%address, "mesh peer hostname resolution failed");
        return;
    };
    let mut connected = None;
    for candidate in resolved {
        match tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(candidate)).await {
            Ok(Ok(tcp)) => {
                connected = Some((tcp, candidate));
                break;
            }
            Ok(Err(err)) => {
                tracing::debug!(address = %candidate, %err, "mesh peer connect failed; trying next address");
            }
            Err(_) => {
                tracing::debug!(address = %candidate, "mesh peer connect timed out; trying next address");
            }
        }
    }
    let Some((tcp, peer_addr)) = connected else {
        tracing::warn!(%address, "mesh peer has no reachable resolved address");
        return;
    };
    let _ = tcp.set_nodelay(true);
    let Ok(config) =
        client_config_with_trusted_peer_ids(identity.tls(), fingerprint(&cert), &[target])
    else {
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
    let peer_cert = client_peer_certificate(&tls);
    let udp_key = client_udp_key(&tls).ok();
    let _ = handle_stream(
        tls,
        local,
        &local_name,
        &network,
        &live_network,
        Some(target),
        true,
        peer_addr,
        local_udp_port,
        local_session_port,
        udp_key,
        sessions,
        events,
        next_id,
        peer_cert,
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
    let listener = bind_tcp_listener(listen).await?;
    let local_session_port = listener
        .local_addr()
        .map(|address| address.port())
        .unwrap_or(listen.port());
    let udp_socket = match bind_udp_socket(std::net::SocketAddr::new(listen.ip(), udp_port)).await {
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
            let mut error_backoff = INITIAL_ERROR_BACKOFF;
            let mut error_logged: Option<Instant> = None;
            loop {
                let (len, _from) = match socket.recv_from(&mut buffer).await {
                    Ok(value) => {
                        error_backoff = INITIAL_ERROR_BACKOFF;
                        value
                    }
                    Err(err) => {
                        if error_logged.is_none_or(|last| last.elapsed() >= ERROR_LOG_INTERVAL) {
                            tracing::warn!(
                                %err,
                                retry_in_ms = error_backoff.as_millis() as u64,
                                "mesh UDP receive failed; retrying"
                            );
                            error_logged = Some(Instant::now());
                        }
                        tokio::time::sleep(error_backoff).await;
                        error_backoff = next_error_backoff(error_backoff);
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
            let mut accept_backoff = INITIAL_ERROR_BACKOFF;
            let mut accept_error_logged: Option<Instant> = None;
            loop {
                let (tcp, peer_addr) = match listener.accept().await {
                    Ok((tcp, peer)) => {
                        accept_backoff = INITIAL_ERROR_BACKOFF;
                        let _ = tcp.set_nodelay(true);
                        #[cfg(target_os = "windows")]
                        {
                            use std::os::windows::io::AsRawSocket;
                            winsock::reset_on_close(tcp.as_raw_socket());
                        }
                        (tcp, peer)
                    }
                    Err(err) => {
                        if accept_error_logged
                            .is_none_or(|last| last.elapsed() >= ERROR_LOG_INTERVAL)
                        {
                            tracing::warn!(
                                %err,
                                retry_in_ms = accept_backoff.as_millis() as u64,
                                "mesh accept failed; retrying"
                            );
                            accept_error_logged = Some(Instant::now());
                        }
                        tokio::time::sleep(accept_backoff).await;
                        accept_backoff = next_error_backoff(accept_backoff);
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
                let local_session_port = local_session_port;
                tokio::spawn(async move {
                    #[allow(clippy::type_complexity)]
                    let (network_snapshot, pins, known, trusted_peer_ids): (
                        String,
                        Vec<[u8; 32]>,
                        HashMap<[u8; 32], (PeerId, String)>,
                        Vec<PeerId>,
                    ) = {
                        // The listener rebuilds pins for every connection so a
                        // peer paired after startup can connect without restart.
                        let network = network.lock().expect("mesh network mutex").clone();
                        let pairs = store.lock().expect("peer store mutex");
                        let mut pins = Vec::new();
                        let mut known = HashMap::new();
                        let mut trusted_peer_ids = Vec::new();
                        for record in pairs.iter_network(&network) {
                            trusted_peer_ids.push(record.peer_id);
                            if let Some(cert) = record.cert.as_ref() {
                                let fp = fingerprint(cert);
                                pins.push(fp);
                                known.insert(fp, (record.peer_id, record.name.clone()));
                            }
                        }
                        (network, pins, known, trusted_peer_ids)
                    };
                    let Ok(config) = server_config_with_trusted_peer_ids(
                        identity.tls(),
                        &pins,
                        &trusted_peer_ids,
                    ) else {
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
                    let Some(peer_cert) = server_peer_certificate(&tls) else {
                        return;
                    };
                    let expected = if let Some((expected, _name)) =
                        known.get(&fingerprint(&peer_cert)).cloned()
                    {
                        expected
                    } else {
                        match verify_self_signed_ed25519_cert(&peer_cert) {
                            Ok((peer_id, _)) if trusted_peer_ids.contains(&peer_id) => peer_id,
                            _ => return,
                        }
                    };
                    let udp_key = server_udp_key(&tls).ok();
                    let _ = handle_stream(
                        tls,
                        local,
                        &local_name,
                        &network_snapshot,
                        &network,
                        Some(expected),
                        false,
                        peer_addr,
                        local_udp_port,
                        local_session_port,
                        udp_key,
                        sessions,
                        events,
                        next_id,
                        Some(peer_cert),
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
                            local_session_port,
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
                Command::Disconnect(target) => {
                    let stopped = sessions
                        .lock()
                        .expect("mesh sessions mutex")
                        .remove(&target)
                        .map(|session| session.stop);
                    if let Some(stop) = stopped {
                        let _ = stop.send(());
                    }
                }
            }
        }
    });

    Ok(handle)
}

/// Bind the mesh listener. Windows reserves the port exclusively so another
/// local process cannot hijack it with `SO_REUSEADDR`.
async fn bind_tcp_listener(address: std::net::SocketAddr) -> std::io::Result<TcpListener> {
    #[cfg(target_os = "windows")]
    {
        winsock::bind_tcp_listener(address)
    }
    #[cfg(not(target_os = "windows"))]
    {
        TcpListener::bind(address).await
    }
}

/// Bind the pointer fast-path socket. Windows additionally turns off
/// `WSAECONNRESET` reporting for ICMP port-unreachable replies.
async fn bind_udp_socket(address: std::net::SocketAddr) -> std::io::Result<tokio::net::UdpSocket> {
    #[cfg(target_os = "windows")]
    {
        winsock::bind_udp_socket(address)
    }
    #[cfg(not(target_os = "windows"))]
    {
        tokio::net::UdpSocket::bind(address).await
    }
}

#[cfg(target_os = "windows")]
mod winsock {
    use std::io;
    use std::mem::size_of;
    use std::net::SocketAddr;
    use std::os::windows::io::AsRawSocket;
    use std::ptr;

    use tokio::net::{TcpListener, UdpSocket};
    use windows_sys::Win32::Networking::WinSock::{
        LINGER, SIO_UDP_CONNRESET, SO_EXCLUSIVEADDRUSE, SO_LINGER, SOCKET_ERROR, SOL_SOCKET,
        WSAIoctl, setsockopt,
    };

    pub(super) fn bind_tcp_listener(address: SocketAddr) -> io::Result<TcpListener> {
        let socket = socket2::Socket::new(domain(address), socket2::Type::STREAM, None)?;
        set_exclusive_address_use(&socket)?;
        socket.set_nonblocking(true)?;
        socket.bind(&address.into())?;
        // `bind` alone leaves the Windows socket in the Bound state; without
        // `listen` the advertised mesh/pairing port refuses every connection.
        socket.listen(128)?;
        TcpListener::from_std(socket.into())
    }

    pub(super) fn bind_udp_socket(address: SocketAddr) -> io::Result<UdpSocket> {
        let socket = socket2::Socket::new(domain(address), socket2::Type::DGRAM, None)?;
        set_exclusive_address_use(&socket)?;
        socket.set_nonblocking(true)?;
        socket.bind(&address.into())?;
        let socket = UdpSocket::from_std(socket.into())?;
        disable_udp_connreset(&socket);
        Ok(socket)
    }

    fn domain(address: SocketAddr) -> socket2::Domain {
        if address.is_ipv4() {
            socket2::Domain::IPV4
        } else {
            socket2::Domain::IPV6
        }
    }

    /// Abortive close for accepted sockets. A listener bound with
    /// `SO_EXCLUSIVEADDRUSE` cannot be rebound while an accepted connection
    /// remains in `TIME_WAIT`; a zero linger makes the session teardown send
    /// RST and releases the port for the restarted service.
    pub(super) fn reset_on_close(socket: std::os::windows::io::RawSocket) {
        let linger = LINGER {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: the socket belongs to the live accepted connection and the
        // linger structure is copied synchronously.
        let _ = unsafe {
            setsockopt(
                socket as usize,
                SOL_SOCKET,
                SO_LINGER,
                (&linger as *const LINGER).cast(),
                size_of::<LINGER>() as i32,
            )
        };
    }

    fn set_exclusive_address_use(socket: &socket2::Socket) -> io::Result<()> {
        let enabled: u32 = 1;
        // SAFETY: `socket` owns a live WinSock handle; `enabled` is four bytes
        // and `setsockopt` copies it synchronously.
        let result = unsafe {
            setsockopt(
                socket.as_raw_socket() as usize,
                SOL_SOCKET,
                SO_EXCLUSIVEADDRUSE,
                (&enabled as *const u32).cast(),
                size_of::<u32>() as i32,
            )
        };
        if result == SOCKET_ERROR {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Best effort: the receive loop already continues on any socket error.
    fn disable_udp_connreset(socket: &UdpSocket) {
        let disabled: u32 = 0;
        let mut returned: u32 = 0;
        // SAFETY: `socket` owns a live WinSock handle; the ioctl reads four
        // bytes from `disabled` and writes the unused count to `returned`.
        let _ = unsafe {
            WSAIoctl(
                socket.as_raw_socket() as usize,
                SIO_UDP_CONNRESET,
                (&disabled as *const u32).cast(),
                size_of::<u32>() as u32,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
                None,
            )
        };
    }
}

#[cfg(all(test, target_os = "windows"))]
mod windows_tests {
    use super::*;

    #[tokio::test]
    async fn hardened_binds_return_usable_local_addresses() {
        let tcp = bind_tcp_listener("127.0.0.1:0".parse().expect("address"))
            .await
            .expect("tcp listener");
        assert_ne!(tcp.local_addr().expect("local addr").port(), 0);
        let udp = bind_udp_socket("127.0.0.1:0".parse().expect("address"))
            .await
            .expect("udp socket");
        assert_ne!(udp.local_addr().expect("local addr").port(), 0);
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use limina_config::PeerRecord;
    use limina_tls::client_config;
    use tokio::io::{AsyncWriteExt, BufReader};

    #[test]
    fn error_backoff_doubles_and_caps() {
        let mut delay = INITIAL_ERROR_BACKOFF;
        assert_eq!(delay, Duration::from_millis(50));
        delay = next_error_backoff(delay);
        assert_eq!(delay, Duration::from_millis(100));
        delay = next_error_backoff(delay);
        assert_eq!(delay, Duration::from_millis(200));
        delay = next_error_backoff(delay);
        assert_eq!(delay, Duration::from_millis(400));
        delay = next_error_backoff(delay);
        assert_eq!(delay, MAX_ERROR_BACKOFF);
        assert_eq!(next_error_backoff(delay), MAX_ERROR_BACKOFF);
    }

    fn free_loopback_addr() -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve loopback port");
        listener.local_addr().expect("reserved loopback address")
    }

    #[tokio::test]
    async fn cross_network_switch_during_handshake_rejects_old_network_peer() {
        let local_dir = tempfile::tempdir().expect("local tempdir");
        let remote_dir = tempfile::tempdir().expect("remote tempdir");
        let local_identity =
            Arc::new(Identity::load_or_create(local_dir.path()).expect("local identity"));
        let remote_identity = Identity::load_or_create(remote_dir.path()).expect("remote identity");
        let remote_peer = remote_identity.peer_id();
        let listen = free_loopback_addr();
        let store = Arc::new(Mutex::new(
            PeerStore::load(local_dir.path().join("peers.toml")).expect("peer store"),
        ));
        let record = PeerRecord::new_with_cert(
            remote_peer,
            "remote",
            None,
            Some(remote_identity.tls().cert_der().to_vec()),
        )
        .expect("peer record")
        .with_address(listen.to_string())
        .expect("peer address")
        .with_network("old")
        .expect("peer network");
        store
            .lock()
            .expect("peer store")
            .upsert(record)
            .expect("store peer");

        let (events_tx, mut events_rx) = mpsc::channel(16);
        let handle = start(
            local_identity.clone(),
            "local".to_owned(),
            "old".to_owned(),
            store,
            listen,
            0,
            None,
            events_tx,
        )
        .await
        .expect("mesh start");
        let tcp = TcpStream::connect(listen).await.expect("tcp connect");
        // Let the accept task snapshot the old network's pins and enter the
        // TLS accept before switching the live network.
        tokio::time::sleep(Duration::from_millis(100)).await;
        handle.set_network("new");

        let config = client_config(
            remote_identity.tls(),
            fingerprint(local_identity.tls().cert_der()),
        )
        .expect("client config");
        let tls = tokio::time::timeout(Duration::from_secs(2), connect(tcp, Arc::new(config)))
            .await
            .expect("tls handshake timeout")
            .expect("tls handshake");
        let (read, mut write) = tokio::io::split(tls);
        let mut reader = BufReader::new(read);
        let server_hello = tokio::time::timeout(Duration::from_secs(2), read_line(&mut reader))
            .await
            .expect("server hello timeout")
            .expect("server hello read")
            .expect("server hello line");
        assert!(matches!(
            serde_json::from_str::<MeshMessage>(server_hello.trim()).expect("server hello"),
            MeshMessage::Hello { network_id, .. } if network_id == "old"
        ));

        let hello = MeshMessage::Hello {
            version: MESH_VERSION,
            peer_id: hex(&remote_peer.0),
            name: "remote".to_owned(),
            network_id: "new".to_owned(),
            udp_port: 0,
            session_port: 0,
        };
        write
            .write_all(
                format!("{}\n", serde_json::to_string(&hello).expect("hello json")).as_bytes(),
            )
            .await
            .expect("write hello");
        write.flush().await.expect("flush hello");

        match tokio::time::timeout(Duration::from_millis(500), read_line(&mut reader)).await {
            Ok(Ok(None)) | Ok(Err(_)) => {}
            Ok(Ok(Some(line))) => {
                panic!("server accepted switched-network handshake: {line}")
            }
            Err(_) => panic!("server kept switched-network session open"),
        }
        while let Ok(event) = events_rx.try_recv() {
            assert!(
                !matches!(event, MeshEvent::Connected { .. }),
                "switched-network peer must not connect: {event:?}"
            );
        }
    }

    async fn next_connected(
        events: &mut mpsc::Receiver<MeshEvent>,
        peer: PeerId,
    ) -> (std::net::SocketAddr, u16, bool) {
        tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                match events.recv().await {
                    Some(MeshEvent::Connected {
                        peer: connected,
                        address,
                        session_port,
                        incoming,
                        ..
                    }) if connected == peer => return (address, session_port, incoming),
                    Some(_) => {}
                    None => panic!("mesh event channel closed"),
                }
            }
        })
        .await
        .expect("mesh connection timeout")
    }

    #[tokio::test]
    async fn dials_ipv6_loopback_and_announces_session_port() {
        let local_dir = tempfile::tempdir().expect("local tempdir");
        let remote_dir = tempfile::tempdir().expect("remote tempdir");
        let local_identity =
            Arc::new(Identity::load_or_create(local_dir.path()).expect("local identity"));
        let remote_identity =
            Arc::new(Identity::load_or_create(remote_dir.path()).expect("remote identity"));
        let local_peer = local_identity.peer_id();
        let remote_peer = remote_identity.peer_id();
        let probe = std::net::TcpListener::bind("[::1]:0").expect("ipv6 loopback available");
        let remote_addr = probe.local_addr().expect("ipv6 loopback address");
        drop(probe);

        let remote_store = Arc::new(Mutex::new(
            PeerStore::load(remote_dir.path().join("peers.toml")).expect("remote store"),
        ));
        remote_store
            .lock()
            .expect("remote store")
            .upsert(
                PeerRecord::new_with_cert(
                    local_peer,
                    "local",
                    None,
                    Some(local_identity.tls().cert_der().to_vec()),
                )
                .expect("local record")
                .with_network("v6")
                .expect("network"),
            )
            .expect("store local");

        let local_store = Arc::new(Mutex::new(
            PeerStore::load(local_dir.path().join("peers.toml")).expect("local store"),
        ));
        local_store
            .lock()
            .expect("local store")
            .upsert(
                PeerRecord::new_with_cert(
                    remote_peer,
                    "remote",
                    None,
                    Some(remote_identity.tls().cert_der().to_vec()),
                )
                .expect("remote record")
                .with_address(remote_addr.to_string())
                .expect("remote address")
                .with_network("v6")
                .expect("network"),
            )
            .expect("store remote");

        let (remote_tx, mut remote_events) = mpsc::channel(16);
        let _remote_mesh = start(
            remote_identity,
            "remote".to_owned(),
            "v6".to_owned(),
            remote_store,
            remote_addr,
            0,
            None,
            remote_tx,
        )
        .await
        .expect("remote mesh starts");
        let (local_tx, mut local_events) = mpsc::channel(16);
        let _local_mesh = start(
            local_identity,
            "local".to_owned(),
            "v6".to_owned(),
            local_store,
            "[::1]:0".parse().expect("local listen"),
            0,
            None,
            local_tx,
        )
        .await
        .expect("local mesh starts");

        let (remote_addr_seen, announced_port, incoming) =
            next_connected(&mut remote_events, local_peer).await;
        assert!(incoming);
        assert_eq!(remote_addr_seen.ip(), std::net::Ipv6Addr::LOCALHOST);
        assert_ne!(announced_port, 0);
        let (addr_seen, _, incoming) = next_connected(&mut local_events, remote_peer).await;
        assert!(!incoming);
        assert_eq!(addr_seen, remote_addr);
    }

    #[tokio::test]
    async fn stop_drains_queued_control_messages_before_aborting_the_writer() {
        let local = PeerId([0x11; 16]);
        let peer = PeerId([0x22; 16]);
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (mut client_read, mut client_write) = tokio::io::split(client);
        let mut client_read = BufReader::new(&mut client_read);
        let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
        let (events_tx, _events_rx) = mpsc::channel(8);
        let next_id = Arc::new(AtomicU64::new(1));
        let local_name = Arc::new(Mutex::new("local".to_owned()));
        let live_network = Arc::new(Mutex::new("net".to_owned()));
        let sessions_for_server = sessions.clone();
        let local_name_for_server = local_name.clone();
        let live_network_for_server = live_network.clone();
        let next_id_for_server = next_id.clone();
        let server_task = tokio::spawn(async move {
            handle_stream(
                server,
                local,
                &local_name_for_server,
                "net",
                &live_network_for_server,
                Some(peer),
                false,
                "127.0.0.1:0".parse().expect("address"),
                0,
                0,
                None,
                sessions_for_server,
                events_tx,
                next_id_for_server,
                None,
            )
            .await
        });

        let _ = tokio::time::timeout(Duration::from_secs(2), read_line(&mut client_read))
            .await
            .expect("hello timeout")
            .expect("hello read")
            .expect("hello line");
        let hello = MeshMessage::Hello {
            version: MESH_VERSION,
            peer_id: hex(&peer.0),
            name: "peer".to_owned(),
            network_id: "net".to_owned(),
            udp_port: 0,
            session_port: 0,
        };
        client_write
            .write_all(
                format!("{}\n", serde_json::to_string(&hello).expect("hello json")).as_bytes(),
            )
            .await
            .expect("write hello");
        client_write.flush().await.expect("flush hello");

        let session = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(session) = sessions.lock().expect("sessions").remove(&peer) {
                    break session;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("session install timeout");
        let Session { control, stop, .. } = session;
        control
            .send(MeshMessage::NetworkMemberPresence {
                network: "net".to_owned(),
                epoch: 3,
                peer: hex(&local.0),
                away: true,
            })
            .expect("queue presence");
        drop(control);
        let _ = stop.send(());

        let message = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let line = read_line(&mut client_read)
                    .await
                    .expect("read line")
                    .expect("line present");
                let message: MeshMessage = serde_json::from_str(line.trim()).expect("message json");
                if matches!(message, MeshMessage::NetworkMemberPresence { .. }) {
                    break message;
                }
            }
        })
        .await
        .expect("presence delivery timeout");
        assert_eq!(
            message,
            MeshMessage::NetworkMemberPresence {
                network: "net".to_owned(),
                epoch: 3,
                peer: hex(&local.0),
                away: true,
            }
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    }
}

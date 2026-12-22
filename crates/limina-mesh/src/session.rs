use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use limina_config::{Identity, PeerStore};
use limina_proto::{InputBatch, LastPeerError, PeerErrorCode, PeerId};
use limina_tls::{
    UdpKeys, accept, client_config, connect, export_udp_keys, server_config,
    server_peer_certificate, verify_self_signed_ed25519_cert,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::MESH_VERSION;
use crate::handle::{Command, MeshHandle};
use crate::protocol::{MeshError, MeshEvent, MeshMessage};
use crate::stream::{
    LINE_LIMIT, coalesce_pointer_events, encode_batch, hello, hex, parse_peer_id, read_line,
    reliable_message, write_line,
};
use crate::udp;

struct StopRequest {
    graceful: bool,
    done: Option<oneshot::Sender<()>>,
}

async fn next_bulk_message(
    rx: &mut mpsc::Receiver<(u64, MeshMessage)>,
    epoch: &AtomicU64,
) -> Option<MeshMessage> {
    while let Some((tag, message)) = rx.recv().await {
        if tag == epoch.load(Ordering::SeqCst) {
            return Some(message);
        }
    }
    None
}

struct Session {
    id: u64,
    outgoing: bool,
    writer: mpsc::Sender<MeshMessage>,
    control: mpsc::Sender<MeshMessage>,
    bulk: mpsc::Sender<(u64, MeshMessage)>,
    udp_addr: Option<std::net::SocketAddr>,
    udp_send_cipher: Option<udp::PacketCipher>,
    udp_recv_cipher: Option<udp::PacketCipher>,
    udp_replay: udp::ReplayWindow,
    stop: oneshot::Sender<StopRequest>,
}

fn udp_ciphers(
    keys: Option<UdpKeys>,
    outgoing: bool,
) -> (Option<udp::PacketCipher>, Option<udp::PacketCipher>) {
    let Some(keys) = keys else {
        return (None, None);
    };
    let (send_key, recv_key) = if outgoing {
        (keys.client_to_server, keys.server_to_client)
    } else {
        (keys.server_to_client, keys.client_to_server)
    };
    (
        Some(udp::PacketCipher::new(&send_key)),
        Some(udp::PacketCipher::new(&recv_key)),
    )
}

type Sessions = Arc<Mutex<HashMap<PeerId, Session>>>;

const INITIAL_ERROR_BACKOFF: Duration = Duration::from_millis(50);
const MAX_ERROR_BACKOFF: Duration = Duration::from_millis(500);
const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(1);
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_BACKOFF_INITIAL: Duration = Duration::from_secs(2);
const HANDSHAKE_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Bounded realtime control lane per session. Reliable input, button, lease,
/// and membership frames must not grow without limit; a full lane disconnects
/// only the stalled peer instead of blocking the global command loop.
const CONTROL_QUEUE: usize = 256;
/// Inter-chunk pacing for the low-priority clipboard lane. One 4 KiB chunk
/// per turn plus a short yield keeps a large paste from filling kernel send
/// buffers ahead of interactive control frames on slow links.
const BULK_WRITE_PACING: Duration = Duration::from_millis(1);
/// Bounded mesh command lane. `MeshHandle` uses non-blocking sends and
/// forwards control commands asynchronously through a bounded deferred queue
/// when the lane is full.
const COMMAND_QUEUE: usize = 1024;

fn next_error_backoff(current: Duration) -> Duration {
    (current * 2).min(MAX_ERROR_BACKOFF)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamOutcome {
    Completed,
    Closed,
    HandshakeFailed(PeerErrorCode),
}

fn handshake_failure_is_non_transient(code: PeerErrorCode) -> bool {
    matches!(
        code,
        PeerErrorCode::VersionMismatch
            | PeerErrorCode::NetworkMismatch
            | PeerErrorCode::CertificateMismatch
    )
}

fn tls_failure_code(error: &limina_tls::TlsError) -> PeerErrorCode {
    if error.is_certificate_mismatch() {
        PeerErrorCode::CertificateMismatch
    } else {
        PeerErrorCode::TlsHandshake
    }
}

fn clipboard_epoch_matches(tag: Option<u64>, epoch: &AtomicU64) -> bool {
    tag.is_none_or(|tag| tag == epoch.load(Ordering::SeqCst))
}

#[derive(Debug, Default)]
struct HandshakeBackoff {
    failures: HashMap<PeerId, u32>,
    retry_at: HashMap<PeerId, Instant>,
}

impl HandshakeBackoff {
    fn retry_allowed(&self, peer: PeerId, now: Instant) -> bool {
        self.retry_at
            .get(&peer)
            .is_none_or(|deadline| now >= *deadline)
    }

    fn record_failure(&mut self, peer: PeerId, now: Instant) -> Duration {
        let failures = self.failures.entry(peer).or_insert(0);
        *failures = failures.saturating_add(1);
        let shift = (*failures).saturating_sub(1).min(16);
        let delay = HANDSHAKE_BACKOFF_INITIAL
            .saturating_mul(1u32 << shift)
            .min(HANDSHAKE_BACKOFF_MAX);
        self.retry_at.insert(peer, now + delay);
        delay
    }

    fn reset_peer(&mut self, peer: PeerId) {
        self.failures.remove(&peer);
        self.retry_at.remove(&peer);
    }

    fn clear(&mut self) {
        self.failures.clear();
        self.retry_at.clear();
    }
}

fn configure_tcp(tcp: &TcpStream) {
    let _ = tcp.set_nodelay(true);
    let socket = socket2::SockRef::from(tcp);
    if let Err(err) = socket.set_keepalive(true) {
        tracing::debug!(%err, "mesh TCP keepalive enable failed");
    }
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(15))
        .with_interval(Duration::from_secs(5));
    if let Err(err) = socket.set_tcp_keepalive(&keepalive) {
        tracing::debug!(%err, "mesh TCP keepalive tuning failed");
    }
}

fn last_peer_error(
    code: PeerErrorCode,
    peer: Option<PeerId>,
    peer_version: Option<String>,
) -> LastPeerError {
    LastPeerError {
        code,
        peer_id: peer.map(|peer| hex(&peer.0)),
        peer_version,
        local_version: crate::APP_VERSION.to_owned(),
        timestamp_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64),
    }
}

async fn emit_handshake_failure(
    events: &mpsc::Sender<MeshEvent>,
    peer: Option<PeerId>,
    network: &str,
    code: PeerErrorCode,
    peer_version: Option<String>,
) {
    let _ = events
        .send(MeshEvent::HandshakeFailed {
            peer,
            network: network.to_owned(),
            error: last_peer_error(code, peer, peer_version),
        })
        .await;
}

async fn reject_handshake<S>(
    writer: &mut S,
    events: &mpsc::Sender<MeshEvent>,
    peer: Option<PeerId>,
    network: &str,
    code: PeerErrorCode,
    peer_version: Option<String>,
    detail: &str,
) -> StreamOutcome
where
    S: AsyncWrite + Unpin,
{
    let _ = write_line(
        writer,
        &MeshMessage::Reject {
            code,
            message: detail.to_owned(),
            app_version: Some(crate::APP_VERSION.to_owned()),
        },
    )
    .await;
    let _ = writer.flush().await;
    // Send a TLS close_notify so the peer can read the rejection frame before
    // the socket closes; a bare drop can surface as ECONNRESET on Windows.
    let _ = writer.shutdown().await;
    emit_handshake_failure(events, peer, network, code, peer_version).await;
    StreamOutcome::HandshakeFailed(code)
}

async fn reject_after_handshake(
    control: &mpsc::Sender<MeshMessage>,
    events: &mpsc::Sender<MeshEvent>,
    peer: PeerId,
    network: &str,
    peer_version: Option<String>,
    code: PeerErrorCode,
    detail: &str,
) {
    // Control frames are bounded; a full queue means the writer is stalled.
    // Do not block the per-connection read loop waiting for a stalled writer.
    match control.try_send(MeshMessage::Reject {
        code,
        message: detail.to_owned(),
        app_version: Some(crate::APP_VERSION.to_owned()),
    }) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(_)) => {
            tracing::warn!(peer = %hex(&peer.0), "mesh control queue full; dropping rejection");
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {}
    }
    emit_handshake_failure(events, Some(peer), network, code, peer_version).await;
    // Give the writer task a moment to flush the readable refusal before the
    // caller aborts it. This is best-effort; a broken socket still closes.
    tokio::time::sleep(Duration::from_millis(20)).await;
}

fn select_session(local: PeerId, peer: PeerId, outgoing: bool, existing: Option<&Session>) -> bool {
    let prefer_outgoing = local.0 < peer.0;
    match existing {
        None => true,
        // A newly authenticated same-direction session replaces an older
        // one, which may be a half-open socket the peer already abandoned.
        // Across directions the deterministic lower-id dial wins.
        Some(existing) if existing.outgoing == outgoing => true,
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
    control: mpsc::Sender<MeshMessage>,
    bulk: mpsc::Sender<(u64, MeshMessage)>,
    udp_addr: Option<std::net::SocketAddr>,
    udp_keys: Option<UdpKeys>,
    stop: oneshot::Sender<StopRequest>,
    sessions: &Sessions,
    events: &mpsc::Sender<MeshEvent>,
    next_id: &Arc<AtomicU64>,
    rotation_state: &Arc<Mutex<u64>>,
) -> Option<u64> {
    if live_network
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_str()
        != network
    {
        return None;
    }
    let (udp_send_cipher, udp_recv_cipher) = udp_ciphers(udp_keys, outgoing);
    let (id, replaced) = {
        // Serialize id allocation + insertion with rotate_sessions so a
        // rotation barrier always sees every pre-rotation session.
        let cutoff = rotation_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = next_id.fetch_add(1, Ordering::SeqCst);
        if id < *cutoff {
            return None;
        }
        let mut sessions = sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
                udp_send_cipher,
                udp_recv_cipher,
                udp_replay: udp::ReplayWindow::default(),
                stop,
            },
        );
        (id, previous.map(|session| session.stop))
    };
    if let Some(stop) = replaced {
        let _ = stop.send(StopRequest {
            graceful: false,
            done: None,
        });
    }
    // Re-check after insertion: SetNetwork may have drained the map between
    // the first check and this insertion.
    if live_network
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_str()
        != network
    {
        let removed = {
            let mut sessions = sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let removed = sessions.get(&peer).is_some_and(|session| session.id == id);
            if removed && let Some(session) = sessions.remove(&peer) {
                let _ = session.stop.send(StopRequest {
                    graceful: false,
                    done: None,
                });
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
            generation: id,
        })
        .await;
    Some(id)
}

struct HandshakeParams<'a> {
    local: PeerId,
    local_name: &'a Arc<Mutex<String>>,
    network: &'a str,
    expected: Option<PeerId>,
    local_udp_port: u16,
    local_session_port: u16,
}

struct HandshakeInfo {
    peer: PeerId,
    name: String,
    udp_port: u16,
    announced_session_port: u16,
    peer_version: Option<String>,
}

enum HandshakeResult {
    Ready(HandshakeInfo),
    Done(StreamOutcome),
}

async fn perform_handshake<R, W>(
    reader: &mut BufReader<R>,
    writer: &mut W,
    params: &HandshakeParams<'_>,
    events: &mpsc::Sender<MeshEvent>,
) -> Result<HandshakeResult, MeshError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let local_name = params
        .local_name
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    // Both peers write Hello immediately; a peer that never completes the
    // first frame must not hold the dialer's in_flight slot forever.
    let hello_line = tokio::time::timeout(HELLO_TIMEOUT, async {
        write_line(
            writer,
            &hello(
                params.local,
                &local_name,
                params.network,
                params.local_udp_port,
                params.local_session_port,
            ),
        )
        .await
        .map_err(MeshError::Io)?;
        writer.flush().await?;
        read_line(reader).await.map_err(MeshError::Io)
    })
    .await;
    let line = match hello_line {
        Ok(Ok(Some(line))) => line,
        Ok(Ok(None)) => return Ok(HandshakeResult::Done(StreamOutcome::Closed)),
        Ok(Err(err)) => return Err(err),
        Err(_) => {
            tracing::warn!(peer = %hex(&params.local.0), "mesh handshake Hello timed out");
            return Ok(HandshakeResult::Done(StreamOutcome::Closed));
        }
    };
    let message: MeshMessage = match serde_json::from_str(line.trim()) {
        Ok(message) => message,
        Err(err) => {
            return Ok(HandshakeResult::Done(
                reject_handshake(
                    writer,
                    events,
                    params.expected,
                    params.network,
                    PeerErrorCode::UnknownFrame,
                    None,
                    &format!("mesh handshake frame is not valid JSON: {err}"),
                )
                .await,
            ));
        }
    };
    let (peer, name, udp_port, announced_session_port, peer_version) = match message {
        MeshMessage::Reject {
            code,
            message: reason,
            app_version,
        } => {
            tracing::warn!(peer = %hex(&params.expected.unwrap_or(params.local).0), %reason, "mesh peer refused handshake");
            emit_handshake_failure(events, params.expected, params.network, code, app_version)
                .await;
            return Ok(HandshakeResult::Done(StreamOutcome::HandshakeFailed(code)));
        }
        MeshMessage::Hello {
            version,
            peer_id,
            name,
            network_id,
            udp_port,
            session_port,
            app_version,
            min_mesh_version,
        } => {
            let peer = match parse_peer_id(&peer_id) {
                Some(peer) => peer,
                None => {
                    return Ok(HandshakeResult::Done(
                        reject_handshake(
                            writer,
                            events,
                            None,
                            params.network,
                            PeerErrorCode::Unauthenticated,
                            app_version,
                            "mesh Hello has an invalid peer id",
                        )
                        .await,
                    ));
                }
            };
            if version != MESH_VERSION {
                let detail = format!(
                    "mesh version mismatch: peer wire version {version}, local wire version {MESH_VERSION}"
                );
                return Ok(HandshakeResult::Done(
                    reject_handshake(
                        writer,
                        events,
                        Some(peer),
                        params.network,
                        PeerErrorCode::VersionMismatch,
                        app_version,
                        &detail,
                    )
                    .await,
                ));
            }
            if min_mesh_version.is_some_and(|minimum| minimum > MESH_VERSION) {
                let minimum = min_mesh_version.unwrap_or(MESH_VERSION);
                let detail = format!(
                    "mesh version mismatch: peer requires wire version {minimum}, local wire version {MESH_VERSION}"
                );
                return Ok(HandshakeResult::Done(
                    reject_handshake(
                        writer,
                        events,
                        Some(peer),
                        params.network,
                        PeerErrorCode::VersionMismatch,
                        app_version,
                        &detail,
                    )
                    .await,
                ));
            }
            if network_id.trim().is_empty() {
                return Ok(HandshakeResult::Done(
                    reject_handshake(
                        writer,
                        events,
                        Some(peer),
                        params.network,
                        PeerErrorCode::NetworkMismatch,
                        app_version,
                        "mesh Hello has an empty network id",
                    )
                    .await,
                ));
            }
            if network_id != params.network {
                let detail = format!(
                    "mesh network mismatch: peer network {network_id:?}, local network {:?}",
                    params.network
                );
                return Ok(HandshakeResult::Done(
                    reject_handshake(
                        writer,
                        events,
                        Some(peer),
                        params.network,
                        PeerErrorCode::NetworkMismatch,
                        app_version,
                        &detail,
                    )
                    .await,
                ));
            }
            if params.expected.is_some_and(|expected| expected != peer) {
                return Ok(HandshakeResult::Done(
                    reject_handshake(
                        writer,
                        events,
                        Some(peer),
                        params.network,
                        PeerErrorCode::Unauthenticated,
                        app_version,
                        "mesh peer id does not match the pinned certificate",
                    )
                    .await,
                ));
            }
            (peer, name, udp_port, session_port, app_version)
        }
        _ => {
            return Ok(HandshakeResult::Done(
                reject_handshake(
                    writer,
                    events,
                    params.expected,
                    params.network,
                    PeerErrorCode::UnknownFrame,
                    None,
                    "expected a mesh Hello as the first frame",
                )
                .await,
            ));
        }
    };
    Ok(HandshakeResult::Ready(HandshakeInfo {
        peer,
        name,
        udp_port,
        announced_session_port,
        peer_version,
    }))
}

const PING_LATE_TIMEOUT: Duration = Duration::from_secs(1);
const LOSS_WINDOW: usize = 16;

struct SessionRtt {
    srtt_ms: f64,
    rttvar_ms: f64,
    samples: u32,
    next_seq: u64,
    pending: VecDeque<(u64, Instant)>,
    loss_window: VecDeque<bool>,
}

impl Default for SessionRtt {
    fn default() -> Self {
        Self {
            srtt_ms: 0.0,
            rttvar_ms: 0.0,
            samples: 0,
            next_seq: 0,
            pending: VecDeque::new(),
            loss_window: VecDeque::with_capacity(LOSS_WINDOW),
        }
    }
}

impl SessionRtt {
    fn record_loss(&mut self, lost: bool) {
        if self.loss_window.len() >= LOSS_WINDOW {
            self.loss_window.pop_front();
        }
        self.loss_window.push_back(lost);
    }

    fn prune_late_pending(&mut self, now: Instant) {
        while let Some((_, sent_at)) = self.pending.front().copied() {
            if now.saturating_duration_since(sent_at) < PING_LATE_TIMEOUT {
                break;
            }
            self.pending.pop_front();
            self.record_loss(true);
        }
    }

    fn begin_ping(&mut self, now: Instant) -> u64 {
        self.prune_late_pending(now);
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.pending.len() >= 8 && self.pending.pop_front().is_some() {
            self.record_loss(true);
        }
        self.pending.push_back((self.next_seq, now));
        self.next_seq
    }

    fn loss_hint(&self) -> f64 {
        self.loss_hint_at(Instant::now())
    }

    fn loss_hint_at(&self, now: Instant) -> f64 {
        let late = self
            .pending
            .iter()
            .filter(|(_, sent_at)| now.saturating_duration_since(*sent_at) >= PING_LATE_TIMEOUT)
            .count();
        let lost = self.loss_window.iter().filter(|lost| **lost).count() + late;
        let total = self.loss_window.len() + late;
        if total == 0 {
            0.0
        } else {
            (lost as f64 / total as f64).clamp(0.0, 1.0)
        }
    }

    fn sample(&mut self, seq: u64, now: Instant) -> Option<(f64, f64)> {
        let index = self
            .pending
            .iter()
            .position(|(pending_seq, _)| *pending_seq == seq)?;
        let (_, sent_at) = self.pending.remove(index)?;
        let elapsed = now.saturating_duration_since(sent_at);
        self.record_loss(elapsed >= PING_LATE_TIMEOUT);
        let rtt = elapsed.as_secs_f64() * 1000.0;
        let rtt = rtt.clamp(0.0, 5_000.0);
        if self.samples == 0 {
            self.srtt_ms = rtt;
            self.rttvar_ms = rtt / 2.0;
        } else {
            let delta = (self.srtt_ms - rtt).abs();
            self.rttvar_ms = 0.75 * self.rttvar_ms + 0.25 * delta;
            self.srtt_ms = 0.875 * self.srtt_ms + 0.125 * rtt;
        }
        self.samples = self.samples.saturating_add(1);
        Some((self.srtt_ms, self.rttvar_ms))
    }

    fn read_timeout(&self) -> Duration {
        if self.samples == 0 {
            return Duration::from_secs(6);
        }
        let millis = (self.srtt_ms + 4.0 * self.rttvar_ms + 2_000.0)
            .clamp(3_000.0, 12_000.0)
            .round() as u64;
        Duration::from_millis(millis)
    }
}

struct WriterContext<'a> {
    peer: PeerId,
    session_id: u64,
    network: &'a str,
    clipboard_epoch: &'a AtomicU64,
    sessions: &'a Sessions,
    events: &'a mpsc::Sender<MeshEvent>,
    rtt: &'a Arc<Mutex<SessionRtt>>,
}

async fn run_writer<W>(
    mut writer: W,
    control_rx: &mut mpsc::Receiver<MeshMessage>,
    rx: &mut mpsc::Receiver<MeshMessage>,
    bulk_rx: &mut mpsc::Receiver<(u64, MeshMessage)>,
    stop_rx: &mut oneshot::Receiver<()>,
    ctx: &WriterContext<'_>,
) where
    W: AsyncWrite + Unpin,
{
    let peer = ctx.peer;
    let id = ctx.session_id;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(2));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut backlog: VecDeque<MeshMessage> = VecDeque::new();
    let mut draining = false;
    loop {
        // High-priority lanes (control/input/pointer) always win. Bulk
        // clipboard traffic is only dequeued when those lanes are idle.
        let (first, bulk_only) = if let Some(message) = backlog.pop_front() {
            (message, false)
        } else if let Ok(message) = control_rx.try_recv() {
            (message, false)
        } else if let Ok(message) = rx.try_recv() {
            (message, false)
        } else if draining {
            match bulk_rx.try_recv() {
                Ok((epoch, message)) if epoch == ctx.clipboard_epoch.load(Ordering::SeqCst) => {
                    (message, true)
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        } else {
            match tokio::select! {
                biased;
                _ = &mut *stop_rx => {
                    draining = true;
                    continue;
                }
                message = control_rx.recv() => match message {
                    Some(message) => Ok((message, false)),
                    None => Err(()),
                },
                message = rx.recv() => match message {
                    Some(message) => Ok((message, false)),
                    None => Err(()),
                },
                message = next_bulk_message(bulk_rx, ctx.clipboard_epoch) => match message {
                    Some(message) => Ok((message, true)),
                    None => Err(()),
                },
                _ = heartbeat.tick() => {
                    let seq = ctx
                        .rtt
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .begin_ping(Instant::now());
                    Ok((MeshMessage::Ping { seq }, false))
                }
            } {
                Ok(value) => value,
                Err(()) => break,
            }
        };
        let mut batch = Vec::with_capacity(16);
        batch.push(first);
        if !bulk_only {
            // Coalesce high-priority traffic only. Bulk clipboard chunks
            // must never be pulled into this batch ahead of control/input.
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
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => break,
                }
            }
        }
        // A bulk round carries exactly one 4 KiB clipboard chunk. Control and
        // input lanes are always selected before the next chunk, bounding the
        // bytes a slow peer can pin ahead of interactive traffic.
        let (bytes, consumed) = encode_batch(&batch, LINE_LIMIT);
        if consumed < batch.len() {
            let tail: Vec<MeshMessage> = batch.drain(consumed..).collect();
            for message in tail.into_iter().rev() {
                // The backlog intentionally carries only control and
                // pointer traffic; never requeue clipboard chunks there.
                if bulk_only && matches!(message, MeshMessage::Clipboard { .. }) {
                    tracing::warn!(peer = %hex(&peer.0), "mesh clipboard chunk exceeds line budget; dropping");
                } else if backlog.len() >= 2048 {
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
        if result.is_ok() && bulk_only {
            tokio::time::sleep(BULK_WRITE_PACING).await;
        }
        if let Err(err) = result {
            tracing::warn!(peer = %hex(&peer.0), %err, "mesh write failed");
            let removed = {
                let mut sessions = ctx
                    .sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let removed = sessions.get(&peer).is_some_and(|session| session.id == id);
                if removed {
                    sessions.remove(&peer);
                }
                removed
            };
            if removed {
                // Never hold the control receiver while waiting for the
                // runtime event lane; a full event lane would otherwise
                // deadlock the command loop and the runtime together.
                if ctx
                    .events
                    .try_send(MeshEvent::Disconnected {
                        peer,
                        network: ctx.network.to_owned(),
                        generation: id,
                    })
                    .is_err()
                {
                    tracing::warn!(peer = %hex(&peer.0), "mesh event lane full; disconnect notification dropped");
                }
            }
            break;
        }
    }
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
    udp_keys: Option<UdpKeys>,
    sessions: Sessions,
    events: mpsc::Sender<MeshEvent>,
    next_id: Arc<AtomicU64>,
    rotation_state: Arc<Mutex<u64>>,
    handshake_backoff: Arc<Mutex<HandshakeBackoff>>,
    clipboard_epoch: Arc<AtomicU64>,
) -> Result<StreamOutcome, MeshError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (read, write) = tokio::io::split(stream);
    let mut reader = BufReader::new(read);
    let mut writer = write;
    let handshake = perform_handshake(
        &mut reader,
        &mut writer,
        &HandshakeParams {
            local,
            local_name,
            network,
            expected,
            local_udp_port,
            local_session_port,
        },
        &events,
    )
    .await?;
    let HandshakeInfo {
        peer,
        name,
        udp_port,
        announced_session_port,
        peer_version,
    } = match handshake {
        HandshakeResult::Ready(info) => info,
        HandshakeResult::Done(outcome) => return Ok(outcome),
    };
    let udp_addr = if udp_port == 0 {
        None
    } else {
        Some(std::net::SocketAddr::new(peer_addr.ip(), udp_port))
    };

    let (tx, mut rx) = mpsc::channel::<MeshMessage>(256);
    // Control messages must not sit behind a burst of pointer frames. The
    // lane is bounded: a stalled writer applies backpressure to the mesh
    // command loop instead of growing key/button/lease traffic without limit.
    let (control_tx, mut control_rx) = mpsc::channel::<MeshMessage>(CONTROL_QUEUE);
    let reject_control = control_tx.clone();
    // Bulk clipboard traffic must not sit in the control queue ahead of
    // keyboard/button events. It gets its own bounded lane below realtime
    // control and pointer frames.
    let (bulk_tx, mut bulk_rx) = mpsc::channel::<(u64, MeshMessage)>(4096);
    let (stop_tx, mut stop_rx) = oneshot::channel::<StopRequest>();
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
        udp_keys,
        stop_tx,
        &sessions,
        &events,
        &next_id,
        &rotation_state,
    )
    .await;
    let Some(id) = id else {
        return Ok(StreamOutcome::Closed);
    };
    // Any authenticated session resets this peer's handshake failure ladder,
    // including inbound sessions accepted by the listener.
    handshake_backoff
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .reset_peer(peer);

    let write_sessions = sessions.clone();
    let write_events = events.clone();
    let write_network = network.to_owned();
    let write_clipboard_epoch = clipboard_epoch.clone();
    let session_rtt = Arc::new(Mutex::new(SessionRtt::default()));
    let write_rtt = session_rtt.clone();
    let (write_cancel_tx, mut write_cancel_rx) = oneshot::channel();
    let (write_stop_tx, mut write_stop_rx) = oneshot::channel::<()>();
    let mut write_task = tokio::spawn(async move {
        let ctx = WriterContext {
            peer,
            session_id: id,
            network: &write_network,
            clipboard_epoch: write_clipboard_epoch.as_ref(),
            sessions: &write_sessions,
            events: &write_events,
            rtt: &write_rtt,
        };
        run_writer(
            writer,
            &mut control_rx,
            &mut rx,
            &mut bulk_rx,
            &mut write_stop_rx,
            &ctx,
        )
        .await;
        // Wake the read loop immediately when the writer fails or closes.
        let _ = write_cancel_tx.send(());
    });

    let mut graceful_stop = false;
    let mut stop_done: Option<oneshot::Sender<()>> = None;
    loop {
        let read_timeout = session_rtt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .read_timeout();
        let read = tokio::select! {
            request = &mut stop_rx => {
                if let Ok(request) = request {
                    graceful_stop = request.graceful;
                    stop_done = request.done;
                }
                break;
            }
            _ = &mut write_cancel_rx => {
                tracing::warn!(peer = %hex(&peer.0), "mesh writer exited; closing read loop");
                break;
            }
            read = tokio::time::timeout(read_timeout, read_line(&mut reader)) => read,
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
                reject_after_handshake(
                    &reject_control,
                    &events,
                    peer,
                    network,
                    peer_version.clone(),
                    PeerErrorCode::UnknownFrame,
                    "mesh session sent an unknown or invalid frame",
                )
                .await;
                break;
            }
        };
        if let MeshMessage::Input { seq, .. } = &message {
            let mut guard = sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(session) = guard.get_mut(&peer)
                && session.id == id
            {
                session.udp_replay.observe(*seq);
            }
        }
        match message {
            MeshMessage::Ping { seq } => {
                let _ = reject_control.try_send(MeshMessage::Pong { seq });
                continue;
            }
            MeshMessage::Pong { seq } => {
                let now = Instant::now();
                let udp_loss = {
                    let guard = sessions
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard
                        .get(&peer)
                        .filter(|session| session.id == id)
                        .map_or(0.0, |session| session.udp_replay.loss_hint())
                };
                let mut rtt = session_rtt
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let measured = rtt.sample(seq, now).map(|(srtt_ms, rttvar_ms)| {
                    (srtt_ms, rttvar_ms, rtt.loss_hint().max(udp_loss))
                });
                drop(rtt);
                if let Some((srtt_ms, rttvar_ms, loss_hint)) = measured {
                    let _ = events.try_send(MeshEvent::Rtt {
                        peer,
                        network: network.to_owned(),
                        generation: id,
                        srtt_ms,
                        rttvar_ms,
                        loss_hint,
                    });
                }
                continue;
            }
            MeshMessage::Reject {
                code,
                message: reason,
                app_version,
            } => {
                tracing::warn!(peer = %hex(&peer.0), %reason, "mesh peer rejected the session");
                emit_handshake_failure(&events, Some(peer), network, code, app_version).await;
                break;
            }
            message => {
                let _ = events
                    .send(MeshEvent::Message {
                        peer,
                        network: network.to_owned(),
                        message,
                        generation: id,
                    })
                    .await;
            }
        }
    }
    if graceful_stop {
        // Network switches tear down sessions after enqueueing final
        // presence/topology control messages. Tell the writer to drain the
        // queued lanes and exit instead of keeping channels open forever.
        let _ = write_stop_tx.send(());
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
        let mut sessions = sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
                generation: id,
            })
            .await;
    }
    if let Some(done) = stop_done {
        let _ = done.send(());
    }
    Ok(StreamOutcome::Completed)
}

/// Decrypt one UDP pointer datagram and advance the replay window under a
/// single session lock. The cached cipher belongs to that exact session, so a
/// reconnect can never mix keys or poison the replacement replay window.
fn accept_udp_packet_with_generation(
    sessions: &Sessions,
    peer: PeerId,
    local: PeerId,
    bytes: &[u8],
) -> Option<(u64, udp::PointerDatagram)> {
    let mut guard = sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let session = guard.get_mut(&peer)?;
    let cipher = session.udp_recv_cipher.as_ref()?;
    let packet = cipher.open(bytes)?;
    if packet.sender != peer.0 || packet.target != local.0 {
        return None;
    }
    if !session.udp_replay.accept(packet.seq) {
        return None;
    }
    Some((session.id, packet))
}

#[cfg(test)]
fn accept_udp_packet(
    sessions: &Sessions,
    peer: PeerId,
    local: PeerId,
    bytes: &[u8],
) -> Option<udp::PointerDatagram> {
    accept_udp_packet_with_generation(sessions, peer, local, bytes).map(|(_, packet)| packet)
}

async fn send_udp_datagram(
    primary: Option<&UdpSocket>,
    fallback_v4: &mut Option<UdpSocket>,
    fallback_v6: &mut Option<UdpSocket>,
    addr: std::net::SocketAddr,
    bytes: &[u8],
) -> bool {
    if let Some(socket) = primary {
        let same_family = socket
            .local_addr()
            .map(|local| local.is_ipv4() == addr.is_ipv4())
            .unwrap_or(false);
        if same_family && socket.send_to(bytes, addr).await.is_ok() {
            return true;
        }
    }
    let fallback = if addr.is_ipv4() {
        if fallback_v4.is_none() {
            *fallback_v4 = UdpSocket::bind("0.0.0.0:0").await.ok();
        }
        fallback_v4.as_ref()
    } else {
        if fallback_v6.is_none() {
            *fallback_v6 = UdpSocket::bind("[::]:0").await.ok();
        }
        fallback_v6.as_ref()
    };
    match fallback {
        Some(socket) => socket.send_to(bytes, addr).await.is_ok(),
        None => false,
    }
}

#[allow(clippy::too_many_arguments)]
async fn dial_peer(
    target: PeerId,
    network: String,
    live_network: Arc<Mutex<String>>,
    address: String,
    name: String,
    identity: Arc<Identity>,
    sessions: Sessions,
    events: mpsc::Sender<MeshEvent>,
    next_id: Arc<AtomicU64>,
    local_name: Arc<Mutex<String>>,
    local: PeerId,
    local_udp_port: u16,
    local_session_port: u16,
    handshake_backoff: Arc<Mutex<HandshakeBackoff>>,
    rotation_state: Arc<Mutex<u64>>,
    clipboard_epoch: Arc<AtomicU64>,
) {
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
    configure_tcp(&tcp);
    let record_failure = |code: PeerErrorCode| {
        if handshake_failure_is_non_transient(code) {
            let delay = handshake_backoff
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .record_failure(target, Instant::now());
            tracing::warn!(
                peer = %hex(&target.0),
                code = ?code,
                retry_in_ms = delay.as_millis() as u64,
                "mesh handshake failed permanently; backing off peer"
            );
        }
    };
    let config = match client_config(identity.tls(), &[target]) {
        Ok(config) => config,
        Err(err) => {
            tracing::warn!(peer = %hex(&target.0), %err, "mesh TLS config failed");
            emit_handshake_failure(
                &events,
                Some(target),
                &network,
                PeerErrorCode::CertificateMismatch,
                None,
            )
            .await;
            record_failure(PeerErrorCode::CertificateMismatch);
            return;
        }
    };
    let tls =
        match tokio::time::timeout(Duration::from_secs(5), connect(tcp, Arc::new(config))).await {
            Ok(Ok(tls)) => tls,
            Ok(Err(err)) => {
                let code = tls_failure_code(&err);
                tracing::warn!(peer = %hex(&target.0), %err, ?code, "mesh TLS handshake failed");
                emit_handshake_failure(&events, Some(target), &network, code, None).await;
                record_failure(code);
                return;
            }
            Err(_) => {
                tracing::warn!(peer = %hex(&target.0), "mesh TLS handshake timed out");
                emit_handshake_failure(
                    &events,
                    Some(target),
                    &network,
                    PeerErrorCode::TlsHandshake,
                    None,
                )
                .await;
                return;
            }
        };
    let udp_keys = export_udp_keys(&tls).ok();
    match handle_stream(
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
        udp_keys,
        sessions,
        events,
        next_id,
        rotation_state,
        handshake_backoff.clone(),
        clipboard_epoch,
    )
    .await
    {
        Ok(StreamOutcome::Completed) => {
            handshake_backoff
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .reset_peer(target);
        }
        Ok(StreamOutcome::HandshakeFailed(code)) => record_failure(code),
        Ok(StreamOutcome::Closed) => {}
        Err(_) => {}
    }
    let _ = name;
}

async fn run_udp_receiver(
    socket: Arc<UdpSocket>,
    sessions: Sessions,
    events: mpsc::Sender<MeshEvent>,
    network: Arc<Mutex<String>>,
    network_generation: Arc<AtomicU64>,
    local: PeerId,
) {
    let mut buffer = [0u8; udp::MAX_DATAGRAM];
    let mut error_backoff = INITIAL_ERROR_BACKOFF;
    let mut error_logged: Option<Instant> = None;
    let mut cached_generation = u64::MAX;
    let mut cached_network: Arc<str> = Arc::from("");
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
        let Some((generation, packet)) =
            accept_udp_packet_with_generation(&sessions, peer, local, &buffer[..len])
        else {
            continue;
        };
        tracing::trace!(peer=%hex(&sender), seq = packet.seq, count = packet.events.len(), "pointer udp received");
        let network_gen = network_generation.load(Ordering::Acquire);
        if network_gen != cached_generation {
            cached_network = Arc::from(
                network
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_str(),
            );
            cached_generation = network_gen;
        }
        let _ = events
            .send(MeshEvent::Pointer {
                peer,
                network: cached_network.clone(),
                epoch: packet.epoch,
                seq: packet.seq,
                events: packet.events,
                generation,
            })
            .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_accept_loop(
    listener: TcpListener,
    local: PeerId,
    local_name: Arc<Mutex<String>>,
    store: Arc<Mutex<PeerStore>>,
    network: Arc<Mutex<String>>,
    sessions: Sessions,
    events: mpsc::Sender<MeshEvent>,
    identity: Arc<Identity>,
    next_id: Arc<AtomicU64>,
    rotation_state: Arc<Mutex<u64>>,
    handshake_backoff: Arc<Mutex<HandshakeBackoff>>,
    clipboard_epoch: Arc<AtomicU64>,
    local_udp_port: u16,
    local_session_port: u16,
) {
    let mut accept_backoff = INITIAL_ERROR_BACKOFF;
    let mut accept_error_logged: Option<Instant> = None;
    loop {
        let (tcp, peer_addr) = match listener.accept().await {
            Ok((tcp, peer)) => {
                accept_backoff = INITIAL_ERROR_BACKOFF;
                configure_tcp(&tcp);
                (tcp, peer)
            }
            Err(err) => {
                if accept_error_logged.is_none_or(|last| last.elapsed() >= ERROR_LOG_INTERVAL) {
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
        let rotation_state = rotation_state.clone();
        let handshake_backoff = handshake_backoff.clone();
        let clipboard_epoch = clipboard_epoch.clone();
        tokio::spawn(async move {
            let (network_snapshot, trusted_peer_ids): (String, Vec<PeerId>) = {
                // The listener rebuilds trusted peers for every connection so
                // a peer paired after startup can connect without restart.
                let network = network
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let pairs = store
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let trusted_peer_ids: Vec<PeerId> = pairs
                    .iter_network(&network)
                    .map(|record| record.peer_id)
                    .collect();
                (network, trusted_peer_ids)
            };
            let config = match server_config(identity.tls(), &trusted_peer_ids) {
                Ok(config) => config,
                Err(err) => {
                    tracing::warn!(%err, "mesh listener TLS config failed");
                    emit_handshake_failure(
                        &events,
                        None,
                        &network_snapshot,
                        PeerErrorCode::TlsHandshake,
                        None,
                    )
                    .await;
                    return;
                }
            };
            let mut tls =
                match tokio::time::timeout(Duration::from_secs(5), accept(tcp, Arc::new(config)))
                    .await
                {
                    Ok(Ok(tls)) => tls,
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "mesh listener TLS handshake failed");
                        emit_handshake_failure(
                            &events,
                            None,
                            &network_snapshot,
                            PeerErrorCode::TlsHandshake,
                            None,
                        )
                        .await;
                        return;
                    }
                    Err(_) => {
                        tracing::warn!("mesh listener TLS handshake timed out");
                        emit_handshake_failure(
                            &events,
                            None,
                            &network_snapshot,
                            PeerErrorCode::TlsHandshake,
                            None,
                        )
                        .await;
                        return;
                    }
                };
            let Some(peer_cert) = server_peer_certificate(&tls) else {
                emit_handshake_failure(
                    &events,
                    None,
                    &network_snapshot,
                    PeerErrorCode::Unauthenticated,
                    None,
                )
                .await;
                return;
            };
            let expected = match verify_self_signed_ed25519_cert(&peer_cert) {
                Ok((peer_id, _)) if trusted_peer_ids.contains(&peer_id) => peer_id,
                Ok((peer_id, _)) => {
                    let _ = reject_handshake(
                        &mut tls,
                        &events,
                        Some(peer_id),
                        &network_snapshot,
                        PeerErrorCode::Unauthenticated,
                        None,
                        "mesh peer certificate is not a trusted Ed25519 identity",
                    )
                    .await;
                    return;
                }
                Err(_) => {
                    let _ = reject_handshake(
                        &mut tls,
                        &events,
                        None,
                        &network_snapshot,
                        PeerErrorCode::Unauthenticated,
                        None,
                        "mesh peer certificate is not a valid Limina identity",
                    )
                    .await;
                    return;
                }
            };
            let udp_keys = export_udp_keys(&tls).ok();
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
                udp_keys,
                sessions,
                events,
                next_id,
                rotation_state,
                handshake_backoff,
                clipboard_epoch,
            )
            .await;
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_dial_loop(
    sessions: Sessions,
    events: mpsc::Sender<MeshEvent>,
    identity: Arc<Identity>,
    next_id: Arc<AtomicU64>,
    store: Arc<Mutex<PeerStore>>,
    in_flight: Arc<Mutex<HashSet<PeerId>>>,
    local_name: Arc<Mutex<String>>,
    network: Arc<Mutex<String>>,
    dial_notify: Arc<Notify>,
    handshake_backoff: Arc<Mutex<HandshakeBackoff>>,
    rotation_state: Arc<Mutex<u64>>,
    clipboard_epoch: Arc<AtomicU64>,
    local: PeerId,
    udp_advertise_port: u16,
    local_session_port: u16,
) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = dial_notify.notified() => {}
        }
        let active = network
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let targets: Vec<(PeerId, String, String)> = {
            let store = store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            store
                .targets_network(&active)
                .filter_map(|record| {
                    record
                        .address
                        .as_ref()
                        .map(|address| (record.peer_id, address.clone(), record.name.clone()))
                })
                .collect()
        };
        for (target, address, _name) in targets {
            // Both sides may dial. The session selector still keeps the
            // deterministic lower-id outgoing session, but a one-way
            // reachability failure no longer leaves the pair permanently
            // disconnected.
            if sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&target)
            {
                continue;
            }
            if !handshake_backoff
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retry_allowed(target, Instant::now())
            {
                continue;
            }
            let mut flight = in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
            let active = active.clone();
            let live_network = network.clone();
            let handshake_backoff = handshake_backoff.clone();
            let rotation_state = rotation_state.clone();
            let clipboard_epoch = clipboard_epoch.clone();
            tokio::spawn(async move {
                dial_peer(
                    target,
                    active,
                    live_network,
                    address,
                    String::new(),
                    identity,
                    sessions,
                    events,
                    next_id,
                    local_name,
                    local,
                    udp_advertise_port,
                    local_session_port,
                    handshake_backoff,
                    rotation_state,
                    clipboard_epoch,
                )
                .await;
                in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&target);
            });
        }
    }
}

/// Stop every session for an explicit network switch or reconnect and notify
/// the runtime for each peer so connected state and leases cannot stay stale.
fn disconnect_all_sessions(
    sessions: &Sessions,
    events: &mpsc::Sender<MeshEvent>,
    network: &Arc<Mutex<String>>,
) {
    let dropped: Vec<(PeerId, u64, oneshot::Sender<StopRequest>)> = {
        let mut guard = sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .drain()
            .map(|(peer, session)| (peer, session.id, session.stop))
            .collect()
    };
    let network_name = network
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    for (peer, generation, stop) in dropped {
        let _ = stop.send(StopRequest {
            graceful: true,
            done: None,
        });
        if let Err(err) = events.try_send(MeshEvent::Disconnected {
            peer,
            network: network_name.clone(),
            generation,
        }) {
            tracing::warn!(
                peer = %hex(&peer.0),
                ?err,
                "mesh event lane full or closed; disconnect notification dropped"
            );
        }
    }
}

/// Remove one peer's session when its control lane stalls. Only that peer is
/// stopped; healthy peers continue on the shared command loop.
fn disconnect_peer_session(
    sessions: &Sessions,
    peer: PeerId,
    expected_id: Option<u64>,
    dial_notify: &Notify,
    events: &mpsc::Sender<MeshEvent>,
    network: &Arc<Mutex<String>>,
) -> bool {
    let stopped = {
        let mut guard = sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.get(&peer) {
            Some(session) if expected_id.is_none_or(|id| session.id == id) => guard.remove(&peer),
            _ => None,
        }
    };
    let Some(session) = stopped else {
        return false;
    };
    let generation = session.id;
    let _ = session.stop.send(StopRequest {
        graceful: false,
        done: None,
    });
    let network_name = network
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Err(err) = events.try_send(MeshEvent::Disconnected {
        peer,
        network: network_name,
        generation,
    }) {
        tracing::warn!(
            peer = %hex(&peer.0),
            ?err,
            "mesh event lane full or closed; disconnect notification dropped"
        );
    }
    dial_notify.notify_one();
    true
}

#[allow(clippy::too_many_arguments)]
async fn handle_pointer_command(
    target: PeerId,
    mut batch: InputBatch,
    command_rx: &mut mpsc::Receiver<Command>,
    pending_commands: &mut VecDeque<Command>,
    sessions: &Sessions,
    udp_socket: Option<&UdpSocket>,
    fallback_v4: &mut Option<UdpSocket>,
    fallback_v6: &mut Option<UdpSocket>,
    local: PeerId,
    dial_notify: &Notify,
    events: &mpsc::Sender<MeshEvent>,
    network: &Arc<Mutex<String>>,
    udp_buffer: &mut [u8],
) {
    let mesh_events = events;
    // Coalesce contiguous queued pointer batches without crossing a
    // non-pointer command, preserving total order.
    while let Ok(next) = command_rx.try_recv() {
        match next {
            Command::Pointer(next_target, next_batch)
                if next_target == target && next_batch.epoch == batch.epoch =>
            {
                batch.events.extend(next_batch.events);
                batch.seq = next_batch.seq;
            }
            other => {
                pending_commands.push_back(other);
                break;
            }
        }
        if batch.events.len() >= 512 {
            break;
        }
    }
    let events = coalesce_pointer_events(&batch.events);
    if events.is_empty() {
        return;
    }
    batch.events = events;
    let session = sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&target)
        .map(|session| {
            let sealed = match (session.udp_addr, session.udp_send_cipher.as_ref()) {
                (Some(addr), Some(cipher)) => cipher
                    .seal_into(
                        local.0,
                        target.0,
                        batch.epoch,
                        batch.seq,
                        &batch.events,
                        udp_buffer,
                    )
                    .map(|len| (addr, len)),
                _ => None,
            };
            (session.id, sealed)
        });
    let Some((session_id, sealed)) = session else {
        return;
    };
    let mut sent = false;
    if let Some((addr, len)) = sealed {
        let bytes = &udp_buffer[..len];
        sent = send_udp_datagram(udp_socket, fallback_v4, fallback_v6, addr, bytes).await;
        tracing::trace!(%addr, bytes = bytes.len(), "pointer udp sent");
    }
    if !sent {
        // This command lane is the serialization point for Input/LeaseRelease.
        // Revalidate the session after the UDP await and only then enqueue TCP
        // fallback.
        let current = sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&target)
            .filter(|session| session.id == session_id)
            .map(|session| session.control.clone());
        if let Some(control) = current {
            match control.try_send(MeshMessage::Input {
                source: hex(&local.0),
                epoch: batch.epoch,
                seq: batch.seq,
                events: batch.events,
            }) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::warn!(
                        peer = %hex(&target.0),
                        "mesh control queue full; disconnecting stalled peer"
                    );
                    disconnect_peer_session(
                        sessions,
                        target,
                        Some(session_id),
                        dial_notify,
                        mesh_events,
                        network,
                    );
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    tracing::debug!("mesh control queue closed");
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_command_loop(
    mut command_rx: mpsc::Receiver<Command>,
    sessions: Sessions,
    events: mpsc::Sender<MeshEvent>,
    network: Arc<Mutex<String>>,
    network_generation: Arc<AtomicU64>,
    clipboard_epoch: Arc<AtomicU64>,
    handshake_backoff: Arc<Mutex<HandshakeBackoff>>,
    udp_socket: Option<Arc<UdpSocket>>,
    dial_notify: Arc<Notify>,
    local: PeerId,
) {
    let mut pending_commands: VecDeque<Command> = VecDeque::new();
    let mut fallback_v4: Option<UdpSocket> = None;
    let mut fallback_v6: Option<UdpSocket> = None;
    let mut udp_buffer = [0u8; udp::MAX_DATAGRAM];
    loop {
        let command = if let Some(command) = pending_commands.pop_front() {
            Some(command)
        } else {
            command_rx.recv().await
        };
        let Some(command) = command else {
            break;
        };
        match command {
            Command::Send(target, message, clipboard_tag) => {
                if !clipboard_epoch_matches(clipboard_tag, &clipboard_epoch) {
                    continue;
                }
                let session = sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&target)
                    .map(|session| {
                        (
                            session.id,
                            session.writer.clone(),
                            session.control.clone(),
                            session.bulk.clone(),
                        )
                    });
                if let Some((session_id, writer, control, bulk)) = session {
                    if matches!(message, MeshMessage::Clipboard { .. }) {
                        if bulk
                            .try_send((clipboard_tag.unwrap_or(0), message))
                            .is_err()
                        {
                            tracing::debug!("mesh clipboard queue full; dropping message");
                        }
                    } else if reliable_message(&message) {
                        match control.try_send(message) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                tracing::warn!(
                                    peer = %hex(&target.0),
                                    "mesh control queue full; disconnecting stalled peer"
                                );
                                disconnect_peer_session(
                                    &sessions,
                                    target,
                                    Some(session_id),
                                    &dial_notify,
                                    &events,
                                    &network,
                                );
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                tracing::debug!("mesh control queue closed");
                            }
                        }
                    } else if writer.try_send(message).is_err() {
                        tracing::debug!("mesh send queue full; dropping message");
                    }
                }
            }
            Command::Broadcast(message, clipboard_tag) => {
                if !clipboard_epoch_matches(clipboard_tag, &clipboard_epoch) {
                    continue;
                }
                let sessions_snapshot: Vec<_> = sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
                    .map(|(peer, session)| {
                        (
                            *peer,
                            session.id,
                            session.writer.clone(),
                            session.control.clone(),
                            session.bulk.clone(),
                        )
                    })
                    .collect();
                let reliable = reliable_message(&message);
                let clipboard = matches!(message, MeshMessage::Clipboard { .. });
                for (peer, session_id, writer, control, bulk) in sessions_snapshot {
                    if clipboard {
                        if bulk
                            .try_send((clipboard_tag.unwrap_or(0), message.clone()))
                            .is_err()
                        {
                            tracing::debug!("mesh clipboard queue full; dropping message");
                        }
                    } else if reliable {
                        match control.try_send(message.clone()) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                tracing::warn!(
                                    peer = %hex(&peer.0),
                                    "mesh control queue full; disconnecting stalled peer"
                                );
                                disconnect_peer_session(
                                    &sessions,
                                    peer,
                                    Some(session_id),
                                    &dial_notify,
                                    &events,
                                    &network,
                                );
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                tracing::debug!("mesh control queue closed");
                            }
                        }
                    } else if writer.try_send(message.clone()).is_err() {
                        tracing::debug!("mesh broadcast queue full; dropping message");
                    }
                }
            }
            Command::Pointer(target, batch) => {
                handle_pointer_command(
                    target,
                    batch,
                    &mut command_rx,
                    &mut pending_commands,
                    &sessions,
                    udp_socket.as_deref(),
                    &mut fallback_v4,
                    &mut fallback_v6,
                    local,
                    &dial_notify,
                    &events,
                    &network,
                    &mut udp_buffer,
                )
                .await;
            }
            Command::Reload => {
                handshake_backoff
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                dial_notify.notify_one();
            }
            Command::RotateSessions(cutoff) => {
                let mut waiters = Vec::new();
                {
                    let mut guard = sessions
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let peers: Vec<PeerId> = guard
                        .iter()
                        .filter(|(_, session)| session.id < cutoff)
                        .map(|(peer, _)| *peer)
                        .collect();
                    for peer in peers {
                        if let Some(session) = guard.remove(&peer) {
                            let (done_tx, done_rx) = oneshot::channel();
                            let _ = session.stop.send(StopRequest {
                                graceful: false,
                                done: Some(done_tx),
                            });
                            waiters.push(done_rx);
                        }
                    }
                }
                let events = events.clone();
                tokio::spawn(async move {
                    for done in waiters {
                        let _ = done.await;
                    }
                    let _ = events
                        .send(MeshEvent::SessionsRotated { generation: cutoff })
                        .await;
                });
            }
            Command::SetNetwork(next) => {
                if next.trim().is_empty() {
                    tracing::warn!("ignoring empty mesh network id");
                    continue;
                }
                *network
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
                network_generation.fetch_add(1, Ordering::Release);
                handshake_backoff
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                disconnect_all_sessions(&sessions, &events, &network);
                dial_notify.notify_one();
            }
            Command::Reconnect => {
                handshake_backoff
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                disconnect_all_sessions(&sessions, &events, &network);
                dial_notify.notify_one();
            }
            Command::Disconnect(target) => {
                let stopped = sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&target)
                    .map(|session| session.stop);
                if let Some(stop) = stopped {
                    let _ = stop.send(StopRequest {
                        graceful: true,
                        done: None,
                    });
                }
            }
        }
    }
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
    if active_network.trim().is_empty() {
        return Err(MeshError::Protocol(
            "mesh active network id must not be empty".to_owned(),
        ));
    }
    let network = Arc::new(Mutex::new(active_network));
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
    let rotation_state = Arc::new(Mutex::new(0u64));
    let clipboard_epoch = Arc::new(AtomicU64::new(0u64));
    let in_flight: Arc<Mutex<HashSet<PeerId>>> = Arc::new(Mutex::new(HashSet::new()));
    let handshake_backoff = Arc::new(Mutex::new(HandshakeBackoff::default()));
    let (commands, command_rx) = mpsc::channel::<Command>(COMMAND_QUEUE);
    let network_generation = Arc::new(AtomicU64::new(0));
    if let Some(socket) = udp_socket.clone() {
        tokio::spawn(run_udp_receiver(
            socket,
            sessions.clone(),
            events.clone(),
            network.clone(),
            network_generation.clone(),
            local,
        ));
    }

    let local_name = Arc::new(Mutex::new(name.clone()));
    let handle = MeshHandle {
        local,
        name: local_name.clone(),
        network: network.clone(),
        commands: commands.clone(),
        clipboard_epoch: clipboard_epoch.clone(),
        next_id: next_id.clone(),
        rotation_state: rotation_state.clone(),
        deferred: Arc::new(crate::handle::DeferredCommands::default()),
    };

    tokio::spawn(run_accept_loop(
        listener,
        local,
        local_name.clone(),
        store.clone(),
        network.clone(),
        sessions.clone(),
        events.clone(),
        identity.clone(),
        next_id.clone(),
        rotation_state.clone(),
        handshake_backoff.clone(),
        clipboard_epoch.clone(),
        udp_advertise_port,
        local_session_port,
    ));

    let dial_notify = Arc::new(Notify::new());
    tokio::spawn(run_dial_loop(
        sessions.clone(),
        events.clone(),
        identity.clone(),
        next_id.clone(),
        store.clone(),
        in_flight.clone(),
        local_name,
        network.clone(),
        dial_notify.clone(),
        handshake_backoff.clone(),
        rotation_state.clone(),
        clipboard_epoch.clone(),
        local,
        udp_advertise_port,
        local_session_port,
    ));

    tokio::spawn(run_command_loop(
        command_rx,
        sessions,
        events,
        network,
        network_generation,
        clipboard_epoch,
        handshake_backoff,
        udp_socket,
        dial_notify,
        local,
    ));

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
        SIO_UDP_CONNRESET, SO_EXCLUSIVEADDRUSE, SOCKET_ERROR, SOL_SOCKET, WSAIoctl, setsockopt,
    };

    pub(super) fn bind_tcp_listener(address: SocketAddr) -> io::Result<TcpListener> {
        let socket = socket2::Socket::new(domain(address), socket2::Type::STREAM, None)?;
        if address.is_ipv6() {
            socket.set_only_v6(false)?;
        }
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
        if address.is_ipv6() {
            socket.set_only_v6(false)?;
        }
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

    #[test]
    fn non_transient_handshake_backoff_exponentially_grows_to_thirty_seconds() {
        let peer = PeerId([0x5a; 16]);
        let now = Instant::now();
        let mut backoff = HandshakeBackoff::default();
        assert!(backoff.retry_allowed(peer, now));
        let expected = [
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(8),
            Duration::from_secs(16),
            Duration::from_secs(30),
            Duration::from_secs(30),
        ];
        for (index, delay) in expected.into_iter().enumerate() {
            let recorded = backoff.record_failure(peer, now);
            assert_eq!(recorded, delay, "failure {index}");
            assert!(!backoff.retry_allowed(peer, now + delay - Duration::from_millis(1)));
            assert!(backoff.retry_allowed(peer, now + delay));
        }
        // Transient classifications stay out of the permanent backoff rule.
        assert!(handshake_failure_is_non_transient(
            PeerErrorCode::VersionMismatch
        ));
        assert!(handshake_failure_is_non_transient(
            PeerErrorCode::NetworkMismatch
        ));
        assert!(handshake_failure_is_non_transient(
            PeerErrorCode::CertificateMismatch
        ));
        assert!(!handshake_failure_is_non_transient(
            PeerErrorCode::TlsHandshake
        ));
        assert!(!handshake_failure_is_non_transient(
            PeerErrorCode::UnknownFrame
        ));
        backoff.reset_peer(peer);
        assert!(backoff.retry_allowed(peer, now));
        backoff.record_failure(peer, now);
        backoff.record_failure(peer, now);
        backoff.clear();
        assert!(backoff.retry_allowed(peer, now));
        assert_eq!(
            backoff.record_failure(peer, now),
            Duration::from_secs(2),
            "clear must reset the failure ladder"
        );
    }

    #[test]
    fn same_direction_fresh_session_replaces_stale_one_but_direction_rule_holds() {
        let lower = PeerId([0x01; 16]);
        let higher = PeerId([0x02; 16]);
        let dummy = |outgoing: bool| {
            let (writer, _) = mpsc::channel(1);
            let (control, _) = mpsc::channel(1);
            let (bulk, _) = mpsc::channel(1);
            let (stop, _) = oneshot::channel();
            Session {
                id: 1,
                outgoing,
                writer,
                control,
                bulk,
                udp_addr: None,
                udp_send_cipher: None,
                udp_recv_cipher: None,
                udp_replay: udp::ReplayWindow::default(),
                stop,
            }
        };
        let stale_outgoing = dummy(true);
        assert!(select_session(lower, higher, true, Some(&stale_outgoing)));
        let stale_incoming = dummy(false);
        assert!(select_session(lower, higher, false, Some(&stale_incoming)));
        // Cross-direction ties still prefer outgoing on the lower peer.
        assert!(select_session(lower, higher, true, Some(&stale_incoming)));
        assert!(!select_session(lower, higher, false, Some(&stale_outgoing)));
        // The higher peer's preferred direction is incoming.
        assert!(select_session(higher, lower, false, Some(&dummy(true))));
        assert!(!select_session(higher, lower, true, Some(&dummy(false))));
    }

    #[test]
    fn udp_replay_window_is_bound_to_session_identity() {
        let peer = PeerId([0x11; 16]);
        let local = PeerId([0x22; 16]);
        let key = [0x44u8; 32];
        let keys = UdpKeys {
            client_to_server: key,
            server_to_client: key,
        };
        let make_session = |id: u64| {
            let (writer, _) = mpsc::channel(1);
            let (control, _) = mpsc::channel(1);
            let (bulk, _) = mpsc::channel(1);
            let (stop, _) = oneshot::channel();
            let (udp_send_cipher, udp_recv_cipher) = udp_ciphers(Some(keys), true);
            Session {
                id,
                outgoing: true,
                writer,
                control,
                bulk,
                udp_addr: None,
                udp_send_cipher,
                udp_recv_cipher,
                udp_replay: udp::ReplayWindow::default(),
                stop,
            }
        };
        let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
        sessions
            .lock()
            .expect("sessions")
            .insert(peer, make_session(1));
        let packet = udp::PointerDatagram {
            sender: peer.0,
            target: local.0,
            epoch: 1,
            seq: 99,
            events: vec![
                limina_proto::InputEvent {
                    kind: 2,
                    code: 0,
                    value: 5,
                },
                limina_proto::InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                },
            ],
        };
        let bytes = udp::seal(&key, &packet).expect("seal");
        let (session_id, decoded) =
            accept_udp_packet_with_generation(&sessions, peer, local, &bytes)
                .expect("accept old session");
        assert_eq!(session_id, 1);
        assert_eq!(decoded.seq, 99);
        sessions
            .lock()
            .expect("sessions")
            .insert(peer, make_session(2));
        let mut fresh = packet.clone();
        fresh.seq = 100;
        let fresh_bytes = udp::seal(&key, &fresh).expect("seal fresh");
        assert!(
            accept_udp_packet(&sessions, peer, local, &fresh_bytes).is_some(),
            "current session packet accepted"
        );
        assert!(
            accept_udp_packet(&sessions, peer, local, &fresh_bytes).is_none(),
            "current session replay rejected"
        );
    }

    #[tokio::test]
    async fn udp_send_matches_target_address_family() {
        let primary = UdpSocket::bind("127.0.0.1:0").await.expect("v4 primary");
        let Ok(receiver) = UdpSocket::bind("[::1]:0").await else {
            return;
        };
        let addr = receiver.local_addr().expect("receiver addr");
        let mut fallback_v4 = None;
        let mut fallback_v6 = None;
        assert!(
            send_udp_datagram(
                Some(&primary),
                &mut fallback_v4,
                &mut fallback_v6,
                addr,
                b"ping"
            )
            .await
        );
        let mut buffer = [0u8; 16];
        let (len, _) =
            tokio::time::timeout(Duration::from_secs(1), receiver.recv_from(&mut buffer))
                .await
                .expect("recv timeout")
                .expect("recv");
        assert_eq!(&buffer[..len], b"ping");
    }

    #[tokio::test]
    async fn tcp_connections_enable_keepalive() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let addr = listener.local_addr().expect("addr");
        let accept = tokio::spawn(async move { listener.accept().await.expect("accept").0 });
        let client = TcpStream::connect(addr).await.expect("connect");
        configure_tcp(&client);
        let server = accept.await.expect("join");
        assert!(
            socket2::SockRef::from(&client)
                .keepalive()
                .expect("keepalive query")
        );
        let _ = server;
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
            remote_identity.tls().cert_der().to_vec(),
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

        let config = client_config(remote_identity.tls(), &[local_identity.peer_id()])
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
            app_version: None,
            min_mesh_version: None,
        };
        write
            .write_all(
                format!("{}\n", serde_json::to_string(&hello).expect("hello json")).as_bytes(),
            )
            .await
            .expect("write hello");
        write.flush().await.expect("flush hello");

        let rejection = tokio::time::timeout(Duration::from_secs(2), read_line(&mut reader))
            .await
            .expect("server rejection timeout")
            .expect("server rejection read")
            .expect("server rejection line");
        assert!(matches!(
            serde_json::from_str::<MeshMessage>(rejection.trim()).expect("rejection json"),
            MeshMessage::Reject {
                code: PeerErrorCode::NetworkMismatch,
                ..
            }
        ));
        let mut reported = false;
        while let Ok(event) = events_rx.try_recv() {
            assert!(
                !matches!(event, MeshEvent::Connected { .. }),
                "switched-network peer must not connect: {event:?}"
            );
            if matches!(
                event,
                MeshEvent::HandshakeFailed {
                    error: LastPeerError {
                        code: PeerErrorCode::NetworkMismatch,
                        ..
                    },
                    ..
                }
            ) {
                reported = true;
            }
        }
        assert!(reported, "network mismatch must be reported to the node");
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
    async fn reload_wakes_dialer_for_new_peer_within_100ms() {
        let local_dir = tempfile::tempdir().expect("local tempdir");
        let remote_dir = tempfile::tempdir().expect("remote tempdir");
        let local_identity =
            Arc::new(Identity::load_or_create(local_dir.path()).expect("local identity"));
        let remote_identity =
            Arc::new(Identity::load_or_create(remote_dir.path()).expect("remote identity"));
        let local_peer = local_identity.peer_id();
        let remote_peer = remote_identity.peer_id();
        let remote_listen = free_loopback_addr();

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
                    local_identity.tls().cert_der().to_vec(),
                )
                .expect("local record")
                .with_network("net")
                .expect("network"),
            )
            .expect("store local");
        let (remote_tx, mut _remote_events) = mpsc::channel(16);
        let _remote_mesh = start(
            remote_identity.clone(),
            "remote".to_owned(),
            "net".to_owned(),
            remote_store,
            remote_listen,
            0,
            None,
            remote_tx,
        )
        .await
        .expect("remote mesh starts");

        let local_store = Arc::new(Mutex::new(
            PeerStore::load(local_dir.path().join("peers.toml")).expect("local store"),
        ));
        let (local_tx, mut local_events) = mpsc::channel(16);
        let handle = start(
            local_identity.clone(),
            "local".to_owned(),
            "net".to_owned(),
            local_store.clone(),
            free_loopback_addr(),
            0,
            None,
            local_tx,
        )
        .await
        .expect("local mesh starts");

        local_store
            .lock()
            .expect("local store")
            .upsert(
                PeerRecord::new_with_cert(
                    remote_peer,
                    "remote",
                    remote_identity.tls().cert_der().to_vec(),
                )
                .expect("remote record")
                .with_address(remote_listen.to_string())
                .expect("remote address")
                .with_network("net")
                .expect("network"),
            )
            .expect("store remote");

        let started = Instant::now();
        handle.reload();
        let _ = tokio::time::timeout(
            Duration::from_millis(100),
            next_connected(&mut local_events, remote_peer),
        )
        .await
        .expect("reload should wake the dialer well before the 1s tick");
        assert!(started.elapsed() < Duration::from_millis(100));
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
                    local_identity.tls().cert_der().to_vec(),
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
                    remote_identity.tls().cert_der().to_vec(),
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

    async fn tls_rejection(
        listen: std::net::SocketAddr,
        client_identity: &Identity,
        server_certificate: &[u8],
        frame: &str,
    ) -> MeshMessage {
        let server_peer = verify_self_signed_ed25519_cert(server_certificate)
            .expect("valid server certificate")
            .0;
        let tcp = TcpStream::connect(listen).await.expect("tcp connect");
        let config = client_config(client_identity.tls(), &[server_peer]).expect("client config");
        let tls = tokio::time::timeout(Duration::from_secs(2), connect(tcp, Arc::new(config)))
            .await
            .expect("tls handshake timeout")
            .expect("tls handshake");
        let (read, mut write) = tokio::io::split(tls);
        let mut reader = BufReader::new(read);
        let hello = tokio::time::timeout(Duration::from_secs(2), read_line(&mut reader))
            .await
            .expect("server hello timeout")
            .expect("server hello read")
            .expect("server hello line");
        assert!(matches!(
            serde_json::from_str::<MeshMessage>(hello.trim()).expect("server hello"),
            MeshMessage::Hello { .. }
        ));
        write
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .expect("write frame");
        write.flush().await.expect("flush frame");
        let rejection = tokio::time::timeout(Duration::from_secs(2), read_line(&mut reader))
            .await
            .expect("rejection timeout")
            .expect("rejection read")
            .expect("rejection line");
        serde_json::from_str(rejection.trim()).expect("rejection json")
    }

    async fn next_handshake_failure(
        events: &mut mpsc::Receiver<MeshEvent>,
        code: PeerErrorCode,
    ) -> LastPeerError {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match events.recv().await {
                    Some(MeshEvent::HandshakeFailed { error, .. }) if error.code == code => {
                        return error;
                    }
                    Some(_) => {}
                    None => panic!("mesh event channel closed"),
                }
            }
        })
        .await
        .expect("handshake failure event timeout")
    }

    #[tokio::test]
    async fn handshake_rejections_report_codes_and_versions() {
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
        store
            .lock()
            .expect("peer store")
            .upsert(
                PeerRecord::new_with_cert(
                    remote_peer,
                    "remote",
                    remote_identity.tls().cert_der().to_vec(),
                )
                .expect("peer record")
                .with_network("net")
                .expect("peer network"),
            )
            .expect("store peer");
        let (events_tx, mut events_rx) = mpsc::channel(32);
        let _handle = start(
            local_identity.clone(),
            "local".to_owned(),
            "net".to_owned(),
            store,
            listen,
            0,
            None,
            events_tx,
        )
        .await
        .expect("mesh start");

        let hello = |version: u16, app_version: &str, network: &str| MeshMessage::Hello {
            version,
            peer_id: hex(&remote_peer.0),
            name: "remote".to_owned(),
            network_id: network.to_owned(),
            udp_port: 0,
            session_port: 0,
            app_version: Some(app_version.to_owned()),
            min_mesh_version: Some(MESH_VERSION),
        };

        for (version, app_version) in [(MESH_VERSION + 1, "0.5.0"), (MESH_VERSION - 1, "0.3.79")] {
            let frame =
                serde_json::to_string(&hello(version, app_version, "net")).expect("hello json");
            let rejection = tls_rejection(
                listen,
                &remote_identity,
                local_identity.tls().cert_der(),
                &frame,
            )
            .await;
            assert!(matches!(
                rejection,
                MeshMessage::Reject {
                    code: PeerErrorCode::VersionMismatch,
                    ..
                }
            ));
            let error =
                next_handshake_failure(&mut events_rx, PeerErrorCode::VersionMismatch).await;
            assert_eq!(error.peer_id.as_deref(), Some(hex(&remote_peer.0).as_str()));
            assert_eq!(error.peer_version.as_deref(), Some(app_version));
            assert_eq!(error.local_version, crate::APP_VERSION);
        }

        let frame =
            serde_json::to_string(&hello(MESH_VERSION, "0.4.0", "other")).expect("hello json");
        let rejection = tls_rejection(
            listen,
            &remote_identity,
            local_identity.tls().cert_der(),
            &frame,
        )
        .await;
        assert!(matches!(
            rejection,
            MeshMessage::Reject {
                code: PeerErrorCode::NetworkMismatch,
                ..
            }
        ));
        let error = next_handshake_failure(&mut events_rx, PeerErrorCode::NetworkMismatch).await;
        assert_eq!(error.peer_version.as_deref(), Some("0.4.0"));

        let rejection = tls_rejection(
            listen,
            &remote_identity,
            local_identity.tls().cert_der(),
            r#"{"cmd":"future_unknown_frame"}"#,
        )
        .await;
        assert!(matches!(
            rejection,
            MeshMessage::Reject {
                code: PeerErrorCode::UnknownFrame,
                ..
            }
        ));
        let error = next_handshake_failure(&mut events_rx, PeerErrorCode::UnknownFrame).await;
        assert!(error.peer_version.is_none());
    }

    #[tokio::test]
    async fn unknown_frame_after_handshake_is_rejected() {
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
        store
            .lock()
            .expect("peer store")
            .upsert(
                PeerRecord::new_with_cert(
                    remote_peer,
                    "remote",
                    remote_identity.tls().cert_der().to_vec(),
                )
                .expect("peer record")
                .with_network("net")
                .expect("peer network"),
            )
            .expect("store peer");
        let (events_tx, mut events_rx) = mpsc::channel(16);
        let _handle = start(
            local_identity.clone(),
            "local".to_owned(),
            "net".to_owned(),
            store,
            listen,
            0,
            None,
            events_tx,
        )
        .await
        .expect("mesh start");

        let tcp = TcpStream::connect(listen).await.expect("tcp connect");
        let config = client_config(remote_identity.tls(), &[local_identity.peer_id()])
            .expect("client config");
        let tls = tokio::time::timeout(Duration::from_secs(2), connect(tcp, Arc::new(config)))
            .await
            .expect("tls timeout")
            .expect("tls handshake");
        let (read, mut write) = tokio::io::split(tls);
        let mut reader = BufReader::new(read);
        let _ = tokio::time::timeout(Duration::from_secs(2), read_line(&mut reader))
            .await
            .expect("server hello timeout")
            .expect("server hello read")
            .expect("server hello line");
        let hello = serde_json::to_string(&MeshMessage::Hello {
            version: MESH_VERSION,
            peer_id: hex(&remote_peer.0),
            name: "remote".to_owned(),
            network_id: "net".to_owned(),
            udp_port: 0,
            session_port: 0,
            app_version: Some("0.4.0".to_owned()),
            min_mesh_version: Some(MESH_VERSION),
        })
        .expect("hello json");
        write
            .write_all(format!("{hello}\n").as_bytes())
            .await
            .expect("write hello");
        write.flush().await.expect("flush hello");
        write
            .write_all(b"{\"cmd\":\"future_unknown_frame\"}\n")
            .await
            .expect("write unknown frame");
        write.flush().await.expect("flush unknown frame");

        let rejection = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let line = read_line(&mut reader)
                    .await
                    .expect("rejection read")
                    .expect("rejection line");
                let message: MeshMessage =
                    serde_json::from_str(line.trim()).expect("rejection json");
                if matches!(message, MeshMessage::Reject { .. }) {
                    break message;
                }
            }
        })
        .await
        .expect("rejection timeout");
        assert!(matches!(
            rejection,
            MeshMessage::Reject {
                code: PeerErrorCode::UnknownFrame,
                ..
            }
        ));
        let error = next_handshake_failure(&mut events_rx, PeerErrorCode::UnknownFrame).await;
        assert_eq!(error.peer_version.as_deref(), Some("0.4.0"));
    }

    #[tokio::test]
    async fn pinned_certificate_mismatch_is_reported() {
        let local_dir = tempfile::tempdir().expect("local tempdir");
        let remote_dir = tempfile::tempdir().expect("remote tempdir");
        let server_dir = tempfile::tempdir().expect("server tempdir");
        let local_identity =
            Arc::new(Identity::load_or_create(local_dir.path()).expect("local identity"));
        let remote_identity = Identity::load_or_create(remote_dir.path()).expect("remote identity");
        let server_identity = Identity::load_or_create(server_dir.path()).expect("server identity");
        let local_peer = local_identity.peer_id();
        let remote_peer = remote_identity.peer_id();
        let remote_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("remote listener");
        let remote_addr = remote_listener.local_addr().expect("remote address");
        let store = Arc::new(Mutex::new(
            PeerStore::load(local_dir.path().join("peers.toml")).expect("peer store"),
        ));
        store
            .lock()
            .expect("peer store")
            .upsert(
                PeerRecord::new_with_cert(
                    remote_peer,
                    "remote",
                    remote_identity.tls().cert_der().to_vec(),
                )
                .expect("peer record")
                .with_address(remote_addr.to_string())
                .expect("peer address")
                .with_network("net")
                .expect("peer network"),
            )
            .expect("store peer");

        let server_config =
            server_config(server_identity.tls(), &[local_peer]).expect("server config");
        let server = tokio::spawn(async move {
            let (tcp, _) = remote_listener.accept().await.expect("remote accept");
            let _ =
                tokio::time::timeout(Duration::from_secs(2), accept(tcp, Arc::new(server_config)))
                    .await;
        });

        let listen = free_loopback_addr();
        let (events_tx, mut events_rx) = mpsc::channel(16);
        let _handle = start(
            local_identity,
            "local".to_owned(),
            "net".to_owned(),
            store,
            listen,
            0,
            None,
            events_tx,
        )
        .await
        .expect("mesh start");
        let error =
            next_handshake_failure(&mut events_rx, PeerErrorCode::CertificateMismatch).await;
        assert_eq!(error.peer_id.as_deref(), Some(hex(&remote_peer.0).as_str()));
        assert!(error.peer_version.is_none());
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    }

    #[tokio::test]
    async fn unpinned_inbound_certificate_is_reported() {
        let local_dir = tempfile::tempdir().expect("local tempdir");
        let client_dir = tempfile::tempdir().expect("client tempdir");
        let local_identity =
            Arc::new(Identity::load_or_create(local_dir.path()).expect("local identity"));
        let client_identity = Identity::load_or_create(client_dir.path()).expect("client identity");
        let listen = free_loopback_addr();
        let store = Arc::new(Mutex::new(
            PeerStore::load(local_dir.path().join("peers.toml")).expect("peer store"),
        ));
        let (events_tx, mut events_rx) = mpsc::channel(16);
        let _handle = start(
            local_identity.clone(),
            "local".to_owned(),
            "net".to_owned(),
            store,
            listen,
            0,
            None,
            events_tx,
        )
        .await
        .expect("mesh start");

        let tcp = TcpStream::connect(listen).await.expect("tcp connect");
        let config = client_config(client_identity.tls(), &[local_identity.peer_id()])
            .expect("client config");
        let _ = tokio::time::timeout(Duration::from_secs(2), connect(tcp, Arc::new(config)))
            .await
            .expect("tls handshake timeout");
        let error = next_handshake_failure(&mut events_rx, PeerErrorCode::TlsHandshake).await;
        assert!(error.peer_id.is_none());
    }

    #[tokio::test]
    async fn wrong_network_is_reported_by_both_sides() {
        let local_dir = tempfile::tempdir().expect("local tempdir");
        let remote_dir = tempfile::tempdir().expect("remote tempdir");
        let local_identity =
            Arc::new(Identity::load_or_create(local_dir.path()).expect("local identity"));
        let remote_identity =
            Arc::new(Identity::load_or_create(remote_dir.path()).expect("remote identity"));
        let local_peer = local_identity.peer_id();
        let remote_peer = remote_identity.peer_id();
        let local_listen = free_loopback_addr();
        let remote_listen = free_loopback_addr();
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
                    remote_identity.tls().cert_der().to_vec(),
                )
                .expect("remote record")
                .with_address(remote_listen.to_string())
                .expect("remote address")
                .with_network("net-a")
                .expect("remote network"),
            )
            .expect("store remote");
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
                    local_identity.tls().cert_der().to_vec(),
                )
                .expect("local record")
                .with_address(local_listen.to_string())
                .expect("local address")
                .with_network("net-b")
                .expect("local network"),
            )
            .expect("store local");

        let (local_tx, mut local_rx) = mpsc::channel(32);
        let (remote_tx, mut remote_rx) = mpsc::channel(32);
        let _local = start(
            local_identity,
            "local".to_owned(),
            "net-a".to_owned(),
            local_store,
            local_listen,
            0,
            None,
            local_tx,
        )
        .await
        .expect("local mesh start");
        let _remote = start(
            remote_identity,
            "remote".to_owned(),
            "net-b".to_owned(),
            remote_store,
            remote_listen,
            0,
            None,
            remote_tx,
        )
        .await
        .expect("remote mesh start");

        let local_error = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(MeshEvent::HandshakeFailed { error, .. }) = local_rx.recv().await
                    && error.code == PeerErrorCode::NetworkMismatch
                {
                    break error;
                }
            }
        })
        .await
        .expect("local network mismatch event");
        let remote_error = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(MeshEvent::HandshakeFailed { error, .. }) = remote_rx.recv().await
                    && error.code == PeerErrorCode::NetworkMismatch
                {
                    break error;
                }
            }
        })
        .await
        .expect("remote network mismatch event");
        assert_eq!(
            local_error.peer_id.as_deref(),
            Some(hex(&remote_peer.0).as_str())
        );
        assert_eq!(
            remote_error.peer_id.as_deref(),
            Some(hex(&local_peer.0).as_str())
        );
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
        let rotation_for_server = Arc::new(Mutex::new(0u64));
        let backoff_for_server = Arc::new(Mutex::new(HandshakeBackoff::default()));
        let clipboard_for_server = Arc::new(AtomicU64::new(0u64));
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
                rotation_for_server,
                backoff_for_server,
                clipboard_for_server,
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
            app_version: None,
            min_mesh_version: None,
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
            .await
            .expect("queue presence");
        drop(control);
        let _ = stop.send(StopRequest {
            graceful: true,
            done: None,
        });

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
        let result = tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("graceful stop did not finish promptly");
        assert!(result.is_ok(), "mesh server task panicked");
    }

    struct FailingWriteStream {
        inner: tokio::io::DuplexStream,
        fail_writes: Arc<std::sync::atomic::AtomicBool>,
    }

    impl tokio::io::AsyncRead for FailingWriteStream {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl tokio::io::AsyncWrite for FailingWriteStream {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
                return std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "injected mesh write failure",
                )));
            }
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    struct DuplexSession {
        sessions: Sessions,
        client_read: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
        client_write: tokio::io::WriteHalf<tokio::io::DuplexStream>,
        server_task: tokio::task::JoinHandle<Result<StreamOutcome, MeshError>>,
        events_rx: mpsc::Receiver<MeshEvent>,
        fail_writes: Arc<std::sync::atomic::AtomicBool>,
        backoff: Arc<Mutex<HandshakeBackoff>>,
    }

    async fn start_duplex_session(local: PeerId, peer: PeerId) -> DuplexSession {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (client_read, client_write) = tokio::io::split(client);
        let mut client_read = BufReader::new(client_read);
        let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
        let (events_tx, events_rx) = mpsc::channel(32);
        let next_id = Arc::new(AtomicU64::new(1));
        let local_name = Arc::new(Mutex::new("local".to_owned()));
        let live_network = Arc::new(Mutex::new("net".to_owned()));
        let sessions_for_server = sessions.clone();
        let fail_writes = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_stream = FailingWriteStream {
            inner: server,
            fail_writes: fail_writes.clone(),
        };
        let rotation_for_server = Arc::new(Mutex::new(0u64));
        let backoff_for_server = Arc::new(Mutex::new(HandshakeBackoff::default()));
        let clipboard_for_server = Arc::new(AtomicU64::new(0u64));
        let backoff = backoff_for_server.clone();
        let server_task = tokio::spawn(async move {
            handle_stream(
                server_stream,
                local,
                &local_name,
                "net",
                &live_network,
                Some(peer),
                false,
                "127.0.0.1:0".parse().expect("address"),
                0,
                0,
                None,
                sessions_for_server,
                events_tx,
                next_id,
                rotation_for_server,
                backoff_for_server,
                clipboard_for_server,
            )
            .await
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), read_line(&mut client_read))
            .await
            .expect("hello timeout")
            .expect("hello read")
            .expect("hello line");
        DuplexSession {
            sessions,
            client_read,
            client_write,
            server_task,
            events_rx,
            fail_writes,
            backoff,
        }
    }

    async fn complete_duplex_hello(session: &mut DuplexSession, peer: PeerId) {
        let hello = MeshMessage::Hello {
            version: MESH_VERSION,
            peer_id: hex(&peer.0),
            name: "peer".to_owned(),
            network_id: "net".to_owned(),
            udp_port: 0,
            session_port: 0,
            app_version: None,
            min_mesh_version: None,
        };
        session
            .client_write
            .write_all(
                format!("{}\n", serde_json::to_string(&hello).expect("hello json")).as_bytes(),
            )
            .await
            .expect("write hello");
        session.client_write.flush().await.expect("flush hello");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if session
                    .sessions
                    .lock()
                    .expect("sessions")
                    .contains_key(&peer)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("session install timeout");
    }

    #[tokio::test]
    async fn hello_timeout_closes_stalled_peer_without_installing_session() {
        let local = PeerId([0x31; 16]);
        let peer = PeerId([0x32; 16]);
        let mut session = start_duplex_session(local, peer).await;
        // Never write the client Hello. The server must give up at 5s.
        let outcome = tokio::time::timeout(Duration::from_secs(7), &mut session.server_task)
            .await
            .expect("hello timeout did not close stalled stream")
            .expect("server join")
            .expect("server result");
        assert_eq!(outcome, StreamOutcome::Closed);
        assert!(session.sessions.lock().expect("sessions").is_empty());
        // The in-flight slot is released so a valid reconnect can succeed.
        let mut retry = start_duplex_session(local, peer).await;
        complete_duplex_hello(&mut retry, peer).await;
        assert!(retry.sessions.lock().expect("sessions").contains_key(&peer));
    }

    #[tokio::test]
    async fn write_failure_cancels_the_read_loop_immediately() {
        let local = PeerId([0x41; 16]);
        let peer = PeerId([0x42; 16]);
        let mut session = start_duplex_session(local, peer).await;
        complete_duplex_hello(&mut session, peer).await;
        session
            .fail_writes
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let control = session
            .sessions
            .lock()
            .expect("sessions")
            .get(&peer)
            .expect("session")
            .control
            .clone();
        control
            .send(MeshMessage::NetworkMemberPresence {
                network: "net".to_owned(),
                epoch: 1,
                peer: hex(&local.0),
                away: true,
            })
            .await
            .expect("queue control");
        // Keep the client's write half open so the read loop is still waiting
        // for a frame; only the server writer fails.
        let started = Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(1), &mut session.server_task)
            .await
            .expect("write failure did not cancel read loop promptly");
        assert!(result.is_ok(), "server task panicked");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "read loop waited for the 6s timeout"
        );
        assert!(
            session
                .sessions
                .lock()
                .expect("sessions")
                .get(&peer)
                .is_none()
        );
        let mut disconnected = false;
        while let Ok(event) = session.events_rx.try_recv() {
            if matches!(event, MeshEvent::Disconnected { .. }) {
                disconnected = true;
            }
        }
        assert!(disconnected);
    }

    #[tokio::test]
    async fn bulk_clipboard_backlog_does_not_starve_control_or_input() {
        let local = PeerId([0x51; 16]);
        let peer = PeerId([0x52; 16]);
        let mut session = start_duplex_session(local, peer).await;
        complete_duplex_hello(&mut session, peer).await;
        let (control, bulk) = {
            let guard = session.sessions.lock().expect("sessions");
            let s = guard.get(&peer).expect("session");
            (s.control.clone(), s.bulk.clone())
        };
        for index in 0..32u8 {
            let mut id = [0u8; 16];
            id[0] = index;
            bulk.try_send((
                0,
                MeshMessage::Clipboard {
                    message: limina_proto::ClipboardMessage::Chunk(limina_proto::ClipboardChunk {
                        transfer_id: id,
                        offset: 0,
                        data: vec![index; 4096],
                    }),
                },
            ))
            .expect("queue bulk");
        }
        let source = hex(&peer.0);
        let input = MeshMessage::Input {
            source: source.clone(),
            epoch: 5,
            seq: u64::from(u32::MAX) + 3,
            events: vec![
                limina_proto::InputEvent {
                    kind: 1,
                    code: 30,
                    value: 0,
                },
                limina_proto::InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                },
            ],
        };
        control.send(input).await.expect("queue key up");
        control
            .send(MeshMessage::LeaseRelease {
                target: source,
                source: hex(&local.0),
                epoch: 5,
            })
            .await
            .expect("queue release");
        let mut clipboard_before_control = 0usize;
        let mut saw_input = false;
        let mut saw_release = false;
        let mut clipboard_count = 0usize;
        let start = Instant::now();
        while clipboard_count < 32 {
            let line = tokio::time::timeout(Duration::from_secs(3), async {
                match read_line(&mut session.client_read).await {
                    Ok(Some(line)) => line,
                    Ok(None) => panic!("mesh line closed"),
                    Err(err) => panic!("read line: {err}"),
                }
            })
            .await
            .expect("mesh write timeout");
            let message: MeshMessage = serde_json::from_str(line.trim()).expect("message json");
            match message {
                MeshMessage::Clipboard { .. } => {
                    clipboard_count += 1;
                    if !saw_input {
                        clipboard_before_control += 1;
                    }
                }
                MeshMessage::Input { seq, .. } => {
                    assert_eq!(seq, u64::from(u32::MAX) + 3);
                    assert!(!saw_input);
                    saw_input = true;
                }
                MeshMessage::LeaseRelease { .. } => {
                    assert!(saw_input, "LeaseRelease overtook key-up Input");
                    saw_release = true;
                }
                _ => {}
            }
        }
        assert!(saw_input && saw_release);
        assert!(
            clipboard_before_control <= 1,
            "bulk clipboard must write at most one chunk per round before control: {clipboard_before_control}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "bulk scheduling took too long"
        );
    }

    #[test]
    fn tls_io_handshake_error_is_transient_not_certificate_mismatch() {
        let io = limina_tls::TlsError::Io(std::io::Error::other("peer reset"));
        assert_eq!(tls_failure_code(&io), PeerErrorCode::TlsHandshake);
        assert!(!handshake_failure_is_non_transient(tls_failure_code(&io)));
        let cert = limina_tls::TlsError::InvalidCertificate;
        assert_eq!(tls_failure_code(&cert), PeerErrorCode::CertificateMismatch);
        assert!(handshake_failure_is_non_transient(tls_failure_code(&cert)));
    }

    #[test]
    fn clipboard_epoch_purges_stale_frames() {
        let epoch = AtomicU64::new(0);
        assert!(clipboard_epoch_matches(Some(0), &epoch));
        assert!(clipboard_epoch_matches(None, &epoch));
        epoch.fetch_add(1, Ordering::SeqCst);
        assert!(!clipboard_epoch_matches(Some(0), &epoch));
        assert!(clipboard_epoch_matches(Some(1), &epoch));
    }

    #[tokio::test]
    async fn next_bulk_message_skips_frames_from_a_closed_clipboard_epoch() {
        let (tx, mut rx) = mpsc::channel::<(u64, MeshMessage)>(4);
        let epoch = AtomicU64::new(0);
        tx.send((
            0,
            MeshMessage::Clipboard {
                message: limina_proto::ClipboardMessage::Complete {
                    transfer_id: [1; 16],
                },
            },
        ))
        .await
        .expect("queue stale");
        epoch.fetch_add(1, Ordering::SeqCst);
        tx.send((
            1,
            MeshMessage::Clipboard {
                message: limina_proto::ClipboardMessage::Complete {
                    transfer_id: [2; 16],
                },
            },
        ))
        .await
        .expect("queue fresh");
        let message = next_bulk_message(&mut rx, &epoch)
            .await
            .expect("fresh bulk message");
        assert!(matches!(
            message,
            MeshMessage::Clipboard {
                message: limina_proto::ClipboardMessage::Complete { transfer_id }
            } if transfer_id == [2; 16]
        ));
    }

    #[tokio::test]
    async fn authenticated_inbound_session_resets_peer_handshake_backoff() {
        let local = PeerId([0x61; 16]);
        let peer = PeerId([0x62; 16]);
        let mut session = start_duplex_session(local, peer).await;
        let now = Instant::now();
        session
            .backoff
            .lock()
            .expect("backoff")
            .record_failure(peer, now);
        assert!(
            !session
                .backoff
                .lock()
                .expect("backoff")
                .retry_allowed(peer, now)
        );
        complete_duplex_hello(&mut session, peer).await;
        let deadline = Instant::now() + Duration::from_secs(1);
        while !session
            .backoff
            .lock()
            .expect("backoff")
            .retry_allowed(peer, Instant::now())
            && Instant::now() < deadline
        {
            tokio::task::yield_now().await;
        }
        assert!(
            session
                .backoff
                .lock()
                .expect("backoff")
                .retry_allowed(peer, Instant::now()),
            "inbound authenticated session must clear stale retry backoff"
        );
        assert_eq!(
            session
                .backoff
                .lock()
                .expect("backoff")
                .record_failure(peer, Instant::now()),
            Duration::from_secs(2),
            "failure ladder must restart after inbound success"
        );
    }

    fn control_message(epoch: u64) -> MeshMessage {
        MeshMessage::NetworkMemberPresence {
            network: "net".to_owned(),
            epoch,
            peer: hex(&[0x77; 16]),
            away: false,
        }
    }

    fn test_session(
        id: u64,
        control_capacity: usize,
    ) -> (
        Session,
        mpsc::Receiver<MeshMessage>,
        oneshot::Receiver<StopRequest>,
    ) {
        let (writer, _writer_rx) = mpsc::channel(1);
        let (control, control_rx) = mpsc::channel(control_capacity);
        let (bulk, _bulk_rx) = mpsc::channel(1);
        let (stop, stop_rx) = oneshot::channel();
        (
            Session {
                id,
                outgoing: true,
                writer,
                control,
                bulk,
                udp_addr: None,
                udp_send_cipher: None,
                udp_recv_cipher: None,
                udp_replay: udp::ReplayWindow::default(),
                stop,
            },
            control_rx,
            stop_rx,
        )
    }

    struct CommandLoopFixture {
        commands: mpsc::Sender<Command>,
        events: mpsc::Receiver<MeshEvent>,
        dial_notify: Arc<Notify>,
        task: tokio::task::JoinHandle<()>,
    }

    async fn start_command_loop(sessions: Sessions) -> CommandLoopFixture {
        let (commands, command_rx) = mpsc::channel(16);
        let (events_tx, events) = mpsc::channel(16);
        let network = Arc::new(Mutex::new("net".to_owned()));
        let network_generation = Arc::new(AtomicU64::new(0));
        let clipboard_epoch = Arc::new(AtomicU64::new(0));
        let handshake_backoff = Arc::new(Mutex::new(HandshakeBackoff::default()));
        let dial_notify = Arc::new(Notify::new());
        let task = tokio::spawn(run_command_loop(
            command_rx,
            sessions.clone(),
            events_tx,
            network,
            network_generation,
            clipboard_epoch,
            handshake_backoff,
            None,
            dial_notify.clone(),
            PeerId([0x01; 16]),
        ));
        CommandLoopFixture {
            commands,
            events,
            dial_notify,
            task,
        }
    }

    #[tokio::test]
    async fn full_control_lane_disconnects_only_stalled_peer_and_reconnects_it() {
        let stalled = PeerId([0x21; 16]);
        let healthy = PeerId([0x22; 16]);
        let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
        let (stalled_session, mut stalled_rx, mut stalled_stop) = test_session(1, 1);
        let stalled_control = stalled_session.control.clone();
        let (healthy_session, mut healthy_rx, _healthy_stop) = test_session(1, 1);
        {
            let mut guard = sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.insert(stalled, stalled_session);
            guard.insert(healthy, healthy_session);
        }
        stalled_control
            .try_send(control_message(9))
            .expect("fill stalled peer control lane");
        let mut fixture = start_command_loop(sessions.clone()).await;
        let healthy_message = control_message(2);
        fixture
            .commands
            .send(Command::Send(stalled, control_message(1), None))
            .await
            .expect("queue stalled send");
        fixture
            .commands
            .send(Command::Send(healthy, healthy_message.clone(), None))
            .await
            .expect("queue healthy send");

        let delivered = tokio::time::timeout(Duration::from_secs(1), healthy_rx.recv())
            .await
            .expect("healthy peer delivery blocked behind stalled peer")
            .expect("healthy control lane closed");
        assert_eq!(delivered, healthy_message);
        let disconnected = tokio::time::timeout(Duration::from_secs(1), fixture.events.recv())
            .await
            .expect("disconnect event timeout")
            .expect("mesh event lane closed");
        assert!(matches!(
            disconnected,
            MeshEvent::Disconnected { peer, generation, .. }
                if peer == stalled && generation == 1
        ));
        tokio::time::timeout(Duration::from_secs(1), fixture.dial_notify.notified())
            .await
            .expect("stalled peer disconnect did not wake dialer");
        let request = tokio::time::timeout(Duration::from_secs(1), &mut stalled_stop)
            .await
            .expect("stalled peer stop request timeout")
            .expect("stalled peer stop sender dropped");
        assert!(!request.graceful);
        assert!(request.done.is_none());
        assert!(matches!(stalled_rx.try_recv(), Ok(message) if message == control_message(9)));
        {
            let guard = sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(!guard.contains_key(&stalled));
            assert!(guard.contains_key(&healthy));
        }

        // Reconnecting only the stalled peer installs a fresh session that can
        // immediately use the healthy command loop again.
        let (replacement, mut replacement_rx, _replacement_stop) = test_session(2, 1);
        sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(stalled, replacement);
        let replacement_message = control_message(3);
        fixture
            .commands
            .send(Command::Send(stalled, replacement_message.clone(), None))
            .await
            .expect("queue replacement send");
        let delivered = tokio::time::timeout(Duration::from_secs(1), replacement_rx.recv())
            .await
            .expect("replacement peer delivery timeout")
            .expect("replacement control lane closed");
        assert_eq!(delivered, replacement_message);
        assert!(
            sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&healthy)
        );
        fixture.task.abort();
        let _ = fixture.task.await;
    }

    #[tokio::test]
    async fn broadcast_skips_full_control_peer_without_blocking_healthy_peers() {
        let stalled = PeerId([0x31; 16]);
        let healthy = PeerId([0x32; 16]);
        let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
        let (stalled_session, _stalled_rx, mut stalled_stop) = test_session(1, 1);
        let stalled_control = stalled_session.control.clone();
        let (healthy_session, mut healthy_rx, _healthy_stop) = test_session(1, 1);
        {
            let mut guard = sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.insert(stalled, stalled_session);
            guard.insert(healthy, healthy_session);
        }
        stalled_control
            .try_send(control_message(9))
            .expect("fill stalled peer control lane");
        let mut fixture = start_command_loop(sessions.clone()).await;
        let broadcast = control_message(4);
        fixture
            .commands
            .send(Command::Broadcast(broadcast.clone(), None))
            .await
            .expect("queue broadcast");
        let delivered = tokio::time::timeout(Duration::from_secs(1), healthy_rx.recv())
            .await
            .expect("broadcast blocked behind stalled peer")
            .expect("healthy control lane closed");
        assert_eq!(delivered, broadcast);
        let disconnected = tokio::time::timeout(Duration::from_secs(1), fixture.events.recv())
            .await
            .expect("broadcast disconnect event timeout")
            .expect("mesh event lane closed");
        assert!(matches!(
            disconnected,
            MeshEvent::Disconnected { peer, .. } if peer == stalled
        ));
        let request = tokio::time::timeout(Duration::from_secs(1), &mut stalled_stop)
            .await
            .expect("stalled peer stop request timeout")
            .expect("stalled peer stop sender dropped");
        assert!(!request.graceful);
        {
            let guard = sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(!guard.contains_key(&stalled));
            assert!(guard.contains_key(&healthy));
        }
        fixture.task.abort();
        let _ = fixture.task.await;
    }

    #[tokio::test]
    async fn pointer_fallback_full_control_lane_isolates_stalled_peer() {
        let local = PeerId([0x41; 16]);
        let stalled = PeerId([0x42; 16]);
        let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
        let (stalled_session, _stalled_rx, mut stalled_stop) = test_session(1, 1);
        let stalled_control = stalled_session.control.clone();
        sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(stalled, stalled_session);
        stalled_control
            .try_send(control_message(9))
            .expect("fill stalled peer control lane");
        let (_commands_tx, mut command_rx) = mpsc::channel(1);
        let mut pending_commands = VecDeque::new();
        let mut fallback_v4 = None;
        let mut fallback_v6 = None;
        let dial_notify = Notify::new();
        let (events_tx, mut events_rx) = mpsc::channel(4);
        let network = Arc::new(Mutex::new("net".to_owned()));
        let mut udp_buffer = [0u8; udp::MAX_DATAGRAM];
        handle_pointer_command(
            stalled,
            InputBatch {
                epoch: 1,
                seq: 1,
                events: vec![limina_proto::InputEvent {
                    kind: 2,
                    code: 0,
                    value: 1,
                }],
            },
            &mut command_rx,
            &mut pending_commands,
            &sessions,
            None,
            &mut fallback_v4,
            &mut fallback_v6,
            local,
            &dial_notify,
            &events_tx,
            &network,
            &mut udp_buffer,
        )
        .await;
        let request = tokio::time::timeout(Duration::from_secs(1), &mut stalled_stop)
            .await
            .expect("pointer fallback stop request timeout")
            .expect("pointer fallback stop sender dropped");
        assert!(!request.graceful);
        assert!(
            !sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&stalled)
        );
        let disconnected = tokio::time::timeout(Duration::from_secs(1), events_rx.recv())
            .await
            .expect("pointer fallback disconnect event timeout")
            .expect("mesh event lane closed");
        assert!(matches!(
            disconnected,
            MeshEvent::Disconnected { peer, generation, .. }
                if peer == stalled && generation == 1
        ));
        tokio::time::timeout(Duration::from_secs(1), dial_notify.notified())
            .await
            .expect("pointer fallback did not wake dialer");
    }

    #[test]
    fn session_rtt_loss_hint_recovers_after_bounded_window() {
        let start = Instant::now();
        let mut rtt = SessionRtt::default();
        let _late = rtt.begin_ping(start);
        assert!(rtt.loss_hint_at(start + Duration::from_millis(1_200)) > 0.0);
        for index in 0..32 {
            let sent = start + Duration::from_millis(1_300 + index * 2_000);
            let seq = rtt.begin_ping(sent);
            rtt.sample(seq, sent + Duration::from_millis(10))
                .expect("pong");
        }
        assert_eq!(
            rtt.loss_hint_at(start + Duration::from_secs(80)),
            0.0,
            "one late heartbeat must age out after the bounded window"
        );
    }

    #[test]
    fn session_rtt_marks_short_late_pings_as_loss() {
        let start = Instant::now();
        let mut rtt = SessionRtt::default();
        let first = rtt.begin_ping(start);
        rtt.sample(first, start + Duration::from_millis(10))
            .expect("pong");
        let late = rtt.begin_ping(start + Duration::from_millis(100));
        assert_eq!(rtt.loss_hint_at(start + Duration::from_millis(500)), 0.0);
        assert!(rtt.loss_hint_at(start + Duration::from_millis(1_200)) > 0.0);
        rtt.sample(late, start + Duration::from_millis(1_200))
            .expect("late pong still updates RTT");
        assert!(rtt.loss_hint_at(start + Duration::from_millis(1_300)) > 0.0);
    }

    #[test]
    fn session_rtt_samples_pongs_and_clamps_read_timeout() {
        let mut rtt = SessionRtt::default();
        assert_eq!(rtt.read_timeout(), Duration::from_secs(6));
        let start = Instant::now();
        let seq = rtt.begin_ping(start);
        let (srtt, rttvar) = rtt
            .sample(seq, start + Duration::from_millis(40))
            .expect("matching pong");
        assert!((srtt - 40.0).abs() < 0.001);
        assert!((rttvar - 20.0).abs() < 0.001);
        assert_eq!(rtt.read_timeout(), Duration::from_secs(3));
        assert!(rtt.sample(seq, start).is_none(), "duplicate pong ignored");
        assert_eq!(rtt.loss_hint(), 0.0);
        let mut lossy = SessionRtt::default();
        for index in 0..9 {
            lossy.begin_ping(start + Duration::from_secs(index));
        }
        assert!(
            lossy.loss_hint() > 0.0,
            "expired pending pings must feed the loss hint"
        );

        for index in 0..10 {
            let sent = start + Duration::from_secs(index);
            let seq = rtt.begin_ping(sent);
            let latency = if index % 2 == 0 { 400 } else { 100 };
            rtt.sample(seq, sent + Duration::from_millis(latency))
                .expect("pong");
        }
        let timeout = rtt.read_timeout();
        assert!(timeout >= Duration::from_secs(3));
        assert!(timeout <= Duration::from_secs(12));
        let mut extreme = SessionRtt::default();
        let sent = Instant::now();
        let seq = extreme.begin_ping(sent);
        extreme.sample(seq, sent + Duration::from_secs(60));
        assert_eq!(extreme.read_timeout(), Duration::from_secs(12));
    }
}

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

//! Symmetric QUIC session manager: listener, dialer, L1 handshake, lane tasks,
//! Lane 0 datagrams, dynamic trust refresh, and node-facing events.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use limina_config::{Identity, PeerDialTarget, PeerStore};
use limina_proto::wire as lw;
use limina_proto::{InputBatch, InputEvent, LastPeerError, PeerErrorCode, PeerId};
use limina_tls::TrustedPeerTable;
use tokio::sync::{Notify, Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::handle::{Command, DeferredCommands, MeshHandle};
use crate::lwp;
use crate::protocol::{MeshError, MeshEvent, MeshMessage};
use crate::transport::{
    AUX_HEADER_LIMIT, CLOSE_DUPLICATE_REPLACED, CLOSE_NETWORK_MISMATCH, CLOSE_NORMAL,
    CLOSE_POLICY_DENIED, CLOSE_PROTOCOL_VIOLATION, CLOSE_QUOTA_OR_SPACE,
    CLOSE_UNTRUSTED_OR_REMOVED, CLOSE_USER_CANCELLED, CLOSE_VERSION_MISMATCH, FrameReadState,
    LANE4_SAMPLE_INTERVAL, Lane4RateLimiter, LaneHeaderError, LaneReader, LaneStream, LaneWriter,
    LinkStats, PeerSession, PeerTransport, StreamKind, read_lane_header,
};

const CONTROL_QUEUE: usize = 256;
const INPUT_QUEUE: usize = 256;
const COMMAND_QUEUE: usize = 1024;
const MAX_LANE3_STREAMS_PER_PEER: usize = 8;
const MAX_LANE4_STREAMS_PER_PEER: usize = 2;
const MAX_GLOBAL_BULK_STREAMS: usize = 4;
const POINTER_QUEUE: usize = 256;
const MAX_INBOUND_HANDSHAKES: usize = 16;
const MAX_PENDING_BULK_OPENS: usize = 16;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const REJECT_FLUSH_DELAY: Duration = Duration::from_millis(15);
const STATS_INTERVAL: Duration = Duration::from_secs(1);
/// Poll interval for refreshing trust and dialing peers.
const DIAL_TICK: Duration = Duration::from_millis(250);
/// Happy-Eyeballs delay between starting additional candidates for one peer.
const HAPPY_EYEBALLS_STAGGER: Duration = Duration::from_millis(250);
/// Maximum simultaneous candidate connection attempts for one peer.
const MAX_CONCURRENT_DIAL_ATTEMPTS: usize = 2;
/// Upper bound for one candidate hostname resolution attempt.
const DIAL_DNS_TIMEOUT: Duration = Duration::from_secs(3);
/// Non-preferred (higher-id) side delays its dial so the deterministic
/// lower-id outgoing connection usually wins without a replace race.
const NON_PREFERRED_DIAL_DELAY: Duration = Duration::from_millis(300);
/// Give QUIC a short window to transmit queued stream bytes after a graceful
/// drain before sending CONNECTION_CLOSE.
const DRAIN_FLUSH_DELAY: Duration = Duration::from_millis(50);

type Sessions = Arc<Mutex<HashMap<PeerId, SessionEntry>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopMode {
    Run,
    Drain,
    Abort,
}

#[derive(Debug, Clone, Copy)]
struct StopCommand {
    mode: StopMode,
    code: u32,
    reason: &'static str,
}

impl StopCommand {
    const RUN: Self = Self {
        mode: StopMode::Run,
        code: CLOSE_NORMAL,
        reason: "running",
    };

    const fn drain(code: u32, reason: &'static str) -> Self {
        Self {
            mode: StopMode::Drain,
            code,
            reason,
        }
    }

    const fn abort(code: u32, reason: &'static str) -> Self {
        Self {
            mode: StopMode::Abort,
            code,
            reason,
        }
    }
}

#[derive(Clone)]
struct SessionEntry {
    id: u64,
    outgoing: bool,
    connection: PeerSession,
    reliable: mpsc::Sender<MeshMessage>,
    control: mpsc::Sender<MeshMessage>,
    tail: Arc<Mutex<SenderTail>>,
    pointer_seq: Arc<AtomicU64>,
    stop: watch::Sender<StopCommand>,
    capabilities: lw::CapabilitySet,
    lane3_limit: Arc<Semaphore>,
    lane4_limit: Arc<Semaphore>,
    lane4_rate_limiter: Arc<Lane4RateLimiter>,
}

impl SessionEntry {
    fn stop(&self, command: StopCommand) {
        let _ = self.stop.send(command);
    }
}

#[derive(Default)]
struct SenderTail {
    epoch: Option<u64>,
    entries: lw::UnackedDiscreteTail,
}

impl SenderTail {
    fn push_key(&mut self, epoch: u64, seq: u64, events: &[InputEvent]) -> bool {
        if self.epoch != Some(epoch) {
            self.epoch = Some(epoch);
            self.entries.clear();
        }
        self.entries.push_if_eligible(seq, events)
    }

    fn clear(&mut self) {
        self.epoch = None;
        self.entries.clear();
    }

    fn clear_if_epoch(&mut self, epoch: u64) {
        if self.epoch == Some(epoch) {
            self.clear();
        }
    }

    fn acknowledge(&mut self, epoch: u64, seq: u64) {
        if self.epoch == Some(epoch) {
            let _ = self.entries.acknowledge(seq);
        }
    }

    fn entries_for(&self, epoch: u64) -> &[lw::DiscreteTailEntry] {
        if self.epoch == Some(epoch) {
            self.entries.entries()
        } else {
            &[]
        }
    }

    fn contains(&self, epoch: u64, seq: u64) -> bool {
        self.epoch == Some(epoch)
            && self
                .entries
                .entries()
                .iter()
                .any(|entry| entry.discrete_seq == seq)
    }
}

struct SessionChannels {
    reliable_tx: mpsc::Sender<MeshMessage>,
    reliable_rx: mpsc::Receiver<MeshMessage>,
    control_tx: mpsc::Sender<MeshMessage>,
    control_rx: mpsc::Receiver<MeshMessage>,
    tail: Arc<Mutex<SenderTail>>,
    pointer_seq: Arc<AtomicU64>,
    stop_tx: watch::Sender<StopCommand>,
    stop_rx: watch::Receiver<StopCommand>,
}

impl SessionChannels {
    fn new() -> Self {
        let (reliable_tx, reliable_rx) = mpsc::channel(INPUT_QUEUE);
        let (control_tx, control_rx) = mpsc::channel(CONTROL_QUEUE);
        let (stop_tx, stop_rx) = watch::channel(StopCommand::RUN);
        Self {
            reliable_tx,
            reliable_rx,
            control_tx,
            control_rx,
            tail: Arc::new(Mutex::new(SenderTail::default())),
            pointer_seq: Arc::new(AtomicU64::new(0)),
            stop_tx,
            stop_rx,
        }
    }
}

struct Shared {
    local: PeerId,
    local_name: Arc<Mutex<String>>,
    network: Arc<Mutex<String>>,
    store: Arc<Mutex<PeerStore>>,
    trust: TrustedPeerTable,
    sessions: Sessions,
    events: mpsc::Sender<MeshEvent>,
    next_id: Arc<AtomicU64>,
    handshake_backoff: Arc<Mutex<HandshakeBackoff>>,
    dial_notify: Arc<Notify>,
    local_session_port: u16,
    transport: Arc<PeerTransport>,
    lane4_global_limit: Arc<Semaphore>,
    inbound_handshakes: Arc<Semaphore>,
    bulk_open_limit: Arc<Semaphore>,
}

struct HandshakeOutcome {
    control: LaneStream,
    input: LaneStream,
    initial_control_frame: Option<Vec<u8>>,
    initial_control_bytes: Vec<u8>,
    peer_name: String,
    session_port: u16,
    capabilities: lw::CapabilitySet,
    peer_version: Option<String>,
    network: String,
    remote_addr: SocketAddr,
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
        let index = usize::try_from((*failures).saturating_sub(1)).unwrap_or(usize::MAX);
        let delay = HANDSHAKE_BACKOFF_STEPS
            .get(index)
            .copied()
            .unwrap_or(HANDSHAKE_BACKOFF_MAX);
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

const INITIAL_ERROR_BACKOFF: Duration = Duration::from_millis(50);
const MAX_ERROR_BACKOFF: Duration = Duration::from_millis(500);
const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(1);
const HANDSHAKE_BACKOFF_STEPS: [Duration; 5] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
    Duration::from_secs(30),
];
const HANDSHAKE_BACKOFF_MAX: Duration = Duration::from_secs(30);

fn next_error_backoff(current: Duration) -> Duration {
    (current * 2).min(MAX_ERROR_BACKOFF)
}

fn close_code_for_error_code(code: PeerErrorCode) -> u32 {
    match code {
        PeerErrorCode::VersionMismatch => CLOSE_VERSION_MISMATCH,
        PeerErrorCode::NetworkMismatch => CLOSE_NETWORK_MISMATCH,
        PeerErrorCode::CertificateMismatch | PeerErrorCode::Unauthenticated => {
            CLOSE_UNTRUSTED_OR_REMOVED
        }
        PeerErrorCode::UnknownFrame | PeerErrorCode::TlsHandshake | PeerErrorCode::Protocol => {
            CLOSE_PROTOCOL_VIOLATION
        }
    }
}

fn transport_failure_code(error: &MeshError) -> PeerErrorCode {
    let text = error.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("certificate") || lower.contains("crypto") || lower.contains("unknown ca") {
        PeerErrorCode::CertificateMismatch
    } else {
        PeerErrorCode::TlsHandshake
    }
}

fn last_peer_error(
    code: PeerErrorCode,
    peer: Option<PeerId>,
    peer_version: Option<String>,
) -> LastPeerError {
    LastPeerError {
        code,
        peer_id: peer.map(lwp::peer_hex),
        peer_version,
        local_version: crate::APP_VERSION.to_owned(),
        timestamp_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            }),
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

fn trusted_peers_for(store: &Arc<Mutex<PeerStore>>, network: &Arc<Mutex<String>>) -> Vec<PeerId> {
    let active = network
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let store = store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    store
        .iter_network(&active)
        .map(|record| record.peer_id)
        .collect()
}

fn refresh_trust(
    store: &Arc<Mutex<PeerStore>>,
    network: &Arc<Mutex<String>>,
    trust: &TrustedPeerTable,
) {
    let peers = trusted_peers_for(store, network);
    let mut table = trust
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *table = peers;
}

fn is_trusted(trust: &TrustedPeerTable, peer: PeerId) -> bool {
    trust
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&peer)
}

fn select_session(
    local: PeerId,
    peer: PeerId,
    outgoing: bool,
    existing_outgoing: Option<bool>,
) -> bool {
    let prefer_outgoing = local.0 < peer.0;
    match existing_outgoing {
        None => true,
        Some(existing) if existing == outgoing => true,
        Some(existing) => outgoing == prefer_outgoing && existing != prefer_outgoing,
    }
}

enum InstallError {
    Network,
    Superseded,
    Untrusted,
}

struct InstalledSession {
    id: u64,
    lane3_limit: Arc<Semaphore>,
    lane4_limit: Arc<Semaphore>,
    lane4_rate_limiter: Arc<Lane4RateLimiter>,
}

async fn install_session(
    shared: &Shared,
    peer: PeerId,
    session: &PeerSession,
    outcome: &HandshakeOutcome,
    outgoing: bool,
    channels: &SessionChannels,
) -> Result<InstalledSession, InstallError> {
    let live_ok = shared
        .network
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_str()
        == outcome.network.as_str();
    if !live_ok {
        return Err(InstallError::Network);
    }
    let id = shared.next_id.fetch_add(1, Ordering::SeqCst);
    let lane3_limit = Arc::new(Semaphore::new(MAX_LANE3_STREAMS_PER_PEER));
    let lane4_limit = Arc::new(Semaphore::new(MAX_LANE4_STREAMS_PER_PEER));
    let lane4_rate_limiter = Arc::new(Lane4RateLimiter::new(session.clone()));
    let previous = {
        let mut guard = shared
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !is_trusted(&shared.trust, peer) {
            return Err(InstallError::Untrusted);
        }
        let existing_outgoing = guard.get(&peer).map(|entry| entry.outgoing);
        if !select_session(shared.local, peer, outgoing, existing_outgoing) {
            return Err(InstallError::Superseded);
        }
        let previous = guard.remove(&peer);
        guard.insert(
            peer,
            SessionEntry {
                id,
                outgoing,
                connection: session.clone(),
                reliable: channels.reliable_tx.clone(),
                control: channels.control_tx.clone(),
                tail: channels.tail.clone(),
                pointer_seq: channels.pointer_seq.clone(),
                stop: channels.stop_tx.clone(),
                capabilities: outcome.capabilities,
                lane3_limit: lane3_limit.clone(),
                lane4_limit: lane4_limit.clone(),
                lane4_rate_limiter: lane4_rate_limiter.clone(),
            },
        );
        previous
    };
    shared
        .handshake_backoff
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .reset_peer(peer);
    if let Some(previous) = previous {
        previous.stop(StopCommand::abort(
            CLOSE_DUPLICATE_REPLACED,
            "replaced by deterministic winner",
        ));
    }
    let live_ok = shared
        .network
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_str()
        == outcome.network.as_str();
    if !live_ok {
        let removed = {
            let mut guard = shared
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.get(&peer).is_some_and(|entry| entry.id == id) {
                guard.remove(&peer)
            } else {
                None
            }
        };
        if let Some(entry) = removed {
            entry.stop(StopCommand::abort(
                CLOSE_NETWORK_MISMATCH,
                "network switched during handshake",
            ));
        }
        return Err(InstallError::Network);
    }
    let _ = shared
        .events
        .send(MeshEvent::Connected {
            peer,
            name: outcome.peer_name.clone(),
            network: outcome.network.clone(),
            address: outcome.remote_addr,
            session_port: outcome.session_port,
            incoming: !outgoing,
            app_version: outcome.peer_version.clone(),
            generation: id,
        })
        .await;
    Ok(InstalledSession {
        id,
        lane3_limit,
        lane4_limit,
        lane4_rate_limiter,
    })
}

fn build_session_hello(shared: &Shared, network: &str) -> lw::SessionHello {
    let name = shared
        .local_name
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    lwp::session_hello(&name, network, shared.local_session_port)
}

fn session_reject_frame(code: PeerErrorCode, detail: &str) -> Result<Vec<u8>, String> {
    let reject = lw::SessionReject {
        code,
        message: detail.to_owned(),
        app_version: Some(crate::APP_VERSION.to_owned()),
        local_major: lw::PROTOCOL_MAJOR,
        local_minor: lw::PROTOCOL_MINOR,
    };
    lwp::encode_wire_message(&lw::WireMessage::SessionReject(reject))
}

async fn reject_handshake(
    session: &PeerSession,
    control: &mut LaneStream,
    peer: PeerId,
    network: &str,
    events: &mpsc::Sender<MeshEvent>,
    action: (PeerErrorCode, &str, Option<String>),
) -> PeerErrorCode {
    let (code, detail, peer_version) = action;
    if let Ok(frame) = session_reject_frame(code, detail) {
        let _ = control.write_raw_frame(&frame).await;
        let _ = control.finish();
        tokio::time::sleep(REJECT_FLUSH_DELAY).await;
    }
    session.close(close_code_for_error_code(code), detail);
    emit_handshake_failure(events, Some(peer), network, code, peer_version).await;
    code
}

fn map_negotiation_error(error: lw::NegotiationError) -> PeerErrorCode {
    match error {
        lw::NegotiationError::VersionMismatch | lw::NegotiationError::InvalidMinorRange => {
            PeerErrorCode::VersionMismatch
        }
        lw::NegotiationError::MissingInputCapability => PeerErrorCode::Protocol,
    }
}

fn decode_handshake_frame(raw: &[u8]) -> Result<lw::WireMessage, lw::WireReject> {
    lw::decode_handshake_frame(raw).map(|decoded| decoded.message)
}

async fn read_control_frame_or_reject_datagram(
    session: &PeerSession,
    control: &mut LaneStream,
) -> Result<Option<Vec<u8>>, ()> {
    let mut frame_state = FrameReadState::default();
    tokio::select! {
        biased;
        frame = control.read_raw_frame_incremental(&mut frame_state) => frame.map_err(|_| ()),
        _ = session.accept_lane_raw() => Err(()),
        _ = session.recv_datagram() => Err(()),
    }
}

enum HandshakeWait {
    Lane(Result<LaneStream, MeshError>),
    Frame(Result<Option<Vec<u8>>, MeshError>),
    Datagram,
}

async fn buffer_or_reject_early_control_frame(
    session: &PeerSession,
    shared: &Arc<Shared>,
    peer: &PeerId,
    network: &str,
    capabilities: u64,
    raw: &[u8],
    initial_control_frame: &mut Option<Vec<u8>>,
) -> Result<(), PeerErrorCode> {
    match decode_handshake_frame(raw) {
        Ok(lw::WireMessage::SessionReject(reject)) => {
            let code = reject.code;
            emit_handshake_failure(
                &shared.events,
                Some(*peer),
                network,
                code,
                reject.app_version,
            )
            .await;
            session.close(close_code_for_error_code(code), reject.message.as_str());
            Err(code)
        }
        Ok(lw::WireMessage::SessionHello(_)) => Err(PeerErrorCode::Protocol),
        _ => {
            if lw::decode_frame(
                lw::StreamKind::Control,
                capabilities,
                lw::GateState::ActiveNetworkOnly,
                raw,
            )
            .is_ok()
            {
                tracing::debug!(
                    peer = %lwp::peer_hex(*peer),
                    "buffering early Lane 2 control frame during handshake"
                );
                *initial_control_frame = Some(raw.to_vec());
                Ok(())
            } else {
                Err(PeerErrorCode::Protocol)
            }
        }
    }
}

async fn perform_handshake(
    session: PeerSession,
    shared: &Arc<Shared>,
) -> Result<HandshakeOutcome, PeerErrorCode> {
    let peer = session.peer_id();
    let network = shared
        .network
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let local_hello = build_session_hello(shared, &network);
    let hello_frame = lwp::encode_wire_message(&lw::WireMessage::SessionHello(local_hello.clone()))
        .map_err(|err| {
            tracing::error!(%err, "failed to encode local SessionHello");
            PeerErrorCode::Protocol
        })?;
    if session.is_initiator() {
        client_handshake(
            &session,
            shared,
            &peer,
            &network,
            &local_hello,
            &hello_frame,
        )
        .await
    } else {
        server_handshake(
            &session,
            shared,
            &peer,
            &network,
            &local_hello,
            &hello_frame,
        )
        .await
    }
}

async fn client_handshake(
    session: &PeerSession,
    shared: &Arc<Shared>,
    peer: &PeerId,
    network: &str,
    local_hello: &lw::SessionHello,
    hello_frame: &[u8],
) -> Result<HandshakeOutcome, PeerErrorCode> {
    let mut control = match session.open_lane(StreamKind::Control, &[]).await {
        Ok(lane) => lane,
        Err(err) => {
            tracing::warn!(%err, "failed to open Lane 2");
            session.close(CLOSE_PROTOCOL_VIOLATION, "lane 2 open failed");
            emit_handshake_failure(
                &shared.events,
                Some(*peer),
                network,
                PeerErrorCode::Protocol,
                None,
            )
            .await;
            return Err(PeerErrorCode::Protocol);
        }
    };
    if let Err(err) = control.write_raw_frame(hello_frame).await {
        tracing::warn!(%err, "failed to write SessionHello");
        session.close(CLOSE_PROTOCOL_VIOLATION, "hello write failed");
        emit_handshake_failure(
            &shared.events,
            Some(*peer),
            network,
            PeerErrorCode::TlsHandshake,
            None,
        )
        .await;
        return Err(PeerErrorCode::TlsHandshake);
    }
    let raw = match read_control_frame_or_reject_datagram(session, &mut control).await {
        Ok(Some(frame)) => frame,
        Ok(None) | Err(()) => {
            session.close(CLOSE_PROTOCOL_VIOLATION, "pre-auth handshake violation");
            emit_handshake_failure(
                &shared.events,
                Some(*peer),
                network,
                PeerErrorCode::Protocol,
                None,
            )
            .await;
            return Err(PeerErrorCode::Protocol);
        }
    };
    let message = match decode_handshake_frame(&raw) {
        Ok(message) => message,
        Err(err) => {
            tracing::warn!(%err, "invalid handshake frame from server");
            if err == lw::WireReject::InvalidMessage("unsupported protocol major") {
                return Err(reject_handshake(
                    session,
                    &mut control,
                    *peer,
                    network,
                    &shared.events,
                    (
                        PeerErrorCode::VersionMismatch,
                        "unsupported protocol major",
                        None,
                    ),
                )
                .await);
            }
            session.close(CLOSE_PROTOCOL_VIOLATION, "invalid handshake frame");
            emit_handshake_failure(
                &shared.events,
                Some(*peer),
                network,
                PeerErrorCode::Protocol,
                None,
            )
            .await;
            return Err(PeerErrorCode::Protocol);
        }
    };
    if let lw::WireMessage::SessionReject(reject) = message {
        let code = reject.code;
        emit_handshake_failure(
            &shared.events,
            Some(*peer),
            network,
            code,
            reject.app_version,
        )
        .await;
        session.close(close_code_for_error_code(code), reject.message.as_str());
        return Err(code);
    }
    let lw::WireMessage::SessionHello(remote_hello) = message else {
        session.close(CLOSE_PROTOCOL_VIOLATION, "expected SessionHello");
        emit_handshake_failure(
            &shared.events,
            Some(*peer),
            network,
            PeerErrorCode::Protocol,
            None,
        )
        .await;
        return Err(PeerErrorCode::Protocol);
    };
    if let Err(err) = remote_hello.validate_structure() {
        tracing::warn!(%err, "server SessionHello invalid");
        return Err(reject_handshake(
            session,
            &mut control,
            *peer,
            network,
            &shared.events,
            (
                PeerErrorCode::Protocol,
                "server SessionHello invalid",
                Some(remote_hello.app_version.clone()),
            ),
        )
        .await);
    }
    if remote_hello.network_id != network {
        return Err(reject_handshake(
            session,
            &mut control,
            *peer,
            network,
            &shared.events,
            (
                PeerErrorCode::NetworkMismatch,
                "mesh network id mismatch",
                Some(remote_hello.app_version.clone()),
            ),
        )
        .await);
    }
    let negotiated = match local_hello.negotiate(&remote_hello) {
        Ok(negotiated) => negotiated,
        Err(err) => {
            return Err(reject_handshake(
                session,
                &mut control,
                *peer,
                network,
                &shared.events,
                (
                    map_negotiation_error(err),
                    "session negotiation failed",
                    Some(remote_hello.app_version.clone()),
                ),
            )
            .await);
        }
    };
    let input = match session.open_lane(StreamKind::Input, &[]).await {
        Ok(lane) => lane,
        Err(err) => {
            tracing::warn!(%err, "failed to open Lane 1");
            session.close(CLOSE_PROTOCOL_VIOLATION, "lane 1 open failed");
            emit_handshake_failure(
                &shared.events,
                Some(*peer),
                network,
                PeerErrorCode::Protocol,
                None,
            )
            .await;
            return Err(PeerErrorCode::Protocol);
        }
    };
    Ok(HandshakeOutcome {
        control,
        input,
        initial_control_frame: None,
        initial_control_bytes: Vec::new(),
        peer_name: remote_hello.device_name,
        session_port: remote_hello.session_port,
        capabilities: negotiated.capabilities,
        peer_version: Some(remote_hello.app_version),
        network: network.to_owned(),
        remote_addr: session.current_remote_addr(),
    })
}

async fn server_handshake(
    session: &PeerSession,
    shared: &Arc<Shared>,
    peer: &PeerId,
    network: &str,
    local_hello: &lw::SessionHello,
    hello_frame: &[u8],
) -> Result<HandshakeOutcome, PeerErrorCode> {
    let raw_first = tokio::select! {
        biased;
        lane = session.accept_lane_raw() => lane.map_err(|_| ()),
        _ = session.recv_datagram() => Err(()),
    };
    let first = match raw_first {
        Ok(stream) => PeerSession::accept_lane_from_stream(stream)
            .await
            .map_err(|_| ()),
        Err(()) => Err(()),
    };
    let mut control = match first {
        Ok(accepted) if accepted.kind == StreamKind::Control && accepted.meta.is_empty() => {
            accepted.stream
        }
        Ok(_) | Err(()) => {
            session.close(CLOSE_PROTOCOL_VIOLATION, "pre-auth lane violation");
            emit_handshake_failure(
                &shared.events,
                Some(*peer),
                network,
                PeerErrorCode::Protocol,
                None,
            )
            .await;
            return Err(PeerErrorCode::Protocol);
        }
    };
    let raw = match read_control_frame_or_reject_datagram(session, &mut control).await {
        Ok(Some(frame)) => frame,
        Ok(None) | Err(()) => {
            session.close(CLOSE_PROTOCOL_VIOLATION, "pre-auth handshake violation");
            emit_handshake_failure(
                &shared.events,
                Some(*peer),
                network,
                PeerErrorCode::Protocol,
                None,
            )
            .await;
            return Err(PeerErrorCode::Protocol);
        }
    };
    let message = match decode_handshake_frame(&raw) {
        Ok(message) => message,
        Err(err) => {
            tracing::warn!(%err, "invalid client handshake frame");
            if err == lw::WireReject::InvalidMessage("unsupported protocol major") {
                return Err(reject_handshake(
                    session,
                    &mut control,
                    *peer,
                    network,
                    &shared.events,
                    (
                        PeerErrorCode::VersionMismatch,
                        "unsupported protocol major",
                        None,
                    ),
                )
                .await);
            }
            session.close(CLOSE_PROTOCOL_VIOLATION, "invalid handshake frame");
            emit_handshake_failure(
                &shared.events,
                Some(*peer),
                network,
                PeerErrorCode::Protocol,
                None,
            )
            .await;
            return Err(PeerErrorCode::Protocol);
        }
    };
    let lw::WireMessage::SessionHello(remote_hello) = message else {
        session.close(CLOSE_PROTOCOL_VIOLATION, "expected SessionHello");
        emit_handshake_failure(
            &shared.events,
            Some(*peer),
            network,
            PeerErrorCode::Protocol,
            None,
        )
        .await;
        return Err(PeerErrorCode::Protocol);
    };
    if let Err(err) = remote_hello.validate_structure() {
        tracing::warn!(%err, "client SessionHello invalid");
        return Err(reject_handshake(
            session,
            &mut control,
            *peer,
            network,
            &shared.events,
            (
                PeerErrorCode::Protocol,
                "client SessionHello invalid",
                Some(remote_hello.app_version.clone()),
            ),
        )
        .await);
    }
    if remote_hello.network_id != network {
        return Err(reject_handshake(
            session,
            &mut control,
            *peer,
            network,
            &shared.events,
            (
                PeerErrorCode::NetworkMismatch,
                "mesh network id mismatch",
                Some(remote_hello.app_version.clone()),
            ),
        )
        .await);
    }
    let negotiated = match local_hello.negotiate(&remote_hello) {
        Ok(negotiated) => negotiated,
        Err(err) => {
            return Err(reject_handshake(
                session,
                &mut control,
                *peer,
                network,
                &shared.events,
                (
                    map_negotiation_error(err),
                    "session negotiation failed",
                    Some(remote_hello.app_version.clone()),
                ),
            )
            .await);
        }
    };
    if let Err(err) = control.write_raw_frame(hello_frame).await {
        tracing::warn!(%err, "failed to write server SessionHello");
        session.close(CLOSE_PROTOCOL_VIOLATION, "hello write failed");
        emit_handshake_failure(
            &shared.events,
            Some(*peer),
            network,
            PeerErrorCode::TlsHandshake,
            None,
        )
        .await;
        return Err(PeerErrorCode::TlsHandshake);
    }
    let capabilities = negotiated.capabilities.bits();
    let mut initial_control_frame: Option<Vec<u8>> = None;
    let mut frame_state = FrameReadState::default();
    let input_result = loop {
        let selected = if initial_control_frame.is_none() {
            tokio::select! {
                biased;
                lane = session.accept_lane_raw() => HandshakeWait::Lane(lane),
                frame = control.read_raw_frame_incremental(&mut frame_state) => {
                    HandshakeWait::Frame(frame)
                }
                _ = session.recv_datagram() => HandshakeWait::Datagram,
            }
        } else {
            tokio::select! {
                biased;
                lane = session.accept_lane_raw() => HandshakeWait::Lane(lane),
                _ = session.recv_datagram() => HandshakeWait::Datagram,
            }
        };
        match selected {
            HandshakeWait::Lane(Ok(stream)) => {
                let accepted = match PeerSession::accept_lane_from_stream(stream).await {
                    Ok(accepted)
                        if accepted.kind == StreamKind::Input && accepted.meta.is_empty() =>
                    {
                        accepted
                    }
                    _ => break Err(PeerErrorCode::Protocol),
                };
                break Ok((accepted.stream, frame_state.into_buffer()));
            }
            HandshakeWait::Frame(Ok(Some(raw))) => {
                if let Err(code) = buffer_or_reject_early_control_frame(
                    session,
                    shared,
                    peer,
                    network,
                    capabilities,
                    &raw,
                    &mut initial_control_frame,
                )
                .await
                {
                    break Err(code);
                }
            }
            HandshakeWait::Frame(Ok(None)) | HandshakeWait::Frame(Err(_)) => {
                break Err(PeerErrorCode::Protocol);
            }
            HandshakeWait::Lane(Err(_)) | HandshakeWait::Datagram => {
                break Err(PeerErrorCode::Protocol);
            }
        }
    };
    let (input, initial_control_bytes) = match input_result {
        Ok(stream) => stream,
        Err(code) => {
            if code == PeerErrorCode::Protocol {
                session.close(CLOSE_PROTOCOL_VIOLATION, "expected Lane 1 after handshake");
                emit_handshake_failure(&shared.events, Some(*peer), network, code, None).await;
            }
            return Err(code);
        }
    };
    Ok(HandshakeOutcome {
        control,
        input,
        initial_control_frame,
        initial_control_bytes,
        peer_name: remote_hello.device_name,
        session_port: remote_hello.session_port,
        capabilities: negotiated.capabilities,
        peer_version: Some(remote_hello.app_version),
        network: network.to_owned(),
        remote_addr: session.current_remote_addr(),
    })
}

async fn handle_connection(
    shared: Arc<Shared>,
    connection: quinn::Connection,
    remote_addr: SocketAddr,
    outgoing: bool,
    expected: Option<PeerId>,
    handshake_permit: Option<tokio::sync::OwnedSemaphorePermit>,
) -> Option<PeerErrorCode> {
    let network_snapshot = shared
        .network
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let peer = match crate::transport::peer_id_from_connection(&connection) {
        Ok(peer) => peer,
        Err(err) => {
            tracing::warn!(%err, "mesh peer certificate invalid");
            connection.close(
                quinn::VarInt::from_u32(CLOSE_UNTRUSTED_OR_REMOVED),
                b"invalid certificate",
            );
            emit_handshake_failure(
                &shared.events,
                None,
                &network_snapshot,
                PeerErrorCode::CertificateMismatch,
                None,
            )
            .await;
            return Some(PeerErrorCode::CertificateMismatch);
        }
    };
    if let Some(target) = expected
        && target != peer
    {
        tracing::warn!(
            expected = %lwp::peer_hex(target),
            actual = %lwp::peer_hex(peer),
            "mesh peer identity mismatch"
        );
        connection.close(
            quinn::VarInt::from_u32(CLOSE_UNTRUSTED_OR_REMOVED),
            b"unexpected peer identity",
        );
        emit_handshake_failure(
            &shared.events,
            Some(peer),
            &network_snapshot,
            PeerErrorCode::CertificateMismatch,
            None,
        )
        .await;
        return Some(PeerErrorCode::CertificateMismatch);
    }
    if !is_trusted(&shared.trust, peer) {
        tracing::warn!(peer = %lwp::peer_hex(peer), "mesh connection from untrusted peer");
        connection.close(
            quinn::VarInt::from_u32(CLOSE_UNTRUSTED_OR_REMOVED),
            b"untrusted peer",
        );
        emit_handshake_failure(
            &shared.events,
            Some(peer),
            &network_snapshot,
            PeerErrorCode::Unauthenticated,
            None,
        )
        .await;
        return Some(PeerErrorCode::Unauthenticated);
    }
    if !outgoing {
        shared
            .handshake_backoff
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reset_peer(peer);
    }
    let session = PeerSession::new(connection, peer, remote_addr, outgoing);
    let outcome = match tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        perform_handshake(session.clone(), &shared),
    )
    .await
    {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(code)) => {
            if code == PeerErrorCode::TlsHandshake {
                tracing::debug!(peer = %lwp::peer_hex(peer), ?code, "mesh L1 handshake failed");
            } else {
                tracing::warn!(peer = %lwp::peer_hex(peer), ?code, "mesh L1 handshake failed");
            }
            return Some(code);
        }
        Err(_) => {
            tracing::debug!(peer = %lwp::peer_hex(peer), "mesh L1 handshake timed out");
            session.close(CLOSE_PROTOCOL_VIOLATION, "handshake timeout");
            emit_handshake_failure(
                &shared.events,
                Some(peer),
                &network_snapshot,
                PeerErrorCode::TlsHandshake,
                None,
            )
            .await;
            return Some(PeerErrorCode::TlsHandshake);
        }
    };
    if !is_trusted(&shared.trust, peer) {
        session.close(CLOSE_UNTRUSTED_OR_REMOVED, "peer removed during handshake");
        emit_handshake_failure(
            &shared.events,
            Some(peer),
            &outcome.network,
            PeerErrorCode::Unauthenticated,
            outcome.peer_version,
        )
        .await;
        return Some(PeerErrorCode::Unauthenticated);
    }
    let channels = SessionChannels::new();
    let installed =
        match install_session(&shared, peer, &session, &outcome, outgoing, &channels).await {
            Ok(installed) => installed,
            Err(InstallError::Network) => {
                session.close(CLOSE_NETWORK_MISMATCH, "network changed");
                return Some(PeerErrorCode::NetworkMismatch);
            }
            Err(InstallError::Superseded) => {
                session.close(CLOSE_DUPLICATE_REPLACED, "duplicate connection");
                return None;
            }
            Err(InstallError::Untrusted) => {
                session.close(CLOSE_UNTRUSTED_OR_REMOVED, "peer no longer trusted");
                emit_handshake_failure(
                    &shared.events,
                    Some(peer),
                    &outcome.network,
                    PeerErrorCode::Unauthenticated,
                    outcome.peer_version,
                )
                .await;
                return Some(PeerErrorCode::Unauthenticated);
            }
        };
    drop(handshake_permit);
    run_connection_tasks(shared, session, outcome, channels, installed, peer).await;
    None
}

struct ReaderCtx {
    shared: Arc<Shared>,
    peer: PeerId,
    network: Arc<str>,
    generation: u64,
    capabilities: lw::CapabilitySet,
    tail: Arc<Mutex<SenderTail>>,
}

async fn run_connection_tasks(
    shared: Arc<Shared>,
    session: PeerSession,
    outcome: HandshakeOutcome,
    channels: SessionChannels,
    installed: InstalledSession,
    peer: PeerId,
) {
    let InstalledSession {
        id,
        lane3_limit,
        lane4_limit,
        lane4_rate_limiter,
    } = installed;
    let HandshakeOutcome {
        control,
        input,
        initial_control_frame,
        initial_control_bytes,
        capabilities,
        network,
        ..
    } = outcome;
    let network_arc: Arc<str> = Arc::from(network.as_str());
    let SessionChannels {
        reliable_rx,
        control_rx,
        tail,
        pointer_seq,
        stop_rx,
        ..
    } = channels;
    let reader_ctx = Arc::new(ReaderCtx {
        shared: shared.clone(),
        peer,
        network: network_arc.clone(),
        generation: id,
        capabilities,
        tail: tail.clone(),
    });
    let (lane1_writer, lane1_reader) = input.split();
    let (lane2_writer, lane2_reader) = control.split();
    let (reliable_drained_tx, reliable_drained_rx) = oneshot::channel();
    let (control_drained_tx, control_drained_rx) = oneshot::channel();
    let reliable_task = tokio::spawn(run_reliable_writer(
        session.clone(),
        lane1_writer,
        reliable_rx,
        stop_rx.clone(),
        ReliableWriterContext {
            capabilities,
            tail,
            pointer_seq,
        },
        reliable_drained_tx,
    ));
    let control_task = tokio::spawn(run_control_writer(
        session.clone(),
        lane2_writer,
        control_rx,
        stop_rx.clone(),
        ControlWriterContext { capabilities },
        control_drained_tx,
    ));
    let lane1_task = tokio::spawn(run_lane_reader(
        StreamKind::Input,
        session.clone(),
        lane1_reader,
        reader_ctx.clone(),
        None,
        Vec::new(),
    ));
    let lane2_task = tokio::spawn(run_lane_reader(
        StreamKind::Control,
        session.clone(),
        lane2_reader,
        reader_ctx.clone(),
        initial_control_frame,
        initial_control_bytes,
    ));
    let datagram_task = tokio::spawn(run_datagram_reader(
        session.clone(),
        reader_ctx.clone(),
        stop_rx.clone(),
    ));
    let stats_task = tokio::spawn(run_stats(
        session.clone(),
        shared.clone(),
        peer,
        network_arc.clone(),
        id,
        stop_rx.clone(),
    ));
    let lane4_sampler_task = tokio::spawn(run_lane4_rate_sampler(
        Arc::clone(&lane4_rate_limiter),
        stop_rx.clone(),
    ));
    let aux_ctx = Arc::new(AuxCtx {
        shared: shared.clone(),
        session: session.clone(),
        peer,
        network: network_arc.clone(),
        generation: id,
        capabilities,
        lane3_peer_limit: lane3_limit,
        lane4_peer_limit: lane4_limit,
        lane4_rate_limiter,
    });
    let aux_task = tokio::spawn(run_aux_accept(aux_ctx, stop_rx.clone()));

    let mut stop_main = stop_rx;
    let stop_mode = tokio::select! {
        _ = session.closed() => StopMode::Abort,
        changed = stop_main.changed() => {
            if changed.is_err() {
                StopMode::Abort
            } else {
                stop_main.borrow().mode
            }
        }
    };
    let command = *stop_main.borrow();
    if stop_mode == StopMode::Drain {
        lane1_task.abort();
        lane2_task.abort();
        datagram_task.abort();
        stats_task.abort();
        lane4_sampler_task.abort();
        aux_task.abort();
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            let _ = reliable_drained_rx.await;
            let _ = control_drained_rx.await;
        })
        .await;
        tokio::time::sleep(DRAIN_FLUSH_DELAY).await;
        session.close(command.code, command.reason);
    } else {
        let (code, reason) = if command.mode == StopMode::Run {
            (CLOSE_NORMAL, "connection closed")
        } else {
            (command.code, command.reason)
        };
        session.close(code, reason);
    }
    reliable_task.abort();
    control_task.abort();
    lane1_task.abort();
    lane2_task.abort();
    datagram_task.abort();
    stats_task.abort();
    lane4_sampler_task.abort();
    aux_task.abort();
    let removed = {
        let mut guard = shared
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.get(&peer).is_some_and(|entry| entry.id == id) {
            guard.remove(&peer);
            true
        } else {
            false
        }
    };
    if removed {
        let _ = shared
            .events
            .send(MeshEvent::Disconnected {
                peer,
                network: network.to_string(),
                generation: id,
            })
            .await;
    }
}

async fn run_lane_reader(
    kind: StreamKind,
    session: PeerSession,
    mut reader: LaneReader,
    ctx: Arc<ReaderCtx>,
    mut initial_frame: Option<Vec<u8>>,
    initial_bytes: Vec<u8>,
) {
    let mut frame_state = FrameReadState::from_buffer(initial_bytes);
    let wire_lane = match kind {
        StreamKind::Input => lw::StreamKind::Input,
        StreamKind::Control => lw::StreamKind::Control,
        StreamKind::Lane3 | StreamKind::Lane4 | StreamKind::Unknown(_) => return,
    };
    loop {
        let next = match initial_frame.take() {
            Some(raw) => Ok(Some(raw)),
            None => reader.read_raw_frame_incremental(&mut frame_state).await,
        };
        match next {
            Ok(Some(raw)) => {
                if let Err(code) = process_stream_frame(wire_lane, &raw, &ctx).await {
                    if !session.is_closed() {
                        session.close(code, "protocol violation");
                    }
                    return;
                }
            }
            Ok(None) => {
                tracing::warn!(?kind, peer = %lwp::peer_hex(ctx.peer), "lane stream ended unexpectedly");
                if !session.is_closed() {
                    session.close(CLOSE_PROTOCOL_VIOLATION, "lane stream ended unexpectedly");
                }
                return;
            }
            Err(MeshError::Protocol(err)) => {
                tracing::warn!(%err, "lane frame framing/protocol violation");
                if !session.is_closed() {
                    session.close(CLOSE_PROTOCOL_VIOLATION, "lane protocol violation");
                }
                return;
            }
            Err(_) => return,
        }
    }
}

async fn emit_mesh_message(ctx: &ReaderCtx, message: MeshMessage) {
    let _ = ctx
        .shared
        .events
        .send(MeshEvent::Message {
            peer: ctx.peer,
            network: ctx.network.to_string(),
            message,
            generation: ctx.generation,
        })
        .await;
}

async fn process_stream_frame(
    lane: lw::StreamKind,
    raw: &[u8],
    ctx: &ReaderCtx,
) -> Result<(), u32> {
    let decoded = match lw::decode_frame(
        lane,
        ctx.capabilities.bits(),
        lw::GateState::ActiveNetworkOnly,
        raw,
    ) {
        Ok(decoded) => decoded,
        Err(lw::WireReject::CapabilityRequired { required, .. })
            if required == lw::CAP_DIRECT_SEND_V1 =>
        {
            tracing::debug!(
                ?lane,
                peer = %lwp::peer_hex(ctx.peer),
                "dropping direct file frame without negotiated capability"
            );
            return Ok(());
        }
        Err(lw::WireReject::CapabilityRequired { required, .. })
            if required == lw::CAP_LOCATE_CURSOR_V1 =>
        {
            tracing::debug!(
                ?lane,
                peer = %lwp::peer_hex(ctx.peer),
                "dropping locate cursor frame without negotiated capability"
            );
            return Ok(());
        }
        Err(err) => {
            tracing::warn!(?lane, %err, peer = %lwp::peer_hex(ctx.peer), "LWP frame rejected");
            return Err(CLOSE_PROTOCOL_VIOLATION);
        }
    };
    match decoded.message {
        lw::WireMessage::InputDiscrete(input) => {
            let message = lwp::wire_to_mesh(
                lw::WireMessage::InputDiscrete(input),
                ctx.peer,
                &ctx.network,
            )
            .map_err(|err| {
                tracing::warn!(%err, "Input conversion failed");
                CLOSE_PROTOCOL_VIOLATION
            })?;
            emit_mesh_message(ctx, message).await;
        }
        lw::WireMessage::InputApplied(applied) => {
            if let Ok(mut tail) = ctx.tail.lock() {
                tail.acknowledge(applied.epoch, applied.seq);
            }
            let message = lwp::wire_to_mesh(
                lw::WireMessage::InputApplied(applied),
                ctx.peer,
                &ctx.network,
            )
            .map_err(|err| {
                tracing::warn!(%err, "InputApplied conversion failed");
                CLOSE_PROTOCOL_VIOLATION
            })?;
            emit_mesh_message(ctx, message).await;
        }
        message @ (lw::WireMessage::InputRejected(_)
        | lw::WireMessage::LeaseClaim(_)
        | lw::WireMessage::LeaseAck(_)
        | lw::WireMessage::LeaseReject(_)
        | lw::WireMessage::LeaseReturn(_)
        | lw::WireMessage::LeaseRelease(_)
        | lw::WireMessage::LeaseHandoff(_)
        | lw::WireMessage::LeaseHandoffReject(_)
        | lw::WireMessage::LeasePolicy(_)
        | lw::WireMessage::LeaseHeartbeat(_)
        | lw::WireMessage::ToggleEdgeSuppress(_)
        | lw::WireMessage::SessionHello(_)
        | lw::WireMessage::SessionReject(_)
        | lw::WireMessage::NetworkSnapshot(_)
        | lw::WireMessage::Topology(_)
        | lw::WireMessage::Outputs(_)
        | lw::WireMessage::Presence(_)
        | lw::WireMessage::NetworkMemberLeft(_)
        | lw::WireMessage::NetworkClosed(_)
        | lw::WireMessage::IdentifyScreen(_)
        | lw::WireMessage::LocateCursor(_)
        | lw::WireMessage::CalibrationOpen(_)
        | lw::WireMessage::CalibrationDraft(_)
        | lw::WireMessage::CalibrationClose(_)
        | lw::WireMessage::DiagPing(_)
        | lw::WireMessage::DiagPong(_)
        | lw::WireMessage::ClipboardAnnounce(_)
        | lw::WireMessage::ClipboardRevoke(_)) => {
            let message = lwp::wire_to_mesh(message, ctx.peer, &ctx.network).map_err(|err| {
                tracing::warn!(%err, "LWP message conversion failed");
                CLOSE_PROTOCOL_VIOLATION
            })?;
            if let MeshMessage::LeaseRelease { epoch, .. }
            | MeshMessage::LeaseReturn { epoch, .. }
            | MeshMessage::LeaseHandoff { epoch, .. } = &message
                && let Ok(mut tail) = ctx.tail.lock()
            {
                tail.clear_if_epoch(*epoch);
            }
            emit_mesh_message(ctx, message).await;
        }
        lw::WireMessage::DirectFileOffer(offer) => {
            if !offer.validate_from(ctx.peer) {
                tracing::debug!(
                    peer = %lwp::peer_hex(ctx.peer),
                    "dropping direct file offer with mismatched origin"
                );
                return Ok(());
            }
            emit_mesh_message(ctx, MeshMessage::DirectFileOffer { offer }).await;
        }
        lw::WireMessage::DirectFileDecision(decision) => {
            // The mesh layer has no outstanding-offer state; the receiver must
            // bind this authenticated sender to the expected target peer via
            // `DirectFileDecision::validate_for_sender`.
            emit_mesh_message(ctx, MeshMessage::DirectFileDecision { decision }).await;
        }
    }
    Ok(())
}

async fn run_datagram_reader(
    session: PeerSession,
    ctx: Arc<ReaderCtx>,
    mut stop: watch::Receiver<StopCommand>,
) {
    loop {
        let mode = stop.borrow().mode;
        if mode != StopMode::Run {
            return;
        }
        let received = tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() {
                    return;
                }
                continue;
            }
            datagram = session.recv_datagram() => datagram,
        };
        let datagram = match received {
            Ok(datagram) => datagram,
            Err(_) => return,
        };
        if let Err(code) = process_datagram(&datagram, &ctx).await {
            session.close(code, "invalid Lane 0 datagram");
            return;
        }
    }
}

async fn process_datagram(datagram: &[u8], ctx: &ReaderCtx) -> Result<(), u32> {
    let kind = lw::datagram_kind(datagram).map_err(|_| CLOSE_PROTOCOL_VIOLATION)?;
    match kind {
        lw::DATAGRAM_KIND_POINTER => {
            let pointer =
                lw::decode_pointer_datagram(datagram).map_err(|_| CLOSE_PROTOCOL_VIOLATION)?;
            let epoch = pointer.lease_epoch;
            if ctx.capabilities.contains(lw::CAP_KEY_REDUNDANT_TAIL) && pointer.tail_count > 0 {
                let count = usize::from(pointer.tail_count);
                if let Some(entries) = pointer.tail.get(..count) {
                    let _ = ctx
                        .shared
                        .events
                        .send(MeshEvent::InputTail {
                            peer: ctx.peer,
                            network: ctx.network.to_string(),
                            epoch: pointer.lease_epoch,
                            entries: entries.to_vec(),
                            generation: ctx.generation,
                        })
                        .await;
                }
            }
            if pointer.has_motion || pointer.dx != 0 || pointer.dy != 0 {
                let events = lwp::pointer_events(pointer.dx, pointer.dy);
                let _ = ctx
                    .shared
                    .events
                    .send(MeshEvent::Pointer {
                        peer: ctx.peer,
                        network: ctx.network.clone(),
                        epoch,
                        seq: pointer.pointer_seq,
                        events,
                        generation: ctx.generation,
                    })
                    .await;
            }
            Ok(())
        }
        lw::DATAGRAM_KIND_CALIBRATION_POINTER => {
            if !ctx.capabilities.contains(lw::CAP_CALIBRATION_V1) {
                return Err(CLOSE_PROTOCOL_VIOLATION);
            }
            let calibration =
                lw::decode_calibration_pointer(datagram).map_err(|_| CLOSE_PROTOCOL_VIOLATION)?;
            let message = lwp::calibration_pointer_from_datagram(calibration, &ctx.network);
            emit_mesh_message(ctx, message).await;
            Ok(())
        }
        _ => Err(CLOSE_PROTOCOL_VIOLATION),
    }
}

async fn send_pointer_tail(
    session: &PeerSession,
    epoch: u64,
    pointer_seq: u64,
    entries: &[lw::DiscreteTailEntry],
) {
    if entries.is_empty() {
        return;
    }
    let batch = InputBatch {
        epoch,
        seq: pointer_seq,
        events: Vec::new(),
    };
    let Ok(datagram) = lwp::pointer_datagram(&batch, entries) else {
        return;
    };
    let mut encoded = [0u8; lw::POINTER_DATAGRAM_MAX_BYTES];
    match datagram.encode_into(&mut encoded) {
        Ok(len) => {
            if let Some(bytes) = encoded.get(..len)
                && let Err(err) = session.send_datagram(bytes)
            {
                tracing::debug!(%err, "redundant Lane 0 tail datagram failed");
            }
        }
        Err(err) => tracing::warn!(%err, "redundant Lane 0 tail encode failed"),
    }
}

async fn write_reliable_message(
    session: &PeerSession,
    writer: &mut LaneWriter,
    message: &MeshMessage,
    capabilities: lw::CapabilitySet,
    tail: &Arc<Mutex<SenderTail>>,
    pointer_seq: &Arc<AtomicU64>,
) -> Result<(), MeshError> {
    let clears_tail = matches!(
        message,
        MeshMessage::LeaseRelease { .. }
            | MeshMessage::LeaseReturn { .. }
            | MeshMessage::LeaseHandoff { .. }
    );
    if clears_tail {
        let mut guard = tail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.clear();
    }
    let (lane, frame) = lwp::encode_message_frame(message).map_err(MeshError::Protocol)?;
    if lane != lw::StreamKind::Input {
        return Err(MeshError::Protocol(
            "non-Lane1 message queued on reliable lane".into(),
        ));
    }
    writer.write_raw_frame(&frame).await?;
    if capabilities.contains(lw::CAP_KEY_REDUNDANT_TAIL)
        && let MeshMessage::Input {
            epoch, seq, events, ..
        } = message
    {
        let epoch_wire = *epoch;
        let entries = {
            let mut guard = tail
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !guard.push_key(epoch_wire, *seq, events) {
                return Ok(());
            }
            guard.entries_for(epoch_wire).to_vec()
        };
        if !entries.is_empty() {
            let ptr = pointer_seq.load(Ordering::SeqCst);
            send_pointer_tail(session, *epoch, ptr, &entries).await;
            let session = session.clone();
            let tail = tail.clone();
            let pointer_seq = pointer_seq.clone();
            let seq = *seq;
            let epoch = *epoch;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(6)).await;
                let entries = {
                    let guard = tail
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if guard.contains(epoch_wire, seq) {
                        guard.entries_for(epoch_wire).to_vec()
                    } else {
                        Vec::new()
                    }
                };
                if !entries.is_empty() {
                    let ptr = pointer_seq.load(Ordering::SeqCst);
                    send_pointer_tail(&session, epoch, ptr, &entries).await;
                }
            });
        }
    }
    Ok(())
}

struct ReliableWriterContext {
    capabilities: lw::CapabilitySet,
    tail: Arc<Mutex<SenderTail>>,
    pointer_seq: Arc<AtomicU64>,
}

struct ControlWriterContext {
    capabilities: lw::CapabilitySet,
}

async fn run_reliable_writer(
    session: PeerSession,
    mut writer: LaneWriter,
    mut rx: mpsc::Receiver<MeshMessage>,
    mut stop: watch::Receiver<StopCommand>,
    ctx: ReliableWriterContext,
    drained: oneshot::Sender<()>,
) {
    loop {
        let mode = stop.borrow().mode;
        if mode != StopMode::Run {
            if mode == StopMode::Drain {
                while let Ok(message) = rx.try_recv() {
                    if let Err(err) = write_reliable_message(
                        &session,
                        &mut writer,
                        &message,
                        ctx.capabilities,
                        &ctx.tail,
                        &ctx.pointer_seq,
                    )
                    .await
                    {
                        tracing::warn!(%err, "reliable lane write failed");
                        if !session.is_closed() {
                            session.close(CLOSE_PROTOCOL_VIOLATION, "Lane 1 write failed");
                        }
                        return;
                    }
                }
                let _ = drained.send(());
                let _ = session.closed().await;
            }
            return;
        }
        tokio::select! {
            biased;
            changed = stop.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            message = rx.recv() => {
                let Some(message) = message else {
                    return;
                };
                if let Err(err) =
                    write_reliable_message(
                        &session,
                        &mut writer,
                        &message,
                        ctx.capabilities,
                        &ctx.tail,
                        &ctx.pointer_seq,
                    )
                    .await
                {
                    tracing::warn!(%err, "reliable lane write failed");
                    if !session.is_closed() {
                        session.close(CLOSE_PROTOCOL_VIOLATION, "Lane 1 write failed");
                    }
                    return;
                }
            }
        }
    }
}

async fn write_control_message(
    writer: &mut LaneWriter,
    message: &MeshMessage,
    capabilities: lw::CapabilitySet,
) -> Result<(), MeshError> {
    if matches!(
        message,
        MeshMessage::CalibrationOpen { .. }
            | MeshMessage::CalibrationDraft { .. }
            | MeshMessage::CalibrationClose { .. }
    ) && !capabilities.contains(lw::CAP_CALIBRATION_V1)
    {
        tracing::debug!("dropping calibration frame for peer without CAP_CALIBRATION_V1");
        return Ok(());
    }
    if matches!(
        message,
        MeshMessage::ClipboardAnnounce { .. } | MeshMessage::ClipboardRevoke { .. }
    ) && !capabilities.contains(lw::CAP_CLIPBOARD_V2)
    {
        tracing::debug!("dropping clipboard frame for peer without CAP_CLIPBOARD_V2");
        return Ok(());
    }
    if matches!(
        message,
        MeshMessage::DirectFileOffer { .. } | MeshMessage::DirectFileDecision { .. }
    ) && !capabilities.contains(lw::CAP_DIRECT_SEND_V1)
    {
        tracing::debug!("dropping direct file frame for peer without CAP_DIRECT_SEND_V1");
        return Ok(());
    }
    if matches!(message, MeshMessage::LocateCursor)
        && !capabilities.contains(lw::CAP_LOCATE_CURSOR_V1)
    {
        tracing::debug!("dropping locate cursor frame for peer without CAP_LOCATE_CURSOR_V1");
        return Ok(());
    }
    let (lane, frame) = lwp::encode_message_frame(message).map_err(MeshError::Protocol)?;
    if lane != lw::StreamKind::Control {
        return Err(MeshError::Protocol(
            "non-Lane2 message queued on control lane".into(),
        ));
    }
    writer.write_raw_frame(&frame).await
}

async fn run_control_writer(
    session: PeerSession,
    mut writer: LaneWriter,
    mut control_rx: mpsc::Receiver<MeshMessage>,
    mut stop: watch::Receiver<StopCommand>,
    ctx: ControlWriterContext,
    drained: oneshot::Sender<()>,
) {
    loop {
        let mode = stop.borrow().mode;
        if mode != StopMode::Run {
            if mode == StopMode::Drain {
                while let Ok(message) = control_rx.try_recv() {
                    if let Err(err) =
                        write_control_message(&mut writer, &message, ctx.capabilities).await
                    {
                        tracing::warn!(%err, "control lane write failed");
                        if !session.is_closed() {
                            session.close(CLOSE_PROTOCOL_VIOLATION, "Lane 2 write failed");
                        }
                        return;
                    }
                }
                let _ = drained.send(());
                let _ = session.closed().await;
            }
            return;
        }
        tokio::select! {
            biased;
            changed = stop.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            message = control_rx.recv() => {
                let Some(message) = message else {
                    return;
                };
                if let Err(err) =
                    write_control_message(&mut writer, &message, ctx.capabilities).await
                {
                    tracing::warn!(%err, "control lane write failed");
                    if !session.is_closed() {
                        session.close(CLOSE_PROTOCOL_VIOLATION, "Lane 2 write failed");
                    }
                    return;
                }
            }
        }
    }
}

async fn run_stats(
    session: PeerSession,
    shared: Arc<Shared>,
    peer: PeerId,
    network: Arc<str>,
    generation: u64,
    mut stop: watch::Receiver<StopCommand>,
) {
    let mut interval = tokio::time::interval(STATS_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_addr = session.remote_addr();
    loop {
        let mode = stop.borrow().mode;
        if mode != StopMode::Run {
            return;
        }
        tokio::select! {
            biased;
            changed = stop.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = interval.tick() => {
                let _ = session.sample_link_stats();
                let stats: LinkStats = session.link_stats();
                let _ = shared.events.try_send(MeshEvent::Rtt {
                    peer,
                    network: network.to_string(),
                    generation,
                    srtt_ms: stats.srtt_ms,
                    rttvar_ms: stats.rttvar_ms,
                    loss_hint: stats.loss_hint,
                });
                let addr = session.current_remote_addr();
                if addr != last_addr
                    && shared
                        .events
                        .try_send(MeshEvent::AddressChanged {
                            peer,
                            network: network.to_string(),
                            address: addr,
                            generation,
                        })
                        .is_ok()
                {
                    last_addr = addr;
                }
            }
        }
    }
}

#[derive(Clone)]
struct AuxCtx {
    shared: Arc<Shared>,
    session: PeerSession,
    peer: PeerId,
    network: Arc<str>,
    generation: u64,
    capabilities: lw::CapabilitySet,
    lane3_peer_limit: Arc<Semaphore>,
    lane4_peer_limit: Arc<Semaphore>,
    lane4_rate_limiter: Arc<Lane4RateLimiter>,
}

async fn run_aux_accept(ctx: Arc<AuxCtx>, mut stop: watch::Receiver<StopCommand>) {
    let headers = Arc::new(Semaphore::new(AUX_HEADER_LIMIT));
    loop {
        let mode = stop.borrow().mode;
        if mode != StopMode::Run {
            return;
        }
        let raw = tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() {
                    return;
                }
                continue;
            }
            lane = ctx.session.accept_lane_raw() => lane,
        };
        let mut stream = match raw {
            Ok(stream) => stream,
            Err(_) => return,
        };
        let Ok(header_permit) = headers.clone().try_acquire_owned() else {
            stream.abort(CLOSE_QUOTA_OR_SPACE);
            continue;
        };
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let _header_permit = header_permit;
            let (kind, meta) = match read_lane_header(&mut stream).await {
                Ok(header) => header,
                Err(LaneHeaderError::Protocol(message)) => {
                    tracing::warn!(peer = %lwp::peer_hex(ctx.peer), %message, "invalid auxiliary lane header");
                    stream.abort(CLOSE_PROTOCOL_VIOLATION);
                    return;
                }
                Err(LaneHeaderError::Timeout) => {
                    tracing::warn!(peer = %lwp::peer_hex(ctx.peer), "auxiliary lane header timed out");
                    stream.abort(CLOSE_PROTOCOL_VIOLATION);
                    return;
                }
                Err(LaneHeaderError::Io) => return,
            };
            if let Err(err) = stream.set_priority(kind) {
                tracing::warn!(peer = %lwp::peer_hex(ctx.peer), %err, "auxiliary lane priority failed");
                stream.abort(CLOSE_PROTOCOL_VIOLATION);
                return;
            }
            match kind {
                StreamKind::Input | StreamKind::Control => {
                    tracing::warn!(
                        peer = %lwp::peer_hex(ctx.peer),
                        kind = %kind.to_byte(),
                        "duplicate lane opened"
                    );
                    stream.abort(CLOSE_PROTOCOL_VIOLATION);
                    if !ctx.session.is_closed() {
                        ctx.session
                            .close(CLOSE_PROTOCOL_VIOLATION, "duplicate lane");
                    }
                }
                StreamKind::Unknown(_) => stream.abort(CLOSE_PROTOCOL_VIOLATION),
                StreamKind::Lane3 => {
                    let header = match lw::ClipboardFetchHeader::decode_meta(&meta) {
                        Ok(header) => header,
                        Err(err) => {
                            tracing::warn!(%err, "invalid Lane 3 metadata");
                            stream.abort(CLOSE_PROTOCOL_VIOLATION);
                            return;
                        }
                    };
                    let Ok(permit) = ctx.lane3_peer_limit.clone().try_acquire_owned() else {
                        stream.abort(CLOSE_QUOTA_OR_SPACE);
                        return;
                    };
                    if !ctx.capabilities.contains(lw::CAP_CLIPBOARD_V2) {
                        let reply = lw::ClipboardFetchReply::Rejected {
                            code: lw::ClipboardRejectCode::PolicyDenied,
                            detail: "clipboard streams are not supported by this protocol version"
                                .to_owned(),
                        };
                        let Ok(bytes) = lw::encode_clipboard_reply(&reply, &header) else {
                            stream.abort(CLOSE_POLICY_DENIED);
                            return;
                        };
                        tokio::spawn(answer_policy_denied(stream, bytes, permit));
                        return;
                    }
                    let stream = crate::transport::BulkStream::from_lane(
                        stream,
                        vec![permit],
                        ctx.capabilities.bits(),
                        None,
                    );
                    let _ = ctx
                        .shared
                        .events
                        .send(MeshEvent::IncomingBulk {
                            peer: ctx.peer,
                            network: ctx.network.to_string(),
                            generation: ctx.generation,
                            lane: 3,
                            offer_id: header.offer_id,
                            meta,
                            stream,
                        })
                        .await;
                }
                StreamKind::Lane4 => {
                    let header = match lw::BulkFetchHeader::decode_meta(&meta) {
                        Ok(header) => header,
                        Err(err) => {
                            tracing::warn!(%err, "invalid Lane 4 metadata");
                            stream.abort(CLOSE_PROTOCOL_VIOLATION);
                            return;
                        }
                    };
                    let Ok(peer_permit) = ctx.lane4_peer_limit.clone().try_acquire_owned() else {
                        stream.abort(CLOSE_QUOTA_OR_SPACE);
                        return;
                    };
                    let Ok(global_permit) =
                        ctx.shared.lane4_global_limit.clone().try_acquire_owned()
                    else {
                        stream.abort(CLOSE_QUOTA_OR_SPACE);
                        return;
                    };
                    if !ctx.capabilities.contains(lw::CAP_FILES_BULK_V1) {
                        let reply = lw::BulkFetchReply::Rejected {
                            code: lw::BulkRejectCode::PolicyDenied,
                            detail: "bulk file streams are not supported by this protocol version"
                                .to_owned(),
                        };
                        let Ok(bytes) = lw::encode_bulk_reply(&reply, &header) else {
                            stream.abort(CLOSE_POLICY_DENIED);
                            return;
                        };
                        tokio::spawn(answer_policy_denied(
                            stream,
                            bytes,
                            (peer_permit, global_permit),
                        ));
                        return;
                    }
                    let stream = crate::transport::BulkStream::from_lane(
                        stream,
                        vec![peer_permit, global_permit],
                        ctx.capabilities.bits(),
                        Some(Arc::clone(&ctx.lane4_rate_limiter)),
                    );
                    let _ = ctx
                        .shared
                        .events
                        .send(MeshEvent::IncomingBulk {
                            peer: ctx.peer,
                            network: ctx.network.to_string(),
                            generation: ctx.generation,
                            lane: 4,
                            offer_id: header.offer_id,
                            meta,
                            stream,
                        })
                        .await;
                }
            }
        });
    }
}

async fn run_lane4_rate_sampler(
    limiter: Arc<Lane4RateLimiter>,
    mut stop: watch::Receiver<StopCommand>,
) {
    let mut interval = tokio::time::interval(LANE4_SAMPLE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if stop.borrow().mode != StopMode::Run {
            return;
        }
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = interval.tick() => limiter.sample_now(),
        }
    }
}

async fn answer_policy_denied<P: Send + 'static>(stream: LaneStream, bytes: Vec<u8>, _permit: P) {
    let (mut writer, mut reader) = stream.split();
    if writer.write_all(&bytes).await.is_ok() {
        let _ = writer.finish();
    }
    reader.stop(CLOSE_POLICY_DENIED);
}

async fn disconnect_peer_session(
    shared: &Shared,
    peer: PeerId,
    expected_id: Option<u64>,
    stop: StopCommand,
) -> bool {
    let stopped = {
        let mut guard = shared
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.get(&peer) {
            Some(entry) if expected_id.is_none_or(|id| entry.id == id) => guard.remove(&peer),
            _ => None,
        }
    };
    let Some(entry) = stopped else {
        return false;
    };
    let generation = entry.id;
    entry.stop(stop);
    let network = shared
        .network
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let _ = shared
        .events
        .send(MeshEvent::Disconnected {
            peer,
            network,
            generation,
        })
        .await;
    shared.dial_notify.notify_one();
    true
}

async fn disconnect_all_sessions(shared: &Shared, stop: StopCommand) {
    let dropped: Vec<(PeerId, u64)> = {
        let mut guard = shared
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .drain()
            .map(|(peer, entry)| {
                entry.stop(stop);
                (peer, entry.id)
            })
            .collect()
    };
    let network = shared
        .network
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    for (peer, generation) in dropped {
        let _ = shared
            .events
            .send(MeshEvent::Disconnected {
                peer,
                network: network.clone(),
                generation,
            })
            .await;
    }
}

async fn revoke_untrusted_sessions(shared: &Shared) {
    let stale: Vec<(PeerId, u64, watch::Sender<StopCommand>)> = {
        let mut guard = shared
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let untrusted: Vec<PeerId> = guard
            .keys()
            .copied()
            .filter(|peer| !is_trusted(&shared.trust, *peer))
            .collect();
        untrusted
            .into_iter()
            .filter_map(|peer| {
                guard
                    .remove(&peer)
                    .map(|entry| (peer, entry.id, entry.stop))
            })
            .collect()
    };
    let network = shared
        .network
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    for (peer, generation, stop) in stale {
        let _ = stop.send(StopCommand::drain(
            CLOSE_UNTRUSTED_OR_REMOVED,
            "peer removed from trusted network",
        ));
        let _ = shared
            .events
            .send(MeshEvent::Disconnected {
                peer,
                network: network.clone(),
                generation,
            })
            .await;
    }
}

async fn handle_pointer_command(
    target: PeerId,
    mut batch: InputBatch,
    pointer_rx: &mut mpsc::Receiver<(PeerId, InputBatch)>,
    pending_pointers: &mut VecDeque<(PeerId, InputBatch)>,
    shared: &Shared,
) {
    while batch.events.len() < 512 {
        match pointer_rx.try_recv() {
            Ok((next_target, next_batch))
                if next_target == target && next_batch.epoch == batch.epoch =>
            {
                batch.events.extend(next_batch.events);
                batch.seq = next_batch.seq;
            }
            Ok(other) => {
                pending_pointers.push_back(other);
                break;
            }
            Err(_) => break,
        }
    }
    let session = shared
        .sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&target)
        .map(|entry| {
            (
                entry.id,
                entry.connection.clone(),
                entry.tail.clone(),
                entry.pointer_seq.clone(),
            )
        });
    let Some((_session_id, session, tail, pointer_seq)) = session else {
        return;
    };
    pointer_seq.store(batch.seq, Ordering::SeqCst);
    let epoch_wire = batch.epoch;
    let tail_entries = {
        let guard = tail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.entries_for(epoch_wire).to_vec()
    };
    let datagram = match lwp::pointer_datagram(&batch, &tail_entries) {
        Ok(datagram) => datagram,
        Err(err) => {
            tracing::warn!(%err, "invalid pointer batch");
            return;
        }
    };
    if !datagram.has_motion && datagram.tail_count == 0 {
        return;
    }
    let mut encoded = [0u8; lw::POINTER_DATAGRAM_MAX_BYTES];
    match datagram.encode_into(&mut encoded) {
        Ok(len) => {
            if let Some(bytes) = encoded.get(..len)
                && let Err(err) = session.send_datagram(bytes)
            {
                tracing::debug!(%err, "pointer datagram send failed; dropping unreliable batch");
            }
        }
        Err(err) => tracing::warn!(%err, "pointer datagram encode failed"),
    }
}

async fn run_command_loop(
    mut command_rx: mpsc::Receiver<Command>,
    mut pointer_rx: mpsc::Receiver<(PeerId, InputBatch)>,
    shared: Arc<Shared>,
) {
    let mut pending_commands: VecDeque<Command> = VecDeque::new();
    let mut pending_pointers: VecDeque<(PeerId, InputBatch)> = VecDeque::new();
    let mut pointer_open = true;
    loop {
        if let Some((target, batch)) = pending_pointers.pop_front() {
            handle_pointer_command(
                target,
                batch,
                &mut pointer_rx,
                &mut pending_pointers,
                &shared,
            )
            .await;
            continue;
        }
        let command = if let Some(command) = pending_commands.pop_front() {
            Some(command)
        } else if pointer_open {
            tokio::select! {
                biased;
                pointer = pointer_rx.recv() => {
                    match pointer {
                        Some((target, batch)) => {
                            handle_pointer_command(
                                target,
                                batch,
                                &mut pointer_rx,
                                &mut pending_pointers,
                                &shared,
                            )
                            .await;
                        }
                        None => {
                            pointer_open = false;
                        }
                    }
                    continue;
                }
                command = command_rx.recv() => command,
            }
        } else {
            command_rx.recv().await
        };
        let Some(command) = command else {
            break;
        };
        match command {
            Command::Send(target, message) => {
                enqueue_to_peer(&shared, target, message).await;
            }
            Command::Broadcast(message) => {
                if !MeshHandle::broadcast_allowed(&message) {
                    tracing::debug!("dropping unicast-only message from broadcast");
                    continue;
                }
                let targets: Vec<PeerId> = shared
                    .sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .keys()
                    .copied()
                    .collect();
                for target in targets {
                    enqueue_to_peer(&shared, target, message.clone()).await;
                }
            }
            Command::Reload => {
                shared
                    .handshake_backoff
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                refresh_trust(&shared.store, &shared.network, &shared.trust);
                revoke_untrusted_sessions(&shared).await;
                shared.dial_notify.notify_one();
            }
            Command::SetNetwork(next) => {
                if next.trim().is_empty() {
                    tracing::warn!("ignoring empty mesh network id");
                    continue;
                }
                *shared
                    .network
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
                shared
                    .handshake_backoff
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                refresh_trust(&shared.store, &shared.network, &shared.trust);
                disconnect_all_sessions(
                    &shared,
                    StopCommand::abort(CLOSE_NETWORK_MISMATCH, "network switched"),
                )
                .await;
                shared.dial_notify.notify_one();
            }
            Command::Reconnect => {
                shared
                    .handshake_backoff
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                disconnect_all_sessions(
                    &shared,
                    StopCommand::drain(CLOSE_NORMAL, "reconnect requested"),
                )
                .await;
                shared.dial_notify.notify_one();
            }
            Command::Disconnect(target) => {
                disconnect_peer_session(
                    &shared,
                    target,
                    None,
                    StopCommand::drain(CLOSE_NORMAL, "disconnected"),
                )
                .await;
            }
            Command::Capabilities { peer, reply } => {
                let capabilities = shared
                    .sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&peer)
                    .map(|entry| entry.capabilities.bits());
                let _ = reply.send(capabilities);
            }
            Command::OpenBulk {
                peer,
                lane,
                meta,
                reply,
            } => {
                let kind = match lane {
                    3 => Some(StreamKind::Lane3),
                    4 => Some(StreamKind::Lane4),
                    _ => None,
                };
                let Some(kind) = kind else {
                    let _ = reply.send(Err(MeshError::Protocol("invalid bulk lane".into())));
                    continue;
                };
                let session = shared
                    .sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&peer)
                    .map(|entry| {
                        (
                            entry.connection.clone(),
                            entry.capabilities,
                            if lane == 3 {
                                entry.lane3_limit.clone()
                            } else {
                                entry.lane4_limit.clone()
                            },
                            Arc::clone(&entry.lane4_rate_limiter),
                        )
                    });
                let Some((connection, capabilities, lane_limit, lane4_rate_limiter)) = session
                else {
                    let _ = reply.send(Err(MeshError::Protocol("peer not connected".into())));
                    continue;
                };
                let required = if lane == 3 {
                    lw::CAP_CLIPBOARD_V2
                } else {
                    lw::CAP_FILES_BULK_V1
                };
                if !capabilities.contains(required) {
                    let _ = reply.send(Err(MeshError::Protocol(
                        "peer does not support bulk lane".into(),
                    )));
                    continue;
                }
                let Ok(lane_permit) = lane_limit.try_acquire_owned() else {
                    let _ = reply.send(Err(MeshError::Protocol(
                        "peer bulk lane concurrency limit reached".into(),
                    )));
                    continue;
                };
                let global_permit = if lane == 4 {
                    match shared.lane4_global_limit.clone().try_acquire_owned() {
                        Ok(permit) => Some(permit),
                        Err(_) => {
                            let _ = reply.send(Err(MeshError::Protocol(
                                "global bulk lane concurrency limit reached".into(),
                            )));
                            continue;
                        }
                    }
                } else {
                    None
                };
                if meta.len() > 4096 {
                    let _ = reply.send(Err(MeshError::Protocol("bulk metadata too large".into())));
                    continue;
                }
                let validation = if lane == 3 {
                    lw::ClipboardFetchHeader::decode_meta(&meta).map(|_| ())
                } else {
                    lw::BulkFetchHeader::decode_meta(&meta).map(|_| ())
                };
                if let Err(err) = validation {
                    let _ = reply.send(Err(MeshError::Protocol(format!(
                        "invalid bulk metadata: {err}"
                    ))));
                    continue;
                }
                let Ok(open_permit) = shared.bulk_open_limit.clone().try_acquire_owned() else {
                    let _ = reply.send(Err(MeshError::Protocol(
                        "too many pending bulk stream opens".into(),
                    )));
                    continue;
                };
                let mut reply = reply;
                tokio::spawn(async move {
                    let _open_permit = open_permit;
                    let mut keepalive = vec![lane_permit];
                    if let Some(permit) = global_permit {
                        keepalive.push(permit);
                    }
                    let rate_limiter = (lane == 4).then_some(lane4_rate_limiter);
                    let result = tokio::select! {
                        result = connection.open_lane(kind, &meta) => result.map(|stream| {
                            crate::transport::BulkStream::from_lane(
                                stream,
                                keepalive,
                                capabilities.bits(),
                                rate_limiter,
                            )
                        }),
                        _ = reply.closed() => return,
                        _ = tokio::time::sleep(Duration::from_secs(5)) => Err(
                            MeshError::Protocol("bulk stream open timed out".into())
                        ),
                    };
                    if reply.is_closed() {
                        if let Ok(stream) = result {
                            stream.abort(CLOSE_USER_CANCELLED).await;
                        }
                    } else {
                        let _ = reply.send(result);
                    }
                });
            }
        }
    }
}

async fn enqueue_to_peer(shared: &Shared, target: PeerId, message: MeshMessage) {
    let entry = shared
        .sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&target)
        .cloned();
    let Some(entry) = entry else {
        return;
    };
    if matches!(message, MeshMessage::CalibrationPointer { .. }) {
        if !entry.capabilities.contains(lw::CAP_CALIBRATION_V1) {
            return;
        }
        if let Ok(Some(datagram)) = lwp::calibration_pointer_to_datagram(&message)
            && let Ok(bytes) = datagram.encode()
            && let Err(err) = entry.connection.send_datagram(&bytes)
        {
            tracing::debug!(%err, "calibration pointer datagram failed");
        }
        return;
    }
    let lane = match lwp::message_lane(&message) {
        Ok(lane) => lane,
        Err(err) => {
            tracing::warn!(%err, "message cannot be sent on a stream lane");
            return;
        }
    };
    let sender = if lane == lw::StreamKind::Input {
        &entry.reliable
    } else {
        &entry.control
    };
    match sender.try_send(message) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(_)) => {
            tracing::warn!(
                peer = %lwp::peer_hex(target),
                "mesh lane queue full; disconnecting stalled peer"
            );
            disconnect_peer_session(
                shared,
                target,
                Some(entry.id),
                StopCommand::abort(CLOSE_QUOTA_OR_SPACE, "lane queue full"),
            )
            .await;
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            tracing::debug!("mesh lane queue closed");
        }
    }
}

#[derive(Debug, Clone)]
struct DialScheduler {
    addresses: Vec<String>,
    next_index: usize,
    active: usize,
    max_concurrent: usize,
    stagger: Duration,
    next_launch_at: Duration,
    pinned_first: bool,
    pinned_in_flight: bool,
    succeeded: bool,
}

impl DialScheduler {
    fn new(
        addresses: Vec<String>,
        pinned_first: bool,
        stagger: Duration,
        max_concurrent: usize,
    ) -> Self {
        Self {
            addresses,
            next_index: 0,
            active: 0,
            max_concurrent: max_concurrent.max(1),
            stagger,
            next_launch_at: Duration::ZERO,
            pinned_first,
            pinned_in_flight: false,
            succeeded: false,
        }
    }

    #[cfg(test)]
    fn active_count(&self) -> usize {
        self.active
    }

    fn is_finished(&self) -> bool {
        self.succeeded || (self.next_index >= self.addresses.len() && self.active == 0)
    }

    fn take_ready(&mut self, now: Duration) -> Option<String> {
        if self.succeeded
            || self.active >= self.max_concurrent
            || self.pinned_in_flight
            || now < self.next_launch_at
        {
            return None;
        }
        let is_pinned_attempt = self.pinned_first && self.next_index == 0;
        let address = self.addresses.get(self.next_index)?.clone();
        self.next_index = self.next_index.saturating_add(1);
        self.active = self.active.saturating_add(1);
        self.next_launch_at = now.saturating_add(self.stagger);
        if is_pinned_attempt {
            self.pinned_in_flight = true;
        }
        Some(address)
    }

    fn next_deadline(&self) -> Option<Duration> {
        if self.succeeded
            || self.pinned_in_flight
            || self.next_index >= self.addresses.len()
            || self.active >= self.max_concurrent
        {
            None
        } else {
            Some(self.next_launch_at)
        }
    }

    fn complete_failure(&mut self, now: Duration) {
        if self.succeeded {
            return;
        }
        self.active = self.active.saturating_sub(1);
        if self.pinned_in_flight {
            self.pinned_in_flight = false;
            if self.next_index < self.addresses.len() {
                self.next_launch_at = now;
            }
        } else if self.active < self.max_concurrent && self.next_index < self.addresses.len() {
            self.next_launch_at = self.next_launch_at.min(now);
        }
    }

    fn complete_success(&mut self) {
        self.succeeded = true;
        self.active = 0;
    }
}

async fn connect_dial_candidate(
    transport: Arc<PeerTransport>,
    target: PeerId,
    address: String,
) -> Result<(quinn::Connection, SocketAddr), PeerErrorCode> {
    let resolved =
        match tokio::time::timeout(DIAL_DNS_TIMEOUT, tokio::net::lookup_host(address.as_str()))
            .await
        {
            Ok(Ok(resolved)) => resolved,
            Ok(Err(err)) => {
                tracing::debug!(%address, %err, "mesh peer hostname resolution failed");
                return Err(PeerErrorCode::TlsHandshake);
            }
            Err(_) => {
                tracing::debug!(%address, "mesh peer hostname resolution timed out");
                return Err(PeerErrorCode::TlsHandshake);
            }
        };
    let mut last_error = None;
    for candidate in resolved {
        match transport.connect(candidate, limina_tls::SERVER_NAME).await {
            Ok(connection) => {
                let peer = match crate::transport::peer_id_from_connection(&connection) {
                    Ok(peer) => peer,
                    Err(err) => {
                        tracing::warn!(expected = %lwp::peer_hex(target), %err, "mesh dial certificate invalid");
                        connection.close(
                            quinn::VarInt::from_u32(CLOSE_UNTRUSTED_OR_REMOVED),
                            b"invalid certificate",
                        );
                        return Err(PeerErrorCode::CertificateMismatch);
                    }
                };
                if peer != target {
                    tracing::warn!(
                        expected = %lwp::peer_hex(target),
                        actual = %lwp::peer_hex(peer),
                        "mesh dial peer identity mismatch"
                    );
                    connection.close(
                        quinn::VarInt::from_u32(CLOSE_UNTRUSTED_OR_REMOVED),
                        b"unexpected peer identity",
                    );
                    return Err(PeerErrorCode::CertificateMismatch);
                }
                return Ok((connection, candidate));
            }
            Err(err) => {
                tracing::debug!(
                    address = %candidate,
                    %err,
                    "mesh QUIC connect failed; trying next resolved address"
                );
                last_error = Some(err);
            }
        }
    }
    Err(last_error.map_or(PeerErrorCode::TlsHandshake, |err| {
        transport_failure_code(&err)
    }))
}

async fn race_dial_candidates<F, Fut, T>(
    candidates: Vec<String>,
    pinned_first: bool,
    stagger: Duration,
    max_concurrent: usize,
    mut launch: F,
) -> (Option<(String, T)>, Option<PeerErrorCode>)
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<T, PeerErrorCode>> + Send + 'static,
    T: Send + 'static,
{
    let mut scheduler = DialScheduler::new(candidates, pinned_first, stagger, max_concurrent);
    let started = Instant::now();
    let mut tasks: JoinSet<(String, Result<T, PeerErrorCode>)> = JoinSet::new();
    let mut last_error = None;
    loop {
        let now = started.elapsed();
        while let Some(address) = scheduler.take_ready(now) {
            let future = launch(address.clone());
            tasks.spawn(async move { (address, future.await) });
        }
        if tasks.is_empty() && scheduler.is_finished() {
            return (None, last_error);
        }
        let deadline = scheduler.next_deadline();
        let joined = if let Some(deadline) = deadline {
            let delay = deadline.saturating_sub(started.elapsed());
            if tasks.is_empty() {
                tokio::time::sleep(delay).await;
                continue;
            }
            tokio::select! {
                biased;
                joined = tasks.join_next() => joined,
                _ = tokio::time::sleep(delay) => None,
            }
        } else if tasks.is_empty() {
            continue;
        } else {
            tasks.join_next().await
        };
        let Some(joined) = joined else {
            continue;
        };
        match joined {
            Ok((_address, Ok(winner))) => {
                tasks.abort_all();
                scheduler.complete_success();
                return (Some((_address, winner)), None);
            }
            Ok((_address, Err(code))) => {
                last_error = Some(code);
                scheduler.complete_failure(started.elapsed());
            }
            Err(_) => {
                last_error = Some(PeerErrorCode::TlsHandshake);
                scheduler.complete_failure(started.elapsed());
            }
        }
    }
}

async fn dial_peer(
    shared: Arc<Shared>,
    target: PeerId,
    addresses: Vec<String>,
    pinned_first: bool,
) {
    let record_failure = |code: PeerErrorCode| {
        let delay = shared
            .handshake_backoff
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record_failure(target, Instant::now());
        tracing::debug!(
            peer = %lwp::peer_hex(target),
            code = ?code,
            retry_in_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            "mesh dial failed; backing off peer"
        );
    };
    let (winner, last_error) = race_dial_candidates(
        addresses,
        pinned_first,
        HAPPY_EYEBALLS_STAGGER,
        MAX_CONCURRENT_DIAL_ATTEMPTS,
        |address| {
            let transport = shared.transport.clone();
            async move { connect_dial_candidate(transport, target, address).await }
        },
    )
    .await;
    let Some((_address, (connection, remote_addr))) = winner else {
        let code = last_error.unwrap_or(PeerErrorCode::TlsHandshake);
        if last_error.is_some() {
            let network = shared
                .network
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            emit_handshake_failure(&shared.events, Some(target), &network, code, None).await;
        }
        record_failure(code);
        tracing::debug!(
            peer = %lwp::peer_hex(target),
            "mesh peer has no reachable dial candidate"
        );
        return;
    };
    let failure = handle_connection(
        shared.clone(),
        connection,
        remote_addr,
        true,
        Some(target),
        None,
    )
    .await;
    let connected_now = shared
        .sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(&target);
    if connected_now {
        shared
            .handshake_backoff
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reset_peer(target);
    } else if let Some(code) = failure {
        record_failure(code);
    }
}

async fn run_accept_loop(shared: Arc<Shared>) {
    let mut accept_backoff = INITIAL_ERROR_BACKOFF;
    let mut accept_error_logged: Option<Instant> = None;
    loop {
        let store = shared.store.clone();
        let network = shared.network.clone();
        let trust = shared.trust.clone();
        let accepted = shared
            .transport
            .accept_incoming(move || refresh_trust(&store, &network, &trust))
            .await;
        match accepted {
            Ok(incoming) => {
                accept_backoff = INITIAL_ERROR_BACKOFF;
                let Ok(handshake_permit) = shared.inbound_handshakes.clone().try_acquire_owned()
                else {
                    tracing::warn!(
                        capacity = MAX_INBOUND_HANDSHAKES,
                        "inbound QUIC handshake capacity reached; refusing connection"
                    );
                    drop(incoming);
                    continue;
                };
                let shared = shared.clone();
                tokio::spawn(async move {
                    let completed = incoming.complete(HANDSHAKE_TIMEOUT).await;
                    match completed {
                        Ok((connection, remote_addr)) => {
                            handle_connection(
                                shared,
                                connection,
                                remote_addr,
                                false,
                                None,
                                Some(handshake_permit),
                            )
                            .await;
                        }
                        Err(err) => {
                            drop(handshake_permit);
                            tracing::warn!(%err, "inbound QUIC handshake failed");
                            let network = shared
                                .network
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .clone();
                            emit_handshake_failure(
                                &shared.events,
                                None,
                                &network,
                                transport_failure_code(&err),
                                None,
                            )
                            .await;
                        }
                    }
                });
            }
            Err(err) => {
                if accept_error_logged.is_none_or(|last| last.elapsed() >= ERROR_LOG_INTERVAL) {
                    tracing::warn!(
                        %err,
                        retry_in_ms = u64::try_from(accept_backoff.as_millis()).unwrap_or(u64::MAX),
                        "mesh accept failed; retrying"
                    );
                    accept_error_logged = Some(Instant::now());
                }
                tokio::time::sleep(accept_backoff).await;
                accept_backoff = next_error_backoff(accept_backoff);
            }
        }
    }
}

async fn run_dial_loop(shared: Arc<Shared>) {
    let mut tick = tokio::time::interval(DIAL_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let in_flight: Arc<Mutex<HashSet<PeerId>>> = Arc::new(Mutex::new(HashSet::new()));
    let mut non_preferred_seen: HashMap<PeerId, Instant> = HashMap::new();
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = shared.dial_notify.notified() => {}
        }
        refresh_trust(&shared.store, &shared.network, &shared.trust);
        let active = shared
            .network
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let targets: Vec<PeerDialTarget> = {
            let store = shared
                .store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            store.dial_targets_network(&active)
        };
        let now = Instant::now();
        non_preferred_seen.retain(|peer, _| targets.iter().any(|target| target.peer_id == *peer));
        for target in targets {
            let PeerDialTarget {
                peer_id: target,
                addresses,
                pinned,
            } = target;
            if shared
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&target)
            {
                non_preferred_seen.remove(&target);
                continue;
            }
            let preferred = shared.local.0 < target.0;
            if !preferred {
                let seen = *non_preferred_seen.entry(target).or_insert(now);
                if now.duration_since(seen) < NON_PREFERRED_DIAL_DELAY {
                    continue;
                }
            }
            if !shared
                .handshake_backoff
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retry_allowed(target, now)
            {
                continue;
            }
            {
                let mut flight = in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !flight.insert(target) {
                    continue;
                }
            }
            non_preferred_seen.remove(&target);
            let shared = shared.clone();
            let in_flight_task = in_flight.clone();
            tokio::spawn(async move {
                dial_peer(shared, target, addresses, pinned).await;
                in_flight_task
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&target);
            });
        }
    }
}

/// Start the symmetric QUIC listener, dialer, and session manager.
pub async fn start(
    identity: Arc<Identity>,
    name: String,
    active_network: String,
    store: Arc<Mutex<PeerStore>>,
    listen: SocketAddr,
    advertise_port: Option<u16>,
    events: mpsc::Sender<MeshEvent>,
) -> Result<MeshHandle, MeshError> {
    let local = identity.peer_id();
    if active_network.trim().is_empty() {
        return Err(MeshError::Protocol(
            "mesh active network id must not be empty".to_owned(),
        ));
    }
    let network = Arc::new(Mutex::new(active_network));
    let trust: TrustedPeerTable = Arc::new(std::sync::RwLock::new(Vec::new()));
    refresh_trust(&store, &network, &trust);
    let transport = Arc::new(PeerTransport::bind(identity.tls(), trust.clone(), listen)?);
    let bound_port = transport.local_addr().port();
    let advertised_port = advertise_port
        .filter(|port| *port != 0)
        .unwrap_or(bound_port);
    let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
    let next_id = Arc::new(AtomicU64::new(1));
    let handshake_backoff = Arc::new(Mutex::new(HandshakeBackoff::default()));
    let dial_notify = Arc::new(Notify::new());
    let (commands, command_rx) = mpsc::channel::<Command>(COMMAND_QUEUE);
    let (pointer_commands, pointer_rx) = mpsc::channel::<(PeerId, InputBatch)>(POINTER_QUEUE);
    let local_name = Arc::new(Mutex::new(name));
    let handle = MeshHandle {
        local,
        name: local_name.clone(),
        network: network.clone(),
        commands: commands.clone(),
        pointer_commands,
        listen_port: bound_port,
        port_fallback_from: transport.port_fallback_from(),
        deferred: Arc::new(DeferredCommands::default()),
    };
    let shared = Arc::new(Shared {
        local,
        local_name,
        network,
        store,
        trust,
        sessions,
        events,
        next_id,
        handshake_backoff,
        dial_notify,
        local_session_port: advertised_port,
        transport,
        lane4_global_limit: Arc::new(Semaphore::new(MAX_GLOBAL_BULK_STREAMS)),
        inbound_handshakes: Arc::new(Semaphore::new(MAX_INBOUND_HANDSHAKES)),
        bulk_open_limit: Arc::new(Semaphore::new(MAX_PENDING_BULK_OPENS)),
    });
    tokio::spawn(run_accept_loop(shared.clone()));
    tokio::spawn(run_dial_loop(shared.clone()));
    tokio::spawn(run_command_loop(command_rx, pointer_rx, shared));
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CalibrationSessionId;
    use limina_config::PeerRecord;
    use limina_proto::InputEvent;
    use tempfile::TempDir;

    struct TestNode {
        _dir: TempDir,
        handle: MeshHandle,
        events: mpsc::Receiver<MeshEvent>,
        store: Arc<Mutex<PeerStore>>,
    }

    fn reserve_udp() -> SocketAddr {
        static RESERVED: std::sync::LazyLock<std::sync::Mutex<std::collections::BTreeSet<u16>>> =
            std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::BTreeSet::new()));
        loop {
            let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("reserve udp");
            let addr = socket.local_addr().expect("udp addr");
            let mut reserved = RESERVED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if reserved.insert(addr.port()) {
                return addr;
            }
        }
    }

    fn record(
        identity: &Identity,
        name: &str,
        network: &str,
        address: Option<SocketAddr>,
    ) -> PeerRecord {
        let base =
            PeerRecord::new_with_cert(identity.peer_id(), name, identity.tls().cert_der().to_vec())
                .expect("peer record")
                .with_network(network)
                .expect("network");
        match address {
            Some(address) => base.with_address(address.to_string()).expect("address"),
            None => base,
        }
    }

    async fn start_node(
        dir: TempDir,
        identity: Arc<Identity>,
        name: &str,
        network: &str,
        records: Vec<PeerRecord>,
        listen: SocketAddr,
    ) -> TestNode {
        let store = Arc::new(Mutex::new(
            PeerStore::load(dir.path().join("peers.toml")).expect("peer store"),
        ));
        {
            let mut guard = store.lock().expect("store");
            for record in records {
                guard.upsert(record).expect("upsert");
            }
        }
        let (tx, rx) = mpsc::channel(256);
        let handle = start(
            identity,
            name.to_owned(),
            network.to_owned(),
            store.clone(),
            listen,
            None,
            tx,
        )
        .await
        .expect("mesh start");
        TestNode {
            _dir: dir,
            handle,
            events: rx,
            store,
        }
    }

    async fn wait_connected(events: &mut mpsc::Receiver<MeshEvent>, peer: PeerId) {
        let deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for Connected {peer:?}"),
                event = events.recv() => match event {
                    Some(MeshEvent::Connected { peer: got, .. }) if got == peer => return,
                    Some(_) => {}
                    None => panic!("mesh events closed"),
                }
            }
        }
    }

    async fn wait_message<F>(
        events: &mut mpsc::Receiver<MeshEvent>,
        mut predicate: F,
    ) -> MeshMessage
    where
        F: FnMut(&MeshMessage) -> bool,
    {
        let deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for mesh message"),
                event = events.recv() => match event {
                    Some(MeshEvent::Message { message, .. }) if predicate(&message) => return message,
                    Some(_) => {}
                    None => panic!("mesh events closed"),
                }
            }
        }
    }

    fn key_events(code: u16) -> Vec<InputEvent> {
        vec![
            InputEvent {
                kind: 1,
                code,
                value: 1,
            },
            InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            },
        ]
    }

    #[test]
    fn session_selector_prefers_lower_peer_outgoing() {
        let lower = PeerId([0x01; 16]);
        let higher = PeerId([0x02; 16]);
        assert!(select_session(lower, higher, true, Some(true)));
        assert!(select_session(lower, higher, true, Some(false)));
        assert!(!select_session(lower, higher, false, Some(true)));
        assert!(select_session(higher, lower, false, Some(true)));
        assert!(!select_session(higher, lower, true, Some(false)));
        assert!(select_session(lower, higher, false, Some(false)));
    }

    #[test]
    fn sender_tail_tracks_and_acknowledges_only_eligible_keys() {
        let mut tail = SenderTail::default();
        assert!(tail.push_key(7, 1, &key_events(30)));
        assert_eq!(tail.entries_for(7).len(), 1);
        assert!(tail.contains(7, 1));
        assert!(tail.entries_for(8).is_empty());
        let multi = vec![
            InputEvent {
                kind: 1,
                code: 30,
                value: 1,
            },
            InputEvent {
                kind: 1,
                code: 31,
                value: 1,
            },
            InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            },
        ];
        assert!(!tail.push_key(7, 2, &multi));
        assert_eq!(tail.entries_for(7).len(), 1);
        let wheel = vec![
            InputEvent {
                kind: 2,
                code: 8,
                value: 1,
            },
            InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            },
        ];
        assert!(!tail.push_key(7, 2, &wheel));
        assert_eq!(tail.entries_for(7).len(), 1);
        tail.acknowledge(7, 1);
        assert!(tail.entries_for(7).is_empty());
    }

    #[test]
    fn handshake_error_codes_map_to_quic_close_codes() {
        assert_eq!(
            close_code_for_error_code(PeerErrorCode::NetworkMismatch),
            CLOSE_NETWORK_MISMATCH
        );
        assert_eq!(
            close_code_for_error_code(PeerErrorCode::VersionMismatch),
            CLOSE_VERSION_MISMATCH
        );
        assert_eq!(
            close_code_for_error_code(PeerErrorCode::Unauthenticated),
            CLOSE_UNTRUSTED_OR_REMOVED
        );
        assert_eq!(
            close_code_for_error_code(PeerErrorCode::Protocol),
            CLOSE_PROTOCOL_VIOLATION
        );
    }

    #[test]
    fn handshake_backoff_steps_and_resets() {
        let now = Instant::now();
        let peer = PeerId([0x31; 16]);
        let other = PeerId([0x32; 16]);
        let mut backoff = HandshakeBackoff::default();
        let mut at = now;
        for seconds in [2u64, 4, 8, 15, 30, 30] {
            let delay = backoff.record_failure(peer, at);
            assert_eq!(delay, Duration::from_secs(seconds));
            assert!(!backoff.retry_allowed(peer, at + delay - Duration::from_millis(1)));
            assert!(backoff.retry_allowed(peer, at + delay));
            at += delay;
        }
        assert_eq!(backoff.record_failure(other, now), Duration::from_secs(2));
        assert!(!backoff.retry_allowed(other, now));
        assert!(backoff.retry_allowed(peer, at));
        backoff.reset_peer(peer);
        assert!(backoff.retry_allowed(peer, now));
        assert_eq!(backoff.record_failure(peer, now), Duration::from_secs(2));
        backoff.clear();
        assert!(backoff.retry_allowed(peer, now));
        assert!(backoff.retry_allowed(other, now));
        assert_eq!(backoff.record_failure(other, now), Duration::from_secs(2));
    }

    #[test]
    fn dial_scheduler_staggers_and_caps_two_concurrent_attempts() {
        let mut scheduler = DialScheduler::new(
            vec![
                "192.0.2.10:1".to_owned(),
                "192.0.2.11:1".to_owned(),
                "192.0.2.12:1".to_owned(),
                "192.0.2.13:1".to_owned(),
            ],
            false,
            HAPPY_EYEBALLS_STAGGER,
            MAX_CONCURRENT_DIAL_ATTEMPTS,
        );
        assert_eq!(
            scheduler.take_ready(Duration::ZERO).as_deref(),
            Some("192.0.2.10:1")
        );
        assert_eq!(scheduler.active_count(), 1);
        assert_eq!(scheduler.next_deadline(), Some(Duration::from_millis(250)));
        assert!(scheduler.take_ready(Duration::from_millis(249)).is_none());

        assert_eq!(
            scheduler.take_ready(Duration::from_millis(250)).as_deref(),
            Some("192.0.2.11:1")
        );
        assert_eq!(scheduler.active_count(), 2);
        assert_eq!(scheduler.next_deadline(), None);
        assert!(scheduler.take_ready(Duration::from_secs(1)).is_none());
        assert_eq!(scheduler.active_count(), 2);
    }

    #[test]
    fn dial_scheduler_falls_back_immediately_after_pinned_failure() {
        let mut scheduler = DialScheduler::new(
            vec![
                "203.0.113.10:1".to_owned(),
                "203.0.113.11:1".to_owned(),
                "203.0.113.12:1".to_owned(),
            ],
            true,
            HAPPY_EYEBALLS_STAGGER,
            MAX_CONCURRENT_DIAL_ATTEMPTS,
        );
        assert_eq!(
            scheduler.take_ready(Duration::ZERO).as_deref(),
            Some("203.0.113.10:1")
        );
        scheduler.complete_failure(Duration::from_millis(10));
        assert_eq!(scheduler.active_count(), 0);
        assert_eq!(scheduler.next_deadline(), Some(Duration::from_millis(10)));
        assert_eq!(
            scheduler.take_ready(Duration::from_millis(10)).as_deref(),
            Some("203.0.113.11:1")
        );
        scheduler.complete_failure(Duration::from_millis(20));
        assert_eq!(
            scheduler.take_ready(Duration::from_millis(20)).as_deref(),
            Some("203.0.113.12:1")
        );
        scheduler.complete_failure(Duration::from_millis(30));
        assert!(scheduler.is_finished());
        assert!(scheduler.next_deadline().is_none());
        assert!(scheduler.take_ready(Duration::from_secs(1)).is_none());
    }

    #[test]
    fn dial_scheduler_holds_fallbacks_while_pinned_attempt_is_pending() {
        let mut scheduler = DialScheduler::new(
            vec![
                "203.0.113.10:1".to_owned(),
                "203.0.113.11:1".to_owned(),
                "203.0.113.12:1".to_owned(),
            ],
            true,
            HAPPY_EYEBALLS_STAGGER,
            MAX_CONCURRENT_DIAL_ATTEMPTS,
        );
        assert_eq!(
            scheduler.take_ready(Duration::ZERO).as_deref(),
            Some("203.0.113.10:1")
        );
        assert_eq!(scheduler.active_count(), 1);
        assert!(scheduler.take_ready(Duration::from_millis(250)).is_none());
        assert!(scheduler.take_ready(Duration::from_secs(5)).is_none());
        assert_eq!(scheduler.next_deadline(), None);
        assert_eq!(scheduler.active_count(), 1);

        scheduler.complete_failure(Duration::from_secs(5));
        assert_eq!(scheduler.active_count(), 0);
        assert_eq!(scheduler.next_deadline(), Some(Duration::from_secs(5)));
        assert_eq!(
            scheduler.take_ready(Duration::from_secs(5)).as_deref(),
            Some("203.0.113.11:1")
        );
        assert_eq!(scheduler.active_count(), 1);
        assert_eq!(
            scheduler.next_deadline(),
            Some(Duration::from_secs(5) + HAPPY_EYEBALLS_STAGGER)
        );
    }

    #[test]
    fn dial_scheduler_pinned_success_never_starts_fallbacks() {
        let mut scheduler = DialScheduler::new(
            vec!["203.0.113.10:1".to_owned(), "203.0.113.11:1".to_owned()],
            true,
            HAPPY_EYEBALLS_STAGGER,
            MAX_CONCURRENT_DIAL_ATTEMPTS,
        );
        assert_eq!(
            scheduler.take_ready(Duration::ZERO).as_deref(),
            Some("203.0.113.10:1")
        );
        scheduler.complete_success();
        assert!(scheduler.is_finished());
        assert_eq!(scheduler.active_count(), 0);
        assert_eq!(scheduler.next_deadline(), None);
        assert!(scheduler.take_ready(Duration::from_secs(5)).is_none());
    }

    #[test]
    fn dial_scheduler_success_stops_scheduling_further_attempts() {
        let mut scheduler = DialScheduler::new(
            vec![
                "192.0.2.20:1".to_owned(),
                "192.0.2.21:1".to_owned(),
                "192.0.2.22:1".to_owned(),
            ],
            false,
            HAPPY_EYEBALLS_STAGGER,
            MAX_CONCURRENT_DIAL_ATTEMPTS,
        );
        assert!(scheduler.take_ready(Duration::ZERO).is_some());
        assert!(scheduler.take_ready(Duration::from_millis(250)).is_some());
        scheduler.complete_success();
        assert!(scheduler.is_finished());
        assert_eq!(scheduler.active_count(), 0);
        assert!(scheduler.next_deadline().is_none());
        assert!(scheduler.take_ready(Duration::from_secs(1)).is_none());
    }

    #[tokio::test]
    async fn dial_race_first_success_aborts_losing_attempts() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_task = dropped.clone();
        let (winner, last_error) = race_dial_candidates(
            vec!["192.0.2.30:1".to_owned(), "192.0.2.31:1".to_owned()],
            false,
            Duration::ZERO,
            MAX_CONCURRENT_DIAL_ATTEMPTS,
            move |address| {
                let dropped = dropped_task.clone();
                async move {
                    if address.starts_with("192.0.2.30") {
                        struct DropFlag(Arc<AtomicBool>);
                        impl Drop for DropFlag {
                            fn drop(&mut self) {
                                self.0.store(true, AtomicOrdering::SeqCst);
                            }
                        }
                        let _guard = DropFlag(dropped);
                        std::future::pending::<Result<u8, PeerErrorCode>>().await
                    } else {
                        Ok::<u8, PeerErrorCode>(7)
                    }
                }
            },
        )
        .await;
        assert_eq!(winner.map(|(_, value)| value), Some(7));
        assert_eq!(last_error, None);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !dropped.load(AtomicOrdering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("losing candidate attempt must be cancelled");
    }

    #[tokio::test]
    async fn dial_race_pinned_pending_holds_fallbacks_until_failure() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
        let pinned_started = Arc::new(AtomicBool::new(false));
        let release_pinned = Arc::new(tokio::sync::Notify::new());
        let fallback_started = Arc::new(AtomicUsize::new(0));
        let pinned_started_task = pinned_started.clone();
        let release_pinned_task = release_pinned.clone();
        let fallback_started_task = fallback_started.clone();
        let race = race_dial_candidates(
            vec!["203.0.113.10:1".to_owned(), "203.0.113.11:1".to_owned()],
            true,
            Duration::from_millis(20),
            MAX_CONCURRENT_DIAL_ATTEMPTS,
            move |address| {
                let pinned_started = pinned_started_task.clone();
                let release_pinned = release_pinned_task.clone();
                let fallback_started = fallback_started_task.clone();
                async move {
                    if address.starts_with("203.0.113.10") {
                        pinned_started.store(true, AtomicOrdering::SeqCst);
                        release_pinned.notified().await;
                        Err::<u8, PeerErrorCode>(PeerErrorCode::TlsHandshake)
                    } else {
                        fallback_started.fetch_add(1, AtomicOrdering::SeqCst);
                        Ok::<u8, PeerErrorCode>(7)
                    }
                }
            },
        );
        tokio::pin!(race);
        assert!(
            tokio::time::timeout(Duration::from_millis(80), &mut race)
                .await
                .is_err(),
            "fallback must not start while pinned is pending"
        );
        assert!(pinned_started.load(AtomicOrdering::SeqCst));
        assert_eq!(fallback_started.load(AtomicOrdering::SeqCst), 0);

        release_pinned.notify_waiters();
        let (winner, last_error) = tokio::time::timeout(Duration::from_secs(2), race)
            .await
            .expect("race finishes after pinned failure");
        assert_eq!(
            winner,
            Some(("203.0.113.11:1".to_owned(), 7)),
            "fallback must start immediately after pinned failure"
        );
        assert_eq!(last_error, None);
        assert_eq!(fallback_started.load(AtomicOrdering::SeqCst), 1);
    }

    #[tokio::test]
    async fn dial_race_pinned_success_never_starts_fallback() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        let fallback_started = Arc::new(AtomicUsize::new(0));
        let fallback_started_task = fallback_started.clone();
        let (winner, last_error) = race_dial_candidates(
            vec!["203.0.113.10:1".to_owned(), "203.0.113.11:1".to_owned()],
            true,
            Duration::from_millis(10),
            MAX_CONCURRENT_DIAL_ATTEMPTS,
            move |address| {
                let fallback_started = fallback_started_task.clone();
                async move {
                    if address.starts_with("203.0.113.10") {
                        Ok::<u8, PeerErrorCode>(7)
                    } else {
                        fallback_started.fetch_add(1, AtomicOrdering::SeqCst);
                        Ok::<u8, PeerErrorCode>(8)
                    }
                }
            },
        )
        .await;
        assert_eq!(
            winner,
            Some(("203.0.113.10:1".to_owned(), 7)),
            "pinned success must win"
        );
        assert_eq!(last_error, None);
        assert_eq!(fallback_started.load(AtomicOrdering::SeqCst), 0);
    }

    #[tokio::test]
    async fn dial_race_all_candidates_fail_reports_one_backoff_step() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_task = attempts.clone();
        let (winner, last_error) = race_dial_candidates(
            vec![
                "192.0.2.40:1".to_owned(),
                "192.0.2.41:1".to_owned(),
                "192.0.2.42:1".to_owned(),
            ],
            false,
            Duration::ZERO,
            MAX_CONCURRENT_DIAL_ATTEMPTS,
            move |_address| {
                let attempts = attempts_task.clone();
                async move {
                    attempts.fetch_add(1, AtomicOrdering::SeqCst);
                    Err::<u8, PeerErrorCode>(PeerErrorCode::TlsHandshake)
                }
            },
        )
        .await;
        assert!(winner.is_none());
        assert_eq!(last_error, Some(PeerErrorCode::TlsHandshake));
        assert_eq!(attempts.load(AtomicOrdering::SeqCst), 3);

        let peer = PeerId([0x41; 16]);
        let mut backoff = HandshakeBackoff::default();
        let now = Instant::now();
        assert_eq!(backoff.record_failure(peer, now), Duration::from_secs(2));
        assert_eq!(backoff.failures.get(&peer), Some(&1));
        assert!(!backoff.retry_allowed(peer, now + Duration::from_millis(1999)));
        assert!(backoff.retry_allowed(peer, now + Duration::from_secs(2)));
    }

    #[tokio::test]
    async fn two_nodes_exchange_lanes_and_control_messages() {
        let a_dir = tempfile::tempdir().expect("a dir");
        let b_dir = tempfile::tempdir().expect("b dir");
        let a_identity = Arc::new(Identity::load_or_create(a_dir.path()).expect("a identity"));
        let b_identity = Arc::new(Identity::load_or_create(b_dir.path()).expect("b identity"));
        let a_peer = a_identity.peer_id();
        let b_peer = b_identity.peer_id();
        let b_addr = reserve_udp();
        let mut b = start_node(
            b_dir,
            b_identity.clone(),
            "node-b",
            "net",
            vec![record(&a_identity, "node-a", "net", None)],
            b_addr,
        )
        .await;
        let mut a = start_node(
            a_dir,
            a_identity.clone(),
            "node-a",
            "net",
            vec![record(&b_identity, "node-b", "net", Some(b_addr))],
            "127.0.0.1:0".parse().expect("addr"),
        )
        .await;
        wait_connected(&mut a.events, b_peer).await;
        wait_connected(&mut b.events, a_peer).await;

        a.handle
            .send(
                b_peer,
                MeshMessage::LeaseAck {
                    target: lwp::peer_hex(b_peer),
                    source: lwp::peer_hex(a_peer),
                    epoch: 7,
                },
            )
            .await;
        let lease = wait_message(&mut b.events, |message| {
            matches!(message, MeshMessage::LeaseAck { epoch: 7, .. })
        })
        .await;
        assert!(matches!(lease, MeshMessage::LeaseAck { .. }));

        a.handle
            .send_pointer(
                b_peer,
                InputBatch {
                    epoch: 7,
                    seq: 1,
                    events: lwp::pointer_events(5, -3),
                },
            )
            .await;
        let pointer_deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(pointer_deadline);
        loop {
            tokio::select! {
                _ = &mut pointer_deadline => panic!("pointer not delivered"),
                event = b.events.recv() => match event {
                    Some(MeshEvent::Pointer { epoch: 7, seq: 1, .. }) => break,
                    Some(_) => {}
                    None => panic!("events closed"),
                }
            }
        }

        let session = CalibrationSessionId {
            opened_by: a_peer,
            boot: 1,
            counter: 1,
        };
        a.handle
            .send(
                b_peer,
                MeshMessage::CalibrationPointer {
                    network: "net".to_owned(),
                    session,
                    owner: a_peer,
                    seq: 1,
                    output: 0,
                    x_norm: 500,
                    y_norm: 500,
                    active: true,
                },
            )
            .await;
        let calibration = wait_message(&mut b.events, |message| {
            matches!(message, MeshMessage::CalibrationPointer { .. })
        })
        .await;
        assert!(matches!(
            calibration,
            MeshMessage::CalibrationPointer { .. }
        ));

        for seq in [2u64, 3, 1] {
            a.handle
                .send(
                    b_peer,
                    MeshMessage::Input {
                        source: lwp::peer_hex(a_peer),
                        epoch: 8,
                        seq,
                        events: key_events(30 + u16::try_from(seq).expect("seq")),
                    },
                )
                .await;
        }
        let mut received = Vec::new();
        while received.len() < 3 {
            if let MeshMessage::Input { epoch: 8, seq, .. } =
                wait_message(&mut b.events, |message| {
                    matches!(message, MeshMessage::Input { epoch: 8, .. })
                })
                .await
            {
                received.push(seq);
            }
        }
        assert_eq!(received, vec![2, 3, 1]);

        let wide_epoch = u64::from(u32::MAX) + 9;
        a.handle
            .send(
                b_peer,
                MeshMessage::Input {
                    source: lwp::peer_hex(a_peer),
                    epoch: wide_epoch,
                    seq: 1,
                    events: key_events(52),
                },
            )
            .await;
        let wide_input = wait_message(
            &mut b.events,
            |message| matches!(message, MeshMessage::Input { epoch, .. } if *epoch == wide_epoch),
        )
        .await;
        assert!(matches!(
            wide_input,
            MeshMessage::Input { epoch, seq: 1, .. } if epoch == wide_epoch
        ));
        a.handle
            .send(
                b_peer,
                MeshMessage::InputRejected {
                    source: lwp::peer_hex(a_peer),
                    epoch: wide_epoch,
                    seq: 1,
                    reason: "wide epoch test".to_owned(),
                },
            )
            .await;
        let wide_rejected = wait_message(&mut b.events, |message| {
            matches!(message, MeshMessage::InputRejected { epoch, .. } if *epoch == wide_epoch)
        })
        .await;
        assert!(matches!(
            wide_rejected,
            MeshMessage::InputRejected { epoch, .. } if epoch == wide_epoch
        ));
        a.handle
            .send_pointer(
                b_peer,
                InputBatch {
                    epoch: wide_epoch,
                    seq: 1,
                    events: lwp::pointer_events(2, 2),
                },
            )
            .await;
        let pointer_deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(pointer_deadline);
        loop {
            tokio::select! {
                _ = &mut pointer_deadline => panic!("wide epoch pointer not delivered"),
                event = b.events.recv() => match event {
                    Some(MeshEvent::Pointer { epoch, seq: 1, .. }) if epoch == wide_epoch => break,
                    Some(_) => {}
                    None => panic!("events closed"),
                }
            }
        }

        a.handle.send(b_peer, MeshMessage::Ping { seq: 99 }).await;
        let pong = wait_message(&mut b.events, |message| {
            matches!(message, MeshMessage::Ping { seq: 99 })
        })
        .await;
        assert!(matches!(pong, MeshMessage::Ping { seq: 99 }));
    }

    async fn raw_handshake(
        transport: &PeerTransport,
        listen: SocketAddr,
        client_identity: &Identity,
        server_peer: PeerId,
        network: &str,
        major: u16,
        caps: u64,
    ) -> (
        PeerSession,
        LaneStream,
        Option<LaneStream>,
        Option<lw::SessionReject>,
    ) {
        let connection = transport
            .connect(listen, limina_tls::SERVER_NAME)
            .await
            .expect("raw connect");
        let session = PeerSession::new(connection, server_peer, listen, true);
        let mut control = session
            .open_lane(StreamKind::Control, &[])
            .await
            .expect("lane 2");
        let mut hello = lwp::session_hello("raw-client", network, 29381);
        hello.protocol_major = major;
        hello.capabilities = caps;
        let frame =
            lwp::encode_wire_message(&lw::WireMessage::SessionHello(hello)).expect("encode hello");
        control.write_raw_frame(&frame).await.expect("write hello");
        let raw = control
            .read_raw_frame()
            .await
            .expect("read hello")
            .expect("hello frame");
        let decoded = decode_handshake_frame(&raw).expect("decode handshake");
        if let lw::WireMessage::SessionReject(reject) = decoded {
            return (session, control, None, Some(reject));
        }
        let lw::WireMessage::SessionHello(server_hello) = decoded else {
            panic!("expected SessionHello");
        };
        assert_eq!(server_hello.network_id, network);
        assert_eq!(server_hello.protocol_major, 1);
        let input = session
            .open_lane(StreamKind::Input, &[])
            .await
            .expect("lane 1");
        let _ = client_identity;
        (session, control, Some(input), None)
    }

    async fn close_code(session: &PeerSession) -> u32 {
        match tokio::time::timeout(Duration::from_secs(5), session.closed())
            .await
            .expect("close timeout")
        {
            quinn::ConnectionError::ApplicationClosed(close) => {
                u32::try_from(close.error_code.into_inner()).expect("close code range")
            }
            other @ (quinn::ConnectionError::VersionMismatch
            | quinn::ConnectionError::TransportError(_)
            | quinn::ConnectionError::ConnectionClosed(_)
            | quinn::ConnectionError::Reset
            | quinn::ConnectionError::TimedOut
            | quinn::ConnectionError::LocallyClosed
            | quinn::ConnectionError::CidsExhausted) => {
                panic!("unexpected close: {other:?}")
            }
        }
    }

    #[tokio::test]
    async fn early_lane2_control_frame_before_lane1_accept_is_consumed() {
        let (mut server, client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let client_peer = client_identity.peer_id();
        let connection = transport
            .connect(server_addr, limina_tls::SERVER_NAME)
            .await
            .expect("raw connect");
        let session = PeerSession::new(connection, server_peer, server_addr, true);
        let mut control = session
            .open_lane(StreamKind::Control, &[])
            .await
            .expect("lane 2");
        let mut hello = lwp::session_hello("raw-client", "net", 29381);
        hello.capabilities = lw::CAP_INPUT_V1;
        let frame =
            lwp::encode_wire_message(&lw::WireMessage::SessionHello(hello)).expect("encode hello");
        control.write_raw_frame(&frame).await.expect("write hello");
        let raw = control
            .read_raw_frame()
            .await
            .expect("read hello")
            .expect("hello frame");
        let decoded = decode_handshake_frame(&raw).expect("decode handshake");
        assert!(matches!(decoded, lw::WireMessage::SessionHello(_)));

        let early = MeshMessage::NetworkMemberPresence {
            network: "net".to_owned(),
            epoch: 1,
            peer: lwp::peer_hex(client_peer),
            away: false,
        };
        let (lane, frame) = lwp::encode_message_frame(&early).expect("encode early");
        assert_eq!(lane, lw::StreamKind::Control);
        control.write_raw_frame(&frame).await.expect("write early");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _input = session
            .open_lane(StreamKind::Input, &[])
            .await
            .expect("lane 1");
        wait_connected(&mut server.events, client_peer).await;
        let received = wait_message(&mut server.events, |message| {
            matches!(message, MeshMessage::NetworkMemberPresence { epoch: 1, .. })
        })
        .await;
        assert!(matches!(
            received,
            MeshMessage::NetworkMemberPresence { epoch: 1, .. }
        ));
        assert!(!session.is_closed());
    }

    #[tokio::test]
    async fn early_lane2_split_frame_survives_concurrent_lane1_open() {
        let (mut server, client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let client_peer = client_identity.peer_id();
        let connection = transport
            .connect(server_addr, limina_tls::SERVER_NAME)
            .await
            .expect("raw connect");
        let session = PeerSession::new(connection, server_peer, server_addr, true);
        let mut control = session
            .open_lane(StreamKind::Control, &[])
            .await
            .expect("lane 2");
        let mut hello = lwp::session_hello("raw-client", "net", 29381);
        hello.capabilities = lw::CAP_INPUT_V1;
        let frame =
            lwp::encode_wire_message(&lw::WireMessage::SessionHello(hello)).expect("encode hello");
        control.write_raw_frame(&frame).await.expect("write hello");
        let _ = control
            .read_raw_frame()
            .await
            .expect("read hello")
            .expect("hello frame");
        let early = MeshMessage::NetworkMemberPresence {
            network: "net".to_owned(),
            epoch: 1,
            peer: lwp::peer_hex(client_peer),
            away: false,
        };
        let (_, early_frame) = lwp::encode_message_frame(&early).expect("encode early");
        let split = early_frame.len() / 2;
        control
            .send
            .write_all(early_frame.get(..split).expect("early prefix"))
            .await
            .expect("write early prefix");
        let _input = session
            .open_lane(StreamKind::Input, &[])
            .await
            .expect("lane 1");
        tokio::time::sleep(Duration::from_millis(30)).await;
        control
            .send
            .write_all(early_frame.get(split..).expect("early suffix"))
            .await
            .expect("write early suffix");
        wait_connected(&mut server.events, client_peer).await;
        let received = wait_message(&mut server.events, |message| {
            matches!(message, MeshMessage::NetworkMemberPresence { epoch: 1, .. })
        })
        .await;
        assert!(matches!(
            received,
            MeshMessage::NetworkMemberPresence { .. }
        ));
        assert!(!session.is_closed());
    }

    #[tokio::test]
    async fn invalid_early_lane2_frame_still_closes_with_protocol_violation() {
        let (_server, _client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let connection = transport
            .connect(server_addr, limina_tls::SERVER_NAME)
            .await
            .expect("raw connect");
        let session = PeerSession::new(connection, server_peer, server_addr, true);
        let mut control = session
            .open_lane(StreamKind::Control, &[])
            .await
            .expect("lane 2");
        let hello = lwp::session_hello("raw-client", "net", 29381);
        let frame =
            lwp::encode_wire_message(&lw::WireMessage::SessionHello(hello)).expect("encode hello");
        control.write_raw_frame(&frame).await.expect("write hello");
        let raw = control
            .read_raw_frame()
            .await
            .expect("read hello")
            .expect("hello frame");
        let decoded = decode_handshake_frame(&raw).expect("decode handshake");
        assert!(matches!(decoded, lw::WireMessage::SessionHello(_)));

        let mut invalid = Vec::new();
        invalid.extend_from_slice(&4u32.to_be_bytes());
        invalid.extend_from_slice(&0xffffu16.to_be_bytes());
        invalid.extend_from_slice(&0u16.to_be_bytes());
        control
            .write_raw_frame(&invalid)
            .await
            .expect("write invalid early");
        assert_eq!(close_code(&session).await, CLOSE_PROTOCOL_VIOLATION);
    }

    #[tokio::test]
    async fn pre_auth_lane_and_datagram_violations_close_with_protocol_violation() {
        let server_dir = tempfile::tempdir().expect("server dir");
        let client_dir = tempfile::tempdir().expect("client dir");
        let server_identity =
            Arc::new(Identity::load_or_create(server_dir.path()).expect("server identity"));
        let client_identity =
            Arc::new(Identity::load_or_create(client_dir.path()).expect("client identity"));
        let server_peer = server_identity.peer_id();
        let client_peer = client_identity.peer_id();
        let server_addr = reserve_udp();
        let mut server = start_node(
            server_dir,
            server_identity.clone(),
            "server",
            "net",
            vec![record(&client_identity, "client", "net", None)],
            server_addr,
        )
        .await;

        let trust: TrustedPeerTable = Arc::new(std::sync::RwLock::new(vec![server_peer]));
        let transport = PeerTransport::bind(
            client_identity.tls(),
            trust,
            "127.0.0.1:0".parse().expect("addr"),
        )
        .expect("client transport");

        // Early Lane 1 before the unique Lane 2 handshake closes 0x05.
        let connection = transport
            .connect(server_addr, limina_tls::SERVER_NAME)
            .await
            .expect("connect early lane");
        let session = PeerSession::new(connection.clone(), server_peer, server_addr, true);
        let (mut send, _recv) = connection.open_bi().await.expect("open early");
        send.write_all(&[0x01, 0x00, 0x00, 0x00])
            .await
            .expect("write early header");
        assert_eq!(close_code(&session).await, CLOSE_PROTOCOL_VIOLATION);

        // Pre-auth datagram closes 0x05.
        let connection = transport
            .connect(server_addr, limina_tls::SERVER_NAME)
            .await
            .expect("connect datagram");
        let session = PeerSession::new(connection, server_peer, server_addr, true);
        let _ = session.send_datagram(&[0x01]);
        assert_eq!(close_code(&session).await, CLOSE_PROTOCOL_VIOLATION);

        // Network mismatch receives SessionReject and closes 0x03.
        let (session, _control, _input, reject) = raw_handshake(
            &transport,
            server_addr,
            &client_identity,
            server_peer,
            "other-net",
            1,
            lw::CAP_INPUT_V1,
        )
        .await;
        let reject = reject.expect("network mismatch reject");
        assert_eq!(reject.code, PeerErrorCode::NetworkMismatch);
        assert_eq!(close_code(&session).await, CLOSE_NETWORK_MISMATCH);

        // A healthy authenticated connection is later replaced by a duplicate
        // Lane 2 open, which closes 0x05.
        let (session, _control, _input, reject) = raw_handshake(
            &transport,
            server_addr,
            &client_identity,
            server_peer,
            "net",
            1,
            lw::CAP_INPUT_V1,
        )
        .await;
        assert!(reject.is_none());
        let _duplicate = session
            .open_lane(StreamKind::Control, &[])
            .await
            .expect("duplicate lane 2");
        assert_eq!(close_code(&session).await, CLOSE_PROTOCOL_VIOLATION);
        let _ = server.events.try_recv();
        let _ = client_peer;
    }

    #[tokio::test]
    async fn reload_revokes_untrusted_peer_with_close_code() {
        let server_dir = tempfile::tempdir().expect("server dir");
        let client_dir = tempfile::tempdir().expect("client dir");
        let server_identity =
            Arc::new(Identity::load_or_create(server_dir.path()).expect("server identity"));
        let client_identity =
            Arc::new(Identity::load_or_create(client_dir.path()).expect("client identity"));
        let server_peer = server_identity.peer_id();
        let client_peer = client_identity.peer_id();
        let server_addr = reserve_udp();
        let server = start_node(
            server_dir,
            server_identity,
            "server",
            "net",
            vec![record(&client_identity, "client", "net", None)],
            server_addr,
        )
        .await;
        let trust: TrustedPeerTable = Arc::new(std::sync::RwLock::new(vec![server_peer]));
        let transport = PeerTransport::bind(
            client_identity.tls(),
            trust,
            "127.0.0.1:0".parse().expect("addr"),
        )
        .expect("client transport");
        let (session, _control, _input, reject) = raw_handshake(
            &transport,
            server_addr,
            &client_identity,
            server_peer,
            "net",
            1,
            lw::CAP_INPUT_V1 | lw::CAP_KEY_REDUNDANT_TAIL | lw::CAP_CALIBRATION_V1,
        )
        .await;
        assert!(reject.is_none());
        server
            .store
            .lock()
            .expect("store")
            .remove_in("net", client_peer)
            .expect("remove peer");
        server.handle.reload();
        assert_eq!(close_code(&session).await, CLOSE_UNTRUSTED_OR_REMOVED);
    }

    fn cbor_uint(out: &mut Vec<u8>, value: u64) {
        if value < 24 {
            out.push(u8::try_from(value).expect("small"));
        } else if value <= 0xff {
            out.push(0x18);
            out.push(u8::try_from(value).expect("u8"));
        } else if value <= 0xffff {
            out.push(0x19);
            out.extend(u16::try_from(value).expect("u16").to_be_bytes());
        } else {
            out.push(0x1a);
            out.extend(u32::try_from(value).expect("u32").to_be_bytes());
        }
    }

    fn cbor_text(out: &mut Vec<u8>, value: &str) {
        let len = u8::try_from(value.len()).expect("short text");
        assert!(len < 24);
        out.push(0x60 + len);
        out.extend_from_slice(value.as_bytes());
    }

    fn crafted_hello_frame(major: u64, caps: u64) -> Vec<u8> {
        let mut body = Vec::new();
        body.push(0xa9);
        cbor_text(&mut body, "protocol_major");
        cbor_uint(&mut body, major);
        cbor_text(&mut body, "protocol_minor");
        cbor_uint(&mut body, 0);
        cbor_text(&mut body, "min_supported_minor");
        cbor_uint(&mut body, 0);
        cbor_text(&mut body, "capabilities");
        cbor_uint(&mut body, caps);
        cbor_text(&mut body, "app_version");
        cbor_text(&mut body, "0.4.0");
        cbor_text(&mut body, "network_id");
        cbor_text(&mut body, "net");
        cbor_text(&mut body, "device_name");
        cbor_text(&mut body, "raw");
        cbor_text(&mut body, "os_kind");
        cbor_text(&mut body, "linux");
        cbor_text(&mut body, "session_port");
        cbor_uint(&mut body, 29381);
        let frame_len = u32::try_from(body.len() + 4).expect("frame len");
        let mut frame = Vec::with_capacity(body.len() + 8);
        frame.extend_from_slice(&frame_len.to_be_bytes());
        frame.extend_from_slice(&lw::MSG_SESSION_HELLO.to_be_bytes());
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(&body);
        frame
    }

    async fn raw_transport_pair() -> (TestNode, Identity, PeerId, SocketAddr, Arc<PeerTransport>) {
        let server_dir = tempfile::tempdir().expect("server dir");
        let client_dir = tempfile::tempdir().expect("client dir");
        let server_identity =
            Arc::new(Identity::load_or_create(server_dir.path()).expect("server id"));
        let client_identity = Identity::load_or_create(client_dir.path()).expect("client id");
        let server_peer = server_identity.peer_id();
        let server_addr = reserve_udp();
        let server = start_node(
            server_dir,
            server_identity,
            "server",
            "net",
            vec![record(&client_identity, "client", "net", None)],
            server_addr,
        )
        .await;
        let trust: TrustedPeerTable = Arc::new(std::sync::RwLock::new(vec![server_peer]));
        let transport = Arc::new(
            PeerTransport::bind(
                client_identity.tls(),
                trust,
                "127.0.0.1:0".parse().expect("client addr"),
            )
            .expect("client transport"),
        );
        (server, client_identity, server_peer, server_addr, transport)
    }

    #[tokio::test]
    async fn unsupported_protocol_major_gets_version_mismatch_reject() {
        let (mut server, _client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let connection = transport
            .connect(server_addr, limina_tls::SERVER_NAME)
            .await
            .expect("connect");
        let session = PeerSession::new(connection, server_peer, server_addr, true);
        let mut control = session
            .open_lane(StreamKind::Control, &[])
            .await
            .expect("lane 2");
        control
            .write_raw_frame(&crafted_hello_frame(2, lw::CAP_INPUT_V1))
            .await
            .expect("write crafted hello");
        let raw = control
            .read_raw_frame()
            .await
            .expect("read reject")
            .expect("reject frame");
        let message = decode_handshake_frame(&raw).expect("decode reject");
        let lw::WireMessage::SessionReject(reject) = message else {
            panic!("expected SessionReject");
        };
        assert_eq!(reject.code, PeerErrorCode::VersionMismatch);
        assert_eq!(close_code(&session).await, CLOSE_VERSION_MISMATCH);
        let failure = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match server.events.recv().await {
                    Some(MeshEvent::HandshakeFailed { error, .. }) => break error,
                    Some(_) => {}
                    None => panic!("mesh events closed"),
                }
            }
        })
        .await
        .expect("handshake failure event");
        assert_eq!(failure.code, PeerErrorCode::VersionMismatch);
        assert_eq!(failure.peer_version.as_deref(), Some("0.4.0"));
    }

    #[tokio::test]
    async fn capability_negotiation_blocks_unadvertised_calibration_frames() {
        let (_server, client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let (session, mut control, _input, reject) = raw_handshake(
            &transport,
            server_addr,
            &client_identity,
            server_peer,
            "net",
            1,
            lw::CAP_INPUT_V1,
        )
        .await;
        assert!(reject.is_none());
        let open = MeshMessage::CalibrationOpen {
            network: "net".to_owned(),
            session: CalibrationSessionId {
                opened_by: session.peer_id(),
                boot: 1,
                counter: 1,
            },
        };
        let (lane, frame) = lwp::encode_message_frame(&open).expect("calibration frame");
        assert_eq!(lane, lw::StreamKind::Control);
        control.write_raw_frame(&frame).await.expect("write frame");
        assert_eq!(close_code(&session).await, CLOSE_PROTOCOL_VIOLATION);
    }

    #[tokio::test]
    async fn direct_file_capability_query_and_messages_round_trip() {
        let (mut server, client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let client_peer = client_identity.peer_id();
        let caps = lw::CAP_INPUT_V1 | lw::CAP_DIRECT_SEND_V1 | lw::CAP_FILES_BULK_V1;
        let (session, mut control, _input, reject) = raw_handshake(
            &transport,
            server_addr,
            &client_identity,
            server_peer,
            "net",
            1,
            caps,
        )
        .await;
        assert!(reject.is_none());
        wait_connected(&mut server.events, client_peer).await;
        assert_eq!(
            server.handle.peer_capabilities(client_peer).await,
            Some(caps)
        );
        assert!(
            server
                .handle
                .peer_supports_capability(client_peer, lw::CAP_DIRECT_SEND_V1)
                .await
        );
        assert!(
            server
                .handle
                .peer_supports_capability(client_peer, lw::CAP_FILES_BULK_V1)
                .await
        );

        let offer = MeshMessage::DirectFileOffer {
            offer: limina_proto::DirectFileOffer {
                offer_id: [0x71; 16],
                origin: client_peer,
                file_summary: limina_proto::FileOfferSummary {
                    entries: 1,
                    total_bytes: 64,
                    skipped_symlinks: 0,
                    preview_names: vec!["a.bin".to_owned()],
                },
            },
        };
        let (lane, frame) = lwp::encode_message_frame(&offer).expect("encode offer");
        assert_eq!(lane, lw::StreamKind::Control);
        control.write_raw_frame(&frame).await.expect("write offer");
        let received = wait_message(&mut server.events, |message| {
            matches!(message, MeshMessage::DirectFileOffer { .. })
        })
        .await;
        assert_eq!(received, offer);

        let decision = MeshMessage::DirectFileDecision {
            decision: limina_proto::DirectFileDecision {
                offer_id: [0x71; 16],
                accepted: false,
                reason: Some("declined".to_owned()),
            },
        };
        server.handle.send(client_peer, decision.clone()).await;
        let raw = tokio::time::timeout(Duration::from_secs(2), control.read_raw_frame())
            .await
            .expect("read decision timeout")
            .expect("read decision")
            .expect("decision frame");
        let decoded = lw::decode_frame(
            lw::StreamKind::Control,
            caps,
            lw::GateState::ActiveNetworkOnly,
            &raw,
        )
        .expect("decode decision");
        assert_eq!(
            decoded.message,
            lwp::to_wire_frame(&decision).expect("wire decision")
        );
        assert!(!session.is_closed());
    }

    #[tokio::test]
    async fn direct_file_offer_origin_mismatch_drops_without_closing() {
        let (mut server, client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let client_peer = client_identity.peer_id();
        let caps = lw::CAP_INPUT_V1 | lw::CAP_DIRECT_SEND_V1;
        let (session, mut control, _input, reject) = raw_handshake(
            &transport,
            server_addr,
            &client_identity,
            server_peer,
            "net",
            1,
            caps,
        )
        .await;
        assert!(reject.is_none());
        wait_connected(&mut server.events, client_peer).await;

        let forged = MeshMessage::DirectFileOffer {
            offer: limina_proto::DirectFileOffer {
                offer_id: [0x73; 16],
                origin: server_peer,
                file_summary: limina_proto::FileOfferSummary {
                    entries: 1,
                    total_bytes: 1,
                    skipped_symlinks: 0,
                    preview_names: Vec::new(),
                },
            },
        };
        let (_, frame) = lwp::encode_message_frame(&forged).expect("encode forged offer");
        control
            .write_raw_frame(&frame)
            .await
            .expect("write forged offer");
        let ping = MeshMessage::Ping { seq: 123 };
        let (_, ping_frame) = lwp::encode_message_frame(&ping).expect("encode ping");
        control
            .write_raw_frame(&ping_frame)
            .await
            .expect("write ping");

        let deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(deadline);
        let mut saw_offer = false;
        loop {
            tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for ping after forged offer"),
                event = server.events.recv() => match event {
                    Some(MeshEvent::Message {
                        message: MeshMessage::Ping { seq: 123 },
                        ..
                    }) => break,
                    Some(MeshEvent::Message {
                        message: MeshMessage::DirectFileOffer { .. },
                        ..
                    }) => {
                        saw_offer = true;
                    }
                    Some(_) => {}
                    None => panic!("mesh events closed"),
                }
            }
        }
        assert!(!saw_offer, "mismatched origin must not be delivered");
        assert!(!session.is_closed());
    }

    #[tokio::test]
    async fn direct_file_decision_delivers_authenticated_sender_for_binding() {
        let (mut server, client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let client_peer = client_identity.peer_id();
        let caps = lw::CAP_INPUT_V1 | lw::CAP_DIRECT_SEND_V1;
        let (session, mut control, _input, reject) = raw_handshake(
            &transport,
            server_addr,
            &client_identity,
            server_peer,
            "net",
            1,
            caps,
        )
        .await;
        assert!(reject.is_none());
        wait_connected(&mut server.events, client_peer).await;

        let sent = limina_proto::DirectFileDecision {
            offer_id: [0x74; 16],
            accepted: false,
            reason: Some("declined".to_owned()),
        };
        let message = MeshMessage::DirectFileDecision {
            decision: sent.clone(),
        };
        let (_, frame) = lwp::encode_message_frame(&message).expect("encode decision");
        control
            .write_raw_frame(&frame)
            .await
            .expect("write decision");
        let deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for direct file decision"),
                event = server.events.recv() => match event {
                    Some(MeshEvent::Message {
                        peer,
                        message: MeshMessage::DirectFileDecision { decision },
                        ..
                    }) => {
                        assert_eq!(peer, client_peer);
                        assert!(decision.validate_for_sender(client_peer, peer));
                        assert!(!decision.validate_for_sender(server_peer, peer));
                        assert_eq!(decision, sent);
                        break;
                    }
                    Some(_) => {}
                    None => panic!("mesh events closed"),
                }
            }
        }
        assert!(!session.is_closed());
    }

    #[tokio::test]
    async fn broadcast_drops_unicast_only_direct_and_locate_messages() {
        let (mut server, client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let client_peer = client_identity.peer_id();
        let caps = lw::CAP_INPUT_V1 | lw::CAP_DIRECT_SEND_V1 | lw::CAP_LOCATE_CURSOR_V1;
        let (session, mut control, _input, reject) = raw_handshake(
            &transport,
            server_addr,
            &client_identity,
            server_peer,
            "net",
            1,
            caps,
        )
        .await;
        assert!(reject.is_none());
        wait_connected(&mut server.events, client_peer).await;

        server
            .handle
            .broadcast(MeshMessage::DirectFileOffer {
                offer: limina_proto::DirectFileOffer {
                    offer_id: [0x75; 16],
                    origin: server_peer,
                    file_summary: limina_proto::FileOfferSummary {
                        entries: 1,
                        total_bytes: 1,
                        skipped_symlinks: 0,
                        preview_names: Vec::new(),
                    },
                },
            })
            .await;
        server
            .handle
            .broadcast(MeshMessage::DirectFileDecision {
                decision: limina_proto::DirectFileDecision {
                    offer_id: [0x75; 16],
                    accepted: false,
                    reason: None,
                },
            })
            .await;
        server.handle.broadcast(MeshMessage::LocateCursor).await;
        server
            .handle
            .send(client_peer, MeshMessage::Ping { seq: 77 })
            .await;
        let raw = tokio::time::timeout(Duration::from_secs(2), control.read_raw_frame())
            .await
            .expect("read ping timeout")
            .expect("read ping")
            .expect("ping frame");
        let decoded = lw::decode_frame(
            lw::StreamKind::Control,
            caps,
            lw::GateState::ActiveNetworkOnly,
            &raw,
        )
        .expect("decode ping");
        assert_eq!(
            decoded.message,
            lw::WireMessage::DiagPing(lw::DiagPing { seq: 77 })
        );
        assert!(!session.is_closed());
    }

    #[tokio::test]
    async fn unadvertised_direct_file_frames_drop_without_closing() {
        let (mut server, client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let client_peer = client_identity.peer_id();
        let caps = lw::CAP_INPUT_V1;
        let (session, mut control, _input, reject) = raw_handshake(
            &transport,
            server_addr,
            &client_identity,
            server_peer,
            "net",
            1,
            caps,
        )
        .await;
        assert!(reject.is_none());
        wait_connected(&mut server.events, client_peer).await;
        assert_eq!(
            server.handle.peer_capabilities(client_peer).await,
            Some(caps)
        );
        assert!(
            !server
                .handle
                .peer_supports_capability(client_peer, lw::CAP_DIRECT_SEND_V1)
                .await
        );

        let offer = MeshMessage::DirectFileOffer {
            offer: limina_proto::DirectFileOffer {
                offer_id: [0x72; 16],
                origin: client_peer,
                file_summary: limina_proto::FileOfferSummary {
                    entries: 1,
                    total_bytes: 1,
                    skipped_symlinks: 0,
                    preview_names: Vec::new(),
                },
            },
        };
        server.handle.send(client_peer, offer.clone()).await;
        server
            .handle
            .send(client_peer, MeshMessage::Ping { seq: 77 })
            .await;
        let raw = tokio::time::timeout(Duration::from_secs(2), control.read_raw_frame())
            .await
            .expect("read ping timeout")
            .expect("read ping")
            .expect("ping frame");
        let decoded = lw::decode_frame(
            lw::StreamKind::Control,
            caps,
            lw::GateState::ActiveNetworkOnly,
            &raw,
        )
        .expect("decode ping");
        assert_eq!(
            decoded.message,
            lw::WireMessage::DiagPing(lw::DiagPing { seq: 77 })
        );

        let (_, offer_frame) = lwp::encode_message_frame(&offer).expect("encode offer frame");
        control
            .write_raw_frame(&offer_frame)
            .await
            .expect("write direct frame");
        let ping = MeshMessage::Ping { seq: 88 };
        let (_, ping_frame) = lwp::encode_message_frame(&ping).expect("encode ping frame");
        control
            .write_raw_frame(&ping_frame)
            .await
            .expect("write ping frame");
        let received = wait_message(&mut server.events, |message| {
            matches!(message, MeshMessage::Ping { seq: 88 })
        })
        .await;
        assert_eq!(received, ping);
        assert!(!session.is_closed());
    }

    #[tokio::test]
    async fn locate_cursor_delivers_when_negotiated_and_helper_sends() {
        let (mut server, client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let client_peer = client_identity.peer_id();
        let caps = lw::CAP_INPUT_V1 | lw::CAP_LOCATE_CURSOR_V1;
        let (session, mut control, _input, reject) = raw_handshake(
            &transport,
            server_addr,
            &client_identity,
            server_peer,
            "net",
            1,
            caps,
        )
        .await;
        assert!(reject.is_none());
        wait_connected(&mut server.events, client_peer).await;
        assert!(
            server
                .handle
                .peer_supports_capability(client_peer, lw::CAP_LOCATE_CURSOR_V1)
                .await
        );

        let locate = MeshMessage::LocateCursor;
        let (lane, frame) = lwp::encode_message_frame(&locate).expect("locate frame");
        assert_eq!(lane, lw::StreamKind::Control);
        control
            .write_raw_frame(&frame)
            .await
            .expect("write locate frame");
        let received = wait_message(&mut server.events, |message| {
            matches!(message, MeshMessage::LocateCursor)
        })
        .await;
        assert_eq!(received, locate);

        server.handle.send_locate_cursor(client_peer).await;
        let raw = tokio::time::timeout(Duration::from_secs(2), control.read_raw_frame())
            .await
            .expect("read locate timeout")
            .expect("read locate")
            .expect("locate frame");
        let decoded = lw::decode_frame(
            lw::StreamKind::Control,
            caps,
            lw::GateState::ActiveNetworkOnly,
            &raw,
        )
        .expect("decode locate");
        assert_eq!(
            decoded.message,
            lw::WireMessage::LocateCursor(lw::LocateCursor)
        );
        assert!(!session.is_closed());
    }

    #[tokio::test]
    async fn unadvertised_locate_cursor_frames_drop_without_closing() {
        let (mut server, client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let client_peer = client_identity.peer_id();
        let caps = lw::CAP_INPUT_V1;
        let (session, mut control, _input, reject) = raw_handshake(
            &transport,
            server_addr,
            &client_identity,
            server_peer,
            "net",
            1,
            caps,
        )
        .await;
        assert!(reject.is_none());
        wait_connected(&mut server.events, client_peer).await;
        assert!(
            !server
                .handle
                .peer_supports_capability(client_peer, lw::CAP_LOCATE_CURSOR_V1)
                .await
        );

        let (_, locate_frame) =
            lwp::encode_message_frame(&MeshMessage::LocateCursor).expect("encode locate frame");
        control
            .write_raw_frame(&locate_frame)
            .await
            .expect("write locate frame");
        let ping = MeshMessage::Ping { seq: 88 };
        let (_, ping_frame) = lwp::encode_message_frame(&ping).expect("encode ping frame");
        control
            .write_raw_frame(&ping_frame)
            .await
            .expect("write ping frame");
        let received = wait_message(&mut server.events, |message| {
            matches!(message, MeshMessage::Ping { seq: 88 })
        })
        .await;
        assert_eq!(received, ping);

        server.handle.send_locate_cursor(client_peer).await;
        server
            .handle
            .send(client_peer, MeshMessage::LocateCursor)
            .await;
        let outbound_ping = MeshMessage::Ping { seq: 77 };
        server.handle.send(client_peer, outbound_ping).await;
        let raw = tokio::time::timeout(Duration::from_secs(2), control.read_raw_frame())
            .await
            .expect("read ping timeout")
            .expect("read ping")
            .expect("ping frame");
        let decoded = lw::decode_frame(
            lw::StreamKind::Control,
            caps,
            lw::GateState::ActiveNetworkOnly,
            &raw,
        )
        .expect("decode ping");
        assert_eq!(
            decoded.message,
            lw::WireMessage::DiagPing(lw::DiagPing { seq: 77 })
        );
        assert!(!session.is_closed());
    }

    #[tokio::test]
    async fn lane3_and_lane4_streams_receive_policy_denied_without_transport_support() {
        let (_server, client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let (session, _control, _input, reject) = raw_handshake(
            &transport,
            server_addr,
            &client_identity,
            server_peer,
            "net",
            1,
            lw::CAP_INPUT_V1 | lw::CAP_KEY_REDUNDANT_TAIL | lw::CAP_CALIBRATION_V1,
        )
        .await;
        assert!(reject.is_none());
        assert!(
            session
                .open_lane(StreamKind::Lane3, &vec![0u8; 4097])
                .await
                .is_err(),
            "oversize lane metadata must be rejected before opening a stream"
        );

        let clipboard_header = lw::ClipboardFetchHeader {
            offer_id: [0x51; 16],
            requested_mime: "text/plain".to_owned(),
            max_bytes: 1024,
            prefetch: false,
        };
        let meta = clipboard_header.encode_meta().expect("clipboard meta");
        let mut lane3 = session
            .open_lane(StreamKind::Lane3, &meta)
            .await
            .expect("open lane 3");
        lane3.finish().expect("finish lane 3");
        let reply = tokio::time::timeout(Duration::from_secs(2), lane3.recv.read_to_end(4096))
            .await
            .expect("lane 3 timeout")
            .expect("lane 3 reply");
        let (decoded, rest) =
            lw::decode_clipboard_reply(&reply, &clipboard_header).expect("decode lane 3");
        assert!(rest.is_empty());
        assert_eq!(
            decoded,
            lw::ClipboardFetchReply::Rejected {
                code: lw::ClipboardRejectCode::PolicyDenied,
                detail: "clipboard streams are not supported by this protocol version".to_owned(),
            }
        );

        let bulk_header = lw::BulkFetchHeader {
            offer_id: [0x52; 16],
            mode: lw::BulkFetchMode::ManifestOnly,
        };
        let meta = bulk_header.encode_meta().expect("bulk meta");
        let mut lane4 = session
            .open_lane(StreamKind::Lane4, &meta)
            .await
            .expect("open lane 4");
        lane4.finish().expect("finish lane 4");
        let reply = tokio::time::timeout(Duration::from_secs(2), lane4.recv.read_to_end(4096))
            .await
            .expect("lane 4 timeout")
            .expect("lane 4 reply");
        let (decoded, rest) = lw::decode_bulk_reply(&reply, &bulk_header).expect("decode lane 4");
        assert!(rest.is_empty());
        assert_eq!(
            decoded,
            lw::BulkFetchReply::Rejected {
                code: lw::BulkRejectCode::PolicyDenied,
                detail: "bulk file streams are not supported by this protocol version".to_owned(),
            }
        );
    }

    #[tokio::test]
    async fn negotiated_lane3_and_lane4_emit_bulk_streams() {
        let (mut server, client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let caps = lw::CAP_INPUT_V1 | lw::CAP_CLIPBOARD_V2 | lw::CAP_FILES_BULK_V1;
        let (session, _control, _input, reject) = raw_handshake(
            &transport,
            server_addr,
            &client_identity,
            server_peer,
            "net",
            1,
            caps,
        )
        .await;
        assert!(reject.is_none());
        assert!(
            session
                .open_lane(StreamKind::Lane3, &vec![0u8; 4097])
                .await
                .is_err(),
            "oversize lane metadata must be rejected before opening a stream"
        );

        let clipboard_header = lw::ClipboardFetchHeader {
            offer_id: [0x61; 16],
            requested_mime: "text/plain".to_owned(),
            max_bytes: 1024,
            prefetch: false,
        };
        let meta = clipboard_header.encode_meta().expect("clipboard meta");
        let mut lane3 = session
            .open_lane(StreamKind::Lane3, &meta)
            .await
            .expect("open lane 3");
        lane3.finish().expect("finish lane 3");
        let incoming = wait_incoming_bulk(&mut server.events, 3).await;
        assert_eq!(incoming.1, clipboard_header.offer_id);
        assert_eq!(incoming.2, meta);
        let reply = lw::encode_clipboard_reply(
            &lw::ClipboardFetchReply::Ok { total_bytes: 0 },
            &clipboard_header,
        )
        .expect("encode clipboard reply");
        incoming
            .3
            .write_all(&reply)
            .await
            .expect("write clipboard reply");
        incoming
            .3
            .finish_send()
            .await
            .expect("finish clipboard reply");
        let raw = tokio::time::timeout(Duration::from_secs(2), lane3.recv.read_to_end(4096))
            .await
            .expect("lane 3 timeout")
            .expect("lane 3 reply");
        assert_eq!(raw, reply);

        let bulk_header = lw::BulkFetchHeader {
            offer_id: [0x62; 16],
            mode: lw::BulkFetchMode::ManifestOnly,
        };
        let meta = bulk_header.encode_meta().expect("bulk meta");
        let mut lane4 = session
            .open_lane(StreamKind::Lane4, &meta)
            .await
            .expect("open lane 4");
        lane4.finish().expect("finish lane 4");
        let incoming = wait_incoming_bulk(&mut server.events, 4).await;
        assert_eq!(incoming.1, bulk_header.offer_id);
        let reply = lw::encode_bulk_reply(
            &lw::BulkFetchReply::Rejected {
                code: lw::BulkRejectCode::NoSubscriber,
                detail: "none".to_owned(),
            },
            &bulk_header,
        )
        .expect("encode bulk reply");
        incoming
            .3
            .write_all(&reply)
            .await
            .expect("write bulk reply");
        incoming.3.finish_send().await.expect("finish bulk reply");
        let raw = tokio::time::timeout(Duration::from_secs(2), lane4.recv.read_to_end(4096))
            .await
            .expect("lane 4 timeout")
            .expect("lane 4 reply");
        assert_eq!(raw, reply);
    }

    #[tokio::test]
    async fn bulk_lane_quota_is_per_session() {
        let server_dir = tempfile::tempdir().expect("server dir");
        let a_dir = tempfile::tempdir().expect("a dir");
        let b_dir = tempfile::tempdir().expect("b dir");
        let server_identity =
            Arc::new(Identity::load_or_create(server_dir.path()).expect("server id"));
        let a_identity = Arc::new(Identity::load_or_create(a_dir.path()).expect("a id"));
        let b_identity = Arc::new(Identity::load_or_create(b_dir.path()).expect("b id"));
        let server_peer = server_identity.peer_id();
        let a_peer = a_identity.peer_id();
        let server_addr = reserve_udp();
        let mut server = start_node(
            server_dir,
            server_identity,
            "server",
            "net",
            vec![
                record(&a_identity, "a", "net", None),
                record(&b_identity, "b", "net", None),
            ],
            server_addr,
        )
        .await;
        let trust_a: TrustedPeerTable = Arc::new(std::sync::RwLock::new(vec![server_peer]));
        let transport_a = PeerTransport::bind(
            a_identity.tls(),
            trust_a,
            "127.0.0.1:0".parse().expect("a addr"),
        )
        .expect("a transport");
        let trust_b: TrustedPeerTable = Arc::new(std::sync::RwLock::new(vec![server_peer]));
        let transport_b = PeerTransport::bind(
            b_identity.tls(),
            trust_b,
            "127.0.0.1:0".parse().expect("b addr"),
        )
        .expect("b transport");
        let caps = lw::CAP_INPUT_V1 | lw::CAP_CLIPBOARD_V2 | lw::CAP_FILES_BULK_V1;
        let (session_a, _control_a, _input_a, reject) = raw_handshake(
            &transport_a,
            server_addr,
            &a_identity,
            server_peer,
            "net",
            1,
            caps,
        )
        .await;
        assert!(reject.is_none());
        let (session_b, _control_b, _input_b, reject) = raw_handshake(
            &transport_b,
            server_addr,
            &b_identity,
            server_peer,
            "net",
            1,
            caps,
        )
        .await;
        assert!(reject.is_none());
        let header = lw::ClipboardFetchHeader {
            offer_id: [0x71; 16],
            requested_mime: "text/plain".to_owned(),
            max_bytes: 1024,
            prefetch: false,
        };
        let meta = header.encode_meta().expect("clipboard meta");
        let mut held = Vec::new();
        for _ in 0..MAX_LANE3_STREAMS_PER_PEER {
            let mut lane = session_a
                .open_lane(StreamKind::Lane3, &meta)
                .await
                .expect("open lane 3");
            lane.finish().expect("finish lane 3");
            let incoming = wait_incoming_bulk(&mut server.events, 3).await;
            assert_eq!(incoming.1, header.offer_id);
            held.push(incoming.3);
        }
        assert!(
            server
                .handle
                .open_bulk_stream(a_peer, 3, meta.clone())
                .await
                .is_err(),
            "outbound Lane 3 opens must share the same per-peer quota as inbound streams"
        );
        let mut overflow = session_a
            .open_lane(StreamKind::Lane3, &meta)
            .await
            .expect("open overflow stream");
        overflow.finish().expect("finish overflow stream");
        let reset = tokio::time::timeout(Duration::from_secs(2), overflow.recv.read_to_end(16))
            .await
            .expect("overflow stream reset timeout")
            .is_err();
        assert!(reset, "overflow stream on full lane must be reset");

        let mut lane_b = session_b
            .open_lane(StreamKind::Lane3, &meta)
            .await
            .expect("open peer b lane");
        lane_b.finish().expect("finish peer b lane");
        let incoming_b = wait_incoming_bulk(&mut server.events, 3).await;
        assert_eq!(incoming_b.1, header.offer_id);
        drop(held);
    }

    async fn wait_incoming_bulk(
        events: &mut mpsc::Receiver<MeshEvent>,
        expected_lane: u8,
    ) -> ([u8; 16], [u8; 16], Vec<u8>, crate::transport::BulkStream) {
        let deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for IncomingBulk lane {expected_lane}"),
                event = events.recv() => match event {
                    Some(MeshEvent::IncomingBulk {
                        lane,
                        offer_id,
                        meta,
                        stream,
                        ..
                    }) if lane == expected_lane => return (offer_id, offer_id, meta, stream),
                    Some(_) => {}
                    None => panic!("mesh events closed"),
                },
            }
        }
    }

    #[tokio::test]
    async fn connection_migration_reports_authenticated_address_change() {
        let (mut server, client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let client_peer = client_identity.peer_id();
        let (session, _control, _input, reject) = raw_handshake(
            &transport,
            server_addr,
            &client_identity,
            server_peer,
            "net",
            1,
            lw::CAP_INPUT_V1 | lw::CAP_KEY_REDUNDANT_TAIL | lw::CAP_CALIBRATION_V1,
        )
        .await;
        assert!(reject.is_none());
        wait_connected(&mut server.events, client_peer).await;
        transport
            .rebind_client_for_test()
            .expect("rebind client endpoint");
        let deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => panic!("migration address change not reported"),
                event = server.events.recv() => match event {
                    Some(MeshEvent::AddressChanged { peer, address, .. }) if peer == client_peer => {
                        assert_ne!(address.port(), 0);
                        break;
                    }
                    Some(_) => {}
                    None => panic!("events closed"),
                }
            }
        }
        drop(session);
    }

    #[tokio::test]
    async fn explicit_disconnect_emits_disconnected_once_and_closes_normally() {
        let (mut server, client_identity, server_peer, server_addr, transport) =
            raw_transport_pair().await;
        let client_peer = client_identity.peer_id();
        let (session, _control, _input, reject) = raw_handshake(
            &transport,
            server_addr,
            &client_identity,
            server_peer,
            "net",
            1,
            lw::CAP_INPUT_V1,
        )
        .await;
        assert!(reject.is_none());
        wait_connected(&mut server.events, client_peer).await;
        server.handle.disconnect(client_peer);
        let disconnected = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match server.events.recv().await {
                    Some(MeshEvent::Disconnected { peer, .. }) if peer == client_peer => {
                        return true;
                    }
                    Some(_) => {}
                    None => return false,
                }
            }
        })
        .await
        .expect("disconnect event timeout");
        assert!(disconnected, "explicit disconnect must emit Disconnected");
        assert_eq!(close_code(&session).await, CLOSE_NORMAL);
    }
}

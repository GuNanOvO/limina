#![deny(
    missing_docs,
    unsafe_op_in_unsafe_fn,
    clippy::multiple_unsafe_ops_per_block,
    clippy::undocumented_unsafe_blocks,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

//! QUIC transport abstraction and socket/port fallback helpers.
//!
//! `quinn` types stay inside this module; session and node code only see
//! `PeerTransport`, `PeerSession`, and `LaneStream`.

use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use limina_proto::PeerId;
use limina_tls::{ALPN_PROTOCOL, TlsIdentity, TrustedPeerTable};
use quinn::crypto::rustls::HandshakeData;
use quinn::rustls::pki_types::CertificateDer;
use quinn::{
    Connection, ConnectionError, Endpoint, EndpointConfig, TokioRuntime, TransportConfig, VarInt,
};

use crate::protocol::MeshError;

/// Default mesh listen port.
pub const MESH_PORT: u16 = 29381;
/// Default pairing listen port.
pub const DEFAULT_PAIR_PORT: u16 = 29382;
/// Default LAN discovery listen port. Never used as a fallback port.
pub const DISCOVERY_PORT: u16 = 29383;
/// Fallback ports tried after the default mesh/pairing port is unavailable.
pub const PORT_FALLBACK_SLOTS: [u16; 7] = [29384, 29385, 29386, 29387, 29388, 29389, 29390];

/// QUIC application close codes.
pub const CLOSE_NORMAL: u32 = 0x00;
/// A duplicate connection was replaced by the deterministic winner.
pub const CLOSE_DUPLICATE_REPLACED: u32 = 0x01;
/// The peer is no longer in the trusted member table.
pub const CLOSE_UNTRUSTED_OR_REMOVED: u32 = 0x02;
/// Session hello network id mismatch.
pub const CLOSE_NETWORK_MISMATCH: u32 = 0x03;
/// Session hello protocol version mismatch.
pub const CLOSE_VERSION_MISMATCH: u32 = 0x04;
/// Auth/L1 protocol violation or pre-auth lane/datagram violation.
pub const CLOSE_PROTOCOL_VIOLATION: u32 = 0x05;
/// Stream gate closed (lock/sleep/away/network switch/UAC gate).
pub const CLOSE_GATE_CLOSED: u32 = 0x06;
/// Stream cancelled by the user or peer write pipe closed.
pub const CLOSE_USER_CANCELLED: u32 = 0x07;
/// Concurrency/quota/size limit exceeded.
pub const CLOSE_QUOTA_OR_SPACE: u32 = 0x08;
/// Local policy denied the stream (e.g. clipboard mode).
pub const CLOSE_POLICY_DENIED: u32 = 0x09;

/// Maximum encoded Lane 1/2 frame including its 4-byte length prefix.
pub(crate) const MAX_FRAME_BYTES: usize = 512 * 1024 + 8;
const MAX_STREAM_META: usize = 4096;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const DATAGRAM_BUFFER: usize = 64 * 1024;
const STREAM_RECEIVE_WINDOW: u32 = 2 * 1024 * 1024;
const CONNECTION_RECEIVE_WINDOW: u32 = 8 * 1024 * 1024;
const CONNECTION_SEND_WINDOW: u64 = 8 * 1024 * 1024;
const INITIAL_MTU: u16 = 1200;
const MTU_UPPER_BOUND: u16 = 1452;
const MAX_BIDI_STREAMS: u32 = 32;
const KEEPALIVE_INTERVAL: Duration = Duration::from_millis(500);
const IDLE_TIMEOUT: Duration = Duration::from_secs(6);
pub(crate) const LANE4_SAMPLE_INTERVAL: Duration = Duration::from_millis(200);
const LANE4_RTT_BASE_WINDOW: Duration = Duration::from_secs(60);
const LANE4_RTT_CONGESTION_MS: f64 = 15.0;
const LANE4_RTT_RECOVERY_MS: f64 = 7.5;
const LANE4_MIN_LIMIT_BPS: f64 = 256.0 * 1024.0;
const LANE4_REDUCE_COOLDOWN: Duration = Duration::from_millis(500);
const LANE4_RECOVERY_STEP: Duration = Duration::from_millis(100);
const LANE4_RECOVERY_GAIN: f64 = 0.10;
const LANE4_RECOVERY_FLOOR_BPS: f64 = 128.0 * 1024.0;
const LANE4_MEASURE_WINDOW: Duration = Duration::from_secs(1);
const LANE4_MIN_ACTIVE_WINDOW: Duration = Duration::from_millis(200);
const LANE4_MIN_REDUCE_WINDOW: Duration = Duration::from_millis(400);
const LANE4_PEAK_IDLE_AFTER: Duration = Duration::from_secs(2);
const LANE4_PEAK_IDLE_DECAY: f64 = 0.85;
pub(crate) const AUX_HEADER_LIMIT: usize = 16;

/// Candidate listen ports for a default port: the default followed by
/// `29384..=29390`, never including the discovery port.
pub fn port_candidates(default_port: u16) -> Vec<u16> {
    let mut ports = Vec::with_capacity(1 + PORT_FALLBACK_SLOTS.len());
    ports.push(default_port);
    for port in PORT_FALLBACK_SLOTS {
        if port != default_port {
            ports.push(port);
        }
    }
    ports
}

/// Return true when a bind error means this port should be skipped under the
/// cross-platform fallback policy (`AddrInUse`, plus `PermissionDenied` on
/// Windows Hyper-V/WSL2 reserved port ranges).
pub fn is_port_unavailable(error: &std::io::Error) -> bool {
    is_port_unavailable_with(cfg!(target_os = "windows"), error)
}

pub(crate) fn is_port_unavailable_with(windows: bool, error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::AddrInUse)
        || (windows && matches!(error.kind(), std::io::ErrorKind::PermissionDenied))
}

pub(crate) struct BoundSocket<T> {
    pub(crate) socket: T,
    pub(crate) port: u16,
    pub(crate) fallback_from: Option<u16>,
}

/// Bind using the default-port fallback policy, parameterized by the binder so
/// unavailable-port handling can be tested without relying on host ports.
pub(crate) fn bind_with_fallback<T, F>(
    address: SocketAddr,
    default_port: u16,
    windows: bool,
    mut binder: F,
) -> std::io::Result<BoundSocket<T>>
where
    F: FnMut(SocketAddr) -> std::io::Result<(T, u16)>,
{
    if address.port() != default_port {
        let (socket, port) = binder(address)?;
        return Ok(BoundSocket {
            socket,
            port,
            fallback_from: None,
        });
    }
    let mut last_unavailable = None;
    for port in port_candidates(default_port) {
        let candidate = SocketAddr::new(address.ip(), port);
        match binder(candidate) {
            Ok((socket, actual)) => {
                return Ok(BoundSocket {
                    socket,
                    port: actual,
                    fallback_from: (actual != default_port).then_some(default_port),
                });
            }
            Err(error) if is_port_unavailable_with(windows, &error) => {
                last_unavailable = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    let fallback = SocketAddr::new(address.ip(), 0);
    match binder(fallback) {
        Ok((socket, actual)) => Ok(BoundSocket {
            socket,
            port: actual,
            fallback_from: Some(default_port),
        }),
        Err(error) => Err(last_unavailable.unwrap_or(error)),
    }
}

fn domain(address: SocketAddr) -> socket2::Domain {
    if address.is_ipv4() {
        socket2::Domain::IPV4
    } else {
        socket2::Domain::IPV6
    }
}

fn bind_udp_socket_exact(address: SocketAddr) -> std::io::Result<(UdpSocket, u16)> {
    let socket = socket2::Socket::new(domain(address), socket2::Type::DGRAM, None)?;
    if address.ip() == IpAddr::V6(Ipv6Addr::UNSPECIFIED) {
        socket.set_only_v6(false)?;
    }
    #[cfg(target_os = "windows")]
    winsock::configure_socket(&socket)?;
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    let local = socket.local_addr()?;
    let port = local
        .as_socket()
        .map(|addr| addr.port())
        .unwrap_or(address.port());
    let socket: UdpSocket = socket.into();
    #[cfg(target_os = "windows")]
    winsock::disable_udp_connreset(&socket);
    Ok((socket, port))
}

fn bind_quic_candidate<T, F>(address: SocketAddr, mut bind: F) -> std::io::Result<(T, u16)>
where
    F: FnMut(SocketAddr) -> std::io::Result<(T, u16)>,
{
    if address.ip() == IpAddr::V6(Ipv6Addr::UNSPECIFIED) {
        match bind(address) {
            Ok(bound) => Ok(bound),
            Err(v6_error) => {
                if !ipv4_fallback_allowed(&v6_error) {
                    return Err(v6_error);
                }
                let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), address.port());
                match bind(v4) {
                    Ok(bound) => Ok(bound),
                    Err(v4_error) => {
                        if is_port_unavailable(&v4_error) {
                            Err(v4_error)
                        } else {
                            Err(v6_error)
                        }
                    }
                }
            }
        }
    } else {
        bind(address)
    }
}

fn ipv4_fallback_allowed(error: &std::io::Error) -> bool {
    !is_port_unavailable(error) && error.kind() != std::io::ErrorKind::PermissionDenied
}

/// Bind the server QUIC socket with the default port fallback policy.
pub(crate) fn bind_quic_socket(address: SocketAddr) -> std::io::Result<BoundSocket<UdpSocket>> {
    bind_with_fallback(address, MESH_PORT, cfg!(target_os = "windows"), |address| {
        bind_quic_candidate(address, bind_udp_socket_exact)
    })
}

fn transport_config() -> Result<Arc<TransportConfig>, MeshError> {
    let mut mtu = quinn::MtuDiscoveryConfig::default();
    mtu.upper_bound(MTU_UPPER_BOUND);
    let idle = quinn::IdleTimeout::try_from(IDLE_TIMEOUT)
        .map_err(|err| MeshError::Protocol(format!("invalid idle timeout: {err}")))?;
    let mut config = TransportConfig::default();
    config
        .initial_mtu(INITIAL_MTU)
        .min_mtu(INITIAL_MTU)
        .mtu_discovery_config(Some(mtu))
        .send_window(CONNECTION_SEND_WINDOW)
        .receive_window(VarInt::from_u32(CONNECTION_RECEIVE_WINDOW))
        .stream_receive_window(VarInt::from_u32(STREAM_RECEIVE_WINDOW))
        .max_concurrent_bidi_streams(VarInt::from_u32(MAX_BIDI_STREAMS))
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .keep_alive_interval(Some(KEEPALIVE_INTERVAL))
        .max_idle_timeout(Some(idle))
        .datagram_receive_buffer_size(Some(DATAGRAM_BUFFER))
        .datagram_send_buffer_size(DATAGRAM_BUFFER);
    Ok(Arc::new(config))
}

fn connection_error(error: impl std::fmt::Display) -> MeshError {
    MeshError::Protocol(format!("QUIC: {error}"))
}

fn stream_read_error(error: quinn::ReadExactError) -> MeshError {
    match error {
        quinn::ReadExactError::FinishedEarly(bytes) => {
            MeshError::Protocol(format!("QUIC stream ended early after {bytes} bytes"))
        }
        quinn::ReadExactError::ReadError(error) => stream_read_some_error(error),
    }
}

fn stream_read_some_error(error: quinn::ReadError) -> MeshError {
    match error {
        quinn::ReadError::ConnectionLost(_) => MeshError::Io(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "QUIC connection closed",
        )),
        error @ (quinn::ReadError::Reset(_)
        | quinn::ReadError::ClosedStream
        | quinn::ReadError::IllegalOrderedRead
        | quinn::ReadError::ZeroRttRejected) => {
            MeshError::Protocol(format!("QUIC stream reset: {error}"))
        }
    }
}

fn stream_write_error(error: quinn::WriteError) -> MeshError {
    match error {
        quinn::WriteError::ConnectionLost(_) => MeshError::Io(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "QUIC connection closed",
        )),
        error @ (quinn::WriteError::Stopped(_)
        | quinn::WriteError::ClosedStream
        | quinn::WriteError::ZeroRttRejected) => {
            MeshError::Protocol(format!("QUIC stream write failed: {error}"))
        }
    }
}

fn validate_alpn(connection: &Connection) -> Result<(), MeshError> {
    let Some(data) = connection.handshake_data() else {
        return Err(MeshError::Protocol(
            "QUIC handshake data unavailable".into(),
        ));
    };
    let Ok(data) = data.downcast::<HandshakeData>() else {
        return Err(MeshError::Protocol(
            "QUIC handshake data type mismatch".into(),
        ));
    };
    if data.protocol.as_deref() != Some(ALPN_PROTOCOL) {
        return Err(MeshError::Protocol("ALPN mismatch".into()));
    }
    Ok(())
}

/// Authenticated peer certificate -> stable `PeerId`; also verifies it is a
/// self-signed Ed25519 Limina certificate.
pub(crate) fn peer_id_from_connection(connection: &Connection) -> Result<PeerId, MeshError> {
    let identity = connection
        .peer_identity()
        .ok_or_else(|| MeshError::Protocol("peer certificate unavailable".into()))?;
    let certs = identity
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| MeshError::Protocol("peer certificate type mismatch".into()))?;
    let cert = certs
        .first()
        .ok_or_else(|| MeshError::Protocol("empty peer certificate chain".into()))?;
    let (peer, _) = limina_tls::verify_self_signed_ed25519_cert(cert.as_ref())?;
    Ok(peer)
}

/// Owns the listening endpoint and per-family client endpoints.
pub(crate) struct PeerTransport {
    endpoint: Endpoint,
    client_config: quinn::ClientConfig,
    client_v4: Mutex<Option<Endpoint>>,
    client_v6: Mutex<Option<Endpoint>>,
    runtime: Arc<dyn quinn::Runtime>,
    local_addr: SocketAddr,
    port_fallback_from: Option<u16>,
}

impl PeerTransport {
    /// Bind the listening QUIC endpoint, using port fallback for the default
    /// mesh port and no fallback for any custom port.
    pub(crate) fn bind(
        identity: &TlsIdentity,
        trust: TrustedPeerTable,
        listen: SocketAddr,
    ) -> Result<Self, MeshError> {
        let rustls_server = limina_tls::server_config_with_trust(identity, trust.clone())?;
        let server_crypto = quinn::crypto::rustls::QuicServerConfig::try_from(rustls_server)
            .map_err(connection_error)?;
        let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(server_crypto));
        server_config
            .transport_config(transport_config()?)
            .migration(true);

        let rustls_client = limina_tls::client_config_with_trust(identity, trust)?;
        let client_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(rustls_client)
            .map_err(connection_error)?;
        let mut client_config = quinn::ClientConfig::new(Arc::new(client_crypto));
        client_config.transport_config(transport_config()?);

        let bound = bind_quic_socket(listen)?;
        let runtime: Arc<dyn quinn::Runtime> = Arc::new(TokioRuntime);
        let endpoint = Endpoint::new(
            EndpointConfig::default(),
            Some(server_config),
            bound.socket,
            runtime.clone(),
        )?;
        let local_addr = endpoint.local_addr()?;
        debug_assert_eq!(bound.port, local_addr.port());
        Ok(Self {
            endpoint,
            client_config,
            client_v4: Mutex::new(None),
            client_v6: Mutex::new(None),
            runtime,
            local_addr,
            port_fallback_from: bound.fallback_from,
        })
    }

    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub(crate) fn port_fallback_from(&self) -> Option<u16> {
        self.port_fallback_from
    }

    fn client_endpoint(&self, ipv6: bool) -> Result<Endpoint, MeshError> {
        let slot = if ipv6 {
            &self.client_v6
        } else {
            &self.client_v4
        };
        let mut guard = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(endpoint) = guard.as_ref() {
            return Ok(endpoint.clone());
        }
        let address: SocketAddr = if ipv6 {
            "[::]:0"
                .parse()
                .map_err(|_| MeshError::Protocol("invalid IPv6 client bind address".into()))?
        } else {
            "0.0.0.0:0"
                .parse()
                .map_err(|_| MeshError::Protocol("invalid IPv4 client bind address".into()))?
        };
        let (socket, _) = bind_udp_socket_exact(address)?;
        let endpoint = Endpoint::new(
            EndpointConfig::default(),
            None,
            socket,
            self.runtime.clone(),
        )?;
        *guard = Some(endpoint.clone());
        Ok(endpoint)
    }

    #[cfg(test)]
    pub(crate) fn rebind_client_for_test(&self) -> std::io::Result<()> {
        let endpoint = self
            .client_endpoint(false)
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        let (socket, _) =
            bind_udp_socket_exact(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))?;
        endpoint.rebind(socket)
    }

    /// Dial a peer. Uses a client endpoint matching the target address family.
    pub(crate) async fn connect(
        &self,
        address: SocketAddr,
        server_name: &str,
    ) -> Result<Connection, MeshError> {
        let endpoint = self.client_endpoint(address.is_ipv6())?;
        let connecting = endpoint
            .connect_with(self.client_config.clone(), address, server_name)
            .map_err(connection_error)?;
        let connection = tokio::time::timeout(HANDSHAKE_TIMEOUT, connecting)
            .await
            .map_err(|_| MeshError::Protocol("QUIC connect timed out".into()))?
            .map_err(connection_error)?;
        validate_alpn(&connection)?;
        Ok(connection)
    }

    /// Begin accepting the next inbound QUIC connection without blocking on
    /// its TLS handshake; the caller can complete it in a per-connection task.
    pub(crate) async fn accept_incoming(
        &self,
        refresh_trust: impl FnOnce(),
    ) -> Result<IncomingPeer, MeshError> {
        let incoming = self.endpoint.accept().await.ok_or_else(|| {
            MeshError::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "QUIC endpoint closed",
            ))
        })?;
        let remote = incoming.remote_address();
        refresh_trust();
        let connecting = incoming.accept().map_err(connection_error)?;
        Ok(IncomingPeer {
            connecting,
            remote_addr: remote,
        })
    }

    /// Accept the next QUIC connection and finish its handshake.
    #[cfg(test)]
    pub(crate) async fn accept(
        &self,
        refresh_trust: impl FnOnce(),
    ) -> Result<(Connection, SocketAddr), MeshError> {
        let incoming = self.accept_incoming(refresh_trust).await?;
        incoming.complete(HANDSHAKE_TIMEOUT).await
    }
}

/// Pending inbound QUIC handshake; complete in a spawned task.
pub(crate) struct IncomingPeer {
    connecting: quinn::Connecting,
    remote_addr: SocketAddr,
}

impl IncomingPeer {
    pub(crate) async fn complete(
        self,
        timeout: Duration,
    ) -> Result<(Connection, SocketAddr), MeshError> {
        let connection = tokio::time::timeout(timeout, self.connecting)
            .await
            .map_err(|_| MeshError::Protocol("QUIC accept timed out".into()))?
            .map_err(connection_error)?;
        validate_alpn(&connection)?;
        Ok((connection, self.remote_addr))
    }
}

/// Stream header kinds (Lane0 is datagram-only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamKind {
    Input,
    Control,
    Lane3,
    Lane4,
    Unknown(u8),
}

impl StreamKind {
    pub(crate) fn from_byte(byte: u8) -> Self {
        match byte {
            0x01 => Self::Input,
            0x02 => Self::Control,
            0x03 => Self::Lane3,
            0x04 => Self::Lane4,
            other => Self::Unknown(other),
        }
    }

    pub(crate) const fn to_byte(self) -> u8 {
        match self {
            Self::Input => 0x01,
            Self::Control => 0x02,
            Self::Lane3 => 0x03,
            Self::Lane4 => 0x04,
            Self::Unknown(other) => other,
        }
    }

    pub(crate) const fn priority(self) -> i32 {
        match self {
            Self::Input => 100,
            Self::Control => 10,
            Self::Lane3 => 0,
            Self::Lane4 => -100,
            Self::Unknown(_) => 0,
        }
    }
}

pub(crate) struct LaneStream {
    pub(crate) send: quinn::SendStream,
    pub(crate) recv: quinn::RecvStream,
}

impl LaneStream {
    pub(crate) fn split(self) -> (LaneWriter, LaneReader) {
        (
            LaneWriter { send: self.send },
            LaneReader { recv: self.recv },
        )
    }

    pub(crate) async fn write_raw_frame(&mut self, frame: &[u8]) -> Result<(), MeshError> {
        write_raw_frame(&mut self.send, frame).await
    }

    #[cfg(test)]
    pub(crate) async fn read_raw_frame(&mut self) -> Result<Option<Vec<u8>>, MeshError> {
        let mut state = FrameReadState::default();
        self.read_raw_frame_incremental(&mut state).await
    }

    /// Incrementally read one length-prefixed frame. `read_chunk` is
    /// cancel-safe and all partial bytes stay in `state`, so this future may be
    /// polled inside `tokio::select!` without losing stream framing.
    pub(crate) async fn read_raw_frame_incremental(
        &mut self,
        state: &mut FrameReadState,
    ) -> Result<Option<Vec<u8>>, MeshError> {
        read_raw_frame_incremental(&mut self.recv, state).await
    }

    pub(crate) fn finish(&mut self) -> Result<(), MeshError> {
        self.send.finish().map_err(connection_error)
    }

    pub(crate) fn reset(&mut self, code: u32) {
        let _ = self.send.reset(VarInt::from_u32(code));
    }

    pub(crate) fn abort(&mut self, code: u32) {
        self.reset(code);
        let _ = self.recv.stop(VarInt::from_u32(code));
    }

    pub(crate) fn set_priority(&mut self, kind: StreamKind) -> Result<(), MeshError> {
        self.send
            .set_priority(kind.priority())
            .map_err(connection_error)
    }
}

/// Outbound half of a bidirectional lane stream.
pub(crate) struct LaneWriter {
    pub(crate) send: quinn::SendStream,
}

impl LaneWriter {
    pub(crate) async fn write_raw_frame(&mut self, frame: &[u8]) -> Result<(), MeshError> {
        write_raw_frame(&mut self.send, frame).await
    }

    pub(crate) fn finish(&mut self) -> Result<(), MeshError> {
        self.send.finish().map_err(connection_error)
    }

    pub(crate) async fn write_all(&mut self, bytes: &[u8]) -> Result<(), MeshError> {
        self.send.write_all(bytes).await.map_err(stream_write_error)
    }

    pub(crate) fn reset(&mut self, code: u32) {
        let _ = self.send.reset(VarInt::from_u32(code));
    }
}

/// Inbound half of a bidirectional lane stream.
pub(crate) struct LaneReader {
    pub(crate) recv: quinn::RecvStream,
}

impl LaneReader {
    pub(crate) async fn read_raw_frame_incremental(
        &mut self,
        state: &mut FrameReadState,
    ) -> Result<Option<Vec<u8>>, MeshError> {
        read_raw_frame_incremental(&mut self.recv, state).await
    }

    pub(crate) async fn read(&mut self, buf: &mut [u8]) -> Result<Option<usize>, MeshError> {
        self.recv.read(buf).await.map_err(stream_read_some_error)
    }

    pub(crate) async fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), MeshError> {
        self.recv.read_exact(buf).await.map_err(stream_read_error)
    }

    pub(crate) fn stop(&mut self, code: u32) {
        let _ = self.recv.stop(VarInt::from_u32(code));
    }
}

/// Opaque bidirectional lane stream handed to node-side bulk services.
#[derive(Clone)]
pub struct BulkStream {
    send: Arc<tokio::sync::Mutex<LaneWriter>>,
    recv: Arc<tokio::sync::Mutex<LaneReader>>,
    _keepalive: Arc<Vec<tokio::sync::OwnedSemaphorePermit>>,
    capabilities: u64,
    rate_limiter: Option<Arc<Lane4RateLimiter>>,
}

impl std::fmt::Debug for BulkStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BulkStream").finish_non_exhaustive()
    }
}

impl BulkStream {
    pub(crate) fn from_lane(
        stream: LaneStream,
        keepalive: Vec<tokio::sync::OwnedSemaphorePermit>,
        capabilities: u64,
        rate_limiter: Option<Arc<Lane4RateLimiter>>,
    ) -> Self {
        let (send, recv) = stream.split();
        Self {
            send: Arc::new(tokio::sync::Mutex::new(send)),
            recv: Arc::new(tokio::sync::Mutex::new(recv)),
            _keepalive: Arc::new(keepalive),
            capabilities,
            rate_limiter,
        }
    }

    /// Negotiated LWP capability bits for the owning session.
    pub fn capabilities(&self) -> u64 {
        self.capabilities
    }

    /// Write bytes into the stream send direction.
    pub async fn write_all(&self, bytes: &[u8]) -> Result<(), MeshError> {
        if let Some(limiter) = &self.rate_limiter {
            limiter.acquire(bytes.len()).await?;
        }
        let result = {
            let mut send = self.send.lock().await;
            send.write_all(bytes).await
        };
        if result.is_ok()
            && let Some(limiter) = &self.rate_limiter
        {
            limiter.record_sent(bytes.len());
        }
        result
    }

    /// Read up to `buf.len()` bytes, returning `None` at stream end.
    pub async fn read(&self, buf: &mut [u8]) -> Result<Option<usize>, MeshError> {
        let mut recv = self.recv.lock().await;
        recv.read(buf).await
    }

    /// Read exactly `buf.len()` bytes from the stream receive direction.
    pub async fn read_exact(&self, buf: &mut [u8]) -> Result<(), MeshError> {
        let mut recv = self.recv.lock().await;
        recv.read_exact(buf).await
    }

    /// Finish the stream send direction normally.
    pub async fn finish_send(&self) -> Result<(), MeshError> {
        let mut send = self.send.lock().await;
        send.finish()
    }

    /// Reset the outbound stream direction with a QUIC application code.
    pub async fn reset_send(&self, code: u32) {
        let mut send = self.send.lock().await;
        send.reset(code);
    }

    /// Ask the peer to stop sending on the inbound direction.
    pub async fn stop_recv(&self, code: u32) {
        let mut recv = self.recv.lock().await;
        recv.stop(code);
    }

    /// Abort both directions of the stream.
    pub async fn abort(&self, code: u32) {
        self.reset_send(code).await;
        self.stop_recv(code).await;
    }
}

async fn write_raw_frame(send: &mut quinn::SendStream, frame: &[u8]) -> Result<(), MeshError> {
    if frame.len() > MAX_FRAME_BYTES {
        return Err(MeshError::Protocol(format!(
            "frame exceeds {MAX_FRAME_BYTES} bytes"
        )));
    }
    send.write_all(frame).await.map_err(stream_write_error)?;
    Ok(())
}

#[derive(Default)]
pub(crate) struct FrameReadState {
    buffer: Vec<u8>,
    expected: Option<usize>,
}

impl FrameReadState {
    pub(crate) fn from_buffer(buffer: Vec<u8>) -> Self {
        Self {
            buffer,
            expected: None,
        }
    }

    pub(crate) fn into_buffer(self) -> Vec<u8> {
        self.buffer
    }
}

async fn read_raw_frame_incremental(
    recv: &mut quinn::RecvStream,
    state: &mut FrameReadState,
) -> Result<Option<Vec<u8>>, MeshError> {
    loop {
        if let Some(expected) = state.expected {
            if state.buffer.len() >= expected {
                let rest = state.buffer.split_off(expected);
                state.expected = None;
                return Ok(Some(std::mem::replace(&mut state.buffer, rest)));
            }
        } else if state.buffer.len() >= 4 {
            let mut length_bytes = [0u8; 4];
            let Some(prefix) = state.buffer.get(..4) else {
                return Err(MeshError::Protocol("frame prefix unavailable".into()));
            };
            length_bytes.copy_from_slice(prefix);
            let frame_len = usize::try_from(u32::from_be_bytes(length_bytes))
                .map_err(|_| MeshError::Protocol("incoming frame length overflow".into()))?;
            if !(4..=MAX_FRAME_BYTES - 4).contains(&frame_len) {
                return Err(MeshError::Protocol(format!(
                    "incoming frame length {frame_len} out of range"
                )));
            }
            state.expected = Some(frame_len + 4);
            continue;
        }
        let chunk = recv
            .read_chunk(MAX_FRAME_BYTES, true)
            .await
            .map_err(stream_read_some_error)?;
        match chunk {
            Some(chunk) => state.buffer.extend_from_slice(&chunk.bytes),
            None if state.buffer.is_empty() => return Ok(None),
            None => return Err(MeshError::Protocol("truncated frame".into())),
        }
    }
}

pub(crate) struct AcceptedLane {
    pub(crate) kind: StreamKind,
    pub(crate) meta: Vec<u8>,
    pub(crate) stream: LaneStream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaneHeaderError {
    Protocol(&'static str),
    Timeout,
    Io,
}

pub(crate) async fn read_lane_header(
    stream: &mut LaneStream,
) -> Result<(StreamKind, Vec<u8>), LaneHeaderError> {
    let header = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let mut header = [0u8; 4];
        stream
            .recv
            .read_exact(&mut header)
            .await
            .map_err(|_| LaneHeaderError::Io)?;
        let kind = StreamKind::from_byte(header[0]);
        if header[1] != 0 || matches!(kind, StreamKind::Unknown(_)) {
            return Err(LaneHeaderError::Protocol("invalid stream header"));
        }
        let meta_len = u16::from_be_bytes([header[2], header[3]]) as usize;
        if meta_len > MAX_STREAM_META
            || (matches!(kind, StreamKind::Input | StreamKind::Control) && meta_len != 0)
        {
            return Err(LaneHeaderError::Protocol("invalid stream metadata length"));
        }
        let mut meta = vec![0u8; meta_len];
        if meta_len > 0 {
            stream
                .recv
                .read_exact(&mut meta)
                .await
                .map_err(|_| LaneHeaderError::Io)?;
        }
        Ok((kind, meta))
    })
    .await;
    match header {
        Ok(result) => result,
        Err(_) => Err(LaneHeaderError::Timeout),
    }
}

/// Authenticated QUIC session wrapper. `quinn` types remain private to this
/// module and session internals.
#[derive(Clone)]
pub(crate) struct PeerSession {
    connection: Connection,
    peer_id: PeerId,
    remote_addr: SocketAddr,
    is_initiator: bool,
    sampler: Arc<Mutex<LinkStatsSampler>>,
    latest_stats: Arc<Mutex<LinkStats>>,
}

impl PeerSession {
    pub(crate) fn new(
        connection: Connection,
        peer_id: PeerId,
        remote_addr: SocketAddr,
        is_initiator: bool,
    ) -> Self {
        Self {
            connection,
            peer_id,
            remote_addr,
            is_initiator,
            sampler: Arc::new(Mutex::new(LinkStatsSampler::new())),
            latest_stats: Arc::new(Mutex::new(LinkStats::default())),
        }
    }

    pub(crate) fn peer_id(&self) -> PeerId {
        self.peer_id
    }

    pub(crate) fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    pub(crate) fn is_initiator(&self) -> bool {
        self.is_initiator
    }

    pub(crate) fn close(&self, code: u32, reason: &str) {
        self.connection
            .close(VarInt::from_u32(code), reason.as_bytes());
    }

    pub(crate) async fn closed(&self) -> ConnectionError {
        self.connection.closed().await
    }

    pub(crate) fn current_remote_addr(&self) -> SocketAddr {
        self.connection.remote_address()
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.connection.close_reason().is_some()
    }

    pub(crate) async fn open_lane(
        &self,
        kind: StreamKind,
        meta: &[u8],
    ) -> Result<LaneStream, MeshError> {
        if matches!(kind, StreamKind::Unknown(_)) {
            return Err(MeshError::Protocol("invalid lane kind".into()));
        }
        if matches!(kind, StreamKind::Input | StreamKind::Control) && !meta.is_empty() {
            return Err(MeshError::Protocol(
                "Lane 1/2 must not carry metadata".into(),
            ));
        }
        if meta.len() > MAX_STREAM_META {
            return Err(MeshError::Protocol("stream metadata too long".into()));
        }
        let (mut send, recv) = self.connection.open_bi().await.map_err(connection_error)?;
        send.set_priority(kind.priority())
            .map_err(connection_error)?;
        let mut header = [0u8; 4];
        header[0] = kind.to_byte();
        header[1] = 0;
        let meta_len = u16::try_from(meta.len())
            .map_err(|_| MeshError::Protocol("stream metadata too long".into()))?;
        header[2..4].copy_from_slice(&meta_len.to_be_bytes());
        send.write_all(&header).await.map_err(stream_write_error)?;
        if !meta.is_empty() {
            send.write_all(meta).await.map_err(stream_write_error)?;
        }
        Ok(LaneStream { send, recv })
    }

    pub(crate) async fn accept_lane_raw(&self) -> Result<LaneStream, MeshError> {
        let (send, recv) = self
            .connection
            .accept_bi()
            .await
            .map_err(connection_error)?;
        Ok(LaneStream { send, recv })
    }

    pub(crate) async fn accept_lane_from_stream(
        mut stream: LaneStream,
    ) -> Result<AcceptedLane, MeshError> {
        match read_lane_header(&mut stream).await {
            Ok((kind, meta)) => {
                stream.set_priority(kind)?;
                Ok(AcceptedLane { kind, meta, stream })
            }
            Err(LaneHeaderError::Protocol(message)) => {
                stream.abort(CLOSE_PROTOCOL_VIOLATION);
                Err(MeshError::Protocol(message.to_owned()))
            }
            Err(LaneHeaderError::Timeout) => {
                stream.abort(CLOSE_PROTOCOL_VIOLATION);
                Err(MeshError::Protocol("stream header timed out".into()))
            }
            Err(LaneHeaderError::Io) => Err(MeshError::Io(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "stream header read failed",
            ))),
        }
    }

    pub(crate) fn send_datagram(&self, payload: &[u8]) -> Result<(), MeshError> {
        self.connection
            .send_datagram(Bytes::copy_from_slice(payload))
            .map_err(connection_error)
    }

    pub(crate) async fn recv_datagram(&self) -> Result<Vec<u8>, MeshError> {
        let bytes = self
            .connection
            .read_datagram()
            .await
            .map_err(connection_error)?;
        Ok(bytes.to_vec())
    }

    pub(crate) fn path_sample(&self) -> PathSample {
        let stats = self.connection.stats();
        PathSample {
            rtt: stats.path.rtt,
            sent_packets: stats.path.sent_packets,
            lost_packets: stats.path.lost_packets,
            path_mtu: stats.path.current_mtu,
        }
    }

    /// Sample the connection path and update the cached [`LinkStats`].
    pub(crate) fn sample_link_stats(&self) -> LinkStats {
        let sample = self.path_sample();
        let stats = {
            let mut sampler = self
                .sampler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sampler.sample(sample)
        };
        let mut latest = self
            .latest_stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *latest = stats;
        stats
    }

    pub(crate) fn link_stats(&self) -> LinkStats {
        *self
            .latest_stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Minimal path statistics consumed by [`LinkStatsSampler`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PathSample {
    pub(crate) rtt: Duration,
    pub(crate) sent_packets: u64,
    pub(crate) lost_packets: u64,
    pub(crate) path_mtu: u16,
}

/// Sampled link quality exposed to the node/UI.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct LinkStats {
    pub(crate) srtt_ms: f64,
    pub(crate) rttvar_ms: f64,
    pub(crate) loss_hint: f64,
    pub(crate) path_mtu: u16,
}

/// RFC 6298 RTT estimator plus a bounded packet-loss hint.
#[derive(Debug, Default)]
pub(crate) struct LinkStatsSampler {
    srtt: Option<Duration>,
    rttvar: Duration,
    last_sent: u64,
    last_lost: u64,
    window_sent: u64,
    window_lost: u64,
    last_loss: f64,
}

impl LinkStatsSampler {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn sample(&mut self, sample: PathSample) -> LinkStats {
        let srtt = match self.srtt {
            None => {
                self.rttvar = sample.rtt / 2;
                sample.rtt
            }
            Some(previous) => {
                let diff = sample.rtt.abs_diff(previous);
                self.rttvar = self.rttvar.mul_f64(0.75) + diff.mul_f64(0.25);
                Duration::from_secs_f64(
                    previous.as_secs_f64() * 0.875 + sample.rtt.as_secs_f64() * 0.125,
                )
            }
        };
        self.srtt = Some(srtt);

        let delta_sent = sample.sent_packets.saturating_sub(self.last_sent);
        let delta_lost = sample.lost_packets.saturating_sub(self.last_lost);
        self.last_sent = sample.sent_packets;
        self.last_lost = sample.lost_packets;
        self.window_sent = self.window_sent.saturating_add(delta_sent);
        self.window_lost = self.window_lost.saturating_add(delta_lost);
        if self.window_sent >= 10 {
            self.last_loss = (self.window_lost as f64 / self.window_sent as f64).clamp(0.0, 1.0);
            self.window_sent = 0;
            self.window_lost = 0;
        } else if delta_sent == 0 && delta_lost == 0 {
            self.last_loss = (self.last_loss * 0.9).clamp(0.0, 1.0);
        }

        LinkStats {
            srtt_ms: srtt.as_secs_f64() * 1000.0,
            rttvar_ms: self.rttvar.as_secs_f64() * 1000.0,
            loss_hint: self.last_loss,
            path_mtu: sample.path_mtu,
        }
    }
}

#[derive(Debug)]
struct Lane4RateState {
    smoothed_rtt_ms: Option<f64>,
    rtt_samples: VecDeque<(Instant, f64)>,
    baseline_rtt_ms: f64,
    limit_bps: Option<f64>,
    last_reduce: Option<Instant>,
    last_recovery: Option<Instant>,
    observed_peak_bps: f64,
    sent: VecDeque<(Instant, u64)>,
    last_sent_at: Option<Instant>,
    next_slot: Option<Instant>,
}

impl Lane4RateState {
    fn new() -> Self {
        Self {
            smoothed_rtt_ms: None,
            rtt_samples: VecDeque::new(),
            baseline_rtt_ms: 0.0,
            limit_bps: None,
            last_reduce: None,
            last_recovery: None,
            observed_peak_bps: 0.0,
            sent: VecDeque::new(),
            last_sent_at: None,
            next_slot: None,
        }
    }

    fn prune_sent(&mut self, now: Instant) {
        while let Some((at, _)) = self.sent.front()
            && now.saturating_duration_since(*at) > LANE4_MEASURE_WINDOW
        {
            self.sent.pop_front();
        }
    }

    fn active_window(&self, now: Instant) -> Duration {
        let Some((first_at, _)) = self.sent.front() else {
            return Duration::ZERO;
        };
        now.saturating_duration_since(*first_at)
            .min(LANE4_MEASURE_WINDOW)
    }

    fn measured_bps(&self, now: Instant) -> f64 {
        let bytes: u64 = self.sent.iter().map(|(_, bytes)| *bytes).sum();
        let elapsed = self
            .active_window(now)
            .max(LANE4_MIN_ACTIVE_WINDOW)
            .as_secs_f64();
        bytes as f64 / elapsed
    }

    fn sample_rtt(&mut self, now: Instant, rtt_ms: f64) {
        self.prune_sent(now);
        if let Some(last) = self.last_sent_at
            && now.saturating_duration_since(last) >= LANE4_PEAK_IDLE_AFTER
            && self.observed_peak_bps > 0.0
        {
            self.observed_peak_bps *= LANE4_PEAK_IDLE_DECAY;
            if self.observed_peak_bps < 1.0 {
                self.observed_peak_bps = 0.0;
            }
        }
        // Quinn already smooths path RTT; sample it directly.
        let rtt_ms = rtt_ms.max(0.0);
        self.smoothed_rtt_ms = Some(rtt_ms);
        if rtt_ms > 0.0 {
            while let Some((at, _)) = self.rtt_samples.front()
                && now.saturating_duration_since(*at) > LANE4_RTT_BASE_WINDOW
            {
                self.rtt_samples.pop_front();
            }
            self.rtt_samples.push_back((now, rtt_ms));
            self.baseline_rtt_ms = self
                .rtt_samples
                .iter()
                .map(|(_, value)| *value)
                .fold(f64::INFINITY, f64::min);
        }

        let measured = self.measured_bps(now);
        let active_window = self.active_window(now);
        let active = !self.sent.is_empty();
        if self.limit_bps.is_none() {
            self.observed_peak_bps = self.observed_peak_bps.max(measured);
        }
        let has_baseline = self.baseline_rtt_ms > 0.0;
        let congested = has_baseline && rtt_ms > self.baseline_rtt_ms + LANE4_RTT_CONGESTION_MS;
        let healthy = has_baseline && rtt_ms <= self.baseline_rtt_ms + LANE4_RTT_RECOVERY_MS;
        if active
            && active_window >= LANE4_MIN_REDUCE_WINDOW
            && congested
            && self
                .last_reduce
                .is_none_or(|last| now.saturating_duration_since(last) >= LANE4_REDUCE_COOLDOWN)
        {
            let reference = self.limit_bps.unwrap_or(measured);
            if reference > 0.0 {
                let next = (reference / 2.0).max(LANE4_MIN_LIMIT_BPS);
                if self.limit_bps.is_none() {
                    self.observed_peak_bps = self.observed_peak_bps.max(measured);
                }
                self.limit_bps = Some(next);
                self.next_slot = None;
                self.last_reduce = Some(now);
                self.last_recovery = None;
            }
        } else if healthy
            && let Some(current) = self.limit_bps
            && self
                .last_recovery
                .is_none_or(|last| now.saturating_duration_since(last) >= LANE4_RECOVERY_STEP)
        {
            let grown =
                (current * (1.0 + LANE4_RECOVERY_GAIN)).max(current + LANE4_RECOVERY_FLOOR_BPS);
            if self.observed_peak_bps > 0.0 && grown >= self.observed_peak_bps {
                self.limit_bps = None;
                self.next_slot = None;
            } else {
                self.limit_bps = Some(grown);
            }
            self.last_recovery = Some(now);
        } else if !healthy {
            self.last_recovery = None;
        }
    }

    fn record_sent(&mut self, now: Instant, bytes: usize) {
        if bytes == 0 {
            return;
        }
        self.last_sent_at = Some(now);
        self.prune_sent(now);
        self.sent
            .push_back((now, u64::try_from(bytes).unwrap_or(u64::MAX)));
    }

    fn reserve(&mut self, now: Instant, bytes: usize) -> Duration {
        let Some(limit_bps) = self.limit_bps else {
            self.next_slot = None;
            return Duration::ZERO;
        };
        let bytes = u64::try_from(bytes).unwrap_or(u64::MAX) as f64;
        let seconds = bytes / limit_bps.max(LANE4_MIN_LIMIT_BPS);
        let duration = Duration::try_from_secs_f64(seconds).unwrap_or(Duration::ZERO);
        let start = self.next_slot.map_or(now, |slot| slot.max(now));
        self.next_slot = Some(start.checked_add(duration).unwrap_or(start));
        start.saturating_duration_since(now)
    }
}

pub(crate) struct Lane4RateLimiter {
    session: PeerSession,
    state: Mutex<Lane4RateState>,
}

impl Lane4RateLimiter {
    pub(crate) fn new(session: PeerSession) -> Self {
        Self {
            session,
            state: Mutex::new(Lane4RateState::new()),
        }
    }

    pub(crate) fn sample_now(&self) {
        let rtt_ms = self.session.path_sample().rtt.as_secs_f64() * 1000.0;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.sample_rtt(Instant::now(), rtt_ms);
    }

    async fn acquire(&self, bytes: usize) -> Result<(), MeshError> {
        if bytes == 0 {
            return Ok(());
        }
        let wait = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.reserve(Instant::now(), bytes)
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        Ok(())
    }

    fn record_sent(&self, bytes: usize) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.record_sent(Instant::now(), bytes);
    }
}

#[cfg(target_os = "windows")]
mod winsock {
    use std::io;
    use std::mem::size_of;
    use std::net::UdpSocket;
    use std::os::windows::io::AsRawSocket;
    use std::ptr;

    use windows_sys::Win32::Networking::WinSock::{
        SIO_UDP_CONNRESET, SO_EXCLUSIVEADDRUSE, SOCKET_ERROR, SOL_SOCKET, WSAIoctl, setsockopt,
    };

    const OPTION_BYTES: usize = size_of::<u32>();

    fn socket_handle(socket: u64) -> io::Result<usize> {
        usize::try_from(socket).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "WinSock socket handle does not fit usize",
            )
        })
    }

    pub(super) fn configure_socket(socket: &socket2::Socket) -> io::Result<()> {
        let enabled: u32 = 1;
        let handle = socket_handle(socket.as_raw_socket())?;
        let option_len = i32::try_from(OPTION_BYTES).unwrap_or(i32::MAX);
        // SAFETY: `socket` owns a live WinSock handle; `enabled` is four bytes
        // and `setsockopt` copies it synchronously.
        let result = unsafe {
            setsockopt(
                handle,
                SOL_SOCKET,
                SO_EXCLUSIVEADDRUSE,
                (&enabled as *const u32).cast(),
                option_len,
            )
        };
        if result == SOCKET_ERROR {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Best effort: the QUIC driver already tolerates socket errors.
    pub(super) fn disable_udp_connreset(socket: &UdpSocket) {
        let disabled: u32 = 0;
        let mut returned: u32 = 0;
        let Ok(handle) = socket_handle(socket.as_raw_socket()) else {
            return;
        };
        let option_len = u32::try_from(OPTION_BYTES).unwrap_or(u32::MAX);
        // SAFETY: `socket` owns a live WinSock handle; the ioctl reads four
        // bytes from `disabled` and writes the unused count to `returned`.
        let _ = unsafe {
            WSAIoctl(
                handle,
                SIO_UDP_CONNRESET,
                (&disabled as *const u32).cast(),
                option_len,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
                None,
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_candidates_skip_discovery_port() {
        let candidates = port_candidates(MESH_PORT);
        assert_eq!(candidates.first(), Some(&MESH_PORT));
        assert!(!candidates.contains(&DISCOVERY_PORT));
        assert_eq!(candidates.len(), 8);
        assert_eq!(candidates.last(), Some(&29390));
        let pair = port_candidates(DEFAULT_PAIR_PORT);
        assert_eq!(pair.first(), Some(&DEFAULT_PAIR_PORT));
        assert!(!pair.contains(&DISCOVERY_PORT));
    }

    #[test]
    fn unavailable_port_classification_is_platform_specific() {
        let addr_in_use = std::io::Error::new(std::io::ErrorKind::AddrInUse, "busy");
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let other = std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "missing");
        assert!(is_port_unavailable_with(false, &addr_in_use));
        assert!(!is_port_unavailable_with(false, &denied));
        assert!(is_port_unavailable_with(true, &addr_in_use));
        assert!(is_port_unavailable_with(true, &denied));
        assert!(!is_port_unavailable_with(true, &other));
    }

    #[test]
    fn default_port_falls_back_and_never_uses_discovery_port() {
        let mut attempts = Vec::new();
        let bound = bind_with_fallback::<u16, _>(
            "127.0.0.1:29381".parse().expect("addr"),
            MESH_PORT,
            false,
            |address| {
                attempts.push(address.port());
                if address.port() == MESH_PORT {
                    Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, "busy"))
                } else {
                    Ok((1u16, address.port()))
                }
            },
        )
        .expect("fallback succeeds");
        assert_eq!(bound.port, 29384);
        assert_eq!(bound.fallback_from, Some(MESH_PORT));
        assert_eq!(attempts, vec![29381, 29384]);
        assert!(!attempts.contains(&DISCOVERY_PORT));
    }

    #[test]
    fn explicit_port_does_not_fall_back() {
        let mut attempts = Vec::new();
        let result = bind_with_fallback::<u16, _>(
            "127.0.0.1:40000".parse().expect("addr"),
            MESH_PORT,
            false,
            |address| {
                attempts.push(address.port());
                Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, "busy"))
            },
        );
        assert!(result.is_err());
        assert_eq!(attempts, vec![40000]);
    }

    #[test]
    fn non_unavailable_bind_error_is_returned_immediately() {
        let result = bind_with_fallback::<u16, _>(
            "127.0.0.1:29381".parse().expect("addr"),
            MESH_PORT,
            false,
            |_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    "missing",
                ))
            },
        );
        assert_eq!(
            result.err().map(|err| err.kind()),
            Some(std::io::ErrorKind::AddrNotAvailable)
        );
    }

    #[test]
    fn exhausted_fallback_ports_use_ephemeral_port() {
        let bound = bind_with_fallback::<u16, _>(
            "127.0.0.1:29381".parse().expect("addr"),
            MESH_PORT,
            false,
            |address| {
                if address.port() == 0 {
                    Ok((7u16, 49152))
                } else {
                    Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, "busy"))
                }
            },
        )
        .expect("ephemeral fallback");
        assert_eq!(bound.port, 49152);
        assert_eq!(bound.fallback_from, Some(MESH_PORT));
    }

    #[test]
    fn windows_permission_denied_falls_back() {
        let bound = bind_with_fallback::<u16, _>(
            "127.0.0.1:29381".parse().expect("addr"),
            MESH_PORT,
            true,
            |address| {
                if address.port() == MESH_PORT {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "denied",
                    ))
                } else {
                    Ok((1u16, address.port()))
                }
            },
        )
        .expect("fallback succeeds");
        assert_eq!(bound.port, 29384);
    }

    #[test]
    fn lane4_rate_state_halves_on_congestion_and_recovers_to_peak() {
        let start = Instant::now();
        let mut state = Lane4RateState::new();
        state.sample_rtt(start, 20.0);
        state.record_sent(start, 10_000_000);
        state.sample_rtt(start + Duration::from_secs(1), 200.0);
        let reduced = state.limit_bps.expect("congestion applies limit");
        assert!(
            (reduced - 5_000_000.0).abs() < 1.0,
            "expected half of 10 MB/s, got {reduced}"
        );
        let first = state.reserve(start + Duration::from_secs(1), 1_000_000);
        assert_eq!(first, Duration::ZERO, "first write may use the open slot");
        let wait = state.reserve(start + Duration::from_secs(1), 1_000_000);
        assert!(wait > Duration::ZERO, "rate limiter must pace writes");
        let mut now = start + Duration::from_secs(1);
        let mut previous = reduced;
        let mut grew = false;
        let mut uncapped = false;
        for _ in 0..120 {
            now += Duration::from_millis(200);
            state.sample_rtt(now, 20.0);
            match state.limit_bps {
                Some(current) => {
                    assert!(current >= previous, "recovery must not shrink the limit");
                    if current > previous {
                        grew = true;
                        previous = current;
                    }
                }
                None => {
                    uncapped = true;
                    break;
                }
            }
        }
        assert!(grew, "healthy samples must grow the limit");
        assert!(uncapped, "healthy samples must recover to observed peak");
    }

    #[test]
    fn lane4_rate_state_never_drops_below_floor() {
        let start = Instant::now();
        let mut state = Lane4RateState::new();
        state.sample_rtt(start, 10.0);
        let mut now = start;
        for step in 0..8 {
            now += Duration::from_secs(1);
            state.record_sent(now - Duration::from_millis(600), 128 * 1024);
            state.sample_rtt(now, 200.0);
            if step >= 1 {
                state.last_reduce = None;
            }
        }
        assert!(
            state
                .limit_bps
                .is_some_and(|limit| limit >= LANE4_MIN_LIMIT_BPS)
        );
    }

    #[test]
    fn lane4_rate_state_measures_real_active_window_with_floor() {
        let start = Instant::now();
        let mut state = Lane4RateState::new();
        state.sample_rtt(start, 20.0);
        state.record_sent(start, 1_000_000);
        let sample_at = start + Duration::from_millis(50);
        state.sample_rtt(sample_at, 20.0);
        let measured = state.measured_bps(sample_at);
        assert!(
            (measured - 5_000_000.0).abs() < 1.0,
            "50ms burst uses 200ms floor, got {measured}"
        );
        let later = start + Duration::from_millis(500);
        state.sample_rtt(later, 20.0);
        let measured = state.measured_bps(later);
        assert!(
            (measured - 2_000_000.0).abs() < 1.0,
            "500ms active window divides by real elapsed, got {measured}"
        );
    }

    #[test]
    fn lane4_rate_state_requires_400ms_before_halving() {
        let start = Instant::now();
        let mut state = Lane4RateState::new();
        state.sample_rtt(start, 20.0);
        state.record_sent(start, 2_000_000);
        state.sample_rtt(start + Duration::from_millis(300), 200.0);
        assert!(
            state.limit_bps.is_none(),
            "congestion before 400ms must not halve the rate"
        );
        state.sample_rtt(start + Duration::from_millis(500), 200.0);
        let reduced = state.limit_bps.expect("after 400ms congestion applies");
        assert!((reduced - 2_000_000.0).abs() < 1.0, "got {reduced}");
    }

    #[test]
    fn lane4_rate_state_uses_quinn_rtt_without_double_smoothing() {
        let start = Instant::now();
        let mut state = Lane4RateState::new();
        state.sample_rtt(start, 20.0);
        state.sample_rtt(start + Duration::from_millis(200), 100.0);
        assert_eq!(state.smoothed_rtt_ms, Some(100.0));
        assert_eq!(state.baseline_rtt_ms, 20.0);
    }

    #[test]
    fn lane4_rate_state_decays_observed_peak_after_idle() {
        let start = Instant::now();
        let mut state = Lane4RateState::new();
        state.sample_rtt(start, 20.0);
        state.record_sent(start, 10_000_000);
        state.sample_rtt(start + Duration::from_secs(1), 20.0);
        let peak = state.observed_peak_bps;
        assert!((peak - 10_000_000.0).abs() < 1.0);
        state.sample_rtt(start + Duration::from_secs(3), 20.0);
        assert!(state.observed_peak_bps < peak);
        assert!(
            (state.observed_peak_bps - peak * LANE4_PEAK_IDLE_DECAY).abs() < 1.0,
            "idle peak should decay once, got {}",
            state.observed_peak_bps
        );
    }

    #[test]
    fn dual_stack_port_conflict_tries_next_dual_stack_port() {
        let mut attempts = Vec::new();
        let bound = bind_with_fallback::<u16, _>(
            "[::]:29381".parse().expect("addr"),
            MESH_PORT,
            false,
            |address| {
                attempts.push(address);
                bind_quic_candidate(address, |candidate| {
                    if candidate.port() == MESH_PORT {
                        Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, "busy"))
                    } else {
                        Ok((1u16, candidate.port()))
                    }
                })
            },
        )
        .expect("next dual-stack fallback");
        assert_eq!(bound.port, 29384);
        assert_eq!(bound.fallback_from, Some(MESH_PORT));
        assert_eq!(
            attempts,
            vec![
                "[::]:29381".parse::<SocketAddr>().expect("default"),
                "[::]:29384".parse::<SocketAddr>().expect("fallback"),
            ]
        );
        assert!(attempts.iter().all(SocketAddr::is_ipv6));
    }

    #[test]
    fn dual_stack_unavailable_family_falls_back_to_ipv4_on_same_port() {
        let mut attempts = Vec::new();
        let bound = bind_with_fallback::<u16, _>(
            "[::]:29381".parse().expect("addr"),
            MESH_PORT,
            false,
            |address| {
                bind_quic_candidate(address, |candidate| {
                    attempts.push(candidate);
                    if candidate.is_ipv6() {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::Unsupported,
                            "AF_INET6 unavailable",
                        ))
                    } else {
                        Ok((1u16, candidate.port()))
                    }
                })
            },
        )
        .expect("ipv4 same-port fallback");
        assert_eq!(bound.port, 29381);
        assert_eq!(bound.fallback_from, None);
        assert_eq!(
            attempts,
            vec![
                "[::]:29381".parse::<SocketAddr>().expect("v6 default"),
                "0.0.0.0:29381".parse::<SocketAddr>().expect("v4 fallback"),
            ]
        );
    }

    #[test]
    fn ipv4_fallback_only_for_non_port_errors() {
        assert!(ipv4_fallback_allowed(&std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "AF_INET6 unavailable"
        )));
        assert!(!ipv4_fallback_allowed(&std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "port busy"
        )));
        assert!(!ipv4_fallback_allowed(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "port denied"
        )));
    }

    #[test]
    fn link_stats_sampler_tracks_rttvar_and_loss() {
        let mut sampler = LinkStatsSampler::new();
        let first = sampler.sample(PathSample {
            rtt: Duration::from_millis(100),
            sent_packets: 0,
            lost_packets: 0,
            path_mtu: 1200,
        });
        assert!((first.srtt_ms - 100.0).abs() < 1e-6);
        assert!((first.rttvar_ms - 50.0).abs() < 1e-6);
        assert_eq!(first.loss_hint, 0.0);

        let second = sampler.sample(PathSample {
            rtt: Duration::from_millis(120),
            sent_packets: 10,
            lost_packets: 2,
            path_mtu: 1200,
        });
        assert!((second.srtt_ms - 102.5).abs() < 1e-6);
        assert!((second.rttvar_ms - 42.5).abs() < 1e-6);
        assert!((second.loss_hint - 0.2).abs() < 1e-6);

        let low_rate = sampler.sample(PathSample {
            rtt: Duration::from_millis(120),
            sent_packets: 13,
            lost_packets: 2,
            path_mtu: 1200,
        });
        assert!((low_rate.loss_hint - 0.2).abs() < 1e-9);

        let completed_window = sampler.sample(PathSample {
            rtt: Duration::from_millis(120),
            sent_packets: 20,
            lost_packets: 3,
            path_mtu: 1200,
        });
        assert!((completed_window.loss_hint - 0.1).abs() < 1e-9);

        let decayed = sampler.sample(PathSample {
            rtt: Duration::from_millis(120),
            sent_packets: 20,
            lost_packets: 3,
            path_mtu: 1200,
        });
        assert!((decayed.loss_hint - 0.1 * 0.9).abs() < 1e-9);
    }

    #[test]
    fn close_codes_match_protocol_table() {
        assert_eq!(
            [
                CLOSE_NORMAL,
                CLOSE_DUPLICATE_REPLACED,
                CLOSE_UNTRUSTED_OR_REMOVED,
                CLOSE_NETWORK_MISMATCH,
                CLOSE_VERSION_MISMATCH,
                CLOSE_PROTOCOL_VIOLATION,
                CLOSE_GATE_CLOSED,
                CLOSE_USER_CANCELLED,
                CLOSE_QUOTA_OR_SPACE,
                CLOSE_POLICY_DENIED,
            ],
            [0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09]
        );
    }

    #[tokio::test]
    async fn dual_stack_listener_accepts_ipv4_and_ipv6_clients() {
        let Ok(server_dir) = tempfile::tempdir() else {
            return;
        };
        let Ok(client_dir) = tempfile::tempdir() else {
            return;
        };
        let server_identity =
            limina_config::Identity::load_or_create(server_dir.path()).expect("server identity");
        let client_identity =
            limina_config::Identity::load_or_create(client_dir.path()).expect("client identity");
        let server_peer = server_identity.peer_id();
        let client_peer = client_identity.peer_id();
        let server_trust: TrustedPeerTable = Arc::new(std::sync::RwLock::new(vec![client_peer]));
        let server = Arc::new(
            match PeerTransport::bind(
                server_identity.tls(),
                server_trust,
                "[::]:0".parse().expect("dual-stack bind address"),
            ) {
                Ok(server) => server,
                Err(_) => return,
            },
        );
        let port = server.local_addr().port();
        let client_trust: TrustedPeerTable = Arc::new(std::sync::RwLock::new(vec![server_peer]));
        let client = PeerTransport::bind(
            client_identity.tls(),
            client_trust,
            "127.0.0.1:0".parse().expect("client address"),
        )
        .expect("client transport");
        let accept_task = tokio::spawn(async move {
            let mut accepted = Vec::new();
            for _ in 0..2 {
                match tokio::time::timeout(Duration::from_secs(2), server.accept(|| {})).await {
                    Ok(Ok((connection, remote))) => {
                        accepted.push(remote);
                        connection.close(VarInt::from_u32(CLOSE_NORMAL), b"dual-stack test done");
                    }
                    _ => break,
                }
            }
            accepted
        });
        let v4 = client
            .connect(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
                limina_tls::SERVER_NAME,
            )
            .await
            .expect("IPv4 connect");
        let v6 = client
            .connect(
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
                limina_tls::SERVER_NAME,
            )
            .await;
        let accepted = accept_task.await.expect("accept task");
        assert!(
            accepted
                .iter()
                .any(|addr| addr.ip().to_canonical().is_ipv4()),
            "expected IPv4 connection, got {accepted:?}"
        );
        if let Ok(v6) = v6 {
            assert!(
                accepted.iter().any(|addr| addr.is_ipv6()),
                "expected IPv6 connection, got {accepted:?}"
            );
            drop(v6);
        }
        drop(v4);
    }

    #[tokio::test]
    async fn wrong_alpn_client_is_rejected() {
        let Ok(server_dir) = tempfile::tempdir() else {
            return;
        };
        let Ok(client_dir) = tempfile::tempdir() else {
            return;
        };
        let server_identity =
            limina_config::Identity::load_or_create(server_dir.path()).expect("server identity");
        let client_identity =
            limina_config::Identity::load_or_create(client_dir.path()).expect("client identity");
        let server_peer = server_identity.peer_id();
        let client_peer = client_identity.peer_id();
        let server = Arc::new(
            PeerTransport::bind(
                server_identity.tls(),
                Arc::new(std::sync::RwLock::new(vec![client_peer])),
                "127.0.0.1:0".parse().expect("server address"),
            )
            .expect("server transport"),
        );
        let server_addr = server.local_addr();
        let accept_task = tokio::spawn(async move {
            let _ = server.accept(|| {}).await;
        });
        let trust_server: TrustedPeerTable = Arc::new(std::sync::RwLock::new(vec![server_peer]));
        let mut rustls_client =
            limina_tls::client_config_with_trust(client_identity.tls(), trust_server)
                .expect("client tls");
        rustls_client.alpn_protocols = vec![b"wrong/1".to_vec()];
        let crypto =
            quinn::crypto::rustls::QuicClientConfig::try_from(rustls_client).expect("quic crypto");
        let quinn_client = quinn::ClientConfig::new(Arc::new(crypto));
        let (socket, _) = bind_udp_socket_exact("127.0.0.1:0".parse().expect("client socket"))
            .expect("udp socket");
        let runtime: Arc<dyn quinn::Runtime> = Arc::new(TokioRuntime);
        let endpoint =
            Endpoint::new(EndpointConfig::default(), None, socket, runtime).expect("endpoint");
        let connecting = endpoint
            .connect_with(quinn_client, server_addr, limina_tls::SERVER_NAME)
            .expect("connect start");
        let result = tokio::time::timeout(Duration::from_secs(3), connecting).await;
        assert!(
            matches!(result, Ok(Err(_))),
            "ALPN mismatch must fail the QUIC handshake: {result:?}"
        );
        accept_task.abort();
    }

    #[tokio::test]
    async fn accept_lane_rejects_oversized_header_and_times_out_stalled_header() {
        let Ok(server_dir) = tempfile::tempdir() else {
            return;
        };
        let Ok(client_dir) = tempfile::tempdir() else {
            return;
        };
        let server_identity =
            limina_config::Identity::load_or_create(server_dir.path()).expect("server identity");
        let client_identity =
            limina_config::Identity::load_or_create(client_dir.path()).expect("client identity");
        let server_peer = server_identity.peer_id();
        let client_peer = client_identity.peer_id();
        let server = Arc::new(
            PeerTransport::bind(
                server_identity.tls(),
                Arc::new(std::sync::RwLock::new(vec![client_peer])),
                "127.0.0.1:0".parse().expect("server address"),
            )
            .expect("server transport"),
        );
        let server_addr = server.local_addr();
        let accept_task = tokio::spawn(async move { server.accept(|| {}).await });
        let client = PeerTransport::bind(
            client_identity.tls(),
            Arc::new(std::sync::RwLock::new(vec![server_peer])),
            "127.0.0.1:0".parse().expect("client address"),
        )
        .expect("client transport");
        let client_conn = client
            .connect(server_addr, limina_tls::SERVER_NAME)
            .await
            .expect("client connect");
        let (server_conn, remote) = accept_task
            .await
            .expect("accept join")
            .expect("server accept");
        let server_session = PeerSession::new(server_conn, client_peer, remote, false);
        let client_session = PeerSession::new(client_conn, server_peer, server_addr, true);

        let (mut bad_send, _bad_recv) = client_session
            .connection
            .open_bi()
            .await
            .expect("open bad stream");
        bad_send
            .write_all(&[0x03, 0x00, 0x10, 0x01])
            .await
            .expect("write oversized header");
        let raw = server_session
            .accept_lane_raw()
            .await
            .expect("raw lane stream");
        let error = match PeerSession::accept_lane_from_stream(raw).await {
            Err(error) => error,
            Ok(_) => panic!("oversized metadata must be rejected"),
        };
        assert!(
            matches!(error, MeshError::Protocol(ref message) if message.contains("metadata length")),
            "unexpected error: {error:?}"
        );

        let (mut stalled_send, _stalled_recv) = client_session
            .connection
            .open_bi()
            .await
            .expect("open stalled stream");
        stalled_send
            .write_all(&[0x03])
            .await
            .expect("write partial header");
        let raw = server_session
            .accept_lane_raw()
            .await
            .expect("raw lane stream");
        let error = match PeerSession::accept_lane_from_stream(raw).await {
            Err(error) => error,
            Ok(_) => panic!("stalled header must time out"),
        };
        assert!(
            matches!(error, MeshError::Protocol(ref message) if message.contains("timed out")),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn write_connection_lost_maps_to_connection_aborted() {
        let Ok(server_dir) = tempfile::tempdir() else {
            return;
        };
        let Ok(client_dir) = tempfile::tempdir() else {
            return;
        };
        let server_identity =
            limina_config::Identity::load_or_create(server_dir.path()).expect("server identity");
        let client_identity =
            limina_config::Identity::load_or_create(client_dir.path()).expect("client identity");
        let server_peer = server_identity.peer_id();
        let client_peer = client_identity.peer_id();
        let server = Arc::new(
            PeerTransport::bind(
                server_identity.tls(),
                Arc::new(std::sync::RwLock::new(vec![client_peer])),
                "127.0.0.1:0".parse().expect("server address"),
            )
            .expect("server transport"),
        );
        let server_addr = server.local_addr();
        let accept_task = tokio::spawn(async move { server.accept(|| {}).await });
        let client = PeerTransport::bind(
            client_identity.tls(),
            Arc::new(std::sync::RwLock::new(vec![server_peer])),
            "127.0.0.1:0".parse().expect("client address"),
        )
        .expect("client transport");
        let connection = client
            .connect(server_addr, limina_tls::SERVER_NAME)
            .await
            .expect("client connect");
        let _accepted = accept_task
            .await
            .expect("accept join")
            .expect("server accept");
        let (mut send, _recv) = connection.open_bi().await.expect("open stream");
        connection.close(VarInt::from_u32(CLOSE_NORMAL), b"closed for test");
        let error = send
            .write_all(b"x")
            .await
            .expect_err("write on closed connection must fail");
        assert!(
            matches!(error, quinn::WriteError::ConnectionLost(_)),
            "unexpected write error: {error:?}"
        );
        let mapped = stream_write_error(error);
        assert!(
            matches!(
                &mapped,
                MeshError::Io(err) if err.kind() == io::ErrorKind::ConnectionAborted
            ),
            "unexpected mapped error: {mapped:?}"
        );
    }
}

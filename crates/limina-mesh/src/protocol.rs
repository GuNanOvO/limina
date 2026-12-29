//! Mesh-facing message and event types.
//!
//! Wire encoding lives in `lwp` and `limina_proto::wire`; this module keeps the
//! application-level API used by the node runtime.

use std::fmt;
use std::io;
use std::sync::Arc;

use crate::transport::BulkStream;
use limina_proto::{
    ClipboardAnnounce, ClipboardRevoke, DirectFileDecision, DirectFileOffer, InputEvent,
    LastPeerError, OutputAnnounce, PeerErrorCode, PeerId, SeamKey, TopologyAnnounce,
};

const MAX_NETWORK_MEMBERS: usize = 64;
/// Removed-member tombstones are shipped in every full snapshot. Keep the set
/// bounded well below the 512 KiB frame limit.
pub const MAX_NETWORK_TOMBSTONES: usize = 128;

pub fn validate_snapshot(members: &[MemberInfo]) -> bool {
    members.len() <= MAX_NETWORK_MEMBERS
}

pub fn validate_snapshot_with_tombstones(
    members: &[MemberInfo],
    removed_members: &[PeerId],
) -> bool {
    validate_snapshot(members) && removed_members.len() <= MAX_NETWORK_TOMBSTONES
}

/// Required exit coordinates carried by a return-edge `LeaseReturn`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseExit {
    pub side: String,
    pub along: u16,
    pub global_x: i32,
    pub global_y: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberInfo {
    pub peer_id: String,
    pub name: String,
    pub address: Option<String>,
    /// Hex-encoded DER certificate used as the TLS pin.
    pub cert: Option<String>,
    pub session_port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CalibrationSessionId {
    pub opened_by: PeerId,
    pub boot: u64,
    pub counter: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationCloseAction {
    Save,
    Reset,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationClosePhase {
    Request,
    Committed,
    Reset,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationCloseError {
    Conflict,
    InvalidRange,
    StaleRevision,
    TableFull,
    GeometryUnavailable,
    NotOwner,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeshMessage {
    Hello {
        name: String,
        network_id: String,
        session_port: u16,
        app_version: Option<String>,
    },
    Input {
        source: String,
        epoch: u64,
        seq: u64,
        events: Vec<InputEvent>,
    },
    InputRejected {
        source: String,
        epoch: u64,
        seq: u64,
        reason: String,
    },
    IdentifyScreen {
        target: String,
        output: u16,
    },
    ToggleEdgeSuppress {
        target: String,
    },
    LocateCursor,
    LeaseClaim {
        target: String,
        source: String,
        epoch: u64,
        side: Option<String>,
        along: u16,
        to_output: u16,
        global_x: i32,
        global_y: i32,
        aligned: bool,
        edge_push_px: Option<u16>,
        edge_dwell_ms: Option<u64>,
        corner_deadzone_px: Option<u16>,
        pointer_scale_milli: Option<u16>,
        pause_edge_while_modifier_held: Option<bool>,
        suppress_edges: Option<bool>,
    },
    LeasePolicy {
        target: String,
        source: String,
        epoch: u64,
        edge_push_px: Option<u16>,
        edge_dwell_ms: Option<u64>,
        corner_deadzone_px: Option<u16>,
        pointer_scale_milli: Option<u16>,
        pause_edge_while_modifier_held: Option<bool>,
        suppress_edges: Option<bool>,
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
    LeaseReturn {
        target: String,
        source: String,
        epoch: u64,
        side: String,
        along: u16,
        global_x: i32,
        global_y: i32,
    },
    LeaseHandoff {
        owner: String,
        from: String,
        to: String,
        epoch: u64,
        handoff_id: u64,
        side: Option<String>,
        along: u16,
        to_output: u16,
        global_x: i32,
        global_y: i32,
        aligned: bool,
    },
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
        seq: u64,
    },
    Heartbeat {
        target: String,
        source: String,
        epoch: u64,
    },
    NetworkMemberPresence {
        network: String,
        epoch: u64,
        peer: String,
        away: bool,
    },
    NetworkMemberLeft {
        network: String,
        epoch: u64,
        peer: String,
    },
    NetworkClosed {
        network: String,
        epoch: u64,
        by: String,
    },
    NetworkSnapshot {
        network: String,
        network_name: Option<String>,
        removed_members: Vec<PeerId>,
        epoch: u64,
        members: Vec<MemberInfo>,
        topology: Option<TopologyAnnounce>,
    },
    Topology {
        network: String,
        topology: TopologyAnnounce,
    },
    CalibrationOpen {
        network: String,
        session: CalibrationSessionId,
    },
    CalibrationDraft {
        network: String,
        session: CalibrationSessionId,
        seq: u64,
        owner: PeerId,
        seam: SeamKey,
        u0: u16,
        u1: u16,
        v0: u16,
        v1: u16,
        active: bool,
    },
    CalibrationPointer {
        network: String,
        session: CalibrationSessionId,
        owner: PeerId,
        seq: u64,
        output: u16,
        x_norm: u16,
        y_norm: u16,
        active: bool,
    },
    CalibrationClose {
        network: String,
        session: CalibrationSessionId,
        by: PeerId,
        action: CalibrationCloseAction,
        phase: CalibrationClosePhase,
        revision: Option<u64>,
        error: Option<CalibrationCloseError>,
    },
    Outputs {
        peer: String,
        revision: u64,
        outputs: Vec<OutputAnnounce>,
    },
    Ping {
        seq: u64,
    },
    Pong {
        seq: u64,
    },
    Reject {
        code: PeerErrorCode,
        message: String,
        app_version: Option<String>,
    },
    ClipboardAnnounce {
        announce: ClipboardAnnounce,
    },
    ClipboardRevoke {
        revoke: ClipboardRevoke,
    },
    DirectFileOffer {
        offer: DirectFileOffer,
    },
    DirectFileDecision {
        decision: DirectFileDecision,
    },
}

#[derive(Debug, Clone)]
pub enum MeshEvent {
    Connected {
        peer: PeerId,
        name: String,
        network: String,
        /// Remote UDP address observed for this authenticated QUIC session.
        address: std::net::SocketAddr,
        /// The peer's announced mesh session port.
        session_port: u16,
        /// True when this node accepted the authenticated connection.
        incoming: bool,
        /// Peer application version reported in its authenticated handshake.
        app_version: Option<String>,
        /// Session id; stale events from replaced sessions are ignored.
        generation: u64,
    },
    Disconnected {
        peer: PeerId,
        network: String,
        generation: u64,
    },
    /// A migrated authenticated connection changed its remote UDP address.
    AddressChanged {
        peer: PeerId,
        network: String,
        address: std::net::SocketAddr,
        generation: u64,
    },
    Message {
        peer: PeerId,
        network: String,
        message: MeshMessage,
        generation: u64,
    },
    /// An authenticated peer opened an inbound Lane 3/4 stream.
    IncomingBulk {
        peer: PeerId,
        network: String,
        generation: u64,
        lane: u8,
        offer_id: [u8; 16],
        meta: Vec<u8>,
        stream: BulkStream,
    },
    Pointer {
        peer: PeerId,
        network: Arc<str>,
        epoch: u64,
        seq: u64,
        events: Vec<InputEvent>,
        generation: u64,
    },
    /// Redundant discrete key entries carried by a Lane 0 pointer datagram.
    InputTail {
        peer: PeerId,
        network: String,
        epoch: u64,
        entries: Vec<limina_proto::wire::DiscreteTailEntry>,
        generation: u64,
    },
    /// Latest sampled QUIC path RTT, jitter, and loss estimate.
    Rtt {
        peer: PeerId,
        network: String,
        generation: u64,
        srtt_ms: f64,
        rttvar_ms: f64,
        loss_hint: f64,
    },
    HandshakeFailed {
        peer: Option<PeerId>,
        network: String,
        error: LastPeerError,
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

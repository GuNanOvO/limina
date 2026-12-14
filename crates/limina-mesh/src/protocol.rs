//! Mesh protocol types.

use std::fmt;
use std::io;

use limina_proto::{ClipboardMessage, InputEvent, OutputAnnounce, PeerId, TopologyAnnounce};
use serde::{Deserialize, Serialize};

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

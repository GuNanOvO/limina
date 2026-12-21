//! Mesh protocol types.

use std::fmt;
use std::io;
use std::sync::Arc;

use limina_proto::{
    ClipboardMessage, InputEvent, LastPeerError, OutputAnnounce, PeerErrorCode, PeerId, SeamKey,
    TopologyAnnounce,
};
use serde::{Deserialize, Serialize};

/// Required exit coordinates carried by a return-edge `LeaseReturn`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseExit {
    pub side: String,
    pub along: u16,
    pub global_x: i32,
    pub global_y: i32,
}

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

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct CalibrationSessionId {
    pub opened_by: PeerId,
    pub boot: u64,
    pub counter: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationCloseAction {
    Save,
    Reset,
    Cancel,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationClosePhase {
    Request,
    Committed,
    Reset,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationCloseError {
    Conflict,
    InvalidRange,
    StaleRevision,
    TableFull,
    GeometryUnavailable,
    NotOwner,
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
        /// The peer's mesh session listener port. This is a routing hint only;
        /// the TLS certificate fingerprint remains the authentication anchor.
        #[serde(default)]
        session_port: u16,
        /// Human-readable application version. Optional for older peers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app_version: Option<String>,
        /// Oldest mesh wire version the peer is willing to speak.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_mesh_version: Option<u16>,
    },
    Input {
        source: String,
        epoch: u32,
        seq: u64,
        events: Vec<InputEvent>,
    },
    InputRejected {
        source: String,
        epoch: u32,
        seq: u64,
        reason: String,
    },
    /// Passive request for one peer to flash output edges locally.
    IdentifyScreen {
        target: String,
        #[serde(default)]
        output: u16,
    },
    /// Explicit user shortcut request to toggle temporary edge switching pause
    /// on the peer currently receiving this node's input.
    ToggleEdgeSuppress { target: String },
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edge_push_px: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edge_dwell_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        corner_deadzone_px: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pointer_scale_milli: Option<u16>,
    },
    /// Live update of the active source's operator-owned pointer policy.
    LeasePolicy {
        target: String,
        source: String,
        epoch: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edge_push_px: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edge_dwell_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        corner_deadzone_px: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pointer_scale_milli: Option<u16>,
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
    /// The source returns control through a physical edge with exact exit
    /// coordinates. All fields are required under the current mesh version.
    LeaseReturn {
        target: String,
        source: String,
        epoch: u64,
        /// The target-side edge the pointer crossed when returning control.
        side: String,
        /// Normalized 0..=1000 position along the return edge.
        along: u16,
        global_x: i32,
        global_y: i32,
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
        seq: u64,
    },
    Heartbeat {
        target: String,
        source: String,
        epoch: u64,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        network_name: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        removed_members: Vec<PeerId>,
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
    /// Live, non-persisted seam calibration draft. The owner is the member
    /// holding the pointer; ranges are normalized 0..=1000 along each edge.
    /// Ask the calibration editor on the peer to save, reset, or cancel.
    /// A network-wide calibration session opened by one online member.
    CalibrationOpen {
        network: String,
        session: CalibrationSessionId,
    },
    /// Canonical seam draft serialized by the session opener.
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
    /// Normalized active pointer position on one physical output.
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
    /// Close request or final result for a network-wide calibration session.
    CalibrationClose {
        network: String,
        session: CalibrationSessionId,
        by: PeerId,
        action: CalibrationCloseAction,
        phase: CalibrationClosePhase,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<CalibrationCloseError>,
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
    Clipboard { message: ClipboardMessage },
    Ping {
        #[serde(default)]
        seq: u64,
    },
    Pong {
        #[serde(default)]
        seq: u64,
    },
    /// Best-effort handshake refusal. Written before the peer closes so both
    /// sides can report why a session was refused.
    Reject {
        code: PeerErrorCode,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app_version: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub enum MeshEvent {
    Connected {
        peer: PeerId,
        name: String,
        network: String,
        /// Remote socket address: source address for inbound TLS sessions and
        /// the dialed address for outbound sessions.
        address: std::net::SocketAddr,
        /// The peer's announced mesh session port from its Hello.
        session_port: u16,
        /// True when this node accepted the authenticated TLS session.
        incoming: bool,
        /// Session id; events from sessions older than the runtime's current
        /// rotation barrier are ignored.
        generation: u64,
    },
    Disconnected {
        peer: PeerId,
        network: String,
        generation: u64,
    },
    Message {
        peer: PeerId,
        network: String,
        message: MeshMessage,
        generation: u64,
    },
    Pointer {
        peer: PeerId,
        network: Arc<str>,
        epoch: u32,
        seq: u64,
        events: Vec<InputEvent>,
        generation: u64,
    },
    /// Every session installed before `generation` has stopped; the input
    /// sequence may safely restart from a fresh TLS/UDP key epoch.
    SessionsRotated { generation: u64 },
    /// Latest session-level RFC6298 RTT estimate for one peer, in milliseconds.
    Rtt {
        peer: PeerId,
        network: String,
        generation: u64,
        srtt_ms: f64,
        rttvar_ms: f64,
        loss_hint: f64,
    },
    /// A version, identity, network, TLS, or fatal framing check failed.
    /// `peer` is absent when TLS failed before the peer authenticated.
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

#[cfg(test)]
mod wire_golden_tests {
    use super::{
        CalibrationCloseAction, CalibrationCloseError, CalibrationClosePhase, CalibrationSessionId,
    };
    use super::{MemberInfo, MeshMessage};
    use limina_proto::{
        InputEvent, OutputAnnounce, PeerId, SeamEnd, SeamKey, Side, TopologyAnnounce, TopologyEdge,
        TopologyNode,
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
            alignments: Vec::new(),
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
                version: 9,
                peer_id: peer(1),
                name: "desk".to_owned(),
                network_id: "home".to_owned(),
                udp_port: 7381,
                session_port: 7381,
                app_version: None,
                min_mesh_version: None,
            },
            concat!(
                r#"{"cmd":"hello","version":9,"peer_id":"01010101010101010101010101010101","#,
                r#""name":"desk","network_id":"home","udp_port":7381,"session_port":7381}"#,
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
                edge_push_px: None,
                edge_dwell_ms: None,
                corner_deadzone_px: None,
                pointer_scale_milli: None,
            },
            concat!(
                r#"{"cmd":"lease_claim","target":"03030303030303030303030303030303","#,
                r#""source":"02020202020202020202020202020202","epoch":7,"side":"right","#,
                r#""along":500,"to_output":0,"global_x":960,"global_y":540,"aligned":false}"#,
            ),
        );
    }

    #[test]
    fn lease_release_json_matches_golden() {
        round_trip_json(
            &MeshMessage::LeaseRelease {
                target: peer(3),
                source: peer(2),
                epoch: 7,
            },
            concat!(
                r#"{"cmd":"lease_release","target":"03030303030303030303030303030303","#,
                r#""source":"02020202020202020202020202020202","epoch":7}"#,
            ),
        );
    }

    #[test]
    fn lease_return_global_exit_coordinates_round_trip() {
        round_trip_json(
            &MeshMessage::LeaseReturn {
                target: peer(3),
                source: peer(2),
                epoch: 7,
                side: "left".to_owned(),
                along: 500,
                global_x: 960,
                global_y: 540,
            },
            concat!(
                r#"{"cmd":"lease_return","target":"03030303030303030303030303030303","#,
                r#""source":"02020202020202020202020202020202","epoch":7,"side":"left","along":500,"#,
                r#""global_x":960,"global_y":540}"#,
            ),
        );
        assert!(
            serde_json::from_str::<MeshMessage>(
                r#"{"cmd":"lease_return","target":"03030303030303030303030303030303","source":"02020202020202020202020202020202","epoch":7,"side":"left","along":500}"#
            )
            .is_err(),
            "return releases must include exact global coordinates"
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
                network_name: None,
                removed_members: Vec::new(),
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
                session_port: 0,
                app_version: None,
                min_mesh_version: None,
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
                network_name: None,
                removed_members: Vec::new(),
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
    fn global_calibration_messages_round_trip() {
        let session = CalibrationSessionId {
            opened_by: PeerId([1; 16]),
            boot: 9,
            counter: 2,
        };
        let seam = SeamKey::new(
            SeamEnd {
                peer: PeerId([1; 16]),
                output: 0,
                side: Side::Right,
            },
            SeamEnd {
                peer: PeerId([2; 16]),
                output: 0,
                side: Side::Left,
            },
        );
        let messages = [
            MeshMessage::CalibrationOpen {
                network: "home".to_owned(),
                session,
            },
            MeshMessage::CalibrationDraft {
                network: "home".to_owned(),
                session,
                seq: 3,
                owner: PeerId([1; 16]),
                seam,
                u0: 10,
                u1: 900,
                v0: 20,
                v1: 800,
                active: true,
            },
            MeshMessage::CalibrationPointer {
                network: "home".to_owned(),
                session,
                owner: PeerId([1; 16]),
                seq: 4,
                output: 0,
                x_norm: 500,
                y_norm: 700,
                active: true,
            },
            MeshMessage::CalibrationClose {
                network: "home".to_owned(),
                session,
                by: PeerId([1; 16]),
                action: CalibrationCloseAction::Save,
                phase: CalibrationClosePhase::Failed,
                revision: None,
                error: Some(CalibrationCloseError::Conflict),
            },
        ];
        for message in messages {
            let encoded = serde_json::to_string(&message).expect("encode");
            let decoded: MeshMessage = serde_json::from_str(&encoded).expect("decode");
            assert_eq!(decoded, message);
        }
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

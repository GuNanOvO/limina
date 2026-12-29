use crate::wire::caps::{
    CAP_CALIBRATION_V1, CAP_CLIPBOARD_V2, CAP_DIRECT_SEND_V1, CAP_INPUT_V1, CAP_LOCATE_CURSOR_V1,
};
use crate::wire::stream::StreamKind;
use crate::wire::{WireReject, WireResult};

pub use crate::{MAX_DIRECT_FILE_DECISION_PAYLOAD_BYTES, MAX_DIRECT_FILE_OFFER_PAYLOAD_BYTES};

pub const MSG_INPUT_DISCRETE: u16 = 0x0101;
pub const MSG_INPUT_APPLIED: u16 = 0x0102;
pub const MSG_LEASE_CLAIM: u16 = 0x0103;
pub const MSG_LEASE_ACK: u16 = 0x0104;
pub const MSG_LEASE_REJECT: u16 = 0x0105;
pub const MSG_LEASE_RETURN: u16 = 0x0106;
pub const MSG_LEASE_RELEASE: u16 = 0x0107;
pub const MSG_LEASE_HANDOFF: u16 = 0x0108;
pub const MSG_LEASE_POLICY: u16 = 0x0109;
pub const MSG_TOGGLE_EDGE_SUPPRESS: u16 = 0x010B;
pub const MSG_INPUT_REJECTED: u16 = 0x010C;
pub const MSG_LEASE_HANDOFF_REJECT: u16 = 0x010D;
pub const MSG_LEASE_HEARTBEAT: u16 = 0x010E;

pub const MSG_SESSION_HELLO: u16 = 0x0201;
pub const MSG_SESSION_REJECT: u16 = 0x0202;
pub const MSG_NETWORK_SNAPSHOT: u16 = 0x0203;
pub const MSG_TOPOLOGY_ANNOUNCE: u16 = 0x0204;
pub const MSG_OUTPUTS_ANNOUNCE: u16 = 0x0205;
pub const MSG_PRESENCE_UPDATE: u16 = 0x0206;
pub const MSG_CALIBRATION_OPEN: u16 = 0x0207;
pub const MSG_CALIBRATION_DRAFT: u16 = 0x0208;
pub const MSG_CALIBRATION_CLOSE: u16 = 0x0209;
pub const MSG_CLIPBOARD_ANNOUNCE: u16 = 0x020A;
pub const MSG_CLIPBOARD_REVOKE: u16 = 0x020B;
pub const MSG_DIAG_PING: u16 = 0x020C;
pub const MSG_DIAG_PONG: u16 = 0x020D;
pub const MSG_IDENTIFY_SCREEN: u16 = 0x020E;
pub const MSG_NETWORK_MEMBER_LEFT: u16 = 0x020F;
pub const MSG_NETWORK_CLOSED: u16 = 0x0210;
pub const MSG_DIRECT_FILE_OFFER: u16 = 0x0212;
pub const MSG_DIRECT_FILE_DECISION: u16 = 0x0213;
pub const MSG_LOCATE_CURSOR: u16 = 0x0214;

pub const MAX_INPUT_PAYLOAD_BYTES: u32 = 16 * 1024;
pub const MAX_LEASE_PAYLOAD_BYTES: u32 = 2 * 1024;
pub const MAX_SESSION_PAYLOAD_BYTES: u32 = 4 * 1024;
pub const MAX_SNAPSHOT_PAYLOAD_BYTES: u32 = 512 * 1024;
pub const MAX_TOPOLOGY_PAYLOAD_BYTES: u32 = 256 * 1024;
pub const MAX_OUTPUTS_PAYLOAD_BYTES: u32 = 64 * 1024;
pub const MAX_CALIBRATION_PAYLOAD_BYTES: u32 = 16 * 1024;
pub const MAX_PRESENCE_PAYLOAD_BYTES: u32 = 4 * 1024;
pub const MAX_DIAG_PAYLOAD_BYTES: u32 = 1024;
pub const MAX_IDENTIFY_PAYLOAD_BYTES: u32 = 1024;
pub const MAX_TOGGLE_PAYLOAD_BYTES: u32 = 1024;
pub const MAX_CLIPBOARD_ANNOUNCE_PAYLOAD_BYTES: u32 = 16 * 1024;
pub const MAX_CLIPBOARD_REVOKE_PAYLOAD_BYTES: u32 = 1024;
pub const MAX_LOCATE_PAYLOAD_BYTES: u32 = 256;

pub const MAX_NETWORK_MEMBERS: usize = 64;
pub const MAX_NETWORK_TOMBSTONES: usize = 128;
pub const MAX_TOPOLOGY_NODES: usize = 64;
pub const MAX_TOPOLOGY_EDGES: usize = 256;
pub const MAX_TOPOLOGY_ALIGNMENTS: usize = 128;
pub const MAX_OUTPUTS: usize = 64;

/// Session state in which a frame is being decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateState {
    PreAuth,
    Authenticated,
    ActiveNetworkOnly,
}

impl GateState {
    pub const fn allows(self, required: Self) -> bool {
        match required {
            Self::PreAuth => matches!(self, Self::PreAuth),
            Self::Authenticated => matches!(self, Self::Authenticated | Self::ActiveNetworkOnly),
            Self::ActiveNetworkOnly => matches!(self, Self::ActiveNetworkOnly),
        }
    }
}

/// Static properties of every frame-level LWP v1 message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageSpec {
    pub msg_type: u16,
    pub lane: StreamKind,
    pub required_cap: u64,
    pub max_payload_bytes: u32,
    pub gate: GateState,
    pub sensitive_payload: bool,
}

pub const MESSAGE_SPECS: &[MessageSpec] = &[
    MessageSpec {
        msg_type: MSG_INPUT_DISCRETE,
        lane: StreamKind::Input,
        required_cap: CAP_INPUT_V1,
        max_payload_bytes: MAX_INPUT_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: true,
    },
    MessageSpec {
        msg_type: MSG_INPUT_APPLIED,
        lane: StreamKind::Input,
        required_cap: CAP_INPUT_V1,
        max_payload_bytes: MAX_LEASE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_LEASE_CLAIM,
        lane: StreamKind::Input,
        required_cap: CAP_INPUT_V1,
        max_payload_bytes: MAX_LEASE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_LEASE_ACK,
        lane: StreamKind::Input,
        required_cap: CAP_INPUT_V1,
        max_payload_bytes: MAX_LEASE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_LEASE_REJECT,
        lane: StreamKind::Input,
        required_cap: CAP_INPUT_V1,
        max_payload_bytes: MAX_LEASE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_LEASE_RETURN,
        lane: StreamKind::Input,
        required_cap: CAP_INPUT_V1,
        max_payload_bytes: MAX_LEASE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_LEASE_RELEASE,
        lane: StreamKind::Input,
        required_cap: CAP_INPUT_V1,
        max_payload_bytes: MAX_LEASE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_LEASE_HANDOFF,
        lane: StreamKind::Input,
        required_cap: CAP_INPUT_V1,
        max_payload_bytes: MAX_LEASE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_LEASE_POLICY,
        lane: StreamKind::Input,
        required_cap: CAP_INPUT_V1,
        max_payload_bytes: MAX_LEASE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_TOGGLE_EDGE_SUPPRESS,
        lane: StreamKind::Input,
        required_cap: CAP_INPUT_V1,
        max_payload_bytes: MAX_TOGGLE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_INPUT_REJECTED,
        lane: StreamKind::Input,
        required_cap: CAP_INPUT_V1,
        max_payload_bytes: MAX_LEASE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_LEASE_HANDOFF_REJECT,
        lane: StreamKind::Input,
        required_cap: CAP_INPUT_V1,
        max_payload_bytes: MAX_LEASE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_LEASE_HEARTBEAT,
        lane: StreamKind::Input,
        required_cap: CAP_INPUT_V1,
        max_payload_bytes: MAX_LEASE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_SESSION_HELLO,
        lane: StreamKind::Control,
        required_cap: 0,
        max_payload_bytes: MAX_SESSION_PAYLOAD_BYTES,
        gate: GateState::PreAuth,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_SESSION_REJECT,
        lane: StreamKind::Control,
        required_cap: 0,
        max_payload_bytes: MAX_SESSION_PAYLOAD_BYTES,
        gate: GateState::PreAuth,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_NETWORK_SNAPSHOT,
        lane: StreamKind::Control,
        required_cap: 0,
        max_payload_bytes: MAX_SNAPSHOT_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_TOPOLOGY_ANNOUNCE,
        lane: StreamKind::Control,
        required_cap: 0,
        max_payload_bytes: MAX_TOPOLOGY_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_OUTPUTS_ANNOUNCE,
        lane: StreamKind::Control,
        required_cap: 0,
        max_payload_bytes: MAX_OUTPUTS_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_PRESENCE_UPDATE,
        lane: StreamKind::Control,
        required_cap: 0,
        max_payload_bytes: MAX_PRESENCE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_CALIBRATION_OPEN,
        lane: StreamKind::Control,
        required_cap: CAP_CALIBRATION_V1,
        max_payload_bytes: MAX_CALIBRATION_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_CALIBRATION_DRAFT,
        lane: StreamKind::Control,
        required_cap: CAP_CALIBRATION_V1,
        max_payload_bytes: MAX_CALIBRATION_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_CALIBRATION_CLOSE,
        lane: StreamKind::Control,
        required_cap: CAP_CALIBRATION_V1,
        max_payload_bytes: MAX_CALIBRATION_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_CLIPBOARD_ANNOUNCE,
        lane: StreamKind::Control,
        required_cap: CAP_CLIPBOARD_V2,
        max_payload_bytes: MAX_CLIPBOARD_ANNOUNCE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: true,
    },
    MessageSpec {
        msg_type: MSG_CLIPBOARD_REVOKE,
        lane: StreamKind::Control,
        required_cap: CAP_CLIPBOARD_V2,
        max_payload_bytes: MAX_CLIPBOARD_REVOKE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_DIRECT_FILE_OFFER,
        lane: StreamKind::Control,
        required_cap: CAP_DIRECT_SEND_V1,
        max_payload_bytes: MAX_DIRECT_FILE_OFFER_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: true,
    },
    MessageSpec {
        msg_type: MSG_DIRECT_FILE_DECISION,
        lane: StreamKind::Control,
        required_cap: CAP_DIRECT_SEND_V1,
        max_payload_bytes: MAX_DIRECT_FILE_DECISION_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: true,
    },
    MessageSpec {
        msg_type: MSG_DIAG_PING,
        lane: StreamKind::Control,
        required_cap: 0,
        max_payload_bytes: MAX_DIAG_PAYLOAD_BYTES,
        gate: GateState::Authenticated,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_DIAG_PONG,
        lane: StreamKind::Control,
        required_cap: 0,
        max_payload_bytes: MAX_DIAG_PAYLOAD_BYTES,
        gate: GateState::Authenticated,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_IDENTIFY_SCREEN,
        lane: StreamKind::Control,
        required_cap: 0,
        max_payload_bytes: MAX_IDENTIFY_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_NETWORK_MEMBER_LEFT,
        lane: StreamKind::Control,
        required_cap: 0,
        max_payload_bytes: MAX_PRESENCE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_NETWORK_CLOSED,
        lane: StreamKind::Control,
        required_cap: 0,
        max_payload_bytes: MAX_PRESENCE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
    MessageSpec {
        msg_type: MSG_LOCATE_CURSOR,
        lane: StreamKind::Control,
        required_cap: CAP_LOCATE_CURSOR_V1,
        max_payload_bytes: MAX_LOCATE_PAYLOAD_BYTES,
        gate: GateState::ActiveNetworkOnly,
        sensitive_payload: false,
    },
];

pub fn message_spec(msg_type: u16) -> Option<&'static MessageSpec> {
    MESSAGE_SPECS.iter().find(|spec| spec.msg_type == msg_type)
}

pub fn require_message_spec(msg_type: u16) -> WireResult<&'static MessageSpec> {
    message_spec(msg_type).ok_or(WireReject::UnknownMessage(msg_type))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyTarget {
    Frame { msg_type: u16, lane: StreamKind },
    Lane0Datagram { datagram_kind: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegacyMessageMapping {
    pub legacy_name: &'static str,
    pub target: LegacyTarget,
}

/// Legacy mesh message names and their LWP frame or Lane 0 datagram targets.
///
/// `LocateCursor` is intentionally absent: it is a new native LWP control
/// frame `MSG_LOCATE_CURSOR` with no legacy `MeshMessage` mapping to preserve.
/// `CalibrationPointer` maps to a Lane 0 datagram.
pub const LEGACY_MESSAGE_MAP: [LegacyMessageMapping; 32] = [
    LegacyMessageMapping {
        legacy_name: "Hello",
        target: LegacyTarget::Frame {
            msg_type: MSG_SESSION_HELLO,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "Input",
        target: LegacyTarget::Frame {
            msg_type: MSG_INPUT_DISCRETE,
            lane: StreamKind::Input,
        },
    },
    LegacyMessageMapping {
        legacy_name: "InputRejected",
        target: LegacyTarget::Frame {
            msg_type: MSG_INPUT_REJECTED,
            lane: StreamKind::Input,
        },
    },
    LegacyMessageMapping {
        legacy_name: "IdentifyScreen",
        target: LegacyTarget::Frame {
            msg_type: MSG_IDENTIFY_SCREEN,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "ToggleEdgeSuppress",
        target: LegacyTarget::Frame {
            msg_type: MSG_TOGGLE_EDGE_SUPPRESS,
            lane: StreamKind::Input,
        },
    },
    LegacyMessageMapping {
        legacy_name: "LeaseClaim",
        target: LegacyTarget::Frame {
            msg_type: MSG_LEASE_CLAIM,
            lane: StreamKind::Input,
        },
    },
    LegacyMessageMapping {
        legacy_name: "LeasePolicy",
        target: LegacyTarget::Frame {
            msg_type: MSG_LEASE_POLICY,
            lane: StreamKind::Input,
        },
    },
    LegacyMessageMapping {
        legacy_name: "LeaseAck",
        target: LegacyTarget::Frame {
            msg_type: MSG_LEASE_ACK,
            lane: StreamKind::Input,
        },
    },
    LegacyMessageMapping {
        legacy_name: "LeaseReject",
        target: LegacyTarget::Frame {
            msg_type: MSG_LEASE_REJECT,
            lane: StreamKind::Input,
        },
    },
    LegacyMessageMapping {
        legacy_name: "LeaseRelease",
        target: LegacyTarget::Frame {
            msg_type: MSG_LEASE_RELEASE,
            lane: StreamKind::Input,
        },
    },
    LegacyMessageMapping {
        legacy_name: "LeaseReturn",
        target: LegacyTarget::Frame {
            msg_type: MSG_LEASE_RETURN,
            lane: StreamKind::Input,
        },
    },
    LegacyMessageMapping {
        legacy_name: "LeaseHandoff",
        target: LegacyTarget::Frame {
            msg_type: MSG_LEASE_HANDOFF,
            lane: StreamKind::Input,
        },
    },
    LegacyMessageMapping {
        legacy_name: "LeaseHandoffReject",
        target: LegacyTarget::Frame {
            msg_type: MSG_LEASE_HANDOFF_REJECT,
            lane: StreamKind::Input,
        },
    },
    LegacyMessageMapping {
        legacy_name: "InputApplied",
        target: LegacyTarget::Frame {
            msg_type: MSG_INPUT_APPLIED,
            lane: StreamKind::Input,
        },
    },
    LegacyMessageMapping {
        legacy_name: "Heartbeat",
        target: LegacyTarget::Frame {
            msg_type: MSG_LEASE_HEARTBEAT,
            lane: StreamKind::Input,
        },
    },
    LegacyMessageMapping {
        legacy_name: "NetworkMemberPresence",
        target: LegacyTarget::Frame {
            msg_type: MSG_PRESENCE_UPDATE,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "NetworkMemberLeft",
        target: LegacyTarget::Frame {
            msg_type: MSG_NETWORK_MEMBER_LEFT,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "NetworkClosed",
        target: LegacyTarget::Frame {
            msg_type: MSG_NETWORK_CLOSED,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "NetworkSnapshot",
        target: LegacyTarget::Frame {
            msg_type: MSG_NETWORK_SNAPSHOT,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "Topology",
        target: LegacyTarget::Frame {
            msg_type: MSG_TOPOLOGY_ANNOUNCE,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "CalibrationOpen",
        target: LegacyTarget::Frame {
            msg_type: MSG_CALIBRATION_OPEN,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "CalibrationDraft",
        target: LegacyTarget::Frame {
            msg_type: MSG_CALIBRATION_DRAFT,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "CalibrationPointer",
        target: LegacyTarget::Lane0Datagram {
            datagram_kind: 0x02,
        },
    },
    LegacyMessageMapping {
        legacy_name: "CalibrationClose",
        target: LegacyTarget::Frame {
            msg_type: MSG_CALIBRATION_CLOSE,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "Outputs",
        target: LegacyTarget::Frame {
            msg_type: MSG_OUTPUTS_ANNOUNCE,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "ClipboardAnnounce",
        target: LegacyTarget::Frame {
            msg_type: MSG_CLIPBOARD_ANNOUNCE,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "ClipboardRevoke",
        target: LegacyTarget::Frame {
            msg_type: MSG_CLIPBOARD_REVOKE,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "DirectFileOffer",
        target: LegacyTarget::Frame {
            msg_type: MSG_DIRECT_FILE_OFFER,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "DirectFileDecision",
        target: LegacyTarget::Frame {
            msg_type: MSG_DIRECT_FILE_DECISION,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "Ping",
        target: LegacyTarget::Frame {
            msg_type: MSG_DIAG_PING,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "Pong",
        target: LegacyTarget::Frame {
            msg_type: MSG_DIAG_PONG,
            lane: StreamKind::Control,
        },
    },
    LegacyMessageMapping {
        legacy_name: "Reject",
        target: LegacyTarget::Frame {
            msg_type: MSG_SESSION_REJECT,
            lane: StreamKind::Control,
        },
    },
];

use serde::{Deserialize, Serialize};

use crate::wire::cbor::ByteBuf;
use crate::wire::registry::{
    MAX_NETWORK_MEMBERS, MAX_NETWORK_TOMBSTONES, MAX_OUTPUTS, MAX_TOPOLOGY_ALIGNMENTS,
    MAX_TOPOLOGY_EDGES, MAX_TOPOLOGY_NODES, MSG_CALIBRATION_CLOSE, MSG_CALIBRATION_DRAFT,
    MSG_CALIBRATION_OPEN, MSG_CLIPBOARD_ANNOUNCE, MSG_CLIPBOARD_REVOKE, MSG_DIAG_PING,
    MSG_DIAG_PONG, MSG_DIRECT_FILE_DECISION, MSG_DIRECT_FILE_OFFER, MSG_IDENTIFY_SCREEN,
    MSG_INPUT_APPLIED, MSG_INPUT_DISCRETE, MSG_INPUT_REJECTED, MSG_LEASE_ACK, MSG_LEASE_CLAIM,
    MSG_LEASE_HANDOFF, MSG_LEASE_HANDOFF_REJECT, MSG_LEASE_HEARTBEAT, MSG_LEASE_POLICY,
    MSG_LEASE_REJECT, MSG_LEASE_RELEASE, MSG_LEASE_RETURN, MSG_LOCATE_CURSOR, MSG_NETWORK_CLOSED,
    MSG_NETWORK_MEMBER_LEFT, MSG_NETWORK_SNAPSHOT, MSG_OUTPUTS_ANNOUNCE, MSG_PRESENCE_UPDATE,
    MSG_SESSION_HELLO, MSG_SESSION_REJECT, MSG_TOGGLE_EDGE_SUPPRESS, MSG_TOPOLOGY_ANNOUNCE,
};
use crate::wire::session::{SessionHello, SessionReject};
use crate::wire::{WireReject, WireResult};
use crate::{
    ClipboardAnnounce, ClipboardRevoke, DirectFileDecision, DirectFileOffer, InputEvent,
    OutputAnnounce, PeerId, SeamKey, Side, TopologyAnnounce,
};

fn valid_along(along: u16) -> WireResult<()> {
    if along > 1000 {
        return Err(WireReject::InvalidMessage("along coordinate out of range"));
    }
    Ok(())
}

fn validate_policy_fields(
    edge_dwell_ms: Option<u64>,
    corner_deadzone_px: Option<u16>,
    pointer_scale_milli: Option<u16>,
) -> WireResult<()> {
    if edge_dwell_ms.is_some_and(|value| value > 5_000) {
        return Err(WireReject::InvalidMessage("edge_dwell_ms out of range"));
    }
    if corner_deadzone_px.is_some_and(|value| value > 128) {
        return Err(WireReject::InvalidMessage(
            "corner_deadzone_px out of range",
        ));
    }
    if pointer_scale_milli.is_some_and(|value| !(200..=5_000).contains(&value)) {
        return Err(WireReject::InvalidMessage(
            "pointer_scale_milli out of range",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputDiscrete {
    pub epoch: u64,
    pub seq: u64,
    pub events: Vec<InputEvent>,
}

impl InputDiscrete {
    pub fn validate(&self) -> WireResult<()> {
        if self.seq == 0 {
            return Err(WireReject::InvalidMessage(
                "input discrete sequence must be non-zero",
            ));
        }
        if self.events.len() > 512 {
            return Err(WireReject::InvalidMessage(
                "input discrete event batch exceeds 512 events",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputApplied {
    pub target: PeerId,
    pub source: PeerId,
    pub epoch: u64,
    pub seq: u64,
}

impl InputApplied {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputRejected {
    pub source: PeerId,
    pub epoch: u64,
    pub seq: u64,
    pub reason: String,
}

impl InputRejected {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseClaim {
    pub target: PeerId,
    pub source: PeerId,
    pub epoch: u64,
    pub side: Option<Side>,
    pub along: u16,
    pub to_output: u16,
    pub global_x: i32,
    pub global_y: i32,
    pub aligned: bool,
    pub edge_push_px: Option<u16>,
    pub edge_dwell_ms: Option<u64>,
    pub corner_deadzone_px: Option<u16>,
    pub pointer_scale_milli: Option<u16>,
    pub pause_edge_while_modifier_held: Option<bool>,
    pub suppress_edges: Option<bool>,
}

impl LeaseClaim {
    pub fn validate(&self) -> WireResult<()> {
        valid_along(self.along)?;
        validate_policy_fields(
            self.edge_dwell_ms,
            self.corner_deadzone_px,
            self.pointer_scale_milli,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseAck {
    pub target: PeerId,
    pub source: PeerId,
    pub epoch: u64,
}

impl LeaseAck {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseReject {
    pub target: PeerId,
    pub source: PeerId,
    pub epoch: u64,
    pub reason: String,
}

impl LeaseReject {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseReturn {
    pub target: PeerId,
    pub source: PeerId,
    pub epoch: u64,
    pub side: Side,
    pub along: u16,
    pub global_x: i32,
    pub global_y: i32,
}

impl LeaseReturn {
    pub fn validate(&self) -> WireResult<()> {
        valid_along(self.along)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRelease {
    pub target: PeerId,
    pub source: PeerId,
    pub epoch: u64,
    pub reason: Option<String>,
}

impl LeaseRelease {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseHandoff {
    pub owner: PeerId,
    pub from: PeerId,
    pub to: PeerId,
    pub epoch: u64,
    pub handoff_id: u64,
    pub side: Option<Side>,
    pub along: u16,
    pub to_output: u16,
    pub global_x: i32,
    pub global_y: i32,
    pub aligned: bool,
}

impl LeaseHandoff {
    pub fn validate(&self) -> WireResult<()> {
        valid_along(self.along)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseHandoffReject {
    pub owner: PeerId,
    pub from: PeerId,
    pub to: PeerId,
    pub epoch: u64,
    pub handoff_id: u64,
    pub reason: String,
}

impl LeaseHandoffReject {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeasePolicy {
    pub target: PeerId,
    pub source: PeerId,
    pub epoch: u64,
    pub edge_push_px: Option<u16>,
    pub edge_dwell_ms: Option<u64>,
    pub corner_deadzone_px: Option<u16>,
    pub pointer_scale_milli: Option<u16>,
    pub pause_edge_while_modifier_held: Option<bool>,
    pub suppress_edges: Option<bool>,
}

impl LeasePolicy {
    pub fn validate(&self) -> WireResult<()> {
        validate_policy_fields(
            self.edge_dwell_ms,
            self.corner_deadzone_px,
            self.pointer_scale_milli,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseHeartbeat {
    pub target: PeerId,
    pub source: PeerId,
    pub epoch: u64,
}

impl LeaseHeartbeat {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToggleEdgeSuppress {
    pub target: PeerId,
}

impl ToggleEdgeSuppress {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberInfo {
    pub peer_id: PeerId,
    pub name: String,
    pub address: Option<String>,
    pub cert: Option<ByteBuf>,
    pub session_port: u16,
}

impl MemberInfo {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CalibrationSessionId {
    pub opened_by: PeerId,
    pub boot: u64,
    pub counter: u64,
}

impl CalibrationSessionId {
    pub fn validate(&self) -> WireResult<()> {
        if self.boot == 0 || self.counter == 0 {
            return Err(WireReject::InvalidMessage("calibration session id is zero"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationCloseAction {
    Save,
    Reset,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationClosePhase {
    Request,
    Committed,
    Reset,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationCloseError {
    Conflict,
    InvalidRange,
    StaleRevision,
    TableFull,
    GeometryUnavailable,
    NotOwner,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkSnapshot {
    pub network: String,
    pub network_name: Option<String>,
    pub removed_members: Vec<PeerId>,
    pub epoch: u64,
    pub members: Vec<MemberInfo>,
    pub topology: Option<TopologyAnnounce>,
}

impl NetworkSnapshot {
    pub fn validate(&self) -> WireResult<()> {
        if self.members.len() > MAX_NETWORK_MEMBERS {
            return Err(WireReject::InvalidMessage("too many network members"));
        }
        if self.removed_members.len() > MAX_NETWORK_TOMBSTONES {
            return Err(WireReject::InvalidMessage("too many removed members"));
        }
        for member in &self.members {
            member.validate()?;
        }
        if let Some(topology) = &self.topology {
            validate_topology_announce(topology)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyMessage {
    pub network: String,
    pub topology: TopologyAnnounce,
}

impl TopologyMessage {
    pub fn validate(&self) -> WireResult<()> {
        validate_topology_announce(&self.topology)
    }
}

fn validate_topology_announce(topology: &TopologyAnnounce) -> WireResult<()> {
    if topology.nodes.len() > MAX_TOPOLOGY_NODES {
        return Err(WireReject::InvalidMessage("too many topology nodes"));
    }
    if topology.edges.len() > MAX_TOPOLOGY_EDGES {
        return Err(WireReject::InvalidMessage("too many topology edges"));
    }
    if topology.alignments.len() > MAX_TOPOLOGY_ALIGNMENTS {
        return Err(WireReject::InvalidMessage("too many topology alignments"));
    }
    for alignment in &topology.alignments {
        for value in [alignment.u0, alignment.u1, alignment.v0, alignment.v1] {
            if !value.is_finite() {
                return Err(WireReject::InvalidMessage("non-finite seam calibration"));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputsAnnounce {
    pub peer: PeerId,
    pub revision: u64,
    pub outputs: Vec<OutputAnnounce>,
}

impl OutputsAnnounce {
    pub fn validate(&self) -> WireResult<()> {
        if self.outputs.len() > MAX_OUTPUTS {
            return Err(WireReject::InvalidMessage("too many outputs"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceUpdate {
    pub network: String,
    pub epoch: u64,
    pub peer: PeerId,
    pub away: bool,
}

impl PresenceUpdate {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkMemberLeft {
    pub network: String,
    pub epoch: u64,
    pub peer: PeerId,
}

impl NetworkMemberLeft {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkClosed {
    pub network: String,
    pub epoch: u64,
    pub by: PeerId,
}

impl NetworkClosed {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentifyScreen {
    pub target: PeerId,
    pub output: u16,
}

impl IdentifyScreen {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LocateCursor;

impl LocateCursor {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationOpen {
    pub network: String,
    pub session: CalibrationSessionId,
}

impl CalibrationOpen {
    pub fn validate(&self) -> WireResult<()> {
        self.session.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationDraft {
    pub network: String,
    pub session: CalibrationSessionId,
    pub seq: u64,
    pub owner: PeerId,
    pub seam: SeamKey,
    pub u0: u16,
    pub u1: u16,
    pub v0: u16,
    pub v1: u16,
    pub active: bool,
}

impl CalibrationDraft {
    pub fn validate(&self) -> WireResult<()> {
        self.session.validate()?;
        for value in [self.u0, self.u1, self.v0, self.v1] {
            if value > 1000 {
                return Err(WireReject::InvalidMessage(
                    "calibration draft coordinate out of range",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationClose {
    pub network: String,
    pub session: CalibrationSessionId,
    pub by: PeerId,
    pub action: CalibrationCloseAction,
    pub phase: CalibrationClosePhase,
    pub revision: Option<u64>,
    pub error: Option<CalibrationCloseError>,
}

impl CalibrationClose {
    pub fn validate(&self) -> WireResult<()> {
        self.session.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagPing {
    pub seq: u64,
}

impl DiagPing {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagPong {
    pub seq: u64,
}

impl DiagPong {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireMessage {
    InputDiscrete(InputDiscrete),
    InputApplied(InputApplied),
    InputRejected(InputRejected),
    LeaseClaim(LeaseClaim),
    LeaseAck(LeaseAck),
    LeaseReject(LeaseReject),
    LeaseReturn(LeaseReturn),
    LeaseRelease(LeaseRelease),
    LeaseHandoff(LeaseHandoff),
    LeaseHandoffReject(LeaseHandoffReject),
    LeasePolicy(LeasePolicy),
    LeaseHeartbeat(LeaseHeartbeat),
    ToggleEdgeSuppress(ToggleEdgeSuppress),
    SessionHello(SessionHello),
    SessionReject(SessionReject),
    NetworkSnapshot(NetworkSnapshot),
    Topology(TopologyMessage),
    Outputs(OutputsAnnounce),
    Presence(PresenceUpdate),
    NetworkMemberLeft(NetworkMemberLeft),
    NetworkClosed(NetworkClosed),
    IdentifyScreen(IdentifyScreen),
    LocateCursor(LocateCursor),
    CalibrationOpen(CalibrationOpen),
    CalibrationDraft(CalibrationDraft),
    CalibrationClose(CalibrationClose),
    DiagPing(DiagPing),
    DiagPong(DiagPong),
    ClipboardAnnounce(ClipboardAnnounce),
    ClipboardRevoke(ClipboardRevoke),
    DirectFileOffer(DirectFileOffer),
    DirectFileDecision(DirectFileDecision),
}

impl WireMessage {
    pub fn msg_type(&self) -> u16 {
        match self {
            Self::InputDiscrete(_) => MSG_INPUT_DISCRETE,
            Self::InputApplied(_) => MSG_INPUT_APPLIED,
            Self::InputRejected(_) => MSG_INPUT_REJECTED,
            Self::LeaseClaim(_) => MSG_LEASE_CLAIM,
            Self::LeaseAck(_) => MSG_LEASE_ACK,
            Self::LeaseReject(_) => MSG_LEASE_REJECT,
            Self::LeaseReturn(_) => MSG_LEASE_RETURN,
            Self::LeaseRelease(_) => MSG_LEASE_RELEASE,
            Self::LeaseHandoff(_) => MSG_LEASE_HANDOFF,
            Self::LeaseHandoffReject(_) => MSG_LEASE_HANDOFF_REJECT,
            Self::LeasePolicy(_) => MSG_LEASE_POLICY,
            Self::LeaseHeartbeat(_) => MSG_LEASE_HEARTBEAT,
            Self::ToggleEdgeSuppress(_) => MSG_TOGGLE_EDGE_SUPPRESS,
            Self::SessionHello(_) => MSG_SESSION_HELLO,
            Self::SessionReject(_) => MSG_SESSION_REJECT,
            Self::NetworkSnapshot(_) => MSG_NETWORK_SNAPSHOT,
            Self::Topology(_) => MSG_TOPOLOGY_ANNOUNCE,
            Self::Outputs(_) => MSG_OUTPUTS_ANNOUNCE,
            Self::Presence(_) => MSG_PRESENCE_UPDATE,
            Self::NetworkMemberLeft(_) => MSG_NETWORK_MEMBER_LEFT,
            Self::NetworkClosed(_) => MSG_NETWORK_CLOSED,
            Self::IdentifyScreen(_) => MSG_IDENTIFY_SCREEN,
            Self::LocateCursor(_) => MSG_LOCATE_CURSOR,
            Self::CalibrationOpen(_) => MSG_CALIBRATION_OPEN,
            Self::CalibrationDraft(_) => MSG_CALIBRATION_DRAFT,
            Self::CalibrationClose(_) => MSG_CALIBRATION_CLOSE,
            Self::DiagPing(_) => MSG_DIAG_PING,
            Self::DiagPong(_) => MSG_DIAG_PONG,
            Self::ClipboardAnnounce(_) => MSG_CLIPBOARD_ANNOUNCE,
            Self::ClipboardRevoke(_) => MSG_CLIPBOARD_REVOKE,
            Self::DirectFileOffer(_) => MSG_DIRECT_FILE_OFFER,
            Self::DirectFileDecision(_) => MSG_DIRECT_FILE_DECISION,
        }
    }

    pub fn validate(&self) -> WireResult<()> {
        match self {
            Self::InputDiscrete(message) => message.validate(),
            Self::InputApplied(message) => message.validate(),
            Self::InputRejected(message) => message.validate(),
            Self::LeaseClaim(message) => message.validate(),
            Self::LeaseAck(message) => message.validate(),
            Self::LeaseReject(message) => message.validate(),
            Self::LeaseReturn(message) => message.validate(),
            Self::LeaseRelease(message) => message.validate(),
            Self::LeaseHandoff(message) => message.validate(),
            Self::LeaseHandoffReject(message) => message.validate(),
            Self::LeasePolicy(message) => message.validate(),
            Self::LeaseHeartbeat(message) => message.validate(),
            Self::ToggleEdgeSuppress(message) => message.validate(),
            Self::SessionHello(message) => message.validate(),
            Self::SessionReject(message) => message.validate(),
            Self::NetworkSnapshot(message) => message.validate(),
            Self::Topology(message) => message.validate(),
            Self::Outputs(message) => message.validate(),
            Self::Presence(message) => message.validate(),
            Self::NetworkMemberLeft(message) => message.validate(),
            Self::NetworkClosed(message) => message.validate(),
            Self::LocateCursor(message) => message.validate(),
            Self::IdentifyScreen(message) => message.validate(),
            Self::CalibrationOpen(message) => message.validate(),
            Self::CalibrationDraft(message) => message.validate(),
            Self::CalibrationClose(message) => message.validate(),
            Self::DiagPing(message) => message.validate(),
            Self::DiagPong(message) => message.validate(),
            Self::ClipboardAnnounce(message) => {
                if message.validate() {
                    Ok(())
                } else {
                    Err(WireReject::InvalidMessage("invalid clipboard announcement"))
                }
            }
            Self::ClipboardRevoke(message) => {
                if message.validate() {
                    Ok(())
                } else {
                    Err(WireReject::InvalidMessage("invalid clipboard revocation"))
                }
            }
            Self::DirectFileOffer(message) => {
                if message.validate() {
                    Ok(())
                } else {
                    Err(WireReject::InvalidMessage("invalid direct file offer"))
                }
            }
            Self::DirectFileDecision(message) => {
                if message.validate() {
                    Ok(())
                } else {
                    Err(WireReject::InvalidMessage("invalid direct file decision"))
                }
            }
        }
    }
}

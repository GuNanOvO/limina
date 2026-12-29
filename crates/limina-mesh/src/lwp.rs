//! Conversion between the internal mesh message API and the LWP v1 codec.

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

use limina_proto::wire as lw;
use limina_proto::{InputBatch, InputEvent, PeerId, Side};

use crate::protocol::{
    CalibrationCloseAction, CalibrationCloseError, CalibrationClosePhase, CalibrationSessionId,
    MemberInfo, MeshMessage,
};

pub(crate) const LOCAL_CAPABILITIES: u64 = lw::CAP_INPUT_V1
    | lw::CAP_KEY_REDUNDANT_TAIL
    | lw::CAP_CALIBRATION_V1
    | lw::CAP_DIRECT_SEND_V1
    | lw::CAP_CLIPBOARD_V2
    | lw::CAP_FILES_BULK_V1
    | lw::CAP_LZ4_CHUNK
    | lw::CAP_LOCATE_CURSOR_V1;

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(crate) fn peer_hex(peer: PeerId) -> String {
    hex(&peer.0)
}

pub(crate) fn parse_peer(text: &str, field: &str) -> Result<PeerId, String> {
    limina_proto::parse_peer_id_hex(text).ok_or_else(|| format!("invalid {field} peer id"))
}

pub(crate) fn parse_side(text: &str) -> Result<Side, String> {
    Side::parse(text).ok_or_else(|| format!("invalid side {text:?}"))
}

fn optional_side(side: Option<&str>) -> Result<Option<Side>, String> {
    side.map(parse_side).transpose()
}

fn parse_calibration_session(
    session: &CalibrationSessionId,
) -> Result<lw::CalibrationSessionId, String> {
    if session.boot == 0 || session.counter == 0 {
        return Err("calibration session id is zero".to_owned());
    }
    Ok(lw::CalibrationSessionId {
        opened_by: session.opened_by,
        boot: session.boot,
        counter: session.counter,
    })
}

fn calibration_session_from_wire(session: lw::CalibrationSessionId) -> CalibrationSessionId {
    CalibrationSessionId {
        opened_by: session.opened_by,
        boot: session.boot,
        counter: session.counter,
    }
}

fn member_to_wire(member: &MemberInfo) -> Result<lw::MemberInfo, String> {
    let peer_id = parse_peer(&member.peer_id, "member")?;
    let cert = match &member.cert {
        Some(text) => Some(lw::ByteBuf(
            limina_proto::decode_hex(text)
                .ok_or_else(|| "invalid snapshot certificate hex".to_owned())?,
        )),
        None => None,
    };
    Ok(lw::MemberInfo {
        peer_id,
        name: member.name.clone(),
        address: member.address.clone(),
        cert,
        session_port: member.session_port,
    })
}

fn member_from_wire(member: lw::MemberInfo) -> MemberInfo {
    MemberInfo {
        peer_id: peer_hex(member.peer_id),
        name: member.name,
        address: member.address,
        cert: member.cert.map(|bytes| hex(bytes.as_slice())),
        session_port: member.session_port,
    }
}

pub(crate) fn session_hello(name: &str, network: &str, session_port: u16) -> lw::SessionHello {
    let os_kind = if cfg!(target_os = "windows") {
        lw::OsKind::Windows
    } else if cfg!(target_os = "macos") {
        lw::OsKind::MacOs
    } else if cfg!(unix) {
        lw::OsKind::Linux
    } else {
        lw::OsKind::Other
    };
    let app_version = if crate::APP_VERSION.is_empty() {
        "unknown".to_owned()
    } else {
        crate::APP_VERSION.to_owned()
    };
    lw::SessionHello {
        protocol_major: lw::PROTOCOL_MAJOR,
        protocol_minor: lw::PROTOCOL_MINOR,
        min_supported_minor: lw::PROTOCOL_MINOR,
        capabilities: LOCAL_CAPABILITIES,
        app_version,
        network_id: network.to_owned(),
        device_name: if name.is_empty() {
            "Limina".to_owned()
        } else {
            name.to_owned()
        },
        os_kind,
        session_port,
    }
}

fn close_action_to_wire(action: CalibrationCloseAction) -> lw::CalibrationCloseAction {
    match action {
        CalibrationCloseAction::Save => lw::CalibrationCloseAction::Save,
        CalibrationCloseAction::Reset => lw::CalibrationCloseAction::Reset,
        CalibrationCloseAction::Cancel => lw::CalibrationCloseAction::Cancel,
    }
}

fn close_action_from_wire(action: lw::CalibrationCloseAction) -> CalibrationCloseAction {
    match action {
        lw::CalibrationCloseAction::Save => CalibrationCloseAction::Save,
        lw::CalibrationCloseAction::Reset => CalibrationCloseAction::Reset,
        lw::CalibrationCloseAction::Cancel => CalibrationCloseAction::Cancel,
    }
}

fn close_phase_to_wire(phase: CalibrationClosePhase) -> lw::CalibrationClosePhase {
    match phase {
        CalibrationClosePhase::Request => lw::CalibrationClosePhase::Request,
        CalibrationClosePhase::Committed => lw::CalibrationClosePhase::Committed,
        CalibrationClosePhase::Reset => lw::CalibrationClosePhase::Reset,
        CalibrationClosePhase::Cancelled => lw::CalibrationClosePhase::Cancelled,
        CalibrationClosePhase::Failed => lw::CalibrationClosePhase::Failed,
    }
}

fn close_phase_from_wire(phase: lw::CalibrationClosePhase) -> CalibrationClosePhase {
    match phase {
        lw::CalibrationClosePhase::Request => CalibrationClosePhase::Request,
        lw::CalibrationClosePhase::Committed => CalibrationClosePhase::Committed,
        lw::CalibrationClosePhase::Reset => CalibrationClosePhase::Reset,
        lw::CalibrationClosePhase::Cancelled => CalibrationClosePhase::Cancelled,
        lw::CalibrationClosePhase::Failed => CalibrationClosePhase::Failed,
    }
}

fn close_error_to_wire(error: CalibrationCloseError) -> lw::CalibrationCloseError {
    match error {
        CalibrationCloseError::Conflict => lw::CalibrationCloseError::Conflict,
        CalibrationCloseError::InvalidRange => lw::CalibrationCloseError::InvalidRange,
        CalibrationCloseError::StaleRevision => lw::CalibrationCloseError::StaleRevision,
        CalibrationCloseError::TableFull => lw::CalibrationCloseError::TableFull,
        CalibrationCloseError::GeometryUnavailable => {
            lw::CalibrationCloseError::GeometryUnavailable
        }
        CalibrationCloseError::NotOwner => lw::CalibrationCloseError::NotOwner,
    }
}

fn close_error_from_wire(error: lw::CalibrationCloseError) -> CalibrationCloseError {
    match error {
        lw::CalibrationCloseError::Conflict => CalibrationCloseError::Conflict,
        lw::CalibrationCloseError::InvalidRange => CalibrationCloseError::InvalidRange,
        lw::CalibrationCloseError::StaleRevision => CalibrationCloseError::StaleRevision,
        lw::CalibrationCloseError::TableFull => CalibrationCloseError::TableFull,
        lw::CalibrationCloseError::GeometryUnavailable => {
            CalibrationCloseError::GeometryUnavailable
        }
        lw::CalibrationCloseError::NotOwner => CalibrationCloseError::NotOwner,
    }
}

pub(crate) fn to_wire_frame(message: &MeshMessage) -> Result<lw::WireMessage, String> {
    match message {
        MeshMessage::Hello {
            network_id,
            session_port,
            app_version,
            name,
            ..
        } => {
            let mut hello = session_hello(name, network_id, *session_port);
            if let Some(version) = app_version
                && !version.is_empty()
                && version.len() <= lw::MAX_APP_VERSION_BYTES
            {
                hello.app_version = version.clone();
            }
            Ok(lw::WireMessage::SessionHello(hello))
        }
        MeshMessage::Reject {
            code,
            message,
            app_version,
        } => Ok(lw::WireMessage::SessionReject(lw::SessionReject {
            code: *code,
            message: message.clone(),
            app_version: app_version.clone(),
            local_major: lw::PROTOCOL_MAJOR,
            local_minor: lw::PROTOCOL_MINOR,
        })),
        MeshMessage::Input {
            epoch,
            seq,
            events,
            source: _,
        } => Ok(lw::WireMessage::InputDiscrete(lw::InputDiscrete {
            epoch: *epoch,
            seq: *seq,
            events: events.clone(),
        })),
        MeshMessage::InputApplied {
            target,
            source,
            epoch,
            seq,
        } => Ok(lw::WireMessage::InputApplied(lw::InputApplied {
            target: parse_peer(target, "target")?,
            source: parse_peer(source, "source")?,
            epoch: *epoch,
            seq: *seq,
        })),
        MeshMessage::InputRejected {
            source,
            epoch,
            seq,
            reason,
        } => Ok(lw::WireMessage::InputRejected(lw::InputRejected {
            source: parse_peer(source, "source")?,
            epoch: *epoch,
            seq: *seq,
            reason: reason.clone(),
        })),
        MeshMessage::IdentifyScreen { target, output } => {
            Ok(lw::WireMessage::IdentifyScreen(lw::IdentifyScreen {
                target: parse_peer(target, "target")?,
                output: *output,
            }))
        }
        MeshMessage::ToggleEdgeSuppress { target } => Ok(lw::WireMessage::ToggleEdgeSuppress(
            lw::ToggleEdgeSuppress {
                target: parse_peer(target, "target")?,
            },
        )),
        MeshMessage::LocateCursor => Ok(lw::WireMessage::LocateCursor(lw::LocateCursor)),
        MeshMessage::LeaseClaim {
            target,
            source,
            epoch,
            side,
            along,
            to_output,
            global_x,
            global_y,
            aligned,
            edge_push_px,
            edge_dwell_ms,
            corner_deadzone_px,
            pointer_scale_milli,
            pause_edge_while_modifier_held,
            suppress_edges,
        } => Ok(lw::WireMessage::LeaseClaim(lw::LeaseClaim {
            target: parse_peer(target, "target")?,
            source: parse_peer(source, "source")?,
            epoch: *epoch,
            side: optional_side(side.as_deref())?,
            along: *along,
            to_output: *to_output,
            global_x: *global_x,
            global_y: *global_y,
            aligned: *aligned,
            edge_push_px: *edge_push_px,
            edge_dwell_ms: *edge_dwell_ms,
            corner_deadzone_px: *corner_deadzone_px,
            pointer_scale_milli: *pointer_scale_milli,
            pause_edge_while_modifier_held: *pause_edge_while_modifier_held,
            suppress_edges: *suppress_edges,
        })),
        MeshMessage::LeasePolicy {
            target,
            source,
            epoch,
            edge_push_px,
            edge_dwell_ms,
            corner_deadzone_px,
            pointer_scale_milli,
            pause_edge_while_modifier_held,
            suppress_edges,
        } => Ok(lw::WireMessage::LeasePolicy(lw::LeasePolicy {
            target: parse_peer(target, "target")?,
            source: parse_peer(source, "source")?,
            epoch: *epoch,
            edge_push_px: *edge_push_px,
            edge_dwell_ms: *edge_dwell_ms,
            corner_deadzone_px: *corner_deadzone_px,
            pointer_scale_milli: *pointer_scale_milli,
            pause_edge_while_modifier_held: *pause_edge_while_modifier_held,
            suppress_edges: *suppress_edges,
        })),
        MeshMessage::LeaseAck {
            target,
            source,
            epoch,
        } => Ok(lw::WireMessage::LeaseAck(lw::LeaseAck {
            target: parse_peer(target, "target")?,
            source: parse_peer(source, "source")?,
            epoch: *epoch,
        })),
        MeshMessage::LeaseReject {
            target,
            source,
            epoch,
            reason,
        } => Ok(lw::WireMessage::LeaseReject(lw::LeaseReject {
            target: parse_peer(target, "target")?,
            source: parse_peer(source, "source")?,
            epoch: *epoch,
            reason: reason.clone(),
        })),
        MeshMessage::LeaseRelease {
            target,
            source,
            epoch,
        } => Ok(lw::WireMessage::LeaseRelease(lw::LeaseRelease {
            target: parse_peer(target, "target")?,
            source: parse_peer(source, "source")?,
            epoch: *epoch,
            reason: None,
        })),
        MeshMessage::LeaseReturn {
            target,
            source,
            epoch,
            side,
            along,
            global_x,
            global_y,
        } => Ok(lw::WireMessage::LeaseReturn(lw::LeaseReturn {
            target: parse_peer(target, "target")?,
            source: parse_peer(source, "source")?,
            epoch: *epoch,
            side: parse_side(side)?,
            along: *along,
            global_x: *global_x,
            global_y: *global_y,
        })),
        MeshMessage::LeaseHandoff {
            owner,
            from,
            to,
            epoch,
            handoff_id,
            side,
            along,
            to_output,
            global_x,
            global_y,
            aligned,
        } => Ok(lw::WireMessage::LeaseHandoff(lw::LeaseHandoff {
            owner: parse_peer(owner, "owner")?,
            from: parse_peer(from, "from")?,
            to: parse_peer(to, "to")?,
            epoch: *epoch,
            handoff_id: *handoff_id,
            side: optional_side(side.as_deref())?,
            along: *along,
            to_output: *to_output,
            global_x: *global_x,
            global_y: *global_y,
            aligned: *aligned,
        })),
        MeshMessage::LeaseHandoffReject {
            owner,
            from,
            to,
            epoch,
            handoff_id,
            reason,
        } => Ok(lw::WireMessage::LeaseHandoffReject(
            lw::LeaseHandoffReject {
                owner: parse_peer(owner, "owner")?,
                from: parse_peer(from, "from")?,
                to: parse_peer(to, "to")?,
                epoch: *epoch,
                handoff_id: *handoff_id,
                reason: reason.clone(),
            },
        )),
        MeshMessage::Heartbeat {
            target,
            source,
            epoch,
        } => Ok(lw::WireMessage::LeaseHeartbeat(lw::LeaseHeartbeat {
            target: parse_peer(target, "target")?,
            source: parse_peer(source, "source")?,
            epoch: *epoch,
        })),
        MeshMessage::NetworkMemberPresence {
            network,
            epoch,
            peer,
            away,
        } => Ok(lw::WireMessage::Presence(lw::PresenceUpdate {
            network: network.clone(),
            epoch: *epoch,
            peer: parse_peer(peer, "member")?,
            away: *away,
        })),
        MeshMessage::NetworkMemberLeft {
            network,
            epoch,
            peer,
        } => Ok(lw::WireMessage::NetworkMemberLeft(lw::NetworkMemberLeft {
            network: network.clone(),
            epoch: *epoch,
            peer: parse_peer(peer, "member")?,
        })),
        MeshMessage::NetworkClosed { network, epoch, by } => {
            Ok(lw::WireMessage::NetworkClosed(lw::NetworkClosed {
                network: network.clone(),
                epoch: *epoch,
                by: parse_peer(by, "closer")?,
            }))
        }
        MeshMessage::NetworkSnapshot {
            network,
            network_name,
            removed_members,
            epoch,
            members,
            topology,
        } => {
            let mut converted = Vec::with_capacity(members.len());
            for member in members {
                converted.push(member_to_wire(member)?);
            }
            Ok(lw::WireMessage::NetworkSnapshot(lw::NetworkSnapshot {
                network: network.clone(),
                network_name: network_name.clone(),
                removed_members: removed_members.clone(),
                epoch: *epoch,
                members: converted,
                topology: topology.clone(),
            }))
        }
        MeshMessage::Topology { network, topology } => {
            Ok(lw::WireMessage::Topology(lw::TopologyMessage {
                network: network.clone(),
                topology: topology.clone(),
            }))
        }
        MeshMessage::CalibrationOpen { network, session } => {
            Ok(lw::WireMessage::CalibrationOpen(lw::CalibrationOpen {
                network: network.clone(),
                session: parse_calibration_session(session)?,
            }))
        }
        MeshMessage::CalibrationDraft {
            network,
            session,
            seq,
            owner,
            seam,
            u0,
            u1,
            v0,
            v1,
            active,
        } => Ok(lw::WireMessage::CalibrationDraft(lw::CalibrationDraft {
            network: network.clone(),
            session: parse_calibration_session(session)?,
            seq: *seq,
            owner: *owner,
            seam: seam.clone(),
            u0: *u0,
            u1: *u1,
            v0: *v0,
            v1: *v1,
            active: *active,
        })),
        MeshMessage::CalibrationPointer { .. } => {
            Err("calibration pointer is a Lane 0 datagram".to_owned())
        }
        MeshMessage::CalibrationClose {
            network,
            session,
            by,
            action,
            phase,
            revision,
            error,
        } => Ok(lw::WireMessage::CalibrationClose(lw::CalibrationClose {
            network: network.clone(),
            session: parse_calibration_session(session)?,
            by: *by,
            action: close_action_to_wire(*action),
            phase: close_phase_to_wire(*phase),
            revision: *revision,
            error: error.map(close_error_to_wire),
        })),
        MeshMessage::Outputs {
            peer,
            revision,
            outputs,
        } => Ok(lw::WireMessage::Outputs(lw::OutputsAnnounce {
            peer: parse_peer(peer, "outputs")?,
            revision: *revision,
            outputs: outputs.clone(),
        })),
        MeshMessage::Ping { seq } => Ok(lw::WireMessage::DiagPing(lw::DiagPing { seq: *seq })),
        MeshMessage::Pong { seq } => Ok(lw::WireMessage::DiagPong(lw::DiagPong { seq: *seq })),
        MeshMessage::ClipboardAnnounce { announce } => {
            Ok(lw::WireMessage::ClipboardAnnounce(announce.clone()))
        }
        MeshMessage::ClipboardRevoke { revoke } => {
            Ok(lw::WireMessage::ClipboardRevoke(revoke.clone()))
        }
        MeshMessage::DirectFileOffer { offer } => {
            Ok(lw::WireMessage::DirectFileOffer(offer.clone()))
        }
        MeshMessage::DirectFileDecision { decision } => {
            Ok(lw::WireMessage::DirectFileDecision(decision.clone()))
        }
    }
}

pub(crate) fn wire_to_mesh(
    message: lw::WireMessage,
    peer: PeerId,
    _network: &str,
) -> Result<MeshMessage, String> {
    match message {
        lw::WireMessage::SessionHello(hello) => Ok(MeshMessage::Hello {
            name: hello.device_name,
            network_id: hello.network_id,
            session_port: hello.session_port,
            app_version: Some(hello.app_version),
        }),
        lw::WireMessage::SessionReject(reject) => Ok(MeshMessage::Reject {
            code: reject.code,
            message: reject.message,
            app_version: reject.app_version,
        }),
        lw::WireMessage::InputDiscrete(input) => Ok(MeshMessage::Input {
            source: peer_hex(peer),
            epoch: input.epoch,
            seq: input.seq,
            events: input.events,
        }),
        lw::WireMessage::InputApplied(applied) => Ok(MeshMessage::InputApplied {
            target: peer_hex(applied.target),
            source: peer_hex(applied.source),
            epoch: applied.epoch,
            seq: applied.seq,
        }),
        lw::WireMessage::InputRejected(rejected) => Ok(MeshMessage::InputRejected {
            source: peer_hex(rejected.source),
            epoch: rejected.epoch,
            seq: rejected.seq,
            reason: rejected.reason,
        }),
        lw::WireMessage::IdentifyScreen(message) => Ok(MeshMessage::IdentifyScreen {
            target: peer_hex(message.target),
            output: message.output,
        }),
        lw::WireMessage::ToggleEdgeSuppress(message) => Ok(MeshMessage::ToggleEdgeSuppress {
            target: peer_hex(message.target),
        }),
        lw::WireMessage::LocateCursor(_) => Ok(MeshMessage::LocateCursor),
        lw::WireMessage::LeaseClaim(message) => Ok(MeshMessage::LeaseClaim {
            target: peer_hex(message.target),
            source: peer_hex(message.source),
            epoch: message.epoch,
            side: message.side.map(|side| side.as_str().to_owned()),
            along: message.along,
            to_output: message.to_output,
            global_x: message.global_x,
            global_y: message.global_y,
            aligned: message.aligned,
            edge_push_px: message.edge_push_px,
            edge_dwell_ms: message.edge_dwell_ms,
            corner_deadzone_px: message.corner_deadzone_px,
            pointer_scale_milli: message.pointer_scale_milli,
            pause_edge_while_modifier_held: message.pause_edge_while_modifier_held,
            suppress_edges: message.suppress_edges,
        }),
        lw::WireMessage::LeasePolicy(message) => Ok(MeshMessage::LeasePolicy {
            target: peer_hex(message.target),
            source: peer_hex(message.source),
            epoch: message.epoch,
            edge_push_px: message.edge_push_px,
            edge_dwell_ms: message.edge_dwell_ms,
            corner_deadzone_px: message.corner_deadzone_px,
            pointer_scale_milli: message.pointer_scale_milli,
            pause_edge_while_modifier_held: message.pause_edge_while_modifier_held,
            suppress_edges: message.suppress_edges,
        }),
        lw::WireMessage::LeaseAck(message) => Ok(MeshMessage::LeaseAck {
            target: peer_hex(message.target),
            source: peer_hex(message.source),
            epoch: message.epoch,
        }),
        lw::WireMessage::LeaseReject(message) => Ok(MeshMessage::LeaseReject {
            target: peer_hex(message.target),
            source: peer_hex(message.source),
            epoch: message.epoch,
            reason: message.reason,
        }),
        lw::WireMessage::LeaseReturn(message) => Ok(MeshMessage::LeaseReturn {
            target: peer_hex(message.target),
            source: peer_hex(message.source),
            epoch: message.epoch,
            side: message.side.as_str().to_owned(),
            along: message.along,
            global_x: message.global_x,
            global_y: message.global_y,
        }),
        lw::WireMessage::LeaseRelease(message) => Ok(MeshMessage::LeaseRelease {
            target: peer_hex(message.target),
            source: peer_hex(message.source),
            epoch: message.epoch,
        }),
        lw::WireMessage::LeaseHandoff(message) => Ok(MeshMessage::LeaseHandoff {
            owner: peer_hex(message.owner),
            from: peer_hex(message.from),
            to: peer_hex(message.to),
            epoch: message.epoch,
            handoff_id: message.handoff_id,
            side: message.side.map(|side| side.as_str().to_owned()),
            along: message.along,
            to_output: message.to_output,
            global_x: message.global_x,
            global_y: message.global_y,
            aligned: message.aligned,
        }),
        lw::WireMessage::LeaseHandoffReject(message) => Ok(MeshMessage::LeaseHandoffReject {
            owner: peer_hex(message.owner),
            from: peer_hex(message.from),
            to: peer_hex(message.to),
            epoch: message.epoch,
            handoff_id: message.handoff_id,
            reason: message.reason,
        }),
        lw::WireMessage::LeaseHeartbeat(message) => Ok(MeshMessage::Heartbeat {
            target: peer_hex(message.target),
            source: peer_hex(message.source),
            epoch: message.epoch,
        }),
        lw::WireMessage::Presence(message) => Ok(MeshMessage::NetworkMemberPresence {
            network: message.network,
            epoch: message.epoch,
            peer: peer_hex(message.peer),
            away: message.away,
        }),
        lw::WireMessage::NetworkMemberLeft(message) => Ok(MeshMessage::NetworkMemberLeft {
            network: message.network,
            epoch: message.epoch,
            peer: peer_hex(message.peer),
        }),
        lw::WireMessage::NetworkClosed(message) => Ok(MeshMessage::NetworkClosed {
            network: message.network,
            epoch: message.epoch,
            by: peer_hex(message.by),
        }),
        lw::WireMessage::NetworkSnapshot(snapshot) => Ok(MeshMessage::NetworkSnapshot {
            network: snapshot.network,
            network_name: snapshot.network_name,
            removed_members: snapshot.removed_members,
            epoch: snapshot.epoch,
            members: snapshot.members.into_iter().map(member_from_wire).collect(),
            topology: snapshot.topology,
        }),
        lw::WireMessage::Topology(message) => Ok(MeshMessage::Topology {
            network: message.network,
            topology: message.topology,
        }),
        lw::WireMessage::Outputs(outputs) => Ok(MeshMessage::Outputs {
            peer: peer_hex(outputs.peer),
            revision: outputs.revision,
            outputs: outputs.outputs,
        }),
        lw::WireMessage::CalibrationOpen(message) => Ok(MeshMessage::CalibrationOpen {
            network: message.network,
            session: calibration_session_from_wire(message.session),
        }),
        lw::WireMessage::CalibrationDraft(message) => Ok(MeshMessage::CalibrationDraft {
            network: message.network,
            session: calibration_session_from_wire(message.session),
            seq: message.seq,
            owner: message.owner,
            seam: message.seam,
            u0: message.u0,
            u1: message.u1,
            v0: message.v0,
            v1: message.v1,
            active: message.active,
        }),
        lw::WireMessage::CalibrationClose(message) => Ok(MeshMessage::CalibrationClose {
            network: message.network,
            session: calibration_session_from_wire(message.session),
            by: message.by,
            action: close_action_from_wire(message.action),
            phase: close_phase_from_wire(message.phase),
            revision: message.revision,
            error: message.error.map(close_error_from_wire),
        }),
        lw::WireMessage::DiagPing(message) => Ok(MeshMessage::Ping { seq: message.seq }),
        lw::WireMessage::DiagPong(message) => Ok(MeshMessage::Pong { seq: message.seq }),
        lw::WireMessage::ClipboardAnnounce(announce) => {
            Ok(MeshMessage::ClipboardAnnounce { announce })
        }
        lw::WireMessage::ClipboardRevoke(revoke) => Ok(MeshMessage::ClipboardRevoke { revoke }),
        lw::WireMessage::DirectFileOffer(offer) => Ok(MeshMessage::DirectFileOffer { offer }),
        lw::WireMessage::DirectFileDecision(decision) => {
            Ok(MeshMessage::DirectFileDecision { decision })
        }
    }
}

pub(crate) fn calibration_pointer_to_datagram(
    message: &MeshMessage,
) -> Result<Option<lw::CalibrationPointerDatagram>, String> {
    let MeshMessage::CalibrationPointer {
        network: _,
        session,
        owner,
        seq,
        output,
        x_norm,
        y_norm,
        active,
    } = message
    else {
        return Ok(None);
    };
    let session = parse_calibration_session(session)?;
    Ok(Some(lw::CalibrationPointerDatagram {
        active: *active,
        session_boot: session.boot,
        session_counter: session.counter,
        opened_by: session.opened_by,
        owner: *owner,
        pointer_seq: *seq,
        output_id: *output,
        x_norm: *x_norm,
        y_norm: *y_norm,
    }))
}

pub(crate) fn calibration_pointer_from_datagram(
    datagram: lw::CalibrationPointerDatagram,
    network: &str,
) -> MeshMessage {
    MeshMessage::CalibrationPointer {
        network: network.to_owned(),
        session: CalibrationSessionId {
            opened_by: datagram.opened_by,
            boot: datagram.session_boot,
            counter: datagram.session_counter,
        },
        owner: datagram.owner,
        seq: datagram.pointer_seq,
        output: datagram.output_id,
        x_norm: datagram.x_norm,
        y_norm: datagram.y_norm,
        active: datagram.active,
    }
}

pub(crate) fn coalesce_pointer_events(events: &[InputEvent]) -> (i32, i32, bool) {
    let (mut dx, mut dy) = (0i32, 0i32);
    let mut motion = false;
    for event in events {
        match event.kind {
            2 if event.code == 0 => {
                motion = true;
                dx = dx.saturating_add(event.value);
            }
            2 if event.code == 1 => {
                motion = true;
                dy = dy.saturating_add(event.value);
            }
            _ => {}
        }
    }
    (dx, dy, motion)
}

pub(crate) fn pointer_events(dx: i32, dy: i32) -> Vec<InputEvent> {
    vec![
        InputEvent {
            kind: 2,
            code: 0,
            value: dx,
        },
        InputEvent {
            kind: 2,
            code: 1,
            value: dy,
        },
        InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        },
    ]
}

/// Return the stream lane for a mesh message. Calibration pointers are Lane 0
/// datagrams and return an error here; callers use
/// [`calibration_pointer_to_datagram`] instead.
pub(crate) fn message_lane(message: &MeshMessage) -> Result<lw::StreamKind, String> {
    match message {
        MeshMessage::CalibrationPointer { .. } => {
            Err("calibration pointer is a Lane 0 datagram".to_owned())
        }
        MeshMessage::Input { .. }
        | MeshMessage::InputApplied { .. }
        | MeshMessage::InputRejected { .. }
        | MeshMessage::ToggleEdgeSuppress { .. }
        | MeshMessage::LeaseClaim { .. }
        | MeshMessage::LeasePolicy { .. }
        | MeshMessage::LeaseAck { .. }
        | MeshMessage::LeaseReject { .. }
        | MeshMessage::LeaseRelease { .. }
        | MeshMessage::LeaseReturn { .. }
        | MeshMessage::LeaseHandoff { .. }
        | MeshMessage::LeaseHandoffReject { .. }
        | MeshMessage::Heartbeat { .. } => Ok(lw::StreamKind::Input),
        MeshMessage::Hello { .. }
        | MeshMessage::Reject { .. }
        | MeshMessage::NetworkSnapshot { .. }
        | MeshMessage::Topology { .. }
        | MeshMessage::CalibrationOpen { .. }
        | MeshMessage::CalibrationDraft { .. }
        | MeshMessage::CalibrationClose { .. }
        | MeshMessage::Outputs { .. }
        | MeshMessage::Ping { .. }
        | MeshMessage::Pong { .. }
        | MeshMessage::NetworkMemberPresence { .. }
        | MeshMessage::NetworkMemberLeft { .. }
        | MeshMessage::NetworkClosed { .. }
        | MeshMessage::IdentifyScreen { .. }
        | MeshMessage::LocateCursor
        | MeshMessage::ClipboardAnnounce { .. }
        | MeshMessage::ClipboardRevoke { .. }
        | MeshMessage::DirectFileOffer { .. }
        | MeshMessage::DirectFileDecision { .. } => Ok(lw::StreamKind::Control),
    }
}

/// Encode a mesh message into one complete LWP stream frame (including the
/// 4-byte length prefix) and report its lane.
pub(crate) fn encode_message_frame(
    message: &MeshMessage,
) -> Result<(lw::StreamKind, Vec<u8>), String> {
    let lane = message_lane(message)?;
    let wire = to_wire_frame(message)?;
    let frame = lw::encode_frame(&wire).map_err(|err| err.to_string())?;
    Ok((lane, frame))
}

pub(crate) fn encode_wire_message(message: &lw::WireMessage) -> Result<Vec<u8>, String> {
    lw::encode_frame(message).map_err(|err| err.to_string())
}

pub(crate) fn pointer_datagram(
    batch: &InputBatch,
    tail: &[lw::DiscreteTailEntry],
) -> Result<lw::PointerDatagram, String> {
    let (dx, dy, has_motion) = coalesce_pointer_events(&batch.events);
    let mut datagram = lw::PointerDatagram {
        has_motion,
        lease_epoch: batch.epoch,
        pointer_seq: batch.seq,
        dx,
        dy,
        tail_count: 0,
        tail: [lw::DiscreteTailEntry::EMPTY; 3],
    };
    for (index, entry) in tail.iter().enumerate() {
        if index >= usize::from(lw::POINTER_TAIL_CAPACITY) {
            break;
        }
        if let Some(slot) = datagram.tail.get_mut(index) {
            *slot = *entry;
        }
        datagram.tail_count = datagram.tail_count.saturating_add(1);
    }
    datagram.validate().map_err(|err| err.to_string())?;
    Ok(datagram)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::MeshMessage;

    #[test]
    fn local_capabilities_advertise_direct_send_and_keep_lane4_bulk() {
        assert_ne!(LOCAL_CAPABILITIES & lw::CAP_DIRECT_SEND_V1, 0);
        assert_ne!(LOCAL_CAPABILITIES & lw::CAP_FILES_BULK_V1, 0);
        assert_ne!(LOCAL_CAPABILITIES & lw::CAP_CLIPBOARD_V2, 0);
        assert_ne!(LOCAL_CAPABILITIES & lw::CAP_LOCATE_CURSOR_V1, 0);
    }

    #[test]
    fn locate_cursor_round_trips_on_control_lane() {
        let peer = PeerId([0x11; 16]);
        let message = MeshMessage::LocateCursor;
        let wire = to_wire_frame(&message).expect("to wire");
        assert_eq!(wire, lw::WireMessage::LocateCursor(lw::LocateCursor));
        assert_eq!(
            message_lane(&message).expect("lane"),
            lw::StreamKind::Control
        );
        let frame = lw::encode_frame(&wire).expect("encode frame");
        let decoded = lw::decode_frame(
            lw::StreamKind::Control,
            lw::CAP_LOCATE_CURSOR_V1,
            lw::GateState::ActiveNetworkOnly,
            &frame,
        )
        .expect("decode frame");
        assert_eq!(decoded.message, wire);
        assert_eq!(decoded.message.msg_type(), lw::MSG_LOCATE_CURSOR);
        let round = wire_to_mesh(decoded.message, peer, "net").expect("to mesh");
        assert_eq!(round, message);
    }

    #[test]
    fn simple_lease_and_input_messages_round_trip_through_wire() {
        let peer = PeerId([0x11; 16]);
        let message = MeshMessage::LeaseAck {
            target: peer_hex(peer),
            source: peer_hex(PeerId([0x22; 16])),
            epoch: 7,
        };
        let wire = to_wire_frame(&message).expect("to wire");
        let decoded = wire_to_mesh(wire, peer, "net").expect("from wire");
        assert_eq!(decoded, message);

        let input = MeshMessage::Input {
            source: peer_hex(peer),
            epoch: 9,
            seq: 11,
            events: vec![InputEvent {
                kind: 1,
                code: 30,
                value: 1,
            }],
        };
        let wire = to_wire_frame(&input).expect("to wire");
        let decoded = wire_to_mesh(wire, peer, "net").expect("from wire");
        assert_eq!(decoded, input);
    }

    #[test]
    fn snapshot_certificate_uses_raw_bytes_on_the_wire() {
        let peer = PeerId([0x33; 16]);
        let message = MeshMessage::NetworkSnapshot {
            network: "net".to_owned(),
            network_name: None,
            removed_members: Vec::new(),
            epoch: 1,
            members: vec![MemberInfo {
                peer_id: peer_hex(peer),
                name: "desk".to_owned(),
                address: None,
                cert: Some("300102".to_owned()),
                session_port: 29381,
            }],
            topology: None,
        };
        let wire = to_wire_frame(&message).expect("to wire");
        let lw::WireMessage::NetworkSnapshot(snapshot) = wire else {
            panic!("expected snapshot");
        };
        let cert = snapshot
            .members
            .first()
            .and_then(|member| member.cert.as_ref());
        assert_eq!(
            cert.map(lw::ByteBuf::as_slice),
            Some(&[0x30, 0x01, 0x02][..])
        );
    }

    #[test]
    fn all_legacy_messages_round_trip_on_their_registry_lanes() {
        use limina_proto::{
            NodePresence, OutputAnnounce, SeamEnd, SeamKey, Side, TopologyAnnounce, TopologyNode,
        };
        let peer = PeerId([0x11; 16]);
        let peer2 = PeerId([0x22; 16]);
        let session = CalibrationSessionId {
            opened_by: peer,
            boot: 1,
            counter: 2,
        };
        let seam = SeamKey::new(
            SeamEnd {
                peer,
                output: 0,
                side: Side::Right,
            },
            SeamEnd {
                peer: peer2,
                output: 0,
                side: Side::Left,
            },
        );
        let topology = TopologyAnnounce {
            revision: 1,
            author: peer,
            nodes: vec![TopologyNode {
                peer,
                name: "a".to_owned(),
                x: 0,
                y: 0,
                presence: NodePresence::Active,
                hidden_outputs: Vec::new(),
            }],
            edges: Vec::new(),
            aligned: false,
            alignments: Vec::new(),
        };
        let messages = vec![
            MeshMessage::Hello {
                name: "desk".to_owned(),
                network_id: "net".to_owned(),
                session_port: 29381,
                app_version: Some(crate::APP_VERSION.to_owned()),
            },
            MeshMessage::Reject {
                code: limina_proto::PeerErrorCode::Protocol,
                message: "no".to_owned(),
                app_version: Some("0.4.0".to_owned()),
            },
            MeshMessage::Input {
                source: peer_hex(peer),
                epoch: 7,
                seq: 1,
                events: vec![InputEvent {
                    kind: 1,
                    code: 30,
                    value: 1,
                }],
            },
            MeshMessage::InputApplied {
                target: peer_hex(peer2),
                source: peer_hex(peer),
                epoch: 7,
                seq: 1,
            },
            MeshMessage::InputRejected {
                source: peer_hex(peer2),
                epoch: 7,
                seq: 1,
                reason: "NoLease".to_owned(),
            },
            MeshMessage::IdentifyScreen {
                target: peer_hex(peer2),
                output: 1,
            },
            MeshMessage::ToggleEdgeSuppress {
                target: peer_hex(peer2),
            },
            MeshMessage::LocateCursor,
            MeshMessage::LeaseClaim {
                target: peer_hex(peer2),
                source: peer_hex(peer),
                epoch: 7,
                side: Some("right".to_owned()),
                along: 100,
                to_output: 0,
                global_x: 10,
                global_y: -10,
                aligned: true,
                edge_push_px: Some(40),
                edge_dwell_ms: Some(100),
                corner_deadzone_px: Some(8),
                pointer_scale_milli: Some(1000),
                pause_edge_while_modifier_held: Some(true),
                suppress_edges: Some(true),
            },
            MeshMessage::LeasePolicy {
                target: peer_hex(peer2),
                source: peer_hex(peer),
                epoch: 7,
                edge_push_px: Some(60),
                edge_dwell_ms: Some(200),
                corner_deadzone_px: Some(12),
                pointer_scale_milli: Some(1250),
                pause_edge_while_modifier_held: Some(false),
                suppress_edges: Some(false),
            },
            MeshMessage::LeaseAck {
                target: peer_hex(peer2),
                source: peer_hex(peer),
                epoch: 7,
            },
            MeshMessage::LeaseReject {
                target: peer_hex(peer2),
                source: peer_hex(peer),
                epoch: 7,
                reason: "busy".to_owned(),
            },
            MeshMessage::LeaseRelease {
                target: peer_hex(peer2),
                source: peer_hex(peer),
                epoch: 7,
            },
            MeshMessage::LeaseReturn {
                target: peer_hex(peer2),
                source: peer_hex(peer),
                epoch: 7,
                side: "left".to_owned(),
                along: 200,
                global_x: 1,
                global_y: 2,
            },
            MeshMessage::LeaseHandoff {
                owner: peer_hex(peer),
                from: peer_hex(peer),
                to: peer_hex(peer2),
                epoch: 7,
                handoff_id: 3,
                side: Some("right".to_owned()),
                along: 50,
                to_output: 1,
                global_x: 3,
                global_y: 4,
                aligned: true,
            },
            MeshMessage::LeaseHandoffReject {
                owner: peer_hex(peer),
                from: peer_hex(peer),
                to: peer_hex(peer2),
                epoch: 7,
                handoff_id: 3,
                reason: "denied".to_owned(),
            },
            MeshMessage::Heartbeat {
                target: peer_hex(peer2),
                source: peer_hex(peer),
                epoch: 7,
            },
            MeshMessage::NetworkMemberPresence {
                network: "net".to_owned(),
                epoch: 2,
                peer: peer_hex(peer2),
                away: false,
            },
            MeshMessage::NetworkMemberLeft {
                network: "net".to_owned(),
                epoch: 2,
                peer: peer_hex(peer2),
            },
            MeshMessage::NetworkClosed {
                network: "net".to_owned(),
                epoch: 2,
                by: peer_hex(peer),
            },
            MeshMessage::NetworkSnapshot {
                network: "net".to_owned(),
                network_name: Some("Home".to_owned()),
                removed_members: vec![peer2],
                epoch: 2,
                members: vec![MemberInfo {
                    peer_id: peer_hex(peer),
                    name: "desk".to_owned(),
                    address: None,
                    cert: Some("300102".to_owned()),
                    session_port: 29381,
                }],
                topology: Some(topology.clone()),
            },
            MeshMessage::Topology {
                network: "net".to_owned(),
                topology,
            },
            MeshMessage::CalibrationOpen {
                network: "net".to_owned(),
                session,
            },
            MeshMessage::CalibrationDraft {
                network: "net".to_owned(),
                session,
                seq: 4,
                owner: peer,
                seam: seam.clone(),
                u0: 0,
                u1: 100,
                v0: 200,
                v1: 300,
                active: true,
            },
            MeshMessage::CalibrationClose {
                network: "net".to_owned(),
                session,
                by: peer,
                action: CalibrationCloseAction::Save,
                phase: CalibrationClosePhase::Committed,
                revision: Some(3),
                error: Some(CalibrationCloseError::Conflict),
            },
            MeshMessage::Outputs {
                peer: peer_hex(peer),
                revision: 1,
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
            MeshMessage::Ping { seq: 9 },
            MeshMessage::Pong { seq: 9 },
            MeshMessage::DirectFileOffer {
                offer: limina_proto::DirectFileOffer {
                    offer_id: [0x61; 16],
                    origin: peer,
                    file_summary: limina_proto::FileOfferSummary {
                        entries: 1,
                        total_bytes: 123,
                        skipped_symlinks: 0,
                        preview_names: vec!["report.pdf".to_owned()],
                    },
                },
            },
            MeshMessage::DirectFileDecision {
                decision: limina_proto::DirectFileDecision {
                    offer_id: [0x61; 16],
                    accepted: true,
                    reason: None,
                },
            },
        ];
        assert_eq!(messages.len(), 30);
        for message in messages {
            let wire = to_wire_frame(&message).expect("to wire");
            let spec = *lw::require_message_spec(wire.msg_type()).expect("spec");
            assert_eq!(message_lane(&message).expect("lane"), spec.lane);
            let gate = if spec.gate == lw::GateState::PreAuth {
                lw::GateState::PreAuth
            } else {
                lw::GateState::ActiveNetworkOnly
            };
            let frame = lw::encode_frame(&wire).expect("encode frame");
            let decoded = lw::decode_frame(spec.lane, u64::MAX, gate, &frame).expect("decode");
            let round = wire_to_mesh(decoded.message, peer, "net").expect("to mesh");
            assert_eq!(round, message, "round trip failed for {wire:?}");
        }

        let pointer = MeshMessage::CalibrationPointer {
            network: "net".to_owned(),
            session,
            owner: peer,
            seq: 5,
            output: 0,
            x_norm: 100,
            y_norm: 200,
            active: true,
        };
        let datagram = calibration_pointer_to_datagram(&pointer)
            .expect("pointer datagram")
            .expect("calibration pointer");
        let bytes = datagram.encode().expect("encode calibration");
        assert_eq!(bytes.len(), 64);
        let decoded = lw::decode_calibration_pointer(&bytes).expect("decode calibration");
        assert_eq!(calibration_pointer_from_datagram(decoded, "net"), pointer);
    }
}

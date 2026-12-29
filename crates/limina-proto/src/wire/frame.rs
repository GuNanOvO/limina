use crate::wire::cbor::{decode_cbor, decode_postcard, encode_cbor, encode_postcard};
use crate::wire::codec::{push_u16, push_u32, read_u16, read_u32};
use crate::wire::messages::*;
use crate::wire::registry::{
    GateState, MSG_CALIBRATION_CLOSE, MSG_CALIBRATION_DRAFT, MSG_CALIBRATION_OPEN,
    MSG_CLIPBOARD_ANNOUNCE, MSG_CLIPBOARD_REVOKE, MSG_DIAG_PING, MSG_DIAG_PONG,
    MSG_DIRECT_FILE_DECISION, MSG_DIRECT_FILE_OFFER, MSG_IDENTIFY_SCREEN, MSG_INPUT_APPLIED,
    MSG_INPUT_DISCRETE, MSG_INPUT_REJECTED, MSG_LEASE_ACK, MSG_LEASE_CLAIM, MSG_LEASE_HANDOFF,
    MSG_LEASE_HANDOFF_REJECT, MSG_LEASE_HEARTBEAT, MSG_LEASE_POLICY, MSG_LEASE_REJECT,
    MSG_LEASE_RELEASE, MSG_LEASE_RETURN, MSG_LOCATE_CURSOR, MSG_NETWORK_CLOSED,
    MSG_NETWORK_MEMBER_LEFT, MSG_NETWORK_SNAPSHOT, MSG_OUTPUTS_ANNOUNCE, MSG_PRESENCE_UPDATE,
    MSG_SESSION_HELLO, MSG_SESSION_REJECT, MSG_TOGGLE_EDGE_SUPPRESS, MSG_TOPOLOGY_ANNOUNCE,
    MessageSpec, require_message_spec,
};
use crate::wire::session::{SessionHello, SessionReject};
use crate::wire::stream::StreamKind;
use crate::wire::{WireReject, WireResult};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFrame {
    pub spec: MessageSpec,
    pub message: WireMessage,
}

fn payload_limit(spec: &MessageSpec) -> usize {
    usize::try_from(spec.max_payload_bytes).unwrap_or(usize::MAX)
}

fn encode_body(message: &WireMessage, spec: &MessageSpec) -> WireResult<Vec<u8>> {
    let limit = payload_limit(spec);
    match message {
        WireMessage::InputDiscrete(value) => encode_postcard(value, limit),
        WireMessage::InputApplied(value) => encode_postcard(value, limit),
        WireMessage::InputRejected(value) => encode_postcard(value, limit),
        WireMessage::LeaseClaim(value) => encode_postcard(value, limit),
        WireMessage::LeaseAck(value) => encode_postcard(value, limit),
        WireMessage::LeaseReject(value) => encode_postcard(value, limit),
        WireMessage::LeaseReturn(value) => encode_postcard(value, limit),
        WireMessage::LeaseRelease(value) => encode_postcard(value, limit),
        WireMessage::LeaseHandoff(value) => encode_postcard(value, limit),
        WireMessage::LeaseHandoffReject(value) => encode_postcard(value, limit),
        WireMessage::LeasePolicy(value) => encode_postcard(value, limit),
        WireMessage::LeaseHeartbeat(value) => encode_postcard(value, limit),
        WireMessage::ToggleEdgeSuppress(value) => encode_postcard(value, limit),
        WireMessage::SessionHello(value) => encode_cbor(value, limit),
        WireMessage::SessionReject(value) => encode_cbor(value, limit),
        WireMessage::NetworkSnapshot(value) => encode_cbor(value, limit),
        WireMessage::Topology(value) => encode_cbor(value, limit),
        WireMessage::Outputs(value) => encode_cbor(value, limit),
        WireMessage::Presence(value) => encode_cbor(value, limit),
        WireMessage::NetworkMemberLeft(value) => encode_cbor(value, limit),
        WireMessage::NetworkClosed(value) => encode_cbor(value, limit),
        WireMessage::IdentifyScreen(value) => encode_cbor(value, limit),
        WireMessage::LocateCursor(_) => Ok(Vec::new()),
        WireMessage::CalibrationOpen(value) => encode_cbor(value, limit),
        WireMessage::CalibrationDraft(value) => encode_cbor(value, limit),
        WireMessage::CalibrationClose(value) => encode_cbor(value, limit),
        WireMessage::DiagPing(value) => encode_cbor(value, limit),
        WireMessage::DiagPong(value) => encode_cbor(value, limit),
        WireMessage::ClipboardAnnounce(value) => encode_cbor(value, limit),
        WireMessage::ClipboardRevoke(value) => encode_cbor(value, limit),
        WireMessage::DirectFileOffer(value) => encode_cbor(value, limit),
        WireMessage::DirectFileDecision(value) => encode_cbor(value, limit),
    }
}

fn decode_body(spec: &MessageSpec, payload: &[u8]) -> WireResult<WireMessage> {
    let limit = payload_limit(spec);
    match spec.msg_type {
        MSG_INPUT_DISCRETE => Ok(WireMessage::InputDiscrete(decode_postcard(payload, limit)?)),
        MSG_INPUT_APPLIED => Ok(WireMessage::InputApplied(decode_postcard(payload, limit)?)),
        MSG_INPUT_REJECTED => Ok(WireMessage::InputRejected(decode_postcard(payload, limit)?)),
        MSG_LEASE_CLAIM => Ok(WireMessage::LeaseClaim(decode_postcard(payload, limit)?)),
        MSG_LEASE_ACK => Ok(WireMessage::LeaseAck(decode_postcard(payload, limit)?)),
        MSG_LEASE_REJECT => Ok(WireMessage::LeaseReject(decode_postcard(payload, limit)?)),
        MSG_LEASE_RETURN => Ok(WireMessage::LeaseReturn(decode_postcard(payload, limit)?)),
        MSG_LEASE_RELEASE => Ok(WireMessage::LeaseRelease(decode_postcard(payload, limit)?)),
        MSG_LEASE_HANDOFF => Ok(WireMessage::LeaseHandoff(decode_postcard(payload, limit)?)),
        MSG_LEASE_HANDOFF_REJECT => Ok(WireMessage::LeaseHandoffReject(decode_postcard(
            payload, limit,
        )?)),
        MSG_LEASE_POLICY => Ok(WireMessage::LeasePolicy(decode_postcard(payload, limit)?)),
        MSG_LEASE_HEARTBEAT => Ok(WireMessage::LeaseHeartbeat(decode_postcard(
            payload, limit,
        )?)),
        MSG_TOGGLE_EDGE_SUPPRESS => Ok(WireMessage::ToggleEdgeSuppress(decode_postcard(
            payload, limit,
        )?)),
        MSG_SESSION_HELLO => Ok(WireMessage::SessionHello(decode_cbor::<SessionHello>(
            payload, limit,
        )?)),
        MSG_SESSION_REJECT => Ok(WireMessage::SessionReject(decode_cbor::<SessionReject>(
            payload, limit,
        )?)),
        MSG_NETWORK_SNAPSHOT => Ok(WireMessage::NetworkSnapshot(decode_cbor(payload, limit)?)),
        MSG_TOPOLOGY_ANNOUNCE => Ok(WireMessage::Topology(decode_cbor(payload, limit)?)),
        MSG_OUTPUTS_ANNOUNCE => Ok(WireMessage::Outputs(decode_cbor(payload, limit)?)),
        MSG_PRESENCE_UPDATE => Ok(WireMessage::Presence(decode_cbor(payload, limit)?)),
        MSG_NETWORK_MEMBER_LEFT => Ok(WireMessage::NetworkMemberLeft(decode_cbor(payload, limit)?)),
        MSG_NETWORK_CLOSED => Ok(WireMessage::NetworkClosed(decode_cbor(payload, limit)?)),
        MSG_IDENTIFY_SCREEN => Ok(WireMessage::IdentifyScreen(decode_cbor(payload, limit)?)),
        MSG_LOCATE_CURSOR => {
            if !payload.is_empty() {
                return Err(WireReject::InvalidMessage(
                    "locate cursor frame payload must be empty",
                ));
            }
            Ok(WireMessage::LocateCursor(LocateCursor))
        }
        MSG_CALIBRATION_OPEN => Ok(WireMessage::CalibrationOpen(decode_cbor(payload, limit)?)),
        MSG_CALIBRATION_DRAFT => Ok(WireMessage::CalibrationDraft(decode_cbor(payload, limit)?)),
        MSG_CALIBRATION_CLOSE => Ok(WireMessage::CalibrationClose(decode_cbor(payload, limit)?)),
        MSG_DIAG_PING => Ok(WireMessage::DiagPing(decode_cbor(payload, limit)?)),
        MSG_DIAG_PONG => Ok(WireMessage::DiagPong(decode_cbor(payload, limit)?)),
        MSG_CLIPBOARD_ANNOUNCE => Ok(WireMessage::ClipboardAnnounce(decode_cbor(payload, limit)?)),
        MSG_CLIPBOARD_REVOKE => Ok(WireMessage::ClipboardRevoke(decode_cbor(payload, limit)?)),
        MSG_DIRECT_FILE_OFFER => Ok(WireMessage::DirectFileOffer(decode_cbor(payload, limit)?)),
        MSG_DIRECT_FILE_DECISION => Ok(WireMessage::DirectFileDecision(decode_cbor(
            payload, limit,
        )?)),
        other => Err(WireReject::UnknownMessage(other)),
    }
}

pub fn encode_frame(message: &WireMessage) -> WireResult<Vec<u8>> {
    message.validate()?;
    let spec = *require_message_spec(message.msg_type())?;
    let body = encode_body(message, &spec)?;
    let payload_len = u32::try_from(body.len()).map_err(|_| WireReject::PayloadTooLarge {
        len: body.len(),
        max: payload_limit(&spec),
    })?;
    if payload_len > spec.max_payload_bytes {
        return Err(WireReject::PayloadTooLarge {
            len: body.len(),
            max: payload_limit(&spec),
        });
    }
    let frame_len = payload_len
        .checked_add(4)
        .ok_or(WireReject::PayloadTooLarge {
            len: body.len(),
            max: payload_limit(&spec),
        })?;
    let mut out = Vec::with_capacity(8 + body.len());
    push_u32(&mut out, frame_len);
    push_u16(&mut out, spec.msg_type);
    push_u16(&mut out, 0);
    out.extend_from_slice(&body);
    Ok(out)
}

pub fn decode_frame(
    lane: StreamKind,
    negotiated_caps: u64,
    gate_state: GateState,
    raw_frame: &[u8],
) -> WireResult<DecodedFrame> {
    decode_frame_inner(lane, negotiated_caps, gate_state, raw_frame, true)
}

/// Decode a pre-authentication handshake frame without applying the
/// post-decode message version check, so version negotiation can report the
/// peer's advertised application version in `SessionReject`.
pub fn decode_handshake_frame(raw_frame: &[u8]) -> WireResult<DecodedFrame> {
    let decoded = decode_frame_inner(StreamKind::Control, 0, GateState::PreAuth, raw_frame, false)?;
    if !matches!(&decoded.message, WireMessage::SessionHello(_)) {
        decoded.message.validate()?;
    }
    Ok(decoded)
}

fn decode_frame_inner(
    lane: StreamKind,
    negotiated_caps: u64,
    gate_state: GateState,
    raw_frame: &[u8],
    validate_message: bool,
) -> WireResult<DecodedFrame> {
    let frame_len = read_u32(raw_frame, 0)?;
    if frame_len < 4 {
        return Err(WireReject::FrameLengthUnderflow);
    }
    let declared_total = u64::from(frame_len)
        .checked_add(4)
        .ok_or(WireReject::Truncated)?;
    let actual_total = u64::try_from(raw_frame.len()).map_err(|_| WireReject::Truncated)?;
    if declared_total != actual_total {
        return Err(WireReject::FrameLengthMismatch {
            declared: declared_total,
            actual: actual_total,
        });
    }
    let msg_type = read_u16(raw_frame, 4)?;
    let flags = read_u16(raw_frame, 6)?;
    if flags != 0 {
        return Err(WireReject::UnknownFlags(flags));
    }
    let spec = *require_message_spec(msg_type)?;
    let payload_len_u32 = frame_len
        .checked_sub(4)
        .ok_or(WireReject::FrameLengthUnderflow)?;
    let payload_len = usize::try_from(payload_len_u32).map_err(|_| WireReject::Truncated)?;
    let limit = payload_limit(&spec);
    if payload_len > limit {
        return Err(WireReject::PayloadTooLarge {
            len: payload_len,
            max: limit,
        });
    }
    if lane != spec.lane {
        return Err(WireReject::WrongLane {
            expected: spec.lane,
            actual: lane,
        });
    }
    if !gate_state.allows(spec.gate) {
        return Err(WireReject::GateViolation {
            required: spec.gate,
            current: gate_state,
        });
    }
    if spec.required_cap != 0 && negotiated_caps & spec.required_cap != spec.required_cap {
        return Err(WireReject::CapabilityRequired {
            required: spec.required_cap,
            negotiated: negotiated_caps,
        });
    }
    let payload = raw_frame.get(8..).ok_or(WireReject::Truncated)?;
    let message = decode_body(&spec, payload)?;
    if validate_message {
        message.validate()?;
    }
    Ok(DecodedFrame { spec, message })
}

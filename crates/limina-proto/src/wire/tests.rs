use std::collections::BTreeSet;

use super::codec::{push_u16, push_u32};
use super::*;
use crate::wire::cbor::{ByteBuf, decode_cbor, encode_cbor};
use crate::wire::session::{NegotiationError, negotiate_session};
use crate::{
    ClipboardAnnounce, ClipboardRevoke, ClipboardRevokeReason, DirectFileDecision, DirectFileOffer,
    FileOfferSummary, InputEvent, PeerErrorCode, PeerId, SeamCalibration, SeamEnd, SeamKey, Side,
    TEXT_PLAIN_MIME, TopologyAnnounce, TopologyEdge, TopologyNode,
};

fn peer(byte: u8) -> PeerId {
    PeerId([byte; 16])
}

fn sequence_peer(start: u8) -> PeerId {
    let mut bytes = [0u8; 16];
    for (index, slot) in bytes.iter_mut().enumerate() {
        *slot = start.saturating_add(u8::try_from(index).unwrap_or(0));
    }
    PeerId(bytes)
}

fn key_event(code: u16, value: i32) -> InputEvent {
    InputEvent {
        kind: EV_KEY_KIND,
        code,
        value,
    }
}

fn syn_event() -> InputEvent {
    SYN_REPORT_EVENT
}

fn sample_session_id() -> CalibrationSessionId {
    CalibrationSessionId {
        opened_by: peer(0x11),
        boot: 7,
        counter: 3,
    }
}

fn sample_topology() -> TopologyAnnounce {
    let first = peer(0x21);
    let second = peer(0x22);
    let seam = SeamKey::new(
        SeamEnd {
            peer: first,
            output: 0,
            side: Side::Right,
        },
        SeamEnd {
            peer: second,
            output: 0,
            side: Side::Left,
        },
    );
    TopologyAnnounce {
        revision: 4,
        author: first,
        nodes: vec![
            TopologyNode {
                peer: first,
                name: "desk".to_owned(),
                x: 0,
                y: 0,
                presence: crate::NodePresence::Active,
                hidden_outputs: Vec::new(),
            },
            TopologyNode {
                peer: second,
                name: "laptop".to_owned(),
                x: 1920,
                y: 0,
                presence: crate::NodePresence::Away,
                hidden_outputs: Vec::new(),
            },
        ],
        edges: vec![TopologyEdge {
            from: first,
            side: Side::Right,
            to: second,
            from_output: 0,
            to_output: 0,
        }],
        aligned: true,
        alignments: vec![SeamCalibration {
            key: seam,
            geometry: crate::GeometryFingerprint {
                network_id: "home".to_owned(),
                first: crate::OutputFingerprint {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                },
                second: crate::OutputFingerprint {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                },
            },
            u0: 100.0,
            u1: 900.0,
            v0: 120.0,
            v1: 920.0,
        }],
    }
}

fn sample_session_hello() -> SessionHello {
    SessionHello {
        protocol_major: 1,
        protocol_minor: 0,
        min_supported_minor: 0,
        capabilities: CAP_INPUT_V1 | CAP_CALIBRATION_V1 | CAP_KEY_REDUNDANT_TAIL,
        app_version: "0.4.0".to_owned(),
        network_id: "home".to_owned(),
        device_name: "desk".to_owned(),
        os_kind: OsKind::Linux,
        session_port: 29381,
    }
}

fn sample_messages() -> Vec<WireMessage> {
    let target = peer(0x31);
    let source = peer(0x32);
    let owner = peer(0x33);
    let session = sample_session_id();
    vec![
        WireMessage::InputDiscrete(InputDiscrete {
            epoch: 9,
            seq: 12,
            events: vec![key_event(30, 1), syn_event()],
        }),
        WireMessage::InputApplied(InputApplied {
            target,
            source,
            epoch: 9,
            seq: 12,
        }),
        WireMessage::InputRejected(InputRejected {
            source,
            epoch: 9,
            seq: 12,
            reason: "blocked".to_owned(),
        }),
        WireMessage::LeaseClaim(LeaseClaim {
            target,
            source,
            epoch: 10,
            side: Some(Side::Right),
            along: 500,
            to_output: 2,
            global_x: 1920,
            global_y: 540,
            aligned: true,
            edge_push_px: Some(60),
            edge_dwell_ms: Some(250),
            corner_deadzone_px: Some(16),
            pointer_scale_milli: Some(1250),
            pause_edge_while_modifier_held: Some(true),
            suppress_edges: Some(false),
        }),
        WireMessage::LeaseAck(LeaseAck {
            target,
            source,
            epoch: 10,
        }),
        WireMessage::LeaseReject(LeaseReject {
            target,
            source,
            epoch: 10,
            reason: "busy".to_owned(),
        }),
        WireMessage::LeaseReturn(LeaseReturn {
            target,
            source,
            epoch: 10,
            side: Side::Left,
            along: 750,
            global_x: -10,
            global_y: 300,
        }),
        WireMessage::LeaseRelease(LeaseRelease {
            target,
            source,
            epoch: 10,
            reason: Some("manual".to_owned()),
        }),
        WireMessage::LeaseHandoff(LeaseHandoff {
            owner,
            from: source,
            to: target,
            epoch: 10,
            handoff_id: 77,
            side: Some(Side::Top),
            along: 250,
            to_output: 1,
            global_x: 100,
            global_y: 200,
            aligned: false,
        }),
        WireMessage::LeaseHandoffReject(LeaseHandoffReject {
            owner,
            from: source,
            to: target,
            epoch: 10,
            handoff_id: 77,
            reason: "declined".to_owned(),
        }),
        WireMessage::LeasePolicy(LeasePolicy {
            target,
            source,
            epoch: 10,
            edge_push_px: Some(120),
            edge_dwell_ms: Some(0),
            corner_deadzone_px: Some(24),
            pointer_scale_milli: Some(900),
            pause_edge_while_modifier_held: Some(false),
            suppress_edges: Some(true),
        }),
        WireMessage::LeaseHeartbeat(LeaseHeartbeat {
            target,
            source,
            epoch: 10,
        }),
        WireMessage::ToggleEdgeSuppress(ToggleEdgeSuppress { target }),
        WireMessage::SessionHello(sample_session_hello()),
        WireMessage::SessionReject(SessionReject {
            code: PeerErrorCode::VersionMismatch,
            message: "unsupported".to_owned(),
            app_version: Some("0.3.0".to_owned()),
            local_major: 1,
            local_minor: 0,
        }),
        WireMessage::NetworkSnapshot(NetworkSnapshot {
            network: "home".to_owned(),
            network_name: Some("Home".to_owned()),
            removed_members: vec![peer(0x44)],
            epoch: 11,
            members: vec![MemberInfo {
                peer_id: target,
                name: "desk".to_owned(),
                address: Some("[2001:db8::1]:29381".to_owned()),
                cert: Some(ByteBuf(vec![0x30, 0x82, 0x01, 0x02])),
                session_port: 29381,
            }],
            topology: Some(sample_topology()),
        }),
        WireMessage::Topology(TopologyMessage {
            network: "home".to_owned(),
            topology: sample_topology(),
        }),
        WireMessage::Outputs(OutputsAnnounce {
            peer: target,
            revision: 12,
            outputs: vec![crate::OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
        }),
        WireMessage::Presence(PresenceUpdate {
            network: "home".to_owned(),
            epoch: 11,
            peer: target,
            away: true,
        }),
        WireMessage::NetworkMemberLeft(NetworkMemberLeft {
            network: "home".to_owned(),
            epoch: 11,
            peer: target,
        }),
        WireMessage::NetworkClosed(NetworkClosed {
            network: "home".to_owned(),
            epoch: 11,
            by: owner,
        }),
        WireMessage::IdentifyScreen(IdentifyScreen { target, output: 1 }),
        WireMessage::LocateCursor(LocateCursor),
        WireMessage::CalibrationOpen(CalibrationOpen {
            network: "home".to_owned(),
            session,
        }),
        WireMessage::CalibrationDraft(CalibrationDraft {
            network: "home".to_owned(),
            session,
            seq: 5,
            owner,
            seam: sample_topology()
                .alignments
                .first()
                .expect("sample alignment")
                .key
                .clone(),
            u0: 100,
            u1: 900,
            v0: 120,
            v1: 920,
            active: true,
        }),
        WireMessage::CalibrationClose(CalibrationClose {
            network: "home".to_owned(),
            session,
            by: owner,
            action: CalibrationCloseAction::Save,
            phase: CalibrationClosePhase::Committed,
            revision: Some(8),
            error: Some(CalibrationCloseError::Conflict),
        }),
        WireMessage::DiagPing(DiagPing {
            seq: 0x0102030405060708,
        }),
        WireMessage::DiagPong(DiagPong {
            seq: 0x0807060504030201,
        }),
        WireMessage::ClipboardAnnounce(ClipboardAnnounce {
            offer_id: [0x41; 16],
            origin: source,
            seq: 7,
            content_hash: [0x42; 32],
            total_bytes: 11,
            kind_flags: crate::CLIPBOARD_HAS_TEXT,
            formats: vec![TEXT_PLAIN_MIME.to_owned()],
            file_summary: None,
        }),
        WireMessage::ClipboardRevoke(ClipboardRevoke {
            offer_id: [0x41; 16],
            origin: source,
            reason: ClipboardRevokeReason::GateClosed,
        }),
        WireMessage::DirectFileOffer(DirectFileOffer {
            offer_id: [0x43; 16],
            origin: source,
            file_summary: FileOfferSummary {
                entries: 2,
                total_bytes: 4096,
                skipped_symlinks: 1,
                preview_names: vec!["folder".to_owned()],
            },
        }),
        WireMessage::DirectFileDecision(DirectFileDecision {
            offer_id: [0x43; 16],
            accepted: false,
            reason: Some("declined".to_owned()),
        }),
    ]
}

#[test]
fn stream_headers_are_big_endian_and_validate_flags_and_meta() {
    assert_eq!(
        encode_stream_header(StreamKind::Input, &[]).expect("input header"),
        vec![0x01, 0x00, 0x00, 0x00]
    );
    assert_eq!(
        encode_stream_header(StreamKind::Control, &[]).expect("control header"),
        vec![0x02, 0x00, 0x00, 0x00]
    );
    assert_eq!(StreamKind::Input.priority(), 100);
    assert_eq!(StreamKind::Control.priority(), 10);
    assert_eq!(StreamKind::Clipboard.priority(), 0);
    assert_eq!(StreamKind::Bulk.priority(), -100);

    let header = encode_stream_header(StreamKind::Clipboard, b"meta").expect("clipboard header");
    assert_eq!(header.get(..4), Some(&[0x03, 0x00, 0x00, 0x04][..]));
    let decoded = decode_stream_header(&header).expect("decode header");
    assert_eq!(decoded.kind, StreamKind::Clipboard);
    assert_eq!(decoded.meta, b"meta");
    assert!(decoded.remainder.is_empty());

    assert!(encode_stream_header(StreamKind::Input, b"x").is_err());
    let bad_flags = vec![0x02, 0x01, 0x00, 0x00];
    assert_eq!(
        decode_stream_header(&bad_flags),
        Err(WireReject::InvalidStreamFlags(1))
    );
    let bad_kind = vec![0x05, 0x00, 0x00, 0x00];
    assert_eq!(
        decode_stream_header(&bad_kind),
        Err(WireReject::InvalidStreamKind(5))
    );
    let oversized = vec![0x03, 0x00, 0x10, 0x01];
    assert_eq!(
        decode_stream_header(&oversized),
        Err(WireReject::InvalidMetaLength {
            len: 4097,
            max: 4096
        })
    );
    let meta_on_input = vec![0x01, 0x00, 0x00, 0x01, 0x00];
    assert_eq!(
        decode_stream_header(&meta_on_input),
        Err(WireReject::InvalidMetaLength { len: 1, max: 0 })
    );
}

#[test]
fn legacy_message_map_maps_each_entry_once_and_exempts_locate_cursor() {
    assert_eq!(LEGACY_MESSAGE_MAP.len(), 32);
    assert_eq!(MESSAGE_SPECS.len(), 32);
    let names: BTreeSet<&str> = LEGACY_MESSAGE_MAP
        .iter()
        .map(|entry| entry.legacy_name)
        .collect();
    assert_eq!(names.len(), LEGACY_MESSAGE_MAP.len());
    let mut mapped_frames = BTreeSet::new();
    let mut lane0 = None;
    for entry in &LEGACY_MESSAGE_MAP {
        match entry.target {
            LegacyTarget::Frame { msg_type, lane } => {
                let spec = message_spec(msg_type).expect("mapped frame spec");
                assert_eq!(spec.lane, lane, "lane mismatch for {}", entry.legacy_name);
                assert!(mapped_frames.insert(msg_type));
            }
            LegacyTarget::Lane0Datagram { datagram_kind } => {
                assert_eq!(entry.legacy_name, "CalibrationPointer");
                assert_eq!(datagram_kind, DATAGRAM_KIND_CALIBRATION_POINTER);
                lane0 = Some(datagram_kind);
            }
        }
    }
    assert_eq!(lane0, Some(0x02));
    assert_eq!(mapped_frames.len(), 31);
    // LocateCursor is a new LWP control frame with no legacy MeshMessage
    // mapping; it is the only intentional message-spec exemption here.
    let unmapped: BTreeSet<u16> = MESSAGE_SPECS
        .iter()
        .map(|spec| spec.msg_type)
        .filter(|msg_type| !mapped_frames.contains(msg_type))
        .collect();
    assert_eq!(unmapped, BTreeSet::from([MSG_LOCATE_CURSOR]));
    for spec in MESSAGE_SPECS {
        assert_eq!(message_spec(spec.msg_type), Some(spec));
    }
    let types: BTreeSet<u16> = MESSAGE_SPECS.iter().map(|spec| spec.msg_type).collect();
    assert_eq!(types.len(), MESSAGE_SPECS.len());
}

#[test]
fn locate_cursor_is_capability_gated_and_payload_free() {
    let spec = message_spec(MSG_LOCATE_CURSOR).expect("locate cursor spec");
    assert_eq!(MSG_LOCATE_CURSOR, 0x0214);
    assert_eq!(MAX_LOCATE_PAYLOAD_BYTES, 256);
    assert_eq!(spec.lane, StreamKind::Control);
    assert_eq!(spec.required_cap, CAP_LOCATE_CURSOR_V1);
    assert_eq!(spec.max_payload_bytes, MAX_LOCATE_PAYLOAD_BYTES);
    assert_eq!(spec.gate, GateState::ActiveNetworkOnly);
    assert!(!spec.sensitive_payload);

    let message = WireMessage::LocateCursor(LocateCursor);
    let raw = encode_frame(&message).expect("locate cursor frame");
    assert_eq!(raw, [0, 0, 0, 4, 0x02, 0x14, 0, 0]);
    let decoded = decode_frame(
        StreamKind::Control,
        CAP_LOCATE_CURSOR_V1,
        GateState::ActiveNetworkOnly,
        &raw,
    )
    .expect("decode locate cursor");
    assert_eq!(decoded.spec, *spec);
    assert_eq!(decoded.message, message);
    assert_eq!(
        decode_frame(StreamKind::Control, 0, GateState::ActiveNetworkOnly, &raw),
        Err(WireReject::CapabilityRequired {
            required: CAP_LOCATE_CURSOR_V1,
            negotiated: 0,
        })
    );
    assert_eq!(
        decode_frame(
            StreamKind::Control,
            CAP_INPUT_V1,
            GateState::ActiveNetworkOnly,
            &raw
        ),
        Err(WireReject::CapabilityRequired {
            required: CAP_LOCATE_CURSOR_V1,
            negotiated: CAP_INPUT_V1,
        })
    );
    assert_eq!(
        decode_frame(
            StreamKind::Input,
            CAP_LOCATE_CURSOR_V1,
            GateState::ActiveNetworkOnly,
            &raw
        ),
        Err(WireReject::WrongLane {
            expected: StreamKind::Control,
            actual: StreamKind::Input,
        })
    );
    assert_eq!(
        decode_frame(
            StreamKind::Control,
            CAP_LOCATE_CURSOR_V1,
            GateState::PreAuth,
            &raw
        ),
        Err(WireReject::GateViolation {
            required: GateState::ActiveNetworkOnly,
            current: GateState::PreAuth,
        })
    );

    let mut payloadful = raw;
    if let Some(length) = payloadful.get_mut(3) {
        *length = 5;
    }
    payloadful.push(0);
    assert_eq!(
        decode_frame(
            StreamKind::Control,
            CAP_LOCATE_CURSOR_V1,
            GateState::ActiveNetworkOnly,
            &payloadful
        ),
        Err(WireReject::InvalidMessage(
            "locate cursor frame payload must be empty"
        ))
    );
}

#[test]
fn direct_file_messages_are_capability_gated_and_validated() {
    let offer_spec = message_spec(MSG_DIRECT_FILE_OFFER).expect("offer spec");
    assert_eq!(MSG_DIRECT_FILE_OFFER, 0x0212);
    assert_eq!(offer_spec.lane, StreamKind::Control);
    assert_eq!(offer_spec.required_cap, CAP_DIRECT_SEND_V1);
    assert_eq!(
        offer_spec.max_payload_bytes,
        MAX_DIRECT_FILE_OFFER_PAYLOAD_BYTES
    );
    assert_eq!(offer_spec.gate, GateState::ActiveNetworkOnly);
    assert!(offer_spec.sensitive_payload);

    let decision_spec = message_spec(MSG_DIRECT_FILE_DECISION).expect("decision spec");
    assert_eq!(MSG_DIRECT_FILE_DECISION, 0x0213);
    assert_eq!(decision_spec.lane, StreamKind::Control);
    assert_eq!(decision_spec.required_cap, CAP_DIRECT_SEND_V1);
    assert_eq!(
        decision_spec.max_payload_bytes,
        MAX_DIRECT_FILE_DECISION_PAYLOAD_BYTES
    );
    assert_eq!(decision_spec.gate, GateState::ActiveNetworkOnly);
    assert!(decision_spec.sensitive_payload);

    let source = sequence_peer(0x51);
    let offer = WireMessage::DirectFileOffer(DirectFileOffer {
        offer_id: [0x55; 16],
        origin: source,
        file_summary: FileOfferSummary {
            entries: 1,
            total_bytes: 123,
            skipped_symlinks: 0,
            preview_names: vec!["report.pdf".to_owned()],
        },
    });
    let raw = encode_frame(&offer).expect("encode offer");
    assert_eq!(raw.get(4..6), Some(&[0x02, 0x12][..]));
    assert_eq!(
        decode_frame(StreamKind::Control, 0, GateState::ActiveNetworkOnly, &raw),
        Err(WireReject::CapabilityRequired {
            required: CAP_DIRECT_SEND_V1,
            negotiated: 0,
        })
    );
    assert_eq!(
        decode_frame(
            StreamKind::Control,
            CAP_DIRECT_SEND_V1,
            GateState::PreAuth,
            &raw
        ),
        Err(WireReject::GateViolation {
            required: GateState::ActiveNetworkOnly,
            current: GateState::PreAuth,
        })
    );
    assert_eq!(
        decode_frame(
            StreamKind::Input,
            CAP_DIRECT_SEND_V1,
            GateState::ActiveNetworkOnly,
            &raw
        ),
        Err(WireReject::WrongLane {
            expected: StreamKind::Control,
            actual: StreamKind::Input,
        })
    );
    let decoded = decode_frame(
        StreamKind::Control,
        CAP_DIRECT_SEND_V1,
        GateState::ActiveNetworkOnly,
        &raw,
    )
    .expect("decode offer");
    assert_eq!(decoded.message, offer);

    let decision = WireMessage::DirectFileDecision(DirectFileDecision {
        offer_id: [0x55; 16],
        accepted: true,
        reason: None,
    });
    let raw = encode_frame(&decision).expect("encode decision");
    assert_eq!(raw.get(4..6), Some(&[0x02, 0x13][..]));
    let decoded = decode_frame(
        StreamKind::Control,
        CAP_DIRECT_SEND_V1,
        GateState::ActiveNetworkOnly,
        &raw,
    )
    .expect("decode decision");
    assert_eq!(decoded.message, decision);

    let zero_offer = WireMessage::DirectFileOffer(DirectFileOffer {
        offer_id: [0; 16],
        origin: source,
        file_summary: FileOfferSummary {
            entries: 1,
            total_bytes: 1,
            skipped_symlinks: 0,
            preview_names: Vec::new(),
        },
    });
    assert!(matches!(
        encode_frame(&zero_offer),
        Err(WireReject::InvalidMessage("invalid direct file offer"))
    ));
    let control_decision = WireMessage::DirectFileDecision(DirectFileDecision {
        offer_id: [0x55; 16],
        accepted: false,
        reason: Some("bad\nreason".to_owned()),
    });
    assert!(matches!(
        encode_frame(&control_decision),
        Err(WireReject::InvalidMessage("invalid direct file decision"))
    ));
    let long_decision = WireMessage::DirectFileDecision(DirectFileDecision {
        offer_id: [0x55; 16],
        accepted: false,
        reason: Some("x".repeat(crate::MAX_DIRECT_FILE_DECISION_REASON_BYTES + 1)),
    });
    assert!(matches!(
        encode_frame(&long_decision),
        Err(WireReject::InvalidMessage("invalid direct file decision"))
    ));
}

#[test]
fn every_wire_message_roundtrips_through_the_registry() {
    for message in sample_messages() {
        let spec = message_spec(message.msg_type()).expect("spec");
        let encoded = encode_frame(&message).expect("encode frame");
        let gate = if spec.gate == GateState::PreAuth {
            GateState::PreAuth
        } else {
            GateState::ActiveNetworkOnly
        };
        let decoded = decode_frame(spec.lane, u64::MAX, gate, &encoded).expect("decode frame");
        assert_eq!(decoded.spec.msg_type, message.msg_type());
        assert_eq!(decoded.message, message);
    }
}

#[test]
fn golden_bytes_lock_stream_frame_and_lane0_layouts() {
    assert_eq!(
        encode_stream_header(StreamKind::Control, &[]).expect("control stream header"),
        vec![0x02, 0x00, 0x00, 0x00]
    );

    let lease_ack = WireMessage::LeaseAck(LeaseAck {
        target: sequence_peer(1),
        source: sequence_peer(0x11),
        epoch: 0x0102_0304_0506_0708,
    });
    let encoded = encode_frame(&lease_ack).expect("lease ack frame");
    assert_eq!(
        encoded,
        crate::decode_hex(
            "0000002d01040000\
             0102030405060708090a0b0c0d0e0f10\
             1112131415161718191a1b1c1d1e1f20\
             888e98a8c0e0808101"
        )
        .expect("valid golden hex")
    );

    let ping = WireMessage::DiagPing(DiagPing {
        seq: 0x0102_0304_0506_0708,
    });
    let encoded = encode_frame(&ping).expect("diag ping frame");
    assert_eq!(
        encoded,
        crate::decode_hex(
            "00000012020c0000\
             a1637365711b0102030405060708"
        )
        .expect("valid golden hex")
    );

    let pointer = PointerDatagram {
        has_motion: true,
        lease_epoch: 1,
        pointer_seq: 2,
        dx: 1,
        dy: -1,
        tail_count: 0,
        tail: [DiscreteTailEntry::EMPTY; 3],
    };
    let encoded = encode_pointer_datagram(&pointer).expect("pointer datagram");
    assert_eq!(
        encoded,
        crate::decode_hex(
            "0101\
             0000000000000001\
             0000000000000002\
             00000001\
             ffffffff\
             00"
        )
        .expect("valid golden hex")
    );
    assert_eq!(encoded.len(), 27);

    let mut with_tail = PointerDatagram {
        has_motion: true,
        lease_epoch: 1,
        pointer_seq: 2,
        dx: 3,
        dy: -2,
        tail_count: 3,
        tail: [DiscreteTailEntry::EMPTY; 3],
    };
    with_tail.tail = [
        DiscreteTailEntry {
            discrete_seq: 3,
            event: key_event(30, 1),
        },
        DiscreteTailEntry {
            discrete_seq: 4,
            event: key_event(30, 0),
        },
        DiscreteTailEntry {
            discrete_seq: 5,
            event: key_event(125, 1),
        },
    ];
    let encoded = encode_pointer_datagram(&with_tail).expect("pointer tail datagram");
    assert_eq!(encoded.len(), 75);
    assert_eq!(
        encoded,
        crate::decode_hex(
            "0103\
             0000000000000001\
             0000000000000002\
             00000003\
             fffffffe\
             03\
             0000000000000003\
             0001001e00000001\
             0000000000000004\
             0001001e00000000\
             0000000000000005\
             0001007d00000001"
        )
        .expect("valid golden hex")
    );

    let calibration = CalibrationPointerDatagram {
        active: true,
        session_boot: 0x0102_0304_0506_0708,
        session_counter: 0x1112_1314_1516_1718,
        opened_by: sequence_peer(1),
        owner: sequence_peer(0x11),
        pointer_seq: 0x0102_0304_0506_0708,
        output_id: 0x0102,
        x_norm: 1000,
        y_norm: 200,
    };
    let encoded = calibration.encode().expect("calibration pointer");
    assert_eq!(encoded.len(), 64);
    assert_eq!(
        encoded.to_vec(),
        crate::decode_hex(
            "0201\
             0102030405060708\
             1112131415161718\
             0102030405060708090a0b0c0d0e0f10\
             1112131415161718191a1b1c1d1e1f20\
             0102030405060708\
             0102\
             03e8\
             00c8"
        )
        .expect("valid golden hex")
    );
    let decoded = decode_calibration_pointer(&encoded).expect("decode calibration pointer");
    assert_eq!(decoded, calibration);
}

#[test]
fn pointer_datagram_roundtrips_with_up_to_three_tail_entries() {
    let mut datagram = PointerDatagram {
        has_motion: true,
        lease_epoch: 0x0102_0304_0506_0708,
        pointer_seq: 9,
        dx: -20,
        dy: 30,
        tail_count: 3,
        tail: [DiscreteTailEntry::EMPTY; 3],
    };
    datagram.tail = [
        DiscreteTailEntry {
            discrete_seq: 10,
            event: key_event(30, 1),
        },
        DiscreteTailEntry {
            discrete_seq: 11,
            event: key_event(30, 0),
        },
        DiscreteTailEntry {
            discrete_seq: 12,
            event: key_event(125, 1),
        },
    ];
    let encoded = encode_pointer_datagram(&datagram).expect("pointer with tail");
    assert_eq!(encoded.len(), 75);
    assert_eq!(decode_pointer_datagram(&encoded).expect("decode"), datagram);

    let mut bad = encoded.clone();
    if let Some(flags) = bad.get_mut(1) {
        *flags = 0x04;
    }
    assert!(matches!(
        decode_pointer_datagram(&bad),
        Err(WireReject::InvalidDatagram(_))
    ));
    let mut bad_tail = encoded.clone();
    if let Some(count) = bad_tail.get_mut(26) {
        *count = 1;
    }
    assert!(matches!(
        decode_pointer_datagram(&bad_tail),
        Err(WireReject::InvalidDatagram(_))
    ));
    let mut flag_without_tail = encoded.clone();
    if let Some(flags) = flag_without_tail.get_mut(1) {
        *flags = 0x01;
    }
    assert!(matches!(
        decode_pointer_datagram(&flag_without_tail),
        Err(WireReject::InvalidDatagram(_))
    ));
    let no_tail = PointerDatagram {
        tail_count: 0,
        tail: [DiscreteTailEntry::EMPTY; 3],
        ..datagram
    };
    let mut no_tail_bytes = encode_pointer_datagram(&no_tail).expect("no tail datagram");
    if let Some(flags) = no_tail_bytes.get_mut(1) {
        *flags = 0x03;
    }
    assert!(matches!(
        decode_pointer_datagram(&no_tail_bytes),
        Err(WireReject::InvalidDatagram(_))
    ));
    let mut non_key_tail = encoded.clone();
    if let Some(kind) = non_key_tail.get_mut(27 + 8..27 + 10) {
        kind.copy_from_slice(&2u16.to_be_bytes());
    }
    assert!(matches!(
        decode_pointer_datagram(&non_key_tail),
        Err(WireReject::InvalidDatagram(_))
    ));
    let mut zero_tail_seq = encoded;
    if let Some(seq) = zero_tail_seq.get_mut(27..27 + 8) {
        seq.copy_from_slice(&0u64.to_be_bytes());
    }
    assert!(matches!(
        decode_pointer_datagram(&zero_tail_seq),
        Err(WireReject::InvalidDatagram(_))
    ));
    assert_eq!(
        decode_pointer_datagram(&[0x01, 0x00]),
        Err(WireReject::Truncated)
    );
    assert_eq!(
        decode_pointer_datagram(&[0x03, 0x00]),
        Err(WireReject::InvalidDatagramKind(0x03))
    );
}

#[test]
fn calibration_pointer_datagram_rejects_invalid_fields() {
    let mut pointer = CalibrationPointerDatagram {
        active: false,
        session_boot: 1,
        session_counter: 1,
        opened_by: peer(1),
        owner: peer(2),
        pointer_seq: 3,
        output_id: 4,
        x_norm: 1000,
        y_norm: 1000,
    };
    assert!(pointer.encode().is_ok());
    pointer.session_boot = 0;
    assert!(pointer.encode().is_err());
    pointer.session_boot = 1;
    pointer.x_norm = 1001;
    assert!(pointer.encode().is_err());
    pointer.x_norm = 1000;
    let mut bytes = pointer.encode().expect("valid pointer").to_vec();
    if let Some(active) = bytes.get_mut(1) {
        *active = 2;
    }
    assert!(decode_calibration_pointer(&bytes).is_err());
    assert!(decode_calibration_pointer(bytes.get(..63).unwrap_or(&[])).is_err());
}

#[test]
fn frame_rejects_underflow_mismatch_flags_oversize_lane_capability_and_preauth() {
    assert_eq!(
        decode_frame(StreamKind::Input, 0, GateState::PreAuth, &[0, 0]),
        Err(WireReject::Truncated)
    );
    assert_eq!(
        decode_frame(StreamKind::Input, 0, GateState::PreAuth, &[0, 0, 0, 2]),
        Err(WireReject::FrameLengthUnderflow)
    );
    let mismatch = [0, 0, 0, 10, 0, 0, 0, 0];
    assert_eq!(
        decode_frame(StreamKind::Input, 0, GateState::PreAuth, &mismatch),
        Err(WireReject::FrameLengthMismatch {
            declared: 14,
            actual: 8
        })
    );

    let mut unknown_flags = Vec::new();
    push_u32(&mut unknown_flags, 4);
    push_u16(&mut unknown_flags, MSG_LEASE_ACK);
    push_u16(&mut unknown_flags, 1);
    assert_eq!(
        decode_frame(
            StreamKind::Input,
            CAP_INPUT_V1,
            GateState::ActiveNetworkOnly,
            &unknown_flags
        ),
        Err(WireReject::UnknownFlags(1))
    );

    let mut unknown_msg = Vec::new();
    push_u32(&mut unknown_msg, 4);
    push_u16(&mut unknown_msg, 0xFFFF);
    push_u16(&mut unknown_msg, 0);
    assert_eq!(
        decode_frame(
            StreamKind::Input,
            CAP_INPUT_V1,
            GateState::ActiveNetworkOnly,
            &unknown_msg
        ),
        Err(WireReject::UnknownMessage(0xFFFF))
    );

    let mut oversize = Vec::new();
    let oversized_payload = usize::try_from(MAX_LEASE_PAYLOAD_BYTES).expect("u32 fits") + 1;
    push_u32(
        &mut oversize,
        u32::try_from(4 + oversized_payload).expect("frame length fits"),
    );
    push_u16(&mut oversize, MSG_LEASE_ACK);
    push_u16(&mut oversize, 0);
    oversize.resize(8 + oversized_payload, 0);
    assert!(matches!(
        decode_frame(
            StreamKind::Input,
            u64::MAX,
            GateState::ActiveNetworkOnly,
            &oversize
        ),
        Err(WireReject::PayloadTooLarge { .. })
    ));

    let heartbeat = WireMessage::LeaseHeartbeat(LeaseHeartbeat {
        target: peer(1),
        source: peer(2),
        epoch: 3,
    });
    let raw = encode_frame(&heartbeat).expect("heartbeat frame");
    assert_eq!(
        decode_frame(
            StreamKind::Control,
            CAP_INPUT_V1,
            GateState::ActiveNetworkOnly,
            &raw
        ),
        Err(WireReject::WrongLane {
            expected: StreamKind::Input,
            actual: StreamKind::Control
        })
    );
    assert_eq!(
        decode_frame(StreamKind::Input, 0, GateState::ActiveNetworkOnly, &raw),
        Err(WireReject::CapabilityRequired {
            required: CAP_INPUT_V1,
            negotiated: 0
        })
    );
    assert_eq!(
        decode_frame(StreamKind::Input, CAP_INPUT_V1, GateState::PreAuth, &raw),
        Err(WireReject::GateViolation {
            required: GateState::ActiveNetworkOnly,
            current: GateState::PreAuth
        })
    );

    let hello = WireMessage::SessionHello(sample_session_hello());
    let hello_raw = encode_frame(&hello).expect("hello frame");
    assert_eq!(
        decode_frame(StreamKind::Control, 0, GateState::Authenticated, &hello_raw),
        Err(WireReject::GateViolation {
            required: GateState::PreAuth,
            current: GateState::Authenticated
        })
    );
}

#[test]
fn malformed_payloads_reject_trailing_bytes_and_validation_errors() {
    let hello = sample_session_hello();
    let mut body = encode_cbor(&hello, MAX_SESSION_PAYLOAD_BYTES as usize).expect("hello cbor");
    body.push(0);
    let mut raw = Vec::new();
    push_u32(
        &mut raw,
        u32::try_from(4 + body.len()).expect("frame length"),
    );
    push_u16(&mut raw, MSG_SESSION_HELLO);
    push_u16(&mut raw, 0);
    raw.extend_from_slice(&body);
    assert_eq!(
        decode_frame(StreamKind::Control, 0, GateState::PreAuth, &raw),
        Err(WireReject::TrailingBytes)
    );

    let mut bad_hello = sample_session_hello();
    bad_hello.protocol_major = 2;
    let message = WireMessage::SessionHello(bad_hello);
    assert!(encode_frame(&message).is_err());

    let mut bad_hello = sample_session_hello();
    bad_hello.network_id = String::new();
    assert!(encode_frame(&WireMessage::SessionHello(bad_hello)).is_err());

    let mut bad_hello = sample_session_hello();
    bad_hello.capabilities = 0;
    assert!(encode_frame(&WireMessage::SessionHello(bad_hello)).is_err());

    assert_eq!(
        decode_cbor::<DiagPing>(&[0xbf, 0xff], 64),
        Err(WireReject::MalformedCbor)
    );
    assert_eq!(
        decode_cbor::<DiagPing>(&[0xa1, 0x63, b's', b'e', b'q', 0x01, 0x00], 64),
        Err(WireReject::TrailingBytes)
    );

    let bad_claim = WireMessage::LeaseClaim(LeaseClaim {
        target: peer(1),
        source: peer(2),
        epoch: 1,
        side: Some(Side::Right),
        along: 1001,
        to_output: 0,
        global_x: 0,
        global_y: 0,
        aligned: false,
        edge_push_px: None,
        edge_dwell_ms: None,
        corner_deadzone_px: None,
        pointer_scale_milli: None,
        pause_edge_while_modifier_held: None,
        suppress_edges: None,
    });
    assert!(encode_frame(&bad_claim).is_err());
}

#[test]
fn session_negotiation_intersects_versions_and_capabilities() {
    let local = sample_session_hello();
    let remote = SessionHello {
        protocol_minor: 4,
        min_supported_minor: 0,
        capabilities: CAP_INPUT_V1 | CAP_CALIBRATION_V1,
        device_name: "laptop".to_owned(),
        os_kind: OsKind::Windows,
        session_port: 29382,
        ..sample_session_hello()
    };
    let negotiated = negotiate_session(&local, &remote).expect("negotiated");
    assert_eq!(negotiated.protocol_minor, 0);
    assert_eq!(
        negotiated.capabilities.bits(),
        CAP_INPUT_V1 | CAP_CALIBRATION_V1
    );
    assert!(negotiated.capabilities.has_input_v1());
    assert!(negotiated.capabilities.contains(CAP_CALIBRATION_V1));

    let mismatch = SessionHello {
        protocol_major: 2,
        ..remote.clone()
    };
    assert_eq!(
        negotiate_session(&local, &mismatch),
        Err(NegotiationError::VersionMismatch)
    );

    let no_overlap = SessionHello {
        min_supported_minor: 1,
        protocol_minor: 1,
        ..remote.clone()
    };
    assert_eq!(
        negotiate_session(&local, &no_overlap),
        Err(NegotiationError::InvalidMinorRange)
    );

    let no_input = SessionHello {
        capabilities: CAP_CALIBRATION_V1,
        ..remote
    };
    assert_eq!(
        negotiate_session(&local, &no_input),
        Err(NegotiationError::MissingInputCapability)
    );

    let mut too_long = local;
    too_long.device_name = "d".repeat(129);
    assert!(too_long.validate().is_err());
}

#[test]
fn capability_set_operations_are_mask_based() {
    let set = CapabilitySet::from_bits(CAP_INPUT_V1 | CAP_LZ4_CHUNK);
    assert!(set.has_input_v1());
    assert!(set.contains(CAP_INPUT_V1));
    assert!(set.contains(CAP_INPUT_V1 | CAP_LZ4_CHUNK));
    assert!(!set.contains(CAP_CALIBRATION_V1));
    let other = CapabilitySet::from_bits(CAP_INPUT_V1 | CAP_CALIBRATION_V1);
    assert_eq!(
        set.intersects(other),
        CapabilitySet::from_bits(CAP_INPUT_V1)
    );
    assert_eq!(
        set.union(other),
        CapabilitySet::from_bits(CAP_INPUT_V1 | CAP_CALIBRATION_V1 | CAP_LZ4_CHUNK)
    );
    assert!(CapabilitySet::negotiate(CAP_CALIBRATION_V1, CAP_INPUT_V1).is_err());
    assert_eq!(
        CapabilitySet::negotiate(CAP_INPUT_V1 | CAP_FILES_BULK_V1, CAP_INPUT_V1)
            .expect("negotiated")
            .bits(),
        CAP_INPUT_V1
    );
}

#[test]
fn tail_eligibility_requires_a_single_key_plus_syn() {
    let single = [key_event(30, 1), syn_event()];
    assert_eq!(redundant_tail_event(&single), Some(key_event(30, 1)));
    assert_eq!(
        redundant_tail_event(&[key_event(30, 1), key_event(31, 1), syn_event()]),
        None
    );
    assert_eq!(
        redundant_tail_event(&[
            InputEvent {
                kind: 2,
                code: 0,
                value: 10,
            },
            syn_event()
        ]),
        None
    );
    assert_eq!(redundant_tail_event(&[key_event(30, 1)]), None);
}

#[test]
fn unacked_tail_is_bounded_to_three_and_respects_acknowledgements() {
    let mut tail = UnackedDiscreteTail::new();
    assert!(tail.is_empty());
    let first = [key_event(30, 1), syn_event()];
    assert!(tail.push_if_eligible(1, &first));
    assert!(!tail.push_if_eligible(2, &[key_event(30, 1), key_event(31, 1), syn_event()]));
    tail.push(2, key_event(30, 0));
    tail.push(3, key_event(31, 1));
    tail.push(4, key_event(31, 0));
    assert_eq!(tail.len(), 3);
    let entries = tail.entries();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries.first().map(|entry| entry.discrete_seq), Some(2));
    assert_eq!(entries.last().map(|entry| entry.discrete_seq), Some(4));

    assert_eq!(tail.acknowledge(2), 1);
    assert_eq!(tail.len(), 2);
    assert_eq!(
        tail.entries().first().map(|entry| entry.discrete_seq),
        Some(3)
    );
    assert_eq!(tail.acknowledge(3), 1);
    assert_eq!(tail.len(), 1);
    assert_eq!(
        tail.entries().first().map(|entry| entry.discrete_seq),
        Some(4)
    );
    assert_eq!(tail.acknowledge(4), 1);
    assert!(tail.is_empty());
    tail.push(9, key_event(30, 1));
    tail.clear();
    assert!(tail.is_empty());
}

#[test]
fn reorder_buffer_never_crosses_a_gap_and_advances_only_on_apply() {
    let mut reorder = DiscreteReorderBuffer::new();
    reorder.start_epoch(7);
    assert_eq!(reorder.next_expected(), 1);
    assert_eq!(
        reorder.receive_lane1(7, 2, vec![key_event(30, 0), syn_event()]),
        Ok(DiscreteReceive::Stored)
    );
    let mut applied = Vec::new();
    let result = reorder.drain_ready(|seq, events| {
        applied.push((seq, events.to_vec()));
        true
    });
    assert!(result.is_empty());
    assert!(applied.is_empty());
    assert_eq!(reorder.next_expected(), 1);

    let seq1 = vec![key_event(30, 1), syn_event()];
    assert_eq!(
        reorder.receive_lane1(7, 1, seq1),
        Ok(DiscreteReceive::Stored)
    );
    let delivered = reorder.drain_ready(|seq, events| {
        applied.push((seq, events.to_vec()));
        true
    });
    assert_eq!(delivered, vec![1, 2]);
    assert_eq!(reorder.next_expected(), 3);
    assert_eq!(applied.len(), 2);
    assert_eq!(applied.first().map(|(seq, _)| *seq), Some(1));
    assert_eq!(
        applied
            .first()
            .and_then(|(_, events)| events.first().copied()),
        Some(key_event(30, 1))
    );
    assert_eq!(applied.last().map(|(seq, _)| *seq), Some(2));

    assert_eq!(
        reorder.receive_lane1(7, 1, vec![key_event(30, 1), syn_event()]),
        Ok(DiscreteReceive::Duplicate)
    );
    assert_eq!(reorder.next_expected(), 3);
}

#[test]
fn reorder_window_accepts_eight_ahead_and_keeps_ready_frames_until_drain() {
    let mut reorder = DiscreteReorderBuffer::new();
    reorder.start_epoch(1);
    for seq in 2..=9 {
        assert_eq!(
            reorder.receive_lane1(1, seq, vec![key_event(30, 1), syn_event()]),
            Ok(DiscreteReceive::Stored)
        );
    }
    assert_eq!(reorder.buffered_len(), 8);
    assert_eq!(
        reorder.receive_lane1(1, 1, vec![key_event(30, 1), syn_event()]),
        Ok(DiscreteReceive::Stored)
    );
    assert_eq!(reorder.buffered_len(), 9);
    let mut order = Vec::new();
    let delivered = reorder.drain_ready(|seq, _| {
        order.push(seq);
        true
    });
    assert_eq!(delivered, (1..=9).collect::<Vec<_>>());
    assert_eq!(order, delivered);
    assert_eq!(reorder.next_expected(), 10);
    assert_eq!(reorder.buffered_len(), 0);

    reorder.start_epoch(2);
    for seq in 1..=9 {
        assert_eq!(
            reorder.receive_lane1(2, seq, vec![key_event(30, 1), syn_event()]),
            Ok(DiscreteReceive::Stored)
        );
    }
    assert_eq!(reorder.buffered_len(), 9);
    let delivered = reorder.drain_ready(|_, _| true);
    assert_eq!(delivered, (1..=9).collect::<Vec<_>>());
}

#[test]
fn reorder_buffer_rejects_stale_epochs_and_large_gaps_without_progress() {
    let mut reorder = DiscreteReorderBuffer::new();
    reorder.start_epoch(5);
    assert_eq!(
        reorder.receive_lane1(4, 1, vec![key_event(30, 1), syn_event()]),
        Err(WireReject::StaleEpoch)
    );
    assert_eq!(reorder.next_expected(), 1);
    assert_eq!(reorder.buffered_len(), 0);

    assert_eq!(
        reorder.receive_lane1(5, 10, vec![key_event(30, 1), syn_event()]),
        Ok(DiscreteReceive::GapTooLarge)
    );
    assert_eq!(reorder.buffered_len(), 0);
    assert_eq!(
        reorder.receive_lane1(5, 9, vec![key_event(30, 1), syn_event()]),
        Ok(DiscreteReceive::Stored)
    );
    assert_eq!(reorder.buffered_len(), 1);

    reorder.start_epoch(6);
    assert_eq!(reorder.active_epoch(), Some(6));
    assert_eq!(reorder.next_expected(), 1);
    assert_eq!(reorder.buffered_len(), 0);
    let stale_tail = [DiscreteTailEntry {
        discrete_seq: 1,
        event: key_event(30, 1),
    }];
    assert_eq!(
        reorder.receive_tail(5, &stale_tail),
        Err(WireReject::StaleEpoch)
    );
    reorder.invalidate_epoch();
    assert_eq!(reorder.active_epoch(), None);
    assert_eq!(
        reorder.receive_lane1(6, 1, vec![key_event(30, 1), syn_event()]),
        Err(WireReject::StaleEpoch)
    );
}

#[test]
fn failed_apply_keeps_the_frame_buffered_and_tail_fills_gaps_with_syn() {
    let mut reorder = DiscreteReorderBuffer::new();
    reorder.start_epoch(9);
    assert_eq!(
        reorder.receive_lane1(9, 2, vec![key_event(30, 0), syn_event()]),
        Ok(DiscreteReceive::Stored)
    );
    let tail = [DiscreteTailEntry {
        discrete_seq: 1,
        event: key_event(30, 1),
    }];
    assert_eq!(reorder.receive_tail(9, &tail), Ok(DiscreteReceive::Stored));
    let delivered = reorder.drain_ready(|_, _| false);
    assert!(delivered.is_empty());
    assert_eq!(reorder.next_expected(), 1);
    assert_eq!(reorder.buffered_len(), 2);

    let mut batches = Vec::new();
    let delivered = reorder.drain_ready(|seq, events| {
        batches.push((seq, events.to_vec()));
        true
    });
    assert_eq!(delivered, vec![1, 2]);
    assert_eq!(reorder.next_expected(), 3);
    assert_eq!(batches.len(), 2);
    let tail_batch = batches.first().expect("tail batch");
    assert_eq!(tail_batch.0, 1);
    assert_eq!(
        tail_batch.1.first().copied(),
        Some(key_event(30, 1)),
        "keyDown is injected"
    );
    assert_eq!(
        tail_batch.1.last().copied(),
        Some(SYN_REPORT_EVENT),
        "tail entry appends SYN_REPORT"
    );
    assert_eq!(batches.last().map(|(seq, _)| *seq), Some(2));
}

#[test]
fn clipboard_fetch_header_reply_and_stream_digest_nodes_are_bounded() {
    let header = ClipboardFetchHeader {
        offer_id: [0x11; 16],
        requested_mime: "image/png".to_owned(),
        max_bytes: MAX_CLIPBOARD_STREAM_BYTES,
        prefetch: false,
    };
    let stream = encode_clipboard_fetch_stream(&header).expect("clipboard fetch stream");
    let (decoded, remainder) = decode_clipboard_fetch_stream(&stream).expect("decode stream");
    assert_eq!(decoded, header);
    assert!(remainder.is_empty());

    let mut bad_header = header.clone();
    bad_header.requested_mime = String::new();
    assert!(bad_header.encode_meta().is_err());
    bad_header.requested_mime = "text/plain".to_owned();
    bad_header.max_bytes = MAX_CLIPBOARD_STREAM_BYTES + 1;
    assert!(bad_header.encode_meta().is_err());

    let ok_reply = ClipboardFetchReply::Ok {
        total_bytes: MAX_CLIPBOARD_STREAM_BYTES,
    };
    let encoded = encode_clipboard_reply(&ok_reply, &header).expect("reply header");
    let (decoded, rest) = decode_clipboard_reply(&encoded, &header).expect("decode reply");
    assert_eq!(decoded, ok_reply);
    assert!(rest.is_empty());

    let oversized = ClipboardFetchReply::Ok {
        total_bytes: MAX_CLIPBOARD_STREAM_BYTES + 1,
    };
    assert!(encode_clipboard_reply(&oversized, &header).is_err());

    let prefetch = ClipboardFetchHeader {
        prefetch: true,
        ..header.clone()
    };
    let too_large_prefetch = ClipboardFetchReply::Ok {
        total_bytes: 65_537,
    };
    assert!(encode_clipboard_reply(&too_large_prefetch, &prefetch).is_err());

    let zero_len = [0u8, 0];
    assert_eq!(
        decode_clipboard_reply(&zero_len, &header),
        Err(WireReject::InvalidReplyLength(0))
    );
    let too_long = [0x10, 0x01];
    assert_eq!(
        decode_clipboard_reply(&too_long, &header),
        Err(WireReject::InvalidReplyLength(4097))
    );

    let data = b"streaming clipboard bytes";
    let mut hasher = StreamHasher::new(u64::try_from(data.len()).expect("length fits"));
    hasher.update(data).expect("hash data");
    let digest = blake3_digest(data);
    hasher.verify(&digest).expect("verified digest");
    let mut tampered = digest;
    if let Some(first) = tampered.first_mut() {
        *first ^= 1;
    }
    let mut hasher = StreamHasher::new(u64::try_from(data.len()).expect("length fits"));
    hasher.update(data).expect("hash data");
    assert_eq!(hasher.verify(&tampered), Err(WireReject::InvalidDigest));
    let mut hasher = StreamHasher::new(1);
    assert!(hasher.update(b"too much").is_err());
    verify_blake3(data, &digest).expect("direct verify");
    assert_eq!(
        verify_blake3(b"other", &digest),
        Err(WireReject::InvalidDigest)
    );
}

#[test]
fn bulk_manifest_validation_and_manifest_only_roundtrip_with_integrity() {
    let manifest = BulkManifest {
        offer_id: [0x22; 16],
        entries: vec![
            BulkEntry {
                rel_path: "dir".to_owned(),
                entry_kind: BulkEntryKind::Dir,
                size: 0,
                mtime_unix: 1,
                executable: false,
            },
            BulkEntry {
                rel_path: "dir/file.txt".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 5,
                mtime_unix: 2,
                executable: true,
            },
        ],
        skipped_symlinks: 1,
    };
    validate_bulk_manifest(&manifest).expect("valid manifest");
    let encoded = encode_manifest_only(&manifest, false).expect("uncompressed manifest");
    assert!(!encoded.compressed);
    let (decoded, total) = decode_manifest_only(&encoded.bytes).expect("decode manifest");
    assert_eq!(decoded, manifest);
    assert_eq!(total, encoded.uncompressed_len);

    let compressed = encode_manifest_only(&manifest, true).expect("compressed manifest");
    let (decoded, total) = decode_manifest_only(&compressed.bytes).expect("decode compressed");
    assert_eq!(decoded, manifest);
    assert_eq!(total, compressed.uncompressed_len);

    let mut tampered = encoded.bytes.clone();
    if let Some(last) = tampered.last_mut() {
        *last ^= 1;
    }
    assert_eq!(
        decode_manifest_only(&tampered),
        Err(WireReject::InvalidDigest)
    );

    let mut flags = encoded.bytes.clone();
    if let Some(flag) = flags.first_mut() {
        *flag = 0x80;
    }
    assert!(decode_manifest_only(&flags).is_err());

    let mut oversized = encoded.bytes.clone();
    // Set uncompressed_len above the 4 MiB bound.
    if let Some(slot) = oversized.get_mut(1..5) {
        slot.copy_from_slice(&(MAX_MANIFEST_UNCOMPRESSED_BYTES + 1).to_be_bytes());
    }
    assert!(decode_manifest_only(&oversized).is_err());

    let drive_path = BulkManifest {
        offer_id: [0x22; 16],
        entries: vec![BulkEntry {
            rel_path: "C:/example/startup.exe".to_owned(),
            entry_kind: BulkEntryKind::File,
            size: 1,
            mtime_unix: 0,
            executable: false,
        }],
        skipped_symlinks: 0,
    };
    assert!(validate_bulk_manifest(&drive_path).is_err());

    let missing_parent = BulkManifest {
        offer_id: [0x22; 16],
        entries: vec![BulkEntry {
            rel_path: "missing/file".to_owned(),
            entry_kind: BulkEntryKind::File,
            size: 1,
            mtime_unix: 0,
            executable: false,
        }],
        skipped_symlinks: 0,
    };
    assert!(validate_bulk_manifest(&missing_parent).is_err());

    let file_as_parent = BulkManifest {
        offer_id: [0x22; 16],
        entries: vec![
            BulkEntry {
                rel_path: "a".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 1,
                mtime_unix: 0,
                executable: false,
            },
            BulkEntry {
                rel_path: "a/b".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 1,
                mtime_unix: 0,
                executable: false,
            },
        ],
        skipped_symlinks: 0,
    };
    assert!(validate_bulk_manifest(&file_as_parent).is_err());

    let case_duplicate = BulkManifest {
        offer_id: [0x22; 16],
        entries: vec![
            BulkEntry {
                rel_path: "Dir/a".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 1,
                mtime_unix: 0,
                executable: false,
            },
            BulkEntry {
                rel_path: "dir/a".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 1,
                mtime_unix: 0,
                executable: false,
            },
        ],
        skipped_symlinks: 0,
    };
    assert!(validate_bulk_manifest(&case_duplicate).is_err());

    let bad_path = BulkManifest {
        offer_id: [0x22; 16],
        entries: vec![BulkEntry {
            rel_path: "../escape".to_owned(),
            entry_kind: BulkEntryKind::File,
            size: 1,
            mtime_unix: 0,
            executable: false,
        }],
        skipped_symlinks: 0,
    };
    assert!(validate_bulk_manifest(&bad_path).is_err());

    let bad_dir = BulkManifest {
        offer_id: [0x22; 16],
        entries: vec![BulkEntry {
            rel_path: "dir".to_owned(),
            entry_kind: BulkEntryKind::Dir,
            size: 1,
            mtime_unix: 0,
            executable: false,
        }],
        skipped_symlinks: 0,
    };
    assert!(validate_bulk_manifest(&bad_dir).is_err());

    let duplicate_path = BulkManifest {
        offer_id: [0x22; 16],
        entries: vec![
            BulkEntry {
                rel_path: "same".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 1,
                mtime_unix: 0,
                executable: false,
            },
            BulkEntry {
                rel_path: "same".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 2,
                mtime_unix: 0,
                executable: false,
            },
        ],
        skipped_symlinks: 0,
    };
    assert!(validate_bulk_manifest(&duplicate_path).is_err());

    let late_dir = BulkManifest {
        offer_id: [0x22; 16],
        entries: vec![
            BulkEntry {
                rel_path: "dir/file".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 1,
                mtime_unix: 0,
                executable: false,
            },
            BulkEntry {
                rel_path: "dir".to_owned(),
                entry_kind: BulkEntryKind::Dir,
                size: 0,
                mtime_unix: 0,
                executable: false,
            },
        ],
        skipped_symlinks: 0,
    };
    assert!(validate_bulk_manifest(&late_dir).is_err());

    let too_many = BulkManifest {
        offer_id: [0x22; 16],
        entries: (0..=MAX_MANIFEST_ENTRIES)
            .map(|index| BulkEntry {
                rel_path: format!("f{index}"),
                entry_kind: BulkEntryKind::File,
                size: 0,
                mtime_unix: 0,
                executable: false,
            })
            .collect(),
        skipped_symlinks: 0,
    };
    assert!(validate_bulk_manifest(&too_many).is_err());

    let zero_offer = BulkManifest {
        offer_id: [0; 16],
        entries: vec![BulkEntry {
            rel_path: "file".to_owned(),
            entry_kind: BulkEntryKind::File,
            size: 1,
            mtime_unix: 0,
            executable: false,
        }],
        skipped_symlinks: 0,
    };
    assert!(validate_bulk_manifest(&zero_offer).is_err());

    for entries in [
        vec![
            BulkEntry {
                rel_path: "Dir".to_owned(),
                entry_kind: BulkEntryKind::Dir,
                size: 0,
                mtime_unix: 0,
                executable: false,
            },
            BulkEntry {
                rel_path: "dir/file".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 1,
                mtime_unix: 0,
                executable: false,
            },
        ],
        vec![
            BulkEntry {
                rel_path: "Dir".to_owned(),
                entry_kind: BulkEntryKind::Dir,
                size: 0,
                mtime_unix: 0,
                executable: false,
            },
            BulkEntry {
                rel_path: "Dir/sub".to_owned(),
                entry_kind: BulkEntryKind::Dir,
                size: 0,
                mtime_unix: 0,
                executable: false,
            },
            BulkEntry {
                rel_path: "dir/sub/file".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 1,
                mtime_unix: 0,
                executable: false,
            },
        ],
    ] {
        let manifest = BulkManifest {
            offer_id: [0x22; 16],
            entries,
            skipped_symlinks: 0,
        };
        assert!(validate_bulk_manifest(&manifest).is_err());
    }

    let matching_case_prefix = BulkManifest {
        offer_id: [0x22; 16],
        entries: vec![
            BulkEntry {
                rel_path: "Dir".to_owned(),
                entry_kind: BulkEntryKind::Dir,
                size: 0,
                mtime_unix: 0,
                executable: false,
            },
            BulkEntry {
                rel_path: "Dir/file".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 1,
                mtime_unix: 0,
                executable: false,
            },
        ],
        skipped_symlinks: 0,
    };
    validate_bulk_manifest(&matching_case_prefix).expect("matching case prefix");
}

#[test]
fn bulk_fetch_stream_reply_and_empty_file_chunk_boundaries() {
    let header = BulkFetchHeader {
        offer_id: [0x33; 16],
        mode: BulkFetchMode::FileRange {
            file_index: 2,
            start_offset: 16,
        },
    };
    let stream = encode_bulk_fetch_stream(&header).expect("bulk stream header");
    let (decoded, rest) = decode_bulk_fetch_stream(&stream).expect("decode bulk header");
    assert_eq!(decoded, header);
    assert!(rest.is_empty());

    let ok = BulkFetchReply::Ok { total_bytes: 16 };
    let reply = encode_bulk_reply(&ok, &header).expect("bulk reply");
    let (decoded, rest) = decode_bulk_reply(&reply, &header).expect("decode bulk reply");
    assert_eq!(decoded, ok);
    assert!(rest.is_empty());
    assert!(encode_bulk_reply(&BulkFetchReply::Ok { total_bytes: 15 }, &header).is_err());

    let manifest_header = BulkFetchHeader {
        offer_id: [0x33; 16],
        mode: BulkFetchMode::ManifestOnly,
    };
    assert!(encode_bulk_reply(&BulkFetchReply::Ok { total_bytes: 0 }, &manifest_header).is_err());
    assert!(
        encode_bulk_reply(
            &BulkFetchReply::Ok {
                total_bytes: u64::from(MAX_MANIFEST_UNCOMPRESSED_BYTES) + 1
            },
            &manifest_header
        )
        .is_err()
    );

    let empty_digest = blake3_digest(b"");
    let empty = FileRangeChunk::from_data(&[], true, Some(empty_digest), false)
        .expect("zero-byte final chunk");
    let encoded = encode_file_range_chunk(&empty).expect("encode zero-byte chunk");
    assert_eq!(encoded.len(), 9 + 32);
    let decoded = decode_file_range_chunk(&encoded).expect("decode zero-byte chunk");
    assert_eq!(decoded, empty);
    assert!(decoded.decoded_payload().expect("payload").is_empty());

    let non_final_empty = FileRangeChunk {
        compressed: false,
        final_chunk: false,
        uncompressed_len: 0,
        payload: Vec::new(),
        digest: None,
    };
    assert!(encode_file_range_chunk(&non_final_empty).is_err());

    let chunk = FileRangeChunk::from_data(b"hello", false, None, false).expect("chunk");
    let encoded = encode_file_range_chunk(&chunk).expect("encode chunk");
    let decoded = decode_file_range_chunk(&encoded).expect("decode chunk");
    assert_eq!(decoded.decoded_payload().expect("payload"), b"hello");

    let final_chunk =
        FileRangeChunk::from_data(b"hello", true, Some(blake3_digest(b"hello")), false)
            .expect("final chunk");
    let encoded = encode_file_range_chunk(&final_chunk).expect("encode final chunk");
    assert_eq!(encoded.len(), 9 + 5 + 32);
    assert_eq!(
        decode_file_range_chunk(&encoded)
            .expect("decode final chunk")
            .decoded_payload()
            .expect("payload"),
        b"hello"
    );

    let mut bad_flags = encoded.clone();
    if let Some(flag) = bad_flags.get_mut(4) {
        *flag = 0x80;
    }
    assert!(decode_file_range_chunk(&bad_flags).is_err());
    let mut missing_digest = encoded.clone();
    missing_digest.truncate(9 + 5);
    assert!(decode_file_range_chunk(&missing_digest).is_err());
}

#[test]
fn bulk_chunks_reject_compression_bombs_and_oversize_limits() {
    let too_large = vec![0u8; 65_537];
    let digest = blake3_digest(&too_large);
    assert!(FileRangeChunk::from_data(&too_large, true, Some(digest), false).is_err());

    let zeros = vec![0u8; 65_537];
    let compressed = lz4_flex::block::compress(&zeros);
    let bomb = FileRangeChunk {
        compressed: true,
        final_chunk: true,
        uncompressed_len: 65_536,
        payload: compressed.clone(),
        digest: Some(blake3_digest(&zeros)),
    };
    assert!(bomb.validate().is_ok());
    assert!(bomb.decoded_payload().is_err());

    let mut raw_bomb = Vec::new();
    push_u32(
        &mut raw_bomb,
        u32::try_from(compressed.len()).expect("compressed len fits"),
    );
    raw_bomb.push(0x03);
    push_u32(&mut raw_bomb, 65_536);
    raw_bomb.extend_from_slice(&compressed);
    raw_bomb.extend_from_slice(&blake3_digest(&zeros));
    assert!(decode_file_range_chunk(&raw_bomb).is_err());

    let inflated = FileRangeChunk {
        compressed: true,
        final_chunk: true,
        uncompressed_len: 10,
        payload: vec![0u8; 10],
        digest: Some(blake3_digest(b"0123456789")),
    };
    assert!(inflated.validate().is_err());

    let declared_too_large = encode_manifest_only(
        &BulkManifest {
            offer_id: [0x22; 16],
            entries: Vec::new(),
            skipped_symlinks: 0,
        },
        true,
    );
    assert!(declared_too_large.is_ok());

    let mut manifest_bomb = encode_manifest_only(
        &BulkManifest {
            offer_id: [0x22; 16],
            entries: Vec::new(),
            skipped_symlinks: 0,
        },
        false,
    )
    .expect("empty manifest")
    .bytes;
    if let Some(slot) = manifest_bomb.get_mut(1..5) {
        slot.copy_from_slice(&(MAX_MANIFEST_UNCOMPRESSED_BYTES + 1).to_be_bytes());
    }
    assert!(decode_manifest_only(&manifest_bomb).is_err());
}

#[test]
fn tail_rejects_non_key_entries() {
    let mut reorder = DiscreteReorderBuffer::new();
    reorder.start_epoch(1);
    let invalid = [DiscreteTailEntry {
        discrete_seq: 1,
        event: InputEvent {
            kind: 2,
            code: 0,
            value: 0,
        },
    }];
    assert_eq!(
        reorder.receive_tail(1, &invalid),
        Err(WireReject::InvalidMessage(
            "tail entry must carry a non-zero key sequence"
        ))
    );
    assert_eq!(reorder.buffered_len(), 0);
    let zero_seq = [DiscreteTailEntry {
        discrete_seq: 0,
        event: key_event(30, 1),
    }];
    assert!(reorder.receive_tail(1, &zero_seq).is_err());
}

#[test]
fn release_all_and_new_epoch_reject_stale_tail_keydown() {
    let mut reorder = DiscreteReorderBuffer::new();
    reorder.start_epoch(1);
    let first = [DiscreteTailEntry {
        discrete_seq: 1,
        event: key_event(30, 1),
    }];
    assert_eq!(reorder.receive_tail(1, &first), Ok(DiscreteReceive::Stored));
    let mut injected = Vec::new();
    let seqs = reorder.drain_ready(|seq, events| {
        injected.push((seq, events.to_vec()));
        true
    });
    assert_eq!(seqs, vec![1]);
    assert_eq!(injected.len(), 1);

    reorder.start_epoch(2);
    let stale_repress = [DiscreteTailEntry {
        discrete_seq: 1,
        event: key_event(30, 1),
    }];
    assert_eq!(
        reorder.receive_tail(1, &stale_repress),
        Err(WireReject::StaleEpoch)
    );
    assert_eq!(reorder.next_expected(), 1);
    assert_eq!(reorder.buffered_len(), 0);
    assert!(
        reorder
            .drain_ready(|_, _| {
                panic!("stale tail must not be injected");
            })
            .is_empty()
    );

    let mut tail = UnackedDiscreteTail::new();
    let press = [key_event(30, 1), syn_event()];
    assert!(tail.push_if_eligible(1, &press));
    tail.acknowledge(1);
    assert!(tail.is_empty());
    tail.clear();
    assert!(tail.is_empty());
}

#[test]
fn file_range_start_at_eof_accepts_empty_final_chunk_and_full_digest() {
    let header = BulkFetchHeader {
        offer_id: [0x44; 16],
        mode: BulkFetchMode::FileRange {
            file_index: 0,
            start_offset: 5,
        },
    };
    let reply = BulkFetchReply::Ok { total_bytes: 5 };
    let encoded_reply = encode_bulk_reply(&reply, &header).expect("eof reply");
    let (decoded, rest) = decode_bulk_reply(&encoded_reply, &header).expect("decode eof reply");
    assert_eq!(decoded, reply);
    assert!(rest.is_empty());

    let full_digest = blake3_digest(b"hello");
    let empty_final = FileRangeChunk::from_data(&[], true, Some(full_digest), false)
        .expect("empty final chunk at EOF");
    let encoded = encode_file_range_chunk(&empty_final).expect("encode EOF chunk");
    let decoded = decode_file_range_chunk(&encoded).expect("decode EOF chunk");
    assert_eq!(decoded, empty_final);
    verify_resumed_file(b"hello", &[], 5, &full_digest).expect("resumed EOF verified");
    assert_eq!(decoded.digest, Some(full_digest));
}

#[test]
fn resumed_file_digest_detects_prefix_and_suffix_tampering() {
    let file = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let split = 10;
    let prefix = file.get(..split).expect("prefix");
    let suffix = file.get(split..).expect("suffix");
    let total = u64::try_from(file.len()).expect("length fits");
    let digest = blake3_digest(file);
    verify_resumed_file(prefix, suffix, total, &digest).expect("resume verified");

    let mut wrong_prefix = prefix.to_vec();
    if let Some(first) = wrong_prefix.first_mut() {
        *first ^= 1;
    }
    assert_eq!(
        verify_resumed_file(&wrong_prefix, suffix, total, &digest),
        Err(WireReject::InvalidDigest)
    );
    let mut wrong_suffix = suffix.to_vec();
    if let Some(last) = wrong_suffix.last_mut() {
        *last ^= 1;
    }
    assert_eq!(
        verify_resumed_file(prefix, &wrong_suffix, total, &digest),
        Err(WireReject::InvalidDigest)
    );
    assert_eq!(
        verify_resumed_file(prefix, suffix, total + 1, &digest),
        Err(WireReject::InvalidDigest)
    );
}

#[test]
fn golden_and_truncation_for_lane3_lane4_framing() {
    let clip_header = ClipboardFetchHeader {
        offer_id: [0x11; 16],
        requested_mime: "text/plain".to_owned(),
        max_bytes: 1024,
        prefetch: false,
    };
    let clip_meta_hex = "a4686f666665725f696490111111111111111111111111111111116e7265717565737465645f6d696d656a746578742f706c61696e696d61785f6279746573190400687072656665746368f4";
    let clip_fetch_hex = "0300004ca4686f666665725f696490111111111111111111111111111111116e7265717565737465645f6d696d656a746578742f706c61696e696d61785f6279746573190400687072656665746368f4";
    let clip_reply_hex = "0012a1624f6ba16b746f74616c5f627974657305";
    let clip_meta = clip_header.encode_meta().expect("clip meta");
    assert_eq!(clip_meta, crate::decode_hex(clip_meta_hex).expect("hex"));
    let clip_fetch = encode_clipboard_fetch_stream(&clip_header).expect("clip fetch");
    assert_eq!(clip_fetch, crate::decode_hex(clip_fetch_hex).expect("hex"));
    let clip_reply =
        encode_clipboard_reply(&ClipboardFetchReply::Ok { total_bytes: 5 }, &clip_header)
            .expect("clip reply");
    assert_eq!(clip_reply, crate::decode_hex(clip_reply_hex).expect("hex"));

    let bulk_header = BulkFetchHeader {
        offer_id: [0x22; 16],
        mode: BulkFetchMode::FileRange {
            file_index: 2,
            start_offset: 16,
        },
    };
    let bulk_meta_hex = "a2686f666665725f6964901822182218221822182218221822182218221822182218221822182218221822646d6f6465a16a66696c655f72616e6765a26a66696c655f696e646578026c73746172745f6f666673657410";
    let bulk_fetch_hex = "04000057a2686f666665725f6964901822182218221822182218221822182218221822182218221822182218221822646d6f6465a16a66696c655f72616e6765a26a66696c655f696e646578026c73746172745f6f666673657410";
    let bulk_reply_hex = "0013a1624f6ba16b746f74616c5f62797465731820";
    let bulk_meta = bulk_header.encode_meta().expect("bulk meta");
    assert_eq!(bulk_meta, crate::decode_hex(bulk_meta_hex).expect("hex"));
    let bulk_fetch = encode_bulk_fetch_stream(&bulk_header).expect("bulk fetch");
    assert_eq!(bulk_fetch, crate::decode_hex(bulk_fetch_hex).expect("hex"));
    let bulk_reply = encode_bulk_reply(&BulkFetchReply::Ok { total_bytes: 32 }, &bulk_header)
        .expect("bulk reply");
    assert_eq!(bulk_reply, crate::decode_hex(bulk_reply_hex).expect("hex"));

    let chunk = FileRangeChunk {
        compressed: false,
        final_chunk: true,
        uncompressed_len: 3,
        payload: b"abc".to_vec(),
        digest: Some([0x44; 32]),
    };
    let chunk_hex =
        "0000000302000000036162634444444444444444444444444444444444444444444444444444444444444444";
    let chunk_bytes = encode_file_range_chunk(&chunk).expect("chunk");
    assert_eq!(chunk_bytes, crate::decode_hex(chunk_hex).expect("hex"));

    for end in 0..clip_meta.len() {
        assert!(ClipboardFetchHeader::decode_meta(clip_meta.get(..end).unwrap_or(&[])).is_err());
    }
    for end in 0..clip_fetch.len() {
        assert!(decode_clipboard_fetch_stream(clip_fetch.get(..end).unwrap_or(&[])).is_err());
    }
    for end in 0..clip_reply.len() {
        assert!(
            decode_clipboard_reply(clip_reply.get(..end).unwrap_or(&[]), &clip_header).is_err()
        );
    }
    for end in 0..bulk_meta.len() {
        assert!(BulkFetchHeader::decode_meta(bulk_meta.get(..end).unwrap_or(&[])).is_err());
    }
    for end in 0..bulk_fetch.len() {
        assert!(decode_bulk_fetch_stream(bulk_fetch.get(..end).unwrap_or(&[])).is_err());
    }
    for end in 0..bulk_reply.len() {
        assert!(decode_bulk_reply(bulk_reply.get(..end).unwrap_or(&[]), &bulk_header).is_err());
    }
    for end in 0..chunk_bytes.len() {
        assert!(decode_file_range_chunk(chunk_bytes.get(..end).unwrap_or(&[])).is_err());
    }
}

#[test]
fn input_discrete_rejects_zero_sequence() {
    let message = WireMessage::InputDiscrete(InputDiscrete {
        epoch: 7,
        seq: 0,
        events: vec![key_event(30, 1), syn_event()],
    });
    assert!(matches!(
        message.validate(),
        Err(WireReject::InvalidMessage(_))
    ));
    assert!(encode_frame(&message).is_err());
    let payload = postcard::to_allocvec(&InputDiscrete {
        epoch: 7,
        seq: 0,
        events: vec![key_event(30, 1), syn_event()],
    })
    .expect("postcard payload");
    let mut raw = Vec::new();
    push_u32(
        &mut raw,
        u32::try_from(payload.len() + 4).expect("frame len"),
    );
    push_u16(&mut raw, MSG_INPUT_DISCRETE);
    push_u16(&mut raw, 0);
    raw.extend_from_slice(&payload);
    assert!(matches!(
        decode_frame(
            StreamKind::Input,
            CAP_INPUT_V1,
            GateState::ActiveNetworkOnly,
            &raw
        ),
        Err(WireReject::InvalidMessage(_))
    ));
}

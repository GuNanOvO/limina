//! Wire framing and send-policy helpers shared by the mesh engine: pointer
//! coalescing, queue selection, identity encoding, and stream read/write.

use std::io;

use limina_proto::{InputEvent, PeerId};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::MESH_VERSION;
use crate::protocol::{MemberInfo, MeshMessage};

pub(crate) const LINE_LIMIT: usize = 512 * 1024;
const MAX_NETWORK_MEMBERS: usize = 64;
/// Removed-member tombstones are shipped in every full snapshot. Keep the
/// set bounded well below the 512 KiB line limit.
pub const MAX_NETWORK_TOMBSTONES: usize = 128;

pub(crate) fn coalesce_pointer_events(events: &[InputEvent]) -> Vec<InputEvent> {
    // The unreliable pointer lane carries only REL_X/REL_Y. Keep the hot path
    // allocation-free apart from the returned batch itself; preserve any
    // unexpected event instead of silently dropping it.
    let (mut dx, mut dy) = (0i32, 0i32);
    let (mut saw_x, mut saw_y) = (false, false);
    let mut out = Vec::with_capacity(8);
    for event in events {
        match event.kind {
            2 if event.code == 0 => {
                saw_x = true;
                dx = dx.saturating_add(event.value);
            }
            2 if event.code == 1 => {
                saw_y = true;
                dy = dy.saturating_add(event.value);
            }
            0 => {}
            _ => out.push(*event),
        }
    }
    if saw_x {
        out.push(InputEvent {
            kind: 2,
            code: 0,
            value: dx,
        });
    }
    if saw_y {
        out.push(InputEvent {
            kind: 2,
            code: 1,
            value: dy,
        });
    }
    if !out.is_empty() {
        out.push(InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        });
    }
    out
}

pub(crate) fn reliable_message(message: &MeshMessage) -> bool {
    match message {
        // Keys/buttons, input acknowledgement, and output geometry must be
        // reliable and ordered with lease releases; a dropped key-up leaves a
        // stuck key on the target and a dropped ack falsely trips the watchdog.
        MeshMessage::Input { .. }
        | MeshMessage::Outputs { .. }
        | MeshMessage::InputApplied { .. } => true,
        MeshMessage::Ping { .. } | MeshMessage::Pong { .. } => false,
        MeshMessage::InputRejected { .. }
        | MeshMessage::LeaseClaim { .. }
        | MeshMessage::LeasePolicy { .. }
        | MeshMessage::LeaseAck { .. }
        | MeshMessage::LeaseReject { .. }
        | MeshMessage::LeaseRelease { .. }
        | MeshMessage::LeaseReturn { .. }
        | MeshMessage::LeaseHandoff { .. }
        | MeshMessage::LeaseHandoffReject { .. } => true,
        MeshMessage::Heartbeat { .. } => false,
        MeshMessage::NetworkClosed { .. }
        | MeshMessage::NetworkMemberPresence { .. }
        | MeshMessage::NetworkMemberLeft { .. }
        | MeshMessage::NetworkSnapshot { .. }
        | MeshMessage::Topology { .. }
        | MeshMessage::CalibrationOpen { .. }
        | MeshMessage::CalibrationDraft { .. }
        | MeshMessage::CalibrationPointer { .. }
        | MeshMessage::CalibrationClose { .. }
        | MeshMessage::Clipboard { .. }
        | MeshMessage::IdentifyScreen { .. }
        | MeshMessage::ToggleEdgeSuppress { .. } => true,
        _ => false,
    }
}

pub fn validate_snapshot(members: &[MemberInfo]) -> bool {
    members.len() <= MAX_NETWORK_MEMBERS
}

pub fn validate_snapshot_with_tombstones(
    members: &[MemberInfo],
    removed_members: &[PeerId],
) -> bool {
    validate_snapshot(members) && removed_members.len() <= MAX_NETWORK_TOMBSTONES
}

pub(crate) fn hello(
    local: PeerId,
    name: &str,
    network: &str,
    udp_port: u16,
    session_port: u16,
) -> MeshMessage {
    MeshMessage::Hello {
        version: MESH_VERSION,
        peer_id: hex(&local.0),
        name: name.to_owned(),
        network_id: network.to_owned(),
        udp_port,
        session_port,
        app_version: Some(crate::APP_VERSION.to_owned()),
        min_mesh_version: Some(MESH_VERSION),
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(crate) fn parse_peer_id(text: &str) -> Option<PeerId> {
    limina_proto::parse_peer_id_hex(text)
}

/// Encode the largest prefix of `batch` that fits in `limit`. Returns the
/// bytes and the number of messages consumed; the caller must retain the tail.
pub(crate) fn encode_batch(batch: &[MeshMessage], limit: usize) -> (Vec<u8>, usize) {
    let mut bytes = Vec::new();
    let mut consumed = 0;
    for message in batch {
        let Ok(mut line) = serde_json::to_vec(message) else {
            consumed += 1;
            continue;
        };
        line.push(b'\n');
        if line.len() > limit {
            consumed += 1;
            continue;
        }
        if bytes.len() + line.len() > limit {
            break;
        }
        bytes.extend_from_slice(&line);
        consumed += 1;
    }
    (bytes, consumed)
}

pub(crate) async fn write_line<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    message: &MeshMessage,
) -> io::Result<()> {
    let mut line = serde_json::to_vec(message).map_err(io::Error::other)?;
    line.push(b'\n');
    writer.write_all(&line).await
}

pub(crate) async fn read_line<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if bytes.is_empty() {
                return Ok(None);
            }
            break;
        }
        let (take, newline) = match available.iter().position(|&byte| byte == b'\n') {
            Some(index) => (index + 1, true),
            None => (available.len(), false),
        };
        if bytes.len().saturating_add(take) > LINE_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "mesh line too large",
            ));
        }
        bytes.extend_from_slice(&available[..take]);
        reader.consume(take);
        if newline {
            break;
        }
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

#[cfg(test)]
mod priority_tests {
    use super::{coalesce_pointer_events, reliable_message};
    use crate::protocol::MeshMessage;

    #[test]
    fn pointer_relative_deltas_coalesce_to_one_frame() {
        let events = vec![
            limina_proto::InputEvent {
                kind: 2,
                code: 0,
                value: 3,
            },
            limina_proto::InputEvent {
                kind: 2,
                code: 1,
                value: -2,
            },
            limina_proto::InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            },
            limina_proto::InputEvent {
                kind: 2,
                code: 0,
                value: 4,
            },
            limina_proto::InputEvent {
                kind: 2,
                code: 1,
                value: 5,
            },
            limina_proto::InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            },
        ];
        let out = coalesce_pointer_events(&events);
        assert_eq!(
            out,
            vec![
                limina_proto::InputEvent {
                    kind: 2,
                    code: 0,
                    value: 7
                },
                limina_proto::InputEvent {
                    kind: 2,
                    code: 1,
                    value: 3
                },
                limina_proto::InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0
                },
            ]
        );
    }

    #[test]
    fn input_and_outputs_use_reliable_ordered_control() {
        assert!(reliable_message(&MeshMessage::Input {
            source: "00".repeat(16),
            epoch: 1,
            seq: u64::from(u32::MAX) + 7,
            events: Vec::new(),
        }));
        assert!(reliable_message(&MeshMessage::Outputs {
            peer: "00".repeat(16),
            revision: 4,
            outputs: Vec::new(),
        }));
        assert!(reliable_message(&MeshMessage::InputApplied {
            target: "00".repeat(16),
            source: "11".repeat(16),
            epoch: 1,
            seq: 3,
        }));
    }

    #[test]
    fn pointer_coalescing_saturates_instead_of_overflowing() {
        let events = vec![
            limina_proto::InputEvent {
                kind: 2,
                code: 0,
                value: i32::MAX,
            },
            limina_proto::InputEvent {
                kind: 2,
                code: 0,
                value: i32::MAX,
            },
            limina_proto::InputEvent {
                kind: 2,
                code: 1,
                value: i32::MIN,
            },
            limina_proto::InputEvent {
                kind: 2,
                code: 1,
                value: i32::MIN,
            },
        ];
        let out = super::coalesce_pointer_events(&events);
        assert_eq!(out[0].value, i32::MAX);
        assert_eq!(out[1].value, i32::MIN);
    }

    #[test]
    fn peer_id_parser_rejects_multibyte_utf8_without_panicking() {
        let mixed = "中文中文中文中文中文中文中文中文中文中文中";
        assert_eq!(super::parse_peer_id(mixed), None);
        let valid = "00112233445566778899aabbccddeeff";
        assert_eq!(
            super::parse_peer_id(valid),
            Some(limina_proto::PeerId([
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff,
            ]))
        );
    }

    #[test]
    fn network_and_topology_use_control_queue() {
        assert!(reliable_message(&MeshMessage::NetworkClosed {
            network: "home".to_owned(),
            epoch: 1,
            by: "00".repeat(16),
        }));
    }
    #[test]
    fn lease_handoff_messages_use_control_queue() {
        assert!(reliable_message(&MeshMessage::LeaseHandoff {
            owner: "00".repeat(16),
            from: "01".repeat(16),
            to: "02".repeat(16),
            epoch: 7,
            handoff_id: 11,
            side: None,
            along: 0,
            to_output: 0,
            global_x: 0,
            global_y: 0,
            aligned: false,
        }));
        assert!(reliable_message(&MeshMessage::LeaseHandoffReject {
            owner: "00".repeat(16),
            from: "01".repeat(16),
            to: "02".repeat(16),
            epoch: 7,
            handoff_id: 11,
            reason: "not-current-target".to_owned(),
        }));
    }

    #[test]
    fn snapshot_tombstones_are_bounded() {
        let peer = limina_proto::PeerId([0x11; 16]);
        let at_limit = vec![peer; super::MAX_NETWORK_TOMBSTONES];
        assert!(super::validate_snapshot_with_tombstones(&[], &at_limit));
        let mut over = at_limit;
        over.push(peer);
        assert!(!super::validate_snapshot_with_tombstones(&[], &over));
    }

    #[test]
    fn visual_cue_and_suppress_control_messages_use_the_reliable_lane() {
        assert!(reliable_message(&MeshMessage::IdentifyScreen {
            target: "01".repeat(16),
            output: 0,
        }));
        assert!(reliable_message(&MeshMessage::ToggleEdgeSuppress {
            target: "01".repeat(16),
        }));
    }
}

#[cfg(test)]
mod framing_tests {
    use crate::protocol::MeshMessage;
    use limina_proto::{ClipboardChunk, ClipboardMessage};
    use tokio::io::BufReader;

    use super::{LINE_LIMIT, encode_batch, read_line};

    #[test]
    fn encode_batch_retains_messages_that_exceed_the_byte_budget() {
        let batch: Vec<MeshMessage> = (0..5)
            .map(|index| MeshMessage::Clipboard {
                message: ClipboardMessage::Chunk(ClipboardChunk {
                    transfer_id: [index; 16],
                    offset: index as u32 * 1024,
                    data: vec![7; 1024],
                }),
            })
            .collect();
        let (bytes, consumed) = encode_batch(&batch, 3_000);
        assert!(consumed > 0);
        assert!(consumed < batch.len());
        assert!(!bytes.is_empty());
        let (tail_bytes, tail_consumed) = encode_batch(&batch[consumed..], 3_000);
        assert!(tail_consumed > 0);
        assert!(!tail_bytes.is_empty());
    }

    #[tokio::test]
    async fn rejects_oversized_line_without_unbounded_buffering() {
        let mut reader = BufReader::new(tokio::io::repeat(b'x'));
        let err = read_line(&mut reader)
            .await
            .expect_err("oversized line must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("too large"));
    }

    #[tokio::test]
    async fn accepts_exact_limit_and_rejects_one_more_byte() {
        let mut at_limit = vec![b'a'; LINE_LIMIT - 1];
        at_limit.push(b'\n');
        let mut reader = BufReader::new(&at_limit[..]);
        let line = read_line(&mut reader)
            .await
            .expect("read exact-limit line")
            .expect("line present");
        assert_eq!(line.len(), LINE_LIMIT);
        assert!(line.ends_with('\n'));

        let mut too_long = vec![b'a'; LINE_LIMIT];
        too_long.push(b'\n');
        let mut reader = BufReader::new(&too_long[..]);
        let err = read_line(&mut reader)
            .await
            .expect_err("limit + 1 bytes must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }
}

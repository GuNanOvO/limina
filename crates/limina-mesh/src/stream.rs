//! Wire framing and send-policy helpers shared by the mesh engine: pointer
//! coalescing, queue selection, identity encoding, and stream read/write.

use std::io;

use limina_proto::{InputEvent, PeerId};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::MESH_VERSION;
use crate::protocol::{MemberInfo, MeshMessage};

pub(crate) const LINE_LIMIT: usize = 512 * 1024;
const MAX_NETWORK_MEMBERS: usize = 64;

pub(crate) fn coalesce_pointer_events(events: &[InputEvent]) -> Vec<InputEvent> {
    use std::collections::BTreeMap;
    let mut relative: BTreeMap<u16, i32> = BTreeMap::new();
    let mut out = Vec::with_capacity(8);
    for event in events {
        match event.kind {
            2 => *relative.entry(event.code).or_insert(0) += event.value,
            0 => {}
            _ => {
                // Pointer batches should be pure REL/SYN, but preserve any
                // unexpected event rather than silently losing it.
                out.push(*event);
            }
        }
    }
    for (code, value) in relative {
        out.push(InputEvent {
            kind: 2,
            code,
            value,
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
        MeshMessage::Input { .. } | MeshMessage::Ping => false,
        MeshMessage::InputRejected { .. }
        | MeshMessage::LeaseClaim { .. }
        | MeshMessage::LeaseAck { .. }
        | MeshMessage::LeaseReject { .. }
        | MeshMessage::LeaseRelease { .. }
        | MeshMessage::LeaseHandoff { .. }
        | MeshMessage::LeaseHandoffReject { .. } => true,
        MeshMessage::InputApplied { .. } | MeshMessage::Heartbeat { .. } => false,
        MeshMessage::Focus { side: Some(_), .. }
        | MeshMessage::Focus { takeover: true, .. }
        | MeshMessage::NetworkClosed { .. }
        | MeshMessage::NetworkMemberPresence { .. }
        | MeshMessage::NetworkMemberLeft { .. }
        | MeshMessage::NetworkMemberJoined { .. }
        | MeshMessage::NetworkSnapshot { .. }
        | MeshMessage::Topology { .. }
        | MeshMessage::Clipboard { .. } => true,
        _ => false,
    }
}

pub(crate) fn normalize_network(network: &str) -> &str {
    if network.is_empty() {
        limina_config::LEGACY_NETWORK
    } else {
        network
    }
}

pub fn validate_snapshot(members: &[MemberInfo]) -> bool {
    members.len() <= MAX_NETWORK_MEMBERS
}

pub(crate) fn hello(local: PeerId, name: &str, network: &str, udp_port: u16) -> MeshMessage {
    MeshMessage::Hello {
        version: MESH_VERSION,
        peer_id: hex(&local.0),
        name: name.to_owned(),
        network_id: network.to_owned(),
        udp_port,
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
    if text.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    for (index, slot) in id.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(PeerId(id))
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
    let mut line = String::new();
    let read = reader.read_line(&mut line).await?;
    if read == 0 {
        return Ok(None);
    }
    if line.len() > LINE_LIMIT {
        return Err(io::Error::other("mesh line too large"));
    }
    Ok(Some(line))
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
    fn input_is_not_reliable_control() {
        assert!(!reliable_message(&MeshMessage::Input {
            source: "00".repeat(16),
            epoch: 1,
            seq: 1,
            events: Vec::new(),
        }));
    }

    #[test]
    fn edge_focus_and_topology_use_control_queue() {
        assert!(reliable_message(&MeshMessage::Focus {
            owner: "00".repeat(16),
            generation: 1,
            side: Some("right".to_owned()),
            along: 500,
            to_output: 0,
            global_x: 0,
            global_y: 0,
            aligned: false,
            takeover: false,
        }));
        assert!(reliable_message(&MeshMessage::NetworkClosed {
            network: "legacy".to_owned(),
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
}

#[cfg(test)]
mod framing_tests {
    use crate::protocol::MeshMessage;
    use limina_proto::{ClipboardChunk, ClipboardMessage};

    use super::encode_batch;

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
}

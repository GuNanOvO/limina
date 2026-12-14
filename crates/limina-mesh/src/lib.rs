//! Symmetric full-mesh transport for Limina nodes.
//! Every node listens and dials peers that have an address. Duplicate
//! connections are collapsed deterministically: the connection initiated by
//! the lower peer id wins, so both ends keep the same socket. The transport
//! only carries JSON messages; input/focus policy lives in liminad.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use limina_config::{Identity, PeerStore};
use limina_proto::{InputBatch, InputEvent, PeerId};
use limina_tls::{
    accept, client_config, client_peer_fingerprint, client_udp_key, connect, fingerprint,
    server_config, server_peer_fingerprint, server_udp_key,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

mod protocol;
mod session;
mod udp;

pub use protocol::*;
pub use session::start;

pub const MESH_PORT: u16 = 7381;
pub const POINTER_UDP_PORT: u16 = udp::UDP_PORT;
pub const MESH_VERSION: u16 = 7;
const LINE_LIMIT: usize = 512 * 1024;
const MAX_NETWORK_MEMBERS: usize = 64;

enum Command {
    Send(PeerId, MeshMessage),
    Broadcast(MeshMessage),
    Reload,
    Reconnect,
    SetNetwork(String),
}

#[derive(Clone)]
pub struct MeshHandle {
    local: PeerId,
    name: Arc<Mutex<String>>,
    network: Arc<Mutex<String>>,
    commands: mpsc::UnboundedSender<Command>,
    pointer: mpsc::Sender<(PeerId, InputBatch)>,
}

impl MeshHandle {
    pub fn local(&self) -> PeerId {
        self.local
    }

    pub async fn send(&self, target: PeerId, message: MeshMessage) {
        let _ = self.commands.send(Command::Send(target, message));
    }

    pub async fn broadcast(&self, message: MeshMessage) {
        let _ = self.commands.send(Command::Broadcast(message));
    }

    /// Send pointer-only input over the authenticated UDP fast path. The mesh
    /// writer falls back to TCP when no UDP session is available.
    pub async fn send_pointer(&self, target: PeerId, batch: InputBatch) {
        let _ = self.pointer.try_send((target, batch));
    }

    pub fn reload(&self) {
        let _ = self.commands.send(Command::Reload);
    }

    pub fn reconnect(&self) {
        let _ = self.commands.send(Command::Reconnect);
    }

    /// Switch the active network. Existing sessions are dropped; the dialer
    /// picks up only peers in the new network on its next tick.
    pub fn set_network(&self, network: impl Into<String>) {
        let network = normalize_network(&network.into()).to_owned();
        *self.network.lock().expect("mesh network mutex") = network.clone();
        let _ = self.commands.send(Command::SetNetwork(network));
    }

    pub fn network(&self) -> String {
        self.network.lock().expect("mesh network mutex").clone()
    }

    /// Update the name advertised by future handshakes. Call reconnect for
    /// existing sessions; this is a display name, never an authentication fact.
    pub fn set_name(&self, name: &str) {
        *self.name.lock().expect("mesh name mutex") = name.to_owned();
    }
}

fn coalesce_pointer_events(events: &[InputEvent]) -> Vec<InputEvent> {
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

fn reliable_message(message: &MeshMessage) -> bool {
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

fn normalize_network(network: &str) -> &str {
    if network.is_empty() {
        limina_config::LEGACY_NETWORK
    } else {
        network
    }
}

pub fn validate_snapshot(members: &[MemberInfo]) -> bool {
    members.len() <= MAX_NETWORK_MEMBERS
}

struct Session {
    id: u64,
    outgoing: bool,
    writer: mpsc::Sender<MeshMessage>,
    control: mpsc::UnboundedSender<MeshMessage>,
    bulk: mpsc::Sender<MeshMessage>,
    udp_addr: Option<std::net::SocketAddr>,
    udp_key: Option<[u8; 32]>,
    udp_replay: udp::ReplayWindow,
    stop: oneshot::Sender<()>,
}

type Sessions = Arc<Mutex<HashMap<PeerId, Session>>>;

fn hello(local: PeerId, name: &str, network: &str, udp_port: u16) -> MeshMessage {
    MeshMessage::Hello {
        version: MESH_VERSION,
        peer_id: hex(&local.0),
        name: name.to_owned(),
        network_id: network.to_owned(),
        udp_port,
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn parse_peer_id(text: &str) -> Option<PeerId> {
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
fn encode_batch(batch: &[MeshMessage], limit: usize) -> (Vec<u8>, usize) {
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

async fn write_line<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    message: &MeshMessage,
) -> io::Result<()> {
    let mut line = serde_json::to_vec(message).map_err(io::Error::other)?;
    line.push(b'\n');
    writer.write_all(&line).await
}

async fn read_line<R: tokio::io::AsyncRead + Unpin>(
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
    use super::{MeshMessage, coalesce_pointer_events, reliable_message};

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
mod wire_golden_tests {
    use super::{MemberInfo, MeshMessage, encode_batch};
    use limina_proto::{
        ClipboardChunk, ClipboardMessage, InputEvent, OutputAnnounce, PeerId, Side,
        TopologyAnnounce, TopologyEdge, TopologyNode,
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
                version: 7,
                peer_id: peer(1),
                name: "desk".to_owned(),
                network_id: "home".to_owned(),
                udp_port: 7381,
            },
            concat!(
                r#"{"cmd":"hello","version":7,"peer_id":"01010101010101010101010101010101","#,
                r#""name":"desk","network_id":"home","udp_port":7381}"#,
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
            },
            concat!(
                r#"{"cmd":"lease_claim","target":"03030303030303030303030303030303","#,
                r#""source":"02020202020202020202020202020202","epoch":7,"side":"right","#,
                r#""along":500,"to_output":0,"global_x":960,"global_y":540,"aligned":false}"#,
            ),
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
    fn focus_json_matches_golden() {
        round_trip_json(
            &MeshMessage::Focus {
                owner: peer(3),
                generation: 4,
                side: Some("right".to_owned()),
                along: 500,
                to_output: 1,
                global_x: 1920,
                global_y: 540,
                aligned: true,
                takeover: true,
            },
            concat!(
                r#"{"cmd":"focus","owner":"03030303030303030303030303030303","generation":4,"#,
                r#""side":"right","along":500,"to_output":1,"global_x":1920,"global_y":540,"#,
                r#""aligned":true,"takeover":true}"#,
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
            }
        );
    }

    #[test]
    fn legacy_focus_defaults_optional_fields() {
        let message: MeshMessage = serde_json::from_str(
            r#"{"cmd":"focus","owner":"03030303030303030303030303030303","generation":4}"#,
        )
        .expect("legacy focus decode");
        assert_eq!(
            message,
            MeshMessage::Focus {
                owner: peer(3),
                generation: 4,
                side: None,
                along: 0,
                to_output: 0,
                global_x: 0,
                global_y: 0,
                aligned: false,
                takeover: false,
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

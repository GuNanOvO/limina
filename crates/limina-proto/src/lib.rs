//! Versioned wire messages and framing for Limina.
//! The frame header is fixed at eight bytes so a peer can reject incompatible
//! versions before decoding the version-dependent body. Message variants are
//! append-only; never reorder or remove one.

#![forbid(unsafe_code)]

use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const PROTOCOL_VERSION: u16 = 1;
pub const MAGIC: [u8; 2] = *b"LM";
pub const HEADER_LEN: usize = 8;
/// Hard limit for a single frame body.
pub const MAX_FRAME: usize = 60 * 1024;

/// Stable identity of a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PeerId(pub [u8; 16]);

const PEER_ID_DOMAIN: &[u8] = b"limina-peer-id-v1";

/// Derive the stable peer id from an Ed25519 public key.
pub fn peer_id_from_public_key(public_key: &[u8; 32]) -> PeerId {
    let mut hasher = Sha256::new();
    hasher.update(PEER_ID_DOMAIN);
    hasher.update(public_key);
    let digest = hasher.finalize();
    let mut id = [0u8; 16];
    id.copy_from_slice(&digest[..16]);
    PeerId(id)
}

/// Which side of the link this process is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    Controlling,
    Controlled,
}

/// Screen side on which the pointer left a machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

impl Side {
    pub const fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "left" | "Left" => Some(Self::Left),
            "right" | "Right" => Some(Self::Right),
            "top" | "Top" => Some(Self::Top),
            "bottom" | "Bottom" => Some(Self::Bottom),
            _ => None,
        }
    }
}

/// Virtual-desktop bounds in logical pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bounds {
    pub min_x: i32,
    pub min_y: i32,
    pub max_x: i32,
    pub max_y: i32,
}

/// Capability bits. New bits are append-only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities(pub u32);

impl Capabilities {
    pub const EDGE_SWITCH: Self = Self(1 << 0);
    pub const REMOTE_UNLOCK: Self = Self(1 << 1);
    pub const CLIPBOARD: Self = Self(1 << 2);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// Input class advertised in the handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceClass {
    Keyboard,
    RelativePointer,
    Tablet,
    Touchpad,
}

/// First message after the transport is established.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: u16,
    pub role: Role,
    pub peer_id: PeerId,
    pub nonce: [u8; 16],
    pub bounds: Bounds,
    pub scale_milli: u16,
    pub capabilities: Capabilities,
    pub device_class: DeviceClass,
}

/// Handshake response; both sides must agree before any input flows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloAck {
    pub protocol_version: u16,
    pub peer_id: PeerId,
    pub common_caps: Capabilities,
    pub epoch: u32,
}

/// A local edge crossing, sent to the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeCrossed {
    pub peer: PeerId,
    pub side: Side,
    /// Pointer position along the edge, normalized to 0..=1000.
    pub along: u16,
    pub epoch: u32,
    pub seq: u32,
}

/// Request to hand input ownership to the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeFocus {
    pub peer: PeerId,
    pub side: Side,
    pub along: u16,
    pub epoch: u32,
    pub seq: u32,
}

/// Peer accepted the handoff and applied the entry warp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusGranted {
    pub peer: PeerId,
    pub epoch: u32,
    pub applied_seq: u32,
}

/// Peer released ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusReleased {
    pub peer: PeerId,
    pub epoch: u32,
}

/// Pressed keys/buttons at a handoff boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputState {
    pub modifiers: u32,
    pub buttons: u8,
    pub keys: Vec<u16>,
}

/// One raw evdev event forwarded while the receiver holds focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputEvent {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

/// A batch of raw input events sharing one sequence number. A batch ends with
/// `EV_SYN/SYN_REPORT`; the receiver applies it atomically and acknowledges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputBatch {
    pub epoch: u32,
    pub seq: u32,
    pub events: Vec<InputEvent>,
}

/// Release every held key/button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyUpAll {
    pub peer: PeerId,
    pub epoch: u32,
}

/// Receiver acknowledges the highest applied input sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputApplied {
    pub epoch: u32,
    pub seq: u32,
}

/// Liveness message. Both directions send these regardless of traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heartbeat {
    pub epoch: u32,
    pub seq: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputAnnounce {
    pub id: u16,
    #[serde(default)]
    pub x: i32,
    #[serde(default)]
    pub y: i32,
    pub width: u16,
    pub height: u16,
    pub scale_milli: u16,
    pub seat: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutEdge {
    pub from_output: u16,
    pub side: Side,
    pub to_peer: PeerId,
    pub to_output: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutAnnounce {
    pub revision: u64,
    pub outputs: Vec<OutputAnnounce>,
    pub edges: Vec<LayoutEdge>,
}

/// One machine in the network-wide physical arrangement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyNode {
    pub peer: PeerId,
    pub name: String,
    /// Desktop origin in the shared logical-pixel canvas.
    #[serde(default)]
    pub x: i32,
    #[serde(default)]
    pub y: i32,
}

/// A directed side assignment. A valid graph always carries the reciprocal
/// edge: if `A.right = B`, then `B.left = A`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyEdge {
    pub from: PeerId,
    pub side: Side,
    pub to: PeerId,
}

/// Full authoritative topology. Revisions are Lamport counters; ties are
/// broken by the author peer id so concurrent edits converge deterministically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyAnnounce {
    pub revision: u64,
    pub author: PeerId,
    pub nodes: Vec<TopologyNode>,
    pub edges: Vec<TopologyEdge>,
    /// Optional routing mode: align edge positions by the canvas coordinates
    /// instead of proportional 0..1000 mapping.
    #[serde(default)]
    pub aligned: bool,
}

/// Application-level messages. Append-only; do not reorder variants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Message {
    Hello(Hello),
    Layout(LayoutAnnounce),
    HelloAck(HelloAck),
    EdgeCrossed(EdgeCrossed),
    TakeFocus(TakeFocus),
    FocusGranted(FocusGranted),
    FocusReleased(FocusReleased),
    InputState(InputState),
    KeyUpAll(KeyUpAll),
    InputApplied(InputApplied),
    Heartbeat(Heartbeat),
    Input(InputBatch),
}

#[derive(Debug)]
pub enum FrameError {
    Incomplete,
    BadMagic,
    VersionMismatch { expected: u16, got: u16 },
    TooLarge,
    Decode(postcard::Error),
    TrailingBytes,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Incomplete => write!(f, "incomplete frame"),
            Self::BadMagic => write!(f, "bad frame magic"),
            Self::VersionMismatch { expected, got } => {
                write!(
                    f,
                    "protocol version mismatch: expected {expected}, got {got}"
                )
            }
            Self::TooLarge => write!(f, "frame body too large"),
            Self::Decode(err) => write!(f, "frame decode error: {err}"),
            Self::TrailingBytes => write!(f, "trailing bytes after message"),
        }
    }
}

impl std::error::Error for FrameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Decode(err) => Some(err),
            _ => None,
        }
    }
}

/// Encode one message with the fixed header.
pub fn encode_frame(message: &Message) -> Result<Vec<u8>, FrameError> {
    let body = postcard::to_allocvec(message).map_err(FrameError::Decode)?;
    if body.len() > MAX_FRAME {
        return Err(FrameError::TooLarge);
    }
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Decode exactly one frame from `buf`; returns the message and bytes consumed.
pub fn decode_frame(buf: &[u8]) -> Result<(Message, usize), FrameError> {
    if buf.len() < HEADER_LEN {
        return Err(FrameError::Incomplete);
    }
    if buf[0..2] != MAGIC {
        return Err(FrameError::BadMagic);
    }
    let version = u16::from_be_bytes([buf[2], buf[3]]);
    if version != PROTOCOL_VERSION {
        return Err(FrameError::VersionMismatch {
            expected: PROTOCOL_VERSION,
            got: version,
        });
    }
    let body_len = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    if body_len > MAX_FRAME {
        return Err(FrameError::TooLarge);
    }
    let end = HEADER_LEN + body_len;
    if buf.len() < end {
        return Err(FrameError::Incomplete);
    }
    let (message, rest) =
        postcard::take_from_bytes::<Message>(&buf[HEADER_LEN..end]).map_err(FrameError::Decode)?;
    if !rest.is_empty() {
        return Err(FrameError::TrailingBytes);
    }
    Ok((message, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello() -> Hello {
        Hello {
            protocol_version: PROTOCOL_VERSION,
            role: Role::Controlling,
            peer_id: PeerId([7; 16]),
            nonce: [3; 16],
            bounds: Bounds {
                min_x: 0,
                min_y: 0,
                max_x: 1066,
                max_y: 1706,
            },
            scale_milli: 1500,
            capabilities: Capabilities::EDGE_SWITCH,
            device_class: DeviceClass::RelativePointer,
        }
    }

    fn round_trip(message: &Message) {
        let encoded = encode_frame(message).expect("encode");
        let (decoded, consumed) = decode_frame(&encoded).expect("decode");
        assert_eq!(&decoded, message);
        assert_eq!(consumed, encoded.len());
    }

    #[test]
    fn hello_round_trips() {
        round_trip(&Message::Hello(hello()));
    }

    #[test]
    fn all_variants_round_trip() {
        let peer = PeerId([1; 16]);
        round_trip(&Message::Hello(hello()));
        round_trip(&Message::HelloAck(HelloAck {
            protocol_version: PROTOCOL_VERSION,
            peer_id: PeerId([2; 16]),
            common_caps: Capabilities::EDGE_SWITCH,
            epoch: 2,
        }));
        round_trip(&Message::EdgeCrossed(EdgeCrossed {
            peer,
            side: Side::Left,
            along: 500,
            epoch: 2,
            seq: 3,
        }));
        round_trip(&Message::TakeFocus(TakeFocus {
            peer,
            side: Side::Right,
            along: 250,
            epoch: 2,
            seq: 4,
        }));
        round_trip(&Message::FocusGranted(FocusGranted {
            peer,
            epoch: 2,
            applied_seq: 4,
        }));
        round_trip(&Message::FocusReleased(FocusReleased { peer, epoch: 2 }));
        round_trip(&Message::InputState(InputState {
            modifiers: 0b101,
            buttons: 1,
            keys: vec![30, 31],
        }));
        round_trip(&Message::KeyUpAll(KeyUpAll { peer, epoch: 2 }));
        round_trip(&Message::InputApplied(InputApplied { epoch: 2, seq: 9 }));
        round_trip(&Message::Heartbeat(Heartbeat { epoch: 2, seq: 10 }));
        round_trip(&Message::Layout(LayoutAnnounce {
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
            edges: vec![LayoutEdge {
                from_output: 0,
                side: Side::Right,
                to_peer: PeerId([9; 16]),
                to_output: 0,
            }],
        }));
        round_trip(&Message::Input(InputBatch {
            epoch: 2,
            seq: 11,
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
        }));
    }

    fn hex(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    fn unhex(text: &str) -> Vec<u8> {
        assert!(text.len() % 2 == 0, "odd-length hex fixture");
        (0..text.len())
            .step_by(2)
            .map(|index| {
                u8::from_str_radix(&text[index..index + 2], 16)
                    .unwrap_or_else(|err| panic!("bad hex fixture: {err}"))
            })
            .collect()
    }

    // Full-frame golden bytes: 8-byte header plus the postcard body. These
    // pin the binary wire for the handshake, focus handoff, layout, and input
    // paths; any field, variant-order, or framing change must fail here.
    const HELLO_FRAME_GOLDEN: &str = concat!(
        "4c4d00010000002d",
        "000100",
        "0707070707070707",
        "0707070707070707",
        "0303030303030303",
        "0303030303030303",
        "0000d410d41a",
        "dc0b",
        "01",
        "01",
    );

    const TAKE_FOCUS_FRAME_GOLDEN: &str = concat!(
        "4c4d000100000016",
        "04",
        "01010101010101010101010101010101",
        "01",
        "fa01",
        "02",
        "04",
    );

    const FOCUS_GRANTED_FRAME_GOLDEN: &str = concat!(
        "4c4d000100000013",
        "05",
        "01010101010101010101010101010101",
        "02",
        "04",
    );

    const LAYOUT_FRAME_GOLDEN: &str = concat!(
        "4c4d000100000026",
        "010101",
        "000000",
        "800f",
        "b808",
        "e807",
        "05",
        "7365617430",
        "01",
        "00",
        "01",
        "09090909090909090909090909090909",
        "00",
    );

    const INPUT_FRAME_GOLDEN: &str = "4c4d00010000000a0b020b02011e02000000";

    fn assert_frame_golden(message: Message, golden: &str) {
        let encoded = encode_frame(&message).expect("encode");
        assert_eq!(hex(&encoded), golden, "encoded frame drifted");

        let bytes = unhex(golden);
        let (decoded, consumed) = decode_frame(&bytes).expect("decode golden frame");
        assert_eq!(decoded, message, "golden frame decoded to another message");
        assert_eq!(
            consumed,
            bytes.len(),
            "golden frame consumed length drifted"
        );
    }

    #[test]
    fn hello_frame_matches_golden_bytes() {
        assert_frame_golden(Message::Hello(hello()), HELLO_FRAME_GOLDEN);
    }

    #[test]
    fn focus_frames_match_golden_bytes() {
        let peer = PeerId([1; 16]);
        assert_frame_golden(
            Message::TakeFocus(TakeFocus {
                peer,
                side: Side::Right,
                along: 250,
                epoch: 2,
                seq: 4,
            }),
            TAKE_FOCUS_FRAME_GOLDEN,
        );
        assert_frame_golden(
            Message::FocusGranted(FocusGranted {
                peer,
                epoch: 2,
                applied_seq: 4,
            }),
            FOCUS_GRANTED_FRAME_GOLDEN,
        );
    }

    #[test]
    fn layout_frame_matches_golden_bytes() {
        assert_frame_golden(
            Message::Layout(LayoutAnnounce {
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
                edges: vec![LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: PeerId([9; 16]),
                    to_output: 0,
                }],
            }),
            LAYOUT_FRAME_GOLDEN,
        );
    }

    #[test]
    fn input_frame_matches_golden_bytes() {
        assert_frame_golden(
            Message::Input(InputBatch {
                epoch: 2,
                seq: 11,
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
            }),
            INPUT_FRAME_GOLDEN,
        );
    }

    #[test]
    fn high_resolution_wheel_events_round_trip_with_full_precision() {
        // REL_WHEEL_HI_RES / REL_HWHEEL_HI_RES: fractional wheel deltas must
        // survive framing exactly, including negative and sub-notch values.
        round_trip(&Message::Input(InputBatch {
            epoch: 2,
            seq: 12,
            events: vec![
                InputEvent {
                    kind: 2,
                    code: 11,
                    value: 120,
                },
                InputEvent {
                    kind: 2,
                    code: 11,
                    value: -7,
                },
                InputEvent {
                    kind: 2,
                    code: 12,
                    value: -120,
                },
                InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                },
            ],
        }));
    }

    #[test]
    fn truncated_header_is_rejected() {
        let encoded = encode_frame(&Message::Hello(hello())).expect("encode");
        assert!(matches!(
            decode_frame(&encoded[..HEADER_LEN - 1]),
            Err(FrameError::Incomplete)
        ));
    }

    #[test]
    fn truncated_body_is_rejected() {
        let encoded = encode_frame(&Message::Hello(hello())).expect("encode");
        assert!(matches!(
            decode_frame(&encoded[..encoded.len() - 1]),
            Err(FrameError::Incomplete)
        ));
    }

    #[test]
    fn bad_magic_is_rejected() {
        let mut encoded = encode_frame(&Message::Hello(hello())).expect("encode");
        encoded[0] = b'X';
        assert!(matches!(decode_frame(&encoded), Err(FrameError::BadMagic)));
    }

    #[test]
    fn version_mismatch_is_rejected() {
        let mut encoded = encode_frame(&Message::Hello(hello())).expect("encode");
        encoded[2..4].copy_from_slice(&(PROTOCOL_VERSION + 1).to_be_bytes());
        assert!(matches!(
            decode_frame(&encoded),
            Err(FrameError::VersionMismatch { .. })
        ));
    }

    #[test]
    fn oversized_body_is_rejected_before_allocation() {
        let mut header = Vec::new();
        header.extend_from_slice(&MAGIC);
        header.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
        header.extend_from_slice(&0u16.to_be_bytes());
        header.extend_from_slice(&(MAX_FRAME as u16 + 1).to_be_bytes());
        assert!(matches!(decode_frame(&header), Err(FrameError::TooLarge)));
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let encoded =
            encode_frame(&Message::Heartbeat(Heartbeat { epoch: 1, seq: 1 })).expect("encode");
        let mut body = encoded[HEADER_LEN..].to_vec();
        body.push(0xff);
        let mut framed = encoded[..HEADER_LEN].to_vec();
        framed[6..8].copy_from_slice(&(body.len() as u16).to_be_bytes());
        framed.extend_from_slice(&body);
        assert!(matches!(
            decode_frame(&framed),
            Err(FrameError::TrailingBytes) | Err(FrameError::Decode(_))
        ));
    }

    #[test]
    fn trailing_bytes_after_frame_are_returned_as_unconsumed() {
        let encoded =
            encode_frame(&Message::Heartbeat(Heartbeat { epoch: 1, seq: 1 })).expect("encode");
        let mut buf = encoded.clone();
        buf.extend_from_slice(&[0, 1, 2]);
        let (message, consumed) = decode_frame(&buf).expect("decode");
        assert_eq!(message, Message::Heartbeat(Heartbeat { epoch: 1, seq: 1 }));
        assert_eq!(consumed, encoded.len());
    }
}

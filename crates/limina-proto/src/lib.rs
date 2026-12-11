//! Versioned wire messages and framing for Limina.
//! The frame header is fixed at eight bytes so a peer can reject incompatible
//! versions before decoding the version-dependent body. Message variants are
//! append-only; never reorder or remove one.

#![forbid(unsafe_code)]

use std::fmt;

pub mod keymap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const PROTOCOL_VERSION: u16 = 1;
pub const MAGIC: [u8; 2] = *b"LM";
pub const HEADER_LEN: usize = 8;
/// Hard limit for a single frame body.
pub const MAX_FRAME: usize = 60 * 1024;

/// Stable storage sentinel for a device whose user-visible name is unknown.
pub const UNNAMED_DEVICE_NAME: &str = "Unnamed device";
/// Stable storage sentinel for a first-pairing network bubble.
pub const NEW_NETWORK_NAME: &str = "New network";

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

/// Presence of a topology member. Away retains its home slot; Unreachable is
/// a non-graceful transport loss and must not be treated as a leave.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodePresence {
    #[default]
    Active,
    Away,
    Unreachable,
}

fn presence_is_active(presence: &NodePresence) -> bool {
    *presence == NodePresence::Active
}

fn u16_is_zero(value: &u16) -> bool {
    *value == 0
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
    #[serde(default, skip_serializing_if = "presence_is_active")]
    pub presence: NodePresence,
}

/// A directed side assignment. A valid graph always carries the reciprocal
/// edge: if `A.right = B`, then `B.left = A`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyEdge {
    pub from: PeerId,
    pub side: Side,
    pub to: PeerId,
    #[serde(default, skip_serializing_if = "u16_is_zero")]
    pub from_output: u16,
    #[serde(default, skip_serializing_if = "u16_is_zero")]
    pub to_output: u16,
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

/// Clipboard payload limits. Large images/files are chunked and never use
/// the UDP pointer fast path.
pub const CLIPBOARD_MAX_BYTES: usize = 8 * 1024 * 1024;
pub const CLIPBOARD_CHUNK_BYTES: usize = 24 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardKind {
    Text,
    Image,
    Files,
}

/// A file entry advertised with a clipboard transfer. `name` is relative and
/// must never contain path separators or traversal components.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardFile {
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardOffer {
    pub transfer_id: [u8; 16],
    pub origin: PeerId,
    pub kind: ClipboardKind,
    pub mime: String,
    #[serde(default)]
    pub mimes: Vec<String>,
    pub total: u32,
    pub sha256: [u8; 32],
    #[serde(default)]
    pub files: Vec<ClipboardFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardChunk {
    pub transfer_id: [u8; 16],
    pub offset: u32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardMessage {
    Offer(ClipboardOffer),
    Chunk(ClipboardChunk),
    Complete {
        transfer_id: [u8; 16],
    },
    Cancel {
        transfer_id: [u8; 16],
        reason: String,
    },
}

/// Hash/transfer latch shared by local and remote clipboard paths to prevent
/// an applied remote selection from being copied back into the mesh.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClipboardDedupe {
    last_hash: Option<[u8; 32]>,
    last_transfer: Option<[u8; 16]>,
}

impl ClipboardDedupe {
    /// Record an offer. Returns false for a duplicate hash or transfer id.
    pub fn observe(&mut self, offer: &ClipboardOffer) -> bool {
        if self.last_hash == Some(offer.sha256) || self.last_transfer == Some(offer.transfer_id) {
            return false;
        }
        self.last_hash = Some(offer.sha256);
        self.last_transfer = Some(offer.transfer_id);
        true
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

impl ClipboardMessage {
    pub fn transfer_id(&self) -> [u8; 16] {
        match self {
            Self::Offer(offer) => offer.transfer_id,
            Self::Chunk(chunk) => chunk.transfer_id,
            Self::Complete { transfer_id } | Self::Cancel { transfer_id, .. } => *transfer_id,
        }
    }

    /// Reject payloads outside the clipboard safety envelope.
    pub fn validate(&self) -> bool {
        match self {
            Self::Offer(offer) => {
                offer.total as usize <= CLIPBOARD_MAX_BYTES
                    && !offer.mime.trim().is_empty()
                    && offer.mime.len() <= 128
                    && offer.mimes.len() <= 64
                    && offer.mimes.iter().all(|mime| mime.len() <= 128)
                    && offer.files.len() <= 64
                    && offer.files.iter().all(|file| {
                        file.size <= CLIPBOARD_MAX_BYTES as u64
                            && !file.name.is_empty()
                            && file.name.len() <= 255
                    })
            }
            Self::Chunk(chunk) => {
                !chunk.data.is_empty()
                    && chunk.data.len() <= CLIPBOARD_CHUNK_BYTES
                    && chunk.offset as usize <= CLIPBOARD_MAX_BYTES
                    && chunk.offset as usize + chunk.data.len() <= CLIPBOARD_MAX_BYTES
            }
            Self::Complete { .. } => true,
            Self::Cancel { reason, .. } => reason.len() <= 256,
        }
    }
}

/// MIME names that indicate a password manager secret. Presence is enough to
/// abandon the offer: the data must never be read into this process.
pub fn is_sensitive_clipboard_mime(mime: &str) -> bool {
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .split('=')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    base == "x-kde-passwordmanagerhint"
        || base == "x-kde-password-manager-hint"
        || base == "application/x-kde-passwordmanagerhint"
}

pub fn clipboard_offer_is_sensitive(mimes: &[String]) -> bool {
    mimes.iter().any(|mime| is_sensitive_clipboard_mime(mime))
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
    Input(InputBatch),
    Clipboard(ClipboardMessage),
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
        round_trip(&Message::Clipboard(ClipboardMessage::Offer(
            ClipboardOffer {
                transfer_id: [3; 16],
                origin: PeerId([4; 16]),
                kind: ClipboardKind::Text,
                mime: "text/plain;charset=utf-8".to_owned(),
                mimes: vec!["text/plain".to_owned()],
                total: 5,
                sha256: [5; 32],
                files: Vec::new(),
            },
        )));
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

    const INPUT_FRAME_GOLDEN: &str = "4c4d00010000000a09020b02011e02000000";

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
        let encoded = encode_frame(&Message::Hello(hello())).expect("encode");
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
        let encoded = encode_frame(&Message::Hello(hello())).expect("encode");
        let mut buf = encoded.clone();
        buf.extend_from_slice(&[0, 1, 2]);
        let (message, consumed) = decode_frame(&buf).expect("decode");
        assert_eq!(message, Message::Hello(hello()));
        assert_eq!(consumed, encoded.len());
    }

    #[test]
    fn clipboard_limits_and_sensitive_mime_are_enforced() {
        assert!(is_sensitive_clipboard_mime("X-KDE-PasswordManagerHint"));
        assert!(is_sensitive_clipboard_mime(
            "x-kde-passwordManagerHint;charset=utf-8"
        ));
        assert!(clipboard_offer_is_sensitive(&[
            "text/plain".to_owned(),
            "x-kde-passwordManagerHint".to_owned()
        ]));
        assert!(!is_sensitive_clipboard_mime("text/plain"));
        let chunk = ClipboardChunk {
            transfer_id: [1; 16],
            offset: 0,
            data: vec![0; CLIPBOARD_CHUNK_BYTES + 1],
        };
        assert!(!ClipboardMessage::Chunk(chunk).validate());
        let oversized = ClipboardOffer {
            transfer_id: [1; 16],
            origin: PeerId([2; 16]),
            kind: ClipboardKind::Files,
            mime: "text/uri-list".to_owned(),
            mimes: vec!["text/uri-list".to_owned()],
            total: (CLIPBOARD_MAX_BYTES + 1) as u32,
            sha256: [0; 32],
            files: Vec::new(),
        };
        assert!(!ClipboardMessage::Offer(oversized).validate());
    }

    #[test]
    fn clipboard_dedupe_blocks_hash_and_transfer_loops() {
        let mut dedupe = ClipboardDedupe::default();
        let offer = ClipboardOffer {
            transfer_id: [1; 16],
            origin: PeerId([2; 16]),
            kind: ClipboardKind::Text,
            mime: "text/plain".to_owned(),
            mimes: vec!["text/plain".to_owned()],
            total: 2,
            sha256: [3; 32],
            files: Vec::new(),
        };
        assert!(dedupe.observe(&offer));
        assert!(!dedupe.observe(&offer));
        let mut same_hash = offer.clone();
        same_hash.transfer_id = [9; 16];
        assert!(!dedupe.observe(&same_hash));
        let mut fresh = offer;
        fresh.transfer_id = [8; 16];
        fresh.sha256 = [7; 32];
        assert!(dedupe.observe(&fresh));
        dedupe.clear();
        assert!(dedupe.observe(&fresh));
    }
}

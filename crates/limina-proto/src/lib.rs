//! Shared wire types for the Limina protocols.
//! These payload types are serialized by the LWP v1 wire codecs (postcard,
//! definite-length CBOR, and compact JSON control lines) and the pairing
//! handshake. Keep field layouts explicit and deterministic.

#![forbid(unsafe_code)]

pub mod clipboard_policy;
pub mod hotkeys;
pub mod keymap;
pub mod monitor;
pub mod pairing_input;
#[cfg(feature = "wire")]
pub mod wire;

pub use clipboard_policy::*;
pub use hotkeys::*;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Stable storage sentinel for a device whose user-visible name is unknown.
pub const UNNAMED_DEVICE_NAME: &str = "Unnamed device";
/// Stable storage sentinel for a first-pairing network bubble.
pub const NEW_NETWORK_NAME: &str = "New network";

/// Stable identity of a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PeerId(pub [u8; 16]);

/// Why a mesh peer was rejected before or during the session handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerErrorCode {
    VersionMismatch,
    NetworkMismatch,
    CertificateMismatch,
    Unauthenticated,
    UnknownFrame,
    TlsHandshake,
    Protocol,
}

/// Structured diagnostics for the most recent failed peer session.
///
/// This is deliberately small: the peer version is whatever the peer put in
/// `Hello`, the local version is this build's package version, and the code is
/// stable for UI localisation. `peer_id` is absent when TLS failed before the
/// peer could authenticate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastPeerError {
    pub code: PeerErrorCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_version: Option<String>,
    pub local_version: String,
    pub timestamp_ms: u64,
}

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

/// One raw evdev event forwarded while the receiver holds focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputEvent {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

/// Parse an ASCII hex string into a stable [`PeerId`]. Multibyte UTF-8 and
/// any non-hex byte are rejected without indexing or panicking.
pub fn parse_peer_id_hex(text: &str) -> Option<PeerId> {
    if !text.is_ascii() || text.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    for (slot, pair) in id.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
        *slot = (hex_nibble(pair[0])? << 4) | hex_nibble(pair[1])?;
    }
    Some(PeerId(id))
}

/// Decode an ASCII hex string into bytes. Non-ASCII, odd-length, and invalid
/// hex inputs return `None` without panicking.
pub fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.is_ascii() || !text.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(text.len() / 2);
    for pair in text.as_bytes().as_chunks::<2>().0 {
        bytes.push((hex_nibble(pair[0])? << 4) | hex_nibble(pair[1])?);
    }
    Some(bytes)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Convert a physical-pixel coordinate or dimension to logical pixels using
/// the output's thousandths scale (`1000` = 100%). Rounded to nearest.
pub fn physical_to_logical(value: i32, scale_milli: u16) -> i32 {
    let scale = u64::from(if scale_milli == 0 { 1000 } else { scale_milli });
    let value = i64::from(value);
    let magnitude = value.unsigned_abs();
    let rounded = (magnitude * 1000 + scale / 2) / scale;
    let signed = i64::try_from(rounded).unwrap_or(i64::MAX);
    let signed = if value < 0 { -signed } else { signed };
    signed.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// A batch of raw input events sharing one sequence number. A batch ends with
/// `EV_SYN/SYN_REPORT`; the receiver applies it atomically and acknowledges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputBatch {
    pub epoch: u64,
    pub seq: u64,
    pub events: Vec<InputEvent>,
}

/// One output's rectangle in the unified logical-pixel canvas, relative to
/// its node's desktop. `width`/`height` are logical pixels (not physical
/// pixels); `scale_milli` records the display scale (1000 = 100%) and is
/// informational rather than something receivers apply again.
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
    /// Output ids hidden from edge projection on this node. Sorted ascending.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_outputs: Vec<u16>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alignments: Vec<SeamCalibration>,
}

/// One physical output edge participating in a seam. `side` is the outer
/// side of the output, so the two endpoints of a seam use opposite sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SeamEnd {
    pub peer: PeerId,
    pub output: u16,
    pub side: Side,
}

impl From<&SeamEnd> for SeamEnd {
    fn from(value: &SeamEnd) -> Self {
        *value
    }
}

impl SeamEnd {
    fn order_key(self) -> (u128, u16, u8) {
        (
            u128::from_be_bytes(self.peer.0),
            self.output,
            side_order(self.side),
        )
    }

    pub const fn opposite(self) -> Self {
        Self {
            peer: self.peer,
            output: self.output,
            side: self.side.opposite(),
        }
    }
}

fn side_order(side: Side) -> u8 {
    match side {
        Side::Left => 0,
        Side::Right => 1,
        Side::Top => 2,
        Side::Bottom => 3,
    }
}

/// Canonical, undirected identity of one physical seam. The two endpoints are
/// sorted by peer, output, and side so both machines derive the same key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SeamKey {
    pub first: SeamEnd,
    pub second: SeamEnd,
}

impl SeamKey {
    pub fn new(a: SeamEnd, b: SeamEnd) -> Self {
        if b.order_key() < a.order_key() {
            Self {
                first: b,
                second: a,
            }
        } else {
            Self {
                first: a,
                second: b,
            }
        }
    }

    pub const fn first(&self) -> SeamEnd {
        self.first
    }

    pub const fn second(&self) -> SeamEnd {
        self.second
    }
}

/// The output facts that make a seam calibration valid. Coordinates and sizes
/// are logical pixels; the scale is informational but changing it invalidates
/// a calibration because the compositor may also change the logical size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputFingerprint {
    pub x: i32,
    pub y: i32,
    pub width: u16,
    pub height: u16,
    pub scale_milli: u16,
}

impl OutputFingerprint {
    pub const fn from_output(output: &OutputAnnounce) -> Self {
        Self {
            x: output.x,
            y: output.y,
            width: output.width,
            height: output.height,
            scale_milli: output.scale_milli,
        }
    }

    pub const fn along_extent(self, side: Side) -> f64 {
        match side {
            Side::Left | Side::Right => self.height as f64,
            Side::Top | Side::Bottom => self.width as f64,
        }
    }
}

/// Geometry captured when a seam calibration was saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeometryFingerprint {
    pub network_id: String,
    pub first: OutputFingerprint,
    pub second: OutputFingerprint,
}

impl GeometryFingerprint {
    pub fn new(
        network_id: impl Into<String>,
        first: &OutputAnnounce,
        second: &OutputAnnounce,
    ) -> Self {
        Self {
            network_id: network_id.into(),
            first: OutputFingerprint::from_output(first),
            second: OutputFingerprint::from_output(second),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationError {
    EndpointMismatch,
    NonFinite,
    NotMonotonic,
    RangeTooSmall,
    OutOfBounds,
}

impl core::fmt::Display for CalibrationError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for CalibrationError {}

/// Two-degree-of-freedom affine calibration for one seam. `u` is measured on
/// the first endpoint's edge and `v` on the second endpoint's edge, in local
/// logical pixels from the top/left corner of that output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeamCalibration {
    pub key: SeamKey,
    pub geometry: GeometryFingerprint,
    pub u0: f64,
    pub u1: f64,
    pub v0: f64,
    pub v1: f64,
}

impl Eq for SeamCalibration {}

impl SeamCalibration {
    pub fn new(
        key: SeamKey,
        geometry: GeometryFingerprint,
        u0: f64,
        u1: f64,
        v0: f64,
        v1: f64,
    ) -> Result<Self, CalibrationError> {
        if key.first.side.opposite() != key.second.side || key.first.peer == key.second.peer {
            return Err(CalibrationError::EndpointMismatch);
        }
        for value in [u0, u1, v0, v1] {
            if !value.is_finite() {
                return Err(CalibrationError::NonFinite);
            }
        }
        if u0 < 0.0
            || v0 < 0.0
            || u1 > geometry.first.along_extent(key.first.side)
            || v1 > geometry.second.along_extent(key.second.side)
        {
            return Err(CalibrationError::OutOfBounds);
        }
        if u0 >= u1 || v0 >= v1 {
            return Err(CalibrationError::NotMonotonic);
        }
        let u_min = (geometry.first.along_extent(key.first.side) * 0.1).max(80.0);
        let v_min = (geometry.second.along_extent(key.second.side) * 0.1).max(80.0);
        if u1 - u0 < u_min || v1 - v0 < v_min {
            return Err(CalibrationError::RangeTooSmall);
        }
        Ok(Self {
            key,
            geometry,
            u0,
            u1,
            v0,
            v1,
        })
    }

    pub fn is_stale(&self, current: &GeometryFingerprint) -> bool {
        &self.geometry != current
    }

    pub const fn key(&self) -> &SeamKey {
        &self.key
    }

    pub fn range(&self, end: impl Into<SeamEnd>) -> (f64, f64) {
        let end = end.into();
        if end == self.key.first {
            (self.u0, self.u1)
        } else {
            (self.v0, self.v1)
        }
    }

    pub fn contains(&self, end: impl Into<SeamEnd>, coordinate: f64) -> bool {
        let (start, finish) = self.range(end);
        coordinate.is_finite() && coordinate >= start && coordinate <= finish
    }

    /// Map one endpoint's edge coordinate to the other endpoint, or reject a
    /// protected-zone coordinate. The two endpoints are symmetric.
    pub fn map_from(&self, end: impl Into<SeamEnd>, coordinate: f64) -> Option<f64> {
        let end = end.into();
        if !self.contains(end, coordinate) {
            return None;
        }
        if end == self.key.first {
            Some(map_linear(coordinate, self.u0, self.u1, self.v0, self.v1))
        } else if end == self.key.second {
            Some(map_linear(coordinate, self.v0, self.v1, self.u0, self.u1))
        } else {
            None
        }
    }
}

fn map_linear(value: f64, from0: f64, from1: f64, to0: f64, to1: f64) -> f64 {
    let t = (value - from0) / (from1 - from0);
    to0 + t * (to1 - to0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_error_codes_and_optional_versions_round_trip() {
        let error = LastPeerError {
            code: PeerErrorCode::VersionMismatch,
            peer_id: Some("01010101010101010101010101010101".to_owned()),
            peer_version: Some("0.5.0".to_owned()),
            local_version: "0.4.0".to_owned(),
            timestamp_ms: 7,
        };
        let value = serde_json::to_value(&error).expect("encode peer error");
        assert_eq!(value["code"], "version_mismatch");
        assert_eq!(
            serde_json::from_value::<LastPeerError>(value).expect("decode peer error"),
            error
        );
        let legacy: LastPeerError = serde_json::from_str(
            r#"{"code":"tls_handshake","local_version":"0.4.0","timestamp_ms":8}"#,
        )
        .expect("legacy peer error");
        assert_eq!(legacy.code, PeerErrorCode::TlsHandshake);
        assert!(legacy.peer_id.is_none());
        assert!(legacy.peer_version.is_none());
    }

    #[test]
    fn hex_and_peer_id_decoders_reject_multibyte_utf8_without_panicking() {
        let mixed = "中文字符abcdef0123456789中文字符";
        assert!(!mixed.is_ascii());
        assert_eq!(super::decode_hex(mixed), None);
        assert_eq!(super::parse_peer_id_hex(mixed), None);
        assert_eq!(super::decode_hex("00ff10"), Some(vec![0x00, 0xff, 0x10]));
        assert_eq!(super::decode_hex("abc"), None);
        assert_eq!(super::decode_hex("0g"), None);
        let peer =
            super::parse_peer_id_hex("0102030405060708090a0b0c0d0e0f10").expect("valid peer id");
        assert_eq!(
            peer,
            super::PeerId([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16])
        );
    }

    #[test]
    fn physical_to_logical_handles_common_scales() {
        assert_eq!(super::physical_to_logical(3840, 2000), 1920);
        assert_eq!(super::physical_to_logical(2160, 2000), 1080);
        assert_eq!(super::physical_to_logical(2560, 1250), 2048);
        assert_eq!(super::physical_to_logical(-3840, 2000), -1920);
        assert_eq!(super::physical_to_logical(1920, 0), 1920);
    }
}

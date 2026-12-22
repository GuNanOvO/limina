//! Shared wire types for the Limina protocols.
//! These types are exchanged as serde payloads: JSON on the mesh and control
//! endpoints, postcard in the pairing handshake. Cross-process fields and
//! variants are append-only; never reorder or remove one.

#![forbid(unsafe_code)]

pub mod keymap;
pub mod monitor;
#[cfg(feature = "wire")]
pub mod wire;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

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
    pub epoch: u32,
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

/// Clipboard payload limits. Large images/files are chunked and never use
/// the Lane 0 pointer fast path.
pub const CLIPBOARD_MAX_BYTES: usize = 8 * 1024 * 1024;
/// 4 KiB chunks keep each clipboard TCP write small enough that a large
/// concurrent paste cannot monopolise the kernel send buffer ahead of keys.
pub const CLIPBOARD_CHUNK_BYTES: usize = 4 * 1024;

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
    #[serde(with = "base64_bytes")]
    pub data: Vec<u8>,
}

/// Compact base64 representation for binary clipboard chunks. A JSON integer
/// array costs roughly four bytes per payload byte; base64 costs ~1.33x.
mod base64_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub(super) fn encode(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let first = u32::from(chunk[0]);
            let second = chunk.get(1).copied().map(u32::from).unwrap_or(0);
            let third = chunk.get(2).copied().map(u32::from).unwrap_or(0);
            let packed = (first << 16) | (second << 8) | third;
            out.push(ALPHABET[((packed >> 18) & 63) as usize] as char);
            out.push(ALPHABET[((packed >> 12) & 63) as usize] as char);
            if chunk.len() > 1 {
                out.push(ALPHABET[((packed >> 6) & 63) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(ALPHABET[(packed & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    pub(super) fn decode(text: &str) -> Option<Vec<u8>> {
        if !text.is_ascii() || !text.len().is_multiple_of(4) {
            return None;
        }
        let bytes = text.as_bytes();
        let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
        let (chunks, _) = bytes.as_chunks::<4>();
        let mut chunks = chunks.iter().peekable();
        while let Some(chunk) = chunks.next().copied() {
            let last = chunks.peek().is_none();
            let a = value(chunk[0])?;
            let b = value(chunk[1])?;
            let pad_c = chunk[2] == b'=';
            let pad_d = chunk[3] == b'=';
            if pad_c && !pad_d {
                return None;
            }
            if (pad_c || pad_d) && !last {
                return None;
            }
            let c = if pad_c { 0 } else { value(chunk[2])? };
            let d = if pad_d { 0 } else { value(chunk[3])? };
            if pad_c && b & 0x0f != 0 {
                return None;
            }
            if pad_d && !pad_c && c & 0x03 != 0 {
                return None;
            }
            out.push((a << 2) | (b >> 4));
            if !pad_c {
                out.push((b << 4) | (c >> 2));
            }
            if !pad_d {
                out.push((c << 6) | d);
            }
        }
        Some(out)
    }

    pub(super) fn serialize<S: Serializer>(data: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&encode(data))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        decode(&text).ok_or_else(|| serde::de::Error::custom("invalid base64 clipboard chunk"))
    }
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

/// Short window in which a local capture echoing a just-transferred payload
/// is suppressed. A deliberate later recopy of the same payload syncs again.
pub const CLIPBOARD_ECHO_TTL: Duration = Duration::from_secs(2);

const CLIPBOARD_RECENT_TRANSFERS: usize = 64;
const CLIPBOARD_RECENT_HASHES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EchoWindow {
    hash: [u8; 32],
    transfer_id: Option<[u8; 16]>,
    expires_at: Instant,
}

/// Hash/transfer latch shared by local and remote clipboard paths to prevent
/// an applied remote selection from being copied back into the mesh.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClipboardDedupe {
    echo: VecDeque<EchoWindow>,
    recent_transfers: VecDeque<[u8; 16]>,
}

impl ClipboardDedupe {
    fn prune_echoes(&mut self, now: Instant) {
        self.echo.retain(|echo| now <= echo.expires_at);
    }

    fn record_echo(&mut self, hash: [u8; 32], transfer_id: Option<[u8; 16]>, now: Instant) {
        if let Some(index) = self.echo.iter().position(|echo| echo.hash == hash) {
            self.echo.remove(index);
        }
        while self.echo.len() >= CLIPBOARD_RECENT_HASHES {
            self.echo.pop_front();
        }
        self.echo.push_back(EchoWindow {
            hash,
            transfer_id,
            expires_at: now + CLIPBOARD_ECHO_TTL,
        });
    }

    /// Record an offer at `now`. Returns false for a duplicate transfer id in
    /// the bounded recent window or for a payload hash still inside the short
    /// echo-suppression window.
    pub fn observe_at(&mut self, offer: &ClipboardOffer, now: Instant) -> bool {
        if self.recent_transfers.contains(&offer.transfer_id) {
            return false;
        }
        self.prune_echoes(now);
        if self.echo.iter().any(|echo| echo.hash == offer.sha256) {
            return false;
        }
        if self.recent_transfers.len() >= CLIPBOARD_RECENT_TRANSFERS {
            self.recent_transfers.pop_front();
        }
        self.recent_transfers.push_back(offer.transfer_id);
        self.record_echo(offer.sha256, Some(offer.transfer_id), now);
        true
    }

    /// Record an offer using the current instant.
    pub fn observe(&mut self, offer: &ClipboardOffer) -> bool {
        self.observe_at(offer, Instant::now())
    }

    /// Start (or refresh) the echo suppression window for an applied payload.
    pub fn note_echo_at(&mut self, hash: [u8; 32], now: Instant) {
        self.prune_echoes(now);
        self.record_echo(hash, None, now);
    }

    /// Record an applied payload echo attributable to a specific transfer.
    pub fn note_echo_for_transfer(&mut self, transfer_id: [u8; 16], hash: [u8; 32], now: Instant) {
        self.prune_echoes(now);
        self.record_echo(hash, Some(transfer_id), now);
    }

    /// Drop only the echo entry created by `transfer_id`. A concurrent
    /// transfer with the same payload hash keeps its own echo protection.
    pub fn forget_echo_for_transfer(&mut self, transfer_id: [u8; 16], hash: [u8; 32]) {
        self.echo
            .retain(|echo| !(echo.hash == hash && echo.transfer_id == Some(transfer_id)));
    }

    /// Legacy hash-wide removal kept for callers without transfer context.
    pub fn forget_echo(&mut self, hash: [u8; 32]) {
        self.echo.retain(|echo| echo.hash != hash);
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
    mime.split(';').any(|part| {
        let base = part
            .split('=')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        base == "x-kde-passwordmanagerhint"
            || base == "x-kde-password-manager-hint"
            || base == "application/x-kde-passwordmanagerhint"
    })
}

pub fn clipboard_offer_is_sensitive(mimes: &[String]) -> bool {
    mimes.iter().any(|mime| is_sensitive_clipboard_mime(mime))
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
    fn clipboard_limits_and_sensitive_mime_are_enforced() {
        assert!(is_sensitive_clipboard_mime("X-KDE-PasswordManagerHint"));
        assert!(is_sensitive_clipboard_mime(
            "x-kde-passwordManagerHint;charset=utf-8"
        ));
        assert!(is_sensitive_clipboard_mime(
            "text/plain;x-kde-passwordManagerHint"
        ));
        assert!(is_sensitive_clipboard_mime(
            "text/plain; charset=utf-8; x-kde-password-manager-hint=1"
        ));
        assert!(!is_sensitive_clipboard_mime("text/plain;charset=utf-8"));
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

    #[test]
    fn external_clipboard_manager_echoes_do_not_loop() {
        let now = Instant::now();
        let mut dedupe = ClipboardDedupe::default();
        let offer = |id: [u8; 16], kind, mime: &str, hash: [u8; 32]| ClipboardOffer {
            transfer_id: id,
            origin: PeerId([2; 16]),
            kind,
            mime: mime.to_owned(),
            mimes: vec![mime.to_owned()],
            total: 4,
            sha256: hash,
            files: Vec::new(),
        };
        let text = offer([1; 16], ClipboardKind::Text, "text/plain", [3; 32]);
        assert!(dedupe.observe_at(&text, now));
        // Klipper, cliphist, CopyQ, and Win+V all re-announce the same
        // payload under a fresh transfer id after applying it locally.
        for (index, manager) in ["Klipper", "cliphist", "CopyQ", "Win+V"].iter().enumerate() {
            let mut echo = text.clone();
            echo.transfer_id = [10 + index as u8; 16];
            assert!(
                !dedupe.observe_at(&echo, now + Duration::from_millis(20)),
                "{manager} echo must be suppressed"
            );
        }
        // Alternating text/image copies with genuinely new hashes remain
        // accepted, while each immediate echo is still rejected.
        for index in 0..20u8 {
            let (kind, mime, hash) = if index % 2 == 0 {
                (ClipboardKind::Text, "text/plain", [0x40 + index; 32])
            } else {
                (ClipboardKind::Image, "image/png", [0x80 + index; 32])
            };
            let fresh = offer([index + 0x20; 16], kind, mime, hash);
            assert!(dedupe.observe_at(&fresh, now + Duration::from_millis(100 + u64::from(index))));
            let mut echo = fresh;
            echo.transfer_id = [index + 101; 16];
            assert!(
                !dedupe.observe_at(&echo, now + Duration::from_millis(101 + u64::from(index))),
                "alternating echo must not loop"
            );
        }
    }

    #[test]
    fn clipboard_dedupe_suppresses_interleaved_delayed_echoes() {
        let now = Instant::now();
        let mut dedupe = ClipboardDedupe::default();
        let offer = |id: [u8; 16], kind, mime: &str, hash: [u8; 32]| ClipboardOffer {
            transfer_id: id,
            origin: PeerId([2; 16]),
            kind,
            mime: mime.to_owned(),
            mimes: vec![mime.to_owned()],
            total: 4,
            sha256: hash,
            files: Vec::new(),
        };
        let text = [3; 32];
        let image = [4; 32];
        assert!(dedupe.observe_at(
            &offer([1; 16], ClipboardKind::Text, "text/plain", text),
            now
        ));
        assert!(dedupe.observe_at(
            &offer([2; 16], ClipboardKind::Image, "image/png", image),
            now + Duration::from_millis(10)
        ));
        // A clipboard manager may re-announce the earlier text after the
        // image copy was applied. It must still be suppressed.
        assert!(
            !dedupe.observe_at(
                &offer([3; 16], ClipboardKind::Text, "image/png", text),
                now + Duration::from_millis(20)
            ),
            "delayed echo of earlier text must be suppressed"
        );
        assert!(
            !dedupe.observe_at(
                &offer([4; 16], ClipboardKind::Image, "image/png", image),
                now + Duration::from_millis(30)
            ),
            "delayed echo of earlier image must be suppressed"
        );
        assert!(
            dedupe.observe_at(
                &offer([5; 16], ClipboardKind::Text, "text/plain", [5; 32]),
                now + Duration::from_millis(40)
            ),
            "a genuinely new payload is still accepted"
        );
    }

    #[test]
    fn clipboard_dedupe_note_echo_suppresses_interleaved_delayed_echo() {
        let now = Instant::now();
        let mut dedupe = ClipboardDedupe::default();
        let text = [3; 32];
        let image = [4; 32];
        let offer = |id: [u8; 16], mime: &str, hash: [u8; 32]| ClipboardOffer {
            transfer_id: id,
            origin: PeerId([2; 16]),
            kind: ClipboardKind::Text,
            mime: mime.to_owned(),
            mimes: vec![mime.to_owned()],
            total: 4,
            sha256: hash,
            files: Vec::new(),
        };
        dedupe.note_echo_at(text, now);
        assert!(dedupe.observe_at(
            &offer([2; 16], "image/png", image),
            now + Duration::from_millis(10)
        ));
        assert!(
            !dedupe.observe_at(
                &offer([3; 16], "text/plain", text),
                now + Duration::from_millis(20)
            ),
            "applied payload echo must survive an intervening distinct copy"
        );
    }

    #[test]
    fn clipboard_dedupe_recent_hash_window_is_bounded() {
        let now = Instant::now();
        let mut dedupe = ClipboardDedupe::default();
        let offer = |id: [u8; 16], hash: [u8; 32]| ClipboardOffer {
            transfer_id: id,
            origin: PeerId([2; 16]),
            kind: ClipboardKind::Text,
            mime: "text/plain".to_owned(),
            mimes: vec!["text/plain".to_owned()],
            total: 2,
            sha256: hash,
            files: Vec::new(),
        };
        let oldest = [1; 32];
        assert!(dedupe.observe_at(&offer([1; 16], oldest), now));
        assert!(dedupe.observe_at(&offer([2; 16], [2; 32]), now + Duration::from_millis(1)));
        // More than one recent hash must stay suppressed at once.
        assert!(
            !dedupe.observe_at(&offer([3; 16], oldest), now + Duration::from_millis(2)),
            "a second recent hash must not displace the first"
        );
        // Fill past the bounded capacity while inside the TTL window.
        for index in 0..17u8 {
            assert!(dedupe.observe_at(
                &offer([10 + index; 16], [10 + index; 32]),
                now + Duration::from_millis(3 + u64::from(index))
            ));
        }
        assert!(
            dedupe.observe_at(&offer([0xee; 16], oldest), now + Duration::from_millis(30)),
            "oldest hash is evicted once the recent-hash cap is exceeded"
        );
    }

    #[test]
    fn clipboard_dedupe_echo_window_expires_and_transfer_ids_stay_bounded() {
        let now = Instant::now();
        let mut dedupe = ClipboardDedupe::default();
        let mut offer = ClipboardOffer {
            transfer_id: [1; 16],
            origin: PeerId([2; 16]),
            kind: ClipboardKind::Text,
            mime: "text/plain".to_owned(),
            mimes: vec!["text/plain".to_owned()],
            total: 2,
            sha256: [3; 32],
            files: Vec::new(),
        };
        assert!(dedupe.observe_at(&offer, now));
        let mut same_payload = offer.clone();
        same_payload.transfer_id = [2; 16];
        assert!(
            !dedupe.observe_at(
                &same_payload,
                now + CLIPBOARD_ECHO_TTL - Duration::from_millis(1)
            ),
            "same payload inside the echo window is suppressed"
        );
        let after_window = now + CLIPBOARD_ECHO_TTL + Duration::from_millis(1);
        assert!(
            dedupe.observe_at(&same_payload, after_window),
            "same payload after the echo window is accepted"
        );
        assert!(
            !dedupe.observe_at(&same_payload, after_window),
            "duplicate transfer id stays rejected"
        );

        let mut dedupe = ClipboardDedupe::default();
        let base = Instant::now();
        for index in 0..=super::CLIPBOARD_RECENT_TRANSFERS {
            offer.transfer_id = [0; 16];
            offer.transfer_id[..4].copy_from_slice(&(index as u32).to_le_bytes());
            offer.sha256 = [index as u8; 32];
            assert!(dedupe.observe_at(&offer, base + Duration::from_millis(index as u64)));
        }
        offer.transfer_id = [0; 16];
        offer.sha256 = [0xee; 32];
        assert!(
            dedupe.observe_at(&offer, base + Duration::from_secs(3)),
            "transfer ids older than the bounded ring are accepted again"
        );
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
    fn clipboard_chunk_serializes_compact_base64_and_round_trips() {
        let data: Vec<u8> = (0..1024).map(|index| (index * 37 % 251) as u8).collect();
        let chunk = ClipboardChunk {
            transfer_id: [7; 16],
            offset: 1024,
            data: data.clone(),
        };
        let value = serde_json::to_value(&chunk).expect("encode chunk");
        let encoded = value["data"].as_str().expect("data is a base64 string");
        assert!(encoded.len() < data.len() * 2, "base64 must stay under 2x");
        // Compare against the old JSON integer array footprint (~4x).
        let legacy = serde_json::to_string(&data).expect("legacy array");
        assert!(serde_json::to_string(&value).expect("json").len() * 2 < legacy.len());
        let decoded: ClipboardChunk = serde_json::from_value(value).expect("decode chunk");
        assert_eq!(decoded, chunk);
        for invalid in ["A===", "!!!!", "AA=A", "AAAA=", "中文字符"] {
            let bad = serde_json::json!({
                "transfer_id": [7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7],
                "offset": 0,
                "data": invalid,
            });
            assert!(
                serde_json::from_value::<ClipboardChunk>(bad).is_err(),
                "invalid base64 {invalid:?} accepted"
            );
        }
        assert_eq!(super::base64_bytes::encode(b""), "");
        assert_eq!(super::base64_bytes::decode(""), Some(Vec::new()));
        assert_eq!(super::base64_bytes::encode(b"f"), "Zg==");
        assert_eq!(super::base64_bytes::decode("Zg=="), Some(b"f".to_vec()));
        assert_eq!(super::base64_bytes::encode(b"fo"), "Zm8=");
        assert_eq!(super::base64_bytes::encode(b"foo"), "Zm9v");
    }

    #[test]
    fn clipboard_dedupe_forget_echo_allows_retry_with_fresh_transfer_id() {
        let now = Instant::now();
        let mut dedupe = ClipboardDedupe::default();
        let mut offer = ClipboardOffer {
            transfer_id: [1; 16],
            origin: PeerId([2; 16]),
            kind: ClipboardKind::Text,
            mime: "text/plain".to_owned(),
            mimes: vec!["text/plain".to_owned()],
            total: 2,
            sha256: [9; 32],
            files: Vec::new(),
        };
        assert!(dedupe.observe_at(&offer, now));
        offer.transfer_id = [2; 16];
        assert!(
            !dedupe.observe_at(&offer, now + Duration::from_millis(10)),
            "same hash echo is suppressed"
        );
        dedupe.forget_echo([9; 32]);
        offer.transfer_id = [3; 16];
        assert!(
            dedupe.observe_at(&offer, now + Duration::from_millis(20)),
            "forgiven echo allows a fresh transfer id"
        );
    }

    #[test]
    fn cancel_of_one_transfer_keeps_another_completion_echo() {
        let now = Instant::now();
        let mut dedupe = ClipboardDedupe::default();
        let mut offer = ClipboardOffer {
            transfer_id: [0x11; 16],
            origin: PeerId([2; 16]),
            kind: ClipboardKind::Image,
            mime: "image/png".to_owned(),
            mimes: vec!["image/png".to_owned()],
            total: 2,
            sha256: [7; 32],
            files: Vec::new(),
        };
        assert!(dedupe.observe_at(&offer, now));
        // Allow a second concurrent transfer of the same payload after the
        // offer echo expires while the first transfer is still active.
        let later = now + CLIPBOARD_ECHO_TTL + Duration::from_millis(1);
        offer.transfer_id = [0x22; 16];
        assert!(dedupe.observe_at(&offer, later));
        // Transfer A completes and establishes a fresh echo window.
        dedupe.note_echo_for_transfer([0x11; 16], [7; 32], later + Duration::from_millis(5));
        // Transfer B is cancelled; it must not erase A's completion echo.
        dedupe.forget_echo_for_transfer([0x22; 16], [7; 32]);
        offer.transfer_id = [0x33; 16];
        assert!(
            !dedupe.observe_at(&offer, later + Duration::from_millis(10)),
            "cancelling B must not erase A's echo protection"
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

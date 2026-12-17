//! Shared wire types for the Limina protocols.
//! These types are exchanged as serde payloads: JSON on the mesh and control
//! endpoints, postcard in the pairing handshake. Cross-process fields and
//! variants are append-only; never reorder or remove one.

#![forbid(unsafe_code)]

pub mod keymap;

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

/// Short window in which a local capture echoing a just-transferred payload
/// is suppressed. A deliberate later recopy of the same payload syncs again.
pub const CLIPBOARD_ECHO_TTL: Duration = Duration::from_secs(2);

const CLIPBOARD_RECENT_TRANSFERS: usize = 64;
const CLIPBOARD_RECENT_HASHES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EchoWindow {
    hash: [u8; 32],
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

    fn record_echo(&mut self, hash: [u8; 32], now: Instant) {
        if let Some(index) = self.echo.iter().position(|echo| echo.hash == hash) {
            self.echo.remove(index);
        }
        while self.echo.len() >= CLIPBOARD_RECENT_HASHES {
            self.echo.pop_front();
        }
        self.echo.push_back(EchoWindow {
            hash,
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
        self.record_echo(offer.sha256, now);
        true
    }

    /// Record an offer using the current instant.
    pub fn observe(&mut self, offer: &ClipboardOffer) -> bool {
        self.observe_at(offer, Instant::now())
    }

    /// Start (or refresh) the echo suppression window for an applied payload.
    pub fn note_echo_at(&mut self, hash: [u8; 32], now: Instant) {
        self.prune_echoes(now);
        self.record_echo(hash, now);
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
}

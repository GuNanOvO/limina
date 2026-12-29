//! Shared clipboard policy, announcements, and sensitive-format filtering.
//! These types are available without the `wire` feature so config, IPC, and
//! platform workers share one definition without pulling transport codecs
//! into the helper trust boundary.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use serde::{Deserialize, Serialize};

use crate::PeerId;

/// Maximum inline text, HTML, or image payload accepted by the wire.
pub const CLIPBOARD_CONTENT_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Maximum inline text or HTML payload (without images) accepted by the wire.
pub const CLIPBOARD_TEXT_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Maximum bytes fetched for a cross-in prewarm request.
pub const CLIPBOARD_PREFETCH_MAX_BYTES: usize = 65_536;
/// Maximum raw image decode input (BMP/DIB before PNG encoding).
pub const CLIPBOARD_IMAGE_DECODE_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Maximum decoded image dimensions and pixels.
pub const CLIPBOARD_IMAGE_MAX_EDGE: u32 = 8192;
pub const CLIPBOARD_IMAGE_MAX_PIXELS: u64 = 16 * 1024 * 1024;
/// Bounds for the user-configured automatic file threshold.
pub const CLIPBOARD_AUTO_FILE_MIB_DEFAULT: u32 = 128;
pub const CLIPBOARD_AUTO_FILE_MIB_MAX: u32 = 512;
/// Bounds for the user-configured single-transfer file limit.
pub const CLIPBOARD_MAX_FILE_MIB_MIN: u32 = 16;
pub const CLIPBOARD_MAX_FILE_MIB_DEFAULT: u32 = 2048;
pub const CLIPBOARD_MAX_FILE_MIB_LIMIT: u32 = 16_384;
/// Upper bound for advertised MIME formats in one announcement.
pub const CLIPBOARD_MAX_FORMATS: usize = 64;
/// Maximum MIME name length before parameters.
pub const CLIPBOARD_MAX_FORMAT_LEN: usize = 128;
/// Maximum number of entries in a file offer summary.
pub const CLIPBOARD_MAX_FILE_ENTRIES: u32 = 10_000;
/// Maximum number of top-level names advertised for the offer preview.
pub const FILE_OFFER_PREVIEW_NAMES_MAX: usize = 4;
/// Maximum UTF-8 byte length of one advertised preview name.
pub const FILE_OFFER_PREVIEW_NAME_MAX_BYTES: usize = 120;
/// Maximum age of a file announcement eligible for automatic fetch.
pub const CLIPBOARD_FILE_FRESHNESS_MS: u64 = 5 * 60 * 1000;
/// Wire payload bounds for direct file offers and decisions.
pub const MAX_DIRECT_FILE_OFFER_PAYLOAD_BYTES: u32 = 16 * 1024;
pub const MAX_DIRECT_FILE_DECISION_PAYLOAD_BYTES: u32 = 1024;
/// Maximum UTF-8 byte length of a direct-file decision reason.
pub const MAX_DIRECT_FILE_DECISION_REASON_BYTES: usize = 512;

/// Clipboard sharing mode. Default is fully enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardMode {
    #[default]
    All,
    TextAndImage,
    Off,
}

impl ClipboardMode {
    pub const fn is_off(self) -> bool {
        matches!(self, Self::Off)
    }

    pub const fn allows_files(self) -> bool {
        matches!(self, Self::All)
    }
}

/// Announcement kind flags.
pub const CLIPBOARD_HAS_TEXT: u8 = 1 << 0;
pub const CLIPBOARD_HAS_HTML: u8 = 1 << 1;
pub const CLIPBOARD_HAS_IMAGE: u8 = 1 << 2;
pub const CLIPBOARD_HAS_FILES: u8 = 1 << 3;
pub const CLIPBOARD_KIND_MASK: u8 =
    CLIPBOARD_HAS_TEXT | CLIPBOARD_HAS_HTML | CLIPBOARD_HAS_IMAGE | CLIPBOARD_HAS_FILES;

/// Why an offer was revoked by its origin or gate owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardRevokeReason {
    Disabled,
    GateClosed,
    Disconnected,
    PolicyChanged,
}

/// Bounded metadata summary for a file or folder offer.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FileOfferSummary {
    pub entries: u32,
    pub total_bytes: u64,
    #[serde(default)]
    pub skipped_symlinks: u32,
    /// Bounded top-level display names so the recipient can identify the offer
    /// before accepting it. Empty when supplied by an older peer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preview_names: Vec<String>,
}

/// Unicode bidirectional formatting controls (the full `Bidi_Control`
/// property). Untrusted display names and paths must reject these so a peer
/// cannot visually reorder or spoof a name.
pub const fn is_bidi_control(character: char) -> bool {
    matches!(
        character,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// True when `character` is a control character or a bidirectional control.
pub fn is_control_or_bidi(character: char) -> bool {
    character.is_control() || is_bidi_control(character)
}

/// True when `text` contains any control or bidirectional control character.
pub fn contains_control_or_bidi(text: &str) -> bool {
    text.chars().any(is_control_or_bidi)
}

fn valid_preview_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= FILE_OFFER_PREVIEW_NAME_MAX_BYTES
        && !contains_control_or_bidi(name)
}

/// Bound and trim display names for inclusion in a file offer announcement.
pub fn sanitize_file_preview_names<I>(names: I) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    names
        .into_iter()
        .filter_map(|name| {
            let trimmed = name.trim();
            if trimmed.is_empty() || contains_control_or_bidi(trimmed) {
                return None;
            }
            let mut bounded = String::new();
            for ch in trimmed.chars() {
                if bounded.len() + ch.len_utf8() > FILE_OFFER_PREVIEW_NAME_MAX_BYTES {
                    break;
                }
                bounded.push(ch);
            }
            (!bounded.is_empty()).then_some(bounded)
        })
        .take(FILE_OFFER_PREVIEW_NAMES_MAX)
        .collect()
}

impl FileOfferSummary {
    pub fn validate(&self) -> bool {
        self.entries > 0
            && self.entries <= CLIPBOARD_MAX_FILE_ENTRIES
            && self.skipped_symlinks <= CLIPBOARD_MAX_FILE_ENTRIES
            && self.total_bytes <= u64::from(CLIPBOARD_MAX_FILE_MIB_LIMIT) * 1024 * 1024
            && self.preview_names.len() <= FILE_OFFER_PREVIEW_NAMES_MAX
            && self.preview_names.len() <= self.entries as usize
            && self
                .preview_names
                .iter()
                .all(|name| valid_preview_name(name))
    }
}

/// Explicit direct-send offer for a file or folder tree. This is independent
/// of clipboard state and is delivered unicast over Lane 2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectFileOffer {
    pub offer_id: [u8; 16],
    pub origin: PeerId,
    pub file_summary: FileOfferSummary,
}

impl DirectFileOffer {
    pub fn validate(&self) -> bool {
        self.offer_id != [0u8; 16] && self.origin.0 != [0u8; 16] && self.file_summary.validate()
    }

    /// Validate this offer and require its claimed origin to match the
    /// authenticated peer that delivered it.
    pub fn validate_from(&self, authenticated_peer: PeerId) -> bool {
        self.validate() && self.origin == authenticated_peer
    }
}

/// Receiver decision for one direct-send offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectFileDecision {
    pub offer_id: [u8; 16],
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl DirectFileDecision {
    pub fn validate(&self) -> bool {
        self.offer_id != [0u8; 16]
            && self.reason.as_ref().is_none_or(|reason| {
                reason.len() <= MAX_DIRECT_FILE_DECISION_REASON_BYTES
                    && !reason.chars().any(char::is_control)
            })
    }

    /// Validate this decision and require the authenticated sender to be the
    /// expected peer for the outstanding offer.
    pub fn validate_for_sender(&self, expected_peer: PeerId, sender: PeerId) -> bool {
        self.validate() && sender == expected_peer
    }
}

/// Clipboard metadata broadcast on Lane 2. The payload never contains
/// clipboard bytes; recipients fetch bytes only through Lane 3/4.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardAnnounce {
    pub offer_id: [u8; 16],
    pub origin: PeerId,
    pub seq: u64,
    pub content_hash: [u8; 32],
    pub total_bytes: u64,
    pub kind_flags: u8,
    pub formats: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_summary: Option<FileOfferSummary>,
}

impl ClipboardAnnounce {
    pub fn has_text(&self) -> bool {
        self.kind_flags & CLIPBOARD_HAS_TEXT != 0
    }

    pub fn has_html(&self) -> bool {
        self.kind_flags & CLIPBOARD_HAS_HTML != 0
    }

    pub fn has_image(&self) -> bool {
        self.kind_flags & CLIPBOARD_HAS_IMAGE != 0
    }

    pub fn has_files(&self) -> bool {
        self.kind_flags & CLIPBOARD_HAS_FILES != 0
    }

    pub fn format(&self, mime: &str) -> bool {
        self.formats.iter().any(|format| format == mime)
    }

    pub fn validate(&self) -> bool {
        if self.offer_id == [0u8; 16]
            || self.origin.0 == [0u8; 16]
            || self.seq == 0
            || self.content_hash == [0u8; 32]
            || self.kind_flags == 0
            || self.kind_flags & !CLIPBOARD_KIND_MASK != 0
            || self.formats.is_empty()
            || self.formats.len() > CLIPBOARD_MAX_FORMATS
            || !self.formats.iter().all(|format| valid_format(format))
            || clipboard_formats_are_sensitive(&self.formats)
        {
            return false;
        }
        let canon = |mime: &str| self.formats.iter().any(|f| f == mime);
        match (self.kind_flags, self.file_summary.as_ref()) {
            (CLIPBOARD_HAS_TEXT, None) => {
                self.formats.len() == 1
                    && canon(TEXT_PLAIN_MIME)
                    && (1..=CLIPBOARD_TEXT_MAX_BYTES as u64).contains(&self.total_bytes)
            }
            (flags, None) if flags == (CLIPBOARD_HAS_TEXT | CLIPBOARD_HAS_HTML) => {
                self.formats.len() == 2
                    && canon(TEXT_PLAIN_MIME)
                    && canon(TEXT_HTML_MIME)
                    && (1..=CLIPBOARD_TEXT_MAX_BYTES as u64).contains(&self.total_bytes)
            }
            (CLIPBOARD_HAS_IMAGE, None) => {
                self.formats.len() == 1
                    && canon(IMAGE_PNG_MIME)
                    && (1..=CLIPBOARD_CONTENT_MAX_BYTES as u64).contains(&self.total_bytes)
            }
            (CLIPBOARD_HAS_FILES, Some(summary)) => {
                self.formats.len() == 1
                    && canon(FILES_MIME)
                    && summary.validate()
                    && self.total_bytes == summary.total_bytes
                    && self.total_bytes <= u64::from(CLIPBOARD_MAX_FILE_MIB_LIMIT) * 1024 * 1024
            }
            _ => false,
        }
    }

    /// Return the announcement visible under `mode`, or `None` when the
    /// clipboard must be ignored completely.
    pub fn visible_in_mode(&self, mode: ClipboardMode) -> Option<Self> {
        if !self.validate() {
            return None;
        }
        match mode {
            ClipboardMode::Off => None,
            ClipboardMode::All => Some(self.clone()),
            ClipboardMode::TextAndImage => {
                if self.has_files() {
                    None
                } else {
                    Some(self.clone())
                }
            }
        }
    }
}

/// Offer revocation broadcast on Lane 2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardRevoke {
    pub offer_id: [u8; 16],
    pub origin: PeerId,
    pub reason: ClipboardRevokeReason,
}

impl ClipboardRevoke {
    pub fn validate(&self) -> bool {
        self.offer_id != [0u8; 16] && self.origin.0 != [0u8; 16]
    }
}

pub fn valid_format(format: &str) -> bool {
    !format.trim().is_empty()
        && format.len() <= CLIPBOARD_MAX_FORMAT_LEN
        && !format.chars().any(char::is_control)
}

/// Normalize a MIME string by splitting on `;` and `=` and compare only
/// against the explicit sensitive-format allowlist.
pub fn is_sensitive_clipboard_mime(mime: &str) -> bool {
    mime.split(';').any(|part| {
        part.split('=')
            .next()
            .is_some_and(|prefix| is_explicit_sensitive_format(prefix.trim()))
    })
}

fn is_explicit_sensitive_format(format: &str) -> bool {
    const SENSITIVE: &[&str] = &[
        "x-kde-passwordmanagerhint",
        "x-kde-password-manager-hint",
        "application/x-kde-passwordmanagerhint",
        "x-gnome-passwordmanagerhint",
        "org.freedesktop.portal.secret",
        "application/x-keepassxc-secret",
        "x-keepassxc-secret",
        "x-bitwarden-secret",
        "x-1password-concealed",
        "org.nspasteboard.concealedtype",
        "excludeclipboardcontentfrommonitorprocessing",
        "clipboard viewer ignore",
    ];
    SENSITIVE
        .iter()
        .any(|candidate| format.eq_ignore_ascii_case(candidate))
}

pub fn clipboard_formats_are_sensitive(formats: &[String]) -> bool {
    formats
        .iter()
        .any(|format| is_sensitive_clipboard_mime(format))
}

/// Whether a format name represents a file/folder clipboard payload.
pub fn is_file_clipboard_format(format: &str) -> bool {
    let base = format
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "application/x-limina-files-v1" | "text/uri-list" | "x-special/gnome-copied-files"
    )
}

/// Canonical text MIME offered on the wire.
pub const TEXT_PLAIN_MIME: &str = "text/plain;charset=utf-8";
/// Canonical rich-text MIME offered on the wire.
pub const TEXT_HTML_MIME: &str = "text/html;charset=utf-8";
/// Canonical image MIME offered on the wire.
pub const IMAGE_PNG_MIME: &str = "image/png";
/// Canonical file-list MIME offered on the wire.
pub const FILES_MIME: &str = "application/x-limina-files-v1";
/// Harmless marker attached to published remote values on Linux.
pub const LIMINA_ORIGIN_MIME: &str = "application/x-limina-origin";
/// GNOME/KDE file-copy marker used to classify local file copies.
pub const GNOME_COPIED_FILES_MIME: &str = "x-special/gnome-copied-files";
/// URI list MIME described by RFC 2483.
pub const URI_LIST_MIME: &str = "text/uri-list";

#[cfg(test)]
mod tests {
    use super::*;

    fn format(name: &str) -> String {
        name.to_owned()
    }

    fn announce(flags: u8, formats: &[&str], total_bytes: u64) -> ClipboardAnnounce {
        ClipboardAnnounce {
            offer_id: [7; 16],
            origin: PeerId([1; 16]),
            seq: 1,
            content_hash: [9; 32],
            total_bytes,
            kind_flags: flags,
            formats: formats.iter().map(|name| format(name)).collect(),
            file_summary: None,
        }
    }

    #[test]
    fn mode_defaults_to_all_and_parses() {
        assert_eq!(ClipboardMode::default(), ClipboardMode::All);
        assert_eq!(
            serde_json::from_str::<ClipboardMode>("\"text_and_image\"").expect("mode"),
            ClipboardMode::TextAndImage
        );
        assert_eq!(
            serde_json::from_str::<ClipboardMode>("\"off\"").expect("mode"),
            ClipboardMode::Off
        );
    }

    #[test]
    fn explicit_sensitive_list_normalizes_parameters_and_case() {
        for raw in [
            "x-kde-passwordManagerHint",
            "x-kde-passwordmanagerhint;charset=utf-8",
            "application/x-kde-passwordmanagerhint=1;foo=bar",
            "X-GNOME-passwordmanagerhint",
            "org.freedesktop.portal.secret",
            "application/x-keepassxc-secret",
            "x-keepassxc-secret",
            "x-bitwarden-secret",
            "x-1password-concealed",
            "org.nspasteboard.ConcealedType",
            "ExcludeClipboardContentFromMonitorProcessing",
            "Clipboard Viewer Ignore",
        ] {
            assert!(is_sensitive_clipboard_mime(raw), "missed {raw}");
        }
        for raw in [
            "text/plain;charset=utf-8",
            "text/html;charset=utf-8",
            "image/png",
            "application/x-keepassxc-secret-notes",
            "not-passwordmanagerhint",
        ] {
            assert!(!is_sensitive_clipboard_mime(raw), "false positive {raw}");
        }
    }

    #[test]
    fn announce_validates_kinds_bounds_and_flags() {
        assert!(announce(CLIPBOARD_HAS_TEXT, &[TEXT_PLAIN_MIME], 10).validate());
        assert!(
            announce(
                CLIPBOARD_HAS_TEXT | CLIPBOARD_HAS_HTML,
                &[TEXT_PLAIN_MIME, TEXT_HTML_MIME],
                10
            )
            .validate()
        );
        assert!(announce(CLIPBOARD_HAS_IMAGE, &[IMAGE_PNG_MIME], 10).validate());
        assert!(!announce(CLIPBOARD_HAS_TEXT, &[TEXT_PLAIN_MIME], 0).validate());
        assert!(announce(CLIPBOARD_HAS_TEXT, &[TEXT_PLAIN_MIME], 20).validate());
        assert!(
            !announce(
                CLIPBOARD_HAS_TEXT,
                &[TEXT_PLAIN_MIME],
                CLIPBOARD_TEXT_MAX_BYTES as u64 + 1
            )
            .validate()
        );
        assert!(
            !announce(
                CLIPBOARD_HAS_IMAGE,
                &[IMAGE_PNG_MIME],
                CLIPBOARD_CONTENT_MAX_BYTES as u64 + 1
            )
            .validate()
        );
        assert!(!announce(CLIPBOARD_HAS_TEXT, &[TEXT_HTML_MIME], 10).validate());
        assert!(!announce(CLIPBOARD_HAS_TEXT, &[TEXT_PLAIN_MIME, TEXT_HTML_MIME], 10).validate());
        let mut missing_hash = announce(CLIPBOARD_HAS_TEXT, &[TEXT_PLAIN_MIME], 10);
        missing_hash.content_hash = [0; 32];
        assert!(!missing_hash.validate());
        let mut zero_seq = announce(CLIPBOARD_HAS_TEXT, &[TEXT_PLAIN_MIME], 10);
        zero_seq.seq = 0;
        assert!(!zero_seq.validate());
        let mut files = announce(CLIPBOARD_HAS_FILES, &[FILES_MIME], 2048);
        files.file_summary = Some(FileOfferSummary {
            entries: 4,
            total_bytes: 2048,
            skipped_symlinks: 1,
            preview_names: vec!["a.bin".to_owned(), "b.bin".to_owned()],
        });
        assert!(files.validate());
        let mut too_many_names = files.clone();
        if let Some(summary) = too_many_names.file_summary.as_mut() {
            summary.preview_names = vec!["a".to_owned(); FILE_OFFER_PREVIEW_NAMES_MAX + 1];
            summary.entries = u32::try_from(FILE_OFFER_PREVIEW_NAMES_MAX + 1).unwrap_or(u32::MAX);
        }
        assert!(!too_many_names.validate());
        let mut empty_name = files.clone();
        if let Some(summary) = empty_name.file_summary.as_mut() {
            summary.preview_names = vec!["  ".to_owned()];
        }
        assert!(!empty_name.validate());
        let mut control_name = files.clone();
        if let Some(summary) = control_name.file_summary.as_mut() {
            summary.preview_names = vec!["bad\nname".to_owned()];
        }
        assert!(!control_name.validate());
        assert_eq!(
            sanitize_file_preview_names(vec![
                "  first.bin  ".to_owned(),
                "bad\nname".to_owned(),
                "x".repeat(FILE_OFFER_PREVIEW_NAME_MAX_BYTES + 10),
                "second.bin".to_owned(),
                "third.bin".to_owned(),
                "fourth.bin".to_owned(),
                "fifth.bin".to_owned(),
            ]),
            vec![
                "first.bin".to_owned(),
                "x".repeat(FILE_OFFER_PREVIEW_NAME_MAX_BYTES),
                "second.bin".to_owned(),
                "third.bin".to_owned(),
            ]
        );
        files.total_bytes = 2047;
        assert!(!files.validate());
        files.total_bytes = 2048;
        assert!(files.validate());
        assert_eq!(files.visible_in_mode(ClipboardMode::Off), None);
        assert_eq!(files.visible_in_mode(ClipboardMode::TextAndImage), None);
        assert_eq!(
            files.visible_in_mode(ClipboardMode::All),
            Some(files.clone())
        );
        let text = announce(CLIPBOARD_HAS_TEXT, &[TEXT_PLAIN_MIME], 10);
        assert_eq!(
            text.visible_in_mode(ClipboardMode::TextAndImage),
            Some(text.clone())
        );
    }

    #[test]
    fn bidi_control_characters_are_rejected_in_preview_names() {
        const BIDI: [char; 12] = [
            '\u{061C}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}',
            '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ];
        for character in BIDI {
            assert!(is_bidi_control(character));
            let evil = format!("invoice{character}txt.exe");
            let summary = FileOfferSummary {
                entries: 1,
                total_bytes: 1,
                skipped_symlinks: 0,
                preview_names: vec![evil.clone()],
            };
            assert!(
                !summary.validate(),
                "U+{:04X} must be rejected",
                u32::from(character)
            );
            let encoded = serde_json::to_string(&summary).expect("serialize summary");
            let decoded: FileOfferSummary = serde_json::from_str(&encoded).expect("decode summary");
            assert!(!decoded.validate());
            assert_eq!(
                sanitize_file_preview_names(vec![evil, "ok.bin".to_owned()]),
                vec!["ok.bin".to_owned()]
            );
        }
        let legitimate = FileOfferSummary {
            entries: 1,
            total_bytes: 1,
            skipped_symlinks: 0,
            preview_names: vec!["图像 1 (final).bin".to_owned()],
        };
        assert!(legitimate.validate());
        assert_eq!(
            sanitize_file_preview_names(vec!["图像 1 (final).bin".to_owned()]),
            vec!["图像 1 (final).bin".to_owned()]
        );
    }

    #[test]
    fn legacy_file_summary_without_preview_names_decodes() {
        let summary: FileOfferSummary =
            serde_json::from_str(r#"{"entries":1,"total_bytes":5,"skipped_symlinks":0}"#)
                .expect("legacy summary");
        assert!(summary.preview_names.is_empty());
        assert!(summary.validate());
    }

    #[test]
    fn revoke_requires_offer_and_origin() {
        let revoke = ClipboardRevoke {
            offer_id: [3; 16],
            origin: PeerId([4; 16]),
            reason: ClipboardRevokeReason::GateClosed,
        };
        assert!(revoke.validate());
        let zero = ClipboardRevoke {
            offer_id: [0; 16],
            ..revoke.clone()
        };
        assert!(!zero.validate());
    }

    #[test]
    fn direct_file_offer_and_decision_validate_bounds() {
        let summary = FileOfferSummary {
            entries: 2,
            total_bytes: 2048,
            skipped_symlinks: 0,
            preview_names: vec!["folder".to_owned()],
        };
        let offer = DirectFileOffer {
            offer_id: [5; 16],
            origin: PeerId([6; 16]),
            file_summary: summary.clone(),
        };
        assert!(offer.validate());
        let mut zero_id = offer.clone();
        zero_id.offer_id = [0; 16];
        assert!(!zero_id.validate());
        let mut zero_origin = offer.clone();
        zero_origin.origin = PeerId([0; 16]);
        assert!(!zero_origin.validate());
        let origin = offer.origin;
        assert!(offer.validate_from(origin));
        assert!(!offer.validate_from(PeerId([7; 16])));
        let mut bad_summary = offer;
        bad_summary.file_summary.entries = 0;
        assert!(!bad_summary.validate());

        let decision = DirectFileDecision {
            offer_id: [5; 16],
            accepted: false,
            reason: Some("declined".to_owned()),
        };
        assert!(decision.validate());
        let zero = DirectFileDecision {
            offer_id: [0; 16],
            ..decision.clone()
        };
        assert!(!zero.validate());
        let too_long = DirectFileDecision {
            offer_id: [5; 16],
            accepted: false,
            reason: Some("x".repeat(MAX_DIRECT_FILE_DECISION_REASON_BYTES + 1)),
        };
        assert!(!too_long.validate());
        let control = DirectFileDecision {
            offer_id: [5; 16],
            accepted: false,
            reason: Some("bad\nreason".to_owned()),
        };
        assert!(!control.validate());
        let accepted_without_reason = DirectFileDecision {
            offer_id: [5; 16],
            accepted: true,
            reason: None,
        };
        assert!(accepted_without_reason.validate());
        let expected = PeerId([6; 16]);
        assert!(decision.validate_for_sender(expected, expected));
        assert!(!decision.validate_for_sender(expected, PeerId([7; 16])));
        let zero_sender = DirectFileDecision {
            offer_id: [0; 16],
            accepted: false,
            reason: None,
        };
        assert!(!zero_sender.validate_for_sender(expected, expected));
    }
}

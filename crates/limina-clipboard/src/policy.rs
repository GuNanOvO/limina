//! Clipboard format classification, MIME scanning, URI parsing, and helpers
//! shared by Linux and Windows clipboard workers.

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

use std::path::{Path, PathBuf};
use zeroize::Zeroize;

use limina_proto::{
    CLIPBOARD_CONTENT_MAX_BYTES, CLIPBOARD_HAS_FILES, CLIPBOARD_HAS_HTML, CLIPBOARD_HAS_IMAGE,
    CLIPBOARD_HAS_TEXT, CLIPBOARD_TEXT_MAX_BYTES, ClipboardAnnounce, FILES_MIME,
    GNOME_COPIED_FILES_MIME, IMAGE_PNG_MIME, TEXT_HTML_MIME, TEXT_PLAIN_MIME, URI_LIST_MIME,
    clipboard_formats_are_sensitive, is_sensitive_clipboard_mime, valid_format,
};

pub use crate::formats::{
    CfHtml, DecodedImage, MAX_DIB_BYTES, MAX_IMAGE_DIMENSION, MAX_IMAGE_PIXELS, decode_dib_to_rgba,
    decode_png_rgba, decode_utf16_text, dib_to_png, encode_cf_html, encode_dib_from_rgba,
    encode_png_rgba, encode_utf16_text, parse_cf_html,
};

/// Maximum number of MIME declarations inspected from a local clipboard.
pub const MAX_INSPECTED_MIMES: usize = 512;
/// Maximum bytes inspected for one MIME declaration.
pub const MAX_INSPECTED_MIME_BYTES: usize = 256;
/// Maximum URI-list input accepted from a local clipboard.
pub const MAX_URI_LIST_BYTES: usize = 4 * 1024 * 1024;
/// Maximum URI lines accepted in one clipboard file offer.
pub const MAX_URI_LINES: usize = 10_000;

/// Copy/cut action declared by `x-special/gnome-copied-files`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GnomeFileAction {
    Copy,
    Cut,
    Other,
}

/// Bounded inventory of local clipboard format declarations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MimeInventory {
    pub sensitive: bool,
    pub has_image: bool,
    pub has_text: bool,
    pub has_html: bool,
    pub has_uri_list: bool,
    pub has_hdrop: bool,
    pub gnome_action: Option<GnomeFileAction>,
}

/// Deterministic local clipboard classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardClassification {
    Sensitive,
    Image,
    FilesCandidate,
    RichText,
    Text,
    Ignored,
}

/// Semantic clipboard representation kind used by snapshots and announcements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardKind {
    Text,
    RichText,
    Image,
    Files,
}

impl ClipboardKind {
    pub const fn kind_flags(self) -> u8 {
        match self {
            Self::Text => CLIPBOARD_HAS_TEXT,
            Self::RichText => CLIPBOARD_HAS_TEXT | CLIPBOARD_HAS_HTML,
            Self::Image => CLIPBOARD_HAS_IMAGE,
            Self::Files => CLIPBOARD_HAS_FILES,
        }
    }

    pub const fn canonical_formats(self) -> &'static [&'static str] {
        match self {
            Self::Text => &[TEXT_PLAIN_MIME],
            Self::RichText => &[TEXT_HTML_MIME, TEXT_PLAIN_MIME],
            Self::Image => &[IMAGE_PNG_MIME],
            Self::Files => &[FILES_MIME],
        }
    }
}

fn bounded_mime(mime: &str) -> &str {
    if mime.len() <= MAX_INSPECTED_MIME_BYTES {
        return mime;
    }
    let mut end = MAX_INSPECTED_MIME_BYTES;
    while !mime.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    mime.get(..end).unwrap_or("")
}

fn base_mime(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Inspect a local MIME declaration list with hard limits. Cross-platform
/// alias names are accepted so Windows workers can share this classifier.
pub fn inventory_formats(
    formats: &[String],
    gnome_action: Option<GnomeFileAction>,
) -> MimeInventory {
    let mut inventory = MimeInventory {
        gnome_action,
        ..MimeInventory::default()
    };
    for raw in formats.iter().take(MAX_INSPECTED_MIMES) {
        let mime = bounded_mime(raw);
        if mime.is_empty() || mime.len() > MAX_INSPECTED_MIME_BYTES || !valid_format(mime) {
            continue;
        }
        if is_sensitive_clipboard_mime(mime) {
            inventory.sensitive = true;
            continue;
        }
        let base = base_mime(mime);
        match base.as_str() {
            "image/png" | "image/webp" | "image/jpeg" | "image/bmp" | "png" | "cf_dib"
            | "cf_dibv5" => inventory.has_image = true,
            "text/plain" | "utf8_string" | "cf_unicodetext" | "text/plain;charset=utf-8" => {
                inventory.has_text = true
            }
            "text/html" | "html format" => inventory.has_html = true,
            "text/uri-list" => inventory.has_uri_list = true,
            "x-special/gnome-copied-files" => {}
            "cf_hdrop" => inventory.has_hdrop = true,
            _ => {}
        }
        if base == URI_LIST_MIME {
            inventory.has_uri_list = true;
        }
        if base == GNOME_COPIED_FILES_MIME && inventory.gnome_action.is_none() {
            inventory.gnome_action = Some(GnomeFileAction::Other);
        }
    }
    inventory
}

/// Classify local clipboard formats before reading any payload bytes.
/// Sensitive markers win before image/file/text detection.
pub fn classify_inventory(inventory: &MimeInventory) -> ClipboardClassification {
    if inventory.sensitive {
        return ClipboardClassification::Sensitive;
    }
    if inventory.has_hdrop
        || matches!(
            inventory.gnome_action,
            Some(GnomeFileAction::Copy | GnomeFileAction::Other)
        )
    {
        return ClipboardClassification::FilesCandidate;
    }
    if inventory.has_image {
        return ClipboardClassification::Image;
    }
    if inventory.has_uri_list && !inventory.has_html {
        return ClipboardClassification::FilesCandidate;
    }
    if inventory.has_html && inventory.has_text {
        return ClipboardClassification::RichText;
    }
    if inventory.has_text {
        return ClipboardClassification::Text;
    }
    ClipboardClassification::Ignored
}

pub fn classify_formats(
    formats: &[String],
    gnome_action: Option<GnomeFileAction>,
) -> ClipboardClassification {
    classify_inventory(&inventory_formats(formats, gnome_action))
}

/// Parse the first line of `x-special/gnome-copied-files`.
pub fn gnome_file_action(bytes: &[u8]) -> Option<GnomeFileAction> {
    let text = std::str::from_utf8(bytes).ok()?;
    let first = text.lines().next()?.trim();
    match first {
        "copy" => Some(GnomeFileAction::Copy),
        "cut" => Some(GnomeFileAction::Cut),
        _ => Some(GnomeFileAction::Other),
    }
}

/// Decode a strict bounded UTF-8 clipboard text payload. Empty payloads and
/// embedded NUL bytes are rejected.
pub fn validate_text_payload(bytes: &[u8]) -> Result<String, &'static str> {
    if bytes.is_empty() {
        return Err("clipboard text is empty");
    }
    if bytes.len() > CLIPBOARD_TEXT_MAX_BYTES {
        return Err("clipboard text exceeds the size limit");
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "clipboard text is not UTF-8")?;
    if text.contains('\0') {
        return Err("clipboard text contains an embedded NUL");
    }
    Ok(text.to_owned())
}

/// Parse an RFC 2483 URI list into non-comment, non-empty entries.
pub fn parse_uri_list(bytes: &[u8]) -> Result<Vec<String>, &'static str> {
    if bytes.is_empty() || bytes.len() > MAX_URI_LIST_BYTES {
        return Err("URI list is empty or too large");
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "URI list is not UTF-8")?;
    let mut uris = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if uris.len() >= MAX_URI_LINES {
            return Err("URI list has too many entries");
        }
        if line.len() > 4096 {
            return Err("URI line is too long");
        }
        uris.push(line.to_owned());
    }
    if uris.is_empty() {
        return Err("URI list has no entries");
    }
    Ok(uris)
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = *bytes.get(index)?;
        if byte == b'%' {
            let high = hex_nibble(*bytes.get(index + 1)?)?;
            let low = hex_nibble(*bytes.get(index + 2)?)?;
            out.push((high << 4) | low);
            index += 3;
        } else {
            out.push(byte);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Convert one `file://` URI to a local path. Non-file schemes are rejected.
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if rest.contains('?') || rest.contains('#') || !rest.starts_with('/') {
        return None;
    }
    let decoded = percent_decode(rest)?;
    if decoded.contains('\0') {
        return None;
    }
    #[cfg(windows)]
    let decoded = {
        let bytes = decoded.as_bytes();
        if bytes.len() >= 3 && bytes.first() == Some(&b'/') && bytes.get(2) == Some(&b':') {
            decoded.get(1..).unwrap_or(&decoded).to_owned()
        } else {
            decoded
        }
    };
    Some(PathBuf::from(decoded))
}

/// Validate a URI list as a pure local file copy. Returns `None` if any
/// entry is not a local `file://` path or does not exist.
pub fn local_file_paths(uris: &[String]) -> Option<Vec<PathBuf>> {
    let mut paths = Vec::with_capacity(uris.len());
    for uri in uris {
        let path = file_uri_to_path(uri)?;
        if !path.exists() {
            return None;
        }
        paths.push(path);
    }
    if paths.is_empty() { None } else { Some(paths) }
}

/// Read `text/uri-list` from `file://` entries and require all to be local
/// existing paths outside received roots.
pub fn validate_file_uri_list(bytes: &[u8], received_roots: &[PathBuf]) -> Option<Vec<PathBuf>> {
    let uris = parse_uri_list(bytes).ok()?;
    let paths = local_file_paths(&uris)?;
    if paths
        .iter()
        .any(|path| crate::loop_guard::is_under_received_roots(path, received_roots))
    {
        return None;
    }
    Some(paths)
}

/// Whether a MIME list contains the GNOME file-copy marker for `copy`.
pub fn gnome_copy_formats(formats: &[String]) -> bool {
    formats
        .iter()
        .any(|format| base_mime(bounded_mime(format)) == GNOME_COPIED_FILES_MIME)
}

/// Whether any format in the list is explicitly sensitive.
pub fn formats_are_sensitive(formats: &[String]) -> bool {
    let bounded: Vec<String> = formats
        .iter()
        .take(MAX_INSPECTED_MIMES)
        .map(|mime| bounded_mime(mime).to_owned())
        .collect();
    clipboard_formats_are_sensitive(&bounded)
}

/// Decode clipboard text bytes that may contain a UTF-8 or UTF-16 BOM.
pub fn decode_clipboard_text_bytes(bytes: &[u8]) -> Result<String, &'static str> {
    let decoded = if bytes.starts_with(&[0xff, 0xfe]) {
        decode_utf16_text(bytes.get(2..).ok_or("UTF-16 text is truncated")?)?
    } else if bytes.starts_with(&[0xfe, 0xff]) {
        let rest = bytes.get(2..).ok_or("UTF-16 text is truncated")?;
        if !rest.len().is_multiple_of(2) {
            return Err("UTF-16 text has an odd byte length");
        }
        let mut swapped = Vec::with_capacity(rest.len());
        let (pairs, _) = rest.as_chunks::<2>();
        for &[first, second] in pairs {
            swapped.push(second);
            swapped.push(first);
        }
        decode_utf16_text(&swapped)?
    } else {
        let mut rest = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
        while let Some(stripped) = rest.strip_suffix(&[0]) {
            rest = stripped;
        }
        let text = std::str::from_utf8(rest).map_err(|_| "clipboard text is not UTF-8")?;
        text.to_owned()
    };
    if decoded.is_empty() {
        return Err("clipboard text is empty");
    }
    if decoded.len() > CLIPBOARD_TEXT_MAX_BYTES {
        return Err("clipboard text exceeds the size limit");
    }
    if decoded.contains('\0') {
        return Err("clipboard text contains an embedded NUL");
    }
    Ok(decoded)
}

/// Normalize plain text clipboard bytes to UTF-8 without altering line endings.
pub fn normalize_plain_bytes(bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    Ok(decode_clipboard_text_bytes(bytes)?.into_bytes())
}

/// Normalize an HTML clipboard payload to UTF-8. UTF-16 payloads are decoded,
/// a UTF-8 BOM is stripped, and a CF_HTML wrapper is unwrapped to its
/// fragment. A raw HTML fragment is preserved byte-for-byte otherwise.
pub fn normalize_html_bytes(bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    let decoded = decode_clipboard_text_bytes(bytes)?;
    let fragment = if decoded.starts_with("Version:")
        && decoded.contains("StartHTML:")
        && decoded.contains("EndHTML:")
    {
        parse_cf_html(decoded.as_bytes())
            .map(|parsed| parsed.fragment)
            .unwrap_or(decoded)
    } else {
        decoded
    };
    if fragment.is_empty() {
        return Err("clipboard HTML is empty");
    }
    if fragment.len() > CLIPBOARD_TEXT_MAX_BYTES {
        return Err("clipboard HTML exceeds the size limit");
    }
    Ok(fragment.into_bytes())
}

/// Validate and convert a local image to the wire PNG format. PNG payloads
/// are validated and kept as-is; JPEG/WebP/BMP require `extra-image-formats`.
pub fn normalize_local_image_to_png(mime: &str, bytes: Vec<u8>) -> Result<Vec<u8>, &'static str> {
    if bytes.is_empty() {
        return Err("clipboard image is empty");
    }
    let base = base_mime(mime);
    if base == "image/png" {
        if bytes.len() > CLIPBOARD_CONTENT_MAX_BYTES {
            return Err("clipboard PNG exceeds the size limit");
        }
        let mut decoded = decode_png_rgba(&bytes)?;
        decoded.rgba.zeroize();
        return Ok(bytes);
    }
    if !matches!(base.as_str(), "image/jpeg" | "image/webp" | "image/bmp") {
        return Err("unsupported clipboard image format");
    }
    #[cfg(feature = "extra-image-formats")]
    {
        transcode_image_formats(&bytes)
    }
    #[cfg(not(feature = "extra-image-formats"))]
    {
        Err("image transcoding is unavailable")
    }
}

#[cfg(feature = "extra-image-formats")]
fn transcode_image_formats(bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    use std::io::Cursor;
    let bytes = if bytes.len() > limina_proto::CLIPBOARD_IMAGE_DECODE_MAX_BYTES {
        return Err("clipboard image exceeds the decode limit");
    } else {
        bytes
    };
    let probe = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "clipboard image format is unsupported")?;
    match probe.format() {
        Some(image::ImageFormat::Png) => return Ok(bytes.to_vec()),
        Some(image::ImageFormat::Jpeg)
        | Some(image::ImageFormat::WebP)
        | Some(image::ImageFormat::Bmp) => {}
        _ => return Err("clipboard image format is unsupported"),
    }
    let (width, height) = probe
        .into_dimensions()
        .map_err(|_| "clipboard image header is malformed")?;
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION
        || height > MAX_IMAGE_DIMENSION
        || u64::from(width)
            .checked_mul(u64::from(height))
            .is_none_or(|pixels| pixels > MAX_IMAGE_PIXELS as u64)
    {
        return Err("clipboard image dimensions exceed limits");
    }
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "clipboard image format is unsupported")?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(64 * 1024 * 1024 + 8 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|_| "clipboard image decode failed")?;
    if decoded.width() != width || decoded.height() != height {
        return Err("clipboard image dimensions changed while decoding");
    }
    let mut cursor = Cursor::new(Vec::new());
    decoded
        .write_to(&mut cursor, image::ImageFormat::Png)
        .map_err(|_| "clipboard PNG encode failed")?;
    let encoded = cursor.into_inner();
    if encoded.is_empty() || encoded.len() > CLIPBOARD_CONTENT_MAX_BYTES {
        return Err("clipboard PNG exceeds the size limit");
    }
    Ok(encoded)
}

/// Canonical BLAKE3 digest of one fetched representation for announcements.
pub fn representation_hash(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

/// Canonical digest convention for a rich-text pair (HTML + plain).
pub fn rich_content_hash(html: &[u8], plain: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"limina-clipboard-v2:rich\0");
    hasher.update(&u32::try_from(html.len()).unwrap_or(u32::MAX).to_le_bytes());
    hasher.update(html);
    hasher.update(&u32::try_from(plain.len()).unwrap_or(u32::MAX).to_le_bytes());
    hasher.update(plain);
    *hasher.finalize().as_bytes()
}

/// Inputs for building a canonical clipboard announcement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnounceMeta {
    pub offer_id: [u8; 16],
    pub origin: limina_proto::PeerId,
    pub seq: u64,
    pub content_hash: [u8; 32],
    pub kind: ClipboardKind,
    pub total_bytes: u64,
    pub file_summary: Option<limina_proto::FileOfferSummary>,
}

/// Build and validate an announcement from canonical snapshot metadata.
pub fn build_announce(meta: AnnounceMeta) -> Option<ClipboardAnnounce> {
    let AnnounceMeta {
        offer_id,
        origin,
        seq,
        content_hash,
        kind,
        total_bytes,
        file_summary,
    } = meta;
    if kind != ClipboardKind::Files && file_summary.is_some() {
        return None;
    }
    if kind == ClipboardKind::Files && file_summary.is_none() {
        return None;
    }
    let announce = ClipboardAnnounce {
        offer_id,
        origin,
        seq,
        content_hash,
        total_bytes,
        kind_flags: kind.kind_flags(),
        formats: kind
            .canonical_formats()
            .iter()
            .map(|format| (*format).to_owned())
            .collect(),
        file_summary,
    };
    announce.validate().then_some(announce)
}

/// Maximum inline payload for one announcement before focus dwell applies.
pub const TIER1A_SINGLE_PEER_BYTES: u64 = 2 * 1024 * 1024;
pub const TIER1A_DUAL_PEER_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum inline payload accepted by protocol validation.
pub const TIER1_MAX_BYTES: u64 = CLIPBOARD_CONTENT_MAX_BYTES as u64;
pub const TEXT_MAX_BYTES: u64 = CLIPBOARD_TEXT_MAX_BYTES as u64;

/// Canonical received-directory name for path loop exclusion tests.
pub fn is_received_directory_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("received")
}

/// Return the normalized path prefix used for received-directory checks.
pub fn path_starts_with_ignore_case(path: &Path, root: &Path) -> bool {
    let path = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect::<Vec<_>>();
    let root = root
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect::<Vec<_>>();
    path.starts_with(&root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_proto::{
        CLIPBOARD_HAS_FILES, CLIPBOARD_HAS_HTML, CLIPBOARD_HAS_IMAGE, CLIPBOARD_HAS_TEXT,
        FileOfferSummary,
    };

    fn mimes(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn screenshot_image_wins_over_uri_list_and_gnome_copy_wins_files() {
        let mime_list = mimes(&[IMAGE_PNG_MIME, URI_LIST_MIME]);
        assert_eq!(
            classify_formats(&mime_list, None),
            ClipboardClassification::Image
        );
        assert_eq!(
            classify_formats(&mime_list, Some(GnomeFileAction::Copy)),
            ClipboardClassification::FilesCandidate
        );
        assert_eq!(
            classify_formats(&mime_list, Some(GnomeFileAction::Cut)),
            ClipboardClassification::Image
        );
        let html_uri = mimes(&[TEXT_HTML_MIME, TEXT_PLAIN_MIME, URI_LIST_MIME]);
        assert_eq!(
            classify_formats(&html_uri, None),
            ClipboardClassification::RichText
        );
        let uri_only = mimes(&[URI_LIST_MIME]);
        assert_eq!(
            classify_formats(&uri_only, None),
            ClipboardClassification::FilesCandidate
        );
        let uri_with_text = mimes(&[URI_LIST_MIME, TEXT_PLAIN_MIME]);
        assert_eq!(
            classify_formats(&uri_with_text, None),
            ClipboardClassification::FilesCandidate
        );
        let pure_html = mimes(&[TEXT_HTML_MIME, TEXT_PLAIN_MIME]);
        assert_eq!(
            classify_formats(&pure_html, None),
            ClipboardClassification::RichText
        );
        assert_eq!(
            classify_formats(&mimes(&[TEXT_PLAIN_MIME]), None),
            ClipboardClassification::Text
        );
    }

    #[test]
    fn sensitive_markers_win_before_any_read() {
        let mime_list = [TEXT_PLAIN_MIME, "x-kde-passwordManagerHint"];
        assert_eq!(
            classify_formats(&mime_list.map(str::to_owned), None),
            ClipboardClassification::Sensitive
        );
        assert!(formats_are_sensitive(&mimes(&[
            TEXT_PLAIN_MIME,
            "application/x-keepassxc-secret"
        ])));
    }

    #[test]
    fn mime_scan_is_bounded_and_ignores_huge_unknown_names() {
        let mut formats = Vec::new();
        for index in 0..600 {
            formats.push(format!("application/x-custom-{index}"));
        }
        if let Some(slot) = formats.get_mut(0) {
            *slot = format!("text/plain;{}", "x".repeat(400));
        }
        let inventory = inventory_formats(&formats, None);
        assert!(!inventory.sensitive);
        assert!(!inventory.has_text);
        assert!(!inventory.has_image);
    }

    #[test]
    fn uri_list_accepts_local_files_and_rejects_http() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("a file.txt");
        std::fs::write(&path, b"data").expect("write");
        let display = path
            .to_string_lossy()
            .replace('\\', "/")
            .replace(' ', "%20");
        let uri = if display.starts_with('/') {
            format!("file://{display}")
        } else {
            format!("file:///{display}")
        };
        let uris = parse_uri_list(uri.as_bytes()).expect("parse uri");
        assert_eq!(local_file_paths(&uris), Some(vec![path.clone()]));
        assert_eq!(
            parse_uri_list(b"# comment\r\nhttps://example.test/a\r\n").expect("parse"),
            vec!["https://example.test/a".to_owned()]
        );
        assert!(local_file_paths(&["https://example.test/a".to_owned()]).is_none());
        assert!(file_uri_to_path("file:///tmp/a%20b.txt").is_some());
    }

    #[test]
    fn text_decode_rejects_empty_nul_and_oversize() {
        assert!(validate_text_payload(b"hello").is_ok());
        assert!(validate_text_payload(b"").is_err());
        assert!(validate_text_payload(b"a\0b").is_err());
        assert!(validate_text_payload(&vec![b'a'; CLIPBOARD_TEXT_MAX_BYTES + 1]).is_err());
    }

    #[test]
    fn announce_builder_sets_canonical_kinds_and_limits() {
        let origin = limina_proto::PeerId([1; 16]);
        let meta = |kind, file_summary| AnnounceMeta {
            offer_id: [2; 16],
            origin,
            seq: 1,
            content_hash: [3; 32],
            kind,
            total_bytes: 5,
            file_summary,
        };
        let text = build_announce(meta(ClipboardKind::Text, None)).expect("text");
        assert_eq!(text.kind_flags, CLIPBOARD_HAS_TEXT);
        let rich = build_announce(meta(ClipboardKind::RichText, None)).expect("rich");
        assert_eq!(rich.kind_flags, CLIPBOARD_HAS_TEXT | CLIPBOARD_HAS_HTML);
        let image = build_announce(meta(ClipboardKind::Image, None)).expect("image");
        assert_eq!(image.kind_flags, CLIPBOARD_HAS_IMAGE);
        let files = build_announce(meta(
            ClipboardKind::Files,
            Some(FileOfferSummary {
                entries: 1,
                total_bytes: 5,
                skipped_symlinks: 0,
                preview_names: vec!["note.txt".to_owned()],
            }),
        ))
        .expect("files");
        assert_eq!(files.kind_flags, CLIPBOARD_HAS_FILES);
        assert!(build_announce(meta(ClipboardKind::Files, None)).is_none());
    }

    #[test]
    fn decode_clipboard_text_strips_trailing_nul_but_rejects_embedded_nul() {
        assert_eq!(
            decode_clipboard_text_bytes(b"hello\0\0").expect("trailing nul"),
            "hello"
        );
        assert!(decode_clipboard_text_bytes(b"he\0llo").is_err());
        assert!(decode_clipboard_text_bytes(b"\0").is_err());
    }
}

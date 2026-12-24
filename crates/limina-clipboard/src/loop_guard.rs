//! Per-representation content fingerprints and ordered clipboard loop guard.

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

use std::collections::VecDeque;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use crate::formats::{decode_dib_to_rgba, decode_png_rgba, parse_cf_html};
use zeroize::{Zeroize, Zeroizing};

pub const RECENT_SUPERSEDED_WINDOW: Duration = Duration::from_secs(3);
pub const MAX_RECENT_SUPERSEDED: usize = 4;
pub const MAX_CONSUMED_OFFERS: usize = 64;
pub const MAX_FILES_ENTRIES: usize = 10_000;

fn hash_bytes(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

/// Normalize text for cross-platform fingerprint comparison: CRLF and lone
/// CR become LF. The original bytes are still transmitted unchanged.
pub fn normalize_plain_text(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Normalize an HTML fragment for fingerprint comparison. Accepts a raw
/// fragment or a CF_HTML payload; strips BOM and normalizes newlines.
pub fn normalize_html_fragment(text: &str) -> String {
    let looks_like_cf_html = text.starts_with("Version:")
        && text
            .lines()
            .take(8)
            .any(|line| line.starts_with("StartHTML:"));
    let decoded = if looks_like_cf_html {
        match parse_cf_html(text.as_bytes()) {
            Ok(parsed) => parsed.fragment,
            Err(_) => text.to_owned(),
        }
    } else {
        text.to_owned()
    };
    let decoded = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
    normalize_plain_text(decoded).trim().to_owned()
}

fn alpha_all_zero(rgba: &[u8]) -> bool {
    rgba.as_chunks::<4>()
        .0
        .iter()
        .all(|pixel| pixel.get(3).copied().unwrap_or(0) == 0)
}

/// Content fingerprints for every representation carried by one snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentFingerprints {
    pub combined_hash: [u8; 32],
    pub plain_hash: Option<[u8; 32]>,
    pub html_hash: Option<[u8; 32]>,
    pub pixel_hash: Option<[u8; 32]>,
    pub files_hash: Option<[u8; 32]>,
}

impl ContentFingerprints {
    pub fn text(plain: &str) -> Self {
        let normalized = Zeroizing::new(normalize_plain_text(plain));
        let plain_hash = hash_bytes(normalized.as_bytes());
        let mut combined = Zeroizing::new(Vec::with_capacity(normalized.len() + 32));
        combined.extend_from_slice(b"limina-clipboard-v2:text\0");
        combined.extend_from_slice(normalized.as_bytes());
        Self {
            combined_hash: hash_bytes(combined.as_slice()),
            plain_hash: Some(plain_hash),
            html_hash: None,
            pixel_hash: None,
            files_hash: None,
        }
    }

    pub fn rich_text(html: &str, plain: &str) -> Self {
        let normalized_plain = Zeroizing::new(normalize_plain_text(plain));
        let normalized_html = Zeroizing::new(normalize_html_fragment(html));
        let plain_hash = hash_bytes(normalized_plain.as_bytes());
        let html_hash = hash_bytes(normalized_html.as_bytes());
        let mut combined = Zeroizing::new(Vec::with_capacity(
            normalized_plain.len() + normalized_html.len() + 32,
        ));
        combined.extend_from_slice(b"limina-clipboard-v2:rich\0");
        combined.extend_from_slice(normalized_html.as_bytes());
        combined.push(0);
        combined.extend_from_slice(normalized_plain.as_bytes());
        Self {
            combined_hash: hash_bytes(combined.as_slice()),
            plain_hash: Some(plain_hash),
            html_hash: Some(html_hash),
            pixel_hash: None,
            files_hash: None,
        }
    }

    pub fn image_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Self, &'static str> {
        if width == 0 || height == 0 {
            return Err("image dimensions are empty");
        }
        if width > crate::formats::MAX_IMAGE_DIMENSION
            || height > crate::formats::MAX_IMAGE_DIMENSION
        {
            return Err("image dimensions exceed limits");
        }
        let pixels = u64::from(width)
            .checked_mul(u64::from(height))
            .ok_or("image dimensions overflow")?;
        if pixels > crate::formats::MAX_IMAGE_PIXELS as u64 {
            return Err("image pixel count exceeds limits");
        }
        let expected = usize::try_from(pixels.checked_mul(4).ok_or("image too large")?)
            .map_err(|_| "image too large")?;
        if rgba.len() != expected {
            return Err("RGBA buffer length does not match dimensions");
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update(&width.to_le_bytes());
        hasher.update(&height.to_le_bytes());
        if alpha_all_zero(rgba) {
            let mut normalized = Zeroizing::new(rgba.to_vec());
            for pixel in normalized.as_mut_slice().as_chunks_mut::<4>().0 {
                if let Some(alpha) = pixel.get_mut(3) {
                    *alpha = 255;
                }
            }
            hasher.update(normalized.as_slice());
        } else {
            hasher.update(rgba);
        }
        let pixel_hash = *hasher.finalize().as_bytes();
        Ok(Self {
            combined_hash: pixel_hash,
            plain_hash: None,
            html_hash: None,
            pixel_hash: Some(pixel_hash),
            files_hash: None,
        })
    }

    pub fn image_png(png: &[u8]) -> Result<Self, &'static str> {
        let mut image = decode_png_rgba(png)?;
        let fingerprint = Self::image_rgba(image.width, image.height, &image.rgba);
        image.rgba.zeroize();
        fingerprint
    }

    pub fn image_dib(dib: &[u8]) -> Result<Self, &'static str> {
        let mut image = decode_dib_to_rgba(dib)?;
        let fingerprint = Self::image_rgba(image.width, image.height, &image.rgba);
        image.rgba.zeroize();
        fingerprint
    }

    /// Fingerprint a sorted file/folder offer by `(relative path, size)`.
    pub fn files(entries: &[(String, u64)]) -> Result<Self, &'static str> {
        if entries.is_empty() || entries.len() > MAX_FILES_ENTRIES {
            return Err("file fingerprint entry count is invalid");
        }
        let mut sorted: Vec<(&str, u64)> = entries
            .iter()
            .map(|(path, size)| (path.as_str(), *size))
            .collect();
        sorted.sort_unstable();
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"limina-clipboard-v2:files\0");
        for (path, size) in sorted {
            hasher.update(&u32::try_from(path.len()).unwrap_or(u32::MAX).to_le_bytes());
            hasher.update(path.as_bytes());
            hasher.update(&size.to_le_bytes());
        }
        let files_hash = *hasher.finalize().as_bytes();
        Ok(Self {
            combined_hash: files_hash,
            plain_hash: None,
            html_hash: None,
            pixel_hash: None,
            files_hash: Some(files_hash),
        })
    }

    /// True when any representation fingerprint (or the combined digest)
    /// matches between two snapshots.
    pub fn matches_any_representation(&self, other: &Self) -> bool {
        self.combined_hash == other.combined_hash
            || option_eq(self.plain_hash, other.plain_hash)
            || option_eq(self.html_hash, other.html_hash)
            || option_eq(self.pixel_hash, other.pixel_hash)
            || option_eq(self.files_hash, other.files_hash)
    }
}

fn option_eq(left: Option<[u8; 32]>, right: Option<[u8; 32]>) -> bool {
    matches!((left, right), (Some(a), Some(b)) if a == b)
}

#[derive(Debug, Clone)]
struct SupersededEntry {
    fingerprints: ContentFingerprints,
    expires_at: Instant,
}

/// Dual-layer loop guard: active content fingerprints have no TTL until
/// replaced; superseded entries remain blocked for a short 3-second window.
#[derive(Debug, Default)]
pub struct LoopGuard {
    active: Option<ContentFingerprints>,
    recent: VecDeque<SupersededEntry>,
}

impl LoopGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active(&self) -> Option<&ContentFingerprints> {
        self.active.as_ref()
    }

    pub fn clear_active(&mut self) {
        self.active = None;
    }

    pub fn demote_active(&mut self, now: Instant) {
        if let Some(previous) = self.active.take() {
            self.recent.push_back(SupersededEntry {
                fingerprints: previous,
                expires_at: now + RECENT_SUPERSEDED_WINDOW,
            });
            self.prune(now);
        }
    }

    fn prune(&mut self, now: Instant) {
        while self
            .recent
            .front()
            .is_some_and(|entry| entry.expires_at <= now)
        {
            self.recent.pop_front();
        }
        while self.recent.len() > MAX_RECENT_SUPERSEDED {
            self.recent.pop_front();
        }
    }

    /// Check whether an observation matches the active entry or a still-live
    /// superseded entry. Does not mutate the guard.
    pub fn is_echo(&self, incoming: &ContentFingerprints, now: Instant) -> bool {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.matches_any_representation(incoming))
        {
            return true;
        }
        self.recent.iter().any(|entry| {
            entry.expires_at > now && entry.fingerprints.matches_any_representation(incoming)
        })
    }

    fn supersede(&mut self, incoming: ContentFingerprints, now: Instant) {
        if let Some(previous) = self.active.replace(incoming) {
            self.recent.push_back(SupersededEntry {
                fingerprints: previous,
                expires_at: now + RECENT_SUPERSEDED_WINDOW,
            });
        }
        self.prune(now);
    }

    /// Observe a new local clipboard value. Returns `true` when accepted for
    /// synchronization; echoes return `false` without superseding state.
    pub fn observe_local(&mut self, incoming: ContentFingerprints, now: Instant) -> bool {
        self.prune(now);
        if self.is_echo(&incoming, now) {
            return false;
        }
        self.supersede(incoming, now);
        true
    }

    /// Observe a remote clipboard value before publishing it locally.
    pub fn observe_remote(&mut self, incoming: ContentFingerprints, now: Instant) -> bool {
        self.prune(now);
        if let Some(active) = self.active.as_ref()
            && active.html_hash.is_none()
            && active.pixel_hash.is_none()
            && active.files_hash.is_none()
            && incoming.html_hash.is_some()
            && incoming.pixel_hash.is_none()
            && incoming.files_hash.is_none()
            && option_eq(active.plain_hash, incoming.plain_hash)
        {
            self.active = Some(incoming);
            return true;
        }
        if self.is_echo(&incoming, now) {
            return false;
        }
        self.supersede(incoming, now);
        true
    }

    #[cfg(test)]
    pub fn recent_len(&self) -> usize {
        self.recent.len()
    }
}

/// Bounded offer-id history preventing repeated automatic fetches or
/// repeated notifications for the same offer.
#[derive(Debug, Default)]
pub struct OfferHistory {
    entries: VecDeque<[u8; 16]>,
}

impl OfferHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn contains(&self, offer_id: [u8; 16]) -> bool {
        self.entries.iter().any(|entry| *entry == offer_id)
    }

    pub fn record(&mut self, offer_id: [u8; 16]) {
        if self.contains(offer_id) {
            return;
        }
        if self.entries.len() >= MAX_CONSUMED_OFFERS {
            self.entries.pop_front();
        }
        self.entries.push_back(offer_id);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let path = strip_verbatim_prefix(path);
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other @ (Component::Prefix(_) | Component::RootDir | Component::Normal(_)) => {
                normalized.push(other.as_os_str());
            }
        }
    }
    normalized
}

fn compare_components(path: &Path) -> Vec<String> {
    let normalized = pngless_normalize(path);
    normalized
        .components()
        .map(|component| {
            let text = component.as_os_str().to_string_lossy();
            if cfg!(windows) {
                text.to_ascii_lowercase()
            } else {
                text.into_owned()
            }
        })
        .collect()
}

fn pngless_normalize(path: &Path) -> PathBuf {
    let stripped = strip_verbatim_prefix(path);
    std::fs::canonicalize(&stripped).unwrap_or_else(|_| {
        let parent = stripped
            .parent()
            .map(|parent| {
                std::fs::canonicalize(parent).unwrap_or_else(|_| lexical_normalize(parent))
            })
            .unwrap_or_default();
        match stripped.file_name() {
            Some(name) => parent.join(name),
            None => lexical_normalize(&stripped),
        }
    })
}

/// True when `path` is located inside any managed receive root. Paths are
/// canonicalized where possible and compared case-insensitively on Windows.
pub fn is_under_received_roots(path: &Path, roots: &[PathBuf]) -> bool {
    if roots.is_empty() {
        return false;
    }
    let candidate = compare_components(path);
    roots.iter().any(|root| {
        let prefix = compare_components(root);
        !prefix.is_empty() && candidate.starts_with(&prefix)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::{decode_utf16_text, encode_cf_html, encode_png_rgba};
    use crate::policy::ClipboardKind;
    use crate::policy::build_announce;
    use limina_proto::PeerId;

    #[test]
    fn rich_text_plain_fingerprint_blocks_stripped_html_after_long_wait() {
        let mut guard = LoopGuard::new();
        let now = Instant::now();
        let rich = ContentFingerprints::rich_text("<b>hello</b>", "hello");
        assert!(guard.observe_remote(rich, now));
        let plain_only = ContentFingerprints::text("hello");
        assert!(guard.is_echo(&plain_only, now + Duration::from_secs(90)));
    }

    #[test]
    fn crlf_and_plain_fingerprints_match_across_platforms() {
        let linux = ContentFingerprints::text("line1\nline2\n");
        let windows = ContentFingerprints::text("line1\r\nline2\r\n");
        assert_eq!(linux.plain_hash, windows.plain_hash);
        assert!(linux.matches_any_representation(&windows));
    }

    #[test]
    fn png_recompression_and_zero_alpha_match_pixel_fingerprint() {
        let rgba = vec![255, 0, 0, 0, 0, 255, 0, 0];
        let png_a = encode_png_rgba(2, 1, &rgba).expect("png a");
        let rgba_b = vec![255, 0, 0, 255, 0, 255, 0, 255];
        let png_b = encode_png_rgba(2, 1, &rgba_b).expect("png b");
        let fp_a = ContentFingerprints::image_png(&png_a).expect("fp a");
        let fp_b = ContentFingerprints::image_png(&png_b).expect("fp b");
        assert_eq!(fp_a.pixel_hash, fp_b.pixel_hash);
        assert!(fp_a.matches_any_representation(&fp_b));
        assert_ne!(
            fp_a.combined_hash,
            ContentFingerprints::text("x").combined_hash
        );
    }

    #[test]
    fn three_node_loop_is_blocked_at_origin() {
        let mut a = LoopGuard::new();
        let now = Instant::now();
        let fp = ContentFingerprints::text("loop value");
        assert!(a.observe_local(fp, now));
        assert!(!a.observe_remote(fp, now)); // B/C bounce back to A
    }

    #[test]
    fn history_reselection_works_after_three_second_window() {
        let mut guard = LoopGuard::new();
        let t0 = Instant::now();
        let x = ContentFingerprints::text("X");
        let y = ContentFingerprints::text("Y");
        assert!(guard.observe_local(x, t0));
        assert!(guard.observe_local(y, t0 + Duration::from_millis(100)));
        assert!(guard.is_echo(&x, t0 + Duration::from_secs(1)));
        assert!(guard.observe_local(x, t0 + Duration::from_secs(4)));
        assert_eq!(guard.recent_len(), 1);
    }

    #[test]
    fn sensitive_clear_drops_active_but_keeps_guard_usable() {
        let mut guard = LoopGuard::new();
        let now = Instant::now();
        assert!(guard.observe_local(ContentFingerprints::text("old"), now));
        guard.clear_active();
        assert!(guard.active().is_none());
        assert!(guard.observe_local(ContentFingerprints::text("new"), now));
    }

    #[test]
    fn offer_history_is_bounded_and_deduplicates() {
        let mut history = OfferHistory::new();
        let mut ids = Vec::new();
        for index in 1u8..=70 {
            let mut id = [0u8; 16];
            id[0] = index;
            ids.push(id);
            history.record(id);
        }
        assert_eq!(history.len(), MAX_CONSUMED_OFFERS);
        assert!(!history.contains(*ids.first().expect("first id")));
        assert!(history.contains(*ids.last().expect("last")));
        history.record(*ids.last().expect("last"));
        assert_eq!(history.len(), MAX_CONSUMED_OFFERS);
    }

    #[test]
    fn received_root_exclusion_resolves_symlinks_and_case() {
        let temp = tempfile::tempdir().expect("tempdir");
        let received = temp.path().join("received");
        std::fs::create_dir_all(&received).expect("received");
        let file = received.join("file.bin");
        std::fs::write(&file, b"data").expect("file");
        assert!(is_under_received_roots(
            &file,
            std::slice::from_ref(&received)
        ));
        let outside = temp.path().join("outside.bin");
        std::fs::write(&outside, b"data").expect("outside");
        assert!(!is_under_received_roots(
            &outside,
            std::slice::from_ref(&received)
        ));
        #[cfg(unix)]
        {
            let link = temp.path().join("link");
            std::os::unix::fs::symlink(&received, &link).expect("symlink");
            assert!(is_under_received_roots(&link.join("file.bin"), &[received]));
        }
    }

    #[test]
    fn manifest_fingerprint_sorts_entries() {
        let a = ContentFingerprints::files(&[("b".to_owned(), 2), ("a".to_owned(), 1)]).expect("a");
        let b = ContentFingerprints::files(&[("a".to_owned(), 1), ("b".to_owned(), 2)]).expect("b");
        assert_eq!(a, b);
    }

    #[test]
    fn format_helpers_are_reachable_through_policy_reexports() {
        let utf16 = crate::policy::encode_utf16_text("ok").expect("utf16");
        assert_eq!(decode_utf16_text(&utf16).expect("decode"), "ok");
        let cf = encode_cf_html("<p>中</p>", None);
        let parsed = parse_cf_html(&cf).expect("cf");
        assert_eq!(parsed.fragment, "<p>中</p>");
        let _ = build_announce(crate::policy::AnnounceMeta {
            offer_id: [1; 16],
            origin: PeerId([2; 16]),
            seq: 1,
            content_hash: [3; 32],
            kind: ClipboardKind::Text,
            total_bytes: 1,
            file_summary: None,
        });
    }

    #[test]
    fn demote_active_preserves_short_echo_window() {
        let mut guard = LoopGuard::new();
        let start = Instant::now();
        let fp = ContentFingerprints::text("kde connect text");
        assert!(guard.observe_remote(fp, start));
        guard.demote_active(start + Duration::from_millis(50));
        assert!(guard.active().is_none());
        assert!(!guard.observe_local(fp, start + Duration::from_millis(100)));
        assert!(guard.observe_local(
            fp,
            start + RECENT_SUPERSEDED_WINDOW + Duration::from_secs(1)
        ));
    }

    #[test]
    fn remote_rich_text_upgrades_plain_active_without_looping() {
        let mut guard = LoopGuard::new();
        let start = Instant::now();
        let plain = ContentFingerprints::text("hello world");
        let rich = ContentFingerprints::rich_text("<b>hello world</b>", "hello world");
        assert!(guard.observe_local(plain, start));
        assert!(guard.observe_remote(rich, start + Duration::from_millis(80)));
        assert_eq!(guard.active(), Some(&rich));
        assert!(!guard.observe_local(plain, start + Duration::from_millis(120)));
        assert!(!guard.observe_local(rich, start + Duration::from_millis(150)));
    }
}

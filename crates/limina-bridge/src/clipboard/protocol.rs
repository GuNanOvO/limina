//! Clipboard wire-format policy: MIME inspection, payload encoding, and
//! `text/uri-list` parsing. Everything here is pure and independent of the
//! daemon and Wayland, and every rejection keeps its typed reason so callers
//! can log without weakening the size, name, or sensitivity rules.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use limina_proto::{
    CLIPBOARD_CHUNK_BYTES, CLIPBOARD_MAX_BYTES, ClipboardChunk, ClipboardFile, ClipboardKind,
    ClipboardMessage, ClipboardOffer, PeerId,
};
use rustix::fs::{Mode, OFlags, open as open_nofollow};
use sha2::{Digest, Sha256};

pub(super) const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
pub(super) const IMAGE_MIME: &str = "image/png";
pub(super) const URI_LIST_MIME: &str = "text/uri-list";

pub(super) const MAX_CLIPBOARD_FILES: usize = 64;
const MAX_URI_LINE: usize = 16 * 1024;

// MIME and offer policy
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OfferTarget {
    Text,
    Image,
    Files,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OfferInspection {
    /// Password-manager hint present: never read this offer.
    Sensitive,
    /// No MIME we can transfer safely.
    Unsupported,
    Read {
        target: OfferTarget,
        mime: String,
    },
}

pub(super) fn mime_base(mime: &str) -> &str {
    mime.split(';').next().unwrap_or_default().trim()
}

/// Match every `;`-separated parameter as well, so a password-manager hint
/// hidden after ordinary parameters is still treated as sensitive.
pub(super) fn mime_is_sensitive(mime: &str) -> bool {
    mime.split(';')
        .any(limina_proto::is_sensitive_clipboard_mime)
}

pub(super) fn offer_is_sensitive(offer: &ClipboardOffer) -> bool {
    mime_is_sensitive(&offer.mime) || offer.mimes.iter().any(|mime| mime_is_sensitive(mime))
}

pub(super) fn is_text_mime(mime: &str) -> bool {
    let base = mime_base(mime);
    base.eq_ignore_ascii_case("text/plain") || base.eq_ignore_ascii_case("UTF8_STRING")
}

fn find_mime<F>(mimes: &[String], predicate: F) -> Option<&String>
where
    F: Fn(&str) -> bool,
{
    mimes.iter().find(|mime| predicate(mime))
}

pub(super) fn inspect_offer(mimes: &[String]) -> OfferInspection {
    if mimes.iter().any(|mime| mime_is_sensitive(mime)) {
        return OfferInspection::Sensitive;
    }
    // File managers advertise uri-list; preferring it keeps file copies as
    // files instead of degrading them to their URI text.
    if let Some(mime) = find_mime(mimes, |mime| {
        mime_base(mime).eq_ignore_ascii_case(URI_LIST_MIME)
    }) {
        return OfferInspection::Read {
            target: OfferTarget::Files,
            mime: mime.clone(),
        };
    }
    if let Some(mime) = find_mime(mimes, |mime| {
        mime.trim().eq_ignore_ascii_case(TEXT_MIMES[0])
    }) {
        return OfferInspection::Read {
            target: OfferTarget::Text,
            mime: mime.clone(),
        };
    }
    if let Some(mime) = find_mime(mimes, |mime| {
        mime_base(mime).eq_ignore_ascii_case("UTF8_STRING")
    }) {
        return OfferInspection::Read {
            target: OfferTarget::Text,
            mime: mime.clone(),
        };
    }
    if let Some(mime) = find_mime(mimes, |mime| {
        mime_base(mime).eq_ignore_ascii_case("text/plain")
    }) {
        return OfferInspection::Read {
            target: OfferTarget::Text,
            mime: mime.clone(),
        };
    }
    if let Some(mime) = find_mime(mimes, |mime| {
        mime_base(mime).eq_ignore_ascii_case(IMAGE_MIME)
    }) {
        return OfferInspection::Read {
            target: OfferTarget::Image,
            mime: mime.clone(),
        };
    }
    OfferInspection::Unsupported
}

// ---------------------------------------------------------------------------
// Local payload encoding
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NameError {
    Empty,
    TooLong,
    Separator,
    Nul,
    Traversal,
    Control,
}

impl fmt::Display for NameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Empty => "empty file name",
            Self::TooLong => "file name too long",
            Self::Separator => "file name contains a path separator",
            Self::Nul => "file name contains NUL",
            Self::Traversal => "file name is not a plain relative name",
            Self::Control => "file name contains control characters",
        })
    }
}

/// Flat, relative, separator-free names only. Inputs such as
/// `../../.ssh/authorized_keys`, `/etc/passwd`, `a\\b`, and names with NUL are
/// rejected before they can reach a path join.
pub(super) fn sanitize_file_name(name: &str) -> Result<&str, NameError> {
    if name.is_empty() {
        return Err(NameError::Empty);
    }
    if name.len() > 255 {
        return Err(NameError::TooLong);
    }
    if name.contains('\0') {
        return Err(NameError::Nul);
    }
    if name.contains('/') || name.contains('\\') {
        return Err(NameError::Separator);
    }
    if name.chars().any(char::is_control) {
        return Err(NameError::Control);
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(name),
        _ => Err(NameError::Traversal),
    }
}

fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(index) if index > 0 => (&name[..index], &name[index..]),
        _ => (name, ""),
    }
}

fn truncate_name(name: &str, max: usize) -> String {
    if name.len() <= max {
        return name.to_owned();
    }
    let mut end = max;
    while end > 0 && !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_owned()
}

pub(super) fn unique_file_name(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_owned()) {
        return base.to_owned();
    }
    let (stem, extension) = split_extension(base);
    for index in 1u32.. {
        let suffix = format!("-{index}");
        let candidate = if suffix.len() + extension.len() >= 255 {
            // Pathological extension: retain the uniquifying suffix and
            // truncate the extension rather than cutting the suffix off.
            let extension = truncate_name(extension, 255 - suffix.len());
            format!("{suffix}{extension}")
        } else {
            let stem = truncate_name(stem, 255 - suffix.len() - extension.len());
            format!("{stem}{suffix}{extension}")
        };
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("unbounded numeric suffix always finds a free name")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PayloadError {
    TooLarge,
    TooManyFiles,
    EmptyFileList,
    Name(NameError),
    DuplicateName,
}

impl fmt::Display for PayloadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => formatter.write_str("payload exceeds the clipboard size cap"),
            Self::TooManyFiles => formatter.write_str("clipboard file list exceeds the entry cap"),
            Self::EmptyFileList => formatter.write_str("file clipboard has no files"),
            Self::Name(err) => write!(formatter, "unsafe file name: {err}"),
            Self::DuplicateName => formatter.write_str("duplicate clipboard file name"),
        }
    }
}

/// Fully built local clipboard content, independent of the daemon and
/// Wayland. `data` is the concatenation of all file contents for `Files`.
#[derive(Debug, Clone)]
pub(super) struct LocalPayload {
    kind: ClipboardKind,
    mime: &'static str,
    mimes: Vec<&'static str>,
    pub(super) files: Vec<ClipboardFile>,
    pub(super) data: Vec<u8>,
}

impl LocalPayload {
    pub(super) fn text(data: Vec<u8>) -> Result<Self, PayloadError> {
        if data.len() > CLIPBOARD_MAX_BYTES {
            return Err(PayloadError::TooLarge);
        }
        Ok(Self {
            kind: ClipboardKind::Text,
            mime: TEXT_MIMES[0],
            mimes: TEXT_MIMES.to_vec(),
            files: Vec::new(),
            data,
        })
    }

    pub(super) fn image(data: Vec<u8>) -> Result<Self, PayloadError> {
        if data.len() > CLIPBOARD_MAX_BYTES {
            return Err(PayloadError::TooLarge);
        }
        Ok(Self {
            kind: ClipboardKind::Image,
            mime: IMAGE_MIME,
            mimes: vec![IMAGE_MIME],
            files: Vec::new(),
            data,
        })
    }

    pub(super) fn files(files: Vec<(String, Vec<u8>)>) -> Result<Self, PayloadError> {
        if files.is_empty() {
            return Err(PayloadError::EmptyFileList);
        }
        if files.len() > MAX_CLIPBOARD_FILES {
            return Err(PayloadError::TooManyFiles);
        }
        let mut names = HashSet::new();
        let mut entries = Vec::with_capacity(files.len());
        let mut data = Vec::new();
        for (name, bytes) in files {
            let name = sanitize_file_name(&name).map_err(PayloadError::Name)?;
            if !names.insert(name.to_owned()) {
                return Err(PayloadError::DuplicateName);
            }
            if data
                .len()
                .checked_add(bytes.len())
                .is_none_or(|total| total > CLIPBOARD_MAX_BYTES)
            {
                return Err(PayloadError::TooLarge);
            }
            data.extend_from_slice(&bytes);
            entries.push(ClipboardFile {
                name: name.to_owned(),
                size: bytes.len() as u64,
            });
        }
        Ok(Self {
            kind: ClipboardKind::Files,
            mime: URI_LIST_MIME,
            mimes: vec![URI_LIST_MIME],
            files: entries,
            data,
        })
    }

    pub(super) fn sha256(&self) -> [u8; 32] {
        sha256(&self.data)
    }

    pub(super) fn messages(&self, transfer_id: [u8; 16], origin: PeerId) -> Vec<ClipboardMessage> {
        let offer = ClipboardOffer {
            transfer_id,
            origin,
            kind: self.kind,
            mime: self.mime.to_owned(),
            mimes: self.mimes.iter().map(|mime| (*mime).to_owned()).collect(),
            total: self.data.len() as u32,
            sha256: self.sha256(),
            files: self.files.clone(),
        };
        let mut messages = Vec::with_capacity(self.data.len() / CLIPBOARD_CHUNK_BYTES + 2);
        messages.push(ClipboardMessage::Offer(offer));
        for (index, chunk) in self.data.chunks(CLIPBOARD_CHUNK_BYTES).enumerate() {
            messages.push(ClipboardMessage::Chunk(ClipboardChunk {
                transfer_id,
                offset: (index * CLIPBOARD_CHUNK_BYTES) as u32,
                data: chunk.to_vec(),
            }));
        }
        messages.push(ClipboardMessage::Complete { transfer_id });
        messages
    }
}

pub(super) fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

pub(super) fn random_transfer_id() -> Option<[u8; 16]> {
    let mut id = [0u8; 16];
    getrandom::getrandom(&mut id).ok()?;
    Some(id)
}

// ---------------------------------------------------------------------------
// URI lists and local file capture
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UriListError {
    NotUtf8,
    BadScheme,
    RemoteHost,
    RelativePath,
    BadEscape,
    Nul,
    NotAbsolute,
    Fragment,
    LineTooLong,
}

impl fmt::Display for UriListError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NotUtf8 => "uri-list is not UTF-8",
            Self::BadScheme => "uri-list entry is not a file URI",
            Self::RemoteHost => "file URI names a remote host",
            Self::RelativePath => "file URI has no absolute path",
            Self::BadEscape => "file URI has an invalid percent escape",
            Self::Nul => "file URI contains NUL",
            Self::NotAbsolute => "file URI path is not absolute",
            Self::Fragment => "file URI has a query or fragment",
            Self::LineTooLong => "uri-list line is too long",
        })
    }
}

#[derive(Debug)]
pub(super) enum LocalFileError {
    Uri(UriListError),
    NoFiles,
    TooManyFiles,
    TooLarge,
}

impl fmt::Display for LocalFileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uri(err) => write!(formatter, "invalid uri-list: {err}"),
            Self::NoFiles => formatter.write_str("uri-list has no readable regular files"),
            Self::TooManyFiles => formatter.write_str("uri-list has too many files"),
            Self::TooLarge => formatter.write_str("uri-list files exceed the clipboard size cap"),
        }
    }
}

/// Parse `text/uri-list` lines into local paths. Comment, empty, and CRLF
/// lines are accepted; non-local, relative, and malformed URIs are rejected.
pub(super) fn parse_uri_list(data: &[u8]) -> Result<Vec<PathBuf>, UriListError> {
    let text = std::str::from_utf8(data).map_err(|_| UriListError::NotUtf8)?;
    let mut paths = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line).trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.len() > MAX_URI_LINE {
            return Err(UriListError::LineTooLong);
        }
        paths.push(file_uri_to_path(line)?);
    }
    Ok(paths)
}

fn file_uri_to_path(line: &str) -> Result<PathBuf, UriListError> {
    let Some(prefix) = line.get(..7) else {
        return Err(UriListError::BadScheme);
    };
    if !prefix.eq_ignore_ascii_case("file://") {
        return Err(UriListError::BadScheme);
    }
    let rest = &line[7..];
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => return Err(UriListError::RelativePath),
    };
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return Err(UriListError::RemoteHost);
    }
    if path.contains('#') || path.contains('?') {
        return Err(UriListError::Fragment);
    }
    let decoded = percent_decode(path)?;
    if decoded.contains(&0) {
        return Err(UriListError::Nul);
    }
    let text = String::from_utf8(decoded).map_err(|_| UriListError::NotUtf8)?;
    if !text.starts_with('/') {
        return Err(UriListError::NotAbsolute);
    }
    Ok(PathBuf::from(text))
}

fn percent_decode(input: &str) -> Result<Vec<u8>, UriListError> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err(UriListError::BadEscape);
            }
            let high = hex_value(bytes[index + 1]).ok_or(UriListError::BadEscape)?;
            let low = hex_value(bytes[index + 2]).ok_or(UriListError::BadEscape)?;
            decoded.push(high * 16 + low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Ok(decoded)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[derive(Debug)]
pub(super) struct LocalFileData {
    pub(super) name: String,
    pub(super) data: Vec<u8>,
}

#[derive(Debug)]
pub(super) struct LocalFiles {
    pub(super) files: Vec<LocalFileData>,
    pub(super) skipped: usize,
}

/// Read regular files named by a local uri-list.
/// Only absolute paths without `.`/`..` components are considered, the final
/// component is opened with `O_NOFOLLOW`, and non-regular entries are skipped.
/// The total content is capped at [`CLIPBOARD_MAX_BYTES`].
pub(super) fn collect_local_files(uri_list: &[u8]) -> Result<LocalFiles, LocalFileError> {
    let paths = parse_uri_list(uri_list).map_err(LocalFileError::Uri)?;
    let mut used_names = HashSet::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut files = Vec::new();
    let mut skipped = 0usize;
    let mut total = 0usize;

    for path in paths {
        if files.len() >= MAX_CLIPBOARD_FILES {
            return Err(LocalFileError::TooManyFiles);
        }
        if !path.is_absolute()
            || path
                .components()
                .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
        {
            skipped += 1;
            continue;
        }
        let Some(parent) = path.parent() else {
            skipped += 1;
            continue;
        };
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            skipped += 1;
            continue;
        };
        let canonical_parent = match fs::canonicalize(parent) {
            Ok(parent) => parent,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        // Resolve to a direct child of the canonical parent: the file cannot
        // escape through `..` or a symlinked final component.
        let candidate = canonical_parent.join(file_name);
        let metadata = match fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        if !metadata.file_type().is_file() {
            skipped += 1;
            continue;
        }
        if !seen_paths.insert(candidate.clone()) {
            skipped += 1;
            continue;
        }
        let sanitized = match sanitize_file_name(file_name) {
            Ok(name) => name.to_owned(),
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let fd = match open_nofollow(
            &candidate,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let file = File::from(fd);
        let file_meta = match file.metadata() {
            Ok(metadata) => metadata,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        if !file_meta.is_file() {
            skipped += 1;
            continue;
        }
        let file_len = usize::try_from(file_meta.len()).map_err(|_| LocalFileError::TooLarge)?;
        let remaining = CLIPBOARD_MAX_BYTES - total;
        let limit = file_len.min(remaining);
        let mut data = Vec::new();
        match file.take(limit as u64 + 1).read_to_end(&mut data) {
            Ok(_) => {}
            Err(_) => {
                skipped += 1;
                continue;
            }
        }
        if data.len() > limit {
            if limit >= remaining {
                return Err(LocalFileError::TooLarge);
            }
            // The file changed while being read; skip it rather than send a
            // truncated copy.
            skipped += 1;
            continue;
        }
        total += data.len();
        files.push(LocalFileData {
            name: unique_file_name(&sanitized, &mut used_names),
            data,
        });
    }

    if files.is_empty() {
        return Err(LocalFileError::NoFiles);
    }
    Ok(LocalFiles { files, skipped })
}

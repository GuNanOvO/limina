//! Remote clipboard transfer assembly and received-file materialization.
//! Offers are validated before admission, chunks are assembled in memory under
//! the offset/size/time caps, and completed payloads are hash-verified before
//! they are written below the runtime directory with flat, sanitized names.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use limina_proto::{
    CLIPBOARD_CHUNK_BYTES, CLIPBOARD_ECHO_TTL, CLIPBOARD_MAX_BYTES, ClipboardChunk, ClipboardFile,
    ClipboardKind, ClipboardMessage, ClipboardOffer,
};

use super::protocol::{
    IMAGE_MIME, NameError, URI_LIST_MIME, is_text_mime, mime_base, offer_is_sensitive,
    sanitize_file_name, sha256,
};

pub(super) const MAX_PENDING_TRANSFERS: usize = 8;
pub(super) const TRANSFER_TTL: Duration = Duration::from_secs(30);
pub(super) const RECENT_CAPACITY: usize = 64;
pub(super) const MAX_RECEIVED_DIRS: usize = 4;
const MAX_RECEIVED_BYTES: u64 = 32 * 1024 * 1024;

// Remote transfer assembly
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AssemblyError {
    InvalidOffer,
    Sensitive,
    Unsupported,
    Duplicate,
    Capacity,
    Expired,
    Unknown,
    BadOffset,
    TooLarge,
    Incomplete,
    HashMismatch,
}

impl fmt::Display for AssemblyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidOffer => "invalid clipboard offer",
            Self::Sensitive => "sensitive clipboard offer",
            Self::Unsupported => "unsupported clipboard offer",
            Self::Duplicate => "duplicate clipboard transfer id",
            Self::Capacity => "too many clipboard transfers",
            Self::Expired => "clipboard transfer expired",
            Self::Unknown => "unknown clipboard transfer",
            Self::BadOffset => "clipboard chunk offset out of order",
            Self::TooLarge => "clipboard payload exceeds the size cap",
            Self::Incomplete => "clipboard transfer ended early",
            Self::HashMismatch => "clipboard payload hash mismatch",
        })
    }
}

fn files_total(files: &[ClipboardFile]) -> Option<u64> {
    files
        .iter()
        .try_fold(0u64, |total, file| total.checked_add(file.size))
}

fn files_are_safe(files: &[ClipboardFile]) -> bool {
    files
        .iter()
        .all(|file| sanitize_file_name(&file.name).is_ok())
}

pub(super) fn remote_offer_supported(offer: &ClipboardOffer) -> bool {
    match offer.kind {
        ClipboardKind::Text => is_text_mime(&offer.mime),
        ClipboardKind::Image => mime_base(&offer.mime).eq_ignore_ascii_case(IMAGE_MIME),
        ClipboardKind::Files => {
            mime_base(&offer.mime).eq_ignore_ascii_case(URI_LIST_MIME)
                && !offer.files.is_empty()
                && files_are_safe(&offer.files)
                && files_total(&offer.files) == Some(u64::from(offer.total))
        }
    }
}

#[derive(Debug)]
struct PendingTransfer {
    pub(super) offer: ClipboardOffer,
    pub(super) data: Vec<u8>,
    deadline: Instant,
}

#[derive(Debug)]
pub(super) struct ReadyTransfer {
    pub(super) offer: ClipboardOffer,
    pub(super) data: Vec<u8>,
}

#[derive(Debug, Default)]
pub(super) struct Assembler {
    transfers: HashMap<[u8; 16], PendingTransfer>,
}

impl Assembler {
    pub(super) fn begin(
        &mut self,
        offer: ClipboardOffer,
        now: Instant,
    ) -> Result<(), AssemblyError> {
        if offer_is_sensitive(&offer) {
            return Err(AssemblyError::Sensitive);
        }
        if !ClipboardMessage::Offer(offer.clone()).validate() {
            return Err(AssemblyError::InvalidOffer);
        }
        if !remote_offer_supported(&offer) {
            return Err(AssemblyError::Unsupported);
        }
        if self.transfers.contains_key(&offer.transfer_id) {
            return Err(AssemblyError::Duplicate);
        }
        if self.transfers.len() >= MAX_PENDING_TRANSFERS {
            return Err(AssemblyError::Capacity);
        }
        self.transfers.insert(
            offer.transfer_id,
            PendingTransfer {
                offer,
                data: Vec::new(),
                deadline: now + TRANSFER_TTL,
            },
        );
        Ok(())
    }

    pub(super) fn push(
        &mut self,
        chunk: ClipboardChunk,
        now: Instant,
    ) -> Result<(), AssemblyError> {
        let pending = self
            .transfers
            .get_mut(&chunk.transfer_id)
            .ok_or(AssemblyError::Unknown)?;
        if now > pending.deadline {
            self.transfers.remove(&chunk.transfer_id);
            return Err(AssemblyError::Expired);
        }
        if chunk.data.is_empty() || chunk.data.len() > CLIPBOARD_CHUNK_BYTES {
            self.transfers.remove(&chunk.transfer_id);
            return Err(AssemblyError::TooLarge);
        }
        if chunk.offset as usize != pending.data.len() {
            self.transfers.remove(&chunk.transfer_id);
            return Err(AssemblyError::BadOffset);
        }
        let next = pending
            .data
            .len()
            .checked_add(chunk.data.len())
            .filter(|next| *next <= pending.offer.total as usize)
            .filter(|next| *next <= CLIPBOARD_MAX_BYTES)
            .ok_or(AssemblyError::TooLarge)?;
        pending.data.reserve(next - pending.data.len());
        pending.data.extend_from_slice(&chunk.data);
        Ok(())
    }

    pub(super) fn finish(
        &mut self,
        transfer_id: [u8; 16],
        now: Instant,
    ) -> Result<ReadyTransfer, AssemblyError> {
        let pending = self
            .transfers
            .remove(&transfer_id)
            .ok_or(AssemblyError::Unknown)?;
        if now > pending.deadline {
            return Err(AssemblyError::Expired);
        }
        if pending.data.len() != pending.offer.total as usize {
            return Err(AssemblyError::Incomplete);
        }
        if sha256(&pending.data) != pending.offer.sha256 {
            return Err(AssemblyError::HashMismatch);
        }
        Ok(ReadyTransfer {
            offer: pending.offer,
            data: pending.data,
        })
    }

    pub(super) fn cancel(&mut self, transfer_id: [u8; 16]) {
        self.transfers.remove(&transfer_id);
    }

    pub(super) fn expire(&mut self, now: Instant) -> Vec<[u8; 16]> {
        let expired: Vec<[u8; 16]> = self
            .transfers
            .iter()
            .filter(|(_, pending)| now > pending.deadline)
            .map(|(id, _)| *id)
            .collect();
        for id in &expired {
            self.transfers.remove(id);
        }
        expired
    }
}

const HASH_LATCH_CAPACITY: usize = 16;

/// Bounded recent-hash latch used for short-lived clipboard echo suppression.
#[derive(Debug, Default)]
pub(super) struct HashLatch {
    recent: VecDeque<([u8; 32], Instant)>,
}

impl HashLatch {
    pub(super) fn contains_at(&self, hash: [u8; 32], now: Instant) -> bool {
        self.recent
            .iter()
            .any(|(seen, expires_at)| *seen == hash && now <= *expires_at)
    }

    pub(super) fn mark_at(&mut self, hash: [u8; 32], now: Instant) {
        self.recent.retain(|(_, expires_at)| now <= *expires_at);
        if let Some(index) = self.recent.iter().position(|(seen, _)| *seen == hash) {
            self.recent.remove(index);
        }
        while self.recent.len() >= HASH_LATCH_CAPACITY {
            self.recent.pop_front();
        }
        self.recent.push_back((hash, now + CLIPBOARD_ECHO_TTL));
    }
}

/// Small bounded ring used to ignore recently applied transfer ids.
#[derive(Debug)]
pub(super) struct Recent<T: Copy + PartialEq> {
    items: VecDeque<T>,
    capacity: usize,
}

impl<T: Copy + PartialEq> Recent<T> {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            items: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub(super) fn contains(&self, item: T) -> bool {
        self.items.iter().any(|seen| *seen == item)
    }

    pub(super) fn mark(&mut self, item: T) {
        if self.contains(item) {
            return;
        }
        if self.items.len() >= self.capacity {
            self.items.pop_front();
        }
        self.items.push_back(item);
    }
}

// ---------------------------------------------------------------------------
// File materialization
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub(super) enum FileWriteError {
    NoFiles,
    AlreadyExists,
    SizeMismatch,
    Name(NameError),
    NotUtf8,
    NotAbsolute,
    Io(io::Error),
}

impl fmt::Display for FileWriteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoFiles => formatter.write_str("clipboard file transfer has no files"),
            Self::AlreadyExists => {
                formatter.write_str("clipboard transfer directory already exists")
            }
            Self::SizeMismatch => formatter.write_str("clipboard file sizes do not match payload"),
            Self::Name(err) => write!(formatter, "unsafe file name: {err}"),
            Self::NotUtf8 => formatter.write_str("clipboard path is not UTF-8"),
            Self::NotAbsolute => formatter.write_str("clipboard path is not absolute"),
            Self::Io(err) => write!(formatter, "clipboard file I/O failed: {err}"),
        }
    }
}

impl From<io::Error> for FileWriteError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

pub(super) fn hex_id(id: [u8; 16]) -> String {
    let mut out = String::with_capacity(32);
    for byte in id {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(super) fn file_slices<'a>(
    data: &'a [u8],
    files: &'a [ClipboardFile],
) -> Result<Vec<(&'a str, &'a [u8])>, FileWriteError> {
    let expected = files_total(files).ok_or(FileWriteError::SizeMismatch)?;
    if expected != data.len() as u64 {
        return Err(FileWriteError::SizeMismatch);
    }
    let mut offset = 0usize;
    let mut slices = Vec::with_capacity(files.len());
    for file in files {
        let size = usize::try_from(file.size).map_err(|_| FileWriteError::SizeMismatch)?;
        let end = offset
            .checked_add(size)
            .filter(|end| *end <= data.len())
            .ok_or(FileWriteError::SizeMismatch)?;
        slices.push((file.name.as_str(), &data[offset..end]));
        offset = end;
    }
    if offset != data.len() {
        return Err(FileWriteError::SizeMismatch);
    }
    Ok(slices)
}

/// Write a single flat file below `dir` without following an existing symlink.
pub(super) fn write_private_file(
    dir: &Path,
    name: &str,
    data: &[u8],
) -> Result<PathBuf, FileWriteError> {
    let name = sanitize_file_name(name).map_err(FileWriteError::Name)?;
    let path = dir.join(name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|err| {
            if err.kind() == io::ErrorKind::AlreadyExists {
                FileWriteError::AlreadyExists
            } else {
                FileWriteError::Io(err)
            }
        })?;
    file.write_all(data)?;
    let permissions = fs::Permissions::from_mode(0o600);
    fs::set_permissions(&path, permissions)?;
    Ok(path)
}

/// Bound the runtime-directory cache. A paired peer can send many valid file
/// clips; keep only recent transfer directories and a total byte budget.
pub(super) fn prune_received_dirs(root: &Path) -> io::Result<()> {
    let mut entries = Vec::new();
    let mut total = 0u64;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if !metadata.is_dir() {
            continue;
        }
        let mut size = 0u64;
        if let Ok(children) = fs::read_dir(&path) {
            for child in children.flatten() {
                if let Ok(meta) = fs::symlink_metadata(child.path()) {
                    if meta.is_file() {
                        size = size.saturating_add(meta.len());
                    }
                }
            }
        }
        total = total.saturating_add(size);
        let modified = metadata
            .modified()
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        entries.push((modified, path, size));
    }
    entries.sort_by_key(|(modified, _, _)| *modified);
    let retain_floor = CLIPBOARD_MAX_BYTES as u64;
    for (_, path, size) in entries {
        let count = fs::read_dir(root)?.filter_map(Result::ok).count();
        if count < MAX_RECEIVED_DIRS && total <= MAX_RECEIVED_BYTES.saturating_sub(retain_floor) {
            break;
        }
        if fs::remove_dir_all(&path).is_ok() {
            total = total.saturating_sub(size);
        }
    }
    Ok(())
}

/// Materialize a verified remote file transfer under the runtime directory.
pub(super) fn write_received_files(
    root: &Path,
    offer: &ClipboardOffer,
    data: &[u8],
) -> Result<Vec<PathBuf>, FileWriteError> {
    if offer.files.is_empty() {
        return Err(FileWriteError::NoFiles);
    }
    fs::create_dir_all(root)?;
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    let _ = prune_received_dirs(root);
    let dir = root.join(hex_id(offer.transfer_id));
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            return Err(FileWriteError::AlreadyExists);
        }
        Err(err) => return Err(FileWriteError::Io(err)),
    }
    let result = (|| {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let slices = file_slices(data, &offer.files)?;
        let mut paths = Vec::with_capacity(slices.len());
        for (name, bytes) in slices {
            paths.push(write_private_file(&dir, name, bytes)?);
        }
        Ok(paths)
    })();
    if result.is_err() {
        // A half-written transfer must never be published.
        let _ = fs::remove_dir_all(&dir);
    }
    result
}

/// Percent-encode an absolute path for a `text/uri-list` payload.
pub(super) fn encode_uri_list(paths: &[PathBuf]) -> Result<Vec<u8>, FileWriteError> {
    if paths.is_empty() {
        return Err(FileWriteError::NoFiles);
    }
    let mut out = String::new();
    for path in paths {
        let text = path.to_str().ok_or(FileWriteError::NotUtf8)?;
        if !text.starts_with('/') {
            return Err(FileWriteError::NotAbsolute);
        }
        out.push_str("file://");
        for byte in text.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
                out.push(byte as char);
            } else {
                let _ = write!(out, "%{byte:02X}");
            }
        }
        out.push_str("\r\n");
    }
    Ok(out.into_bytes())
}

//! Safe user-space export of a staged file offer into a caller-supplied
//! downloads root.
//!
//! Staging is never mutated or deleted during export. Call
//! [`cleanup_received_offer`] after a successful export when the caller owns
//! the managed cache lifecycle.
//!
//! On Unix every source and destination path is resolved fd-relative with
//! `O_NOFOLLOW`. On Windows reparse points are rejected at every component;
//! callers must still supply roots whose ancestry is ACL-restricted to the
//! current user (the same constraint as `fs_safe`).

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

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use limina_proto::wire::{BulkEntry, BulkEntryKind, BulkManifest};

use crate::cache;
use crate::file_transfer::{ReceivedFileOffer, available_space, disk_space_sufficient};
use crate::fs_safe;

#[cfg(unix)]
use crate::fs_safe::OpenError;
#[cfg(not(unix))]
use std::time::{Duration, UNIX_EPOCH};

/// Maximum number of duplicate-name candidates tried before giving up.
pub const MAX_DUPLICATE_ATTEMPTS: usize = 10_000;

const COPY_BUFFER_BYTES: usize = 64 * 1024;

/// Options controlling one staged-offer export.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExportOptions<'a> {
    /// Optional expected BLAKE3 digests aligned with `manifest.entries`.
    /// Directory entries use `None`. `export_received_offer` requires complete
    /// file digests; lower-level staged exports may omit them.
    pub expected_digests: Option<&'a [Option<[u8; 32]>]>,
    /// Optional injectable available-byte override used by tests and callers
    /// that already measured the destination volume.
    pub available_bytes: Option<u64>,
    /// Optional cooperative cancellation flag checked between copy chunks.
    pub cancel: Option<&'a AtomicBool>,
}

/// Summary of a successful export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportReport {
    /// Exported top-level paths in manifest order.
    pub paths: Vec<PathBuf>,
    /// Sum of file sizes from the manifest.
    pub total_bytes: u64,
}

/// Error returned by the safe exporter.
#[derive(Debug)]
pub enum ExportError {
    InvalidManifest(&'static str),
    UnsafePath(&'static str),
    InsufficientSpace { needed: u64, available: u64 },
    SizeMismatch { path: String },
    DigestMismatch { path: String },
    DuplicateLimit { name: String },
    Cancelled,
    Io(io::Error),
}

impl fmt::Display for ExportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidManifest(detail) => write!(formatter, "invalid file manifest: {detail}"),
            Self::UnsafePath(detail) => write!(formatter, "unsafe export path: {detail}"),
            Self::InsufficientSpace { needed, available } => write!(
                formatter,
                "not enough free disk space: need {needed} bytes (including reserve), have {available}"
            ),
            Self::SizeMismatch { path } => write!(formatter, "staged file size mismatch: {path}"),
            Self::DigestMismatch { path } => {
                write!(formatter, "staged file digest mismatch: {path}")
            }
            Self::DuplicateLimit { name } => {
                write!(
                    formatter,
                    "too many duplicate destination names for: {name}"
                )
            }
            Self::Cancelled => write!(formatter, "file export cancelled"),
            Self::Io(err) => write!(formatter, "file export I/O failed: {err}"),
        }
    }
}

impl std::error::Error for ExportError {}

impl From<io::Error> for ExportError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Export the staged tree from `received.directory` into `downloads_root`.
/// Every staged file is verified against the digest recorded during receive.
/// Staging is read-only and remains intact; call [`cleanup_received_offer`]
/// after success if the caller owns cleanup.
pub fn export_received_offer(
    received: &ReceivedFileOffer,
    downloads_root: &Path,
) -> Result<ExportReport, ExportError> {
    export_received_offer_with_options(received, downloads_root, ExportOptions::default())
}

/// Export `received` with explicit options such as an expected BLAKE3 digest
/// override or an injectable available-space value. Every file entry must have
/// a digest, whether taken from `received.digests` or supplied in `options`.
pub fn export_received_offer_with_options(
    received: &ReceivedFileOffer,
    downloads_root: &Path,
    options: ExportOptions<'_>,
) -> Result<ExportReport, ExportError> {
    let expected = options
        .expected_digests
        .unwrap_or(received.digests.as_slice());
    validate_complete_file_digests(&received.manifest, expected)?;
    let effective = ExportOptions {
        expected_digests: Some(expected),
        available_bytes: options.available_bytes,
        cancel: options.cancel,
    };
    export_staged_offer(
        &received.directory,
        &received.manifest,
        downloads_root,
        effective,
    )
}

/// Export a staged manifest tree into `downloads_root`, preserving top-level
/// names with race-safe duplicate suffixes (`name (1)`, `name (2)`, ...).
pub fn export_staged_offer(
    staging_root: &Path,
    manifest: &BulkManifest,
    downloads_root: &Path,
    options: ExportOptions<'_>,
) -> Result<ExportReport, ExportError> {
    if export_cancelled(options.cancel) {
        return Err(ExportError::Cancelled);
    }
    let total_bytes = validate_manifest(manifest, options.expected_digests)?;
    let staging = StagingRoot::open(staging_root)?;
    if let Some(available) = options.available_bytes
        && !disk_space_sufficient(available, total_bytes)
    {
        return Err(ExportError::InsufficientSpace {
            needed: total_bytes,
            available,
        });
    }
    let root = ExportRoot::ensure(downloads_root)?;
    if options.available_bytes.is_none() {
        let available = available_space(downloads_root)?;
        if !disk_space_sufficient(available, total_bytes) {
            return Err(ExportError::InsufficientSpace {
                needed: total_bytes,
                available,
            });
        }
    }

    let mut top_targets: HashMap<String, String> = HashMap::new();
    let mut created_top_levels: Vec<PathBuf> = Vec::new();
    let mut report_paths: Vec<PathBuf> = Vec::new();
    let mut dir_targets: Vec<(String, i64)> = Vec::new();

    let result = (|| -> Result<(), ExportError> {
        for (index, entry) in manifest.entries.iter().enumerate() {
            if export_cancelled(options.cancel) {
                return Err(ExportError::Cancelled);
            }
            let (top, rest) = match entry.rel_path.split_once('/') {
                Some((top, rest)) => (top, Some(rest)),
                None => (entry.rel_path.as_str(), None),
            };
            if let Some(rest) = rest {
                let Some(top_target) = top_targets.get(top) else {
                    return Err(ExportError::InvalidManifest(
                        "manifest entry is missing its top-level ancestor",
                    ));
                };
                let target_rel = format!("{top_target}/{rest}");
                match entry.entry_kind {
                    BulkEntryKind::Dir => {
                        staging.verify_dir(&entry.rel_path)?;
                        root.create_relative_dir(&target_rel)?;
                        dir_targets.push((target_rel, entry.mtime_unix));
                    }
                    BulkEntryKind::File => {
                        let (mut source_file, source_len) =
                            staging.open_regular(&entry.rel_path)?;
                        if source_len != entry.size {
                            return Err(ExportError::SizeMismatch {
                                path: entry.rel_path.clone(),
                            });
                        }
                        let mut destination = root.create_relative_file(&target_rel)?;
                        let digest = expected_digest(&options, index);
                        copy_and_verify(
                            &mut source_file,
                            &mut destination,
                            entry.size,
                            digest,
                            &entry.rel_path,
                            options.cancel,
                        )?;
                        apply_file_metadata(&destination, entry)?;
                    }
                }
                continue;
            }
            match entry.entry_kind {
                BulkEntryKind::Dir => {
                    staging.verify_dir(&entry.rel_path)?;
                    let (name, path) = root.allocate_top_dir(top)?;
                    top_targets.insert(top.to_owned(), name.clone());
                    created_top_levels.push(path.clone());
                    report_paths.push(path);
                    dir_targets.push((name, entry.mtime_unix));
                }
                BulkEntryKind::File => {
                    let (mut source_file, source_len) = staging.open_regular(&entry.rel_path)?;
                    if source_len != entry.size {
                        return Err(ExportError::SizeMismatch {
                            path: entry.rel_path.clone(),
                        });
                    }
                    let (name, path, mut destination) = root.allocate_top_file(top)?;
                    top_targets.insert(top.to_owned(), name);
                    created_top_levels.push(path.clone());
                    report_paths.push(path);
                    let digest = expected_digest(&options, index);
                    copy_and_verify(
                        &mut source_file,
                        &mut destination,
                        entry.size,
                        digest,
                        &entry.rel_path,
                        options.cancel,
                    )?;
                    apply_file_metadata(&destination, entry)?;
                }
            }
        }
        for (relative, mtime_unix) in dir_targets.iter().rev() {
            root.set_dir_metadata(relative, *mtime_unix)?;
        }
        Ok(())
    })();

    match result {
        Ok(()) => {
            fs_safe::apply_mark_of_the_web(&report_paths);
            Ok(ExportReport {
                paths: report_paths,
                total_bytes,
            })
        }
        Err(err) => {
            rollback(&created_top_levels);
            Err(err)
        }
    }
}

/// Safely remove the managed staging directory and any leftover `.partial`
/// sibling for a received offer. The staging path must match the managed
/// cache layout for `received.offer_id`; nothing is deleted if it does not.
/// Call only after a successful export.
pub fn cleanup_received_offer(received: &ReceivedFileOffer) -> io::Result<()> {
    let cache_root = received.directory.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "staged offer directory has no cache root",
        )
    })?;
    if received.directory != cache::offer_dir(cache_root, &received.offer_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "staged offer directory does not match the cache layout",
        ));
    }
    let metadata = match fs::symlink_metadata(&received.directory) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if fs_safe::is_link_or_reparse(&metadata) || !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "staged offer directory is not a real directory",
        ));
    }
    let cache_metadata = fs::symlink_metadata(cache_root)?;
    if fs_safe::is_link_or_reparse(&cache_metadata) || !cache_metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cache root is not a real directory",
        ));
    }
    remove_managed_offer_parts(cache_root, &received.offer_id)
}

#[cfg(unix)]
fn remove_managed_offer_parts(cache_root: &Path, offer_id: &[u8; 16]) -> io::Result<()> {
    let partial_name = cache::partial_offer_dir_name(offer_id);
    match remove_receive_tree(cache_root, &partial_name) {
        Ok(()) | Err(OpenError::Symlink) => {}
        Err(err) => return Err(open_error_to_io(err)),
    }
    remove_receive_tree(cache_root, &cache::offer_dir_name(offer_id)).map_err(open_error_to_io)
}

#[cfg(unix)]
fn remove_receive_tree(cache_root: &Path, name: &str) -> Result<(), OpenError> {
    fs_safe::remove_receive_dir_all(cache_root, name)
}

#[cfg(unix)]
fn open_error_to_io(err: OpenError) -> io::Error {
    match err {
        OpenError::Io(err) => err,
        other @ (OpenError::Path(_) | OpenError::NotRegular | OpenError::Symlink) => {
            io::Error::new(io::ErrorKind::InvalidInput, other.to_string())
        }
    }
}

#[cfg(not(unix))]
fn remove_managed_offer_parts(cache_root: &Path, offer_id: &[u8; 16]) -> io::Result<()> {
    cache::remove_offer_parts_in(cache_root, offer_id)?;
    let directory = cache::offer_dir(cache_root, offer_id);
    let metadata = match fs::symlink_metadata(&directory) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if fs_safe::is_link_or_reparse(&metadata) || !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "staged offer directory is not a real directory",
        ));
    }
    fs::remove_dir_all(directory)
}

fn validate_complete_file_digests(
    manifest: &BulkManifest,
    expected_digests: &[Option<[u8; 32]>],
) -> Result<(), ExportError> {
    if expected_digests.len() != manifest.entries.len() {
        return Err(ExportError::InvalidManifest(
            "expected digest table length mismatch",
        ));
    }
    for (entry, digest) in manifest.entries.iter().zip(expected_digests) {
        if entry.entry_kind == BulkEntryKind::File && digest.is_none() {
            return Err(ExportError::InvalidManifest(
                "missing expected digest for file",
            ));
        }
    }
    Ok(())
}

fn validate_manifest(
    manifest: &BulkManifest,
    expected_digests: Option<&[Option<[u8; 32]>]>,
) -> Result<u64, ExportError> {
    if manifest.entries.is_empty() {
        return Err(ExportError::InvalidManifest("manifest has no entries"));
    }
    if let Some(digests) = expected_digests
        && digests.len() != manifest.entries.len()
    {
        return Err(ExportError::InvalidManifest(
            "expected digest table length mismatch",
        ));
    }
    let total_bytes = fs_safe::manifest_total_bytes(manifest)
        .ok_or(ExportError::InvalidManifest("manifest total overflow"))?;
    fs_safe::validate_received_manifest(manifest, total_bytes)
        .map_err(ExportError::InvalidManifest)?;
    Ok(total_bytes)
}

fn expected_digest(options: &ExportOptions<'_>, index: usize) -> Option<[u8; 32]> {
    options
        .expected_digests
        .and_then(|digests| digests.get(index).copied().flatten())
}

fn candidate_name(base: &str, attempt: usize) -> String {
    if attempt == 0 {
        return base.to_owned();
    }
    let suffix = format!(" ({attempt})");
    let max_base = fs_safe::MAX_COMPONENT_BYTES.saturating_sub(suffix.len());
    let mut prefix = String::with_capacity(max_base);
    for character in base.chars() {
        if prefix.len() + character.len_utf8() > max_base {
            break;
        }
        prefix.push(character);
    }
    while prefix.ends_with(' ') || prefix.ends_with('.') {
        prefix.pop();
    }
    format!("{prefix}{suffix}")
}

fn export_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

fn copy_and_verify(
    source: &mut File,
    destination: &mut File,
    expected_size: u64,
    expected_digest: Option<[u8; 32]>,
    relative_path: &str,
    cancel: Option<&AtomicBool>,
) -> Result<(), ExportError> {
    let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
    let mut hasher = blake3::Hasher::new();
    let mut copied = 0u64;
    loop {
        if export_cancelled(cancel) {
            return Err(ExportError::Cancelled);
        }
        let read = source.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let read = u64::try_from(read)
            .map_err(|_| ExportError::Io(io::Error::other("copy read length overflow")))?;
        let next = copied.checked_add(read).ok_or(ExportError::SizeMismatch {
            path: relative_path.to_owned(),
        })?;
        if next > expected_size {
            return Err(ExportError::SizeMismatch {
                path: relative_path.to_owned(),
            });
        }
        let read = usize::try_from(read)
            .map_err(|_| ExportError::Io(io::Error::other("copy read length overflow")))?;
        let Some(chunk) = buffer.get(..read) else {
            return Err(ExportError::Io(io::Error::other("copy buffer overflow")));
        };
        destination.write_all(chunk)?;
        hasher.update(chunk);
        copied = next;
    }
    if copied != expected_size {
        return Err(ExportError::SizeMismatch {
            path: relative_path.to_owned(),
        });
    }
    if let Some(expected) = expected_digest
        && *hasher.finalize().as_bytes() != expected
    {
        return Err(ExportError::DigestMismatch {
            path: relative_path.to_owned(),
        });
    }
    destination.flush()?;
    Ok(())
}

#[cfg(not(unix))]
fn set_directory_modified_best_effort(path: &Path, modified: std::time::SystemTime) {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let mut options = fs::OpenOptions::new();
        options
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
        let Ok(file) = options.open(path) else {
            return;
        };
        let Ok(metadata) = file.metadata() else {
            return;
        };
        if !metadata.is_dir() || fs_safe::is_link_or_reparse(&metadata) {
            return;
        }
        let _ = file.set_modified(modified);
    }
    #[cfg(not(windows))]
    {
        let _ = (path, modified);
    }
}

fn apply_file_metadata(file: &File, entry: &BulkEntry) -> Result<(), ExportError> {
    #[cfg(unix)]
    {
        fs_safe::set_file_metadata(file, entry.mtime_unix, entry.executable)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        if entry.mtime_unix >= 0 {
            let seconds = u64::try_from(entry.mtime_unix).unwrap_or(0);
            let modified = UNIX_EPOCH
                .checked_add(Duration::from_secs(seconds))
                .unwrap_or(UNIX_EPOCH);
            let _ = file.set_modified(modified);
        }
        let _ = entry.executable;
        Ok(())
    }
}

fn rollback(paths: &[PathBuf]) {
    for path in paths.iter().rev() {
        remove_created(path);
    }
}

fn remove_created(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if fs_safe::is_link_or_reparse(&metadata) {
        return;
    }
    if metadata.is_dir() {
        let _ = fs::remove_dir_all(path);
    } else {
        let _ = fs::remove_file(path);
    }
}

#[cfg(unix)]
fn map_open_error(err: OpenError) -> ExportError {
    match err {
        OpenError::Path(_) | OpenError::NotRegular | OpenError::Symlink => {
            ExportError::UnsafePath("unsafe filesystem path")
        }
        OpenError::Io(err) => ExportError::Io(err),
    }
}

#[cfg(unix)]
fn is_already_exists(err: &OpenError) -> bool {
    matches!(err, OpenError::Io(err) if err.kind() == io::ErrorKind::AlreadyExists)
}

struct ExportRoot {
    path: PathBuf,
    #[cfg(unix)]
    dir: File,
}

#[cfg(unix)]
impl ExportRoot {
    fn ensure(path: &Path) -> Result<Self, ExportError> {
        let dir = fs_safe::ensure_dir_all_no_follow(path).map_err(map_open_error)?;
        Ok(Self {
            path: path.to_path_buf(),
            dir,
        })
    }

    fn allocate_top_dir(&self, base: &str) -> Result<(String, PathBuf), ExportError> {
        for attempt in 0..MAX_DUPLICATE_ATTEMPTS {
            let name = candidate_name(base, attempt);
            match fs_safe::create_dir_exclusive_in_root(&self.dir, &name) {
                Ok(_) => return Ok((name.clone(), self.path.join(name))),
                Err(err) if is_already_exists(&err) => {}
                Err(err) => return Err(map_open_error(err)),
            }
        }
        Err(ExportError::DuplicateLimit {
            name: base.to_owned(),
        })
    }

    fn allocate_top_file(&self, base: &str) -> Result<(String, PathBuf, File), ExportError> {
        for attempt in 0..MAX_DUPLICATE_ATTEMPTS {
            let name = candidate_name(base, attempt);
            match fs_safe::create_file_exclusive_in_root(&self.dir, &name) {
                Ok(file) => return Ok((name.clone(), self.path.join(name), file)),
                Err(err) if is_already_exists(&err) => {}
                Err(err) => return Err(map_open_error(err)),
            }
        }
        Err(ExportError::DuplicateLimit {
            name: base.to_owned(),
        })
    }

    fn create_relative_dir(&self, relative: &str) -> Result<(), ExportError> {
        let _dir =
            fs_safe::create_dir_exclusive_in_root(&self.dir, relative).map_err(map_open_error)?;
        Ok(())
    }

    fn create_relative_file(&self, relative: &str) -> Result<File, ExportError> {
        fs_safe::create_file_exclusive_in_root(&self.dir, relative).map_err(map_open_error)
    }

    fn set_dir_metadata(&self, relative: &str, mtime_unix: i64) -> Result<(), ExportError> {
        let dir =
            fs_safe::open_relative_dir_from_root(&self.dir, relative).map_err(map_open_error)?;
        fs_safe::set_dir_metadata(&dir, mtime_unix)?;
        Ok(())
    }
}

#[cfg(not(unix))]
impl ExportRoot {
    fn ensure(path: &Path) -> Result<Self, ExportError> {
        walk_real_dir_chain(path, true)?;
        Ok(Self {
            path: path.to_path_buf(),
        })
    }

    fn allocate_top_dir(&self, base: &str) -> Result<(String, PathBuf), ExportError> {
        for attempt in 0..MAX_DUPLICATE_ATTEMPTS {
            let name = candidate_name(base, attempt);
            let target = self.path.join(&name);
            match fs::create_dir(&target) {
                Ok(()) => {
                    let metadata = fs::symlink_metadata(&target)?;
                    if fs_safe::is_link_or_reparse(&metadata) || !metadata.is_dir() {
                        return Err(ExportError::UnsafePath(
                            "created download directory is not a real directory",
                        ));
                    }
                    return Ok((name, target));
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(ExportError::Io(err)),
            }
        }
        Err(ExportError::DuplicateLimit {
            name: base.to_owned(),
        })
    }

    fn allocate_top_file(&self, base: &str) -> Result<(String, PathBuf, File), ExportError> {
        for attempt in 0..MAX_DUPLICATE_ATTEMPTS {
            let name = candidate_name(base, attempt);
            match fs_safe::create_output_file_nofollow(&self.path, &name) {
                Ok(file) => return Ok((name.clone(), self.path.join(name), file)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(ExportError::Io(err)),
            }
        }
        Err(ExportError::DuplicateLimit {
            name: base.to_owned(),
        })
    }

    fn create_relative_dir(&self, relative: &str) -> Result<(), ExportError> {
        let path = fs_safe::ensure_relative_dir(&self.path, relative)?;
        let metadata = fs::symlink_metadata(&path)?;
        if fs_safe::is_link_or_reparse(&metadata) || !metadata.is_dir() {
            return Err(ExportError::UnsafePath(
                "download subdirectory is not a real directory",
            ));
        }
        Ok(())
    }

    fn create_relative_file(&self, relative: &str) -> Result<File, ExportError> {
        fs_safe::create_output_file_nofollow(&self.path, relative).map_err(ExportError::Io)
    }

    fn set_dir_metadata(&self, relative: &str, mtime_unix: i64) -> Result<(), ExportError> {
        if mtime_unix < 0 {
            return Ok(());
        }
        let Ok(path) = fs_safe::safe_join_relative(&self.path, relative) else {
            return Ok(());
        };
        let seconds = u64::try_from(mtime_unix).unwrap_or(0);
        let modified = UNIX_EPOCH
            .checked_add(Duration::from_secs(seconds))
            .unwrap_or(UNIX_EPOCH);
        set_directory_modified_best_effort(&path, modified);
        Ok(())
    }
}

struct StagingRoot {
    #[cfg(unix)]
    dir: File,
    #[cfg(not(unix))]
    path: PathBuf,
}

#[cfg(unix)]
impl StagingRoot {
    fn open(path: &Path) -> Result<Self, ExportError> {
        let dir = fs_safe::open_dir_no_follow(path).map_err(map_open_error)?;
        Ok(Self { dir })
    }

    fn open_regular(&self, relative: &str) -> Result<(File, u64), ExportError> {
        let safe = fs_safe::open_relative_regular_from_root(&self.dir, relative)
            .map_err(map_open_error)?;
        Ok((safe.file, safe.len))
    }

    fn verify_dir(&self, relative: &str) -> Result<(), ExportError> {
        let _dir =
            fs_safe::open_relative_dir_from_root(&self.dir, relative).map_err(map_open_error)?;
        Ok(())
    }
}

#[cfg(not(unix))]
impl StagingRoot {
    fn open(path: &Path) -> Result<Self, ExportError> {
        walk_real_dir_chain(path, false)?;
        Ok(Self {
            path: path.to_path_buf(),
        })
    }

    fn open_regular(&self, relative: &str) -> Result<(File, u64), ExportError> {
        verify_no_reparse_components(&self.path, relative)?;
        let path = fs_safe::safe_join_relative(&self.path, relative)?;
        let file = fs_safe::open_source_regular(&path)?;
        let len = file.metadata()?.len();
        Ok((file, len))
    }

    fn verify_dir(&self, relative: &str) -> Result<(), ExportError> {
        verify_no_reparse_components(&self.path, relative)?;
        let path = fs_safe::safe_join_relative(&self.path, relative)?;
        let metadata = fs::symlink_metadata(&path)?;
        if fs_safe::is_link_or_reparse(&metadata) || !metadata.is_dir() {
            return Err(ExportError::UnsafePath(
                "staged path is not a real directory",
            ));
        }
        Ok(())
    }
}

#[cfg(not(unix))]
fn walk_real_dir_chain(path: &Path, create: bool) -> Result<(), ExportError> {
    use std::path::Component;

    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            Component::RootDir => current.push(std::path::MAIN_SEPARATOR.to_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(ExportError::UnsafePath(
                    "download root cannot contain a parent component",
                ));
            }
            Component::Normal(part) => {
                current.push(part);
                match fs::symlink_metadata(&current) {
                    Ok(metadata) => {
                        if fs_safe::is_link_or_reparse(&metadata) || !metadata.is_dir() {
                            return Err(ExportError::UnsafePath(
                                "download root component is not a real directory",
                            ));
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        if !create {
                            return Err(ExportError::Io(err));
                        }
                        match fs::create_dir(&current) {
                            Ok(()) => {}
                            Err(create_err)
                                if create_err.kind() == io::ErrorKind::AlreadyExists => {}
                            Err(create_err) => return Err(ExportError::Io(create_err)),
                        }
                        let metadata = fs::symlink_metadata(&current)?;
                        if fs_safe::is_link_or_reparse(&metadata) || !metadata.is_dir() {
                            return Err(ExportError::UnsafePath(
                                "created download root component is not a real directory",
                            ));
                        }
                    }
                    Err(err) => return Err(ExportError::Io(err)),
                }
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn verify_no_reparse_components(root: &Path, relative: &str) -> Result<(), ExportError> {
    if !fs_safe::valid_relative_path(relative) {
        return Err(ExportError::UnsafePath("unsafe relative staging path"));
    }
    let mut current = root.to_path_buf();
    for component in relative.split('/') {
        current.push(component);
        let metadata = fs::symlink_metadata(&current)?;
        if fs_safe::is_link_or_reparse(&metadata) {
            return Err(ExportError::UnsafePath(
                "staging path contains a symlink or reparse point",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_transfer::ReceivedFileOffer;
    use limina_proto::wire::BulkEntry;

    fn dir_entry(rel_path: &str, mtime_unix: i64) -> BulkEntry {
        BulkEntry {
            rel_path: rel_path.to_owned(),
            entry_kind: BulkEntryKind::Dir,
            size: 0,
            mtime_unix,
            executable: false,
        }
    }

    fn file_entry(rel_path: &str, size: u64, mtime_unix: i64, executable: bool) -> BulkEntry {
        BulkEntry {
            rel_path: rel_path.to_owned(),
            entry_kind: BulkEntryKind::File,
            size,
            mtime_unix,
            executable,
        }
    }

    fn manifest(entries: Vec<BulkEntry>) -> BulkManifest {
        BulkManifest {
            offer_id: [0x44; 16],
            entries,
            skipped_symlinks: 0,
        }
    }

    fn write_staged(staging: &Path, relative: &str, bytes: &[u8]) {
        let path = staging.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("staging parent");
        }
        fs::write(path, bytes).expect("staging file");
    }

    fn digest(bytes: &[u8]) -> Option<[u8; 32]> {
        Some(*blake3::hash(bytes).as_bytes())
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(path).expect("mode meta").permissions().mode() & 0o777
    }

    #[cfg(unix)]
    fn mtime(path: &Path) -> u64 {
        fs::metadata(path)
            .expect("mtime meta")
            .modified()
            .expect("modified")
            .duration_since(std::time::UNIX_EPOCH)
            .expect("epoch")
            .as_secs()
    }

    #[test]
    fn exports_nested_tree_preserves_metadata_and_leaves_staging() {
        let temp = tempfile::tempdir().expect("tempdir");
        let staging = temp.path().join("staging");
        let downloads = temp.path().join("Downloads").join("Limina");
        write_staged(&staging, "folder/sub/a.txt", b"hello");
        write_staged(&staging, "folder/b.bin", b"bin");
        write_staged(&staging, "top.txt", b"hi");
        let entries = vec![
            dir_entry("folder", 100),
            dir_entry("folder/sub", 200),
            file_entry("folder/sub/a.txt", 5, 300, false),
            file_entry("folder/b.bin", 3, 400, true),
            file_entry("top.txt", 2, 500, false),
        ];
        let announce = manifest(entries);
        let digests = vec![None, None, digest(b"hello"), digest(b"bin"), digest(b"hi")];
        let report = export_staged_offer(
            &staging,
            &announce,
            &downloads,
            ExportOptions {
                expected_digests: Some(&digests),
                available_bytes: None,
                cancel: None,
            },
        )
        .expect("export");
        assert_eq!(
            report.paths,
            vec![downloads.join("folder"), downloads.join("top.txt")]
        );
        assert_eq!(report.total_bytes, 10);
        assert_eq!(
            fs::read(downloads.join("folder/sub/a.txt")).expect("a"),
            b"hello"
        );
        assert_eq!(fs::read(downloads.join("folder/b.bin")).expect("b"), b"bin");
        assert_eq!(fs::read(downloads.join("top.txt")).expect("top"), b"hi");
        assert_eq!(
            fs::read(staging.join("folder/sub/a.txt")).expect("staging retained"),
            b"hello"
        );
        #[cfg(unix)]
        {
            assert_eq!(mode(&downloads.join("folder/sub/a.txt")), 0o600);
            assert_eq!(mode(&downloads.join("folder/b.bin")), 0o700);
            assert_eq!(mode(&downloads.join("folder")), 0o700);
            assert_eq!(mtime(&downloads.join("folder/sub/a.txt")), 300);
            assert_eq!(mtime(&downloads.join("folder/b.bin")), 400);
            assert_eq!(mtime(&downloads.join("top.txt")), 500);
            assert_eq!(mtime(&downloads.join("folder/sub")), 200);
            assert_eq!(mtime(&downloads.join("folder")), 100);
        }
    }

    #[test]
    fn duplicate_names_retry_with_suffixes_and_keep_existing_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let staging = temp.path().join("staging");
        let downloads = temp.path().join("downloads");
        write_staged(&staging, "folder/a.txt", b"new nested");
        write_staged(&staging, "report.txt", b"new report");
        let announce = manifest(vec![
            dir_entry("folder", 1),
            file_entry("folder/a.txt", 10, 2, false),
            file_entry("report.txt", 10, 3, false),
        ]);
        fs::create_dir_all(downloads.join("folder (1)")).expect("existing dir 1");
        fs::create_dir_all(downloads.join("folder")).expect("existing dir 0");
        fs::write(downloads.join("report.txt"), b"keep").expect("existing file");
        fs::write(downloads.join("report.txt (1)"), b"keep1").expect("existing file 1");

        let report = export_staged_offer(&staging, &announce, &downloads, ExportOptions::default())
            .expect("export");
        assert_eq!(
            report.paths,
            vec![
                downloads.join("folder (2)"),
                downloads.join("report.txt (2)")
            ]
        );
        assert_eq!(
            fs::read(downloads.join("folder (2)/a.txt")).expect("nested"),
            b"new nested"
        );
        assert_eq!(
            fs::read(downloads.join("report.txt (2)")).expect("report"),
            b"new report"
        );
        assert_eq!(
            fs::read(downloads.join("report.txt")).expect("keep"),
            b"keep"
        );
        assert_eq!(
            fs::read(downloads.join("report.txt (1)")).expect("keep1"),
            b"keep1"
        );
    }

    #[test]
    fn invalid_manifest_paths_are_rejected_before_creating_destination() {
        let temp = tempfile::tempdir().expect("tempdir");
        let staging = temp.path().join("staging");
        fs::create_dir(&staging).expect("staging");
        let downloads = temp.path().join("downloads");
        for bad in ["../escape.txt", "/absolute.txt", "CON.txt", "a\\b.txt"] {
            let announce = manifest(vec![file_entry(bad, 1, 0, false)]);
            let err =
                export_staged_offer(&staging, &announce, &downloads, ExportOptions::default())
                    .expect_err("unsafe manifest must fail");
            assert!(
                matches!(err, ExportError::InvalidManifest(_)),
                "unexpected error for {bad}: {err:?}"
            );
            assert!(!downloads.exists());
        }
    }

    #[test]
    fn size_mismatch_rolls_back_export_and_preserves_staging() {
        let temp = tempfile::tempdir().expect("tempdir");
        let staging = temp.path().join("staging");
        let downloads = temp.path().join("downloads");
        write_staged(&staging, "good.txt", b"ok");
        write_staged(&staging, "bad.txt", b"xx");
        let announce = manifest(vec![
            file_entry("good.txt", 2, 0, false),
            file_entry("bad.txt", 5, 0, false),
        ]);
        let err = export_staged_offer(&staging, &announce, &downloads, ExportOptions::default())
            .expect_err("size mismatch");
        assert!(matches!(err, ExportError::SizeMismatch { .. }));
        assert!(names(&downloads).is_empty());
        assert!(staging.join("good.txt").exists());
        assert!(staging.join("bad.txt").exists());
    }

    #[test]
    fn digest_mismatch_rolls_back_export_and_preserves_staging() {
        let temp = tempfile::tempdir().expect("tempdir");
        let staging = temp.path().join("staging");
        let downloads = temp.path().join("downloads");
        write_staged(&staging, "good.txt", b"ok");
        write_staged(&staging, "bad.txt", b"xx");
        let announce = manifest(vec![
            file_entry("good.txt", 2, 0, false),
            file_entry("bad.txt", 2, 0, false),
        ]);
        let digests = vec![digest(b"ok"), Some([0u8; 32])];
        let err = export_staged_offer(
            &staging,
            &announce,
            &downloads,
            ExportOptions {
                expected_digests: Some(&digests),
                available_bytes: None,
                cancel: None,
            },
        )
        .expect_err("digest mismatch");
        assert!(matches!(err, ExportError::DigestMismatch { .. }));
        assert!(names(&downloads).is_empty());
        assert!(staging.join("good.txt").exists());
        assert!(staging.join("bad.txt").exists());
    }

    #[test]
    fn cancellation_aborts_export_without_touching_staging() {
        let temp = tempfile::tempdir().expect("tempdir");
        let staging = temp.path().join("staging");
        let downloads = temp.path().join("downloads");
        write_staged(&staging, "file.txt", b"payload");
        let announce = manifest(vec![file_entry("file.txt", 7, 0, false)]);
        let digests = vec![digest(b"payload")];
        let cancel = AtomicBool::new(true);
        let err = export_staged_offer(
            &staging,
            &announce,
            &downloads,
            ExportOptions {
                expected_digests: Some(&digests),
                available_bytes: None,
                cancel: Some(&cancel),
            },
        )
        .expect_err("cancelled export");
        assert!(matches!(err, ExportError::Cancelled));
        assert!(!downloads.exists());
        assert_eq!(
            fs::read(staging.join("file.txt")).expect("staging"),
            b"payload"
        );
    }

    #[test]
    fn injected_disk_space_limit_rejects_before_creating_destination() {
        let temp = tempfile::tempdir().expect("tempdir");
        let staging = temp.path().join("staging");
        let downloads = temp.path().join("downloads");
        write_staged(&staging, "file.txt", b"payload");
        let announce = manifest(vec![file_entry("file.txt", 7, 0, false)]);
        let err = export_staged_offer(
            &staging,
            &announce,
            &downloads,
            ExportOptions {
                expected_digests: None,
                available_bytes: Some(0),
                cancel: None,
            },
        )
        .expect_err("disk space rejection");
        assert!(matches!(err, ExportError::InsufficientSpace { .. }));
        assert!(!downloads.exists());
    }

    #[test]
    fn cleanup_removes_staging_offer_and_partial_sibling() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_root = temp.path().join("received");
        let offer_id = [0x12; 16];
        let directory = cache::offer_dir(&cache_root, &offer_id);
        fs::create_dir_all(directory.join("nested")).expect("offer dir");
        fs::write(directory.join("a.txt"), b"a").expect("staged file");
        fs::write(directory.join("nested/b.txt"), b"b").expect("nested file");
        #[cfg(unix)]
        let outside = {
            let outside = temp.path().join("outside-keep.txt");
            fs::write(&outside, b"keep").expect("outside file");
            std::os::unix::fs::symlink(&outside, directory.join("nested/link"))
                .expect("nested symlink");
            outside
        };
        let partial = cache::partial_offer_dir(&cache_root, &offer_id);
        fs::create_dir_all(partial.join("nested")).expect("partial dir");
        fs::write(partial.join("a.part"), b"part").expect("partial file");
        let received = ReceivedFileOffer {
            offer_id,
            directory: directory.clone(),
            paths: vec![directory.join("a.txt")],
            manifest: manifest(vec![file_entry("a.txt", 1, 0, false)]),
            digests: vec![digest(b"a")],
        };
        cleanup_received_offer(&received).expect("cleanup");
        assert!(!directory.exists());
        assert!(!partial.exists());
        #[cfg(unix)]
        assert!(outside.exists(), "cleanup must not follow nested symlinks");
    }

    #[test]
    fn cleanup_rejects_unrelated_staging_path_without_deleting_siblings() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_root = temp.path().join("received");
        let offer_id = [0x14; 16];
        let unrelated = cache_root.join("unrelated");
        fs::create_dir_all(&unrelated).expect("unrelated dir");
        fs::write(unrelated.join("keep.txt"), b"keep").expect("unrelated file");
        let partial = cache::partial_offer_dir(&cache_root, &offer_id);
        fs::create_dir_all(&partial).expect("partial dir");
        fs::write(partial.join("a.part"), b"part").expect("partial file");
        let received = ReceivedFileOffer {
            offer_id,
            directory: unrelated.clone(),
            paths: vec![unrelated.join("keep.txt")],
            manifest: manifest(vec![file_entry("keep.txt", 4, 0, false)]),
            digests: vec![digest(b"keep")],
        };
        let err = cleanup_received_offer(&received).expect_err("mismatched layout");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(unrelated.join("keep.txt")).expect("keep"), b"keep");
        assert!(partial.join("a.part").exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_rejects_symlink_staging_and_preserves_outside_and_partial() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let cache_root = temp.path().join("received");
        fs::create_dir_all(&cache_root).expect("cache root");
        let offer_id = [0x15; 16];
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).expect("outside dir");
        fs::write(outside.join("keep.txt"), b"keep").expect("outside file");
        let directory = cache::offer_dir(&cache_root, &offer_id);
        symlink(&outside, &directory).expect("staging symlink");
        let partial = cache::partial_offer_dir(&cache_root, &offer_id);
        fs::create_dir_all(&partial).expect("partial dir");
        fs::write(partial.join("a.part"), b"part").expect("partial file");
        let received = ReceivedFileOffer {
            offer_id,
            directory,
            paths: Vec::new(),
            manifest: manifest(vec![file_entry("keep.txt", 4, 0, false)]),
            digests: vec![digest(b"keep")],
        };
        let err = cleanup_received_offer(&received).expect_err("symlink staging");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            fs::read(outside.join("keep.txt")).expect("outside keep"),
            b"keep"
        );
        assert!(partial.join("a.part").exists());
    }

    #[test]
    fn default_received_export_verifies_digests_and_rolls_back_tampered_staging() {
        let temp = tempfile::tempdir().expect("tempdir");
        let staging = temp.path().join("staging");
        let downloads = temp.path().join("downloads");
        write_staged(&staging, "a.txt", b"hello");
        let manifest = manifest(vec![file_entry("a.txt", 5, 0, false)]);
        let received = ReceivedFileOffer {
            offer_id: [0x45; 16],
            directory: staging.clone(),
            paths: vec![staging.join("a.txt")],
            manifest,
            digests: vec![digest(b"hello")],
        };
        write_staged(&staging, "a.txt", b"HELLO");
        let err = export_received_offer(&received, &downloads).expect_err("tampered staging");
        assert!(matches!(err, ExportError::DigestMismatch { .. }));
        assert!(!downloads.join("a.txt").exists());
        if downloads.exists() {
            assert!(names(&downloads).is_empty());
        }
        assert_eq!(fs::read(staging.join("a.txt")).expect("staging"), b"HELLO");
    }

    #[test]
    fn received_export_requires_complete_file_digests() {
        let temp = tempfile::tempdir().expect("tempdir");
        let staging = temp.path().join("staging");
        let downloads = temp.path().join("downloads");
        write_staged(&staging, "a.txt", b"hello");
        let manifest = manifest(vec![file_entry("a.txt", 5, 0, false)]);
        for digests in [vec![None], Vec::new()] {
            let received = ReceivedFileOffer {
                offer_id: [0x46; 16],
                directory: staging.clone(),
                paths: vec![staging.join("a.txt")],
                manifest: manifest.clone(),
                digests,
            };
            let err = export_received_offer(&received, &downloads).expect_err("incomplete digests");
            assert!(matches!(err, ExportError::InvalidManifest(_)));
            assert!(!downloads.exists());
        }
    }

    #[test]
    fn received_export_verifies_zero_byte_file_digest() {
        let temp = tempfile::tempdir().expect("tempdir");
        let staging = temp.path().join("staging");
        let downloads = temp.path().join("downloads");
        write_staged(&staging, "empty.bin", b"");
        let manifest = manifest(vec![file_entry("empty.bin", 0, 0, false)]);
        let received = ReceivedFileOffer {
            offer_id: [0x47; 16],
            directory: staging.clone(),
            paths: vec![staging.join("empty.bin")],
            manifest,
            digests: vec![digest(b"")],
        };
        let report = export_received_offer(&received, &downloads).expect("zero-byte export");
        assert_eq!(report.total_bytes, 0);
        assert_eq!(
            fs::read(downloads.join("empty.bin"))
                .expect("empty file")
                .len(),
            0
        );

        let bad_downloads = temp.path().join("bad-downloads");
        let mut bad = received;
        bad.digests = vec![digest(b"x")];
        let err = export_received_offer(&bad, &bad_downloads).expect_err("bad empty digest");
        assert!(matches!(err, ExportError::DigestMismatch { .. }));
        assert!(!bad_downloads.exists() || names(&bad_downloads).is_empty());
    }

    #[test]
    fn duplicate_suffix_respects_component_byte_limit_and_utf8() {
        let utf8_base = "é".repeat(127);
        let candidate = candidate_name(&utf8_base, 1);
        assert!(candidate.len() <= fs_safe::MAX_COMPONENT_BYTES);
        assert!(candidate.ends_with(" (1)"));
        assert!(fs_safe::valid_component(&candidate));

        let ascii_base = "a".repeat(fs_safe::MAX_COMPONENT_BYTES);
        let candidate = candidate_name(&ascii_base, MAX_DUPLICATE_ATTEMPTS);
        assert!(candidate.len() <= fs_safe::MAX_COMPONENT_BYTES);
        assert!(fs_safe::valid_component(&candidate));

        let dotted_base = format!("{}.b", "a".repeat(250));
        let candidate = candidate_name(&dotted_base, 1);
        assert!(fs_safe::valid_component(&candidate));
    }

    #[cfg(unix)]
    #[test]
    fn unix_symlink_sources_and_roots_are_rejected_without_following() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let staging = temp.path().join("staging");
        let downloads = temp.path().join("downloads");
        fs::create_dir_all(&staging).expect("staging");
        let outside_file = temp.path().join("outside.txt");
        fs::write(&outside_file, b"secret").expect("outside");
        symlink(&outside_file, staging.join("link.txt")).expect("file link");
        let announce = manifest(vec![file_entry("link.txt", 6, 0, false)]);
        let err = export_staged_offer(&staging, &announce, &downloads, ExportOptions::default())
            .expect_err("symlink staged file");
        assert!(matches!(err, ExportError::UnsafePath(_)));
        assert!(names(&downloads).is_empty());

        let outside_dir = temp.path().join("outside-dir");
        fs::create_dir(&outside_dir).expect("outside dir");
        fs::write(outside_dir.join("x.txt"), b"x").expect("outside nested");
        symlink(&outside_dir, staging.join("linked-dir")).expect("dir link");
        let announce = manifest(vec![
            dir_entry("linked-dir", 0),
            file_entry("linked-dir/x.txt", 1, 0, false),
        ]);
        let err = export_staged_offer(&staging, &announce, &downloads, ExportOptions::default())
            .expect_err("symlink staged dir");
        assert!(matches!(err, ExportError::UnsafePath(_)));
        assert!(names(&downloads).is_empty());

        let downloads_link = temp.path().join("downloads-link");
        let victim = temp.path().join("victim");
        fs::create_dir(&victim).expect("victim");
        symlink(&victim, &downloads_link).expect("root link");
        let clean_staging = temp.path().join("clean-staging");
        write_staged(&clean_staging, "a.txt", b"a");
        let announce = manifest(vec![file_entry("a.txt", 1, 0, false)]);
        let err = export_staged_offer(
            &clean_staging,
            &announce,
            &downloads_link,
            ExportOptions::default(),
        )
        .expect_err("symlink downloads root");
        assert!(matches!(err, ExportError::UnsafePath(_)));
        assert_eq!(names(&victim).len(), 0);
        assert!(!victim.join("a.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn existing_destination_symlinks_are_skipped_not_followed() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let staging = temp.path().join("staging");
        let downloads = temp.path().join("downloads");
        fs::create_dir_all(&downloads).expect("downloads");
        write_staged(&staging, "out.txt", b"new");
        write_staged(&staging, "folder/a.txt", b"nested");
        let victim = temp.path().join("victim.txt");
        fs::write(&victim, b"keep").expect("victim");
        symlink(&victim, downloads.join("out.txt")).expect("file symlink");
        let victim_dir = temp.path().join("victim-dir");
        fs::create_dir(&victim_dir).expect("victim dir");
        symlink(&victim_dir, downloads.join("folder")).expect("dir symlink");
        let announce = manifest(vec![
            dir_entry("folder", 1),
            file_entry("folder/a.txt", 6, 2, false),
            file_entry("out.txt", 3, 3, false),
        ]);
        let report = export_staged_offer(&staging, &announce, &downloads, ExportOptions::default())
            .expect("export");
        assert_eq!(
            report.paths,
            vec![downloads.join("folder (1)"), downloads.join("out.txt (1)")]
        );
        assert_eq!(
            fs::read(downloads.join("folder (1)/a.txt")).expect("nested"),
            b"nested"
        );
        assert_eq!(
            fs::read(downloads.join("out.txt (1)")).expect("file"),
            b"new"
        );
        assert_eq!(
            fs::read(downloads.join("out.txt")).expect("symlink retained"),
            b"keep"
        );
        assert_eq!(names(&victim_dir).len(), 0);
    }
}

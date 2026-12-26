//! Local clipboard file capture and Lane 4 serving over the shared client.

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

use limina_proto::FileOfferSummary;
use limina_proto::wire::{
    self as lw, BulkEntryKind, BulkFetchHeader, BulkFetchMode, BulkFetchReply, BulkManifest,
    BulkRejectCode, FileRangeChunk, MAX_FILE_CHUNK_BYTES,
};
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
#[cfg(not(unix))]
use std::time::UNIX_EPOCH;
use tokio::io::AsyncWriteExt;

use crate::cache;
use crate::fs_safe::{self, ScannedOffer, ScannedSource};
use crate::ipc_client::{ClipboardClient, FetchError};

const STREAM_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileTransferProgress {
    pub transfer_id: [u8; 16],
    pub completed_bytes: u64,
    pub total_bytes: u64,
}

pub fn progress_percent(completed_bytes: u64, total_bytes: u64) -> u8 {
    if total_bytes == 0 {
        return 0;
    }
    let percent = completed_bytes.min(total_bytes).saturating_mul(100) / total_bytes;
    u8::try_from(percent).unwrap_or(100)
}

#[derive(Debug, Clone)]
pub struct LocalFileOffer {
    pub manifest: BulkManifest,
    pub sources: Vec<Option<ScannedSource>>,
}

impl LocalFileOffer {
    pub fn summary(&self) -> FileOfferSummary {
        FileOfferSummary {
            entries: u32::try_from(self.manifest.entries.len()).unwrap_or(u32::MAX),
            total_bytes: fs_safe::manifest_total_bytes(&self.manifest).unwrap_or(0),
            skipped_symlinks: self.manifest.skipped_symlinks,
        }
    }
}

pub fn capture_files(
    offer_id: [u8; 16],
    roots: &[PathBuf],
    max_total_bytes: u64,
) -> Result<LocalFileOffer, String> {
    let manifest = capture_manifest(offer_id, roots, max_total_bytes)?;
    Ok(manifest)
}

fn capture_manifest(
    offer_id: [u8; 16],
    roots: &[PathBuf],
    max_total_bytes: u64,
) -> Result<LocalFileOffer, String> {
    let scanned: ScannedOffer =
        fs_safe::scan_roots(roots, max_total_bytes).map_err(|err| err.to_string())?;
    let (manifest, sources) = scanned
        .into_manifest(offer_id)
        .map_err(|err| err.to_string())?;
    Ok(LocalFileOffer { manifest, sources })
}

fn encode_reply(reply: &BulkFetchReply, header: &BulkFetchHeader) -> Result<Vec<u8>, String> {
    lw::encode_bulk_reply(reply, header).map_err(|err| err.to_string())
}

fn reject(code: BulkRejectCode, detail: &str) -> BulkFetchReply {
    BulkFetchReply::Rejected {
        code,
        detail: detail.to_owned(),
    }
}

async fn write_all_timed(
    write: &mut limina_ipc::ControlWriteHalf,
    bytes: &[u8],
) -> Result<(), String> {
    tokio::time::timeout(STREAM_TIMEOUT, write.write_all(bytes))
        .await
        .map_err(|_| "bulk stream write timed out".to_owned())?
        .map_err(|err| err.to_string())
}

async fn finish_timed(write: &mut limina_ipc::ControlWriteHalf) -> Result<(), String> {
    tokio::time::timeout(STREAM_TIMEOUT, write.flush())
        .await
        .map_err(|_| "bulk stream flush timed out".to_owned())?
        .map_err(|err| err.to_string())
}

/// Serve one inbound Lane 4 request from a captured local file offer.
pub async fn serve_lane4_request(
    client: &ClipboardClient,
    transfer_id: [u8; 16],
    meta_cbor: &[u8],
    offer: &LocalFileOffer,
    lz4_allowed: bool,
) -> Result<(), String> {
    let header = lw::BulkFetchHeader::decode_meta(meta_cbor)
        .map_err(|_| "invalid bulk request".to_owned())?;
    if header.offer_id != offer.manifest.offer_id {
        return Err("bulk request offer mismatch".to_owned());
    }
    match header.mode {
        BulkFetchMode::ManifestOnly => {
            serve_manifest(client, transfer_id, &header, offer, lz4_allowed).await
        }
        BulkFetchMode::FileRange {
            file_index,
            start_offset,
        } => {
            serve_file_range(
                client,
                transfer_id,
                &header,
                offer,
                file_index,
                start_offset,
                lz4_allowed,
            )
            .await
        }
    }
}

async fn send_rejection(
    client: &ClipboardClient,
    transfer_id: [u8; 16],
    header: &BulkFetchHeader,
    code: BulkRejectCode,
    detail: &str,
) -> Result<(), String> {
    let frame = encode_reply(&reject(code, detail), header)?;
    let (_read, mut write) = client
        .open_lane4_serve(transfer_id, header.offer_id, 0)
        .await
        .map_err(|err| err.to_string())?;
    write_all_timed(&mut write, &frame).await?;
    finish_timed(&mut write).await
}

async fn serve_manifest(
    client: &ClipboardClient,
    transfer_id: [u8; 16],
    header: &BulkFetchHeader,
    offer: &LocalFileOffer,
    lz4_allowed: bool,
) -> Result<(), String> {
    let encoded = match lw::encode_manifest_only(&offer.manifest, lz4_allowed) {
        Ok(encoded) => encoded,
        Err(_) => {
            return send_rejection(
                client,
                transfer_id,
                header,
                BulkRejectCode::SourceReadError,
                "local file manifest failed validation",
            )
            .await;
        }
    };
    let total_bytes = u64::from(encoded.uncompressed_len);
    let reply = encode_reply(&BulkFetchReply::Ok { total_bytes }, header)?;
    let (_read, mut write) = client
        .open_lane4_serve(
            transfer_id,
            header.offer_id,
            u64::from(lw::MAX_MANIFEST_UNCOMPRESSED_BYTES),
        )
        .await
        .map_err(|err| err.to_string())?;
    write_all_timed(&mut write, &reply).await?;
    write_all_timed(&mut write, &encoded.bytes).await?;
    finish_timed(&mut write).await
}

async fn serve_file_range(
    client: &ClipboardClient,
    transfer_id: [u8; 16],
    header: &BulkFetchHeader,
    offer: &LocalFileOffer,
    file_index: u32,
    start_offset: u64,
    lz4_allowed: bool,
) -> Result<(), String> {
    let Some(entry_index) = usize::try_from(file_index).ok() else {
        return send_rejection(
            client,
            transfer_id,
            header,
            BulkRejectCode::InvalidIndex,
            "file index is unavailable",
        )
        .await;
    };
    let Some(entry) = offer.manifest.entries.get(entry_index) else {
        return send_rejection(
            client,
            transfer_id,
            header,
            BulkRejectCode::InvalidIndex,
            "file index is unavailable",
        )
        .await;
    };
    if entry.entry_kind != BulkEntryKind::File {
        return send_rejection(
            client,
            transfer_id,
            header,
            BulkRejectCode::InvalidIndex,
            "manifest entry is not a file",
        )
        .await;
    }
    if start_offset > entry.size {
        return send_rejection(
            client,
            transfer_id,
            header,
            BulkRejectCode::InvalidOffset,
            "start offset is beyond the file size",
        )
        .await;
    }
    let Some(source) = offer.sources.get(entry_index).and_then(Option::as_ref) else {
        return send_rejection(
            client,
            transfer_id,
            header,
            BulkRejectCode::SourceReadError,
            "local file source is unavailable",
        )
        .await;
    };
    let Ok(file) = fs_safe::open_scanned_source(source) else {
        return send_rejection(
            client,
            transfer_id,
            header,
            BulkRejectCode::SourceReadError,
            "local file cannot be opened safely",
        )
        .await;
    };
    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(_) => {
            return send_rejection(
                client,
                transfer_id,
                header,
                BulkRejectCode::SourceReadError,
                "local file metadata unavailable",
            )
            .await;
        }
    };
    if metadata.len() != entry.size {
        return send_rejection(
            client,
            transfer_id,
            header,
            BulkRejectCode::SourceReadError,
            "local file changed after capture",
        )
        .await;
    }
    let file_size = entry.size;
    let remaining = file_size.saturating_sub(start_offset);
    let reply = encode_reply(
        &BulkFetchReply::Ok {
            total_bytes: file_size,
        },
        header,
    )?;
    let (_read, mut write) = client
        .open_lane4_serve(transfer_id, header.offer_id, remaining)
        .await
        .map_err(|err| err.to_string())?;
    write_all_timed(&mut write, &reply).await?;

    let mut hasher = lw::StreamHasher::new(file_size);
    let mut file = file;
    let mut prefix = start_offset;
    if prefix > 0 {
        let (file_back, hasher_back) =
            tokio::task::spawn_blocking(move || -> Result<(File, lw::StreamHasher), String> {
                let mut buffer = vec![0u8; 64 * 1024];
                let mut remaining_prefix = prefix;
                while remaining_prefix > 0 {
                    let take =
                        usize::try_from(remaining_prefix.min(buffer.len() as u64)).unwrap_or(0);
                    let Some(slice) = buffer.get_mut(..take) else {
                        return Err("file buffer overflow".to_owned());
                    };
                    file.read_exact(slice).map_err(|err| err.to_string())?;
                    hasher
                        .update(slice)
                        .map_err(|_| "file size overflow".to_owned())?;
                    remaining_prefix = remaining_prefix.saturating_sub(take as u64);
                }
                Ok((file, hasher))
            })
            .await
            .map_err(|_| "file prefix task failed".to_owned())??;
        file = file_back;
        hasher = hasher_back;
        prefix = 0;
    }
    let _ = prefix;

    if file_size == start_offset {
        let digest = hasher.finalize();
        let chunk = FileRangeChunk::from_data(&[], true, Some(digest), lz4_allowed)
            .map_err(|_| "cannot encode final chunk".to_owned())?;
        let encoded = lw::encode_file_range_chunk(&chunk).map_err(|err| err.to_string())?;
        write_all_timed(&mut write, &encoded).await?;
    } else {
        let mut offset = start_offset;
        while offset < file_size {
            let take =
                usize::try_from((file_size - offset).min(MAX_FILE_CHUNK_BYTES as u64)).unwrap_or(0);
            let final_chunk = offset.saturating_add(take as u64) >= file_size;
            let (file_back, hasher_back, chunk) = tokio::task::spawn_blocking(
                move || -> Result<(File, lw::StreamHasher, FileRangeChunk), String> {
                    let mut slice = vec![0u8; take];
                    file.read_exact(&mut slice).map_err(|err| err.to_string())?;
                    hasher
                        .update(&slice)
                        .map_err(|_| "file size overflow".to_owned())?;
                    let digest = final_chunk.then(|| hasher.clone().finalize());
                    let chunk = FileRangeChunk::from_data(&slice, final_chunk, digest, lz4_allowed)
                        .map_err(|_| "cannot encode file chunk".to_owned())?;
                    Ok((file, hasher, chunk))
                },
            )
            .await
            .map_err(|_| "file chunk task failed".to_owned())??;
            file = file_back;
            hasher = hasher_back;
            offset = offset.saturating_add(take as u64);
            let encoded = lw::encode_file_range_chunk(&chunk).map_err(|err| err.to_string())?;
            write_all_timed(&mut write, &encoded).await?;
        }
    }
    finish_timed(&mut write).await
}

fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{byte:02X}"));
        }
    }
    out
}

/// Decode a local clipboard file list (`text/uri-list` or GNOME copied-files)
/// into existing local paths outside every managed receive root.
pub fn decode_file_paths(
    mime: &str,
    bytes: &[u8],
    received_roots: &[PathBuf],
) -> Option<Vec<PathBuf>> {
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let paths = if base == limina_proto::URI_LIST_MIME {
        {
            let uris = crate::policy::parse_uri_list(bytes).ok()?;
            crate::policy::local_file_paths(&uris)?
        }
    } else if base == limina_proto::GNOME_COPIED_FILES_MIME {
        let text = std::str::from_utf8(bytes).ok()?;
        let mut lines = text.lines();
        let action = lines.next()?.trim();
        if !action.eq_ignore_ascii_case("copy") {
            return None;
        }
        let mut paths = Vec::new();
        for raw in lines {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            let path = if line.starts_with("file://") {
                crate::policy::file_uri_to_path(line)
            } else {
                None
            };
            let path = path.or_else(|| {
                if line.starts_with('/') {
                    Some(PathBuf::from(line))
                } else {
                    None
                }
            })?;
            if !path.exists() {
                return None;
            }
            paths.push(path);
        }
        if paths.is_empty() {
            return None;
        }
        paths
    } else {
        return None;
    };
    if paths
        .iter()
        .any(|path| crate::loop_guard::is_under_received_roots(path, received_roots))
    {
        return None;
    }
    Some(paths)
}

/// Encode received absolute paths as a `text/uri-list` clipboard payload.
pub fn encode_uri_list(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::new();
    for path in paths {
        let text = path.to_string_lossy();
        if text.starts_with('/') {
            out.push_str("file://");
            out.push_str(&percent_encode_path(&text));
        } else {
            out.push_str("file:///");
            out.push_str(&percent_encode_path(&text.replace('\\', "/")));
        }
        out.push_str("\r\n");
    }
    out.into_bytes()
}

/// Encode received absolute paths as `x-special/gnome-copied-files`.
pub fn encode_gnome_copied_files(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::from("copy\n");
    for path in paths {
        out.push_str("file://");
        out.push_str(&percent_encode_path(&path.to_string_lossy()));
        out.push('\n');
    }
    out.into_bytes()
}

fn comparison_path(path: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = canonical.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(stripped) => PathBuf::from(stripped),
        None => canonical,
    }
}

fn plain_text_file_paths(text: &str) -> Option<Vec<PathBuf>> {
    if text.is_empty() {
        return None;
    }
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut paths = Vec::new();
    for raw in trimmed.split('\n') {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if paths.is_empty()
            && (line.eq_ignore_ascii_case("copy") || line.eq_ignore_ascii_case("cut"))
        {
            continue;
        }
        if line.starts_with("file://") {
            paths.push(crate::policy::file_uri_to_path(line)?);
        } else {
            let path = PathBuf::from(line);
            if !path.is_absolute() {
                return None;
            }
            paths.push(path);
        }
    }
    (!paths.is_empty()).then_some(paths)
}

fn lowercase_file_name(path: &Path) -> Option<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
}

/// Detect clipboard managers such as KDE Connect downgrading a published file
/// list into the plain-text representation of the same paths.
pub fn plain_text_matches_files(text: &str, files: &[PathBuf]) -> bool {
    let Some(paths) = plain_text_file_paths(text) else {
        return false;
    };
    if paths.len() != files.len() || files.is_empty() {
        return false;
    }
    let mut left: Vec<PathBuf> = paths.iter().map(|path| comparison_path(path)).collect();
    let mut right: Vec<PathBuf> = files.iter().map(|path| comparison_path(path)).collect();
    left.sort();
    right.sort();
    left == right
}

pub fn is_file_path_list_text(text: &str) -> bool {
    plain_text_file_paths(text).is_some()
}

/// Detect KDE Connect relaying the received-side copy of an active file
/// clipboard back as plain text while the path root differs across machines.
pub fn plain_text_matches_file_names(text: &str, files: &[PathBuf]) -> bool {
    let Some(paths) = plain_text_file_paths(text) else {
        return false;
    };
    if paths.len() != files.len() || files.is_empty() {
        return false;
    }
    let mut left: Vec<String> = paths
        .iter()
        .filter_map(|path| lowercase_file_name(path))
        .collect();
    let mut right: Vec<String> = files
        .iter()
        .filter_map(|path| lowercase_file_name(path))
        .collect();
    if left.len() != paths.len() || right.len() != files.len() {
        return false;
    }
    left.sort();
    right.sort();
    left == right
}

/// One received file offer materialized under the managed cache root.
#[derive(Debug, Clone)]
pub struct ReceivedFileOffer {
    pub offer_id: [u8; 16],
    pub directory: PathBuf,
    pub paths: Vec<PathBuf>,
    pub manifest: BulkManifest,
}

#[derive(Debug)]
pub enum ReceiveError {
    Rejected(String),
    Protocol(&'static str),
    InvalidManifest(&'static str),
    Disk(String),
    Io(io::Error),
}

impl fmt::Display for ReceiveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(detail) => write!(formatter, "file offer rejected: {detail}"),
            Self::Protocol(detail) => write!(formatter, "file transfer protocol: {detail}"),
            Self::InvalidManifest(detail) => write!(formatter, "invalid file manifest: {detail}"),
            Self::Disk(detail) => write!(formatter, "file receive disk: {detail}"),
            Self::Io(err) => write!(formatter, "file receive I/O: {err}"),
        }
    }
}

impl std::error::Error for ReceiveError {}

impl From<FetchError> for ReceiveError {
    fn from(err: FetchError) -> Self {
        match err {
            FetchError::Rejected(detail) => Self::Rejected(detail),
            FetchError::Protocol(detail) => Self::Protocol(detail),
            FetchError::Io(err) => Self::Io(err),
        }
    }
}

impl From<io::Error> for ReceiveError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

fn new_transfer_id() -> Result<[u8; 16], ReceiveError> {
    let mut id = [0u8; 16];
    getrandom::getrandom(&mut id)
        .map_err(|_| ReceiveError::Io(io::Error::other("random source unavailable")))?;
    Ok(id)
}

fn ensure_partial_dir(root: &Path, relative: &str) -> Result<(), ReceiveError> {
    #[cfg(unix)]
    {
        fs_safe::open_or_create_receive_dir(root, relative)
            .map(|_| ())
            .map_err(|_| ReceiveError::InvalidManifest("unsafe directory"))
    }
    #[cfg(not(unix))]
    {
        fs_safe::ensure_relative_dir(root, relative)
            .map(|_| ())
            .map_err(|_| ReceiveError::InvalidManifest("unsafe directory"))
    }
}

fn ensure_final_dir(root: &Path, relative: &str) -> Result<(), ReceiveError> {
    ensure_partial_dir(root, relative)
}

fn open_part_file(
    partial_root: &Path,
    relative: &str,
    expected_size: u64,
) -> Result<(File, u64), ReceiveError> {
    #[cfg(unix)]
    {
        fs_safe::open_receive_part(partial_root, relative, expected_size)
            .map_err(|_| ReceiveError::InvalidManifest("unsafe partial path"))
    }
    #[cfg(not(unix))]
    {
        let path = fs_safe::safe_join_relative(partial_root, relative)?;
        fs_safe::open_part_for_append(&path, expected_size).map_err(ReceiveError::Io)
    }
}

fn finish_part_file(
    partial_root: &Path,
    part_relative: &str,
    final_root: &Path,
    final_relative: &str,
    entry: &lw::BulkEntry,
    digest: &[u8; 32],
) -> Result<(), ReceiveError> {
    let size = entry.size;
    let mtime_unix = entry.mtime_unix;
    let executable = entry.executable;
    #[cfg(unix)]
    {
        fs_safe::rename_between(partial_root, part_relative, final_root, final_relative)
            .map_err(|_| ReceiveError::InvalidManifest("unsafe final path"))?;
        let final_path = final_root.join(final_relative);
        let file = fs_safe::open_regular_readonly(&final_path)
            .map_err(|_| ReceiveError::Io(io::Error::other("received file reopen failed")))?;
        fs_safe::set_file_metadata(&file.file, mtime_unix, executable)?;
        let _ = size;
        let _ = digest;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let part_path = fs_safe::safe_join_relative(partial_root, part_relative)?;
        let final_path = fs_safe::safe_join_relative(final_root, final_relative)?;
        fs_safe::promote_part_new(&part_path, &final_path, size, digest)?;
        if mtime_unix >= 0 {
            let seconds = u64::try_from(mtime_unix).unwrap_or(0);
            let modified = UNIX_EPOCH
                .checked_add(Duration::from_secs(seconds))
                .unwrap_or(UNIX_EPOCH);
            let file = File::options().read(true).open(&final_path)?;
            let _ = file.set_modified(modified);
        }
        let _ = executable;
        Ok(())
    }
}

struct DownloadContext<'a> {
    client: &'a ClipboardClient,
    peer_id: limina_proto::PeerId,
    offer_id: [u8; 16],
    partial_root: &'a Path,
    final_root: &'a Path,
    total_bytes: u64,
}

async fn download_file<F>(
    ctx: &DownloadContext<'_>,
    file_index: usize,
    entry: &lw::BulkEntry,
    base_done: u64,
    on_progress: &mut F,
) -> Result<(), ReceiveError>
where
    F: FnMut(FileTransferProgress),
{
    let partial_root = ctx.partial_root;
    let final_root = ctx.final_root;
    let total_bytes = ctx.total_bytes;
    let part_relative = format!("{}.limina.part", entry.rel_path);
    if let Some(parent) = part_relative.rsplit_once('/').map(|(parent, _)| parent) {
        ensure_partial_dir(partial_root, parent)?;
    }
    let (file, mut offset) = open_part_file(partial_root, &part_relative, entry.size)?;
    if offset > entry.size {
        return Err(ReceiveError::InvalidManifest(
            "partial file exceeds entry size",
        ));
    }
    let mut hasher = lw::StreamHasher::new(entry.size);
    let mut file = file;
    if offset > 0 {
        let resume_offset = offset;
        let (file_back, hasher_back) = tokio::task::spawn_blocking(
            move || -> Result<(File, lw::StreamHasher), ReceiveError> {
                file.seek(SeekFrom::Start(0))?;
                let mut remaining = resume_offset;
                let mut buffer = vec![0u8; 64 * 1024];
                while remaining > 0 {
                    let take = usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(0);
                    let Some(slice) = buffer.get_mut(..take) else {
                        return Err(ReceiveError::Protocol("hash buffer overflow"));
                    };
                    file.read_exact(slice)?;
                    hasher
                        .update(slice)
                        .map_err(|_| ReceiveError::Protocol("file hash overflow"))?;
                    remaining = remaining.saturating_sub(take as u64);
                }
                file.seek(SeekFrom::Start(resume_offset))?;
                Ok((file, hasher))
            },
        )
        .await
        .map_err(|_| ReceiveError::Io(io::Error::other("file prefix task failed")))??;
        file = file_back;
        hasher = hasher_back;
    }
    let file_index_u32 =
        u32::try_from(file_index).map_err(|_| ReceiveError::Protocol("file index overflow"))?;
    let transfer_id = new_transfer_id()?;
    let max_bytes = entry.size.saturating_sub(offset);
    let mut fetch = ctx
        .client
        .open_lane4_fetch(
            ctx.peer_id,
            ctx.offer_id,
            transfer_id,
            lw::BulkFetchMode::FileRange {
                file_index: file_index_u32,
                start_offset: offset,
            },
            max_bytes,
        )
        .await?;
    if fetch.total_bytes() != entry.size {
        return Err(ReceiveError::Protocol("file size mismatch"));
    }
    on_progress(FileTransferProgress {
        transfer_id,
        completed_bytes: base_done.saturating_add(offset),
        total_bytes,
    });
    loop {
        let chunk = fetch.read_chunk().await?;
        let payload = chunk
            .decoded_payload()
            .map_err(|_| ReceiveError::Protocol("invalid chunk payload"))?;
        let len = u64::try_from(payload.len()).unwrap_or(u64::MAX);
        let next = offset
            .checked_add(len)
            .ok_or(ReceiveError::Protocol("file length overflow"))?;
        if next > entry.size {
            return Err(ReceiveError::Protocol("file chunk exceeds entry size"));
        }
        let (file_back, hasher_back) = tokio::task::spawn_blocking(
            move || -> Result<(File, lw::StreamHasher), ReceiveError> {
                if !payload.is_empty() {
                    file.write_all(&payload)?;
                }
                hasher
                    .update(&payload)
                    .map_err(|_| ReceiveError::Protocol("file hash overflow"))?;
                Ok((file, hasher))
            },
        )
        .await
        .map_err(|_| ReceiveError::Io(io::Error::other("file chunk task failed")))??;
        file = file_back;
        hasher = hasher_back;
        offset = next;
        on_progress(FileTransferProgress {
            transfer_id,
            completed_bytes: base_done.saturating_add(offset),
            total_bytes,
        });
        if chunk.final_chunk {
            let digest = chunk
                .digest
                .ok_or(ReceiveError::Protocol("missing file digest"))?;
            if offset != entry.size {
                return Err(ReceiveError::Protocol("file length mismatch"));
            }
            if hasher.hashed_bytes() != entry.size || hasher.finalize() != digest {
                return Err(ReceiveError::Protocol("file digest mismatch"));
            }
            drop(file);
            let partial_root = partial_root.to_path_buf();
            let final_root = final_root.to_path_buf();
            let part_relative = part_relative.clone();
            let entry = entry.clone();
            tokio::task::spawn_blocking(move || {
                finish_part_file(
                    &partial_root,
                    &part_relative,
                    &final_root,
                    &entry.rel_path,
                    &entry,
                    &digest,
                )
            })
            .await
            .map_err(|_| ReceiveError::Io(io::Error::other("file finalize task failed")))??;
            return Ok(());
        }
    }
}

/// Fetch, validate, and materialize a remote file offer into the managed
/// receive cache. Returns the real local paths that should be placed on the
/// system clipboard.
pub async fn receive_offer(
    client: &ClipboardClient,
    cache_root: &Path,
    peer_id: limina_proto::PeerId,
    offer_id: [u8; 16],
    expected_total_bytes: u64,
    max_total_bytes: u64,
) -> Result<ReceivedFileOffer, ReceiveError> {
    receive_offer_with_progress(
        client,
        cache_root,
        peer_id,
        offer_id,
        expected_total_bytes,
        max_total_bytes,
        |_| {},
    )
    .await
}

pub async fn receive_offer_with_progress<F>(
    client: &ClipboardClient,
    cache_root: &Path,
    peer_id: limina_proto::PeerId,
    offer_id: [u8; 16],
    expected_total_bytes: u64,
    max_total_bytes: u64,
    mut on_progress: F,
) -> Result<ReceivedFileOffer, ReceiveError>
where
    F: FnMut(FileTransferProgress),
{
    cache::prepare_root(cache_root)?;
    let manifest_transfer = new_transfer_id()?;
    let mut manifest_fetch = client
        .open_lane4_fetch(
            peer_id,
            offer_id,
            manifest_transfer,
            lw::BulkFetchMode::ManifestOnly,
            u64::from(lw::MAX_MANIFEST_UNCOMPRESSED_BYTES),
        )
        .await?;
    let manifest = manifest_fetch.read_manifest().await?;
    if manifest.offer_id != offer_id || manifest.entries.is_empty() {
        return Err(ReceiveError::InvalidManifest(
            "manifest offer or entries invalid",
        ));
    }
    fs_safe::validate_received_manifest(&manifest, max_total_bytes)
        .map_err(ReceiveError::InvalidManifest)?;
    let total_bytes = fs_safe::manifest_total_bytes(&manifest)
        .ok_or(ReceiveError::InvalidManifest("manifest total overflow"))?;
    if total_bytes != expected_total_bytes {
        return Err(ReceiveError::InvalidManifest("manifest total mismatch"));
    }
    let available = available_space(cache_root)?;
    if !disk_space_sufficient(available, total_bytes) {
        return Err(ReceiveError::Disk("not enough free disk space".to_owned()));
    }
    let partial_root = cache::prepare_partial_offer_dir(cache_root, &offer_id)?;
    let final_root = cache::prepare_offer_dir(cache_root, &offer_id)?;
    let mut completed_before = 0u64;
    for (index, entry) in manifest.entries.iter().enumerate() {
        if entry.entry_kind == BulkEntryKind::File {
            let context = DownloadContext {
                client,
                peer_id,
                offer_id,
                partial_root: &partial_root,
                final_root: &final_root,
                total_bytes,
            };
            download_file(&context, index, entry, completed_before, &mut on_progress).await?;
            completed_before = completed_before.saturating_add(entry.size);
        }
    }
    for entry in &manifest.entries {
        if entry.entry_kind == BulkEntryKind::Dir {
            ensure_final_dir(&final_root, &entry.rel_path)?;
        }
    }
    let _ = cache::remove_offer_parts_in(cache_root, &offer_id);
    let _ = cache::touch_offer(&final_root);
    let mut paths = Vec::new();
    for entry in &manifest.entries {
        if !entry.rel_path.contains('/') {
            paths.push(final_root.join(&entry.rel_path));
        }
    }
    Ok(ReceivedFileOffer {
        offer_id,
        directory: final_root,
        paths,
        manifest,
    })
}

/// Compute whether the volume has room for a transfer plus its safety reserve.
pub fn disk_space_sufficient(available: u64, needed: u64) -> bool {
    let reserve = (needed / 20).max(1024 * 1024 * 1024);
    available >= needed.saturating_add(reserve)
}

pub fn available_space(path: &std::path::Path) -> io::Result<u64> {
    fs2::available_space(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_space_reserve_requires_transfer_plus_five_percent_or_one_gib() {
        let gib = 1024 * 1024 * 1024;
        let mib = 1024 * 1024;
        assert!(!disk_space_sufficient(gib, 1024));
        assert!(disk_space_sufficient(gib + 2048, 2048));
        assert!(!disk_space_sufficient(2 * gib, 3 * 512 * mib));
        assert!(disk_space_sufficient(2 * gib, 100));
        assert!(disk_space_sufficient(15 * gib, 64 * mib));
        assert!(disk_space_sufficient(3 * gib, 2 * gib));
        assert!(!disk_space_sufficient(3 * gib - 1, 2 * gib));
    }

    #[test]
    fn plain_text_matches_files_recognizes_downgraded_uri_and_path_forms() {
        let temp = tempfile::tempdir().expect("tempdir");
        let first = temp.path().join("sky rock.png");
        let second = temp.path().join("lake.png");
        std::fs::write(&first, b"one").expect("first file");
        std::fs::write(&second, b"two").expect("second file");
        let files = vec![first.clone(), second.clone()];

        let uri_list = String::from_utf8(encode_uri_list(&files)).expect("uri list is utf-8");
        let single = String::from_utf8(encode_uri_list(std::slice::from_ref(&first)))
            .expect("single uri is utf-8");
        let single = single.trim_end_matches(['\r', '\n']);
        assert!(plain_text_matches_files(
            single,
            std::slice::from_ref(&first)
        ));
        let display_uri = format!("file://{}", first.display());
        assert!(plain_text_matches_files(
            display_uri.as_str(),
            std::slice::from_ref(&first)
        ));
        assert!(plain_text_matches_files(uri_list.as_str(), &files));
        assert!(plain_text_matches_files(uri_list.trim(), &files));

        let gnome =
            String::from_utf8(encode_gnome_copied_files(&files)).expect("gnome list is utf-8");
        assert!(plain_text_matches_files(gnome.as_str(), &files));

        let local_paths = format!("{}\n{}", first.display(), second.display());
        assert!(plain_text_matches_files(local_paths.as_str(), &files));

        assert!(!plain_text_matches_files(single, &files));
        assert!(!plain_text_matches_files("unrelated text", &files));
        assert!(!plain_text_matches_files("", &files));
        assert!(!plain_text_matches_files(single, &[]));

        let remote_root = temp.path().join("other-machine");
        let remote = vec![
            remote_root.join("sky rock.png"),
            remote_root.join("lake.png"),
        ];
        let remote_uri = String::from_utf8(encode_uri_list(&remote)).expect("remote uri");
        assert!(!plain_text_matches_files(remote_uri.as_str(), &files));
        assert!(plain_text_matches_file_names(remote_uri.as_str(), &files));
        assert!(!plain_text_matches_file_names(single, &files));
        assert!(!plain_text_matches_file_names("unrelated text", &files));
        assert!(!plain_text_matches_file_names(remote_uri.as_str(), &[]));
    }

    #[test]
    fn file_path_list_text_detection_excludes_prose() {
        assert!(is_file_path_list_text("file:///tmp/a.png"));
        assert!(is_file_path_list_text(
            "file:///tmp/a.png\r\nfile:///tmp/b.png\r\n"
        ));
        assert!(is_file_path_list_text("/tmp/a.png\n/tmp/b.png"));
        assert!(is_file_path_list_text("copy\nfile:///tmp/a.png\n"));
        assert!(!is_file_path_list_text("hello world"));
        assert!(!is_file_path_list_text("line one\n/tmp/a.png"));
        assert!(!is_file_path_list_text(""));
    }

    #[test]
    fn capture_files_builds_manifest_and_summary_for_folder() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("album");
        std::fs::create_dir_all(root.join("nested")).expect("dirs");
        std::fs::write(root.join("a.txt"), b"hello").expect("file");
        std::fs::write(root.join("nested/b.txt"), b"world!").expect("nested file");
        let offer =
            capture_files([3u8; 16], std::slice::from_ref(&root), 1024 * 1024).expect("capture");
        assert_eq!(offer.summary().entries, 4);
        assert_eq!(offer.summary().total_bytes, 11);
        assert_eq!(offer.sources.len(), 4);
        assert!(
            offer
                .sources
                .iter()
                .filter(|source| source.is_some())
                .count()
                == 2
        );
    }

    #[test]
    fn capture_rejects_colon_filename_with_explicit_reason() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("screenshot_12:30:00.png");
        std::fs::write(&file, b"x").expect("file");
        let err = capture_files([6u8; 16], std::slice::from_ref(&file), 1024)
            .expect_err("colon filename rejected");
        assert!(err.contains("unsafe on another platform"));
        assert!(err.contains("':'"));
    }

    #[test]
    fn capture_rejects_oversized_and_symlink_roots() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("big.bin");
        std::fs::write(&file, vec![0u8; 32]).expect("file");
        assert!(capture_files([4u8; 16], std::slice::from_ref(&file), 16).is_err());
        #[cfg(unix)]
        {
            let link = temp.path().join("link");
            std::os::unix::fs::symlink(&file, &link).expect("symlink");
            assert!(capture_files([5u8; 16], &[link], 1024).is_err());
        }
    }
    #[tokio::test]
    async fn receive_offer_materializes_manifest_and_file_under_received_cache() {
        use limina_ipc::{BulkStreamRole, Command, ControlConnection, Reply};
        use limina_proto::PeerId;
        use tokio::io::AsyncWriteExt;

        async fn accept_hello(listener: &mut limina_ipc::ControlListener) -> ControlConnection {
            let mut connection = listener.accept().await.expect("accept");
            let mut line = String::new();
            assert!(connection.read_line(&mut line).await.expect("read") > 0);
            assert!(matches!(
                serde_json::from_str::<Command>(line.trim()),
                Ok(Command::Hello { .. })
            ));
            connection
                .write_json_line(&Reply::ok("hello", None))
                .await
                .expect("reply");
            connection
        }
        async fn read_command(connection: &mut ControlConnection) -> Option<Command> {
            let mut line = String::new();
            match connection.read_line(&mut line).await {
                Ok(0) | Err(_) => None,
                Ok(_) => serde_json::from_str(line.trim()).ok(),
            }
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let socket = temp.path().join("control.sock");
        let cache_root = temp.path().join("received");
        let mut listener = limina_ipc::bind(&socket).await.expect("bind");
        let offer_id = [7u8; 16];
        let manifest = lw::BulkManifest {
            offer_id,
            entries: vec![lw::BulkEntry {
                rel_path: "a.txt".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 5,
                mtime_unix: 0,
                executable: false,
            }],
            skipped_symlinks: 0,
        };
        let encoded_manifest = lw::encode_manifest_only(&manifest, false).expect("manifest");
        let manifest_len = u64::from(encoded_manifest.uncompressed_len);
        let manifest_bytes = encoded_manifest.bytes;
        let chunk =
            FileRangeChunk::from_data(b"hello", true, Some(lw::blake3_digest(b"hello")), false)
                .expect("chunk");
        let chunk_bytes = lw::encode_file_range_chunk(&chunk).expect("chunk bytes");
        let server = tokio::spawn(async move {
            let _command = accept_hello(&mut listener).await;
            let mut subscription = accept_hello(&mut listener).await;
            assert!(matches!(
                read_command(&mut subscription).await,
                Some(Command::ClipboardSubscribe)
            ));
            subscription
                .write_json_line(&Reply::ok("subscribed", None))
                .await
                .expect("ack");
            for is_manifest in [true, false] {
                let mut bulk = accept_hello(&mut listener).await;
                let Some(Command::OpenBulkStream {
                    role:
                        BulkStreamRole::FetchFromPeer {
                            lane: 4, meta_cbor, ..
                        },
                    ..
                }) = read_command(&mut bulk).await
                else {
                    panic!("missing bulk fetch");
                };
                let header = lw::BulkFetchHeader::decode_meta(&meta_cbor).expect("header");
                bulk.write_json_line(&Reply::ok("ready", None))
                    .await
                    .expect("ready");
                let (mut read, mut write) = bulk.into_split();
                let _ = &mut read;
                if is_manifest {
                    let reply = lw::encode_bulk_reply(
                        &lw::BulkFetchReply::Ok {
                            total_bytes: manifest_len,
                        },
                        &header,
                    )
                    .expect("reply");
                    write.write_all(&reply).await.expect("reply write");
                    write
                        .write_all(&manifest_bytes)
                        .await
                        .expect("manifest write");
                } else {
                    let reply =
                        lw::encode_bulk_reply(&lw::BulkFetchReply::Ok { total_bytes: 5 }, &header)
                            .expect("reply");
                    write.write_all(&reply).await.expect("reply write");
                    write.write_all(&chunk_bytes).await.expect("chunk write");
                }
                write.flush().await.expect("flush");
            }
        });
        let client = ClipboardClient::connect(&socket, "test")
            .await
            .expect("connect");
        let mut progress = Vec::new();
        let received = receive_offer_with_progress(
            &client,
            &cache_root,
            PeerId([6u8; 16]),
            offer_id,
            5,
            1024 * 1024,
            |event| progress.push(event),
        )
        .await
        .expect("receive");
        assert_eq!(
            progress
                .last()
                .map(|event| progress_percent(event.completed_bytes, event.total_bytes)),
            Some(100)
        );
        assert!(progress.len() >= 2);
        assert_eq!(received.paths, vec![received.directory.join("a.txt")]);
        assert_eq!(
            std::fs::read(received.paths.first().expect("path")).expect("read"),
            b"hello"
        );
        assert!(!cache::partial_offer_dir(&cache_root, &offer_id).exists());
        server.await.expect("server");
    }
    #[test]
    fn decode_file_paths_parses_uri_and_gnome_lists_and_rejects_received_roots() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("a b.txt");
        std::fs::write(&file, b"x").expect("file");
        let uri = format!(
            "file://{}\r\n",
            percent_encode_path(&file.to_string_lossy())
        );
        assert_eq!(
            decode_file_paths(
                limina_proto::URI_LIST_MIME,
                uri.as_bytes(),
                &[temp.path().join("received")]
            ),
            Some(vec![file.clone()])
        );
        let gnome = format!(
            "copy\nfile://{}\n",
            percent_encode_path(&file.to_string_lossy())
        );
        assert_eq!(
            decode_file_paths(
                limina_proto::GNOME_COPIED_FILES_MIME,
                gnome.as_bytes(),
                &[temp.path().to_path_buf()]
            ),
            None
        );
        assert_eq!(
            decode_file_paths(
                limina_proto::GNOME_COPIED_FILES_MIME,
                gnome.as_bytes(),
                &[temp.path().join("received")]
            ),
            Some(vec![file])
        );
    }
}

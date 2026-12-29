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
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
#[cfg(not(unix))]
use std::time::UNIX_EPOCH;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use crate::cache;
use crate::fs_safe::{self, ScannedOffer, ScannedSource};
use crate::ipc_client::{BulkStreamClient, FetchError, open_lane4_fetch_with};

const STREAM_TIMEOUT: Duration = Duration::from_secs(20);
const FILE_PIPELINE_BLOCKS: usize = 16;
const FILE_IO_BUFFER_BYTES: usize = 64 * 1024;

const MIN_RATE_SAMPLE: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Default)]
pub struct TransferRate {
    last: Option<(Instant, u64, [u8; 16])>,
    smoothed: Option<u64>,
}

impl TransferRate {
    pub fn observe(
        &mut self,
        transfer_id: [u8; 16],
        completed_bytes: u64,
        now: Instant,
    ) -> Option<u64> {
        let Some((last_time, last_bytes, last_id)) = self.last else {
            self.last = Some((now, completed_bytes, transfer_id));
            return None;
        };
        if last_id != transfer_id {
            self.last = Some((now, completed_bytes, transfer_id));
            self.smoothed = None;
            return None;
        }
        let elapsed = now.saturating_duration_since(last_time);
        if elapsed < MIN_RATE_SAMPLE {
            return self.smoothed;
        }
        let millis = u64::try_from(elapsed.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        let delta = completed_bytes.saturating_sub(last_bytes);
        let instant = u64::try_from(u128::from(delta).saturating_mul(1000) / u128::from(millis))
            .unwrap_or(u64::MAX);
        let smoothed = match self.smoothed {
            Some(previous) => {
                previous
                    .saturating_mul(3)
                    .saturating_add(instant.saturating_mul(2))
                    / 5
            }
            None => instant,
        };
        self.last = Some((now, completed_bytes, transfer_id));
        self.smoothed = Some(smoothed);
        Some(smoothed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileTransferProgress {
    pub transfer_id: [u8; 16],
    pub completed_bytes: u64,
    pub total_bytes: u64,
}

/// Progress reported while serving one Lane 4 manifest or file-range stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lane4ServeProgress {
    pub transfer_id: [u8; 16],
    /// Manifest requests report `None`; file-range requests report the entry.
    pub file_index: Option<u32>,
    pub completed_bytes: u64,
    pub total_bytes: u64,
}

pub fn progress_percent(completed_bytes: u64, total_bytes: u64) -> u8 {
    if total_bytes == 0 || completed_bytes >= total_bytes {
        return 100;
    }
    let percent = u128::from(completed_bytes).saturating_mul(100) / u128::from(total_bytes);
    u8::try_from(percent).unwrap_or(100)
}

#[derive(Debug, Clone)]
pub struct LocalFileOffer {
    pub manifest: BulkManifest,
    pub sources: Vec<Option<ScannedSource>>,
    pub preview_names: Vec<String>,
}

/// Check that a manifest matches the user-visible offer summary before a
/// direct offer is accepted or routed.
pub fn manifest_matches_summary(manifest: &BulkManifest, summary: &FileOfferSummary) -> bool {
    let Ok(entries) = u32::try_from(manifest.entries.len()) else {
        return false;
    };
    let Some(total_bytes) = fs_safe::manifest_total_bytes(manifest) else {
        return false;
    };
    if summary.entries != entries
        || summary.total_bytes != total_bytes
        || summary.skipped_symlinks != manifest.skipped_symlinks
    {
        return false;
    }
    if !summary.preview_names.is_empty() {
        let mut names = Vec::new();
        for entry in &manifest.entries {
            let Some(top) = entry.rel_path.split('/').next() else {
                continue;
            };
            if !names.iter().any(|name| name == top) {
                names.push(top.to_owned());
                if names.len() >= limina_proto::FILE_OFFER_PREVIEW_NAMES_MAX {
                    break;
                }
            }
        }
        let preview_names = limina_proto::sanitize_file_preview_names(names);
        if preview_names != summary.preview_names {
            return false;
        }
    }
    true
}

impl LocalFileOffer {
    pub fn summary(&self) -> FileOfferSummary {
        FileOfferSummary {
            entries: u32::try_from(self.manifest.entries.len()).unwrap_or(u32::MAX),
            total_bytes: fs_safe::manifest_total_bytes(&self.manifest).unwrap_or(0),
            skipped_symlinks: self.manifest.skipped_symlinks,
            preview_names: self.preview_names.clone(),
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
    let mut names = Vec::new();
    for entry in &manifest.entries {
        let Some(top) = entry.rel_path.split('/').next() else {
            continue;
        };
        if !names.iter().any(|name| name == top) {
            names.push(top.to_owned());
            if names.len() >= limina_proto::FILE_OFFER_PREVIEW_NAMES_MAX {
                break;
            }
        }
    }
    let preview_names = limina_proto::sanitize_file_preview_names(names);
    Ok(LocalFileOffer {
        manifest,
        sources,
        preview_names,
    })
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
pub async fn serve_lane4_request<C: BulkStreamClient + ?Sized>(
    client: &C,
    transfer_id: [u8; 16],
    meta_cbor: &[u8],
    offer: &LocalFileOffer,
    lz4_allowed: bool,
) -> Result<(), String> {
    serve_lane4_request_with_progress(client, transfer_id, meta_cbor, offer, lz4_allowed, |_| {})
        .await
}

/// Serve one inbound Lane 4 request and report per-chunk progress to `on_progress`.
pub async fn serve_lane4_request_with_progress<C: BulkStreamClient + ?Sized, F>(
    client: &C,
    transfer_id: [u8; 16],
    meta_cbor: &[u8],
    offer: &LocalFileOffer,
    lz4_allowed: bool,
    mut on_progress: F,
) -> Result<(), String>
where
    F: FnMut(Lane4ServeProgress),
{
    let header = lw::BulkFetchHeader::decode_meta(meta_cbor)
        .map_err(|_| "invalid bulk request".to_owned())?;
    if header.offer_id != offer.manifest.offer_id {
        return Err("bulk request offer mismatch".to_owned());
    }
    match header.mode {
        BulkFetchMode::ManifestOnly => {
            serve_manifest(
                client,
                transfer_id,
                &header,
                offer,
                lz4_allowed,
                &mut on_progress,
            )
            .await
        }
        BulkFetchMode::FileRange { .. } => {
            serve_file_range(
                client,
                transfer_id,
                &header,
                offer,
                lz4_allowed,
                &mut on_progress,
            )
            .await
        }
    }
}

async fn send_rejection<C: BulkStreamClient + ?Sized>(
    client: &C,
    transfer_id: [u8; 16],
    header: &BulkFetchHeader,
    code: BulkRejectCode,
    detail: &str,
) -> Result<(), String> {
    let frame = encode_reply(&reject(code, detail), header)?;
    let (_read, mut write) = client
        .open_bulk_stream(
            transfer_id,
            limina_ipc::BulkStreamRole::ServeOffer {
                offer_id: header.offer_id,
            },
            0,
        )
        .await
        .map_err(|err| err.to_string())?;
    write_all_timed(&mut write, &frame).await?;
    finish_timed(&mut write).await
}

async fn reject_request<C: BulkStreamClient + ?Sized>(
    client: &C,
    transfer_id: [u8; 16],
    header: &BulkFetchHeader,
    code: BulkRejectCode,
    detail: &str,
) -> Result<(), String> {
    send_rejection(client, transfer_id, header, code, detail).await?;
    Err(detail.to_owned())
}

async fn serve_manifest<C: BulkStreamClient + ?Sized, F>(
    client: &C,
    transfer_id: [u8; 16],
    header: &BulkFetchHeader,
    offer: &LocalFileOffer,
    lz4_allowed: bool,
    on_progress: &mut F,
) -> Result<(), String>
where
    F: FnMut(Lane4ServeProgress),
{
    let encoded = match lw::encode_manifest_only(&offer.manifest, lz4_allowed) {
        Ok(encoded) => encoded,
        Err(_) => {
            return reject_request(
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
        .open_bulk_stream(
            transfer_id,
            limina_ipc::BulkStreamRole::ServeOffer {
                offer_id: header.offer_id,
            },
            u64::from(lw::MAX_MANIFEST_UNCOMPRESSED_BYTES),
        )
        .await
        .map_err(|err| err.to_string())?;
    write_all_timed(&mut write, &reply).await?;
    write_all_timed(&mut write, &encoded.bytes).await?;
    finish_timed(&mut write).await?;
    on_progress(Lane4ServeProgress {
        transfer_id,
        file_index: None,
        completed_bytes: total_bytes,
        total_bytes,
    });
    Ok(())
}

async fn serve_file_range<C: BulkStreamClient + ?Sized, F>(
    client: &C,
    transfer_id: [u8; 16],
    header: &BulkFetchHeader,
    offer: &LocalFileOffer,
    lz4_allowed: bool,
    on_progress: &mut F,
) -> Result<(), String>
where
    F: FnMut(Lane4ServeProgress),
{
    let BulkFetchMode::FileRange {
        file_index,
        start_offset,
    } = header.mode
    else {
        return Err("bulk request is not a file range".to_owned());
    };
    let Some(entry_index) = usize::try_from(file_index).ok() else {
        return reject_request(
            client,
            transfer_id,
            header,
            BulkRejectCode::InvalidIndex,
            "file index is unavailable",
        )
        .await;
    };
    let Some(entry) = offer.manifest.entries.get(entry_index) else {
        return reject_request(
            client,
            transfer_id,
            header,
            BulkRejectCode::InvalidIndex,
            "file index is unavailable",
        )
        .await;
    };
    if entry.entry_kind != BulkEntryKind::File {
        return reject_request(
            client,
            transfer_id,
            header,
            BulkRejectCode::InvalidIndex,
            "manifest entry is not a file",
        )
        .await;
    }
    if start_offset > entry.size {
        return reject_request(
            client,
            transfer_id,
            header,
            BulkRejectCode::InvalidOffset,
            "start offset is beyond the file size",
        )
        .await;
    }
    let Some(source) = offer.sources.get(entry_index).and_then(Option::as_ref) else {
        return reject_request(
            client,
            transfer_id,
            header,
            BulkRejectCode::SourceReadError,
            "local file source is unavailable",
        )
        .await;
    };
    let Ok(file) = fs_safe::open_scanned_source(source) else {
        return reject_request(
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
            return reject_request(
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
        return reject_request(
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
        .open_bulk_stream(
            transfer_id,
            limina_ipc::BulkStreamRole::ServeOffer {
                offer_id: header.offer_id,
            },
            remaining,
        )
        .await
        .map_err(|err| err.to_string())?;
    write_all_timed(&mut write, &reply).await?;

    // Hashing a long resume prefix can exceed the rendezvous timeout, so the
    // service stream is already open before the blocking worker starts.
    let (frame_tx, mut frame_rx) = mpsc::channel::<(Vec<u8>, u64)>(FILE_PIPELINE_BLOCKS);
    let worker = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let mut file = file;
        let mut hasher = lw::StreamHasher::new(file_size);
        let mut buffer = vec![0u8; FILE_IO_BUFFER_BYTES];
        let mut prefix_remaining = start_offset;
        while prefix_remaining > 0 {
            let take = usize::try_from(prefix_remaining.min(buffer.len() as u64)).unwrap_or(0);
            let Some(slice) = buffer.get_mut(..take) else {
                return Err("file buffer overflow".to_owned());
            };
            file.read_exact(slice).map_err(|err| err.to_string())?;
            hasher
                .update(slice)
                .map_err(|_| "file size overflow".to_owned())?;
            prefix_remaining = prefix_remaining.saturating_sub(take as u64);
        }
        let mut offset = start_offset;
        loop {
            let take =
                usize::try_from((file_size - offset).min(MAX_FILE_CHUNK_BYTES as u64)).unwrap_or(0);
            let final_chunk = offset.saturating_add(take as u64) >= file_size;
            let mut slice = vec![0u8; take];
            if take > 0 {
                file.read_exact(&mut slice).map_err(|err| err.to_string())?;
                hasher
                    .update(&slice)
                    .map_err(|_| "file size overflow".to_owned())?;
            }
            let digest = final_chunk.then(|| hasher.clone().finalize());
            let chunk = FileRangeChunk::from_data(&slice, final_chunk, digest, lz4_allowed)
                .map_err(|_| "cannot encode file chunk".to_owned())?;
            let encoded = lw::encode_file_range_chunk(&chunk).map_err(|err| err.to_string())?;
            let chunk_len = u64::try_from(take).unwrap_or(u64::MAX);
            if frame_tx.blocking_send((encoded, chunk_len)).is_err() {
                return Ok(());
            }
            if final_chunk {
                return Ok(());
            }
            offset = offset.saturating_add(take as u64);
        }
    });

    let mut write_result = Ok(());
    let mut served = 0u64;
    while let Some((frame, chunk_len)) = frame_rx.recv().await {
        if let Err(err) = write_all_timed(&mut write, &frame).await {
            write_result = Err(err);
            break;
        }
        served = served.saturating_add(chunk_len);
        on_progress(Lane4ServeProgress {
            transfer_id,
            file_index: Some(file_index),
            completed_bytes: start_offset.saturating_add(served).min(file_size),
            total_bytes: file_size,
        });
    }
    drop(frame_rx);
    let worker_result = worker
        .await
        .map_err(|_| "file chunk task failed".to_owned())?;
    write_result?;
    worker_result?;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileListRejection {
    NotFileList,
    Rejected,
}

/// Classify a local clipboard file list (`text/uri-list` or GNOME copied-files)
/// into existing local paths outside every managed receive root.
pub fn classify_file_paths(
    mime: &str,
    bytes: &[u8],
    received_roots: &[PathBuf],
) -> Result<Vec<PathBuf>, FileListRejection> {
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let paths = if base == limina_proto::URI_LIST_MIME {
        let uris =
            crate::policy::parse_uri_list(bytes).map_err(|_| FileListRejection::NotFileList)?;
        if !uris
            .iter()
            .any(|uri| uri.to_ascii_lowercase().starts_with("file:"))
        {
            return Err(FileListRejection::NotFileList);
        }
        let mut paths = Vec::new();
        let mut fallback_to_text = false;
        for uri in &uris {
            let Some(path) = crate::policy::file_uri_to_path(uri) else {
                fallback_to_text = true;
                continue;
            };
            if !path.exists() {
                fallback_to_text = true;
                continue;
            }
            if crate::loop_guard::is_under_received_roots(&path, received_roots) {
                return Err(FileListRejection::Rejected);
            }
            paths.push(path);
        }
        if fallback_to_text || paths.is_empty() {
            return Err(FileListRejection::NotFileList);
        }
        paths
    } else if base == limina_proto::GNOME_COPIED_FILES_MIME {
        let text = std::str::from_utf8(bytes).map_err(|_| FileListRejection::Rejected)?;
        let mut lines = text.lines();
        let action = lines
            .next()
            .map(str::trim)
            .ok_or(FileListRejection::Rejected)?;
        if !action.eq_ignore_ascii_case("copy") {
            return Err(FileListRejection::Rejected);
        }
        let mut paths = Vec::new();
        let mut fallback_to_text = false;
        for raw in lines {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            let path = if line.starts_with("file://") {
                crate::policy::file_uri_to_path(line)
            } else if line.starts_with('/') {
                Some(PathBuf::from(line))
            } else {
                None
            }
            .ok_or(FileListRejection::Rejected)?;
            if !path.exists() {
                fallback_to_text = true;
                continue;
            }
            if crate::loop_guard::is_under_received_roots(&path, received_roots) {
                return Err(FileListRejection::Rejected);
            }
            paths.push(path);
        }
        if fallback_to_text {
            return Err(FileListRejection::NotFileList);
        }
        if paths.is_empty() {
            return Err(FileListRejection::Rejected);
        }
        paths
    } else {
        return Err(FileListRejection::NotFileList);
    };
    Ok(paths)
}

/// Decode a local clipboard file list into existing local paths.
pub fn decode_file_paths(
    mime: &str,
    bytes: &[u8],
    received_roots: &[PathBuf],
) -> Option<Vec<PathBuf>> {
    classify_file_paths(mime, bytes, received_roots).ok()
}

fn push_file_uri(out: &mut String, path: &Path) {
    let text = path.to_string_lossy();
    if text.starts_with('/') {
        out.push_str("file://");
        out.push_str(&percent_encode_path(&text));
    } else {
        out.push_str("file:///");
        out.push_str(&percent_encode_path(&text.replace('\\', "/")));
    }
}

/// Encode received absolute paths as a `text/uri-list` clipboard payload.
pub fn encode_uri_list(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::new();
    for path in paths {
        push_file_uri(&mut out, path);
        out.push_str("\r\n");
    }
    out.into_bytes()
}

/// Encode received absolute paths as `x-special/gnome-copied-files`.
pub fn encode_gnome_copied_files(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::from("copy\n");
    for path in paths {
        push_file_uri(&mut out, path);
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
    /// Verified BLAKE3 digest for each manifest entry, aligned by index.
    /// Directory entries use `None`.
    pub digests: Vec<Option<[u8; 32]>>,
}

#[derive(Debug)]
pub enum ReceiveError {
    Rejected(String),
    Protocol(&'static str),
    InvalidManifest(&'static str),
    ExistingConflict(&'static str),
    Disk(String),
    Io(io::Error),
}

impl ReceiveError {
    /// Whether a failed receive can be resumed by retrying the same offer.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Rejected(_)
            | Self::InvalidManifest(_)
            | Self::ExistingConflict(_)
            | Self::Disk(_) => false,
            Self::Protocol(detail) => matches!(
                *detail,
                "bulk stream read timed out"
                    | "bulk fetch reply timed out"
                    | "bulk fetch timed out"
            ),
            Self::Io(err) => is_transient_io(err),
        }
    }
}

fn is_transient_io(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::TimedOut
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::HostUnreachable
    )
}

impl fmt::Display for ReceiveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(detail) => write!(formatter, "file offer rejected: {detail}"),
            Self::Protocol(detail) => write!(formatter, "file transfer protocol: {detail}"),
            Self::InvalidManifest(detail) => write!(formatter, "invalid file manifest: {detail}"),
            Self::ExistingConflict(detail) => {
                write!(formatter, "existing destination conflict: {detail}")
            }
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

fn verify_final_digest(
    path: &Path,
    expected_size: u64,
    expected_digest: &[u8; 32],
) -> Result<bool, ReceiveError> {
    let mut file = match fs_safe::open_source_regular(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) if err.kind() == io::ErrorKind::InvalidInput => {
            return Err(ReceiveError::ExistingConflict(
                "existing destination is not a regular file",
            ));
        }
        Err(err) => return Err(ReceiveError::Io(err)),
    };
    if file.metadata()?.len() != expected_size {
        return Ok(false);
    }
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let Some(chunk) = buffer.get(..read) else {
            return Err(ReceiveError::Protocol("file hash buffer overflow"));
        };
        hasher.update(chunk);
        let read =
            u64::try_from(read).map_err(|_| ReceiveError::Protocol("file hash length overflow"))?;
        total = total
            .checked_add(read)
            .ok_or(ReceiveError::Protocol("file hash overflow"))?;
        if total > expected_size {
            return Ok(false);
        }
    }
    Ok(total == expected_size && *hasher.finalize().as_bytes() == *expected_digest)
}

fn reconcile_existing_final(
    final_root: &Path,
    final_relative: &str,
    expected_size: u64,
    digest: &[u8; 32],
) -> Result<(), ReceiveError> {
    let final_path = final_root.join(final_relative);
    let metadata = match fs::symlink_metadata(&final_path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(ReceiveError::ExistingConflict(
                "destination vanished during promotion",
            ));
        }
        Err(err) => return Err(ReceiveError::Io(err)),
    };
    if fs_safe::is_link_or_reparse(&metadata) || !metadata.is_file() {
        return Err(ReceiveError::ExistingConflict(
            "existing destination is not a regular file",
        ));
    }
    if metadata.len() != expected_size {
        return Err(ReceiveError::ExistingConflict(
            "existing destination size mismatch",
        ));
    }
    if verify_final_digest(&final_path, expected_size, digest)? {
        Ok(())
    } else {
        Err(ReceiveError::ExistingConflict(
            "existing destination digest mismatch",
        ))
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
        match fs_safe::rename_between(partial_root, part_relative, final_root, final_relative) {
            Ok(()) => {}
            Err(fs_safe::OpenError::Io(err)) if err.kind() == io::ErrorKind::AlreadyExists => {
                return reconcile_existing_final(final_root, final_relative, size, digest);
            }
            Err(_) => return Err(ReceiveError::InvalidManifest("unsafe final path")),
        }
        let final_path = final_root.join(final_relative);
        let file = fs_safe::open_regular_readonly(&final_path)
            .map_err(|_| ReceiveError::Io(io::Error::other("received file reopen failed")))?;
        fs_safe::set_file_metadata(&file.file, mtime_unix, executable)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let part_path = fs_safe::safe_join_relative(partial_root, part_relative)?;
        let final_path = fs_safe::safe_join_relative(final_root, final_relative)?;
        match fs_safe::promote_part_new(&part_path, &final_path, size, digest) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                return reconcile_existing_final(final_root, final_relative, size, digest);
            }
            Err(err) => return Err(ReceiveError::Io(err)),
        }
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

struct DownloadContext<'a, C: BulkStreamClient + ?Sized> {
    client: &'a C,
    peer_id: limina_proto::PeerId,
    offer_id: [u8; 16],
    partial_root: &'a Path,
    final_root: &'a Path,
    total_bytes: u64,
}

async fn fetch_file_digest<C: BulkStreamClient + ?Sized>(
    ctx: &DownloadContext<'_, C>,
    file_index: usize,
    entry: &lw::BulkEntry,
) -> Result<[u8; 32], ReceiveError> {
    let file_index_u32 =
        u32::try_from(file_index).map_err(|_| ReceiveError::Protocol("file index overflow"))?;
    let transfer_id = new_transfer_id()?;
    let mut fetch = open_lane4_fetch_with(
        ctx.client,
        ctx.peer_id,
        ctx.offer_id,
        transfer_id,
        lw::BulkFetchMode::FileRange {
            file_index: file_index_u32,
            start_offset: entry.size,
        },
        0,
    )
    .await?;
    if fetch.total_bytes() != entry.size {
        return Err(ReceiveError::Protocol("file size mismatch"));
    }
    let chunk = fetch.read_chunk().await?;
    let payload = chunk
        .decoded_payload()
        .map_err(|_| ReceiveError::Protocol("invalid chunk payload"))?;
    if !chunk.final_chunk || !payload.is_empty() {
        return Err(ReceiveError::Protocol("unexpected digest probe chunk"));
    }
    chunk
        .digest
        .ok_or(ReceiveError::Protocol("missing file digest"))
}

async fn existing_final_matches<C: BulkStreamClient + ?Sized>(
    ctx: &DownloadContext<'_, C>,
    file_index: usize,
    entry: &lw::BulkEntry,
) -> Result<Option<[u8; 32]>, ReceiveError> {
    let final_path = ctx.final_root.join(&entry.rel_path);
    let metadata = match fs::symlink_metadata(&final_path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(ReceiveError::Io(err)),
    };
    if fs_safe::is_link_or_reparse(&metadata) || !metadata.is_file() {
        return Err(ReceiveError::ExistingConflict(
            "existing destination is not a regular file",
        ));
    }
    if metadata.len() != entry.size {
        return Err(ReceiveError::ExistingConflict(
            "existing destination size mismatch",
        ));
    }
    let digest = fetch_file_digest(ctx, file_index, entry).await?;
    let size = entry.size;
    let matches =
        tokio::task::spawn_blocking(move || verify_final_digest(&final_path, size, &digest))
            .await
            .map_err(|_| {
                ReceiveError::Io(io::Error::other("existing file verify task failed"))
            })??;
    if !matches {
        return Err(ReceiveError::ExistingConflict(
            "existing destination digest mismatch",
        ));
    }
    Ok(Some(digest))
}

async fn download_file<C: BulkStreamClient + ?Sized, F>(
    ctx: &DownloadContext<'_, C>,
    file_index: usize,
    entry: &lw::BulkEntry,
    base_done: u64,
    on_progress: &mut F,
) -> Result<[u8; 32], ReceiveError>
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
    let file_index_u32 =
        u32::try_from(file_index).map_err(|_| ReceiveError::Protocol("file index overflow"))?;
    let transfer_id = new_transfer_id()?;
    let max_bytes = entry.size.saturating_sub(offset);
    let mut fetch = open_lane4_fetch_with(
        ctx.client,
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

    let (chunk_tx, chunk_rx) = mpsc::channel::<lw::FileRangeChunk>(FILE_PIPELINE_BLOCKS);
    let (progress_tx, mut progress_rx) = mpsc::channel::<u64>(FILE_PIPELINE_BLOCKS * 4);
    let entry_size = entry.size;
    let partial_root_owned = partial_root.to_path_buf();
    let final_root_owned = final_root.to_path_buf();
    let part_relative_owned = part_relative.clone();
    let entry_owned = entry.clone();
    let resume_offset = offset;
    let mut worker = tokio::task::spawn_blocking(move || -> Result<[u8; 32], ReceiveError> {
        let mut file = file;
        let mut chunk_rx = chunk_rx;
        let mut hasher = lw::StreamHasher::new(entry_size);
        if resume_offset > 0 {
            file.seek(SeekFrom::Start(0))?;
            let mut remaining = resume_offset;
            let mut buffer = vec![0u8; FILE_IO_BUFFER_BYTES];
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
        }
        let mut written = resume_offset;
        while let Some(chunk) = chunk_rx.blocking_recv() {
            let payload = chunk
                .decoded_payload()
                .map_err(|_| ReceiveError::Protocol("invalid chunk payload"))?;
            let len = u64::try_from(payload.len())
                .map_err(|_| ReceiveError::Protocol("file chunk length overflow"))?;
            let next = written
                .checked_add(len)
                .ok_or(ReceiveError::Protocol("file length overflow"))?;
            if next > entry_size {
                return Err(ReceiveError::Protocol("file chunk exceeds entry size"));
            }
            if !payload.is_empty() {
                file.write_all(&payload)?;
            }
            hasher
                .update(&payload)
                .map_err(|_| ReceiveError::Protocol("file hash overflow"))?;
            written = next;
            let _ = progress_tx.try_send(written);
            if chunk.final_chunk {
                let digest = chunk
                    .digest
                    .ok_or(ReceiveError::Protocol("missing file digest"))?;
                if written != entry_size {
                    return Err(ReceiveError::Protocol("file length mismatch"));
                }
                if hasher.hashed_bytes() != entry_size || hasher.finalize() != digest {
                    return Err(ReceiveError::Protocol("file digest mismatch"));
                }
                drop(file);
                finish_part_file(
                    &partial_root_owned,
                    &part_relative_owned,
                    &final_root_owned,
                    &entry_owned.rel_path,
                    &entry_owned,
                    &digest,
                )?;
                return Ok(digest);
            }
        }
        Err(ReceiveError::Protocol(
            "file worker exited before final chunk",
        ))
    });

    let mut stream_error: Option<ReceiveError> = None;
    loop {
        let chunk = tokio::select! {
            biased;
            result = &mut worker => {
                while let Ok(completed) = progress_rx.try_recv() {
                    on_progress(FileTransferProgress {
                        transfer_id,
                        completed_bytes: base_done.saturating_add(completed),
                        total_bytes,
                    });
                }
                return match result {
                    Ok(Err(err)) => Err(err),
                    Ok(Ok(_)) => Err(ReceiveError::Protocol("file worker exited before final chunk")),
                    Err(_) => Err(ReceiveError::Io(io::Error::other("file chunk task failed"))),
                };
            }
            chunk = fetch.read_chunk() => match chunk {
                Ok(chunk) => chunk,
                Err(err) => {
                    stream_error = Some(err.into());
                    break;
                }
            },
        };
        let len = u64::from(chunk.uncompressed_len);
        let Some(next) = offset.checked_add(len) else {
            stream_error = Some(ReceiveError::Protocol("file length overflow"));
            break;
        };
        if next > entry.size {
            stream_error = Some(ReceiveError::Protocol("file chunk exceeds entry size"));
            break;
        }
        if chunk.final_chunk {
            if next != entry.size {
                stream_error = Some(ReceiveError::Protocol("file length mismatch"));
                break;
            }
            if chunk.digest.is_none() {
                stream_error = Some(ReceiveError::Protocol("missing file digest"));
                break;
            }
        }
        let final_chunk = chunk.final_chunk;
        if chunk_tx.send(chunk).await.is_err() {
            stream_error = Some(ReceiveError::Io(io::Error::other("file chunk task failed")));
            break;
        }
        offset = next;
        while let Ok(completed) = progress_rx.try_recv() {
            on_progress(FileTransferProgress {
                transfer_id,
                completed_bytes: base_done.saturating_add(completed),
                total_bytes,
            });
        }
        if final_chunk {
            break;
        }
    }
    drop(chunk_tx);
    let worker_result = worker
        .await
        .map_err(|_| ReceiveError::Io(io::Error::other("file chunk task failed")))?;
    while let Ok(completed) = progress_rx.try_recv() {
        on_progress(FileTransferProgress {
            transfer_id,
            completed_bytes: base_done.saturating_add(completed),
            total_bytes,
        });
    }
    if let Some(err) = stream_error {
        return Err(err);
    }
    worker_result
}

/// Fetch, validate, and materialize a remote file offer into the managed
/// receive cache. Returns the real local paths that should be placed on the
/// system clipboard.
pub async fn receive_offer<C: BulkStreamClient + ?Sized>(
    client: &C,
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

pub async fn receive_offer_with_progress<C: BulkStreamClient + ?Sized, F>(
    client: &C,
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
    let result = receive_offer_inner(
        client,
        cache_root,
        peer_id,
        offer_id,
        expected_total_bytes,
        max_total_bytes,
        &mut on_progress,
    )
    .await;
    match result {
        Ok(offer) => {
            let _ = cache::remove_offer_parts_in(cache_root, &offer_id);
            let _ = cache::touch_offer(&offer.directory);
            Ok(offer)
        }
        Err(err) => {
            if !err.is_retryable() {
                let _ = cache::remove_offer_parts_in(cache_root, &offer_id);
            }
            Err(err)
        }
    }
}

async fn receive_offer_inner<C: BulkStreamClient + ?Sized, F>(
    client: &C,
    cache_root: &Path,
    peer_id: limina_proto::PeerId,
    offer_id: [u8; 16],
    expected_total_bytes: u64,
    max_total_bytes: u64,
    on_progress: &mut F,
) -> Result<ReceivedFileOffer, ReceiveError>
where
    F: FnMut(FileTransferProgress),
{
    cache::prepare_root(cache_root)?;
    let manifest_transfer = new_transfer_id()?;
    let mut manifest_fetch = open_lane4_fetch_with(
        client,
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
    let mut digests = vec![None; manifest.entries.len()];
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
            let digest =
                if let Some(digest) = existing_final_matches(&context, index, entry).await? {
                    let transfer_id = new_transfer_id()?;
                    on_progress(FileTransferProgress {
                        transfer_id,
                        completed_bytes: completed_before.saturating_add(entry.size),
                        total_bytes,
                    });
                    digest
                } else {
                    download_file(&context, index, entry, completed_before, on_progress).await?
                };
            let Some(slot) = digests.get_mut(index) else {
                return Err(ReceiveError::InvalidManifest(
                    "manifest digest index overflow",
                ));
            };
            *slot = Some(digest);
            completed_before = completed_before.saturating_add(entry.size);
        }
    }
    for entry in &manifest.entries {
        if entry.entry_kind == BulkEntryKind::Dir {
            ensure_final_dir(&final_root, &entry.rel_path)?;
        }
    }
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
        digests,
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
    #[cfg(unix)]
    use crate::ipc_client::ClipboardClient;
    #[cfg(unix)]
    use limina_ipc::{BulkStreamRole, Command, ControlConnection, Reply};
    #[cfg(unix)]
    use limina_proto::PeerId;
    #[cfg(unix)]
    use std::sync::{Arc, Mutex};
    #[cfg(unix)]
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[cfg(unix)]
    async fn test_accept_hello(listener: &mut limina_ipc::ControlListener) -> ControlConnection {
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

    #[cfg(unix)]
    async fn test_read_command(connection: &mut ControlConnection) -> Option<Command> {
        let mut line = String::new();
        match connection.read_line(&mut line).await {
            Ok(0) | Err(_) => None,
            Ok(_) => serde_json::from_str(line.trim()).ok(),
        }
    }

    #[cfg(unix)]
    async fn test_accept_bulk(
        listener: &mut limina_ipc::ControlListener,
    ) -> (lw::BulkFetchHeader, ControlConnection) {
        let mut bulk = test_accept_hello(listener).await;
        let Some(Command::OpenBulkStream {
            role:
                BulkStreamRole::FetchFromPeer {
                    lane: 4, meta_cbor, ..
                },
            ..
        }) = test_read_command(&mut bulk).await
        else {
            panic!("missing bulk fetch");
        };
        let header = lw::BulkFetchHeader::decode_meta(&meta_cbor).expect("header");
        bulk.write_json_line(&Reply::ok("ready", None))
            .await
            .expect("ready");
        (header, bulk)
    }

    #[cfg(unix)]
    #[derive(Clone, Copy)]
    enum TestFetchBehavior {
        Full,
        WrongDigest,
        DropAfter(usize),
    }

    fn test_file_entry(rel_path: &str, size: u64) -> lw::BulkEntry {
        lw::BulkEntry {
            rel_path: rel_path.to_owned(),
            entry_kind: BulkEntryKind::File,
            size,
            mtime_unix: 0,
            executable: false,
        }
    }

    fn test_manifest(offer_id: [u8; 16], entries: Vec<lw::BulkEntry>) -> lw::BulkManifest {
        lw::BulkManifest {
            offer_id,
            entries,
            skipped_symlinks: 0,
        }
    }

    fn raw_file_uri(path: &Path) -> String {
        let text = path.to_string_lossy();
        if text.starts_with('/') {
            format!("file://{text}")
        } else {
            format!("file:///{}", text.replace('\\', "/"))
        }
    }

    #[cfg(unix)]
    async fn spawn_test_lane4_server(
        mut listener: limina_ipc::ControlListener,
        manifest: lw::BulkManifest,
        files: Vec<Vec<u8>>,
        behaviors: Vec<TestFetchBehavior>,
        requests: Arc<Mutex<Vec<(u32, u64)>>>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let _command = test_accept_hello(&mut listener).await;
            let mut subscription = test_accept_hello(&mut listener).await;
            assert!(matches!(
                test_read_command(&mut subscription).await,
                Some(Command::ClipboardSubscribe)
            ));
            subscription
                .write_json_line(&Reply::ok("subscribed", None))
                .await
                .expect("ack");

            let encoded = lw::encode_manifest_only(&manifest, false).expect("manifest");
            let manifest_len = u64::from(encoded.uncompressed_len);
            let manifest_bytes = encoded.bytes;
            let (header, bulk) = test_accept_bulk(&mut listener).await;
            assert_eq!(header.mode, lw::BulkFetchMode::ManifestOnly);
            let reply = lw::encode_bulk_reply(
                &lw::BulkFetchReply::Ok {
                    total_bytes: manifest_len,
                },
                &header,
            )
            .expect("reply");
            let (mut read, mut write) = bulk.into_split();
            let _ = &mut read;
            write.write_all(&reply).await.expect("reply write");
            write
                .write_all(&manifest_bytes)
                .await
                .expect("manifest write");
            write.flush().await.expect("flush");

            for behavior in behaviors {
                let (header, bulk) = test_accept_bulk(&mut listener).await;
                let lw::BulkFetchMode::FileRange {
                    file_index,
                    start_offset,
                } = header.mode
                else {
                    panic!("missing file range fetch");
                };
                requests
                    .lock()
                    .expect("requests")
                    .push((file_index, start_offset));
                let content = files
                    .get(usize::try_from(file_index).expect("file index"))
                    .expect("file index");
                let total_bytes = u64::try_from(content.len()).expect("file length");
                let reply = lw::encode_bulk_reply(&lw::BulkFetchReply::Ok { total_bytes }, &header)
                    .expect("reply");
                let (mut read, mut write) = bulk.into_split();
                let _ = &mut read;
                write.write_all(&reply).await.expect("reply write");
                let offset = usize::try_from(start_offset).expect("start offset");
                let suffix = content.get(offset..).expect("suffix");
                let digest = lw::blake3_digest(content);
                match behavior {
                    TestFetchBehavior::Full | TestFetchBehavior::WrongDigest => {
                        let expected_digest = if matches!(behavior, TestFetchBehavior::Full) {
                            digest
                        } else {
                            [0u8; 32]
                        };
                        let chunk_size =
                            usize::try_from(lw::MAX_FILE_CHUNK_BYTES).expect("chunk size");
                        let mut chunk_start = 0usize;
                        loop {
                            let chunk_end =
                                chunk_start.saturating_add(chunk_size).min(suffix.len());
                            let part = suffix.get(chunk_start..chunk_end).expect("chunk part");
                            let final_chunk = chunk_end >= suffix.len();
                            let digest = final_chunk.then_some(expected_digest);
                            let chunk = FileRangeChunk::from_data(part, final_chunk, digest, false)
                                .expect("chunk");
                            let bytes =
                                lw::encode_file_range_chunk(&chunk).expect("chunk encoding");
                            write.write_all(&bytes).await.expect("chunk write");
                            if final_chunk {
                                break;
                            }
                            chunk_start = chunk_end;
                        }
                        write.flush().await.expect("flush");
                    }
                    TestFetchBehavior::DropAfter(count) => {
                        let prefix = suffix.get(..count).expect("prefix");
                        let chunk =
                            FileRangeChunk::from_data(prefix, false, None, false).expect("chunk");
                        let bytes = lw::encode_file_range_chunk(&chunk).expect("chunk encoding");
                        write.write_all(&bytes).await.expect("chunk write");
                        write.flush().await.expect("flush");
                        break;
                    }
                }
            }
        })
    }

    #[test]
    fn manifest_matches_summary_checks_entries_total_and_skipped_count() {
        let manifest = test_manifest(
            [0x31; 16],
            vec![test_file_entry("a.bin", 5), test_file_entry("b.bin", 7)],
        );
        let summary = FileOfferSummary {
            entries: 2,
            total_bytes: 12,
            skipped_symlinks: 0,
            preview_names: vec!["a.bin".to_owned(), "b.bin".to_owned()],
        };
        assert!(manifest_matches_summary(&manifest, &summary));
        let wrong_entries = FileOfferSummary {
            entries: 1,
            ..summary.clone()
        };
        assert!(!manifest_matches_summary(&manifest, &wrong_entries));
        let wrong_total = FileOfferSummary {
            total_bytes: 11,
            ..summary.clone()
        };
        assert!(!manifest_matches_summary(&manifest, &wrong_total));
        let wrong_skips = FileOfferSummary {
            skipped_symlinks: 1,
            ..summary.clone()
        };
        assert!(!manifest_matches_summary(&manifest, &wrong_skips));
        let named = FileOfferSummary {
            preview_names: vec!["a.bin".to_owned(), "b.bin".to_owned()],
            ..summary.clone()
        };
        assert!(manifest_matches_summary(&manifest, &named));
        let wrong_name = FileOfferSummary {
            preview_names: vec!["c.bin".to_owned()],
            ..summary.clone()
        };
        assert!(!manifest_matches_summary(&manifest, &wrong_name));
        let legacy_empty_preview = FileOfferSummary {
            preview_names: Vec::new(),
            ..summary
        };
        assert!(manifest_matches_summary(&manifest, &legacy_empty_preview));
        let mut renamed = manifest.clone();
        if let Some(entry) = renamed.entries.get_mut(0) {
            entry.rel_path = "c.bin".to_owned();
        }
        assert!(!manifest_matches_summary(&renamed, &named));
        let mut executable_diff = manifest;
        if let Some(entry) = executable_diff.entries.get_mut(0) {
            entry.executable = true;
        }
        assert!(manifest_matches_summary(&executable_diff, &named));
    }

    #[test]
    fn progress_percent_reports_complete_for_zero_byte_and_large_totals() {
        assert_eq!(progress_percent(0, 0), 100);
        assert_eq!(progress_percent(0, 10), 0);
        assert_eq!(progress_percent(5, 10), 50);
        assert_eq!(progress_percent(10, 10), 100);
        assert_eq!(progress_percent(11, 10), 100);
    }

    #[test]
    fn receive_error_retryability_classifies_transport_and_local_failures() {
        assert!(
            ReceiveError::Io(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")).is_retryable()
        );
        assert!(
            ReceiveError::Io(io::Error::new(io::ErrorKind::ConnectionReset, "reset"))
                .is_retryable()
        );
        assert!(
            ReceiveError::Io(io::Error::new(io::ErrorKind::TimedOut, "timeout")).is_retryable()
        );
        assert!(ReceiveError::Protocol("bulk stream read timed out").is_retryable());
        assert!(ReceiveError::Protocol("bulk fetch reply timed out").is_retryable());
        assert!(ReceiveError::Protocol("bulk fetch timed out").is_retryable());
        assert!(!ReceiveError::Protocol("file digest mismatch").is_retryable());
        assert!(!ReceiveError::InvalidManifest("bad manifest").is_retryable());
        assert!(!ReceiveError::Rejected("denied".to_owned()).is_retryable());
        assert!(!ReceiveError::Disk("full".to_owned()).is_retryable());
        assert!(!ReceiveError::ExistingConflict("mismatch").is_retryable());
        assert!(
            !ReceiveError::Io(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
                .is_retryable()
        );
        assert!(
            !ReceiveError::Io(io::Error::new(io::ErrorKind::InvalidData, "invalid")).is_retryable()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn transient_fetch_failure_preserves_partial_and_resumes_with_prefix_digest() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_root = temp.path().join("received");
        let offer_id = [0x21u8; 16];
        let content = b"abcdefgh".to_vec();
        let manifest = test_manifest(
            offer_id,
            vec![test_file_entry(
                "a.bin",
                u64::try_from(content.len()).expect("size"),
            )],
        );
        let first_socket = temp.path().join("first.sock");
        let first_listener = limina_ipc::bind(&first_socket).await.expect("bind");
        let first_requests = Arc::new(Mutex::new(Vec::new()));
        let first_server = spawn_test_lane4_server(
            first_listener,
            manifest.clone(),
            vec![content.clone()],
            vec![TestFetchBehavior::DropAfter(4)],
            Arc::clone(&first_requests),
        )
        .await;
        let first_client = ClipboardClient::connect(&first_socket, "test")
            .await
            .expect("connect");
        let err = receive_offer(
            &first_client,
            &cache_root,
            PeerId([6u8; 16]),
            offer_id,
            u64::try_from(content.len()).expect("size"),
            1024 * 1024,
        )
        .await
        .expect_err("transient failure");
        assert!(err.is_retryable(), "unexpected error: {err}");
        first_server.await.expect("server");

        let partial_root = cache::partial_offer_dir(&cache_root, &offer_id);
        let part_path = partial_root.join("a.bin.limina.part");
        assert_eq!(
            std::fs::read(&part_path).expect("partial retained"),
            b"abcd"
        );
        assert!(
            !cache::offer_dir(&cache_root, &offer_id)
                .join("a.bin")
                .exists()
        );

        let retry_socket = temp.path().join("retry.sock");
        let retry_listener = limina_ipc::bind(&retry_socket).await.expect("bind");
        let retry_requests = Arc::new(Mutex::new(Vec::new()));
        let retry_server = spawn_test_lane4_server(
            retry_listener,
            manifest,
            vec![content.clone()],
            vec![TestFetchBehavior::Full],
            Arc::clone(&retry_requests),
        )
        .await;
        let retry_client = ClipboardClient::connect(&retry_socket, "test")
            .await
            .expect("connect");
        let received = receive_offer(
            &retry_client,
            &cache_root,
            PeerId([6u8; 16]),
            offer_id,
            u64::try_from(content.len()).expect("size"),
            1024 * 1024,
        )
        .await
        .expect("resume");
        retry_server.await.expect("server");
        assert_eq!(*retry_requests.lock().expect("requests"), vec![(0, 4)]);
        assert_eq!(
            std::fs::read(received.paths.first().expect("path")).expect("read"),
            content
        );
        assert!(!partial_root.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_retryable_fetch_failure_cleans_partial_tree() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_root = temp.path().join("received");
        let offer_id = [0x22u8; 16];
        let content = b"hello".to_vec();
        let manifest = test_manifest(
            offer_id,
            vec![test_file_entry(
                "a.txt",
                u64::try_from(content.len()).expect("size"),
            )],
        );
        let socket = temp.path().join("control.sock");
        let listener = limina_ipc::bind(&socket).await.expect("bind");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server = spawn_test_lane4_server(
            listener,
            manifest,
            vec![content.clone()],
            vec![TestFetchBehavior::WrongDigest],
            Arc::clone(&requests),
        )
        .await;
        let client = ClipboardClient::connect(&socket, "test")
            .await
            .expect("connect");
        let err = receive_offer(
            &client,
            &cache_root,
            PeerId([6u8; 16]),
            offer_id,
            u64::try_from(content.len()).expect("size"),
            1024 * 1024,
        )
        .await
        .expect_err("digest mismatch");
        assert!(!err.is_retryable(), "unexpected error: {err}");
        assert!(err.to_string().contains("digest mismatch"));
        server.await.expect("server");
        assert!(!cache::partial_offer_dir(&cache_root, &offer_id).exists());
        assert!(
            !cache::offer_dir(&cache_root, &offer_id)
                .join("a.txt")
                .exists()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn multi_file_resume_skips_verified_completed_file_and_downloads_remainder() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_root = temp.path().join("received");
        let offer_id = [0x33u8; 16];
        let first_content = b"hello".to_vec();
        let second_content = b"world!".to_vec();
        let total = u64::try_from(first_content.len() + second_content.len()).expect("total");
        let manifest = test_manifest(
            offer_id,
            vec![
                test_file_entry("a.txt", u64::try_from(first_content.len()).expect("size")),
                test_file_entry("b.txt", u64::try_from(second_content.len()).expect("size")),
            ],
        );
        let final_root = cache::prepare_offer_dir(&cache_root, &offer_id).expect("final dir");
        std::fs::write(final_root.join("a.txt"), &first_content).expect("completed file");
        let partial_root =
            cache::prepare_partial_offer_dir(&cache_root, &offer_id).expect("partial dir");
        std::fs::write(partial_root.join("b.txt.limina.part"), b"wor").expect("partial file");

        let socket = temp.path().join("control.sock");
        let listener = limina_ipc::bind(&socket).await.expect("bind");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server = spawn_test_lane4_server(
            listener,
            manifest,
            vec![first_content.clone(), second_content.clone()],
            vec![TestFetchBehavior::Full, TestFetchBehavior::Full],
            Arc::clone(&requests),
        )
        .await;
        let client = ClipboardClient::connect(&socket, "test")
            .await
            .expect("connect");
        let mut progress = Vec::new();
        let received = receive_offer_with_progress(
            &client,
            &cache_root,
            PeerId([6u8; 16]),
            offer_id,
            total,
            1024 * 1024,
            |event| progress.push(event),
        )
        .await
        .expect("receive");
        server.await.expect("server");
        assert_eq!(*requests.lock().expect("requests"), vec![(0, 5), (1, 3)]);
        assert_eq!(
            std::fs::read(received.directory.join("a.txt")).expect("a"),
            first_content
        );
        assert_eq!(
            std::fs::read(received.directory.join("b.txt")).expect("b"),
            second_content
        );
        assert_eq!(
            received.digests,
            vec![
                Some(lw::blake3_digest(&first_content)),
                Some(lw::blake3_digest(&second_content))
            ]
        );
        assert!(!partial_root.exists());
        assert!(progress.iter().any(|event| event.completed_bytes == 5));
        assert_eq!(
            progress
                .last()
                .map(|event| progress_percent(event.completed_bytes, event.total_bytes)),
            Some(100)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn existing_mismatched_final_file_is_rejected_without_overwrite() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_root = temp.path().join("received");
        let offer_id = [0x44u8; 16];
        let content = b"hello".to_vec();
        let manifest = test_manifest(
            offer_id,
            vec![test_file_entry(
                "a.bin",
                u64::try_from(content.len()).expect("size"),
            )],
        );
        let final_root = cache::prepare_offer_dir(&cache_root, &offer_id).expect("final dir");
        let existing_path = final_root.join("a.bin");
        std::fs::write(&existing_path, b"HELLO").expect("existing file");

        let socket = temp.path().join("control.sock");
        let listener = limina_ipc::bind(&socket).await.expect("bind");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server = spawn_test_lane4_server(
            listener,
            manifest,
            vec![content.clone()],
            vec![TestFetchBehavior::Full],
            Arc::clone(&requests),
        )
        .await;
        let client = ClipboardClient::connect(&socket, "test")
            .await
            .expect("connect");
        let err = receive_offer(
            &client,
            &cache_root,
            PeerId([6u8; 16]),
            offer_id,
            u64::try_from(content.len()).expect("size"),
            1024 * 1024,
        )
        .await
        .expect_err("existing mismatch rejected");
        assert!(!err.is_retryable(), "unexpected error: {err}");
        assert!(err.to_string().contains("digest mismatch"));
        server.await.expect("server");
        assert_eq!(*requests.lock().expect("requests"), vec![(0, 5)]);
        assert_eq!(std::fs::read(&existing_path).expect("kept"), b"HELLO");
        assert!(!cache::partial_offer_dir(&cache_root, &offer_id).exists());
    }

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
        let display_uri = raw_file_uri(&first);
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
        let local_first = std::env::temp_dir().join("a.png");
        let local_second = std::env::temp_dir().join("b.png");
        let local_paths = format!("{}\n{}", local_first.display(), local_second.display());
        assert!(is_file_path_list_text(&local_paths));
        assert!(is_file_path_list_text("copy\nfile:///tmp/a.png\n"));
        assert!(!is_file_path_list_text("hello world"));
        assert!(!is_file_path_list_text(&format!(
            "line one\n{}",
            local_first.display()
        )));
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
        assert_eq!(offer.summary().preview_names, vec!["album".to_owned()]);
        assert_eq!(offer.preview_names, vec!["album".to_owned()]);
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

    #[cfg(unix)]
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
    fn transfer_rate_tracks_progress_and_resets_between_transfers() {
        use std::time::Instant;

        let mut rate = TransferRate::default();
        let t0 = Instant::now();
        assert_eq!(rate.observe([1; 16], 0, t0), None);
        assert_eq!(
            rate.observe([1; 16], 10 * 1024 * 1024, t0 + Duration::from_secs(1)),
            Some(10 * 1024 * 1024)
        );
        assert_eq!(
            rate.observe([1; 16], 20 * 1024 * 1024, t0 + Duration::from_secs(2)),
            Some(10 * 1024 * 1024)
        );
        assert_eq!(
            rate.observe(
                [1; 16],
                21 * 1024 * 1024,
                t0 + Duration::from_secs(2) + Duration::from_millis(100)
            ),
            Some(10 * 1024 * 1024)
        );
        assert_eq!(rate.observe([2; 16], 0, t0 + Duration::from_secs(3)), None);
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
            assert!(capture_files([5u8; 16], std::slice::from_ref(&link), 1024).is_err());
            let mixed = capture_files([5u8; 16], &[link, file], 1024).expect("mixed roots");
            assert_eq!(mixed.preview_names, vec!["big.bin".to_owned()]);
            assert!(mixed.summary().validate());
        }
    }
    #[cfg(unix)]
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

    #[cfg(unix)]
    #[tokio::test]
    async fn receive_empty_file_persists_empty_digest_and_reports_complete() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_root = temp.path().join("received");
        let offer_id = [0x35u8; 16];
        let manifest = test_manifest(offer_id, vec![test_file_entry("empty.bin", 0)]);
        let socket = temp.path().join("control.sock");
        let listener = limina_ipc::bind(&socket).await.expect("bind");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server = spawn_test_lane4_server(
            listener,
            manifest,
            vec![Vec::new()],
            vec![TestFetchBehavior::Full],
            Arc::clone(&requests),
        )
        .await;
        let client = ClipboardClient::connect(&socket, "test")
            .await
            .expect("connect");
        let mut progress = Vec::new();
        let received = receive_offer_with_progress(
            &client,
            &cache_root,
            PeerId([6u8; 16]),
            offer_id,
            0,
            1024 * 1024,
            |event| progress.push(event),
        )
        .await
        .expect("receive empty file");
        server.await.expect("server");
        assert_eq!(received.digests, vec![Some(lw::blake3_digest(&[]))]);
        let path = received.paths.first().expect("received path");
        assert_eq!(std::fs::metadata(path).expect("metadata").len(), 0);
        assert!(!progress.is_empty());
        assert_eq!(
            progress
                .last()
                .map(|event| progress_percent(event.completed_bytes, event.total_bytes)),
            Some(100)
        );
        assert_eq!(*requests.lock().expect("requests"), vec![(0, 0)]);
    }

    #[test]
    fn decode_file_paths_parses_uri_and_gnome_lists_and_rejects_received_roots() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("a b.txt");
        std::fs::write(&file, b"x").expect("file");
        let uri = String::from_utf8(encode_uri_list(std::slice::from_ref(&file)))
            .expect("uri list is utf-8");
        assert_eq!(
            decode_file_paths(
                limina_proto::URI_LIST_MIME,
                uri.as_bytes(),
                &[temp.path().join("received")]
            ),
            Some(vec![file.clone()])
        );
        let gnome = String::from_utf8(encode_gnome_copied_files(std::slice::from_ref(&file)))
            .expect("gnome list is utf-8");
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
        assert_eq!(
            classify_file_paths(
                limina_proto::URI_LIST_MIME,
                b"https://example.com/a\r\n",
                &[],
            ),
            Err(FileListRejection::NotFileList)
        );
        let cut = gnome.replacen("copy\n", "cut\n", 1).into_bytes();
        assert_eq!(
            classify_file_paths(limina_proto::GNOME_COPIED_FILES_MIME, &cut, &[]),
            Err(FileListRejection::Rejected)
        );
        assert_eq!(
            classify_file_paths(
                limina_proto::URI_LIST_MIME,
                uri.as_bytes(),
                &[temp.path().to_path_buf()]
            ),
            Err(FileListRejection::Rejected)
        );
    }

    #[test]
    fn nonexistent_file_uri_falls_back_to_text_plain() {
        assert_eq!(
            classify_file_paths(
                limina_proto::URI_LIST_MIME,
                b"file:///limina-missing/screenshot.png\r\n",
                &[],
            ),
            Err(FileListRejection::NotFileList)
        );
        assert_eq!(
            classify_file_paths(
                limina_proto::URI_LIST_MIME,
                b"file://example.com/a.txt\r\n",
                &[],
            ),
            Err(FileListRejection::NotFileList)
        );
        assert_eq!(
            classify_file_paths(
                limina_proto::GNOME_COPIED_FILES_MIME,
                b"copy\nfile:///limina-missing/a.txt\n",
                &[],
            ),
            Err(FileListRejection::NotFileList)
        );
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("a.txt");
        std::fs::write(&file, b"x").expect("file");
        let mut mixed = encode_uri_list(std::slice::from_ref(&file));
        mixed.extend_from_slice(b"file:///limina-missing/b.txt\r\n");
        assert_eq!(
            classify_file_paths(limina_proto::URI_LIST_MIME, &mixed, &[]),
            Err(FileListRejection::NotFileList)
        );
    }

    #[cfg(unix)]
    async fn spawn_test_serve_worker(
        mut listener: limina_ipc::ControlListener,
        offer_id: [u8; 16],
        headers: Vec<lw::BulkFetchHeader>,
        content: Vec<u8>,
    ) -> tokio::task::JoinHandle<Vec<Vec<u8>>> {
        tokio::spawn(async move {
            let _command = test_accept_hello(&mut listener).await;
            let mut subscription = test_accept_hello(&mut listener).await;
            assert!(matches!(
                test_read_command(&mut subscription).await,
                Some(Command::ClipboardSubscribe)
            ));
            subscription
                .write_json_line(&Reply::ok("subscribed", None))
                .await
                .expect("ack");
            let mut results = Vec::new();
            for header in headers {
                let mut bulk = test_accept_hello(&mut listener).await;
                let Some(Command::OpenBulkStream {
                    role:
                        BulkStreamRole::ServeOffer {
                            offer_id: got_offer,
                        },
                    ..
                }) = test_read_command(&mut bulk).await
                else {
                    panic!("missing serve offer");
                };
                assert_eq!(got_offer, offer_id);
                bulk.write_json_line(&Reply::ok("ready", None))
                    .await
                    .expect("ready");
                let (mut read, _write) = bulk.into_split();
                let mut len_bytes = [0u8; 2];
                read.read_exact(&mut len_bytes).await.expect("reply len");
                let len = usize::from(u16::from_be_bytes(len_bytes));
                let mut frame = vec![0u8; len.saturating_add(2)];
                let Some(prefix) = frame.get_mut(..2) else {
                    panic!("reply prefix");
                };
                prefix.copy_from_slice(&len_bytes);
                let Some(body) = frame.get_mut(2..) else {
                    panic!("reply body");
                };
                read.read_exact(body).await.expect("reply body");
                let (reply, rest) = lw::decode_bulk_reply(&frame, &header).expect("reply");
                assert!(rest.is_empty());
                assert_eq!(
                    reply,
                    lw::BulkFetchReply::Ok {
                        total_bytes: u64::try_from(content.len()).expect("content len"),
                    }
                );
                let lw::BulkFetchMode::FileRange { start_offset, .. } = header.mode else {
                    panic!("expected file range");
                };
                let mut received = Vec::new();
                loop {
                    let mut head = [0u8; 9];
                    read.read_exact(&mut head).await.expect("chunk head");
                    let len_slice = head.get(..4).expect("chunk len bytes");
                    let len_array: [u8; 4] = len_slice.try_into().expect("chunk len array");
                    let payload_len =
                        usize::try_from(u32::from_be_bytes(len_array)).expect("payload len");
                    let final_chunk = head.get(4).is_some_and(|flags| flags & 0x02 != 0);
                    let total = 9usize
                        .saturating_add(payload_len)
                        .saturating_add(if final_chunk { 32 } else { 0 });
                    let mut chunk_frame = vec![0u8; total];
                    let Some(prefix) = chunk_frame.get_mut(..9) else {
                        panic!("chunk prefix");
                    };
                    prefix.copy_from_slice(&head);
                    let Some(body) = chunk_frame.get_mut(9..) else {
                        panic!("chunk body");
                    };
                    read.read_exact(body).await.expect("chunk body");
                    let chunk = lw::decode_file_range_chunk(&chunk_frame).expect("chunk");
                    let payload = chunk.decoded_payload().expect("payload");
                    received.extend_from_slice(&payload);
                    if chunk.final_chunk {
                        let digest = chunk.digest.expect("digest");
                        assert_eq!(digest, lw::blake3_digest(&content));
                        break;
                    }
                }
                let offset = usize::try_from(start_offset).expect("start offset");
                let expected = content.get(offset..).expect("expected suffix");
                assert_eq!(received, expected);
                results.push(received);
            }
            results
        })
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn serve_file_range_pipelines_compressed_chunks_and_resumes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let content: Vec<u8> = (0..180_000u32)
            .map(|index| u8::try_from((index / 32) % 251).unwrap_or(0))
            .collect();
        let file = temp.path().join("video.bin");
        std::fs::write(&file, &content).expect("write file");
        let offer_id = [0x61u8; 16];
        let offer =
            capture_files(offer_id, std::slice::from_ref(&file), 1024 * 1024).expect("capture");
        let resume_offset = 70_000u64;
        let headers = vec![
            lw::BulkFetchHeader {
                offer_id,
                mode: lw::BulkFetchMode::FileRange {
                    file_index: 0,
                    start_offset: 0,
                },
            },
            lw::BulkFetchHeader {
                offer_id,
                mode: lw::BulkFetchMode::FileRange {
                    file_index: 0,
                    start_offset: resume_offset,
                },
            },
        ];
        let socket = temp.path().join("serve.sock");
        let listener = limina_ipc::bind(&socket).await.expect("bind");
        let server =
            spawn_test_serve_worker(listener, offer_id, headers.clone(), content.clone()).await;
        let client = ClipboardClient::connect(&socket, "test")
            .await
            .expect("connect");
        let mut progress = Vec::new();
        for (index, header) in headers.iter().enumerate() {
            let meta = header.encode_meta().expect("meta");
            if index == 0 {
                serve_lane4_request_with_progress(
                    &client,
                    [0x62u8; 16],
                    &meta,
                    &offer,
                    true,
                    |event| progress.push(event),
                )
                .await
                .expect("serve");
            } else {
                serve_lane4_request(&client, [0x62u8; 16], &meta, &offer, true)
                    .await
                    .expect("serve");
            }
        }
        let results = server.await.expect("server");
        assert_eq!(results.len(), 2);
        assert_eq!(results.first().expect("full"), &content);
        assert!(!progress.is_empty());
        assert!(progress.iter().all(|event| {
            event.transfer_id == [0x62u8; 16]
                && event.file_index == Some(0)
                && event.total_bytes == u64::try_from(content.len()).expect("content len")
        }));
        assert!(progress.windows(2).all(|pair| {
            let (Some(first), Some(second)) = (pair.first(), pair.get(1)) else {
                return true;
            };
            first.completed_bytes <= second.completed_bytes
        }));
        assert_eq!(
            progress.last().map(|event| event.completed_bytes),
            Some(u64::try_from(content.len()).expect("content len"))
        );
        let offset = usize::try_from(resume_offset).expect("offset");
        let expected_resume = content.get(offset..).expect("resume suffix");
        assert_eq!(results.get(1).expect("resume"), &expected_resume);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn multi_chunk_receive_pipeline_resumes_with_prefix_digest() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_root = temp.path().join("received");
        let offer_id = [0x34u8; 16];
        let content: Vec<u8> = (0..180_000u32)
            .map(|index| u8::try_from((index / 32) % 251).unwrap_or(0))
            .collect();
        let manifest = test_manifest(
            offer_id,
            vec![test_file_entry(
                "video.bin",
                u64::try_from(content.len()).expect("size"),
            )],
        );
        let partial_root =
            cache::prepare_partial_offer_dir(&cache_root, &offer_id).expect("partial dir");
        let resume_len = 70_000usize;
        let prefix = content.get(..resume_len).expect("prefix");
        std::fs::write(partial_root.join("video.bin.limina.part"), prefix).expect("partial");
        let socket = temp.path().join("control.sock");
        let listener = limina_ipc::bind(&socket).await.expect("bind");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server = spawn_test_lane4_server(
            listener,
            manifest,
            vec![content.clone()],
            vec![TestFetchBehavior::Full],
            Arc::clone(&requests),
        )
        .await;
        let client = ClipboardClient::connect(&socket, "test")
            .await
            .expect("connect");
        let mut progress = Vec::new();
        let received = receive_offer_with_progress(
            &client,
            &cache_root,
            PeerId([6u8; 16]),
            offer_id,
            u64::try_from(content.len()).expect("len"),
            8 * 1024 * 1024,
            |event| progress.push(event),
        )
        .await
        .expect("receive");
        server.await.expect("server");
        assert_eq!(
            *requests.lock().expect("requests"),
            vec![(0, u64::try_from(resume_len).expect("offset"))]
        );
        assert_eq!(
            std::fs::read(received.paths.first().expect("path")).expect("read"),
            content
        );
        assert!(progress.len() >= 3);
        assert_eq!(
            progress
                .last()
                .map(|event| progress_percent(event.completed_bytes, event.total_bytes)),
            Some(100)
        );
        assert!(!cache::partial_offer_dir(&cache_root, &offer_id).exists());
    }
}

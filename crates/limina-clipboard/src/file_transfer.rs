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

use std::io::{self, Read};
use std::path::PathBuf;
use std::time::Duration;

use limina_proto::FileOfferSummary;
use limina_proto::wire::{
    self as lw, BulkEntryKind, BulkFetchHeader, BulkFetchMode, BulkFetchReply, BulkManifest,
    BulkRejectCode, FileRangeChunk, MAX_FILE_CHUNK_BYTES,
};
use tokio::io::AsyncWriteExt;

use crate::fs_safe::{self, ScannedOffer, ScannedSource};
use crate::ipc_client::ClipboardClient;

const STREAM_TIMEOUT: Duration = Duration::from_secs(20);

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
    let Ok(mut file) = fs_safe::open_scanned_source(source) else {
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
    let mut buffer = vec![0u8; usize::try_from(MAX_FILE_CHUNK_BYTES).unwrap_or(65_536)];
    let mut prefix = start_offset;
    while prefix > 0 {
        let take = usize::try_from(prefix.min(buffer.len() as u64)).unwrap_or(0);
        let Some(slice) = buffer.get_mut(..take) else {
            return Err("file buffer overflow".to_owned());
        };
        file.read_exact(slice).map_err(|err| err.to_string())?;
        hasher
            .update(slice)
            .map_err(|_| "file size overflow".to_owned())?;
        prefix = prefix.saturating_sub(take as u64);
    }

    if file_size == start_offset {
        let digest = hasher.finalize();
        let chunk = FileRangeChunk::from_data(&[], true, Some(digest), lz4_allowed)
            .map_err(|_| "cannot encode final chunk".to_owned())?;
        let encoded = lw::encode_file_range_chunk(&chunk).map_err(|err| err.to_string())?;
        write_all_timed(&mut write, &encoded).await?;
    } else {
        let mut offset = start_offset;
        while offset < file_size {
            let take = usize::try_from((file_size - offset).min(buffer.len() as u64)).unwrap_or(0);
            let Some(slice) = buffer.get_mut(..take) else {
                return Err("file buffer overflow".to_owned());
            };
            file.read_exact(slice).map_err(|err| err.to_string())?;
            hasher
                .update(slice)
                .map_err(|_| "file size overflow".to_owned())?;
            offset = offset.saturating_add(take as u64);
            let final_chunk = offset >= file_size;
            let digest = if final_chunk {
                Some(hasher.clone().finalize())
            } else {
                None
            };
            let chunk = FileRangeChunk::from_data(slice, final_chunk, digest, lz4_allowed)
                .map_err(|_| "cannot encode file chunk".to_owned())?;
            let encoded = lw::encode_file_range_chunk(&chunk).map_err(|err| err.to_string())?;
            write_all_timed(&mut write, &encoded).await?;
        }
    }
    finish_timed(&mut write).await
}

/// Compute whether the volume has room for a transfer plus its safety reserve.
pub fn disk_space_sufficient(available: u64, total: u64, needed: u64) -> bool {
    let reserve = (total / 20).max(1024 * 1024 * 1024);
    available >= needed.saturating_add(reserve)
}

pub fn available_and_total_space(path: &std::path::Path) -> io::Result<(u64, u64)> {
    let available = fs2::available_space(path)?;
    let total = fs2::total_space(path)?;
    Ok((available, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_space_reserve_requires_transfer_plus_five_percent_or_one_gib() {
        assert!(!disk_space_sufficient(1024 * 1024 * 1024, 4096, 1024));
        assert!(disk_space_sufficient(1024 * 1024 * 1024 + 2048, 4096, 2048));
        assert!(!disk_space_sufficient(
            2 * 1024 * 1024 * 1024,
            1000,
            3 * 512 * 1024 * 1024
        ));
        assert!(disk_space_sufficient(2 * 1024 * 1024 * 1024, 1000, 100));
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
}

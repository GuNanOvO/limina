use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::wire::cbor::{decode_cbor, encode_cbor};
use crate::wire::codec::{push_u32, read_array, read_bytes, read_u8, read_u32};
use crate::wire::lane3::{
    StreamHasher, blake3_digest, decode_cbor_reply, encode_cbor_reply, verify_blake3,
};
use crate::wire::stream::{
    MAX_STREAM_META_LEN, StreamKind, decode_stream_header, encode_stream_header,
};
use crate::wire::{WireReject, WireResult};

pub const MAX_MANIFEST_UNCOMPRESSED_BYTES: u32 = 4 * 1024 * 1024;
pub const MAX_MANIFEST_COMPRESSED_BYTES: u32 = 4 * 1024 * 1024;
pub const MAX_MANIFEST_ENTRIES: usize = 10_000;
pub const MAX_FILE_CHUNK_BYTES: u32 = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkFetchMode {
    ManifestOnly,
    FileRange { file_index: u32, start_offset: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkFetchHeader {
    pub offer_id: [u8; 16],
    pub mode: BulkFetchMode,
}

impl BulkFetchHeader {
    pub fn validate(&self) -> WireResult<()> {
        Ok(())
    }

    pub fn encode_meta(&self) -> WireResult<Vec<u8>> {
        self.validate()?;
        encode_cbor(self, MAX_STREAM_META_LEN)
    }

    pub fn decode_meta(bytes: &[u8]) -> WireResult<Self> {
        let header: Self = decode_cbor(bytes, MAX_STREAM_META_LEN)?;
        header.validate()?;
        Ok(header)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkRejectCode {
    OfferExpired,
    InvalidIndex,
    InvalidOffset,
    QuotaExceeded,
    GateClosed,
    PolicyDenied,
    NoSubscriber,
    SourceReadError,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BulkFetchReply {
    Ok {
        total_bytes: u64,
    },
    Rejected {
        code: BulkRejectCode,
        detail: String,
    },
}

impl BulkFetchReply {
    pub fn validate_for(&self, header: &BulkFetchHeader) -> WireResult<()> {
        match self {
            Self::Ok { total_bytes } => match header.mode {
                BulkFetchMode::ManifestOnly => {
                    if *total_bytes == 0
                        || *total_bytes > u64::from(MAX_MANIFEST_UNCOMPRESSED_BYTES)
                    {
                        return Err(WireReject::InvalidLimit("manifest byte count out of range"));
                    }
                    Ok(())
                }
                BulkFetchMode::FileRange { start_offset, .. } => {
                    if *total_bytes < start_offset {
                        return Err(WireReject::InvalidLimit(
                            "file size is smaller than start offset",
                        ));
                    }
                    Ok(())
                }
            },
            Self::Rejected { code: _, detail } => {
                if detail.len() > 4096 {
                    return Err(WireReject::InvalidLimit("bulk rejection detail too long"));
                }
                Ok(())
            }
        }
    }
}

pub fn encode_bulk_fetch_stream(header: &BulkFetchHeader) -> WireResult<Vec<u8>> {
    let meta = header.encode_meta()?;
    encode_stream_header(StreamKind::Bulk, &meta)
}

pub fn decode_bulk_fetch_stream(input: &[u8]) -> WireResult<(BulkFetchHeader, &[u8])> {
    let decoded = decode_stream_header(input)?;
    if decoded.kind != StreamKind::Bulk {
        return Err(WireReject::WrongLane {
            expected: StreamKind::Bulk,
            actual: decoded.kind,
        });
    }
    let header = BulkFetchHeader::decode_meta(decoded.meta)?;
    Ok((header, decoded.remainder))
}

pub fn encode_bulk_reply(reply: &BulkFetchReply, header: &BulkFetchHeader) -> WireResult<Vec<u8>> {
    reply.validate_for(header)?;
    encode_cbor_reply(reply)
}

pub fn decode_bulk_reply<'a>(
    bytes: &'a [u8],
    header: &BulkFetchHeader,
) -> WireResult<(BulkFetchReply, &'a [u8])> {
    let (reply, rest) = decode_cbor_reply::<BulkFetchReply>(bytes)?;
    reply.validate_for(header)?;
    Ok((reply, rest))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkEntryKind {
    File,
    Dir,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkEntry {
    pub rel_path: String,
    pub entry_kind: BulkEntryKind,
    pub size: u64,
    pub mtime_unix: i64,
    pub executable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkManifest {
    pub offer_id: [u8; 16],
    pub entries: Vec<BulkEntry>,
    pub skipped_symlinks: u32,
}

fn valid_relative_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 4096 || path.starts_with('/') || path.contains('\\') {
        return false;
    }
    if path.contains(':')
        || path.chars().any(|ch| {
            crate::is_control_or_bidi(ch) || matches!(ch, '<' | '>' | '"' | '|' | '?' | '*')
        })
    {
        return false;
    }
    path.split('/').all(|component| {
        !component.is_empty()
            && component != "."
            && component != ".."
            && !component.ends_with(' ')
            && !component.ends_with('.')
    })
}

pub fn validate_bulk_manifest(manifest: &BulkManifest) -> WireResult<()> {
    if manifest.offer_id == [0u8; 16] {
        return Err(WireReject::InvalidManifest("zero offer id"));
    }
    if manifest.entries.len() > MAX_MANIFEST_ENTRIES {
        return Err(WireReject::InvalidManifest("too many entries"));
    }
    let mut paths: BTreeMap<String, (usize, BulkEntryKind, String)> = BTreeMap::new();
    for (index, entry) in manifest.entries.iter().enumerate() {
        if !valid_relative_path(&entry.rel_path) {
            return Err(WireReject::InvalidManifest("invalid relative path"));
        }
        if entry.entry_kind == BulkEntryKind::Dir && entry.size != 0 {
            return Err(WireReject::InvalidManifest(
                "directory entry has non-zero size",
            ));
        }
        if paths
            .insert(
                entry.rel_path.to_lowercase(),
                (index, entry.entry_kind, entry.rel_path.clone()),
            )
            .is_some()
        {
            return Err(WireReject::InvalidManifest("duplicate relative path"));
        }
    }
    for (index, entry) in manifest.entries.iter().enumerate() {
        let mut prefix = entry.rel_path.as_str();
        while let Some((parent, _)) = prefix.rsplit_once('/') {
            let Some((parent_index, parent_kind, canonical_parent)) =
                paths.get(&parent.to_lowercase())
            else {
                return Err(WireReject::InvalidManifest(
                    "missing ancestor directory entry",
                ));
            };
            if *parent_kind != BulkEntryKind::Dir || *parent_index >= index {
                return Err(WireReject::InvalidManifest(
                    "ancestor directory must precede its child",
                ));
            }
            if canonical_parent.as_str() != parent {
                return Err(WireReject::InvalidManifest(
                    "case-folded ancestor collision",
                ));
            }
            prefix = parent;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedManifestOnly {
    pub bytes: Vec<u8>,
    pub uncompressed_len: u32,
    pub compressed: bool,
}

pub fn encode_manifest_only(
    manifest: &BulkManifest,
    compress: bool,
) -> WireResult<EncodedManifestOnly> {
    validate_bulk_manifest(manifest)?;
    let uncompressed = encode_cbor(
        manifest,
        usize::try_from(MAX_MANIFEST_UNCOMPRESSED_BYTES).unwrap_or(usize::MAX),
    )?;
    let uncompressed_len = u32::try_from(uncompressed.len())
        .map_err(|_| WireReject::InvalidLimit("manifest exceeds uncompressed limit"))?;
    if uncompressed_len == 0 || uncompressed_len > MAX_MANIFEST_UNCOMPRESSED_BYTES {
        return Err(WireReject::InvalidLimit(
            "manifest uncompressed length out of range",
        ));
    }
    let digest = blake3_digest(&uncompressed);
    let (flags, payload) = if compress {
        let compressed = lz4_flex::block::compress(&uncompressed);
        if compressed.is_empty() || compressed.len() >= uncompressed.len() {
            (0u8, uncompressed)
        } else {
            (1u8, compressed)
        }
    } else {
        (0u8, uncompressed)
    };
    let payload_len = u32::try_from(payload.len())
        .map_err(|_| WireReject::InvalidLimit("manifest payload exceeds compressed limit"))?;
    if payload_len == 0 || payload_len > MAX_MANIFEST_COMPRESSED_BYTES {
        return Err(WireReject::InvalidLimit(
            "manifest payload length out of range",
        ));
    }
    let mut bytes = Vec::with_capacity(9 + payload.len() + 32);
    bytes.push(flags);
    push_u32(&mut bytes, uncompressed_len);
    push_u32(&mut bytes, payload_len);
    bytes.extend_from_slice(&payload);
    bytes.extend_from_slice(&digest);
    Ok(EncodedManifestOnly {
        bytes,
        uncompressed_len,
        compressed: flags & 1 != 0,
    })
}

pub fn decode_manifest_only(bytes: &[u8]) -> WireResult<(BulkManifest, u32)> {
    let flags = read_u8(bytes, 0)?;
    if flags & !0x01 != 0 {
        return Err(WireReject::InvalidManifest("unknown manifest flags"));
    }
    let uncompressed_len = read_u32(bytes, 1)?;
    let payload_len = read_u32(bytes, 5)?;
    if uncompressed_len == 0 || uncompressed_len > MAX_MANIFEST_UNCOMPRESSED_BYTES {
        return Err(WireReject::InvalidLimit(
            "manifest uncompressed length out of range",
        ));
    }
    if payload_len == 0 || payload_len > MAX_MANIFEST_COMPRESSED_BYTES {
        return Err(WireReject::InvalidLimit(
            "manifest payload length out of range",
        ));
    }
    let payload_len_usize = usize::try_from(payload_len)
        .map_err(|_| WireReject::InvalidLimit("manifest payload length overflow"))?;
    let expected = 9usize
        .checked_add(payload_len_usize)
        .and_then(|value| value.checked_add(32))
        .ok_or(WireReject::InvalidLimit("manifest length overflow"))?;
    if bytes.len() != expected {
        return Err(WireReject::InvalidManifest(
            "manifest payload length mismatch",
        ));
    }
    let payload = read_bytes(bytes, 9, payload_len_usize)?;
    let digest_offset = 9usize
        .checked_add(payload_len_usize)
        .ok_or(WireReject::InvalidLimit("manifest digest offset overflow"))?;
    let digest = read_array::<32>(bytes, digest_offset)?;
    let uncompressed_len_usize = usize::try_from(uncompressed_len)
        .map_err(|_| WireReject::InvalidLimit("manifest uncompressed length overflow"))?;
    let uncompressed = if flags & 0x01 != 0 {
        if payload_len >= uncompressed_len {
            return Err(WireReject::InvalidCompression(
                "compressed manifest is not smaller",
            ));
        }
        let mut out = vec![0u8; uncompressed_len_usize];
        let written = lz4_flex::block::decompress_into(payload, &mut out)
            .map_err(|_| WireReject::InvalidCompression("manifest LZ4 decode failed"))?;
        if written != uncompressed_len_usize {
            return Err(WireReject::InvalidCompression(
                "manifest decompressed length mismatch",
            ));
        }
        out
    } else {
        if payload_len != uncompressed_len {
            return Err(WireReject::InvalidManifest(
                "uncompressed manifest length mismatch",
            ));
        }
        payload.to_vec()
    };
    verify_blake3(&uncompressed, &digest)?;
    let manifest: BulkManifest = decode_cbor(&uncompressed, uncompressed_len_usize)?;
    validate_bulk_manifest(&manifest)?;
    Ok((manifest, uncompressed_len))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRangeChunk {
    pub compressed: bool,
    pub final_chunk: bool,
    pub uncompressed_len: u32,
    pub payload: Vec<u8>,
    pub digest: Option<[u8; 32]>,
}

impl FileRangeChunk {
    pub fn from_data(
        data: &[u8],
        final_chunk: bool,
        digest: Option<[u8; 32]>,
        compress: bool,
    ) -> WireResult<Self> {
        if final_chunk != digest.is_some() {
            return Err(WireReject::InvalidChunk(
                "final chunk must carry exactly one digest",
            ));
        }
        let uncompressed_len = u32::try_from(data.len())
            .map_err(|_| WireReject::InvalidChunk("chunk exceeds 64 KiB"))?;
        if uncompressed_len > MAX_FILE_CHUNK_BYTES {
            return Err(WireReject::InvalidChunk("chunk exceeds 64 KiB"));
        }
        let (compressed, payload) = if compress && !data.is_empty() {
            let encoded = lz4_flex::block::compress(data);
            if encoded.is_empty() || encoded.len() >= data.len() {
                (false, data.to_vec())
            } else {
                (true, encoded)
            }
        } else {
            (false, data.to_vec())
        };
        let chunk = Self {
            compressed,
            final_chunk,
            uncompressed_len,
            payload,
            digest,
        };
        chunk.validate()?;
        Ok(chunk)
    }

    pub fn validate(&self) -> WireResult<()> {
        if self.final_chunk != self.digest.is_some() {
            return Err(WireReject::InvalidChunk(
                "final chunk must carry exactly one digest",
            ));
        }
        let payload_len = u32::try_from(self.payload.len())
            .map_err(|_| WireReject::InvalidChunk("chunk payload too large"))?;
        if payload_len > MAX_FILE_CHUNK_BYTES || self.uncompressed_len > MAX_FILE_CHUNK_BYTES {
            return Err(WireReject::InvalidChunk("chunk exceeds 64 KiB"));
        }
        if self.compressed {
            if payload_len == 0 || payload_len >= self.uncompressed_len {
                return Err(WireReject::InvalidCompression(
                    "compressed chunk must be smaller than uncompressed chunk",
                ));
            }
        } else {
            if payload_len != self.uncompressed_len {
                return Err(WireReject::InvalidChunk(
                    "uncompressed payload length mismatch",
                ));
            }
            if payload_len == 0 && !self.final_chunk {
                return Err(WireReject::InvalidChunk(
                    "empty chunk is only valid when final",
                ));
            }
        }
        Ok(())
    }

    fn validate_compression_header(&self) -> WireResult<()> {
        if !self.compressed {
            return Ok(());
        }
        let declared = compressed_block_uncompressed_len(&self.payload)?;
        let expected = usize::try_from(self.uncompressed_len)
            .map_err(|_| WireReject::InvalidCompression("chunk length overflow"))?;
        if declared != expected {
            return Err(WireReject::InvalidCompression(
                "chunk decompressed length mismatch",
            ));
        }
        Ok(())
    }

    pub fn decoded_payload(&self) -> WireResult<Vec<u8>> {
        self.validate()?;
        let expected = usize::try_from(self.uncompressed_len)
            .map_err(|_| WireReject::InvalidChunk("uncompressed length overflow"))?;
        if self.compressed {
            let mut out = vec![0u8; expected];
            let written = lz4_flex::block::decompress_into(&self.payload, &mut out)
                .map_err(|_| WireReject::InvalidCompression("chunk LZ4 decode failed"))?;
            if written != expected {
                return Err(WireReject::InvalidCompression(
                    "chunk decompressed length mismatch",
                ));
            }
            Ok(out)
        } else {
            if self.payload.len() != expected {
                return Err(WireReject::InvalidChunk(
                    "uncompressed payload length mismatch",
                ));
            }
            Ok(self.payload.clone())
        }
    }
}

fn compressed_block_uncompressed_len(input: &[u8]) -> WireResult<usize> {
    let invalid = || WireReject::InvalidCompression("chunk LZ4 block invalid");
    let mut pos = 0usize;
    let mut produced = 0usize;
    loop {
        let token = usize::from(*input.get(pos).ok_or_else(invalid)?);
        pos = pos.checked_add(1).ok_or_else(invalid)?;
        let mut literal_len = token >> 4;
        if literal_len == 15 {
            loop {
                let extra = usize::from(*input.get(pos).ok_or_else(invalid)?);
                pos = pos.checked_add(1).ok_or_else(invalid)?;
                literal_len = literal_len.checked_add(extra).ok_or_else(invalid)?;
                if extra != 255 {
                    break;
                }
            }
        }
        let literal_end = pos.checked_add(literal_len).ok_or_else(invalid)?;
        if literal_end > input.len() {
            return Err(invalid());
        }
        pos = literal_end;
        produced = produced.checked_add(literal_len).ok_or_else(invalid)?;
        if pos == input.len() {
            return Ok(produced);
        }
        let offset_end = pos.checked_add(2).ok_or_else(invalid)?;
        let offset_bytes = input.get(pos..offset_end).ok_or_else(invalid)?;
        let low = *offset_bytes.first().ok_or_else(invalid)?;
        let high = *offset_bytes.get(1).ok_or_else(invalid)?;
        let offset = usize::from(low) | (usize::from(high) << 8);
        if offset == 0 || offset > produced {
            return Err(invalid());
        }
        pos = offset_end;
        let mut match_len = token & 0x0f;
        if match_len == 15 {
            loop {
                let extra = usize::from(*input.get(pos).ok_or_else(invalid)?);
                pos = pos.checked_add(1).ok_or_else(invalid)?;
                match_len = match_len.checked_add(extra).ok_or_else(invalid)?;
                if extra != 255 {
                    break;
                }
            }
        }
        match_len = match_len.checked_add(4).ok_or_else(invalid)?;
        produced = produced.checked_add(match_len).ok_or_else(invalid)?;
    }
}

pub fn encode_file_range_chunk(chunk: &FileRangeChunk) -> WireResult<Vec<u8>> {
    chunk.validate()?;
    chunk.validate_compression_header()?;
    let payload_len = u32::try_from(chunk.payload.len())
        .map_err(|_| WireReject::InvalidChunk("chunk payload too large"))?;
    let flags = u8::from(chunk.compressed) | (u8::from(chunk.final_chunk) << 1);
    let mut out = Vec::with_capacity(9 + chunk.payload.len() + 32);
    push_u32(&mut out, payload_len);
    out.push(flags);
    push_u32(&mut out, chunk.uncompressed_len);
    out.extend_from_slice(&chunk.payload);
    if let Some(digest) = chunk.digest {
        out.extend_from_slice(&digest);
    }
    Ok(out)
}

pub fn decode_file_range_chunk(bytes: &[u8]) -> WireResult<FileRangeChunk> {
    let payload_len = read_u32(bytes, 0)?;
    let flags = read_u8(bytes, 4)?;
    if flags & !0x03 != 0 {
        return Err(WireReject::InvalidChunk("unknown chunk flags"));
    }
    let uncompressed_len = read_u32(bytes, 5)?;
    if payload_len > MAX_FILE_CHUNK_BYTES || uncompressed_len > MAX_FILE_CHUNK_BYTES {
        return Err(WireReject::InvalidChunk("chunk exceeds 64 KiB"));
    }
    let final_chunk = flags & 0x02 != 0;
    let payload_len_usize = usize::try_from(payload_len)
        .map_err(|_| WireReject::InvalidChunk("payload length overflow"))?;
    let expected = 9usize
        .checked_add(payload_len_usize)
        .and_then(|value| value.checked_add(if final_chunk { 32 } else { 0 }))
        .ok_or(WireReject::InvalidChunk("chunk length overflow"))?;
    if bytes.len() != expected {
        return Err(WireReject::InvalidChunk("chunk length mismatch"));
    }
    let payload = read_bytes(bytes, 9, payload_len_usize)?.to_vec();
    let digest = if final_chunk {
        let offset = 9usize
            .checked_add(payload_len_usize)
            .ok_or(WireReject::InvalidChunk("digest offset overflow"))?;
        Some(read_array::<32>(bytes, offset)?)
    } else {
        None
    };
    let chunk = FileRangeChunk {
        compressed: flags & 0x01 != 0,
        final_chunk,
        uncompressed_len,
        payload,
        digest,
    };
    chunk.validate()?;
    chunk.validate_compression_header()?;
    Ok(chunk)
}

/// Verify a resumed file from its already-written prefix and newly received
/// suffix against the final whole-file digest.
pub fn verify_resumed_file(
    prefix: &[u8],
    suffix: &[u8],
    file_size: u64,
    expected: &[u8; 32],
) -> WireResult<()> {
    let mut hasher = StreamHasher::new(file_size);
    hasher.update(prefix)?;
    hasher.update(suffix)?;
    hasher.verify(expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_manifest(rel_path: &str) -> BulkManifest {
        BulkManifest {
            offer_id: [0x11; 16],
            entries: vec![BulkEntry {
                rel_path: rel_path.to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 1,
                mtime_unix: 0,
                executable: false,
            }],
            skipped_symlinks: 0,
        }
    }

    #[test]
    fn manifest_paths_reject_bidi_control_characters() {
        const BIDI: [char; 12] = [
            '\u{061C}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}',
            '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ];
        for character in BIDI {
            let manifest = file_manifest(&format!("dir/invoice{character}txt.exe"));
            assert!(
                matches!(
                    validate_bulk_manifest(&manifest),
                    Err(WireReject::InvalidManifest("invalid relative path"))
                ),
                "U+{:04X} must be rejected",
                u32::from(character)
            );
        }
        assert!(validate_bulk_manifest(&file_manifest("图像 1.png")).is_ok());
    }
}

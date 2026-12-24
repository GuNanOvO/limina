use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::wire::cbor::{decode_cbor, encode_cbor};
use crate::wire::codec::{push_u16, read_bytes, read_u16};
use crate::wire::stream::{
    MAX_STREAM_META_LEN, StreamKind, decode_stream_header, encode_stream_header,
};
use crate::wire::{WireReject, WireResult};

pub const MAX_CLIPBOARD_STREAM_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_PREFETCH_BYTES: u64 = 65_536;
pub const MAX_REPLY_HEADER_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardFetchHeader {
    pub offer_id: [u8; 16],
    pub requested_mime: String,
    pub max_bytes: u64,
    pub prefetch: bool,
}

impl ClipboardFetchHeader {
    pub fn validate(&self) -> WireResult<()> {
        let mime_len = self.requested_mime.len();
        if mime_len == 0 || mime_len > 128 {
            return Err(WireReject::InvalidMessage("invalid requested_mime length"));
        }
        if self.max_bytes > MAX_CLIPBOARD_STREAM_BYTES {
            return Err(WireReject::InvalidLimit(
                "clipboard max_bytes exceeds 16 MiB",
            ));
        }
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
pub enum ClipboardRejectCode {
    OfferExpired,
    FormatUnavailable,
    TooLarge,
    PrefetchTooLarge,
    GateClosed,
    PolicyDenied,
    NoSubscriber,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardFetchReply {
    Ok {
        total_bytes: u64,
    },
    Rejected {
        code: ClipboardRejectCode,
        detail: String,
    },
}

impl ClipboardFetchReply {
    pub fn validate_for(&self, header: &ClipboardFetchHeader) -> WireResult<()> {
        match self {
            Self::Ok { total_bytes } => {
                let limit = header.max_bytes.min(MAX_CLIPBOARD_STREAM_BYTES);
                if *total_bytes > limit {
                    return Err(WireReject::InvalidLimit(
                        "clipboard reply total exceeds requested limit",
                    ));
                }
                if header.prefetch && *total_bytes > MAX_PREFETCH_BYTES {
                    return Err(WireReject::InvalidLimit(
                        "clipboard prefetch reply exceeds 64 KiB",
                    ));
                }
                Ok(())
            }
            Self::Rejected { code: _, detail } => {
                if detail.len() > MAX_REPLY_HEADER_BYTES {
                    return Err(WireReject::InvalidLimit(
                        "clipboard rejection detail too long",
                    ));
                }
                Ok(())
            }
        }
    }
}

pub fn encode_clipboard_fetch_stream(header: &ClipboardFetchHeader) -> WireResult<Vec<u8>> {
    let meta = header.encode_meta()?;
    encode_stream_header(StreamKind::Clipboard, &meta)
}

pub fn decode_clipboard_fetch_stream(input: &[u8]) -> WireResult<(ClipboardFetchHeader, &[u8])> {
    let decoded = decode_stream_header(input)?;
    if decoded.kind != StreamKind::Clipboard {
        return Err(WireReject::WrongLane {
            expected: StreamKind::Clipboard,
            actual: decoded.kind,
        });
    }
    let header = ClipboardFetchHeader::decode_meta(decoded.meta)?;
    Ok((header, decoded.remainder))
}

pub(crate) fn encode_cbor_reply<T: Serialize>(reply: &T) -> WireResult<Vec<u8>> {
    let body = encode_cbor(reply, MAX_REPLY_HEADER_BYTES)?;
    let len = u16::try_from(body.len()).map_err(|_| WireReject::InvalidReplyLength(u16::MAX))?;
    if body.is_empty() || usize::from(len) > MAX_REPLY_HEADER_BYTES {
        return Err(WireReject::InvalidReplyLength(len));
    }
    let mut out = Vec::with_capacity(2 + body.len());
    push_u16(&mut out, len);
    out.extend_from_slice(&body);
    Ok(out)
}

pub(crate) fn decode_cbor_reply<T: DeserializeOwned>(bytes: &[u8]) -> WireResult<(T, &[u8])> {
    let len = read_u16(bytes, 0)?;
    if len == 0 || usize::from(len) > MAX_REPLY_HEADER_BYTES {
        return Err(WireReject::InvalidReplyLength(len));
    }
    let length = usize::from(len);
    let body = read_bytes(bytes, 2, length)?;
    let decoded: T = decode_cbor(body, length)?;
    let end = 2usize.checked_add(length).ok_or(WireReject::Truncated)?;
    let rest = bytes.get(end..).ok_or(WireReject::Truncated)?;
    Ok((decoded, rest))
}

pub fn encode_clipboard_reply(
    reply: &ClipboardFetchReply,
    header: &ClipboardFetchHeader,
) -> WireResult<Vec<u8>> {
    reply.validate_for(header)?;
    encode_cbor_reply(reply)
}

pub fn decode_clipboard_reply<'a>(
    bytes: &'a [u8],
    header: &ClipboardFetchHeader,
) -> WireResult<(ClipboardFetchReply, &'a [u8])> {
    let (reply, rest) = decode_cbor_reply::<ClipboardFetchReply>(bytes)?;
    reply.validate_for(header)?;
    Ok((reply, rest))
}

pub fn blake3_digest(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

pub fn verify_blake3(bytes: &[u8], expected: &[u8; 32]) -> WireResult<()> {
    if &blake3_digest(bytes) != expected {
        return Err(WireReject::InvalidDigest);
    }
    Ok(())
}

/// Incremental BLAKE3 hasher bounded to an expected byte count.
#[derive(Debug, Clone)]
pub struct StreamHasher {
    hasher: blake3::Hasher,
    hashed: u64,
    limit: u64,
}

impl StreamHasher {
    pub fn new(limit: u64) -> Self {
        Self {
            hasher: blake3::Hasher::new(),
            hashed: 0,
            limit,
        }
    }

    pub fn update(&mut self, bytes: &[u8]) -> WireResult<()> {
        let len = u64::try_from(bytes.len())
            .map_err(|_| WireReject::InvalidLimit("stream increment exceeds u64"))?;
        let next = self
            .hashed
            .checked_add(len)
            .ok_or(WireReject::InvalidLimit("stream length overflow"))?;
        if next > self.limit {
            return Err(WireReject::InvalidLimit(
                "stream exceeds expected byte count",
            ));
        }
        self.hasher.update(bytes);
        self.hashed = next;
        Ok(())
    }

    pub fn hashed_bytes(&self) -> u64 {
        self.hashed
    }

    pub fn finalize(self) -> [u8; 32] {
        *self.hasher.finalize().as_bytes()
    }

    pub fn verify(self, expected: &[u8; 32]) -> WireResult<()> {
        if self.hashed != self.limit {
            return Err(WireReject::InvalidDigest);
        }
        if &self.finalize() != expected {
            return Err(WireReject::InvalidDigest);
        }
        Ok(())
    }
}

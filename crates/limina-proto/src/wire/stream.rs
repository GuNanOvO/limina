use crate::wire::codec::{push_u16, read_bytes, read_u8, read_u16};
use crate::wire::{WireReject, WireResult};

pub const STREAM_KIND_INPUT: u8 = 0x01;
pub const STREAM_KIND_CONTROL: u8 = 0x02;
pub const STREAM_KIND_CLIPBOARD: u8 = 0x03;
pub const STREAM_KIND_BULK: u8 = 0x04;
pub const STREAM_HEADER_PREFIX_LEN: usize = 4;
pub const MAX_STREAM_META_LEN: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamKind {
    Input,
    Control,
    Clipboard,
    Bulk,
}

impl StreamKind {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Input => STREAM_KIND_INPUT,
            Self::Control => STREAM_KIND_CONTROL,
            Self::Clipboard => STREAM_KIND_CLIPBOARD,
            Self::Bulk => STREAM_KIND_BULK,
        }
    }

    pub const fn priority(self) -> i32 {
        match self {
            Self::Input => 100,
            Self::Control => 10,
            Self::Clipboard => 0,
            Self::Bulk => -100,
        }
    }

    pub const fn allows_meta(self) -> bool {
        match self {
            Self::Input => false,
            Self::Control => false,
            Self::Clipboard => true,
            Self::Bulk => true,
        }
    }

    pub fn from_u8(value: u8) -> WireResult<Self> {
        match value {
            STREAM_KIND_INPUT => Ok(Self::Input),
            STREAM_KIND_CONTROL => Ok(Self::Control),
            STREAM_KIND_CLIPBOARD => Ok(Self::Clipboard),
            STREAM_KIND_BULK => Ok(Self::Bulk),
            other => Err(WireReject::InvalidStreamKind(other)),
        }
    }
}

impl TryFrom<u8> for StreamKind {
    type Error = WireReject;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_u8(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedStreamHeader<'a> {
    pub kind: StreamKind,
    pub meta: &'a [u8],
    pub remainder: &'a [u8],
}

pub fn encode_stream_header(kind: StreamKind, meta: &[u8]) -> WireResult<Vec<u8>> {
    let meta_len = u16::try_from(meta.len()).map_err(|_| WireReject::InvalidMetaLength {
        len: meta.len(),
        max: MAX_STREAM_META_LEN,
    })?;
    if meta.len() > MAX_STREAM_META_LEN || (!kind.allows_meta() && !meta.is_empty()) {
        return Err(WireReject::InvalidMetaLength {
            len: meta.len(),
            max: if kind.allows_meta() {
                MAX_STREAM_META_LEN
            } else {
                0
            },
        });
    }
    let mut out = Vec::with_capacity(STREAM_HEADER_PREFIX_LEN + meta.len());
    out.push(kind.as_u8());
    out.push(0);
    push_u16(&mut out, meta_len);
    out.extend_from_slice(meta);
    Ok(out)
}

pub fn decode_stream_header(input: &[u8]) -> WireResult<DecodedStreamHeader<'_>> {
    if input.len() < STREAM_HEADER_PREFIX_LEN {
        return Err(WireReject::Truncated);
    }
    let kind_byte = read_u8(input, 0)?;
    let kind = StreamKind::from_u8(kind_byte)?;
    let flags = read_u8(input, 1)?;
    if flags != 0 {
        return Err(WireReject::InvalidStreamFlags(flags));
    }
    let meta_len = usize::from(read_u16(input, 2)?);
    if meta_len > MAX_STREAM_META_LEN {
        return Err(WireReject::InvalidMetaLength {
            len: meta_len,
            max: MAX_STREAM_META_LEN,
        });
    }
    if !kind.allows_meta() && meta_len != 0 {
        return Err(WireReject::InvalidMetaLength {
            len: meta_len,
            max: 0,
        });
    }
    let meta = read_bytes(input, STREAM_HEADER_PREFIX_LEN, meta_len)?;
    let end = STREAM_HEADER_PREFIX_LEN
        .checked_add(meta_len)
        .ok_or(WireReject::Truncated)?;
    let remainder = input.get(end..).ok_or(WireReject::Truncated)?;
    Ok(DecodedStreamHeader {
        kind,
        meta,
        remainder,
    })
}

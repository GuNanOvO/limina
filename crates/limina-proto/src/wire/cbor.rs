use std::fmt;
use std::io::Cursor;

use serde::de::DeserializeOwned;
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::wire::codec::{read_bytes, read_u8, read_u16, read_u32, read_u64};
use crate::wire::{WireReject, WireResult};

/// Raw CBOR byte string carried without hexadecimal expansion.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ByteBuf(pub Vec<u8>);

impl ByteBuf {
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.0
    }
}

impl From<Vec<u8>> for ByteBuf {
    fn from(value: Vec<u8>) -> Self {
        Self(value)
    }
}

impl Serialize for ByteBuf {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.0)
    }
}

struct ByteBufVisitor;

impl<'de> Visitor<'de> for ByteBufVisitor {
    type Value = ByteBuf;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a CBOR byte string")
    }

    fn visit_bytes<E: de::Error>(self, value: &[u8]) -> Result<Self::Value, E> {
        Ok(ByteBuf(value.to_vec()))
    }

    fn visit_byte_buf<E: de::Error>(self, value: Vec<u8>) -> Result<Self::Value, E> {
        Ok(ByteBuf(value))
    }

    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut bytes = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(4096));
        while let Some(byte) = seq.next_element::<u8>()? {
            bytes.push(byte);
        }
        Ok(ByteBuf(bytes))
    }
}

impl<'de> Deserialize<'de> for ByteBuf {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_byte_buf(ByteBufVisitor)
    }
}

pub(crate) fn encode_cbor<T: Serialize>(value: &T, max_bytes: usize) -> WireResult<Vec<u8>> {
    let mut bytes = Vec::new();
    ciborium::into_writer(value, &mut bytes).map_err(|_| WireReject::CborEncode)?;
    if bytes.len() > max_bytes {
        return Err(WireReject::PayloadTooLarge {
            len: bytes.len(),
            max: max_bytes,
        });
    }
    Ok(bytes)
}

pub(crate) fn decode_cbor<T: DeserializeOwned>(bytes: &[u8], max_bytes: usize) -> WireResult<T> {
    if bytes.len() > max_bytes {
        return Err(WireReject::PayloadTooLarge {
            len: bytes.len(),
            max: max_bytes,
        });
    }
    validate_definite_cbor(bytes)?;
    let mut cursor = Cursor::new(bytes);
    let value: T = ciborium::from_reader(&mut cursor).map_err(|_| WireReject::MalformedCbor)?;
    let consumed = cursor.position();
    let expected = u64::try_from(bytes.len()).map_err(|_| WireReject::MalformedCbor)?;
    if consumed != expected {
        return Err(WireReject::TrailingBytes);
    }
    Ok(value)
}

pub(crate) fn validate_definite_cbor(bytes: &[u8]) -> WireResult<()> {
    let mut offset = 0usize;
    skip_cbor_item(bytes, &mut offset, 0)?;
    if offset != bytes.len() {
        return Err(WireReject::TrailingBytes);
    }
    Ok(())
}

fn skip_cbor_item(bytes: &[u8], offset: &mut usize, depth: usize) -> WireResult<()> {
    if depth > 64 {
        return Err(WireReject::MalformedCbor);
    }
    let initial = read_u8(bytes, *offset)?;
    *offset = offset.checked_add(1).ok_or(WireReject::MalformedCbor)?;
    let major = initial >> 5;
    let additional = initial & 0x1f;
    if additional == 31 {
        return Err(WireReject::MalformedCbor);
    }
    let arg = match additional {
        0..=23 => u64::from(additional),
        24 => {
            let value = u64::from(read_u8(bytes, *offset)?);
            *offset = offset.checked_add(1).ok_or(WireReject::MalformedCbor)?;
            value
        }
        25 => {
            let value = u64::from(read_u16(bytes, *offset)?);
            *offset = offset.checked_add(2).ok_or(WireReject::MalformedCbor)?;
            value
        }
        26 => {
            let value = u64::from(read_u32(bytes, *offset)?);
            *offset = offset.checked_add(4).ok_or(WireReject::MalformedCbor)?;
            value
        }
        27 => {
            let value = read_u64(bytes, *offset)?;
            *offset = offset.checked_add(8).ok_or(WireReject::MalformedCbor)?;
            value
        }
        _ => return Err(WireReject::MalformedCbor),
    };
    match major {
        0 | 1 | 7 => Ok(()),
        2 | 3 => {
            let length = usize::try_from(arg).map_err(|_| WireReject::MalformedCbor)?;
            let _ = read_bytes(bytes, *offset, length)?;
            *offset = offset
                .checked_add(length)
                .ok_or(WireReject::MalformedCbor)?;
            Ok(())
        }
        4 => {
            let count = usize::try_from(arg).map_err(|_| WireReject::MalformedCbor)?;
            if count > bytes.len().saturating_sub(*offset) {
                return Err(WireReject::Truncated);
            }
            for _ in 0..count {
                skip_cbor_item(bytes, offset, depth.saturating_add(1))?;
            }
            Ok(())
        }
        5 => {
            let pairs = arg.checked_mul(2).ok_or(WireReject::MalformedCbor)?;
            let count = usize::try_from(pairs).map_err(|_| WireReject::MalformedCbor)?;
            if count > bytes.len().saturating_sub(*offset) {
                return Err(WireReject::Truncated);
            }
            for _ in 0..count {
                skip_cbor_item(bytes, offset, depth.saturating_add(1))?;
            }
            Ok(())
        }
        6 => skip_cbor_item(bytes, offset, depth.saturating_add(1)),
        _ => Err(WireReject::MalformedCbor),
    }
}

pub(crate) fn encode_postcard<T: Serialize>(value: &T, max_bytes: usize) -> WireResult<Vec<u8>> {
    let bytes = postcard::to_allocvec(value).map_err(|_| WireReject::Serialization)?;
    if bytes.len() > max_bytes {
        return Err(WireReject::PayloadTooLarge {
            len: bytes.len(),
            max: max_bytes,
        });
    }
    Ok(bytes)
}

pub(crate) fn decode_postcard<T: DeserializeOwned>(
    bytes: &[u8],
    max_bytes: usize,
) -> WireResult<T> {
    if bytes.len() > max_bytes {
        return Err(WireReject::PayloadTooLarge {
            len: bytes.len(),
            max: max_bytes,
        });
    }
    let (value, rest) =
        postcard::take_from_bytes::<T>(bytes).map_err(|_| WireReject::Serialization)?;
    if !rest.is_empty() {
        return Err(WireReject::TrailingBytes);
    }
    Ok(value)
}

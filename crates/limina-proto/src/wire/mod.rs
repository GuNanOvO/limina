//! Pure sans-I/O Limina Wire Protocol v1 core.
//!
//! This module owns deterministic byte layouts, typed message codecs, the
//! authoritative message registry, and state machines that can be tested
//! without sockets, clocks, or OS facilities.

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

mod caps;
mod cbor;
mod codec;
mod frame;
mod lane0;
mod lane3;
mod lane4;
mod messages;
mod registry;
mod session;
mod stream;
#[cfg(test)]
mod tests;

pub use caps::*;
pub use cbor::ByteBuf;
pub use frame::*;
pub use lane0::*;
pub use lane3::*;
pub use lane4::*;
pub use messages::*;
pub use registry::*;
pub use session::*;
pub use stream::*;

use std::fmt;

/// Every validation, gate, size, or encode/decode failure in this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireReject {
    Truncated,
    TrailingBytes,
    FrameLengthUnderflow,
    FrameLengthMismatch {
        declared: u64,
        actual: u64,
    },
    UnknownMessage(u16),
    UnknownFlags(u16),
    WrongLane {
        expected: StreamKind,
        actual: StreamKind,
    },
    PayloadTooLarge {
        len: usize,
        max: usize,
    },
    CapabilityRequired {
        required: u64,
        negotiated: u64,
    },
    GateViolation {
        required: GateState,
        current: GateState,
    },
    InvalidStreamKind(u8),
    InvalidStreamFlags(u8),
    InvalidMetaLength {
        len: usize,
        max: usize,
    },
    InvalidDatagramKind(u8),
    InvalidDatagram(&'static str),
    InvalidMessage(&'static str),
    MalformedCbor,
    CborEncode,
    Serialization,
    InvalidCompression(&'static str),
    InvalidDigest,
    InvalidReplyLength(u16),
    InvalidChunk(&'static str),
    InvalidManifest(&'static str),
    InvalidLimit(&'static str),
    StaleEpoch,
}

impl fmt::Display for WireReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated input"),
            Self::TrailingBytes => f.write_str("trailing bytes after payload"),
            Self::FrameLengthUnderflow => f.write_str("frame length smaller than header"),
            Self::FrameLengthMismatch { declared, actual } => {
                write!(f, "frame length {declared} does not match input {actual}")
            }
            Self::UnknownMessage(msg_type) => write!(f, "unknown message type 0x{msg_type:04x}"),
            Self::UnknownFlags(flags) => write!(f, "unknown flags 0x{flags:04x}"),
            Self::WrongLane { expected, actual } => {
                write!(f, "message belongs to lane {expected:?}, got {actual:?}")
            }
            Self::PayloadTooLarge { len, max } => {
                write!(f, "payload length {len} exceeds limit {max}")
            }
            Self::CapabilityRequired {
                required,
                negotiated,
            } => write!(
                f,
                "capability 0x{required:x} required, negotiated 0x{negotiated:x}"
            ),
            Self::GateViolation { required, current } => {
                write!(f, "message gate {required:?} rejected in state {current:?}")
            }
            Self::InvalidStreamKind(kind) => write!(f, "invalid stream kind 0x{kind:02x}"),
            Self::InvalidStreamFlags(flags) => write!(f, "invalid stream flags 0x{flags:02x}"),
            Self::InvalidMetaLength { len, max } => {
                write!(f, "stream metadata length {len} exceeds limit {max}")
            }
            Self::InvalidDatagramKind(kind) => write!(f, "invalid datagram kind 0x{kind:02x}"),
            Self::InvalidDatagram(reason) => write!(f, "invalid datagram: {reason}"),
            Self::InvalidMessage(reason) => write!(f, "invalid message: {reason}"),
            Self::MalformedCbor => f.write_str("malformed CBOR payload"),
            Self::CborEncode => f.write_str("CBOR encoding failed"),
            Self::Serialization => f.write_str("postcard serialization failed"),
            Self::InvalidCompression(reason) => write!(f, "invalid compression: {reason}"),
            Self::InvalidDigest => f.write_str("digest mismatch"),
            Self::InvalidReplyLength(len) => write!(f, "invalid reply header length {len}"),
            Self::InvalidChunk(reason) => write!(f, "invalid bulk chunk: {reason}"),
            Self::InvalidManifest(reason) => write!(f, "invalid bulk manifest: {reason}"),
            Self::InvalidLimit(reason) => write!(f, "limit exceeded: {reason}"),
            Self::StaleEpoch => f.write_str("stale or inactive lease epoch"),
        }
    }
}

impl std::error::Error for WireReject {}

/// Convenience result alias for wire codecs and state machines.
pub type WireResult<T> = Result<T, WireReject>;

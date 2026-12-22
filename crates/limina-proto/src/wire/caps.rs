use crate::wire::{WireReject, WireResult};

pub const CAP_INPUT_V1: u64 = 1 << 0;
pub const CAP_KEY_REDUNDANT_TAIL: u64 = 1 << 1;
pub const CAP_CALIBRATION_V1: u64 = 1 << 2;
pub const CAP_CLIPBOARD_LAZY_V1: u64 = 1 << 3;
pub const CAP_FILES_BULK_V1: u64 = 1 << 4;
pub const CAP_LZ4_CHUNK: u64 = 1 << 5;
pub const CAP_TOUCHPAD_V1: u64 = 1 << 6;
pub const CAP_DIRECT_SEND_V1: u64 = 1 << 7;
pub const CAP_LOCATE_CURSOR_V1: u64 = 1 << 8;

/// Negotiated capability bitset shared by both peers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct CapabilitySet(u64);

impl CapabilitySet {
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    pub const fn bits(self) -> u64 {
        self.0
    }

    pub const fn contains(self, required: u64) -> bool {
        self.0 & required == required
    }

    pub const fn intersects(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn has_input_v1(self) -> bool {
        self.0 & CAP_INPUT_V1 != 0
    }

    pub fn negotiate(local: u64, remote: u64) -> WireResult<Self> {
        let bits = local & remote;
        if bits & CAP_INPUT_V1 == 0 {
            return Err(WireReject::CapabilityRequired {
                required: CAP_INPUT_V1,
                negotiated: bits,
            });
        }
        Ok(Self(bits))
    }
}

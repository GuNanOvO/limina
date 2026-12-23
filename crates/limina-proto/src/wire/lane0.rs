use std::collections::BTreeMap;

use crate::wire::codec::{
    read_i32, read_u8, read_u16, read_u64, write_bytes, write_i32, write_u8, write_u16, write_u64,
};
use crate::wire::{WireReject, WireResult};
use crate::{InputEvent, PeerId};

pub const DATAGRAM_KIND_POINTER: u8 = 0x01;
pub const DATAGRAM_KIND_CALIBRATION_POINTER: u8 = 0x02;
pub const POINTER_DATAGRAM_BASE_BYTES: usize = 27;
pub const POINTER_TAIL_ENTRY_BYTES: usize = 16;
pub const POINTER_TAIL_CAPACITY: u8 = 3;
pub const POINTER_DATAGRAM_MAX_BYTES: usize = 75;
pub const CALIBRATION_POINTER_BYTES: usize = 64;
pub const MAX_DATAGRAM_BYTES: usize = 1100;
pub const REORDER_SLOTS: usize = 8;

pub const EV_SYN_KIND: u16 = 0;
pub const EV_KEY_KIND: u16 = 1;
pub const SYN_REPORT_EVENT: InputEvent = InputEvent {
    kind: EV_SYN_KIND,
    code: 0,
    value: 0,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscreteTailEntry {
    pub discrete_seq: u64,
    pub event: InputEvent,
}

impl DiscreteTailEntry {
    pub const EMPTY: Self = Self {
        discrete_seq: 0,
        event: SYN_REPORT_EVENT,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerDatagram {
    pub has_motion: bool,
    pub lease_epoch: u64,
    pub pointer_seq: u64,
    pub dx: i32,
    pub dy: i32,
    pub tail_count: u8,
    pub tail: [DiscreteTailEntry; 3],
}

impl Default for PointerDatagram {
    fn default() -> Self {
        Self {
            has_motion: false,
            lease_epoch: 0,
            pointer_seq: 0,
            dx: 0,
            dy: 0,
            tail_count: 0,
            tail: [DiscreteTailEntry::EMPTY; 3],
        }
    }
}

impl PointerDatagram {
    pub fn validate(&self) -> WireResult<()> {
        if self.tail_count > POINTER_TAIL_CAPACITY {
            return Err(WireReject::InvalidDatagram("tail_count exceeds 3"));
        }
        Ok(())
    }

    pub fn encoded_len(&self) -> WireResult<usize> {
        self.validate()?;
        POINTER_DATAGRAM_BASE_BYTES
            .checked_add(
                usize::from(self.tail_count)
                    .checked_mul(POINTER_TAIL_ENTRY_BYTES)
                    .ok_or(WireReject::InvalidDatagram("tail length overflow"))?,
            )
            .ok_or(WireReject::InvalidDatagram("datagram length overflow"))
    }

    pub fn encode_into(&self, out: &mut [u8; POINTER_DATAGRAM_MAX_BYTES]) -> WireResult<usize> {
        self.validate()?;
        let len = self.encoded_len()?;
        write_u8(out, 0, DATAGRAM_KIND_POINTER)?;
        let flags = u8::from(self.has_motion) | (u8::from(self.tail_count > 0) << 1);
        write_u8(out, 1, flags)?;
        write_u64(out, 2, self.lease_epoch)?;
        write_u64(out, 10, self.pointer_seq)?;
        write_i32(out, 18, self.dx)?;
        write_i32(out, 22, self.dy)?;
        write_u8(out, 26, self.tail_count)?;
        for index in 0..usize::from(self.tail_count) {
            let entry = self
                .tail
                .get(index)
                .copied()
                .ok_or(WireReject::InvalidDatagram("missing tail entry"))?;
            let offset = POINTER_DATAGRAM_BASE_BYTES
                .checked_add(
                    index
                        .checked_mul(POINTER_TAIL_ENTRY_BYTES)
                        .ok_or(WireReject::InvalidDatagram("tail offset overflow"))?,
                )
                .ok_or(WireReject::InvalidDatagram("tail offset overflow"))?;
            write_u64(out, offset, entry.discrete_seq)?;
            write_u16(out, offset + 8, entry.event.kind)?;
            write_u16(out, offset + 10, entry.event.code)?;
            write_i32(out, offset + 12, entry.event.value)?;
        }
        Ok(len)
    }
}

pub fn datagram_kind(bytes: &[u8]) -> WireResult<u8> {
    read_u8(bytes, 0)
}

pub fn encode_pointer_datagram(datagram: &PointerDatagram) -> WireResult<Vec<u8>> {
    let mut fixed = [0u8; POINTER_DATAGRAM_MAX_BYTES];
    let len = datagram.encode_into(&mut fixed)?;
    let bytes = fixed
        .get(..len)
        .ok_or(WireReject::InvalidDatagram("encoded length overflow"))?;
    Ok(bytes.to_vec())
}

pub fn decode_pointer_datagram(bytes: &[u8]) -> WireResult<PointerDatagram> {
    if bytes.len() > MAX_DATAGRAM_BYTES {
        return Err(WireReject::InvalidDatagram("datagram exceeds MTU bound"));
    }
    let kind = read_u8(bytes, 0)?;
    if kind != DATAGRAM_KIND_POINTER {
        return Err(WireReject::InvalidDatagramKind(kind));
    }
    let flags = read_u8(bytes, 1)?;
    if flags & !0x03 != 0 {
        return Err(WireReject::InvalidDatagram("unknown pointer flags"));
    }
    let tail_count = read_u8(bytes, 26)?;
    if tail_count > POINTER_TAIL_CAPACITY {
        return Err(WireReject::InvalidDatagram("tail_count exceeds 3"));
    }
    if ((flags & 0x02) != 0) != (tail_count > 0) {
        return Err(WireReject::InvalidDatagram(
            "has_key_tail flag does not match tail_count",
        ));
    }
    let expected = POINTER_DATAGRAM_BASE_BYTES
        .checked_add(
            usize::from(tail_count)
                .checked_mul(POINTER_TAIL_ENTRY_BYTES)
                .ok_or(WireReject::InvalidDatagram("tail length overflow"))?,
        )
        .ok_or(WireReject::InvalidDatagram("datagram length overflow"))?;
    if bytes.len() != expected {
        return Err(WireReject::InvalidDatagram("datagram length mismatch"));
    }
    let mut tail = [DiscreteTailEntry::EMPTY; 3];
    for index in 0..usize::from(tail_count) {
        let offset = POINTER_DATAGRAM_BASE_BYTES
            .checked_add(
                index
                    .checked_mul(POINTER_TAIL_ENTRY_BYTES)
                    .ok_or(WireReject::InvalidDatagram("tail offset overflow"))?,
            )
            .ok_or(WireReject::InvalidDatagram("tail offset overflow"))?;
        let entry = DiscreteTailEntry {
            discrete_seq: read_u64(bytes, offset)?,
            event: InputEvent {
                kind: read_u16(bytes, offset + 8)?,
                code: read_u16(bytes, offset + 10)?,
                value: read_i32(bytes, offset + 12)?,
            },
        };
        if entry.discrete_seq == 0 {
            return Err(WireReject::InvalidDatagram(
                "tail entry sequence must be non-zero",
            ));
        }
        if entry.event.kind != EV_KEY_KIND {
            return Err(WireReject::InvalidDatagram(
                "tail entry must carry a key event",
            ));
        }
        let slot = tail
            .get_mut(index)
            .ok_or(WireReject::InvalidDatagram("tail slot missing"))?;
        *slot = entry;
    }
    Ok(PointerDatagram {
        has_motion: flags & 0x01 != 0,
        lease_epoch: read_u64(bytes, 2)?,
        pointer_seq: read_u64(bytes, 10)?,
        dx: read_i32(bytes, 18)?,
        dy: read_i32(bytes, 22)?,
        tail_count,
        tail,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalibrationPointerDatagram {
    pub active: bool,
    pub session_boot: u64,
    pub session_counter: u64,
    pub opened_by: PeerId,
    pub owner: PeerId,
    pub pointer_seq: u64,
    pub output_id: u16,
    pub x_norm: u16,
    pub y_norm: u16,
}

impl CalibrationPointerDatagram {
    pub fn validate(&self) -> WireResult<()> {
        if self.session_boot == 0 || self.session_counter == 0 {
            return Err(WireReject::InvalidDatagram(
                "calibration session identity is zero",
            ));
        }
        if self.x_norm > 1000 || self.y_norm > 1000 {
            return Err(WireReject::InvalidDatagram(
                "calibration pointer coordinate out of range",
            ));
        }
        Ok(())
    }

    pub fn encode(&self) -> WireResult<[u8; CALIBRATION_POINTER_BYTES]> {
        self.validate()?;
        let mut out = [0u8; CALIBRATION_POINTER_BYTES];
        write_u8(&mut out, 0, DATAGRAM_KIND_CALIBRATION_POINTER)?;
        write_u8(&mut out, 1, u8::from(self.active))?;
        write_u64(&mut out, 2, self.session_boot)?;
        write_u64(&mut out, 10, self.session_counter)?;
        write_bytes(&mut out, 18, &self.opened_by.0)?;
        write_bytes(&mut out, 34, &self.owner.0)?;
        write_u64(&mut out, 50, self.pointer_seq)?;
        write_u16(&mut out, 58, self.output_id)?;
        write_u16(&mut out, 60, self.x_norm)?;
        write_u16(&mut out, 62, self.y_norm)?;
        Ok(out)
    }
}

pub fn decode_calibration_pointer(bytes: &[u8]) -> WireResult<CalibrationPointerDatagram> {
    if bytes.len() != CALIBRATION_POINTER_BYTES {
        return Err(WireReject::InvalidDatagram(
            "calibration pointer must be 64 bytes",
        ));
    }
    let kind = read_u8(bytes, 0)?;
    if kind != DATAGRAM_KIND_CALIBRATION_POINTER {
        return Err(WireReject::InvalidDatagramKind(kind));
    }
    let active = read_u8(bytes, 1)?;
    if active > 1 {
        return Err(WireReject::InvalidDatagram("active must be 0 or 1"));
    }
    let opened = crate::wire::codec::read_array::<16>(bytes, 18)?;
    let owner = crate::wire::codec::read_array::<16>(bytes, 34)?;
    let datagram = CalibrationPointerDatagram {
        active: active == 1,
        session_boot: read_u64(bytes, 2)?,
        session_counter: read_u64(bytes, 10)?,
        opened_by: PeerId(opened),
        owner: PeerId(owner),
        pointer_seq: read_u64(bytes, 50)?,
        output_id: read_u16(bytes, 58)?,
        x_norm: read_u16(bytes, 60)?,
        y_norm: read_u16(bytes, 62)?,
    };
    datagram.validate()?;
    Ok(datagram)
}

/// Return the single key event when a Lane 1 frame qualifies for redundant
/// datagram tailing (`EV_KEY` followed by `EV_SYN(0,0,0)`).
pub fn redundant_tail_event(events: &[InputEvent]) -> Option<InputEvent> {
    match events {
        [first, second]
            if first.kind == EV_KEY_KIND
                && second.kind == EV_SYN_KIND
                && second.code == 0
                && second.value == 0 =>
        {
            Some(*first)
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnackedDiscreteTail {
    entries: [DiscreteTailEntry; 3],
    len: usize,
}

impl Default for UnackedDiscreteTail {
    fn default() -> Self {
        Self::new()
    }
}

impl UnackedDiscreteTail {
    pub const fn new() -> Self {
        Self {
            entries: [DiscreteTailEntry::EMPTY; 3],
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn entries(&self) -> &[DiscreteTailEntry] {
        self.entries.get(..self.len).unwrap_or(&[])
    }

    pub fn push(&mut self, discrete_seq: u64, event: InputEvent) {
        let entry = DiscreteTailEntry {
            discrete_seq,
            event,
        };
        if self.len < 3 {
            if let Some(slot) = self.entries.get_mut(self.len) {
                *slot = entry;
            }
            self.len = self.len.saturating_add(1);
            return;
        }
        self.entries.rotate_left(1);
        if let Some(slot) = self.entries.get_mut(2) {
            *slot = entry;
        }
    }

    pub fn push_if_eligible(&mut self, discrete_seq: u64, events: &[InputEvent]) -> bool {
        let Some(event) = redundant_tail_event(events) else {
            return false;
        };
        self.push(discrete_seq, event);
        true
    }

    pub fn acknowledge(&mut self, seq: u64) -> usize {
        let old_len = self.len;
        let mut write = 0usize;
        for read in 0..self.len {
            let Some(entry) = self.entries.get(read).copied() else {
                break;
            };
            if entry.discrete_seq > seq
                && let Some(slot) = self.entries.get_mut(write)
            {
                *slot = entry;
                write = write.saturating_add(1);
            }
        }
        self.len = write;
        old_len.saturating_sub(write)
    }

    pub fn clear(&mut self) {
        self.entries = [DiscreteTailEntry::EMPTY; 3];
        self.len = 0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscreteReceive {
    Duplicate,
    Stored,
    GapTooLarge,
    BufferFull,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscreteReorderBuffer {
    active_epoch: Option<u64>,
    next_expected: u64,
    buffered: BTreeMap<u64, Vec<InputEvent>>,
}

impl Default for DiscreteReorderBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl DiscreteReorderBuffer {
    pub fn new() -> Self {
        Self {
            active_epoch: None,
            next_expected: 1,
            buffered: BTreeMap::new(),
        }
    }

    pub fn active_epoch(&self) -> Option<u64> {
        self.active_epoch
    }

    pub fn next_expected(&self) -> u64 {
        self.next_expected
    }

    pub fn buffered_len(&self) -> usize {
        self.buffered.len()
    }

    fn out_of_order_len(&self) -> usize {
        self.buffered
            .len()
            .saturating_sub(usize::from(self.buffered.contains_key(&self.next_expected)))
    }

    pub fn start_epoch(&mut self, epoch: u64) {
        self.active_epoch = Some(epoch);
        self.next_expected = 1;
        self.buffered.clear();
    }

    /// Begin an epoch at an explicit first expected sequence. Used when a
    /// fresh authenticated session carries an already-active lease whose
    /// sender sequence continued across connection replacement.
    pub fn start_epoch_at(&mut self, epoch: u64, next_expected: u64) -> WireResult<()> {
        if next_expected == 0 {
            return Err(WireReject::InvalidMessage("zero discrete sequence"));
        }
        self.active_epoch = Some(epoch);
        self.next_expected = next_expected;
        self.buffered.clear();
        Ok(())
    }

    pub fn invalidate_epoch(&mut self) {
        self.active_epoch = None;
        self.next_expected = 1;
        self.buffered.clear();
    }

    fn insert(&mut self, seq: u64, events: Vec<InputEvent>) -> WireResult<DiscreteReceive> {
        if seq == 0 {
            return Err(WireReject::InvalidMessage("zero discrete sequence"));
        }
        if seq < self.next_expected {
            return Ok(DiscreteReceive::Duplicate);
        }
        if self.buffered.contains_key(&seq) {
            return Ok(DiscreteReceive::Duplicate);
        }
        if seq > self.next_expected {
            let gap = seq.saturating_sub(self.next_expected);
            if gap > u64::try_from(REORDER_SLOTS).unwrap_or(u64::MAX) {
                return Ok(DiscreteReceive::GapTooLarge);
            }
            if self.out_of_order_len() >= REORDER_SLOTS {
                return Ok(DiscreteReceive::BufferFull);
            }
        }
        self.buffered.insert(seq, events);
        Ok(DiscreteReceive::Stored)
    }

    pub fn receive_lane1(
        &mut self,
        epoch: u64,
        seq: u64,
        events: Vec<InputEvent>,
    ) -> WireResult<DiscreteReceive> {
        if self.active_epoch != Some(epoch) {
            return Err(WireReject::StaleEpoch);
        }
        self.insert(seq, events)
    }

    pub fn receive_tail(
        &mut self,
        epoch: u64,
        entries: &[DiscreteTailEntry],
    ) -> WireResult<DiscreteReceive> {
        if self.active_epoch != Some(epoch) {
            return Err(WireReject::StaleEpoch);
        }
        if entries.len() > usize::from(POINTER_TAIL_CAPACITY) {
            return Err(WireReject::InvalidMessage("too many tail entries"));
        }
        if entries
            .iter()
            .any(|entry| entry.discrete_seq == 0 || entry.event.kind != EV_KEY_KIND)
        {
            return Err(WireReject::InvalidMessage(
                "tail entry must carry a non-zero key sequence",
            ));
        }
        let mut saw_stored = false;
        let mut saw_gap = false;
        let mut saw_full = false;
        for entry in entries {
            let events = vec![entry.event, SYN_REPORT_EVENT];
            match self.insert(entry.discrete_seq, events)? {
                DiscreteReceive::Stored => saw_stored = true,
                DiscreteReceive::Duplicate => {}
                DiscreteReceive::GapTooLarge => saw_gap = true,
                DiscreteReceive::BufferFull => saw_full = true,
            }
        }
        if saw_stored {
            Ok(DiscreteReceive::Stored)
        } else if saw_gap {
            Ok(DiscreteReceive::GapTooLarge)
        } else if saw_full {
            Ok(DiscreteReceive::BufferFull)
        } else {
            Ok(DiscreteReceive::Duplicate)
        }
    }

    /// Deliver contiguous frames in strict sequence order. `next_expected` and
    /// the returned acknowledgement sequence advance only when `apply`
    /// returns `true`; a failed delivery leaves the frame buffered for retry.
    pub fn drain_ready<F>(&mut self, mut apply: F) -> Vec<u64>
    where
        F: FnMut(u64, &[InputEvent]) -> bool,
    {
        let mut applied = Vec::new();
        loop {
            let seq = self.next_expected;
            let Some(events) = self.buffered.remove(&seq) else {
                break;
            };
            if apply(seq, &events) {
                applied.push(seq);
                self.next_expected = seq.saturating_add(1);
            } else {
                self.buffered.insert(seq, events);
                break;
            }
        }
        applied
    }
}

use crate::wire::{WireReject, WireResult};

pub(crate) fn read_bytes(input: &[u8], offset: usize, len: usize) -> WireResult<&[u8]> {
    let end = offset.checked_add(len).ok_or(WireReject::Truncated)?;
    input.get(offset..end).ok_or(WireReject::Truncated)
}

pub(crate) fn read_u8(input: &[u8], offset: usize) -> WireResult<u8> {
    input.get(offset).copied().ok_or(WireReject::Truncated)
}

pub(crate) fn read_u16(input: &[u8], offset: usize) -> WireResult<u16> {
    let bytes = read_array::<2>(input, offset)?;
    Ok(u16::from_be_bytes(bytes))
}

pub(crate) fn read_u32(input: &[u8], offset: usize) -> WireResult<u32> {
    let bytes = read_array::<4>(input, offset)?;
    Ok(u32::from_be_bytes(bytes))
}

pub(crate) fn read_u64(input: &[u8], offset: usize) -> WireResult<u64> {
    let bytes = read_array::<8>(input, offset)?;
    Ok(u64::from_be_bytes(bytes))
}

pub(crate) fn read_i32(input: &[u8], offset: usize) -> WireResult<i32> {
    let bytes = read_array::<4>(input, offset)?;
    Ok(i32::from_be_bytes(bytes))
}

pub(crate) fn read_array<const N: usize>(input: &[u8], offset: usize) -> WireResult<[u8; N]> {
    let bytes = read_bytes(input, offset, N)?;
    let mut out = [0u8; N];
    out.copy_from_slice(bytes);
    Ok(out)
}

pub(crate) fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

pub(crate) fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

pub(crate) fn write_bytes(out: &mut [u8], offset: usize, value: &[u8]) -> WireResult<()> {
    let end = offset
        .checked_add(value.len())
        .ok_or(WireReject::Truncated)?;
    let target = out.get_mut(offset..end).ok_or(WireReject::Truncated)?;
    target.copy_from_slice(value);
    Ok(())
}

pub(crate) fn write_u8(out: &mut [u8], offset: usize, value: u8) -> WireResult<()> {
    let target = out.get_mut(offset).ok_or(WireReject::Truncated)?;
    *target = value;
    Ok(())
}

pub(crate) fn write_u16(out: &mut [u8], offset: usize, value: u16) -> WireResult<()> {
    write_bytes(out, offset, &value.to_be_bytes())
}

pub(crate) fn write_u64(out: &mut [u8], offset: usize, value: u64) -> WireResult<()> {
    write_bytes(out, offset, &value.to_be_bytes())
}

pub(crate) fn write_i32(out: &mut [u8], offset: usize, value: i32) -> WireResult<()> {
    write_bytes(out, offset, &value.to_be_bytes())
}

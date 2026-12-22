// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Little-endian field access. Fixed offsets are constants below 4,096.
//! Offsets derived from decoded values go through `get`, which returns
//! `None` instead of indexing out of bounds.

pub(crate) fn get<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    let end = at.checked_add(N)?;
    bytes.get(at..end)?.try_into().ok()
}

pub(crate) fn u8_at(bytes: &[u8], at: usize) -> Option<u8> {
    bytes.get(at).copied()
}

pub(crate) fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    get(bytes, at).map(u16::from_le_bytes)
}

pub(crate) fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    get(bytes, at).map(u32::from_le_bytes)
}

pub(crate) fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    get(bytes, at).map(u64::from_le_bytes)
}

/// Check that `bytes[from..to)` is zero. The error is the offset of the
/// first nonzero byte. A range outside `bytes` fails at `from`, so a wrong
/// bound can never pass unchecked bytes.
pub(crate) fn zero(bytes: &[u8], from: usize, to: usize) -> Result<(), usize> {
    let Some(region) = bytes.get(from..to) else {
        return Err(from);
    };
    match region.iter().position(|&b| b != 0) {
        Some(i) => Err(from + i),
        None => Ok(()),
    }
}

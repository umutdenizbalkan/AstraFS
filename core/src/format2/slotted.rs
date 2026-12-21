// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Slotted leaves: a table of 12-byte slots after the envelope, and dense
//! payloads packed from byte 4092 down in reverse slot order. One linear
//! pass proves the payloads disjoint and inside the body.

use super::{
    bytes::{u16_at, u64_at},
    envelope::{CHECKSUM, ENVELOPE, reserved},
    error::{Error, Field, Problem, Result, Structure, range},
};
use crate::Block;

pub(crate) const SLOT: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Slot {
    pub key: u64,
    pub offset: usize,
    pub length: usize,
}

pub(crate) fn slot(block: &Block, index: usize) -> Slot {
    let at = ENVELOPE + SLOT * index;
    Slot {
        key: u64_at(block, at).unwrap_or(0),
        offset: u16_at(block, at + 8).map_or(0, usize::from),
        length: u16_at(block, at + 10).map_or(0, usize::from),
    }
}

/// The capacity of a slotted leaf whose smallest payload is `min_payload`.
pub(crate) const fn capacity(min_payload: usize) -> usize {
    (CHECKSUM - ENVELOPE) / (SLOT + min_payload)
}

/// Check the slot table of `count` items: strictly increasing keys, each
/// payload at least `min_payload` bytes, payload 0 ending at 4092 and each
/// payload ending where the previous one starts, none reaching into the
/// slot table, and a zero gap. The caller then checks each payload.
pub(crate) fn check(
    block: &Block,
    structure: Structure,
    count: usize,
    min_payload: usize,
) -> Result<()> {
    let table_end = ENVELOPE + SLOT * count;
    if table_end > CHECKSUM {
        return Err(Error::new(
            structure,
            Field::Count,
            Problem::Capacity {
                capacity: capacity(min_payload) as u64,
                actual: count as u64,
            },
        ));
    }
    let mut end = CHECKSUM;
    let mut previous: Option<u64> = None;
    for i in 0..count {
        let s = slot(block, i);
        if let Some(previous) = previous
            && s.key <= previous
        {
            return Err(Error::new(
                structure,
                Field::Key,
                Problem::Order {
                    previous,
                    actual: s.key,
                },
            )
            .item(i));
        }
        previous = Some(s.key);
        range(
            structure,
            Field::SlotLength,
            min_payload as u64,
            (end - table_end) as u64,
            s.length as u64,
        )
        .map_err(|e| e.item(i))?;
        // The length fits, so `end - length` is at or after the table end.
        let start = end - s.length;
        if s.offset != start {
            return Err(Error::new(
                structure,
                Field::SlotOffset,
                Problem::Expected {
                    expected: start as u64,
                    actual: s.offset as u64,
                },
            )
            .item(i));
        }
        end = start;
    }
    reserved(structure, table_end, end, block)
}

/// Lay out payloads of `lengths` and write each slot. Returns the payload
/// offsets through `place`, which writes payload `i` at the given offset.
/// On error `out` is zero, envelope included, so a refused encoding leaves
/// nothing behind.
pub(crate) fn write(
    out: &mut Block,
    structure: Structure,
    min_payload: usize,
    keys_and_lengths: impl ExactSizeIterator<Item = (u64, usize)>,
    place: impl FnMut(usize, usize, &mut Block) -> Result<()>,
) -> Result<()> {
    let result = write_slots(out, structure, min_payload, keys_and_lengths, place);
    if result.is_err() {
        out.fill(0);
    }
    result
}

fn write_slots(
    out: &mut Block,
    structure: Structure,
    min_payload: usize,
    keys_and_lengths: impl ExactSizeIterator<Item = (u64, usize)>,
    mut place: impl FnMut(usize, usize, &mut Block) -> Result<()>,
) -> Result<()> {
    let count = keys_and_lengths.len();
    let table_end = ENVELOPE + SLOT * count;
    let mut end = CHECKSUM;
    for (i, (key, length)) in keys_and_lengths.enumerate() {
        let Some(start) = end.checked_sub(length).filter(|&s| s >= table_end) else {
            return Err(Error::new(
                structure,
                Field::Count,
                Problem::Capacity {
                    capacity: capacity(min_payload) as u64,
                    actual: count as u64,
                },
            )
            .item(i));
        };
        let at = ENVELOPE + SLOT * i;
        out[at..at + 8].copy_from_slice(&key.to_le_bytes());
        out[at + 8..at + 10].copy_from_slice(&(start as u16).to_le_bytes());
        out[at + 10..at + 12].copy_from_slice(&(length as u16).to_le_bytes());
        place(i, start, out)?;
        end = start;
    }
    Ok(())
}

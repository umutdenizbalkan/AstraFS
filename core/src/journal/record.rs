// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Two control blocks. Mismatched end tags distinguish a strict prefix tear
//! from a complete transition, even when a checksum byte happens to match.

use super::{BlockKind, JournalLayout, JournalState, RecordError, Update};
use crate::{BLOCK_SIZE, Block, Header, checksum::crc32c};

pub(super) const CHECKPOINT: u64 = 2;
pub(super) const COMMIT: u64 = 3;
pub(super) const PAYLOAD: u64 = 4;
const VERSION: u16 = 1;
const MAGIC: &[u8; 7] = b"AFSJRNL";
const FIRST: usize = 64;
const WIDTH: usize = 16;
const LAST: usize = BLOCK_SIZE - 1;
const CRC: usize = LAST - 4;
pub(super) const LIMIT: usize = (CRC - FIRST) / WIDTH;

fn tag(sequence: u64) -> u8 {
    if sequence.is_multiple_of(2) {
        0xa5
    } else {
        0x5a
    }
}

pub(super) fn encode(
    layout: JournalLayout,
    role: u64,
    sequence: u64,
    updates: &[Option<Update<'_>>],
    out: &mut Block,
) {
    out.fill(0);
    out[0] = tag(sequence);
    out[1..8].copy_from_slice(MAGIC);
    out[8..10].copy_from_slice(&VERSION.to_le_bytes());
    out[10] = role as u8;
    out[12..14].copy_from_slice(&(layout.capacity as u16).to_le_bytes());
    out[14..16].copy_from_slice(&(updates.len() as u16).to_le_bytes());
    out[16..32].copy_from_slice(&layout.header.volume_id);
    out[32..40].copy_from_slice(&layout.header.geometry.blocks().to_le_bytes());
    out[40..48].copy_from_slice(&layout.header.generation.get().to_le_bytes());
    out[48..56].copy_from_slice(&layout.metadata_blocks.to_le_bytes());
    out[56..64].copy_from_slice(&sequence.to_le_bytes());
    for (i, update) in updates.iter().flatten().enumerate() {
        let pos = FIRST + i * WIDTH;
        out[pos..pos + 8].copy_from_slice(&update.home.to_le_bytes());
        out[pos + 8..pos + 12].copy_from_slice(&crc32c(update.bytes).to_le_bytes());
        out[pos + 12] = update.kind as u8;
    }
    let crc = crc32c(&out[..CRC]);
    out[CRC..LAST].copy_from_slice(&crc.to_le_bytes());
    out[LAST] = tag(sequence);
}

fn field<const N: usize>(b: &Block, at: usize) -> [u8; N] {
    let mut result = [0; N];
    result.copy_from_slice(&b[at..at + N]);
    result
}

// Only index the checked entry prefix of a validated commit descriptor.
pub(super) fn entry(b: &Block, i: usize) -> (u64, u32) {
    let pos = FIRST + i * WIDTH;
    (
        u64::from_le_bytes(field(b, pos)),
        u32::from_le_bytes(field(b, pos + 8)),
    )
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Record {
    Complete { sequence: u64, count: usize },
    Prefix { first: u8, last: u8 },
}

pub(super) fn decode(
    b: &Block,
    role: u64,
    header: Header,
) -> Result<(JournalLayout, Record), RecordError> {
    use RecordError::*;
    // These fields are invariant across all rewrites, including strict tears.
    if &b[1..8] != MAGIC || b[10] != role as u8 || b[11] != 0 {
        return Err(BadControl);
    }
    if u16::from_le_bytes(field(b, 8)) != VERSION {
        return Err(UnsupportedVersion);
    }
    if b[16..32] != header.volume_id
        || u64::from_le_bytes(field(b, 32)) != header.geometry.blocks()
        || u64::from_le_bytes(field(b, 40)) != header.generation.get()
    {
        return Err(WrongVolume);
    }
    let layout = JournalLayout::new(
        header,
        u16::from_le_bytes(field(b, 12)) as usize,
        u64::from_le_bytes(field(b, 48)),
    )
    .ok_or(BadLayout)?;
    if b[0] != b[LAST] {
        if !matches!((b[0], b[LAST]), (0x5a, 0xa5) | (0xa5, 0x5a)) {
            return Err(BadControl);
        }
        return Ok((
            layout,
            Record::Prefix {
                first: b[0],
                last: b[LAST],
            },
        ));
    }
    if crc32c(&b[..CRC]) != u32::from_le_bytes(field(b, CRC)) {
        return Err(BadChecksum);
    }
    let sequence = u64::from_le_bytes(field(b, 56));
    let count = u16::from_le_bytes(field(b, 14)) as usize;
    if b[0] != tag(sequence)
        || count > layout.capacity
        || (count != 0) != (role == COMMIT && sequence != 0)
    {
        return Err(BadControl);
    }
    if b[FIRST + count * WIDTH..CRC].iter().any(|&byte| byte != 0) {
        return Err(NonzeroReserved);
    }
    for i in 0..count {
        let pos = FIRST + i * WIDTH;
        let (home, _) = entry(b, i);
        let kind = match b[pos + 12] {
            1 => BlockKind::Metadata,
            2 => BlockKind::Data,
            _ => return Err(BadTarget),
        };
        if !layout.permits(kind, home) || (0..i).any(|j| entry(b, j).0 == home) {
            return Err(BadTarget);
        }
        if b[pos + 13..pos + WIDTH] != [0; 3] {
            return Err(NonzeroReserved);
        }
    }
    Ok((layout, Record::Complete { sequence, count }))
}

pub(super) fn select(checkpoint: Record, commit: Record) -> Result<JournalState, RecordError> {
    use Record::*;
    match (checkpoint, commit) {
        (Complete { sequence: k, .. }, Complete { sequence, .. }) if k == sequence => {
            Ok(JournalState::Clean { sequence })
        }
        (Complete { sequence: k, .. }, Complete { sequence, count })
            if k.checked_add(1) == Some(sequence) =>
        {
            Ok(JournalState::Committed { sequence, count })
        }
        // A prefix of the next commit cannot have changed any home block.
        (Complete { sequence, .. }, Prefix { first, last })
            if sequence != u64::MAX && last == tag(sequence) && first == tag(sequence + 1) =>
        {
            Ok(JournalState::Clean { sequence })
        }
        // A prefix of the next checkpoint leaves a complete commit to redo.
        (Prefix { first, last }, Complete { sequence, count })
            if sequence != 0 && first == tag(sequence) && last == tag(sequence - 1) =>
        {
            Ok(JournalState::Committed { sequence, count })
        }
        _ => Err(RecordError::Conflict),
    }
}

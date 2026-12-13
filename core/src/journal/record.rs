// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Two control blocks. Mismatched end tags distinguish a strict prefix tear
//! from a complete transition, even when a checksum byte happens to match.

use super::{BlockKind, CatalogFormat, JournalLayout, JournalState, RecordError, Update};
use crate::{BLOCK_SIZE, Block, Header, checksum::crc32c};

pub(super) const CHECKPOINT: u64 = 2;
pub(super) const COMMIT: u64 = 3;
pub(super) const PAYLOAD: u64 = 4;
const COMPACT: u16 = 1;
const PAGED: u16 = 2;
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

// A full CRC-protected codeword has a constant CRC residue. In version
// 2, bind the content before its embedded checksum instead. The filesystem
// decoder independently verifies the stored trailer of every metadata block.
pub(super) fn payload_crc(layout: JournalLayout, home: u64, bytes: &Block) -> u32 {
    if layout.format == CatalogFormat::Paged && layout.metadata_range().contains(&home) {
        crc32c(&bytes[..BLOCK_SIZE - 4])
    } else {
        crc32c(bytes)
    }
}

pub(super) fn encode(
    layout: JournalLayout,
    role: u64,
    sequence: u64,
    updates: &[Option<Update<'_>>],
    checkpoint_crc: u32,
    out: &mut Block,
) -> u32 {
    let version = match layout.format {
        CatalogFormat::Compact => COMPACT,
        CatalogFormat::Paged => PAGED,
    };
    out.fill(0);
    out[0] = tag(sequence);
    out[1..8].copy_from_slice(MAGIC);
    out[8..10].copy_from_slice(&version.to_le_bytes());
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
        out[pos + 8..pos + 12]
            .copy_from_slice(&payload_crc(layout, update.home, update.bytes).to_le_bytes());
        out[pos + 12] = update.kind as u8;
    }
    let root_crc = if version == PAGED && role == CHECKPOINT {
        out[FIRST..FIRST + 4].copy_from_slice(&checkpoint_crc.to_le_bytes());
        checkpoint_crc
    } else if version == PAGED && !updates.is_empty() {
        entry(out, updates.len() - 1).1
    } else {
        0
    };
    let crc = crc32c(&out[..CRC]);
    out[CRC..LAST].copy_from_slice(&crc.to_le_bytes());
    out[LAST] = tag(sequence);
    root_crc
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
    Complete {
        sequence: u64,
        count: usize,
        root_crc: u32,
    },
    Prefix {
        first: u8,
        last: u8,
    },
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
    let format = match u16::from_le_bytes(field(b, 8)) {
        COMPACT => CatalogFormat::Compact,
        PAGED => CatalogFormat::Paged,
        _ => return Err(UnsupportedVersion),
    };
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
        format,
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
    let checkpoint_crc = format == CatalogFormat::Paged && role == CHECKPOINT && sequence != 0;
    let end = if checkpoint_crc {
        FIRST + 4
    } else {
        FIRST + count * WIDTH
    };
    if b[end..CRC].iter().any(|&byte| byte != 0) {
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
    let root_crc = if checkpoint_crc {
        u32::from_le_bytes(field(b, FIRST))
    } else if format == CatalogFormat::Paged && count != 0 {
        // Require data first, then every active page in order and the root
        // last. The root itself must agree with this page count at recovery.
        let home = layout.metadata_range().start;
        let first = (0..count)
            .find(|&i| entry(b, i).0 < layout.data_range().start)
            .ok_or(BadTarget)?;
        if !(2..=format.slots()).contains(&(count - first)) || entry(b, count - 1).0 != home {
            return Err(BadTarget);
        }
        for i in first..count - 1 {
            if entry(b, i).0 != home + 1 + (i - first) as u64 {
                return Err(BadTarget);
            }
        }
        entry(b, count - 1).1
    } else {
        0
    };
    Ok((
        layout,
        Record::Complete {
            sequence,
            count,
            root_crc,
        },
    ))
}

pub(super) fn select(
    checkpoint: Record,
    commit: Record,
) -> Result<(JournalState, u32), RecordError> {
    use Record::*;
    match (checkpoint, commit) {
        (
            Complete {
                sequence: k,
                root_crc,
                ..
            },
            Complete {
                sequence,
                root_crc: other,
                ..
            },
        ) if k == sequence && root_crc == other => Ok((JournalState::Clean { sequence }, root_crc)),
        (
            Complete { sequence: k, .. },
            Complete {
                sequence,
                count,
                root_crc,
            },
        ) if k.checked_add(1) == Some(sequence) => {
            Ok((JournalState::Committed { sequence, count }, root_crc))
        }
        // A prefix of the next commit cannot have changed any home block.
        (
            Complete {
                sequence, root_crc, ..
            },
            Prefix { first, last },
        ) if sequence != u64::MAX && last == tag(sequence) && first == tag(sequence + 1) => {
            Ok((JournalState::Clean { sequence }, root_crc))
        }
        // A prefix of the next checkpoint leaves a complete commit to redo.
        (
            Prefix { first, last },
            Complete {
                sequence,
                count,
                root_crc,
            },
        ) if sequence != 0 && first == tag(sequence) && last == tag(sequence - 1) => {
            Ok((JournalState::Committed { sequence, count }, root_crc))
        }
        _ => Err(RecordError::Conflict),
    }
}

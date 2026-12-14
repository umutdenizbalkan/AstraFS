// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Two control blocks. Mismatched end tags distinguish a strict prefix tear
//! from a complete transition, even when a checksum byte happens to match.

use super::{
    BlockKind, CatalogFormat, JournalLayout, JournalState, MAX_CATALOG_PAGES, RecordError, Update,
};
use crate::{BLOCK_SIZE, Block, Header, checksum::crc32c};

pub(super) const CHECKPOINT: u64 = 2;
pub(super) const COMMIT: u64 = 3;
pub(super) const PAYLOAD: u64 = 4;
const COMPACT: u16 = 1;
const PAGED: u16 = 2;
const INCREMENTAL: u16 = 3;
const GROUPED: u16 = 4;
const MAGIC: &[u8; 7] = b"AFSJRNL";
const FIRST: usize = 64;
const WIDTH: usize = 16;
const LAST: usize = BLOCK_SIZE - 1;
const CRC: usize = LAST - 4;
pub(super) const LIMIT: usize = (CRC - FIRST) / WIDTH;

// Version 3 leaves room for both bindings even at maximum capacity.
const BINDINGS: usize = 4064;
const _: () = assert!(FIRST + (LIMIT - 1 - MAX_CATALOG_PAGES) * WIDTH <= BINDINGS);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Binding {
    pub generation: u64,
    pub crc: u32,
}

impl Binding {
    fn read(b: &Block, at: usize) -> Self {
        Self {
            generation: u64::from_le_bytes(field(b, at)),
            crc: u32::from_le_bytes(field(b, at + 8)),
        }
    }

    fn write(self, b: &mut Block, at: usize) {
        b[at..at + 8].copy_from_slice(&self.generation.to_le_bytes());
        b[at + 8..at + 12].copy_from_slice(&self.crc.to_le_bytes());
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Publication {
    pub root: Binding,
    pub prior: Binding,
    pub changed: u8,
}

impl Publication {
    fn legacy(generation: u64, crc: u32) -> Self {
        Self {
            root: Binding { generation, crc },
            ..Self::default()
        }
    }

    fn decode(
        b: &Block,
        layout: JournalLayout,
        sequence: u64,
        count: usize,
    ) -> Result<Self, RecordError> {
        use RecordError::*;
        let root = Binding::read(b, BINDINGS);
        let prior = Binding::read(b, BINDINGS + 12);
        let changed = b[BINDINGS + 24];
        let publication = Self {
            root,
            prior,
            changed,
        };
        if b[BINDINGS + 25..CRC].iter().any(|&v| v != 0) {
            return Err(NonzeroReserved);
        }
        if sequence == 0 {
            return if publication == Self::default() {
                Ok(publication)
            } else {
                Err(BadControl)
            };
        }
        if prior.generation >= sequence
            || (prior.generation == 0) != (sequence == 1)
            || (sequence == 1 && prior.crc != 0)
            || root.generation == 0
            || changed >> MAX_CATALOG_PAGES != 0
        {
            return Err(BadControl);
        }
        let publishes = root.generation == sequence;
        if !publishes && (root != prior || changed != 0) {
            return Err(Conflict);
        }
        if count != 0 {
            // Require an exact suffix of changed pages in ascending order
            // and then the new root. No metadata at all for data-only redo.
            let home = layout.metadata_range().start;
            let data = count
                .checked_sub(changed.count_ones() as usize + usize::from(publishes))
                .ok_or(BadTarget)?;
            if data > layout.data_capacity()
                || (0..data).any(|i| entry(b, i).0 < layout.data_range().start)
            {
                return Err(BadTarget);
            }
            let mut slot = data;
            for i in 0..MAX_CATALOG_PAGES {
                if changed & (1 << i) != 0 {
                    if entry(b, slot).0 != home + 1 + i as u64 {
                        return Err(BadTarget);
                    }
                    slot += 1;
                }
            }
            if publishes && entry(b, slot) != (home, root.crc) {
                return Err(BadTarget);
            }
        }
        Ok(publication)
    }
}

fn tag(sequence: u64) -> u8 {
    if sequence.is_multiple_of(2) {
        0xa5
    } else {
        0x5a
    }
}

// A full CRC-protected codeword has a constant CRC residue. In versions
// 2 and 3, bind the content before its embedded checksum instead. The filesystem
// decoder independently verifies the stored trailer of every metadata block.
pub(super) fn payload_crc(layout: JournalLayout, home: u64, bytes: &Block) -> u32 {
    if layout.format != CatalogFormat::Compact && layout.metadata_range().contains(&home) {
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
    current: Publication,
    out: &mut Block,
) -> Publication {
    let version = match layout.format {
        CatalogFormat::Compact => COMPACT,
        CatalogFormat::Paged => PAGED,
        CatalogFormat::Incremental if layout.group.is_some() => GROUPED,
        CatalogFormat::Incremental => INCREMENTAL,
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
    out[40..48].copy_from_slice(&layout.binding().to_le_bytes());
    out[48..56].copy_from_slice(&layout.metadata_blocks.to_le_bytes());
    out[56..64].copy_from_slice(&sequence.to_le_bytes());
    for (i, update) in updates.iter().flatten().enumerate() {
        let pos = FIRST + i * WIDTH;
        out[pos..pos + 8].copy_from_slice(&update.home.to_le_bytes());
        out[pos + 8..pos + 12]
            .copy_from_slice(&payload_crc(layout, update.home, update.bytes).to_le_bytes());
        out[pos + 12] = update.kind as u8;
    }
    let publication = if layout.format == CatalogFormat::Incremental {
        let mut next = current;
        if role == COMMIT {
            next.prior = current.root;
            next.changed = 0;
            let home = layout.metadata_range().start;
            for (i, update) in updates.iter().flatten().enumerate() {
                if update.home == home {
                    next.root = Binding {
                        generation: sequence,
                        crc: entry(out, i).1,
                    };
                } else if update.kind == BlockKind::Metadata {
                    next.changed |= 1 << (update.home - home - 1);
                }
            }
        }
        next.root.write(out, BINDINGS);
        next.prior.write(out, BINDINGS + 12);
        out[BINDINGS + 24] = next.changed;
        next
    } else if version == PAGED && role == CHECKPOINT {
        out[FIRST..FIRST + 4].copy_from_slice(&current.root.crc.to_le_bytes());
        current
    } else if version == PAGED && !updates.is_empty() {
        Publication::legacy(sequence, entry(out, updates.len() - 1).1)
    } else {
        Publication::legacy(sequence, 0)
    };
    let crc = crc32c(&out[..CRC]);
    out[CRC..LAST].copy_from_slice(&crc.to_le_bytes());
    out[LAST] = tag(sequence);
    publication
}

fn field<const N: usize>(b: &Block, at: usize) -> [u8; N] {
    let mut result = [0; N];
    result.copy_from_slice(&b[at..at + N]);
    result
}

pub(super) fn entry_count(b: &Block) -> usize {
    u16::from_le_bytes(field(b, 14)) as usize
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
        publication: Publication,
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
    group: Option<crate::group::Group>,
) -> Result<(JournalLayout, Record), RecordError> {
    use RecordError::*;
    // These fields are invariant across all rewrites, including strict tears.
    if &b[1..8] != MAGIC || b[10] != role as u8 || b[11] != 0 {
        return Err(BadControl);
    }
    let version = u16::from_le_bytes(field(b, 8));
    if group.is_some() && matches!(version, COMPACT | PAGED | INCREMENTAL) {
        return Err(BadLayout);
    }
    if (version == GROUPED) != group.is_some() {
        return Err(UnsupportedVersion);
    }
    let format = match version {
        COMPACT => CatalogFormat::Compact,
        PAGED => CatalogFormat::Paged,
        INCREMENTAL | GROUPED => CatalogFormat::Incremental,
        _ => return Err(UnsupportedVersion),
    };
    if b[16..32] != header.volume_id
        || u64::from_le_bytes(field(b, 32)) != header.geometry.blocks()
        || u64::from_le_bytes(field(b, 40))
            != group.map_or(header.generation.get(), |g| g.binding())
    {
        return Err(WrongVolume);
    }
    let layout = JournalLayout::new(
        header,
        u16::from_le_bytes(field(b, 12)) as usize,
        u64::from_le_bytes(field(b, 48)),
        format,
        group,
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
    let count = entry_count(b);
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
    let padding_end = if format == CatalogFormat::Incremental {
        BINDINGS
    } else {
        CRC
    };
    if b[end..padding_end].iter().any(|&byte| byte != 0) {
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
    let publication = if format == CatalogFormat::Incremental {
        Publication::decode(b, layout, sequence, count)?
    } else if checkpoint_crc {
        Publication::legacy(sequence, u32::from_le_bytes(field(b, FIRST)))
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
        Publication::legacy(sequence, entry(b, count - 1).1)
    } else {
        Publication::legacy(sequence, 0)
    };
    Ok((
        layout,
        Record::Complete {
            sequence,
            count,
            publication,
        },
    ))
}

pub(super) fn select(
    format: CatalogFormat,
    checkpoint: Record,
    commit: Record,
) -> Result<(JournalState, Publication), RecordError> {
    use Record::*;
    match (checkpoint, commit) {
        (
            Complete {
                sequence: k,
                publication,
                ..
            },
            Complete {
                sequence,
                publication: other,
                ..
            },
        ) if k == sequence && publication == other => {
            Ok((JournalState::Clean { sequence }, publication))
        }
        (
            Complete {
                sequence: k,
                publication: old,
                ..
            },
            Complete {
                sequence,
                count,
                publication,
            },
        ) if k.checked_add(1) == Some(sequence)
            && (format != CatalogFormat::Incremental || publication.prior == old.root) =>
        {
            Ok((JournalState::Committed { sequence, count }, publication))
        }
        // A prefix of the next commit cannot have changed any home block.
        (
            Complete {
                sequence,
                publication,
                ..
            },
            Prefix { first, last },
        ) if sequence != u64::MAX && last == tag(sequence) && first == tag(sequence + 1) => {
            Ok((JournalState::Clean { sequence }, publication))
        }
        // A prefix of the next checkpoint leaves a complete commit to redo.
        (
            Prefix { first, last },
            Complete {
                sequence,
                count,
                publication,
            },
        ) if sequence != 0 && first == tag(sequence) && last == tag(sequence - 1) => {
            Ok((JournalState::Committed { sequence, count }, publication))
        }
        _ => Err(RecordError::Conflict),
    }
}

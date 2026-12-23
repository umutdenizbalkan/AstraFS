// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Orphan leaves (`AFS2ORPH`, level 0): 32-byte records, 125 per leaf, C2.
//!
//! Deferred to [`reclaim`](super::reclaim), which reads the inode as well: each
//! record's inode exists, and its link count, type and mappings agree with the
//! kind and the cursor.

use super::{
    bytes::{u8_at, u64_at},
    envelope::{
        self, CHECKSUM, Context, ENVELOPE, Envelope, Expect, MAX_INODE, Magic, finish, reserved,
    },
    error::{Error, Field, Problem, Result, Structure, expect, range},
};
use crate::Block;

const O: Structure = Structure::OrphanLeaf;
pub const ORPHAN_RECORD: usize = 32;
pub const ORPHAN_CAPACITY: usize = 125;
/// The end of the record area and start of the zero padding.
pub const ORPHAN_END: usize = ENVELOPE + ORPHAN_RECORD * ORPHAN_CAPACITY;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrphanKind {
    Unlinked,
    Truncate,
    Both,
}

impl OrphanKind {
    /// Whether the last name is gone.
    pub const fn is_unlinked(self) -> bool {
        matches!(self, Self::Unlinked | Self::Both)
    }
    /// Whether blocks from the cursor on have to go.
    pub const fn truncates(self) -> bool {
        matches!(self, Self::Truncate | Self::Both)
    }
    pub const fn byte(self) -> u8 {
        match self {
            Self::Unlinked => 1,
            Self::Truncate => 2,
            Self::Both => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrphanRecord {
    pub inode: u64,
    pub kind: OrphanKind,
    /// The first logical block still to free; 0 if only unlinked.
    pub cursor: u64,
}

impl OrphanRecord {
    pub(crate) fn body(&self) -> [u8; ORPHAN_RECORD] {
        let mut out = [0; ORPHAN_RECORD];
        out[..8].copy_from_slice(&self.inode.to_le_bytes());
        out[8] = self.kind.byte();
        out[16..24].copy_from_slice(&self.cursor.to_le_bytes());
        out
    }
}

fn record(block: &Block, index: usize) -> Result<OrphanRecord> {
    let at = ENVELOPE + ORPHAN_RECORD * index;
    let inode = u64_at(block, at).unwrap_or(0);
    range(O, Field::InodeNumber, 1, MAX_INODE, inode)?;
    let kind = match u8_at(block, at + 8).unwrap_or(0) {
        1 => OrphanKind::Unlinked,
        2 => OrphanKind::Truncate,
        3 => OrphanKind::Both,
        other => {
            return Err(Error::new(
                O,
                Field::OrphanKind,
                Problem::Unknown {
                    value: other.into(),
                },
            ));
        }
    };
    reserved(O, at + 9, at + 16, block)?;
    let cursor = u64_at(block, at + 16).unwrap_or(0);
    if kind == OrphanKind::Unlinked {
        expect(O, Field::Cursor, 0, cursor)?;
    }
    reserved(O, at + 24, at + 32, block)?;
    Ok(OrphanRecord {
        inode,
        kind,
        cursor,
    })
}

/// A checked orphan leaf.
#[derive(Debug, Clone, Copy)]
pub struct OrphanLeaf<'a> {
    block: &'a Block,
    envelope: Envelope,
}

impl<'a> OrphanLeaf<'a> {
    pub fn encode(
        envelope: &Envelope,
        records: &[OrphanRecord],
        expected: &Expect,
        context: &Context,
        out: &mut Block,
    ) -> Result<()> {
        out.fill(0);
        if records.len() > ORPHAN_CAPACITY {
            return Err(Error::new(
                O,
                Field::Count,
                Problem::Capacity {
                    capacity: ORPHAN_CAPACITY as u64,
                    actual: records.len() as u64,
                },
            )
            .at(envelope.address));
        }
        let mut header = *envelope;
        header.count = records.len() as u16;
        header.write(out);
        for (i, r) in records.iter().enumerate() {
            let at = ENVELOPE + ORPHAN_RECORD * i;
            out[at..at + ORPHAN_RECORD].copy_from_slice(&r.body());
        }
        finish(out, |block| {
            OrphanLeaf::decode(block, expected, context).map(|_| ())
        })
    }

    pub fn decode(block: &'a Block, expected: &Expect, context: &Context) -> Result<Self> {
        let envelope = envelope::check(block, expected, context)?;
        Self::check_body(block, &envelope)
    }

    pub(crate) fn check_body(block: &'a Block, envelope: &Envelope) -> Result<Self> {
        let at = |e: Error| e.at_opt(Some(envelope.address));
        envelope::typed(envelope, Magic::Orphan).map_err(at)?;
        expect(O, Field::Level, 0, envelope.level.into()).map_err(at)?;
        let count = usize::from(envelope.count);
        let mut previous = None;
        for i in 0..count {
            let r = record(block, i).map_err(|e| at(e.item(i)))?;
            if let Some(previous) = previous
                && r.inode <= previous
            {
                return Err(at(Error::new(
                    O,
                    Field::Key,
                    Problem::Order {
                        previous,
                        actual: r.inode,
                    },
                )
                .item(i)));
            }
            previous = Some(r.inode);
        }
        reserved(O, ENVELOPE + ORPHAN_RECORD * count, CHECKSUM, block).map_err(at)?;
        Ok(Self {
            block,
            envelope: *envelope,
        })
    }

    /// The view of a page that passed [`Self::decode`] and did not change.
    pub(crate) const fn checked(block: &'a Block, envelope: &Envelope) -> Self {
        Self {
            block,
            envelope: *envelope,
        }
    }

    /// The checked envelope.
    pub const fn envelope(&self) -> &Envelope {
        &self.envelope
    }

    pub fn len(&self) -> usize {
        usize::from(self.envelope.count)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn record(&self, index: usize) -> Option<OrphanRecord> {
        if index >= self.len() {
            return None;
        }
        record(self.block, index).ok()
    }
}

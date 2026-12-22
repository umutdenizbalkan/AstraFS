// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Directory leaves (`AFS2DIRT`) and entry keys.
//!
//! Local checks: slot density, key order, keys below 2^62, entry inode,
//! type, name length and name bytes. Context check, separate from decode:
//! [`DirLeaf::check_keys`] recomputes each key's bucket with the volume's
//! hash key, as FSCK and scrub do. Deferred: the target's type, link counts
//! and reachability.

use super::{
    bytes::{u8_at, u64_at},
    envelope::{self, Context, Envelope, Expect, MAX_INODE, Magic, finish},
    error::{Error, Field, Problem, Result, Structure, expect, range},
    siphash::siphash24,
    slotted,
};
use crate::Block;

const D: Structure = Structure::DirEntry;
/// Smallest entry payload: 10 bytes and a one-byte name.
pub const MIN_ENTRY: usize = 11;
pub const MAX_NAME: usize = 255;
/// Items per directory leaf: 4,028 / (12 + 11).
pub const DIR_CAPACITY: usize = slotted::capacity(MIN_ENTRY);
/// Keys lie below 2^62: a 55-bit hash bucket shifted by 7.
pub const KEY_LIMIT: u64 = 1 << 62;
/// Linux `d_type` values that format 2 stores.
pub const ENTRY_TYPES: [u8; 7] = [1, 2, 4, 6, 8, 10, 12];

/// `key = ((H >> 9) << 7) | c` with `H = SipHash-2-4(hash key, name)`.
pub fn entry_key(hash_key: &[u8; 16], name: &[u8], c: u8) -> Option<u64> {
    (c < 128).then(|| ((siphash24(hash_key, name) >> 9) << 7) | u64::from(c))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirEntry<'a> {
    pub key: u64,
    pub inode: u64,
    /// Linux `d_type`.
    pub kind: u8,
    pub name: &'a [u8],
}

fn check_entry(key: u64, payload: &[u8]) -> Result<DirEntry<'_>> {
    range(D, Field::Key, 0, KEY_LIMIT - 1, key)?;
    let inode = u64_at(payload, 0).unwrap_or(0);
    range(D, Field::EntryInode, 1, MAX_INODE, inode)?;
    let kind = u8_at(payload, 8).unwrap_or(0);
    if !ENTRY_TYPES.contains(&kind) {
        return Err(Error::new(
            D,
            Field::EntryType,
            Problem::Unknown { value: kind.into() },
        ));
    }
    let len = u8_at(payload, 9).map_or(0, usize::from);
    range(D, Field::NameLength, 1, MAX_NAME as u64, len as u64)?;
    expect(
        D,
        Field::SlotLength,
        (10 + len) as u64,
        payload.len() as u64,
    )?;
    let name = &payload[10..];
    if let Some(&b) = name.iter().find(|&&b| b == 0 || b == b'/') {
        return Err(Error::new(
            D,
            Field::Name,
            Problem::Unknown { value: b.into() },
        ));
    }
    if name == b"." || name == b".." {
        return Err(Error::new(
            D,
            Field::Name,
            Problem::Unsupported {
                value: name.len() as u64,
            },
        ));
    }
    Ok(DirEntry {
        key,
        inode,
        kind,
        name,
    })
}

/// A checked directory leaf.
#[derive(Debug, Clone, Copy)]
pub struct DirLeaf<'a> {
    block: &'a Block,
    envelope: Envelope,
}

impl<'a> DirLeaf<'a> {
    pub fn encode(
        envelope: &Envelope,
        entries: &[DirEntry<'_>],
        expected: &Expect,
        context: &Context,
        out: &mut Block,
    ) -> Result<()> {
        const S: Structure = Structure::SlottedLeaf;
        out.fill(0);
        if entries.len() > DIR_CAPACITY {
            return Err(Error::new(
                S,
                Field::Count,
                Problem::Capacity {
                    capacity: DIR_CAPACITY as u64,
                    actual: entries.len() as u64,
                },
            )
            .at(envelope.address));
        }
        if let Some((i, e)) = entries
            .iter()
            .enumerate()
            .find(|(_, e)| e.name.len() > MAX_NAME)
        {
            return Err(Error::new(
                D,
                Field::NameLength,
                Problem::Range {
                    min: 1,
                    max: MAX_NAME as u64,
                    actual: e.name.len() as u64,
                },
            )
            .item(i)
            .at(envelope.address));
        }
        let mut header = *envelope;
        header.count = entries.len() as u16;
        header.write(out);
        slotted::write(
            out,
            S,
            MIN_ENTRY,
            entries.iter().map(|e| (e.key, 10 + e.name.len())),
            |i, at, out| {
                let e = &entries[i];
                out[at..at + 8].copy_from_slice(&e.inode.to_le_bytes());
                out[at + 8] = e.kind;
                out[at + 9] = e.name.len() as u8;
                out[at + 10..at + 10 + e.name.len()].copy_from_slice(e.name);
                Ok(())
            },
        )
        .map_err(|e| e.at_opt(Some(envelope.address)))?;
        finish(out, |block| {
            DirLeaf::decode(block, expected, context).map(|_| ())
        })
    }

    pub fn decode(block: &'a Block, expected: &Expect, context: &Context) -> Result<Self> {
        let envelope = envelope::check(block, expected, context)?;
        Self::check_body(block, &envelope)
    }

    pub(crate) fn check_body(block: &'a Block, envelope: &Envelope) -> Result<Self> {
        let at = |e: Error| e.at_opt(Some(envelope.address));
        envelope::typed(envelope, Magic::Directory).map_err(at)?;
        let count = usize::from(envelope.count);
        expect(
            Structure::SlottedLeaf,
            Field::Level,
            0,
            envelope.level.into(),
        )
        .map_err(at)?;
        slotted::check(block, Structure::SlottedLeaf, count, MIN_ENTRY).map_err(at)?;
        for i in 0..count {
            let s = slotted::slot(block, i);
            check_entry(s.key, &block[s.offset..s.offset + s.length]).map_err(|e| at(e.item(i)))?;
        }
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

    pub fn entry(&self, index: usize) -> Option<DirEntry<'a>> {
        if index >= self.len() {
            return None;
        }
        let s = slotted::slot(self.block, index);
        check_entry(s.key, self.block.get(s.offset..s.offset + s.length)?).ok()
    }

    /// Context check: each key's bucket equals the bucket of its name under
    /// the volume's hash key. The low 7 bits, the slot in the bucket, are
    /// not derived from the name.
    pub fn check_keys(&self, hash_key: &[u8; 16]) -> Result<()> {
        for i in 0..self.len() {
            let Some(e) = self.entry(i) else {
                continue;
            };
            let bucket = entry_key(hash_key, e.name, 0).unwrap_or(0);
            if e.key >> 7 != bucket >> 7 {
                return Err(Error::new(
                    D,
                    Field::Key,
                    Problem::Recomputed {
                        stored: e.key,
                        computed: bucket | (e.key & 0x7f),
                    },
                )
                .item(i)
                .at(self.envelope.address));
            }
        }
        Ok(())
    }
}

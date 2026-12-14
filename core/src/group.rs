// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Immutable, mirrored storage group directory. Absolute addresses are
//! derived from checked geometry. On-disk table entries must agree exactly.

use crate::{
    Block, DecodeError, Geometry, Header,
    checksum::crc32c,
    journal::{CatalogFormat, MAX_UPDATES},
};
use core::ops::Range;

pub const MAX_GROUPS: u32 = 64;
pub(crate) const VERSION: u32 = 1;
const FIRST: usize = 64;
const WIDTH: usize = 48;
const CRC: usize = crate::BLOCK_SIZE - 4;
const _: () = assert!(FIRST + WIDTH * MAX_GROUPS as usize <= CRC);
const FORMAT: CatalogFormat = CatalogFormat::Incremental;

/// All entries are canonical. Keep only the verified parameters in memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupTable {
    geometry: Geometry,
    count: u32,
    capacity: usize,
}

/// Stable within one volume. The range includes controls, log slots and homes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Group {
    start: u64,
    end: u64,
    capacity: usize,
    count: u32,
    id: u32,
}

impl GroupTable {
    /// At least two groups, each with two controls, a journal large enough for
    /// one full snapshot plus data, five metadata homes and at least one data block.
    pub fn new(geometry: Geometry, count: u32, capacity: usize) -> Option<Self> {
        if !(2..=MAX_GROUPS).contains(&count)
            || !(FORMAT.slots() + 1..=MAX_UPDATES - FORMAT.cache_slots()).contains(&capacity)
            || (geometry.blocks() - 2) / u64::from(count) < 3 + (capacity + FORMAT.slots()) as u64
        {
            return None;
        }
        Some(Self {
            geometry,
            count,
            capacity,
        })
    }

    pub fn count(self) -> u32 {
        self.count
    }

    pub fn group(self, id: u32) -> Option<Group> {
        (1..=self.count).contains(&id).then(|| self.entry(id))
    }

    pub fn groups(self) -> impl Iterator<Item = Group> {
        (1..=self.count).map(move |id| self.entry(id))
    }

    // Materialize the bounds once on selection. I/O needs no division.
    fn entry(self, id: u32) -> Group {
        Group {
            start: self.boundary(id - 1),
            end: self.boundary(id),
            capacity: self.capacity,
            count: self.count,
            id,
        }
    }

    // i <= count. The quotient and distributed remainder sum to exactly
    // the available blocks at i == count, even on the largest legal volume.
    fn boundary(self, i: u32) -> u64 {
        let blocks = self.geometry.blocks() - 2;
        let n = u64::from(self.count);
        let i = u64::from(i);
        2 + i * (blocks / n) + i.min(blocks % n)
    }

    pub(crate) fn encode(self, header: Header, out: &mut Block) {
        header.encode(out);
        out[8..12].copy_from_slice(&VERSION.to_le_bytes());
        out[56..60].copy_from_slice(&self.count.to_le_bytes());
        out[60..64].copy_from_slice(&(self.capacity as u32).to_le_bytes());
        for (g, row) in self
            .groups()
            .zip(out[FIRST..CRC].as_chunks_mut::<WIDTH>().0)
        {
            for (dst, word) in row.as_chunks_mut::<8>().0.iter_mut().zip(g.words()) {
                dst.copy_from_slice(&word.to_le_bytes());
            }
        }
        let sum = crc32c(&out[..CRC]);
        out[CRC..].copy_from_slice(&sum.to_le_bytes());
    }

    // The caller has verified length, CRC, version, flags and geometry.
    pub(crate) fn decode(header: Header, b: &Block) -> Result<Self, DecodeError> {
        let bad = DecodeError::InvalidGroupTable;
        if header.generation.get() != 1 {
            return Err(bad);
        }
        let count = u32::from_le_bytes(crate::header::field(b, 56));
        let capacity = u32::from_le_bytes(crate::header::field(b, 60));
        let table = Self::new(header.geometry, count, capacity as usize).ok_or(bad)?;
        for (g, row) in table.groups().zip(b[FIRST..CRC].as_chunks::<WIDTH>().0) {
            for (src, expected) in row.as_chunks::<8>().0.iter().zip(g.words()) {
                if *src != expected.to_le_bytes() {
                    return Err(bad);
                }
            }
        }
        if b[FIRST + WIDTH * count as usize..CRC]
            .iter()
            .any(|&v| v != 0)
        {
            return Err(DecodeError::NonzeroReserved);
        }
        Ok(table)
    }
}

impl Group {
    pub fn id(self) -> u32 {
        self.id
    }

    pub fn range(self) -> Range<u64> {
        self.start..self.end
    }

    pub fn capacity(self) -> usize {
        self.capacity
    }

    pub fn root(self) -> u64 {
        self.range().start + 2 + self.capacity() as u64
    }

    pub fn data_range(self) -> Range<u64> {
        self.root() + FORMAT.slots() as u64..self.range().end
    }

    // Generation one is the only supported immutable directory. Include the
    // group count so a changed partition cannot silently reuse an old binding.
    pub(crate) fn binding(self) -> u64 {
        (1u64 << 32) | (u64::from(self.count) << 16) | u64::from(self.id)
    }

    fn words(self) -> [u64; 6] {
        let range = self.range();
        [
            u64::from(self.id),
            range.start,
            range.end,
            self.root(),
            0,
            0,
        ]
    }
}

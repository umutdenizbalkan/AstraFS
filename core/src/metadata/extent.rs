// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use super::{InodeId, InodeKind, Metadata, MetadataError as Error};
use crate::{AllocError, BLOCK_SIZE, Extent};
use core::ops::Range;

const BLOCK: u64 = BLOCK_SIZE as u64;

/// One block-aligned mapping. A partial truncate can hide the last
/// block's suffix, even after the file grows again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileExtent {
    file: InodeId,
    start: u64,
    visible_end: u64,
    physical: Extent,
}

impl FileExtent {
    pub(super) fn file(self) -> InodeId {
        self.file
    }

    /// Visible logical byte range, excluding any clipped tail.
    pub fn bytes(self) -> Range<u64> {
        self.start..self.visible_end
    }

    /// Occupied physical blocks, including any clipped tail.
    pub fn physical(self) -> Extent {
        self.physical
    }

    pub(super) fn from_catalog(
        file: InodeId,
        start: u64,
        visible_end: u64,
        physical: Extent,
    ) -> Option<Self> {
        let bytes = visible_end.checked_sub(start)?;
        if !start.is_multiple_of(BLOCK) || bytes.div_ceil(BLOCK) != physical.blocks() {
            return None;
        }
        // The hidden suffix of a clipped block must also be addressable.
        start.checked_add(physical.blocks().checked_mul(BLOCK)?)?;
        Some(Self {
            file,
            start,
            visible_end,
            physical,
        })
    }

    pub(super) fn occupied_end(self) -> u64 {
        // Checked when preparing the mapping. Merges preserve the right end.
        self.start + self.physical.blocks() * BLOCK
    }
}

/// A maximal span in one mapping or hole, starting at the queried byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mapping {
    Eof,
    Hole { bytes: u64 },
    Data { device_offset: u64, bytes: u64 },
}

/// Exclusive, unpublished allocation. Initialize all returned physical blocks
/// before publishing. Dropping this value leaves metadata and space unchanged.
#[must_use = "initialize the blocks and publish, or drop to abandon the allocation"]
pub struct Allocation<'m, 'a, const N: usize> {
    state: &'m mut Metadata<'a, N>,
    slot: usize,
    taken: Extent,
    merged: FileExtent,
    replaced: Range<usize>,
}

impl<const N: usize> Allocation<'_, '_, N> {
    /// Only these blocks are new. Adjacent mappings are already owned.
    pub fn extent(&self) -> Extent {
        self.taken
    }

    /// The caller certifies that all new block contents are initialized.
    /// This publishes only in memory and issues no device operations.
    pub fn publish(self) -> Result<(), Error> {
        let state = self.state;
        state.free.reserve(self.taken)?;
        let i = self.replaced.start;
        if self.replaced.is_empty() {
            state.mappings.insert(i, self.merged);
        } else {
            state.mappings.slots[i] = Some(self.merged);
            if self.replaced.len() == 2 {
                state.mappings.erase(i + 1..i + 2);
            }
        }
        let inode = state.record_mut(self.slot);
        inode.size_bytes = inode.size_bytes.max(self.merged.visible_end);
        // Newly reserved blocks are disjoint and bounded by the volume.
        inode.allocated_blocks += self.taken.blocks();
        Ok(())
    }
}

impl<'a, const N: usize> Metadata<'a, N> {
    pub(super) fn file_slot(&self, file: InodeId) -> Result<usize, Error> {
        let slot = self.slot(file)?;
        if self.record(slot).kind != InodeKind::File {
            return Err(Error::NotFile);
        }
        Ok(slot)
    }

    fn span(&self, file: InodeId) -> Range<usize> {
        let items = self.mappings.active();
        let start = items.partition_point(|s| s.is_some_and(|e| e.file < file));
        let end = items.partition_point(|s| s.is_some_and(|e| e.file <= file));
        start..end
    }

    /// Occupied runs in logical order, omitting holes.
    pub fn extents(&self, file: InodeId) -> Result<impl Iterator<Item = FileExtent> + '_, Error> {
        self.file_slot(file)?;
        Ok(self.mappings.active()[self.span(file)]
            .iter()
            .flatten()
            .copied())
    }

    /// Translate a byte offset. A hole reads as zeros, including the hidden
    /// tail of a partially truncated block after subsequent sparse growth.
    pub fn map_offset(&self, file: InodeId, offset: u64) -> Result<Mapping, Error> {
        let size = self.record(self.file_slot(file)?).size_bytes;
        if offset >= size {
            return Ok(Mapping::Eof);
        }
        let items = self.mappings.active();
        let i =
            items.partition_point(|s| s.is_some_and(|e| (e.file, e.visible_end) <= (file, offset)));
        let Some(e) = items.get(i).copied().flatten().filter(|e| e.file == file) else {
            return Ok(Mapping::Hole {
                bytes: size - offset,
            });
        };
        if offset < e.start {
            return Ok(Mapping::Hole {
                bytes: e.start - offset,
            });
        }
        // Geometry bounds every physical end in bytes.
        Ok(Mapping::Data {
            device_offset: e.physical.start() * BLOCK + (offset - e.start),
            bytes: e.visible_end - offset,
        })
    }

    /// Plan a contiguous run at a logical block number. All three numeric
    /// arguments are in blocks. Reject overlap, even with a partial last block.
    /// Alignment applies to the physical run. Publication may extend EOF.
    pub fn prepare_allocation(
        &mut self,
        file: InodeId,
        logical_block: u64,
        blocks: u64,
        alignment: u64,
    ) -> Result<Allocation<'_, 'a, N>, Error> {
        let slot = self.file_slot(file)?;
        if blocks == 0 {
            return Err(Error::Space(AllocError::ZeroLength));
        }
        let start = logical_block
            .checked_mul(BLOCK)
            .ok_or(Error::OffsetOverflow)?;
        let end = logical_block
            .checked_add(blocks)
            .and_then(|n| n.checked_mul(BLOCK))
            .ok_or(Error::OffsetOverflow)?;
        let items = self.mappings.active();
        let i = items.partition_point(|s| s.is_some_and(|e| (e.file, e.start) < (file, start)));
        let left = i
            .checked_sub(1)
            .and_then(|j| items[j])
            .filter(|e| e.file == file);
        let right = items.get(i).copied().flatten().filter(|e| e.file == file);
        if left.is_some_and(|e| e.occupied_end() > start) || right.is_some_and(|e| e.start < end) {
            return Err(Error::Overlap);
        }

        let taken = self.free.candidate(blocks, alignment)?;
        let mut merged = FileExtent {
            file,
            start,
            visible_end: end,
            physical: taken,
        };
        let mut replaced = i..i;
        // A clipped left tail remains a hole even on physical adjacency.
        if let Some(e) =
            left.filter(|e| e.visible_end == start && e.physical.end() == taken.start())
        {
            merged.start = e.start;
            merged.physical = Extent::new(
                self.geometry,
                e.physical.start(),
                e.physical.blocks() + blocks,
            )?;
            replaced.start -= 1;
        }
        if let Some(e) = right.filter(|e| end == e.start && taken.end() == e.physical.start()) {
            merged.visible_end = e.visible_end;
            merged.physical = Extent::new(
                self.geometry,
                merged.physical.start(),
                merged.physical.blocks() + e.physical.blocks(),
            )?;
            replaced.end += 1;
        }
        if replaced.is_empty() && self.mappings.full() {
            return Err(Error::MappingsFull);
        }
        Ok(Allocation {
            state: self,
            slot,
            taken,
            merged,
            replaced,
        })
    }

    // A partial overwrite has initialized the hidden suffix with zeros.
    // Extend visibility only through the written byte and rejoin the next
    // mapping if that fills the gap which previously kept them separate.
    pub(crate) fn reveal_write(&mut self, file: InodeId, end: u64) -> Result<(), Error> {
        let slot = self.file_slot(file)?;
        let items = self.mappings.active();
        let i = items.partition_point(|s| s.is_some_and(|e| (e.file, e.start) < (file, end)));
        let mut run = i
            .checked_sub(1)
            .and_then(|j| items[j])
            .filter(|e| e.file == file && end <= e.occupied_end())
            .ok_or(Error::Overlap)?;
        if end <= run.visible_end {
            return Ok(());
        }
        run.visible_end = end;
        if let Some(right) = items.get(i).copied().flatten().filter(|r| {
            r.file == file && r.start == end && r.physical.start() == run.physical.end()
        }) {
            run.visible_end = right.visible_end;
            run.physical = Extent::new(
                self.geometry,
                run.physical.start(),
                run.physical.blocks() + right.physical.blocks(),
            )?;
            self.mappings.erase(i..i + 1);
        }
        self.mappings.slots[i - 1] = Some(run);
        let inode = self.record_mut(slot);
        inode.size_bytes = inode.size_bytes.max(end);
        Ok(())
    }

    /// Grow sparsely or reclaim whole blocks beyond the new byte length.
    /// For multiple releases, supply scratch for the free map and intermediate
    /// runs. A short table returns Space(TableFull) without changing live state.
    pub fn resize(
        &mut self,
        file: InodeId,
        size_bytes: u64,
        scratch: &mut [Option<Extent>],
    ) -> Result<(), Error> {
        let slot = self.file_slot(file)?;
        if size_bytes < self.record(slot).size_bytes {
            self.shrink(slot, size_bytes, scratch)?;
        } else {
            self.record_mut(slot).size_bytes = size_bytes;
        }
        Ok(())
    }

    pub(super) fn shrink(
        &mut self,
        slot: usize,
        size: u64,
        scratch: &mut [Option<Extent>],
    ) -> Result<(), Error> {
        let span = self.span(self.record(slot).id);
        let items = self.mappings.active();
        let mut first = span.start
            + items[span.clone()].partition_point(|s| s.is_some_and(|e| e.visible_end <= size));
        if first < span.end {
            // At most one mapping crosses the cut. Keep its partial last
            // block, and return every later mapping in its entirety.
            let mut cut = items[first].expect("active file extent");
            let keep = size.saturating_sub(cut.start).div_ceil(BLOCK);
            let (prefix, suffix) = cut.physical.split(keep);
            let releases = suffix.into_iter().chain(
                items[first + 1..span.end]
                    .iter()
                    .flatten()
                    .map(|e| e.physical),
            );
            let before = self.free.free_blocks();
            self.free.release_many(releases, scratch)?;
            let released = self.free.free_blocks() - before;
            self.record_mut(slot).allocated_blocks -= released;
            if let Some(physical) = prefix {
                cut.physical = physical;
                cut.visible_end = size;
                self.mappings.slots[first] = Some(cut);
                first += 1;
            }
            self.mappings.erase(first..span.end);
        }
        self.record_mut(slot).size_bytes = size;
        Ok(())
    }
}

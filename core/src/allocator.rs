// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! In-memory, single-writer free-space management in whole logical blocks.
//! No device I/O, persistent metadata or allocation ownership is implied.

mod index;

pub use index::{FreeSpaceIndex, SizeIndexPage};

use core::num::NonZeroU64;

use crate::Geometry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocError {
    ZeroLength,
    InvalidAlignment,
    Overflow,
    ReservedBlock,
    OutOfBounds,
    /// The supplied free runs overlap, touch or are out of order.
    InvalidFreeMap,
    /// No contiguous aligned run is large enough.
    NoSpace,
    /// A fitting operation needs another caller-provided free extent slot.
    TableFull,
    /// At least one block in an exact reservation is in use.
    NotFree,
    /// At least one block in a release is already free.
    AlreadyFree,
}

/// A nonempty half-open range of data blocks. Private fields prevent an
/// unchecked end from reaching the allocator. This describes a location,
/// not a proof of ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    start: u64,
    end: NonZeroU64,
}

impl Extent {
    /// Check the entire range against the volume before admitting it.
    pub fn new(geometry: Geometry, start: u64, blocks: u64) -> Result<Self, AllocError> {
        if blocks == 0 {
            return Err(AllocError::ZeroLength);
        }
        if start < geometry.data_range().start {
            return Err(AllocError::ReservedBlock);
        }
        let end = start.checked_add(blocks).ok_or(AllocError::Overflow)?;
        if end > geometry.blocks() {
            return Err(AllocError::OutOfBounds);
        }
        Self::between(start, end).ok_or(AllocError::ZeroLength)
    }

    // Empty pieces disappear when splitting a run. A nonzero end also lets
    // Option<Extent> use the space of the two block numbers.
    fn between(start: u64, end: u64) -> Option<Self> {
        if start >= end {
            return None;
        }
        Some(Self {
            start,
            end: NonZeroU64::new(end)?,
        })
    }

    pub fn start(self) -> u64 {
        self.start
    }

    /// Exclusive end in blocks.
    pub fn end(self) -> u64 {
        self.end.get()
    }

    pub fn blocks(self) -> u64 {
        self.end() - self.start
    }

    /// Split at a block count relative to the beginning, clipping to this run.
    pub(crate) fn split(self, keep: u64) -> (Option<Self>, Option<Self>) {
        let boundary = self.start + keep.min(self.blocks());
        (
            Self::between(self.start, boundary),
            Self::between(boundary, self.end()),
        )
    }

    // An extent created for a larger device can be passed to a smaller one.
    fn check_end(self, geometry: Geometry) -> Result<(), AllocError> {
        if self.end() > geometry.blocks() {
            return Err(AllocError::OutOfBounds);
        }
        Ok(())
    }
}

/// Sorted, disjoint, maximally coalesced free extents in caller-owned storage.
/// Every failed allocation, reservation or release preserves the map and count.
/// Keep a single authoritative map per volume. All mutations require exclusive access.
#[derive(Debug)]
pub struct FreeSpace<'a> {
    geometry: Geometry,
    slots: &'a mut [Option<Extent>],
    used: usize,
    free_blocks: u64,
}

impl<'a> FreeSpace<'a> {
    /// Start with all data blocks free. Only use for a known empty volume.
    /// A successful header probe cannot establish that a volume is empty.
    pub fn for_empty_volume(
        geometry: Geometry,
        slots: &'a mut [Option<Extent>],
    ) -> Result<Self, AllocError> {
        let data = geometry.data_range();
        let initial = Extent::between(data.start, data.end);
        Self::from_free_extents(geometry, slots, initial.as_slice())
    }

    /// Import a caller-supplied canonical free map. Omitted blocks are in use.
    /// Validate before touching storage. The caller must establish provenance.
    pub fn from_free_extents(
        geometry: Geometry,
        slots: &'a mut [Option<Extent>],
        runs: &[Extent],
    ) -> Result<Self, AllocError> {
        if runs.len() > slots.len() {
            return Err(AllocError::TableFull);
        }
        let mut last_end = 0;
        let mut free_blocks = 0;
        for &run in runs {
            run.check_end(geometry)?;
            if run.start <= last_end {
                return Err(AllocError::InvalidFreeMap);
            }
            last_end = run.end();
            // Disjoint in-bounds runs sum to at most the device capacity.
            free_blocks += run.blocks();
        }
        for (slot, &run) in slots.iter_mut().zip(runs) {
            *slot = Some(run);
        }
        Ok(Self {
            geometry,
            slots,
            used: runs.len(),
            free_blocks,
        })
    }

    /// Move the active runs to another caller-owned buffer and return the
    /// previous one. A failed move leaves both buffers unchanged. A caller
    /// can grow the table and retry a failed release without a heap.
    pub fn replace_storage(
        &mut self,
        slots: &'a mut [Option<Extent>],
    ) -> Result<&'a mut [Option<Extent>], AllocError> {
        if slots.len() < self.used {
            return Err(AllocError::TableFull);
        }
        slots[..self.used].copy_from_slice(self.active());
        Ok(core::mem::replace(&mut self.slots, slots))
    }

    pub(crate) fn copy_from(&mut self, source: &Self) {
        self.slots[..source.used].copy_from_slice(source.active());
        self.used = source.used;
        self.free_blocks = source.free_blocks;
    }

    pub(crate) fn capacity(&self) -> usize {
        self.slots.len()
    }

    // Independent storage for a private metadata draft.
    pub(crate) fn draft<'b>(
        &self,
        slots: &'b mut [Option<Extent>],
    ) -> Result<FreeSpace<'b>, AllocError> {
        if slots.len() < self.used {
            return Err(AllocError::TableFull);
        }
        slots[..self.used].copy_from_slice(self.active());
        Ok(FreeSpace {
            geometry: self.geometry,
            slots,
            used: self.used,
            free_blocks: self.free_blocks,
        })
    }

    // Slots outside the active prefix may contain stale entries supplied by
    // the caller. Never search them or use them as neighbors.
    fn active(&self) -> &[Option<Extent>] {
        &self.slots[..self.used]
    }

    pub fn free_blocks(&self) -> u64 {
        self.free_blocks
    }

    /// Iterate in increasing block order without exposing mutable storage.
    pub fn free_extents(&self) -> impl Iterator<Item = Extent> + '_ {
        self.active().iter().flatten().copied()
    }

    /// Allocate one contiguous run. Alignment is a power of two in blocks,
    /// relative to block zero. Choose the lowest start representable in the
    /// available slots, preserving all alignment padding as free space.
    pub fn allocate(&mut self, blocks: u64, alignment: u64) -> Result<Extent, AllocError> {
        let (i, run, taken) = self.find_run(blocks, alignment)?;
        self.carve(i, run, taken)?;
        Ok(taken)
    }

    // Allow file mappings to check metadata capacity and initialize data
    // before publishing the exact same allocation with reserve().
    pub(crate) fn candidate(&self, blocks: u64, alignment: u64) -> Result<Extent, AllocError> {
        self.find_run(blocks, alignment).map(|(_, _, taken)| taken)
    }

    fn find_run(&self, blocks: u64, alignment: u64) -> Result<(usize, Extent, Extent), AllocError> {
        if blocks == 0 {
            return Err(AllocError::ZeroLength);
        }
        if !alignment.is_power_of_two() {
            return Err(AllocError::InvalidAlignment);
        }
        if blocks > self.free_blocks {
            return Err(AllocError::NoSpace);
        }
        let mut failure = AllocError::NoSpace;
        for i in 0..self.used {
            let Some(run) = self.slots[i] else { continue };
            if run.blocks() < blocks {
                continue;
            }
            let last = run.end() - blocks;
            let Some(mut start) = run.start.checked_next_multiple_of(alignment) else {
                continue;
            };
            if start > last {
                continue;
            }
            // At capacity only an edge can be consumed. The high edge may
            // still be aligned, or a later run may fit without a split.
            if self.used == self.slots.len() && start != run.start {
                if !last.is_multiple_of(alignment) {
                    failure = AllocError::TableFull;
                    continue;
                }
                start = last;
            }
            let taken = Extent::new(self.geometry, start, blocks)?;
            return Ok((i, run, taken));
        }
        Err(failure)
    }

    /// Remove an exact range from free space. The entire range must be free.
    pub fn reserve(&mut self, extent: Extent) -> Result<(), AllocError> {
        extent.check_end(self.geometry)?;
        let i = self
            .active()
            .partition_point(|s| s.is_some_and(|r| r.end() <= extent.start));
        let Some(run) = self.active().get(i).copied().flatten() else {
            return Err(AllocError::NotFree);
        };
        if run.start > extent.start || run.end() < extent.end() {
            return Err(AllocError::NotFree);
        }
        self.carve(i, run, extent)
    }

    /// Return a range in use. The caller must own every block and rule out
    /// stale references. Subranges are permitted. Overlapping free runs fail.
    pub fn release(&mut self, extent: Extent) -> Result<(), AllocError> {
        extent.check_end(self.geometry)?;
        let i = self
            .active()
            .partition_point(|s| s.is_some_and(|r| r.start < extent.start));
        let left = i.checked_sub(1).and_then(|j| self.slots[j]);
        let right = self.active().get(i).copied().flatten();
        if left.is_some_and(|r| r.end() > extent.start)
            || right.is_some_and(|r| r.start < extent.end())
        {
            return Err(AllocError::AlreadyFree);
        }
        let before = left.filter(|r| r.end() == extent.start);
        let after = right.filter(|r| r.start == extent.end());
        match (before, after) {
            (Some(a), Some(b)) => {
                self.slots[i - 1] = Some(Extent {
                    start: a.start,
                    end: b.end,
                });
                self.remove(i);
            }
            (Some(a), None) => {
                self.slots[i - 1] = Some(Extent {
                    start: a.start,
                    ..extent
                })
            }
            (None, Some(b)) => {
                self.slots[i] = Some(Extent {
                    end: b.end,
                    ..extent
                })
            }
            (None, None) => self.insert(i, extent)?,
        }
        self.free_blocks += extent.blocks();
        Ok(())
    }

    // Truncate can return many disjoint runs. Validate the whole batch on
    // scratch first, so even a late TableFull leaves the live map untouched.
    pub(crate) fn release_many(
        &mut self,
        mut runs: impl Iterator<Item = Extent>,
        scratch: &mut [Option<Extent>],
    ) -> Result<(), AllocError> {
        let Some(first) = runs.next() else {
            return Ok(());
        };
        let Some(second) = runs.next() else {
            return self.release(first);
        };
        if scratch.len() < self.used {
            return Err(AllocError::TableFull);
        }
        scratch[..self.used].copy_from_slice(self.active());
        let mut trial = FreeSpace {
            geometry: self.geometry,
            slots: scratch,
            used: self.used,
            free_blocks: self.free_blocks,
        };
        trial.release(first)?;
        trial.release(second)?;
        for run in runs {
            trial.release(run)?;
        }
        if trial.used > self.slots.len() {
            return Err(AllocError::TableFull);
        }
        self.slots[..trial.used].copy_from_slice(trial.active());
        self.used = trial.used;
        self.free_blocks = trial.free_blocks;
        Ok(())
    }

    // Both callers establish containment first. Reserve the extra slot before
    // updating either the original entry or the accounting on a split.
    fn carve(&mut self, i: usize, run: Extent, taken: Extent) -> Result<(), AllocError> {
        let left = Extent::between(run.start, taken.start);
        let right = Extent::between(taken.end(), run.end());
        match (left, right) {
            (Some(a), Some(b)) => {
                self.insert(i + 1, b)?;
                self.slots[i] = Some(a);
            }
            (Some(r), None) | (None, Some(r)) => self.slots[i] = Some(r),
            (None, None) => self.remove(i),
        }
        self.free_blocks -= taken.blocks();
        Ok(())
    }

    fn insert(&mut self, i: usize, extent: Extent) -> Result<(), AllocError> {
        if self.used == self.slots.len() {
            return Err(AllocError::TableFull);
        }
        self.slots.copy_within(i..self.used, i + 1);
        self.slots[i] = Some(extent);
        self.used += 1;
        Ok(())
    }

    fn remove(&mut self, i: usize) {
        self.slots.copy_within(i + 1..self.used, i);
        self.used -= 1;
        self.slots[self.used] = None;
    }
}

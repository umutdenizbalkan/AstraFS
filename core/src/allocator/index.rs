// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Borrowed lookup indexes for the authoritative free-space map.

use super::{Extent, FreeSpace};
use crate::{BPlusTree, TreeError, TreePage};

const SIZE_FANOUT: usize = 168;

/// Composite keys order equal-length runs by starting block.
pub type SizeIndexPage = TreePage<(u64, u64), SIZE_FANOUT>;

const _: () = assert!(core::mem::size_of::<SizeIndexPage>() <= crate::BLOCK_SIZE);

/// Read-only view. Its lifetime holds a shared borrow of the source map so
/// that a caller cannot mutate the allocator while continuing to query it.
pub struct FreeSpaceIndex<'a> {
    address: BPlusTree<'a>,
    size: BPlusTree<'a, (u64, u64), SIZE_FANOUT>,
}

impl FreeSpace<'_> {
    /// Build both indexes from the same canonical free runs. On exhaustion
    /// the map is unchanged, no view is returned and the scratch pages can
    /// be reused for a new build. Each index needs at least one page.
    pub fn index<'a>(
        &'a self,
        address_pages: &'a mut [TreePage],
        size_pages: &'a mut [SizeIndexPage],
    ) -> Result<FreeSpaceIndex<'a>, TreeError> {
        let mut address = BPlusTree::new(address_pages)?;
        let mut size = BPlusTree::new(size_pages)?;
        for run in self.free_extents() {
            address.insert(run.start(), run.end())?;
            size.insert((run.blocks(), run.start()), run.end())?;
        }
        Ok(FreeSpaceIndex { address, size })
    }
}

impl FreeSpaceIndex<'_> {
    /// Whole free run containing this block, or None in any gap.
    pub fn containing(&self, block: u64) -> Option<Extent> {
        let (start, end) = self.address.floor(block)?;
        if block >= end {
            return None;
        }
        Extent::between(start, end)
    }

    /// Smallest run of at least the requested length, ties by lowest address.
    /// This lookup does not apply alignment or reserve any blocks.
    pub fn smallest_at_least(&self, blocks: u64) -> Option<Extent> {
        let ((_, start), end) = self.size.lower_bound((blocks, 0))?;
        Extent::between(start, end)
    }
}

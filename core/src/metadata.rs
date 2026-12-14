// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Single-writer metadata for a fresh or recovered volume. The caller supplies
//! all storage. No in-memory object here is an on-disk representation.

mod catalog;
mod check;
mod directory;
mod extent;
pub(crate) mod pages;
mod recovery;

pub use directory::{DirEntry, MAX_NAME_LEN};
pub use extent::{Allocation, FileExtent, Mapping};
pub use recovery::{
    CatalogError, RecoveryError, RecoveryLimits, RecoveryResource, RecoveryStorage,
};

use crate::{
    AllocError, BPlusTree, Extent, FreeSpace, Geometry, TreeError, TreePage, btree::DEFAULT_FANOUT,
};
use core::num::NonZeroU64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataError {
    InodeNotFound,
    InodesFull,
    IdExhausted,
    NotDirectory,
    NotFile,
    InvalidName,
    NameTooLong,
    EntryNotFound,
    AlreadyExists,
    EntriesFull,
    DirectoryNotEmpty,
    DirectoryCycle,
    LinkOverflow,
    Overlap,
    MappingsFull,
    OffsetOverflow,
    Space(AllocError),
    Index(TreeError),
}

impl From<AllocError> for MetadataError {
    fn from(error: AllocError) -> Self {
        Self::Space(error)
    }
}

impl From<TreeError> for MetadataError {
    fn from(error: TreeError) -> Self {
        Self::Index(error)
    }
}

/// An identity local to a single live metadata instance. Never recycled within it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InodeId(NonZeroU64);

impl InodeId {
    pub const ROOT: Self = Self(NonZeroU64::MIN);

    pub fn new(raw: u64) -> Option<Self> {
        NonZeroU64::new(raw).map(Self)
    }

    pub fn get(self) -> u64 {
        self.0.get()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InodeKind {
    File,
    /// Only the root has no parent.
    Directory {
        parent: Option<InodeId>,
    },
}

/// Read-only while borrowed from Metadata. Directories have one link
/// (including the implicit root reference), zero size and zero data blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inode {
    pub id: InodeId,
    pub kind: InodeKind,
    pub links: u64,
    pub size_bytes: u64,
    pub allocated_blocks: u64,
}

/// One caller-owned record slot. A free list permits constant-time reuse.
#[derive(Default, Clone, Copy)]
pub struct InodeSlot {
    record: Option<Inode>,
    next: usize,
}

/// A compact sorted prefix. Contents beyond len never participate in lookup.
struct Table<'a, T> {
    slots: &'a mut [Option<T>],
    len: usize,
}

impl<'a, T: Copy> Table<'a, T> {
    fn empty(slots: &'a mut [Option<T>]) -> Self {
        Self { slots, len: 0 }
    }

    fn active(&self) -> &[Option<T>] {
        &self.slots[..self.len]
    }

    fn full(&self) -> bool {
        self.len == self.slots.len()
    }

    fn insert(&mut self, i: usize, item: T) {
        debug_assert!(i <= self.len && !self.full());
        self.slots.copy_within(i..self.len, i + 1);
        self.slots[i] = Some(item);
        self.len += 1;
    }

    fn erase(&mut self, range: core::ops::Range<usize>) {
        debug_assert!(range.start <= range.end && range.end <= self.len);
        self.slots.copy_within(range.end..self.len, range.start);
        let new_len = self.len - range.len();
        self.slots[new_len..self.len].fill(None);
        self.len = new_len;
    }
}

/// Rooted namespace and file mappings with one private, authoritative free map.
pub struct Metadata<'a, const N: usize = DEFAULT_FANOUT> {
    index: BPlusTree<'a, u64, N>,
    inodes: &'a mut [InodeSlot],
    vacant: usize,
    next_id: Option<InodeId>,
    entries: Table<'a, DirEntry>,
    mappings: Table<'a, FileExtent>,
    geometry: Geometry,
    group: Option<crate::journal::JournalLayout>,
    free: FreeSpace<'a>,
}

impl<'a, const N: usize> Metadata<'a, N> {
    /// Discards old scratch contents. Use only when all data blocks are known
    /// to be free. A successful header probe alone cannot establish freshness.
    pub fn for_empty_volume(
        geometry: Geometry,
        pages: &'a mut [TreePage<u64, N>],
        inodes: &'a mut [InodeSlot],
        entries: &'a mut [Option<DirEntry>],
        mappings: &'a mut [Option<FileExtent>],
        free: &'a mut [Option<Extent>],
    ) -> Result<Self, MetadataError> {
        if inodes.is_empty() {
            return Err(MetadataError::InodesFull);
        }
        let index = BPlusTree::new(pages)?;
        let free = FreeSpace::for_empty_volume(geometry, free)?;
        for (i, slot) in inodes.iter_mut().enumerate() {
            *slot = InodeSlot {
                record: None,
                next: i + 1,
            };
        }
        let mut state = Self {
            index,
            inodes,
            vacant: 0,
            next_id: Some(InodeId::ROOT),
            entries: Table::empty(entries),
            mappings: Table::empty(mappings),
            geometry,
            group: None,
            free,
        };
        state.insert_inode(InodeKind::Directory { parent: None })?;
        Ok(state)
    }

    /// Borrow the allocator for accounting and read-only queries.
    pub fn free_space(&self) -> &FreeSpace<'a> {
        &self.free
    }

    /// Grow the free map after TableFull, preserving all allocations.
    pub fn replace_free_storage(
        &mut self,
        slots: &'a mut [Option<Extent>],
    ) -> Result<&'a mut [Option<Extent>], AllocError> {
        self.free.replace_storage(slots)
    }

    pub fn inode_count(&self) -> usize {
        self.index.len()
    }

    /// Largest logical length, including sparse tails. Walk only live records.
    pub fn max_file_size(&self) -> u64 {
        self.index
            .range(..)
            .map(|(_, slot)| self.record(slot as usize).size_bytes)
            .max()
            .unwrap_or(0)
    }

    fn slot(&self, id: InodeId) -> Result<usize, MetadataError> {
        // Index values are exclusively populated from local slot numbers.
        self.index
            .get(id.get())
            .map(|i| i as usize)
            .ok_or(MetadataError::InodeNotFound)
    }

    pub fn inode(&self, id: InodeId) -> Result<&Inode, MetadataError> {
        Ok(self.record(self.slot(id)?))
    }

    fn record(&self, slot: usize) -> &Inode {
        self.inodes[slot].record.as_ref().expect("indexed inode")
    }

    fn record_mut(&mut self, slot: usize) -> &mut Inode {
        self.inodes[slot].record.as_mut().expect("indexed inode")
    }

    // Reserve index capacity before consuming either an ID or a record.
    fn insert_inode(&mut self, kind: InodeKind) -> Result<InodeId, MetadataError> {
        let id = self.next_id.ok_or(MetadataError::IdExhausted)?;
        let slot = self
            .inodes
            .get_mut(self.vacant)
            .ok_or(MetadataError::InodesFull)?;
        self.index.insert(id.get(), self.vacant as u64)?;
        self.vacant = slot.next;
        slot.record = Some(Inode {
            id,
            kind,
            links: 1,
            size_bytes: 0,
            allocated_blocks: 0,
        });
        self.next_id = id.get().checked_add(1).and_then(InodeId::new);
        Ok(id)
    }

    fn retire(&mut self, id: InodeId, slot: usize) {
        self.index.remove(id.get());
        self.inodes[slot] = InodeSlot {
            record: None,
            next: self.vacant,
        };
        self.vacant = slot;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_id_is_usable_exactly_once() {
        let mut pages = [TreePage::<u64, 4>::default()];
        let mut slots = [InodeSlot::default(); 2];
        let mut entries = [None; 1];
        let mut fs = Metadata::for_empty_volume(
            Geometry::new(2).unwrap(),
            &mut pages,
            &mut slots,
            &mut entries,
            &mut [],
            &mut [],
        )
        .unwrap();
        fs.next_id = InodeId::new(u64::MAX);
        let id = fs.create_file(InodeId::ROOT, b"last").unwrap();
        assert_eq!(id.get(), u64::MAX);
        fs.unlink(InodeId::ROOT, b"last", &mut []).unwrap();
        assert_eq!(
            fs.create_file(InodeId::ROOT, b"wrap"),
            Err(MetadataError::IdExhausted)
        );
        assert_eq!(fs.inode_count(), 1);
        assert_eq!(fs.entries(InodeId::ROOT).unwrap().count(), 0);
    }
}

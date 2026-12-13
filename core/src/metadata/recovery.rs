// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Decode the compact catalog into private, caller-owned storage. Never
//! construct a free map from device size or trust serialized memory indexes.

mod limits;

use RecoveryResource as Resource;
use limits::{ENTRY_PREFIX, FREE_BYTES, INODE_BYTES, MAPPING_BYTES, MAX_SLOTS, RECORD_BYTES};
pub use limits::{RecoveryLimits, RecoveryResource};

use super::{
    DirEntry, FileExtent, Inode, InodeId, InodeKind, InodeSlot, Metadata, MetadataError, Table,
    catalog::{CRC, MAGIC},
};
use crate::{
    AllocError, BPlusTree, Block, Extent, FreeSpace, TreePage,
    btree::DEFAULT_FANOUT,
    checksum::crc32c,
    journal::{JournalError, JournalLayout},
};

/// The catalog fits in one block. All variable-size storage is supplied here.
/// Contents are disposable on failure. No partially verified Metadata escapes.
pub struct RecoveryStorage<'a, const N: usize = DEFAULT_FANOUT> {
    pub pages: &'a mut [TreePage<u64, N>],
    pub inodes: &'a mut [InodeSlot],
    pub entries: &'a mut [Option<DirEntry>],
    pub mappings: &'a mut [Option<FileExtent>],
    pub free: &'a mut [Option<Extent>],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogError {
    Missing,
    BadChecksum,
    UnsupportedFormat,
    WrongVolume,
    WrongSequence,
    WrongGeometry,
    Length,
    NonzeroPadding,
    Inode,
    NextId,
    Name,
    NameOrder,
    Reference,
    Parent,
    Links,
    DirectoryCycle,
    Mapping,
    BlockCount,
    PhysicalOverlap,
    FreeMap,
    Partition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryError<E> {
    Journal(JournalError<E>),
    Catalog(CatalogError),
    /// Caller buffers are insufficient or have an invalid tree fanout.
    Storage(MetadataError),
    /// The caller declined this validated snapshot before replay.
    RejectedSnapshot,
    /// First observation over a caller's admission budget. The rest of
    /// the snapshot may be unvalidated. This is not a corruption verdict.
    LimitExceeded {
        resource: RecoveryResource,
        limit: usize,
        observed: usize,
    },
}

impl<E> From<JournalError<E>> for RecoveryError<E> {
    fn from(error: JournalError<E>) -> Self {
        Self::Journal(error)
    }
}

impl<E> From<CatalogError> for RecoveryError<E> {
    fn from(error: CatalogError) -> Self {
        Self::Catalog(error)
    }
}

use CatalogError as Bad;

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Bad> {
        let (field, rest) = self.0.split_at_checked(n).ok_or(Bad::Length)?;
        self.0 = rest;
        Ok(field)
    }

    fn number(&mut self) -> Result<u64, Bad> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().map_err(|_| Bad::Length)?,
        ))
    }

    fn count(&mut self) -> Result<usize, Bad> {
        usize::try_from(self.number()?).map_err(|_| Bad::Length)
    }

    fn id(&mut self) -> Result<InodeId, Bad> {
        InodeId::new(self.number()?).ok_or(Bad::Reference)
    }

    fn inode(&mut self) -> Result<Inode, Bad> {
        let id = InodeId::new(self.number()?).ok_or(Bad::Inode)?;
        let kind = self.number()?;
        let parent = InodeId::new(self.number()?);
        let links = self.number()?;
        let size_bytes = self.number()?;
        let allocated_blocks = self.number()?;
        let root = id == InodeId::ROOT;
        let kind = match kind {
            1 if !root && parent.is_none() => InodeKind::File,
            2 if root == parent.is_none() && size_bytes == 0 && allocated_blocks == 0 => {
                InodeKind::Directory { parent }
            }
            _ => return Err(Bad::Inode),
        };
        Ok(Inode {
            id,
            kind,
            links,
            size_bytes,
            allocated_blocks,
        })
    }

    fn run(&mut self, group: JournalLayout, error: Bad) -> Result<Extent, Bad> {
        let start = self.number()?;
        let blocks = self.number()?;
        if start < group.data_range().start {
            return Err(error);
        }
        Extent::new(group.header().geometry, start, blocks).map_err(|_| error)
    }
}

impl<'a, const N: usize> RecoveryStorage<'a, N> {
    pub(crate) fn decode<E>(
        self,
        group: JournalLayout,
        sequence: u64,
        bytes: &Block,
        limits: RecoveryLimits,
    ) -> Result<Metadata<'a, N>, RecoveryError<E>> {
        use RecoveryError::Storage;
        if bytes.iter().all(|&b| b == 0) {
            return Err(Bad::Missing.into());
        }
        if crc32c(&bytes[..CRC]).to_le_bytes() != bytes[CRC..] {
            return Err(Bad::BadChecksum.into());
        }
        let mut input = Reader(&bytes[..CRC]);
        if input.take(8)? != MAGIC {
            return Err(Bad::UnsupportedFormat.into());
        }
        if input.number()? != sequence || sequence == 0 {
            return Err(Bad::WrongSequence.into());
        }
        if input.take(16)? != group.header().volume_id {
            return Err(Bad::WrongVolume.into());
        }
        let next_id = InodeId::new(input.number()?);
        let free_blocks = input.number()?;
        let inodes = input.count()?;
        let entries = input.count()?;
        let mappings = input.count()?;
        let runs = input.count()?;
        let geometry = group.header().geometry;
        if input.number()? != group.data_range().start || input.number()? != geometry.blocks() {
            return Err(Bad::WrongGeometry.into());
        }

        // Reject impossible counts before sizing buffers or entering loops.
        // A name needs two IDs, one length byte and at least one name byte.
        if input.0.len() != RECORD_BYTES {
            return Err(Bad::Length.into());
        }
        let mut remaining = RECORD_BYTES;
        for (count, width) in [
            (inodes, INODE_BYTES),
            (entries, ENTRY_PREFIX + 1),
            (mappings, MAPPING_BYTES),
            (runs, FREE_BYTES),
        ] {
            if count > remaining / width {
                return Err(Bad::Length.into());
            }
            remaining -= count * width;
        }
        if inodes == 0 {
            return Err(Bad::Inode.into());
        }
        Resource::Inodes.check(limits.inodes, inodes)?;
        Resource::Entries.check(limits.entries, entries)?;
        Resource::Mappings.check(limits.mappings, mappings)?;
        Resource::FreeRuns.check(limits.free_runs, runs)?;
        if inodes > self.inodes.len() {
            return Err(Storage(MetadataError::InodesFull));
        }
        if entries > self.entries.len() {
            return Err(Storage(MetadataError::EntriesFull));
        }
        if mappings > self.mappings.len() {
            return Err(Storage(MetadataError::MappingsFull));
        }
        if runs > self.free.len() {
            return Err(Storage(MetadataError::Space(AllocError::TableFull)));
        }

        // Walk only the name framing before constructing even a private
        // index. Reserve the minimum bytes of all remaining records above.
        let mut framing = Reader(input.0);
        framing.take(inodes * INODE_BYTES)?;
        let mut names = 0;
        for _ in 0..entries {
            let len = usize::from(framing.take(ENTRY_PREFIX)?[ENTRY_PREFIX - 1]);
            let extra = len.checked_sub(1).ok_or(Bad::Name)?;
            remaining = remaining.checked_sub(extra).ok_or(Bad::Length)?;
            names += len;
            Resource::NameBytes.check(limits.name_bytes, names)?;
            framing.take(len)?;
        }

        let index_error = |e| Storage(MetadataError::Index(e));
        let mut index = BPlusTree::new(self.pages).map_err(index_error)?;
        let mut previous = 0;
        for (i, slot) in self.inodes.iter_mut().enumerate() {
            let record = if i < inodes {
                let inode = input.inode()?;
                if (i == 0 && inode.id != InodeId::ROOT) || inode.id.get() <= previous {
                    return Err(Bad::Inode.into());
                }
                if next_id.is_some_and(|next| next <= inode.id) {
                    return Err(Bad::NextId.into());
                }
                previous = inode.id.get();
                index.insert(previous, i as u64).map_err(index_error)?;
                Some(inode)
            } else {
                None
            };
            *slot = InodeSlot {
                record,
                next: i + 1,
            };
        }
        // Begin with no available blocks. Admit only the encoded runs.
        let free = FreeSpace::from_free_extents(geometry, self.free, &[])
            .map_err(|e| Storage(MetadataError::Space(e)))?;
        let mut state = Metadata {
            index,
            inodes: self.inodes,
            vacant: inodes,
            next_id,
            entries: Table::empty(self.entries),
            mappings: Table::empty(self.mappings),
            geometry,
            group: Some(group),
            free,
        };
        state.restore_names(&mut input, entries)?;
        state.check_directory_depths(limits.directory_depth)?;
        state.restore_space(&mut input, group, mappings, runs, free_blocks)?;
        if input.0.iter().any(|&b| b != 0) {
            return Err(Bad::NonzeroPadding.into());
        }
        Ok(state)
    }
}

fn overlaps(a: Extent, b: Extent) -> bool {
    a.start() < b.end() && b.start() < a.end()
}

impl<const N: usize> Metadata<'_, N> {
    fn restore_names(&mut self, input: &mut Reader<'_>, count: usize) -> Result<(), Bad> {
        // The index contains only local slots from the preflighted prefix.
        // Even a file with every name in the block fits in a byte.
        const { assert!(RecoveryLimits::V0.entries < u8::MAX as usize) };
        let mut incoming = [0u8; MAX_SLOTS];
        incoming[0] = 1; // root
        for i in 0..count {
            let parent = input.id()?;
            let target = input.id()?;
            let len = usize::from(input.take(1)?[0]);
            let name = input.take(len)?;
            DirEntry::validate_name(name).map_err(|_| Bad::Name)?;
            if let Some(previous) = self.entries.active().last().and_then(Option::as_ref)
                && (previous.parent(), previous.name()) >= (parent, name)
            {
                return Err(Bad::NameOrder);
            }
            if !matches!(
                self.inode(parent),
                Ok(Inode {
                    kind: InodeKind::Directory { .. },
                    ..
                })
            ) {
                return Err(Bad::Parent);
            }
            let slot = self.slot(target).map_err(|_| Bad::Reference)?;
            incoming[slot] += 1;
            if let InodeKind::Directory { parent: expected } = self.record(slot).kind
                && expected != Some(parent)
            {
                return Err(Bad::Parent);
            }
            self.entries.insert(i, DirEntry::new(parent, name, target));
        }

        for (_, slot) in self.index.range(..) {
            let inode = self.record(slot as usize);
            let links = u64::from(incoming[slot as usize]);
            if links == 0
                || links != inode.links
                || (matches!(inode.kind, InodeKind::Directory { .. }) && links != 1)
            {
                return Err(Bad::Links);
            }
        }
        Ok(())
    }

    // Resolve each directory once, including when parents have larger IDs.
    // A walk either hits a cached depth or revisits a node on its own path.
    fn check_directory_depths<E>(&self, limit: usize) -> Result<(), RecoveryError<E>> {
        const UNKNOWN: u8 = u8::MAX;
        const VISITING: u8 = UNKNOWN - 1;
        const { assert!(MAX_SLOTS < VISITING as usize) };
        let mut depths = [UNKNOWN; MAX_SLOTS];
        depths[0] = 0;
        let mut path = [0u8; MAX_SLOTS];
        for (_, slot) in self.index.range(..) {
            let mut current = slot as usize;
            if self.record(current).kind == InodeKind::File {
                continue;
            }
            let mut len = 0;
            while depths[current] == UNKNOWN {
                let InodeKind::Directory {
                    parent: Some(parent),
                } = self.record(current).kind
                else {
                    return Err(Bad::Parent.into());
                };
                // Only distinct non-root slots can enter the path.
                depths[current] = VISITING;
                path[len] = current as u8;
                len += 1;
                Resource::DirectoryDepth.check(limit, len)?;
                current = self.slot(parent).map_err(|_| Bad::Parent)?;
            }
            if depths[current] == VISITING {
                return Err(Bad::DirectoryCycle.into());
            }
            let total = len + usize::from(depths[current]);
            Resource::DirectoryDepth.check(limit, total)?;
            for (i, &visited) in path[..len].iter().enumerate() {
                depths[visited as usize] = (total - i) as u8;
            }
        }
        Ok(())
    }

    fn restore_space(
        &mut self,
        input: &mut Reader<'_>,
        group: JournalLayout,
        count: usize,
        runs: usize,
        free_blocks: u64,
    ) -> Result<(), Bad> {
        let mut allocated = 0;
        for i in 0..count {
            let file = input.id()?;
            let start = input.number()?;
            let end = input.number()?;
            let physical = input.run(group, Bad::Mapping)?;
            let inode = self.inode(file).map_err(|_| Bad::Reference)?;
            if inode.kind != InodeKind::File || end > inode.size_bytes {
                return Err(Bad::Mapping);
            }
            let run = FileExtent::from_catalog(file, start, end, physical).ok_or(Bad::Mapping)?;
            if let Some(prev) = self.mappings.active().last().copied().flatten()
                && (file < prev.file()
                    || (file == prev.file()
                        && (start < prev.occupied_end()
                            || (start == prev.bytes().end
                                && prev.physical().end() == physical.start()))))
            {
                return Err(Bad::Mapping);
            }
            // The one-block catalog bounds this scan by record count,
            // independently of the number of device blocks.
            if self
                .mappings
                .active()
                .iter()
                .flatten()
                .any(|e| overlaps(e.physical(), physical))
            {
                return Err(Bad::PhysicalOverlap);
            }
            allocated += physical.blocks();
            self.mappings.insert(i, run);
        }
        // Both tables have already passed the ascending inode order check.
        let mut mappings = self.mappings.active().iter().flatten().peekable();
        for (_, slot) in self.index.range(..) {
            let inode = self.record(slot as usize);
            let mut blocks = 0;
            while let Some(run) = mappings.next_if(|e| e.file() == inode.id) {
                blocks += run.physical().blocks();
            }
            if inode.allocated_blocks != blocks {
                return Err(Bad::BlockCount);
            }
        }

        let mut last_end = None;
        for _ in 0..runs {
            let run = input.run(group, Bad::FreeMap)?;
            if last_end.is_some_and(|end| run.start() <= end) {
                return Err(Bad::FreeMap);
            }
            if self
                .mappings
                .active()
                .iter()
                .flatten()
                .any(|e| overlaps(e.physical(), run))
            {
                return Err(Bad::PhysicalOverlap);
            }
            self.free.release(run).map_err(|_| Bad::FreeMap)?;
            last_end = Some(run.end());
        }
        if self.free.free_blocks() != free_blocks {
            return Err(Bad::FreeMap);
        }
        // Disjoint in-bounds runs cannot overflow. Their total proves
        // complete coverage, including a full volume with zero free runs.
        let data = group.data_range();
        if allocated + free_blocks != data.end - data.start {
            return Err(Bad::Partition);
        }
        Ok(())
    }
}

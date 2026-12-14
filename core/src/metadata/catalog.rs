// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A small, canonical checkpoint for exercising real metadata and data in
//! the same transaction. Never write the in-memory Rust representation.

use super::{
    DirEntry, FileExtent, InodeId, InodeKind, InodeSlot, Metadata, MetadataError, Table, pages,
};
use crate::{
    AllocError, BLOCK_SIZE, BPlusTree, Block, Extent, FreeSpace, TreePage,
    checksum::crc32c,
    journal::{CatalogFormat, JournalError, JournalLayout},
};

pub(super) const MAGIC: &[u8; 8] = b"AFSCAT01";
pub(super) const PREFIX: usize = 96;
pub(super) const CRC: usize = BLOCK_SIZE - 4;

// Counts and free space must describe exactly the same set of named files.
pub(crate) struct CatalogView<'a> {
    inodes: usize,
    mappings: usize,
    reclaimed: Option<FreeSpace<'a>>,
}

impl<'a, const N: usize> Metadata<'a, N> {
    /// Initialize a known empty journaled group. The v0-only constructor
    /// would expose log and metadata blocks to the file allocator.
    pub fn for_empty_group(
        group: JournalLayout,
        pages: &'a mut [TreePage<u64, N>],
        inodes: &'a mut [InodeSlot],
        entries: &'a mut [Option<DirEntry>],
        mappings: &'a mut [Option<FileExtent>],
        free: &'a mut [Option<Extent>],
    ) -> Result<Self, MetadataError> {
        let geometry = group.header().geometry;
        let mut state = Self::for_empty_volume(geometry, pages, inodes, entries, mappings, free)?;
        let start = geometry.data_range().start;
        state.free.reserve(Extent::new(
            geometry,
            start,
            group.data_range().start - start,
        )?)?;
        // Exclude every later group from this allocator as well.
        let end = group.data_range().end;
        if end < geometry.blocks() {
            state
                .free
                .reserve(Extent::new(geometry, end, geometry.blocks() - end)?)?;
        }
        state.group = Some(group);
        Ok(state)
    }

    /// Make an independent working copy. The live namespace remains usable
    /// if staging or commit fails. Rebuild the index from logical keys.
    pub fn draft<'b>(
        &self,
        pages: &'b mut [TreePage<u64, N>],
        inodes: &'b mut [InodeSlot],
        entries: &'b mut [Option<DirEntry>],
        mappings: &'b mut [Option<FileExtent>],
        free: &'b mut [Option<Extent>],
    ) -> Result<Metadata<'b, N>, MetadataError> {
        if inodes.len() < self.inodes.len() {
            return Err(MetadataError::InodesFull);
        }
        if entries.len() < self.entries.len {
            return Err(MetadataError::EntriesFull);
        }
        if mappings.len() < self.mappings.len {
            return Err(MetadataError::MappingsFull);
        }
        let mut index = BPlusTree::new(pages)?;
        for (key, slot) in self.index.range(..) {
            index.insert(key, slot)?;
        }
        let free = self.free.draft(free)?;
        inodes[..self.inodes.len()].copy_from_slice(self.inodes);
        // Existing free lists end at the old capacity. Append extra slots there.
        for (i, slot) in inodes.iter_mut().enumerate().skip(self.inodes.len()) {
            *slot = InodeSlot {
                record: None,
                next: i + 1,
            };
        }
        entries[..self.entries.len].copy_from_slice(self.entries.active());
        mappings[..self.mappings.len].copy_from_slice(self.mappings.active());
        Ok(Metadata {
            index,
            free,
            inodes,
            vacant: self.vacant,
            next_id: self.next_id,
            entries: Table {
                slots: entries,
                len: self.entries.len,
            },
            mappings: Table {
                slots: mappings,
                len: self.mappings.len,
            },
            geometry: self.geometry,
            group: self.group,
        })
    }

    // The filesystem checks equal buffer lengths at construction. A
    // failed edit can leave the inactive bank in any intermediate state.
    pub(crate) fn copy_from(&mut self, source: &Self) {
        self.index.copy_from(&source.index);
        self.inodes.copy_from_slice(source.inodes);
        self.vacant = source.vacant;
        self.next_id = source.next_id;
        self.entries.slots[..source.entries.len].copy_from_slice(source.entries.active());
        self.entries.len = source.entries.len;
        self.mappings.slots[..source.mappings.len].copy_from_slice(source.mappings.active());
        self.mappings.len = source.mappings.len;
        self.free.copy_from(&source.free);
    }

    fn linked_inodes(&self) -> impl Iterator<Item = &super::Inode> {
        self.index
            .range(..)
            .map(|(_, slot)| self.record(slot as usize))
            .filter(|inode| inode.links != 0)
    }

    fn full_view(&self) -> CatalogView<'static> {
        CatalogView {
            inodes: self.index.len(),
            mappings: self.mappings.len,
            reclaimed: None,
        }
    }

    // Open handles do not survive a restart. In memory the allocator must
    // protect their blocks. The catalog describes the same tree after all
    // handles have closed, so it must return those blocks to free space.
    pub(crate) fn restart_view<'b>(
        &self,
        scratch: &'b mut [Option<Extent>],
    ) -> Result<CatalogView<'b>, MetadataError> {
        let mut view = self.full_view();
        let mut pinned = false;
        for (_, slot) in self.index.range(..) {
            let inode = self.record(slot as usize);
            if inode.links == 0 {
                view.inodes -= 1;
                pinned |= inode.allocated_blocks != 0;
            }
        }
        self.index.check_sorted_rebuild(view.inodes)?;
        if pinned {
            let mut space = self.free.draft(scratch)?;
            for run in self.mappings.active().iter().flatten() {
                if self.inode(run.file())?.links == 0 {
                    space.release(run.physical())?;
                    view.mappings -= 1;
                }
            }
            if space.free_extents().count() > self.free.capacity() {
                return Err(AllocError::TableFull.into());
            }
            view.reclaimed = Some(space);
        }
        Ok(view)
    }

    pub(crate) fn encode_catalog<E>(
        &self,
        group: JournalLayout,
        sequence: u64,
        out: &mut Block,
    ) -> Result<(), JournalError<E>> {
        self.encode_snapshot(
            group,
            sequence,
            self.full_view(),
            core::slice::from_mut(out),
            &[],
        )
        .map(|_| ())
    }

    pub(crate) fn encode_snapshot<E>(
        &self,
        group: JournalLayout,
        sequence: u64,
        view: CatalogView<'_>,
        images: &mut [Block],
        previous: &[Block],
    ) -> Result<usize, JournalError<E>> {
        if self.group != Some(group) {
            return Err(JournalError::WrongGroup);
        }
        let paged = group.catalog_format() != CatalogFormat::Compact;
        let required = group.catalog_format().slots();
        let images = images
            .get_mut(..required)
            .ok_or(JournalError::ScratchTooSmall { required })?;
        let (out, pages) = images.split_first_mut().ok_or(JournalError::CatalogFull)?;
        out.fill(0);
        let free = view.reclaimed.as_ref().unwrap_or(&self.free);
        let mappings = self.mappings.active().iter().flatten().filter(|run| {
            view.reclaimed.is_none() || self.inode(run.file()).is_ok_and(|inode| inode.links != 0)
        });
        if !paged {
            out[..8].copy_from_slice(MAGIC);
        }
        out[8..16].copy_from_slice(&sequence.to_le_bytes());
        out[16..32].copy_from_slice(&group.header().volume_id);
        let fields = [
            self.next_id.map_or(0, InodeId::get),
            free.free_blocks(),
            view.inodes as u64,
            self.entries.len as u64,
            view.mappings as u64,
            free.free_extents().count() as u64,
            group.data_range().start,
            group.data_range().end,
        ];
        for (slot, field) in out[32..PREFIX]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(fields)
        {
            *slot = field.to_le_bytes();
        }
        // Records may straddle page boundaries. Clear a reused page before
        // its first byte so its unused suffix never retains older content.
        let mut pos = 0;
        let mut append = |mut bytes: &[u8]| {
            while !bytes.is_empty() {
                let tail = if paged {
                    let page = pages
                        .get_mut(pos / pages::BODY)
                        .ok_or(JournalError::CatalogFull)?;
                    let offset = pos % pages::BODY;
                    if offset == 0 {
                        page.fill(0);
                    }
                    &mut pages::body_mut(page)[offset..]
                } else {
                    &mut out[PREFIX + pos..CRC]
                };
                if tail.is_empty() {
                    return Err(JournalError::CatalogFull);
                }
                let n = tail.len().min(bytes.len());
                tail[..n].copy_from_slice(&bytes[..n]);
                bytes = &bytes[n..];
                pos += n;
            }
            Ok(())
        };
        for inode in self.linked_inodes() {
            let (kind, parent) = match inode.kind {
                InodeKind::File => (1u64, 0),
                InodeKind::Directory { parent } => (2, parent.map_or(0, InodeId::get)),
            };
            for field in [
                inode.id.get(),
                kind,
                parent,
                inode.links,
                inode.size_bytes,
                inode.allocated_blocks,
            ] {
                append(&field.to_le_bytes())?;
            }
        }
        for entry in self.entries.active().iter().flatten() {
            append(&entry.parent().get().to_le_bytes())?;
            append(&entry.target().get().to_le_bytes())?;
            append(&[entry.name().len() as u8])?;
            append(entry.name())?;
        }
        for run in mappings {
            for field in [
                run.file().get(),
                run.bytes().start,
                run.bytes().end,
                run.physical().start(),
                run.physical().blocks(),
            ] {
                append(&field.to_le_bytes())?;
            }
        }
        for run in free.free_extents() {
            append(&run.start().to_le_bytes())?;
            append(&run.blocks().to_le_bytes())?;
        }
        let count = if paged {
            pages::finish(group, out, pages, pos, previous)
        } else {
            0
        };
        let crc = crc32c(&out[..CRC]);
        out[CRC..].copy_from_slice(&crc.to_le_bytes());
        Ok(1 + count)
    }
}

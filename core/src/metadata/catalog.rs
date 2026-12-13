// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A small, canonical checkpoint for exercising real metadata and data in
//! the same transaction. Never write the in-memory Rust representation.

use super::{DirEntry, FileExtent, InodeId, InodeKind, InodeSlot, Metadata, MetadataError, Table};
use crate::{
    BLOCK_SIZE, BPlusTree, Block, Extent, TreePage,
    checksum::crc32c,
    journal::{JournalError, JournalLayout},
};

pub(super) const MAGIC: &[u8; 8] = b"AFSCAT01";
pub(super) const CRC: usize = BLOCK_SIZE - 4;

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

    pub(crate) fn encode_catalog<E>(
        &self,
        group: JournalLayout,
        sequence: u64,
        out: &mut Block,
    ) -> Result<(), JournalError<E>> {
        if self.group != Some(group) {
            return Err(JournalError::WrongGroup);
        }
        out.fill(0);
        let mut pos = 0;
        let mut append = |bytes: &[u8]| {
            let end = pos + bytes.len();
            if end > CRC {
                return Err(JournalError::CatalogFull);
            }
            out[pos..end].copy_from_slice(bytes);
            pos = end;
            Ok(())
        };
        append(MAGIC)?;
        append(&sequence.to_le_bytes())?;
        append(&group.header().volume_id)?;
        for field in [
            self.next_id.map_or(0, InodeId::get),
            self.free.free_blocks(),
            self.index.len() as u64,
            self.entries.len as u64,
            self.mappings.len as u64,
            self.free.free_extents().count() as u64,
            group.data_range().start,
            self.geometry.blocks(),
        ] {
            append(&field.to_le_bytes())?;
        }
        for (_, slot) in self.index.range(..) {
            let inode = self.record(slot as usize);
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
        for run in self.mappings.active().iter().flatten() {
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
        for run in self.free.free_extents() {
            append(&run.start().to_le_bytes())?;
            append(&run.blocks().to_le_bytes())?;
        }
        let crc = crc32c(&out[..CRC]);
        out[CRC..].copy_from_slice(&crc.to_le_bytes());
        Ok(())
    }
}

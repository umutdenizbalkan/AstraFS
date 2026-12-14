// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use super::{Access, FileError, FileSystem, Handle, Result};
use crate::{
    BLOCK_SIZE, BlockDevice, Mapping,
    journal::{BlockKind, JournalError},
};

const B: u64 = BLOCK_SIZE as u64;

impl<D: BlockDevice, const W: usize, const N: usize> FileSystem<'_, '_, D, W, N> {
    pub fn position(&self, handle: Handle<'_>) -> Result<u64, D::Error> {
        Ok(self.file(handle)?.cursor)
    }

    /// Set an absolute byte position, including beyond EOF. Seeking alone
    /// does not allocate storage or change the file length.
    pub fn seek(&mut self, handle: Handle<'_>, position: u64) -> Result<(), D::Error> {
        let mut file = self.file(handle)?;
        file.cursor = position;
        self.handles[handle.slot] = Some(file);
        Ok(())
    }

    /// First mapped byte at or after offset. This query leaves the cursor
    /// alone. Mapped zeros are data, including initialized block padding.
    pub fn next_data(&self, handle: Handle<'_>, offset: u64) -> Result<Option<u64>, D::Error> {
        let id = self.file(handle)?.id;
        match self.live.map_offset(id, offset)? {
            Mapping::Eof => Ok(None),
            Mapping::Data { .. } => Ok(Some(offset)),
            Mapping::Hole { bytes } => {
                let end = offset.checked_add(bytes).ok_or(FileError::OffsetOverflow)?;
                Ok((end < self.live.inode(id)?.size_bytes).then_some(end))
            }
        }
    }

    /// First hole at or after offset, including an implicit hole at EOF
    /// only when starting inside the file. Leaves the cursor alone.
    pub fn next_hole(&self, handle: Handle<'_>, offset: u64) -> Result<Option<u64>, D::Error> {
        let id = self.file(handle)?.id;
        let mut pos = offset;
        loop {
            match self.live.map_offset(id, pos)? {
                Mapping::Eof => return Ok((pos != offset).then_some(pos)),
                Mapping::Hole { .. } => return Ok(Some(pos)),
                // Physically separate runs can be logically adjacent.
                Mapping::Data { bytes, .. } => {
                    pos = pos.checked_add(bytes).ok_or(FileError::OffsetOverflow)?;
                }
            }
        }
    }

    /// Change length without changing the cursor. Growth creates holes.
    pub fn truncate(&mut self, handle: Handle<'_>, size: u64) -> Result<(), D::Error> {
        let file = self.file(handle)?;
        if file.access == Access::Read {
            return Err(FileError::AccessDenied);
        }
        if self.live.inode(file.id)?.size_bytes == size {
            return Ok(());
        }
        self.change(|draft, scratch| draft.resize(file.id, size, scratch))
    }

    /// Reads stop at EOF. On a device error discard the output buffer.
    pub fn read_at(
        &mut self,
        handle: Handle<'_>,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, D::Error> {
        let file = self.file(handle)?;
        if file.access == Access::Write {
            return Err(FileError::AccessDenied);
        }
        read_ranges(
            |pos| self.live.map_offset(file.id, pos),
            offset,
            out,
            self.scratch,
            |home, block| self.journal.read_home(home, block),
        )
    }

    /// Read without moving the cursor or borrowing session scratch. Hold a
    /// shared borrow through the whole read, including device access. This
    /// pins mappings and their physical blocks against all mutations.
    /// Supply separate scratch and output for each concurrent caller.
    /// On any error discard the entire output. Device failure stops the group.
    #[cfg(target_has_atomic = "8")]
    pub fn read_at_shared(
        &self,
        handle: Handle<'_>,
        offset: u64,
        out: &mut [u8],
        scratch: &mut crate::Block,
    ) -> Result<usize, D::Error>
    where
        D: crate::SharedReadBlocks,
    {
        self.read_at_shared_observed(handle, offset, out, scratch, || ())
    }

    /// Like [Self::read_at_shared]. Create a caller-owned guard around each
    /// map_offset call. Drop it before block I/O or copying. The portable
    /// core makes no clock calls and never exposes its metadata to the observer.
    #[cfg(target_has_atomic = "8")]
    pub fn read_at_shared_observed<G>(
        &self,
        handle: Handle<'_>,
        offset: u64,
        out: &mut [u8],
        scratch: &mut crate::Block,
        mut begin_mapping: impl FnMut() -> G,
    ) -> Result<usize, D::Error>
    where
        D: crate::SharedReadBlocks,
    {
        let file = self.file(handle)?;
        if file.access == Access::Write {
            return Err(FileError::AccessDenied);
        }
        let count = read_ranges(
            |pos| {
                let _guard = begin_mapping();
                self.live.map_offset(file.id, pos)
            },
            offset,
            out,
            scratch,
            |home, block| self.journal.read_data_shared(home, block),
        )?;
        // Also discard a result if another reader has reported failure.
        self.ready()?;
        Ok(count)
    }

    pub fn read(&mut self, handle: Handle<'_>, out: &mut [u8]) -> Result<usize, D::Error> {
        let position = self.position(handle)?;
        let count = self.read_at(handle, position, out)?;
        self.seek(handle, position + count as u64)?;
        Ok(count)
    }

    /// One atomic write, including any catalog changes. Reject oversized
    /// requests without committing a prefix. Positional I/O leaves cursors alone.
    pub fn write_at(
        &mut self,
        handle: Handle<'_>,
        offset: u64,
        bytes: &[u8],
    ) -> Result<usize, D::Error> {
        let file = self.file(handle)?;
        if file.access == Access::Read {
            return Err(FileError::AccessDenied);
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(bytes.len() as u64)
            .ok_or(FileError::OffsetOverflow)?;
        let rounded = end
            .checked_next_multiple_of(B)
            .ok_or(FileError::OffsetOverflow)?;
        let first = offset / B;
        let count = rounded / B - first;
        let layout = self.journal.layout();
        let format = layout.catalog_format();
        let limit = layout.capacity().min(W - format.cache_slots()) - format.slots();
        if count > limit as u64 {
            return Err(JournalError::Full.into());
        }
        let size = self.live.inode(file.id)?.size_bytes;

        self.edit(|draft, scratch, tx, images| {
            let mut done = 0;
            for (i, image) in images[..count as usize].iter_mut().enumerate() {
                let logical = first + i as u64;
                let start = logical * B;
                let lo = offset.saturating_sub(start) as usize;
                let hi = (end - start).min(B) as usize;
                let part = &bytes[done..done + hi - lo];

                // An owned block always has a visible first byte, even if
                // the write starts inside its currently hidden suffix.
                let home = match draft.get().map_offset(file.id, start)? {
                    Mapping::Data {
                        device_offset,
                        bytes: visible,
                    } => {
                        let home = device_offset / B;
                        if lo != 0 || hi != BLOCK_SIZE {
                            tx.read_home(home, image)?;
                            image[visible.min(B) as usize..].fill(0);
                        }
                        image[lo..hi].copy_from_slice(part);
                        if hi as u64 > visible {
                            draft.modify().reveal_write(file.id, start + hi as u64)?;
                        }
                        home
                    }
                    Mapping::Hole { .. } | Mapping::Eof => {
                        let plan = draft.modify().prepare_allocation(file.id, logical, 1, 1)?;
                        let home = plan.extent().start();
                        // No read of recycled storage. Every byte outside
                        // the caller's range must be initialized as well.
                        image[..lo].fill(0);
                        image[lo..hi].copy_from_slice(part);
                        image[hi..].fill(0);
                        plan.publish()?;
                        home
                    }
                };
                tx.stage(BlockKind::Data, home, image)?;
                done += part.len();
            }
            // Allocation works in whole blocks. Clip the last new block to
            // exact byte EOF and preserve a longer preexisting sparse tail.
            if draft.dirty || end > size {
                draft.modify().resize(file.id, size.max(end), scratch)?;
            }
            Ok(done)
        })
    }

    pub fn write(&mut self, handle: Handle<'_>, bytes: &[u8]) -> Result<usize, D::Error> {
        let position = self.position(handle)?;
        let count = self.write_at(handle, position, bytes)?;
        self.seek(handle, position + count as u64)?;
        Ok(count)
    }
}

// Both entry points share the exact EOF, sparse gap and partial block rules.
fn read_ranges<E>(
    mut mapping: impl FnMut(u64) -> core::result::Result<Mapping, crate::MetadataError>,
    offset: u64,
    out: &mut [u8],
    scratch: &mut crate::Block,
    mut read: impl FnMut(u64, &mut crate::Block) -> core::result::Result<(), JournalError<E>>,
) -> Result<usize, E> {
    let mut done = 0;
    while done < out.len() {
        // Each preceding span ended at or before the u64 file length.
        let pos = offset + done as u64;
        let left = (out.len() - done) as u64;
        match mapping(pos)? {
            Mapping::Eof => break,
            Mapping::Hole { bytes } => {
                let n = bytes.min(left) as usize;
                out[done..done + n].fill(0);
                done += n;
            }
            Mapping::Data {
                device_offset,
                bytes,
            } => {
                let within = device_offset % B;
                let n = bytes.min(left).min(B - within) as usize;
                read(device_offset / B, scratch)?;
                let start = within as usize;
                out[done..done + n].copy_from_slice(&scratch[start..start + n]);
                done += n;
            }
        }
    }
    Ok(done)
}

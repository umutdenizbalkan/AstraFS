// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Opt-in PERF2 experiment for already queued, aligned v3 overwrites.
//! The group shares one sequence, one publication and one failure outcome.
//! No queue or waiting policy is implied. No metadata changes are allowed.

use super::{Access, Block, BlockDevice, FileError, FileSystem, Handle, Journal, Result};
use crate::{
    BLOCK_SIZE, Mapping,
    journal::{BlockKind, CatalogFormat, JournalError, Update},
};

pub const MAX_GROUP: usize = 4;

#[derive(Clone, Copy)]
pub struct Overwrite<'a> {
    pub handle: Handle<'a>,
    pub offset: u64,
    pub data: &'a Block,
}

/// Publication is durable. This borrow prevents serving stale homes or
/// recycling the log. Dropping or forgetting it leaves the journal committed.
/// Reopen and replay in that case. Drop never attempts fallible I/O.
#[must_use = "finish checkpointing or reopen the committed session for replay"]
pub struct PendingCheckpoint<'s, 'd, 'b, D> {
    journal: &'s mut Journal<'d, D>,
    scratch: &'s mut Block,
    updates: [Option<Update<'b>>; MAX_GROUP],
    sequence: u64,
    count: usize,
}

impl<D: BlockDevice> PendingCheckpoint<'_, '_, '_, D> {
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Install exactly the acknowledged after-images. Failure here must
    /// never be interpreted as an invitation to resubmit the requests.
    pub fn finish(self) -> Result<(), D::Error> {
        self.journal
            .install_updates(self.sequence, &self.updates[..self.count], self.scratch)?;
        Ok(())
    }
}

impl<'d, D: BlockDevice, const W: usize, const N: usize> FileSystem<'d, '_, D, W, N> {
    /// Acknowledge a bounded group at successful Publish. A publish error
    /// is ambiguous. Each caller must await this result before reporting
    /// durability. Explicit sync still requires its usual device barrier.
    /// InvalidBuffers rejects holes, growth, unaligned or detached data,
    /// unsupported layouts and missing full-block visibility.
    pub fn publish_overwrites<'s, 'b>(
        &'s mut self,
        batch: &[Overwrite<'b>],
    ) -> Result<PendingCheckpoint<'s, 'd, 'b, D>, D::Error> {
        self.ready()?;
        let layout = self.layout();
        if layout.catalog_format() != CatalogFormat::Incremental || layout.group().is_some() {
            return Err(FileError::InvalidBuffers);
        }
        if batch.is_empty() {
            return Err(JournalError::Empty.into());
        }
        if batch.len() > MAX_GROUP.min(layout.data_capacity()) {
            return Err(JournalError::Full.into());
        }
        // Validate every handle and mapping before starting any device I/O.
        let mut homes = [0; MAX_GROUP];
        const B: u64 = BLOCK_SIZE as u64;
        for (home, entry) in homes.iter_mut().zip(batch) {
            let file = self.file(entry.handle)?;
            if file.access == Access::Read {
                return Err(FileError::AccessDenied);
            }
            if !entry.offset.is_multiple_of(B) || self.live.inode(file.id)?.links == 0 {
                return Err(FileError::InvalidBuffers);
            }
            *home = match self.live.map_offset(file.id, entry.offset)? {
                Mapping::Data {
                    device_offset,
                    bytes,
                } if bytes >= B && device_offset.is_multiple_of(B) => device_offset / B,
                _ => return Err(FileError::InvalidBuffers),
            };
        }
        let mut updates = [None; MAX_GROUP];
        let mut tx = self.journal.begin_snapshot(&mut updates)?;
        for (home, entry) in homes.into_iter().zip(batch) {
            // stage also rejects aliases, including through different opens.
            tx.stage(BlockKind::Data, home, entry.data)?;
        }
        let sequence = tx.publish_only(self.scratch)?;
        Ok(PendingCheckpoint {
            journal: &mut self.journal,
            scratch: self.scratch,
            updates,
            sequence,
            count: batch.len(),
        })
    }
}

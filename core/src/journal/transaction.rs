// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use super::{
    BlockKind, COMMIT, CatalogFormat, Journal, JournalError as Error, JournalState, Phase, record,
};
use crate::{Block, BlockDevice, Metadata};

/// An immutable borrowed after-image. Supply an array of None slots to begin.
#[derive(Clone, Copy)]
pub struct Update<'b> {
    pub(super) kind: BlockKind,
    pub(super) home: u64,
    pub(super) bytes: &'b Block,
}

/// Staging performs no I/O. Dropping or aborting the transaction discards
/// the entire set. Any failed stage prevents committing a partial batch.
#[must_use = "stage and commit, or abort the transaction"]
pub struct Transaction<'j, 'd, 'b, D> {
    journal: &'j mut Journal<'d, D>,
    slots: &'j mut [Option<Update<'b>>],
    sequence: u64,
    count: usize,
    aborted: bool,
}

impl<'d, D: BlockDevice> Journal<'d, D> {
    /// Raw staging is limited to version 1. Paged images must use
    /// [crate::fs::FileSystem] to stage a complete, ordered snapshot.
    pub fn begin<'j, 'b>(
        &'j mut self,
        slots: &'j mut [Option<Update<'b>>],
    ) -> Result<Transaction<'j, 'd, 'b, D>, Error<D::Error>> {
        if self.layout.format != CatalogFormat::Compact {
            return Err(Error::FilesystemRequired);
        }
        self.begin_snapshot(slots)
    }

    pub(crate) fn begin_snapshot<'j, 'b>(
        &'j mut self,
        slots: &'j mut [Option<Update<'b>>],
    ) -> Result<Transaction<'j, 'd, 'b, D>, Error<D::Error>> {
        let sequence = self
            .clean_sequence()?
            .checked_add(1)
            .ok_or(Error::SequenceExhausted)?;
        Ok(Transaction {
            journal: self,
            slots,
            sequence,
            count: 0,
            aborted: false,
        })
    }
}

impl<'b, D: BlockDevice> Transaction<'_, '_, 'b, D> {
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    pub fn stage(
        &mut self,
        kind: BlockKind,
        home: u64,
        bytes: &'b Block,
    ) -> Result<(), Error<D::Error>> {
        if self.aborted {
            return Err(Error::Aborted);
        }
        self.aborted = true;
        if !self.journal.layout.permits(kind, home) {
            return Err(Error::InvalidTarget(home));
        }
        if self.slots[..self.count]
            .iter()
            .flatten()
            .any(|update| update.home == home)
        {
            return Err(Error::DuplicateTarget(home));
        }
        if self.count == self.slots.len() || self.count == self.journal.layout.capacity {
            return Err(Error::Full);
        }
        self.slots[self.count] = Some(Update { kind, home, bytes });
        self.count += 1;
        self.aborted = false;
        Ok(())
    }

    /// Encode a private CORE4 draft into the first metadata home. The caller
    /// keeps the draft private until commit succeeds and supplies all changed
    /// file blocks in the same transaction.
    pub fn stage_catalog<const N: usize>(
        &mut self,
        draft: &Metadata<'_, N>,
        out: &'b mut Block,
    ) -> Result<(), Error<D::Error>> {
        if self.aborted {
            return Err(Error::Aborted);
        }
        let layout = self.journal.layout;
        self.aborted = true;
        draft.encode_catalog(layout, self.sequence, out)?;
        self.aborted = false;
        self.stage(BlockKind::Metadata, layout.metadata_range().start, out)
    }

    // Home blocks are still untouched during staging. A partial overwrite
    // can therefore read the previous contents without an extra block cache.
    pub(crate) fn read_home(&mut self, home: u64, out: &mut Block) -> Result<(), Error<D::Error>> {
        if self.aborted {
            return Err(Error::Aborted);
        }
        self.aborted = true;
        self.journal.read_home(home, out)?;
        self.aborted = false;
        Ok(())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn abort(self) {}

    /// Success means the commit, all home images and the checkpoint are
    /// durable. A Publish error is ambiguous. An Install or Checkpoint
    /// failure follows a durable commit. Never blindly resubmit on error.
    pub fn commit(mut self, scratch: &mut Block) -> Result<u64, Error<D::Error>> {
        self.publish(scratch)?;
        self.journal
            .install_updates(self.sequence, &self.slots[..self.count], scratch)?;
        Ok(self.sequence)
    }

    #[cfg(feature = "experimental-commit")]
    pub(crate) fn publish_only(mut self, scratch: &mut Block) -> Result<u64, Error<D::Error>> {
        self.publish(scratch)?;
        Ok(self.sequence)
    }

    fn publish(&mut self, scratch: &mut Block) -> Result<(), Error<D::Error>> {
        if self.aborted {
            return Err(Error::Aborted);
        }
        if self.count == 0 {
            return Err(Error::Empty);
        }
        let journal = &mut *self.journal;
        let updates = &self.slots[..self.count];
        let publication = record::encode(
            journal.layout,
            COMMIT,
            self.sequence,
            updates,
            journal.publication,
            scratch,
        );
        journal.fence()?;
        let payload = journal.layout.payload_range().start;
        let commit = journal.layout.commit_block();
        for (i, update) in updates.iter().flatten().enumerate() {
            journal.io(Phase::Log, |d| d.write(payload + i as u64, update.bytes))?;
        }
        journal.barrier(Phase::Log)?;
        journal.io(Phase::Publish, |d| d.write(commit, scratch))?;
        journal.barrier(Phase::Publish)?;
        journal.publication = publication;
        journal.state = JournalState::Committed {
            sequence: self.sequence,
            count: self.count,
        };
        Ok(())
    }
}

impl<D: BlockDevice> Journal<'_, D> {
    // Only the publisher can retain this exact set of immutable images.
    pub(crate) fn install_updates(
        &mut self,
        sequence: u64,
        updates: &[Option<Update<'_>>],
        scratch: &mut Block,
    ) -> Result<(), Error<D::Error>> {
        for update in updates.iter().flatten() {
            self.io(Phase::Install, |d| d.write(update.home, update.bytes))?;
        }
        self.finish_checkpoint(sequence, scratch)
    }
}

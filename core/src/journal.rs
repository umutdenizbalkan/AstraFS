// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A bounded, single-writer redo journal for one storage group.
//! The caller supplies every block buffer. A successful commit includes
//! checkpointing. On a write or flush error, reopen before doing further I/O.

mod record;
mod transaction;

use crate::{
    Block, BlockDevice, CatalogError, FreshImage, Header, Metadata, Probe, ReadBlocks,
    RecoveryError, RecoveryLimits, RecoveryResource, RecoveryStorage, checksum::crc32c, probe,
    volume,
};
use core::{num::NonZeroU64, ops::Range};
use record::{CHECKPOINT, COMMIT, PAYLOAD, Record};
pub use transaction::{Transaction, Update};

/// Maximum number of after-images described by one commit record.
pub const MAX_UPDATES: usize = record::LIMIT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BlockKind {
    Metadata = 1,
    Data = 2,
}

/// The journal covers a reserved prefix after the v0 headers. Neither the
/// journal nor the metadata homes are available for file allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalLayout {
    header: Header,
    capacity: usize,
    metadata_blocks: u64,
}

impl JournalLayout {
    fn new(header: Header, capacity: usize, metadata_blocks: u64) -> Option<Self> {
        if !(1..=MAX_UPDATES).contains(&capacity) || metadata_blocks == 0 {
            return None;
        }
        let first_data = (PAYLOAD + capacity as u64).checked_add(metadata_blocks)?;
        if first_data >= header.geometry.blocks() {
            return None;
        }
        Some(Self {
            header,
            capacity,
            metadata_blocks,
        })
    }

    pub fn header(self) -> Header {
        self.header
    }

    pub fn capacity(self) -> usize {
        self.capacity
    }

    pub fn metadata_range(self) -> Range<u64> {
        let start = PAYLOAD + self.capacity as u64;
        start..start + self.metadata_blocks
    }

    pub fn data_range(self) -> Range<u64> {
        self.metadata_range().end..self.header.geometry.blocks()
    }

    fn permits(self, kind: BlockKind, home: u64) -> bool {
        match kind {
            BlockKind::Metadata => self.metadata_range().contains(&home),
            BlockKind::Data => self.data_range().contains(&home),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalState {
    /// Home blocks form a consistent view. A new transaction may start.
    Clean { sequence: u64 },
    /// The log is authoritative. Home blocks may be mixed until replay.
    Committed { sequence: u64, count: usize },
    /// I/O failed. A fresh inspection must determine the next safe action.
    ReopenRequired { phase: Phase },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Initialize,
    Inspect,
    /// Stabilize an opened device that may still show pending writes.
    Fence,
    /// Payload writes or their flush. This transaction is unpublished.
    Log,
    /// Commit record write or flush. The outcome is unknown on error.
    Publish,
    /// Home writes or their flush. The transaction is already durable.
    Install,
    /// Checkpoint write or flush. Home blocks are already durable.
    Checkpoint,
    Read,
    Sync,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordError {
    BadControl,
    BadChecksum,
    BadLayout,
    UnsupportedVersion,
    WrongVolume,
    NonzeroReserved,
    BadTarget,
    Conflict,
    PayloadChecksum { slot: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalError<E> {
    Volume(crate::Error<E>),
    Io { phase: Phase, source: E },
    InvalidLayout,
    InvalidRecord(RecordError),
    ReplayRequired,
    ReopenRequired,
    SequenceExhausted,
    InvalidTarget(u64),
    DuplicateTarget(u64),
    Full,
    Empty,
    Aborted,
    ScratchTooSmall { required: usize },
    WrongGroup,
    CatalogFull,
}

impl<E> From<RecordError> for JournalError<E> {
    fn from(error: RecordError) -> Self {
        Self::InvalidRecord(error)
    }
}

// Keep validated destinations paired with exactly the payloads they describe.
struct Redo<'a> {
    sequence: u64,
    descriptor: &'a mut Block,
    images: &'a [Block],
}

/// Exclusive access to one group. Keep all device traffic behind this borrow.
pub struct Journal<'d, D> {
    device: &'d mut D,
    layout: JournalLayout,
    state: JournalState,
    needs_fence: bool,
}

impl<'d, D: FreshImage> Journal<'d, D> {
    /// Format an explicitly fresh image. Validate all reservations before
    /// spending the claim, then initialize both records at sequence zero.
    pub fn format(
        device: &'d mut D,
        volume_id: [u8; 16],
        capacity: usize,
        metadata_blocks: u64,
        scratch: &mut Block,
    ) -> Result<Self, JournalError<D::Error>> {
        let geometry = volume::geometry(device).map_err(JournalError::Volume)?;
        let header = Header {
            geometry,
            volume_id,
            generation: NonZeroU64::MIN,
        };
        let layout = JournalLayout::new(header, capacity, metadata_blocks)
            .ok_or(JournalError::InvalidLayout)?;
        volume::format_with_geometry(device, geometry, volume_id, scratch)
            .map_err(JournalError::Volume)?;
        let io = |source| JournalError::Io {
            phase: Phase::Initialize,
            source,
        };
        for role in [CHECKPOINT, COMMIT] {
            record::encode(layout, role, 0, &[], scratch);
            device.write(role, scratch).map_err(io)?;
        }
        device.flush().map_err(io)?;
        Ok(Self {
            device,
            layout,
            state: JournalState::Clean { sequence: 0 },
            needs_fence: false,
        })
    }
}

/// Validated filesystem summary. A committed log still needs installation
/// before reading home blocks. Inspection never authorizes using mixed homes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inspection {
    pub volume: Probe,
    pub layout: JournalLayout,
    pub state: JournalState,
    pub inodes: usize,
    pub free_blocks: u64,
}

/// Validate the same catalog and pending payloads as recovery, using only
/// read capability. Return no live namespace, never replay or repair.
pub fn inspect<D: ReadBlocks, const N: usize>(
    device: &mut D,
    scratch: &mut Block,
    images: &mut [Block],
    storage: RecoveryStorage<'_, N>,
) -> Result<Inspection, RecoveryError<D::Error>> {
    inspect_with_limits(device, scratch, images, storage, RecoveryLimits::default())
}

/// Apply the same admission budgets as [Journal::recover_with_limits].
pub fn inspect_with_limits<D: ReadBlocks, const N: usize>(
    device: &mut D,
    scratch: &mut Block,
    images: &mut [Block],
    storage: RecoveryStorage<'_, N>,
    limits: RecoveryLimits,
) -> Result<Inspection, RecoveryError<D::Error>> {
    let volume = probe(device, scratch).map_err(JournalError::Volume)?;
    let mut journal = Journal::from_probe(device, scratch, volume)?;
    let (metadata, _) = journal.validate_snapshot(scratch, images, storage, limits)?;
    Ok(Inspection {
        volume,
        layout: journal.layout,
        state: journal.state,
        inodes: metadata.inode_count(),
        free_blocks: metadata.free_space().free_blocks(),
    })
}

impl<'d, D: ReadBlocks> Journal<'d, D> {
    /// Inspect without writing or flushing. A committed record blocks reads
    /// and transactions until replay validates and installs its after-images.
    pub fn open(device: &'d mut D, scratch: &mut Block) -> Result<Self, JournalError<D::Error>> {
        let volume = probe(device, scratch).map_err(JournalError::Volume)?;
        Self::from_probe(device, scratch, volume)
    }

    fn from_probe(
        device: &'d mut D,
        scratch: &mut Block,
        volume: Probe,
    ) -> Result<Self, JournalError<D::Error>> {
        let header = volume.header;
        if header.geometry.blocks() <= PAYLOAD {
            return Err(JournalError::InvalidLayout);
        }
        let mut read = |role| -> Result<_, JournalError<D::Error>> {
            device
                .read(role, scratch)
                .map_err(|source| JournalError::Io {
                    phase: Phase::Inspect,
                    source,
                })?;
            Ok(record::decode(scratch, role, header)?)
        };
        let (layout, checkpoint) = read(CHECKPOINT)?;
        let (other, commit) = read(COMMIT)?;
        if layout != other {
            return Err(RecordError::Conflict.into());
        }
        let state = record::select(checkpoint, commit)?;
        Ok(Self {
            device,
            layout,
            state,
            needs_fence: true,
        })
    }

    pub fn layout(&self) -> JournalLayout {
        self.layout
    }

    pub fn state(&self) -> JournalState {
        self.state
    }

    pub(crate) fn clean_sequence(&self) -> Result<u64, JournalError<D::Error>> {
        match self.state {
            JournalState::Clean { sequence } => Ok(sequence),
            JournalState::Committed { .. } => Err(JournalError::ReplayRequired),
            JournalState::ReopenRequired { .. } => Err(JournalError::ReopenRequired),
        }
    }

    /// Never expose partially installed data through a journal session.
    pub fn read_home(&mut self, home: u64, out: &mut Block) -> Result<(), JournalError<D::Error>> {
        self.clean_sequence()?;
        if !(self.layout.metadata_range().start..self.layout.header.geometry.blocks())
            .contains(&home)
        {
            return Err(JournalError::InvalidTarget(home));
        }
        self.io(Phase::Read, |d| d.read(home, out))
    }

    fn io(
        &mut self,
        phase: Phase,
        op: impl FnOnce(&mut D) -> Result<(), D::Error>,
    ) -> Result<(), JournalError<D::Error>> {
        op(self.device).map_err(|source| {
            self.state = JournalState::ReopenRequired { phase };
            JournalError::Io { phase, source }
        })
    }

    fn validate_snapshot<'a, 'b, const N: usize>(
        &mut self,
        scratch: &'b mut Block,
        images: &'b mut [Block],
        storage: RecoveryStorage<'a, N>,
        limits: RecoveryLimits,
    ) -> Result<(Metadata<'a, N>, Option<Redo<'b>>), RecoveryError<D::Error>> {
        let home = self.layout.metadata_range().start;
        if let JournalState::Clean { sequence } = self.state {
            self.read_home(home, scratch)?;
            return Ok((
                storage.decode(self.layout, sequence, scratch, limits)?,
                None,
            ));
        }
        if let JournalState::Committed { count, .. } = self.state {
            RecoveryResource::RedoImages.check(limits.redo_images, count)?;
        }
        let redo = self
            .load_redo(scratch, images)?
            .ok_or(JournalError::ReplayRequired)?;
        let catalog = redo
            .images
            .iter()
            .enumerate()
            .find(|(i, _)| record::entry(redo.descriptor, *i).0 == home)
            .map(|(_, bytes)| bytes)
            .ok_or(CatalogError::Missing)?;
        let state = storage.decode(self.layout, redo.sequence, catalog, limits)?;
        Ok((state, Some(redo)))
    }

    // Check the entire descriptor and all payloads before the first write.
    // The returned slice excludes spare caller buffers.
    fn load_redo<'a>(
        &mut self,
        descriptor: &'a mut Block,
        images: &'a mut [Block],
    ) -> Result<Option<Redo<'a>>, JournalError<D::Error>> {
        let (sequence, count) = match self.state {
            JournalState::Clean { .. } => return Ok(None),
            JournalState::ReopenRequired { .. } => return Err(JournalError::ReopenRequired),
            JournalState::Committed { sequence, count } => (sequence, count),
        };
        let images = images
            .get_mut(..count)
            .ok_or(JournalError::ScratchTooSmall { required: count })?;
        self.io(Phase::Inspect, |d| d.read(COMMIT, descriptor))?;
        let (layout, record) = record::decode(descriptor, COMMIT, self.layout.header)?;
        if layout != self.layout || record != (Record::Complete { sequence, count }) {
            return Err(RecordError::Conflict.into());
        }
        for (i, image) in images.iter_mut().enumerate() {
            self.io(Phase::Inspect, |d| d.read(PAYLOAD + i as u64, image))?;
            if crc32c(image) != record::entry(descriptor, i).1 {
                return Err(RecordError::PayloadChecksum { slot: i }.into());
            }
        }
        Ok(Some(Redo {
            sequence,
            descriptor,
            images,
        }))
    }
}

impl<'d, D: BlockDevice> Journal<'d, D> {
    /// Explicit durability barrier for a clean group, including a group
    /// reopened on a live device. A failed barrier requires reopening.
    pub fn sync(&mut self) -> Result<(), JournalError<D::Error>> {
        self.clean_sequence()?;
        self.io(Phase::Sync, D::flush)?;
        self.needs_fence = false;
        Ok(())
    }

    // A failed write may still be visible to reads. Fence an observed
    // checkpoint before overwriting its log, or a commit before replay.
    fn fence(&mut self) -> Result<(), JournalError<D::Error>> {
        if self.needs_fence {
            self.io(Phase::Fence, D::flush)?;
            self.needs_fence = false;
        }
        Ok(())
    }

    fn finish_checkpoint(
        &mut self,
        sequence: u64,
        scratch: &mut Block,
    ) -> Result<(), JournalError<D::Error>> {
        self.io(Phase::Install, D::flush)?;
        record::encode(self.layout, CHECKPOINT, sequence, &[], scratch);
        self.io(Phase::Checkpoint, |d| d.write(CHECKPOINT, scratch))?;
        self.io(Phase::Checkpoint, D::flush)?;
        self.state = JournalState::Clean { sequence };
        Ok(())
    }

    /// Redo a committed block set, or return None on a clean journal.
    /// Validate all images before issuing any write. The descriptor and
    /// each payload use a separate caller-owned block.
    pub fn replay(
        &mut self,
        descriptor: &mut Block,
        images: &mut [Block],
    ) -> Result<Option<u64>, JournalError<D::Error>> {
        let Some(redo) = self.load_redo(descriptor, images)? else {
            return Ok(None);
        };
        let sequence = redo.sequence;
        self.install_redo(redo)?;
        Ok(Some(sequence))
    }

    /// Rebuild a live namespace from a complete filesystem transaction.
    /// Validate a pending catalog in private storage before writing any
    /// home block. Return the namespace only after successful checkpointing.
    /// On a clean journal this reads just the catalog and performs no writes.
    pub fn recover<'a, const N: usize>(
        &mut self,
        scratch: &mut Block,
        images: &mut [Block],
        storage: RecoveryStorage<'a, N>,
    ) -> Result<Metadata<'a, N>, RecoveryError<D::Error>> {
        self.recover_with_limits(scratch, images, storage, RecoveryLimits::default())
    }

    /// Limit work before installation. A budget refusal leaves the durable
    /// image and journal state unchanged, so a larger budget can be retried.
    pub fn recover_with_limits<'a, const N: usize>(
        &mut self,
        scratch: &mut Block,
        images: &mut [Block],
        storage: RecoveryStorage<'a, N>,
        limits: RecoveryLimits,
    ) -> Result<Metadata<'a, N>, RecoveryError<D::Error>> {
        self.recover_if(scratch, images, storage, limits, |_, _| true)
    }

    pub(crate) fn recover_if<'a, const N: usize>(
        &mut self,
        scratch: &mut Block,
        images: &mut [Block],
        storage: RecoveryStorage<'a, N>,
        limits: RecoveryLimits,
        accept: impl FnOnce(JournalLayout, &Metadata<'_, N>) -> bool,
    ) -> Result<Metadata<'a, N>, RecoveryError<D::Error>> {
        let (metadata, redo) = self.validate_snapshot(scratch, images, storage, limits)?;
        if !accept(self.layout, &metadata) {
            return Err(RecoveryError::RejectedSnapshot);
        }
        if let Some(redo) = redo {
            self.install_redo(redo)?;
        }
        Ok(metadata)
    }

    fn install_redo(&mut self, redo: Redo<'_>) -> Result<(), JournalError<D::Error>> {
        let Redo {
            sequence,
            descriptor,
            images,
        } = redo;
        self.fence()?;
        // Reuse the descriptor for the checkpoint after the last home write.
        for (i, image) in images.iter().enumerate() {
            let (home, _) = record::entry(descriptor, i);
            self.io(Phase::Install, |d| d.write(home, image))?;
        }
        self.finish_checkpoint(sequence, descriptor)
    }
}

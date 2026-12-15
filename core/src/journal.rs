// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A bounded, single-writer redo journal for one storage group.
//! The caller supplies every block buffer. A successful commit includes
//! checkpointing. On a write or flush error, reopen before doing further I/O.

mod check;
mod record;
pub mod repair;
mod transaction;

use crate::group::Group;
use crate::metadata::pages::{Root, Snapshot};

use crate::{
    Block, BlockDevice, CatalogError, FreshImage, Header, Metadata, Probe, ReadBlocks,
    RecoveryError, RecoveryLimits, RecoveryResource, RecoveryStorage, probe, volume,
};
pub use check::{
    Accounting, CheckError, CheckFailure, CheckReport, fsck, fsck_volume, fsck_with_limits,
    inspect_volume,
};
#[cfg(target_has_atomic = "8")]
use core::sync::atomic::{AtomicBool, Ordering};
use core::{num::NonZeroU64, ops::Range};
use record::{CHECKPOINT, COMMIT, PAYLOAD, Publication, Record};
pub use transaction::{Transaction, Update};

/// Maximum number of after-images described by one commit record.
pub const MAX_UPDATES: usize = record::LIMIT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BlockKind {
    Metadata = 1,
    Data = 2,
}

/// Versions 2 and 3 reserve one root and this many record pages.
pub const MAX_CATALOG_PAGES: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogFormat {
    Compact,
    Paged,
    Incremental,
}

impl CatalogFormat {
    /// Worst-case metadata reservation, including the root.
    pub const fn slots(self) -> usize {
        match self {
            Self::Compact => 1,
            Self::Paged | Self::Incremental => 1 + MAX_CATALOG_PAGES,
        }
    }

    /// Extra caller-owned blocks holding the last validated catalog.
    pub const fn cache_slots(self) -> usize {
        match self {
            Self::Incremental => self.slots(),
            _ => 0,
        }
    }
}

/// Each journal covers the reserved prefix of its own group. Neither the
/// journal nor the metadata homes are available for file allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalLayout {
    group: Option<Group>,
    header: Header,
    capacity: usize,
    metadata_blocks: u64,
    format: CatalogFormat,
}

impl JournalLayout {
    fn new(
        header: Header,
        capacity: usize,
        metadata_blocks: u64,
        format: CatalogFormat,
        group: Option<Group>,
    ) -> Option<Self> {
        if let Some(g) = group
            && (format != CatalogFormat::Incremental || capacity != g.capacity())
        {
            return None;
        }
        if format != CatalogFormat::Compact
            && (metadata_blocks != format.slots() as u64 || capacity <= format.slots())
        {
            return None;
        }
        if !(1..=MAX_UPDATES - format.cache_slots()).contains(&capacity) || metadata_blocks == 0 {
            return None;
        }
        let start = group.map_or(CHECKPOINT, |g| g.range().start);
        let end = group.map_or(header.geometry.blocks(), |g| g.range().end);
        let first_data = (start + 2 + capacity as u64).checked_add(metadata_blocks)?;
        if end > header.geometry.blocks() || first_data >= end {
            return None;
        }
        Some(Self {
            group,
            header,
            capacity,
            metadata_blocks,
            format,
        })
    }

    pub(crate) fn grouped(header: Header, group: Group) -> Option<Self> {
        let format = CatalogFormat::Incremental;
        Self::new(
            header,
            group.capacity(),
            format.slots() as u64,
            format,
            Some(group),
        )
    }

    /// None identifies the original single-group formats.
    pub fn group(self) -> Option<Group> {
        self.group
    }

    pub(crate) fn binding(self) -> u64 {
        self.group
            .map_or(self.header.generation.get(), Group::binding)
    }

    pub fn checkpoint(self) -> u64 {
        self.group.map_or(CHECKPOINT, |g| g.range().start)
    }

    pub fn commit_block(self) -> u64 {
        self.checkpoint() + 1
    }

    pub fn payload_range(self) -> Range<u64> {
        let start = self.checkpoint() + 2;
        start..start + self.capacity as u64
    }

    pub fn header(self) -> Header {
        self.header
    }

    pub fn capacity(self) -> usize {
        self.capacity
    }

    pub fn catalog_format(self) -> CatalogFormat {
        self.format
    }

    /// Data blocks guaranteed to fit alongside a full catalog.
    pub fn data_capacity(self) -> usize {
        self.capacity - self.format.slots()
    }

    pub fn metadata_range(self) -> Range<u64> {
        let start = self.payload_range().end;
        start..start + self.metadata_blocks
    }

    pub fn data_range(self) -> Range<u64> {
        self.metadata_range().end
            ..self
                .group
                .map_or(self.header.geometry.blocks(), |g| g.range().end)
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
    /// Another session sharing this device reported an I/O failure.
    SharedDevice,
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
    Io {
        phase: Phase,
        source: E,
    },
    InvalidLayout,
    /// Paged journals require full filesystem validation and staging.
    FilesystemRequired,
    InvalidRecord(RecordError),
    ReplayRequired,
    ReopenRequired,
    SequenceExhausted,
    InvalidTarget(u64),
    DuplicateTarget(u64),
    Full,
    Empty,
    Aborted,
    ScratchTooSmall {
        required: usize,
    },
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
    // Only shared reads may fail without an exclusive journal borrow.
    // A new session is the sole way to clear this terminal condition.
    #[cfg(target_has_atomic = "8")]
    read_failed: AtomicBool,
    // Selected by the controls, including while the root home is torn.
    publication: Publication,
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
        Self::initialize(
            device,
            volume_id,
            capacity,
            metadata_blocks,
            CatalogFormat::Compact,
            scratch,
        )
    }

    pub(crate) fn initialize(
        device: &'d mut D,
        volume_id: [u8; 16],
        capacity: usize,
        metadata_blocks: u64,
        format: CatalogFormat,
        scratch: &mut Block,
    ) -> Result<Self, JournalError<D::Error>> {
        let geometry = volume::geometry(device).map_err(JournalError::Volume)?;
        let header = Header {
            geometry,
            volume_id,
            generation: NonZeroU64::MIN,
        };
        let layout = JournalLayout::new(header, capacity, metadata_blocks, format, None)
            .ok_or(JournalError::InvalidLayout)?;
        volume::format_with_geometry(device, geometry, volume_id, scratch)
            .map_err(JournalError::Volume)?;
        Self::initialize_controls(device, layout, scratch)
    }
}

impl<'d, D: BlockDevice> Journal<'d, D> {
    pub(crate) fn initialize_controls(
        device: &'d mut D,
        layout: JournalLayout,
        scratch: &mut Block,
    ) -> Result<Self, JournalError<D::Error>> {
        let io = |source| JournalError::Io {
            phase: Phase::Initialize,
            source,
        };
        for (role, block) in [
            (CHECKPOINT, layout.checkpoint()),
            (COMMIT, layout.commit_block()),
        ] {
            record::encode(layout, role, 0, &[], Publication::default(), scratch);
            device.write(block, scratch).map_err(io)?;
        }
        device.flush().map_err(io)?;
        Ok(Self {
            device,
            layout,
            state: JournalState::Clean { sequence: 0 },
            needs_fence: false,
            #[cfg(target_has_atomic = "8")]
            read_failed: AtomicBool::new(false),
            publication: Publication::default(),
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
    /// Journal sequence that most recently published a catalog.
    pub metadata_generation: u64,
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
    Ok(read_view(device, scratch, images, storage, limits, Mode::Inspect)?.inspection)
}

// Inspection and diagnosis must select exactly the same recovery view.
// Neither path returns a usable filesystem over potentially mixed homes.
struct View<'a, const N: usize> {
    inspection: Inspection,
    metadata: Metadata<'a, N>,
    torn_control: Option<u64>,
}

#[derive(Clone, Copy)]
enum Mode {
    Inspect,
    Diagnose,
}

fn read_view<'a, D: ReadBlocks, const N: usize>(
    device: &mut D,
    scratch: &mut Block,
    images: &mut [Block],
    storage: RecoveryStorage<'a, N>,
    limits: RecoveryLimits,
    mode: Mode,
) -> Result<View<'a, N>, RecoveryError<D::Error>> {
    let volume = probe(device, scratch).map_err(JournalError::Volume)?;
    read_selected(
        device,
        scratch,
        images,
        storage,
        limits,
        mode,
        (volume, None),
    )
}

fn read_selected<'a, D: ReadBlocks, const N: usize>(
    device: &mut D,
    scratch: &mut Block,
    images: &mut [Block],
    storage: RecoveryStorage<'a, N>,
    limits: RecoveryLimits,
    mode: Mode,
    (volume, group): (Probe, Option<Group>),
) -> Result<View<'a, N>, RecoveryError<D::Error>> {
    let (mut journal, torn_control) = Journal::from_probe(device, scratch, volume, group)?;
    // The validated commit descriptor is still in scratch. Retain only
    // metadata claims from an intact, checkpointed version of this commit.
    let checkpoint = if matches!(mode, Mode::Diagnose)
        && torn_control.is_none()
        && matches!(journal.state(), JournalState::Clean { .. })
    {
        Some(check::Checkpoint::capture(journal.layout, scratch))
    } else {
        None
    };
    let (metadata, _) = journal.validate_snapshot(scratch, images, storage, limits, checkpoint)?;
    let inspection = Inspection {
        volume,
        layout: journal.layout,
        state: journal.state(),
        metadata_generation: journal.publication.root.generation,
        inodes: metadata.inode_count(),
        free_blocks: metadata.free_space().free_blocks(),
    };
    Ok(View {
        inspection,
        metadata,
        torn_control,
    })
}

impl<'d, D: ReadBlocks> Journal<'d, D> {
    /// Inspect without writing or flushing. A committed record blocks reads
    /// and transactions until replay validates and installs its after-images.
    pub fn open(device: &'d mut D, scratch: &mut Block) -> Result<Self, JournalError<D::Error>> {
        let volume = probe(device, scratch).map_err(JournalError::Volume)?;
        Self::from_probe(device, scratch, volume, None).map(|(journal, _)| journal)
    }

    /// Open one explicitly named group, validating the directory first.
    pub fn open_group(
        device: &'d mut D,
        id: u32,
        scratch: &mut Block,
    ) -> Result<Self, JournalError<D::Error>> {
        let (volume, groups) = crate::discover(device, scratch).map_err(JournalError::Volume)?;
        let group = groups
            .and_then(|table| table.group(id))
            .ok_or(JournalError::WrongGroup)?;
        Self::from_probe(device, scratch, volume, Some(group)).map(|(journal, _)| journal)
    }

    fn from_probe(
        device: &'d mut D,
        scratch: &mut Block,
        volume: Probe,
        group: Option<Group>,
    ) -> Result<(Self, Option<u64>), JournalError<D::Error>> {
        let header = volume.header;
        if header.geometry.blocks() <= PAYLOAD {
            return Err(JournalError::InvalidLayout);
        }
        let start = group.map_or(CHECKPOINT, |g| g.range().start);
        let mut read = |role, block| -> Result<_, JournalError<D::Error>> {
            device
                .read(block, scratch)
                .map_err(|source| JournalError::Io {
                    phase: Phase::Inspect,
                    source,
                })?;
            Ok(record::decode(scratch, role, header, group)?)
        };
        let (layout, checkpoint) = read(CHECKPOINT, start)?;
        let (other, commit) = read(COMMIT, start + 1)?;
        if layout != other {
            return Err(RecordError::Conflict.into());
        }
        let torn_control = match (&checkpoint, &commit) {
            (Record::Prefix { .. }, _) => Some(start),
            (_, Record::Prefix { .. }) => Some(start + 1),
            _ => None,
        };
        let (state, publication) = record::select(layout.format, checkpoint, commit)?;
        let journal = Self {
            device,
            layout,
            state,
            needs_fence: true,
            #[cfg(target_has_atomic = "8")]
            read_failed: AtomicBool::new(false),
            publication,
        };
        Ok((journal, torn_control))
    }

    pub fn layout(&self) -> JournalLayout {
        self.layout
    }

    pub fn state(&self) -> JournalState {
        #[cfg(target_has_atomic = "8")]
        if self.read_failed.load(Ordering::Acquire) {
            return JournalState::ReopenRequired { phase: Phase::Read };
        }
        // Preserve a local phase, especially an ambiguous Publish. A sibling
        // failure also stops cache-only operations that never reach the device.
        if !matches!(self.state, JournalState::ReopenRequired { .. })
            && self.device.requires_reopen()
        {
            return JournalState::ReopenRequired {
                phase: Phase::SharedDevice,
            };
        }
        self.state
    }

    pub(crate) fn clean_sequence(&self) -> Result<u64, JournalError<D::Error>> {
        match self.state() {
            JournalState::Clean { sequence } => Ok(sequence),
            JournalState::Committed { .. } => Err(JournalError::ReplayRequired),
            JournalState::ReopenRequired { .. } => Err(JournalError::ReopenRequired),
        }
    }

    /// Never expose partially installed data through a journal session.
    pub fn read_home(&mut self, home: u64, out: &mut Block) -> Result<(), JournalError<D::Error>> {
        self.clean_sequence()?;
        if !(self.layout.metadata_range().start..self.layout.data_range().end).contains(&home) {
            return Err(JournalError::InvalidTarget(home));
        }
        self.io(Phase::Read, |d| d.read(home, out))
    }

    #[cfg(target_has_atomic = "8")]
    pub(crate) fn read_data_shared(
        &self,
        home: u64,
        out: &mut Block,
    ) -> Result<(), JournalError<D::Error>>
    where
        D: crate::SharedReadBlocks,
    {
        self.clean_sequence()?;
        if !self.layout.data_range().contains(&home) {
            return Err(JournalError::InvalidTarget(home));
        }
        self.device.read_shared(home, out).map_err(|source| {
            self.read_failed.store(true, Ordering::Release);
            JournalError::Io {
                phase: Phase::Read,
                source,
            }
        })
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

    // Version 3 keeps a verified copy in the caller's first five buffers.
    // The log is immutable until installation. Only unmodified homes can
    // supply inherited pages, even after an interrupted installation.
    fn incremental_snapshot<'a>(
        &mut self,
        sequence: u64,
        cache: &'a mut [Block],
        redo: Option<&Redo<'_>>,
        page_limit: usize,
    ) -> Result<Snapshot<'a>, RecoveryError<D::Error>> {
        let home = self.layout.metadata_range().start;
        let Publication {
            root: binding,
            prior,
            changed,
        } = self.publication;
        let (bytes, pages) = cache.split_first_mut().ok_or(CatalogError::Missing)?;
        // The descriptor decoder checked the exact metadata suffix and order.
        let mut logged = redo.map_or(&[][..], |log| log.images).iter().rev();
        if redo.is_some() && binding.generation == sequence {
            *bytes = *logged.next().ok_or(CatalogError::Missing)?;
        } else {
            self.io(Phase::Inspect, |d| d.read(home, bytes))?;
        }
        let root = Root::parse(self.layout, binding.generation, binding.crc, bytes)?;
        RecoveryResource::CatalogPages.check(page_limit, root.count())?;
        if changed >> root.count() != 0 {
            return Err(CatalogError::PageReference.into());
        }
        let active = &mut pages[..root.count()];
        for (i, page) in active.iter_mut().enumerate().rev() {
            let generation = root.page_generation(i);
            let new = changed & (1 << i) != 0;
            if (new && generation != sequence) || (!new && generation > prior.generation) {
                return Err(CatalogError::PageReference.into());
            }
            if redo.is_some() && new {
                *page = *logged.next().ok_or(CatalogError::PageReference)?;
            } else {
                self.io(Phase::Inspect, |d| d.read(home + 1 + i as u64, page))?;
            }
        }
        Ok(Snapshot::Paged(root, active))
    }

    fn validate_snapshot<'a, 'b, const N: usize>(
        &mut self,
        scratch: &'b mut Block,
        images: &'b mut [Block],
        storage: RecoveryStorage<'a, N>,
        limits: RecoveryLimits,
        checkpoint: Option<check::Checkpoint>,
    ) -> Result<(Metadata<'a, N>, Option<Redo<'b>>), RecoveryError<D::Error>> {
        let home = self.layout.metadata_range().start;
        let count = match self.state() {
            JournalState::Committed { count, .. } => {
                RecoveryResource::RedoImages.check(limits.redo_images, count)?;
                count
            }
            JournalState::Clean { .. } => 0,
            JournalState::ReopenRequired { .. } => return Err(JournalError::ReopenRequired.into()),
        };
        let cache_slots = self.layout.format.cache_slots();
        let required = cache_slots + count;
        if images.len() < required {
            return Err(JournalError::ScratchTooSmall { required }.into());
        }
        let (cache, images) = images.split_at_mut(cache_slots);
        if let JournalState::Clean { sequence } = self.state() {
            if self.layout.format != CatalogFormat::Incremental {
                self.read_home(home, scratch)?;
            }
            let snapshot = match self.layout.format {
                CatalogFormat::Compact => Snapshot::Compact(scratch),
                CatalogFormat::Incremental => {
                    self.incremental_snapshot(sequence, cache, None, limits.catalog_pages)?
                }
                CatalogFormat::Paged => {
                    let root =
                        Root::parse(self.layout, sequence, self.publication.root.crc, scratch)?;
                    let required = root.count();
                    RecoveryResource::CatalogPages.check(limits.catalog_pages, required)?;
                    let pages = images
                        .get_mut(..required)
                        .ok_or(JournalError::ScratchTooSmall { required })?;
                    for (i, page) in pages.iter_mut().enumerate() {
                        self.read_home(home + 1 + i as u64, page)?;
                    }
                    Snapshot::Paged(root, pages)
                }
            };
            let agrees = checkpoint.is_none_or(|c| c.matches(self.layout, &snapshot));
            let state = storage.decode(self.layout, sequence, snapshot, limits)?;
            if !agrees {
                return Err(JournalError::InvalidRecord(RecordError::Conflict).into());
            }
            return Ok((state, None));
        }
        let redo = self
            .load_redo(scratch, images)?
            .ok_or(JournalError::ReplayRequired)?;
        let snapshot = match self.layout.format {
            CatalogFormat::Incremental => {
                self.incremental_snapshot(redo.sequence, cache, Some(&redo), limits.catalog_pages)?
            }
            CatalogFormat::Compact => Snapshot::Compact(
                redo.images
                    .iter()
                    .enumerate()
                    .find(|(i, _)| record::entry(redo.descriptor, *i).0 == home)
                    .map(|(_, bytes)| bytes)
                    .ok_or(CatalogError::Missing)?,
            ),
            CatalogFormat::Paged => {
                // The descriptor requires an ordered metadata suffix. Bind
                // its exact length to the selected root. Never read homes.
                let (bytes, rest) = redo.images.split_last().ok_or(CatalogError::Missing)?;
                let root =
                    Root::parse(self.layout, redo.sequence, self.publication.root.crc, bytes)?;
                RecoveryResource::CatalogPages.check(limits.catalog_pages, root.count())?;
                let start = rest
                    .len()
                    .checked_sub(root.count())
                    .ok_or(CatalogError::PageReference)?;
                if record::entry(redo.descriptor, start).0 != home + 1 {
                    return Err(CatalogError::PageReference.into());
                }
                Snapshot::Paged(root, &rest[start..])
            }
        };
        let state = storage.decode(self.layout, redo.sequence, snapshot, limits)?;
        Ok((state, Some(redo)))
    }

    // Check the entire descriptor and all payloads before the first write.
    // The returned slice excludes spare caller buffers.
    fn load_redo<'a>(
        &mut self,
        descriptor: &'a mut Block,
        images: &'a mut [Block],
    ) -> Result<Option<Redo<'a>>, JournalError<D::Error>> {
        let (sequence, count) = match self.state() {
            JournalState::Clean { .. } => return Ok(None),
            JournalState::ReopenRequired { .. } => return Err(JournalError::ReopenRequired),
            JournalState::Committed { sequence, count } => (sequence, count),
        };
        let images = images
            .get_mut(..count)
            .ok_or(JournalError::ScratchTooSmall { required: count })?;
        let commit = self.layout.commit_block();
        let payload = self.layout.payload_range().start;
        self.io(Phase::Inspect, |d| d.read(commit, descriptor))?;
        let (layout, record) =
            record::decode(descriptor, COMMIT, self.layout.header, self.layout.group)?;
        if layout != self.layout
            || record
                != (Record::Complete {
                    sequence,
                    count,
                    publication: self.publication,
                })
        {
            return Err(RecordError::Conflict.into());
        }
        for (i, image) in images.iter_mut().enumerate() {
            self.io(Phase::Inspect, |d| d.read(payload + i as u64, image))?;
            let (home, expected) = record::entry(descriptor, i);
            if record::payload_crc(layout, home, image) != expected {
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
    fn barrier(&mut self, phase: Phase) -> Result<(), JournalError<D::Error>> {
        self.io(phase, |d| d.flush_for(phase))
    }

    /// Explicit durability barrier for a clean group, including a group
    /// reopened on a live device. A failed barrier requires reopening.
    pub fn sync(&mut self) -> Result<(), JournalError<D::Error>> {
        self.clean_sequence()?;
        self.barrier(Phase::Sync)?;
        self.needs_fence = false;
        Ok(())
    }

    // A failed write may still be visible to reads. Fence an observed
    // checkpoint before overwriting its log, or a commit before replay.
    fn fence(&mut self) -> Result<(), JournalError<D::Error>> {
        if self.needs_fence {
            self.barrier(Phase::Fence)?;
            self.needs_fence = false;
        }
        Ok(())
    }

    fn finish_checkpoint(
        &mut self,
        sequence: u64,
        scratch: &mut Block,
    ) -> Result<(), JournalError<D::Error>> {
        self.barrier(Phase::Install)?;
        self.publish_checkpoint(sequence, scratch)
    }

    // Only after the home barrier, including the repair readback path.
    fn publish_checkpoint(
        &mut self,
        sequence: u64,
        scratch: &mut Block,
    ) -> Result<(), JournalError<D::Error>> {
        record::encode(
            self.layout,
            CHECKPOINT,
            sequence,
            &[],
            self.publication,
            scratch,
        );
        let checkpoint = self.layout.checkpoint();
        self.io(Phase::Checkpoint, |d| d.write(checkpoint, scratch))?;
        self.barrier(Phase::Checkpoint)?;
        self.state = JournalState::Clean { sequence };
        Ok(())
    }

    /// Version 1 only. Paged journals require [Self::recover].
    /// Redo a committed block set, or return None on a clean journal.
    /// Validate all images before issuing any write. The descriptor and
    /// each payload use a separate caller-owned block.
    pub fn replay(
        &mut self,
        descriptor: &mut Block,
        images: &mut [Block],
    ) -> Result<Option<u64>, JournalError<D::Error>> {
        if self.layout.format != CatalogFormat::Compact {
            return Err(JournalError::FilesystemRequired);
        }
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
    /// Supply one image per active page for a clean paged catalog, or one
    /// per descriptor entry for pending redo, including the root.
    /// Version 3 always requires five cache blocks plus any redo entries.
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
        let (metadata, redo) = self.validate_snapshot(scratch, images, storage, limits, None)?;
        if !accept(self.layout, &metadata) {
            return Err(RecoveryError::RejectedSnapshot);
        }
        if let Some(redo) = redo {
            self.install_redo(redo)?;
        }
        Ok(metadata)
    }

    fn write_homes(&mut self, redo: &Redo<'_>) -> Result<(), JournalError<D::Error>> {
        self.fence()?;
        for (i, image) in redo.images.iter().enumerate() {
            let (home, _) = record::entry(redo.descriptor, i);
            self.io(Phase::Install, |d| d.write(home, image))?;
        }
        self.barrier(Phase::Install)
    }

    fn install_redo(&mut self, redo: Redo<'_>) -> Result<(), JournalError<D::Error>> {
        self.write_homes(&redo)?;
        self.publish_checkpoint(redo.sequence, redo.descriptor)
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use astrafs_core::{
    BLOCK_SIZE, Block, BlockDevice, DirEntry, Extent, FileExtent, FreshImage, InodeSlot,
    ReadBlocks, RecoveryError, RecoveryLimits, RecoveryStorage, TreePage,
    fs::{FileError, FileStorage, FileSystem, HandleTable},
    journal::{self, CatalogFormat, CheckError, CheckReport, Inspection, MAX_UPDATES, repair},
};

// 128 KiB, one more block for a misaligned start and one catalog.
pub const FORMAT_SLOTS: usize = 34;
pub const MIN_BLOCKS: u64 = FORMAT_SLOTS as u64 + 6;
pub(crate) const PAGED_SLOTS: usize = 33 + CatalogFormat::Paged.slots();
pub const MIN_PAGED_BLOCKS: u64 = (4 + PAGED_SLOTS + CatalogFormat::Paged.slots() + 1) as u64;
pub const OPEN_LIMIT: usize = 256;
const INCREMENTAL_BUFFERS: usize = PAGED_SLOTS + CatalogFormat::Incremental.cache_slots();
const INODES: usize = 512;
const RUNS: usize = 512;

type Handles = HandleTable<{ OPEN_LIMIT + INODES + 1 }>;

// More than the four-page catalog can encode. Leave headroom for pinned,
// unlinked files. A partition of M mapped runs has at most M+1 free runs.
struct Bank {
    pages: Vec<TreePage>,
    inodes: Vec<InodeSlot>,
    entries: Vec<Option<DirEntry>>,
    mappings: Vec<Option<FileExtent>>,
    free: Vec<Option<Extent>>,
}

impl Bank {
    fn new() -> Self {
        Self {
            pages: vec![TreePage::default(); 6],
            inodes: vec![InodeSlot::default(); INODES],
            entries: vec![None; RecoveryLimits::PAGED.entries],
            mappings: vec![None; RUNS],
            free: vec![None; RUNS + 1],
        }
    }

    fn storage(&mut self) -> RecoveryStorage<'_> {
        RecoveryStorage {
            pages: &mut self.pages,
            inodes: &mut self.inodes,
            entries: &mut self.entries,
            mappings: &mut self.mappings,
            free: &mut self.free,
        }
    }
}

/// Buffers live outside the portable core. Allocate the largest replay set on
/// the heap, even when creating new volumes with a smaller journal.
pub struct Workspace {
    limits: RecoveryLimits,
    banks: [Bank; 2],
    scratch: Block,
    images: Vec<Block>,
    reclaim: Vec<Option<Extent>>,
    // User opens, one lookup pin per live file, one temporary truncate handle.
    handles: Handles,
}

impl Default for Workspace {
    fn default() -> Self {
        Self {
            limits: RecoveryLimits::default(),
            banks: [Bank::new(), Bank::new()],
            scratch: [0; BLOCK_SIZE],
            images: vec![[0; BLOCK_SIZE]; MAX_UPDATES],
            reclaim: vec![None; RUNS * 2 + 1],
            handles: HandleTable::default(),
        }
    }
}

impl Workspace {
    /// Set admission limits for inspect, fsck, repair and reopen. These limits do
    /// not restrict edits after opening or change fixed buffer sizes.
    pub fn set_recovery_limits(&mut self, limits: RecoveryLimits) {
        self.limits = limits;
    }

    pub fn inspect<D: ReadBlocks>(
        &mut self,
        device: &mut D,
    ) -> Result<Inspection, RecoveryError<D::Error>> {
        journal::inspect_with_limits(
            device,
            &mut self.scratch,
            &mut self.images,
            self.banks[0].storage(),
            self.limits,
        )
    }

    fn repair_buffers<'a>(&'a mut self, spare: &'a mut Block) -> repair::Buffers<'a> {
        repair::Buffers {
            scratch: &mut self.scratch,
            spare,
            images: &mut self.images,
            storage: self.banks[0].storage(),
            limits: self.limits,
        }
    }

    /// Preview the selected action without mutation or replay.
    pub fn preview_repair<D: ReadBlocks>(
        &mut self,
        device: &mut D,
        action: repair::Action,
    ) -> Result<repair::Report, repair::Error<D::Error>> {
        self.repair_buffers(&mut [0; BLOCK_SIZE])
            .preview(device, action)
    }

    /// Recheck and apply one action under exclusive offline ownership.
    pub fn apply_repair<D: BlockDevice>(
        &mut self,
        device: &mut D,
        action: repair::Action,
    ) -> Result<repair::Report, repair::Error<D::Error>> {
        self.repair_buffers(&mut [0; BLOCK_SIZE])
            .apply(device, action)
    }

    /// Diagnose the selected restart view without replay or repair.
    pub fn fsck<D: ReadBlocks>(
        &mut self,
        device: &mut D,
    ) -> Result<CheckReport, CheckError<D::Error>> {
        journal::fsck_with_limits(
            device,
            &mut self.scratch,
            &mut self.images,
            self.banks[0].storage(),
            self.limits,
        )
    }

    pub fn fsck_volume<D: ReadBlocks>(
        &mut self,
        device: &mut D,
    ) -> Result<Vec<CheckReport>, CheckError<D::Error>> {
        let mut reports = Vec::new();
        journal::fsck_volume(
            device,
            &mut self.scratch,
            &mut self.images,
            self.banks[0].storage(),
            self.limits,
            |r| reports.push(r),
        )?;
        Ok(reports)
    }

    pub fn inspect_volume<D: ReadBlocks>(
        &mut self,
        device: &mut D,
    ) -> Result<Vec<Inspection>, CheckError<D::Error>> {
        let mut reports = Vec::new();
        journal::inspect_volume(
            device,
            &mut self.scratch,
            &mut self.images,
            self.banks[0].storage(),
            self.limits,
            |r| reports.push(r),
        )?;
        Ok(reports)
    }

    pub fn format_grouped<D: FreshImage>(
        &mut self,
        device: &mut D,
        id: [u8; 16],
        count: u32,
    ) -> Result<(), FileError<D::Error>> {
        let (storage, handles) = self.buffers::<INCREMENTAL_BUFFERS, _>()?;
        FileSystem::format_grouped(device, id, count, storage, handles)?;
        Ok(())
    }

    pub fn format<D: FreshImage>(
        &mut self,
        device: &mut D,
        id: [u8; 16],
    ) -> Result<(), FileError<D::Error>> {
        self.initialize::<D, FORMAT_SLOTS>(device, id, CatalogFormat::Compact)
    }

    pub fn format_paged<D: FreshImage>(
        &mut self,
        device: &mut D,
        id: [u8; 16],
    ) -> Result<(), FileError<D::Error>> {
        self.initialize::<D, PAGED_SLOTS>(device, id, CatalogFormat::Paged)
    }

    pub fn format_incremental<D: FreshImage>(
        &mut self,
        device: &mut D,
        id: [u8; 16],
    ) -> Result<(), FileError<D::Error>> {
        self.initialize::<D, INCREMENTAL_BUFFERS>(device, id, CatalogFormat::Incremental)
    }

    fn initialize<D: FreshImage, const W: usize>(
        &mut self,
        device: &mut D,
        id: [u8; 16],
        format: CatalogFormat,
    ) -> Result<(), FileError<D::Error>> {
        let (storage, handles) = self.buffers::<W, _>()?;
        match format {
            CatalogFormat::Compact => FileSystem::format(device, id, storage, handles)?,
            CatalogFormat::Incremental => {
                FileSystem::format_incremental(device, id, storage, handles)?
            }
            CatalogFormat::Paged => FileSystem::format_paged(device, id, storage, handles)?,
        };
        Ok(())
    }

    fn buffers<const W: usize, E>(
        &mut self,
    ) -> Result<(FileStorage<'_, W>, &mut Handles), FileError<E>> {
        let [a, b] = &mut self.banks;
        let storage = FileStorage::<W> {
            banks: [a.storage(), b.storage()],
            scratch: &mut self.scratch,
            images: self
                .images
                .get_mut(..W)
                .ok_or(FileError::InvalidBuffers)?
                .try_into()
                .map_err(|_| FileError::InvalidBuffers)?,
            reclaim: &mut self.reclaim,
        };
        Ok((storage, &mut self.handles))
    }

    /// Enforce the Linux offset and minimum request limits before replay.
    /// Read-only inspection can still diagnose a portable image outside them.
    pub fn reopen<'d, 'a, D: BlockDevice>(
        &'a mut self,
        device: &'d mut D,
    ) -> Result<FileSystem<'d, 'a, D, MAX_UPDATES>, FileError<D::Error>> {
        let limits = self.limits;
        let (storage, handles) = self.buffers()?;
        FileSystem::reopen_with_policy(device, storage, handles, limits, admit)
    }

    pub(crate) fn reopen_claimed<'d, 'a>(
        &'a mut self,
        device: &'d mut crate::Image,
        group: astrafs_core::group::Group,
        header: astrafs_core::Header,
    ) -> Result<FileSystem<'d, 'a, crate::Image, MAX_UPDATES>, FileError<std::io::Error>> {
        let limits = self.limits;
        let (storage, handles) = self.buffers()?;
        FileSystem::reopen_group_with_policy(
            device,
            group.id(),
            storage,
            handles,
            limits,
            |layout, state| {
                layout.group() == Some(group) && layout.header() == header && admit(layout, state)
            },
        )
    }

    /// Resolve a stable group ID under the exclusive volume borrow.
    pub fn reopen_group<'d, 'a, D: BlockDevice>(
        &'a mut self,
        device: &'d mut D,
        id: u32,
    ) -> Result<FileSystem<'d, 'a, D, MAX_UPDATES>, FileError<D::Error>> {
        let limits = self.limits;
        let (storage, handles) = self.buffers()?;
        FileSystem::reopen_group_with_policy(device, id, storage, handles, limits, admit)
    }
}

fn admit(layout: journal::JournalLayout, state: &astrafs_core::Metadata<'_>) -> bool {
    layout.data_capacity() >= 2 && state.max_file_size() <= i64::MAX as u64
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use astrafs_core::{
    BLOCK_SIZE, Block, BlockDevice, DirEntry, Extent, FileExtent, FreshImage, InodeSlot,
    ReadBlocks, RecoveryError, RecoveryLimits, RecoveryStorage, TreePage,
    fs::{FileError, FileStorage, FileSystem, HandleTable},
    journal::{self, Inspection, MAX_UPDATES},
};

// 128 KiB, one more block for a misaligned start and one catalog.
pub const FORMAT_SLOTS: usize = 34;
pub const MIN_BLOCKS: u64 = FORMAT_SLOTS as u64 + 6;
pub const OPEN_LIMIT: usize = 256;
const INODES: usize = 128;
const RUNS: usize = 128;

// More than the single-block catalog can encode. Leave headroom for pinned,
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
            pages: vec![TreePage::default()],
            inodes: vec![InodeSlot::default(); INODES],
            entries: vec![None; 256],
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
    handles: HandleTable<{ OPEN_LIMIT + INODES + 1 }>,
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
    /// Set admission limits for both inspect and reopen. These limits do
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

    pub fn format<D: FreshImage>(
        &mut self,
        device: &mut D,
        id: [u8; 16],
    ) -> Result<(), FileError<D::Error>> {
        let [a, b] = &mut self.banks;
        let storage = FileStorage::<FORMAT_SLOTS> {
            banks: [a.storage(), b.storage()],
            scratch: &mut self.scratch,
            images: (&mut self.images[..FORMAT_SLOTS])
                .try_into()
                .map_err(|_| FileError::InvalidBuffers)?,
            reclaim: &mut self.reclaim,
        };
        FileSystem::format(device, id, storage, &mut self.handles)?;
        Ok(())
    }

    /// Enforce the Linux offset and minimum request limits before replay.
    /// Read-only inspection can still diagnose a portable image outside them.
    pub fn reopen<'d, 'a, D: BlockDevice>(
        &'a mut self,
        device: &'d mut D,
    ) -> Result<FileSystem<'d, 'a, D, MAX_UPDATES>, FileError<D::Error>> {
        let [a, b] = &mut self.banks;
        let storage = FileStorage {
            banks: [a.storage(), b.storage()],
            scratch: &mut self.scratch,
            images: self
                .images
                .as_mut_slice()
                .try_into()
                .map_err(|_| FileError::InvalidBuffers)?,
            reclaim: &mut self.reclaim,
        };
        FileSystem::reopen_with_policy(
            device,
            storage,
            &mut self.handles,
            self.limits,
            |layout, state| layout.capacity() >= 3 && state.max_file_size() <= i64::MAX as u64,
        )
    }
}

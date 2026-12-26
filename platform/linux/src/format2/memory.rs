// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The memory of a mounted group: its limits, and the tables that they size.

use astrafs_core::{
    BLOCK_SIZE, Block,
    format2::{
        Context,
        alloc::{Buffers, Converted, Moved, PlanStorage, Reserved},
        files::FileWork,
        journal::{
            descriptor::{MAX_DATA_CHECK, MAX_IMAGES},
            storage::{self, Damage, Exhausted, Limits, Pages, Record, Reservation, Storage},
            writer::{Held, held_slots},
        },
        opens::OpenInode,
    },
};
use std::{io, time::Duration};

/// Extents that one transaction can free.
const FREED: usize = 128;
/// New data blocks of one transaction. A request of [`MAX_WRITE`] bytes that
/// begins inside a block has 33, and the end of the file can add one.
const DATA: usize = 64;
/// Runs of new blocks in the ledger.
const RUNS: usize = 128;
/// The largest write request.
pub(super) const MAX_WRITE: u32 = 128 * 1024;

/// Limits for each mounted group. Nothing else that a mount holds grows with
/// files, names, open references or the size of the volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MountLimits {
    /// Bytes of cached metadata blocks. 0 turns the cache off.
    pub cache_bytes: u64,
    /// Open files and directories. One more is `ENFILE`.
    pub open_files: usize,
    /// Removed inodes whose attributes stay known while the kernel refers to
    /// them. The oldest goes first.
    pub inode_state: usize,
    /// Metadata blocks that wait in memory for a checkpoint, at least 250.
    /// `None` is what the ring can hold.
    pub pinned_blocks: Option<u32>,
    /// Extents that wait for a commit or a checkpoint before file data can use
    /// them. Raised to the least that every transaction needs.
    pub held_extents: usize,
    /// Threads that serve requests.
    pub threads: usize,
    /// A group without a commit for this long runs a checkpoint, if it has live
    /// transactions. Zero turns that off.
    pub idle_checkpoint: Duration,
    /// Print the counts of each group when it is unmounted.
    pub report: bool,
}

impl Default for MountLimits {
    fn default() -> Self {
        Self {
            cache_bytes: 16 << 20,
            open_files: 4096,
            inode_state: 1024,
            pinned_blocks: None,
            held_extents: 4096,
            threads: 4,
            idle_checkpoint: Duration::from_secs(5),
            report: false,
        }
    }
}

impl MountLimits {
    pub(super) fn check(&self) -> io::Result<()> {
        let fault = if !(1..=1 << 20).contains(&self.open_files) {
            "the limit of open files must be 1 to 1048576"
        } else if self.inode_state > 1 << 20 {
            "the inode state is limited to 1048576 entries"
        } else if self
            .pinned_blocks
            .is_some_and(|n| (n as usize) < MAX_IMAGES)
        {
            "a group needs at least 250 pinned blocks"
        } else if self.held_extents > 1 << 20 {
            "held extents are limited to 1048576"
        } else if !(1..=64).contains(&self.threads) {
            "the number of threads must be 1 to 64"
        } else if self.cache_bytes > 1 << 40 {
            "the metadata cache is limited to 1 TiB"
        } else {
            return Ok(());
        };
        Err(io::Error::new(io::ErrorKind::InvalidInput, fault))
    }
}

/// Pages that come one by one, so that growth never copies.
#[derive(Default)]
pub(super) struct Pool(Vec<Box<Block>>);

impl Pages for Pool {
    fn reserve(&mut self, count: usize) -> Result<(), Exhausted> {
        let more = count.saturating_sub(self.0.len());
        self.0.try_reserve(more).map_err(|_| Exhausted)?;
        self.0.extend((0..more).map(|_| Box::new([0; BLOCK_SIZE])));
        Ok(())
    }
    fn page(&self, index: usize) -> Option<&Block> {
        self.0.get(index).map(|p| &**p)
    }
    fn page_mut(&mut self, index: usize) -> Option<&mut Block> {
        self.0.get_mut(index).map(|p| &mut **p)
    }
}

/// What the journal of one group needs, for the recovery and then the writer.
pub(super) struct JournalMemory {
    pages: Pool,
    records: Vec<Record>,
    damage: Vec<Damage>,
    buffers: Box<storage::Buffers>,
    held: Vec<Held>,
    limits: Limits,
}

impl JournalMemory {
    pub fn new(context: &Context, limits: &MountLimits) -> Self {
        let size = Reservation::for_group(context);
        let least = held_slots(FREED, MAX_DATA_CHECK.into());
        Self {
            pages: Pool::default(),
            records: vec![Record::default(); size.records as usize],
            damage: vec![Damage::default(); size.damage as usize],
            buffers: Box::default(),
            held: vec![Held::default(); limits.held_extents.max(least)],
            limits: Limits::for_group(context),
        }
    }

    /// For a recovery, which needs room for everything that the ring can hold.
    pub fn whole(&mut self) -> Storage<'_, Pool> {
        self.split().0
    }

    /// For the writer. Pages beyond its limit go back.
    pub fn writer(&mut self, limits: &MountLimits) -> (Storage<'_, Pool>, &mut [Held]) {
        if let Some(most) = limits.pinned_blocks {
            self.limits.images = self.limits.images.min(most.into());
        }
        self.pages.0.truncate(self.limits.images as usize);
        self.pages.0.shrink_to_fit();
        self.split()
    }

    fn split(&mut self) -> (Storage<'_, Pool>, &mut [Held]) {
        let storage = Storage {
            pages: &mut self.pages,
            records: &mut self.records,
            damage: &mut self.damage,
            buffers: &mut self.buffers,
            limits: self.limits,
        };
        (storage, &mut self.held)
    }
}

/// What the ledger and the table of open inodes borrow.
pub(super) struct Tables {
    pub buffers: Buffers,
    pub reserved: Vec<Reserved>,
    pub opens: Vec<OpenInode>,
}

impl Tables {
    pub fn new(limits: &MountLimits) -> Self {
        Self {
            buffers: Buffers::default(),
            reserved: vec![Reserved::default(); RUNS],
            // One more for a truncate by name while all others are in use.
            opens: (0..=limits.open_files)
                .map(|_| OpenInode::default())
                .collect(),
        }
    }
}

/// The memory of the one open plan.
pub(super) struct Desk {
    pages: Pool,
    homes: Vec<u64>,
    freed: Vec<(u64, u32)>,
    converted: Vec<Converted>,
    moved: Vec<Moved>,
    pub data: Pool,
    pub table: Vec<(u64, u32)>,
    pub work: Box<FileWork>,
    pub page: Box<Block>,
}

impl Desk {
    pub fn new() -> Self {
        Self {
            pages: Pool::default(),
            homes: vec![0; MAX_IMAGES],
            freed: vec![(0, 0); FREED],
            converted: vec![Converted::default(); FREED],
            moved: vec![Moved::default(); 8],
            data: Pool::default(),
            table: vec![(0, 0); DATA],
            work: Box::default(),
            page: Box::new([0; BLOCK_SIZE]),
        }
    }

    pub fn split(
        &mut self,
    ) -> (
        PlanStorage<'_, Pool>,
        &mut Pool,
        &mut [(u64, u32)],
        &mut FileWork,
    ) {
        let plan = PlanStorage {
            pages: &mut self.pages,
            homes: &mut self.homes,
            freed: &mut self.freed,
            converted: &mut self.converted,
            moved: &mut self.moved,
        };
        (plan, &mut self.data, &mut self.table, &mut self.work)
    }
}

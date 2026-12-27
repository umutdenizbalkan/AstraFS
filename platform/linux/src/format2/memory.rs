// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The memory of a mount: its limits, and the tables that they size.
//!
//! A mount reserves everything here before it touches the first group, and each request
//! can fail. [`RecoveryMemory`] exists once, for the largest group, and only until the
//! last group has recovered. [`GroupMemory`] stays with each group.

use super::{
    disk::Cache,
    engine::ReaderMemory,
    server::Job,
    tables::{Handles, Removed},
};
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
use std::{
    fmt, io,
    ops::{Deref, DerefMut},
    sync::{
        Arc,
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    time::Duration,
};

/// Extents that one transaction can free.
const FREED: usize = 128;
/// New data blocks of one transaction. A request of [`MAX_WRITE`] bytes that
/// begins inside a block has 33, and the end of the file can add one.
pub(super) const DATA: usize = 64;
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

/// Memory that the allocator refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shortage {
    pub what: &'static str,
    pub bytes: u64,
}

impl fmt::Display for Shortage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} bytes for {}", self.bytes, self.what)
    }
}

/// Every reservation of a mount comes through here.
pub(super) fn reserve<T>(v: &mut Vec<T>, more: usize, what: &'static str) -> Result<(), Shortage> {
    let bytes = more.saturating_mul(size_of::<T>()) as u64;
    #[cfg(test)]
    if super::shortages::refuses(what, bytes) {
        return Err(Shortage { what, bytes });
    }
    v.try_reserve_exact(more)
        .map_err(|_| Shortage { what, bytes })
}

pub(super) fn table<T>(
    count: usize,
    what: &'static str,
    value: impl FnMut() -> T,
) -> Result<Vec<T>, Shortage> {
    let mut v = Vec::new();
    reserve(&mut v, count, what)?;
    v.resize_with(count, value);
    Ok(v)
}

/// A box whose allocation can fail. `Box::new` cannot.
pub(super) struct One<T>(Box<[T; 1]>);

impl<T> One<T> {
    pub fn new(what: &'static str, value: impl FnMut() -> T) -> Result<Self, Shortage> {
        let bytes = size_of::<T>() as u64;
        // The length is the capacity, so this only changes the type.
        let made = table(1, what, value)?.try_into();
        made.map(Self).map_err(|_| Shortage { what, bytes })
    }
}

impl<T> Deref for One<T> {
    type Target = T;
    fn deref(&self) -> &T {
        let [value] = &*self.0;
        value
    }
}

impl<T> DerefMut for One<T> {
    fn deref_mut(&mut self) -> &mut T {
        let [value] = &mut *self.0;
        value
    }
}

/// Pages that come one by one, so that growth never copies.
#[derive(Default)]
pub(super) struct Pool(Vec<One<Block>>);

impl Pages for Pool {
    fn reserve(&mut self, count: usize) -> Result<(), Exhausted> {
        let more = count.saturating_sub(self.0.len());
        if more > self.0.capacity() - self.0.len() {
            // At least twice as many, so that the list is seldom copied.
            let grown = more.max(self.0.len()).max(4);
            reserve(&mut self.0, grown, "a list of pages").map_err(|_| Exhausted)?;
        }
        for _ in 0..more {
            let page = One::new("a metadata page", || [0; BLOCK_SIZE]);
            self.0.push(page.map_err(|_| Exhausted)?);
        }
        Ok(())
    }
    fn page(&self, index: usize) -> Option<&Block> {
        self.0.get(index).map(|p| &**p)
    }
    fn page_mut(&mut self, index: usize) -> Option<&mut Block> {
        self.0.get_mut(index).map(|p| &mut **p)
    }
}

/// The pages of a recovery: one block of memory with its full size from the start. A
/// page is first written when a scan asks for it.
struct Images(Vec<Block>);

impl Pages for Images {
    fn reserve(&mut self, count: usize) -> Result<(), Exhausted> {
        if count <= self.0.len() {
            return Ok(());
        }
        #[cfg(test)]
        if super::shortages::refuses(GROWTH, 0) {
            return Err(Exhausted);
        }
        // This never allocates.
        if count > self.0.capacity() {
            return Err(Exhausted);
        }
        self.0.resize(count, [0; BLOCK_SIZE]);
        Ok(())
    }
    fn page(&self, index: usize) -> Option<&Block> {
        self.0.get(index)
    }
    fn page_mut(&mut self, index: usize) -> Option<&mut Block> {
        self.0.get_mut(index)
    }
}

/// The name of the one step of [`Images`] that is no reservation.
#[cfg(test)]
pub(super) const GROWTH: &str = "the next images of a scan";

/// The fixed reservation of `doc/format2-journal.md`, once for all groups of a mount.
pub(super) struct RecoveryMemory {
    images: Images,
    records: Vec<Record>,
    damage: Vec<Damage>,
    buffers: One<storage::Buffers>,
}

impl RecoveryMemory {
    /// For the largest of these groups. They recover one at a time.
    pub fn new(contexts: &[Context]) -> Result<Self, Shortage> {
        let most = |part: fn(&Reservation) -> u64| {
            let sizes = contexts.iter().map(Reservation::for_group);
            sizes.map(|size| part(&size)).max().unwrap_or(0) as usize
        };
        let mut images = Vec::new();
        reserve(&mut images, most(|s| s.pages), "the images of a recovery")?;
        Ok(Self {
            images: Images(images),
            records: table(most(|s| s.records), "recovery records", Record::default)?,
            damage: table(most(|s| s.damage), "damage records", Damage::default)?,
            buffers: One::new("recovery buffers", storage::Buffers::default)?,
        })
    }

    /// For the recovery of this group, within its own limits.
    pub fn storage(&mut self, context: &Context) -> Storage<'_, impl Pages> {
        Storage {
            pages: &mut self.images,
            records: &mut self.records,
            damage: &mut self.damage,
            buffers: &mut self.buffers,
            limits: Limits::for_group(context),
        }
    }

    /// The real capacities in bytes: images, records, damage, fixed buffers.
    #[cfg(test)]
    pub fn capacities(&self) -> [usize; 4] {
        [
            bytes(&self.images.0),
            bytes(&self.records),
            bytes(&self.damage),
            size_of::<storage::Buffers>(),
        ]
    }

    /// Bytes of the images that a scan has asked for so far.
    #[cfg(test)]
    pub fn used(&self) -> usize {
        self.images.0.len() * BLOCK_SIZE
    }
}

#[cfg(test)]
fn bytes<T>(v: &Vec<T>) -> usize {
    v.capacity() * size_of::<T>()
}

/// What the writer of one group needs. Its pages come with the commits that pin them.
pub(super) struct WriterMemory {
    pages: Pool,
    records: Vec<Record>,
    buffers: One<storage::Buffers>,
    held: Vec<Held>,
    limits: Limits,
}

impl WriterMemory {
    fn new(context: &Context, limits: &MountLimits) -> Result<Self, Shortage> {
        let least = held_slots(FREED, MAX_DATA_CHECK.into());
        let mut own = Limits::for_group(context);
        if let Some(most) = limits.pinned_blocks {
            own.images = own.images.min(most.into());
        }
        // One for each ring block, whatever the mixture of images and transactions.
        let records = Reservation::for_group(context).records as usize;
        Ok(Self {
            pages: Pool::default(),
            records: table(records, "writer records", Record::default)?,
            buffers: One::new("writer buffers", storage::Buffers::default)?,
            held: table(
                limits.held_extents.max(least),
                "held extents",
                Held::default,
            )?,
            limits: own,
        })
    }

    pub fn split(&mut self) -> (Storage<'_, Pool>, &mut [Held]) {
        let storage = Storage {
            pages: &mut self.pages,
            records: &mut self.records,
            // Only a scan finds damage.
            damage: &mut [],
            buffers: &mut self.buffers,
            limits: self.limits,
        };
        (storage, &mut self.held)
    }
}

/// Everything that one mounted group keeps.
pub(super) struct GroupMemory {
    pub writer: WriterMemory,
    pub tables: Tables,
    /// These move into the running group.
    pub parts: Option<Parts>,
}

pub(super) struct Parts {
    pub cache: Arc<Cache>,
    pub desk: Desk,
    pub handles: Handles,
    pub removed: Removed,
    /// One for each thread.
    pub readers: Vec<ReaderMemory>,
    /// See [`SESSION`].
    pub room: Vec<u8>,
    /// From the FUSE callbacks to the threads.
    pub jobs: (SyncSender<Job>, Receiver<Job>),
}

/// The FUSE library allocates a buffer of this size for each session, and ends the process
/// if it cannot. The mount holds as much from before the first recovery until right before
/// the library asks, so that a shortage shows before anything is written. This makes the
/// request likely to succeed. It cannot make it certain: between the two moments the
/// memory belongs to nobody. The last part is for the small requests around it.
pub(super) const SESSION: usize = (16 << 20) + 4096 + (64 << 10);

impl GroupMemory {
    pub fn new(context: &Context, limits: &MountLimits) -> Result<Self, Shortage> {
        let mut readers = Vec::new();
        reserve(&mut readers, limits.threads, "the threads")?;
        for _ in 0..limits.threads {
            readers.push(ReaderMemory::new()?);
        }
        let mut room = Vec::new();
        reserve(&mut room, SESSION, "a FUSE session")?;
        Ok(Self {
            writer: WriterMemory::new(context, limits)?,
            tables: Tables::new(limits)?,
            parts: Some(Parts {
                cache: Arc::new(Cache::new(limits.cache_bytes)?),
                desk: Desk::new()?,
                handles: Handles::new(limits.open_files)?,
                removed: Removed::new(limits.inode_state)?,
                readers,
                room,
                // A few hundred bytes that the standard library takes without a way to fail.
                jobs: sync_channel(0),
            }),
        })
    }

    /// The real capacities in bytes: records, fixed buffers, held extents and tables of
    /// the writer, and its pages with their pointers.
    #[cfg(test)]
    pub fn writer_capacities(&self) -> [usize; 5] {
        let w = &self.writer;
        [
            bytes(&w.records),
            size_of::<storage::Buffers>(),
            bytes(&w.held),
            size_of::<Buffers>() + bytes(&self.tables.reserved) + bytes(&self.tables.opens),
            bytes(&w.pages.0) + w.pages.0.len() * BLOCK_SIZE,
        ]
    }
}

/// What the ledger and the table of open inodes borrow.
pub(super) struct Tables {
    pub buffers: One<Buffers>,
    pub reserved: Vec<Reserved>,
    pub opens: Vec<OpenInode>,
}

impl Tables {
    fn new(limits: &MountLimits) -> Result<Self, Shortage> {
        Ok(Self {
            buffers: One::new("ledger buffers", Buffers::default)?,
            reserved: table(RUNS, "the ledger", Reserved::default)?,
            // One more for a truncate by name while all others are in use.
            opens: table(limits.open_files + 1, "open files", OpenInode::default)?,
        })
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
    pub work: One<FileWork>,
    pub page: One<Block>,
}

impl Desk {
    fn new() -> Result<Self, Shortage> {
        Ok(Self {
            pages: Pool::default(),
            homes: table(MAX_IMAGES, "a plan", u64::default)?,
            freed: table(FREED, "a plan", Default::default)?,
            converted: table(FREED, "a plan", Converted::default)?,
            moved: table(8, "a plan", Moved::default)?,
            data: Pool::default(),
            table: table(DATA, "a plan", Default::default)?,
            work: One::new("file work", FileWork::default)?,
            page: One::new("file work", || [0; BLOCK_SIZE])?,
        })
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

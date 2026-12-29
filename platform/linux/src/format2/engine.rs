// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One mounted group: the operations of format 2, each committed before it
//! returns.
//!
//! One lock guards the group. Requests that only read share it, and run beside
//! each other. A change holds it alone until its commit has returned. It waits
//! for no reclamation: a step of that is a transaction of its own, and the lock is
//! free between two of them.

use super::{
    attributes::{Creator, Wish, attributes, timestamp},
    disk::Disk,
    memory::{DATA, Desk, MAX_WRITE, MountLimits, One, Pool, Shortage, reserve},
    report::{self, Failures, Say},
    tables::{Handles, Open, Removed},
};
use astrafs_core::{
    BLOCK_SIZE, Block, ReadBlocks,
    format2::{
        Context,
        alloc::{Allocator, Need, Plan, PlanError},
        files::{Files, Truncated},
        inode::{FileType as Kind, InodeRecord, Timestamp},
        journal::{
            storage::Resource,
            writer::{Checkpoint, Clean, CommitOrder, GroupWriter, WriteError},
        },
        mutate::Workspace,
        names::{
            BadName, BadTarget, InodeId, NameError, NamedInode, inode, lookup_name, read_directory,
        },
        namespace::{Namespace, NewInode, Renamed},
        opens::{Handle, Opens},
        query::{FileData, FileError, OpenFile, read_whole},
        reclaim::{Reclaimed, Reclaimer},
        symlink::read_link,
        view::{Counts, View},
    },
};
use fuser::{FileAttr, FileType};
use nix::libc;
use std::{
    io, mem,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

#[cfg(test)]
mod replies;
#[cfg(test)]
mod study;

pub(super) type Result<T> = std::result::Result<T, i32>;
type Failure = FileError<io::Error>;
type Tools<'n, 'a, 'd> = Files<'n, 'a, 'a, 'a, 'd, Disk, Pool, Pool>;

/// Checkpoints that one operation can ask for. The second is a repetition that
/// the core excludes.
const CHECKPOINTS: usize = 4;
/// The longest time that reclamation waits for other requests before its next
/// step.
const PATIENCE: Duration = Duration::from_millis(5);

/// The pause of the background thread after a refused allocation.
const SHORT: Duration = Duration::from_secs(1);
/// An unused place in the list of file blocks.
static NO_DATA: Block = [0; BLOCK_SIZE];

/// Why an operation has not happened yet.
enum Stop {
    /// No free block. Reclamation or a checkpoint may help.
    Space,
    /// An earlier truncate of this inode has to end first.
    Pending(u64),
    Errno(i32),
}

impl From<i32> for Stop {
    fn from(code: i32) -> Self {
        Self::Errno(code)
    }
}

/// The verdict on a failure of the core.
enum Verdict {
    Checkpoint,
    /// A work limit ended the search. The next call goes on.
    Again,
    Stop(Stop),
}

fn judge(error: &Failure) -> Verdict {
    let code = match error {
        FileError::Inode(NameError::Plan(error)) => match error {
            PlanError::CheckpointRequired(_) => return Verdict::Checkpoint,
            PlanError::Budget { .. } => return Verdict::Again,
            PlanError::NoSpace { .. } | PlanError::Exhausted | PlanError::Fragmented { .. } => {
                return Verdict::Stop(Stop::Space);
            }
            // The allocator refused a page. Nothing was issued, and the group goes on.
            PlanError::Resource(e) | PlanError::Write(WriteError::Resource(e))
                if e.resource == Resource::Pages =>
            {
                libc::ENOMEM
            }
            _ => libc::EIO,
        },
        FileError::Inode(error) => name_errno(error),
        FileError::Pending { inode } => return Verdict::Stop(Stop::Pending(*inode)),
        FileError::NotRegular | FileError::Range => libc::EINVAL,
        FileError::TooLarge => libc::EFBIG,
        // `Chunk` is `EIO` by the decision of 2026-12-25.
        FileError::Damaged { .. } | FileError::Unread { .. } | FileError::Chunk { .. } => libc::EIO,
    };
    Verdict::Stop(Stop::Errno(code))
}

fn name_errno<E>(error: &NameError<E>) -> i32 {
    match error {
        NameError::View(_) | NameError::Plan(_) => libc::EIO,
        NameError::Name(BadName::TooLong) | NameError::Target(BadTarget::TooLong) => {
            libc::ENAMETOOLONG
        }
        NameError::Target(BadTarget::Empty) | NameError::NotFound => libc::ENOENT,
        NameError::Name(_)
        | NameError::Target(BadTarget::Nul)
        | NameError::Attributes
        | NameError::Cycle => libc::EINVAL,
        NameError::Exists => libc::EEXIST,
        NameError::NotDirectory => libc::ENOTDIR,
        NameError::IsDirectory => libc::EISDIR,
        NameError::NotEmpty => libc::ENOTEMPTY,
        NameError::Root => libc::EBUSY,
        NameError::CrossGroup => libc::EXDEV,
        NameError::Links => libc::EMLINK,
        NameError::BucketFull | NameError::Height | NameError::InodeNumbers => libc::ENOSPC,
        NameError::TooManyOpen => libc::ENFILE,
    }
}

/// Count each request that failed at a block, repetitions too, and name each place once.
fn tell(group: u32, keeper: &Mutex<Keeper>, error: &Failure) {
    let mut keeper = lock(keeper);
    let say = keeper.failures.note(error);
    if say == Say::Nothing {
        return;
    }
    keeper.stats.failed_blocks += 1;
    drop(keeper);
    if say != Say::Known {
        report::print(|out| report::failure(out, group, &say, error));
    }
}

fn now() -> Result<Timestamp> {
    timestamp(SystemTime::now())
}

/// What the kernel gets for a name: the attributes, and the generation of the inode. The
/// number and the generation together never mean another inode.
pub(super) struct Entry {
    pub attr: FileAttr,
    pub generation: u64,
}

fn entry(record: &InodeRecord) -> Result<Entry> {
    Ok(Entry {
        attr: attributes(record)?,
        generation: record.generation,
    })
}

/// The work space of one thread for requests that only read.
pub(super) struct Reader {
    disk: Disk,
    work: One<Workspace>,
    page: One<Block>,
    pub out: Vec<u8>,
}

/// The memory of a [`Reader`].
pub(super) struct ReaderMemory {
    work: One<Workspace>,
    page: One<Block>,
    out: Vec<u8>,
}

impl ReaderMemory {
    pub fn new() -> std::result::Result<Self, Shortage> {
        let mut out = Vec::new();
        reserve(&mut out, MAX_WRITE as usize, "the threads")?;
        Ok(Self {
            work: One::new("the threads", Workspace::new)?,
            page: One::new("the threads", || [0; BLOCK_SIZE])?,
            out,
        })
    }
}

/// Everything behind the lock.
struct State<'a> {
    context: Context,
    disk: Disk,
    writer: GroupWriter<'a, 'a, Pool>,
    ledger: Allocator<'a>,
    opens: Opens<'a>,
    desk: Desk,
    reclaimer: Reclaimer,
    order: CommitOrder,
    handles: Handles,
    removed: Removed,
}

/// The parts of one plan, for an operation.
struct Step<'n, 'p, 'a, 'd> {
    files: Tools<'n, 'a, 'd>,
    plan: Plan<'p, Pool>,
    opens: &'n mut Opens<'a>,
}

/// A plan whose commit has just succeeded, before it ends.
struct Committed<'n, 'p, 'a> {
    writer: &'n GroupWriter<'a, 'a, Pool>,
    plan: &'n Plan<'p, Pool>,
    opens: &'n mut Opens<'a>,
}

impl<'a> Step<'_, '_, 'a, '_> {
    /// The operations on names, with the open references that keep an inode.
    fn names<R>(
        &mut self,
        f: impl FnOnce(
            &mut Namespace<'_, 'a, 'a, 'a, Disk, Pool>,
            &mut Plan<'_, Pool>,
        ) -> std::result::Result<R, NameError<io::Error>>,
    ) -> std::result::Result<R, Failure> {
        let opens = &*self.opens;
        let mut names = Namespace {
            device: &mut *self.files.device,
            writer: self.files.writer,
            ledger: &mut *self.files.ledger,
            work: self.files.work.names(),
            is_open: &|number| opens.is_open(number),
            counts: Counts::default(),
        };
        f(&mut names, &mut self.plan).map_err(FileError::Inode)
    }
}

/// Counts of a mounted group, for tests and measurements.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MountStats {
    pub commits: u64,
    pub checkpoints: u64,
    pub idle_checkpoints: u64,
    pub reclaim_steps: u64,
    /// Blocks written by commits and by checkpoints, and their flushes.
    pub commit_writes: u64,
    pub commit_flushes: u64,
    pub checkpoint_writes: u64,
    pub checkpoint_flushes: u64,
    /// Requests, and steps of the server itself, that failed at a damaged or unreadable
    /// block. Not places: a repetition at the same place counts again, also when no line
    /// names it any more.
    pub failed_blocks: u64,
}

/// What the background thread needs to know. Never held across I/O.
struct Keeper {
    stats: MountStats,
    failures: Failures,
    /// Transactions since the last checkpoint, and the time of the last commit.
    live: bool,
    last_commit: Instant,
    /// Reclamation may have something to do.
    reclaim: bool,
    stop: bool,
}

/// Between two portions of a count. A woken thread needs less to take the lock.
const PAUSE: std::time::Duration = std::time::Duration::from_micros(200);

pub(super) struct Engine<'a> {
    state: RwLock<State<'a>>,
    /// Everyone passes here first, so that readers and writers get their turns.
    gate: Mutex<()>,
    keeper: Mutex<Keeper>,
    wake: Condvar,
    /// Requests that wait for the lock or hold it.
    busy: AtomicUsize,
    disk: Disk,
    idle: Duration,
    pub group: u32,
    /// Removed inodes that are still known. Without any, a `forget` is no work.
    pub removed: Arc<AtomicUsize>,
}

struct Busy<'e>(&'e AtomicUsize);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn handle_of(handles: &Handles, fh: u64, ino: u64) -> Result<&Handle> {
    match handles.get(fh) {
        Some(Open::Inode(handle)) if handle.id().number == ino => Ok(handle),
        _ => Err(libc::EBADF),
    }
}

impl<'a> State<'a> {
    const fn id(&self, number: u64) -> InodeId {
        InodeId {
            group: self.context.group.id(),
            number,
        }
    }

    fn healthy(&self) -> Result<()> {
        if self.writer.is_stopped() || self.disk.requires_reopen() {
            return Err(libc::EIO);
        }
        Ok(())
    }

    fn checkpoint(&mut self, keeper: &Mutex<Keeper>) -> Result<Checkpoint> {
        let result = self.writer.checkpoint(&mut self.disk, Clean::Never);
        let done = result.map_err(|error| {
            eprintln!(
                "astrafs: group {}: the checkpoint failed, no more writes: {error:?}",
                self.context.group.id()
            );
            libc::EIO
        })?;
        let mut keeper = lock(keeper);
        keeper.live = false;
        if done.transactions != 0 {
            keeper.stats.checkpoints += 1;
            keeper.stats.checkpoint_writes += done.traffic.writes;
            keeper.stats.checkpoint_flushes += done.traffic.flushes;
        }
        Ok(done)
    }

    /// Run `f` in a plan and commit it. Every checkpoint that this needs happens
    /// here.
    ///
    /// The value comes from the attempt that has been committed. A reply to the kernel is
    /// made in `f`, from the record that the plan stores. After the commit nothing may
    /// fail any more: the change is durable, and an error would deny it.
    fn transact<R>(
        &mut self,
        keeper: &Mutex<Keeper>,
        f: impl FnMut(&mut Step<'_, '_, 'a, '_>) -> std::result::Result<R, Failure>,
    ) -> std::result::Result<R, Stop> {
        self.transact_then(keeper, f, |_, value| value)
    }

    /// The same, with `then` for the one attempt that has been committed, while its plan is
    /// still there. A plan without a change is not committed, and `then` cannot tell.
    fn transact_then<T, R>(
        &mut self,
        keeper: &Mutex<Keeper>,
        mut f: impl FnMut(&mut Step<'_, '_, 'a, '_>) -> std::result::Result<T, Failure>,
        mut then: impl FnMut(Committed<'_, '_, 'a>, T) -> R,
    ) -> std::result::Result<R, Stop> {
        self.healthy()?;
        if self.writer.checkpoint_due().is_some() {
            self.checkpoint(keeper)?;
        }
        let mut checkpoints = 0;
        loop {
            match self.attempt(keeper, &mut f, &mut then) {
                Ok(value) => return Ok(value),
                Err(error) => {
                    tell(self.context.group.id(), keeper, &error);
                    if self.healthy().is_err() {
                        eprintln!(
                            "astrafs: group {}: no more writes: {error:?}",
                            self.context.group.id()
                        );
                    }
                    match judge(&error) {
                        Verdict::Checkpoint if checkpoints < CHECKPOINTS => {
                            checkpoints += 1;
                            self.checkpoint(keeper)?;
                        }
                        Verdict::Checkpoint => return Err(libc::EIO.into()),
                        Verdict::Again => {}
                        Verdict::Stop(stop) => return Err(stop),
                    }
                }
            }
        }
    }

    fn attempt<T, R>(
        &mut self,
        keeper: &Mutex<Keeper>,
        f: &mut impl FnMut(&mut Step<'_, '_, 'a, '_>) -> std::result::Result<T, Failure>,
        then: &mut impl FnMut(Committed<'_, '_, 'a>, T) -> R,
    ) -> std::result::Result<R, Failure> {
        let (storage, pages, table, work) = self.desk.split();
        let plan = self
            .ledger
            .begin(&mut self.disk, &self.writer, storage, &Need::default())
            .map_err(FileError::from)?;
        let mut data = FileData::new(pages, table);
        let mut step = Step {
            files: Files {
                device: &mut self.disk,
                writer: &self.writer,
                ledger: &mut self.ledger,
                work,
                data: &mut data,
                order: self.order,
                counts: Counts::default(),
            },
            plan,
            opens: &mut self.opens,
        };
        let result = f(&mut step);
        let mut plan = step.plan;
        let result = result.and_then(|value| {
            if plan.images() == 0 {
                return Ok(value);
            }
            // As many as the table of the file data has places.
            let mut blocks = [(0, &NO_DATA); DATA];
            let mut count = 0;
            for (slot, block) in blocks.iter_mut().zip(data.blocks()) {
                *slot = block;
                count += 1;
            }
            let done = self
                .ledger
                .commit(
                    &mut self.disk,
                    &mut self.writer,
                    &mut plan,
                    &blocks[..count],
                    self.order,
                )
                .map_err(FileError::from)?;
            let mut keeper = lock(keeper);
            keeper.live = true;
            keeper.last_commit = Instant::now();
            keeper.stats.commits += 1;
            keeper.stats.commit_writes += done.traffic.writes;
            keeper.stats.commit_flushes += done.traffic.flushes;
            Ok(value)
        });
        let result = result.map(|value| {
            let done = Committed {
                writer: &self.writer,
                plan: &plan,
                opens: &mut self.opens,
            };
            then(done, value)
        });
        self.ledger.abort(plan);
        self.opens.settle();
        result
    }

    /// One step of reclamation. `None` if there is nothing to do.
    fn reclaim(&mut self, keeper: &Mutex<Keeper>) -> std::result::Result<bool, Stop> {
        let mut reclaimer = self.reclaimer;
        let done = self.transact(keeper, |step| {
            step.files
                .reclaim(&mut step.plan, step.opens, &mut reclaimer)
        })?;
        self.reclaimer = reclaimer;
        lock(keeper).stats.reclaim_steps +=
            u64::from(!matches!(done, Reclaimed::Idle | Reclaimed::Passed));
        Ok(done != Reclaimed::Idle)
    }

    /// After a refusal for want of space: do one thing that can free some. False
    /// if nothing is left.
    fn make_space(&mut self, keeper: &Mutex<Keeper>) -> std::result::Result<bool, Stop> {
        if self.reclaim(keeper)? {
            return Ok(true);
        }
        if self.writer.ring_used() == 0 {
            return Ok(false);
        }
        self.checkpoint(keeper)?;
        Ok(true)
    }

    fn view(&mut self) -> (View<'_, Disk>, &mut Workspace, &mut Block) {
        let view = View::new(&mut self.disk, &self.writer);
        (view, self.desk.work.names(), &mut self.desk.page)
    }

    /// What the mount shows with `free` blocks in this state.
    fn space(&self, reader: &mut Reader, free: u64) -> Result<Space> {
        let mut view = View::new(&mut reader.disk, &self.writer);
        let anchor = view.anchor(&mut reader.page).map_err(|_| libc::EIO)?;
        let group = &self.context.group;
        Ok(Space {
            blocks: group.end() - group.data_start(),
            free,
            available: free.saturating_sub(anchor.reserve_blocks),
            inodes: anchor.inodes,
        })
    }

    fn record(&mut self, number: u64) -> Result<Option<InodeRecord>> {
        let (mut view, _, page) = self.view();
        inode(&mut view, number, page).map_err(|e| name_errno(&e))
    }

    /// The answer to a change has the attributes of the inode. If they cannot be shown, say
    /// so before the change: no change makes one that can be shown into one that cannot.
    /// Whether there is such an inode is for the change to find out.
    fn can_show(&mut self, number: u64) -> Result<()> {
        self.record(number)?
            .map_or(Ok(()), |r| attributes(&r).map(drop))
    }

    fn show(&self, number: u64, found: Option<InodeRecord>) -> Result<FileAttr> {
        match found {
            Some(record) if record.links != 0 || self.opens.is_open(number) => attributes(&record),
            _ => self.removed.get(number).copied().ok_or(libc::ESTALE),
        }
    }

    /// Whether the kernel can have a reference to what `name` leads to, and the
    /// attributes before it goes.
    fn named(&mut self, parent: InodeId, name: &[u8]) -> Result<Option<InodeRecord>> {
        let (mut view, work, _) = self.view();
        let found = lookup_name(&mut view, parent.number, name, work);
        let found: Option<NamedInode> = match found {
            Ok(found) => found,
            // The operation itself reports it.
            Err(NameError::View(_)) => return Err(libc::EIO),
            Err(_) => None,
        };
        Ok(found.map(|(_, record)| record))
    }

    /// A name of `record` is gone. If it was the last one, remember the inode, or let
    /// reclamation have it.
    fn unnamed(&mut self, record: &InodeRecord, now: Timestamp, keeper: &Mutex<Keeper>) {
        let is_dir = record.file_type() == Some(Kind::Directory);
        if !is_dir && record.links > 1 {
            return;
        }
        // An open file keeps its inode. A directory loses it with its name.
        if !is_dir && self.opens.is_open(record.number) {
            return;
        }
        // Its last change was this one. An inode that cannot be shown is not kept.
        let last = InodeRecord {
            ctime: now,
            ..*record
        };
        if let Ok(attr) = attributes(&last) {
            self.removed.add(attr);
        }
        if record.blocks != 0 {
            self.reclaimer.wake();
            lock(keeper).reclaim = true;
        }
    }

    /// Without [`Self::room`] before it, this can still fail. The reference then goes back.
    fn add_handle(&mut self, open: Open, keeper: &Mutex<Keeper>) -> Result<u64> {
        self.handles.add(open).map_err(|open| {
            if let Open::Inode(handle) = open {
                self.close(handle, keeper);
            }
            libc::ENFILE
        })
    }

    fn room(&self) -> Result<()> {
        if self.handles.is_full() {
            return Err(libc::ENFILE);
        }
        Ok(())
    }

    fn open(&mut self, number: u64) -> Result<Handle> {
        let id = self.id(number);
        let mut view = View::new(&mut self.disk, &self.writer);
        self.opens
            .open(&mut view, id, &mut self.desk.page)
            .map_err(|e| match e {
                NameError::NotFound => libc::ESTALE,
                e => name_errno(&e),
            })
    }

    /// Give a reference back. Its inode may now go.
    fn close(&mut self, handle: Handle, keeper: &Mutex<Keeper>) {
        let number = handle.id().number;
        if !self.opens.close(handle) {
            return;
        }
        let (mut view, _, page) = self.view();
        let record = inode(&mut view, number, page);
        if let Ok(Some(record)) = record
            && record.links == 0
        {
            if let Ok(attr) = attributes(&record) {
                self.removed.add(attr);
            }
            self.reclaimer.wake();
            lock(keeper).reclaim = true;
        }
    }
    /// A transaction on the file of the open reference `fh`.
    fn on_file<R>(
        &mut self,
        number: u64,
        fh: u64,
        keeper: &Mutex<Keeper>,
        mut f: impl FnMut(
            &mut Tools<'_, 'a, '_>,
            &mut Plan<'_, Pool>,
            &mut OpenFile,
        ) -> std::result::Result<R, Failure>,
    ) -> std::result::Result<R, Stop> {
        handle_of(&self.handles, fh, number)?;
        // Out of its place for this one call. Nobody else can look now.
        let Some(place) = self.handles.get_mut(fh) else {
            return Err(libc::EBADF.into());
        };
        let open = mem::replace(place, Open::Nothing);
        let result = match &open {
            Open::Inode(handle) => self.transact(keeper, |step| {
                let file = step.opens.file(handle);
                let file = file.ok_or(FileError::Inode(NameError::NotFound))?;
                f(&mut step.files, &mut step.plan, file)
            }),
            Open::Nothing => Err(libc::EBADF.into()),
        };
        if let Some(place) = self.handles.get_mut(fh) {
            *place = open;
        }
        result
    }
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Counters and flags. No panic can leave them half done.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What one mount shows of its space.
pub(super) struct Space {
    pub blocks: u64,
    pub free: u64,
    pub available: u64,
    pub inodes: u64,
}

impl<'a> Engine<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        context: Context,
        disk: Disk,
        writer: GroupWriter<'a, 'a, Pool>,
        ledger: Allocator<'a>,
        opens: Opens<'a>,
        desk: Desk,
        handles: Handles,
        removed: Removed,
        limits: &MountLimits,
    ) -> Self {
        let order = if context.features.data_check() {
            CommitOrder::DataCheck
        } else {
            CommitOrder::TwoFlush
        };
        let reader = disk.share();
        let count = Arc::clone(&removed.count);
        Self {
            group: context.group.id(),
            state: RwLock::new(State {
                context,
                disk,
                writer,
                ledger,
                opens,
                desk,
                reclaimer: Reclaimer::new(),
                order,
                handles,
                removed,
            }),
            gate: Mutex::new(()),
            keeper: Mutex::new(Keeper {
                stats: MountStats::default(),
                failures: Failures::new(),
                live: false,
                last_commit: Instant::now(),
                // A mount goes on with what an earlier one has left.
                reclaim: true,
                stop: false,
            }),
            wake: Condvar::new(),
            busy: AtomicUsize::new(0),
            disk: reader,
            idle: limits.idle_checkpoint,
            removed: count,
        }
    }

    pub fn reader(&self, memory: ReaderMemory) -> Reader {
        let ReaderMemory { work, page, out } = memory;
        Reader {
            disk: self.disk.share(),
            work,
            page,
            out,
        }
    }

    /// See [`Handles::aged`]. Only while nothing is open.
    #[cfg(test)]
    pub fn age(&self, limit: usize, left: &[u64]) {
        self.alone().unwrap().handles = Handles::aged(limit, left);
    }

    pub fn stats(&self) -> MountStats {
        lock(&self.keeper).stats
    }

    fn enter(&self) -> Busy<'_> {
        self.busy.fetch_add(1, Ordering::Relaxed);
        Busy(&self.busy)
    }

    // A panic with the lock held poisons it, and every later request fails.
    fn shared(&self) -> Result<RwLockReadGuard<'_, State<'a>>> {
        #[cfg(test)]
        let _wait = study::Wait::begin();
        let _turn = self.gate.lock().map_err(|_| libc::EIO)?;
        self.state.read().map_err(|_| libc::EIO)
    }

    fn alone(&self) -> Result<RwLockWriteGuard<'_, State<'a>>> {
        #[cfg(test)]
        let _wait = study::Wait::begin();
        let _turn = self.gate.lock().map_err(|_| libc::EIO)?;
        self.state.write().map_err(|_| libc::EIO)
    }

    /// Run a change to its end: with the reclamation that it waits for, and with
    /// all that can make space. The lock is free between two steps.
    fn change<R>(
        &self,
        mut f: impl FnMut(&mut State<'a>, &Mutex<Keeper>) -> std::result::Result<R, Stop>,
    ) -> Result<R> {
        let _busy = self.enter();
        let result = loop {
            let mut state = self.alone()?;
            match f(&mut state, &self.keeper) {
                Ok(value) => break Ok(value),
                Err(Stop::Errno(code)) => break Err(code),
                Err(Stop::Space) => match state.make_space(&self.keeper) {
                    Ok(true) => {}
                    Ok(false) => break Err(libc::ENOSPC),
                    Err(Stop::Errno(code)) => break Err(code),
                    // Reclamation takes no new block and waits for nothing.
                    Err(Stop::Space | Stop::Pending(_)) => break Err(libc::EIO),
                },
                Err(Stop::Pending(number)) => {
                    let step = state.transact(&self.keeper, |step| {
                        step.files.reclaim_inode(&mut step.plan, step.opens, number)
                    });
                    match step {
                        // Nothing to do and still pending is no state of a group.
                        Ok(Reclaimed::Passed | Reclaimed::Idle) => break Err(libc::EIO),
                        Ok(_) => {}
                        Err(Stop::Errno(code)) => break Err(code),
                        Err(_) => break Err(libc::EIO),
                    }
                }
            }
        };
        let keeper = lock(&self.keeper);
        if keeper.live || keeper.reclaim {
            self.wake.notify_one();
        }
        result
    }

    // Requests that only read.

    /// The error for the kernel. It has no place for the block, so the log names that.
    fn failed(&self, error: impl Into<Failure>) -> i32 {
        let error = error.into();
        tell(self.group, &self.keeper, &error);
        match judge(&error) {
            Verdict::Stop(Stop::Errno(code)) => code,
            _ => libc::EIO,
        }
    }

    pub fn lookup(&self, reader: &mut Reader, parent: u64, name: &[u8]) -> Result<Entry> {
        let _busy = self.enter();
        let state = self.shared()?;
        let mut view = View::new(&mut reader.disk, &state.writer);
        let found = lookup_name(&mut view, parent, name, &mut reader.work);
        match found.map_err(|e| self.failed(e))? {
            Some((_, record)) => entry(&record),
            None => Err(libc::ENOENT),
        }
    }

    pub fn getattr(&self, reader: &mut Reader, number: u64) -> Result<FileAttr> {
        let _busy = self.enter();
        let state = self.shared()?;
        let mut view = View::new(&mut reader.disk, &state.writer);
        let found = inode(&mut view, number, &mut reader.page).map_err(|e| self.failed(e))?;
        state.show(number, found)
    }

    pub fn readlink<'r>(&self, reader: &'r mut Reader, number: u64) -> Result<&'r [u8]> {
        let _busy = self.enter();
        let state = self.shared()?;
        let mut view = View::new(&mut reader.disk, &state.writer);
        reader.out.resize(BLOCK_SIZE, 0);
        let file = OpenFile::new(state.id(number));
        let staged = None::<&FileData<'_, Pool>>;
        let length = read_link(&mut view, staged, &file, &mut reader.out, &mut reader.work);
        let length = length.map_err(|e| self.failed(e))?;
        Ok(&reader.out[..length])
    }

    /// Fewer bytes than `size` only at the end of the file. The kernel takes a
    /// short answer for that end and fills its pages with zeros, so a block that
    /// cannot be read fails the whole request. The kernel then asks again page by
    /// page, and the sound ones arrive.
    pub fn read<'r>(
        &self,
        reader: &'r mut Reader,
        number: u64,
        fh: u64,
        offset: u64,
        size: usize,
    ) -> Result<&'r [u8]> {
        let _busy = self.enter();
        let state = self.shared()?;
        let handle = handle_of(&state.handles, fh, number)?;
        let file = state.opens.get(handle).ok_or(libc::EBADF)?;
        let mut view = View::new(&mut reader.disk, &state.writer);
        reader.out.resize(size, 0);
        let staged = None::<&FileData<'_, Pool>>;
        let out = &mut reader.out[..];
        let length = read_whole(&mut view, staged, file, offset, out, &mut reader.work);
        let length = length.map_err(|e| self.failed(e))?;
        Ok(&reader.out[..length])
    }

    /// Lines of a directory from `cookie` on, until `visit` takes no more.
    pub fn readdir(
        &self,
        reader: &mut Reader,
        number: u64,
        fh: u64,
        cookie: u64,
        mut visit: impl FnMut(u64, FileType, &[u8], u64) -> bool,
    ) -> Result<()> {
        let _busy = self.enter();
        let state = self.shared()?;
        match state.handles.get(fh) {
            Some(Open::Nothing) => return Ok(()),
            _ => handle_of(&state.handles, fh, number)?,
        };
        let mut view = View::new(&mut reader.disk, &state.writer);
        let result = read_directory(&mut view, number, cookie, &mut reader.work, |line| {
            let kind = match u32::from(line.kind) {
                4 => FileType::Directory,
                10 => FileType::Symlink,
                2 => FileType::CharDevice,
                6 => FileType::BlockDevice,
                1 => FileType::NamedPipe,
                12 => FileType::Socket,
                _ => FileType::RegularFile,
            };
            visit(line.inode, kind, line.name, line.cookie)
        });
        match result {
            // Removed since the open. It has no entries any more.
            Ok(_) | Err(NameError::NotFound) => Ok(()),
            Err(e) => Err(self.failed(e)),
        }
    }

    /// The space of one committed state: the clear bits of its bitmap, and the reserve
    /// and the inodes of its anchor. The first call after a mount counts the bitmap.
    /// Commits keep the count from then on, and a checkpoint does not change it.
    ///
    /// A metadata error elsewhere ends the writes of the group and not this. A failed
    /// device is always an error, also with a whole count, because of the anchor.
    pub fn statfs(&self, reader: &mut Reader) -> Result<Space> {
        let _busy = self.enter();
        let state = self.shared()?;
        if let Some(free) = state.ledger.known_free(&state.writer) {
            return state.space(reader, free);
        }
        drop(state);
        loop {
            // Nobody has the lock here.
            #[cfg(test)]
            super::tests::space::between();
            let mut state = self.alone()?;
            let State {
                disk,
                writer,
                ledger,
                context,
                ..
            } = &mut *state;
            #[cfg(test)]
            super::tests::space::portion(ledger);
            let stopped = writer.is_stopped();
            match ledger.free_blocks(disk, writer) {
                // Under the same lock, so nothing can have come in between.
                Ok(free) => return state.space(reader, free),
                // A large bitmap. What is counted stays. The lock is not fair, so the
                // pause lets those in that wait for it.
                Err(PlanError::Budget { .. }) => {
                    drop(state);
                    std::thread::sleep(PAUSE);
                }
                Err(error) => {
                    if writer.is_stopped() && !stopped {
                        let group = context.group.id();
                        eprintln!("astrafs: group {group}: no more writes: {error:?}");
                    }
                    return Err(libc::EIO);
                }
            }
        }
    }

    /// For `fsync` and its like. Every change was durable before its reply, so all
    /// that is left is whether the group has failed since.
    pub fn sync(&self) -> Result<()> {
        let _busy = self.enter();
        self.shared()?.healthy()
    }

    // Changes.

    pub fn open(&self, number: u64) -> Result<u64> {
        self.change(|state, keeper| {
            state.room()?;
            let handle = state.open(number)?;
            Ok(state.add_handle(Open::Inode(handle), keeper)?)
        })
    }

    pub fn open_directory(&self, number: u64) -> Result<u64> {
        self.change(|state, keeper| {
            state.room()?;
            let known = state.removed.get(number);
            let gone = known.is_some_and(|a| a.kind == FileType::Directory);
            let open = if gone {
                Open::Nothing
            } else {
                Open::Inode(state.open(number)?)
            };
            Ok(state.add_handle(open, keeper)?)
        })
    }

    pub fn release(&self, fh: u64) -> Result<()> {
        self.change(|state, keeper| {
            match state.handles.remove(fh) {
                Some(Open::Inode(handle)) => state.close(handle, keeper),
                Some(Open::Nothing) => {}
                None => return Err(libc::EBADF.into()),
            }
            Ok(())
        })
    }

    pub fn forget(&self, number: u64) {
        let known = |state: &State<'_>| state.removed.get(number).is_some();
        let any = self.shared().is_ok_and(|state| known(&state));
        if any {
            let _ = self.change(|state, _| {
                state.removed.forget(number);
                Ok(())
            });
        }
    }

    fn make(
        &self,
        parent: u64,
        name: &[u8],
        new: NewInode,
        creator: Creator,
        open: bool,
    ) -> Result<(Entry, u64)> {
        self.change(|state, keeper| {
            if open {
                state.room()?;
            }
            // Nobody can change the parent between this and the plan.
            let dir = state.record(parent)?;
            let new_attributes = creator.attributes(dir.as_ref(), new == NewInode::Directory);
            let parent = state.id(parent);
            let now = now()?;
            let group = parent.group;
            let context = state.context;
            let make = |step: &mut Step<'_, '_, '_, '_>| {
                let made = step.names(|names, plan| {
                    names.create(plan, parent, name, new, &new_attributes, now)
                })?;
                let id = InodeId {
                    group,
                    number: made.number,
                };
                if open {
                    // The last moment at which a refusal leaves no file behind.
                    let place = step.opens.can_open_new(&context, &step.plan, id);
                    place.map_err(FileError::Inode)?;
                }
                Ok((entry(&made), id))
            };
            let (reply, first) = state.transact_then(keeper, make, |done, (reply, id)| {
                let first = open.then(|| {
                    done.opens
                        .open_new::<io::Error, _, _>(done.writer, done.plan, id)
                });
                (reply, first)
            })?;
            let handle = match first {
                Some(first) => {
                    // The plan has been asked before its commit, and `room` has been there.
                    let first = first.map_err(|e| name_errno(&e))?;
                    state.add_handle(Open::Inode(first), keeper)?
                }
                None => 0,
            };
            Ok((reply?, handle))
        })
    }

    pub fn create(&self, parent: u64, name: &[u8], creator: Creator) -> Result<(Entry, u64)> {
        self.make(parent, name, NewInode::File, creator, true)
    }

    /// A directory, or an inode of `mknod`.
    pub fn add(&self, parent: u64, name: &[u8], new: NewInode, by: Creator) -> Result<Entry> {
        Ok(self.make(parent, name, new, by, false)?.0)
    }

    pub fn symlink(
        &self,
        parent: u64,
        name: &[u8],
        target: &[u8],
        creator: Creator,
    ) -> Result<Entry> {
        self.change(|state, keeper| {
            let dir = state.record(parent)?;
            let new = creator.attributes(dir.as_ref(), false);
            let parent = state.id(parent);
            let now = now()?;
            let reply = state.transact(keeper, |step| {
                let made = step
                    .files
                    .symlink(&mut step.plan, parent, name, target, &new, now);
                made.map(|made| entry(&made)).map_err(FileError::Inode)
            })?;
            Ok(reply?)
        })
    }

    pub fn link(&self, number: u64, parent: u64, name: &[u8]) -> Result<Entry> {
        self.change(|state, keeper| {
            let now = now()?;
            state.can_show(number)?;
            let (file, parent) = (state.id(number), state.id(parent));
            let linked = state.transact(keeper, |step| {
                step.names(|names, plan| {
                    let linked = names.link(plan, file, parent, name, now)?;
                    Ok(entry(&linked))
                })
            });
            match linked {
                Err(Stop::Errno(libc::EISDIR)) => Err(libc::EPERM.into()),
                reply => Ok(reply??),
            }
        })
    }

    pub fn unlink(&self, parent: u64, name: &[u8], is_dir: bool) -> Result<()> {
        self.change(|state, keeper| {
            let parent = state.id(parent);
            let now = now()?;
            let old = state.named(parent, name)?;
            state.transact(keeper, |step| {
                step.names(|names, plan| {
                    if is_dir {
                        names.rmdir(plan, parent, name, now)
                    } else {
                        names.unlink(plan, parent, name, now)
                    }
                })
            })?;
            if let Some(old) = old {
                state.unnamed(&old, now, keeper);
            }
            Ok(())
        })
    }

    pub fn rename(&self, from: u64, old: &[u8], to: u64, new: &[u8], replace: bool) -> Result<()> {
        self.change(|state, keeper| {
            let (from, to) = (state.id(from), state.id(to));
            let now = now()?;
            let victim = state.named(to, new)?;
            let renamed = state.transact(keeper, |step| {
                step.names(|names, plan| names.rename(plan, from, old, to, new, replace, now))
            })?;
            if let (Some(victim), Renamed::Moved) = (victim, renamed) {
                state.unnamed(&victim, now, keeper);
            }
            Ok(())
        })
    }

    /// Write `bytes`, a chunk to a transaction. After a refusal in the middle the
    /// bytes before it count, and all of them are durable.
    pub fn write(&self, number: u64, fh: u64, offset: u64, bytes: &[u8]) -> Result<u32> {
        let mut done = 0;
        while done < bytes.len() {
            let part = self.change(|state, keeper| {
                let now = now()?;
                state.on_file(number, fh, keeper, |files, plan, file| {
                    files.write(plan, file, offset + done as u64, &bytes[done..], now)
                })
            });
            match part {
                Ok(0) => return Err(libc::EIO),
                Ok(part) => done += part,
                Err(libc::ENOSPC | libc::EFBIG | libc::ENOMEM) if done != 0 => break,
                Err(code) => return Err(code),
            }
        }
        u32::try_from(done).map_err(|_| libc::EFBIG)
    }

    pub fn punch(&self, number: u64, fh: u64, offset: u64, length: u64) -> Result<()> {
        let mut done = 0;
        loop {
            let part = self.change(|state, keeper| {
                let now = now()?;
                state.on_file(number, fh, keeper, |files, plan, file| {
                    files.punch(plan, file, offset + done, length - done, now)
                })
            })?;
            done += part;
            if done >= length {
                return Ok(());
            }
            if part == 0 {
                return Err(libc::EIO);
            }
        }
    }

    /// Change attributes of an inode of any type, all in one transaction.
    pub fn set(&self, number: u64, wish: &Wish) -> Result<FileAttr> {
        self.change(|state, keeper| {
            let id = state.id(number);
            let now = now()?;
            let update = wish.update(now)?;
            state.can_show(number)?;
            let done = state.transact(keeper, |step| {
                step.names(|names, plan| {
                    let changed = names.set_attributes(plan, id, &update, now)?;
                    Ok(attributes(&changed))
                })
            });
            match done {
                // The kernel had it, so it is gone.
                Err(Stop::Errno(libc::ENOENT)) => Err(libc::ESTALE.into()),
                reply => Ok(reply??),
            }
        })
    }

    /// Set the size, by an open reference or by the inode alone, and `wish` with it. The
    /// first transaction has the new size and all of the attributes.
    pub fn resize(&self, number: u64, fh: Option<u64>, size: u64, wish: &Wish) -> Result<FileAttr> {
        self.change(|state, keeper| {
            let now = now()?;
            let mut update = wish.update(now)?;
            if fh.is_some() || size == 0 {
                // `ftruncate` and `O_TRUNC` set the time also if the size stays, unlike
                // `truncate`. The kernel leaves that to the server, without a word. The
                // request of `O_TRUNC` has no handle, and looks like `truncate` to 0.
                update.mtime = update.mtime.or(Some(now));
            }
            let own = match fh {
                Some(_) => None,
                None => {
                    let handle = state.open(number)?;
                    Some(state.add_handle(Open::Inode(handle), keeper)?)
                }
            };
            let fh = own.or(fh).unwrap_or(0);
            let done = state.on_file(number, fh, keeper, |files, plan, file| {
                let (done, changed) = files.truncate_with(plan, file, size, &update, now)?;
                Ok((done, attributes(&changed)))
            });
            if let Some(Open::Inode(handle)) = own.and_then(|fh| state.handles.remove(fh)) {
                // The file had a name when this reference began, under the same lock. So
                // its end leaves nothing to reclaim, and nothing has to be read for it.
                state.opens.close(handle);
            }
            let (done, reply) = done?;
            if done == Truncated::Pending {
                state.reclaimer.wake();
                lock(keeper).reclaim = true;
            }
            Ok(reply?)
        })
    }

    /// `syncfs` and unmount: everything goes home.
    pub fn checkpoint(&self) -> Result<()> {
        self.change(|state, keeper| {
            state.healthy()?;
            state.checkpoint(keeper)?;
            Ok(())
        })
    }

    pub fn stop(&self) {
        lock(&self.keeper).stop = true;
        self.wake.notify_all();
    }

    /// The background thread: what an earlier mount or an unlink has left to free,
    /// one step at a time, and the checkpoint of an idle group. Ends with
    /// [`Self::stop`] or with the first failure.
    pub fn keep(&self) {
        let mut keeper = lock(&self.keeper);
        loop {
            if keeper.stop {
                return;
            }
            if keeper.reclaim {
                if self.busy.load(Ordering::Relaxed) != 0 {
                    let waited = self.wake.wait_timeout(keeper, PATIENCE);
                    keeper = waited.unwrap_or_else(PoisonError::into_inner).0;
                    if keeper.stop {
                        return;
                    }
                }
                keeper.reclaim = false;
                drop(keeper);
                let step = self
                    .alone()
                    .map_err(Stop::Errno)
                    .and_then(|mut state| state.reclaim(&self.keeper));
                keeper = lock(&self.keeper);
                match step {
                    Ok(more) => keeper.reclaim |= more,
                    // It says nothing about the group, and memory comes back.
                    Err(Stop::Errno(libc::ENOMEM)) => {
                        let waited = self.wake.wait_timeout(keeper, SHORT);
                        keeper = waited.unwrap_or_else(PoisonError::into_inner).0;
                        keeper.reclaim = true;
                    }
                    Err(_) => return,
                }
                continue;
            }
            if !keeper.live || self.idle.is_zero() {
                let waited = self.wake.wait(keeper);
                keeper = waited.unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            let quiet = keeper.last_commit.elapsed();
            if let Some(left) = self.idle.checked_sub(quiet).filter(|l| !l.is_zero()) {
                let waited = self.wake.wait_timeout(keeper, left);
                keeper = waited.unwrap_or_else(PoisonError::into_inner).0;
                continue;
            }
            drop(keeper);
            let result = self.alone().and_then(|mut state| {
                // A commit may have come first.
                let quiet = lock(&self.keeper).last_commit.elapsed();
                if quiet < self.idle {
                    return Ok(());
                }
                state.healthy()?;
                state.checkpoint(&self.keeper)?;
                lock(&self.keeper).stats.idle_checkpoints += 1;
                Ok(())
            });
            if result.is_err() {
                return;
            }
            keeper = lock(&self.keeper);
        }
    }
}

/// For tests to which owners and modes do not matter.
#[cfg(test)]
impl Engine<'_> {
    /// The user of the test, who may then use the files on a mount.
    pub fn me() -> Creator {
        Creator {
            owner: fuser::Owner {
                uid: nix::unistd::geteuid().as_raw(),
                gid: nix::unistd::getegid().as_raw(),
            },
            mode: 0o700,
        }
    }

    pub fn file(&self, parent: u64, name: &[u8]) -> Result<(FileAttr, u64)> {
        let (entry, fh) = self.create(parent, name, Self::me())?;
        Ok((entry.attr, fh))
    }

    pub fn mkdir(&self, parent: u64, name: &[u8]) -> Result<FileAttr> {
        let made = self.add(parent, name, NewInode::Directory, Self::me())?;
        Ok(made.attr)
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Namespace operations of one group (META2c.2).
//!
//! Each operation joins a caller's [`Plan`] as a whole and becomes visible
//! with the plan's commit. Start the plan with an empty
//! [`Need`]: every operation adds its own.
//!
//! 1. **Check.** All refusals that depend on names and inodes, in the plan's
//!    view. Several operations of one plan see each other.
//! 2. **Reserve.** Images by the budget table, and exactly the new blocks that
//!    the walked paths need. The blocks are allocated here. A refusal up to
//!    this point undoes the promise and leaves the plan as it was.
//! 3. **Change.** Tree by tree, then inode records, then the anchor. If a read
//!    fails here the plan is [`PlanError::Unfinished`]: it can only be dropped,
//!    and the committed group is untouched.
//!
//! Times come from the caller. Permissions are stored, not judged.
//!
//! **Walks.** The check leaves the walks for its two insertions in the working memory, and
//! the change begins from there without a read. Side 0 has the place of a new inode or of
//! an orphan record, side 1 the place of a new name or of the orphan record of an inode
//! without one. So the first change on each side comes from its walk, and only then a
//! later step may walk there again: every other change of a record is on side 0, the
//! removal of a name on side 1. A failed walk leaves its side empty.
//!
//! **Stack.** Each step is a function of its own, so what it needs is gone when the next
//! one begins. In between an operation keeps the numbers and roots of its inodes, and no
//! record. Whose failure a failed check was is asked after the change has ended.

use super::{
    alloc::{Allocator, Mark, Need, Operation, Plan, PlanError, Purpose},
    anchor::Anchor,
    dir::MAX_NAME,
    envelope::{self, MAX_INODE},
    error::{Error, Field, Problem, Structure},
    inode::{Device, FileType, InodeLeaf, InodeRecord, RECORD, Timestamp, mode},
    journal::{
        storage::{Pages, Resource, ResourceError},
        writer::GroupWriter,
    },
    mutate::{Change, Editor, Memory, Pool, PrepareError, Taken, Work, Workspace, most_released},
    names::{
        Ask, Brief, Dir, Entry, InodeId, Judged, NameError, ROOT_INODE, Slot, brief, check_name,
        check_twins, climb, live_directory, missing, next_inode_error, probe, record_error, ruled,
        sound_directory, target,
    },
    opens::Unnamed,
    orphan::{OrphanKind, OrphanRecord},
    tree::{Directory, Root, Stop, inode_root},
    view::{Counts, View},
};
use crate::ReadBlocks;

/// What a new inode is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewInode {
    /// An empty regular file.
    File,
    Directory,
    /// These four have a name, a type and attributes, and no contents ever.
    Fifo,
    Socket,
    CharDevice(Device),
    BlockDevice(Device),
}

impl NewInode {
    const fn file_type(self) -> FileType {
        match self {
            Self::File => FileType::Regular,
            Self::Directory => FileType::Directory,
            Self::Fifo => FileType::Fifo,
            Self::Socket => FileType::Socket,
            Self::CharDevice(_) => FileType::CharDevice,
            Self::BlockDevice(_) => FileType::BlockDevice,
        }
    }

    const fn device(self) -> Option<Device> {
        match self {
            Self::CharDevice(device) | Self::BlockDevice(device) => Some(device),
            _ => None,
        }
    }
}

/// Who owns a new inode, and its permissions. The caller has settled both: nothing here
/// knows a process, a umask or the attributes of the parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Attributes {
    /// The low 12 mode bits.
    pub permissions: u16,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Renamed {
    Moved,
    /// Both names lead to the same inode already. Nothing changes and both
    /// names stay, as POSIX asks.
    Unchanged,
}

/// One group with everything that an operation needs. Nothing in it grows with
/// the group.
pub struct Namespace<'n, 'a, 's, 'l, D, P: Pages + ?Sized, W = Workspace> {
    pub device: &'n mut D,
    pub writer: &'n GroupWriter<'a, 's, P>,
    pub ledger: &'n mut Allocator<'l>,
    pub work: &'n mut W,
    /// Whether an inode is in use. One that is keeps its record and blocks when its
    /// last name goes. See [`Opens::is_open`](super::opens::Opens::is_open), and
    /// what [`opens`](super::opens) says about the time until the plan ends.
    pub is_open: &'n dyn Fn(u64) -> bool,
    /// Work of all operations so far.
    pub counts: Counts,
}

type Editing<'e, 'a, 's, 'l, 'p, D, P, Q> = Editor<'e, 'a, 's, 'l, 'p, D, P, Q>;
type Outcome<T, D> = Result<T, NameError<<D as ReadBlocks>::Error>>;

impl<E> From<PrepareError<E>> for NameError<E> {
    fn from(error: PrepareError<E>) -> Self {
        match error {
            PrepareError::Plan(error) => error.into(),
            PrepareError::Height => Self::Height,
        }
    }
}

/// A new inode with a name.
pub(crate) struct New<'n> {
    pub(crate) kind: FileType,
    pub(crate) device: Option<Device>,
    pub(crate) operation: Operation,
    pub(crate) attributes: &'n Attributes,
    pub(crate) now: Timestamp,
}

impl New<'_> {
    /// Write the record of the new inode, without contents.
    #[inline(never)]
    fn write(&self, record: &mut InodeRecord, placed: &Placed, generation: u64) {
        let (attributes, now) = (self.attributes, self.now);
        let is_dir = self.kind == FileType::Directory;
        *record = InodeRecord {
            number: placed.number,
            generation,
            mode: self.kind.mode() | attributes.permissions,
            links: 1 + u32::from(is_dir),
            uid: attributes.uid,
            gid: attributes.gid,
            atime: now,
            mtime: now,
            ctime: now,
            birth: now,
            change: 1,
            type_word: if is_dir {
                placed.dir.number
            } else {
                self.device.map_or(0, Device::type_word)
            },
            ..InodeRecord::default()
        };
    }
}

/// What a running operation has found out, in the memory of the caller. Every operation
/// starts with [`Self::NONE`].
#[derive(Debug)]
pub(crate) struct Plot {
    placed: Placed,
    /// A removal only has the part `from`.
    moving: Moving,
}

impl Plot {
    pub(crate) const NONE: Self = Self {
        placed: Placed {
            dir: Dir::NONE,
            key: 0,
            number: 0,
            wanted: [(0, 0); 2],
        },
        moving: Moving {
            from: Resolved::NONE,
            to: Dir::NONE,
            key: 0,
            is_full: false,
            victim: Resolved::NONE,
            replaces: false,
        },
    };
}

/// A name of a directory and its inode.
#[derive(Debug)]
struct Resolved {
    dir: Dir,
    entry: Entry,
    inode: Brief,
}

impl Resolved {
    const NONE: Self = Self {
        dir: Dir::NONE,
        entry: Entry {
            key: 0,
            inode: 0,
            kind: 0,
        },
        inode: Brief::NONE,
    };

    /// Find the directory `parent`, its entry `name` and the inode that it names.
    #[inline(never)]
    fn search<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
        parent: u64,
        name: &[u8],
        work: &mut Work<'_>,
    ) -> Outcome<Judged<()>, D> {
        if let Err(error) = live_directory(view, parent, work.near, None, &mut self.dir)? {
            return Ok(Err(error));
        }
        match probe(view, self.dir.tree().as_ref(), name, work, 1)? {
            Slot::Found(entry) => self.entry = entry,
            Slot::Free(_) | Slot::Full => return Err(NameError::NotFound),
        }
        let inode = &mut self.inode;
        target(view, parent, &self.entry, work.near, None, inode)
    }
}

/// The place of a new inode and its name.
#[derive(Debug)]
struct Placed {
    dir: Dir,
    key: u64,
    number: u64,
    /// New blocks of both insertions, and where they should lie.
    wanted: [(usize, u64); 2],
}

/// A checked rename.
#[derive(Debug)]
struct Moving {
    from: Resolved,
    /// The same as in `from` for a rename in one directory.
    to: Dir,
    /// Where the new name goes. A name that gives way has this place.
    key: u64,
    /// There is no place for the new name.
    is_full: bool,
    victim: Resolved,
    replaces: bool,
}

/// The stored form of an entry: inode, type, length, name.
struct Payload {
    bytes: [u8; 10 + MAX_NAME],
    length: usize,
}

impl Payload {
    const fn length(name: &[u8]) -> usize {
        10 + name.len()
    }
    /// `name` has passed [`check_name`].
    fn new(inode: u64, kind: u8, name: &[u8]) -> Self {
        let length = Self::length(name);
        let mut bytes = [0; 10 + MAX_NAME];
        bytes[..8].copy_from_slice(&inode.to_le_bytes());
        bytes[8] = kind;
        bytes[9] = name.len() as u8;
        bytes[10..length].copy_from_slice(name);
        Self { bytes, length }
    }
    fn get(&self) -> &[u8] {
        &self.bytes[..self.length]
    }
}

impl InodeRecord {
    /// One more change at `now`. A directory whose names change also gets a new
    /// modification time. The counter only has to differ, so it may wrap.
    pub(crate) fn stamp(&mut self, now: Timestamp, contents: bool) {
        self.change = self.change.wrapping_add(1);
        self.ctime = now;
        if contents {
            self.mtime = now;
        }
    }

    /// Follow a change of the directory's tree.
    fn follow(&mut self, change: &Change) -> Judged<()> {
        let blocks = self.blocks.checked_add(change.added);
        let blocks = blocks.and_then(|b| b.checked_sub(change.removed));
        let Some(blocks) = blocks else {
            let problem = Problem::Range {
                min: change.removed,
                max: u64::MAX,
                actual: self.blocks,
            };
            return Err(record_error(Field::Blocks, problem));
        };
        self.set_tree(change.root);
        self.blocks = blocks;
        self.size = blocks.saturating_mul(4096);
        sound_directory(self)
    }

    /// Add to the link count of a directory, which is two plus the number of
    /// its subdirectories.
    fn relink(&mut self, difference: i32) -> Judged<()> {
        match self.links.checked_add_signed(difference) {
            Some(links) if links >= 2 => {
                self.links = links;
                Ok(())
            }
            _ => {
                let problem = Problem::Range {
                    min: 2,
                    max: u32::MAX.into(),
                    actual: self.links.into(),
                };
                Err(record_error(Field::LinkCount, problem))
            }
        }
    }
}

pub(crate) const fn check_time(now: Timestamp) -> bool {
    now.nanoseconds < 1_000_000_000
}

/// What a rename takes before its first change.
struct Room {
    /// Slots for blocks that it can free.
    released: usize,
    /// New blocks for the new name, and where they should lie.
    wanted: (usize, u64),
    /// The index of the old entry, if the new one takes its place.
    spare: Option<usize>,
}

/// What an inode comes to when it loses a name.
struct Fate {
    /// This was its last one.
    last: bool,
    /// Then the record under which it stays until it is reclaimed. The first walk leads to
    /// its place. None if nobody uses the inode and it holds nothing: it goes at once.
    orphan: Option<OrphanRecord>,
    /// New blocks of the orphan tree.
    fresh: usize,
}

impl Fate {
    const fn is_gone(&self) -> bool {
        self.last && self.orphan.is_none()
    }
}

impl<'e, D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized> Editing<'e, '_, '_, '_, '_, D, P, Q> {
    /// The place for what this operation finds out. An editor gives it once.
    fn plot(&mut self) -> Outcome<&'e mut Plot, D> {
        let plot = self
            .work
            .plot
            .take()
            .ok_or(super::view::ViewError::Stopped)?;
        *plot = Plot::NONE;
        Ok(plot)
    }
}

impl<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized> Editing<'_, '_, '_, '_, '_, D, P, Q> {
    pub(crate) fn here(&self, id: InodeId) -> Outcome<u64, D> {
        if id.group != self.writer.context().group.id() {
            return Err(NameError::CrossGroup);
        }
        Ok(id.number)
    }

    #[inline(never)]
    fn directory(&mut self, number: u64, dir: &mut Dir) -> Outcome<(), D> {
        self.look(|view, work| {
            ruled(view, work, |view, work| {
                live_directory(view, number, work.near, None, dir)
            })
        })
    }

    /// The directory, its entry `name` and the inode that it names.
    #[inline(never)]
    fn resolve(&mut self, parent: u64, name: &[u8], found: &mut Resolved) -> Outcome<(), D> {
        self.look(|view, work| {
            ruled(view, work, |view, work| {
                found.search(view, parent, name, work)
            })
        })
    }

    #[inline(never)]
    fn probe(&mut self, dir: &Dir, name: &[u8]) -> Outcome<Slot, D> {
        self.look(|view, work| probe(view, dir.tree().as_ref(), name, work, 1))
    }

    /// Decide what becomes of `inode` without the name that goes. The walk to the
    /// place of its orphan record stays in the first path.
    #[inline(never)]
    fn fate(&mut self, inode: &Brief, is_open: &dyn Fn(u64) -> bool) -> Outcome<Fate, D> {
        let is_dir = inode.is_directory();
        let without = |last| Fate {
            last,
            orphan: None,
            fresh: 0,
        };
        if !is_dir && inode.links > 1 {
            return Ok(without(false));
        }
        let number = inode.number;
        let before = match self.plan.anchor().orphan_root {
            0 => None,
            _ => self.orphan_of(number)?,
        };
        if before.is_none() && !inode.holds && !is_open(number) {
            self.check_counts(number, u64::from(is_dir))?;
            return Ok(without(true));
        }
        // An unfinished truncate stays one, and its cursor counts.
        let (kind, cursor) = match before {
            Some(truncate) => (OrphanKind::Both, truncate.cursor),
            None => (OrphanKind::Unlinked, 0),
        };
        let orphan = OrphanRecord {
            inode: number,
            kind,
            cursor,
        };
        Ok(Fate {
            last: true,
            orphan: Some(orphan),
            fresh: self.find_orphan(0, number)?,
        })
    }

    /// The orphan record of an inode, checked against it.
    fn orphan_of(&mut self, number: u64) -> Outcome<Option<OrphanRecord>, D> {
        let mut record = InodeRecord::default();
        Ok(self.pair(number, &mut record)?.orphan)
    }

    /// The next inode number, and what the insertion of its record needs. The walk to its
    /// place stays on the first path.
    #[inline(never)]
    fn next_number(&mut self) -> Outcome<(u64, (usize, u64)), D> {
        let anchor = self.plan.anchor();
        let number = anchor.next_inode;
        if number > MAX_INODE {
            return Err(NameError::InodeNumbers);
        }
        let inodes = inode_root(anchor);
        let ready = self.prepare(0, Some(&inodes), number, RECORD)?;
        if !self.work.path(0).leaf().is_some_and(Stop::is_end) {
            // The counter lies above every inode of the tree.
            let error = next_inode_error(number);
            return Err(self.damaged(error, Ask::NextInode).into());
        }
        let near = self.work.place(0).unwrap_or(0);
        Ok((number, (ready.fresh, near)))
    }

    /// Store a new inode in the place of [`Self::next_number`] and count it.
    #[inline(never)]
    fn add_inode(&mut self, record: &InodeRecord) -> Outcome<(), D> {
        let (address, level) = self.insert_record(record)?;
        let is_dir = record.file_type() == Some(FileType::Directory);
        self.set_anchor(|a| {
            a.inode_root = address;
            a.inode_root_level = level;
            a.next_inode += 1;
            a.inodes += 1;
            a.directories += u64::from(is_dir);
        })
    }

    /// The part of [`Self::add_inode`] about the tree. Returns its root.
    #[inline(never)]
    fn insert_record(&mut self, record: &InodeRecord) -> Outcome<(u64, u8), D> {
        let mut body = [0; RECORD];
        record.write(&mut body);
        let inodes = inode_root(self.plan.anchor());
        let mut pool = self.pool(0);
        let grown = self.insert(0, &inodes, record.number, &body, &mut pool)?;
        let root = grown.root;
        Ok(root.unwrap_or((inodes.address(), inodes.level())))
    }

    /// Put a name in the place that the walk on the second path has found.
    #[inline(never)]
    fn add_name(
        &mut self,
        dir: &Dir,
        key: u64,
        (inode, kind): (u64, u8),
        name: &[u8],
    ) -> Outcome<Change, D> {
        let mut pool = self.pool(1);
        let payload = Payload::new(inode, kind, name);
        Ok(self.insert(1, &dir.root(), key, payload.get(), &mut pool)?)
    }

    /// Put a name in the place of the item `gone` of the same leaf.
    #[inline(never)]
    fn swap_name(
        &mut self,
        dir: &Dir,
        key: u64,
        (inode, kind): (u64, u8),
        name: &[u8],
        gone: usize,
    ) -> Outcome<(), D> {
        let payload = Payload::new(inode, kind, name);
        Ok(self.exchange(1, &dir.root(), gone, key, payload.get())?)
    }

    /// Store a new inode with its first name, and give its record. `fill` gives it
    /// contents, with a place near its record. It comes before the first change, so its
    /// refusal undoes all.
    #[inline(never)]
    pub(crate) fn create(
        &mut self,
        parent: InodeId,
        name: &[u8],
        new: &New<'_>,
        record: &mut InodeRecord,
        fill: impl FnOnce(&mut Self, &mut InodeRecord, u64) -> Outcome<(), D>,
    ) -> Outcome<(), D> {
        checked_name(name)?;
        if new.attributes.permissions > 0o7777 || !check_time(new.now) {
            return Err(NameError::Attributes);
        }
        let placed = &mut self.plot()?.placed;
        self.place(parent, name, new.kind, placed)?;
        self.make(placed, name, new, record, fill)
    }

    /// The rest of a creation.
    #[inline(never)]
    fn make(
        &mut self,
        placed: &Placed,
        name: &[u8],
        new: &New<'_>,
        record: &mut InodeRecord,
        fill: impl FnOnce(&mut Self, &mut InodeRecord, u64) -> Outcome<(), D>,
    ) -> Outcome<(), D> {
        self.reserve(new.operation, Purpose::Ordinary, 0, placed.wanted, 0)?;
        new.write(record, placed, self.plan.sequence());
        if let Err(error) = self.fill(record, placed.wanted[0].1, fill) {
            self.undo();
            return Err(error);
        }
        let mut result = self.add_inode(record);
        if result.is_ok() {
            result = self.arrive(placed, name, record);
        }
        self.finish(result)
    }

    #[inline(never)]
    fn fill(
        &mut self,
        record: &mut InodeRecord,
        near: u64,
        fill: impl FnOnce(&mut Self, &mut InodeRecord, u64) -> Outcome<(), D>,
    ) -> Outcome<(), D> {
        fill(self, record, near)
    }

    /// Find the places of a new inode and of its name.
    #[inline(never)]
    fn place(
        &mut self,
        parent: InodeId,
        name: &[u8],
        kind: FileType,
        placed: &mut Placed,
    ) -> Outcome<(), D> {
        let parent = self.here(parent)?;
        self.directory(parent, &mut placed.dir)?;
        placed.key = match self.probe(&placed.dir, name)? {
            Slot::Found(_) => return Err(NameError::Exists),
            Slot::Full => return Err(NameError::BucketFull),
            Slot::Free(key) => key,
        };
        if kind == FileType::Directory && placed.dir.links == u32::MAX {
            return Err(NameError::Links);
        }
        let (number, of_inode) = self.next_number()?;
        let tree = placed.dir.tree();
        let of_name = self.prepare(1, tree.as_ref(), placed.key, Payload::length(name))?;
        let goal = self.work.place(1).unwrap_or(of_inode.1);
        placed.number = number;
        placed.wanted = [of_inode, (of_name.fresh, goal)];
        Ok(())
    }

    /// The changes of [`Self::create`].
    #[inline(never)]
    fn arrive(&mut self, placed: &Placed, name: &[u8], record: &InodeRecord) -> Outcome<(), D> {
        let kind = record.file_type();
        let is_dir = kind == Some(FileType::Directory);
        let entry = (placed.number, kind.map_or(0, FileType::entry_kind));
        let named = self.add_name(&placed.dir, placed.key, entry, name)?;
        let now = record.birth;
        self.update(placed.dir.number, None, |dir| {
            dir.stamp(now, true);
            dir.relink(i32::from(is_dir))?;
            dir.follow(&named)
        })
    }

    /// Promise an operation and allocate the blocks of its two insertions, and
    /// `orphans` blocks for an orphan record. Those come out of the share for
    /// deletions. Undoes all on refusal.
    #[inline(never)]
    pub(crate) fn reserve(
        &mut self,
        operation: Operation,
        purpose: Purpose,
        released: usize,
        wanted: [(usize, u64); 2],
        orphans: usize,
    ) -> Outcome<(), D> {
        let slots = self.plan.release_slots();
        if released > slots {
            let error = ResourceError {
                resource: Resource::Records,
                limit: slots as u64,
                needed: released as u64,
            };
            return Err(PlanError::Resource(error).into());
        }
        self.work.notes.taken = Taken {
            mark: self.ledger.mark(self.plan),
            pools: [Pool::NONE; 3],
        };
        let blocks = (wanted[0].0 + wanted[1].0) as u32;
        let mut need = Need::operation(operation);
        if purpose == Purpose::Deletion {
            need = need.with(purpose, blocks + orphans as u32);
        } else {
            need = need
                .with(purpose, blocks)
                .with(Purpose::Deletion, orphans as u32);
        }
        self.ledger
            .join(self.device, self.writer, self.plan, &need)?;
        let near = self.near_orphans();
        let wanted = [
            (wanted[0], purpose),
            (wanted[1], purpose),
            ((orphans, near), Purpose::Deletion),
        ];
        for (side, ((blocks, goal), purpose)) in wanted.into_iter().enumerate() {
            match self.supply(blocks, goal, purpose) {
                Ok(full) => self.work.notes.taken.pools[side] = full,
                Err(error) => {
                    self.undo();
                    return Err(error.into());
                }
            }
        }
        Ok(())
    }

    /// Give back everything since [`Self::reserve`]. Only before the first change.
    fn undo(&mut self) {
        let mark = &self.work.notes.taken.mark;
        self.ledger.rewind(self.writer, self.plan, mark);
    }

    /// The blocks that [`Self::reserve`] has taken for one insertion. It gets them once.
    fn pool(&mut self, side: usize) -> Pool {
        core::mem::take(&mut self.work.notes.taken.pools[side])
    }

    /// End the changes of an operation. If they have failed, [`Self::concluded`] does the
    /// rest: it finds the source of a failed check while the plan is still as the check has
    /// seen it.
    pub(crate) fn finish(&mut self, result: Outcome<(), D>) -> Outcome<(), D> {
        let mark = self.work.notes.taken.mark;
        self.finish_from(&mark, result)
    }

    /// The same for a caller that keeps the mark itself.
    pub(crate) fn finish_from<T>(&mut self, mark: &Mark, result: Outcome<T, D>) -> Outcome<T, D> {
        match &result {
            Ok(_) => self.ledger.complete(self.plan, mark),
            Err(_) => self.broken = true,
        }
        result
    }

    /// An inode that was there a moment ago is not.
    fn lost(&mut self, number: u64) -> NameError<D::Error> {
        self.damaged(missing(number), Ask::Inode { number }).into()
    }

    /// Change an inode record in place. A change that a directory's numbers do
    /// not allow is held against its tree. `child` may be a subdirectory that
    /// shows a link.
    #[inline(never)]
    pub(crate) fn update(
        &mut self,
        number: u64,
        child: Option<u64>,
        change: impl FnOnce(&mut InodeRecord) -> Judged<()>,
    ) -> Outcome<(), D> {
        let root = inode_root(self.plan.anchor());
        self.walk(0, &root, number)?;
        match self.revise(change) {
            None => Err(self.lost(number)),
            Some(Ok(leaf)) => {
                self.stage(leaf, 0)?;
                Ok(())
            }
            Some(Err(error)) => {
                let ask = Ask::Directory { number, child };
                Err(self.damaged(error, ask).into())
            }
        }
    }

    /// Put the leaf at the end of the walk on side 0 with its changed record into the first
    /// output page, and give its address. It is what an insertion over the record gives: a
    /// record keeps its size and its place, so nothing else in the leaf changes. None if the
    /// walk has found no record.
    #[inline(never)]
    fn revise(
        &mut self,
        change: impl FnOnce(&mut InodeRecord) -> Judged<()>,
    ) -> Option<Judged<u64>> {
        let sequence = self.plan.sequence();
        let (address, index, out) = self.work.copy_found(0)?;
        let stored = InodeLeaf::slot(out, index)?;
        let mut record = InodeRecord::read(stored);
        if let Err(error) = change(&mut record) {
            return Some(Err(error));
        }
        record.write(stored);
        envelope::renew(out, sequence);
        Some(Ok(address))
    }

    #[inline(never)]
    pub(crate) fn set_anchor(&mut self, change: impl FnOnce(&mut Anchor)) -> Outcome<(), D> {
        let mut anchor = *self.plan.anchor();
        change(&mut anchor);
        self.ledger.change_anchor(self.writer, self.plan, &anchor)?;
        Ok(())
    }

    /// Remove an inode record and count it out of the anchor.
    #[inline(never)]
    pub(crate) fn remove_inode(&mut self, number: u64, directories: u64) -> Outcome<(), D> {
        let root = inode_root(self.plan.anchor());
        let Some(change) = self.remove(0, &root, number)? else {
            return Err(self.lost(number));
        };
        // The root directory never goes, so the tree keeps a block.
        let Some((address, level)) = change.root else {
            return Err(self.lost(ROOT_INODE));
        };
        self.set_anchor(|a| {
            a.inode_root = address;
            a.inode_root_level = level;
            a.inodes -= 1;
            a.directories -= directories;
        })
    }

    /// Whether the anchor can count the inode `number` out again. Afterwards
    /// the root directory is left at least, and no more directories than
    /// inodes.
    pub(crate) fn check_counts(&mut self, number: u64, directories: u64) -> Outcome<(), D> {
        let anchor = self.plan.anchor();
        let error = if anchor.inodes < 2 || anchor.directories <= directories {
            let problem = Problem::Range {
                min: 2,
                max: MAX_INODE,
                actual: anchor.inodes.min(anchor.directories),
            };
            Some((Field::Inodes, problem))
        } else if anchor.directories - directories > anchor.inodes - 1 {
            let problem = Problem::Range {
                min: 1,
                max: anchor.inodes - 1 + directories,
                actual: anchor.directories,
            };
            Some((Field::Directories, problem))
        } else {
            None
        };
        if let Some((field, problem)) = error {
            let error = Error::new(Structure::Anchor, field, problem);
            return Err(self.damaged(error, Ask::Inodes { child: number }).into());
        }
        Ok(())
    }

    fn remove_entry(
        &mut self,
        root: &Root<Directory>,
        number: u64,
        key: u64,
    ) -> Outcome<Change, D> {
        if let Some(change) = self.remove(1, root, key)? {
            return Ok(change);
        }
        // The bucket search of this operation has found it.
        let problem = Problem::Unknown { value: key };
        let error = Error::new(Structure::DirEntry, Field::Key, problem);
        let child = None;
        Err(self.damaged(error, Ask::Directory { number, child }).into())
    }

    /// The orphan record of an inode that loses its last name. Comes first, while the
    /// walk of [`Self::fate`] is at hand.
    fn mourn(&mut self, fate: &Fate) -> Outcome<(), D> {
        match &fate.orphan {
            Some(orphan) => {
                let mut pool = self.pool(2);
                self.put_orphan(0, orphan, &mut pool)
            }
            None => Ok(()),
        }
    }

    /// The record of an inode that has lost a name: one link less, none, or gone.
    #[inline(never)]
    fn drop_link(&mut self, inode: &Brief, fate: &Fate, now: Timestamp) -> Outcome<(), D> {
        if fate.is_gone() {
            return self.remove_inode(inode.number, u64::from(inode.is_directory()));
        }
        self.update(inode.number, None, |r| {
            r.links = if fate.last { 0 } else { r.links - 1 };
            r.stamp(now, false);
            Ok(())
        })
    }

    /// The check of a link in the directory that `placed` has: the free place, and the type
    /// of the file.
    #[inline(never)]
    fn join_name(&mut self, file: u64, name: &[u8], placed: &mut Placed) -> Outcome<u8, D> {
        let slot = self.probe(&placed.dir, name)?;
        if let Slot::Found(_) = slot {
            return Err(NameError::Exists);
        }
        let found = self.look(|view, work| brief(view, file, work.near))?;
        let inode = found.filter(|r| r.links != 0).ok_or(NameError::NotFound)?;
        let kind = match inode.kind {
            Some(FileType::Directory) | None => return Err(NameError::IsDirectory),
            Some(kind) => kind.entry_kind(),
        };
        if inode.links == u32::MAX {
            return Err(NameError::Links);
        }
        let Slot::Free(key) = slot else {
            return Err(NameError::BucketFull);
        };
        let tree = placed.dir.tree();
        let ready = self.prepare(1, tree.as_ref(), key, Payload::length(name))?;
        let near = self.plan.anchor().inode_root;
        let goal = self.work.place(1).unwrap_or(near);
        placed.key = key;
        placed.number = file;
        placed.wanted = [(0, 0), (ready.fresh, goal)];
        Ok(kind)
    }

    /// The changes of a link. `linked` gets the record of the file.
    #[inline(never)]
    fn add_link(
        &mut self,
        (placed, kind): (&Placed, u8),
        name: &[u8],
        now: Timestamp,
        linked: &mut InodeRecord,
    ) -> Outcome<(), D> {
        let entry = (placed.number, kind);
        let named = self.add_name(&placed.dir, placed.key, entry, name)?;
        self.update(placed.number, None, |r| {
            r.links += 1;
            r.stamp(now, false);
            *linked = *r;
            Ok(())
        })?;
        self.update(placed.dir.number, None, |dir| {
            dir.stamp(now, true);
            dir.follow(&named)
        })
    }

    /// The check of a removal.
    #[inline(never)]
    fn part(
        &mut self,
        parent: InodeId,
        name: &[u8],
        is_dir: bool,
        found: &mut Resolved,
    ) -> Outcome<(), D> {
        let parent = self.here(parent)?;
        self.resolve(parent, name, found)?;
        if found.inode.number == ROOT_INODE {
            return Err(NameError::Root);
        }
        found.inode.gives_way(is_dir)
    }

    /// Take the name out of its directory.
    #[inline(always)]
    fn depart(
        &mut self,
        Resolved { dir, entry, inode }: &Resolved,
        now: Timestamp,
    ) -> Outcome<(), D> {
        let named = self.remove_entry(&dir.root(), dir.number, entry.key)?;
        self.update(dir.number, Some(inode.number), |dir| {
            dir.stamp(now, true);
            dir.relink(-i32::from(inode.is_directory()))?;
            dir.follow(&named)
        })
    }

    /// The check of a rename. `false` if both names lead to one inode, so that nothing is
    /// to be done. Inlined, so that its parts do not stand on it.
    #[inline(always)]
    fn find_move(
        &mut self,
        (from, old): (InodeId, &[u8]),
        (to, new): (InodeId, &[u8]),
        replace: bool,
        moving: &mut Moving,
    ) -> Outcome<bool, D> {
        let (from, to) = (self.here(from)?, self.here(to)?);
        self.resolve(from, old, &mut moving.from)?;
        let taken = self.find_place((from, to), new, moving)?;
        if taken && !replace {
            return Err(NameError::Exists);
        }
        // The new name has to fit its inode, also if nothing will change.
        if taken {
            self.resolve(to, new, &mut moving.victim)?;
            if self.is_one((from, old), (to, new), moving)? {
                return Ok(false);
            }
        }
        let turns = from != to && moving.from.inode.is_directory();
        if turns && self.reaches(to, moving.from.inode.number)? {
            return Err(NameError::Cycle);
        }
        moving.allowed(turns)?;
        Ok(true)
    }

    /// Find the directory `to` and the place of the name `new` in it. Whether something has
    /// that name.
    #[inline(never)]
    fn find_place(
        &mut self,
        (from, to): (u64, u64),
        new: &[u8],
        moving: &mut Moving,
    ) -> Outcome<bool, D> {
        if from == to {
            moving.to = moving.from.dir;
        } else {
            self.directory(to, &mut moving.to)?;
        }
        if moving.from.inode.number == ROOT_INODE {
            return Err(NameError::Root);
        }
        match self.probe(&moving.to, new)? {
            Slot::Found(entry) => {
                moving.key = entry.key;
                moving.replaces = true;
            }
            Slot::Free(key) => moving.key = key,
            Slot::Full => moving.is_full = true,
        }
        Ok(moving.replaces)
    }

    /// Whether the inode that has the new name already is the one that moves. Then the two
    /// names have to be one, or two links of a file.
    #[inline(never)]
    fn is_one(
        &mut self,
        (from, old): (u64, &[u8]),
        (to, new): (u64, &[u8]),
        moving: &Moving,
    ) -> Outcome<bool, D> {
        let found = &moving.victim.entry;
        let Resolved { entry, inode, .. } = &moving.from;
        if found.inode != entry.inode {
            return Ok(false);
        }
        let one = (from, entry.key) == (to, found.key);
        if !one && (inode.is_directory() || inode.links < 2) {
            self.twins(&[(from, old), (to, new)])?;
        }
        Ok(true)
    }

    #[inline(never)]
    fn twins(&mut self, places: &[(u64, &[u8]); 2]) -> Outcome<(), D> {
        self.look(|view, work| ruled(view, work, |view, work| check_twins(view, places, work)))
    }

    /// Whether the directory `start` is `ancestor` or lies below it.
    #[inline(never)]
    fn reaches(&mut self, start: u64, ancestor: u64) -> Outcome<bool, D> {
        self.look(|view, work| {
            ruled(view, work, |view, work| {
                climb(view, start, ancestor, work.near)
            })
        })
    }

    /// Find the place of the new name and take what the rename needs. In one directory the
    /// old entry can leave its place to the new one, even if both together would not fit.
    /// Then the index of the old one comes back.
    #[inline(never)]
    fn need_room(&mut self, moving: &Moving, fate: Option<&Fate>, new: &[u8]) -> Outcome<Room, D> {
        let same = moving.is_inside();
        let length = Payload::length(new);
        let ready = self.measure(1, moving.to.tree().as_ref(), moving.key, length)?;
        let spare = if same {
            self.spare::<Directory>(1, moving.from.entry.key, length)
        } else {
            None
        };
        if spare.is_none() && ready.too_high {
            return Err(NameError::Height);
        }
        let fresh = if spare.is_some() { 0 } else { ready.fresh };
        let near = self.plan.anchor().inode_root;
        let goal = self.work.place(1).unwrap_or(near);
        let mut released = slots_for(moving.from.dir.root().level(), same && fresh > 0);
        if fate.is_some_and(Fate::is_gone) {
            released += slots_for(self.plan.anchor().inode_root_level, false);
        }
        Ok(Room {
            released,
            wanted: (fresh, goal),
            spare,
        })
    }

    /// Move the name. `arrived` gets what that did to the tree of the new parent, and then
    /// `left` to the one of the old parent.
    #[inline(always)]
    fn carry(
        &mut self,
        moving: &Moving,
        new: &[u8],
        spare: Option<usize>,
        arrived: &mut Change,
        left: &mut Option<Change>,
    ) -> Outcome<(), D> {
        let Resolved { dir, entry, .. } = &moving.from;
        let moves = (entry.inode, entry.kind);
        if let Some(gone) = spare {
            self.swap_name(&moving.to, moving.key, moves, new, gone)?;
            *arrived = Change {
                root: moving.to.tree().map(|r| (r.address(), r.level())),
                added: 0,
                removed: 0,
            };
            return Ok(());
        }
        *arrived = self.add_name(&moving.to, moving.key, moves, new)?;
        // The new name can have moved the root under which the old one lies.
        let mut root = dir.root();
        if let Some((address, level)) = arrived.root.filter(|_| moving.is_inside()) {
            root = root.moved(address, level);
        }
        *left = Some(self.remove_entry(&root, dir.number, entry.key)?);
        Ok(())
    }

    /// The records of both parents and of the inode after a move.
    #[inline(never)]
    fn follow_move(
        &mut self,
        moving: &Moving,
        arrived: &Change,
        left: Option<&Change>,
        now: Timestamp,
    ) -> Outcome<(), D> {
        let Resolved { dir, entry, inode } = &moving.from;
        // Subdirectories that each parent wins or loses.
        let is_dir = inode.is_directory();
        let loses = -i32::from(is_dir);
        let wins = i32::from(is_dir && !moving.replaces);
        let (from, to, moved) = (dir.number, moving.to.number, entry.inode);
        if moving.is_inside() {
            self.update(from, Some(moved), |dir| {
                dir.stamp(now, true);
                dir.relink(loses + wins)?;
                dir.follow(&Change {
                    root: left.map_or(arrived.root, |l| l.root),
                    added: arrived.added,
                    removed: left.map_or(0, |l| l.removed),
                })
            })?;
        } else {
            self.update(from, Some(moved), |dir| {
                dir.stamp(now, true);
                dir.relink(loses)?;
                left.map_or(Ok(()), |left| dir.follow(left))
            })?;
            self.update(to, None, |dir| {
                dir.stamp(now, true);
                dir.relink(wins)?;
                dir.follow(arrived)
            })?;
        }
        self.update(moved, None, |r| {
            r.stamp(now, false);
            if is_dir {
                r.type_word = to;
            }
            Ok(())
        })
    }

    /// See [`Namespace::link`]. `linked` gets the record of the file.
    #[inline(always)]
    fn link(
        &mut self,
        (file, parent): (InodeId, InodeId),
        name: &[u8],
        now: Timestamp,
        linked: &mut InodeRecord,
    ) -> Outcome<(), D> {
        let placed = &mut self.plot()?.placed;
        let (parent, file) = (self.here(parent)?, self.here(file)?);
        self.directory(parent, &mut placed.dir)?;
        let kind = self.join_name(file, name, placed)?;
        self.make_link((placed, kind), name, now, linked)
    }

    /// The rest of a link.
    #[inline(never)]
    fn make_link(
        &mut self,
        (placed, kind): (&Placed, u8),
        name: &[u8],
        now: Timestamp,
        linked: &mut InodeRecord,
    ) -> Outcome<(), D> {
        let wanted = placed.wanted;
        self.reserve(Operation::Link, Purpose::Ordinary, 0, wanted, 0)?;
        let result = self.add_link((placed, kind), name, now, linked);
        self.finish(result)
    }

    /// See [`Namespace::create_unnamed`]. Gives the number of the inode.
    #[inline(never)]
    fn create_unnamed(&mut self, attributes: &Attributes, now: Timestamp) -> Outcome<u64, D> {
        let (number, of_inode) = self.next_number()?;
        if self.orphan_of(number)?.is_some() {
            // `pair` has refused a record without an inode.
            return Err(NameError::Exists);
        }
        let fresh = self.find_orphan(1, number)?;
        let wanted = [of_inode, (fresh, self.near_orphans())];
        self.reserve(Operation::Create, Purpose::Ordinary, 0, wanted, 0)?;
        let result = self.add_unnamed(number, attributes, now);
        self.finish(result)?;
        Ok(number)
    }

    /// The changes of [`Self::create_unnamed`].
    #[inline(never)]
    fn add_unnamed(
        &mut self,
        number: u64,
        attributes: &Attributes,
        now: Timestamp,
    ) -> Outcome<(), D> {
        let record = InodeRecord {
            number,
            generation: self.plan.sequence(),
            mode: mode::S_IFREG | attributes.permissions,
            uid: attributes.uid,
            gid: attributes.gid,
            atime: now,
            mtime: now,
            ctime: now,
            birth: now,
            change: 1,
            ..InodeRecord::default()
        };
        let orphan = OrphanRecord {
            inode: number,
            kind: OrphanKind::Unlinked,
            cursor: 0,
        };
        self.add_inode(&record)?;
        let mut pool = self.pool(1);
        self.put_orphan(1, &orphan, &mut pool)
    }

    /// See [`Namespace::unlink`] and [`Namespace::rmdir`].
    #[inline(always)]
    fn take(
        &mut self,
        parent: InodeId,
        name: &[u8],
        now: Timestamp,
        is_dir: bool,
        is_open: &dyn Fn(u64) -> bool,
    ) -> Outcome<(), D> {
        let found = &mut self.plot()?.moving.from;
        self.part(parent, name, is_dir, found)?;
        let fate = self.fate(&found.inode, is_open)?;
        self.remove_name(found, &fate, now)
    }

    /// The rest of a removal.
    #[inline(never)]
    fn remove_name(&mut self, found: &Resolved, fate: &Fate, now: Timestamp) -> Outcome<(), D> {
        let inodes = if fate.is_gone() {
            slots_for(self.plan.anchor().inode_root_level, false)
        } else {
            0
        };
        let released = inodes + slots_for(found.dir.root().level(), false);
        self.reserve(
            Operation::Unlink,
            Purpose::Deletion,
            released,
            [(0, 0), (0, 0)],
            fate.fresh,
        )?;
        // One after the other, so that no part stands on another one.
        let mut result = self.mourn(fate);
        if result.is_ok() {
            result = self.depart(found, now);
        }
        if result.is_ok() {
            result = self.drop_link(&found.inode, fate, now);
        }
        self.finish(result)
    }

    /// See [`Namespace::rename`].
    #[inline(always)]
    fn rename(
        &mut self,
        from: (InodeId, &[u8]),
        to: (InodeId, &[u8]),
        replace: bool,
        now: Timestamp,
        is_open: &dyn Fn(u64) -> bool,
    ) -> Outcome<Renamed, D> {
        let moving = &mut self.plot()?.moving;
        if !self.find_move(from, to, replace, moving)? {
            return Ok(Renamed::Unchanged);
        }
        let fate = match moving.gone() {
            Some(victim) => Some(self.fate(victim, is_open)?),
            None => None,
        };
        let room = self.need_room(moving, fate.as_ref(), to.1)?;
        self.reserve(
            Operation::ReplacingRename,
            Purpose::TreeGrowth,
            room.released,
            [(0, 0), room.wanted],
            fate.as_ref().map_or(0, |f| f.fresh),
        )?;
        let goes = moving.gone().zip(fate.as_ref());
        let mut result = goes.map_or(Ok(()), |(_, fate)| self.mourn(fate));
        if result.is_ok() {
            result = self.relocate(moving, to.1, now, room.spare);
        }
        if let (Ok(()), Some((victim, fate))) = (&result, goes) {
            result = self.drop_link(victim, fate, now);
        }
        self.finish(result)?;
        Ok(Renamed::Moved)
    }

    /// Move the name, and say so in the records of both parents and of the inode.
    #[inline(never)]
    fn relocate(
        &mut self,
        moving: &Moving,
        new: &[u8],
        now: Timestamp,
        spare: Option<usize>,
    ) -> Outcome<(), D> {
        let (mut arrived, mut left) = (Change::NONE, None);
        self.carry(moving, new, spare, &mut arrived, &mut left)?;
        self.follow_move(moving, &arrived, left.as_ref(), now)
    }
}

impl Moving {
    /// Both names are in one directory.
    const fn is_inside(&self) -> bool {
        self.from.dir.number == self.to.number
    }
    /// The rules for a name that is another inode's, or nobody's. `turns` for a directory
    /// that gets another parent.
    #[inline(never)]
    fn allowed<E>(&self, turns: bool) -> Result<(), NameError<E>> {
        if let Some(victim) = self.gone() {
            if victim.number == ROOT_INODE {
                return Err(NameError::Root);
            }
            victim.gives_way(self.from.inode.is_directory())?;
        } else if turns && self.to.links == u32::MAX {
            return Err(NameError::Links);
        }
        if self.is_full {
            return Err(NameError::BucketFull);
        }
        Ok(())
    }

    /// The inode that gives way.
    fn gone(&self) -> Option<&Brief> {
        self.replaces.then_some(&self.victim.inode)
    }
}

impl Brief {
    /// Whether an inode with this name can give way: a directory without an entry to a
    /// directory, anything else to anything else. The check of a directory's record has
    /// shown that one without an entry counts no subdirectory either.
    fn gives_way<E>(&self, to_dir: bool) -> Result<(), NameError<E>> {
        match (to_dir, self.is_directory()) {
            (true, false) => Err(NameError::NotDirectory),
            (false, true) => Err(NameError::IsDirectory),
            (true, true) if !self.is_empty => Err(NameError::NotEmpty),
            _ => Ok(()),
        }
    }
}

/// Slots for the released blocks of one removal from the tree of `record`.
/// An insertion before it can add a level.
pub(crate) fn slots_for(level: u8, grows: bool) -> usize {
    most_released((level + u8::from(grows)).min(7))
}

/// The record that `fill` leaves in the place of the result, so that there is one of it.
#[inline(always)]
pub(crate) fn recorded<E>(
    fill: impl FnOnce(&mut InodeRecord) -> Result<(), NameError<E>>,
) -> Result<InodeRecord, NameError<E>> {
    let mut made = Ok(InodeRecord::default());
    if let Ok(record) = &mut made
        && let Err(error) = fill(record)
    {
        made = Err(error);
    }
    made
}

fn checked_name<E>(name: &[u8]) -> Result<(), NameError<E>> {
    check_name(name).map_err(NameError::Name)
}

impl<'a, 's, 'l, D: ReadBlocks, P: Pages + ?Sized, W: Memory> Namespace<'_, 'a, 's, 'l, D, P, W> {
    #[inline(always)]
    pub(crate) fn edit<'e, 'p, Q: Pages + ?Sized>(
        &'e mut self,
        plan: &'e mut Plan<'p, Q>,
    ) -> Outcome<Editing<'e, 'a, 's, 'l, 'p, D, P, Q>, D> {
        self.ledger.ready(self.writer, plan)?;
        Ok(Editor::new(
            &mut *self.device,
            self.writer,
            &mut *self.ledger,
            plan,
            self.work.lend(),
            &mut self.counts,
        ))
    }

    /// Create an inode without contents and return its record. The inode
    /// generation is the sequence of the transaction.
    pub fn create<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        parent: InodeId,
        name: &[u8],
        new: NewInode,
        attributes: &Attributes,
        now: Timestamp,
    ) -> Outcome<InodeRecord, D> {
        let new = New {
            kind: new.file_type(),
            device: new.device(),
            operation: Operation::Create,
            attributes,
            now,
        };
        let mut e = self.edit(plan)?;
        recorded(|record| e.run(|e| e.create(parent, name, &new, record, |_, _, _| Ok(()))))
    }

    /// Give a file another name. Returns its record with the new link.
    pub fn link<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        file: InodeId,
        parent: InodeId,
        name: &[u8],
        now: Timestamp,
    ) -> Outcome<InodeRecord, D> {
        checked_name(name)?;
        if !check_time(now) {
            return Err(NameError::Attributes);
        }
        let mut e = self.edit(plan)?;
        recorded(|linked| e.run(|e| e.link((file, parent), name, now, linked)))
    }

    /// Create an empty file without a name, for `O_TMPFILE`. It has an orphan record
    /// from the start. After the commit, [`Opens::adopt`] makes the first reference
    /// to it. Without one it is reclaimed. To give it a name is not possible yet.
    ///
    /// [`Opens::adopt`]: super::opens::Opens::adopt
    pub fn create_unnamed<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        attributes: &Attributes,
        now: Timestamp,
    ) -> Outcome<Unnamed, D> {
        if attributes.permissions > 0o7777 || !check_time(now) {
            return Err(NameError::Attributes);
        }
        let made = (plan.sequence(), plan.key());
        let number = self
            .edit(plan)?
            .run(|e| e.create_unnamed(attributes, now))?;
        Ok(Unnamed {
            id: InodeId {
                group: self.writer.context().group.id(),
                number,
            },
            generation: made.0,
            plan: made.1,
        })
    }

    /// Remove a name of a file. With its last name an unused file without blocks goes
    /// at once. Any other one becomes an orphan: open references keep it whole, and
    /// [`Files::reclaim`](super::files::Files::reclaim) removes it later.
    pub fn unlink<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        parent: InodeId,
        name: &[u8],
        now: Timestamp,
    ) -> Outcome<(), D> {
        self.take(plan, parent, name, now, false)
    }

    /// Remove an empty directory. One that is in use becomes an orphan, too. It has
    /// no entry, finds no name and takes none: every operation in it is `NotFound`.
    pub fn rmdir<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        parent: InodeId,
        name: &[u8],
        now: Timestamp,
    ) -> Outcome<(), D> {
        self.take(plan, parent, name, now, true)
    }

    fn take<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        parent: InodeId,
        name: &[u8],
        now: Timestamp,
        is_dir: bool,
    ) -> Outcome<(), D> {
        if is_dir && matches!(name, b".") && parent.number == ROOT_INODE {
            return Err(NameError::Root);
        }
        checked_name(name)?;
        if !check_time(now) {
            return Err(NameError::Attributes);
        }
        let is_open = self.is_open;
        self.edit(plan)?
            .run(|e| e.take(parent, name, now, is_dir, is_open))
    }

    /// Give the inode `old` of the directory `from` the name `new` in the
    /// directory `to`. With `replace`, an existing file gives way to a file and
    /// an empty directory to a directory. Without it any existing name refuses.
    #[allow(clippy::too_many_arguments)]
    pub fn rename<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        from: InodeId,
        old: &[u8],
        to: InodeId,
        new: &[u8],
        replace: bool,
        now: Timestamp,
    ) -> Outcome<Renamed, D> {
        if from.number == ROOT_INODE && old == b"." {
            return Err(NameError::Root);
        }
        checked_name(old)?;
        checked_name(new)?;
        if !check_time(now) {
            return Err(NameError::Attributes);
        }
        let is_open = self.is_open;
        self.edit(plan)?
            .run(|e| e.rename((from, old), (to, new), replace, now, is_open))
    }
}

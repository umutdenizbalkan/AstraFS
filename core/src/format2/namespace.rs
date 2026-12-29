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

use super::{
    alloc::{Allocator, Mark, Need, Operation, Plan, PlanError, Purpose},
    anchor::Anchor,
    dir::MAX_NAME,
    envelope::{MAX_INODE, Owner},
    error::{Error, Field, Problem, Structure},
    inode::{Device, FileType, InodeLeaf, InodeRecord, RECORD, Timestamp, fork, mode},
    journal::{
        storage::{Pages, Resource, ResourceError},
        writer::GroupWriter,
    },
    mutate::{Change, Editor, Pool, PrepareError, Ready, Workspace, most_released},
    names::{
        Entry, InodeId, Judged, NameError, ROOT_INODE, Slot, blame, check_name, check_next_inode,
        check_twins, directory, find, inode, is_below, is_empty, judge, live_directory,
        next_inode_error, probe, record_error, recount_directory, recount_inodes, sound_directory,
        target,
    },
    opens::Unnamed,
    orphan::{OrphanKind, OrphanRecord},
    tree::{Directory, Inodes, Root, Stop, descend, directory_root, inode_root, owner_of},
    view::{Counts, View, ViewError},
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
pub struct Namespace<'n, 'a, 's, 'l, D, P: Pages + ?Sized> {
    pub device: &'n mut D,
    pub writer: &'n GroupWriter<'a, 's, P>,
    pub ledger: &'n mut Allocator<'l>,
    pub work: &'n mut Workspace,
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

struct Resolved {
    dir: InodeRecord,
    entry: Entry,
    inode: InodeRecord,
}

/// The stored form of an entry: inode, type, length, name.
struct Payload {
    bytes: [u8; 10 + MAX_NAME],
    length: usize,
}

impl Payload {
    /// `name` has passed [`check_name`].
    fn new(inode: u64, kind: u8, name: &[u8]) -> Self {
        let length = 10 + name.len();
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

/// The tree of a directory, with its owner also when it has no block.
fn tree_of(record: &InodeRecord) -> (Root<Directory>, bool) {
    match directory_root(record) {
        Ok(Some(root)) => (root, true),
        _ => (Root::empty(owner_of(record)), false),
    }
}

pub(crate) const fn check_time(now: Timestamp) -> bool {
    now.nanoseconds < 1_000_000_000
}

/// What an inode comes to when it loses a name.
struct Fate {
    /// This was its last one.
    last: bool,
    /// Then the record under which it stays until it is reclaimed, and the place of
    /// that. None if nobody uses the inode and it holds nothing: it goes at once.
    orphan: Option<(OrphanRecord, Ready)>,
}

impl Fate {
    const fn is_gone(&self) -> bool {
        self.last && self.orphan.is_none()
    }

    /// New blocks of the orphan tree.
    const fn fresh(&self) -> usize {
        match &self.orphan {
            Some((_, ready)) => ready.fresh,
            None => 0,
        }
    }
}

impl<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized> Editing<'_, '_, '_, '_, '_, D, P, Q> {
    pub(crate) fn here(&self, id: InodeId) -> Outcome<u64, D> {
        if id.group != self.writer.context().group.id() {
            return Err(NameError::CrossGroup);
        }
        Ok(id.number)
    }

    fn directory(&mut self, number: u64) -> Outcome<InodeRecord, D> {
        self.look(|view, work| directory(view, number, &mut work.near))
    }

    /// The directory, its entry `name` and the inode that it names.
    fn resolve(&mut self, parent: u64, name: &[u8]) -> Outcome<Resolved, D> {
        self.look(|view, work| {
            judge(view, |view| {
                let dir = match live_directory(view, parent, &mut work.near)? {
                    Ok(dir) => dir,
                    Err(error) => return Ok(Err(error)),
                };
                let entry = find(view, &dir, name, &mut work.paths[1])?;
                let entry = entry.ok_or(NameError::NotFound)?;
                let found = target(view, parent, &entry, &mut work.near)?;
                Ok(found.map(|inode| Resolved { dir, entry, inode }))
            })
        })
    }

    fn probe(&mut self, dir: &InodeRecord, name: &[u8]) -> Outcome<Slot, D> {
        let (root, exists) = tree_of(dir);
        let root = exists.then_some(&root);
        self.look(|view, work| probe(view, root, name, &mut work.paths[1]))
    }

    /// Decide what becomes of `record` without the name that goes. The walk to the
    /// place of its orphan record stays in the first path.
    fn fate(&mut self, record: &InodeRecord, is_open: &dyn Fn(u64) -> bool) -> Outcome<Fate, D> {
        let is_dir = record.file_type() == Some(FileType::Directory);
        if !is_dir && record.links > 1 {
            return Ok(Fate {
                last: false,
                orphan: None,
            });
        }
        let number = record.number;
        let before = match self.plan.anchor().orphan_root {
            0 => None,
            _ => self.pair(number)?.1,
        };
        let holds = record.blocks != 0 || matches!(record.data_format, fork::EXTENTS | fork::TREE);
        if before.is_none() && !holds && !is_open(number) {
            self.check_counts(number, u64::from(is_dir))?;
            return Ok(Fate {
                last: true,
                orphan: None,
            });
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
        let ready = self.find_orphan(0, number)?;
        Ok(Fate {
            last: true,
            orphan: Some((orphan, ready)),
        })
    }

    /// The next inode number with the walk to its place, on the first path.
    fn next_number(&mut self) -> Outcome<(Root<Inodes>, Ready, u64), D> {
        let anchor = *self.plan.anchor();
        let number = anchor.next_inode;
        if number > MAX_INODE {
            return Err(NameError::InodeNumbers);
        }
        let inodes = inode_root(&anchor);
        let ready = self.prepare(0, Some(&inodes), number, RECORD)?;
        if !ready.path.leaf().is_some_and(Stop::is_end) {
            // The counter lies above every inode of the tree.
            return Err(self.damaged(next_inode_error(number), check_next_inode));
        }
        Ok((inodes, ready, number))
    }

    /// Store a new inode in the place of [`Self::next_number`] and count it.
    fn add_inode(
        &mut self,
        inodes: &Root<Inodes>,
        ready: &Ready,
        record: &InodeRecord,
        pool: &mut Pool,
    ) -> Outcome<(), D> {
        let mut body = [0; RECORD];
        record.write(&mut body);
        let grown = self.insert(0, inodes, ready, record.number, &body, pool)?;
        let (address, level) = grown.root.unwrap_or((inodes.address(), inodes.level()));
        let is_dir = record.file_type() == Some(FileType::Directory);
        self.set_anchor(|a| {
            a.inode_root = address;
            a.inode_root_level = level;
            a.next_inode += 1;
            a.inodes += 1;
            a.directories += u64::from(is_dir);
        })
    }

    /// Store a new inode with its first name. `fill` gives it contents, with a place
    /// near its record. It comes before the first change, so its refusal undoes all.
    pub(crate) fn create(
        &mut self,
        parent: InodeId,
        name: &[u8],
        new: &New<'_>,
        fill: impl FnOnce(&mut Self, &mut InodeRecord, u64) -> Outcome<(), D>,
    ) -> Outcome<InodeRecord, D> {
        let e = self;
        checked_name(name)?;
        let (attributes, now) = (new.attributes, new.now);
        if attributes.permissions > 0o7777 || !check_time(now) {
            return Err(NameError::Attributes);
        }
        let parent = e.here(parent)?;
        let dir = e.directory(parent)?;
        let key = match e.probe(&dir, name)? {
            Slot::Found(_) => return Err(NameError::Exists),
            Slot::Full => return Err(NameError::BucketFull),
            Slot::Free(key) => key,
        };
        let is_dir = new.kind == FileType::Directory;
        if is_dir && dir.links == u32::MAX {
            return Err(NameError::Links);
        }
        let (inodes, of_inode, number) = e.next_number()?;
        let (root, exists) = tree_of(&dir);
        let payload = Payload::new(number, new.kind.entry_kind(), name);
        let of_name = e.prepare(1, exists.then_some(&root), key, payload.length)?;
        let near = of_inode.path.leaf().map_or(0, |l| l.envelope.address);
        let goal = of_name.path.leaf().map_or(near, |l| l.envelope.address);
        let wanted = [(of_inode.fresh, near), (of_name.fresh, goal)];
        let (mark, mut pools) = e.reserve(new.operation, Purpose::Ordinary, 0, wanted, 0)?;

        let mut record = InodeRecord {
            number,
            generation: e.plan.sequence(),
            mode: new.kind.mode() | attributes.permissions,
            links: 1 + u32::from(is_dir),
            uid: attributes.uid,
            gid: attributes.gid,
            atime: now,
            mtime: now,
            ctime: now,
            birth: now,
            change: 1,
            type_word: if is_dir {
                parent
            } else {
                new.device.map_or(0, Device::type_word)
            },
            ..InodeRecord::default()
        };
        if let Err(error) = fill(e, &mut record, near) {
            e.ledger.rewind(e.writer, e.plan, &mark);
            return Err(error);
        }
        let result = (|| {
            e.add_inode(&inodes, &of_inode, &record, &mut pools[0])?;
            let named = e.insert(1, &root, &of_name, key, payload.get(), &mut pools[1])?;
            e.update(parent, None, |dir| {
                dir.stamp(now, true);
                dir.relink(i32::from(is_dir))?;
                dir.follow(&named)
            })
        })();
        e.finish(&mark, result)?;
        Ok(record)
    }

    /// Promise an operation and allocate the blocks of its two insertions, and
    /// `orphans` blocks for an orphan record. Those come out of the share for
    /// deletions. Undoes all on refusal.
    pub(crate) fn reserve(
        &mut self,
        operation: Operation,
        purpose: Purpose,
        released: usize,
        wanted: [(usize, u64); 2],
        orphans: usize,
    ) -> Outcome<(Mark, [Pool; 3]), D> {
        let slots = self.plan.release_slots();
        if released > slots {
            let error = ResourceError {
                resource: Resource::Records,
                limit: slots as u64,
                needed: released as u64,
            };
            return Err(PlanError::Resource(error).into());
        }
        let mark = self.ledger.mark(self.plan);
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
        let mut pools = [Pool::default(); 3];
        let near = self.near_orphans();
        let wanted = [
            (wanted[0], purpose),
            (wanted[1], purpose),
            ((orphans, near), Purpose::Deletion),
        ];
        for (pool, ((blocks, goal), purpose)) in pools.iter_mut().zip(wanted) {
            match self.supply(blocks, goal, purpose) {
                Ok(full) => *pool = full,
                Err(error) => {
                    self.ledger.rewind(self.writer, self.plan, &mark);
                    return Err(error.into());
                }
            }
        }
        Ok((mark, pools))
    }

    /// End an operation. After a failure its part of the plan is no use.
    pub(crate) fn finish<T>(&mut self, mark: &Mark, result: Outcome<T, D>) -> Outcome<T, D> {
        match result {
            Ok(value) => {
                self.ledger.complete(self.plan, mark);
                Ok(value)
            }
            Err(error) => {
                self.plan.spoil();
                Err(error)
            }
        }
    }

    /// Two numbers that must agree do not. Operations keep them in step, so
    /// the committed state is wrong, unless the caller has staged something
    /// itself. Then `ask` has to find the damage in the committed state. It
    /// may use all working pages.
    pub(crate) fn damaged(
        &mut self,
        error: Error,
        ask: impl FnOnce(&mut View<'_, D>, &mut Workspace) -> Outcome<Judged<()>, D>,
    ) -> NameError<D::Error> {
        if self.plan.consistent() {
            self.writer.fault();
            return ViewError::Structure(error).into();
        }
        self.look(|view, work| blame(view, error, |view| ask(view, work)))
    }

    /// An inode that was there a moment ago is not.
    fn lost(&mut self, number: u64) -> NameError<D::Error> {
        self.damaged(missing(number), |view, work| {
            Ok(inode(view, number, &mut work.near)?.map_or(Err(missing(number)), |_| Ok(())))
        })
    }

    /// Change an inode record in place. A change that a directory's numbers do
    /// not allow is held against its tree. `child` may be a subdirectory that
    /// shows a link.
    pub(crate) fn update(
        &mut self,
        number: u64,
        child: Option<u64>,
        change: impl FnOnce(&mut InodeRecord) -> Judged<()>,
    ) -> Outcome<(), D> {
        let root = inode_root(self.plan.anchor());
        let path = self.look(|view, work| descend(view, &root, number, &mut work.paths[0]))?;
        let record = path.leaf().filter(|l| l.exact).and_then(|l| {
            let page = &self.work.paths[0][path.depth - 1];
            InodeLeaf::checked(page, &l.envelope).record(l.index)
        });
        let Some(mut record) = record else {
            return Err(self.lost(number));
        };
        if let Err(error) = change(&mut record) {
            return Err(self.damaged(error, |view, work| {
                recount_directory(view, number, child, work)
            }));
        }
        let mut body = [0; RECORD];
        record.write(&mut body);
        let ready = Ready {
            path,
            fresh: 0,
            too_high: false,
        };
        self.insert(0, &root, &ready, number, &body, &mut Pool::default())?;
        Ok(())
    }

    pub(crate) fn set_anchor(&mut self, change: impl FnOnce(&mut Anchor)) -> Outcome<(), D> {
        let mut anchor = *self.plan.anchor();
        change(&mut anchor);
        self.ledger.change_anchor(self.writer, self.plan, &anchor)?;
        Ok(())
    }

    /// Remove an inode record and count it out of the anchor.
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
            let ask =
                |view: &mut View<'_, D>, work: &mut Workspace| recount_inodes(view, number, work);
            return Err(self.damaged(error, ask));
        }
        Ok(())
    }

    fn remove_entry(&mut self, root: &Root<Directory>, key: u64) -> Outcome<Change, D> {
        if let Some(change) = self.remove(1, root, key)? {
            return Ok(change);
        }
        // The bucket search of this operation has found it.
        let problem = Problem::Unknown { value: key };
        let error = Error::new(Structure::DirEntry, Field::Key, problem);
        let owner = root.owner();
        Err(self.damaged(error, |view, work| match owner {
            Owner::Inode { number, .. } => recount_directory(view, number, None, work),
            _ => Ok(Ok(())),
        }))
    }

    /// The orphan record of an inode that loses its last name. Comes first, while the
    /// walk of [`Self::fate`] is at hand.
    fn mourn(&mut self, fate: &Fate, pool: &mut Pool) -> Outcome<(), D> {
        match &fate.orphan {
            Some((orphan, ready)) => self.put_orphan(0, ready, orphan, pool),
            None => Ok(()),
        }
    }

    /// The record of an inode that has lost a name: one link less, none, or gone.
    fn drop_link(&mut self, record: &InodeRecord, fate: &Fate, now: Timestamp) -> Outcome<(), D> {
        let is_dir = record.file_type() == Some(FileType::Directory);
        if fate.is_gone() {
            return self.remove_inode(record.number, u64::from(is_dir));
        }
        self.update(record.number, None, |r| {
            r.links = if fate.last { 0 } else { r.links - 1 };
            r.stamp(now, false);
            Ok(())
        })
    }
}

const fn missing(number: u64) -> Error {
    Error::new(
        Structure::InodeRecord,
        Field::InodeNumber,
        Problem::Unknown { value: number },
    )
}

/// Slots for the released blocks of one removal from the tree of `record`.
/// An insertion before it can add a level.
pub(crate) fn slots_for(level: u8, grows: bool) -> usize {
    most_released((level + u8::from(grows)).min(7))
}

fn checked_name<E>(name: &[u8]) -> Result<(), NameError<E>> {
    check_name(name).map_err(NameError::Name)
}

impl<'a, 's, 'l, D: ReadBlocks, P: Pages + ?Sized> Namespace<'_, 'a, 's, 'l, D, P> {
    pub(crate) fn edit<'e, 'p, Q: Pages + ?Sized>(
        &'e mut self,
        plan: &'e mut Plan<'p, Q>,
    ) -> Outcome<Editing<'e, 'a, 's, 'l, 'p, D, P, Q>, D> {
        self.ledger.ready(self.writer, plan)?;
        Ok(Editor {
            device: &mut *self.device,
            writer: self.writer,
            ledger: &mut *self.ledger,
            plan,
            work: &mut *self.work,
            counts: &mut self.counts,
            gone: None,
        })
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
        self.edit(plan)?
            .create(parent, name, &new, |_, _, _| Ok(()))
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
        let (parent, file) = (e.here(parent)?, e.here(file)?);
        let dir = e.directory(parent)?;
        let slot = e.probe(&dir, name)?;
        if let Slot::Found(_) = slot {
            return Err(NameError::Exists);
        }
        let found = e.look(|view, work| inode(view, file, &mut work.near))?;
        let record = found.filter(|r| r.links != 0).ok_or(NameError::NotFound)?;
        let kind = match record.file_type() {
            Some(FileType::Directory) | None => return Err(NameError::IsDirectory),
            Some(kind) => kind.entry_kind(),
        };
        if record.links == u32::MAX {
            return Err(NameError::Links);
        }
        let Slot::Free(key) = slot else {
            return Err(NameError::BucketFull);
        };
        let (root, exists) = tree_of(&dir);
        let payload = Payload::new(file, kind, name);
        let ready = e.prepare(1, exists.then_some(&root), key, payload.length)?;
        let near = e.plan.anchor().inode_root;
        let goal = ready.path.leaf().map_or(near, |l| l.envelope.address);
        let wanted = [(0, 0), (ready.fresh, goal)];
        let (mark, mut pools) = e.reserve(Operation::Link, Purpose::Ordinary, 0, wanted, 0)?;
        let mut linked = InodeRecord::default();
        let result = (|| {
            let named = e.insert(1, &root, &ready, key, payload.get(), &mut pools[1])?;
            e.update(file, None, |r| {
                r.links += 1;
                r.stamp(now, false);
                linked = *r;
                Ok(())
            })?;
            e.update(parent, None, |dir| {
                dir.stamp(now, true);
                dir.follow(&named)
            })
        })();
        e.finish(&mark, result)?;
        Ok(linked)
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
        let mut e = self.edit(plan)?;
        let (inodes, of_inode, number) = e.next_number()?;
        let near = of_inode.path.leaf().map_or(0, |l| l.envelope.address);
        if let (_, Some(_)) = e.pair(number)? {
            // `pair` has refused a record without an inode.
            return Err(NameError::Exists);
        }
        let ready = e.find_orphan(1, number)?;
        let wanted = [(of_inode.fresh, near), (ready.fresh, e.near_orphans())];
        let (mark, mut pools) = e.reserve(Operation::Create, Purpose::Ordinary, 0, wanted, 0)?;
        let record = InodeRecord {
            number,
            generation: e.plan.sequence(),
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
        let result = (|| {
            e.add_inode(&inodes, &of_inode, &record, &mut pools[0])?;
            e.put_orphan(1, &ready, &orphan, &mut pools[1])
        })();
        e.finish(&mark, result)?;
        Ok(Unnamed {
            id: InodeId {
                group: e.writer.context().group.id(),
                number,
            },
            generation: record.generation,
            plan: e.plan.key(),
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
        let mut e = self.edit(plan)?;
        let parent = e.here(parent)?;
        let Resolved {
            dir,
            entry,
            inode: record,
        } = e.resolve(parent, name)?;
        if record.number == ROOT_INODE {
            return Err(NameError::Root);
        }
        match (is_dir, record.file_type() == Some(FileType::Directory)) {
            (true, false) => return Err(NameError::NotDirectory),
            (false, true) => return Err(NameError::IsDirectory),
            _ => {}
        }
        if is_dir {
            check_empty(&record)?;
        }
        let fate = e.fate(&record, is_open)?;
        let (root, _) = tree_of(&dir);
        let inodes = if fate.is_gone() {
            slots_for(e.plan.anchor().inode_root_level, false)
        } else {
            0
        };
        let released = inodes + slots_for(root.level(), false);
        let (mark, mut pools) = e.reserve(
            Operation::Unlink,
            Purpose::Deletion,
            released,
            [(0, 0), (0, 0)],
            fate.fresh(),
        )?;
        let result = (|| {
            e.mourn(&fate, &mut pools[2])?;
            let named = e.remove_entry(&root, entry.key)?;
            e.update(parent, Some(record.number), |dir| {
                dir.stamp(now, true);
                dir.relink(-i32::from(is_dir))?;
                dir.follow(&named)
            })?;
            e.drop_link(&record, &fate, now)
        })();
        e.finish(&mark, result)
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
        let mut e = self.edit(plan)?;
        let (from, to) = (e.here(from)?, e.here(to)?);
        let same = from == to;
        let Resolved {
            dir: source,
            entry,
            inode: moved,
        } = e.resolve(from, old)?;
        let into = if same { source } else { e.directory(to)? };
        if moved.number == ROOT_INODE {
            return Err(NameError::Root);
        }
        let slot = e.probe(&into, new)?;
        let is_dir = moved.file_type() == Some(FileType::Directory);
        let taken = matches!(slot, Slot::Found(_));
        if taken && !replace {
            return Err(NameError::Exists);
        }
        // The new name has to fit its inode, also if nothing will change.
        let target = if taken {
            Some(e.resolve(to, new)?)
        } else {
            None
        };
        if let Some(Resolved { entry: found, .. }) = &target
            && found.inode == entry.inode
        {
            let one = (from, entry.key) == (to, found.key);
            if !one && (is_dir || moved.links < 2) {
                let places = [(from, old), (to, new)];
                e.look(|view, work| judge(view, |view| check_twins(view, places, work)))?;
            }
            return Ok(Renamed::Unchanged);
        }
        if is_dir && !same && e.look(|v, w| is_below(v, to, moved.number, &mut w.near))? {
            return Err(NameError::Cycle);
        }

        // What gives way.
        let mut victim = None;
        if let Some(Resolved {
            entry: found,
            inode: record,
            ..
        }) = target
        {
            if record.number == ROOT_INODE {
                return Err(NameError::Root);
            }
            match (is_dir, record.file_type() == Some(FileType::Directory)) {
                (true, false) => return Err(NameError::NotDirectory),
                (false, true) => return Err(NameError::IsDirectory),
                (true, true) => check_empty(&record)?,
                (false, false) => {}
            }
            let fate = e.fate(&record, is_open)?;
            victim = Some((found, record, fate));
        }
        // Subdirectories that each parent wins or loses.
        let loses = -i32::from(is_dir);
        let wins = i32::from(is_dir) - i32::from(is_dir && taken);
        if !same && wins > 0 && into.links == u32::MAX {
            return Err(NameError::Links);
        }
        let key = match (slot, &victim) {
            (_, Some((found, ..))) => found.key,
            (Slot::Free(key), None) => key,
            _ => return Err(NameError::BucketFull),
        };

        let (old_root, _) = tree_of(&source);
        let (new_root, exists) = tree_of(&into);
        let payload = Payload::new(moved.number, entry.kind, new);
        let ready = e.measure(1, exists.then_some(&new_root), key, payload.length)?;
        // In one directory the old entry can leave its place to the new one,
        // even if both together would not fit.
        let spare = if same {
            e.spare::<Directory>(1, &ready, entry.key, payload.length)
        } else {
            None
        };
        if spare.is_none() && ready.too_high {
            return Err(NameError::Height);
        }
        let fresh = if spare.is_some() { 0 } else { ready.fresh };
        let near = e.plan.anchor().inode_root;
        let goal = ready.path.leaf().map_or(near, |l| l.envelope.address);
        let mut released = slots_for(old_root.level(), same && fresh > 0);
        if victim.as_ref().is_some_and(|v| v.2.is_gone()) {
            released += slots_for(e.plan.anchor().inode_root_level, false);
        }
        let (mark, mut pools) = e.reserve(
            Operation::ReplacingRename,
            Purpose::TreeGrowth,
            released,
            [(0, 0), (fresh, goal)],
            victim.as_ref().map_or(0, |v| v.2.fresh()),
        )?;
        let result = (|| {
            if let Some((_, _, fate)) = &victim {
                e.mourn(fate, &mut pools[2])?;
            }
            let body = payload.get();
            let mut arrived = Change {
                root: exists.then_some((new_root.address(), new_root.level())),
                added: 0,
                removed: 0,
            };
            let mut left = None;
            if let Some(gone) = spare {
                e.exchange(1, &new_root, &ready, gone, key, body)?;
            } else {
                arrived = e.insert(1, &new_root, &ready, key, body, &mut pools[1])?;
                let root = match arrived.root {
                    Some((address, level)) if same => old_root.moved(address, level),
                    _ => old_root,
                };
                left = Some(e.remove_entry(&root, entry.key)?);
            }
            if same {
                let all = Change {
                    root: left.map_or(arrived.root, |l| l.root),
                    added: arrived.added,
                    removed: left.map_or(0, |l| l.removed),
                };
                e.update(from, Some(moved.number), |dir| {
                    dir.stamp(now, true);
                    dir.relink(loses + wins)?;
                    dir.follow(&all)
                })?;
            } else {
                e.update(from, Some(moved.number), |dir| {
                    dir.stamp(now, true);
                    dir.relink(loses)?;
                    left.map_or(Ok(()), |left| dir.follow(&left))
                })?;
                e.update(to, None, |dir| {
                    dir.stamp(now, true);
                    dir.relink(wins)?;
                    dir.follow(&arrived)
                })?;
            }
            e.update(moved.number, None, |r| {
                r.stamp(now, false);
                if is_dir {
                    r.type_word = to;
                }
                Ok(())
            })?;
            match &victim {
                Some((_, record, fate)) => e.drop_link(record, fate, now),
                None => Ok(()),
            }
        })();
        e.finish(&mark, result)?;
        Ok(Renamed::Moved)
    }
}

/// A resolved directory without entries. The check of its record has shown that
/// it counts no subdirectory either.
const fn check_empty<E>(record: &InodeRecord) -> Result<(), NameError<E>> {
    if is_empty(record) {
        Ok(())
    } else {
        Err(NameError::NotEmpty)
    }
}

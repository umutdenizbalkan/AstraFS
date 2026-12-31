// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Names, inodes and parents of one group, read through a [`View`]
//! (META2c.2).
//!
//! Everything here is a point operation: a few paths of at most eight blocks
//! and at most one hash bucket. [`read_directory`] resumes from its cookie
//! alone, and [`is_below`] climbs at most as many parents as the anchor counts
//! directories.
//!
//! **Checks between trees.** An entry must lead to a live inode of its own
//! type, a subdirectory must name its directory as parent, and parents must
//! end at inode 1. A tree walk cannot see these rules. If one fails in a plan's
//! view, the same question is put to the committed state, and only a failure
//! there stops the group, as with [every failed check](super::tree). A count
//! that is wrong only against a changed tree is recounted there, up to 24
//! blocks.
//!
//! **Stack.** The functions behind these questions leave the failed checks of their walks
//! to [`judge`], which asks for the source when they have returned. And they return what an
//! operation needs of an inode, not its record of 256 bytes.

use super::{
    alloc::PlanError,
    dir::{KEY_LIMIT, MAX_NAME, entry_key},
    envelope::Owner,
    error::{Error, Field, Problem, Structure},
    inode::{FileType, InodeRecord, MAX_SYMLINK, fork},
    mutate::{Memory, Scratch, Work},
    reclaim::check_orphan,
    tree::{
        Directory, Inodes, Root, Stop, Tree, TreeError, directory_root, find_inode, inode_root,
        settle, settled, with_record,
    },
    view::{Origin, View, ViewError},
};
use crate::{Block, ReadBlocks};

/// The root directory of every group.
pub const ROOT_INODE: u64 = 1;
/// Names that one hash bucket can hold.
pub const BUCKET: u64 = 128;
/// The cookie after `..`. An entry with key `k` has the cookie `k + 3`.
const FIRST_ENTRY: u64 = 2;

/// An inode of a volume. Numbers are unique only inside their group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InodeId {
    /// One-based.
    pub group: u32,
    pub number: u64,
}

/// Why a name cannot be stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadName {
    Empty,
    /// More than 255 bytes.
    TooLong,
    /// A NUL byte or a slash.
    Byte(u8),
    /// `.` and `..` are not stored.
    Dot,
}

/// Why a symlink target cannot be stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadTarget {
    Empty,
    /// More than 4,095 bytes.
    TooLong,
    /// A NUL byte ends a path in Linux, so the target would come back shorter.
    Nul,
}

/// Why a namespace operation did not happen. The comment names the Linux error
/// for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameError<E> {
    /// A read or a check failed, or the group must be reopened (`EIO`).
    View(ViewError<E>),
    /// The plan or the ledger refused.
    Plan(PlanError<E>),
    /// `EINVAL`, or `ENAMETOOLONG` for [`BadName::TooLong`].
    Name(BadName),
    /// `ENOENT` for [`BadTarget::Empty`], `ENAMETOOLONG` for
    /// [`BadTarget::TooLong`], else `EINVAL`.
    Target(BadTarget),
    /// A permission outside `0o7777`, or a time with a second or more in its
    /// nanoseconds (`EINVAL`).
    Attributes,
    /// `ENOENT`.
    NotFound,
    /// `EEXIST`.
    Exists,
    /// `ENOTDIR`.
    NotDirectory,
    /// `EISDIR`, or `EPERM` for a hard link to a directory.
    IsDirectory,
    /// `ENOTEMPTY`.
    NotEmpty,
    /// The root directory cannot be removed or moved (`EBUSY`).
    Root,
    /// Another group (`EXDEV`).
    CrossGroup,
    /// The directory would move below itself (`EINVAL`).
    Cycle,
    /// The link count is at its limit (`EMLINK`).
    Links,
    /// All 128 positions of the name's bucket are taken (`ENOSPC`).
    BucketFull,
    /// A tree would need a ninth level (`ENOSPC`).
    Height,
    /// The group has issued its last inode number (`ENOSPC`).
    InodeNumbers,
    /// All entries of the caller's table of open references are taken
    /// (`ENFILE`).
    TooManyOpen,
}

impl<E> From<ViewError<E>> for NameError<E> {
    fn from(error: ViewError<E>) -> Self {
        Self::View(error)
    }
}

impl<E> From<PlanError<E>> for NameError<E> {
    fn from(error: PlanError<E>) -> Self {
        match error {
            PlanError::View(error) => Self::View(error),
            error => Self::Plan(error),
        }
    }
}

impl<E> From<TreeError<E>> for NameError<E> {
    fn from(error: TreeError<E>) -> Self {
        match error {
            TreeError::View(error) => Self::View(error),
            // The walks here own their cursors and bring eight pages.
            TreeError::Stale | TreeError::Pages { .. } | TreeError::Limit { .. } => {
                Self::Plan(PlanError::Stale)
            }
        }
    }
}

/// The rule for stored names. Any other bytes are allowed.
pub fn check_name(name: &[u8]) -> Result<(), BadName> {
    if name.is_empty() {
        return Err(BadName::Empty);
    }
    if name.len() > MAX_NAME {
        return Err(BadName::TooLong);
    }
    if let Some(byte) = name.iter().find(|b| matches!(b, 0 | b'/')) {
        return Err(BadName::Byte(*byte));
    }
    if matches!(name, b"." | b"..") {
        return Err(BadName::Dot);
    }
    Ok(())
}

/// The rule for stored symlink targets. They are not resolved.
pub fn check_target(target: &[u8]) -> Result<(), BadTarget> {
    if target.is_empty() {
        return Err(BadTarget::Empty);
    }
    if target.len() as u64 > MAX_SYMLINK {
        return Err(BadTarget::TooLong);
    }
    if target.contains(&0) {
        return Err(BadTarget::Nul);
    }
    Ok(())
}

/// Where a name is stored and what it says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Entry {
    pub key: u64,
    pub inode: u64,
    /// Linux `d_type`.
    pub kind: u8,
}

/// The entry of a name, which `.` and `..` do not have, and its inode.
pub type NamedInode = (Option<Entry>, InodeRecord);

/// The answer of one bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Slot {
    Found(Entry),
    /// Absent, with the lowest key that is free.
    Free(u64),
    /// Absent, and no position is left.
    Full,
}

/// A failed rule between trees, which no single block can show.
pub(crate) type Judged<T> = core::result::Result<T, Error>;

/// Ask `f`. If a rule between trees fails and the view belongs to a plan, ask
/// the committed state the same, to know whose failure it is. A failed check on one of the
/// walks of `f` is settled here as well, once `f` is over. `space` is what `f` works with.
#[inline(always)]
pub(crate) fn judge<T, D: ReadBlocks, S: Scratch + ?Sized>(
    view: &mut View<'_, D>,
    space: &mut S,
    f: impl FnMut(&mut View<'_, D>, &mut S) -> Result<Judged<T>, NameError<D::Error>>,
) -> Result<T, NameError<D::Error>> {
    let result = ruled(view, space, f);
    settled(view, space.scratch(), result)
}

/// The same for a caller that settles.
pub(crate) fn ruled<T, D: ReadBlocks, S: ?Sized>(
    view: &mut View<'_, D>,
    space: &mut S,
    mut f: impl FnMut(&mut View<'_, D>, &mut S) -> Result<Judged<T>, NameError<D::Error>>,
) -> Result<T, NameError<D::Error>> {
    match f(view, space)? {
        Ok(value) => Ok(value),
        Err(error) => Err(blame(view, error, |view| f(view, space)).into()),
    }
}

/// The failed rule `error` as a result. It stops the group if there is no plan
/// or if `ask` fails in the committed state too. A failed read there is
/// returned instead and decides nothing.
#[cold]
#[inline(never)]
pub(crate) fn blame<T, D: ReadBlocks>(
    view: &mut View<'_, D>,
    error: Error,
    ask: impl FnOnce(&mut View<'_, D>) -> Result<Judged<T>, NameError<D::Error>>,
) -> ViewError<D::Error> {
    let committed = !view.edited()
        || match view.quietly(false, ask) {
            Ok(Err(_)) | Err(NameError::View(ViewError::Structure(_))) => true,
            Err(NameError::View(unread)) => return unread,
            Ok(Ok(_)) | Err(_) => false,
        };
    let origin = if committed {
        Origin::Home
    } else {
        Origin::Staged
    };
    view.reject(origin, error)
}

/// The questions about two numbers that do not agree, for the committed state.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Ask {
    /// [`check_next_inode`].
    NextInode,
    /// [`recount_inodes`].
    Inodes { child: u64 },
    /// [`recount_directory`].
    Directory { number: u64, child: Option<u64> },
    /// Whether the inode is there.
    Inode { number: u64 },
    /// Whether it has an orphan record.
    Orphan { number: u64 },
}

impl Ask {
    /// An answer of `Ok(Ok(()))` finds nothing wrong. It may use all working pages.
    #[inline(never)]
    pub(crate) fn put<D: ReadBlocks>(
        self,
        view: &mut View<'_, D>,
        work: &mut Work<'_>,
    ) -> Result<Judged<()>, NameError<D::Error>> {
        match self {
            Self::NextInode => check_next_inode(view, work),
            Self::Inodes { child } => recount_inodes(view, child, work),
            Self::Directory { number, child } => recount_directory(view, number, child, work),
            Self::Inode { number } => check_inode(view, number, work.near),
            Self::Orphan { number } => check_orphan(view, number, work.near),
        }
    }
}

#[inline(never)]
fn check_inode<D: ReadBlocks>(
    view: &mut View<'_, D>,
    number: u64,
    page: &mut Block,
) -> Result<Judged<()>, NameError<D::Error>> {
    let found = find_inode(view, number, page)?;
    Ok(found.map_or(Err(missing(number)), |_| Ok(())))
}

/// An inode that was there a moment ago is not.
pub(crate) const fn missing(number: u64) -> Error {
    record_error(Field::InodeNumber, Problem::Unknown { value: number })
}

/// The most tree blocks that a recount reads. Enough for every directory of
/// some hundred names, and few enough for one failed operation.
const RECOUNT: u64 = 24;

/// Read a tree of a quiet view from its start, at most [`RECOUNT`] blocks. Returns the
/// blocks read and whether they are all.
#[inline(never)]
pub(crate) fn recount<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    work: &mut Work<'_>,
    mut item: impl FnMut(&K::Item<'_>),
) -> Result<(u64, bool), NameError<D::Error>> {
    let mut cursor = work.cursor(view, 0, root, 0);
    cursor.limit_visits(RECOUNT);
    let all = loop {
        match cursor.visit_item(view, &mut item) {
            Ok(true) => {}
            Ok(false) => break true,
            Err(TreeError::Limit { .. }) => break false,
            Err(error) => return Err(error.into()),
        };
    };
    Ok((cursor.visits(), all))
}

/// A stored count against one that is exact or a lower bound.
pub(crate) fn agrees(stored: u64, counted: u64, exact: bool) -> Result<(), Problem> {
    if stored == counted || (!exact && stored > counted) {
        return Ok(());
    }
    Err(Problem::Recomputed {
        stored,
        computed: counted,
    })
}

/// Hold the blocks and links of the directory `number` against its tree, as
/// far as [`RECOUNT`] goes. `child` may be one of its subdirectories and is
/// looked at in any case. A directory that does not exist has nothing wrong.
#[inline(never)]
fn recount_directory<D: ReadBlocks>(
    view: &mut View<'_, D>,
    number: u64,
    child: Option<u64>,
    work: &mut Work<'_>,
) -> Result<Judged<()>, NameError<D::Error>> {
    let mut dir = Dir::default();
    if let Err(error) = live_directory(view, number, work.near, None, &mut dir)? {
        return Ok(Err(error));
    }
    let subdirectory = FileType::Directory.entry_kind();
    let (mut below, mut blocks, mut all) = (0, 0, true);
    if let Some(root) = dir.tree() {
        (blocks, all) = recount(view, &root, work, |entry| {
            below += u64::from(entry.kind == subdirectory);
        })?;
    }
    if let (0, false, Some(child)) = (below, all, child) {
        let found = brief(view, child, work.near)?;
        let is_child = |r: Brief| r.is_directory() && r.type_word == number;
        below = u64::from(child != number && found.is_some_and(is_child));
    }
    let blocks = agrees(dir.blocks, blocks, all).map_err(|p| record_error(Field::Blocks, p));
    let links = agrees(dir.links.into(), 2 + below, all);
    Ok(blocks.and(links.map_err(|p| record_error(Field::LinkCount, p))))
}

/// Hold the anchor's counts against the inode tree in the same way. An inode of
/// another type is evidence against an anchor that counts too many directories.
/// `child` is looked at if the counted part has no such evidence of its type.
#[inline(never)]
fn recount_inodes<D: ReadBlocks>(
    view: &mut View<'_, D>,
    child: u64,
    work: &mut Work<'_>,
) -> Result<Judged<()>, NameError<D::Error>> {
    let (root, counted) = counts_of(view, work.near)?;
    let is_dir = |r: &InodeRecord| r.file_type() == Some(FileType::Directory);
    let (mut inodes, mut directories): (u64, u64) = (0, 0);
    let (_, all) = recount(view, &root, work, |record| {
        inodes += 1;
        directories += u64::from(is_dir(record));
    })?;
    let mut others = inodes - directories;
    if !all && (directories < 2 || others == 0) && child != ROOT_INODE {
        match brief(view, child, work.near)?.map(|r| r.is_directory()) {
            Some(true) if directories < 2 => directories += 1,
            Some(false) if others == 0 => others = 1,
            _ => {}
        }
    }
    let wrong = |field| move |problem| Error::new(Structure::Anchor, field, problem);
    let result = agrees(counted.0, inodes, all).map_err(wrong(Field::Inodes));
    // Both parts of the count have at least what was seen.
    let directories = agrees(counted.1, directories, all)
        .and_then(|()| agrees(counted.0 - counted.1, others, all));
    Ok(result.and(directories.map_err(wrong(Field::Directories))))
}

/// The inode tree of the anchor, and its counts of inodes and of directories. The rest of
/// the anchor does not stay on the stack.
#[inline(never)]
#[allow(clippy::type_complexity)]
fn counts_of<D: ReadBlocks>(
    view: &mut View<'_, D>,
    page: &mut Block,
) -> Result<(Root<Inodes>, (u64, u64)), NameError<D::Error>> {
    let anchor = view.anchor(page)?;
    Ok((inode_root(&anchor), (anchor.inodes, anchor.directories)))
}

/// The anchor's next number lies above every inode.
#[inline(never)]
fn check_next_inode<D: ReadBlocks>(
    view: &mut View<'_, D>,
    work: &mut Work<'_>,
) -> Result<Judged<()>, NameError<D::Error>> {
    let anchor = view.anchor(work.near)?;
    let next = anchor.next_inode;
    work.walk(view, 0, &inode_root(&anchor), next)?;
    Ok(if work.path(0).leaf().is_some_and(Stop::is_end) {
        Ok(())
    } else {
        Err(next_inode_error(next))
    })
}

pub(crate) const fn next_inode_error(value: u64) -> Error {
    let problem = Problem::Unknown { value };
    Error::new(Structure::Anchor, Field::NextInode, problem)
}

/// Two places, directory and name, that name one inode. Both entries have to
/// fit it, and only a file with two links can have two of them.
pub(crate) fn check_twins<D: ReadBlocks>(
    view: &mut View<'_, D>,
    places: &[(u64, &[u8]); 2],
    work: &mut Work<'_>,
) -> Result<Judged<()>, NameError<D::Error>> {
    let mut seen: Option<(u64, Entry)> = None;
    for &(number, name) in places {
        let mut dir = Dir::default();
        if let Err(error) = live_directory(view, number, work.near, None, &mut dir)? {
            return Ok(Err(error));
        }
        let Some(entry) = find(view, &dir, name, work, 0)? else {
            return Ok(Ok(()));
        };
        let mut found = Brief::default();
        if let Err(error) = target(view, number, &entry, work.near, None, &mut found)? {
            return Ok(Err(error));
        }
        let alone = found.links < 2 || found.is_directory();
        let twice = |(dir, other): (u64, Entry)| {
            other.inode == entry.inode && (dir, other.key) != (number, entry.key)
        };
        if alone && seen.is_some_and(twice) {
            let problem = Problem::Duplicate { value: entry.inode };
            let error = Error::new(Structure::DirEntry, Field::EntryInode, problem);
            return Ok(Err(error));
        }
        seen = Some((number, entry));
    }
    Ok(Ok(()))
}

pub(crate) const fn record_error(field: Field, problem: Problem) -> Error {
    Error::new(Structure::InodeRecord, field, problem)
}

/// The record of inode `number`. At most eight blocks and the anchor.
pub fn inode<D: ReadBlocks>(
    view: &mut View<'_, D>,
    number: u64,
    page: &mut Block,
) -> Result<Option<InodeRecord>, NameError<D::Error>> {
    let found = find_inode(view, number, page);
    if view.has_doubt() {
        return Err(settle(view, page).into());
    }
    let found = found?;
    Ok(found.and_then(|(leaf, i)| Inodes::item(page, &leaf, i, view.context())))
}

/// What an operation needs of an inode while it does other things.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Brief {
    pub(crate) number: u64,
    /// For a directory the number of its parent.
    pub(crate) type_word: u64,
    pub(crate) links: u32,
    pub(crate) kind: Option<FileType>,
    /// A directory without an entry.
    pub(crate) is_empty: bool,
    /// It has blocks, or a mapping that could have some.
    pub(crate) holds: bool,
}

impl Brief {
    pub(crate) const NONE: Self = Self {
        number: 0,
        type_word: 0,
        links: 0,
        kind: None,
        is_empty: false,
        holds: false,
    };

    pub(crate) fn of(record: &InodeRecord) -> Self {
        Self {
            number: record.number,
            type_word: record.type_word,
            links: record.links,
            kind: record.file_type(),
            is_empty: is_empty(record),
            holds: record.blocks != 0 || matches!(record.data_format, fork::EXTENTS | fork::TREE),
        }
    }
    pub(crate) fn is_directory(&self) -> bool {
        self.kind == Some(FileType::Directory)
    }
}

/// The same for a live directory whose record agrees with itself.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Dir {
    pub(crate) number: u64,
    generation: u64,
    /// The root of its tree, if `exists`.
    address: u64,
    pub(crate) blocks: u64,
    pub(crate) parent: u64,
    pub(crate) links: u32,
    level: u8,
    exists: bool,
}

impl Dir {
    pub(crate) const NONE: Self = Self {
        number: 0,
        generation: 0,
        address: 0,
        blocks: 0,
        parent: 0,
        links: 0,
        level: 0,
        exists: false,
    };

    /// Checks the record, see [`sound_directory`].
    fn of(record: &InodeRecord) -> Judged<Self> {
        sound_directory(record)?;
        let root = directory_root(record)?;
        Ok(Self {
            number: record.number,
            generation: record.generation,
            address: root.map_or(0, |r| r.address()),
            blocks: record.blocks,
            parent: record.type_word,
            links: record.links,
            level: root.map_or(0, |r| r.level()),
            exists: root.is_some(),
        })
    }
    /// The tree, if it has a block.
    pub(crate) fn tree(&self) -> Option<Root<Directory>> {
        self.exists.then(|| self.root())
    }
    /// The tree also without a block, for its owner.
    pub(crate) const fn root(&self) -> Root<Directory> {
        let owner = Owner::Inode {
            number: self.number,
            generation: self.generation,
        };
        Root::new(self.address, self.level, owner)
    }
}

/// The inode `number` in brief. The caller settles, here and in all that follows up to
/// [`directory`].
pub(crate) fn brief<D: ReadBlocks>(
    view: &mut View<'_, D>,
    number: u64,
    page: &mut Block,
) -> Result<Option<Brief>, ViewError<D::Error>> {
    let found = find_inode(view, number, page)?;
    Ok(found.and_then(|(leaf, i)| with_record(page, &leaf, i, view.context(), Brief::of)))
}

/// A live directory, or the reason why `number` is none. Checks that the
/// record agrees with itself, see [`sound_directory`]. A record without links
/// is not found and not judged: it is an orphan, and [`reclaim`](super::reclaim)
/// judges it. `told` gets the whole record if somebody wants it.
#[inline(never)]
pub(crate) fn live_directory<D: ReadBlocks>(
    view: &mut View<'_, D>,
    number: u64,
    page: &mut Block,
    told: Option<&mut InodeRecord>,
    dir: &mut Dir,
) -> Result<Judged<()>, NameError<D::Error>> {
    let Some((leaf, i)) = find_inode(view, number, page)? else {
        return Err(NameError::NotFound);
    };
    let mut judged = Ok(());
    let is_directory = with_record(page, &leaf, i, view.context(), |record| {
        if record.links == 0 {
            return None;
        }
        if record.file_type() != Some(FileType::Directory) {
            return Some(false);
        }
        if let Some(told) = told {
            told.clone_from(record);
        }
        judged = Dir::of(record).map(|of| *dir = of);
        Some(true)
    });
    match is_directory.flatten() {
        None => Err(NameError::NotFound),
        Some(false) => Err(NameError::NotDirectory),
        Some(true) => Ok(judged),
    }
}

/// Whether the record of a live directory agrees with itself: the size counts
/// the tree's blocks, a tree of this height has at least one block per level,
/// and a directory without a block has no subdirectory and so exactly two
/// links.
pub(crate) fn sound_directory(record: &InodeRecord) -> Judged<()> {
    let least = match directory_root(record)? {
        Some(root) => u64::from(root.level()) + 1,
        None => 0,
    };
    let bytes = record.blocks.checked_mul(4096);
    if record.blocks < least || (least == 0 && record.blocks != 0) || bytes != Some(record.size) {
        return Err(record_error(
            Field::Blocks,
            Problem::Recomputed {
                stored: record.blocks,
                computed: record.size / 4096,
            },
        ));
    }
    if least == 0 && record.links != 2 {
        let problem = Problem::Expected {
            expected: 2,
            actual: record.links.into(),
        };
        return Err(record_error(Field::LinkCount, problem));
    }
    Ok(())
}

/// The record of a live directory.
pub fn directory<D: ReadBlocks>(
    view: &mut View<'_, D>,
    number: u64,
    page: &mut Block,
) -> Result<InodeRecord, NameError<D::Error>> {
    let mut record = InodeRecord::default();
    let mut dir = Dir::default();
    judge(view, page, |view, page| {
        live_directory(view, number, page, Some(&mut record), &mut dir)
    })?;
    Ok(record)
}

/// Search the whole bucket of `name`, across leaves and past holes, in the pages of `side`.
/// The caller settles.
#[inline(never)]
pub(crate) fn probe<D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: Option<&Root<Directory>>,
    name: &[u8],
    work: &mut Work<'_>,
    side: usize,
) -> Result<Slot, NameError<D::Error>> {
    let first = entry_key(&view.context().hash_key, name, 0).unwrap_or(0);
    let Some(root) = root else {
        return Ok(Slot::Free(first));
    };
    let mut cursor = work.cursor(view, side, root, first);
    cursor.end_before(first + BUCKET);
    let mut free = None;
    let mut next = first;
    let mut found = None;
    // At most 128 keys, so at most 128 leaves and the nodes above them.
    while cursor.visit_item(view, |entry| {
        if entry.name == name {
            found = Some(Entry {
                key: entry.key,
                inode: entry.inode,
                kind: entry.kind,
            });
        } else if entry.key == next {
            next += 1;
        } else {
            free = free.or(Some(next));
        }
    })? {
        if let Some(found) = found {
            return Ok(Slot::Found(found));
        }
    }
    let free = free.or((next < first + BUCKET).then_some(next));
    Ok(free.map_or(Slot::Full, Slot::Free))
}

/// Find `name` in the directory `dir`.
pub(crate) fn find<D: ReadBlocks>(
    view: &mut View<'_, D>,
    dir: &Dir,
    name: &[u8],
    work: &mut Work<'_>,
    side: usize,
) -> Result<Option<Entry>, NameError<D::Error>> {
    match probe(view, dir.tree().as_ref(), name, work, side)? {
        Slot::Found(entry) => Ok(Some(entry)),
        Slot::Free(_) | Slot::Full => Ok(None),
    }
}

/// The inode of a found name, checked against the entry and its directory. `told` gets the
/// whole record if somebody wants it.
#[inline(never)]
pub(crate) fn target<D: ReadBlocks>(
    view: &mut View<'_, D>,
    parent: u64,
    entry: &Entry,
    page: &mut Block,
    told: Option<&mut InodeRecord>,
    inode: &mut Brief,
) -> Result<Judged<()>, NameError<D::Error>> {
    let problem = Problem::Unknown { value: entry.inode };
    let mut judged = Err(Error::new(Structure::DirEntry, Field::EntryInode, problem));
    if let Some((leaf, i)) = find_inode(view, entry.inode, page)? {
        with_record(page, &leaf, i, view.context(), |record| {
            if let Some(told) = told {
                told.clone_from(record);
            }
            if record.links != 0 {
                judged = fits(record, parent, entry).map(|of| *inode = of);
            }
        });
    }
    Ok(judged)
}

/// Whether a live inode is what an entry of the directory `parent` says about it.
fn fits(record: &InodeRecord, parent: u64, entry: &Entry) -> Judged<Brief> {
    let kind = record.file_type().map_or(0, FileType::entry_kind);
    if kind != entry.kind {
        let problem = Problem::Recomputed {
            stored: entry.kind.into(),
            computed: kind.into(),
        };
        return Err(Error::new(Structure::DirEntry, Field::EntryType, problem));
    }
    if record.file_type() == Some(FileType::Directory) {
        if record.type_word != parent {
            let problem = Problem::Expected {
                expected: parent,
                actual: record.type_word,
            };
            return Err(record_error(Field::TypeWord, problem));
        }
        sound_directory(record)?;
    }
    Ok(Brief::of(record))
}

/// Look `name` up in the directory `parent` and check the inode that it names.
/// `.` and `..` work too. `None` if the directory has no such name.
pub fn lookup_name<D: ReadBlocks>(
    view: &mut View<'_, D>,
    parent: u64,
    name: &[u8],
    work: &mut impl Memory,
) -> Result<Option<NamedInode>, NameError<D::Error>> {
    let up = name == b"..";
    if !up && name != b"." {
        check_name(name).map_err(NameError::Name)?;
    }
    // The answer is written in place, so that there is one record on the stack.
    let mut told = (None, InodeRecord::default());
    let found = judge(view, &mut work.lend(), |view, work| {
        look_up(view, parent, name, work, &mut told)
    });
    match found {
        Ok(true) => Ok(Some(told)),
        Ok(false) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Put the entry, which `.` and `..` do not have, and the inode into `told`. Returns whether
/// there is such a name.
#[inline(never)]
fn look_up<D: ReadBlocks>(
    view: &mut View<'_, D>,
    parent: u64,
    name: &[u8],
    work: &mut Work<'_>,
    (told, record): &mut NamedInode,
) -> Result<Judged<bool>, NameError<D::Error>> {
    *told = None;
    let mut dir = Dir::default();
    if let Err(error) = live_directory(view, parent, work.near, Some(record), &mut dir)? {
        return Ok(Err(error));
    }
    if name == b"." {
        return Ok(Ok(true));
    }
    if name == b".." {
        let found = parent_of(view, &mut dir, work.near, Some(record))?;
        return Ok(found.map(|_| true));
    }
    let Slot::Found(entry) = probe(view, dir.tree().as_ref(), name, work, 0)? else {
        return Ok(Ok(false));
    };
    let entry = told.insert(entry);
    let mut inode = Brief::default();
    let found = target(view, parent, entry, work.near, Some(record), &mut inode)?;
    Ok(found.map(|()| true))
}

/// Go from the directory `dir` to its parent: a live directory, and the directory
/// itself exactly for the root.
#[inline(never)]
fn parent_of<D: ReadBlocks>(
    view: &mut View<'_, D>,
    dir: &mut Dir,
    page: &mut Block,
    told: Option<&mut InodeRecord>,
) -> Result<Judged<()>, NameError<D::Error>> {
    let number = dir.parent;
    let wrong = record_error(Field::TypeWord, Problem::Unknown { value: number });
    if (number == dir.number) != (dir.number == ROOT_INODE) {
        return Ok(Err(wrong));
    }
    match live_directory(view, number, page, told, dir) {
        Err(NameError::NotFound | NameError::NotDirectory) => Ok(Err(wrong)),
        other => other,
    }
}

/// Whether the directory `start` is `ancestor` or lies below it. Climbs parent
/// by parent to inode 1. More steps than the anchor counts directories prove a
/// cycle, which is damage.
pub fn is_below<D: ReadBlocks>(
    view: &mut View<'_, D>,
    start: u64,
    ancestor: u64,
    page: &mut Block,
) -> Result<bool, NameError<D::Error>> {
    judge(view, page, |view, page| climb(view, start, ancestor, page))
}

/// The same for a caller that settles.
pub(crate) fn climb<D: ReadBlocks>(
    view: &mut View<'_, D>,
    start: u64,
    ancestor: u64,
    page: &mut Block,
) -> Result<Judged<bool>, NameError<D::Error>> {
    let mut left = view.anchor(page)?.directories;
    let mut dir = Dir::default();
    if let Err(error) = live_directory(view, start, page, None, &mut dir)? {
        return Ok(Err(error));
    }
    loop {
        if dir.number == ancestor {
            return Ok(Ok(true));
        }
        if dir.number == ROOT_INODE {
            return Ok(Ok(false));
        }
        left = left.saturating_sub(1);
        if left == 0 {
            let problem = Problem::Unknown { value: start };
            return Ok(Err(record_error(Field::TypeWord, problem)));
        }
        if let Err(error) = parent_of(view, &mut dir, page, None)? {
            return Ok(Err(error));
        }
    }
}

/// One line of a directory listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listed<'a> {
    pub inode: u64,
    /// Linux `d_type`.
    pub kind: u8,
    pub name: &'a [u8],
    /// Where to go on after this line.
    pub cookie: u64,
}

/// List the directory `parent` from `cookie` on, 0 for the start: `.`, `..`,
/// then the entries by key. `visit` returns whether it took the line. Returns
/// the cookie for the next call, or `None` after the last line.
///
/// A cookie stays valid across changes of the directory. Names that exist all
/// the time appear exactly once.
pub fn read_directory<D: ReadBlocks>(
    view: &mut View<'_, D>,
    parent: u64,
    cookie: u64,
    work: &mut impl Memory,
    mut visit: impl FnMut(&Listed<'_>) -> bool,
) -> Result<Option<u64>, NameError<D::Error>> {
    let work = &mut work.lend();
    let mut dir = Dir::default();
    judge(view, work, |view, work| {
        live_directory(view, parent, work.near, None, &mut dir)
    })?;
    let mut cookie = cookie;
    for (at, name, inode) in [(0, &b"."[..], parent), (1, b"..", dir.parent)] {
        if cookie == at {
            let line = Listed {
                inode,
                kind: FileType::Directory.entry_kind(),
                name,
                cookie: at + 1,
            };
            if !visit(&line) {
                return Ok(Some(cookie));
            }
            cookie += 1;
        }
    }
    let start = cookie - FIRST_ENTRY;
    let Some(root) = dir.tree().filter(|_| start < KEY_LIMIT) else {
        return Ok(None);
    };
    let mut cursor = work.cursor(view, 0, &root, start);
    while let Some(entry) = cursor.next(view)? {
        let line = Listed {
            inode: entry.inode,
            kind: entry.kind,
            name: entry.name,
            cookie: entry.key + 3,
        };
        if !visit(&line) {
            return Ok(Some(cookie));
        }
        cookie = line.cookie;
    }
    Ok(None)
}

/// Whether a directory has no entry. Its data fork says so without a read.
pub const fn is_empty(record: &InodeRecord) -> bool {
    record.data_format == fork::EMPTY
}

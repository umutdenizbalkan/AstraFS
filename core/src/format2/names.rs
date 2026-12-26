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

use super::{
    alloc::PlanError,
    dir::{KEY_LIMIT, MAX_NAME, entry_key},
    error::{Error, Field, Problem, Structure},
    inode::{FileType, InodeRecord, MAX_SYMLINK, fork},
    mutate::Workspace,
    tree::{
        Cursor, Directory, MAX_HEIGHT, Root, Stop, Tree, TreeError, descend, directory_root,
        inode_root, lookup,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
/// the committed state the same, to know whose failure it is.
pub(crate) fn judge<T, D: ReadBlocks>(
    view: &mut View<'_, D>,
    mut f: impl FnMut(&mut View<'_, D>) -> Result<Judged<T>, NameError<D::Error>>,
) -> Result<T, NameError<D::Error>> {
    match f(view)? {
        Ok(value) => Ok(value),
        Err(error) => Err(blame(view, error, f)),
    }
}

/// The failed rule `error` as a result. It stops the group if there is no plan
/// or if `ask` fails in the committed state too. A failed read there is
/// returned instead and decides nothing.
pub(crate) fn blame<T, D: ReadBlocks>(
    view: &mut View<'_, D>,
    error: Error,
    ask: impl FnOnce(&mut View<'_, D>) -> Result<Judged<T>, NameError<D::Error>>,
) -> NameError<D::Error> {
    let committed = !view.edited()
        || match view.quietly(false, ask) {
            Ok(Err(_)) | Err(NameError::View(ViewError::Structure(_))) => true,
            Err(NameError::View(unread)) => return unread.into(),
            Ok(Ok(_)) | Err(_) => false,
        };
    let origin = if committed {
        Origin::Home
    } else {
        Origin::Staged
    };
    view.reject(origin, error).into()
}

/// The most tree blocks that a recount reads. Enough for every directory of
/// some hundred names, and few enough for one failed operation.
const RECOUNT: u64 = 24;

/// Read a tree from its start, at most [`RECOUNT`] blocks. Returns the blocks
/// read and whether they are all.
pub(crate) fn recount<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    pages: &mut [Block; MAX_HEIGHT],
    mut item: impl FnMut(&K::Item<'_>),
) -> Result<(u64, bool), NameError<D::Error>> {
    let mut cursor = Cursor::seek(view, root, 0, pages)?;
    cursor.limit_visits(RECOUNT);
    let all = loop {
        match cursor.next(view) {
            Ok(Some(found)) => item(&found),
            Ok(None) => break true,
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
pub(crate) fn recount_directory<D: ReadBlocks>(
    view: &mut View<'_, D>,
    number: u64,
    child: Option<u64>,
    work: &mut Workspace,
) -> Result<Judged<()>, NameError<D::Error>> {
    let record = match live_directory(view, number, &mut work.near)? {
        Ok(record) => record,
        Err(error) => return Ok(Err(error)),
    };
    let subdirectory = FileType::Directory.entry_kind();
    let (mut below, mut blocks, mut all) = (0, 0, true);
    if let Some(root) = directory_root(&record).map_err(ViewError::Structure)? {
        (blocks, all) = recount(view, &root, &mut work.paths[0], |entry| {
            below += u64::from(entry.kind == subdirectory);
        })?;
    }
    if let (0, false, Some(child)) = (below, all, child) {
        let found = inode(view, child, &mut work.near)?;
        let is_child =
            |r: &InodeRecord| r.file_type() == Some(FileType::Directory) && r.type_word == number;
        below = u64::from(child != number && found.is_some_and(|r| is_child(&r)));
    }
    let blocks = agrees(record.blocks, blocks, all).map_err(|p| record_error(Field::Blocks, p));
    let links = agrees(record.links.into(), 2 + below, all);
    Ok(blocks.and(links.map_err(|p| record_error(Field::LinkCount, p))))
}

/// Hold the anchor's counts against the inode tree in the same way. An inode of
/// another type is evidence against an anchor that counts too many directories.
/// `child` is looked at if the counted part has no such evidence of its type.
pub(crate) fn recount_inodes<D: ReadBlocks>(
    view: &mut View<'_, D>,
    child: u64,
    work: &mut Workspace,
) -> Result<Judged<()>, NameError<D::Error>> {
    let anchor = view.anchor(&mut work.near)?;
    let is_dir = |r: &InodeRecord| r.file_type() == Some(FileType::Directory);
    let (mut inodes, mut directories): (u64, u64) = (0, 0);
    let (_, all) = recount(view, &inode_root(&anchor), &mut work.paths[0], |record| {
        inodes += 1;
        directories += u64::from(is_dir(record));
    })?;
    let mut others = inodes - directories;
    if !all && (directories < 2 || others == 0) && child != ROOT_INODE {
        match inode(view, child, &mut work.near)?.map(|r| is_dir(&r)) {
            Some(true) if directories < 2 => directories += 1,
            Some(false) if others == 0 => others = 1,
            _ => {}
        }
    }
    let wrong = |field| move |problem| Error::new(Structure::Anchor, field, problem);
    let inodes = agrees(anchor.inodes, inodes, all).map_err(wrong(Field::Inodes));
    // Both parts of the count have at least what was seen.
    let directories = agrees(anchor.directories, directories, all)
        .and_then(|()| agrees(anchor.inodes - anchor.directories, others, all));
    Ok(inodes.and(directories.map_err(wrong(Field::Directories))))
}

/// The anchor's next number lies above every inode.
pub(crate) fn check_next_inode<D: ReadBlocks>(
    view: &mut View<'_, D>,
    work: &mut Workspace,
) -> Result<Judged<()>, NameError<D::Error>> {
    let anchor = view.anchor(&mut work.near)?;
    let next = anchor.next_inode;
    let path = descend(view, &inode_root(&anchor), next, &mut work.paths[0])?;
    Ok(if path.leaf().is_some_and(Stop::is_end) {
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
    places: [(u64, &[u8]); 2],
    work: &mut Workspace,
) -> Result<Judged<()>, NameError<D::Error>> {
    let mut seen: Option<(u64, Entry)> = None;
    for (number, name) in places {
        let record = match live_directory(view, number, &mut work.near)? {
            Ok(record) => record,
            Err(error) => return Ok(Err(error)),
        };
        let Some(entry) = find(view, &record, name, &mut work.paths[0])? else {
            return Ok(Ok(()));
        };
        let found = match target(view, number, &entry, &mut work.near)? {
            Ok(found) => found,
            Err(error) => return Ok(Err(error)),
        };
        let alone = found.links < 2 || found.file_type() == Some(FileType::Directory);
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
    let anchor = view.anchor(page)?;
    Ok(lookup(view, &inode_root(&anchor), number, page)?.item)
}

/// A live directory, or the reason why `number` is none. Checks that the
/// record agrees with itself, see [`sound_directory`]. A record without links
/// is not found and not judged: it is an orphan, and [`reclaim`](super::reclaim)
/// judges it.
pub(crate) fn live_directory<D: ReadBlocks>(
    view: &mut View<'_, D>,
    number: u64,
    page: &mut Block,
) -> Result<Judged<InodeRecord>, NameError<D::Error>> {
    let found = inode(view, number, page)?;
    let Some(record) = found.filter(|r| r.links != 0) else {
        return Err(NameError::NotFound);
    };
    if record.file_type() != Some(FileType::Directory) {
        return Err(NameError::NotDirectory);
    }
    Ok(sound_directory(&record).map(|()| record))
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
    judge(view, |view| live_directory(view, number, page))
}

/// Search the whole bucket of `name`, across leaves and past holes.
pub(crate) fn probe<D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: Option<&Root<Directory>>,
    name: &[u8],
    pages: &mut [Block; MAX_HEIGHT],
) -> Result<Slot, NameError<D::Error>> {
    let first = entry_key(&view.context().hash_key, name, 0).unwrap_or(0);
    let Some(root) = root else {
        return Ok(Slot::Free(first));
    };
    let mut cursor = Cursor::seek(view, root, first, pages)?;
    cursor.end_before(first + BUCKET);
    let mut free = None;
    let mut next = first;
    // At most 128 keys, so at most 128 leaves and the nodes above them.
    while let Some(entry) = cursor.next(view)? {
        if entry.name == name {
            return Ok(Slot::Found(Entry {
                key: entry.key,
                inode: entry.inode,
                kind: entry.kind,
            }));
        }
        if entry.key == next {
            next += 1;
        } else {
            free = free.or(Some(next));
        }
    }
    let free = free.or((next < first + BUCKET).then_some(next));
    Ok(free.map_or(Slot::Full, Slot::Free))
}

/// Find `name` in the directory `record`.
pub(crate) fn find<D: ReadBlocks>(
    view: &mut View<'_, D>,
    record: &InodeRecord,
    name: &[u8],
    pages: &mut [Block; MAX_HEIGHT],
) -> Result<Option<Entry>, NameError<D::Error>> {
    let root = directory_root(record).map_err(ViewError::Structure)?;
    match probe(view, root.as_ref(), name, pages)? {
        Slot::Found(entry) => Ok(Some(entry)),
        Slot::Free(_) | Slot::Full => Ok(None),
    }
}

/// The inode of a found name, checked against the entry and its directory.
pub(crate) fn target<D: ReadBlocks>(
    view: &mut View<'_, D>,
    parent: u64,
    entry: &Entry,
    page: &mut Block,
) -> Result<Judged<InodeRecord>, NameError<D::Error>> {
    let Some(record) = inode(view, entry.inode, page)?.filter(|r| r.links != 0) else {
        let problem = Problem::Unknown { value: entry.inode };
        let error = Error::new(Structure::DirEntry, Field::EntryInode, problem);
        return Ok(Err(error));
    };
    let kind = record.file_type().map_or(0, FileType::entry_kind);
    if kind != entry.kind {
        let problem = Problem::Recomputed {
            stored: entry.kind.into(),
            computed: kind.into(),
        };
        let error = Error::new(Structure::DirEntry, Field::EntryType, problem);
        return Ok(Err(error));
    }
    if record.file_type() == Some(FileType::Directory) {
        if record.type_word != parent {
            let problem = Problem::Expected {
                expected: parent,
                actual: record.type_word,
            };
            return Ok(Err(record_error(Field::TypeWord, problem)));
        }
        return Ok(sound_directory(&record).map(|()| record));
    }
    Ok(Ok(record))
}

/// Look `name` up in the directory `parent` and check the inode that it names.
/// `.` and `..` work too. `None` if the directory has no such name.
pub fn lookup_name<D: ReadBlocks>(
    view: &mut View<'_, D>,
    parent: u64,
    name: &[u8],
    work: &mut Workspace,
) -> Result<Option<NamedInode>, NameError<D::Error>> {
    let up = name == b"..";
    if !up && name != b"." {
        check_name(name).map_err(NameError::Name)?;
    }
    let Workspace { paths, near, .. } = work;
    judge(view, |view| {
        let record = match live_directory(view, parent, near)? {
            Ok(record) => record,
            Err(error) => return Ok(Err(error)),
        };
        if name == b"." {
            return Ok(Ok(Some((None, record))));
        }
        if up {
            let found = parent_of(view, &record, near)?;
            return Ok(found.map(|record| Some((None, record))));
        }
        let Some(entry) = find(view, &record, name, &mut paths[0])? else {
            return Ok(Ok(None));
        };
        let found = target(view, parent, &entry, near)?;
        Ok(found.map(|record| Some((Some(entry), record))))
    })
}

/// The parent of the directory `record`: a live directory, and the directory
/// itself exactly for the root.
fn parent_of<D: ReadBlocks>(
    view: &mut View<'_, D>,
    record: &InodeRecord,
    page: &mut Block,
) -> Result<Judged<InodeRecord>, NameError<D::Error>> {
    let number = record.type_word;
    let wrong = record_error(Field::TypeWord, Problem::Unknown { value: number });
    if (number == record.number) != (record.number == ROOT_INODE) {
        return Ok(Err(wrong));
    }
    match live_directory(view, number, page) {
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
    judge(view, |view| {
        let mut left = view.anchor(page)?.directories;
        let mut record = match live_directory(view, start, page)? {
            Ok(record) => record,
            Err(error) => return Ok(Err(error)),
        };
        loop {
            if record.number == ancestor {
                return Ok(Ok(true));
            }
            if record.number == ROOT_INODE {
                return Ok(Ok(false));
            }
            left = left.saturating_sub(1);
            if left == 0 {
                let problem = Problem::Unknown { value: start };
                return Ok(Err(record_error(Field::TypeWord, problem)));
            }
            record = match parent_of(view, &record, page)? {
                Ok(record) => record,
                Err(error) => return Ok(Err(error)),
            };
        }
    })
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
    work: &mut Workspace,
    mut visit: impl FnMut(&Listed<'_>) -> bool,
) -> Result<Option<u64>, NameError<D::Error>> {
    let record = directory(view, parent, &mut work.near)?;
    let mut cookie = cookie;
    for (at, name, inode) in [(0, &b"."[..], parent), (1, b"..", record.type_word)] {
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
    let root = directory_root(&record).map_err(ViewError::Structure)?;
    let Some(root) = root.filter(|_| start < KEY_LIMIT) else {
        return Ok(None);
    };
    let mut cursor = Cursor::seek(view, &root, start, &mut work.paths[0])?;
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

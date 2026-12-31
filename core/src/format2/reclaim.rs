// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Orphan records and the search for work that they name (META2c.4).
//!
//! An orphan record says what is left to do for an inode: blocks past the end
//! of a shorter file, an inode without a name, or both.
//! `doc/format2-orphans.md` has the states and their transitions.
//!
//! [`Files::reclaim`](super::files::Files::reclaim) does one bounded part in the
//! caller's plan. It knows no thread, no timer and no order of groups. A worker
//! calls it with a plan of its own, commits and calls again:
//!
//! - An error leaves the record as it was, so the work is only late. The next call
//!   goes on with the next record, so that one bad block does not hold up others.
//! - [`Reclaimed::Idle`] ends the work until something changes: after a commit that
//!   leaves a record, and after the last close of an inode, call
//!   [`Reclaimer::wake`] and begin again.
//! - Recovery does none of this. After it no inode is in use, and a worker with an
//!   empty table of open references finds all that a restart has left.
//!
//! **Checks.** A record and its inode have to agree wherever an operation meets one
//! of them: `stored_with_orphan` has the rules. A contradiction in the committed
//! state stops the group. One that only a plan has ends the call. These checks come
//! before the first change, so the plan stays as it was and can go on.

use super::{
    alloc::Purpose,
    envelope::Owner,
    error::{Error, Field, Problem, Structure},
    inode::{FileType, InodeRecord, fork},
    journal::storage::Pages,
    mapping::MAX_LOGICAL,
    mutate::{Editor, Memory, Pool, Work},
    names::{Ask, Judged, NameError, judge, record_error, ruled},
    orphan::{ORPHAN_RECORD, OrphanKind, OrphanRecord},
    query::BLOCK,
    tree::{
        Cursor, Inodes, Orphans, Root, There, TreeError, extent_root, find, find_item, inode_root,
        item_before, last_before, orphan_root, with_record,
    },
    view::{View, ViewError},
};
use crate::{Block, ReadBlocks};

/// Leaves of the orphan tree that one call of the search visits, with 125 records at
/// most each. A visit counts wherever the block comes from.
pub const SEARCH_LEAVES: u64 = 4;

/// What there is of an inode: its record, and its orphan record.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Kept {
    pub(crate) exists: bool,
    pub(crate) orphan: Option<OrphanRecord>,
}

const fn wrong(field: Field, problem: Problem) -> Error {
    Error::new(Structure::OrphanLeaf, field, problem)
}

/// The inode `number` and its orphan record, which have to agree. Without `asks`
/// the orphan tree is only read for an inode without a name. At most 17 blocks, and
/// 15 more if a truncate has made progress. The caller settles.
///
/// `told` gets the record of the inode. The caller has it anyway, or has a use for the
/// place, so this function needs none for a second one.
pub(crate) fn stored_with_orphan<D: ReadBlocks>(
    view: &mut View<'_, D>,
    number: u64,
    asks: bool,
    page: &mut Block,
    told: &mut InodeRecord,
) -> Result<Judged<Kept>, NameError<D::Error>> {
    let (inodes, orphans) = roots(view, page)?;
    let exists = stored(view, &inodes, number, page, told)?;
    let unlinked = exists && told.links == 0;
    if !asks && !unlinked {
        return Ok(Ok(Kept {
            exists,
            orphan: None,
        }));
    }
    let orphan = match &orphans {
        Some(root) => find_item(view, root, number, page)?,
        None => None,
    };
    let agree = match &orphan {
        None if !unlinked => Ok(()),
        None => Err(record_error(
            Field::LinkCount,
            Problem::Range {
                min: 1,
                max: u32::MAX.into(),
                actual: 0,
            },
        )),
        Some(_) if !exists => Err(wrong(
            Field::InodeNumber,
            Problem::Unknown { value: number },
        )),
        Some(orphan) => agree(view, told, orphan, page)?,
    };
    Ok(agree.map(|()| Kept { exists, orphan }))
}

/// Whether there is an inode `number`. `told` gets its record.
#[inline(never)]
fn stored<D: ReadBlocks>(
    view: &mut View<'_, D>,
    inodes: &Root<Inodes>,
    number: u64,
    page: &mut Block,
    told: &mut InodeRecord,
) -> Result<bool, ViewError<D::Error>> {
    let found = find(view, inodes, number, page)?;
    let context = view.context();
    Ok(found.is_some_and(|(leaf, i)| {
        with_record(page, &leaf, i, context, |record| *told = *record).is_some()
    }))
}

/// Where both trees start.
type Roots = (Root<Inodes>, Option<Root<Orphans>>);

#[inline(never)]
fn roots<D: ReadBlocks>(
    view: &mut View<'_, D>,
    page: &mut Block,
) -> Result<Roots, ViewError<D::Error>> {
    let anchor = view.anchor(page)?;
    Ok((inode_root(&anchor), orphan_root(&anchor)))
}

/// Whether the inode `number` has an orphan record. For the committed state, after an
/// operation that has seen one could not find it again.
#[inline(never)]
pub(crate) fn check_orphan<D: ReadBlocks>(
    view: &mut View<'_, D>,
    number: u64,
    page: &mut Block,
) -> Result<Judged<()>, NameError<D::Error>> {
    let mut record = InodeRecord::default();
    let kept = stored_with_orphan(view, number, true, page, &mut record)?;
    Ok(kept.and_then(|k| k.orphan.map_or(Err(no_orphan(number)), |_| Ok(()))))
}

const fn no_orphan(number: u64) -> Error {
    wrong(Field::Key, Problem::Unknown { value: number })
}

/// The rules between an inode and its orphan record.
#[inline(never)]
fn agree<D: ReadBlocks>(
    view: &mut View<'_, D>,
    inode: &InodeRecord,
    orphan: &OrphanRecord,
    page: &mut Block,
) -> Result<Judged<()>, NameError<D::Error>> {
    let cut = match agree_in_place(inode, orphan) {
        Ok(Some(cut)) => cut,
        Ok(None) => return Ok(Ok(())),
        Err(error) => return Ok(Err(error)),
    };
    // What lies between them would never be freed.
    let before = orphan.cursor - 1;
    extent_root(inode).map_err(ViewError::Structure)?;
    let last = last_before(inode, before, view.horizon(), view.context());
    let last = match last.map_err(ViewError::Structure)? {
        Some(There::Tree(root)) => item_before(view, &root, before, page)?,
        Some(There::Item(item)) => Some(item),
        None => None,
    };
    Ok(match last.filter(|i| i.end() > cut) {
        Some(item) => Err(wrong(
            Field::Cursor,
            Problem::Overlap {
                previous_end: item.end(),
                start: orphan.cursor,
            },
        )),
        None => Ok(()),
    })
}

/// The rules that both records show. The first block past the end of the file comes back
/// if a truncate has gone further, so that nothing may be mapped from there to its cursor.
fn agree_in_place(inode: &InodeRecord, orphan: &OrphanRecord) -> Judged<Option<u64>> {
    let kind = orphan.kind;
    let regular = inode.file_type() == Some(FileType::Regular);
    if kind.is_unlinked() != (inode.links == 0) || (kind.truncates() && !regular) {
        let value = kind.byte().into();
        return Err(wrong(Field::OrphanKind, Problem::Unknown { value }));
    }
    // Only an empty directory loses its name.
    if inode.file_type() == Some(FileType::Directory) && inode.data_format != fork::EMPTY {
        let value = inode.data_format.into();
        return Err(record_error(
            Field::DataForkFormat,
            Problem::Unknown { value },
        ));
    }
    if !kind.truncates() {
        return Ok(None);
    }
    let (cut, cursor) = (inode.size.div_ceil(BLOCK), orphan.cursor);
    if !(cut..=MAX_LOGICAL).contains(&cursor) {
        let problem = Problem::Range {
            min: cut,
            max: MAX_LOGICAL,
            actual: cursor,
        };
        return Err(wrong(Field::Cursor, problem));
    }
    Ok((cursor != cut).then_some(cut))
}

type Outcome<T, D> = Result<T, NameError<<D as ReadBlocks>::Error>>;

impl<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized> Editor<'_, '_, '_, '_, '_, D, P, Q> {
    /// The inode `number` with its orphan record, checked against each other. The record
    /// goes to `told`.
    pub(crate) fn pair(&mut self, number: u64, told: &mut InodeRecord) -> Outcome<Kept, D> {
        self.look(|view, work| {
            ruled(view, work, |view, work| {
                stored_with_orphan(view, number, true, work.near, told)
            })
        })
    }

    /// Walk to the place of an orphan record, and count the blocks that it needs.
    pub(crate) fn find_orphan(&mut self, side: usize, number: u64) -> Outcome<usize, D> {
        let root = orphan_root(self.plan.anchor());
        let ready = self.prepare(side, root.as_ref(), number, ORPHAN_RECORD)?;
        Ok(ready.fresh)
    }

    /// Where a new block of the orphan tree should lie.
    pub(crate) fn near_orphans(&self) -> u64 {
        let anchor = self.plan.anchor();
        orphan_root(anchor).map_or(anchor.inode_root, |r| r.address())
    }

    /// Store a record in the place that [`Self::find_orphan`] has found, new or
    /// instead of the old one.
    pub(crate) fn put_orphan(
        &mut self,
        side: usize,
        record: &OrphanRecord,
        pool: &mut Pool,
    ) -> Outcome<(), D> {
        let old = orphan_root(self.plan.anchor());
        let root = old.unwrap_or(Root::empty(Owner::Group));
        let change = self.insert(side, &root, record.inode, &record.body(), pool)?;
        self.set_orphans(change.root)
    }

    pub(crate) fn remove_orphan(&mut self, side: usize, number: u64) -> Outcome<(), D> {
        let change = match orphan_root(self.plan.anchor()) {
            Some(root) => self.remove(side, &root, number)?,
            None => None,
        };
        let Some(change) = change else {
            // The operation has seen it.
            return Err(self
                .damaged(no_orphan(number), Ask::Orphan { number })
                .into());
        };
        self.set_orphans(change.root)
    }

    fn set_orphans(&mut self, root: Option<(u64, u8)>) -> Outcome<(), D> {
        let new = root.unwrap_or((0, 0));
        let anchor = self.plan.anchor();
        if new == (anchor.orphan_root, anchor.orphan_root_level) {
            return Ok(());
        }
        self.set_anchor(|a| (a.orphan_root, a.orphan_root_level) = new)
    }

    /// Promise and allocate the blocks of an orphan record. They come out of the
    /// share for deletions, because without them nothing can be freed.
    pub(crate) fn supply_orphan(&mut self, fresh: usize) -> Outcome<Pool, D> {
        let need = super::alloc::Need::images(0).with(Purpose::Deletion, fresh as u32);
        loop {
            match self.promise(&need) {
                Ok(()) => break,
                Err(super::alloc::PlanError::Budget { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(self.supply(fresh, self.near_orphans(), Purpose::Deletion)?)
    }
}

/// What one call of [`Files::reclaim`](super::files::Files::reclaim) has done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reclaimed {
    /// A search from any record around to itself has found nothing to do. What is
    /// left are inodes without a name that are in use or that the plan has made. The
    /// plan is as it was.
    Idle,
    /// The records that this call has seen have nothing to do. Call again. The plan
    /// is as it was.
    Passed,
    /// `blocks` blocks of the inode are free now, and there are more.
    Part { inode: u64, blocks: u64 },
    /// The rest of a truncate is done. The inode stays.
    Truncated { inode: u64, blocks: u64 },
    /// The inode, all its blocks and its record are gone.
    Removed { inode: u64, blocks: u64 },
}

/// The position of a worker among the orphan records of one group. Volatile: a new
/// one begins at the start.
#[derive(Debug, Clone, Copy, Default)]
pub struct Reclaimer {
    /// The first number to look at.
    next: u64,
    /// Where a search began that has found nothing so far, and whether it has come
    /// past the end of the tree.
    pass: Option<(u64, bool)>,
}

/// The end of one search.
pub(crate) enum Search {
    Found(u64),
    Passed,
    Idle,
}

impl Reclaimer {
    pub const fn new() -> Self {
        Self {
            next: 0,
            pass: None,
        }
    }

    /// There can be new work at a place that the running search has passed.
    pub const fn wake(&mut self) {
        self.pass = None;
    }

    /// Find the next record with something to do. The search goes on behind the last
    /// one that it found, so that all of them get their turn.
    pub(crate) fn find<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
        is_open: impl Fn(u64) -> bool,
        work: &mut Work<'_>,
    ) -> Result<Search, NameError<D::Error>> {
        let anchor = view.anchor(work.near)?;
        let Some(root) = orphan_root(&anchor) else {
            *self = Self::new();
            return Ok(Search::Idle);
        };
        let (start, mut wrapped) = self.pass.unwrap_or((self.next, false));
        // For the whole call, on both sides of the end of the tree.
        let mut left = SEARCH_LEAVES;
        loop {
            let mut cursor = work.cursor(view, 0, &root, self.next);
            cursor.limit_leaves(left);
            if wrapped {
                cursor.end_before(start);
            }
            loop {
                match cursor.next(view) {
                    Ok(Some(record)) => {
                        self.next = record.inode + 1;
                        if record.kind.truncates() || !is_open(record.inode) {
                            self.pass = None;
                            return Ok(Search::Found(record.inode));
                        }
                    }
                    Ok(None) => break,
                    Err(TreeError::Limit { .. }) => {
                        self.pass = Some((start, wrapped));
                        return Ok(Search::Passed);
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            if wrapped || start == 0 {
                self.pass = None;
                self.next = 0;
                return Ok(Search::Idle);
            }
            left -= cursor.leaves();
            (self.next, wrapped) = (0, true);
            if left == 0 {
                self.pass = Some((start, wrapped));
                return Ok(Search::Passed);
            }
        }
    }
}

/// What is left to do for an inode, as [`orphans`] reports it.
#[derive(Debug, Clone, Copy)]
pub struct Orphan {
    pub inode: u64,
    pub kind: OrphanKind,
    pub cursor: u64,
    pub file_type: Option<FileType>,
    pub size: u64,
    /// Blocks that the inode still holds.
    pub blocks: u64,
}

/// List the orphan records from inode `start` on, each checked against its inode.
/// `visit` returns whether it took the line. Returns the start of the next call, or
/// `None` after the last one. Reads only, and works on every kind of view.
pub fn orphans<D: ReadBlocks>(
    view: &mut View<'_, D>,
    start: u64,
    work: &mut impl Memory,
    mut visit: impl FnMut(&Orphan) -> bool,
) -> Result<Option<u64>, NameError<D::Error>> {
    let work = &mut work.lend();
    let (pages, near) = work.split(0);
    let anchor = view.anchor(near)?;
    let Some(root) = orphan_root(&anchor) else {
        return Ok(None);
    };
    let mut cursor = Cursor::<Orphans>::seek(view, &root, start, pages)?;
    while let Some(record) = cursor.next(view)? {
        let mut inode = InodeRecord::default();
        let kept = judge(view, near, |view, near| {
            stored_with_orphan(view, record.inode, true, near, &mut inode)
        })?;
        let (true, Some(record)) = (kept.exists, kept.orphan) else {
            continue;
        };
        let line = Orphan {
            inode: record.inode,
            kind: record.kind,
            cursor: record.cursor,
            file_type: inode.file_type(),
            size: inode.size,
            blocks: inode.blocks,
        };
        if !visit(&line) {
            return Ok(Some(record.inode));
        }
    }
    Ok(None)
}

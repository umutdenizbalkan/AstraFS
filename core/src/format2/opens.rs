// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Open references of one group (META2c.4), in memory only.
//!
//! An [`Opens`] table counts the references to each inode that is in use. It
//! lives as long as the group's writer. A new recovery starts with an empty table,
//! so nothing on disk may depend on it.
//!
//! - A reference begins by a name: [`Opens::open`] finds only an inode of the
//!   committed state that has one. The other ways are a second reference beside a
//!   given one, and an inode that a committed plan has made, with a name
//!   ([`Opens::open_new`]) or without one ([`Opens::adopt`]). The plan is the proof.
//! - A [`Handle`] is the proof of one reference. Only the table makes it, it cannot
//!   be copied, and [`Opens::close`] takes it back.
//! - The table keeps the only [`OpenFile`] of the inode, with one mapping sequence
//!   for all its references. It also reaches a file without a name. A value from
//!   [`OpenFile::new`] does not.
//!
//! **What the caller has to serialize.**
//!
//! - An open of an inode, against a plan that takes its last name, from the
//!   operation to the end of the plan. Such an operation asks `is_open` and may
//!   remove an inode that nobody uses at once.
//! - [`Opens::open_new`], against every other commit, from the commit of its plan on.
//! - [`Opens::adopt`] of a new inode without a name, against reclamation, from the
//!   commit on. Before that, reclamation in the same plan leaves the inode alone, and
//!   no other plan can see it.
//! - Changes and queries of one file, as [`query`](super::query) asks.
//! - The table itself. Its `&mut` asks for that. A reference that is taken or given
//!   back while a plan is open needs no undo if the plan is dropped, because a plan
//!   never changes the table.
//!
//! A frontend must not move the `OpenFile` out of the table. One that did would
//! reach the inode until it is removed, but never another inode.

use super::{
    alloc::Plan,
    envelope::Context,
    inode::InodeRecord,
    journal::{storage::Pages, writer::GroupWriter},
    names::{InodeId, NameError, judge},
    query::OpenFile,
    reclaim::stored_with_orphan,
    view::{Committed, Stamp, View, ViewStamp},
};
use crate::{Block, ReadBlocks};

/// The entry of one inode. The caller's memory.
#[derive(Debug)]
pub struct OpenInode {
    file: OpenFile,
    generation: u64,
    count: u32,
}

impl Default for OpenInode {
    fn default() -> Self {
        let id = InodeId {
            group: 0,
            number: 0,
        };
        Self {
            file: OpenFile::new(id),
            generation: 0,
            count: 0,
        }
    }
}

/// One open reference. Give it back with [`Opens::close`]. A lost one keeps the
/// inode until the next recovery.
#[derive(Debug)]
#[must_use = "a reference that is not closed keeps the inode"]
pub struct Handle {
    id: InodeId,
    generation: u64,
    admission: Stamp,
}

impl Handle {
    pub const fn id(&self) -> InodeId {
        self.id
    }
    pub const fn generation(&self) -> u64 {
        self.generation
    }
}

/// An inode without a name, made by an open plan. After the commit it is an
/// ordinary orphan, and [`Opens::adopt`] makes the first reference to it.
#[derive(Debug)]
#[must_use = "without a reference the inode is reclaimed"]
pub struct Unnamed {
    pub(crate) id: InodeId,
    pub(crate) generation: u64,
    /// The plan and the committed state that it began with. The sequence and the number
    /// can return after an abort, and the number of a plan with each new ledger.
    pub(crate) plan: ViewStamp,
}

impl Unnamed {
    pub const fn id(&self) -> InodeId {
        self.id
    }
}

/// All inodes of one group that are in use.
#[derive(Debug)]
pub struct Opens<'o> {
    /// The first `count` in ascending order of the number.
    entries: &'o mut [OpenInode],
    count: usize,
    admission: Stamp,
}

impl<'o> Opens<'o> {
    /// An empty table for the group of `base`, with room for as many inodes as
    /// there are entries. Use one for each writer.
    pub fn new(base: &dyn Committed, entries: &'o mut [OpenInode]) -> Self {
        Self {
            entries,
            count: 0,
            admission: Stamp::of(base),
        }
    }

    fn find(&self, number: u64) -> Result<usize, usize> {
        self.entries[..self.count].binary_search_by_key(&number, |e| e.file.id().number)
    }

    fn held(&self, handle: &Handle) -> Option<usize> {
        let at = self.find(handle.id.number).ok()?;
        let same = self.entries[at].generation == handle.generation;
        (same && self.admission.same_admission(&handle.admission)).then_some(at)
    }

    /// Count one more reference. An entry of another inode with this number refuses it: the
    /// handle would not fit the entry, and could not give the reference back.
    fn take<E>(&mut self, id: InodeId, generation: u64) -> Result<Handle, NameError<E>> {
        let at = match self.find(id.number) {
            Ok(at) if self.entries[at].generation != generation => {
                return Err(NameError::NotFound);
            }
            Ok(at) => at,
            Err(at) => {
                if self.is_full() {
                    return Err(NameError::TooManyOpen);
                }
                self.entries[at..=self.count].rotate_right(1);
                self.entries[at] = OpenInode {
                    file: OpenFile::held(id, generation),
                    generation,
                    count: 0,
                };
                self.count += 1;
                at
            }
        };
        let entry = &mut self.entries[at];
        entry.count = entry.count.checked_add(1).ok_or(NameError::TooManyOpen)?;
        Ok(Handle {
            id,
            generation,
            admission: self.admission,
        })
    }

    /// Open an inode that a name has led to. `view` shows the committed state: an
    /// inode of a plan that may be dropped is no inode yet.
    pub fn open<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
        id: InodeId,
        page: &mut Block,
    ) -> Result<Handle, NameError<D::Error>> {
        let stamp = view.stamp();
        if stamp.plan.is_some() || !stamp.base.same_admission(&self.admission) {
            return Err(NameError::Plan(super::alloc::PlanError::Stale));
        }
        if id.group != view.context().group.id() {
            return Err(NameError::CrossGroup);
        }
        // An inode without a name must have an orphan record even so.
        let mut record = InodeRecord::default();
        let kept = judge(view, page, |view, page| {
            stored_with_orphan(view, id.number, false, page, &mut record)
        })?;
        if !kept.exists || record.links == 0 {
            return Err(NameError::NotFound);
        }
        self.take(id, record.generation)
    }

    /// Whether [`Self::open_new`] will give a reference to the inode `id` that `plan` has
    /// made, if the plan commits as it is now. Ask before the commit, when a refusal still
    /// costs nothing, and keep the table and the plan until then. Reads nothing.
    ///
    /// [`NameError::TooManyOpen`] if there is no place. [`NameError::NotFound`] if the plan
    /// has not made the inode, has taken its last name again, has staged its record with a
    /// generation other than [`Plan::sequence`], or is one of another group or admission than
    /// this table.
    pub fn can_open_new<E, Q: Pages + ?Sized>(
        &self,
        context: &Context,
        plan: &Plan<'_, Q>,
        id: InodeId,
    ) -> Result<(), NameError<E>> {
        let own = self.admission.same_admission(&plan.key().base);
        let here = self.admission.is_in(context) && id.group == context.group.id();
        // The staging calls take any record. A handle of another generation reads nothing.
        let new = |r: InodeRecord| r.links != 0 && r.generation == plan.sequence();
        let lives = || plan.made(id.number, context).is_some_and(new);
        if !own || !here || !lives() {
            return Err(NameError::NotFound);
        }
        match self.find(id.number) {
            Ok(at) if self.entries[at].generation != plan.sequence() => Err(NameError::NotFound),
            Err(_) if self.is_full() => Err(NameError::TooManyOpen),
            _ => Ok(()),
        }
    }

    /// Open the inode `id` that `plan` has made with a name. The commit of the plan has
    /// returned with success, and nothing else has been committed since.
    ///
    /// The plan is the proof, and not a record or a number: it belongs to one group of one
    /// volume in one admission, and its images are the state that has been committed. So an
    /// inode whose last name has gone in the same plan is not there. Reads nothing. After
    /// [`Self::can_open_new`] on the same plan and table nothing is left to refuse.
    ///
    /// Everything else is refused as [`NameError::NotFound`]. Then the table is as it was.
    pub fn open_new<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &Plan<'_, Q>,
        id: InodeId,
    ) -> Result<Handle, NameError<E>> {
        // A later transaction may have taken the name or the inode.
        if !plan.has_committed(writer) || plan.sequence() != writer.newest() {
            return Err(NameError::NotFound);
        }
        self.can_open_new(writer.context(), plan, id)?;
        self.take(id, plan.sequence())
    }

    /// Another reference to the same inode, also to one without a name.
    pub fn again<E>(&mut self, handle: &Handle) -> Result<Handle, NameError<E>> {
        self.held(handle).ok_or(NameError::NotFound)?;
        self.take(handle.id, handle.generation)
    }

    /// The first reference to an inode without a name. `plan` has made it, and its
    /// commit has returned. If the table is full the inode is left to reclamation:
    /// ask [`Self::is_full`] before.
    ///
    /// Another plan, another admission or another group is refused as
    /// [`NameError::NotFound`], also if it has made an inode with the same number and
    /// sequence. Then the table is as it was.
    pub fn adopt<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &Plan<'_, Q>,
        unnamed: Unnamed,
    ) -> Result<Handle, NameError<E>> {
        let own = plan.key() == unnamed.plan && plan.has_committed(writer);
        let here = unnamed.id.group == writer.context().group.id() && self.is_of(writer);
        if !own || !here {
            return Err(NameError::NotFound);
        }
        self.take(unnamed.id, unnamed.generation)
    }

    /// The file of a reference, for the operations of
    /// [`Files`](super::files::Files). `None` for a handle of another table.
    pub fn file(&mut self, handle: &Handle) -> Option<&mut OpenFile> {
        let at = self.held(handle)?;
        Some(&mut self.entries[at].file)
    }

    /// The same for operations that only read. They need no lock against each other.
    pub fn get(&self, handle: &Handle) -> Option<&OpenFile> {
        Some(&self.entries[self.held(handle)?].file)
    }

    /// Give one reference back. Returns whether it was the last one of its inode.
    /// If that has no name, [`Reclaimer::wake`](super::reclaim::Reclaimer::wake)
    /// the worker then.
    pub fn close(&mut self, handle: Handle) -> bool {
        let Some(at) = self.held(&handle) else {
            return false;
        };
        self.entries[at].count -= 1;
        if self.entries[at].count != 0 {
            return false;
        }
        self.entries[at..self.count].rotate_left(1);
        self.count -= 1;
        true
    }

    pub fn is_open(&self, number: u64) -> bool {
        self.find(number).is_ok()
    }

    /// Inodes in use.
    pub const fn len(&self) -> usize {
        self.count
    }
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }
    /// Whether an open of one more inode would be refused.
    pub const fn is_full(&self) -> bool {
        self.count == self.entries.len()
    }

    /// Whether this is the table of the group that `writer` has admitted.
    pub(crate) fn is_of(&self, base: &dyn Committed) -> bool {
        Stamp::of(base).same_admission(&self.admission)
    }

    /// The plan has been committed or dropped: [`OpenFile::settle`] for all files.
    pub fn settle(&mut self) {
        let files = self.entries[..self.count].iter_mut();
        files.for_each(|e| e.file.settle());
    }

    /// Reclamation changes the mapping of the inode in the open plan.
    pub(crate) fn change(&mut self, number: u64) {
        if let Ok(at) = self.find(number) {
            self.entries[at].file.change();
        }
    }
}

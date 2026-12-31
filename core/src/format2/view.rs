// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A coherent view of one group's metadata (META2c.1).
//!
//! Between a commit and its checkpoint, a home on the device can pass every
//! check and still be old. A [`View`] therefore takes each block from the
//! newest committed pin first and from the device home only without one. A
//! view of a running [`Plan`](super::alloc::Plan) looks at that plan's own
//! staged blocks before both; no other view can see them. The chosen bytes
//! are the only ones judged: a bad current image is an error and never
//! falls back to an older version.
//!
//! The base of a view is a [`Committed`] state: the group writer, the
//! admission of a finished recovery, or an explicit [`Offline`] statement
//! about an image without live transactions. There is no way to read the
//! homes of a group and call the result recovered.

use super::{
    anchor::Anchor,
    envelope::{Context, Generation, Owner},
    error::Error,
    journal::{
        recover::Admission,
        scan::Classification,
        storage::{Pages, Record},
        tail::Tail,
        writer::GroupWriter,
    },
    tree::Doubt,
};
use crate::{Block, ReadBlocks};
use core::sync::atomic::{AtomicU64, Ordering};

mod sealed {
    pub trait Sealed {}
}

/// A number that nothing else in this program has had. It has no meaning beyond that and
/// never reaches a device. Relaxed order is enough for that and orders no other memory.
///
/// This assumes that nobody takes 2^64 of them: `fetch_add` wraps without an error.
pub(crate) fn unique() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Copy the image of `home` that waits for a checkpoint, if there is one. Else the home is
/// current. Every committed view chooses here, whoever reads the home for it.
pub(crate) fn copy_pinned(
    base: &dyn Committed,
    home: u64,
    page: &mut Block,
    counts: &mut Counts,
) -> bool {
    let Some(block) = base.pinned(home) else {
        return false;
    };
    page.copy_from_slice(block);
    counts.pin_hits += 1;
    true
}

/// Refuse work after a failure, whether or not it would read the device.
fn admit<D: ReadBlocks>(device: &D, base: &dyn Committed) -> Result<(), ViewError<D::Error>> {
    if base.stopped() || device.requires_reopen() {
        return Err(ViewError::Stopped);
    }
    Ok(())
}

/// Copy the current bytes of `home` into `page`, unchecked. This is [`View::fetch`] without a
/// view, for a caller that has no other use for one.
pub(crate) fn fetch<D: ReadBlocks>(
    device: &mut D,
    base: &dyn Committed,
    plan: Option<&dyn Staged>,
    counts: &mut Counts,
    home: u64,
    page: &mut Block,
) -> Result<(Origin, Generation), ViewError<D::Error>> {
    admit(device, base)?;
    let newest = base.newest();
    if let Some(block) = plan.and_then(|p| p.staged(home)) {
        page.copy_from_slice(block);
        counts.staged_hits += 1;
        // A plan exists only with a next sequence.
        return Ok((
            Origin::Staged,
            Generation::Exactly(newest.saturating_add(1)),
        ));
    }
    let limit = Generation::AtMost(newest);
    if copy_pinned(base, home, page, counts) {
        return Ok((Origin::Pinned, limit));
    }
    read_home(device, base, counts, home, page)?;
    Ok((Origin::Home, limit))
}

/// The same for [`View::read_home`].
fn read_home<D: ReadBlocks>(
    device: &mut D,
    base: &dyn Committed,
    counts: &mut Counts,
    home: u64,
    page: &mut Block,
) -> Result<(), ViewError<D::Error>> {
    admit(device, base)?;
    counts.reads += 1;
    device
        .read(home, page)
        .map_err(|error| ViewError::Read { block: home, error })
}

/// The acknowledged state of one group. Sealed: only the states below exist.
pub trait Committed: sealed::Sealed {
    fn context(&self) -> &Context;
    /// The newest acknowledged sequence, which bounds every committed
    /// generation. This is not the checkpoint sequence `c`.
    fn newest(&self) -> u64;
    /// The epoch of the recovery that admitted this state.
    fn epoch(&self) -> u64;
    /// The newest committed image of `home`, while its home is stale.
    fn pinned(&self, home: u64) -> Option<&Block>;
    /// An earlier device failure ended this state. Reopen the group.
    fn stopped(&self) -> bool;
    /// Stop further writes to the group after a metadata error.
    fn fault(&self);
    /// Tells this value from every other one, also from one for the same group with the
    /// same stamp. A lookup that waits for a read needs it to know its base again. `None`
    /// for a state that such a lookup cannot use.
    fn instance(&self) -> Option<u64>;
}

impl<P: Pages + ?Sized> sealed::Sealed for GroupWriter<'_, '_, P> {}
impl<P: Pages + ?Sized> Committed for GroupWriter<'_, '_, P> {
    fn context(&self) -> &Context {
        self.context()
    }
    fn newest(&self) -> u64 {
        self.newest()
    }
    fn epoch(&self) -> u64 {
        self.tail().epoch
    }
    fn pinned(&self, home: u64) -> Option<&Block> {
        self.pinned(home)
    }
    fn stopped(&self) -> bool {
        self.device_stopped()
    }
    fn fault(&self) {
        self.fault();
    }
    fn instance(&self) -> Option<u64> {
        Some(self.instance())
    }
}

/// A finished recovery has installed every accepted transaction.
impl sealed::Sealed for Admission {}
impl Committed for Admission {
    fn context(&self) -> &Context {
        &self.context
    }
    fn newest(&self) -> u64 {
        self.tail().c
    }
    fn epoch(&self) -> u64 {
        self.tail().epoch
    }
    fn pinned(&self, _: u64) -> Option<&Block> {
        None
    }
    fn stopped(&self) -> bool {
        false
    }
    fn fault(&self) {}
    /// The writer that it becomes has one.
    fn instance(&self) -> Option<u64> {
        None
    }
}

/// An image whose homes are complete through a tail's `c`. The caller states
/// that no transaction follows the tail and that no floor is active; nothing
/// here can check it. For offline tools and tests of images at rest.
#[derive(Debug, Clone, Copy)]
pub struct Offline {
    context: Context,
    newest: u64,
    epoch: u64,
    /// Copies share it, because they make the same statement.
    instance: u64,
}

impl Offline {
    pub fn at(context: Context, tail: &Tail) -> Self {
        Self {
            context,
            newest: tail.c,
            epoch: tail.epoch,
            instance: unique(),
        }
    }
}

impl sealed::Sealed for Offline {}
impl Committed for Offline {
    fn context(&self) -> &Context {
        &self.context
    }
    fn newest(&self) -> u64 {
        self.newest
    }
    fn epoch(&self) -> u64 {
        self.epoch
    }
    fn pinned(&self, _: u64) -> Option<&Block> {
        None
    }
    fn stopped(&self) -> bool {
        false
    }
    fn fault(&self) {}
    fn instance(&self) -> Option<u64> {
        Some(self.instance)
    }
}

/// A group as recovery would admit it, without a write: the homes under the images
/// of the accepted transactions. For reports about a volume that is not mounted for
/// writing, such as [`orphans`](super::reclaim::orphans).
#[derive(Debug)]
pub struct Inspection<'a, P: Pages + ?Sized> {
    context: Context,
    epoch: u64,
    newest: u64,
    records: &'a [Record],
    pages: &'a P,
    instance: u64,
}

impl<'a, P: Pages + ?Sized> Inspection<'a, P> {
    /// `found` comes from a [`classify`] of this group with [`Retention::Retain`], and
    /// nothing has used its storage since. The storage and the device stay as they are
    /// as long as the inspection lives.
    ///
    /// [`classify`]: super::journal::scan::classify
    /// [`Retention::Retain`]: super::journal::scan::Retention::Retain
    pub fn of(
        context: Context,
        found: &Classification,
        records: &'a [Record],
        pages: &'a P,
    ) -> Self {
        Self {
            context,
            epoch: found.tail.epoch,
            newest: found.newest,
            records: records.get(..found.images).unwrap_or(&[]),
            pages,
            instance: unique(),
        }
    }
}

impl<P: Pages + ?Sized> sealed::Sealed for Inspection<'_, P> {}
impl<P: Pages + ?Sized> Committed for Inspection<'_, P> {
    fn context(&self) -> &Context {
        &self.context
    }
    fn newest(&self) -> u64 {
        self.newest
    }
    fn epoch(&self) -> u64 {
        self.epoch
    }
    fn pinned(&self, home: u64) -> Option<&Block> {
        let is_newest = |r: &Record| r.image().is_some_and(|i| i.home == home);
        self.pages.page(self.records.iter().rposition(is_newest)?)
    }
    fn stopped(&self) -> bool {
        false
    }
    fn fault(&self) {}
    fn instance(&self) -> Option<u64> {
        Some(self.instance)
    }
}

/// The staged blocks of a plan, for its own view.
pub(crate) trait Staged {
    /// The plan and how often it changed.
    fn version(&self) -> (u64, u64);
    fn staged(&self, home: u64) -> Option<&Block>;
    /// Whether the plan may have changed the root of a tree of `owner`: it
    /// has staged the anchor or, for a tree of an inode, any inode leaf.
    fn names_root(&self, owner: Owner, context: &Context) -> bool;
}

/// Which committed state a value belongs to. Every recovery starts a new
/// epoch and every commit a new sequence, so two states with equal stamps
/// hold the same metadata. A checkpoint moves images home and keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    volume_id: [u8; 16],
    group: u32,
    epoch: u64,
    newest: u64,
}

impl Stamp {
    pub(crate) fn of(base: &dyn Committed) -> Self {
        Self {
            volume_id: base.context().volume_id,
            group: base.context().group.id(),
            epoch: base.epoch(),
            newest: base.newest(),
        }
    }

    /// The newest acknowledged sequence of the state.
    pub const fn newest(&self) -> u64 {
        self.newest
    }

    /// The volume and the group.
    pub(crate) const fn place(&self) -> ([u8; 16], u32) {
        (self.volume_id, self.group)
    }

    /// Whether this is a state of the group that `context` describes.
    pub(crate) fn is_in(&self, context: &Context) -> bool {
        self.volume_id == context.volume_id && self.group == context.group.id()
    }

    /// Whether both belong to one admission of one group.
    pub(crate) fn same_admission(&self, other: &Self) -> bool {
        Self { newest: 0, ..*self }
            == Self {
                newest: 0,
                ..*other
            }
    }
}

/// The stamp of a view: its base, and the plan and plan version it sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewStamp {
    pub(crate) base: Stamp,
    pub(crate) plan: Option<(u64, u64)>,
}

/// Where a block came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// This plan's own, unacknowledged version.
    Staged,
    /// A committed image that waits for a checkpoint.
    Pinned,
    /// The device home.
    Home,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewError<E> {
    /// The device or the writer reports an earlier failure. Also returned
    /// for blocks that need no device read.
    Stopped,
    /// The device could not read this block. Nothing was judged.
    Read { block: u64, error: E },
    /// The current version of a block breaks a rule. It stops the writer of
    /// the group, unless the plan's own edits can be the cause.
    Structure(Error),
}

/// What a view did since it was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    /// Tree blocks judged.
    pub visits: u64,
    /// Device reads of homes.
    pub reads: u64,
    pub pin_hits: u64,
    pub staged_hits: u64,
    /// Keys compared while searching a node or a leaf.
    pub steps: u64,
    /// Device reads of file data. Not part of `reads`.
    pub data_reads: u64,
}

impl Counts {
    pub(crate) const fn add(&mut self, more: &Self) {
        self.visits += more.visits;
        self.reads += more.reads;
        self.pin_hits += more.pin_hits;
        self.staged_hits += more.staged_hits;
        self.steps += more.steps;
        self.data_reads += more.data_reads;
    }
}

/// A stable view. It borrows its base, so no commit and no checkpoint can
/// run while it lives.
pub struct View<'v, D> {
    device: &'v mut D,
    base: &'v dyn Committed,
    plan: Option<&'v dyn Staged>,
    /// Part of the search for the source of an error, which judges for
    /// itself. Failed checks here stop nothing.
    quiet: bool,
    /// The last failed check of a tree block, while nobody has said yet whose failure it
    /// is. Whoever starts a walk [settles](super::tree::settle) it when the walk is over,
    /// so that the search does not stand on top of it.
    doubt: Option<Doubt>,
    pub counts: Counts,
}

impl<'v, D: ReadBlocks> View<'v, D> {
    /// The acknowledged state, as every reader but the planner sees it.
    pub fn new(device: &'v mut D, base: &'v dyn Committed) -> Self {
        Self {
            device,
            base,
            plan: None,
            quiet: false,
            doubt: None,
            counts: Counts::default(),
        }
    }

    pub(crate) fn planned(
        device: &'v mut D,
        base: &'v dyn Committed,
        plan: &'v dyn Staged,
    ) -> Self {
        Self {
            plan: Some(plan),
            ..Self::new(device, base)
        }
    }

    pub fn context(&self) -> &Context {
        self.base.context()
    }

    pub fn stamp(&self) -> ViewStamp {
        ViewStamp {
            base: Stamp::of(self.base),
            plan: self.plan.map(|p| p.version()),
        }
    }

    /// The base of a view without a plan, for a lookup that outlives it.
    pub(crate) fn settled(&self) -> Option<&'v dyn Committed> {
        (self.plan.is_none() && !self.quiet).then_some(self.base)
    }

    /// Refuse work after a failure, whether or not it would read the device.
    pub(crate) fn admit(&self) -> Result<(), ViewError<D::Error>> {
        admit(self.device, self.base)
    }

    /// Whether `home` has a staged or pinned version.
    pub(crate) fn in_memory(&self, home: u64) -> bool {
        self.plan.is_some_and(|p| p.staged(home).is_some()) || self.base.pinned(home).is_some()
    }

    /// Whether this view's plan may have chosen the root of `owner`'s tree.
    pub(crate) fn names_root(&self, owner: Owner) -> bool {
        self.plan
            .is_some_and(|p| p.names_root(owner, self.context()))
    }

    /// Copy the current version of `home` into `page`. Unchecked: the caller
    /// judges it with the generation rule that comes with it.
    pub(crate) fn fetch(
        &mut self,
        home: u64,
        page: &mut Block,
    ) -> Result<(Origin, Generation), ViewError<D::Error>> {
        debug_assert!(self.doubt.is_none(), "a failed check was not settled");
        let counts = &mut self.counts;
        fetch(self.device, self.base, self.plan, counts, home, page)
    }

    /// The device home, even if a newer version exists. Only the summary
    /// check compares homes with each other.
    pub(crate) fn read_home(
        &mut self,
        home: u64,
        page: &mut Block,
    ) -> Result<(), ViewError<D::Error>> {
        read_home(self.device, self.base, &mut self.counts, home, page)
    }

    /// The device bytes of a file data block. No image of it exists.
    pub(crate) fn read_data(
        &mut self,
        block: u64,
        page: &mut Block,
    ) -> Result<(), ViewError<D::Error>> {
        self.admit()?;
        self.counts.data_reads += 1;
        self.device
            .read_file_block(block, page)
            .map_err(|error| ViewError::Read { block, error })
    }

    /// The newest generation that this view can show.
    pub(crate) fn horizon(&self) -> u64 {
        let own = u64::from(self.plan.is_some());
        self.base.newest().saturating_add(own)
    }

    /// Run `f` on a quiet view of the same state, with the plan's edits or
    /// without them. Its reads count here, its visits and steps do not.
    pub(crate) fn quietly<R>(&mut self, edits: bool, f: impl FnOnce(&mut Self) -> R) -> R {
        // The same view for a while, so that the search costs no second one.
        let plan = self.plan;
        self.plan = plan.filter(|_| edits);
        let quiet = core::mem::replace(&mut self.quiet, true);
        let (visits, steps) = (self.counts.visits, self.counts.steps);
        let result = f(self);
        (self.plan, self.quiet) = (plan, quiet);
        (self.counts.visits, self.counts.steps) = (visits, steps);
        result
    }

    /// Whether a failed check needs [`View::quietly`] to find its source.
    pub(crate) const fn edited(&self) -> bool {
        self.plan.is_some() && !self.quiet
    }

    /// Keep what a failed check of an [edited](Self::edited) view was about.
    pub(crate) fn doubt(&mut self, doubt: Doubt) {
        self.doubt = Some(doubt);
    }

    pub(crate) const fn has_doubt(&self) -> bool {
        self.doubt.is_some()
    }

    pub(crate) const fn take_doubt(&mut self) -> Option<Doubt> {
        self.doubt.take()
    }

    /// Turn a failed check into an error, and stop the group's writer.
    pub(crate) fn reject(&self, origin: Origin, error: Error) -> ViewError<D::Error> {
        if origin != Origin::Staged && !self.quiet {
            self.base.fault();
        }
        ViewError::Structure(error)
    }

    /// The current anchor. `page` is working space.
    pub fn anchor(&mut self, page: &mut Block) -> Result<Anchor, ViewError<D::Error>> {
        let (origin, generation) = self.fetch(self.context().group.start(), page)?;
        Anchor::decode(page, generation, self.context()).map_err(|e| self.reject(origin, e))
    }
}

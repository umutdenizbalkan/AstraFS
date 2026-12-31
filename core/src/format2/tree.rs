// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! On-demand traversal of the inode, orphan, directory and mapping trees
//! (META2c.1).
//!
//! All four trees share one descent. Each block is judged with everything
//! that the path to it says: its type and level, its address inside the
//! group's dynamic area, its owner, the view's generation rule, whether it is
//! the root, and the half-open key interval that its ancestors leave to it.
//! An entry's key is a lower bound of its subtree and need not occur in it.
//!
//! The level drops by one per step, so a point descent visits at most eight
//! blocks. In a scan every visited block has at least one key of its own
//! interval, and the intervals are disjoint, so no block passes twice and a
//! scan ends after at most as many blocks as the group has.
//!
//! In a plan's view a failed check can have two sources. It stops the group
//! only if the committed state fails without the plan's edits: either the
//! plan has no part in what was compared, or the same place in the committed
//! tree fails as well. Then the plan's own mistakes stay with the plan, and
//! its edits do not hide damage.
//!
//! Such a check needs further walks, in the committed tree. They do not start from inside
//! the walk that failed: this one only leaves a [`Doubt`] in its view and ends, and
//! whoever started it calls [`settle`]. So the search runs on the stack that the walk has
//! given back, and it cannot call itself: it uses quiet views, which leave no doubt.
//!
//! These checks cover the visited paths only. A lookup says nothing about
//! other subtrees, and nothing here compares a tree with the bitmap, the
//! counters or another tree. That is the work of FSCK (META2c.5). Names,
//! parents and the mapping query have their own later bounds.

use super::{
    anchor::Anchor,
    bytes::u64_at,
    dir::{DirEntry, DirLeaf},
    envelope::{
        self, Context, ENVELOPE, Envelope, Expect, Generation, MAX_LEVEL, Magic, MagicRule, Owner,
        Position, dynamic,
    },
    error::{Error, Field, Problem, Structure, range},
    inode::{FileType, InodeLeaf, InodeRecord, fork},
    mapping::{ExtentLeaf, InlineItems, Item, ItemRef, State},
    node::InternalNode,
    orphan::{OrphanLeaf, OrphanRecord},
    view::{Origin, View, ViewError, ViewStamp},
};
use crate::{Block, ReadBlocks};
use core::{borrow::BorrowMut, marker::PhantomData};

pub mod resume;

/// The most blocks on one path.
pub const MAX_HEIGHT: usize = MAX_LEVEL as usize + 1;

mod sealed {
    pub trait Sealed {}
}

/// One of the four trees. Reserved kinds have no implementation.
pub trait Tree: sealed::Sealed {
    const MAGIC: Magic;
    const LEAF: Structure;
    /// Bytes between the keys of a leaf.
    const STRIDE: usize;
    /// Records in a leaf of fixed records. `None` for a slotted leaf.
    const SLOTS: Option<usize>;
    /// Whether new keys mostly follow all others. Then a full block at the
    /// right edge stays full when it splits.
    const APPEND: bool;
    type Item<'a>;

    /// Every codec check of a leaf.
    fn check(block: &Block, envelope: &Envelope, context: &Context) -> Result<(), Error>;
    /// Item `index` of a leaf that passed [`Tree::check`].
    fn item<'a>(
        block: &'a Block,
        envelope: &Envelope,
        index: usize,
        context: &Context,
    ) -> Option<Self::Item<'a>>;
    /// Where the item's keys end, for items that cover a range.
    fn end(_: &Self::Item<'_>) -> Option<u64> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inodes {}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orphans {}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Directory {}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extents {}

impl sealed::Sealed for Inodes {}
impl Tree for Inodes {
    const MAGIC: Magic = Magic::Inode;
    const LEAF: Structure = Structure::InodeLeaf;
    const STRIDE: usize = 256;
    const SLOTS: Option<usize> = Some(15);
    const APPEND: bool = true;
    type Item<'a> = InodeRecord;
    fn check(block: &Block, envelope: &Envelope, context: &Context) -> Result<(), Error> {
        InodeLeaf::check_records(block, envelope, context)
    }
    fn item(block: &Block, envelope: &Envelope, i: usize, _: &Context) -> Option<InodeRecord> {
        InodeLeaf::checked(block, envelope).record(i)
    }
}

impl sealed::Sealed for Orphans {}
impl Tree for Orphans {
    const MAGIC: Magic = Magic::Orphan;
    const LEAF: Structure = Structure::OrphanLeaf;
    const STRIDE: usize = 32;
    const SLOTS: Option<usize> = Some(125);
    const APPEND: bool = false;
    type Item<'a> = OrphanRecord;
    fn check(block: &Block, envelope: &Envelope, _: &Context) -> Result<(), Error> {
        OrphanLeaf::check_body(block, envelope).map(|_| ())
    }
    fn item(block: &Block, envelope: &Envelope, i: usize, _: &Context) -> Option<OrphanRecord> {
        OrphanLeaf::checked(block, envelope).record(i)
    }
}

impl sealed::Sealed for Directory {}
impl Tree for Directory {
    const MAGIC: Magic = Magic::Directory;
    const LEAF: Structure = Structure::SlottedLeaf;
    const STRIDE: usize = 12;
    const SLOTS: Option<usize> = None;
    const APPEND: bool = false;
    type Item<'a> = DirEntry<'a>;
    fn check(block: &Block, envelope: &Envelope, _: &Context) -> Result<(), Error> {
        DirLeaf::check_body(block, envelope).map(|_| ())
    }
    fn item<'a>(
        block: &'a Block,
        envelope: &Envelope,
        i: usize,
        _: &Context,
    ) -> Option<DirEntry<'a>> {
        DirLeaf::checked(block, envelope).entry(i)
    }
}

impl sealed::Sealed for Extents {}
impl Tree for Extents {
    const MAGIC: Magic = Magic::Extent;
    const LEAF: Structure = Structure::SlottedLeaf;
    const STRIDE: usize = 12;
    const SLOTS: Option<usize> = None;
    const APPEND: bool = true;
    type Item<'a> = ItemRef<'a>;
    fn check(block: &Block, envelope: &Envelope, context: &Context) -> Result<(), Error> {
        ExtentLeaf::check_body(block, envelope, context).map(|_| ())
    }
    fn item<'a>(
        block: &'a Block,
        envelope: &Envelope,
        i: usize,
        context: &Context,
    ) -> Option<ItemRef<'a>> {
        ExtentLeaf::checked(block, envelope).item(i, context)
    }
    fn end(item: &ItemRef<'_>) -> Option<u64> {
        let item = item.item();
        item.logical.checked_add(item.blocks.into())
    }
}

/// The root of a tree that has at least one block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Root<K> {
    address: u64,
    level: u8,
    owner: Owner,
    /// A running operation has put this root in place, and the anchor or inode
    /// that names it does not follow yet.
    moved: bool,
    kind: PhantomData<K>,
}

impl<K> Root<K> {
    pub(crate) const fn new(address: u64, level: u8, owner: Owner) -> Self {
        Self {
            address,
            level,
            owner,
            moved: false,
            kind: PhantomData,
        }
    }
    pub const fn address(&self) -> u64 {
        self.address
    }
    pub const fn level(&self) -> u8 {
        self.level
    }
    pub(crate) const fn owner(&self) -> Owner {
        self.owner
    }
    /// The same root for another type of tree, where only its type has been lost.
    const fn of<J>(&self) -> Root<J> {
        Root {
            address: self.address,
            level: self.level,
            owner: self.owner,
            moved: self.moved,
            kind: PhantomData,
        }
    }
    /// A tree without a block. Only its owner counts.
    pub(crate) const fn empty(owner: Owner) -> Self {
        Self::new(0, 0, owner)
    }
    /// The root block of the same tree after a change that no record names yet.
    pub(crate) const fn moved(&self, address: u64, level: u8) -> Self {
        Self {
            moved: true,
            ..Self::new(address, level, self.owner)
        }
    }
}

/// The owner of the trees of an inode.
pub(crate) const fn owner_of(record: &InodeRecord) -> Owner {
    Owner::Inode {
        number: record.number,
        generation: record.generation,
    }
}

/// Every group has an inode tree. Its root leaf may be empty.
pub const fn inode_root(anchor: &Anchor) -> Root<Inodes> {
    Root::new(anchor.inode_root, anchor.inode_root_level, Owner::Group)
}

/// `None` when the group has no orphan tree.
pub const fn orphan_root(anchor: &Anchor) -> Option<Root<Orphans>> {
    if anchor.orphan_root == 0 {
        return None;
    }
    Some(Root::new(
        anchor.orphan_root,
        anchor.orphan_root_level,
        Owner::Group,
    ))
}

fn fork_root<K>(record: &InodeRecord) -> Root<K> {
    let owner = owner_of(record);
    let address = u64_at(&record.fork, 0).unwrap_or(0);
    Root::new(address, record.fork[8], owner)
}

/// The tree of a directory, or `None` for an empty fork. `record` must come
/// from the inode tree of the same view. Another file type is an error.
pub fn directory_root(record: &InodeRecord) -> Result<Option<Root<Directory>>, Error> {
    let kind = record.file_type();
    if kind != Some(FileType::Directory) {
        return Err(Error::new(
            Structure::InodeRecord,
            Field::Mode,
            Problem::Unknown {
                value: record.mode.into(),
            },
        ));
    }
    Ok((record.data_format == fork::TREE).then(|| fork_root(record)))
}

/// The mappings of a regular file or symlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileMap {
    /// No mapping: a hole up to the size.
    Empty,
    /// The target of a short symlink, which maps no block.
    Target,
    /// One or two items in the record
    /// ([`InodeLeaf::inline_items`](super::inode::InodeLeaf::inline_items)).
    Inline,
    Tree(Root<Extents>),
}

/// How a file maps its blocks. The conditions of [`directory_root`] apply.
pub fn extent_root(record: &InodeRecord) -> Result<FileMap, Error> {
    match (record.file_type(), record.data_format) {
        (Some(FileType::Regular), fork::EMPTY) => Ok(FileMap::Empty),
        (Some(FileType::Regular), fork::TREE) => Ok(FileMap::Tree(fork_root(record))),
        (Some(FileType::Regular | FileType::Symlink), fork::EXTENTS) => Ok(FileMap::Inline),
        (Some(FileType::Symlink), fork::INLINE) => Ok(FileMap::Target),
        _ => Err(Error::new(
            Structure::InodeRecord,
            Field::DataForkFormat,
            Problem::Unknown {
                value: record.data_format.into(),
            },
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeError<E> {
    View(ViewError<E>),
    /// The cursor belongs to another committed state, plan version or group.
    /// Start again from the current root.
    Stale,
    /// The caller gave fewer working pages than the tree has levels.
    Pages {
        needed: usize,
        available: usize,
    },
    /// The scan used its block limit. Its position is kept.
    Limit {
        visits: u64,
    },
}

impl<E> From<ViewError<E>> for TreeError<E> {
    fn from(error: ViewError<E>) -> Self {
        Self::View(error)
    }
}

impl<E> TreeError<E> {
    /// The failed check, if this is one.
    pub const fn structure(&self) -> Option<&Error> {
        match self {
            Self::View(ViewError::Structure(error)) => Some(error),
            _ => None,
        }
    }
}

/// Proof that a view reached this tree block from its root. A plan accepts it
/// as the ownership evidence of a release: from the committed state while the
/// plan is current, and from the plan's own view until the plan changes. Never
/// from another plan's view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockClaim {
    pub(crate) stamp: ViewStamp,
    pub(crate) trail: Trail,
    pub(crate) envelope: Envelope,
}

/// Where a claim was found, to look there again without the plan's edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Trail {
    root: (u64, u8),
    /// See [`Root::moved`].
    moved: bool,
    owner: Owner,
    /// The first key of the block, or the first logical block of the extent.
    /// Not a separator, which a plan can move without touching the block.
    key: u64,
    /// The plan has staged a block of the path.
    staged: bool,
}

impl BlockClaim {
    pub const fn address(&self) -> u64 {
        self.envelope.address
    }
    pub const fn level(&self) -> u8 {
        self.envelope.level
    }
    pub const fn envelope(&self) -> &Envelope {
        &self.envelope
    }
}

/// Proof that a mapping item of this file named the extent. It proves neither
/// that no other file names it nor that the bitmap agrees; FSCK does. It holds
/// as long as a [`BlockClaim`] of the same view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtentClaim {
    pub(crate) stamp: ViewStamp,
    pub(crate) trail: Trail,
    pub(crate) start: u64,
    pub(crate) blocks: u32,
    pub(crate) inode: u64,
    pub(crate) allocation_generation: u64,
    pub(crate) state: State,
}

impl ExtentClaim {
    pub const fn start(&self) -> u64 {
        self.start
    }
    pub const fn blocks(&self) -> u32 {
        self.blocks
    }
    pub const fn inode(&self) -> u64 {
        self.inode
    }
    pub const fn allocation_generation(&self) -> u64 {
        self.allocation_generation
    }
    pub const fn state(&self) -> State {
        self.state
    }
    /// The first logical block.
    pub const fn logical(&self) -> u64 {
        self.trail.key
    }
    pub(crate) const fn owner(&self) -> Owner {
        self.trail.owner
    }

    /// The claim on `item`, which the current mappings of `owner` contain.
    /// `root` is the root of its tree, `None` for an item in the inode.
    /// `staged` says that a staged block holds it.
    pub(crate) fn of(
        stamp: ViewStamp,
        owner: (u64, u64),
        root: Option<&Root<Extents>>,
        staged: bool,
        item: &Item,
    ) -> Self {
        let (number, generation) = owner;
        Self {
            stamp,
            trail: Trail {
                root: root.map_or((0, 0), |r| (r.address, r.level)),
                moved: root.is_none_or(|r| r.moved),
                owner: Owner::Inode { number, generation },
                key: item.logical,
                staged,
            },
            start: item.physical,
            blocks: item.blocks,
            inode: number,
            allocation_generation: item.allocation_generation,
            state: item.state,
        }
    }

    /// A nonempty part of the extent.
    pub fn part(&self, offset: u32, blocks: u32) -> Option<Self> {
        let end = offset.checked_add(blocks)?;
        (blocks != 0 && end <= self.blocks).then(|| Self {
            trail: Trail {
                key: self.trail.key.saturating_add(offset.into()),
                ..self.trail
            },
            start: self.start + u64::from(offset),
            blocks,
            ..*self
        })
    }
}

/// One block to visit, with all that its ancestors say about it.
#[derive(Debug, Clone, Copy)]
struct Step {
    address: u64,
    level: u8,
    low: u64,
    /// Exclusive. `None` on the right edge of the tree.
    high: Option<u64>,
    position: Position,
    /// The plan of this view staged the block or one above it.
    staged: bool,
}

impl Step {
    const fn root<K>(root: &Root<K>) -> Self {
        Self {
            address: root.address,
            level: root.level,
            low: 0,
            high: None,
            position: Position::Root,
            staged: false,
        }
    }

    /// Decoders check children, but a root can come from anywhere.
    fn inside(&self, context: &Context) -> Result<(), Error> {
        let (level, address) = (self.level.into(), self.address);
        range(
            Structure::Envelope,
            Field::Level,
            0,
            MAX_LEVEL.into(),
            level,
        )
        .and_then(|()| dynamic(Structure::Envelope, Field::Address, context, address))
        .map_err(|e| e.at(address))
    }

    /// Every check of the block in `page`, whoever has read it.
    #[inline(always)]
    fn judge<K: Tree>(
        &self,
        root: &Root<K>,
        generation: Generation,
        page: &Block,
        context: &Context,
    ) -> Result<Envelope, Error> {
        let mut checked = self.header(K::MAGIC, root.owner, generation, page, context);
        self.body::<K>(page, context, &mut checked);
        checked
    }

    /// The first half: the checksum and the header.
    #[inline(never)]
    fn header(
        &self,
        magic: Magic,
        owner: Owner,
        generation: Generation,
        page: &Block,
        context: &Context,
    ) -> Result<Envelope, Error> {
        let expected = Expect {
            magic: MagicRule::Exactly(magic, self.level),
            address: self.address,
            owner,
            generation,
            position: self.position,
        };
        envelope::check(page, &expected, context)
    }

    /// The other half: what is in the block. The keys have to lie in its interval. An error
    /// takes the place of the header, so that both are on the stack once.
    #[inline(never)]
    fn body<K: Tree>(
        &self,
        page: &Block,
        context: &Context,
        checked: &mut Result<Envelope, Error>,
    ) {
        let Ok(envelope) = checked else { return };
        let result = if self.level > 0 {
            self.node(page, envelope, context)
        } else {
            K::check(page, envelope, context).and_then(|()| leaf_range::<K>(page, envelope, self))
        };
        if let Err(error) = result {
            *checked = Err(error);
        }
    }

    #[inline(never)]
    fn node(&self, page: &Block, envelope: &Envelope, context: &Context) -> Result<(), Error> {
        InternalNode::check_body(page, envelope, context)?.check_range(self.low, self.high)
    }

    /// Where an exact search for `key` goes from the checked block in `page` with `count`
    /// keys. `steps` counts comparisons.
    fn turn<K: Tree>(&self, key: u64, page: &Block, count: usize, steps: &mut u64) -> Turn {
        if self.level == 0 {
            let i = rank(page, K::STRIDE, count, key, false, steps);
            let found = i < count && key_at(page, K::STRIDE, i) == key;
            return Turn::End(found.then_some(i));
        }
        match rank(page, NODE_STRIDE, count, key, true, steps).checked_sub(1) {
            Some(i) => Turn::Down(self.child(page, count, i)),
            None => Turn::End(None),
        }
    }

    /// The child at `index` of the checked internal node in `page`.
    fn child(&self, page: &Block, count: usize, index: usize) -> Self {
        let key = |i| key_at(page, NODE_STRIDE, i);
        Self {
            address: u64_at(page, ENVELOPE + NODE_STRIDE * index + 8).unwrap_or(0),
            level: self.level - 1,
            low: key(index),
            high: if index + 1 < count {
                Some(key(index + 1))
            } else {
                self.high
            },
            position: Position::NonRoot,
            staged: self.staged,
        }
    }
}

/// What follows a checked block in an exact search.
enum Turn {
    Down(Step),
    /// The item of the leaf that has the key. Without one the tree does not have it: a
    /// leaf does not, or it lies below every separator of a node.
    End(Option<usize>),
}

const NODE_STRIDE: usize = 16;

fn key_at(page: &Block, stride: usize, index: usize) -> u64 {
    u64_at(page, ENVELOPE + stride * index).unwrap_or(0)
}

/// How many of the `count` keys are below `key`, or at most `key` with
/// `inclusive`.
fn rank(
    page: &Block,
    stride: usize,
    count: usize,
    key: u64,
    inclusive: bool,
    steps: &mut u64,
) -> usize {
    let (mut low, mut high) = (0, count);
    while low < high {
        let middle = low + (high - low) / 2;
        let found = key_at(page, stride, middle);
        *steps += 1;
        if found < key || inclusive && found == key {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    low
}

/// A failed check of a tree block in the view of a plan, with what it takes to look at the
/// same place without the plan.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Doubt {
    error: Error,
    magic: Magic,
    root: Root<()>,
    keys: [u64; 4],
    staged: bool,
}

/// Read one block of the tree and check it completely. Marks the step when
/// the block is staged. A failed check in the view of a plan leaves a [`Doubt`].
fn load<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    step: &mut Step,
    page: &mut Block,
) -> Result<Envelope, ViewError<D::Error>> {
    let generation = get(view, step, page)?;
    match &step.judge(root, generation, page, view.context()) {
        Ok(envelope) => Ok(*envelope),
        Err(error) => Err(suspect(view, root, step, page, error)),
    }
}

/// Read the block of the step, unchecked.
#[inline(never)]
fn get<D: ReadBlocks>(
    view: &mut View<'_, D>,
    step: &mut Step,
    page: &mut Block,
) -> Result<Generation, ViewError<D::Error>> {
    let inside = step.inside(view.context());
    inside.map_err(ViewError::Structure)?;
    let (origin, generation) = view.fetch(step.address, page)?;
    view.counts.visits += 1;
    step.staged |= origin == Origin::Staged;
    Ok(generation)
}

/// Whose failure `error` is, if that takes no search. Else note where to look.
#[cold]
#[inline(never)]
fn suspect<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    step: &Step,
    page: &Block,
    error: &Error,
) -> ViewError<D::Error> {
    if !view.edited() {
        return blame(view, true, *error);
    }
    // Both ends of the interval, and the first two keys of the block. A plan
    // can have moved the separators on both sides, so that the ends lead to
    // other blocks. A wrong key costs reads only: the committed tree has to
    // fail by itself.
    let stride = if step.level > 0 { 16 } else { K::STRIDE };
    let keys = [
        step.low,
        step.high.map_or(u64::MAX, |h| h.saturating_sub(1)),
        u64_at(page, 64).unwrap_or(0),
        u64_at(page, 64 + stride).unwrap_or(0),
    ];
    view.doubt(Doubt {
        error: *error,
        magic: K::MAGIC,
        root: root.of(),
        keys,
        staged: step.staged,
    });
    ViewError::Structure(*error)
}

/// Say whose failure the last failed check of a walk in `view` was, once the walk is over.
/// Uses `page`. The result takes the place of the walk's error: that error, or a failed
/// read, which decides nothing.
#[cold]
#[inline(never)]
pub(crate) fn settle<D: ReadBlocks>(
    view: &mut View<'_, D>,
    page: &mut Block,
) -> ViewError<D::Error> {
    let Some(doubt) = view.take_doubt() else {
        return ViewError::Stopped;
    };
    settle_doubt(view, &doubt, page)
}

/// The same for a doubt that the caller has taken out of its view.
#[cold]
#[inline(never)]
pub(crate) fn settle_doubt<D: ReadBlocks>(
    view: &mut View<'_, D>,
    doubt: &Doubt,
    page: &mut Block,
) -> ViewError<D::Error> {
    // Each of the two walks stands here alone.
    let before = committed_root(view, doubt.magic, &doubt.root, doubt.staged, page);
    let committed = match before {
        Ok(Before::At(address, level)) => fails_there(view, doubt, (address, level), page),
        Ok(before) => Ok(matches!(before, Before::Same)),
        Err(unread) => Err(unread),
    };
    match committed {
        Ok(committed) => blame(view, committed, doubt.error),
        Err(unread) => unread,
    }
}

/// Whether a walk from the committed root to one of the doubtful keys fails.
#[inline(never)]
fn fails_there<D: ReadBlocks>(
    view: &mut View<'_, D>,
    doubt: &Doubt,
    root: (u64, u8),
    page: &mut Block,
) -> Result<bool, ViewError<D::Error>> {
    let failed = view.quietly(false, |view| match doubt.magic {
        Magic::Orphan => again::<Orphans, D>(view, doubt, root, page),
        Magic::Directory => again::<Directory, D>(view, doubt, root, page),
        Magic::Extent => again::<Extents, D>(view, doubt, root, page),
        _ => again::<Inodes, D>(view, doubt, root, page),
    });
    match failed {
        Err(ViewError::Structure(_)) => Ok(true),
        walked => walked.map(|()| false),
    }
}

fn again<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    doubt: &Doubt,
    (address, level): (u64, u8),
    page: &mut Block,
) -> Result<(), ViewError<D::Error>> {
    let root = Root::<K>::new(address, level, doubt.root.owner);
    for key in doubt.keys {
        find(view, &root, key, page)?;
    }
    Ok(())
}

/// End a walk that began here: settle what it has left, else hand its result on.
#[inline(always)]
pub(crate) fn settled<T, E: From<ViewError<D::Error>>, D: ReadBlocks>(
    view: &mut View<'_, D>,
    page: &mut Block,
    result: Result<T, E>,
) -> Result<T, E> {
    if view.has_doubt() {
        return Err(settle(view, page).into());
    }
    result
}

/// The error, which stops the group if it is `committed`.
fn blame<D: ReadBlocks>(view: &View<'_, D>, committed: bool, error: Error) -> ViewError<D::Error> {
    let origin = if committed {
        Origin::Home
    } else {
        Origin::Staged
    };
    view.reject(origin, error)
}

/// Whether a failed check in the tree of `root` is damage of the committed
/// state. `staged` says that the plan has staged a block that took part.
/// `again` looks at the same place in the committed tree. It returns whether
/// the failure is there too, and any failed check of its own counts as one.
///
/// Costs nothing without a plan, and at most a few lookups with one. Uses
/// `page`. A read error is returned and decides nothing.
#[cold]
#[inline(never)]
fn source<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    staged: bool,
    page: &mut Block,
    again: impl FnOnce(&mut View<'_, D>, &Root<K>, &mut Block) -> Result<bool, ViewError<D::Error>>,
) -> Result<bool, ViewError<D::Error>> {
    if !view.edited() {
        return Ok(true);
    }
    let (address, level) = match committed_root(view, K::MAGIC, &root.of(), staged, page)? {
        Before::Same => return Ok(true),
        Before::Absent => return Ok(false),
        Before::At(address, level) => (address, level),
    };
    let root = Root::new(address, level, root.owner);
    match view.quietly(false, |v| again(v, &root, page)) {
        Err(ViewError::Structure(_)) => Ok(true),
        found => found,
    }
}

/// What the committed state has in the place of a tree.
enum Before {
    /// The very block that has failed, or damage on the way to the root.
    Same,
    /// No tree.
    Absent,
    /// A root that a walk can start from.
    At(u64, u8),
}

/// The first half of [`source`].
#[inline(never)]
fn committed_root<D: ReadBlocks>(
    view: &mut View<'_, D>,
    magic: Magic,
    root: &Root<()>,
    staged: bool,
    page: &mut Block,
) -> Result<Before, ViewError<D::Error>> {
    let mut base = Some((root.address, root.level));
    if root.moved || view.names_root(root.owner) {
        // The plan has staged a block that names roots. Did this one change?
        // It has if the running operation has moved it.
        let old = match view.quietly(false, |v| named(v, magic, root.owner, page)) {
            Err(ViewError::Structure(_)) => return Ok(Before::Same),
            old => old?,
        };
        let same = match view.quietly(true, |v| named(v, magic, root.owner, page)) {
            Err(ViewError::Structure(_)) => false,
            new => new? == old && !root.moved,
        };
        if !same {
            base = old;
        }
        if same && !staged {
            return Ok(Before::Same);
        }
    } else if !staged {
        return Ok(Before::Same);
    }
    Ok(base.map_or(Before::Absent, |(address, level)| {
        Before::At(address, level)
    }))
}

/// The root of `owner`'s tree of this type, as the view names it.
#[inline(never)]
fn named<D: ReadBlocks>(
    view: &mut View<'_, D>,
    magic: Magic,
    owner: Owner,
    page: &mut Block,
) -> Result<Option<(u64, u8)>, ViewError<D::Error>> {
    let Owner::Inode { number, generation } = owner else {
        return anchored(view, magic, page);
    };
    let found = find_inode(view, number, page)?;
    let context = view.context();
    Ok(found.and_then(|(leaf, i)| {
        with_record(page, &leaf, i, context, |r| {
            let tree = r.generation == generation && r.data_format == fork::TREE;
            tree.then(|| {
                let root = fork_root::<Extents>(r);
                (root.address, root.level)
            })
        })?
    }))
}

/// The same for a tree that the anchor names.
#[inline(never)]
fn anchored<D: ReadBlocks>(
    view: &mut View<'_, D>,
    magic: Magic,
    page: &mut Block,
) -> Result<Option<(u64, u8)>, ViewError<D::Error>> {
    let anchor = view.anchor(page)?;
    Ok(match magic {
        Magic::Orphan => orphan_root(&anchor).map(|r| (r.address, r.level)),
        _ => Some((anchor.inode_root, anchor.inode_root_level)),
    })
}

/// Walk to the inode `number`. Gives its leaf, now in `page`, and its place there.
pub(crate) fn find_inode<D: ReadBlocks>(
    view: &mut View<'_, D>,
    number: u64,
    page: &mut Block,
) -> Result<Option<(Envelope, usize)>, ViewError<D::Error>> {
    let root = inode_tree(view, page)?;
    find(view, &root, number, page)
}

/// Walk to the item with `key`. Gives its leaf, now in `page`, and its place there. The
/// caller settles.
pub(crate) fn find<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    key: u64,
    page: &mut Block,
) -> Result<Option<(Envelope, usize)>, ViewError<D::Error>> {
    exact(view, root, key, page, |_, _, _| ())
}

/// The root of the inode tree. The anchor itself is gone before the walk begins.
#[inline(never)]
fn inode_tree<D: ReadBlocks>(
    view: &mut View<'_, D>,
    page: &mut Block,
) -> Result<Root<Inodes>, ViewError<D::Error>> {
    view.anchor(page).map(|a| inode_root(&a))
}

/// Look at record `index` of a checked inode leaf. A record takes 256 bytes, so what a
/// caller needs of it comes back and the record does not stay on the stack.
#[inline(never)]
pub(crate) fn with_record<T>(
    page: &Block,
    leaf: &Envelope,
    index: usize,
    context: &Context,
    f: impl FnOnce(&InodeRecord) -> T,
) -> Option<T> {
    Inodes::item(page, leaf, index, context).as_ref().map(f)
}

/// Whether the committed state, too, names `block` where the claim was found.
/// A claimed block is not staged, so the committed tree has it with the same
/// first key, if at all. An extent can have been split, joined or moved between
/// the inode and a tree, so the committed one that covers its logical block
/// decides. If the plan has moved the extent, that is block `origin`.
pub(crate) fn names_committed<D: ReadBlocks>(
    view: &mut View<'_, D>,
    claim: &Evidence<'_>,
    block: u64,
    origin: Option<u64>,
    page: &mut Block,
) -> Result<bool, ViewError<D::Error>> {
    match claim {
        Evidence::Extent(claim) => {
            let here = claim.trail.key.saturating_add(block - claim.start);
            names_extent(view, &claim.trail, block, origin.unwrap_or(here), page)
        }
        Evidence::Block(claim) => match claim.envelope.magic {
            Magic::Orphan => names_block::<Orphans, D>(view, claim, page),
            Magic::Directory => names_block::<Directory, D>(view, claim, page),
            Magic::Extent => names_block::<Extents, D>(view, claim, page),
            _ => names_block::<Inodes, D>(view, claim, page),
        },
    }
}

/// Whether the committed mappings of the trail's owner have `block` at
/// `logical`. A failed check on the way counts as damage there.
#[inline(never)]
fn names_extent<D: ReadBlocks>(
    view: &mut View<'_, D>,
    trail: &Trail,
    block: u64,
    logical: u64,
    page: &mut Block,
) -> Result<bool, ViewError<D::Error>> {
    let named = trail.moved || view.names_root(trail.owner);
    if !view.edited() || !(named || trail.staged) {
        return Ok(true);
    }
    let inside = |i: Item| (i.physical..i.physical + u64::from(i.blocks)).contains(&block);
    match item_there(view, trail, named, logical, page) {
        Err(ViewError::Structure(_)) => Ok(true),
        found => Ok(found?.is_some_and(inside)),
    }
}

/// The last committed item of the trail's owner that starts at `logical` or
/// before. `named` says that the plan can have changed where its tree starts.
fn item_there<D: ReadBlocks>(
    view: &mut View<'_, D>,
    trail: &Trail,
    named: bool,
    logical: u64,
    page: &mut Block,
) -> Result<Option<Item>, ViewError<D::Error>> {
    view.quietly(false, |view| {
        if named {
            committed_item(view, trail.owner, logical, page)
        } else {
            item_before(view, &trail.root::<Extents>(), logical, page)
        }
    })
}

/// How many blocks from the start of the claim on one item of the committed
/// state calls unwritten, allocated by the same transaction. That state maps
/// the first one at `origin`, if the plan has moved it. A claim from a place
/// that the plan has not changed is the committed item itself and costs nothing.
/// A failed check is damage of the committed state.
pub(crate) fn unwritten_before<D: ReadBlocks>(
    view: &mut View<'_, D>,
    claim: &ExtentClaim,
    origin: Option<u64>,
    page: &mut Block,
) -> Result<u32, ViewError<D::Error>> {
    let trail = &claim.trail;
    let named = trail.moved || view.names_root(trail.owner);
    if claim.stamp.plan.is_none() || !(named || trail.staged) {
        return Ok(claim.blocks);
    }
    let logical = origin.unwrap_or(trail.key);
    let Some(item) = item_there(view, trail, named, logical, page)? else {
        return Ok(0);
    };
    let sound = item.state == State::Unwritten
        && item.allocation_generation == claim.allocation_generation
        && logical < item.end()
        && item.physical + (logical - item.logical) == claim.start;
    let left = item.end().saturating_sub(logical);
    Ok(if sound {
        left.min(claim.blocks.into()) as u32
    } else {
        0
    })
}

/// The last item that starts at `logical` or before, wherever the inode `owner`
/// keeps its mappings.
fn committed_item<D: ReadBlocks>(
    view: &mut View<'_, D>,
    owner: Owner,
    logical: u64,
    page: &mut Block,
) -> Result<Option<Item>, ViewError<D::Error>> {
    let Owner::Inode { number, generation } = owner else {
        return Ok(None);
    };
    let Some((leaf, i)) = find_inode(view, number, page)? else {
        return Ok(None);
    };
    let (context, horizon) = (view.context(), view.horizon());
    let there = with_record(page, &leaf, i, context, |record| {
        if record.generation != generation {
            return Ok(None);
        }
        last_before(record, logical, horizon, context)
    });
    match there.unwrap_or(Ok(None)).map_err(ViewError::Structure)? {
        Some(There::Tree(root)) => item_before(view, &root, logical, page),
        Some(There::Item(item)) => Ok(Some(item)),
        None => Ok(None),
    }
}

/// The last item of a file that starts at some block or before.
pub(crate) enum There {
    /// Its tree has the answer.
    Tree(Root<Extents>),
    Item(Item),
}

/// The answer of the record itself. A failed check of an item is an error.
pub(crate) fn last_before(
    record: &InodeRecord,
    logical: u64,
    horizon: u64,
    context: &Context,
) -> Result<Option<There>, Error> {
    match extent_root(record) {
        Ok(FileMap::Tree(root)) => Ok(Some(There::Tree(root))),
        Ok(FileMap::Inline) => {
            let items = inline_of(record, horizon, context)?;
            let all = (0..items.len()).filter_map(|i| items.item(i, context));
            let mut all = all.map(|i| *i.item());
            Ok(all.rfind(|i| i.logical <= logical).map(There::Item))
        }
        _ => Ok(None),
    }
}

/// The items in a record that came out of a checked leaf.
pub(crate) fn inline_of<'r>(
    record: &'r InodeRecord,
    generation: u64,
    context: &Context,
) -> Result<InlineItems<'r>, Error> {
    InlineItems::parse(
        &record.fork,
        record.data_bytes.into(),
        0,
        generation,
        context,
    )
}

/// The last item that starts at `logical` or before. The caller settles.
pub(crate) fn item_before<D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<Extents>,
    logical: u64,
    page: &mut Block,
) -> Result<Option<Item>, ViewError<D::Error>> {
    let Some((envelope, index)) = floor(view, root, logical, page)? else {
        return Ok(None);
    };
    let item = Extents::item(page, &envelope, index, view.context());
    Ok(item.map(|i| *i.item()))
}

fn names_block<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    claim: &BlockClaim,
    page: &mut Block,
) -> Result<bool, ViewError<D::Error>> {
    let root = claim.trail.root::<K>();
    // A claimed block that the plan has staged can start with another key in
    // the committed tree. Its committed version tells.
    let edited = claim.envelope.generation > claim.stamp.base.newest();
    source(view, &root, claim.trail.staged, page, |view, root, page| {
        let mut key = claim.trail.key;
        if edited {
            view.fetch(claim.address(), page)?;
            key = u64_at(page, ENVELOPE).unwrap_or(0);
        }
        let mut found = false;
        exact(view, root, key, page, |step, _, _| {
            found |= step.address == claim.address();
        })?;
        Ok(found)
    })
}

/// One checked block of a path, and where the path leaves it. Its page has the rest, and
/// the root the owner.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Stop {
    pub(crate) address: u64,
    generation: u64,
    /// The first key that does not belong into this block, `None` at the right edge.
    pub(crate) high: Option<u64>,
    count: u16,
    index: u16,
    pub(crate) level: u8,
    staged: bool,
    /// The key lies below every separator of this node, so that the path
    /// follows its first child without covering the key.
    pub(crate) below: bool,
    /// The leaf has the key at [`Self::index`].
    pub(crate) exact: bool,
}

impl Stop {
    fn new(step: &Step, envelope: &Envelope) -> Self {
        Self {
            address: step.address,
            generation: envelope.generation,
            high: step.high,
            count: envelope.count,
            index: 0,
            level: step.level,
            staged: step.staged,
            below: false,
            exact: false,
        }
    }
    pub(crate) fn count(&self) -> usize {
        self.count.into()
    }
    /// The child taken or, in a leaf, the first key that is not below the
    /// wanted one.
    pub(crate) fn index(&self) -> usize {
        self.index.into()
    }
    /// Whether the plan has staged this block or one above it.
    pub(crate) const fn is_staged(&self) -> bool {
        self.staged
    }
    /// Nothing in the tree lies right of this block.
    pub(crate) const fn at_right_edge(&self) -> bool {
        self.high.is_none()
    }
    /// The wanted key lies after every item of the tree.
    pub(crate) const fn is_end(&self) -> bool {
        self.at_right_edge() && !self.exact && self.index == self.count
    }
    /// The checked envelope of the block, which is part of the tree of `root`.
    pub(crate) fn envelope<K: Tree>(&self, root: &Root<K>, context: &Context) -> Envelope {
        envelope_of(root, context.volume_id, context.group.id(), self.level, &{
            Mark {
                address: self.address,
                generation: self.generation,
                key: 0,
                count: self.count,
                staged: self.staged,
            }
        })
    }
    /// Ownership evidence for this block, whose checked bytes are `page`.
    pub(crate) fn claim<K: Tree>(
        &self,
        root: &Root<K>,
        page: &Block,
        stamp: ViewStamp,
    ) -> BlockClaim {
        let mark = Mark {
            address: self.address,
            generation: self.generation,
            key: first_key::<K>(page, self.level, self.count, 0),
            count: self.count,
            staged: self.staged,
        };
        claim_of(root, stamp, self.level, &mark)
    }
    /// The child at `index`, for the checked bytes `page` of this node.
    fn child(&self, page: &Block, index: usize) -> Step {
        let step = Step {
            address: self.address,
            level: self.level,
            low: 0,
            high: self.high,
            position: Position::NonRoot,
            staged: self.staged,
        };
        step.child(page, self.count(), index)
    }
}

/// What a [`BlockClaim`] has that does not follow from the lookup and the level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mark {
    address: u64,
    generation: u64,
    key: u64,
    count: u16,
    staged: bool,
}

/// The first key of a checked block with `count` keys. Only a root leaf can have none.
fn first_key<K: Tree>(page: &Block, level: u8, count: u16, low: u64) -> u64 {
    let stride = if level > 0 { NODE_STRIDE } else { K::STRIDE };
    if count > 0 {
        key_at(page, stride, 0)
    } else {
        low
    }
}

/// What the checks have found in the envelope of this block.
fn envelope_of<K: Tree>(
    root: &Root<K>,
    volume_id: [u8; 16],
    group: u32,
    level: u8,
    mark: &Mark,
) -> Envelope {
    let (owner, owner_generation) = match root.owner {
        Owner::Inode { number, generation } => (number, generation),
        _ => (0, 0),
    };
    Envelope {
        magic: K::MAGIC,
        address: mark.address,
        volume_id,
        group,
        level,
        count: mark.count,
        owner,
        generation: mark.generation,
        owner_generation,
    }
}

fn claim_of<K: Tree>(root: &Root<K>, stamp: ViewStamp, level: u8, mark: &Mark) -> BlockClaim {
    let (volume_id, group) = stamp.base.place();
    BlockClaim {
        stamp,
        trail: Trail {
            root: (root.address, root.level),
            moved: root.moved,
            owner: root.owner,
            key: mark.key,
            staged: mark.staged,
        },
        envelope: envelope_of(root, volume_id, group, level, mark),
    }
}

/// The blocks that a lookup has visited, root first: 32 bytes for each, and the claims on
/// demand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Visited {
    marks: [Mark; MAX_HEIGHT],
    depth: usize,
}

impl Visited {
    const NONE: Self = Self {
        marks: [Mark {
            address: 0,
            generation: 0,
            key: 0,
            count: 0,
            staged: false,
        }; MAX_HEIGHT],
        depth: 0,
    };

    /// The checked block in `page` comes next.
    fn add<K: Tree>(&mut self, step: &Step, envelope: &Envelope, page: &Block) {
        if let Some(mark) = self.marks.get_mut(self.depth) {
            *mark = Mark {
                address: envelope.address,
                generation: envelope.generation,
                key: first_key::<K>(page, step.level, envelope.count, step.low),
                count: envelope.count,
                staged: step.staged,
            };
            self.depth += 1;
        }
    }

    fn claims<K: Tree>(
        &self,
        root: Root<K>,
        stamp: ViewStamp,
    ) -> impl Iterator<Item = BlockClaim> + use<'_, K> {
        let marks = self.marks.iter().take(self.depth);
        let levels = (0..=root.level).rev();
        marks
            .zip(levels)
            .map(move |(mark, level)| claim_of(&root, stamp, level, mark))
    }
}

/// The checked blocks from the root to a leaf, root first. The level of the
/// root bounds the length. It lies in the memory of the caller, beside the pages that it
/// describes, and is empty unless the last walk into them has come to a leaf.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Path {
    stops: Stops,
    depth: usize,
}

/// Room for what is known of the blocks on one path, and for what a [`Cursor`] on it keeps
/// besides.
#[derive(Debug, Clone, Copy)]
pub struct Stops {
    list: [Option<Stop>; MAX_HEIGHT],
    /// The previous item's key and end, across leaves, and whether the plan
    /// has staged a block of the path to it.
    covered: Option<(u64, u64, bool)>,
    trouble: Trouble,
}

impl Stops {
    const EMPTY: Self = Self {
        list: [None; MAX_HEIGHT],
        covered: None,
        trouble: Trouble::None,
    };

    /// Forget the walk from before.
    const fn clear(&mut self) {
        self.list = [None; MAX_HEIGHT];
        self.covered = None;
        self.trouble = Trouble::None;
    }
}

impl Path {
    pub(crate) const EMPTY: Self = Self {
        stops: Stops::EMPTY,
        depth: 0,
    };
    pub(crate) const fn depth(&self) -> usize {
        self.depth
    }
    pub(crate) fn stop(&self, at: usize) -> Option<&Stop> {
        self.stops.list[..self.depth].get(at)?.as_ref()
    }
    pub(crate) fn stops(&self) -> impl DoubleEndedIterator<Item = &Stop> {
        self.stops.list[..self.depth].iter().flatten()
    }
    pub(crate) fn leaf(&self) -> Option<&Stop> {
        self.stop(self.depth.checked_sub(1)?)
    }
    /// Whoever uses the pages for something else says so. No stop of an earlier walk is
    /// there any more.
    pub(crate) const fn clear(&mut self) {
        self.depth = 0;
    }
    /// The same, with the room for a cursor over those pages.
    pub(crate) const fn reuse(&mut self) -> &mut Stops {
        self.clear();
        &mut self.stops
    }
}

/// Walk to the leaf where `key` is or belongs, and keep every block of the
/// path in `pages` and what is known about it in `path`, which stays empty after a failure.
/// Unlike [`lookup`] it goes on where no separator covers the key. The caller settles.
#[inline(never)]
pub(crate) fn descend<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    key: u64,
    pages: &mut [Block; MAX_HEIGHT],
    path: &mut Path,
) -> Result<(), ViewError<D::Error>> {
    path.clear();
    let mut depth = 0;
    let mut step = Step::root(root);
    for (page, stop) in pages.iter_mut().zip(&mut path.stops.list) {
        let envelope = load::<K, D>(view, root, &mut step, page)?;
        let count = usize::from(envelope.count);
        let steps = &mut view.counts.steps;
        let new = stop.insert(Stop::new(&step, &envelope));
        depth += 1;
        if step.level == 0 {
            let i = rank(page, K::STRIDE, count, key, false, steps);
            new.index = i as u16;
            new.exact = i < count && key_at(page, K::STRIDE, i) == key;
            break;
        }
        let i = rank(page, NODE_STRIDE, count, key, true, steps);
        new.below = i == 0;
        let index = i.saturating_sub(1);
        new.index = index as u16;
        step = step.child(page, count, index);
    }
    path.depth = depth;
    Ok(())
}

/// Read and check child `index` of the node `parent`, whose bytes are `node`. The caller
/// settles.
pub(crate) fn child<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    parent: &Stop,
    node: &Block,
    index: usize,
    page: &mut Block,
) -> Result<Stop, ViewError<D::Error>> {
    arrive(view, root, parent.child(node, index), page)
}

/// Check the only child that the root `parent` keeps, before it takes the
/// root's place. `node` holds the root as the walk found it, with both of its
/// children. A child that has just taken in the other one covers the interval
/// of both.
pub(crate) fn heir<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    parent: &Stop,
    node: &Block,
    index: usize,
    joined: bool,
    page: &mut Block,
) -> Result<Stop, ViewError<D::Error>> {
    let mut step = parent.child(node, index);
    if joined {
        step.high = parent.high;
    }
    arrive(view, root, step, page)
}

/// Check the only child of the node `parent`, whose bytes `page` holds before.
pub(crate) fn only_child<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    parent: &Stop,
    page: &mut Block,
) -> Result<Stop, ViewError<D::Error>> {
    arrive(view, root, parent.child(page, 0), page)
}

fn arrive<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    mut step: Step,
    page: &mut Block,
) -> Result<Stop, ViewError<D::Error>> {
    let envelope = load::<K, D>(view, root, &mut step, page)?;
    Ok(Stop::new(&step, &envelope))
}

/// What a release relies on.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Evidence<'a> {
    Block(&'a BlockClaim),
    Extent(&'a ExtentClaim),
}

impl Evidence<'_> {
    pub(crate) const fn stamp(&self) -> &ViewStamp {
        match self {
            Self::Block(claim) => &claim.stamp,
            Self::Extent(claim) => &claim.stamp,
        }
    }
    /// The transaction that allocated the extent, or wrote the block last.
    pub(crate) const fn generation(&self) -> u64 {
        match self {
            Self::Block(claim) => claim.envelope.generation,
            Self::Extent(claim) => claim.allocation_generation,
        }
    }
    /// First block and length.
    pub(crate) const fn range(&self) -> (u64, u32) {
        match self {
            Self::Block(claim) => (claim.address(), 1),
            Self::Extent(claim) => (claim.start, claim.blocks),
        }
    }
}

impl Trail {
    const fn root<K>(&self) -> Root<K> {
        Root {
            moved: self.moved,
            ..Root::new(self.root.0, self.root.1, self.owner)
        }
    }
}

/// Every key of the leaf lies in the inherited interval, wanted or not.
fn leaf_range<K: Tree>(page: &Block, envelope: &Envelope, step: &Step) -> Result<(), Error> {
    for i in 0..usize::from(envelope.count) {
        let key = key_at(page, K::STRIDE, i);
        if key < step.low || step.high.is_some_and(|high| key >= high) {
            let problem = Problem::Range {
                min: step.low,
                max: step.high.map_or(u64::MAX, |high| high.saturating_sub(1)),
                actual: key,
            };
            return Err(Error::new(K::LEAF, Field::Key, problem)
                .item(i)
                .at(envelope.address));
        }
    }
    Ok(())
}

/// The answer to an exact lookup, with the path that gave it.
pub struct Lookup<'p, K: Tree> {
    pub item: Option<K::Item<'p>>,
    root: Root<K>,
    stamp: ViewStamp,
    visited: Visited,
}

impl<K: Tree> Lookup<'_, K> {
    /// The visited blocks, root first. A key below every separator of a node
    /// is absent without a visit to a leaf.
    ///
    /// The lookup keeps 32 bytes for each block. A claim is made when it is asked for.
    pub fn path(&self) -> impl Iterator<Item = BlockClaim> + '_ {
        self.visited.claims(self.root.of::<K>(), self.stamp)
    }
}

/// Find the item with exactly `key`. One working page, at most eight blocks.
#[inline(never)]
pub fn lookup<'p, K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    key: u64,
    page: &'p mut Block,
) -> Result<Lookup<'p, K>, TreeError<D::Error>> {
    let mut visited = Visited::NONE;
    let found = exact(view, root, key, page, |step, envelope, page| {
        visited.add::<K>(step, envelope, page);
    });
    if view.has_doubt() {
        return Err(settle(view, page).into());
    }
    match found {
        Ok(ref found) => Ok(answer(view, root, page, found, &visited)),
        Err(error) => Err(error.into()),
    }
}

/// The second half of [`lookup`], when the walk is over.
#[inline(never)]
fn answer<'p, K: Tree, D: ReadBlocks>(
    view: &View<'_, D>,
    root: &Root<K>,
    page: &'p Block,
    found: &Option<(Envelope, usize)>,
    visited: &Visited,
) -> Lookup<'p, K> {
    Lookup {
        item: found
            .as_ref()
            .and_then(|(envelope, i)| K::item(page, envelope, *i, view.context())),
        root: root.of(),
        stamp: view.stamp(),
        visited: *visited,
    }
}

/// The walk of [`lookup`]: the leaf, now in `page`, and the index of its item with `key`.
/// `visit` sees each checked block. The caller settles.
#[inline(never)]
fn exact<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    key: u64,
    page: &mut Block,
    mut visit: impl FnMut(&Step, &Envelope, &Block),
) -> Result<Option<(Envelope, usize)>, ViewError<D::Error>> {
    let mut step = Step::root(root);
    // The level bounds the loop: it drops by one each time.
    for _ in 0..MAX_HEIGHT {
        let envelope = load::<K, D>(view, root, &mut step, page)?;
        visit(&step, &envelope, page);
        let count = usize::from(envelope.count);
        match step.turn::<K>(key, page, count, &mut view.counts.steps) {
            Turn::Down(next) => step = next,
            Turn::End(index) => return Ok(index.map(|i| (envelope, i))),
        }
    }
    Ok(None)
}

/// The item with `key` alone, for a caller that needs no path. The caller settles.
#[inline(never)]
pub(crate) fn find_item<'p, K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    key: u64,
    page: &'p mut Block,
) -> Result<Option<K::Item<'p>>, ViewError<D::Error>> {
    let found = find(view, root, key, page)?;
    let page: &'p Block = page;
    Ok(found.and_then(|(envelope, i)| K::item(page, &envelope, i, view.context())))
}

/// Find the last item whose key is at most `key`. One working page, at most 15
/// blocks, and no more than [`lookup`] when the leaf for `key` has one.
pub fn lookup_floor<'p, K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    key: u64,
    page: &'p mut Block,
) -> Result<Option<K::Item<'p>>, TreeError<D::Error>> {
    let found = floor(view, root, key, page);
    let found = settled(view, page, found)?;
    let page: &'p Block = page;
    Ok(found.and_then(|(envelope, index)| K::item(page, &envelope, index, view.context())))
}

/// The leaf, now in `page`, and the index of the last item whose key is at
/// most `key`.
///
/// Every key of a subtree is at least its separator and below the next one.
/// So if the path to `key` ends without such an item, the item is the last one
/// of the subtree left of the deepest turn that had one. The separators below
/// that turn say nothing: a parent can name a block by a lower key than the
/// block's own first one, at any number of levels in a row.
///
/// The second path starts below the first one's root and always ends at an
/// item, because `load` accepts no empty block below a root and no key outside
/// its interval. That gives at most 8 and 7 blocks. The caller settles.
fn floor<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    key: u64,
    page: &mut Block,
) -> Result<Option<(Envelope, usize)>, ViewError<D::Error>> {
    let mut step = Step::root(root);
    let mut left = None;
    loop {
        let envelope = load::<K, D>(view, root, &mut step, page)?;
        let count = usize::from(envelope.count);
        let leaf = step.level == 0;
        let stride = if leaf { K::STRIDE } else { NODE_STRIDE };
        let steps = &mut view.counts.steps;
        step = match rank(page, stride, count, key, true, steps).checked_sub(1) {
            Some(i) if leaf => return Ok(Some((envelope, i))),
            Some(i) => {
                if let Some(before) = i.checked_sub(1) {
                    left = Some(step.child(page, count, before));
                }
                step.child(page, count, i)
            }
            None => match left.take() {
                Some(left) => left,
                None => return Ok(None),
            },
        };
    }
}

/// The first key and the end of the last item that starts at `key` or before.
fn span<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    key: u64,
    page: &mut Block,
) -> Result<Option<(u64, u64)>, ViewError<D::Error>> {
    let found = floor(view, root, key, page)?;
    Ok(found.and_then(|(envelope, index)| {
        let end = K::item(page, &envelope, index, view.context())
            .as_ref()
            .and_then(K::end)?;
        Some((key_at(page, K::STRIDE, index), end))
    }))
}

#[derive(Debug, Clone, Copy)]
struct Overlap {
    error: Error,
    /// The keys of both items.
    keys: (u64, u64),
    staged: bool,
}

/// What keeps a cursor from going on.
#[derive(Debug, Clone, Copy)]
enum Trouble {
    None,
    /// An overlap whose source is not known yet, because a read failed.
    Overlap(Overlap),
    /// A failed check. The walk has ended for good.
    Failed(Error),
}

/// An ordered walk that stops and resumes. It keeps one checked page per
/// level, so each tree block is read once. The pages stay borrowed and no
/// other user can overwrite them. The position is tied to the view's
/// [`ViewStamp`]: after a commit, a new recovery or a change of the plan the
/// cursor refuses to continue.
pub struct Cursor<'b, K, F = Stops> {
    root: Root<K>,
    stamp: ViewStamp,
    pages: &'b mut [Block],
    /// The next item of a leaf, or the child being visited, is the index of its stop.
    frames: F,
    depth: usize,
    start: u64,
    /// The first key that is no longer wanted.
    end: Option<u64>,
    visits: u64,
    limit: u64,
    leaves: u64,
    leaf_limit: u64,
    done: bool,
}

impl<'b, K: Tree> Cursor<'b, K> {
    /// Stand before the first item whose key is at least `start`. Reads
    /// nothing yet. `pages` needs one page per level of the tree.
    pub fn seek<D: ReadBlocks>(
        view: &View<'_, D>,
        root: &Root<K>,
        start: u64,
        pages: &'b mut [Block],
    ) -> Result<Self, TreeError<D::Error>> {
        let needed = usize::from(root.level) + 1;
        if pages.len() < needed {
            return Err(TreeError::Pages {
                needed,
                available: pages.len(),
            });
        }
        Ok(Self::over(view, root, start, pages, Stops::EMPTY))
    }
}

impl<'b, K: Tree, F: BorrowMut<Stops>> Cursor<'b, K, F> {
    /// The same for `pages` that are known to be enough. `frames` keeps the position and
    /// what it had before does not count. Inlined, so that the caller has no second cursor.
    #[inline(always)]
    pub(crate) fn over<D: ReadBlocks>(
        view: &View<'_, D>,
        root: &Root<K>,
        start: u64,
        pages: &'b mut [Block],
        mut frames: F,
    ) -> Self {
        frames.borrow_mut().clear();
        debug_assert!(pages.len() > usize::from(root.level));
        let group = &view.context().group;
        Self {
            root: Root::new(root.address, root.level, root.owner),
            stamp: view.stamp(),
            pages,
            frames,
            depth: 0,
            start,
            end: None,
            visits: 0,
            limit: group.end() - group.data_start(),
            leaves: 0,
            leaf_limit: u64::MAX,
            done: false,
        }
    }

    /// Stop with [`TreeError::Limit`] before block `limit + 1`. A valid tree
    /// never needs more than the default, the group's dynamic blocks. May be
    /// raised to continue.
    pub fn limit_visits(&mut self, limit: u64) {
        self.limit = limit;
    }

    /// Stop in the same way before leaf `limit + 1`.
    pub(crate) fn limit_leaves(&mut self, limit: u64) {
        self.leaf_limit = limit;
    }

    /// Leaves visited so far.
    pub(crate) const fn leaves(&self) -> u64 {
        self.leaves
    }

    /// Move a new cursor back to the last item whose key is at most its start,
    /// if there is one. The item can lie in an earlier leaf than the one where
    /// the start belongs, behind separators that lie below the first keys of
    /// their blocks at any number of levels. Then the deepest turn that had an
    /// earlier child leads to it, as in [`lookup_floor`]. Returns the first key
    /// after the start in that case, which the next leaf holds.
    pub(crate) fn step_back<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
    ) -> Result<Option<u64>, TreeError<D::Error>> {
        let after = self.turn_back(view);
        if view.has_doubt() {
            return Err(self.explain(view).into());
        }
        after
    }

    fn turn_back<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
    ) -> Result<Option<u64>, TreeError<D::Error>> {
        self.fall(view)?;
        let Some(at) = self.depth.checked_sub(1) else {
            return Ok(None);
        };
        let Some(frame) = self.frames.borrow_mut().list[at].as_mut() else {
            return Ok(None);
        };
        let count = frame.count();
        let key = |i| key_at(&self.pages[at], K::STRIDE, i);
        if frame.index() < count && key(frame.index()) == self.start {
            return Ok(None);
        }
        if frame.index > 0 {
            frame.index -= 1;
            return Ok(None);
        }
        let turned = |f: &Option<Stop>| f.is_some_and(|f| f.index > 0);
        let Some(turn) = self.frames.borrow().list[..at].iter().rposition(turned) else {
            return Ok(None);
        };
        let after = (count > 0).then(|| key(0));
        self.frames.borrow_mut().list[turn + 1..=at].fill(None);
        self.depth = turn + 1;
        if let Some(frame) = self.frames.borrow_mut().list[turn].as_mut() {
            frame.index -= 1;
        }
        // To the last item of that subtree. No block below a root is empty.
        self.start = u64::MAX;
        self.fall(view)?;
        self.start = 0;
        if let Some(frame) = self.frames.borrow_mut().list[self.depth - 1].as_mut() {
            frame.index = frame.index.saturating_sub(1);
        }
        Ok(after)
    }

    /// Go down to a leaf by the start.
    fn fall<D: ReadBlocks>(&mut self, view: &mut View<'_, D>) -> Result<(), TreeError<D::Error>> {
        loop {
            let at = self.depth.checked_sub(1);
            let step = match at.and_then(|at| Some((at, self.frames.borrow().list[at].as_ref()?))) {
                None => Step::root(&self.root),
                Some((_, frame)) if frame.level == 0 => return Ok(()),
                Some((at, frame)) => frame.child(&self.pages[at], frame.index()),
            };
            self.push(view, step)?;
        }
    }

    /// End before the first key at or above `end`, without a visit to a block
    /// that has only such keys.
    pub fn end_before(&mut self, end: u64) {
        self.end = Some(end);
    }

    /// Tree blocks visited so far.
    pub const fn visits(&self) -> u64 {
        self.visits
    }

    /// The same path: each block, the child taken and the number of all. In the
    /// leaf the next item.
    pub(crate) fn places(&self) -> impl Iterator<Item = (u64, usize, usize)> + '_ {
        let frames = self.frames.borrow().list[..self.depth].iter().flatten();
        frames.map(|f| (f.address, f.index(), f.count()))
    }

    /// The path to the last item, root first.
    pub fn path(&self) -> impl Iterator<Item = BlockClaim> + '_ {
        self.frames.borrow().list[..self.depth]
            .iter()
            .flatten()
            .zip(self.pages.iter())
            .map(|(f, page)| f.claim(&self.root, page, self.stamp))
    }

    /// The next item in key order, or `None` at the end and from then on. A
    /// failed read leaves the position as it was. A failed check ends the
    /// walk for good.
    pub fn next<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
    ) -> Result<Option<K::Item<'_>>, TreeError<D::Error>> {
        let found = self.advance(view);
        if view.has_doubt() || matches!(self.frames.borrow().trouble, Trouble::Overlap(_)) {
            // A failed read or a stale cursor has nothing to do with an overlap from before.
            if let Err(TreeError::View(ViewError::Structure(_))) = found {
                return Err(self.explain(view).into());
            }
        }
        Ok(found?.and_then(|place| self.item(place, view.context())))
    }

    /// Like [`Self::next`], for a tree whose items cover no range, and for every quiet view.
    /// `visit` sees the item, which is not on the stack while the cursor moves on. Returns
    /// whether there was one. The caller settles.
    pub(crate) fn visit_item<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
        mut visit: impl FnMut(&K::Item<'_>),
    ) -> Result<bool, TreeError<D::Error>> {
        let Some(place) = self.advance(view)? else {
            return Ok(false);
        };
        self.show(place, view.context(), &mut visit);
        Ok(true)
    }

    #[inline(never)]
    fn show(&self, place: (usize, usize), context: &Context, visit: &mut impl FnMut(&K::Item<'_>)) {
        if let Some(item) = &self.item(place, context) {
            visit(item);
        }
    }

    /// The item at a level and an index of its leaf.
    fn item(&self, (at, index): (usize, usize), context: &Context) -> Option<K::Item<'_>> {
        let leaf = self.frames.borrow().list[at]?.envelope(&self.root, context);
        K::item(&self.pages[at], &leaf, index, context)
    }

    /// Step over the next item. Returns where it is.
    #[inline(never)]
    fn advance<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
    ) -> Result<Option<(usize, usize)>, TreeError<D::Error>> {
        view.admit()?;
        if view.stamp() != self.stamp {
            return Err(TreeError::Stale);
        }
        if let Trouble::Failed(error) | Trouble::Overlap(Overlap { error, .. }) =
            self.frames.borrow().trouble
        {
            return Err(ViewError::Structure(error).into());
        }
        let place = loop {
            if self.done {
                return Ok(None);
            }
            let Some(at) = self.depth.checked_sub(1) else {
                self.push(view, Step::root(&self.root))?;
                continue;
            };
            let Some(frame) = self.frames.borrow_mut().list[at].as_mut() else {
                self.done = true;
                continue;
            };
            if frame.index >= frame.count {
                self.frames.borrow_mut().list[at] = None;
                self.depth = at;
                match at
                    .checked_sub(1)
                    .and_then(|up| self.frames.borrow_mut().list[up].as_mut())
                {
                    Some(parent) => parent.index += 1,
                    None => self.done = true,
                }
            } else if frame.level == 0 {
                let key = key_at(&self.pages[at], K::STRIDE, frame.index());
                if self.end.is_some_and(|end| key >= end) {
                    self.done = true;
                    continue;
                }
                frame.index += 1;
                break (at, frame.index() - 1);
            } else {
                let step = frame.child(&self.pages[at], frame.index());
                if self.end.is_some_and(|end| step.low >= end) {
                    self.done = true;
                    continue;
                }
                self.push(view, step)?;
            }
        };
        self.cover(place, view.context())
            .map_err(ViewError::Structure)?;
        Ok(Some(place))
    }

    /// An item that covers a range starts behind the one before.
    #[inline(never)]
    fn cover(&mut self, (at, index): (usize, usize), context: &Context) -> Result<(), Error> {
        let end = self.item((at, index), context).as_ref().and_then(K::end);
        let (Some(end), Some(leaf)) = (end, &self.frames.borrow().list[at]) else {
            return Ok(());
        };
        let start = key_at(&self.pages[at], K::STRIDE, index);
        let staged = leaf.staged;
        let before = self.frames.borrow().covered.filter(|c| start < c.1);
        let Some((previous, previous_end, before)) = before else {
            self.frames.borrow_mut().covered = Some((start, end, staged));
            return Ok(());
        };
        let problem = Problem::Overlap {
            previous_end,
            start,
        };
        let error = Error::new(Structure::MappingItem, Field::Key, problem)
            .item(index)
            .at(leaf.address);
        self.frames.borrow_mut().trouble = Trouble::Overlap(Overlap {
            error,
            keys: (previous, start),
            staged: before || staged,
        });
        Err(error)
    }

    /// Say whose failure ends the walk. A failed read decides nothing, and the walk can go
    /// on when it is gone.
    #[cold]
    #[inline(never)]
    fn explain<D: ReadBlocks>(&mut self, view: &mut View<'_, D>) -> ViewError<D::Error> {
        if view.has_doubt() {
            let error = settle(view, &mut self.pages[self.depth]);
            if !matches!(error, ViewError::Structure(_)) {
                self.frames.borrow_mut().trouble = Trouble::None;
            }
            return error;
        }
        // The committed tree has the overlap too if two of its items hold the first shared
        // key.
        let Trouble::Overlap(Overlap {
            error,
            keys: (first, second),
            staged,
        }) = self.frames.borrow().trouble
        else {
            return ViewError::Stopped;
        };
        // The pages are free now.
        self.depth = 0;
        let page = &mut self.pages[0];
        let committed = source::<K, D>(view, &self.root, staged, page, |view, root, page| {
            // The plan can have split, joined or moved either item, so the
            // committed ones around their keys count.
            let Some(b) = span(view, root, second, page)?.filter(|b| b.1 > second) else {
                return Ok(false);
            };
            for key in [Some(first), b.0.checked_sub(1)].into_iter().flatten() {
                let a = span(view, root, key, page)?;
                if a.is_some_and(|a| a.0 != b.0 && a.1 > second) {
                    return Ok(true);
                }
            }
            Ok(false)
        });
        match committed {
            Ok(committed) => {
                self.frames.borrow_mut().trouble = Trouble::Failed(error);
                blame(view, committed, error)
            }
            Err(unread) => unread,
        }
    }

    fn push<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
        mut step: Step,
    ) -> Result<(), TreeError<D::Error>> {
        let leaf = step.level == 0;
        if self.visits >= self.limit || (leaf && self.leaves >= self.leaf_limit) {
            return Err(TreeError::Limit {
                visits: self.visits,
            });
        }
        let page = &mut self.pages[self.depth];
        let envelope = match load::<K, D>(view, &self.root, &mut step, page) {
            Ok(envelope) => envelope,
            Err(error) => {
                if let ViewError::Structure(e) = error {
                    self.frames.borrow_mut().trouble = Trouble::Failed(e);
                }
                return Err(error.into());
            }
        };
        self.visits += 1;
        self.leaves += u64::from(leaf);
        let count = usize::from(envelope.count);
        let steps = &mut view.counts.steps;
        // Past the first path every key is above `start`, so this gives 0.
        let index = if step.level == 0 {
            rank(page, K::STRIDE, count, self.start, false, steps)
        } else {
            rank(page, NODE_STRIDE, count, self.start, true, steps).saturating_sub(1)
        };
        self.frames.borrow_mut().list[self.depth] = Some(Stop {
            index: index as u16,
            ..Stop::new(&step, &envelope)
        });
        self.depth += 1;
        Ok(())
    }

    /// Hand up to `most` further items to `visit`. Returns how many. Fewer
    /// than `most` means the end.
    pub fn take<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
        most: usize,
        mut visit: impl FnMut(K::Item<'_>),
    ) -> Result<usize, TreeError<D::Error>> {
        for taken in 0..most {
            match self.next(view)? {
                Some(item) => visit(item),
                None => return Ok(taken),
            }
        }
        Ok(most)
    }
}

/// Ownership evidence for item `index` in the data fork of `record`, which the
/// caller has just read through `view`. A mapping in a tree has none here:
/// [`Cursor::extent`] gives that.
pub fn inline_extent<D: ReadBlocks>(
    view: &View<'_, D>,
    record: &InodeRecord,
    index: usize,
) -> Option<ExtentClaim> {
    let Ok(FileMap::Inline) = extent_root(record) else {
        return None;
    };
    let context = view.context();
    let items = inline_of(record, view.horizon(), context).ok()?;
    let item = *items.item(index, context)?.item();
    let owner = (record.number, record.generation);
    Some(ExtentClaim::of(view.stamp(), owner, None, true, &item))
}

impl<F: BorrowMut<Stops>> Cursor<'_, Extents, F> {
    /// Bytes of item `index` of the current leaf, without its key.
    pub(crate) fn payload(&self, index: usize, context: &Context) -> usize {
        let at = self.depth.saturating_sub(1);
        let item = self.item((at, index), context);
        item.map_or(0, |i| i.payload().len())
    }

    /// Ownership evidence for the extent of the last item.
    pub fn extent(&self, context: &Context) -> Option<ExtentClaim> {
        let at = self.depth.checked_sub(1)?;
        let leaf = self.frames.borrow().list[at].filter(|f| f.level == 0)?;
        let found = self.item((at, leaf.index().checked_sub(1)?), context)?;
        let owner = match self.root.owner {
            Owner::Inode { number, generation } => (number, generation),
            _ => (0, 0),
        };
        Some(ExtentClaim::of(
            self.stamp,
            owner,
            Some(&self.root),
            leaf.staged,
            found.item(),
        ))
    }
}

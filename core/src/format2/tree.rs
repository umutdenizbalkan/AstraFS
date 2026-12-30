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
//! These checks cover the visited paths only. A lookup says nothing about
//! other subtrees, and nothing here compares a tree with the bitmap, the
//! counters or another tree. That is the work of FSCK (META2c.5). Names,
//! parents and the mapping query have their own later bounds.

use super::{
    anchor::Anchor,
    bytes::u64_at,
    dir::{DirEntry, DirLeaf},
    envelope::{
        Context, ENVELOPE, Envelope, Expect, Generation, MAX_LEVEL, Magic, MagicRule, Owner,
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
use core::marker::PhantomData;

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
    fn check(block: &Block, expected: &Expect, context: &Context) -> Result<Envelope, Error>;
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
    fn check(block: &Block, expected: &Expect, context: &Context) -> Result<Envelope, Error> {
        InodeLeaf::decode(block, expected, context).map(|l| *l.envelope())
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
    fn check(block: &Block, expected: &Expect, context: &Context) -> Result<Envelope, Error> {
        OrphanLeaf::decode(block, expected, context).map(|l| *l.envelope())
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
    fn check(block: &Block, expected: &Expect, context: &Context) -> Result<Envelope, Error> {
        DirLeaf::decode(block, expected, context).map(|l| *l.envelope())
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
    fn check(block: &Block, expected: &Expect, context: &Context) -> Result<Envelope, Error> {
        ExtentLeaf::decode(block, expected, context).map(|l| *l.envelope())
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
    const fn new(address: u64, level: u8, owner: Owner) -> Self {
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
        let expected = Expect {
            magic: MagicRule::Exactly(K::MAGIC, self.level),
            address: self.address,
            owner: root.owner,
            generation,
            position: self.position,
        };
        if self.level > 0 {
            let node = InternalNode::decode(page, &expected, context)?;
            node.check_range(self.low, self.high)?;
            Ok(*node.envelope())
        } else {
            let envelope = K::check(page, &expected, context)?;
            leaf_range::<K>(page, &envelope, self)?;
            Ok(envelope)
        }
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

    /// Of the checked block in `page` with `count` keys.
    fn trail<K: Tree>(&self, root: &Root<K>, page: &Block, count: u16) -> Trail {
        let stride = if self.level > 0 {
            NODE_STRIDE
        } else {
            K::STRIDE
        };
        Trail {
            root: (root.address, root.level),
            moved: root.moved,
            owner: root.owner,
            key: if count > 0 {
                key_at(page, stride, 0)
            } else {
                self.low
            },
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

/// Read one block of the tree and check it completely. Marks the step when
/// the block is staged.
fn load<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    step: &mut Step,
    page: &mut Block,
) -> Result<Envelope, ViewError<D::Error>> {
    let context = *view.context();
    step.inside(&context).map_err(ViewError::Structure)?;
    let (origin, generation) = view.fetch(step.address, page)?;
    view.counts.visits += 1;
    step.staged |= origin == Origin::Staged;
    let step = &*step;
    let checked = step.judge(root, generation, page, &context);
    let error = match checked {
        Ok(envelope) => return Ok(envelope),
        Err(error) => error,
    };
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
    let committed = source::<K, D>(view, root, step.staged, page, |view, root, page| {
        for key in keys {
            exact(view, root, key, page, None)?;
        }
        Ok(false)
    })?;
    Err(blame(view, committed, error))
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
    again: impl FnOnce(&mut View<'_, D>, &Root<K>, &mut Block) -> Result<bool, TreeError<D::Error>>,
) -> Result<bool, ViewError<D::Error>> {
    if !view.edited() {
        return Ok(true);
    }
    let mut base = Some((root.address, root.level));
    if root.moved || view.names_root(root.owner) {
        // The plan has staged a block that names roots. Did this one change?
        // It has if the running operation has moved it.
        let old = view.quietly(false, |v| named::<K, D>(v, root.owner, page));
        let old = match old {
            Err(ViewError::Structure(_)) => return Ok(true),
            old => old?,
        };
        let new = view.quietly(true, |v| named::<K, D>(v, root.owner, page));
        let same = match new {
            Err(ViewError::Structure(_)) => false,
            new => new? == old && !root.moved,
        };
        if !same {
            base = old;
        }
        if same && !staged {
            return Ok(true);
        }
    } else if !staged {
        return Ok(true);
    }
    let Some((address, level)) = base else {
        return Ok(false);
    };
    let root = Root::new(address, level, root.owner);
    match view.quietly(false, |v| again(v, &root, page)) {
        Ok(found) => Ok(found),
        Err(TreeError::View(ViewError::Structure(_))) => Ok(true),
        Err(TreeError::View(error)) => Err(error),
        // Lookups have no other error.
        Err(_) => Ok(false),
    }
}

/// The root of `owner`'s tree of this kind, as the view names it.
fn named<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    owner: Owner,
    page: &mut Block,
) -> Result<Option<(u64, u8)>, ViewError<D::Error>> {
    let anchor = view.anchor(page)?;
    let Owner::Inode { number, generation } = owner else {
        return Ok(match K::MAGIC {
            Magic::Orphan => orphan_root(&anchor).map(|r| (r.address, r.level)),
            _ => Some((anchor.inode_root, anchor.inode_root_level)),
        });
    };
    let found = inode(view, &anchor, number, page)?;
    let tree = |r: &InodeRecord| r.generation == generation && r.data_format == fork::TREE;
    Ok(found.filter(tree).map(|r| {
        let root = fork_root::<K>(&r);
        (root.address, root.level)
    }))
}

fn inode<D: ReadBlocks>(
    view: &mut View<'_, D>,
    anchor: &Anchor,
    number: u64,
    page: &mut Block,
) -> Result<Option<InodeRecord>, ViewError<D::Error>> {
    let found = exact(view, &inode_root(anchor), number, page, None)?;
    Ok(found.and_then(|(envelope, i)| Inodes::item(page, &envelope, i, view.context())))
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
    let anchor = view.anchor(page)?;
    let record = inode(view, &anchor, number, page)?;
    let Some(record) = record.filter(|r| r.generation == generation) else {
        return Ok(None);
    };
    match extent_root(&record) {
        Ok(FileMap::Tree(root)) => item_before(view, &root, logical, page),
        Ok(FileMap::Inline) => {
            let context = view.context();
            let items =
                inline_of(&record, view.horizon(), context).map_err(ViewError::Structure)?;
            let all = (0..items.len()).filter_map(|i| items.item(i, context));
            let all = all.map(|i| *i.item());
            Ok(all.rev().find(|i| i.logical <= logical))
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
        let found = lookup(view, root, key, page)?;
        Ok(found.path().any(|c| c.address() == claim.address()))
    })
}

/// One checked block of a path, and where the path leaves it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Stop {
    step: Step,
    pub(crate) envelope: Envelope,
    /// The child taken or, in a leaf, the first key that is not below the
    /// wanted one.
    pub(crate) index: usize,
    /// The key lies below every separator of this node, so that the path
    /// follows its first child without covering the key.
    pub(crate) below: bool,
    /// The leaf has the key at `index`.
    pub(crate) exact: bool,
}

impl Stop {
    pub(crate) fn count(&self) -> usize {
        usize::from(self.envelope.count)
    }
    /// The first key that does not belong into this block.
    pub(crate) const fn high(&self) -> Option<u64> {
        self.step.high
    }
    /// Whether the plan has staged this block or one above it.
    pub(crate) const fn is_staged(&self) -> bool {
        self.step.staged
    }
    /// Nothing in the tree lies right of this block.
    pub(crate) const fn at_right_edge(&self) -> bool {
        self.step.high.is_none()
    }
    /// The wanted key lies after every item of the tree.
    pub(crate) fn is_end(&self) -> bool {
        self.at_right_edge() && !self.exact && self.index == self.count()
    }
    /// Ownership evidence for this block, whose checked bytes are `page`.
    pub(crate) fn claim<K: Tree>(
        &self,
        root: &Root<K>,
        page: &Block,
        stamp: ViewStamp,
    ) -> BlockClaim {
        BlockClaim {
            stamp,
            trail: self.step.trail(root, page, self.envelope.count),
            envelope: self.envelope,
        }
    }
}

/// The checked blocks from the root to a leaf, root first. The level of the
/// root bounds the length.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Path {
    stops: [Option<Stop>; MAX_HEIGHT],
    pub(crate) depth: usize,
}

impl Path {
    pub(crate) const EMPTY: Self = Self {
        stops: [None; MAX_HEIGHT],
        depth: 0,
    };
    pub(crate) fn stop(&self, at: usize) -> Option<&Stop> {
        self.stops.get(at)?.as_ref()
    }
    pub(crate) fn leaf(&self) -> Option<&Stop> {
        self.stop(self.depth.checked_sub(1)?)
    }
}

/// Walk to the leaf where `key` is or belongs, and keep every block of the
/// path in `pages`. Unlike [`lookup`] it goes on where no separator covers the
/// key.
pub(crate) fn descend<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    key: u64,
    pages: &mut [Block; MAX_HEIGHT],
) -> Result<Path, ViewError<D::Error>> {
    let mut path = Path::EMPTY;
    let mut step = Step::root(root);
    for (page, stop) in pages.iter_mut().zip(&mut path.stops) {
        let envelope = load::<K, D>(view, root, &mut step, page)?;
        let count = usize::from(envelope.count);
        let leaf = step.level == 0;
        let steps = &mut view.counts.steps;
        let (index, below, exact) = if leaf {
            let i = rank(page, K::STRIDE, count, key, false, steps);
            (i, false, i < count && key_at(page, K::STRIDE, i) == key)
        } else {
            let i = rank(page, NODE_STRIDE, count, key, true, steps);
            (i.saturating_sub(1), i == 0, false)
        };
        *stop = Some(Stop {
            step,
            envelope,
            index,
            below,
            exact,
        });
        path.depth += 1;
        if leaf {
            break;
        }
        step = step.child(page, count, index);
    }
    Ok(path)
}

/// Read and check child `index` of the node `parent`, whose bytes are `node`.
pub(crate) fn child<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    parent: &Stop,
    node: &Block,
    index: usize,
    page: &mut Block,
) -> Result<Stop, ViewError<D::Error>> {
    let step = parent.step.child(node, parent.count(), index);
    arrive(view, root, step, page)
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
    let mut step = parent.step.child(node, parent.count(), index);
    if joined {
        step.high = parent.step.high;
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
    let step = parent.step.child(page, parent.count(), 0);
    arrive(view, root, step, page)
}

fn arrive<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    mut step: Step,
    page: &mut Block,
) -> Result<Stop, ViewError<D::Error>> {
    let envelope = load::<K, D>(view, root, &mut step, page)?;
    Ok(Stop {
        step,
        envelope,
        index: 0,
        below: false,
        exact: false,
    })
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
    path: [Option<BlockClaim>; MAX_HEIGHT],
}

impl<K: Tree> Lookup<'_, K> {
    /// The visited blocks, root first. A key below every separator of a node
    /// is absent without a visit to a leaf.
    pub fn path(&self) -> impl Iterator<Item = &BlockClaim> {
        self.path.iter().flatten()
    }
}

/// Find the item with exactly `key`. One working page, at most eight blocks.
pub fn lookup<'p, K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    key: u64,
    page: &'p mut Block,
) -> Result<Lookup<'p, K>, TreeError<D::Error>> {
    let mut path = [None; MAX_HEIGHT];
    let found = exact(view, root, key, page, Some(&mut path))?;
    let context = *view.context();
    let page: &'p Block = page;
    let item = found.and_then(|(envelope, i)| K::item(page, &envelope, i, &context));
    Ok(Lookup { item, path })
}

/// The walk of [`lookup`]: the leaf, now in `page`, and the index of its item with `key`.
/// The caller gets the path only if it has room for it, because that takes more stack than
/// all the rest.
fn exact<K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    key: u64,
    page: &mut Block,
    mut path: Option<&mut [Option<BlockClaim>; MAX_HEIGHT]>,
) -> Result<Option<(Envelope, usize)>, ViewError<D::Error>> {
    let mut step = Step::root(root);
    let stamp = view.stamp();
    // The level bounds the loop: it drops by one each time.
    for depth in 0..MAX_HEIGHT {
        let envelope = load::<K, D>(view, root, &mut step, page)?;
        if let Some(claim) = path.as_mut().and_then(|p| p.get_mut(depth)) {
            *claim = Some(BlockClaim {
                stamp,
                trail: step.trail(root, page, envelope.count),
                envelope,
            });
        }
        let count = usize::from(envelope.count);
        match step.turn::<K>(key, page, count, &mut view.counts.steps) {
            Turn::Down(next) => step = next,
            Turn::End(index) => return Ok(index.map(|i| (envelope, i))),
        }
    }
    Ok(None)
}

/// Find the last item whose key is at most `key`. One working page, at most 15
/// blocks, and no more than [`lookup`] when the leaf for `key` has one.
pub fn lookup_floor<'p, K: Tree, D: ReadBlocks>(
    view: &mut View<'_, D>,
    root: &Root<K>,
    key: u64,
    page: &'p mut Block,
) -> Result<Option<K::Item<'p>>, TreeError<D::Error>> {
    let found = floor(view, root, key, page)?;
    let context = *view.context();
    let page: &'p Block = page;
    Ok(found.and_then(|(envelope, index)| K::item(page, &envelope, index, &context)))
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
/// its interval. That gives at most 8 and 7 blocks.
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
struct Frame {
    step: Step,
    envelope: Envelope,
    /// The next item of a leaf, or the child being visited.
    index: usize,
}

#[derive(Debug, Clone, Copy)]
struct Overlap {
    error: Error,
    /// The keys of both items.
    keys: (u64, u64),
    staged: bool,
}

/// An ordered walk that stops and resumes. It keeps one checked page per
/// level, so each tree block is read once. The pages stay borrowed and no
/// other user can overwrite them. The position is tied to the view's
/// [`ViewStamp`]: after a commit, a new recovery or a change of the plan the
/// cursor refuses to continue.
pub struct Cursor<'b, K> {
    root: Root<K>,
    stamp: ViewStamp,
    pages: &'b mut [Block],
    frames: [Option<Frame>; MAX_HEIGHT],
    depth: usize,
    start: u64,
    /// The first key that is no longer wanted.
    end: Option<u64>,
    /// The previous item's key and end, across leaves, and whether the plan
    /// has staged a block of the path to it.
    covered: Option<(u64, u64, bool)>,
    /// An overlap whose source is not known yet, because a read failed.
    overlap: Option<Overlap>,
    visits: u64,
    limit: u64,
    leaves: u64,
    leaf_limit: u64,
    done: bool,
    failed: Option<Error>,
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
        let group = &view.context().group;
        Ok(Self {
            root: Root::new(root.address, root.level, root.owner),
            stamp: view.stamp(),
            pages,
            frames: [None; MAX_HEIGHT],
            depth: 0,
            start,
            end: None,
            covered: None,
            overlap: None,
            visits: 0,
            limit: group.end() - group.data_start(),
            leaves: 0,
            leaf_limit: u64::MAX,
            done: false,
            failed: None,
        })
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
        self.fall(view)?;
        let Some(at) = self.depth.checked_sub(1) else {
            return Ok(None);
        };
        let Some(frame) = self.frames[at].as_mut() else {
            return Ok(None);
        };
        let count = usize::from(frame.envelope.count);
        let key = |i| key_at(&self.pages[at], K::STRIDE, i);
        if frame.index < count && key(frame.index) == self.start {
            return Ok(None);
        }
        if frame.index > 0 {
            frame.index -= 1;
            return Ok(None);
        }
        let turned = |f: &Option<Frame>| f.is_some_and(|f| f.index > 0);
        let Some(turn) = self.frames[..at].iter().rposition(turned) else {
            return Ok(None);
        };
        let after = (count > 0).then(|| key(0));
        self.frames[turn + 1..=at].fill(None);
        self.depth = turn + 1;
        if let Some(frame) = self.frames[turn].as_mut() {
            frame.index -= 1;
        }
        // To the last item of that subtree. No block below a root is empty.
        self.start = u64::MAX;
        self.fall(view)?;
        self.start = 0;
        if let Some(frame) = self.frames[self.depth - 1].as_mut() {
            frame.index = frame.index.saturating_sub(1);
        }
        Ok(after)
    }

    /// Go down to a leaf by the start.
    fn fall<D: ReadBlocks>(&mut self, view: &mut View<'_, D>) -> Result<(), TreeError<D::Error>> {
        loop {
            let step = match self.depth.checked_sub(1).and_then(|at| {
                let frame = self.frames[at]?;
                Some((at, frame))
            }) {
                None => Step::root(&self.root),
                Some((_, frame)) if frame.step.level == 0 => return Ok(()),
                Some((at, frame)) => {
                    let count = usize::from(frame.envelope.count);
                    frame.step.child(&self.pages[at], count, frame.index)
                }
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
        let frames = self.frames[..self.depth].iter().flatten();
        frames.map(|f| (f.envelope.address, f.index, usize::from(f.envelope.count)))
    }

    /// The path to the last item, root first.
    pub fn path(&self) -> impl Iterator<Item = BlockClaim> + '_ {
        self.frames[..self.depth]
            .iter()
            .flatten()
            .zip(self.pages.iter())
            .map(|(f, page)| BlockClaim {
                stamp: self.stamp,
                trail: f.step.trail(&self.root, page, f.envelope.count),
                envelope: f.envelope,
            })
    }

    /// The next item in key order, or `None` at the end and from then on. A
    /// failed read leaves the position as it was. A failed check ends the
    /// walk for good.
    pub fn next<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
    ) -> Result<Option<K::Item<'_>>, TreeError<D::Error>> {
        view.admit()?;
        if view.stamp() != self.stamp {
            return Err(TreeError::Stale);
        }
        if let Some(error) = self.failed {
            return Err(ViewError::Structure(error).into());
        }
        if self.overlap.is_some() {
            return Err(self.settle(view).into());
        }
        let (at, envelope, index, staged) = loop {
            if self.done {
                return Ok(None);
            }
            let Some(at) = self.depth.checked_sub(1) else {
                self.push(view, Step::root(&self.root))?;
                continue;
            };
            let Some(frame) = self.frames[at].as_mut() else {
                self.done = true;
                continue;
            };
            let count = usize::from(frame.envelope.count);
            if frame.index >= count {
                self.frames[at] = None;
                self.depth = at;
                match at.checked_sub(1).and_then(|up| self.frames[up].as_mut()) {
                    Some(parent) => parent.index += 1,
                    None => self.done = true,
                }
            } else if frame.step.level == 0 {
                let key = key_at(&self.pages[at], K::STRIDE, frame.index);
                if self.end.is_some_and(|end| key >= end) {
                    self.done = true;
                    continue;
                }
                frame.index += 1;
                break (at, frame.envelope, frame.index - 1, frame.step.staged);
            } else {
                let step = frame.step.child(&self.pages[at], count, frame.index);
                if self.end.is_some_and(|end| step.low >= end) {
                    self.done = true;
                    continue;
                }
                self.push(view, step)?;
            }
        };
        let context = *view.context();
        let end = K::item(&self.pages[at], &envelope, index, &context)
            .as_ref()
            .and_then(K::end);
        if let Some(end) = end {
            let start = key_at(&self.pages[at], K::STRIDE, index);
            let before = self.covered.filter(|c| start < c.1);
            if let Some((previous, previous_end, before)) = before {
                let problem = Problem::Overlap {
                    previous_end,
                    start,
                };
                let error = Error::new(Structure::MappingItem, Field::Key, problem)
                    .item(index)
                    .at(envelope.address);
                self.overlap = Some(Overlap {
                    error,
                    keys: (previous, start),
                    staged: before || staged,
                });
                return Err(self.settle(view).into());
            }
            self.covered = Some((start, end, staged));
        }
        Ok(K::item(&self.pages[at], &envelope, index, &context))
    }

    /// End the walk at an overlap, once its source is known. The committed
    /// tree has it too if two of its items hold the first shared key.
    fn settle<D: ReadBlocks>(&mut self, view: &mut View<'_, D>) -> ViewError<D::Error> {
        let Some(Overlap {
            error,
            keys: (first, second),
            staged,
        }) = self.overlap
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
                self.failed = Some(error);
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
                    self.failed = Some(e);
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
        self.frames[self.depth] = Some(Frame {
            step,
            envelope,
            index,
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

impl Cursor<'_, Extents> {
    /// Bytes of item `index` of the current leaf, without its key.
    pub(crate) fn payload(&self, index: usize, context: &Context) -> usize {
        let at = self.depth.saturating_sub(1);
        let item = self.frames[at]
            .and_then(|f| Extents::item(&self.pages[at], &f.envelope, index, context));
        item.map_or(0, |i| i.payload().len())
    }

    /// Ownership evidence for the extent of the last item.
    pub fn extent(&self, context: &Context) -> Option<ExtentClaim> {
        let at = self.depth.checked_sub(1)?;
        let frame = self.frames[at].filter(|f| f.step.level == 0)?;
        let index = frame.index.checked_sub(1)?;
        let found = Extents::item(&self.pages[at], &frame.envelope, index, context)?;
        let item = found.item();
        let owner = (frame.envelope.owner, frame.envelope.owner_generation);
        Some(ExtentClaim::of(
            self.stamp,
            owner,
            Some(&self.root),
            frame.step.staged,
            item,
        ))
    }
}

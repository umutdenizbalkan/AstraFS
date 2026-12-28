// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Changes to B+ trees inside a plan (META2c.2).
//!
//! One engine serves every tree kind. It sees a block as a list of items,
//! each a key with bytes, and rebuilds the blocks that change from the items
//! of at most two old ones. Fixed records count against a leaf's slots,
//! slotted items against its bytes, and internal nodes are fixed records of
//! 16 bytes.
//!
//! **Insertion** has two steps. `Editor::prepare` walks to the leaf once,
//! keeps the path and says how many new blocks the change needs, or that the
//! tree would need a ninth level. It changes nothing. After the caller has
//! allocated those blocks, `Editor::insert` works from the kept path without
//! any read. A full block splits in the middle of its bytes. At the right edge
//! of a tree whose keys arrive in order it stays full instead, and the new item
//! opens the next block.
//!
//! A splice changes several neighboring items of one leaf at once, for file
//! mappings: it follows the rules of an insertion if the leaf grows or stays,
//! and those of a removal if it ends up sparse or empty.
//!
//! **Removal** works from the leaf to the root. An empty block leaves the tree
//! at once. A block below a third of its capacity takes in one neighbor under
//! the same parent: both become one block if they fit, else they share their
//! items evenly. A root with one child gives way to it, after that child and
//! what follows it down to the new root have passed every check. The gap
//! between a third and the half that a split leaves keeps alternating changes
//! from splitting and merging the same block each time.
//!
//! **Separators** stay lower bounds. Removing a key changes none. A new root
//! gives its first child the bound 0, and a key below all separators lowers the
//! first one of each node that it passes.

use super::{
    alloc::{Allocation, Allocator, Content, Need, Plan, PlanError, Purpose, Request},
    envelope::{self, BODY, CHECKSUM, ENVELOPE, Envelope, MAX_LEVEL, Owner},
    journal::{storage::Pages, writer::GroupWriter},
    mapping::{DIGEST, ITEM_HEADER, MAX_DIGEST_BLOCKS},
    node::NODE_CAPACITY,
    slotted::{self, SLOT},
    tree::{MAX_HEIGHT, Path, Root, Stop, Tree, child, descend, heir, only_child},
    view::{Counts, View},
};
use crate::{Block, ReadBlocks};
use core::ops::Range;

/// Working memory of namespace operations, owned by the caller. Its size does
/// not depend on the group or its contents.
#[derive(Debug)]
pub struct Workspace {
    /// The checked blocks of two paths.
    pub(crate) paths: [[Block; MAX_HEIGHT]; 2],
    /// A neighbor, or the page of a point lookup.
    pub(crate) near: Block,
    pub(crate) out: [Block; 2],
}

impl Workspace {
    pub const fn new() -> Self {
        Self {
            paths: [[[0; 4096]; MAX_HEIGHT]; 2],
            near: [0; 4096],
            out: [[0; 4096]; 2],
        }
    }
}

impl Default for Workspace {
    fn default() -> Self {
        Self::new()
    }
}

/// The most new blocks of one insertion: a split on each of seven levels and a
/// new root, or on the lower seven of eight.
pub(crate) const MAX_FRESH: usize = MAX_HEIGHT;

/// The most extents that a removal from a tree of `level` releases: the path,
/// and below a root that gives way also a chain of nodes with one child.
pub(crate) const fn most_released(level: u8) -> usize {
    if level == 0 { 1 } else { 2 * level as usize }
}

/// The blocks that one removal takes out of a tree.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Gone {
    blocks: [u64; most_released(MAX_LEVEL)],
    count: usize,
}

impl Gone {
    pub(crate) fn blocks(&self) -> &[u64] {
        &self.blocks[..self.count]
    }
}

/// New blocks for one insertion, allocated before the first change.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Pool {
    blocks: [u64; MAX_FRESH],
    count: usize,
    taken: usize,
}

impl Pool {
    fn take<E>(&mut self) -> Result<u64, PlanError<E>> {
        if self.taken == self.count {
            return Err(PlanError::Unreserved {
                purpose: Purpose::TreeGrowth,
                needed: 1,
                left: 0,
            });
        }
        self.taken += 1;
        Ok(self.blocks[self.taken - 1])
    }
}

/// A walked path to the place of a new or changed item.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ready {
    pub(crate) path: Path,
    /// New blocks that the insertion will take.
    pub(crate) fresh: usize,
    /// The insertion would need a ninth level.
    pub(crate) too_high: bool,
}

/// What a change did to a tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Change {
    /// Address and level of the root now. `None` when nothing is left.
    pub(crate) root: Option<(u64, u8)>,
    pub(crate) added: u64,
    pub(crate) removed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrepareError<E> {
    Plan(PlanError<E>),
    /// The insertion would need a ninth level.
    Height,
}

impl<E> From<PlanError<E>> for PrepareError<E> {
    fn from(error: PlanError<E>) -> Self {
        Self::Plan(error)
    }
}

/// How the items of a block are stored.
#[derive(Debug, Clone, Copy)]
enum Shape {
    /// Records of `size` bytes that start with their key.
    Fixed {
        size: usize,
        slots: usize,
    },
    Slotted,
}

impl Shape {
    const NODE: Self = Self::Fixed {
        size: 16,
        slots: NODE_CAPACITY,
    };
    const fn of<K: Tree>(level: u8) -> Self {
        match K::SLOTS {
            _ if level > 0 => Self::NODE,
            Some(slots) => Self::Fixed {
                size: K::STRIDE,
                slots,
            },
            None => Self::Slotted,
        }
    }
    const fn capacity(self) -> usize {
        match self {
            Self::Fixed { size, slots } => size * slots,
            Self::Slotted => BODY,
        }
    }
    /// The space of an item with `length` bytes.
    const fn space(self, length: usize) -> usize {
        match self {
            Self::Fixed { size, .. } => size,
            Self::Slotted => SLOT + length,
        }
    }
    fn item(self, page: &Block, index: usize) -> (u64, &[u8]) {
        match self {
            Self::Fixed { size, .. } => {
                let at = ENVELOPE + size * index;
                (key_of(&page[at..]), &page[at..at + size])
            }
            Self::Slotted => {
                let s = slotted::slot(page, index);
                (s.key, &page[s.offset..s.offset + s.length])
            }
        }
    }
}

fn key_of(record: &[u8]) -> u64 {
    super::bytes::u64_at(record, 0).unwrap_or(0)
}

fn entry(key: u64, child: u64) -> [u8; 16] {
    let mut out = [0; 16];
    out[..8].copy_from_slice(&key.to_le_bytes());
    out[8..].copy_from_slice(&child.to_le_bytes());
    out
}

/// A key and the bytes that a leaf stores for it.
pub(crate) type Add<'a> = (u64, &'a [u8]);

/// The items of one or two neighboring blocks, without some that follow each
/// other and with new ones in one place.
#[derive(Clone, Copy)]
struct Items<'a> {
    shape: Shape,
    parts: [(&'a Block, usize); 2],
    /// The first stored item to leave out, and how many.
    skip: (usize, usize),
    /// An index into the resulting list, and what is put there.
    add: (usize, &'a [Add<'a>]),
}

impl<'a> Items<'a> {
    fn new(shape: Shape, page: &'a Block, count: usize) -> Self {
        Self {
            shape,
            parts: [(page, count), (page, 0)],
            skip: (0, 0),
            add: (0, &[]),
        }
    }

    const fn len(&self) -> usize {
        self.parts[0].1 + self.parts[1].1 + self.add.1.len() - self.skip.1
    }

    fn get(&self, index: usize) -> Add<'a> {
        let mut i = index;
        let (at, new) = self.add;
        if i >= at {
            if let Some(add) = new.get(i - at) {
                return *add;
            }
            i -= new.len();
        }
        if i >= self.skip.0 {
            i += self.skip.1;
        }
        let [(left, count), (right, _)] = self.parts;
        if i < count {
            self.shape.item(left, i)
        } else {
            self.shape.item(right, i - count)
        }
    }

    fn space(&self, index: usize) -> usize {
        self.shape.space(self.get(index).1.len())
    }

    fn used(&self) -> usize {
        (0..self.len()).map(|i| self.space(i)).sum()
    }

    fn fits(&self) -> bool {
        self.used() <= self.shape.capacity()
    }

    /// Below a third of the capacity.
    fn is_sparse(&self) -> bool {
        3 * self.used() < self.shape.capacity()
    }

    /// Where to cut two or more items that do not fit in one block. Both sides
    /// fit, because no item takes more than half a block and a change adds at
    /// most four: the cut nearest to the middle is at most half an item away
    /// from it.
    fn middle(&self) -> usize {
        let half = self.used() / 2;
        let (mut before, mut best) = (0, (usize::MAX, 1));
        for i in 1..self.len() {
            before += self.space(i - 1);
            best = best.min((before.abs_diff(half), i));
        }
        best.1
    }

    /// Write the items of `range` behind `header`, and seal the block. `low`
    /// replaces the first key.
    fn pack(&self, range: Range<usize>, header: &Envelope, low: Option<u64>, out: &mut Block) {
        out.fill(0);
        Envelope {
            count: range.len() as u16,
            ..*header
        }
        .write(out);
        let mut end = CHECKSUM;
        for (i, from) in range.enumerate() {
            let (key, body) = self.get(from);
            match self.shape {
                Shape::Fixed { size, .. } => {
                    let at = ENVELOPE + size * i;
                    out[at..at + size].copy_from_slice(body);
                }
                Shape::Slotted => {
                    let start = end - body.len();
                    let at = ENVELOPE + SLOT * i;
                    out[at..at + 8].copy_from_slice(&key.to_le_bytes());
                    out[at + 8..at + 10].copy_from_slice(&(start as u16).to_le_bytes());
                    out[at + 10..at + 12].copy_from_slice(&(body.len() as u16).to_le_bytes());
                    out[start..end].copy_from_slice(body);
                    end = start;
                }
            }
        }
        if let Some(low) = low {
            out[ENVELOPE..ENVELOPE + 8].copy_from_slice(&low.to_le_bytes());
        }
        envelope::seal(out);
    }
}

/// One plan with everything that a change to it needs.
pub(crate) struct Editor<'e, 'a, 's, 'l, 'p, D, P: ?Sized, Q: ?Sized>
where
    P: Pages,
    Q: Pages,
{
    pub(crate) device: &'e mut D,
    pub(crate) writer: &'e GroupWriter<'a, 's, P>,
    pub(crate) ledger: &'e mut Allocator<'l>,
    pub(crate) plan: &'e mut Plan<'p, Q>,
    pub(crate) work: &'e mut Workspace,
    pub(crate) counts: &'e mut Counts,
    /// While a removal only finds out what it would take out of a tree. `None` for
    /// every change.
    pub(crate) gone: Option<&'e mut Gone>,
}

/// What a level of the path above a changed block has to do.
#[derive(Clone, Copy)]
enum Above {
    /// The child at this index is gone.
    Drop(usize),
    /// The child at this index is part of the one before it now.
    Join(usize),
    /// The child at this index starts at this key now.
    Rekey(usize, u64),
}

impl<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized> Editor<'_, '_, '_, '_, '_, D, P, Q> {
    /// Run `f` on the plan's view and count its work.
    pub(crate) fn look<R>(&mut self, f: impl FnOnce(&mut View<'_, D>, &mut Workspace) -> R) -> R {
        let mut view = View::planned(&mut *self.device, self.writer, &*self.plan);
        let result = f(&mut view, self.work);
        self.counts.add(&view.counts);
        result
    }

    fn header<K: Tree>(&self, owner: Owner, address: u64, level: u8) -> Envelope {
        let context = self.writer.context();
        let (owner, owner_generation) = match owner {
            Owner::Inode { number, generation } => (number, generation),
            Owner::Group | Owner::TypeRule => (0, 0),
        };
        Envelope {
            magic: K::MAGIC,
            address,
            volume_id: context.volume_id,
            group: context.group.id(),
            level,
            count: 0,
            owner,
            generation: self.plan.sequence(),
            owner_generation,
        }
    }

    /// Stage output page `out` at `address`.
    fn stage(&mut self, address: u64, out: usize) -> Result<(), PlanError<D::Error>> {
        if self.gone.is_some() {
            return Ok(());
        }
        let image = &self.work.out[out];
        self.ledger.stage(self.writer, self.plan, address, image)
    }

    /// Take the block of `stop` out of the tree. `None` names the neighbor
    /// page, else the page of the path.
    fn retire<K: Tree>(
        &mut self,
        root: &Root<K>,
        stop: &Stop,
        page: Option<(usize, usize)>,
    ) -> Result<(), PlanError<D::Error>> {
        if let Some(gone) = &mut self.gone {
            gone.blocks[gone.count] = stop.envelope.address;
            gone.count += 1;
            return Ok(());
        }
        let page = match page {
            Some((side, at)) => &self.work.paths[side][at],
            None => &self.work.near,
        };
        let claim = stop.claim(root, page, self.plan.stamp());
        self.ledger
            .retire(self.device, self.writer, self.plan, &claim)
    }

    /// Add `need` to the promise of the plan.
    pub(crate) fn promise(&mut self, need: &Need) -> Result<(), PlanError<D::Error>> {
        self.ledger.join(self.device, self.writer, self.plan, need)
    }

    pub(crate) fn choose(&mut self, request: &Request) -> Result<Allocation, PlanError<D::Error>> {
        self.ledger
            .allocate(self.device, self.writer, self.plan, request)
    }

    /// Give up the only block of a tree, at the end of `path`.
    pub(crate) fn retire_leaf<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        path: &Path,
    ) -> Result<(), PlanError<D::Error>> {
        match path.leaf() {
            Some(leaf) => self.retire(root, leaf, Some((side, path.depth - 1))),
            None => Ok(()),
        }
    }

    /// Walk to the place of `key` for an item of `length` bytes, and count
    /// the blocks that it needs. An item with this key is replaced. `None` is
    /// a tree without a block. Refuses a ninth level.
    pub(crate) fn prepare<K: Tree>(
        &mut self,
        side: usize,
        root: Option<&Root<K>>,
        key: u64,
        length: usize,
    ) -> Result<Ready, PrepareError<D::Error>> {
        let ready = self.measure(side, root, key, length)?;
        if ready.too_high {
            return Err(PrepareError::Height);
        }
        Ok(ready)
    }

    /// Like [`Self::prepare`], but only says that the tree is too high. For a
    /// caller with a way that needs no new block.
    pub(crate) fn measure<K: Tree>(
        &mut self,
        side: usize,
        root: Option<&Root<K>>,
        key: u64,
        length: usize,
    ) -> Result<Ready, PlanError<D::Error>> {
        let ready = |path, fresh| Ready {
            path,
            fresh,
            too_high: false,
        };
        let Some(root) = root else {
            return Ok(ready(Path::EMPTY, 1));
        };
        let path = self.look(|view, work| descend(view, root, key, &mut work.paths[side]))?;
        let mut fresh = 0;
        for at in (0..path.depth).rev() {
            let Some(stop) = path.stop(at) else { break };
            let level = stop.envelope.level;
            let shape = Shape::of::<K>(level);
            let mut items = Items::new(shape, &self.work.paths[side][at], stop.count());
            items.skip = (stop.index, usize::from(stop.exact));
            let length = if level == 0 { length } else { 16 };
            if items.used() + shape.space(length) <= shape.capacity() {
                return Ok(ready(path, fresh));
            }
            fresh += 1;
        }
        Ok(Ready {
            too_high: root.level() == MAX_LEVEL,
            ..ready(path, fresh + 1)
        })
    }

    /// Allocate the blocks of a prepared insertion, near `goal`. A search that
    /// uses up the work limit of one call goes on until it has an answer,
    /// which the size of the bitmap bounds.
    pub(crate) fn supply(
        &mut self,
        blocks: usize,
        goal: u64,
        purpose: Purpose,
    ) -> Result<Pool, PlanError<D::Error>> {
        let mut pool = Pool::default();
        let mut request = Request {
            goal,
            blocks: 1,
            least: 1,
            purpose,
            content: Content::Metadata,
        };
        while pool.count < blocks.min(MAX_FRESH) {
            match self
                .ledger
                .allocate(self.device, self.writer, self.plan, &request)
            {
                Ok(run) => {
                    pool.blocks[pool.count] = run.start();
                    pool.count += 1;
                    request.goal = run.end();
                }
                Err(PlanError::Budget { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(pool)
    }

    /// Give the unused blocks of a pool back.
    pub(crate) fn return_pool(&mut self, pool: &mut Pool) -> Result<(), PlanError<D::Error>> {
        while pool.count > pool.taken {
            let block = pool.blocks[pool.count - 1];
            self.ledger.cancel_tree(self.writer, self.plan, block)?;
            pool.count -= 1;
        }
        Ok(())
    }

    /// Insert or replace the item that [`Self::prepare`] made room for.
    /// Nothing but this plan's allocations may have changed the tree since.
    /// `root` names the owner also when the tree is empty.
    pub(crate) fn insert<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        ready: &Ready,
        key: u64,
        body: &[u8],
        pool: &mut Pool,
    ) -> Result<Change, PlanError<D::Error>> {
        let skip = ready.path.leaf().map_or(0..0, |leaf| {
            leaf.index..leaf.index + usize::from(leaf.exact)
        });
        self.grow(side, root, &ready.path, skip, &[(key, body)], pool)
    }

    /// The new blocks that [`Self::splice`] takes, and whether the tree would
    /// need a ninth level.
    pub(crate) fn measure_splice<K: Tree>(
        &self,
        side: usize,
        root: &Root<K>,
        path: &Path,
        skip: Range<usize>,
        adds: &[Add<'_>],
    ) -> (usize, bool) {
        let mut fresh = 0;
        for at in (0..path.depth).rev() {
            let Some(stop) = path.stop(at) else { break };
            let shape = Shape::of::<K>(stop.envelope.level);
            let mut items = Items::new(shape, &self.work.paths[side][at], stop.count());
            let entry = [(0, &[0; 16][..])];
            if stop.envelope.level == 0 {
                items.skip = (skip.start, skip.len());
                items.add = (skip.start, adds);
            } else {
                items.add = (stop.index + 1, &entry);
            }
            if items.fits() {
                return (fresh, false);
            }
            fresh += 1;
        }
        (fresh + 1, root.level() == MAX_LEVEL)
    }

    /// Put `adds`, at most four, in the place of the items `skip` of the leaf
    /// at the end of `path`. The leaf splits or merges as its new contents ask.
    /// The keys must belong into that leaf. Not all of the tree may go through
    /// an empty `adds` unless the caller takes an empty tree.
    pub(crate) fn splice<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        path: &Path,
        skip: Range<usize>,
        adds: &[Add<'_>],
        pool: &mut Pool,
    ) -> Result<Change, PlanError<D::Error>> {
        let Some(leaf) = path.leaf() else {
            return self.grow(side, root, path, skip, adds, pool);
        };
        let page = &self.work.paths[side][path.depth - 1];
        let mut items = Items::new(Shape::of::<K>(0), page, leaf.count());
        items.skip = (skip.start, skip.len());
        items.add = (skip.start, adds);
        // A key below all separators has to lower them, so it never merges.
        let below = (0..path.depth).any(|at| path.stop(at).is_some_and(|s| s.below));
        let shrinks = items.len() == 0 || (path.depth > 1 && items.is_sparse() && !below);
        if shrinks {
            self.shrink(side, root, path, skip, adds, true)
        } else {
            self.grow(side, root, path, skip, adds, pool)
        }
    }

    /// The same without a look at any neighbor: a block that ends up sparse stays
    /// as it is, and an empty one leaves the tree.
    pub(crate) fn trim<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        path: &Path,
        skip: Range<usize>,
        adds: &[Add<'_>],
        pool: &mut Pool,
    ) -> Result<Change, PlanError<D::Error>> {
        let all = path.leaf().is_some_and(|l| l.count() == skip.len());
        if all && adds.is_empty() {
            self.shrink(side, root, path, skip, adds, false)
        } else {
            self.grow(side, root, path, skip, adds, pool)
        }
    }

    /// Change a leaf that keeps its place, or splits. It never merges, whatever
    /// it holds afterwards.
    pub(crate) fn grow<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        path: &Path,
        skip: Range<usize>,
        adds: &[Add<'_>],
        pool: &mut Pool,
    ) -> Result<Change, PlanError<D::Error>> {
        let (mut address, mut level) = (root.address(), root.level());
        let mut added = 0;
        let mut carry: Option<(u64, [u8; 16])> = None;
        let lowest = adds.first().map(|a| a.0);
        for at in (0..path.depth).rev() {
            let Some(stop) = path.stop(at) else { break };
            let own = stop.envelope;
            let page = &self.work.paths[side][at];
            let mut items = Items::new(Shape::of::<K>(own.level), page, stop.count());
            let up;
            if own.level == 0 {
                items.skip = (skip.start, skip.len());
                items.add = (skip.start, adds);
            } else if let Some((key, entry)) = &carry {
                up = [(*key, &entry[..])];
                items.add = (stop.index + 1, &up);
            }
            let low = lowest.filter(|_| stop.below);
            let count = items.len();
            let changes = !items.add.1.is_empty() || items.skip.1 != 0;
            let header = self.header::<K>(root.owner(), own.address, own.level);
            if items.fits() {
                if changes || low.is_some() {
                    items.pack(0..count, &header, low, &mut self.work.out[0]);
                    self.stage(own.address, 0)?;
                }
                carry = None;
                continue;
            }
            let first_new = items.add.0;
            let last = first_new + items.add.1.len() == count;
            let append = K::APPEND && last && stop.at_right_edge() && first_new > 0;
            let cut = if append { first_new } else { items.middle() };
            let new = pool.take()?;
            let next = self.header::<K>(root.owner(), new, own.level);
            let (first, _) = items.get(cut);
            let [left, right] = &mut self.work.out;
            items.pack(cut..count, &next, None, right);
            // A full block that only passes the new item on does not change.
            if !append || low.is_some() || items.skip.1 != 0 {
                items.pack(0..cut, &header, low, left);
                self.stage(own.address, 0)?;
            }
            self.stage(new, 1)?;
            added += 1;
            carry = Some((first, entry(first, new)));
        }
        if path.depth == 0 {
            address = pool.take()?;
            let header = self.header::<K>(root.owner(), address, 0);
            let mut items = Items::new(Shape::of::<K>(0), &self.work.near, 0);
            items.add = (0, adds);
            items.pack(0..adds.len(), &header, None, &mut self.work.out[0]);
            self.stage(address, 0)?;
            (level, added) = (0, 1);
        } else if let Some((key, right)) = carry {
            let new = pool.take()?;
            level += 1;
            let header = self.header::<K>(root.owner(), new, level);
            // Any page serves as the source of the entries.
            let left = entry(0, address);
            let both = [(0, &left[..]), (key, &right[..])];
            let mut items = Items::new(Shape::NODE, &self.work.near, 0);
            items.add = (0, &both);
            items.pack(0..2, &header, None, &mut self.work.out[0]);
            self.stage(new, 0)?;
            address = new;
            added += 1;
        }
        Ok(Change {
            root: Some((address, level)),
            added,
            removed: 0,
        })
    }

    /// The index of the item `old`, if the prepared leaf can give it up for an
    /// item of `length` bytes. Then no block has to split or merge.
    pub(crate) fn spare<K: Tree>(
        &self,
        side: usize,
        ready: &Ready,
        old: u64,
        length: usize,
    ) -> Option<usize> {
        let path = &ready.path;
        let stop = path.leaf()?;
        if stop.exact {
            return None;
        }
        let shape = Shape::of::<K>(0);
        let page = &self.work.paths[side][path.depth - 1];
        let gone = (0..stop.count()).find(|i| shape.item(page, *i).0 == old)?;
        let mut items = Items::new(shape, page, stop.count());
        items.skip = (gone, 1);
        let used = items.used() + shape.space(length);
        let sparse = path.depth > 1 && 3 * used < shape.capacity();
        (used <= shape.capacity() && !sparse).then_some(gone)
    }

    /// Put a new item in the place that [`Self::spare`] found. A key below the
    /// first separator of a node above lowers it.
    pub(crate) fn exchange<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        ready: &Ready,
        gone: usize,
        key: u64,
        body: &[u8],
    ) -> Result<(), PlanError<D::Error>> {
        let Some(stop) = ready.path.leaf() else {
            return Ok(());
        };
        let page = &self.work.paths[side][ready.path.depth - 1];
        let mut items = Items::new(Shape::of::<K>(0), page, stop.count());
        items.skip = (gone, 1);
        let new = [(key, body)];
        items.add = (stop.index - usize::from(gone < stop.index), &new);
        let header = self.header::<K>(root.owner(), stop.envelope.address, 0);
        items.pack(0..items.len(), &header, None, &mut self.work.out[0]);
        self.stage(stop.envelope.address, 0)?;
        for at in (0..ready.path.depth - 1).rev() {
            let Some(stop) = ready.path.stop(at).filter(|s| s.below) else {
                continue;
            };
            let own = stop.envelope;
            let items = Items::new(Shape::NODE, &self.work.paths[side][at], stop.count());
            let header = self.header::<K>(root.owner(), own.address, own.level);
            items.pack(0..items.len(), &header, Some(key), &mut self.work.out[0]);
            self.stage(own.address, 0)?;
        }
        Ok(())
    }

    /// Remove `key`. `None` if the tree does not have it.
    pub(crate) fn remove<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        key: u64,
    ) -> Result<Option<Change>, PlanError<D::Error>> {
        let path = self.look(|view, work| descend(view, root, key, &mut work.paths[side]))?;
        let Some(leaf) = path.leaf().filter(|l| l.exact) else {
            return Ok(None);
        };
        let skip = leaf.index..leaf.index + 1;
        self.shrink(side, root, &path, skip, &[], true).map(Some)
    }

    /// The blocks that [`Self::remove`] would take out of the tree now. The same code
    /// decides it, and changes nothing.
    pub(crate) fn foresee<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        key: u64,
    ) -> Result<Gone, PlanError<D::Error>> {
        let mut gone = Gone::default();
        let mut dry = Editor {
            device: &mut *self.device,
            writer: self.writer,
            ledger: &mut *self.ledger,
            plan: &mut *self.plan,
            work: &mut *self.work,
            counts: &mut *self.counts,
            gone: Some(&mut gone),
        };
        dry.remove(side, root, key)?;
        Ok(gone)
    }

    /// Change a leaf that is empty or sparse afterwards. Without `merges` only
    /// empty blocks leave the tree.
    fn shrink<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        path: &Path,
        skip: Range<usize>,
        adds: &[Add<'_>],
        merges: bool,
    ) -> Result<Change, PlanError<D::Error>> {
        let mut above = None;
        let mut change = Change {
            root: Some((root.address(), root.level())),
            added: 0,
            removed: 0,
        };
        for at in (0..path.depth).rev() {
            let Some(stop) = path.stop(at).copied() else {
                break;
            };
            let own = stop.envelope;
            let shape = Shape::of::<K>(own.level);
            let page = &self.work.paths[side][at];
            let mut items = Items::new(shape, page, stop.count());
            let (body, new);
            match above {
                None => {
                    items.skip = (skip.start, skip.len());
                    items.add = (skip.start, adds);
                }
                Some(Above::Drop(i) | Above::Join(i)) => items.skip = (i, 1),
                Some(Above::Rekey(i, key)) => {
                    body = entry(key, key_of(&shape.item(page, i).1[8..]));
                    new = [(key, &body[..])];
                    items.skip = (i, 1);
                    items.add = (i, &new);
                }
            }
            let header = self.header::<K>(root.owner(), own.address, own.level);
            let parent = at.checked_sub(1).and_then(|up| path.stop(up)).copied();
            if items.len() == 0 {
                self.retire(root, &stop, Some((side, at)))?;
                change.removed += 1;
                let Some(parent) = parent else {
                    change.root = None;
                    break;
                };
                above = Some(Above::Drop(parent.index));
                continue;
            }
            if parent.is_none() && own.level > 0 && items.len() == 1 {
                // The other one of its two children.
                let index = usize::from(items.skip == (0, 1));
                let joined = matches!(above, Some(Above::Join(_)));
                change.root =
                    Some(self.succeed(root, &stop, (side, at), index, joined, &mut change)?);
                break;
            }
            let neighbors = parent.map_or(0, |p| p.count() - 1);
            let settled = !merges || matches!(above, Some(Above::Rekey(..))) || !items.is_sparse();
            if settled || neighbors == 0 {
                items.pack(0..items.len(), &header, None, &mut self.work.out[0]);
                self.stage(own.address, 0)?;
                break;
            }
            let Some(parent) = parent else { break };
            let gone = items.skip;
            // Nodes above a leaf only lose an entry here.
            let new = if own.level == 0 {
                (skip.start, adds)
            } else {
                (0, &[][..])
            };

            // Take in the block before, or after the first one.
            let mine = parent.index;
            let other = if mine > 0 { mine - 1 } else { 1 };
            let near = {
                let mut view = View::planned(&mut *self.device, self.writer, &*self.plan);
                let Workspace { paths, near, .. } = &mut *self.work;
                let node = &paths[side][at - 1];
                let near = child(&mut view, root, &parent, node, other, near);
                self.counts.add(&view.counts);
                near?
            };
            let page = &self.work.paths[side][at];
            let theirs = (&self.work.near, near.count());
            let mut both = Items {
                shape,
                parts: [(page, stop.count()), theirs],
                skip: gone,
                add: new,
            };
            let (left, right) = if other < mine {
                both.parts.swap(0, 1);
                both.skip.0 += near.count();
                both.add.0 += near.count();
                (&near, &stop)
            } else {
                (&stop, &near)
            };
            let header = self.header::<K>(root.owner(), left.envelope.address, own.level);
            let count = both.len();
            if both.fits() {
                both.pack(0..count, &header, None, &mut self.work.out[0]);
                self.stage(left.envelope.address, 0)?;
                let from_path = (other < mine).then_some((side, at));
                self.retire(root, right, from_path)?;
                change.removed += 1;
                above = Some(Above::Join(mine.max(other)));
            } else {
                let cut = both.middle();
                let next = self.header::<K>(root.owner(), right.envelope.address, own.level);
                let (first, _) = both.get(cut);
                let [out, more] = &mut self.work.out;
                both.pack(0..cut, &header, None, out);
                both.pack(cut..count, &next, None, more);
                self.stage(left.envelope.address, 0)?;
                self.stage(right.envelope.address, 1)?;
                above = Some(Above::Rekey(mine.max(other), first));
            }
        }
        Ok(change)
    }

    /// The new root in place of the old one `stop`, which keeps only the child
    /// at `index`: that child, or what follows a chain of nodes with one child
    /// each. Every block down to the new root is checked in the interval that
    /// it had below the old root, and the new root is an allocated block that
    /// this plan does not release.
    fn succeed<K: Tree>(
        &mut self,
        root: &Root<K>,
        stop: &Stop,
        page: (usize, usize),
        index: usize,
        joined: bool,
        change: &mut Change,
    ) -> Result<(u64, u8), PlanError<D::Error>> {
        let mut next = self.look(|view, work| {
            let node = &work.paths[page.0][page.1];
            heir(view, root, stop, node, index, joined, &mut work.near)
        })?;
        self.retire(root, stop, Some(page))?;
        change.removed += 1;
        // One that has taken in another block has two items at least. Without a change
        // it still shows its own alone.
        if joined && self.gone.is_some() {
            return Ok((next.envelope.address, next.envelope.level));
        }
        while next.envelope.level > 0 && next.count() == 1 {
            let old = next;
            self.retire(root, &old, None)?;
            change.removed += 1;
            next = self.look(|view, work| only_child(view, root, &old, &mut work.near))?;
        }
        if self.gone.is_some() {
            return Ok((next.envelope.address, next.envelope.level));
        }
        let claim = next.claim(root, &self.work.near, self.plan.stamp());
        self.ledger
            .keep(self.device, self.writer, self.plan, &claim)?;
        Ok((next.envelope.address, next.envelope.level))
    }
}

// No item takes more than half of a leaf, which `Items::middle` relies on, and
// two blocks hold a full one with everything that one change adds: a mapping
// item of 64 blocks and the headers of two more parts.
const _: () = assert!(2 * (SLOT + 10 + super::dir::MAX_NAME) <= BODY);
const EXTENT: usize = SLOT + ITEM_HEADER + DIGEST * MAX_DIGEST_BLOCKS as usize;
const _: () = assert!(2 * EXTENT <= BODY && 2 * EXTENT + 2 * (SLOT + ITEM_HEADER) <= BODY);

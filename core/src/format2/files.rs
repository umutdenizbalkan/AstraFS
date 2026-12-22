// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Contents of regular files in one group (META2c.3): writes, preallocation,
//! zeroed and punched ranges, and changes of the size.
//!
//! Like a [namespace operation](super::namespace), each call joins a caller's
//! [`Plan`] and becomes visible with its commit. A call on a range does one
//! **chunk**: as much from the start of the range as the budget of one chunk,
//! the plan's memory and the free space allow. It returns the bytes done and
//! the caller repeats it for the rest, in the same plan or in the next one. A
//! chunk is atomic with its plan. The size and the times of the file follow
//! each chunk, so after a crash a prefix of the chunks is there. [`truncate`]
//! is never cut: it happens as a whole or is refused before any change.
//!
//! A chunk is a row of **steps**. A step changes one item, one hole or, when it
//! only frees, the items of one leaf. It first finds and checks everything,
//! takes its blocks, reads what it must keep and counts the new tree blocks.
//! Any refusal up to there undoes the step. Then it changes the staged tree.
//! A failure in that part leaves the plan unfinished, as for names.
//!
//! What a step does with a written range depends on what is there:
//!
//! | Range | Blocks | Generations |
//! | --- | --- | --- |
//! | hole | new | both of this transaction |
//! | unwritten | the same | data of this transaction |
//! | written before | new, the old ones are released | both of this transaction |
//! | written by this plan | the same | stay |
//!
//! [`truncate`]: Files::truncate

use super::{
    alloc::{
        Allocation, Allocator, Content, Mark, Need, Operation, Plan, PlanError, Purpose, Request,
    },
    envelope::Context,
    error::{Field, Problem},
    inode::{FORK, InodeRecord, MAX_SIZE, Timestamp, fork},
    journal::{
        descriptor::MAX_DATA_CHECK,
        storage::{Pages, Resource, ResourceError},
        writer::{CommitOrder, GroupWriter, MAX_DATA},
    },
    layout::BITS_PER_BITMAP_BLOCK as BITS,
    mapping::{
        Binding, DIGEST, INLINE_ITEMS, INLINE_KEY, ITEM_HEADER, Item, ItemRef, MAX_DIGEST_BLOCKS,
        MAX_ITEM_BLOCKS, MAX_LOGICAL, State,
    },
    mutate::{Add, Editor, Pool, Workspace, most_released},
    names::{Judged, NameError, agrees, record_error, recount},
    namespace::check_time,
    query::{
        BLOCK, FileData, FileError, Intent, Mapping, OpenFile, file, live_file, load, map, read,
    },
    tree::{
        Cursor, Evidence, ExtentClaim, Extents, FileMap, MAX_HEIGHT, Path, Root, Tree, descend,
        extent_root, inline_of, item_before, owner_of,
    },
    view::{Counts, View, ViewError},
};
use crate::{Block, ReadBlocks};
use core::ops::Range;

/// Mapping leaves that one chunk or truncate changes at most.
pub const CHUNK_LEAVES: usize = 32;
/// Bitmap blocks that one chunk changes at most.
pub const CHUNK_BITMAPS: usize = 48;
/// Bitmap blocks that one truncate changes at most.
pub const TRUNCATE_BITMAPS: usize = 128;
/// Steps of one call, also of those that find nothing to do.
const STEPS: usize = 1_024;

/// Bytes of the largest mapping item.
const BODY: usize = ITEM_HEADER + DIGEST * MAX_DIGEST_BLOCKS as usize;
/// A change turns one item into three parts at most, next to one more in the
/// inode, or next to the neighbors that a part joins.
const PARTS: usize = INLINE_ITEMS + 2;

/// Items on their way into a leaf or an inode.
#[derive(Debug)]
struct Parts {
    items: [Item; PARTS],
    bodies: [[u8; BODY]; PARTS],
    count: usize,
    /// The digests of the new part.
    digests: [u8; DIGEST * MAX_DIGEST_BLOCKS as usize],
    /// The bitmap blocks that a truncate changes.
    bitmaps: [u64; TRUNCATE_BITMAPS],
}

const NONE: Item = Item {
    logical: 0,
    physical: 0,
    blocks: 0,
    state: State::Unwritten,
    allocation_generation: 0,
    data_generation: 0,
};

/// Working memory of file operations, owned by the caller. Its size does not
/// depend on the file or the group.
#[derive(Debug)]
pub struct FileWork {
    tree: Workspace,
    parts: Parts,
}

impl FileWork {
    pub const fn new() -> Self {
        Self {
            tree: Workspace::new(),
            parts: Parts {
                items: [NONE; PARTS],
                bodies: [[0; BODY]; PARTS],
                count: 0,
                digests: [0; DIGEST * MAX_DIGEST_BLOCKS as usize],
                bitmaps: [0; TRUNCATE_BITMAPS],
            },
        }
    }

    /// The part that namespace operations use.
    pub const fn names(&mut self) -> &mut Workspace {
        &mut self.tree
    }
}

impl Default for FileWork {
    fn default() -> Self {
        Self::new()
    }
}

impl Parts {
    /// Append an item with its digests. It joins the one before if both may be
    /// one item.
    fn push(&mut self, item: &Item, digests: &[u8], integrity: bool) {
        append(
            &mut self.items,
            &mut self.bodies,
            &mut self.count,
            item,
            digests,
            integrity,
        );
    }

    /// Append the new item, whose digests are in place.
    fn push_new(&mut self, item: &Item, integrity: bool) {
        let bytes = item.payload_len(integrity) - ITEM_HEADER;
        append(
            &mut self.items,
            &mut self.bodies,
            &mut self.count,
            item,
            &self.digests[..bytes],
            integrity,
        );
    }

    /// Make two items of the only one, the second from block `at` on.
    fn halve(&mut self, at: u64, integrity: bool) {
        let whole = self.items[0];
        let blocks = (at - whole.logical) as u32;
        let (first, rest) = (
            whole.part(0, blocks),
            whole.part(blocks, whole.blocks - blocks),
        );
        let [from, to, ..] = &mut self.bodies;
        let (length, start) = (rest.payload_len(integrity), first.payload_len(integrity));
        to[ITEM_HEADER..length].copy_from_slice(&from[start..][..length - ITEM_HEADER]);
        to[..ITEM_HEADER].copy_from_slice(&rest.header());
        from[..ITEM_HEADER].copy_from_slice(&first.header());
        (self.items[0], self.items[1], self.count) = (first, rest, 2);
    }

    /// Blocks `from..to` of a stored item, by logical block.
    fn push_part(&mut self, item: &ItemRef<'_>, from: u64, to: u64, integrity: bool) {
        let own = item.item();
        let offset = (from - own.logical) as u32;
        let part = own.part(offset, (to - from) as u32);
        let digests = if own.has_digests(integrity) {
            let start = ITEM_HEADER + DIGEST * offset as usize;
            &item.payload()[start..start + DIGEST * part.blocks as usize]
        } else {
            &[]
        };
        self.push(&part, digests, integrity);
    }

    fn last(&self) -> Option<&Item> {
        self.items[..self.count].last()
    }

    fn body(&self, i: usize, integrity: bool) -> &[u8] {
        &self.bodies[i][..self.items[i].payload_len(integrity)]
    }

    fn adds(&self, integrity: bool) -> [Add<'_>; PARTS] {
        core::array::from_fn(|i| (self.items[i].logical, self.body(i, integrity)))
    }

    /// Bytes in a fork, if they fit there.
    fn inline_bytes(&self, integrity: bool) -> Option<usize> {
        let items = self.items[..self.count].iter();
        let bytes = items.map(|i| INLINE_KEY + i.payload_len(integrity)).sum();
        (self.count <= INLINE_ITEMS && bytes <= FORK).then_some(bytes)
    }

    /// Put the items into the data fork, or empty it.
    fn put(&self, record: &mut InodeRecord, bytes: usize, integrity: bool) {
        record.set_tree(None);
        let mut at = 0;
        for i in 0..self.count {
            let body = self.body(i, integrity);
            let start = at + INLINE_KEY;
            record.fork[at..start].copy_from_slice(&self.items[i].logical.to_le_bytes());
            at = start + body.len();
            record.fork[start..at].copy_from_slice(body);
        }
        if self.count != 0 {
            record.data_format = fork::EXTENTS;
            record.data_bytes = bytes as u16;
        }
    }
}

fn append(
    items: &mut [Item; PARTS],
    bodies: &mut [[u8; BODY]; PARTS],
    count: &mut usize,
    item: &Item,
    digests: &[u8],
    integrity: bool,
) {
    let last = items[..*count].last();
    let joined = last.and_then(|l| Some((l.join(item, integrity)?, l.payload_len(integrity))));
    let (whole, from) = joined.unwrap_or((*item, ITEM_HEADER));
    if joined.is_none() {
        *count += 1;
    }
    let at = *count - 1;
    items[at] = whole;
    bodies[at][..ITEM_HEADER].copy_from_slice(&whole.header());
    bodies[at][from..from + digests.len()].copy_from_slice(digests);
}

/// Where a logical block lies in the mapping.
struct Place {
    /// The path to the leaf. Empty for items in the inode.
    path: Path,
    /// Items in the leaf or in the inode.
    count: usize,
    /// The item that maps the block, else the first one after it here.
    index: usize,
    item: Option<Item>,
    /// The end of `item` or of the hole, as far as this leaf goes.
    end: u64,
    /// The first block whose items belong into another leaf.
    high: u64,
}

/// What a range gets.
#[derive(Clone, Copy)]
enum Fill<'b> {
    /// The bytes `start..end` of the file: `bytes`, or zeros without them.
    /// Everything else of its blocks stays.
    Data {
        start: u64,
        end: u64,
        bytes: Option<&'b [u8]>,
    },
    /// Blocks without contents, in place of what is there.
    Clear,
    /// Blocks without contents where there is a hole. All else stays.
    Reserve,
}

enum Step {
    /// The range up to this block is done.
    Done(u64),
    /// The chunk ends before this step.
    Full,
}

#[derive(Clone, Copy)]
struct Limits {
    operation: Operation,
    leaves: usize,
    bitmaps: usize,
}

const CHUNK: Limits = Limits {
    operation: Operation::WriteChunk,
    leaves: CHUNK_LEAVES,
    bitmaps: CHUNK_BITMAPS,
};
const TRUNCATE: Limits = Limits {
    operation: Operation::TruncateStep,
    leaves: CHUNK_LEAVES,
    bitmaps: TRUNCATE_BITMAPS,
};
const RECORD: Limits = Limits {
    operation: Operation::AttributeChange,
    leaves: 0,
    bitmaps: 0,
};

type Outcome<T, D> = Result<T, FileError<<D as ReadBlocks>::Error>>;

/// One group with everything that file operations need. Nothing in it grows
/// with a file.
pub struct Files<'n, 'a, 's, 'l, 'd, D, P: Pages + ?Sized, S: Pages + ?Sized> {
    pub device: &'n mut D,
    pub writer: &'n GroupWriter<'a, 's, P>,
    pub ledger: &'n mut Allocator<'l>,
    pub work: &'n mut FileWork,
    /// The new blocks of the open plan. A plan needs the same one until its
    /// commit.
    pub data: &'n mut FileData<'d, S>,
    /// The order in which the plan will be committed. It bounds the new data
    /// blocks of the plan.
    pub order: CommitOrder,
    /// Work of all operations so far.
    pub counts: Counts,
}

/// One running operation.
struct Job<'j, 'e, 'a, 's, 'l, 'p, 'd, D, P, Q, S>
where
    P: Pages + ?Sized,
    Q: Pages + ?Sized,
    S: Pages + ?Sized,
{
    e: Editor<'e, 'a, 's, 'l, 'p, D, P, Q>,
    data: &'j mut FileData<'d, S>,
    parts: &'j mut Parts,
    context: Context,
    /// The record with the changes so far. The inode tree gets it at the end.
    record: InodeRecord,
    /// New data blocks that the plan can hold.
    capacity: usize,
    limits: Limits,
    mark: Mark,
    /// Images, mapping leaves and bitmap blocks before the operation.
    before: (usize, usize, usize),
    /// Where the last run ended.
    goal: u64,
    changed: bool,
}

fn records<E>(limit: usize, needed: usize) -> FileError<E> {
    PlanError::Resource(ResourceError {
        resource: Resource::Records,
        limit: limit as u64,
        needed: needed as u64,
    })
    .into()
}

/// Item `index` of the place. The pages are those of the walk to it.
fn item_at<'x>(
    work: &'x Workspace,
    record: &'x InodeRecord,
    horizon: u64,
    place: &Place,
    index: usize,
    context: &Context,
) -> Option<ItemRef<'x>> {
    match place.path.leaf() {
        Some(leaf) => {
            let page = &work.paths[1][place.path.depth - 1];
            Extents::item(page, &leaf.envelope, index, context)
        }
        None => inline_of(record, horizon, context)
            .ok()?
            .item(index, context),
    }
}

/// Hold the blocks of a file against its mapping, as far as a recount goes.
fn recount_file<D: ReadBlocks>(
    view: &mut View<'_, D>,
    number: u64,
    work: &mut Workspace,
) -> Result<Judged<()>, NameError<D::Error>> {
    let record = match live_file(view, number, &mut work.near)? {
        Ok(record) => record,
        Err(error) => return Ok(Err(error)),
    };
    let FileMap::Tree(root) = extent_root(&record).map_err(ViewError::Structure)? else {
        // The record itself has been compared with its items.
        return Ok(Ok(()));
    };
    let mut mapped = 0;
    let (blocks, all) = recount(view, &root, &mut work.paths[0], |item| {
        mapped += u64::from(item.item().blocks);
    })?;
    let agree = agrees(record.blocks, mapped + blocks, all);
    Ok(agree.map_err(|p| record_error(Field::Blocks, p)))
}

impl<'a, 's, D, P, Q, S> Job<'_, '_, 'a, 's, '_, '_, '_, D, P, Q, S>
where
    D: ReadBlocks,
    P: Pages + ?Sized,
    Q: Pages + ?Sized,
    S: Pages + ?Sized,
{
    fn integrity(&self) -> bool {
        self.context.features.integrity()
    }

    fn root(&self) -> Option<Root<Extents>> {
        let Ok(FileMap::Tree(root)) = extent_root(&self.record) else {
            return None;
        };
        Some(if self.changed {
            root.moved(root.address(), root.level())
        } else {
            root
        })
    }

    fn item(&self, place: &Place, index: usize) -> Option<ItemRef<'_>> {
        let horizon = self.e.plan.sequence();
        item_at(
            self.e.work,
            &self.record,
            horizon,
            place,
            index,
            &self.context,
        )
    }

    /// Find block `at`. A covering item can lie in an earlier leaf than the one
    /// where `at` belongs, because a separator can lie below the first key of
    /// its leaf.
    fn locate(&mut self, at: u64) -> Outcome<Place, D> {
        let Some(root) = self.root() else {
            return Ok(self.locate_inline(at));
        };
        let walk = |e: &mut Editor<'_, '_, '_, '_, '_, D, P, Q>, key| {
            e.look(|view, work| descend(view, &root, key, &mut work.paths[1]))
        };
        let mut path = walk(&mut self.e, at)?;
        let mut after = 0;
        let first = path.leaf().is_some_and(|l| !l.exact && l.index == 0);
        if first && (0..path.depth).any(|i| path.stop(i).is_some_and(|s| s.index > 0)) {
            let found = self
                .e
                .look(|view, work| item_before(view, &root, at, &mut work.near))?;
            if let Some(item) = found.filter(|i| i.end() > at) {
                // This path ends at the item, not after it.
                path = walk(&mut self.e, item.logical)?;
                after = 1;
            }
        }
        let Some(leaf) = path.leaf() else {
            return Err(PlanError::Stale.into());
        };
        let mut place = Place {
            path,
            count: leaf.count(),
            index: leaf.index + after,
            item: None,
            end: 0,
            high: leaf.high().unwrap_or(MAX_LOGICAL).min(MAX_LOGICAL),
        };
        self.settle(&mut place, at);
        Ok(place)
    }

    fn locate_inline(&self, at: u64) -> Place {
        let mut place = Place {
            path: Path::EMPTY,
            count: 0,
            index: 0,
            item: None,
            end: 0,
            high: MAX_LOGICAL,
        };
        if self.record.data_format == fork::EXTENTS {
            let items = inline_of(&self.record, self.e.plan.sequence(), &self.context);
            place.count = items.map_or(0, |i| i.len());
        }
        let below = |i| self.item(&place, i).is_some_and(|x| x.item().logical < at);
        place.index = (0..place.count).take_while(|i| below(*i)).count();
        self.settle(&mut place, at);
        place
    }

    /// `index` is the first item at or after `at`. See whether it or the one
    /// before maps the block.
    fn settle(&self, place: &mut Place, at: u64) {
        let get = |i: usize| self.item(place, i).map(|x| *x.item());
        let next = get(place.index);
        let before = place.index.checked_sub(1).and_then(get);
        if let Some(item) = next.filter(|i| i.logical == at) {
            (place.item, place.end) = (Some(item), item.end());
        } else if let Some(item) = before.filter(|i| i.end() > at) {
            (place.item, place.end) = (Some(item), item.end());
            place.index -= 1;
        } else {
            place.end = next.map_or(place.high, |i| i.logical);
        }
    }

    /// Whether the budget of the chunk holds one more step along this path, and
    /// the inode leaf at the end. `more` bitmap blocks come on top.
    ///
    /// A step that grows the leaf changes the path, splits each block of it and
    /// adds a root. One that shrinks it changes the path and one neighbor on
    /// each level, and frees some of them. Each new or freed block can have a
    /// bitmap block of its own, and so can the file's old and new run.
    fn has_room(&self, depth: usize, more: usize) -> bool {
        if self.limits.operation == Operation::TruncateStep {
            // Counted before the first step.
            return true;
        }
        let (images, leaves, bitmaps) = self.before;
        let grow = (2 * depth + 1, depth + 1);
        let shrink = (2 * depth, most_released(depth.saturating_sub(1) as u8));
        let blocks = (grow.0 + grow.1).max(shrink.0 + shrink.1);
        let bits = grow.1.max(shrink.1) + 2 + more;
        let used = self.e.plan.images().saturating_sub(images);
        let limit = usize::from(self.limits.operation.images());
        let (now_leaves, now_bitmaps) = self.e.plan.tally();
        used + blocks + 2 + more < limit
            && now_leaves.saturating_sub(leaves) + 2 <= self.limits.leaves
            && now_bitmaps.saturating_sub(bitmaps) + bits <= self.limits.bitmaps
    }

    /// Whether the plan's tables hold what a step can add: released extents of
    /// the file and of its tree, runs and conversions.
    fn check_tables(&self, extents: usize, runs: usize) -> Outcome<(), D> {
        let level = self.root().map_or(0, |r| r.level());
        // A root can grow by one level and give way in the same step.
        let released = extents + most_released((level + 1).min(7));
        let slots = self.e.plan.release_slots();
        if released > slots {
            return Err(records(slots, released));
        }
        let runs = runs + MAX_HEIGHT;
        let slots = self.e.ledger.run_slots();
        if runs > slots {
            return Err(records(slots, runs));
        }
        Ok(())
    }

    fn claim(&self, place: &Place, item: &Item) -> ExtentClaim {
        let owner = (self.record.number, self.record.generation);
        let staged = place.path.leaf().is_some_and(|l| l.is_staged());
        ExtentClaim::of(
            self.e.plan.stamp(),
            owner,
            self.root().as_ref(),
            staged,
            item,
        )
    }

    fn release(&mut self, place: &Place, item: &Item) -> Outcome<(), D> {
        let claim = self.claim(place, item);
        let Editor {
            device,
            writer,
            ledger,
            plan,
            ..
        } = &mut self.e;
        ledger.release(&mut **device, *writer, plan, Evidence::Extent(&claim))?;
        Ok(())
    }

    /// Take up to `most` blocks in one run, as many as there are.
    fn obtain(&mut self, most: u32, purpose: Purpose, goal: u64) -> Outcome<Allocation, D> {
        // A run cannot be longer than one bitmap block.
        let mut most = most.min(BITS as u32);
        // What an earlier run has left of its promise comes first.
        let spare = self.e.plan.spare(&self.mark, purpose);
        loop {
            let more = u64::from(most).saturating_sub(spare) as u32;
            let need = Need::images(0).with(purpose, more);
            match self.e.promise(&need) {
                Ok(()) => break,
                Err(
                    error @ PlanError::NoSpace {
                        free,
                        promised,
                        withheld,
                        ..
                    },
                ) => {
                    let left = free.saturating_sub(promised.saturating_add(withheld));
                    if left + spare == 0 || left >= u64::from(more) {
                        return Err(error.into());
                    }
                    most = (left + spare) as u32;
                }
                Err(PlanError::Budget { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let mut request = Request {
            goal,
            blocks: most,
            least: 1,
            purpose,
            content: Content::Data,
        };
        loop {
            match self.e.choose(&request) {
                Ok(run) => return Ok(run),
                Err(PlanError::Budget { resume }) => request.goal = resume,
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Where a new block of the file should lie.
    fn near(&self, place: &Place) -> u64 {
        if self.goal != 0 {
            return self.goal;
        }
        let before = match place.item {
            Some(item) => Some(item.physical),
            None => place
                .index
                .checked_sub(1)
                .and_then(|i| self.item(place, i))
                .map(|i| i.item().physical + u64::from(i.item().blocks)),
        };
        before.unwrap_or_else(|| self.near_tree(place))
    }

    fn near_tree(&self, place: &Place) -> u64 {
        let root = self.e.plan.anchor().inode_root;
        place.path.leaf().map_or(root, |l| l.envelope.address)
    }

    /// Put into `parts` what replaces `a..b`: the rest of the `gone` items, and
    /// `new` between them. Returns the items to replace. In a leaf a neighbor
    /// that can join is one of them. In the inode all items are.
    fn compose(
        &mut self,
        place: &Place,
        gone: Range<usize>,
        (a, b): (u64, u64),
        new: Option<Item>,
    ) -> Range<usize> {
        let integrity = self.integrity();
        let horizon = self.e.plan.sequence();
        let Self {
            e,
            parts,
            record,
            context,
            ..
        } = self;
        let get = |i| item_at(e.work, record, horizon, place, i, context);
        let whole = |parts: &mut Parts, i: usize| {
            if let Some(item) = get(i) {
                parts.push_part(&item, item.item().logical, item.item().end(), integrity);
            }
        };
        let inline = place.path.depth == 0;
        parts.count = 0;
        let mut skip = gone.clone();
        if inline {
            (0..gone.start).for_each(|i| whole(parts, i));
            skip = 0..place.count;
        }
        let first = get(gone.start).filter(|i| !gone.is_empty() && i.item().logical < a);
        if let (false, None, Some(new), Some(i)) = (inline, &first, &new, gone.start.checked_sub(1))
            && get(i).is_some_and(|x| x.item().join(new, integrity).is_some())
        {
            whole(parts, i);
            skip.start = i;
        }
        if let Some(item) = first {
            parts.push_part(&item, item.item().logical, a, integrity);
        }
        if let Some(new) = &new {
            parts.push_new(new, integrity);
        }
        let last = gone.end.checked_sub(1).filter(|_| !gone.is_empty());
        let last = last.and_then(get).filter(|i| i.item().end() > b);
        if let Some(item) = &last {
            parts.push_part(item, b, item.item().end(), integrity);
        } else if let (false, true, Some(next)) = (inline, new.is_some(), get(gone.end))
            && let Some(own) = parts.last()
            && own.join(next.item(), integrity).is_some()
        {
            whole(parts, gone.end);
            skip.end = gone.end + 1;
        }
        if inline {
            (gone.end..place.count).for_each(|i| whole(parts, i));
        }
        skip
    }

    /// New tree blocks that [`Self::replace`] takes.
    fn measure(&self, place: &Place, skip: &Range<usize>) -> Outcome<usize, D> {
        let integrity = self.integrity();
        let Some(root) = self.root() else {
            let fits = self.parts.inline_bytes(integrity).is_some();
            return Ok(usize::from(!fits));
        };
        let adds = self.parts.adds(integrity);
        let adds = &adds[..self.parts.count];
        match self
            .e
            .measure_splice(1, &root, &place.path, skip.clone(), adds)
        {
            (_, true) => Err(NameError::Height.into()),
            (fresh, false) => Ok(fresh),
        }
    }

    fn supply(&mut self, fresh: usize, goal: u64) -> Outcome<Pool, D> {
        let need = Need::images(0).with(Purpose::TreeGrowth, fresh as u32);
        loop {
            match self.e.promise(&need) {
                Ok(()) => break,
                Err(PlanError::Budget { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(self.e.supply(fresh, goal, Purpose::TreeGrowth)?)
    }

    /// Change the blocks charged to the inode. The record was compared with its
    /// mapping as far as that goes without a scan, so less than nothing is
    /// damage that only the tree can show.
    fn charge(&mut self, added: u64, removed: u64) -> Outcome<(), D> {
        let blocks = self.record.blocks.checked_add(added);
        if let Some(blocks) = blocks.and_then(|b| b.checked_sub(removed)) {
            self.record.blocks = blocks;
            return Ok(());
        }
        let problem = Problem::Range {
            min: removed,
            max: u64::MAX,
            actual: self.record.blocks,
        };
        let number = self.record.number;
        let error = record_error(Field::Blocks, problem);
        Err(self
            .e
            .damaged(error, |view, work| recount_file(view, number, work))
            .into())
    }

    /// Put `parts` in the place of the items `skip`, and choose the smallest
    /// form that holds the mapping.
    fn replace(&mut self, place: &Place, skip: Range<usize>, pool: &mut Pool) -> Outcome<(), D> {
        let integrity = self.integrity();
        let Some(root) = self.root() else {
            self.changed = true;
            if let Some(bytes) = self.parts.inline_bytes(integrity) {
                self.parts.put(&mut self.record, bytes, integrity);
                return Ok(());
            }
            let adds = self.parts.adds(integrity);
            let adds = &adds[..self.parts.count];
            let root = Root::<Extents>::empty(owner_of(&self.record));
            let change = self.e.splice(1, &root, &Path::EMPTY, 0..0, adds, pool)?;
            self.record.set_tree(change.root);
            return self.charge(change.added, 0);
        };
        let left = place.count - skip.len();
        if root.level() == 0 && self.shorten(place, &skip, left) {
            return self.contract(place, &root);
        }
        let adds = self.parts.adds(integrity);
        let adds = &adds[..self.parts.count];
        let change = self.e.splice(1, &root, &place.path, skip, adds, pool)?;
        self.changed = true;
        self.record.set_tree(change.root);
        self.charge(change.added, change.removed)?;
        // A tree that has lost its upper levels can be short enough now.
        let (Some(root), Some((_, 0)), true) = (self.root(), change.root, root.level() > 0) else {
            return Ok(());
        };
        let place = self.locate(0)?;
        self.parts.count = 0;
        if self.shorten(&place, &(0..0), place.count) {
            self.contract(&place, &root)?;
        }
        Ok(())
    }

    /// Whether the inode holds the mapping of a tree with one leaf, which keeps
    /// `left` items besides `parts`. Then `parts` becomes all of them.
    fn shorten(&mut self, place: &Place, skip: &Range<usize>, left: usize) -> bool {
        let integrity = self.integrity();
        if left + self.parts.count > INLINE_ITEMS {
            return false;
        }
        let rest = (0..place.count).filter(|i| !skip.contains(i));
        let bytes: usize = rest
            .clone()
            .filter_map(|i| self.item(place, i))
            .map(|i| INLINE_KEY + i.payload().len())
            .sum();
        let own = self.parts.inline_bytes(integrity);
        if own.is_none_or(|own| own + bytes > FORK) {
            return false;
        }
        // At most two in all, so at most two others of the leaf.
        let horizon = self.e.plan.sequence();
        let Self {
            e,
            parts,
            record,
            context,
            ..
        } = self;
        for i in rest {
            let Some(item) = item_at(e.work, record, horizon, place, i, context) else {
                continue;
            };
            let at = if i < skip.start { i } else { parts.count };
            // A slot after the last one is free, as the count allows two.
            for j in (at..parts.count).rev() {
                parts.items[j + 1] = parts.items[j];
                parts.bodies.copy_within(j..j + 1, j + 1);
            }
            parts.items[at] = *item.item();
            parts.bodies[at][..item.payload().len()].copy_from_slice(item.payload());
            parts.count += 1;
        }
        true
    }

    /// Move the items in `parts` into the inode and give up the only leaf.
    fn contract(&mut self, place: &Place, root: &Root<Extents>) -> Outcome<(), D> {
        let integrity = self.integrity();
        self.e.retire_leaf(1, root, &place.path)?;
        self.changed = true;
        let bytes = self.parts.inline_bytes(integrity).unwrap_or(0);
        self.parts.put(&mut self.record, bytes, integrity);
        self.charge(0, 1)
    }

    /// Do the changes of a step. If one fails, the plan is of no use.
    fn commit_step(&mut self, change: impl FnOnce(&mut Self) -> Outcome<(), D>) -> Outcome<(), D> {
        let result = change(self);
        if result.is_err() {
            self.e.plan.spoil();
        }
        result
    }

    /// Run the part of a step that can be refused, and undo it then.
    fn try_step<T>(&mut self, check: impl FnOnce(&mut Self) -> Outcome<T, D>) -> Outcome<T, D> {
        let mark = self.e.ledger.mark(self.e.plan);
        let result = check(self);
        if result.is_err() {
            self.e.ledger.rewind(self.e.writer, self.e.plan, &mark);
        }
        result
    }

    /// An item that goes on past the end of its leaf's keys becomes two. The
    /// second part belongs into the next leaf. This writer makes no such item,
    /// but the format allows it.
    fn cut(&mut self, place: &Place, item: &Item) -> Outcome<(), D> {
        let integrity = self.integrity();
        let Some(root) = self.root() else {
            return Ok(());
        };
        let high = place.high;
        // Nothing may lie where the second part goes.
        self.e.look(|view, work| {
            let mut cursor = Cursor::seek(view, &root, item.logical, &mut work.paths[0])?;
            cursor.take(view, 2, |_| ())
        })?;
        let (second, mut pool) = self.try_step(|job| {
            job.parts.count = 0;
            let horizon = job.e.plan.sequence();
            let stored = item_at(
                job.e.work,
                &job.record,
                horizon,
                place,
                place.index,
                &job.context,
            );
            if let Some(stored) = stored {
                job.parts
                    .push_part(&stored, item.logical, item.end(), integrity);
                job.parts.halve(high, integrity);
            }
            let length = job.parts.body(1, integrity).len();
            let second = job.e.prepare(0, Some(&root), high, length)?;
            let pool = job.supply(second.fresh, job.near_tree(place))?;
            Ok((second, pool))
        })?;
        let index = place.index;
        self.commit_step(|job| {
            let [first, rest, ..] = job.parts.adds(integrity);
            let (path, skip) = (&place.path, index..index + 1);
            job.e
                .grow(1, &root, path, skip, &[first], &mut Pool::default())?;
            let change = job.e.insert(0, &root, &second, high, rest.1, &mut pool)?;
            job.changed = true;
            job.record.set_tree(change.root);
            job.charge(change.added, 0)
        })
    }

    /// Fill `a..b`, or a part of it from `a` on that is alike.
    fn fill(&mut self, a: u64, b: u64, fill: Fill<'_>) -> Outcome<Step, D> {
        let place = self.locate(a)?;
        let sequence = self.e.plan.sequence();
        let end = place.end.min(b);
        let stays = match fill {
            Fill::Data { .. } => false,
            Fill::Clear => place.item.is_some_and(|i| i.state == State::Unwritten),
            Fill::Reserve => place.item.is_some(),
        };
        if stays {
            return Ok(Step::Done(end));
        }
        if !self.has_room(place.path.depth.max(1), 0) {
            return Ok(Step::Full);
        }
        self.check_tables(1, 1)?;
        if let Some(item) = place.item.filter(|i| i.end() > place.high) {
            self.cut(&place, &item)?;
            return Ok(Step::Done(a));
        }
        let data = matches!(fill, Fill::Data { .. });
        let cap = if data && self.integrity() {
            MAX_DIGEST_BLOCKS
        } else {
            MAX_ITEM_BLOCKS
        };
        let mut blocks = (end - a).min(cap.into()) as u32;
        let old = place.item.map(|i| {
            let offset = (a - i.logical) as u32;
            i.part(offset, i.blocks - offset)
        });
        // Blocks that this plan has written or allocated change in place.
        let own = |i: &Item| i.data_generation == sequence;
        let rewrites = old.as_ref().is_some_and(own);
        match (old, data) {
            (Some(_), true) if rewrites => return self.rewrite(&place, a, blocks, fill),
            (Some(_), false) if rewrites => return self.forget(&place, a, blocks),
            _ => {}
        }
        if data {
            let free = self.data.free().min(self.capacity - self.data.len());
            if free == 0 {
                let error = ResourceError {
                    resource: Resource::Pages,
                    limit: self.capacity as u64,
                    needed: self.capacity as u64 + 1,
                };
                return Err(PlanError::Resource(error).into());
            }
            blocks = blocks.min(free as u32);
        }
        let converts = old.is_some_and(|i| i.state == State::Unwritten);
        if let Some(item) = &old
            && !converts
        {
            // The old blocks of one step lie in one bitmap block.
            blocks = blocks.min(self.to_boundary(item.physical));
        }

        let (new, skip, mut pool) = self.try_step(|job| {
            let (physical, allocated) = match old {
                Some(item) if converts => {
                    if data {
                        blocks = job.reserve_pages(blocks)?;
                    }
                    job.convert(&place, &item.part(0, blocks))?;
                    (item.physical, item.allocation_generation)
                }
                _ => {
                    let purpose = match old {
                        Some(_) => Purpose::Overwrite,
                        None => Purpose::Ordinary,
                    };
                    if data {
                        blocks = job.reserve_pages(blocks)?;
                    }
                    let run = job.obtain(blocks, purpose, job.near(&place))?;
                    blocks = run.blocks();
                    if let Some(item) = &old {
                        job.release(&place, &item.part(0, blocks))?;
                    }
                    (run.start(), sequence)
                }
            };
            let new = Item {
                logical: a,
                physical,
                blocks,
                state: if data {
                    State::Written
                } else {
                    State::Unwritten
                },
                allocation_generation: allocated,
                data_generation: if data { sequence } else { 0 },
            };
            if let Fill::Data { start, end, bytes } = fill {
                job.contents(&place, &new, (start, end), bytes)?;
            }
            let gone = place.index..place.index + usize::from(old.is_some());
            let skip = job.compose(&place, gone, (a, new.end()), Some(new));
            let fresh = job.measure(&place, &skip)?;
            let pool = job.supply(fresh, job.near_tree(&place))?;
            Ok((new, skip, pool))
        })?;
        self.commit_step(|job| {
            if data {
                (0..new.blocks).for_each(|j| job.data.adopt(new.physical + u64::from(j)));
            }
            if old.is_none() {
                job.charge(new.blocks.into(), 0)?;
            }
            job.replace(&place, skip, &mut pool)
        })?;
        if !converts {
            self.goal = new.physical + u64::from(new.blocks);
        }
        Ok(Step::Done(new.end()))
    }

    /// Blocks from `physical` to the end of its bitmap block.
    fn to_boundary(&self, physical: u64) -> u32 {
        (BITS - (physical - self.context.group.start()) % BITS) as u32
    }

    /// Pages for up to `blocks` new blocks, one at least.
    fn reserve_pages(&mut self, blocks: u32) -> Outcome<u32, D> {
        let mut blocks = blocks;
        while !self.data.reserve(blocks as usize) {
            if blocks == 1 {
                let error = ResourceError {
                    resource: Resource::Pages,
                    limit: self.data.len() as u64,
                    needed: self.data.len() as u64 + 1,
                };
                return Err(PlanError::Resource(error).into());
            }
            blocks /= 2;
        }
        Ok(blocks)
    }

    /// Allow data for unwritten blocks. Those of an earlier transaction need
    /// evidence, which the plan keeps when they are written, zeroed and
    /// written again. The plan's own blocks are allowed anyway.
    fn convert(&mut self, place: &Place, item: &Item) -> Outcome<(), D> {
        let end = item.physical + u64::from(item.blocks);
        let known = |c: &(u64, u32)| c.0 <= item.physical && end <= c.0 + u64::from(c.1);
        let own = item.allocation_generation == self.e.plan.sequence();
        if own || self.e.plan.converted().iter().any(known) {
            return Ok(());
        }
        let slots = self.e.plan.conversion_slots();
        if slots == 0 {
            return Err(records(0, 1));
        }
        let claim = self.claim(place, item);
        let Editor {
            device,
            writer,
            ledger,
            plan,
            ..
        } = &mut self.e;
        ledger.convert(&mut **device, *writer, plan, &claim)?;
        Ok(())
    }

    /// Prepare the pages of `new` and its digests. What the range `start..end`
    /// of the file does not cover comes from the old block, up to the old size.
    fn contents(
        &mut self,
        place: &Place,
        new: &Item,
        (start, end): (u64, u64),
        bytes: Option<&[u8]>,
    ) -> Outcome<(), D> {
        let size = self.record.size;
        let owner = (self.record.number, self.record.generation);
        for j in 0..new.blocks {
            let from = (new.logical + u64::from(j)) * BLOCK;
            let keeps = (from < start && from < size) || end < (from + BLOCK).min(size);
            let old = place.item.filter(|i| keeps && i.state == State::Written);
            let page = self.data.spare(j as usize);
            let page = page.ok_or(PlanError::Data {
                block: new.physical,
            })?;
            page.fill(0);
            if let Some(item) = old {
                let k = (new.logical - item.logical) as u32 + j;
                let horizon = self.e.plan.sequence();
                let (record, context) = (&self.record, &self.context);
                self.e.look(|view, work| {
                    let item = item_at(work, record, horizon, place, place.index, context);
                    let item = item.ok_or(PlanError::Stale)?;
                    load(view, None::<&FileData<'_, S>>, owner, &item, k, page)
                })?;
            }
            overlay(page, from, size, (start, end), bytes);
            self.digest(new, j, None);
        }
        Ok(())
    }

    /// The digest of block `j` of the new item, whose page is spare or already
    /// staged at `block`.
    fn digest(&mut self, new: &Item, j: u32, block: Option<u64>) {
        if !self.integrity() {
            return;
        }
        let (inode, generation) = (self.record.number, self.record.generation);
        let binding = Binding::for_item(&self.context, inode, generation, new, j);
        let page = match block {
            Some(block) => self.data.get(block),
            None => self.data.spare(j as usize).map(|p| &*p),
        };
        if let (Some(binding), Some(page)) = (binding, page) {
            let at = DIGEST * j as usize;
            let digest = binding.digest(page).to_le_bytes();
            self.parts.digests[at..at + DIGEST].copy_from_slice(&digest);
        }
    }

    /// Change blocks that this plan has already written. Their pages are still
    /// in memory, so they stay where they are.
    fn rewrite(&mut self, place: &Place, a: u64, blocks: u32, fill: Fill<'_>) -> Outcome<Step, D> {
        let Fill::Data { start, end, bytes } = fill else {
            return Ok(Step::Full);
        };
        let Some(item) = place.item else {
            return Ok(Step::Full);
        };
        let new = item.part((a - item.logical) as u32, blocks);
        let blocks = new.physical..new.physical + u64::from(new.blocks);
        if let Some(block) = blocks.clone().find(|b| self.data.get(*b).is_none()) {
            return Err(PlanError::Data { block }.into());
        }
        let size = self.record.size;
        self.commit_step(|job| {
            for (j, block) in (0..).zip(blocks) {
                if let Some(page) = job.data.get_mut(block) {
                    let from = (a + u64::from(j)) * BLOCK;
                    overlay(page, from, size, (start, end), bytes);
                }
                job.digest(&new, j, Some(block));
            }
            let gone = place.index..place.index + 1;
            let skip = job.compose(place, gone, (a, new.end()), Some(new));
            // The item has its old length again, or joins a neighbor.
            job.replace(place, skip, &mut Pool::default())
        })?;
        Ok(Step::Done(new.end()))
    }

    /// Take the contents of blocks back that this plan has written. They stay
    /// allocated.
    fn forget(&mut self, place: &Place, a: u64, blocks: u32) -> Outcome<Step, D> {
        let Some(item) = place.item else {
            return Ok(Step::Full);
        };
        let new = Item {
            state: State::Unwritten,
            data_generation: 0,
            ..item.part((a - item.logical) as u32, blocks)
        };
        let (skip, mut pool) = self.try_step(|job| {
            let gone = place.index..place.index + 1;
            let skip = job.compose(place, gone, (a, new.end()), Some(new));
            let fresh = job.measure(place, &skip)?;
            let pool = job.supply(fresh, job.near_tree(place))?;
            Ok((skip, pool))
        })?;
        self.commit_step(|job| {
            job.data.remove(new.physical, new.blocks);
            job.replace(place, skip, &mut pool)
        })?;
        Ok(Step::Done(new.end()))
    }

    /// Free `a..b`, or the part of it from `a` on that one leaf maps and the
    /// budget allows.
    fn free(&mut self, a: u64, b: u64) -> Outcome<Step, D> {
        let place = self.locate(a)?;
        let depth = place.path.depth;
        if place.item.is_none() && (place.index >= place.count || place.end >= b) {
            return Ok(Step::Done(place.end.min(b)));
        }
        if !self.has_room(depth.max(1), 0) {
            return Ok(Step::Full);
        }
        self.check_tables(1, 1)?;
        let sequence = self.e.plan.sequence();
        // The items to free, and where the last one is cut.
        let mut stop = a;
        let mut last = place.index;
        let mut blocks = 0;
        let mut runs = 0;
        let mut crossing = None;
        let part = |item: &Item, stop: u64| {
            let from = item.logical.max(a);
            item.part((from - item.logical) as u32, (stop - from) as u32)
        };
        let result = self.try_step(|job| {
            for i in place.index..place.count {
                let item = job.item(&place, i).map(|i| *i.item());
                let Some(item) = item.filter(|i| i.logical < b) else {
                    break;
                };
                if item.end() > place.high && b >= place.high {
                    crossing = Some(item);
                    break;
                }
                let own = part(&item, item.end().min(b));
                let blocks_here = own.blocks.min(job.to_boundary(own.physical));
                let own = own.part(0, blocks_here);
                if own.allocation_generation == sequence {
                    runs += 1;
                }
                if i > place.index {
                    // The first one has been checked. Each more takes a slot,
                    // and a bitmap block if it is another one.
                    let k = (own.physical - job.context.group.start()) / BITS;
                    let new = usize::from(!job.e.plan.has_bitmap(k, &job.context));
                    if !job.has_room(depth.max(1), new) || job.check_tables(1, runs + 1).is_err() {
                        break;
                    }
                }
                if own.allocation_generation != sequence {
                    job.release(&place, &own)?;
                }
                blocks += u64::from(own.blocks);
                (last, stop) = (i + 1, own.end());
                if own.end() < item.end().min(b) {
                    break;
                }
            }
            if blocks == 0 {
                return Ok(None);
            }
            let skip = job.compose(&place, place.index..last, (a, stop), None);
            let fresh = job.measure(&place, &skip)?;
            let pool = job.supply(fresh, job.near_tree(&place))?;
            Ok(Some((skip, pool)))
        })?;
        let Some((skip, mut pool)) = result else {
            let Some(item) = crossing else {
                return Ok(Step::Full);
            };
            let place = Place {
                index: place.count - 1,
                ..place
            };
            self.cut(&place, &item)?;
            return Ok(Step::Done(a));
        };
        self.commit_step(|job| {
            for i in place.index..last {
                let Some(item) = job.item(&place, i).map(|i| *i.item()) else {
                    continue;
                };
                let own = part(&item, item.end().min(stop));
                if own.data_generation == sequence {
                    job.data.remove(own.physical, own.blocks);
                }
                if own.allocation_generation == sequence {
                    job.e
                        .ledger
                        .cancel(job.e.writer, job.e.plan, own.physical, own.blocks)?;
                }
            }
            job.charge(0, blocks)?;
            job.replace(&place, skip, &mut pool)
        })?;
        Ok(Step::Done(stop))
    }

    /// Before the file grows past a partial last block, the rest of that block
    /// has to be zero. A truncate leaves the old bytes there. Holes and
    /// unwritten blocks have none.
    fn clear_tail(&mut self) -> Outcome<(), D> {
        let size = self.record.size;
        if size.is_multiple_of(BLOCK) {
            return Ok(());
        }
        let at = size / BLOCK;
        let fill = Fill::Data {
            start: size,
            end: size,
            bytes: None,
        };
        loop {
            let place = self.locate(at)?;
            if place.item.is_none_or(|i| i.state != State::Written) {
                return Ok(());
            }
            match self.fill(at, at + 1, fill)? {
                Step::Done(done) if done == at => {}
                Step::Done(_) => return Ok(()),
                // The first step of a chunk always has room.
                Step::Full => {
                    return Err(PlanError::Images {
                        needed: self.e.plan.images() + 1,
                        limit: self.e.plan.limit(),
                    }
                    .into());
                }
            }
        }
    }

    /// Promise the images of the operation.
    fn begin(&mut self, limits: Limits) -> Outcome<(), D> {
        self.limits = limits;
        self.e.promise(&Need::operation(limits.operation))?;
        Ok(())
    }

    /// How to zero a part of block `at`: write it if it has contents, else
    /// `other`.
    fn edge<'b>(&mut self, at: u64, edges: Edges, other: Fill<'b>) -> Outcome<Fill<'b>, D> {
        let place = self.locate(at)?;
        let written = place.item.is_some_and(|i| i.state == State::Written);
        Ok(if written {
            Fill::Data {
                start: edges.offset,
                end: edges.end,
                bytes: None,
            }
        } else {
            other
        })
    }

    /// Repeat steps from block `a` to `b`. Returns where they ended. Stops at
    /// the first refusal and gives it back with the position.
    fn run(
        &mut self,
        a: u64,
        b: u64,
        mut step: impl FnMut(&mut Self, u64) -> Outcome<Step, D>,
    ) -> (u64, Outcome<(), D>) {
        let mut at = a;
        for _ in 0..STEPS {
            if at >= b {
                break;
            }
            match step(self, at) {
                Ok(Step::Done(next)) => at = next,
                Ok(Step::Full) => break,
                Err(error) => return (at, Err(error)),
            }
        }
        (at, Ok(()))
    }

    /// Count what a truncate to block `cut` changes, before it changes anything.
    /// Returns whether there is something to free. More than one step may do is
    /// refused.
    fn survey(&mut self, cut: u64) -> Outcome<bool, D> {
        let mut count = Survey {
            bitmaps: &mut self.parts.bitmaps,
            used: 0,
            path: [0; MAX_HEIGHT],
            leaves: 0,
            tree: 0,
            extents: 0,
            runs: 0,
            next: 0,
            start: self.context.group.start(),
            sequence: self.e.plan.sequence(),
            cut,
        };
        let context = &self.context;
        let mut level = 0;
        let fits = match extent_root(&self.record).map_err(ViewError::Structure)? {
            FileMap::Tree(root) => {
                level = root.level();
                self.e.look(|view, work| {
                    let mut cursor = Cursor::seek(view, &root, cut, &mut work.paths[0])?;
                    cursor.step_back(view)?;
                    while let Some(item) = cursor.next(view)?.map(|i| *i.item()) {
                        if item.end() <= cut {
                            continue;
                        }
                        let path = cursor.path().map(|b| b.address());
                        if !count.path(path) || !count.item(&item) {
                            return Ok(false);
                        }
                    }
                    Ok::<_, FileError<D::Error>>(true)
                })?
            }
            FileMap::Inline => {
                let items = inline_of(&self.record, count.sequence, context);
                let items = items.map_err(ViewError::Structure)?;
                let mut all = (0..items.len()).filter_map(|i| items.item(i, context));
                all.all(|i| i.item().end() <= cut || count.item(i.item()))
            }
            FileMap::Empty | FileMap::Target => true,
        };
        let Survey {
            used,
            leaves,
            tree,
            extents,
            runs,
            ..
        } = count;
        if !fits {
            return Err(FileError::Steps {
                leaves: leaves as u64,
                bitmaps: used as u64,
            });
        }
        // Each level can also take in a neighbor, which frees one block more.
        let extra = if tree > 0 { usize::from(level) } else { 0 };
        self.check_tables(extents + tree + extra, runs)?;
        Ok(extents + runs > 0)
    }

    /// End an operation that has come to the size `size`. `result` is the
    /// refusal that ended it, which counts only if nothing was `done`. The
    /// record goes into the inode tree if anything has changed. Else the plan is
    /// as it was.
    fn end(
        mut self,
        file: &mut OpenFile,
        done: bool,
        size: u64,
        now: Timestamp,
        result: Outcome<(), D>,
    ) -> Outcome<(), D> {
        if self.e.plan.is_spoiled() {
            file.change();
            return result.and(Err(PlanError::Unfinished.into()));
        }
        let size = if done { size } else { self.record.size };
        if self.changed || size != self.record.size {
            file.change();
            let mut record = self.record;
            record.size = size;
            record.stamp(now, true);
            let stored = self.e.update(record.number, None, |stored| {
                *stored = record;
                Ok(())
            });
            self.e.finish(&self.mark, stored)?;
        } else {
            self.e.ledger.rewind(self.e.writer, self.e.plan, &self.mark);
        }
        if done { Ok(()) } else { result }
    }
}

/// What a truncate will change.
struct Survey<'b> {
    /// Distinct bitmap blocks by index, `used` of them.
    bitmaps: &'b mut [u64; TRUNCATE_BITMAPS],
    used: usize,
    /// The last path.
    path: [u64; MAX_HEIGHT],
    leaves: usize,
    /// Tree blocks.
    tree: usize,
    /// Extents of earlier transactions, neighbors counted once, and of this one.
    extents: usize,
    runs: usize,
    /// The block after the last extent.
    next: u64,
    start: u64,
    sequence: u64,
    cut: u64,
}

impl Survey<'_> {
    fn bits(&mut self, block: u64, blocks: u32) -> bool {
        let first = (block - self.start) / BITS;
        let last = (block - self.start + u64::from(blocks) - 1) / BITS;
        for k in first..=last {
            if self.bitmaps[..self.used].contains(&k) {
                continue;
            }
            if self.used == TRUNCATE_BITMAPS {
                return false;
            }
            self.bitmaps[self.used] = k;
            self.used += 1;
        }
        true
    }

    fn path(&mut self, path: impl Iterator<Item = u64>) -> bool {
        let mut new = false;
        for (at, block) in path.enumerate() {
            new = self.path[at] != block;
            if new {
                self.path[at] = block;
                self.tree += 1;
                if !self.bits(block, 1) {
                    return false;
                }
            }
        }
        self.leaves += usize::from(new);
        self.leaves <= CHUNK_LEAVES
    }

    fn item(&mut self, item: &Item) -> bool {
        let from = item.logical.max(self.cut);
        let part = item.part((from - item.logical) as u32, (item.end() - from) as u32);
        if part.allocation_generation == self.sequence {
            self.runs += 1;
        } else {
            self.extents += usize::from(self.next != part.physical);
            self.next = part.physical + u64::from(part.blocks);
        }
        self.bits(part.physical, part.blocks)
    }
}

/// Put bytes `start..end` of a file over the block that begins at `from`, and
/// zeros over what lies past `size`.
fn overlay(page: &mut Block, from: u64, size: u64, (start, end): (u64, u64), bytes: Option<&[u8]>) {
    let inside = |at: u64| at.saturating_sub(from).min(BLOCK) as usize;
    page[inside(size)..].fill(0);
    let (first, last) = (inside(start), inside(end));
    if first >= last {
        return;
    }
    let to = &mut page[first..last];
    match bytes {
        Some(bytes) => {
            let skip = (from + first as u64 - start) as usize;
            to.copy_from_slice(&bytes[skip..skip + last - first]);
        }
        None => to.fill(0),
    }
}

impl<'a, 's, 'l, 'd, D, P, S> Files<'_, 'a, 's, 'l, 'd, D, P, S>
where
    D: ReadBlocks,
    P: Pages + ?Sized,
    S: Pages + ?Sized,
{
    /// Read the file from `offset` on into `out`, see [`read`]. With a plan, the
    /// answer includes what the plan has changed.
    pub fn read<Q: Pages + ?Sized>(
        &mut self,
        plan: Option<&Plan<'_, Q>>,
        file: &OpenFile,
        offset: u64,
        out: &mut [u8],
    ) -> Outcome<usize, D> {
        let staged = plan.is_some_and(|p| self.data.is_of(&p.key()));
        let staged = staged.then_some(&*self.data);
        let mut view = match plan {
            Some(plan) => plan.view(&mut *self.device, self.writer)?,
            None => View::new(&mut *self.device, self.writer),
        };
        let result = read(
            &mut view,
            staged,
            file.id(),
            offset,
            out,
            &mut self.work.tree,
        );
        self.counts.add(&view.counts);
        result
    }

    /// Ask for the mapping of the file, see [`map`]. With a plan, the answer
    /// includes what the plan has changed.
    pub fn map<Q: Pages + ?Sized>(
        &mut self,
        plan: Option<&Plan<'_, Q>>,
        file: &OpenFile,
        offset: u64,
        length: u64,
        intent: Intent,
    ) -> Outcome<Mapping, D> {
        let mut view = match plan {
            Some(plan) => plan.view(&mut *self.device, self.writer)?,
            None => View::new(&mut *self.device, self.writer),
        };
        let result = map(&mut view, file, offset, length, intent, &mut self.work.tree);
        self.counts.add(&view.counts);
        result
    }

    fn start<'j, 'p, Q: Pages + ?Sized>(
        &'j mut self,
        plan: &'j mut Plan<'p, Q>,
        id: &OpenFile,
        now: Timestamp,
    ) -> Outcome<Job<'j, 'j, 'a, 's, 'l, 'p, 'd, D, P, Q, S>, D> {
        if !check_time(now) {
            return Err(NameError::Attributes.into());
        }
        self.ledger.ready(self.writer, plan)?;
        self.data.bind(plan.key());
        let most = match self.order {
            CommitOrder::DataCheck => usize::from(MAX_DATA_CHECK),
            CommitOrder::TwoFlush => MAX_DATA,
        };
        let capacity = most.min(self.data.capacity());
        let context = *self.writer.context();
        let mark = self.ledger.mark(plan);
        let (leaves, bitmaps) = plan.tally();
        let before = (plan.images(), leaves, bitmaps);
        let FileWork { tree, parts } = &mut *self.work;
        let mut e = Editor {
            device: &mut *self.device,
            writer: self.writer,
            ledger: &mut *self.ledger,
            plan,
            work: tree,
            counts: &mut self.counts,
        };
        let record = e.look(|view, work| file(view, id.id(), &mut work.near))?;
        Ok(Job {
            e,
            data: &mut *self.data,
            parts,
            context,
            record,
            capacity,
            limits: RECORD,
            mark,
            before,
            goal: 0,
            changed: false,
        })
    }

    /// Write `bytes` at `offset`. Returns how many of them this chunk holds, at
    /// least one unless `bytes` is empty. A write past the end leaves a hole.
    pub fn write<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        file: &mut OpenFile,
        offset: u64,
        bytes: &[u8],
        now: Timestamp,
    ) -> Outcome<usize, D> {
        let mut job = self.start(plan, file, now)?;
        if bytes.is_empty() {
            return Ok(0);
        }
        if offset >= MAX_SIZE {
            return Err(FileError::TooLarge);
        }
        let end = offset + (MAX_SIZE - offset).min(bytes.len() as u64);
        let (a, b) = (offset / BLOCK, end.div_ceil(BLOCK));
        let size = job.record.size;
        job.begin(CHUNK)?;
        let fill = Fill::Data {
            start: offset,
            end,
            bytes: Some(bytes),
        };
        let cleared = if a > size / BLOCK {
            job.clear_tail()
        } else {
            Ok(())
        };
        let (at, result) = match cleared {
            Ok(()) => job.run(a, b, |job, at| job.fill(at, b, fill)),
            Err(error) => (a, Err(error)),
        };
        let at = (at * BLOCK).clamp(offset, end);
        job.end(file, at > offset, size.max(at), now, result)?;
        Ok((at - offset) as usize)
    }

    /// Allocate blocks without contents for all holes of the range. Returns the
    /// bytes done. The file grows to the end of what is done unless `keep_size`.
    pub fn preallocate<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        file: &mut OpenFile,
        offset: u64,
        length: u64,
        keep_size: bool,
        now: Timestamp,
    ) -> Outcome<u64, D> {
        let mut job = self.start(plan, file, now)?;
        let end = range_end(offset, length)?;
        let size = job.record.size;
        let (a, b) = (offset / BLOCK, end.div_ceil(BLOCK));
        job.begin(CHUNK)?;
        let cleared = if !keep_size && end > size {
            job.clear_tail()
        } else {
            Ok(())
        };
        let (at, result) = match cleared {
            Ok(()) => job.run(a, b, |job, at| job.fill(at, b, Fill::Reserve)),
            Err(error) => (a, Err(error)),
        };
        let at = at.saturating_mul(BLOCK).clamp(offset, end);
        let new = if keep_size { size } else { size.max(at) };
        job.end(file, at > offset, new, now, result)?;
        Ok(at - offset)
    }

    /// Make the range read as zeros and keep it allocated. Whole blocks lose
    /// their contents, partial ones are written. Returns the bytes done. The file
    /// grows to the end of what is done unless `keep_size`.
    pub fn zero<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        file: &mut OpenFile,
        offset: u64,
        length: u64,
        keep_size: bool,
        now: Timestamp,
    ) -> Outcome<u64, D> {
        let mut job = self.start(plan, file, now)?;
        let end = range_end(offset, length)?;
        let size = job.record.size;
        let (a, b) = (offset / BLOCK, end.div_ceil(BLOCK));
        job.begin(CHUNK)?;
        let cleared = if !keep_size && end > size && a > size / BLOCK {
            job.clear_tail()
        } else {
            Ok(())
        };
        let edges = Edges { offset, end, size };
        let step = |job: &mut Job<'_, '_, 'a, 's, 'l, '_, 'd, D, P, Q, S>, at| {
            if !edges.is_whole(at) {
                let fill = job.edge(at, edges, Fill::Reserve)?;
                return job.fill(at, at + 1, fill);
            }
            job.fill(at, edges.whole_end(), Fill::Clear)
        };
        let (at, result) = match cleared {
            Ok(()) => job.run(a, b, step),
            Err(error) => (a, Err(error)),
        };
        let at = at.saturating_mul(BLOCK).clamp(offset, end);
        let new = if keep_size { size } else { size.max(at) };
        job.end(file, at > offset, new, now, result)?;
        Ok(at - offset)
    }

    /// Free all whole blocks of the range and write zeros into partial ones.
    /// Returns the bytes done. The size stays. A range that reaches the end of
    /// the file also frees its last block.
    pub fn punch<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        file: &mut OpenFile,
        offset: u64,
        length: u64,
        now: Timestamp,
    ) -> Outcome<u64, D> {
        let mut job = self.start(plan, file, now)?;
        let end = range_end(offset, length)?;
        let size = job.record.size;
        let (a, b) = (offset / BLOCK, end.div_ceil(BLOCK));
        job.begin(CHUNK)?;
        let edges = Edges { offset, end, size };
        let (at, result) = job.run(a, b, |job, at| {
            if edges.is_whole(at) {
                return job.free(at, edges.whole_end());
            }
            let place = job.locate(at)?;
            if place.item.is_none_or(|i| i.state != State::Written) {
                return Ok(Step::Done(at + 1));
            }
            let fill = job.edge(at, edges, Fill::Reserve)?;
            job.fill(at, at + 1, fill)
        });
        let at = at.saturating_mul(BLOCK).clamp(offset, end);
        job.end(file, at > offset, size, now, result)?;
        Ok(at - offset)
    }

    /// Set the size. A shorter file gives up all blocks past its end, also those
    /// allocated beyond it before. If one transaction cannot do that, the call
    /// is refused as [`FileError::Steps`] and nothing changes.
    pub fn truncate<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        file: &mut OpenFile,
        size: u64,
        now: Timestamp,
    ) -> Outcome<(), D> {
        let mut job = self.start(plan, file, now)?;
        if size > MAX_SIZE {
            return Err(FileError::TooLarge);
        }
        let old = job.record.size;
        if size > old {
            job.begin(if old.is_multiple_of(BLOCK) {
                RECORD
            } else {
                CHUNK
            })?;
            let result = job.clear_tail();
            return job.end(file, result.is_ok(), size, now, result);
        }
        let cut = size.div_ceil(BLOCK);
        if !job.survey(cut)? {
            job.begin(RECORD)?;
            return job.end(file, true, size, now, Ok(()));
        }
        job.begin(TRUNCATE)?;
        let (at, result) = job.run(cut, MAX_LOGICAL, |job, at| job.free(at, MAX_LOGICAL));
        if at < MAX_LOGICAL && job.changed {
            // The survey has allowed all steps, so only a failed read or damage
            // comes here. A shorter part is no truncate.
            job.e.plan.spoil();
        }
        job.end(file, at == MAX_LOGICAL, size, now, result)
    }
}

/// A byte range and the file size, to tell partial blocks from whole ones.
#[derive(Clone, Copy)]
struct Edges {
    offset: u64,
    end: u64,
    size: u64,
}

impl Edges {
    /// Whether nothing in the block has to stay. What lies past the size does
    /// not count.
    const fn is_whole(self, at: u64) -> bool {
        at * BLOCK >= self.offset && at < self.whole_end()
    }
    /// The end of the blocks that the range covers down to their last byte.
    const fn whole_end(self) -> u64 {
        if self.end >= self.size {
            self.end.div_ceil(BLOCK)
        } else {
            self.end / BLOCK
        }
    }
}

/// The end of a nonempty range.
const fn range_end<E>(offset: u64, length: u64) -> Result<u64, FileError<E>> {
    if length == 0 || offset > MAX_SIZE {
        return Err(FileError::Range);
    }
    if length > MAX_SIZE - offset {
        return Err(FileError::TooLarge);
    }
    Ok(offset + length)
}

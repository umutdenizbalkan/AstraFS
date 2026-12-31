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
//! each chunk, so after a crash a prefix of the chunks is there.
//!
//! [`truncate`] sets the size at once. If it is too much work for one transaction,
//! it frees a first part and leaves an [orphan record](super::reclaim) for the rest
//! ([`Truncated::Pending`]). [`reclaim`] does that rest in later transactions, and
//! removes the inodes that have no name and no use any more. Until then nothing may
//! bring the blocks past the end back into the file, so a call that would come there
//! is refused with [`FileError::Pending`].
//!
//! A chunk is a row of **steps**. A step changes one item, one hole or, when it
//! only frees, the items of one leaf. It first finds and checks everything,
//! takes its blocks, reads what it must keep and counts the new tree blocks.
//! Any refusal up to there undoes the step. Then it changes the staged tree.
//! A failure in that part leaves the plan unfinished, as for names.
//!
//! Some steps only prepare: they clear the rest of the last block before the
//! file grows, or cut an item at the end of its leaf's keys. They change nothing
//! that the caller asked for. So a call that is refused before its first other
//! step undoes them too, and the plan, its data pages and the open file are as
//! before the call. Until then the older images that they change are kept in
//! pages of the operation's own promise. A refused call can succeed when it is
//! repeated after the shortage or the failed read is gone.
//!
//! A call that returns a number of bytes has the effects of a call for exactly
//! these. So the last block is cleared only right before something behind it
//! changes, and an item is cut only before the first other step: a later refusal
//! could not undo either. The refusal that ended a short call is not reported. A
//! call for the rest may meet it again, meet another one or succeed.
//!
//! What a step does with unwritten blocks rests on the committed state, not on
//! the plan's view alone ([`Allocator::convert_extent`]). Blocks of this plan
//! need its own record of the allocation, whatever generation their item has.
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
//! [`reclaim`]: Files::reclaim

use super::{
    alloc::{
        Allocation, Allocator, Content, Mark, Need, Operation, Plan, PlanError, Purpose, Request,
    },
    attributes::AttributeUpdate,
    envelope::{Context, Envelope},
    error::{Error, Field, Problem},
    inode::{FORK, FileType, InodeRecord, MAX_SIZE, Timestamp, fork},
    journal::{
        descriptor::MAX_DATA_CHECK,
        storage::{Pages, Resource, ResourceError},
        writer::{CommitOrder, GroupWriter, MAX_DATA},
    },
    layout::{BITS_PER_BITMAP_BLOCK as BITS, GroupLayout},
    mapping::{
        Binding, DIGEST, INLINE_ITEMS, INLINE_KEY, ITEM_HEADER, Item, ItemRef, MAX_DIGEST_BLOCKS,
        MAX_ITEM_BLOCKS, MAX_LOGICAL, State,
    },
    mutate::{
        Add, Editor, Gone, Memory, Notes, Pool, WORK_PAGES, Walker, Work, Workspace, sealed::Sealed,
    },
    names::{Judged, NameError, agrees, inode, record_error, recount},
    namespace::{check_time, slots_for},
    opens::Opens,
    orphan::{OrphanKind, OrphanRecord},
    query::{
        self, BLOCK, FileData, FileError, Intent, Mapping, OpenFile, load, map, read, sound_file,
        sound_inode, stored_file,
    },
    reclaim::{Reclaimed, Reclaimer, Search},
    tree::{
        Evidence, ExtentClaim, Extents, FileMap, MAX_HEIGHT, Root, Tree, extent_root, inline_of,
        inode_root, item_before, orphan_root, owner_of, settled,
    },
    view::{Counts, View, ViewError},
};
use crate::{Block, ReadBlocks};
use core::ops::{DerefMut, Range};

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

type Bodies = [[u8; BODY]; PARTS];
type Digests = [u8; DIGEST * MAX_DIGEST_BLOCKS as usize];
/// Numbers of bitmap blocks, in bytes so that any page can hold them.
type Bitmaps = [[u8; 8]; TRUNCATE_BITMAPS];

/// Items on their way into a leaf or an inode.
#[derive(Debug)]
struct Parts<'w> {
    items: &'w mut [Item; PARTS],
    bodies: &'w mut Bodies,
    count: usize,
    /// The digests of the new part.
    digests: &'w mut Digests,
    /// The bitmap blocks that a truncate changes. The first `ends` are those of the
    /// tree blocks that go with the orphan and the inode record at the end.
    bitmaps: &'w mut Bitmaps,
    ends: usize,
}

/// All zero, see [`Workspace`].
const NONE: Item = Item {
    logical: 0,
    physical: 0,
    blocks: 0,
    state: State::Written,
    allocation_generation: 0,
    data_generation: 0,
};

/// Pages of the working memory of file operations, one more than for names.
pub const FILE_PAGES: usize = WORK_PAGES + 1;

/// Working memory of file operations, owned by the caller. Its size does not
/// depend on the file or the group.
///
/// Like a [`Workspace`], a value of this type has all pages in it. [`FileSpace`] is the one
/// in pages of the host.
#[derive(Debug)]
pub struct FileWork {
    tree: Workspace,
    items: [Item; PARTS],
    bodies: Bodies,
    digests: Digests,
    bitmaps: Bitmaps,
}

impl FileWork {
    pub const fn new() -> Self {
        // A constant, see `Workspace::new`.
        const {
            Self {
                tree: Workspace::new(),
                items: [NONE; PARTS],
                bodies: [[0; BODY]; PARTS],
                digests: [0; DIGEST * MAX_DIGEST_BLOCKS as usize],
                bitmaps: [[0; 8]; TRUNCATE_BITMAPS],
            }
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

/// What file operations note about the pages of their working memory: less than 2 KiB.
#[derive(Debug)]
pub struct FileNotes {
    tree: Notes,
    items: [Item; PARTS],
}

// A host can have both on its stack.
const _: () = assert!(size_of::<FileNotes>() <= 2048);

impl FileNotes {
    pub const fn new() -> Self {
        Self {
            tree: Notes::new(),
            items: [NONE; PARTS],
        }
    }
}

impl Default for FileNotes {
    fn default() -> Self {
        Self::new()
    }
}

/// A working memory in pages of the host, see [`Work`]. Operations on names take it too.
#[derive(Debug)]
pub struct FileSpace<'w> {
    tree: Work<'w>,
    parts: Parts<'w>,
}

impl<'w> FileSpace<'w> {
    /// Use the first [`FILE_PAGES`] of `pages`. Fewer are refused, before anything is read
    /// or changed.
    pub fn new(pages: &'w mut [Block], notes: &'w mut FileNotes) -> Result<Self, ResourceError> {
        let few = ResourceError {
            resource: Resource::Pages,
            limit: pages.len() as u64,
            needed: FILE_PAGES as u64,
        };
        let (tree, rest) = pages.split_at_mut_checked(WORK_PAGES).ok_or(few)?;
        let page = rest.first_mut().ok_or(few)?;
        Ok(Self {
            parts: Parts::carve(page, &mut notes.items).ok_or(few)?,
            tree: Work::new(tree, &mut notes.tree)?,
        })
    }
}

/// The working memory of file operations: a [`FileWork`], a [`FileSpace`], or something
/// that leads to one.
pub trait FileMemory: Memory {
    fn lend_all(&mut self) -> FileSpace<'_>;
}

impl Sealed for FileWork {}
impl Memory for FileWork {
    fn lend(&mut self) -> Work<'_> {
        self.tree.lend()
    }
}
impl FileMemory for FileWork {
    fn lend_all(&mut self) -> FileSpace<'_> {
        FileSpace {
            tree: self.tree.lend(),
            parts: Parts {
                items: &mut self.items,
                bodies: &mut self.bodies,
                count: 0,
                digests: &mut self.digests,
                bitmaps: &mut self.bitmaps,
                ends: 0,
            },
        }
    }
}

impl Sealed for FileSpace<'_> {}
impl Memory for FileSpace<'_> {
    fn lend(&mut self) -> Work<'_> {
        self.tree.lend()
    }
}
impl FileMemory for FileSpace<'_> {
    fn lend_all(&mut self) -> FileSpace<'_> {
        FileSpace {
            tree: self.tree.lend(),
            parts: Parts {
                items: self.parts.items,
                bodies: self.parts.bodies,
                count: 0,
                digests: self.parts.digests,
                bitmaps: self.parts.bitmaps,
                ends: 0,
            },
        }
    }
}

impl<T: DerefMut<Target: FileMemory>> FileMemory for T {
    fn lend_all(&mut self) -> FileSpace<'_> {
        self.deref_mut().lend_all()
    }
}

impl<'w> Parts<'w> {
    fn carve(page: &'w mut Block, items: &'w mut [Item; PARTS]) -> Option<Self> {
        let (bodies, rest) = page.split_at_mut_checked(size_of::<Bodies>())?;
        let (digests, rest) = rest.split_first_chunk_mut()?;
        Some(Self {
            items,
            bodies: bodies.as_chunks_mut().0.first_chunk_mut()?,
            count: 0,
            digests,
            bitmaps: rest.as_chunks_mut().0.first_chunk_mut()?,
            ends: 0,
        })
    }

    /// Append an item with its digests. It joins the one before if both may be
    /// one item.
    fn push(&mut self, item: &Item, digests: &[u8], integrity: bool) {
        append(
            self.items,
            self.bodies,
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
            self.items,
            self.bodies,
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
        let [from, to, ..] = &mut *self.bodies;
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

    /// The parts, and nothing in the slots after them. What an earlier operation has left
    /// there can be of a volume with other digests, and has no length on this one.
    fn adds(&self, integrity: bool) -> [Add<'_>; PARTS] {
        core::array::from_fn(|i| match self.items[..self.count].get(i) {
            Some(item) => (item.logical, self.body(i, integrity)),
            None => (0, &[][..]),
        })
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
    /// The leaf, the last of `depth` blocks of the walk on side 1. The place is good as long
    /// as nothing walks there again. None for items in the inode.
    leaf: Option<Envelope>,
    depth: usize,
    /// The plan has staged the leaf.
    staged: bool,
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

/// What a step does to the tree, for its worst case. `depth` is that of the
/// path, one at least.
#[derive(Clone, Copy)]
enum Change {
    /// Items of one leaf change. `data` bitmap blocks are not counted yet.
    Items {
        depth: usize,
        data: usize,
    },
    Cut {
        depth: usize,
    },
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
const REMOVE: Limits = Limits {
    operation: Operation::FinalRemoval,
    leaves: 0,
    bitmaps: 0,
};
/// Images that a part of a long truncate keeps for its end: an insertion into the
/// orphan tree of eight levels, the inode leaf and the anchor.
const TRUNCATE_END: usize = 23 + 2;
/// The same for the last part of an inode: the removal of its orphan record, that
/// of its inode record and the anchor.
const REMOVAL_END: usize = 15 + 15 + 1;
const RECORD: Limits = Limits {
    operation: Operation::AttributeChange,
    leaves: 0,
    bitmaps: 0,
};

/// How far a truncate has come. The size is the new one in both cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Truncated {
    Done,
    /// The group has an orphan record for what is left to free. [`Files::reclaim`]
    /// finds it. Wake the worker after the commit.
    Pending,
}

/// What a truncate has to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Amount {
    /// No block to free.
    None,
    /// One transaction can do it.
    Fits,
    Long,
}

type Outcome<T, D> = Result<T, FileError<<D as ReadBlocks>::Error>>;

/// One group with everything that file operations need. Nothing in it grows
/// with a file.
pub struct Files<'n, 'a, 's, 'l, 'd, D, P: Pages + ?Sized, S: Pages + ?Sized, W = FileWork> {
    pub device: &'n mut D,
    pub writer: &'n GroupWriter<'a, 's, P>,
    pub ledger: &'n mut Allocator<'l>,
    pub work: &'n mut W,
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
    parts: Parts<'j>,
    context: Context,
    /// The record with the changes so far. The inode tree gets it at the end.
    record: InodeRecord,
    /// The orphan record of the file, before and after the operation.
    orphan: Option<OrphanRecord>,
    after: Option<OrphanRecord>,
    /// Blocks for a new orphan record.
    spare: Pool,
    /// A truncate or a removal that may end after any item, with the images and the
    /// release slots that its end needs.
    bounded: Option<(usize, usize)>,
    /// New data blocks that the plan can hold.
    capacity: usize,
    limits: Limits,
    mark: Mark,
    /// Only preparing: what happens now changes no byte that the caller asked
    /// for. A refusal before the first step that does so undoes it.
    prepares: bool,
    /// The last block of the file as the preparation changed it, and whether it
    /// is a new one.
    tail: Option<(u64, bool)>,
    /// The call has come past its first block. From here on it cuts no item: what
    /// is done so far is a result, and a cut for more than that could not be
    /// undone.
    advanced: bool,
    /// Steps that the call may still take, whatever they are for.
    steps: usize,
    /// What the last step that was asked for could need at most, with all that the
    /// call had changed: images, mapping leaves and bitmap blocks.
    needs: (usize, usize, usize),
    /// Where the last run ended.
    goal: u64,
    changed: bool,
    /// Attributes that change with the contents, in the same record. Only a truncate has
    /// some, so the others do not carry them on the stack.
    update: Option<&'j AttributeUpdate>,
    /// Where a truncate wants the record that the plan has in the end.
    told: Option<&'j mut InodeRecord>,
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
    work: &'x Work<'_>,
    record: &'x InodeRecord,
    horizon: u64,
    place: &Place,
    index: usize,
    context: &Context,
) -> Option<ItemRef<'x>> {
    match &place.leaf {
        Some(leaf) => Extents::item(work.page(1, place.depth - 1), leaf, index, context),
        None => inline_of(record, horizon, context)
            .ok()?
            .item(index, context),
    }
}

/// Hold the blocks of a file against its mapping, as far as a recount goes.
fn recount_file<D: ReadBlocks>(
    view: &mut View<'_, D>,
    number: u64,
    work: &mut Work<'_>,
) -> Result<Judged<()>, NameError<D::Error>> {
    let record = match stored_file(view, number, work.near)? {
        Ok(record) => record,
        Err(error) => return Ok(Err(error)),
    };
    let FileMap::Tree(root) = extent_root(&record).map_err(ViewError::Structure)? else {
        // The record itself has been compared with its items.
        return Ok(Ok(()));
    };
    let mut mapped = 0;
    let (blocks, all) = recount(view, &root, work, |item| {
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
            &self.e.work,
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
        self.e.now(|e| e.walk(1, &root, at))?;
        let mut after = 0;
        let path = self.e.work.path(1);
        let first = path.leaf().is_some_and(|l| !l.exact && l.index() == 0);
        if first && path.stops().any(|s| s.index() > 0) {
            let found = self.e.look(|view, work| {
                let found = item_before(view, &root, at, work.near);
                settled(view, work.near, found)
            })?;
            if let Some(item) = found.filter(|i| i.end() > at) {
                // This path ends at the item, not after it.
                self.e.now(|e| e.walk(1, &root, item.logical))?;
                after = 1;
            }
        }
        let path = self.e.work.path(1);
        let Some(leaf) = path.leaf() else {
            return Err(PlanError::Stale.into());
        };
        let mut place = Place {
            leaf: Some(leaf.envelope(&root, &self.context)),
            depth: path.depth(),
            staged: leaf.is_staged(),
            count: leaf.count(),
            index: leaf.index() + after,
            item: None,
            end: 0,
            high: leaf.high.unwrap_or(MAX_LOGICAL).min(MAX_LOGICAL),
        };
        self.settle(&mut place, at);
        Ok(place)
    }

    fn locate_inline(&self, at: u64) -> Place {
        let mut place = Place {
            leaf: None,
            depth: 0,
            staged: false,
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
    /// the inode leaf at the end. Counts what the operation has changed so far,
    /// with the leaves that it took out.
    ///
    /// A step that grows the leaf changes the path, splits each block of it and
    /// adds a root. One that shrinks it changes the path and one neighbor below
    /// each node of it. It frees a block on each level, and then a root with a
    /// chain of only children and the last leaf. Each new or freed block can have
    /// a bitmap block of its own, and so can the file's old and new run.
    fn has_room(&mut self, step: Change) -> bool {
        if let (Some(_), Change::Items { depth, data }) = (self.bounded, step) {
            return self.bitmap_room(depth) >= data;
        }
        if self.is_whole() {
            // Counted before the first step.
            return true;
        }
        let (images, leaves, bitmaps) = match step {
            Change::Items { depth, data } => {
                let grows = (2 * depth + 1, depth + 1);
                let shrinks = (2 * depth - 1, 2 * depth - 1);
                let bitmaps = grows.1.max(shrinks.1) + data;
                let images = (grows.0 + grows.1).max(shrinks.0 + shrinks.1) + data;
                (images, 2, bitmaps)
            }
            // One leaf loses a part, and the next one grows.
            Change::Cut { depth } => (3 * depth + 3, 3, depth + 1),
        };
        let now = self.e.plan.touched();
        let most = usize::from(self.limits.operation.images());
        // The last image is the inode leaf.
        let needs = (now.0 + images + 1, now.1 + leaves, now.2 + bitmaps);
        self.needs = needs;
        needs.0 <= most && needs.1 <= self.limits.leaves && needs.2 <= self.limits.bitmaps
    }

    /// A truncate that has been counted before its first step.
    fn is_whole(&self) -> bool {
        self.limits.operation == Operation::TruncateStep && self.bounded.is_none()
    }

    /// Bitmap blocks that a bounded part can still change for data with one more
    /// leaf, whose path has `depth` blocks. The step merges nothing. It changes the
    /// path. It frees blocks of the path, a root with a chain of only children and
    /// the last leaf, each with a bitmap block of its own. The end of the part may
    /// add those from [`Self::count_end`].
    fn bitmap_room(&mut self, depth: usize) -> usize {
        let (images, leaves, bitmaps) = self.e.plan.touched();
        let end = self.bounded.map_or(0, |b| b.0);
        let frees = 2 * depth - 1;
        // The last leaf that stays can move into the inode.
        let leaves = leaves + 1 + usize::from(depth > 1);
        let own = self.parts.bitmaps[..self.parts.ends].iter();
        let ends = own
            .filter(|k| {
                !self
                    .e
                    .plan
                    .has_touched_bitmap(u64::from_le_bytes(**k), &self.context)
            })
            .count();
        let needs = (images + depth + frees + end, leaves, bitmaps + frees + ends);
        self.needs = (needs.0 + 1, needs.1, needs.2 + 1);
        if needs.1 > self.limits.leaves {
            return 0;
        }
        let most = usize::from(self.limits.operation.images());
        let left = most.saturating_sub(needs.0);
        left.min(self.limits.bitmaps.saturating_sub(needs.2))
    }

    /// Find the bitmap blocks that the end of the operation changes, before it changes
    /// anything: it may take the orphan record out of its tree and, for the `last` part
    /// of an inode, the inode record too. A group with no more bitmap blocks than an
    /// operation may change needs no answer, and reads nothing for it.
    fn count_end(&mut self, last: bool) -> Outcome<(), D> {
        self.parts.ends = 0;
        if self.context.group.bitmap_blocks() <= TRUNCATE_BITMAPS as u64 {
            return Ok(());
        }
        let number = self.record.number;
        let anchor = *self.e.plan.anchor();
        // A file without a name keeps its record until the last part.
        let removes = self.orphan.is_some() && (last || self.settled().is_none());
        if let Some(root) = orphan_root(&anchor).filter(|_| removes) {
            let gone = self.e.now(|e| e.foresee(0, &root, number))?;
            self.add_end(&gone);
        }
        if last {
            let gone = self.e.now(|e| e.foresee(0, &inode_root(&anchor), number))?;
            self.add_end(&gone);
        }
        Ok(())
    }

    fn add_end(&mut self, gone: &Gone) {
        let Parts { bitmaps, ends, .. } = &mut self.parts;
        for block in gone.blocks() {
            let k = ((block - self.context.group.start()) / BITS).to_le_bytes();
            if !bitmaps[..*ends].contains(&k) {
                bitmaps[*ends] = k;
                *ends += 1;
            }
        }
    }

    /// Release slots for the removal of the orphan record.
    fn orphan_slots(&self) -> usize {
        match self.orphan {
            Some(_) => slots_for(self.e.plan.anchor().orphan_root_level, false),
            None => 0,
        }
    }

    /// Refuse what a pending truncate does not allow: a longer file, and blocks from
    /// its end on. `end` is the first block after the range.
    fn check_pending(&self, grows: bool, end: u64) -> Outcome<(), D> {
        let truncates = self.orphan.is_some_and(|o| o.kind.truncates());
        if truncates && (grows || end > self.record.size.div_ceil(BLOCK)) {
            let inode = self.record.number;
            return Err(FileError::Pending { inode });
        }
        Ok(())
    }

    /// Whether the plan's tables hold what a step can add: `extents` released
    /// extents of the file and those of its tree, `runs` split or new runs and
    /// those of new tree blocks.
    fn check_tables(&self, extents: usize, runs: usize) -> Outcome<(), D> {
        let level = self.root().map(|r| usize::from(r.level()));
        // A block on each level, the root with a chain below it, and the leaf.
        let blocks = level.map_or(0, |l| 2 * l + 1);
        // A split on each level and a new root, but no ninth level.
        let new = level.map_or(1, |l| (l + 2).min(MAX_HEIGHT));
        let end = self.bounded.map_or(0, |b| b.1);
        self.check_slots(extents + blocks + end, runs + new)
    }

    fn check_slots(&self, released: usize, runs: usize) -> Outcome<(), D> {
        let slots = self.e.plan.release_slots();
        if released > slots {
            return Err(records(slots, released));
        }
        let slots = self.e.ledger.run_slots();
        if runs > slots {
            return Err(records(slots, runs));
        }
        Ok(())
    }

    fn claim(&self, place: &Place, item: &Item) -> ExtentClaim {
        let owner = (self.record.number, self.record.generation);
        ExtentClaim::of(
            self.e.plan.stamp(),
            owner,
            self.root().as_ref(),
            place.staged,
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
        ledger.release_now(&mut **device, *writer, plan, Evidence::Extent(&claim))?;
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
        place.leaf.map_or(root, |l| l.address)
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
        let get = |i| item_at(&e.work, record, horizon, place, i, context);
        let whole = |parts: &mut Parts<'_>, i: usize| {
            if let Some(item) = get(i) {
                parts.push_part(&item, item.item().logical, item.item().end(), integrity);
            }
        };
        let inline = place.depth == 0;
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
    fn measure(&self, skip: &Range<usize>) -> Outcome<usize, D> {
        let integrity = self.integrity();
        let Some(root) = self.root() else {
            let fits = self.parts.inline_bytes(integrity).is_some();
            return Ok(usize::from(!fits));
        };
        let adds = self.parts.adds(integrity);
        let adds = &adds[..self.parts.count];
        match self.e.measure_splice(1, &root, skip.clone(), adds) {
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
        Err(self.miscounted(record_error(Field::Blocks, problem)))
    }

    /// Put `parts` in the place of the items `skip`, and choose the smallest
    /// form that holds the mapping.
    fn replace(&mut self, place: &Place, skip: Range<usize>, pool: &mut Pool) -> Outcome<(), D> {
        let integrity = self.integrity();
        let Some(root) = self.root() else {
            self.changed = true;
            if let Some(bytes) = self.parts.inline_bytes(integrity) {
                self.parts.put(&mut self.record, bytes, integrity);
                return self.check_count();
            }
            let adds = self.parts.adds(integrity);
            let adds = &adds[..self.parts.count];
            let root = Root::<Extents>::empty(owner_of(&self.record));
            self.e.work.pages(1);
            let change = self.e.grow(1, &root, 0..0, adds, pool)?;
            self.record.set_tree(change.root);
            return self.charge(change.added, 0);
        };
        let left = place.count - skip.len();
        // A preparation takes no block out of the tree, so that it can be undone.
        let merges = !self.prepares;
        if merges && root.level() == 0 && self.shorten(place, &skip, left) {
            self.contract(&root)?;
            return self.check_count();
        }
        let adds = self.parts.adds(integrity);
        let adds = &adds[..self.parts.count];
        // A truncate has counted its blocks without any neighbor, and a tree that
        // loses all of its leaves gains nothing from a merge.
        let change = if merges && self.limits.operation != Operation::TruncateStep {
            self.e.now(|e| e.splice(1, &root, skip, adds, pool))?
        } else {
            self.e.now(|e| e.trim(1, &root, skip, adds, pool))?
        };
        self.changed = true;
        self.record.set_tree(change.root);
        self.charge(change.added, change.removed)?;
        // A tree that has lost its upper levels can be short enough now.
        let (Some(root), Some((_, 0)), true) = (self.root(), change.root, root.level() > 0) else {
            return self.check_count();
        };
        let place = self.locate(0)?;
        self.parts.count = 0;
        if self.shorten(&place, &(0..0), place.count) {
            self.contract(&root)?;
        }
        self.check_count()
    }

    /// Hold the block count of the changed record against its mapping, as the
    /// next lookup will: all of it if the inode has the mapping, else the least
    /// that a tree of this height has. The operation has added and taken away
    /// what it changed, so a difference was there before.
    fn check_count(&mut self) -> Outcome<(), D> {
        let sound = sound_file(&self.record, self.e.plan.sequence(), &self.context);
        sound.map_err(|error| self.miscounted(error))
    }

    /// The same before reclamation changes anything, for each kind of inode. What goes
    /// without a step through its mapping would take the contradiction with it.
    fn check_record(&mut self) -> Outcome<(), D> {
        let number = self.record.number;
        let sound = sound_inode(&self.record, self.e.plan.sequence(), &self.context);
        sound.map_err(|error| {
            let ask = |view: &mut View<'_, D>, work: &mut Work<'_>| {
                let record = inode(view, number, work.near)?.ok_or(NameError::NotFound)?;
                let (horizon, context) = (view.horizon(), *view.context());
                Ok(sound_inode(&record, horizon, &context))
            };
            self.e.damaged_file(error, ask).into()
        })
    }

    fn miscounted(&mut self, error: Error) -> FileError<D::Error> {
        let number = self.record.number;
        self.e
            .damaged_file(error, |view, work| recount_file(view, number, work))
            .into()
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
            let Some(item) = item_at(&e.work, record, horizon, place, i, context) else {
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
    fn contract(&mut self, root: &Root<Extents>) -> Outcome<(), D> {
        let integrity = self.integrity();
        self.e.now(|e| e.retire_leaf(1, root))?;
        self.changed = true;
        let bytes = self.parts.inline_bytes(integrity).unwrap_or(0);
        self.parts.put(&mut self.record, bytes, integrity);
        self.charge(0, 1)
    }

    /// Do the changes of a step. If one fails, the plan is of no use. The first
    /// step that is no preparation ends the time in which a refusal can undo all.
    fn commit_step(&mut self, change: impl FnOnce(&mut Self) -> Outcome<(), D>) -> Outcome<(), D> {
        if !self.prepares {
            self.e.plan.settle();
        }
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

    /// Nothing may lie where an item goes on past the end of its leaf's keys.
    fn check_after(&mut self, item: &Item) -> Outcome<(), D> {
        let Some(root) = self.root() else {
            return Ok(());
        };
        self.e.look(|view, work| {
            let mut cursor = work.cursor(view, 0, &root, item.logical);
            cursor.take(view, 2, |_| ())
        })?;
        Ok(())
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
        self.check_after(item)?;
        let mut pool = self.try_step(|job| {
            job.parts.count = 0;
            let horizon = job.e.plan.sequence();
            let stored = item_at(
                &job.e.work,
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
            let [_, (_, rest), ..] = job.parts.adds(integrity);
            let length = rest.len();
            let second = job.e.now(|e| e.prepare(0, Some(&root), high, length))?;
            job.supply(second.fresh, job.near_tree(place))
        })?;
        let index = place.index;
        let prepares = core::mem::replace(&mut self.prepares, true);
        let result = self.commit_step(|job| {
            let [first, rest, ..] = job.parts.adds(integrity);
            let skip = index..index + 1;
            job.e.grow(1, &root, skip, &[first], &mut Pool::default())?;
            let change = job.e.insert(0, &root, high, rest.1, &mut pool)?;
            job.changed = true;
            job.record.set_tree(change.root);
            job.charge(change.added, 0)
        });
        self.prepares = prepares;
        result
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
        let depth = place.depth.max(1);
        let crossing = place.item.filter(|i| i.end() > place.high);
        let step = match crossing {
            Some(_) => Change::Cut { depth },
            None => Change::Items { depth, data: 2 },
        };
        if (crossing.is_some() && self.advanced) || !self.has_room(step) {
            return Ok(Step::Full);
        }
        self.check_tables(1, 1)?;
        if let Some(item) = crossing {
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
        if let Some(item) = old.filter(|_| rewrites) {
            // The generation in the plan's own mapping says so. That is no evidence.
            blocks = self.evidence(&place, &item.part(0, blocks))?;
            return if data {
                self.rewrite(&place, a, blocks, fill)
            } else {
                self.forget(&place, a, blocks)
            };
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
                    blocks = job.evidence(&place, &item.part(0, blocks))?;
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
            let fresh = job.measure(&skip)?;
            let pool = job.supply(fresh, job.near_tree(&place))?;
            Ok((new, skip, pool))
        })?;
        self.commit_step(|job| {
            if data {
                (0..new.blocks).for_each(|j| job.data.adopt(new.physical + u64::from(j)));
                job.tail = job.prepares.then_some((new.physical, true));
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

    /// Allow a change of the contents of blocks in place. Either this plan has
    /// allocated them, or the committed state calls them unwritten for this file,
    /// place and allocation. The plan keeps the evidence for the second under just
    /// these names, so blocks that are written, zeroed and written again need it
    /// once. Returns how many blocks from the first one on are allowed.
    fn evidence(&mut self, place: &Place, item: &Item) -> Outcome<u32, D> {
        if item.allocation_generation == self.e.plan.sequence() {
            let own = self.e.ledger.data_taken(self.e.plan, item.physical);
            if own == 0 {
                let block = item.physical;
                return Err(PlanError::Data { block }.into());
            }
            return Ok(own.min(item.blocks));
        }
        // What the blocks were before this plan wrote them.
        let item = Item {
            state: State::Unwritten,
            data_generation: 0,
            ..*item
        };
        let claim = self.claim(place, &item);
        let known = self.e.plan.evidence(&claim);
        if known != 0 {
            return Ok(known.min(item.blocks));
        }
        self.try_step(|job| {
            let Editor {
                device,
                writer,
                ledger,
                plan,
                ..
            } = &mut job.e;
            Ok(ledger.convert(&mut **device, *writer, plan, &claim)?)
        })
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
        if self.prepares
            && let Some(page) = self.data.get(new.physical)
        {
            // The last block alone.
            self.e.plan.keep_data(page)?;
            self.tail = Some((new.physical, false));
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
            let fresh = job.measure(&skip)?;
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
        let depth = place.depth.max(1);
        if place.item.is_none() && (place.index >= place.count || place.end >= b) {
            return Ok(Step::Done(place.end.min(b)));
        }
        let whole = self.is_whole();
        let bounded = self.bounded.is_some();
        let data = if bounded { 1 } else { 2 };
        if !self.has_room(Change::Items { depth, data }) {
            return Ok(Step::Full);
        }
        if !whole {
            self.check_tables(1, 1)?;
        }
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
                let mut own = part(&item, item.end().min(b));
                if bounded {
                    let room = job.bitmap_room(depth) as u64;
                    let first = u64::from(job.to_boundary(own.physical));
                    let most = first + room.saturating_sub(1) * BITS;
                    if room == 0 || u64::from(own.blocks) > most {
                        // Two parts would stay of the first one, and the rest of
                        // the second one belongs into another leaf. They come first
                        // in a later transaction, which has room for all of them.
                        if room == 0 || item.logical < a || item.end() > place.high {
                            break;
                        }
                        own = own.part(0, most as u32);
                    }
                } else if !whole {
                    // One bitmap block for each part, so that the budget can end
                    // the step after any of them.
                    own = own.part(0, own.blocks.min(job.to_boundary(own.physical)));
                }
                if item.end() > place.high {
                    // What this step leaves behind its own end, not behind the
                    // end of the call, belongs to the next leaf from there on.
                    if own.end() >= place.high && own.end() < item.end() {
                        crossing = Some(item);
                        break;
                    }
                    job.check_after(&item)?;
                }
                let is_new = own.allocation_generation == sequence;
                runs += usize::from(is_new);
                if i > place.index && !whole {
                    // The first one has been checked. Each more takes a slot,
                    // and can have another bitmap block.
                    let room = bounded || job.has_room(Change::Items { depth, data: 1 });
                    if !room || job.check_tables(1, runs + 1).is_err() {
                        break;
                    }
                }
                if is_new {
                    job.e
                        .ledger
                        .check_data(job.e.plan, own.physical, own.blocks)
                        .map_err(|block| PlanError::Data { block })?;
                    // Its bits change with the step.
                    let from = own.physical - job.context.group.start();
                    for k in from / BITS..=(from + u64::from(own.blocks) - 1) / BITS {
                        job.e.plan.touch_bitmap(k, &job.context);
                    }
                } else {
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
            let fresh = job.measure(&skip)?;
            let pool = job.supply(fresh, job.near_tree(&place))?;
            Ok(Some((skip, pool)))
        })?;
        let Some((skip, mut pool)) = result else {
            let Some(item) = crossing else {
                return Ok(Step::Full);
            };
            // One leaf more than the change that this step has room for.
            if self.advanced || !self.has_room(Change::Cut { depth }) {
                return Ok(Step::Full);
            }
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
    ///
    /// Before a write or another change of a range this only `prepares` it, as long
    /// as nothing else is done. Returns whether the block had contents.
    fn clear_tail(&mut self, prepares: bool) -> Outcome<bool, D> {
        self.prepares = prepares && self.e.plan.is_saving();
        let result = self.clear_last();
        self.prepares = false;
        result
    }

    fn clear_last(&mut self) -> Outcome<bool, D> {
        let size = self.record.size;
        if size.is_multiple_of(BLOCK) {
            return Ok(false);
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
                return Ok(false);
            }
            // Without a step left the last block and the size stay as they are for
            // the next call. Only a preallocation can have used them all.
            if !self.take_step() {
                return Err(self.full());
            }
            match self.fill(at, at + 1, fill)? {
                Step::Done(done) if done == at => {}
                Step::Done(_) => return Ok(true),
                Step::Full => return Err(self.full()),
            }
        }
    }

    /// The budget of one chunk does not hold its first step and what prepares it.
    /// It does in trees of up to seven levels. At eight, the step needs 67 images
    /// for its preparations at most, 32 for its own worst case and the inode leaf.
    /// That takes two items that pass the end of their leaves, full blocks on three
    /// ways down, and blocks that lie in 22 bitmap blocks or more. The numbers
    /// are from before the preparations are undone.
    fn full(&self) -> FileError<D::Error> {
        let (images, leaves, bitmaps) = self.needs;
        FileError::Chunk {
            images: images as u64,
            leaves: leaves as u64,
            bitmaps: bitmaps as u64,
        }
    }

    /// Promise the images of the operation.
    fn begin(&mut self, limits: Limits) -> Outcome<(), D> {
        self.limits = limits;
        self.e.promise(&Need::operation(limits.operation))?;
        if limits.operation == Operation::WriteChunk {
            self.e.plan.save();
        }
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

    /// One step less for the rest of the call. Returns whether there was one.
    const fn take_step(&mut self) -> bool {
        let left = self.steps > 0;
        self.steps -= left as usize;
        left
    }

    /// Repeat steps from block `a` to `b`, as many as the call has left. Returns
    /// where they ended. Stops at the first refusal and gives it back with the
    /// position.
    fn run(
        &mut self,
        a: u64,
        b: u64,
        mut step: impl FnMut(&mut Self, u64) -> Outcome<Step, D>,
    ) -> (u64, Outcome<(), D>) {
        let mut at = a;
        while at < b && self.take_step() {
            match step(self, at) {
                Ok(Step::Done(next)) => {
                    self.advanced |= next > at;
                    at = next;
                }
                Ok(Step::Full) => break,
                Err(error) => return (at, Err(error)),
            }
        }
        (at, Ok(()))
    }

    /// Count what a truncate to block `cut` changes, before it changes anything. The
    /// count ends with the first leaf, bitmap block or slot too many.
    ///
    /// The truncate goes from leaf to leaf and merges nothing. So it changes the
    /// path to the last item that stays, and takes out every block right of it.
    /// Then a root with one child gives way, and one leaf with few items goes
    /// into the inode. That is what this follows, in the same order.
    #[inline(never)]
    fn survey(&mut self, cut: u64) -> Outcome<Amount, D> {
        let end = |f: &(u64, u32)| f.0 + u64::from(f.1);
        let Editor {
            device,
            writer,
            ledger,
            plan,
            work,
            counts,
            ..
        } = &mut self.e;
        let (ledger, plan) = (&**ledger, &**plan);
        let is_backed = |start, blocks| ledger.check_data(plan, start, blocks);
        let mut count = Survey {
            bitmaps: self.parts.bitmaps,
            used: self.parts.ends,
            leaves: 0,
            path: [Node::default(); MAX_HEIGHT],
            depth: 0,
            top: 0,
            stays: [0; MAX_HEIGHT],
            kept: 0,
            only: 0,
            short: false,
            trims: false,
            slots: 0,
            runs: 0,
            next: plan.released().last().map_or(0, end),
            group: self.context.group,
            sequence: plan.sequence(),
            cut,
            is_backed: &is_backed,
            unbacked: None,
        };
        let context = &self.context;
        let mut freed = false;
        let fits = match extent_root(&self.record).map_err(ViewError::Structure)? {
            FileMap::Tree(root) => {
                let own = |block| ledger.tree_taken(plan, block);
                let mut view = View::planned(&mut **device, *writer, plan);
                let result = count.tree(&mut view, &root, work, own, &mut freed);
                counts.add(&view.counts);
                result?
            }
            FileMap::Inline => {
                let items = inline_of(&self.record, count.sequence, context);
                let items = items.map_err(ViewError::Structure)?;
                let all = (0..items.len()).filter_map(|i| items.item(i, context));
                let mut gone = all.filter(|i| i.item().end() > cut);
                gone.all(|i| {
                    freed = true;
                    count.item(i.item())
                })
            }
            FileMap::Empty | FileMap::Target => true,
        };
        let Survey {
            leaves,
            slots,
            runs,
            unbacked,
            ..
        } = count;
        if let Some(block) = unbacked {
            return Err(PlanError::Data { block }.into());
        }
        let slots = slots + self.orphan_slots();
        Ok(
            if !fits || leaves > CHUNK_LEAVES || self.check_slots(slots, runs).is_err() {
                Amount::Long
            } else if freed {
                Amount::Fits
            } else {
                Amount::None
            },
        )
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
        if !done && self.e.plan.is_saving() {
            self.undo();
        }
        self.e.plan.settle();
        let size = if done { size } else { self.record.size };
        let contents = self.changed || size != self.record.size || self.after != self.orphan;
        if contents || (done && self.update.is_some()) {
            file.change();
            let record = &mut self.record;
            record.size = size;
            record.stamp(now, contents);
            if done && let Some(update) = self.update {
                // The explicit times come last.
                update.apply(record);
            }
            if let Some(told) = &mut self.told {
                **told = *record;
            }
            let stored = self.store();
            self.e.now(|e| e.finish_from(&self.mark, stored))?;
        } else {
            if let Some(told) = &mut self.told {
                **told = self.record;
            }
            self.e.ledger.rewind(self.e.writer, self.e.plan, &self.mark);
        }
        if done {
            return Ok(());
        }
        result.and(Err(self.full()))
    }

    /// The changed records of the inode and of its orphan entry.
    fn store(&mut self) -> Result<(), NameError<D::Error>> {
        self.store_orphan()?;
        let record = &self.record;
        self.e.update(record.number, None, |stored| {
            *stored = *record;
            Ok(())
        })
    }

    fn store_orphan(&mut self) -> Result<(), NameError<D::Error>> {
        if self.after == self.orphan {
            return Ok(());
        }
        let number = self.record.number;
        let Some(after) = self.after else {
            return self.e.remove_orphan(0, number);
        };
        self.e.find_orphan(0, number)?;
        self.e.put_orphan(0, &after, &mut self.spare)
    }

    /// The orphan record once nothing is left past the end of the file.
    fn settled(&self) -> Option<OrphanRecord> {
        let orphan = self.orphan.filter(|o| o.kind.is_unlinked())?;
        Some(OrphanRecord {
            kind: OrphanKind::Unlinked,
            cursor: 0,
            ..orphan
        })
    }

    /// The first part of a truncate that is too long for one transaction. Takes the
    /// blocks of a new orphan record before it frees anything.
    fn cut_first(&mut self, cut: u64) -> Outcome<Truncated, D> {
        let slots = self.orphan_slots();
        self.check_slots(slots, 0)?;
        self.bounded = Some((TRUNCATE_END, slots));
        let number = self.record.number;
        let fresh = self.e.now(|e| e.find_orphan(0, number))?;
        self.spare = self.e.supply_orphan(fresh)?;
        let (at, result) = self.run(cut, MAX_LOGICAL, |job, at| job.free(at, MAX_LOGICAL));
        if self.e.plan.is_spoiled() || !self.changed {
            return Err(result.err().unwrap_or_else(|| self.full()));
        }
        // What stopped it later is the business of the next part.
        if at == MAX_LOGICAL {
            self.after = self.settled();
            if let Err(error) = self.e.return_pool(&mut self.spare) {
                self.e.plan.spoil();
                return Err(error.into());
            }
            return Ok(Truncated::Done);
        }
        self.after = Some(OrphanRecord {
            inode: number,
            kind: match self.orphan {
                Some(o) if o.kind.is_unlinked() => OrphanKind::Both,
                _ => OrphanKind::Truncate,
            },
            cursor: at,
        });
        Ok(Truncated::Pending)
    }

    /// One part of the work that an orphan record names. `last` says that nobody uses
    /// the inode any more. Returns whether anything is left.
    fn reclaim(&mut self, orphan: &OrphanRecord, last: bool) -> Outcome<bool, D> {
        let number = self.record.number;
        let kind = self.record.file_type();
        let regular = kind == Some(FileType::Regular);
        let holds = (regular || kind == Some(FileType::Symlink))
            && matches!(self.record.data_format, fork::EXTENTS | fork::TREE);
        let directories = u64::from(kind == Some(FileType::Directory));
        let mut end = (TRUNCATE_END, self.orphan_slots());
        if last {
            self.e.now(|e| e.check_counts(number, directories))?;
            let level = self.e.plan.anchor().inode_root_level;
            end = (REMOVAL_END, end.1 + slots_for(level, false));
        }
        self.check_record()?;
        self.check_slots(end.1, 0)?;
        if holds {
            self.count_end(last)?;
        }
        self.begin(if holds { TRUNCATE } else { REMOVE })?;
        self.bounded = Some(end);
        let mut start = orphan.cursor;
        if last {
            // The blocks below the end go as well, unless an earlier part has begun
            // with them.
            if !orphan.kind.truncates() || self.record.size != 0 {
                start = 0;
            }
            if regular {
                self.record.size = 0;
            }
        }
        let (at, result) = if holds {
            self.run(start, MAX_LOGICAL, |job, at| job.free(at, MAX_LOGICAL))
        } else {
            (MAX_LOGICAL, Ok(()))
        };
        let done = at == MAX_LOGICAL;
        if !done && (self.e.plan.is_spoiled() || !self.changed) {
            return Err(result.err().unwrap_or_else(|| self.full()));
        }
        self.e.plan.settle();
        let stored = if done && last {
            self.after = None;
            self.store_orphan()
                .and_then(|()| self.e.remove_inode(number, directories))
        } else {
            self.after = if done {
                self.settled()
            } else {
                Some(OrphanRecord {
                    inode: number,
                    kind: if last { OrphanKind::Both } else { orphan.kind },
                    cursor: at,
                })
            };
            self.store()
        };
        self.e.now(|e| e.finish_from(&self.mark, stored))?;
        Ok(!done)
    }

    /// Nothing that the caller asked for has happened, so nothing at all has.
    /// The changed record is not stored.
    fn undo(&mut self) {
        match self.tail {
            Some((block, true)) => self.data.remove(block, 1),
            Some((block, false)) => {
                if let (Some(page), Some(old)) = (self.data.get_mut(block), self.e.plan.kept_data())
                {
                    *page = *old;
                }
            }
            None => {}
        }
        self.e
            .ledger
            .restore(self.e.writer, self.e.plan, &self.mark);
        self.changed = false;
    }
}

/// A block of the path to the item that a survey has come to.
#[derive(Debug, Clone, Copy, Default)]
struct Node {
    address: u64,
    /// The child taken, and all children or items.
    index: usize,
    count: usize,
}

/// What a truncate will change.
struct Survey<'b> {
    /// Distinct bitmap blocks by index, `used` of them.
    bitmaps: &'b mut Bitmaps,
    used: usize,
    /// Mapping leaves changed or taken out.
    leaves: usize,
    /// The path to the last item, root first.
    path: [Node; MAX_HEIGHT],
    depth: usize,
    /// Blocks at the start of the path that have given way to their only child.
    top: usize,
    /// The blocks to the last item that stays, root first. None if none does.
    stays: [u64; MAX_HEIGHT],
    kept: usize,
    /// How many of them, from the root on, keep only one child.
    only: usize,
    /// The inode could hold the items that stay in its leaf.
    short: bool,
    /// If so, whether that leaf also has something past the cut.
    trims: bool,
    /// Slots of the plan's table of released extents.
    slots: usize,
    /// Extents that this plan has allocated. Each can split a run of it.
    runs: usize,
    /// The block after the last released extent.
    next: u64,
    group: GroupLayout,
    sequence: u64,
    cut: u64,
    /// Whether the plan has allocated a range for data.
    is_backed: &'b dyn Fn(u64, u32) -> Result<(), u64>,
    /// A block of a new extent that it has not.
    unbacked: Option<u64>,
}

impl Survey<'_> {
    fn bits(&mut self, block: u64, blocks: u32) -> bool {
        let start = block - self.group.start();
        (start / BITS..=(start + u64::from(blocks) - 1) / BITS).all(|k| self.bit(k))
    }

    /// Bitmap block `k` changes.
    fn bit(&mut self, k: u64) -> bool {
        let k = k.to_le_bytes();
        if self.bitmaps[..self.used].contains(&k) {
            return true;
        }
        if self.used == TRUNCATE_BITMAPS {
            return false;
        }
        self.bitmaps[self.used] = k;
        self.used += 1;
        true
    }

    /// A tree block leaves the tree. `own` says that this plan has allocated it.
    fn node(&mut self, block: u64, own: bool) -> bool {
        if !own {
            self.slots += 1;
            self.next = block + 1;
        }
        self.bits(block, 1)
    }

    /// Free what an item has past the cut. No for one bitmap block too many, or a
    /// new extent with a block that the plan has not allocated for data.
    fn item(&mut self, item: &Item) -> bool {
        let from = item.logical.max(self.cut);
        let part = item.part((from - item.logical) as u32, (item.end() - from) as u32);
        if part.allocation_generation == self.sequence {
            if let Err(block) = (self.is_backed)(part.physical, part.blocks) {
                self.unbacked = Some(block);
                return false;
            }
            self.runs += 1;
        } else {
            self.slots += usize::from(self.next != part.physical);
            self.next = part.physical + u64::from(part.blocks);
        }
        self.bits(part.physical, part.blocks)
    }

    /// Whether `node` is on the path that stays.
    fn is_kept(&self, at: usize, address: u64) -> bool {
        self.stays[..self.kept].get(at) == Some(&address)
    }

    /// The blocks of the last path from `from` on are empty now, unless one of
    /// their items stays.
    fn leave(&mut self, from: usize, own: impl Fn(u64) -> bool) -> bool {
        (from.max(self.top)..self.depth).rev().all(|at| {
            let block = self.path[at].address;
            self.is_kept(at, block) || self.node(block, own(block))
        })
    }

    /// Find the last item that starts at `at` or before. The caller settles.
    #[inline(never)]
    fn find_last<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
        root: &Root<Extents>,
        work: &mut Work<'_>,
        at: u64,
    ) -> Result<(), ViewError<D::Error>> {
        let context = *view.context();
        work.walk(view, 1, root, at)?;
        let leaf = work.path(1).leaf();
        let first = leaf.is_some_and(|l| !l.exact && l.index() == 0);
        if first {
            // It lies in an earlier leaf, if anywhere.
            let Some(item) = item_before(view, root, at, work.near)? else {
                return Ok(());
            };
            work.walk(view, 1, root, item.logical)?;
        }
        let Some((leaf, page)) = work.leaf(1) else {
            return Ok(());
        };
        let envelope = leaf.envelope(root, &context);
        let stay = leaf.index() + usize::from(leaf.exact);
        let (mut bytes, mut end) = (0, 0);
        for i in 0..stay.min(INLINE_ITEMS) {
            let Some(item) = Extents::item(page, &envelope, i, &context) else {
                break;
            };
            let own = item.item();
            end = own.end();
            let own = own.part(0, (end.min(self.cut) - own.logical) as u32);
            bytes += INLINE_KEY + own.payload_len(context.features.integrity());
        }
        self.short = stay <= INLINE_ITEMS && bytes <= FORK;
        self.trims = stay < leaf.count() || end > self.cut;
        let mut only = true;
        for stop in work.path(1).stops() {
            self.stays[self.kept] = stop.address;
            self.kept += 1;
            only &= stop.index() == 0 && stop.level > 0;
            self.only += usize::from(only);
        }
        Ok(())
    }

    /// Walk through the tree as the truncate will. Returns whether the budget
    /// holds it.
    fn tree<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
        root: &Root<Extents>,
        work: &mut Work<'_>,
        own: impl Fn(u64) -> bool,
        freed: &mut bool,
    ) -> Outcome<bool, D> {
        let context = *view.context();
        if let Some(at) = self.cut.checked_sub(1) {
            let found = self.find_last(view, root, work, at);
            settled(view, work.near, found)?;
        }
        let mut cursor = work.cursor(view, 0, root, self.cut);
        cursor.step_back(view)?;
        while let Some(item) = cursor.next(view)?.map(|i| *i.item()) {
            if item.end() <= self.cut {
                continue;
            }
            *freed = true;
            let differs = |(at, node): (usize, (u64, usize, usize))| {
                at >= self.depth || self.path[at].address != node.0
            };
            let same = cursor.places().enumerate().position(differs);
            if let Some(from) = same {
                let moves = self.depth > 0;
                if moves && !self.leave(from, &own) {
                    return Ok(false);
                }
                self.leaves += 1;
                if self.leaves > CHUNK_LEAVES {
                    return Ok(false);
                }
                self.depth = 0;
                for (address, index, count) in cursor.places() {
                    self.path[self.depth] = Node {
                        address,
                        index,
                        count,
                    };
                    self.depth += 1;
                }
                let alone = moves && self.kept == 0 && from == self.top + 1;
                if alone && !self.promote(&cursor, &context, &own) {
                    return Ok(false);
                }
            }
            if !self.item(&item) {
                return Ok(false);
            }
        }
        if !*freed {
            return Ok(true);
        }
        Ok(self.leave(0, &own) && self.contract(own))
    }

    /// Nothing stays in the tree, and its root has lost a child. If that leaves
    /// one, the root gives way before the walk goes on, down to a node with two.
    /// A leaf with few items gives them to the inode.
    fn promote(
        &mut self,
        cursor: &Walker<'_, Extents>,
        context: &Context,
        own: impl Fn(u64) -> bool,
    ) -> bool {
        let root = self.path[self.top];
        if root.index + 1 < root.count {
            return true;
        }
        let last = self.depth - 1;
        loop {
            let block = self.path[self.top].address;
            if !self.node(block, own(block)) {
                return false;
            }
            self.top += 1;
            let node = self.path[self.top];
            if self.top == last {
                let bytes = (0..node.count).map(|i| cursor.payload(i, context));
                let bytes: usize = bytes.map(|b| INLINE_KEY + b).sum();
                if node.count > INLINE_ITEMS || bytes > FORK {
                    return true;
                }
                self.top += 1;
                return self.node(node.address, own(node.address));
            }
            if node.count != 1 {
                return true;
            }
        }
    }

    /// The same at the end, for the path that stays.
    fn contract(&mut self, own: impl Fn(u64) -> bool) -> bool {
        let to_leaf = self.kept > 0 && self.only + 1 == self.kept;
        let mut gone = self.only;
        if to_leaf && self.short {
            // The walk has counted the leaf if it has something past the cut.
            self.leaves += usize::from(!self.trims);
            gone += 1;
        }
        (0..gone).all(|at| {
            let block = self.stays[at];
            self.node(block, own(block))
        })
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

impl<'a, 's, 'l, 'd, D, P, S, W> Files<'_, 'a, 's, 'l, 'd, D, P, S, W>
where
    D: ReadBlocks,
    P: Pages + ?Sized,
    S: Pages + ?Sized,
    W: FileMemory,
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
        let result = read(&mut view, staged, file, offset, out, &mut self.work.lend());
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
        let result = map(
            &mut view,
            file,
            offset,
            length,
            intent,
            &mut self.work.lend(),
        );
        self.counts.add(&view.counts);
        result
    }

    fn start<'j, 'p, Q: Pages + ?Sized>(
        &'j mut self,
        plan: &'j mut Plan<'p, Q>,
        file: &OpenFile,
        now: Timestamp,
    ) -> Outcome<Job<'j, 'j, 'a, 's, 'l, 'p, 'd, D, P, Q, S>, D> {
        if !check_time(now) {
            return Err(NameError::Attributes.into());
        }
        self.job(plan, |e, told| {
            e.look(|view, work| query::file(view, file, true, work.near, told))
        })
    }

    /// Begin an operation on the inode that `find` gives with its orphan record.
    fn job<'j, 'p, Q: Pages + ?Sized>(
        &'j mut self,
        plan: &'j mut Plan<'p, Q>,
        find: impl FnOnce(
            &mut Editor<'_, 'a, 's, 'l, 'p, D, P, Q>,
            &mut InodeRecord,
        ) -> Outcome<Option<OrphanRecord>, D>,
    ) -> Outcome<Job<'j, 'j, 'a, 's, 'l, 'p, 'd, D, P, Q, S>, D> {
        self.ledger.ready(self.writer, plan)?;
        self.data.bind(plan.key());
        let most = match self.order {
            CommitOrder::DataCheck => usize::from(MAX_DATA_CHECK),
            CommitOrder::TwoFlush => MAX_DATA,
        };
        let capacity = most.min(self.data.capacity());
        let context = *self.writer.context();
        plan.count_anew();
        let mark = self.ledger.mark(plan);
        let FileSpace { tree, parts } = self.work.lend_all();
        let mut e = Editor::new(
            &mut *self.device,
            self.writer,
            &mut *self.ledger,
            plan,
            tree,
            &mut self.counts,
        );
        let mut record = InodeRecord::default();
        let orphan = find(&mut e, &mut record)?;
        Ok(Job {
            e,
            data: &mut *self.data,
            parts,
            context,
            record,
            orphan,
            after: orphan,
            spare: Pool::default(),
            bounded: None,
            capacity,
            limits: RECORD,
            mark,
            prepares: false,
            tail: None,
            advanced: false,
            steps: STEPS,
            needs: (0, 0, 0),
            goal: 0,
            changed: false,
            update: None,
            told: None,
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
        job.check_pending(end > size, b)?;
        job.begin(CHUNK)?;
        let fill = Fill::Data {
            start: offset,
            end,
            bytes: Some(bytes),
        };
        let cleared = if a > size / BLOCK {
            job.clear_tail(true)
        } else {
            Ok(false)
        };
        let (at, result) = match cleared {
            Ok(_) => job.run(a, b, |job, at| job.fill(at, b, fill)),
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
        job.check_pending(!keep_size && end > size, b)?;
        job.begin(CHUNK)?;
        // The last block of the file changes only if the file grows. So the call
        // first does what lies before it, and a call that ends there leaves it alone.
        let tail = size / BLOCK;
        let grows = !keep_size && end > size && !size.is_multiple_of(BLOCK);
        let stop = if grows { b.min(a.max(tail)) } else { b };
        let (mut at, mut result) = job.run(a, stop, |job, at| job.fill(at, stop, Fill::Reserve));
        if grows && at == stop && result.is_ok() {
            (at, result) = match job.clear_tail(true) {
                // With contents it is allocated, and nothing can fail any more
                // before the size covers it.
                Ok(true) => (at.max(tail + 1), Ok(())),
                Ok(false) => (at, Ok(())),
                Err(error) => (at, Err(error)),
            };
            if result.is_ok() {
                job.advanced |= at > a;
                (at, result) = job.run(at, b, |job, at| job.fill(at, b, Fill::Reserve));
            }
        }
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
        job.check_pending(!keep_size && end > size, b)?;
        job.begin(CHUNK)?;
        let cleared = if !keep_size && end > size && a > size / BLOCK {
            job.clear_tail(true)
        } else {
            Ok(false)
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
            Ok(_) => job.run(a, b, step),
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
        job.check_pending(false, b)?;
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
    /// allocated beyond it before, and so does a call with the size that the file has.
    /// If that is too much for one transaction, this one sets the size and frees a
    /// part, and an orphan record keeps the rest ([`Truncated::Pending`]). A call for
    /// a file with such a record goes on with it.
    pub fn truncate<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        file: &mut OpenFile,
        size: u64,
        now: Timestamp,
    ) -> Outcome<Truncated, D> {
        self.shorten(plan, file, size, (&AttributeUpdate::default(), None), now)
    }

    /// The same, and `update` with it. One record has the new size and the new attributes
    /// in the first transaction, also if more have to follow. A refusal changes neither.
    ///
    /// Returns the record that this plan stores too, or the one that stays if there is
    /// nothing to change. It is what a caller can tell about the file after the commit,
    /// without a read that could fail then.
    pub fn truncate_with<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        file: &mut OpenFile,
        size: u64,
        update: &AttributeUpdate,
        now: Timestamp,
    ) -> Outcome<(Truncated, InodeRecord), D> {
        let mut told = InodeRecord::default();
        let done = self.shorten(plan, file, size, (update, Some(&mut told)), now)?;
        Ok((done, told))
    }

    /// Both. The record goes to its place only here, so that the other operations carry
    /// none on their stack.
    fn shorten<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        file: &mut OpenFile,
        size: u64,
        (update, told): (&AttributeUpdate, Option<&mut InodeRecord>),
        now: Timestamp,
    ) -> Outcome<Truncated, D> {
        if !update.is_valid() {
            return Err(NameError::Attributes.into());
        }
        let mut job = self.start(plan, file, now)?;
        job.update = Some(update).filter(|u| !u.is_empty());
        job.told = told;
        if size > MAX_SIZE {
            return Err(FileError::TooLarge);
        }
        let old = job.record.size;
        if size > old {
            job.check_pending(true, 0)?;
            job.begin(if old.is_multiple_of(BLOCK) {
                RECORD
            } else {
                CHUNK
            })?;
            let result = job.clear_tail(false).map(|_| ());
            job.end(file, result.is_ok(), size, now, result)?;
            return Ok(Truncated::Done);
        }
        let cut = size.div_ceil(BLOCK);
        job.count_end(false)?;
        let work = job.survey(cut)?;
        if work == Amount::Long {
            job.begin(TRUNCATE)?;
            let result = job.cut_first(cut);
            let (done, result) = match result {
                Ok(truncated) => (Some(truncated), Ok(())),
                Err(error) => (None, Err(error)),
            };
            job.end(file, done.is_some(), size, now, result)?;
            return Ok(done.unwrap_or(Truncated::Done));
        }
        job.after = job.settled();
        if work == Amount::None {
            job.begin(if job.after == job.orphan {
                RECORD
            } else {
                TRUNCATE
            })?;
            job.end(file, true, size, now, Ok(()))?;
            return Ok(Truncated::Done);
        }
        job.begin(TRUNCATE)?;
        let (at, result) = job.run(cut, MAX_LOGICAL, |job, at| job.free(at, MAX_LOGICAL));
        if at < MAX_LOGICAL && job.changed {
            // The survey has allowed all steps, so only a failed read or damage
            // comes here. A shorter part is no truncate.
            job.e.plan.spoil();
        }
        if at < MAX_LOGICAL {
            job.after = job.orphan;
        }
        job.end(file, at == MAX_LOGICAL, size, now, result)?;
        Ok(Truncated::Done)
    }

    /// Do a part of the work that the orphan records of the group name, in a plan of
    /// the caller: search from the position of `reclaimer` on, and reclaim the first
    /// inode that has something to do. See [`reclaim`](super::reclaim).
    ///
    /// Takes no new block, so it works in a full group. If the ring has no room, the
    /// error is [`PlanError::CheckpointRequired`]. `opens` tells which inodes are in
    /// use. An inode that `plan` itself has made also counts as in use, because its
    /// [`Unnamed`](super::opens::Unnamed) can still get a reference. A later plan
    /// removes it if it got none. Tell `opens` with [`Opens::settle`] when the plan ends.
    pub fn reclaim<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        opens: &mut Opens<'_>,
        reclaimer: &mut Reclaimer,
    ) -> Outcome<Reclaimed, D> {
        self.ledger.ready(self.writer, plan)?;
        if !opens.is_of(self.writer) {
            return Err(PlanError::Stale.into());
        }
        let mut view = plan.view(&mut *self.device, self.writer)?;
        let is_open = |n| opens.is_open(n) || plan.has_made(n);
        let found = reclaimer.find(&mut view, is_open, &mut self.work.lend());
        self.counts.add(&view.counts);
        match found? {
            Search::Found(inode) => self.reclaim_inode(plan, opens, inode),
            Search::Passed => Ok(Reclaimed::Passed),
            Search::Idle => Ok(Reclaimed::Idle),
        }
    }

    /// The same for one inode, to finish what [`FileError::Pending`] waits for.
    /// [`Reclaimed::Passed`] if there is nothing to do for it now, also for an inode
    /// without a name that `plan` has made.
    pub fn reclaim_inode<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        opens: &mut Opens<'_>,
        inode: u64,
    ) -> Outcome<Reclaimed, D> {
        if !opens.is_of(self.writer) {
            return Err(PlanError::Stale.into());
        }
        let mut job = self.job(plan, |e, told| {
            let kept = e.now(|e| e.pair(inode, told))?;
            if !kept.exists {
                return Err(NameError::NotFound.into());
            }
            Ok(kept.orphan)
        })?;
        let Some(orphan) = job.orphan else {
            return Ok(Reclaimed::Passed);
        };
        // The first reference to a new inode comes after the commit.
        let is_open = opens.is_open(inode) || job.e.plan.has_made(inode);
        let last = orphan.kind.is_unlinked() && !is_open;
        if !last && !orphan.kind.truncates() {
            return Ok(Reclaimed::Passed);
        }
        let before = job.record.blocks;
        let result = job.reclaim(&orphan, last);
        if job.changed {
            opens.change(inode);
        }
        if result.is_err() && !job.e.plan.is_spoiled() {
            job.e.ledger.rewind(job.e.writer, job.e.plan, &job.mark);
        }
        let blocks = before - job.record.blocks;
        Ok(match (result?, last) {
            (true, _) => Reclaimed::Part { inode, blocks },
            (false, true) => Reclaimed::Removed { inode, blocks },
            (false, false) => Reclaimed::Truncated { inode, blocks },
        })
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

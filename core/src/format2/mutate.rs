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
    alloc::{Allocation, Allocator, Content, Mark, Need, Plan, PlanError, Purpose, Request},
    envelope::{self, BODY, CHECKSUM, ENVELOPE, Envelope, MAX_LEVEL, Owner},
    error::Error,
    journal::{
        storage::{Pages, Resource, ResourceError},
        writer::GroupWriter,
    },
    mapping::{DIGEST, ITEM_HEADER, MAX_DIGEST_BLOCKS},
    names::{Ask, Judged, NameError, blame},
    namespace::Plot,
    node::NODE_CAPACITY,
    slotted::{self, SLOT},
    tree::{
        Cursor, Doubt, MAX_HEIGHT, Path, Root, Stop, Stops, Tree, child, descend, heir, only_child,
        settle_doubt,
    },
    view::{Counts, View, ViewError},
};
use crate::{Block, ReadBlocks};
use core::ops::{DerefMut, Range};

/// Pages of a working memory: two paths, a neighbor and two results.
pub const WORK_PAGES: usize = 2 * MAX_HEIGHT + 3;

/// Working memory of namespace operations, owned by the caller. Its size does
/// not depend on the group or its contents.
///
/// A value of this type has all pages in it, so a host that makes one moves
/// [`WORK_PAGES`] pages. One that cannot put them on its stack supplies the pages itself
/// and gives [`Work`] to the operations instead.
#[derive(Debug)]
pub struct Workspace {
    paths: [[Block; MAX_HEIGHT]; 2],
    near: Block,
    out: [Block; 2],
    notes: Notes,
}

impl Workspace {
    pub const fn new() -> Self {
        // From one constant of zeros the compiler clears the place where the value goes. With
        // the flags of a kernel it made the arrays one by one on the stack and copied them.
        const {
            Self {
                paths: [[[0; 4096]; MAX_HEIGHT]; 2],
                near: [0; 4096],
                out: [[0; 4096]; 2],
                notes: Notes::EMPTY,
            }
        }
    }
}

impl Default for Workspace {
    fn default() -> Self {
        Self::new()
    }
}

/// What the operations note beside the pages of their working memory: at most 1,920 bytes, for
/// each worker as the pages are.
///
/// They stay empty until their first use, which fills them where they are.
#[derive(Debug)]
pub struct Notes(Noted);

/// Every byte of an empty workspace is zero or has no meaning, so the compiler clears a new
/// one where the host wants it. With any other byte it makes all pages on the stack and copies
/// them. The representation gives `Empty` the tag zero, which an `Option` does not promise.
/// The core cannot allocate, so both forms have the size of the larger one.
#[derive(Debug)]
#[repr(u8)]
#[allow(clippy::large_enum_variant)]
enum Noted {
    Empty,
    Filled(Filled),
}

#[derive(Debug)]
struct Filled {
    marks: Marks,
    /// Belongs to the running operation on names, which sets it before it reads it.
    plot: Plot,
}

/// The part of [`Notes`] about the pages and the plan.
#[derive(Debug)]
pub(crate) struct Marks {
    /// The blocks of the two paths. Each walk begins with an empty one.
    walks: [Path; 2],
    /// A failed check that waits for the end of the operation, see [`Editor::explain`].
    pending: Option<Pending>,
    /// Belongs to the running operation, from its reservation on.
    pub(crate) taken: Taken,
}

/// What an operation has taken from the plan, and the plan as it was before.
#[derive(Debug)]
pub(crate) struct Taken {
    pub(crate) mark: Mark,
    /// Blocks for the insertion on each side, and for the orphan record of an inode that
    /// loses its name.
    pub(crate) pools: [Pool; 3],
}

impl Noted {
    const NEW: Self = Self::Filled(Filled {
        marks: Marks {
            walks: [Path::EMPTY; 2],
            pending: None,
            taken: Taken {
                mark: Mark::NONE,
                pools: [Pool::NONE; 3],
            },
        },
        plot: Plot::NONE,
    });
}

impl Notes {
    const EMPTY: Self = Self(Noted::Empty);

    pub const fn new() -> Self {
        Self::EMPTY
    }

    /// Its own frame, so that nothing of it is left under an operation.
    #[inline(never)]
    fn fill(&mut self) -> &mut Filled {
        if matches!(self.0, Noted::Empty) {
            self.0 = Noted::NEW;
        }
        match &mut self.0 {
            Noted::Filled(filled) => filled,
            Noted::Empty => unreachable!(),
        }
    }
}

impl Default for Notes {
    fn default() -> Self {
        Self::new()
    }
}

/// A working memory in pages of the host. It is a few references, so it costs nothing to
/// make one for each call. What the pages and the notes hold between two calls is of no
/// interest, also after a failure. Two operations at a time need two.
///
/// ```
/// # use astrafs_core::format2::mutate::{Notes, WORK_PAGES, Work};
/// // Any memory will do: the host allocates it in place, zeroed or not.
/// let mut memory = vec![0; WORK_PAGES * 4096];
/// let mut notes = Notes::new();
/// let work = Work::new(memory.as_chunks_mut().0, &mut notes);
/// assert!(work.is_ok());
/// let few = Work::new(memory[4096..].as_chunks_mut().0, &mut notes);
/// assert!(few.is_err());
/// ```
#[derive(Debug)]
pub struct Work<'w> {
    /// The checked blocks of two paths.
    paths: &'w mut [[Block; MAX_HEIGHT]; 2],
    /// A neighbor, or the page of a point lookup.
    pub(crate) near: &'w mut Block,
    out: &'w mut [Block; 2],
    pub(crate) notes: &'w mut Marks,
    /// Until the operation takes it.
    pub(crate) plot: Option<&'w mut Plot>,
}

impl<'w> Work<'w> {
    /// Use the first [`WORK_PAGES`] of `pages`. Fewer are refused, before anything is read
    /// or changed.
    pub fn new(pages: &'w mut [Block], notes: &'w mut Notes) -> Result<Self, ResourceError> {
        let few = ResourceError {
            resource: Resource::Pages,
            limit: pages.len() as u64,
            needed: WORK_PAGES as u64,
        };
        Self::carve(pages, notes).ok_or(few)
    }

    fn carve(pages: &'w mut [Block], notes: &'w mut Notes) -> Option<Self> {
        let (paths, rest) = pages.split_at_mut_checked(2 * MAX_HEIGHT)?;
        let paths = paths.as_chunks_mut().0.first_chunk_mut()?;
        let (near, rest) = rest.split_first_mut()?;
        let out = rest.first_chunk_mut()?;
        // Nothing is refused from here on, so the notes can change.
        let notes = notes.fill();
        Some(Self {
            paths,
            near,
            out,
            notes: &mut notes.marks,
            plot: Some(&mut notes.plot),
        })
    }

    /// The pages of one path, for a cursor. They describe no walk any more.
    pub(crate) const fn pages(&mut self, side: usize) -> &mut [Block; MAX_HEIGHT] {
        self.notes.walks[side].clear();
        &mut self.paths[side]
    }

    /// An ordered walk in the pages of `side`, which describe no other walk any more. Its
    /// position lies here, too.
    #[inline(always)]
    pub(crate) fn cursor<K: Tree, D: ReadBlocks>(
        &mut self,
        view: &View<'_, D>,
        side: usize,
        root: &Root<K>,
        start: u64,
    ) -> Walker<'_, K> {
        let frames = self.notes.walks[side].reuse();
        Cursor::over(view, root, start, &mut self.paths[side], frames)
    }

    /// The pages of one path, with the page for point lookups beside it.
    pub(crate) const fn split(&mut self, side: usize) -> (&mut [Block; MAX_HEIGHT], &mut Block) {
        self.notes.walks[side].clear();
        (&mut self.paths[side], self.near)
    }

    /// Walk to the place of `key` and keep the path on `side`. The other side stays as it
    /// is. The caller settles.
    pub(crate) fn walk<K: Tree, D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
        side: usize,
        root: &Root<K>,
        key: u64,
    ) -> Result<(), ViewError<D::Error>> {
        let (pages, path) = (&mut self.paths[side], &mut self.notes.walks[side]);
        descend(view, root, key, pages, path)
    }

    /// The last walk on `side`. Empty if there is none, if it has failed, or if something
    /// else has had the pages since.
    pub(crate) const fn path(&self, side: usize) -> &Path {
        &self.notes.walks[side]
    }

    /// The bytes of block `at` of that walk.
    pub(crate) const fn page(&self, side: usize, at: usize) -> &Block {
        &self.paths[side][at]
    }

    /// The leaf of that walk with its bytes.
    pub(crate) fn leaf(&self, side: usize) -> Option<(&Stop, &Block)> {
        let path = self.path(side);
        let at = path.depth().checked_sub(1)?;
        Some((path.stop(at)?, self.page(side, at)))
    }

    /// The first output page with a copy of the leaf of that walk, if the leaf has the key.
    /// Also its address, and the index of the item.
    pub(crate) fn copy_found(&mut self, side: usize) -> Option<(u64, usize, &mut Block)> {
        let path = &self.notes.walks[side];
        let leaf = path.leaf().filter(|l| l.exact)?;
        let out = &mut self.out[0];
        out.copy_from_slice(&self.paths[side][path.depth() - 1]);
        Some((leaf.address, leaf.index(), out))
    }

    /// Where the leaf of that walk lies.
    pub(crate) fn place(&self, side: usize) -> Option<u64> {
        self.path(side).leaf().map(|l| l.address)
    }
}

pub(crate) mod sealed {
    pub trait Sealed {}
}

/// A cursor in working memory.
pub(crate) type Walker<'w, K> = Cursor<'w, K, &'w mut Stops>;

/// A working memory: a [`Workspace`], a [`Work`] in pages of the host, or something that
/// leads to one.
pub trait Memory: sealed::Sealed {
    fn lend(&mut self) -> Work<'_>;
}

impl sealed::Sealed for Workspace {}
impl Memory for Workspace {
    fn lend(&mut self) -> Work<'_> {
        let notes = self.notes.fill();
        Work {
            paths: &mut self.paths,
            near: &mut self.near,
            out: &mut self.out,
            notes: &mut notes.marks,
            plot: Some(&mut notes.plot),
        }
    }
}

impl sealed::Sealed for Work<'_> {}
impl Memory for Work<'_> {
    fn lend(&mut self) -> Work<'_> {
        Work {
            paths: self.paths,
            near: self.near,
            out: self.out,
            notes: self.notes,
            plot: self.plot.as_deref_mut(),
        }
    }
}

impl<T: DerefMut<Target: Memory>> sealed::Sealed for T {}
impl<T: DerefMut<Target: Memory>> Memory for T {
    fn lend(&mut self) -> Work<'_> {
        self.deref_mut().lend()
    }
}

/// A page that the search for the source of an error can use, because nobody needs what is
/// in it any more.
pub(crate) trait Scratch {
    fn scratch(&mut self) -> &mut Block;
}

impl Scratch for Block {
    fn scratch(&mut self) -> &mut Block {
        self
    }
}

impl Scratch for Work<'_> {
    fn scratch(&mut self) -> &mut Block {
        self.near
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

/// The entry of a new block, for the node above.
type Carried = (u64, [u8; 16]);

/// New blocks for one insertion, allocated before the first change.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Pool {
    blocks: [u64; MAX_FRESH],
    count: usize,
    taken: usize,
}

impl Pool {
    pub(crate) const NONE: Self = Self {
        blocks: [0; MAX_FRESH],
        count: 0,
        taken: 0,
    };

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

/// What the insertion at the end of a walk needs. The walk itself stays in the working
/// memory.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ready {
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

impl Change {
    pub(crate) const NONE: Self = Self {
        root: None,
        added: 0,
        removed: 0,
    };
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

impl<E> From<ViewError<E>> for PrepareError<E> {
    fn from(error: ViewError<E>) -> Self {
        Self::Plan(PlanError::View(error))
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
    pub(crate) work: Work<'e>,
    pub(crate) counts: &'e mut Counts,
    /// A change has begun and failed, so the plan is of no use after
    /// [`Self::concluded`].
    pub(crate) broken: bool,
    /// While a removal only finds out what it would take out of a tree. `None` for
    /// every change.
    pub(crate) gone: Option<&'e mut Gone>,
}

/// A failed check of an operation whose source is not known yet. Another one is in the
/// ledger, about a block that the bitmap does not have.
#[derive(Debug, Clone, Copy)]
enum Pending {
    /// Of one block of a tree.
    Block(Doubt),
    /// Of two numbers that should agree.
    Rule(Error, Ask),
}

/// What a removal takes out of a leaf, and what it puts there.
struct Less<'a> {
    skip: Range<usize>,
    adds: &'a [Add<'a>],
    /// Sparse blocks take in a neighbor.
    merges: bool,
}

/// A root that is left with one of its children, which takes its place.
#[derive(Clone, Copy)]
struct Single {
    own: Stop,
    /// Where the root is on the walk.
    at: usize,
    index: usize,
    /// The child has taken in the other one.
    joined: bool,
}

/// What becomes of a block that loses something.
enum Alone {
    /// It is written.
    Done,
    /// It has nothing left.
    Empty,
    /// A root with only the child at this index.
    Single(usize),
    /// It should take in a neighbor.
    Sparse,
}

/// What a level of a walk loses to a removal below it.
enum Lost {
    /// Nothing changes further up.
    Nothing,
    /// The block stays, and its entry above changes.
    Entry,
    /// This block leaves the tree. It lies in the page of the walk, or else in the one of
    /// the neighbor.
    Block(Stop, bool),
    /// The root is left with one child.
    Root(Single),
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

impl<'e, 'a, 's, 'l, 'p, D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>
    Editor<'e, 'a, 's, 'l, 'p, D, P, Q>
{
    pub(crate) fn new(
        device: &'e mut D,
        writer: &'e GroupWriter<'a, 's, P>,
        ledger: &'e mut Allocator<'l>,
        plan: &'e mut Plan<'p, Q>,
        work: Work<'e>,
        counts: &'e mut Counts,
    ) -> Self {
        work.notes.pending = None;
        ledger.forget_doubt();
        Self {
            device,
            writer,
            ledger,
            plan,
            work,
            counts,
            gone: None,
            broken: false,
        }
    }
}

impl<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized> Editor<'_, '_, '_, '_, '_, D, P, Q> {
    /// Run `f` on the plan's view and count its work. What `f` does not settle itself is
    /// pending afterwards, see [`Self::concluded`].
    pub(crate) fn look<R>(&mut self, f: impl FnOnce(&mut View<'_, D>, &mut Work<'_>) -> R) -> R {
        let mut view = View::planned(&mut *self.device, self.writer, &*self.plan);
        let result = f(&mut view, &mut self.work);
        self.counts.add(&view.counts);
        if let Some(doubt) = view.take_doubt() {
            self.work.notes.pending = Some(Pending::Block(doubt));
        }
        result
    }

    /// Two numbers that must agree do not. Operations keep them in step, so
    /// the committed state is wrong, unless the caller has staged something
    /// itself. Then `ask` has to find the damage in the committed state, as soon as the
    /// operation is [concluded](Self::concluded). It may use all working pages.
    pub(crate) fn damaged(&mut self, error: Error, ask: Ask) -> ViewError<D::Error> {
        if self.plan.consistent() {
            self.writer.fault();
            return ViewError::Structure(error);
        }
        self.work.notes.pending = Some(Pending::Rule(error, ask));
        ViewError::Structure(error)
    }

    /// The same for the record of a file, where nothing has to wait for the end of an
    /// operation.
    pub(crate) fn damaged_file(
        &mut self,
        error: Error,
        mut ask: impl FnMut(&mut View<'_, D>, &mut Work<'_>) -> Result<Judged<()>, NameError<D::Error>>,
    ) -> ViewError<D::Error> {
        if self.plan.consistent() {
            self.writer.fault();
            return ViewError::Structure(error);
        }
        self.look(|view, work| blame(view, error, |view| ask(view, work)))
    }

    /// End an operation or a part of one. If a check in it has failed, this says whose
    /// failure that was, before anything else happens. Everything below leaves that to the
    /// outermost caller, whose frame is then the only one under the search. The part of the
    /// plan that a change has left half done is no use.
    #[inline(always)]
    pub(crate) fn concluded<T, E: From<ViewError<D::Error>>>(
        &mut self,
        result: Result<T, E>,
    ) -> Result<T, E> {
        let result = match result {
            Err(_) if self.is_pending() => Err(self.explain().into()),
            result => result,
        };
        if core::mem::take(&mut self.broken) {
            self.plan.spoil();
        }
        result
    }

    /// Do an operation and [conclude](Self::concluded) it.
    #[inline(always)]
    pub(crate) fn run<T, E: From<ViewError<D::Error>>>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        let result = f(self);
        self.concluded(result)
    }

    /// Do a part of an operation and [conclude](Self::concluded) it.
    pub(crate) fn now<T, E: From<ViewError<D::Error>>>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        let result = f(self);
        self.concluded(result)
    }

    /// Whether a failed check waits for [`Self::explain`].
    pub(crate) const fn is_pending(&self) -> bool {
        self.work.notes.pending.is_some() || self.ledger.has_doubt()
    }

    /// Say whose failure the last failed check was. Nothing has changed since. The search
    /// can take as much stack as the walk that has failed, and that one is over.
    #[cold]
    #[inline(never)]
    pub(crate) fn explain(&mut self) -> ViewError<D::Error> {
        if self.ledger.has_doubt() {
            return self.ledger.explain(self.device, self.writer, self.plan);
        }
        self.explain_pending()
    }

    #[inline(never)]
    fn explain_pending(&mut self) -> ViewError<D::Error> {
        let Self {
            device,
            writer,
            plan,
            work,
            ..
        } = self;
        let mut view = View::planned(&mut **device, *writer, &**plan);
        let error = match &work.notes.pending {
            Some(Pending::Block(doubt)) => settle_doubt(&mut view, doubt, work.near),
            Some(Pending::Rule(error, ask)) => {
                let (error, ask) = (*error, *ask);
                blame(&mut view, error, |view| ask.put(view, work))
            }
            None => ViewError::Stopped,
        };
        work.notes.pending = None;
        self.counts.add(&view.counts);
        error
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
    pub(crate) fn stage(&mut self, address: u64, out: usize) -> Result<(), PlanError<D::Error>> {
        if self.gone.is_some() {
            return Ok(());
        }
        let image = &self.work.out[out];
        self.ledger.stage(self.writer, self.plan, address, image)
    }

    /// Stage the output pages that have an address, the first one first.
    fn stage_both(&mut self, packed: [Option<u64>; 2]) -> Result<(), PlanError<D::Error>> {
        for (out, address) in packed.into_iter().enumerate() {
            if let Some(address) = address {
                self.stage(address, out)?;
            }
        }
        Ok(())
    }

    /// Take the block of `stop` out of the tree. `None` names the neighbor
    /// page, else the page of the path.
    #[inline(never)]
    fn retire<K: Tree>(
        &mut self,
        root: &Root<K>,
        stop: &Stop,
        page: Option<(usize, usize)>,
    ) -> Result<(), PlanError<D::Error>> {
        if let Some(gone) = &mut self.gone {
            gone.blocks[gone.count] = stop.address;
            gone.count += 1;
            return Ok(());
        }
        let page = match page {
            Some((side, at)) => self.work.page(side, at),
            None => &*self.work.near,
        };
        let mut claim = stop.claim(root, page, self.plan.stamp());
        self.ledger
            .retire(self.device, self.writer, self.plan, &mut claim)
    }

    /// Add `need` to the promise of the plan.
    pub(crate) fn promise(&mut self, need: &Need) -> Result<(), PlanError<D::Error>> {
        self.ledger.join(self.device, self.writer, self.plan, need)
    }

    pub(crate) fn choose(&mut self, request: &Request) -> Result<Allocation, PlanError<D::Error>> {
        self.ledger
            .allocate(self.device, self.writer, self.plan, request)
    }

    /// Give up the only block of a tree, at the end of the path on `side`.
    pub(crate) fn retire_leaf<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
    ) -> Result<(), PlanError<D::Error>> {
        let path = self.work.path(side);
        let Some(leaf) = path.leaf().copied() else {
            return Ok(());
        };
        let page = Some((side, path.depth() - 1));
        self.retire(root, &leaf, page)
    }

    /// Walk to the place of `key` and keep the path on `side`.
    #[inline(never)]
    pub(crate) fn walk<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        key: u64,
    ) -> Result<(), PlanError<D::Error>> {
        let result = self.look(|view, work| work.walk(view, side, root, key));
        result.map_err(PlanError::View)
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
        let Some(root) = root else {
            self.work.pages(side);
            return Ok(Ready {
                fresh: 1,
                too_high: false,
            });
        };
        self.walk(side, root, key)?;
        Ok(self.count_fresh::<K>(side, root.level(), length))
    }

    /// The new blocks for one more item at the end of the walk on `side`.
    fn count_fresh<K: Tree>(&self, side: usize, level: u8, length: usize) -> Ready {
        let mut fresh = 0;
        let path = self.work.path(side);
        for at in (0..path.depth()).rev() {
            let Some(stop) = path.stop(at) else { break };
            let shape = Shape::of::<K>(stop.level);
            let mut items = Items::new(shape, self.work.page(side, at), stop.count());
            items.skip = (stop.index(), usize::from(stop.exact));
            let length = if stop.level == 0 { length } else { 16 };
            if items.used() + shape.space(length) <= shape.capacity() {
                return Ready {
                    fresh,
                    too_high: false,
                };
            }
            fresh += 1;
        }
        Ready {
            fresh: fresh + 1,
            too_high: level == MAX_LEVEL,
        }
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
        key: u64,
        body: &[u8],
        pool: &mut Pool,
    ) -> Result<Change, PlanError<D::Error>> {
        let leaf = self.work.path(side).leaf();
        let skip = leaf.map_or(0..0, |l| l.index()..l.index() + usize::from(l.exact));
        self.grow(side, root, skip, &[(key, body)], pool)
    }

    /// The new blocks that [`Self::splice`] takes, and whether the tree would
    /// need a ninth level.
    pub(crate) fn measure_splice<K: Tree>(
        &self,
        side: usize,
        root: &Root<K>,
        skip: Range<usize>,
        adds: &[Add<'_>],
    ) -> (usize, bool) {
        let mut fresh = 0;
        let path = self.work.path(side);
        for at in (0..path.depth()).rev() {
            let Some(stop) = path.stop(at) else { break };
            let shape = Shape::of::<K>(stop.level);
            let mut items = Items::new(shape, self.work.page(side, at), stop.count());
            let entry = [(0, &[0; 16][..])];
            if stop.level == 0 {
                items.skip = (skip.start, skip.len());
                items.add = (skip.start, adds);
            } else {
                items.add = (stop.index() + 1, &entry);
            }
            if items.fits() {
                return (fresh, false);
            }
            fresh += 1;
        }
        (fresh + 1, root.level() == MAX_LEVEL)
    }

    /// Put `adds`, at most four, in the place of the items `skip` of the leaf
    /// at the end of the walk on `side`. The leaf splits or merges as its new contents ask.
    /// The keys must belong into that leaf. Not all of the tree may go through
    /// an empty `adds` unless the caller takes an empty tree.
    pub(crate) fn splice<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        skip: Range<usize>,
        adds: &[Add<'_>],
        pool: &mut Pool,
    ) -> Result<Change, PlanError<D::Error>> {
        let Some((leaf, page)) = self.work.leaf(side) else {
            return self.grow(side, root, skip, adds, pool);
        };
        let mut items = Items::new(Shape::of::<K>(0), page, leaf.count());
        items.skip = (skip.start, skip.len());
        items.add = (skip.start, adds);
        // A key below all separators has to lower them, so it never merges.
        let path = self.work.path(side);
        let below = path.stops().any(|s| s.below);
        let shrinks = items.len() == 0 || (path.depth() > 1 && items.is_sparse() && !below);
        if shrinks {
            self.shrink(side, root, skip, adds, true)
        } else {
            self.grow(side, root, skip, adds, pool)
        }
    }

    /// The same without a look at any neighbor: a block that ends up sparse stays
    /// as it is, and an empty one leaves the tree.
    pub(crate) fn trim<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        skip: Range<usize>,
        adds: &[Add<'_>],
        pool: &mut Pool,
    ) -> Result<Change, PlanError<D::Error>> {
        let leaf = self.work.path(side).leaf();
        let all = leaf.is_some_and(|l| l.count() == skip.len());
        if all && adds.is_empty() {
            self.shrink(side, root, skip, adds, false)
        } else {
            self.grow(side, root, skip, adds, pool)
        }
    }

    /// Change a leaf that keeps its place, or splits. It never merges, whatever
    /// it holds afterwards.
    pub(crate) fn grow<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        skip: Range<usize>,
        adds: &[Add<'_>],
        pool: &mut Pool,
    ) -> Result<Change, PlanError<D::Error>> {
        let (mut address, mut level) = (root.address(), root.level());
        let mut added = 0;
        let mut carry = None;
        let depth = self.work.path(side).depth();
        for at in (0..depth).rev() {
            let packed = self.compose(side, root, at, (skip.clone(), adds), &mut carry, pool)?;
            self.stage_both(packed)?;
            added += u64::from(carry.is_some());
        }
        if depth == 0 || carry.is_some() {
            address = pool.take()?;
            level = self.compose_root(root, address, adds, carry);
            self.stage(address, 0)?;
            added += 1;
        }
        Ok(Change {
            root: Some((address, level)),
            added,
            removed: 0,
        })
    }

    /// Pack what block `at` of the walk becomes, and with a split the new block on its
    /// right. Gives the addresses of the output pages, `None` for a page that is not to be
    /// staged. `carry` is the entry of the new block below and becomes the one of the new
    /// block here.
    #[inline(never)]
    fn compose<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        at: usize,
        (skip, adds): (Range<usize>, &[Add<'_>]),
        carry: &mut Option<Carried>,
        pool: &mut Pool,
    ) -> Result<[Option<u64>; 2], PlanError<D::Error>> {
        let below = carry.take();
        let Some(own) = self.work.path(side).stop(at).copied() else {
            return Ok([None; 2]);
        };
        let page = &self.work.paths[side][at];
        let mut items = Items::new(Shape::of::<K>(own.level), page, own.count());
        let up;
        if own.level == 0 {
            items.skip = (skip.start, skip.len());
            items.add = (skip.start, adds);
        } else if let Some((key, entry)) = &below {
            up = [(*key, &entry[..])];
            items.add = (own.index() + 1, &up);
        }
        let low = adds.first().map(|a| a.0).filter(|_| own.below);
        let count = items.len();
        let changes = !items.add.1.is_empty() || items.skip.1 != 0;
        let header = self.header::<K>(root.owner(), own.address, own.level);
        if items.fits() {
            let stays = !changes && low.is_none();
            if !stays {
                items.pack(0..count, &header, low, &mut self.work.out[0]);
            }
            return Ok([(!stays).then_some(own.address), None]);
        }
        let first_new = items.add.0;
        let last = first_new + items.add.1.len() == count;
        let append = K::APPEND && last && own.at_right_edge() && first_new > 0;
        let cut = if append { first_new } else { items.middle() };
        let new = pool.take()?;
        let next = Envelope {
            address: new,
            ..header
        };
        let (first, _) = items.get(cut);
        let [left, right] = &mut *self.work.out;
        items.pack(cut..count, &next, None, right);
        // A full block that only passes the new item on does not change.
        let stays = append && low.is_none() && items.skip.1 == 0;
        if !stays {
            items.pack(0..cut, &header, low, left);
        }
        *carry = Some((first, entry(first, new)));
        Ok([(!stays).then_some(own.address), Some(new)])
    }

    /// Pack a new root at `address` and give its level: the first leaf of an empty tree, or
    /// a node above the old root and the new block next to it.
    #[inline(never)]
    fn compose_root<K: Tree>(
        &mut self,
        root: &Root<K>,
        address: u64,
        adds: &[Add<'_>],
        carry: Option<Carried>,
    ) -> u8 {
        // Any page serves as the source of the entries.
        let near = &*self.work.near;
        let Some((key, right)) = carry else {
            let header = self.header::<K>(root.owner(), address, 0);
            let mut items = Items::new(Shape::of::<K>(0), near, 0);
            items.add = (0, adds);
            items.pack(0..adds.len(), &header, None, &mut self.work.out[0]);
            return 0;
        };
        let level = root.level() + 1;
        let header = self.header::<K>(root.owner(), address, level);
        let left = entry(0, root.address());
        let both = [(0, &left[..]), (key, &right[..])];
        let mut items = Items::new(Shape::NODE, near, 0);
        items.add = (0, &both);
        items.pack(0..2, &header, None, &mut self.work.out[0]);
        level
    }

    /// The index of the item `old`, if the prepared leaf can give it up for an
    /// item of `length` bytes. Then no block has to split or merge.
    pub(crate) fn spare<K: Tree>(&self, side: usize, old: u64, length: usize) -> Option<usize> {
        let (stop, page) = self.work.leaf(side)?;
        if stop.exact {
            return None;
        }
        let shape = Shape::of::<K>(0);
        let gone = (0..stop.count()).find(|i| shape.item(page, *i).0 == old)?;
        let mut items = Items::new(shape, page, stop.count());
        items.skip = (gone, 1);
        let used = items.used() + shape.space(length);
        let sparse = self.work.path(side).depth() > 1 && 3 * used < shape.capacity();
        (used <= shape.capacity() && !sparse).then_some(gone)
    }

    /// Put a new item in the place that [`Self::spare`] found. A key below the
    /// first separator of a node above lowers it.
    pub(crate) fn exchange<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        gone: usize,
        key: u64,
        body: &[u8],
    ) -> Result<(), PlanError<D::Error>> {
        let Some(at) = self.work.path(side).depth().checked_sub(1) else {
            return Ok(());
        };
        let Some(stop) = self.work.path(side).stop(at).copied() else {
            return Ok(());
        };
        let page = &self.work.paths[side][at];
        let mut items = Items::new(Shape::of::<K>(0), page, stop.count());
        items.skip = (gone, 1);
        let new = [(key, body)];
        items.add = (stop.index() - usize::from(gone < stop.index()), &new);
        let header = self.header::<K>(root.owner(), stop.address, 0);
        items.pack(0..items.len(), &header, None, &mut self.work.out[0]);
        self.stage(stop.address, 0)?;
        for at in (0..at).rev() {
            let stop = self.work.path(side).stop(at).copied();
            let Some(own) = stop.filter(|s| s.below) else {
                continue;
            };
            let items = Items::new(Shape::NODE, &self.work.paths[side][at], own.count());
            let header = self.header::<K>(root.owner(), own.address, own.level);
            items.pack(0..items.len(), &header, Some(key), &mut self.work.out[0]);
            self.stage(own.address, 0)?;
        }
        Ok(())
    }

    /// Remove `key`. `None` if the tree does not have it.
    #[inline(never)]
    pub(crate) fn remove<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        key: u64,
    ) -> Result<Option<Change>, PlanError<D::Error>> {
        self.walk(side, root, key)?;
        let Some(leaf) = self.work.path(side).leaf().filter(|l| l.exact) else {
            return Ok(None);
        };
        let skip = leaf.index()..leaf.index() + 1;
        self.shrink(side, root, skip, &[], true).map(Some)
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
            work: self.work.lend(),
            counts: &mut *self.counts,
            gone: Some(&mut gone),
            broken: false,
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
        skip: Range<usize>,
        adds: &[Add<'_>],
        merges: bool,
    ) -> Result<Change, PlanError<D::Error>> {
        let mut change = Change {
            root: Some((root.address(), root.level())),
            added: 0,
            removed: 0,
        };
        let less = Less { skip, adds, merges };
        let mut single = None;
        self.thin(side, root, &less, &mut change, &mut single)?;
        if let Some(single) = &single {
            self.succeed(root, side, single, &mut change)?;
        }
        Ok(change)
    }

    /// The part of [`Self::shrink`] below the root, and the root unless one child is left.
    #[inline(never)]
    fn thin<K: Tree>(
        &mut self,
        side: usize,
        root: &Root<K>,
        less: &Less<'_>,
        change: &mut Change,
        single: &mut Option<Single>,
    ) -> Result<(), PlanError<D::Error>> {
        let mut above = None;
        for at in (0..self.work.path(side).depth()).rev() {
            let mut lost = Lost::Nothing;
            self.lose(root, (side, at), less, &mut above, &mut lost)?;
            match &lost {
                Lost::Nothing => break,
                Lost::Entry => {}
                Lost::Root(found) => {
                    *single = Some(*found);
                    break;
                }
                Lost::Block(stop, page) => {
                    self.retire(root, stop, page.then_some((side, at)))?;
                    change.removed += 1;
                    if at == 0 {
                        change.root = None;
                    }
                }
            }
        }
        Ok(())
    }

    /// What [`Self::thin`] does at block `at` of the walk, without what the allocator has to
    /// do for a block that leaves the tree. `above` says what the level below has left to
    /// do, and then what this one leaves.
    #[inline(never)]
    fn lose<K: Tree>(
        &mut self,
        root: &Root<K>,
        place: (usize, usize),
        less: &Less<'_>,
        above: &mut Option<Above>,
        lost: &mut Lost,
    ) -> Result<(), PlanError<D::Error>> {
        let mut packed = [None; 2];
        *lost = self.compose_less(root, place, less, above, &mut packed)?;
        self.stage_both(packed)
    }

    /// The part of [`Self::lose`] that decides and packs. `packed` gets the addresses of the
    /// output pages with new contents.
    #[inline(never)]
    fn compose_less<K: Tree>(
        &mut self,
        root: &Root<K>,
        (side, at): (usize, usize),
        less: &Less<'_>,
        above: &mut Option<Above>,
        packed: &mut [Option<u64>; 2],
    ) -> Result<Lost, ViewError<D::Error>> {
        let Some(own) = self.work.path(side).stop(at).copied() else {
            return Ok(Lost::Nothing);
        };
        let below = *above;
        let up = at.checked_sub(1);
        let mine = up.and_then(|up| self.work.path(side).stop(up).map(Stop::index));
        match (
            self.alone(root, (side, at), &own, less, below, packed),
            mine,
        ) {
            (Alone::Done, _) | (Alone::Sparse, None) => Ok(Lost::Nothing),
            (Alone::Empty, mine) => {
                *above = mine.map(Above::Drop);
                Ok(Lost::Block(own, true))
            }
            (Alone::Single(index), _) => Ok(Lost::Root(Single {
                own,
                at,
                index,
                joined: matches!(below, Some(Above::Join(_))),
            })),
            (Alone::Sparse, Some(mine)) => {
                // Take in the block before, or after the first one.
                let other = if mine > 0 { mine - 1 } else { 1 };
                let near = self.beside(root, (side, at), other)?;
                let first = other < mine;
                let key = self.share(
                    root,
                    (side, at),
                    [&own, &near],
                    (first, less, below),
                    packed,
                );
                let place = mine.max(other);
                *above = Some(match key {
                    Some(key) => Above::Rekey(place, key),
                    None => Above::Join(place),
                });
                Ok(match key {
                    Some(_) => Lost::Entry,
                    None => Lost::Block(if first { own } else { near }, first),
                })
            }
        }
    }

    /// Read the neighbor `other` of block `at` of the walk into the page for that.
    #[inline(never)]
    fn beside<K: Tree>(
        &mut self,
        root: &Root<K>,
        (side, at): (usize, usize),
        other: usize,
    ) -> Result<Stop, ViewError<D::Error>> {
        self.look(|view, work| {
            let node = &work.paths[side][at - 1];
            let parent = work.notes.walks[side].stop(at - 1);
            let parent = parent.ok_or(ViewError::Stopped)?;
            child(view, root, parent, node, other, work.near)
        })
    }

    /// Write the block `own` of the walk without what goes, if that needs no other block.
    #[inline(never)]
    fn alone<K: Tree>(
        &mut self,
        root: &Root<K>,
        (side, at): (usize, usize),
        own: &Stop,
        less: &Less<'_>,
        above: Option<Above>,
        packed: &mut [Option<u64>; 2],
    ) -> Alone {
        let shape = Shape::of::<K>(own.level);
        let page = &self.work.paths[side][at];
        let mut items = Items::new(shape, page, own.count());
        let (body, new);
        match above {
            None => {
                items.skip = (less.skip.start, less.skip.len());
                items.add = (less.skip.start, less.adds);
            }
            Some(Above::Drop(i) | Above::Join(i)) => items.skip = (i, 1),
            Some(Above::Rekey(i, key)) => {
                body = entry(key, key_of(&shape.item(page, i).1[8..]));
                new = [(key, &body[..])];
                items.skip = (i, 1);
                items.add = (i, &new);
            }
        }
        if items.len() == 0 {
            return Alone::Empty;
        }
        if at == 0 && own.level > 0 && items.len() == 1 {
            // The other one of its two children.
            return Alone::Single(usize::from(items.skip == (0, 1)));
        }
        let up = at.checked_sub(1);
        let parent = up.and_then(|up| self.work.path(side).stop(up));
        let neighbors = parent.map_or(0, |p| p.count() - 1);
        let settled = !less.merges || matches!(above, Some(Above::Rekey(..))) || !items.is_sparse();
        if !settled && neighbors != 0 {
            return Alone::Sparse;
        }
        let header = self.header::<K>(root.owner(), own.address, own.level);
        items.pack(0..items.len(), &header, None, &mut self.work.out[0]);
        packed[0] = Some(own.address);
        Alone::Done
    }

    /// Put the items of the sparse block `own` and of its neighbor `near` into the left one
    /// of the two, or share them out if one block does not hold them. Then this gives the
    /// first key of the right one. `first` says that the neighbor is the left one.
    #[inline(never)]
    fn share<K: Tree>(
        &mut self,
        root: &Root<K>,
        (side, at): (usize, usize),
        [own, near]: [&Stop; 2],
        (first, less, above): (bool, &Less<'_>, Option<Above>),
        packed: &mut [Option<u64>; 2],
    ) -> Option<u64> {
        let page = &self.work.paths[side][at];
        let mut both = Items {
            shape: Shape::of::<K>(own.level),
            parts: [(page, own.count()), (&*self.work.near, near.count())],
            // A node above a leaf only loses an entry here.
            skip: match above {
                Some(Above::Drop(i) | Above::Join(i) | Above::Rekey(i, _)) => (i, 1),
                None => (less.skip.start, less.skip.len()),
            },
            add: match above {
                Some(_) => (0, &[]),
                None => (less.skip.start, less.adds),
            },
        };
        let (left, right) = if first {
            both.parts.swap(0, 1);
            both.skip.0 += near.count();
            both.add.0 += near.count();
            (near, own)
        } else {
            (own, near)
        };
        let header = self.header::<K>(root.owner(), left.address, own.level);
        let count = both.len();
        if both.fits() {
            both.pack(0..count, &header, None, &mut self.work.out[0]);
            packed[0] = Some(left.address);
            return None;
        }
        let cut = both.middle();
        let next = self.header::<K>(root.owner(), right.address, own.level);
        let (key, _) = both.get(cut);
        let [out, more] = &mut *self.work.out;
        both.pack(0..cut, &header, None, out);
        both.pack(cut..count, &next, None, more);
        *packed = [Some(left.address), Some(right.address)];
        Some(key)
    }

    /// The new root in place of the old one `stop`, which keeps only the child
    /// at `index`: that child, or what follows a chain of nodes with one child
    /// each. Every block down to the new root is checked in the interval that
    /// it had below the old root, and the new root is an allocated block that
    /// this plan does not release.
    #[inline(never)]
    fn succeed<K: Tree>(
        &mut self,
        root: &Root<K>,
        side: usize,
        single: &Single,
        change: &mut Change,
    ) -> Result<(), PlanError<D::Error>> {
        let mut next = self.first_heir(root, side, single)?;
        self.retire(root, &single.own, Some((side, single.at)))?;
        change.removed += 1;
        // One that has taken in another block has two items at least. Without a change
        // it still shows its own alone.
        let whole = single.joined && self.gone.is_some();
        while !whole && next.level > 0 && next.count() == 1 {
            self.retire(root, &next, None)?;
            change.removed += 1;
            next = self.next_heir(root, &next)?;
        }
        change.root = Some((next.address, next.level));
        if self.gone.is_none() {
            self.keep(root, &next)?;
        }
        Ok(())
    }

    #[inline(never)]
    fn first_heir<K: Tree>(
        &mut self,
        root: &Root<K>,
        side: usize,
        single: &Single,
    ) -> Result<Stop, ViewError<D::Error>> {
        self.look(|view, work| {
            let node = &work.paths[side][single.at];
            heir(
                view,
                root,
                &single.own,
                node,
                single.index,
                single.joined,
                work.near,
            )
        })
    }

    #[inline(never)]
    fn next_heir<K: Tree>(
        &mut self,
        root: &Root<K>,
        old: &Stop,
    ) -> Result<Stop, ViewError<D::Error>> {
        self.look(|view, work| only_child(view, root, old, work.near))
    }

    /// Check that the block of `stop`, whose bytes are in the neighbor page, stays allocated.
    #[inline(never)]
    fn keep<K: Tree>(&mut self, root: &Root<K>, stop: &Stop) -> Result<(), PlanError<D::Error>> {
        let claim = stop.claim(root, self.work.near, self.plan.stamp());
        self.ledger
            .keep(self.device, self.writer, self.plan, &claim)
    }
}

// No item takes more than half of a leaf, which `Items::middle` relies on, and
// two blocks hold a full one with everything that one change adds: a mapping
// item of 64 blocks and the headers of two more parts.
const _: () = assert!(2 * (SLOT + 10 + super::dir::MAX_NAME) <= BODY);
const EXTENT: usize = SLOT + ITEM_HEADER + DIGEST * MAX_DIGEST_BLOCKS as usize;
const _: () = assert!(2 * EXTENT <= BODY && 2 * EXTENT + 2 * (SLOT + ITEM_HEADER) <= BODY);

#[cfg(test)]
mod tests;

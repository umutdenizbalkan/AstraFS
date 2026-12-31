// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Transaction-local allocation and release for one group (META2c.1).
//!
//! An [`Allocator`] is the group's ledger. It knows how much space the open
//! plans may still take and which blocks they chose. A [`Plan`] is one
//! transaction in the making: its staged bitmap blocks, tree blocks and
//! anchor, and the extents it releases. Nothing of a plan reaches the device
//! or any other reader before [`Allocator::commit`], and
//! [`Allocator::abort`] forgets it.
//!
//! **What decides.** A clear bit in the current bitmap makes a block free.
//! The current bitmap is the plan's own version, else the newest pin, else
//! the home. On top of that, a block chosen by any open plan is busy, and so
//! is a block that the live ring still depends on. A summary entry only says
//! where to look first, and the anchor's free count is not used at all.
//! Neither a promise nor a refusal of space rests on a summary: both count
//! clear bits.
//!
//! **What a run promises.** An allocation is one contiguous run inside one
//! bitmap block. It can be shorter than asked, down to the caller's minimum.
//! To go on, ask for the rest with the end of the run as the goal.
//!
//! **What a plan promises.** The space and the number of images come first
//! ([`Need`]), before any change. A plan belongs to the acknowledged state it
//! started from. When another transaction commits, it is stale and can only
//! be dropped.

use super::{
    anchor::Anchor,
    envelope::{self, Context, ENVELOPE, Envelope, Expect, Generation, INODE_SLOTS, Magic, Owner},
    error::{Error, Field, Problem, Structure, range},
    free::{Bitmap, Summary, SummaryEntry, assign},
    inode::{InodeLeaf, InodeRecord},
    journal::{
        descriptor::{Entry, Kind, MAX_IMAGES},
        image::{check_mappings, check_metadata_image, for_each_mapping_of},
        images::{Planned, by_home},
        storage::{Pages, Resource, ResourceError},
        writer::{Batch, Commit, CommitOrder, GroupWriter, Trigger, WriteError},
    },
    layout::{
        BITS_PER_BITMAP_BLOCK as BITS, GroupLayout, SUMMARY_ENTRIES_PER_BLOCK as PER_SUMMARY,
    },
    mapping::{Item, State as Mapped},
    tree::{BlockClaim, Evidence, ExtentClaim, names_committed, unwritten_before},
    view::{Counts, Origin, Staged, Stamp, View, ViewError, ViewStamp, fetch},
};
use crate::{Block, BlockDevice, ReadBlocks};

/// Why space is needed. Ordinary allocations leave the anchor's reserve
/// alone. The others may use it, each down to its own floor, so that a full
/// group can still delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// New files, new data, preallocation.
    Ordinary,
    /// New blocks of an overwrite, which frees the old ones. Leaves half of
    /// the reserve.
    Overwrite,
    /// Splits of tree blocks. Leaves a quarter of the reserve.
    TreeGrowth,
    /// Unlink, truncate and reclamation. May take the last block.
    Deletion,
}

const PURPOSES: usize = 4;

impl Purpose {
    const ALL: [Self; PURPOSES] = [
        Self::Ordinary,
        Self::Overwrite,
        Self::TreeGrowth,
        Self::Deletion,
    ];

    /// What this purpose leaves free of a reserve of `reserve` blocks. A
    /// policy in memory, not part of the format.
    pub const fn withheld(self, reserve: u64) -> u64 {
        match self {
            Self::Ordinary => reserve,
            Self::Overwrite => reserve / 2,
            Self::TreeGrowth => reserve / 4,
            Self::Deletion => 0,
        }
    }
}

/// The operations of the budget table in `doc/format1.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Create,
    LongSymlink,
    Link,
    Unlink,
    ReplacingRename,
    AttributeChange,
    WriteChunk,
    TruncateStep,
    FinalRemoval,
}

impl Operation {
    /// Logged blocks at most.
    pub const fn images(self) -> u16 {
        match self {
            Self::Create => 54,
            Self::LongSymlink => 56,
            Self::Link => 28,
            Self::Unlink => 53,
            Self::ReplacingRename => 81,
            Self::AttributeChange => 1,
            Self::WriteChunk => 98,
            Self::TruncateStep => 195,
            Self::FinalRemoval => 49,
        }
    }
}

/// The worst case of an operation, promised before it changes anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Need {
    images: u16,
    blocks: [u32; PURPOSES],
}

impl Need {
    /// `images` distinct metadata homes: tree blocks, bitmap blocks and the
    /// anchor.
    pub const fn images(images: u16) -> Self {
        Self {
            images,
            blocks: [0; PURPOSES],
        }
    }
    pub const fn operation(operation: Operation) -> Self {
        Self::images(operation.images())
    }
    /// Also `blocks` new blocks for `purpose`.
    #[must_use]
    pub const fn with(mut self, purpose: Purpose, blocks: u32) -> Self {
        self.blocks[purpose as usize] = blocks;
        self
    }
}

/// What the new blocks will hold. File data does not pass through the ring,
/// so it must also avoid the home of every live image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Content {
    Metadata,
    Data,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    /// Where to look first: from this block to the end of its bitmap block,
    /// then the part before it, then the following bitmap blocks around the
    /// group. Outside the dynamic area it means the start.
    pub goal: u64,
    /// The run to look for, at least 1.
    pub blocks: u32,
    /// The shortest acceptable run: 1 ..= `blocks`, and at most the 32,224
    /// blocks of one bitmap block.
    pub least: u32,
    pub purpose: Purpose,
    pub content: Content,
}

/// A run that a plan chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allocation {
    start: u64,
    blocks: u32,
}

impl Allocation {
    pub const fn start(&self) -> u64 {
        self.start
    }
    pub const fn blocks(&self) -> u32 {
        self.blocks
    }
    /// The block after the run, which is the goal for the rest.
    pub const fn end(&self) -> u64 {
        self.start + self.blocks as u64
    }
}

/// A run chosen by an open plan. Ledger storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reserved {
    plan: u64,
    start: u64,
    blocks: u32,
    content: Content,
    purpose: Purpose,
}

impl Default for Reserved {
    fn default() -> Self {
        Self {
            plan: 0,
            start: 0,
            blocks: 0,
            content: Content::Metadata,
            purpose: Purpose::Ordinary,
        }
    }
}

const fn overlap(a: u64, a_blocks: u32, b: u64, b_blocks: u32) -> bool {
    a < b + b_blocks as u64 && b < a + a_blocks as u64
}

/// A difference that an ordinary read found. The allocator corrects neither
/// the page nor the home: the next checkpoint that installs the bitmap block
/// rewrites its entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Report {
    /// A summary entry differs from its bitmap block, and no newer version
    /// explains it.
    Entry {
        bitmap: u64,
        stored: SummaryEntry,
        computed: SummaryEntry,
    },
    /// A summary block fails its checks. Its bitmap blocks are searched
    /// without hints.
    Summary(Error),
}

/// Work done by an allocator, by cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    /// Reads of summary homes.
    pub summary_reads: u64,
    /// Bitmap homes read because a hint pointed at them, or for a release.
    pub bitmap_reads: u64,
    /// Bitmap homes read although the hints said that they do not help.
    pub fallback_reads: u64,
    /// Bitmap homes read to count free blocks for a promise.
    pub count_reads: u64,
    /// Bitmap blocks searched, in memory or not.
    pub searched: u64,
    /// Differences reported.
    pub reports: u64,
}

/// Why a release was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseError {
    /// Outside the dynamic area, empty or past the end of the group.
    Range,
    /// This plan already releases it.
    Twice,
    /// An open plan has just allocated it.
    Fresh,
    /// This plan has staged a new version of it.
    Staged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanError<E> {
    /// A read or a check failed, or the group must be reopened.
    View(ViewError<E>),
    /// The plan or the claim belongs to another acknowledged state.
    Stale,
    /// The plan is sealed or finished, or the allocator is not this group's.
    Closed,
    /// An operation failed after its first change. The plan holds a part of it
    /// and can only be dropped.
    Unfinished,
    /// A checkpoint must come first. Nothing was issued, and the plan stays
    /// usable.
    CheckpointRequired(Trigger),
    /// The promise does not fit. `free` was confirmed from the bitmap.
    NoSpace {
        purpose: Purpose,
        needed: u64,
        free: u64,
        /// Promised to open plans.
        promised: u64,
        /// Kept from this purpose.
        withheld: u64,
    },
    /// The whole bitmap was searched and no block is free. A promise has
    /// counted its blocks before, so this means that the bitmap changed
    /// behind the group's writer. Real exhaustion is [`PlanError::NoSpace`].
    Exhausted,
    /// The whole bitmap was searched and every free run is shorter.
    Fragmented {
        longest: u32,
    },
    /// The work limit of one call ended first. This says nothing about free
    /// space. Repeat the call to go on: the count of a promise continues in
    /// the ledger, and a search continues in its plan, with the same goal or
    /// with `resume` as the goal.
    Budget {
        resume: u64,
    },
    /// More blocks than promised for this purpose, or an invalid request.
    Unreserved {
        purpose: Purpose,
        needed: u32,
        left: u64,
    },
    /// More images than promised, or more than one transaction can hold.
    Images {
        needed: usize,
        limit: usize,
    },
    Resource(ResourceError),
    Release {
        block: u64,
        reason: ReleaseError,
    },
    /// Not a tree block of this plan, or not the address of the image.
    Home {
        block: u64,
    },
    /// A new metadata block without an image.
    Unused {
        block: u64,
    },
    /// Data for a block that this plan has neither allocated for data nor
    /// converted, or whose new content is not at hand. At the commit also a
    /// mapping that contradicts what the plan has allocated, converted or
    /// released.
    Data {
        block: u64,
    },
    /// The new content of a block fails its own checks.
    Image(Error),
    Write(WriteError<E>),
}

impl<E> From<ViewError<E>> for PlanError<E> {
    fn from(error: ViewError<E>) -> Self {
        Self::View(error)
    }
}

/// Caller-owned memory of one plan.
#[derive(Debug)]
pub struct PlanStorage<'a, P: Pages + ?Sized> {
    /// One page per promised image, reserved when the plan begins.
    pub pages: &'a mut P,
    /// One home per promised image.
    pub homes: &'a mut [u64],
    /// One slot per released extent.
    pub freed: &'a mut [(u64, u32)],
    /// One slot per existing unwritten extent that gets its first data.
    pub converted: &'a mut [Converted],
    /// One slot per extent that moves to another logical block.
    pub moved: &'a mut [Moved],
}

/// Where the committed state maps an extent that a plan has moved inside its
/// file. Keyed by the physical blocks, so that splits, joins and changes of the
/// representation do not affect it. Plan storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Moved {
    start: u64,
    blocks: u32,
    /// The logical block of `start` before the plan.
    logical: u64,
}

/// Blocks that a plan may write in place, and the mapping that the committed state
/// has shown for them. The blocks alone are no evidence for another file, place or
/// allocation that a plan names. Plan storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Converted {
    start: u64,
    blocks: u32,
    owner: Owner,
    /// The logical block of `start` before the plan.
    logical: u64,
    allocation_generation: u64,
}

impl Converted {
    /// The first block and the number of blocks.
    pub const fn extent(&self) -> (u64, u32) {
        (self.start, self.blocks)
    }

    /// Whether `next` goes on where this ends, in the same mapping.
    fn precedes(&self, next: &Self) -> bool {
        let blocks = u64::from(self.blocks);
        self.start + blocks == next.start
            && self.logical + blocks == next.logical
            && self.owner == next.owner
            && self.allocation_generation == next.allocation_generation
    }
}

impl Default for Converted {
    fn default() -> Self {
        Self {
            start: 0,
            blocks: 0,
            owner: Owner::Group,
            logical: 0,
            allocation_generation: 0,
        }
    }
}

/// Where a plan has a block from that one of its mappings names.
#[derive(Debug, Clone, Copy)]
enum Backing {
    /// Allocated for data. Such blocks and converted ones are numbered.
    New(u64),
    /// Allocated for a tree.
    Tree,
    Converted(u64),
    /// Not from this plan.
    None,
}

/// Blocks up to `end` with one [`Backing`].
struct Part {
    backing: Backing,
    end: u64,
}

impl Part {
    const fn number(&self) -> Option<u64> {
        match self.backing {
            Backing::New(n) | Backing::Converted(n) => Some(n),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
    /// Holds a part of an operation. Only an abort can follow.
    Unfinished,
    /// The final images are built. Only a commit or an abort can follow.
    Sealed,
    Done,
}

/// One transaction in the making.
#[derive(Debug)]
pub struct Plan<'a, P: Pages + ?Sized> {
    id: u64,
    stamp: Stamp,
    sequence: u64,
    edits: u64,
    state: State,
    storage: PlanStorage<'a, P>,
    images: usize,
    freed: usize,
    converted: usize,
    moved: usize,
    limit: usize,
    promised: [u64; PURPOSES],
    used: [u64; PURPOSES],
    anchor: Anchor,
    /// The number of the first inode that the plan makes. Later ones follow it.
    first_inode: u64,
    search: Option<Search>,
    /// Changed through the public staging calls, which know no operation.
    foreign: bool,
    touched: Touched,
    saved: Option<Saved>,
}

/// What the running operation has changed, also in images that an earlier
/// operation of the plan has staged.
#[derive(Debug, Clone, Copy, Default)]
struct Touched {
    /// One bit for each image.
    images: [u64; MAX_IMAGES.div_ceil(64)],
    /// Mapping leaves that it took out of a tree. They have no image.
    leaves: usize,
}

impl Touched {
    const fn set(&mut self, i: usize, on: bool) {
        let bit = 1 << (i % 64);
        if on {
            self.images[i / 64] |= bit;
        } else {
            self.images[i / 64] &= !bit;
        }
    }
    const fn has(&self, i: usize) -> bool {
        self.images[i / 64] >> (i % 64) & 1 != 0
    }
}

/// Older images as they were before the running operation, while it can still
/// be undone. The copies lie in the last promised pages, and the home entry of
/// such a page holds the number of the image. The operation has a page of its
/// own promise for each image that it changes, so the copies take no memory on
/// top.
#[derive(Debug, Clone, Copy)]
struct Saved {
    /// The images of the plan before the operation.
    images: usize,
    count: usize,
}

/// In place of an image number: a block of file data.
const DATA_PAGE: u64 = u64::MAX;

/// A plan before an operation joins it, to undo a refusal.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Mark {
    images: usize,
    limit: usize,
    promised: [u64; PURPOSES],
    used: [u64; PURPOSES],
    runs: usize,
    /// Entries of both tables, and the length of the last one, which can grow.
    freed: (usize, u32),
    converted: (usize, u32),
    touched: Touched,
}

impl Mark {
    pub(crate) const NONE: Self = Self {
        images: 0,
        limit: 0,
        promised: [0; PURPOSES],
        used: [0; PURPOSES],
        runs: 0,
        freed: (0, 0),
        converted: (0, 0),
        touched: Touched {
            images: [0; MAX_IMAGES.div_ceil(64)],
            leaves: 0,
        },
    };
}

fn table_mark(table: &[(u64, u32)], count: usize) -> (usize, u32) {
    (count, table[..count].last().map_or(0, |l| l.1))
}

fn table_rewind(table: &mut [(u64, u32)], (count, last): (usize, u32)) -> usize {
    if let Some(entry) = table[..count].last_mut() {
        entry.1 = last;
    }
    count
}

/// An unfinished search. It continues only while nothing that it has seen
/// can have changed.
#[derive(Debug, Clone, Copy)]
struct Search {
    request: Request,
    /// The goal named by the last refusal.
    resume: u64,
    state: SearchState,
    pass: Pass,
    /// Bitmap blocks finished in this pass, from the goal's block on.
    done: u64,
    /// The longest too short run that a summary names, and its block.
    best: Option<(u16, u64)>,
    kept: Option<u64>,
    /// The longest too short run found by the last pass.
    longest: u32,
}

/// What decides which blocks are free for a plan, and what the entries say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SearchState {
    /// The plan's version.
    edits: u64,
    /// The ledger's version: runs of all plans.
    runs: u64,
    /// The tail's `k`. A checkpoint ends holds and rewrites entries.
    tail: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// Blocks whose entries promise the whole run.
    Hinted,
    /// The longest shorter run that an entry names.
    Best,
    /// Every block, whatever the entries say.
    All,
}

impl<P: Pages + ?Sized> Staged for Plan<'_, P> {
    fn version(&self) -> (u64, u64) {
        (self.id, self.edits)
    }
    fn staged(&self, home: u64) -> Option<&Block> {
        let i = self.slot(home)?;
        self.storage.pages.page(i)
    }
    fn names_root(&self, owner: Owner, context: &Context) -> bool {
        if self.slot(context.group.start()).is_some() {
            return true;
        }
        let inodes = |i| {
            let page = self.storage.pages.page(i);
            page.is_some_and(|p| p[..8] == Magic::Inode.bytes())
        };
        owner != Owner::Group && (0..self.images).any(inodes)
    }
}

impl<P: Pages + ?Sized> Plan<'_, P> {
    /// The number of this plan. No other plan of the same allocator has it.
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// The generation of every image of this plan.
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    /// The anchor with this plan's changes.
    pub const fn anchor(&self) -> &Anchor {
        &self.anchor
    }

    /// Whether the plan itself has made the inode. No number comes back.
    pub(crate) fn has_made(&self, inode: u64) -> bool {
        (self.first_inode..self.anchor.next_inode).contains(&inode)
    }

    /// The record of an inode that this plan has made, as its last operation has left it.
    /// `None` for any other inode and for one that is gone again.
    ///
    /// Reads nothing: the leaf with a new record is an image of the plan, and a leaf that
    /// leaves the tree is dropped from the images. They stay as they are after the commit.
    pub(crate) fn made(&self, inode: u64, context: &Context) -> Option<InodeRecord> {
        if !self.has_made(inode) {
            return None;
        }
        let generation = Generation::Exactly(self.sequence);
        (0..self.images).find_map(|i| {
            let page = self.storage.pages.page(i)?;
            if page[..8] != Magic::Inode.bytes() {
                return None;
            }
            let expected = Expect::group(Magic::Inode, self.storage.homes[i], generation);
            // A node above the leaves is none.
            let leaf = InodeLeaf::decode(page, &expected, context).ok()?;
            let mut records = (0..INODE_SLOTS).map_while(|i| leaf.record(i));
            records.find(|r| r.number == inode)
        })
    }

    /// Distinct images staged so far.
    pub const fn images(&self) -> usize {
        self.images
    }

    /// Distinct images promised.
    pub const fn limit(&self) -> usize {
        self.limit
    }

    /// The extents to be freed at the commit.
    pub fn released(&self) -> &[(u64, u32)] {
        &self.storage.freed[..self.freed]
    }

    /// Free slots for released extents.
    pub(crate) fn release_slots(&self) -> usize {
        self.storage.freed.len() - self.freed
    }

    /// How many blocks from the start of the claim on have evidence in this plan,
    /// for the same file, the same allocation and the same committed place.
    pub(crate) fn evidence(&self, claim: &ExtentClaim) -> u32 {
        let (start, blocks) = (claim.start(), claim.blocks());
        self.evidence_for(
            claim.owner(),
            (start, blocks),
            claim.logical(),
            claim.allocation_generation(),
        )
    }

    fn evidence_for(
        &self,
        owner: Owner,
        (start, blocks): (u64, u32),
        logical: u64,
        allocation_generation: u64,
    ) -> u32 {
        let logical = self.origin(start).unwrap_or(logical);
        let known = self.converted().iter().find_map(|c| {
            let offset = start.checked_sub(c.start)?;
            let left = u64::from(c.blocks).checked_sub(offset).filter(|l| *l > 0)?;
            let same = c.owner == owner
                && c.allocation_generation == allocation_generation
                && c.logical + offset == logical;
            same.then_some(left.min(blocks.into()) as u32)
        });
        // Moves are recorded apart from the items.
        known.map_or(0, |n| self.origin_length(start, n))
    }

    /// Call `visit` for each file mapping in image `i`. It refuses with a block.
    fn for_each_mapping<E>(
        &self,
        i: usize,
        context: &Context,
        visit: &mut impl FnMut(Owner, &Item) -> Result<(), u64>,
    ) -> Result<(), PlanError<E>> {
        let page = self.storage.pages.page(i).ok_or(lost(i, self.limit))?;
        let mut refused = None;
        let checked = self.check_mappings_of(i, page, context, &mut |owner, item| {
            if refused.is_none() {
                refused = visit(owner, item).err();
            }
        });
        if let Err(error) = checked {
            return Err(PlanError::Image(error));
        }
        refused.map_or(Ok(()), |block| Err(PlanError::Data { block }))
    }

    /// Check image `i`, then show its mappings.
    #[inline(never)]
    fn check_mappings_of(
        &self,
        i: usize,
        page: &Block,
        context: &Context,
        visit: &mut impl FnMut(Owner, &Item),
    ) -> Result<(), Error> {
        if page[36] != 0 {
            return Ok(());
        }
        let entry = Entry {
            home: self.storage.homes[i],
            checksum: envelope::stored(page),
            kind: Kind::Metadata,
        };
        let envelope = check_mappings(&entry, page, self.sequence, context)?;
        for_each_mapping_of(&envelope, page, context, &mut |found| {
            let owner = Owner::Inode {
                number: found.inode,
                generation: found.inode_generation,
            };
            visit(owner, found.item.item());
            Ok(())
        })
    }

    /// The blocks from `at` to `end` or less that one entry of the tables has, or
    /// none.
    fn part(&self, runs: &[Reserved], at: u64, end: u64) -> Part {
        let mut part = Part {
            backing: Backing::None,
            end,
        };
        // Each block of a table entry has a number.
        let mut before = 0;
        for r in runs.iter().filter(|r| r.plan == self.id) {
            let next = r.start + u64::from(r.blocks);
            if (r.start..next).contains(&at) {
                part.backing = match r.content {
                    Content::Data => Backing::New(before + (at - r.start)),
                    Content::Metadata => Backing::Tree,
                };
                part.end = end.min(next);
                return part;
            }
            if r.start > at {
                part.end = part.end.min(r.start);
            }
            before += u64::from(r.blocks);
        }
        for c in self.converted() {
            let next = c.start + u64::from(c.blocks);
            if (c.start..next).contains(&at) {
                part.backing = Backing::Converted(before + (at - c.start));
                part.end = part.end.min(next);
                return part;
            }
            if c.start > at {
                part.end = part.end.min(c.start);
            }
            before += u64::from(c.blocks);
        }
        part
    }

    /// Check one mapping of a staged image. Returns whether it names new or
    /// converted blocks, or a block that it must not name.
    fn check_item(&self, runs: &[Reserved], owner: Owner, item: &Item) -> Result<bool, u64> {
        let (start, blocks) = (item.physical, item.blocks);
        let end = start + u64::from(blocks);
        let mut gone = self.released().iter();
        if let Some(f) = gone.find(|f| overlap(f.0, f.1, start, blocks)) {
            return Err(f.0.max(start));
        }
        let homes = &self.storage.homes[..self.images];
        if let Some(home) = homes.iter().find(|h| (start..end).contains(h)) {
            return Err(*home);
        }
        let is_new = item.allocation_generation == self.sequence;
        let has_new = item.data_generation == self.sequence;
        // An unwritten item has no data generation.
        let has_old = item.data_generation != 0 && !has_new;
        let mut counted = false;
        let mut at = start;
        while at < end {
            let part = self.part(runs, at, end);
            let mut next = part.end;
            let sound = match part.backing {
                Backing::New(_) => is_new && !has_old,
                Backing::Tree => false,
                Backing::Converted(_) => {
                    let blocks = (part.end - at) as u32;
                    let logical = item.logical + (at - start);
                    let generation = item.allocation_generation;
                    let own = self.evidence_for(owner, (at, blocks), logical, generation);
                    next = at + u64::from(own);
                    own != 0 && !has_old
                }
                Backing::None => !is_new && !has_new,
            };
            if !sound {
                return Err(at);
            }
            counted |= part.number().is_some();
            at = next;
        }
        Ok(counted)
    }

    fn converted_mark(&self) -> (usize, u32) {
        let last = self.converted().last();
        (self.converted, last.map_or(0, |c| c.blocks))
    }

    fn rewind_converted(&mut self, (count, blocks): (usize, u32)) {
        self.converted = count;
        if let Some(last) = self.storage.converted[..count].last_mut() {
            last.blocks = blocks;
        }
    }

    /// Existing unwritten extents that this plan may write.
    pub fn converted(&self) -> &[Converted] {
        &self.storage.converted[..self.converted]
    }

    /// The logical block at which the committed state maps `block`, if a claim
    /// has recorded that the plan moved it.
    fn origin(&self, block: u64) -> Option<u64> {
        let moved = self.storage.moved[..self.moved].iter();
        let inside = |m: &&Moved| overlap(m.start, m.blocks, block, 1);
        moved
            .into_iter()
            .find(inside)
            .map(|m| m.logical + (block - m.start))
    }

    /// The blocks from `block` on, `most` at most, that [`Self::origin`] finds in
    /// one entry or in none.
    fn origin_length(&self, block: u64, most: u32) -> u32 {
        let ends = self.storage.moved[..self.moved]
            .iter()
            .flat_map(|m| [m.start, m.start + u64::from(m.blocks)]);
        let next = ends.filter(|e| *e > block).min();
        next.map_or(most, |e| (e - block).min(most.into()) as u32)
    }

    /// Blocks for `purpose` that the operation since `mark` was promised and has
    /// not used. What was left before it stays with the plan.
    pub(crate) const fn spare(&self, mark: &Mark, purpose: Purpose) -> u64 {
        let i = purpose as usize;
        let left = self.promised[i] - self.used[i];
        left.saturating_sub(mark.promised[i] - mark.used[i])
    }

    /// What the last operation on a file has changed: images, mapping leaves
    /// with those that it took out of the tree, and bitmap blocks.
    pub fn touched(&self) -> (usize, usize, usize) {
        let (mut images, mut leaves, mut bitmaps) = (0, self.touched.leaves, 0);
        let changed = (0..self.images).filter(|i| self.touched.has(*i));
        for page in changed.filter_map(|i| self.storage.pages.page(i)) {
            images += 1;
            leaves += usize::from(page[..8] == Magic::Extent.bytes() && page[36] == 0);
            bitmaps += usize::from(page[..8] == Magic::Bitmap.bytes());
        }
        (images, leaves, bitmaps)
    }

    /// Count for a new operation.
    pub(crate) fn count_anew(&mut self) {
        self.touched = Touched::default();
    }

    /// The operation will change its own bits in bitmap block `k`.
    pub(crate) fn touch_bitmap(&mut self, k: u64, context: &Context) {
        if let Some(i) = self.slot(context.group.bitmap_start() + k) {
            self.touched.set(i, true);
        }
    }

    /// Whether the operation changes bitmap block `k` already.
    pub(crate) fn has_touched_bitmap(&self, k: u64, context: &Context) -> bool {
        let slot = self.slot(context.group.bitmap_start() + k);
        slot.is_some_and(|i| self.touched.has(i))
    }

    /// Keep what the operation changes until [`Self::settle`] or
    /// [`Allocator::restore`].
    pub(crate) const fn save(&mut self) {
        self.saved = Some(Saved {
            images: self.images,
            count: 0,
        });
    }

    /// The operation can no longer be undone.
    pub(crate) const fn settle(&mut self) {
        self.saved = None;
    }

    pub(crate) const fn is_saving(&self) -> bool {
        self.saved.is_some()
    }

    /// Pages that images can use now.
    fn room(&self) -> usize {
        self.limit - self.saved.map_or(0, |s| s.count)
    }

    fn save_as<E>(&mut self, name: u64) -> Result<usize, PlanError<E>> {
        let (room, limit) = (self.room(), self.limit);
        let Some(saved) = self.saved.as_mut().filter(|_| room > self.images) else {
            return Err(PlanError::Images {
                needed: limit + 1,
                limit,
            });
        };
        saved.count += 1;
        self.storage.homes[room - 1] = name;
        Ok(room - 1)
    }

    /// Save image `i` before its first change, if it is an older one.
    fn keep_image<E>(&mut self, i: usize) -> Result<(), PlanError<E>> {
        let old = self.saved.is_some_and(|s| i < s.images);
        let saved = &self.storage.homes[self.room()..self.limit];
        if !old || saved.contains(&(i as u64)) {
            return Ok(());
        }
        let to = self.save_as(i as u64)?;
        copy_page(self.storage.pages, i, to).ok_or(lost(to, self.limit))
    }

    /// Save one block of file data that the operation changes in memory.
    pub(crate) fn keep_data<E>(&mut self, data: &Block) -> Result<(), PlanError<E>> {
        let to = self.save_as(DATA_PAGE)?;
        let page = self.storage.pages.page_mut(to);
        page.ok_or(lost(to, self.limit))?.copy_from_slice(data);
        Ok(())
    }

    /// The block from [`Self::keep_data`].
    pub(crate) fn kept_data(&self) -> Option<&Block> {
        let mut all = self.room()..self.limit;
        let at = all.find(|i| self.storage.homes[*i] == DATA_PAGE)?;
        self.storage.pages.page(at)
    }

    /// What identifies the plan for as long as it lives.
    pub(crate) const fn key(&self) -> ViewStamp {
        ViewStamp {
            base: self.stamp,
            plan: Some((self.id, 0)),
        }
    }

    /// Whether the commit of this plan has returned with success.
    pub(crate) fn has_committed<Q: Pages + ?Sized>(&self, writer: &GroupWriter<'_, '_, Q>) -> bool {
        self.state == State::Done
            && self.stamp.same_admission(&Stamp::of(writer))
            && self.sequence <= writer.newest()
    }

    /// Whether an operation has failed between its changes.
    pub(crate) fn is_spoiled(&self) -> bool {
        self.state == State::Unfinished
    }

    /// An operation failed between its changes.
    pub(crate) const fn spoil(&mut self) {
        self.state = State::Unfinished;
    }

    /// Whether only whole operations have changed the plan. They keep every
    /// rule between blocks, so one that fails now failed in the committed
    /// state before. Otherwise only the committed state can tell.
    pub(crate) const fn consistent(&self) -> bool {
        !self.foreign
    }

    /// The stamp of a view of this plan.
    pub(crate) fn stamp(&self) -> ViewStamp {
        ViewStamp {
            base: self.stamp,
            plan: Some(self.version()),
        }
    }

    /// Blocks allocated for `purpose`, and the promise for it.
    pub const fn drawn(&self, purpose: Purpose) -> (u64, u64) {
        (self.used[purpose as usize], self.promised[purpose as usize])
    }

    /// The committed state with this plan's staged blocks on top. Released
    /// blocks still look allocated.
    pub fn view<'v, D: ReadBlocks, Q: Pages + ?Sized>(
        &'v self,
        device: &'v mut D,
        writer: &'v GroupWriter<'_, '_, Q>,
    ) -> Result<View<'v, D>, PlanError<D::Error>> {
        self.current(writer)?;
        Ok(View::planned(device, writer, self))
    }

    fn current<E, Q: Pages + ?Sized>(
        &self,
        writer: &GroupWriter<'_, '_, Q>,
    ) -> Result<(), PlanError<E>> {
        if self.state == State::Done {
            return Err(PlanError::Closed);
        }
        if self.stamp != Stamp::of(writer) {
            return Err(PlanError::Stale);
        }
        Ok(())
    }

    /// A claim holds in the committed state that the plan started from, or
    /// in this plan's own view while the plan does not change.
    fn accepts<E>(&self, claim: &ViewStamp) -> Result<(), PlanError<E>> {
        let own = claim.plan.is_none_or(|p| p == self.version());
        if claim.base != self.stamp || !own {
            return Err(PlanError::Stale);
        }
        Ok(())
    }

    fn slot(&self, home: u64) -> Option<usize> {
        self.storage.homes[..self.images]
            .iter()
            .position(|h| *h == home)
    }

    /// The page of `home`, new if it has none. A new page is not cleared.
    fn slot_for<E>(&mut self, home: u64) -> Result<usize, PlanError<E>> {
        if let Some(i) = self.slot(home) {
            // A release changes its bits later, at the commit.
            self.touched.set(i, true);
            return Ok(i);
        }
        let i = self.images;
        if i >= self.room() {
            return Err(PlanError::Images {
                needed: i + 1,
                limit: self.limit,
            });
        }
        self.storage.homes[i] = home;
        self.images += 1;
        self.touched.set(i, true);
        Ok(i)
    }

    /// The page of image `i`, to change it.
    fn page<E>(&mut self, i: usize) -> Result<&mut Block, PlanError<E>> {
        self.keep_image(i)?;
        self.touched.set(i, true);
        self.storage.pages.page_mut(i).ok_or(lost(i, self.limit))
    }

    /// Make `bitmap`, the checked current version, this plan's own version.
    fn stage_bitmap<E>(&mut self, home: u64, bitmap: &Block) -> Result<usize, PlanError<E>> {
        let new = self.slot(home).is_none();
        let i = self.slot_for(home)?;
        if !new {
            return Ok(i);
        }
        let sequence = self.sequence;
        let page = self.page(i)?;
        page.copy_from_slice(bitmap);
        envelope::renew(page, sequence);
        Ok(i)
    }

    fn stage_anchor<E>(&mut self, context: &Context) -> Result<(), PlanError<E>> {
        let i = self.slot_for(context.group.start())?;
        let (anchor, sequence) = (self.anchor, self.sequence);
        anchor
            .encode(sequence, context, self.page(i)?)
            .map_err(PlanError::Image)
    }
}

/// Copy the current version of `home` under `plan` into `page`, unchecked. Also returns the
/// device reads.
#[inline(never)]
fn fetch_planned<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
    device: &mut D,
    writer: &GroupWriter<'_, '_, P>,
    plan: &Plan<'_, Q>,
    home: u64,
    page: &mut Block,
) -> Result<(Origin, Generation, u64), ViewError<D::Error>> {
    let mut counts = Counts::default();
    let (origin, generation) = fetch(device, writer, Some(plan), &mut counts, home, page)?;
    Ok((origin, generation, counts.reads))
}

/// The bitmap calls `block` free.
fn unset(group: &GroupLayout, block: u64) -> Error {
    let at = block - group.start();
    let problem = Problem::Expected {
        expected: 1,
        actual: 0,
    };
    Error::new(Structure::Bitmap, Field::Bits, problem)
        .item((at % BITS) as usize)
        .at(group.bitmap_start() + at / BITS)
}

/// Copy a page of a store to another one, without a page of stack.
fn copy_page<P: Pages + ?Sized>(pages: &mut P, from: usize, to: usize) -> Option<()> {
    let mut part = [0; 256];
    for at in (0..size_of::<Block>()).step_by(part.len()) {
        let range = at..at + part.len();
        part.copy_from_slice(&pages.page(from)?[range.clone()]);
        pages.page_mut(to)?[range].copy_from_slice(&part);
    }
    Some(())
}

fn lost<E>(page: usize, limit: usize) -> PlanError<E> {
    PlanError::Resource(ResourceError {
        resource: Resource::Pages,
        limit: limit as u64,
        needed: page as u64 + 1,
    })
}

fn check_table<E>(resource: Resource, limit: usize, needed: usize) -> Result<(), PlanError<E>> {
    if needed <= limit {
        return Ok(());
    }
    Err(PlanError::Resource(ResourceError {
        resource,
        limit: limit as u64,
        needed: needed as u64,
    }))
}

/// Three working pages: one summary, one bitmap and one search mask.
#[derive(Debug)]
pub struct Buffers {
    summary: Block,
    bitmap: Block,
    mask: Block,
}

impl Default for Buffers {
    fn default() -> Self {
        // A constant, see `Workspace::new`.
        const {
            Self {
                summary: [0; 4096],
                bitmap: [0; 4096],
                mask: [0; 4096],
            }
        }
    }
}

/// What the summary page in memory holds.
#[derive(Debug, Clone, Copy)]
struct Hints {
    index: u64,
    /// The checkpoint whose homes it shows.
    tail: u64,
    valid: bool,
}

/// Clear bits of the acknowledged bitmap, counted in its first blocks. The
/// only ground for a promise. Commits of this ledger carry it along, and a
/// checkpoint does not change it.
#[derive(Debug, Clone, Copy, Default)]
struct Counted {
    /// The first bitmap block that is not counted.
    next: u64,
    blocks: u64,
}

/// What one bitmap block offers.
#[derive(Debug, Clone, Copy, Default)]
struct Found {
    /// First bit and length.
    run: Option<(u64, u32)>,
    /// A free block that only the live ring keeps.
    kept: Option<u64>,
}

/// The allocation ledger of one group. One per writer. It never issues a
/// write or a flush except in [`Allocator::commit`].
#[derive(Debug)]
pub struct Allocator<'a> {
    buffers: &'a mut Buffers,
    reserved: &'a mut [Reserved],
    count: usize,
    stamp: Stamp,
    promised: [u64; PURPOSES],
    next_plan: u64,
    hints: Option<Hints>,
    /// Free blocks by the summaries, or exact once all blocks are counted.
    /// Only the anchor's advisory count uses it. [`Self::known_free`] does not.
    free: Option<u64>,
    counted: Counted,
    /// Changes whenever a run is chosen or given up.
    runs: u64,
    /// Work units of the current search call.
    work: u64,
    budget: u64,
    report: Option<Report>,
    /// A tree names a block that the bitmap calls free, and nobody has asked yet whose
    /// mistake that is.
    doubt: Option<(Claimed, u64)>,
    pub stats: Stats,
}

/// The claim of a [doubt](Allocator::explain).
#[derive(Debug, Clone, Copy)]
enum Claimed {
    Block(BlockClaim),
    Extent(ExtentClaim),
}

/// Units of work of one call by default. One unit is a bitmap block examined
/// or counted, or a summary home read during a search.
pub const SEARCH_BUDGET: u64 = 1_024;

impl<'a> Allocator<'a> {
    /// The ledger for `writer`'s group. `None` if it already has one.
    /// `reserved` bounds the runs of all open plans together.
    pub fn new<P: Pages + ?Sized>(
        writer: &mut GroupWriter<'_, '_, P>,
        buffers: &'a mut Buffers,
        reserved: &'a mut [Reserved],
    ) -> Option<Self> {
        writer.claim_allocator().then(|| Self {
            buffers,
            reserved,
            count: 0,
            stamp: Stamp::of(writer),
            promised: [0; PURPOSES],
            next_plan: 1,
            hints: None,
            free: None,
            counted: Counted::default(),
            runs: 0,
            work: 0,
            budget: SEARCH_BUDGET,
            report: None,
            doubt: None,
            stats: Stats::default(),
        })
    }

    /// The work limit of one call, at least 1. See [`SEARCH_BUDGET`]. The last
    /// bitmap block of a call may need one more summary read.
    pub fn set_budget(&mut self, blocks: u64) {
        self.budget = blocks.max(1);
    }

    /// The first difference found since the last call.
    pub fn take_report(&mut self) -> Option<Report> {
        self.report.take()
    }

    /// Clear bits of the whole acknowledged bitmap, if all of it has been counted.
    /// Commits of this ledger keep the count, and nothing else can change the bitmap.
    /// Neither the count of the anchor nor the summaries decide it. What open plans
    /// have taken or promised is still free here. The count also outlives the end of the
    /// writer. A reader still needs the anchor, which a failed device no longer gives.
    pub fn known_free<P: Pages + ?Sized>(&self, writer: &GroupWriter<'_, '_, P>) -> Option<u64> {
        let whole = self.counted.next == writer.context().group.bitmap_blocks();
        (whole && Stamp::of(writer) == self.stamp).then_some(self.counted.blocks)
    }

    /// The same, and count what is not counted yet: pins first, then homes. One call
    /// reads at most [`SEARCH_BUDGET`] bitmap blocks, and the summaries of those to
    /// compare them. It ends with [`PlanError::Budget`] if there are more. Then, and
    /// after a failed read, the next call goes on where this one ended, also after a
    /// commit in between.
    ///
    /// A group that takes no more writes after a metadata error still counts. After a
    /// failure of the device every read is [`ViewError::Stopped`].
    pub fn free_blocks<D: ReadBlocks, P: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
    ) -> Result<u64, PlanError<D::Error>> {
        self.sync(writer)?;
        self.count_to(device, writer, u64::MAX)
    }

    /// Blocks promised to open plans for `purpose`.
    pub const fn promised(&self, purpose: Purpose) -> u64 {
        self.promised[purpose as usize]
    }

    fn report(&mut self, report: Report) {
        self.stats.reports += 1;
        self.report.get_or_insert(report);
    }

    /// Follow the writer. A commit makes every other plan stale, so their
    /// promises end.
    fn sync<E, P: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
    ) -> Result<(), PlanError<E>> {
        let now = Stamp::of(writer);
        if !now.same_admission(&self.stamp) {
            return Err(PlanError::Closed);
        }
        if now != self.stamp {
            self.settle(now, None, Counted::default());
        }
        Ok(())
    }

    fn settle(&mut self, now: Stamp, free: Option<u64>, counted: Counted) {
        self.stamp = now;
        self.runs += u64::from(self.count != 0);
        self.count = 0;
        self.promised = [0; PURPOSES];
        self.free = free;
        self.counted = counted;
    }

    /// Start a plan with its worst case. Refuses before anything changes if
    /// the images, the memory, the ring or the space do not suffice.
    pub fn begin<'p, D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        storage: PlanStorage<'p, Q>,
        need: &Need,
    ) -> Result<Plan<'p, Q>, PlanError<D::Error>> {
        self.sync(writer)?;
        let mut view = View::new(device, writer);
        view.admit()?;
        if writer.is_stopped() {
            return Err(ViewError::Stopped.into());
        }
        let sequence = writer.next_sequence().ok_or(PlanError::Image(Error::new(
            Structure::Descriptor,
            Field::Generation,
            Problem::Overflow,
        )))?;
        let anchor = view.anchor(&mut self.buffers.mask)?;
        let mut plan = Plan {
            id: self.next_plan,
            stamp: self.stamp,
            sequence,
            edits: 0,
            state: State::Open,
            storage,
            images: 0,
            freed: 0,
            converted: 0,
            moved: 0,
            limit: 0,
            promised: [0; PURPOSES],
            used: [0; PURPOSES],
            anchor,
            first_inode: anchor.next_inode,
            search: None,
            foreign: false,
            touched: Touched::default(),
            saved: None,
        };
        self.join(device, writer, &mut plan, need)?;
        self.next_plan += 1;
        Ok(plan)
    }

    /// Add another operation to an open plan. On refusal the plan keeps its
    /// earlier promise.
    pub fn join<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        need: &Need,
    ) -> Result<(), PlanError<D::Error>> {
        self.open(writer, plan)?;
        let images = plan.limit + usize::from(need.images);
        if images > MAX_IMAGES {
            return Err(PlanError::Images {
                needed: images,
                limit: MAX_IMAGES,
            });
        }
        check_table(Resource::Records, plan.storage.homes.len(), images)?;
        if let Some(trigger) = writer.room(images) {
            return Err(PlanError::CheckpointRequired(trigger));
        }
        self.require(device, writer, &plan.anchor, need)?;
        plan.storage
            .pages
            .reserve(images)
            .map_err(|_| lost(images.saturating_sub(1), plan.limit))?;
        plan.limit = images;
        for (i, blocks) in need.blocks.iter().enumerate() {
            plan.promised[i] += u64::from(*blocks);
            self.promised[i] += u64::from(*blocks);
        }
        Ok(())
    }

    /// Check a promise against the free space, all earlier promises and the
    /// part of the reserve that each purpose must leave.
    fn require<D: ReadBlocks, P: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        anchor: &Anchor,
        need: &Need,
    ) -> Result<(), PlanError<D::Error>> {
        let needed: u64 = need.blocks.iter().map(|b| u64::from(*b)).sum();
        if needed == 0 {
            return Ok(());
        }
        let promised: u64 = self.promised.iter().sum();
        let floor = |p: Purpose| p.withheld(anchor.reserve_blocks);
        let bound = |p| promised.saturating_add(needed).saturating_add(floor(p));
        let asked = || {
            let all = Purpose::ALL.into_iter();
            all.filter(|p| need.blocks[*p as usize] != 0)
        };
        if self.free.is_none() {
            self.sum(device, writer)?;
        }
        let enough = asked().map(bound).max().unwrap_or(0);
        let free = self.count_to(device, writer, enough)?;
        match asked().find(|p| free < bound(*p)) {
            None => Ok(()),
            Some(purpose) => Err(PlanError::NoSpace {
                purpose,
                needed,
                free,
                promised,
                withheld: floor(purpose),
            }),
        }
    }

    /// Add up the summaries, as a mount does, for the anchor's count. A
    /// bitmap block with a pin counts by its pin.
    fn sum<D: ReadBlocks, P: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
    ) -> Result<(), PlanError<D::Error>> {
        let mut view = View::new(device, writer);
        let mut blocks = 0;
        for k in 0..view.context().group.bitmap_blocks() {
            let home = view.context().group.bitmap_start() + k;
            let entry = if view.in_memory(home) {
                self.load(&mut view, k)?
            } else {
                self.hint(&mut view, writer.tail().k, k)?
                    .unwrap_or_default()
            };
            blocks += u64::from(entry.free);
        }
        self.free = Some(blocks);
        Ok(())
    }

    /// Count clear bits of the acknowledged bitmap until there are `enough`
    /// or no bitmap block is left. Earlier counts are kept, also when the
    /// budget ends.
    fn count_to<D: ReadBlocks, P: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        enough: u64,
    ) -> Result<u64, PlanError<D::Error>> {
        let mut view = View::new(device, writer);
        let group = view.context().group;
        let mut work = 0;
        while self.counted.blocks < enough && self.counted.next < group.bitmap_blocks() {
            let k = self.counted.next;
            if work == self.budget {
                return Err(PlanError::Budget {
                    resume: (group.start() + k * BITS).max(group.data_start()),
                });
            }
            work += 1;
            let reads = view.counts.reads;
            let current = self.load(&mut view, k)?;
            if view.counts.reads != reads {
                self.stats.count_reads += 1;
                self.compare(&mut view, writer.tail().k, k, current)?;
            }
            self.counted = Counted {
                next: k + 1,
                blocks: self.counted.blocks + u64::from(current.free),
            };
        }
        if self.counted.next == group.bitmap_blocks() {
            self.free = Some(self.counted.blocks);
        }
        Ok(self.counted.blocks)
    }

    /// Bring the current bitmap block `k` into its buffer and check it.
    fn load<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
        k: u64,
    ) -> Result<SummaryEntry, ViewError<D::Error>> {
        let home = view.context().group.bitmap_start() + k;
        let page = &mut self.buffers.bitmap;
        let (origin, generation) = view.fetch(home, page)?;
        let bitmap = Bitmap::decode(page, home, generation, view.context());
        bitmap
            .map(|b| b.summary())
            .map_err(|e| view.reject(origin, e))
    }

    /// The same for the current version under `plan`. Gives the reads that it took.
    #[inline(never)]
    fn load_planned<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &Plan<'_, Q>,
        k: u64,
    ) -> Result<u64, ViewError<D::Error>> {
        let context = writer.context();
        let home = context.group.bitmap_start() + k;
        let page = &mut self.buffers.bitmap;
        let (origin, generation, reads) = fetch_planned(device, writer, plan, home, page)?;
        match Bitmap::check(page, home, generation, context) {
            Ok(()) => Ok(reads),
            Err(error) => {
                if origin != Origin::Staged {
                    writer.fault();
                }
                Err(ViewError::Structure(error))
            }
        }
    }

    /// Whether the page in memory covers bitmap block `k`, and if it is valid.
    fn holds(&self, tail: u64, k: u64) -> Option<bool> {
        self.hints
            .filter(|h| h.index == k / PER_SUMMARY && h.tail == tail)
            .map(|h| h.valid)
    }

    /// The summary entry of bitmap block `k`, or `None` without a usable
    /// summary block.
    fn hint<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
        tail: u64,
        k: u64,
    ) -> Result<Option<SummaryEntry>, ViewError<D::Error>> {
        let index = k / PER_SUMMARY;
        let address = view.context().group.summary_start() + index;
        let limit = Generation::AtMost(self.stamp.newest());
        let valid = match self.holds(tail, k) {
            Some(valid) => valid,
            None => {
                self.hints = None;
                let page = &mut self.buffers.summary;
                view.read_home(address, page)?;
                self.stats.summary_reads += 1;
                self.work += 1;
                let checked = Summary::decode(page, address, limit, view.context()).err();
                self.hints = Some(Hints {
                    index,
                    tail,
                    valid: checked.is_none(),
                });
                if let Some(error) = checked {
                    self.report(Report::Summary(error));
                }
                self.hints.is_some_and(|h| h.valid)
            }
        };
        Ok(valid.then(|| {
            let slot = (k % PER_SUMMARY) as usize;
            super::free::entry(&self.buffers.summary, slot)
        }))
    }

    /// Report a home bitmap block whose summary entry differs.
    fn compare<D: ReadBlocks>(
        &mut self,
        view: &mut View<'_, D>,
        tail: u64,
        k: u64,
        computed: SummaryEntry,
    ) -> Result<(), ViewError<D::Error>> {
        if let Some(stored) = self.hint(view, tail, k)?
            && stored != computed
        {
            self.report(Report::Entry {
                bitmap: k,
                stored,
                computed,
            });
        }
        Ok(())
    }

    /// Compare the homes of bitmap block `k` and its summary entry with each
    /// other. Both homes are as old as the tail, so this holds before and
    /// after a checkpoint, and a difference is damage in either case. A
    /// newer pin plays no part. Returns whether they agree.
    pub fn audit<D: ReadBlocks, P: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        k: u64,
    ) -> Result<bool, PlanError<D::Error>> {
        self.sync(writer)?;
        let mut view = View::new(device, writer);
        let context = *view.context();
        let home = context.group.bitmap_start() + k;
        if k >= context.group.bitmap_blocks() {
            return Err(PlanError::Home { block: home });
        }
        let page = &mut self.buffers.bitmap;
        view.read_home(home, page)?;
        self.stats.bitmap_reads += 1;
        let limit = Generation::AtMost(writer.tail().c);
        let computed = Bitmap::decode(page, home, limit, &context)
            .map(|b| b.summary())
            .map_err(|e| view.reject(super::view::Origin::Home, e))?;
        let before = self.stats.reports;
        let usable = self.hint(&mut view, writer.tail().k, k)?.is_some();
        self.compare(&mut view, writer.tail().k, k, computed)?;
        Ok(usable && self.stats.reports == before)
    }

    /// Check that the plan can still change.
    fn open<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &Plan<'_, Q>,
    ) -> Result<(), PlanError<E>> {
        self.sync(writer)?;
        plan.current(writer)?;
        if writer.is_stopped() {
            return Err(ViewError::Stopped.into());
        }
        match plan.state {
            State::Open => Ok(()),
            State::Unfinished => Err(PlanError::Unfinished),
            State::Sealed | State::Done => Err(PlanError::Closed),
        }
    }

    /// Whether an operation can start on `plan`.
    pub(crate) fn ready<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &Plan<'_, Q>,
    ) -> Result<(), PlanError<E>> {
        self.open(writer, plan)
    }

    /// The state to return to if the next operation is refused.
    pub(crate) fn mark<Q: Pages + ?Sized>(&self, plan: &Plan<'_, Q>) -> Mark {
        Mark {
            images: plan.images,
            limit: plan.limit,
            promised: plan.promised,
            used: plan.used,
            runs: self.count,
            freed: table_mark(plan.storage.freed, plan.freed),
            converted: plan.converted_mark(),
            touched: plan.touched,
        }
    }

    /// Undo everything since `mark`, where the operation has begun to
    /// [save](Plan::save), also changes of older images.
    pub(crate) fn restore<P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        mark: &Mark,
    ) {
        for from in plan.room()..plan.limit {
            let image = plan.storage.homes[from];
            if image != DATA_PAGE {
                // Both pages were there when the copy was made.
                let _ = copy_page(plan.storage.pages, from, image as usize);
            }
        }
        plan.saved = None;
        self.rewind(writer, plan, mark);
    }

    /// Undo a promise, the allocations, the releases and the conversions made
    /// since `mark`. Nothing else may have changed the plan, and nobody else the
    /// ledger. Earlier operations of the plan stay.
    pub(crate) fn rewind<P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        mark: &Mark,
    ) {
        let group = writer.context().group;
        // New bitmap images are dropped with their bits. In an older one the
        // bits are cleared again.
        plan.images = mark.images;
        plan.freed = table_rewind(plan.storage.freed, mark.freed);
        plan.rewind_converted(mark.converted);
        let sequence = plan.sequence;
        for r in &self.reserved[mark.runs..self.count] {
            let first = r.start - group.start();
            let end = first + u64::from(r.blocks);
            for (k, bit, blocks) in (Spans { next: first, end }) {
                let slot = plan.slot(group.bitmap_start() + k);
                if let Some(page) = slot.and_then(|i| plan.storage.pages.page_mut(i)) {
                    assign(page, bit, blocks, false);
                    envelope::renew(page, sequence);
                }
            }
        }
        self.runs += u64::from(self.count != mark.runs);
        self.count = mark.runs;
        for i in 0..PURPOSES {
            self.promised[i] = self.promised[i].saturating_sub(plan.promised[i] - mark.promised[i]);
        }
        plan.promised = mark.promised;
        plan.used = mark.used;
        plan.limit = mark.limit;
        plan.touched = mark.touched;
        plan.search = None;
        plan.edits += 1;
    }

    /// The operation since `mark` is complete. The plan keeps what it uses
    /// and what was promised and unused before the operation, for images and
    /// for each purpose. So an operation that leaves less behind also gives
    /// back the promises for it.
    pub(crate) fn complete<Q: Pages + ?Sized>(&mut self, plan: &mut Plan<'_, Q>, mark: &Mark) {
        plan.limit = plan.images + (mark.limit - mark.images);
        for i in 0..PURPOSES {
            let promised = plan.used[i] + (mark.promised[i] - mark.used[i]);
            self.promised[i] = (self.promised[i] + promised).saturating_sub(plan.promised[i]);
            plan.promised[i] = promised;
        }
    }

    /// Stage a version of a tree block that the caller has walked to in this
    /// plan, or that this plan has allocated.
    pub(crate) fn stage<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        block: u64,
        image: &Block,
    ) -> Result<(), PlanError<E>> {
        self.open(writer, plan)?;
        stage_image(writer, plan, block, image, None)
    }

    /// Take a tree block out of the tree, whatever this plan did to it. A
    /// block that the plan has allocated for a tree is free again at once, any
    /// other one at the commit. A staged version is dropped. New file data is no
    /// tree block, so such a block is refused and nothing changes. The caller asks for the
    /// source of a contradiction, and `claim` gets the stamp of the changed plan.
    pub(crate) fn retire<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        claim: &mut BlockClaim,
    ) -> Result<(), PlanError<D::Error>> {
        if self.detach(writer, plan, claim)? {
            return Ok(());
        }
        claim.stamp = plan.stamp();
        self.release(device, writer, plan, Evidence::Block(claim))
    }

    /// Forget what the plan did to the block. Returns whether it had allocated it.
    #[inline(never)]
    fn detach<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        claim: &BlockClaim,
    ) -> Result<bool, PlanError<E>> {
        self.check_taken(writer, plan, &Evidence::Block(claim))?;
        let block = claim.address();
        let own = |r: &Reserved| r.plan == plan.id && overlap(r.start, r.blocks, block, 1);
        let run = self.reserved[..self.count].iter().position(own);
        if let Some(i) = run {
            if self.reserved[i].content != Content::Metadata {
                return Err(PlanError::Home { block });
            }
            self.give_back(writer, plan, i, block, 1)?;
        }
        if let Some(i) = plan.slot(block) {
            let last = plan.images - 1;
            plan.keep_image(i)?;
            copy_page(plan.storage.pages, last, i).ok_or(lost(last, plan.limit))?;
            plan.storage.homes[i] = plan.storage.homes[last];
            plan.touched.set(i, plan.touched.has(last));
            plan.touched.set(last, false);
            plan.images = last;
            plan.edits += 1;
        }
        let leaf = claim.level() == 0 && claim.envelope().magic == Magic::Extent;
        plan.touched.leaves += usize::from(leaf);
        Ok(run.is_some())
    }

    /// Whether `plan` has allocated `block` for a tree.
    pub(crate) fn tree_taken<Q: Pages + ?Sized>(&self, plan: &Plan<'_, Q>, block: u64) -> bool {
        let own = |r: &Reserved| {
            r.plan == plan.id
                && r.content == Content::Metadata
                && overlap(r.start, r.blocks, block, 1)
        };
        self.reserved[..self.count].iter().any(own)
    }

    /// How many blocks from `block` on `plan` has allocated for data, in one run.
    pub(crate) fn data_taken<Q: Pages + ?Sized>(&self, plan: &Plan<'_, Q>, block: u64) -> u32 {
        let own = |r: &&Reserved| {
            r.plan == plan.id && r.content == Content::Data && overlap(r.start, r.blocks, block, 1)
        };
        let run = self.reserved[..self.count].iter().find(own);
        run.map_or(0, |r| r.blocks - (block - r.start) as u32)
    }

    /// Check that `plan` has allocated the whole range for data, in one run or in
    /// several. Returns the first block of which that is not so.
    pub(crate) fn check_data<Q: Pages + ?Sized>(
        &self,
        plan: &Plan<'_, Q>,
        start: u64,
        blocks: u32,
    ) -> Result<(), u64> {
        let end = start + u64::from(blocks);
        let mut at = start;
        while at < end {
            match self.data_taken(plan, at) {
                0 => return Err(at),
                own => at += u64::from(own),
            }
        }
        Ok(())
    }

    /// Free slots for runs of open plans.
    pub(crate) fn run_slots(&self) -> usize {
        self.reserved.len() - self.count
    }

    /// Give data blocks back that `plan` has allocated and that no mapping names
    /// any more. They are free again at once. May take one slot for a run. A range
    /// with any other block, also one that the plan has allocated for a tree, is
    /// refused as a whole and nothing changes.
    pub(crate) fn cancel<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        start: u64,
        blocks: u32,
    ) -> Result<(), PlanError<E>> {
        self.open(writer, plan)?;
        self.check_data(plan, start, blocks)
            .map_err(|block| PlanError::Data { block })?;
        let end = start + u64::from(blocks);
        let mut at = start;
        while at < end {
            let own = |r: &Reserved| {
                r.plan == plan.id && r.content == Content::Data && overlap(r.start, r.blocks, at, 1)
            };
            let Some(i) = self.reserved[..self.count].iter().position(own) else {
                return Err(PlanError::Data { block: at });
            };
            let run = self.reserved[i];
            let stop = end.min(run.start + u64::from(run.blocks));
            self.give_back(writer, plan, i, at, (stop - at) as u32)?;
            at = stop;
        }
        Ok(())
    }

    /// Give one block back that `plan` has allocated for a tree and never used.
    pub(crate) fn cancel_tree<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        block: u64,
    ) -> Result<(), PlanError<E>> {
        self.open(writer, plan)?;
        let own = |r: &Reserved| {
            r.plan == plan.id
                && r.content == Content::Metadata
                && overlap(r.start, r.blocks, block, 1)
        };
        match self.reserved[..self.count].iter().position(own) {
            Some(i) => self.give_back(writer, plan, i, block, 1),
            None => Err(PlanError::Data { block }),
        }
    }

    /// Free `blocks` blocks from `block` on of run `i`, which `plan` has
    /// allocated.
    fn give_back<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        i: usize,
        block: u64,
        blocks: u32,
    ) -> Result<(), PlanError<E>> {
        let run = self.reserved[i];
        let end = block + u64::from(blocks);
        let (before, after) = (block - run.start, run.start + u64::from(run.blocks) - end);
        if before != 0 && after != 0 {
            check_table(Resource::Records, self.reserved.len(), self.count + 1)?;
            self.reserved[self.count] = Reserved {
                start: end,
                blocks: after as u32,
                ..run
            };
            self.count += 1;
            self.reserved[i].blocks = before as u32;
        } else if before != 0 {
            self.reserved[i].blocks = before as u32;
        } else if after != 0 {
            self.reserved[i].start = end;
            self.reserved[i].blocks = after as u32;
        } else {
            self.reserved.copy_within(i + 1..self.count, i);
            self.count -= 1;
        }
        self.runs += 1;
        plan.used[run.purpose as usize] -= u64::from(blocks);
        plan.edits += 1;
        let group = writer.context().group;
        let at = block - group.start();
        // A run lies inside one bitmap block.
        let slot = plan.slot(group.bitmap_start() + at / BITS);
        let sequence = plan.sequence;
        if let Some(i) = slot {
            let page = plan.page(i)?;
            assign(page, at % BITS, blocks.into(), false);
            envelope::renew(page, sequence);
        }
        Ok(())
    }

    /// Choose a run for `plan` and set its bits in the plan's bitmap.
    pub fn allocate<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        request: &Request,
    ) -> Result<Allocation, PlanError<D::Error>> {
        self.open(writer, plan)?;
        let purpose = request.purpose;
        let (used, promised) = plan.drawn(purpose);
        let left = promised - used;
        if u64::from(request.blocks) > left
            || !(1..=request.blocks.min(BITS as u32)).contains(&request.least)
        {
            return Err(PlanError::Unreserved {
                purpose,
                needed: request.blocks,
                left,
            });
        }
        // Every table must have room before the bits change.
        check_table(Resource::Records, self.reserved.len(), self.count + 1)?;
        let state = SearchState {
            edits: plan.edits,
            runs: self.runs,
            tail: writer.tail().k,
        };
        let mut search = Search::resume(plan.search.take(), request, state);
        let found = {
            let mut view = View::planned(device, writer, &*plan);
            self.search(&mut view, writer, &mut search)
        };
        let (k, bit, blocks) = match found {
            Ok(found) => found,
            Err(error) => {
                // A definite answer ends the search. The others only pause it.
                if let PlanError::Budget { resume } = error {
                    search.resume = resume;
                }
                if matches!(error, PlanError::Budget { .. } | PlanError::View(_)) {
                    plan.search = Some(search);
                }
                return Err(error);
            }
        };
        let group = writer.context().group;
        let start = group.start() + k * BITS + bit;
        let slot = plan.stage_bitmap(group.bitmap_start() + k, &self.buffers.bitmap)?;
        let sequence = plan.sequence;
        let page = plan.page(slot)?;
        assign(page, bit, blocks.into(), true);
        envelope::renew(page, sequence);
        plan.used[purpose as usize] += u64::from(blocks);
        plan.edits += 1;
        self.reserved[self.count] = Reserved {
            plan: plan.id,
            start,
            blocks,
            content: request.content,
            purpose,
        };
        self.count += 1;
        self.runs += 1;
        Ok(Allocation { start, blocks })
    }

    /// Find a run: bitmap block, first bit and length. On success the
    /// bitmap buffer holds that block's current version.
    fn search<D: ReadBlocks, P: Pages + ?Sized>(
        &mut self,
        view: &mut View<'_, D>,
        writer: &GroupWriter<'_, '_, P>,
        search: &mut Search,
    ) -> Result<(u64, u64, u32), PlanError<D::Error>> {
        let request = &{ search.request };
        let group = view.context().group;
        let total = group.bitmap_blocks();
        let goal = if group.is_dynamic(request.goal) {
            request.goal
        } else {
            group.data_start()
        };
        let (home, goal_bit) = ((goal - group.start()) / BITS, (goal - group.start()) % BITS);
        let block_of = |k: u64| (group.start() + k * BITS).max(group.data_start());
        let from = |k| if k == home { goal_bit } else { 0 };
        let around = |i: u64| {
            let k = home + i;
            if k < total { k } else { k - total }
        };
        let tail = writer.tail().k;
        // A run cannot be longer than one bitmap block.
        let wanted = u64::from(request.blocks).min(BITS) as u32;
        let least = request.least.min(wanted);
        self.work = 0;

        // First, the blocks whose entries promise the whole run, nearest
        // first. Remember the best of the others.
        while search.pass == Pass::Hinted {
            if search.done == total {
                search.pass = Pass::Best;
                search.done = 0;
                break;
            }
            let k = around(search.done);
            let in_memory = view.in_memory(group.bitmap_start() + k);
            // An entry of the summary page at hand is no work.
            let costs = in_memory || self.holds(tail, k).is_none();
            if costs {
                self.go_on(block_of(k))?;
            }
            let entry = if in_memory {
                self.work += 1;
                Some(self.load(view, k)?)
            } else {
                self.hint(view, tail, k)?
            };
            let longest = entry.map_or(0, |e| e.longest);
            if u32::from(longest) >= wanted {
                // Work that this block has begun may exceed the limit by one.
                if !costs {
                    self.go_on(block_of(k))?;
                }
                let found = self.examine(view, writer, request, k, from(k), wanted, false)?;
                search.kept = search.kept.or(found.kept);
                if let Some((bit, blocks)) = found.run.filter(|r| r.1 >= wanted) {
                    return Ok((k, bit, blocks));
                }
            } else if longest != 0 && search.best.is_none_or(|(l, _)| longest > l) {
                search.best = Some((longest, k));
            }
            search.done += 1;
        }
        // Then the longest shorter one that the entries name.
        if search.pass == Pass::Best {
            if let Some((_, k)) = search.best.filter(|b| u32::from(b.0) >= least) {
                self.go_on(block_of(k))?;
                let found = self.examine(view, writer, request, k, from(k), wanted, false)?;
                search.kept = search.kept.or(found.kept);
                if let Some((bit, blocks)) = found.run.filter(|r| r.1 >= least) {
                    return Ok((k, bit, blocks));
                }
            }
            search.pass = Pass::All;
        }
        // No entry helps. Only the bitmap can say that nothing is left.
        while search.done < total {
            let k = around(search.done);
            self.go_on(block_of(k))?;
            let found = self.examine(view, writer, request, k, from(k), wanted, true)?;
            search.kept = search.kept.or(found.kept);
            if let Some((bit, blocks)) = found.run {
                if blocks >= least {
                    return Ok((k, bit, blocks));
                }
                search.longest = search.longest.max(blocks);
            }
            search.done += 1;
        }
        if let Some(block) = search.kept {
            return Err(PlanError::CheckpointRequired(Trigger::Reuse { block }));
        }
        if search.longest != 0 {
            return Err(PlanError::Fragmented {
                longest: search.longest,
            });
        }
        // The counted blocks are gone, so the next promise counts again.
        self.counted = Counted::default();
        Err(PlanError::Exhausted)
    }

    /// Stop before more work if this call has done its share.
    const fn go_on<E>(&self, resume: u64) -> Result<(), PlanError<E>> {
        if self.work >= self.budget {
            return Err(PlanError::Budget { resume });
        }
        Ok(())
    }

    /// Search one bitmap block with everything that keeps a free block busy.
    #[allow(clippy::too_many_arguments)]
    fn examine<D: ReadBlocks, P: Pages + ?Sized>(
        &mut self,
        view: &mut View<'_, D>,
        writer: &GroupWriter<'_, '_, P>,
        request: &Request,
        k: u64,
        from: u64,
        wanted: u32,
        fallback: bool,
    ) -> Result<Found, ViewError<D::Error>> {
        let reads = view.counts.reads;
        let current = self.load(view, k)?;
        self.stats.searched += 1;
        self.work += 1;
        if view.counts.reads != reads {
            if fallback {
                self.stats.fallback_reads += 1;
            } else {
                self.stats.bitmap_reads += 1;
            }
            self.compare(view, writer.tail().k, k, current)?;
        }
        let first = view.context().group.start() + k * BITS;
        let Buffers { bitmap, mask, .. } = &mut *self.buffers;
        mask.copy_from_slice(bitmap);
        for r in &self.reserved[..self.count] {
            cover(mask, first, r.start, r.blocks, &mut None);
        }
        let mut kept = None;
        writer.each_restricted(request.content == Content::Data, &mut |start, blocks| {
            cover(mask, first, start, blocks, &mut kept)
        });
        Ok(Found {
            run: choose(mask, from, wanted),
            kept,
        })
    }

    /// Release one tree block at the commit. The claim proves that the
    /// current tree reaches it. Its old bytes stay readable until then.
    pub fn release_block<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        claim: &BlockClaim,
    ) -> Result<(), PlanError<D::Error>> {
        self.release_now(device, writer, plan, Evidence::Block(claim))?;
        plan.foreign = true;
        Ok(())
    }

    /// Release an extent, or a part of it, that a mapping item names. That
    /// no other item names it is for FSCK to check (META2c.5).
    pub fn release_extent<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        claim: &ExtentClaim,
    ) -> Result<(), PlanError<D::Error>> {
        self.release_now(device, writer, plan, Evidence::Extent(claim))?;
        plan.foreign = true;
        Ok(())
    }

    /// Let the plan write data into an existing unwritten extent, or a part of
    /// it, that a mapping item names. The blocks keep their bits, so no bitmap
    /// block is logged. The commit accepts data for blocks that the plan has
    /// allocated or converted, and the writer accepts only data that a new item
    /// names.
    ///
    /// The committed state decides whether the blocks have no contents, because
    /// a crash before the commit is durable brings it back. If the claim comes
    /// from the plan's view and the plan has changed the mapping, the committed
    /// items of the same file are looked up: each block has to be unwritten there,
    /// with the same allocation generation and at the same logical block or where
    /// [`Self::relocate_extent`] says that it was. Otherwise the call is refused
    /// with [`PlanError::Data`] and only the plan is at fault. The search takes one
    /// walk for each committed item. It runs if the plan has staged the leaf that
    /// holds the item, the anchor or any leaf of the inode tree, also for
    /// another inode.
    ///
    /// The plan keeps what it has found together with that mapping. An entry backs
    /// a later claim only for the same inode, allocation generation and committed
    /// logical block.
    pub fn convert_extent<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        claim: &ExtentClaim,
    ) -> Result<(), PlanError<D::Error>> {
        let mut sound = self.unwritten_now(device, writer, plan, claim)?;
        while let Some(rest) = claim.part(sound, claim.blocks() - sound) {
            sound += self.unwritten_now(device, writer, plan, &rest)?;
        }
        self.note_converted(plan, claim)?;
        plan.foreign = true;
        Ok(())
    }

    /// The same for as many blocks of the claim, one at least, as one committed
    /// item holds. Returns how many.
    pub(crate) fn convert<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        claim: &ExtentClaim,
    ) -> Result<u32, PlanError<D::Error>> {
        let sound = self.unwritten_now(device, writer, plan, claim)?;
        if let Some(claim) = claim.part(0, sound) {
            self.note_converted(plan, &claim)?;
        }
        Ok(sound)
    }

    /// [`Self::unwritten`], and whose mistake it is if the bitmap contradicts the claim.
    fn unwritten_now<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &Plan<'_, Q>,
        claim: &ExtentClaim,
    ) -> Result<u32, PlanError<D::Error>> {
        let result = self.unwritten(device, writer, plan, claim);
        if self.has_doubt() {
            return Err(self.explain(device, writer, plan).into());
        }
        result
    }

    /// How many blocks from the start of the claim on may get their first data. The caller
    /// asks for the source of a contradiction.
    fn unwritten<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &Plan<'_, Q>,
        claim: &ExtentClaim,
    ) -> Result<u32, PlanError<D::Error>> {
        let evidence = Evidence::Extent(claim);
        let start = claim.start();
        // Written blocks change by copy on write only.
        if claim.state() != Mapped::Unwritten {
            return Err(PlanError::Data { block: start });
        }
        self.check_taken(writer, plan, &evidence)?;
        let end = self.unused(writer, plan, &evidence)?;
        let group = writer.context().group;
        let spans = Spans {
            next: start - group.start(),
            end: end - group.start(),
        };
        for span in spans {
            self.check_set(device, writer, plan, &evidence, span)?;
        }
        let origin = plan.origin(start);
        let mut view = View::planned(device, writer, plan);
        match unwritten_before(&mut view, claim, origin, &mut self.buffers.mask) {
            Ok(0) => Err(PlanError::Data { block: start }),
            // Moves are recorded apart from the items.
            Ok(blocks) => Ok(blocks.min(plan.origin_length(start, claim.blocks()))),
            Err(error) => {
                if matches!(error, ViewError::Structure(_)) {
                    writer.fault();
                }
                Err(error.into())
            }
        }
    }

    fn note_converted<E, Q: Pages + ?Sized>(
        &self,
        plan: &mut Plan<'_, Q>,
        claim: &ExtentClaim,
    ) -> Result<(), PlanError<E>> {
        let mark = plan.converted_mark();
        // One entry for each part that has moved on its own.
        let mut rest = Some(*claim);
        while let Some(claim) = rest {
            let start = claim.start();
            let blocks = plan.origin_length(start, claim.blocks());
            let new = Converted {
                start,
                blocks,
                owner: claim.owner(),
                logical: plan.origin(start).unwrap_or(claim.logical()),
                allocation_generation: claim.allocation_generation(),
            };
            let count = plan.converted;
            let last = plan.storage.converted[..count].last_mut();
            if let Some(last) = last.filter(|l| l.precedes(&new))
                && let Some(sum) = last.blocks.checked_add(blocks)
            {
                last.blocks = sum;
            } else if let Some(slot) = plan.storage.converted.get_mut(count) {
                *slot = new;
                plan.converted += 1;
            } else {
                // A full table changes nothing.
                plan.rewind_converted(mark);
                return check_table(Resource::Records, count, count + 1);
            }
            rest = claim.part(blocks, claim.blocks() - blocks);
        }
        plan.edits += 1;
        Ok(())
    }

    /// Record where the committed state maps an extent before the plan gives it
    /// another logical block in the same file. The claim comes from the committed
    /// state or from the plan's current view, and must be recorded before the
    /// move. Blocks that have moved before keep their first record. A later
    /// failed check of the bitmap then finds the committed owner. The record only
    /// says where to look; the committed state decides.
    pub fn relocate_extent<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        claim: &ExtentClaim,
    ) -> Result<(), PlanError<E>> {
        let evidence = Evidence::Extent(claim);
        let (start, _) = evidence.range();
        self.open(writer, plan)?;
        plan.accepts(&claim.stamp)?;
        let end = self.inside(writer, &evidence)?;
        // Count first, so that a full table changes nothing.
        for store in [false, true] {
            let (mut at, mut count) = (start, plan.moved);
            while at < end {
                let known = plan.storage.moved[..plan.moved].iter();
                let next = known
                    .filter(|m| m.start + u64::from(m.blocks) > at)
                    .min_by_key(|m| m.start);
                let stop = match next {
                    Some(m) if m.start <= at => {
                        at = m.start + u64::from(m.blocks);
                        continue;
                    }
                    Some(m) => end.min(m.start),
                    None => end,
                };
                check_table(Resource::Records, plan.storage.moved.len(), count + 1)?;
                if store {
                    plan.storage.moved[count] = Moved {
                        start: at,
                        blocks: (stop - at) as u32,
                        logical: claim.logical() + (at - start),
                    };
                }
                count += 1;
                at = stop;
            }
            if store {
                plan.moved = count;
            }
        }
        plan.edits += 1;
        plan.foreign = true;
        Ok(())
    }

    /// The end of a claimed range, if it lies in the dynamic area.
    fn inside<E, P: Pages + ?Sized>(
        &self,
        writer: &GroupWriter<'_, '_, P>,
        claim: &Evidence<'_>,
    ) -> Result<u64, PlanError<E>> {
        let (start, blocks) = claim.range();
        let group = writer.context().group;
        start
            .checked_add(blocks.into())
            .filter(|end| blocks != 0 && group.is_dynamic(start) && *end <= group.end())
            .ok_or(PlanError::Release {
                block: start,
                reason: ReleaseError::Range,
            })
    }

    /// An open plan could allocate a block only because the bitmap called it free.
    /// A tree that has had the block since before the plan contradicts that.
    fn check_taken<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &Plan<'_, Q>,
        claim: &Evidence<'_>,
    ) -> Result<(), PlanError<E>> {
        self.open(writer, plan)?;
        plan.accepts(claim.stamp())?;
        if claim.generation() >= plan.sequence {
            return Ok(());
        }
        let (start, blocks) = claim.range();
        let taken = self.reserved[..self.count].iter();
        let first = taken
            .filter(|r| overlap(r.start, r.blocks, start, blocks))
            .map(|r| r.start.max(start))
            .min();
        match first {
            Some(block) => Err(self.contradiction(writer, claim, block).into()),
            None => Ok(()),
        }
    }

    /// Check that a claimed range is current, inside the group, and that no plan
    /// has released, allocated or staged any of it. Returns its end.
    fn unused<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &Plan<'_, Q>,
        claim: &Evidence<'_>,
    ) -> Result<u64, PlanError<E>> {
        self.open(writer, plan)?;
        plan.accepts(claim.stamp())?;
        let (start, blocks) = claim.range();
        let end = self.inside(writer, claim)?;
        let refuse = |block, reason| Err(PlanError::Release { block, reason });
        let hits = |&&(s, b): &&(u64, u32)| overlap(s, b, start, blocks);
        if let Some(&(s, _)) = plan.released().iter().find(hits) {
            return refuse(s.max(start), ReleaseError::Twice);
        }
        let fresh = &self.reserved[..self.count];
        if let Some(r) = fresh
            .iter()
            .find(|r| overlap(r.start, r.blocks, start, blocks))
        {
            return refuse(r.start.max(start), ReleaseError::Fresh);
        }
        let staged = &plan.storage.homes[..plan.images];
        if let Some(&home) = staged.iter().find(|h| (start..end).contains(h)) {
            return refuse(home, ReleaseError::Staged);
        }
        Ok(end)
    }

    /// [`Self::release`], and whose mistake it is if the bitmap contradicts the claim.
    pub(crate) fn release_now<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        claim: Evidence<'_>,
    ) -> Result<(), PlanError<D::Error>> {
        let result = self.release(device, writer, plan, claim);
        if self.has_doubt() {
            return Err(self.explain(device, writer, plan).into());
        }
        result
    }

    /// Not public: the bits alone cannot say who owns a block. The caller asks for the
    /// source of a contradiction.
    pub(crate) fn release<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        claim: Evidence<'_>,
    ) -> Result<(), PlanError<D::Error>> {
        let (spans, joins) = self.check_release(writer, plan, &claim)?;
        // Check the bits and stage the bitmap block. Its bits change only
        // when the plan is sealed, so a failure at the second block leaves an
        // equal copy of the first and no release.
        for span in spans {
            self.check_set(device, writer, plan, &claim, span)?;
            let home = writer.context().group.bitmap_start() + span.0;
            plan.stage_bitmap(home, &self.buffers.bitmap)?;
        }
        let (start, blocks) = claim.range();
        if joins {
            plan.storage.freed[plan.freed - 1].1 += blocks;
        } else {
            plan.storage.freed[plan.freed] = (start, blocks);
            plan.freed += 1;
        }
        plan.edits += 1;
        Ok(())
    }

    /// The part of a release before its first read. Gives the claimed blocks by bitmap
    /// block, and whether they continue the last release.
    #[inline(never)]
    fn check_release<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &Plan<'_, Q>,
        claim: &Evidence<'_>,
    ) -> Result<(Spans, bool), PlanError<E>> {
        self.check_taken(writer, plan, claim)?;
        let end = self.unused(writer, plan, claim)?;
        let (start, blocks) = claim.range();
        let group = &writer.context().group;
        // An extent that continues the last one shares its slot.
        let next = plan.released().last().map(|l| l.0 + u64::from(l.1));
        let sum = plan.released().last().and_then(|l| l.1.checked_add(blocks));
        let joins = matches!(claim, Evidence::Extent(_)) && next == Some(start) && sum.is_some();
        let slots = plan.freed + usize::from(!joins);
        check_table(Resource::Records, plan.storage.freed.len(), slots)?;

        let spans = Spans {
            next: start - group.start(),
            end: end - group.start(),
        };
        let new = spans
            .filter(|(k, _, _)| plan.slot(group.bitmap_start() + k).is_none())
            .count();
        if plan.images + new > plan.room() {
            return Err(PlanError::Images {
                needed: plan.images + new,
                limit: plan.limit,
            });
        }
        Ok((spans, joins))
    }

    /// Check that the bitmap has the claimed blocks of one span, and leave
    /// that bitmap block in its buffer.
    #[inline(never)]
    fn check_set<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &Plan<'_, Q>,
        claim: &Evidence<'_>,
        (k, bit, count): (u64, u64, u64),
    ) -> Result<(), PlanError<D::Error>> {
        self.stats.bitmap_reads += self.load_planned(device, writer, plan, k)?;
        let group = &writer.context().group;
        let clear = (bit..bit + count).find(|i| !is_set(&self.buffers.bitmap, *i));
        match clear {
            Some(i) => {
                let block = group.start() + k * BITS + i;
                Err(self.contradiction(writer, claim, block).into())
            }
            None => Ok(()),
        }
    }

    /// Note that a tree names `block`, which the bitmap calls free.
    #[cold]
    #[inline(never)]
    fn contradiction<E, P: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        claim: &Evidence<'_>,
        block: u64,
    ) -> ViewError<E> {
        let claim = match claim {
            Evidence::Block(claim) => Claimed::Block(**claim),
            Evidence::Extent(claim) => Claimed::Extent(**claim),
        };
        self.doubt = Some((claim, block));
        ViewError::Structure(unset(&writer.context().group, block))
    }

    /// Whether a contradiction waits for [`Self::explain`].
    pub(crate) const fn has_doubt(&self) -> bool {
        self.doubt.is_some()
    }

    /// Forget what an operation has left that did not end.
    pub(crate) const fn forget_doubt(&mut self) {
        self.doubt = None;
    }

    /// Judge a tree that names a block which the bitmap calls free. That is
    /// damage unless only the plan's own edit names it. The plan has not changed since the
    /// failed check. The walks that this takes stand on the stack that the check has given
    /// back.
    #[cold]
    #[inline(never)]
    pub(crate) fn explain<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &Plan<'_, Q>,
    ) -> ViewError<D::Error> {
        let Some((claim, block)) = &self.doubt else {
            return ViewError::Stopped;
        };
        let claim = match claim {
            Claimed::Block(claim) => Evidence::Block(claim),
            Claimed::Extent(claim) => Evidence::Extent(claim),
        };
        let block = *block;
        let mut damaged = claim.stamp().plan.is_none();
        if !damaged {
            let origin = plan.origin(block);
            let mut view = View::planned(device, writer, plan);
            match names_committed(&mut view, &claim, block, origin, &mut self.buffers.mask) {
                Ok(named) => damaged = named,
                Err(error) => {
                    self.doubt = None;
                    return error;
                }
            }
        }
        self.doubt = None;
        if damaged {
            writer.fault();
        }
        ViewError::Structure(unset(&writer.context().group, block))
    }

    /// Check that a block which gets a new place in its tree stays allocated:
    /// its bit is set, and this plan does not release it. The caller asks for the source of
    /// a contradiction.
    pub(crate) fn keep<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &Plan<'_, Q>,
        claim: &BlockClaim,
    ) -> Result<(), PlanError<D::Error>> {
        self.open(writer, plan)?;
        plan.accepts(&claim.stamp)?;
        let block = claim.address();
        if plan.released().iter().any(|f| overlap(f.0, f.1, block, 1)) {
            // Blocks of disjoint key intervals differ, so the caller has
            // released it.
            let reason = ReleaseError::Twice;
            return Err(PlanError::Release { block, reason });
        }
        let at = block - writer.context().group.start();
        let span = (at / BITS, at % BITS, 1);
        self.check_set(device, writer, plan, &Evidence::Block(claim), span)
    }

    /// Stage the first version of a tree block that this plan allocated.
    /// `image` is complete, sealed and stamped with [`Plan::sequence`].
    pub fn put_new<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        block: u64,
        image: &Block,
    ) -> Result<(), PlanError<E>> {
        self.open(writer, plan)?;
        let own = self.reserved[..self.count].iter().any(|r| {
            r.plan == plan.id
                && r.content == Content::Metadata
                && overlap(r.start, r.blocks, block, 1)
        });
        if !own {
            return Err(PlanError::Home { block });
        }
        plan.foreign = true;
        stage_image(writer, plan, block, image, None)
    }

    /// Stage a new version of an existing tree block. The claim proves that
    /// the tree reaches it. Its type and owner cannot change.
    pub fn put<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        claim: &BlockClaim,
        image: &Block,
    ) -> Result<(), PlanError<E>> {
        self.open(writer, plan)?;
        plan.accepts(&claim.stamp)?;
        let block = claim.address();
        let freed = |&(s, b): &(u64, u32)| overlap(s, b, block, 1);
        if plan.released().iter().any(freed) {
            return Err(PlanError::Home { block });
        }
        plan.foreign = true;
        stage_image(writer, plan, block, image, Some(claim.envelope()))
    }

    /// Change the roots, their levels and the inode counters of the anchor.
    /// The next inode number may only stay the same or increase. The free
    /// count follows the allocator, and the other fields are fixed.
    pub fn set_anchor<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        anchor: &Anchor,
    ) -> Result<(), PlanError<E>> {
        self.change_anchor(writer, plan, anchor)?;
        plan.foreign = true;
        Ok(())
    }

    /// The anchor of a complete operation.
    pub(crate) fn change_anchor<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        anchor: &Anchor,
    ) -> Result<(), PlanError<E>> {
        self.open(writer, plan)?;
        let old = plan.anchor;
        // Plan::has_made relies on the upper end of the range never shrinking,
        // even between two updates in the same plan.
        range(
            Structure::Anchor,
            Field::NextInode,
            old.next_inode,
            envelope::MAX_INODE + 1,
            anchor.next_inode,
        )
        .map_err(PlanError::Image)?;
        let new = Anchor {
            free_blocks: old.free_blocks,
            reserve_blocks: old.reserve_blocks,
            quota_root: old.quota_root,
            quota_root_level: old.quota_root_level,
            ..*anchor
        };
        // Check the values before they reach the plan.
        new.encode(plan.sequence, writer.context(), &mut self.buffers.mask)
            .map_err(PlanError::Image)?;
        plan.slot_for(writer.context().group.start())?;
        plan.anchor = new;
        plan.edits += 1;
        plan.stage_anchor(writer.context())
    }

    /// Commit the plan with its new data blocks, ascending by address. Its
    /// images go to the ring in home order.
    ///
    /// The file mappings of the plan are checked against its own tables first. One
    /// that contradicts them is refused as [`PlanError::Data`]. Then nothing was
    /// issued and nothing is sealed.
    ///
    /// After [`WriteError::CheckpointRequired`] nothing was issued: run a
    /// checkpoint and commit the same plan again. It is sealed by then, so it can be
    /// committed or dropped, but not edited. After success, or once the
    /// writer has stopped, the plan is finished. Whether an interrupted
    /// commit is durable is for the next recovery to decide.
    pub fn commit<D: BlockDevice, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &mut GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        data: &[(u64, &Block)],
        order: CommitOrder,
    ) -> Result<Commit, PlanError<D::Error>> {
        self.finish_plan(writer, plan, data)?;
        self.commit_finished(device, writer, plan, data, order)
    }

    /// The rest of it, for a plan that passed and is sealed.
    #[inline(never)]
    fn commit_finished<D: BlockDevice, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &mut GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        data: &[(u64, &Block)],
        order: CommitOrder,
    ) -> Result<Commit, PlanError<D::Error>> {
        // The plan has its last images now, so their order is made here, in each call: the
        // page of the mask may have served another plan since the last one. `check_backing`
        // was the last to need it before, and each later use fills it first.
        let homes = &plan.storage.homes[..plan.images];
        let pages = &*plan.storage.pages;
        // A page that is missing is named by its slot, before the writer has a say.
        if let Some(i) = (0..plan.images).find(|i| pages.page(*i).is_none()) {
            return Err(lost(i, plan.limit));
        }
        let order_of_homes = by_home(homes, &mut self.buffers.mask).ok_or(PlanError::Images {
            needed: plan.images,
            limit: MAX_IMAGES,
        })?;
        let batch = Batch {
            images: Planned {
                homes,
                order: order_of_homes,
                pages,
            },
            data,
            freed: plan.released(),
            order,
        };
        match writer.commit_batch(device, &batch) {
            Ok(done) => {
                plan.state = State::Done;
                let (free, counted) = self.free_after(writer.context(), plan);
                self.settle(Stamp::of(writer), free, counted);
                Ok(done)
            }
            Err(WriteError::CheckpointRequired(trigger)) => {
                Err(PlanError::CheckpointRequired(trigger))
            }
            Err(error) => {
                if writer.is_stopped() {
                    plan.state = State::Done;
                }
                Err(PlanError::Write(error))
            }
        }
    }

    /// The part of [`Self::commit`] before the writer. Each step is a call of its own, so
    /// that the stack holds one of them at a time.
    #[inline(never)]
    fn finish_plan<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        data: &[(u64, &Block)],
    ) -> Result<(), PlanError<E>> {
        self.check_plan(writer, plan, data)?;
        if plan.state != State::Open {
            return Ok(());
        }
        self.check_backing(writer.context(), plan)?;
        let (free, _) = self.free_after(writer.context(), plan);
        seal(plan, writer.context(), free)
    }

    /// What a commit asks of the plan's state, its blocks and the new data.
    #[inline(never)]
    fn check_plan<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &Plan<'_, Q>,
        data: &[(u64, &Block)],
    ) -> Result<(), PlanError<E>> {
        self.sync(writer)?;
        plan.current(writer)?;
        if writer.is_stopped() {
            return Err(ViewError::Stopped.into());
        }
        if plan.state == State::Unfinished {
            return Err(PlanError::Unfinished);
        }
        let own = |r: &&Reserved| r.plan == plan.id;
        for r in self.reserved[..self.count].iter().filter(own) {
            if r.content == Content::Metadata {
                let mut blocks = r.start..r.start + u64::from(r.blocks);
                if let Some(block) = blocks.find(|b| plan.slot(*b).is_none()) {
                    return Err(PlanError::Unused { block });
                }
            }
        }
        for &(block, _) in data {
            let allocated = self.reserved[..self.count]
                .iter()
                .filter(own)
                .any(|r| r.content == Content::Data && overlap(r.start, r.blocks, block, 1));
            let within = |f: &(u64, u32)| overlap(f.0, f.1, block, 1);
            let converted = plan.converted().iter().any(|c| within(&c.extent()));
            if !allocated && (!converted || plan.released().iter().any(within)) {
                return Err(PlanError::Data { block });
            }
        }
        Ok(())
    }

    /// The count of free blocks and its confirmed part, for after the commit of `plan`.
    #[inline(never)]
    fn free_after<Q: Pages + ?Sized>(
        &self,
        context: &Context,
        plan: &Plan<'_, Q>,
    ) -> (Option<u64>, Counted) {
        let own = |r: &&Reserved| r.plan == plan.id;
        let taken: u64 = plan.used.iter().sum();
        let given: u64 = plan.released().iter().map(|f| u64::from(f.1)).sum();
        // A plan that took or gave blocks went through `require` or not at
        // all. Without a count there is nothing to carry over.
        let free = self
            .free
            .map(|f| f.saturating_sub(taken).saturating_add(given));
        // The same for the counted part of the bitmap.
        let end = context.group.start() + self.counted.next * BITS;
        let inside = |start: u64, blocks: u32| {
            let last = (start + u64::from(blocks)).min(end);
            last.saturating_sub(start)
        };
        let runs = self.reserved[..self.count].iter().filter(own);
        let taken: u64 = runs.map(|r| inside(r.start, r.blocks)).sum();
        let given: u64 = plan.released().iter().map(|f| inside(f.0, f.1)).sum();
        let counted = Counted {
            blocks: self.counted.blocks.saturating_sub(taken) + given,
            ..self.counted
        };
        (free, counted)
    }

    /// Hold all file mappings in the images of a plan against its own tables. The
    /// caller may have edited them since the last operation looked.
    ///
    /// - A new block has to be one that the plan has allocated for data, and such a
    ///   block has to be called new.
    /// - A converted block is still that of the evidence: the same inode and
    ///   generation, allocation, and committed place, or where a recorded move has
    ///   put it. It is unwritten or has contents of this plan.
    /// - Nothing else has contents of this plan.
    /// - No mapping names a block that the plan releases or stages, and no two of
    ///   them name the same new or converted block.
    ///
    /// This reads nothing. Mappings in blocks that the plan has not staged, and
    /// two old mappings of one old block, are for FSCK to find. So is a new data
    /// block that no mapping names.
    #[inline]
    fn check_backing<E, Q: Pages + ?Sized>(
        &mut self,
        context: &Context,
        plan: &Plan<'_, Q>,
    ) -> Result<(), PlanError<E>> {
        let mut counted = [0; MAX_IMAGES.div_ceil(64)];
        self.name_counted(context, plan, &mut counted)?;
        if counted == [0; MAX_IMAGES.div_ceil(64)] {
            return Ok(());
        }
        self.name_once(context, plan, &counted)
    }

    /// Check each mapping and mark the images whose mappings name counted blocks.
    #[inline(never)]
    fn name_counted<E, Q: Pages + ?Sized>(
        &self,
        context: &Context,
        plan: &Plan<'_, Q>,
        counted: &mut [u64; MAX_IMAGES.div_ceil(64)],
    ) -> Result<(), PlanError<E>> {
        let runs = &self.reserved[..self.count];
        for i in 0..plan.images {
            plan.for_each_mapping(i, context, &mut |owner, item| {
                plan.check_item(runs, owner, item).map(|names| {
                    counted[i / 64] |= u64::from(names) << (i % 64);
                })
            })?;
        }
        Ok(())
    }

    /// One bit for each block of the tables, in as many passes as that takes. A block
    /// that has its bit already is named twice.
    #[inline(never)]
    fn name_once<E, Q: Pages + ?Sized>(
        &mut self,
        context: &Context,
        plan: &Plan<'_, Q>,
        counted: &[u64; MAX_IMAGES.div_ceil(64)],
    ) -> Result<(), PlanError<E>> {
        const WINDOW: u64 = 8 * 4096;
        let runs = &self.reserved[..self.count];
        let mask = &mut self.buffers.mask;
        let mut window = 0..WINDOW;
        loop {
            mask.fill(0);
            let mut more = false;
            for i in (0..plan.images).filter(|i| counted[i / 64] >> (i % 64) & 1 != 0) {
                plan.for_each_mapping(i, context, &mut |_, item| {
                    let end = item.physical + u64::from(item.blocks);
                    let mut at = item.physical;
                    while at < end {
                        let part = plan.part(runs, at, end);
                        if let Some(first) = part.number() {
                            let last = first + (part.end - at);
                            more |= last > window.end;
                            for n in first.max(window.start)..last.min(window.end) {
                                let (byte, bit) = ((n % WINDOW / 8) as usize, 1 << (n % 8));
                                if mask[byte] & bit != 0 {
                                    return Err(at + (n - first));
                                }
                                mask[byte] |= bit;
                            }
                        }
                        at = part.end;
                    }
                    Ok(())
                })?;
            }
            if !more {
                return Ok(());
            }
            window = window.end..window.end + WINDOW;
        }
    }

    /// Drop a plan. Its blocks and its promise are available again, and
    /// nothing else changes. A plan that is dropped without this keeps them
    /// until the next commit.
    pub fn abort<Q: Pages + ?Sized>(&mut self, plan: Plan<'_, Q>) {
        if plan.stamp != self.stamp || plan.state == State::Done {
            return;
        }
        for (total, promised) in self.promised.iter_mut().zip(plan.promised) {
            *total = total.saturating_sub(promised);
        }
        let mut kept = 0;
        for i in 0..self.count {
            if self.reserved[i].plan != plan.id {
                self.reserved[kept] = self.reserved[i];
                kept += 1;
            }
        }
        // A plan without runs leaves the searches of others alone.
        self.runs += u64::from(kept != self.count);
        self.count = kept;
    }
}

impl Search {
    /// Go on with `old` if it is the same search in the same state, else
    /// start anew.
    fn resume(old: Option<Self>, request: &Request, state: SearchState) -> Self {
        let same = |s: &Self| {
            let goal = request.goal == s.request.goal || request.goal == s.resume;
            let request = Request {
                goal: s.request.goal,
                ..*request
            };
            goal && request == s.request && state == s.state
        };
        old.filter(same).unwrap_or(Self {
            request: *request,
            resume: request.goal,
            state,
            pass: Pass::Hinted,
            done: 0,
            best: None,
            kept: None,
            longest: 0,
        })
    }
}

/// Stage a tree block. `old` is the version it replaces.
fn stage_image<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
    writer: &GroupWriter<'_, '_, P>,
    plan: &mut Plan<'_, Q>,
    home: u64,
    image: &Block,
    old: Option<&Envelope>,
) -> Result<(), PlanError<E>> {
    let entry = Entry {
        home,
        checksum: envelope::stored(image),
        kind: Kind::Metadata,
    };
    let new = check_metadata_image(&entry, image, plan.sequence, writer.context())
        .map_err(PlanError::Image)?;
    if let Some(old) = old
        && (new.magic, new.owner, new.owner_generation)
            != (old.magic, old.owner, old.owner_generation)
    {
        return Err(PlanError::Home { block: home });
    }
    let i = plan.slot_for(home)?;
    plan.page(i)?.copy_from_slice(image);
    plan.edits += 1;
    Ok(())
}

/// Clear the released bits and set the anchor's free count, if the anchor
/// changes for another reason. The count is advisory, so that an allocation
/// alone need not log the anchor.
#[inline(never)]
fn seal<E, Q: Pages + ?Sized>(
    plan: &mut Plan<'_, Q>,
    context: &Context,
    free: Option<u64>,
) -> Result<(), PlanError<E>> {
    let group = &context.group;
    let sequence = plan.sequence;
    for i in 0..plan.freed {
        let (start, blocks) = plan.storage.freed[i];
        let next = start - group.start();
        for (k, bit, count) in (Spans {
            next,
            end: next + u64::from(blocks),
        }) {
            let slot = plan.slot_for(group.bitmap_start() + k)?;
            let page = plan.page(slot)?;
            assign(page, bit, count, false);
            envelope::renew(page, sequence);
        }
    }
    if plan.slot(group.start()).is_some() {
        if let Some(free) = free {
            plan.anchor.free_blocks = free;
        }
        plan.stage_anchor(context)?;
    }
    plan.state = State::Sealed;
    plan.edits += 1;
    Ok(())
}

/// A range of group blocks, cut at bitmap blocks: index, first bit, length.
#[derive(Clone, Copy)]
struct Spans {
    next: u64,
    end: u64,
}

impl Iterator for Spans {
    type Item = (u64, u64, u64);
    fn next(&mut self) -> Option<Self::Item> {
        if self.next >= self.end {
            return None;
        }
        let (k, bit) = (self.next / BITS, self.next % BITS);
        let count = (BITS - bit).min(self.end - self.next);
        self.next += count;
        Some((k, bit, count))
    }
}

fn is_set(page: &Block, i: u64) -> bool {
    page[ENVELOPE + (i / 8) as usize] >> (i % 8) & 1 == 1
}

/// Mark `start..start + blocks` busy in the mask of the bitmap block whose
/// first bit is block `first`. Remember the first free block it hides.
fn cover(mask: &mut Block, first: u64, start: u64, blocks: u32, hidden: &mut Option<u64>) {
    let end = (start + u64::from(blocks)).min(first + BITS);
    for block in start.max(first)..end {
        if !is_set(mask, block - first) {
            hidden.get_or_insert(block);
            assign(mask, block - first, 1, true);
        }
    }
}

/// The first run of `wanted` clear bits at or after `from`, else the first
/// one anywhere, else the longest shorter one.
fn choose(mask: &Block, from: u64, wanted: u32) -> Option<(u64, u32)> {
    let mut before = None;
    let mut longest: Option<(u64, u32)> = None;
    let mut i = 0;
    while i < BITS {
        if i % 8 == 0 && mask[ENVELOPE + (i / 8) as usize] == u8::MAX {
            i += 8;
            continue;
        }
        if is_set(mask, i) {
            i += 1;
            continue;
        }
        let start = i;
        while i < BITS && !is_set(mask, i) {
            i += 1;
        }
        // All positions fit in 16 bits.
        let near = start.max(from);
        if near < i && i - near >= u64::from(wanted) {
            return Some((near, wanted));
        }
        let blocks = (i - start) as u32;
        if blocks >= wanted {
            before.get_or_insert((start, wanted));
        } else if longest.is_none_or(|(_, l)| blocks > l) {
            longest = Some((start, blocks));
        }
    }
    before.or(longest)
}

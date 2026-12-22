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
//! where to look first, and the anchor's free count is not used at all. A
//! refusal for lack of space is always confirmed from the bitmap.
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
    envelope::{self, Context, ENVELOPE, Envelope, Generation},
    error::{Error, Field, Problem, Structure},
    free::{Bitmap, Summary, SummaryEntry, assign},
    journal::{
        descriptor::{Entry, Kind, MAX_IMAGES},
        image::check_metadata_image,
        storage::{Pages, Resource, ResourceError},
        writer::{Commit, CommitOrder, GroupWriter, Transaction, Trigger, WriteError},
    },
    layout::{BITS_PER_BITMAP_BLOCK as BITS, SUMMARY_ENTRIES_PER_BLOCK as PER_SUMMARY},
    tree::{BlockClaim, ExtentClaim},
    view::{Staged, Stamp, View, ViewError},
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
}

impl Default for Reserved {
    fn default() -> Self {
        Self {
            plan: 0,
            start: 0,
            blocks: 0,
            content: Content::Metadata,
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
    /// Bitmap homes read to confirm a lack of space.
    pub recount_reads: u64,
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
    /// The whole bitmap was searched and no block is free.
    Exhausted,
    /// The whole bitmap was searched and every free run is shorter.
    Fragmented {
        longest: u32,
    },
    /// The search budget ended first. This says nothing about free space.
    /// Continue with the goal `resume`.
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
    /// Data for a block that this plan did not allocate for data.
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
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
    limit: usize,
    promised: [u64; PURPOSES],
    used: [u64; PURPOSES],
    anchor: Anchor,
}

impl<P: Pages + ?Sized> Staged for Plan<'_, P> {
    fn version(&self) -> (u64, u64) {
        (self.id, self.edits)
    }
    fn staged(&self, home: u64) -> Option<&Block> {
        let i = self.slot(home)?;
        self.storage.pages.page(i)
    }
}

impl<P: Pages + ?Sized> Plan<'_, P> {
    /// The generation of every image of this plan.
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    /// The anchor with this plan's changes.
    pub const fn anchor(&self) -> &Anchor {
        &self.anchor
    }

    /// Distinct images staged so far.
    pub const fn images(&self) -> usize {
        self.images
    }

    /// The extents to be freed at the commit.
    pub fn released(&self) -> &[(u64, u32)] {
        &self.storage.freed[..self.freed]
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

    fn slot(&self, home: u64) -> Option<usize> {
        self.storage.homes[..self.images]
            .iter()
            .position(|h| *h == home)
    }

    /// The page of `home`, new if it has none. A new page is not cleared.
    fn slot_for<E>(&mut self, home: u64) -> Result<usize, PlanError<E>> {
        if let Some(i) = self.slot(home) {
            return Ok(i);
        }
        let i = self.images;
        if i >= self.limit {
            return Err(PlanError::Images {
                needed: i + 1,
                limit: self.limit,
            });
        }
        self.storage.homes[i] = home;
        self.images += 1;
        Ok(i)
    }

    fn page<E>(&mut self, i: usize) -> Result<&mut Block, PlanError<E>> {
        self.storage.pages.page_mut(i).ok_or(lost(i, self.limit))
    }

    /// Make `bitmap`, the checked current version, this plan's own version.
    fn stage_bitmap<E>(&mut self, home: u64, bitmap: &Block) -> Result<usize, PlanError<E>> {
        if let Some(i) = self.slot(home) {
            return Ok(i);
        }
        let i = self.slot_for(home)?;
        let sequence = self.sequence;
        let page = self.page(i)?;
        page.copy_from_slice(bitmap);
        restamp(page, sequence);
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

/// Give an edited block its generation and checksum.
fn restamp(page: &mut Block, sequence: u64) {
    page[48..56].copy_from_slice(&sequence.to_le_bytes());
    envelope::seal(page);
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
        Self {
            summary: [0; 4096],
            bitmap: [0; 4096],
            mask: [0; 4096],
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

/// Free blocks of the acknowledged state, without promises.
#[derive(Debug, Clone, Copy)]
struct Free {
    blocks: u64,
    /// Counted from the bitmap, not from summaries.
    exact: bool,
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
    free: Option<Free>,
    /// A recount in progress: the next bitmap block and the sum before it.
    recount: (u64, u64),
    budget: u64,
    report: Option<Report>,
    pub stats: Stats,
}

/// Bitmap blocks that one call may search by default.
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
            recount: (0, 0),
            budget: SEARCH_BUDGET,
            report: None,
            stats: Stats::default(),
        })
    }

    /// How many bitmap blocks one call may search, at least 1.
    pub fn set_budget(&mut self, blocks: u64) {
        self.budget = blocks.max(1);
    }

    /// The first difference found since the last call.
    pub fn take_report(&mut self) -> Option<Report> {
        self.report.take()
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
            self.settle(now, None);
        }
        Ok(())
    }

    fn settle(&mut self, now: Stamp, free: Option<Free>) {
        self.stamp = now;
        self.count = 0;
        self.promised = [0; PURPOSES];
        self.free = free;
        self.recount = (0, 0);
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
            limit: 0,
            promised: [0; PURPOSES],
            used: [0; PURPOSES],
            anchor,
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
        let short = |free: u64| {
            Purpose::ALL.into_iter().find(|p| {
                let withheld = p.withheld(anchor.reserve_blocks);
                // Both sums stay far below 2^64: they count group blocks.
                need.blocks[*p as usize] != 0
                    && free < promised.saturating_add(needed).saturating_add(withheld)
            })
        };
        let mut free = match self.free {
            Some(free) => free,
            None => self.sum(device, writer)?,
        };
        if !free.exact && short(free.blocks).is_some() {
            free = self.recount(device, writer)?;
        }
        match short(free.blocks) {
            None => Ok(()),
            Some(purpose) => Err(PlanError::NoSpace {
                purpose,
                needed,
                free: free.blocks,
                promised,
                withheld: purpose.withheld(anchor.reserve_blocks),
            }),
        }
    }

    /// Add up the summaries, as a mount does. A bitmap block with a pin
    /// counts by its pin.
    fn sum<D: ReadBlocks, P: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
    ) -> Result<Free, PlanError<D::Error>> {
        let mut view = View::new(device, writer);
        let mut blocks = 0;
        for k in 0..view.context().group.bitmap_blocks() {
            let home = view.context().group.bitmap_start() + k;
            let entry = if view.in_memory(home) {
                self.load(&mut view, k)?
            } else {
                // Without a usable summary block the bitmap is confirmed later.
                self.hint(&mut view, writer.tail().k, k)?
                    .unwrap_or_default()
            };
            blocks += u64::from(entry.free);
        }
        let free = Free {
            blocks,
            exact: false,
        };
        self.free = Some(free);
        Ok(free)
    }

    /// Count the clear bits of the acknowledged bitmap. Keeps its position
    /// when the budget ends.
    fn recount<D: ReadBlocks, P: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
    ) -> Result<Free, PlanError<D::Error>> {
        let mut view = View::new(device, writer);
        let group = view.context().group;
        for _ in 0..self.budget {
            let (k, sum) = self.recount;
            if k == group.bitmap_blocks() {
                break;
            }
            let reads = view.counts.reads;
            let current = self.load(&mut view, k)?;
            self.stats.recount_reads += view.counts.reads - reads;
            if view.counts.reads != reads {
                self.compare(&mut view, writer.tail().k, k, current)?;
            }
            self.recount = (k + 1, sum + u64::from(current.free));
        }
        let (k, blocks) = self.recount;
        if k < group.bitmap_blocks() {
            return Err(PlanError::Budget {
                resume: (group.start() + k * BITS).max(group.data_start()),
            });
        }
        self.recount = (0, 0);
        let free = Free {
            blocks,
            exact: true,
        };
        self.free = Some(free);
        Ok(free)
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
        let page = &mut self.buffers.summary;
        let limit = Generation::AtMost(self.stamp.newest());
        let held = self
            .hints
            .filter(|h| h.index == index && h.tail == tail)
            .map(|h| h.valid);
        let valid = match held {
            Some(valid) => valid,
            None => {
                self.hints = None;
                view.read_home(address, page)?;
                self.stats.summary_reads += 1;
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
        if plan.state != State::Open {
            return Err(PlanError::Closed);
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
        let (k, bit, blocks) = {
            let mut view = View::planned(device, writer, &*plan);
            self.search(&mut view, writer, request)?
        };
        let group = writer.context().group;
        let start = group.start() + k * BITS + bit;
        let slot = plan.stage_bitmap(group.bitmap_start() + k, &self.buffers.bitmap)?;
        let sequence = plan.sequence;
        let page = plan.page(slot)?;
        assign(page, bit, blocks.into(), true);
        restamp(page, sequence);
        plan.used[purpose as usize] += u64::from(blocks);
        plan.edits += 1;
        self.reserved[self.count] = Reserved {
            plan: plan.id,
            start,
            blocks,
            content: request.content,
        };
        self.count += 1;
        Ok(Allocation { start, blocks })
    }

    /// Find a run: bitmap block, first bit and length. On success the
    /// bitmap buffer holds that block's current version.
    fn search<D: ReadBlocks, P: Pages + ?Sized>(
        &mut self,
        view: &mut View<'_, D>,
        writer: &GroupWriter<'_, '_, P>,
        request: &Request,
    ) -> Result<(u64, u64, u32), PlanError<D::Error>> {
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
        let mut searched = 0;
        let mut kept = None;

        // First, the blocks whose entries promise the whole run, nearest
        // first. Remember the best of the others.
        let mut best: Option<(u16, u64)> = None;
        for k in (0..total).map(around) {
            let entry = if view.in_memory(group.bitmap_start() + k) {
                Some(self.load(view, k)?)
            } else {
                self.hint(view, tail, k)?
            };
            let longest = entry.map_or(0, |e| e.longest);
            if u32::from(longest) >= wanted {
                if searched == self.budget {
                    return Err(PlanError::Budget {
                        resume: block_of(k),
                    });
                }
                searched += 1;
                let found = self.examine(view, writer, request, k, from(k), wanted, false)?;
                kept = kept.or(found.kept);
                if let Some((bit, blocks)) = found.run.filter(|r| r.1 >= wanted) {
                    return Ok((k, bit, blocks));
                }
            } else if longest != 0 && best.is_none_or(|(l, _)| longest > l) {
                best = Some((longest, k));
            }
        }
        // Then the longest shorter one that the entries name.
        if let Some((longest, k)) = best
            && u32::from(longest) >= least
            && searched < self.budget
        {
            searched += 1;
            let found = self.examine(view, writer, request, k, from(k), wanted, false)?;
            kept = kept.or(found.kept);
            if let Some((bit, blocks)) = found.run.filter(|r| r.1 >= least) {
                return Ok((k, bit, blocks));
            }
        }
        // No entry helps. Only the bitmap can say that nothing is left.
        let mut longest = 0;
        for k in (0..total).map(around) {
            if searched == self.budget {
                return Err(PlanError::Budget {
                    resume: block_of(k),
                });
            }
            searched += 1;
            let found = self.examine(view, writer, request, k, from(k), wanted, true)?;
            kept = kept.or(found.kept);
            if let Some((bit, blocks)) = found.run {
                if blocks >= least {
                    return Ok((k, bit, blocks));
                }
                longest = longest.max(blocks);
            }
        }
        if let Some(block) = kept {
            return Err(PlanError::CheckpointRequired(Trigger::Reuse { block }));
        }
        if longest != 0 {
            return Err(PlanError::Fragmented { longest });
        }
        if self.count == 0 {
            // The count promised space that the bitmap does not have.
            self.free = Some(Free {
                blocks: 0,
                exact: false,
            });
        }
        Err(PlanError::Exhausted)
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
        self.release(device, writer, plan, &claim.stamp, claim.address(), 1)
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
        self.release(
            device,
            writer,
            plan,
            &claim.stamp,
            claim.start(),
            claim.blocks(),
        )
    }

    /// Not public: the bits alone cannot say who owns a block.
    fn release<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        device: &mut D,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        stamp: &Stamp,
        start: u64,
        blocks: u32,
    ) -> Result<(), PlanError<D::Error>> {
        self.open(writer, plan)?;
        if *stamp != plan.stamp {
            return Err(PlanError::Stale);
        }
        let group = writer.context().group;
        let refuse = |block, reason| Err(PlanError::Release { block, reason });
        let end = start
            .checked_add(blocks.into())
            .filter(|end| blocks != 0 && group.is_dynamic(start) && *end <= group.end());
        let Some(end) = end else {
            return refuse(start, ReleaseError::Range);
        };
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
        check_table(Resource::Records, plan.storage.freed.len(), plan.freed + 1)?;

        let spans = Spans {
            next: start - group.start(),
            end: end - group.start(),
        };
        let new = spans
            .filter(|(k, _, _)| plan.slot(group.bitmap_start() + k).is_none())
            .count();
        if plan.images + new > plan.limit {
            return Err(PlanError::Images {
                needed: plan.images + new,
                limit: plan.limit,
            });
        }
        // Check the bits and stage the bitmap block. Its bits change only
        // when the plan is sealed, so a failure at the second block leaves an
        // equal copy of the first and no release.
        for (k, bit, count) in spans {
            let home = group.bitmap_start() + k;
            let mut view = View::planned(device, writer, &*plan);
            self.load(&mut view, k)?;
            self.stats.bitmap_reads += view.counts.reads;
            let clear = (bit..bit + count).find(|i| !is_set(&self.buffers.bitmap, *i));
            if let Some(i) = clear {
                // A tree names a block that the bitmap calls free.
                let error = Error::new(
                    Structure::Bitmap,
                    Field::Bits,
                    Problem::Expected {
                        expected: 1,
                        actual: 0,
                    },
                );
                writer.fault();
                return Err(ViewError::Structure(error.item(i as usize).at(home)).into());
            }
            plan.stage_bitmap(home, &self.buffers.bitmap)?;
        }
        plan.storage.freed[plan.freed] = (start, blocks);
        plan.freed += 1;
        plan.edits += 1;
        Ok(())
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
        if claim.stamp != plan.stamp {
            return Err(PlanError::Stale);
        }
        let block = claim.address();
        let freed = |&(s, b): &(u64, u32)| overlap(s, b, block, 1);
        if plan.released().iter().any(freed) {
            return Err(PlanError::Home { block });
        }
        stage_image(writer, plan, block, image, Some(claim.envelope()))
    }

    /// Change the anchor: roots, their levels and the inode counters. The
    /// free count follows the allocator, and the other fields are fixed.
    pub fn set_anchor<E, P: Pages + ?Sized, Q: Pages + ?Sized>(
        &mut self,
        writer: &GroupWriter<'_, '_, P>,
        plan: &mut Plan<'_, Q>,
        anchor: &Anchor,
    ) -> Result<(), PlanError<E>> {
        self.open(writer, plan)?;
        let old = plan.anchor;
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
    /// After [`WriteError::CheckpointRequired`] nothing was issued: run a
    /// checkpoint and commit the same plan again. After success, or once the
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
        self.sync(writer)?;
        plan.current(writer)?;
        if writer.is_stopped() {
            return Err(ViewError::Stopped.into());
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
            if !allocated {
                return Err(PlanError::Data { block });
            }
        }
        let taken: u64 = plan.used.iter().sum();
        let given: u64 = plan.released().iter().map(|f| u64::from(f.1)).sum();
        // A plan that took or gave blocks went through `require` or not at
        // all. Without a count there is nothing to carry over.
        let free = self.free.map(|f| Free {
            blocks: f.blocks.saturating_sub(taken).saturating_add(given),
            ..f
        });
        if plan.state == State::Open {
            seal(plan, writer.context(), free)?;
        }

        // Home order, without a second list of the pages.
        let mut images = [(0, &EMPTY); MAX_IMAGES];
        for (i, slot) in images[..plan.images].iter_mut().enumerate() {
            let page = plan.storage.pages.page(i);
            *slot = (plan.storage.homes[i], page.ok_or(lost(i, plan.limit))?);
        }
        let images = &mut images[..plan.images];
        images.sort_unstable_by_key(|i| i.0);
        let transaction = Transaction {
            images,
            data,
            freed: plan.released(),
            order,
        };
        match writer.commit(device, &transaction) {
            Ok(done) => {
                plan.state = State::Done;
                self.settle(Stamp::of(writer), free);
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
        self.count = kept;
    }
}

static EMPTY: Block = [0; 4096];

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
fn seal<E, Q: Pages + ?Sized>(
    plan: &mut Plan<'_, Q>,
    context: &Context,
    free: Option<Free>,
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
            restamp(page, sequence);
        }
    }
    if plan.slot(group.start()).is_some() {
        if let Some(free) = free {
            plan.anchor.free_blocks = free.blocks;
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

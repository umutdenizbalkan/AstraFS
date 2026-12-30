// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The ring writer and the checkpoint of one group.
//!
//! A writer exists only for a group whose recovery finished: it consumes the
//! [`Admission`]. Every rule is checked before the first device write of an
//! operation, so an invalid transaction leaves the ring and the writer as
//! they were. The first failed write or flush stops the writer for good, and
//! the next open decides from the durable bytes.
//!
//! The writer judges complete images. It cannot know whether an image is the
//! right change, or whether a data block was free before: the caller's trees
//! and the [allocator](crate::format2::alloc) answer for that. It does
//! enforce the reuse rules that depend on the live ring.

use super::{
    descriptor::{Descriptor, Entry, Header, Kind, MAX_DATA_CHECK, MAX_IMAGES},
    image,
    images::Images,
    install::{Done, Halt, Io, Step, Traffic, lost},
    recover::Admission,
    scan::missing_page,
    storage::{
        ImageRecord, Pages, Record, Resource, ResourceError, Storage, TransactionRecord, Usage,
        put_transaction,
    },
    tail::{CLEAN, Tail},
};
use crate::{
    Block, BlockDevice,
    format2::{
        anchor::Anchor,
        envelope::{self, Context, Generation},
        error::{Error, Field, Problem, Structure},
        free::{Bitmap, Summary},
        layout::SUMMARY_ENTRIES_PER_BLOCK,
        view::unique,
    },
};
use core::sync::atomic::{AtomicBool, Ordering};

/// The most new data blocks in one two-flush transaction: one bit each in a
/// scratch page.
pub const MAX_DATA: usize = 8 * 4096;

/// Where the data flush goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitOrder {
    /// Data, flush, descriptor and images, flush.
    TwoFlush,
    /// Data, descriptor and images, one flush. Needs the `DATA_CHECK` feature.
    DataCheck,
}

/// A complete set of block changes. A transaction without data takes one
/// flush in either order.
#[derive(Debug, Clone, Copy)]
pub struct Transaction<'a> {
    /// Kind-1 images with their homes, stamped with
    /// [`GroupWriter::next_sequence`].
    pub images: &'a [(u64, &'a Block)],
    /// New data blocks by address, strictly ascending. They must be exactly
    /// the blocks that this transaction's items name as new.
    pub data: &'a [(u64, &'a Block)],
    /// Extents that this transaction frees, first block and length.
    pub freed: &'a [(u64, u32)],
    pub order: CommitOrder,
}

/// The same with images that lie anywhere.
pub(crate) struct Batch<'a, I> {
    pub images: I,
    pub data: &'a [(u64, &'a Block)],
    pub freed: &'a [(u64, u32)],
    pub order: CommitOrder,
}

/// The new data of a transaction, held against the items in its images.
struct NewItems<'a> {
    context: &'a Context,
    data: &'a [(u64, &'a Block)],
    /// One bit for each block of `data` that an item has named.
    seen: &'a mut Block,
    matched: usize,
    /// The first block that is not in `data`, or that is named again.
    bad: Option<u64>,
}

impl NewItems<'_> {
    /// Check one image and match its new items.
    #[inline(never)]
    fn check(&mut self, home: u64, block: &Block, sequence: u64) -> Result<(), Error> {
        let entry = Entry {
            home,
            checksum: envelope::stored(block),
            kind: Kind::Metadata,
        };
        let context = self.context;
        let envelope = image::check_metadata_image(&entry, block, sequence, context)?;
        image::for_each_item_of(&envelope, block, sequence, context, &mut |found| {
            for j in 0..found.item.item().blocks {
                let new = found.block(j);
                let slot = self.data.binary_search_by_key(&new.physical, |(b, _)| *b);
                let i = match slot {
                    Ok(i) if self.seen[i / 8] & 1 << (i % 8) == 0 => i,
                    _ => {
                        self.bad.get_or_insert(new.physical);
                        return Ok(());
                    }
                };
                self.seen[i / 8] |= 1 << (i % 8);
                self.matched += 1;
                if context.features.integrity() {
                    new.verify(context, self.data[i].1)?;
                }
            }
            Ok(())
        })
    }

    /// After the last image: a block that is only in the items, or only in the data.
    fn unmatched(&self) -> Option<u64> {
        let named = |i: &usize| self.seen[i / 8] & 1 << (i % 8) != 0;
        let unused = || (0..self.data.len()).find(|i| !named(i));
        self.bad.or_else(|| {
            let missing = self.matched != self.data.len();
            missing.then(|| unused().map_or(0, |i| self.data[i].0))
        })
    }
}

/// Blocks that must keep their content: those that a live data-check transaction
/// wrote or freed, and those that the newest transaction freed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Held {
    pub start: u64,
    pub blocks: u32,
}

impl Held {
    const fn contains(&self, block: u64) -> bool {
        block >= self.start && block - self.start < self.blocks as u64
    }
}

/// The length of the held table with which every transaction can be committed,
/// at worst after a checkpoint. `freed` is the most extents that one transaction
/// frees, so the length of the plan's table of them. `data` is the most blocks
/// of new data in one data-check transaction, or 0 without that order. A longer
/// table only saves data-check commits a checkpoint.
pub const fn held_slots(freed: usize, data: usize) -> usize {
    freed + data
}

/// Why a checkpoint is due or must come first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// More than half of the ring is in use.
    RingHalf,
    /// The transaction does not fit in the free part of the ring.
    RingSpace,
    /// The data counts after the tail would exceed `J - 2`.
    DataCount,
    /// A memory limit of the pinned images is reached.
    Pins(Resource),
    /// The table of held extents is full.
    Held,
    /// The live ring still depends on this block's content.
    Reuse { block: u64 },
}

/// A transaction that breaks a rule. The writer stays usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invalid {
    /// A codec rule: a count, a duplicate or prohibited home, an image that
    /// fails its check, a digest or a data count.
    Codec(Error),
    /// The data blocks are not strictly ascending, or too many.
    DataOrder,
    /// Data that no new item names, or a new item without its data.
    DataSet { block: u64 },
    /// This transaction both frees the block and gives it new content, or
    /// logs it and writes it as data.
    Conflict { block: u64 },
    /// An extent outside the dynamic area, or an empty one.
    Extent { block: u64 },
    /// The volume lacks the `DATA_CHECK` feature.
    NoDataCheck,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteError<E> {
    /// An earlier failure stopped this writer. Reopen the group.
    Stopped,
    /// Nothing was issued. Checkpoint, then try again.
    CheckpointRequired(Trigger),
    /// Nothing was issued.
    Invalid(Invalid),
    /// A counter cannot advance far enough for this operation. Nothing was
    /// issued. No later commit can succeed.
    Exhausted(Error),
    /// The storage cannot hold the transaction even with an empty ring, or has no page
    /// for one of its images. Nothing was issued.
    Resource(ResourceError),
    /// The writer stopped. The transaction is not acknowledged and may or
    /// may not be durable.
    Io { step: Step, error: E },
    /// The writer stopped because a block or page that it needed cannot be used. `step` says
    /// where. In a checkpoint, a home that it had to read is damaged, or the store of the
    /// writer no longer has the page of a pin. At [`Step::Commit`] no home was read: the
    /// store of the caller no longer has the page of an image, and the descriptor, and
    /// maybe some images, are written. Then the transaction is not
    /// acknowledged and none of its images is pinned, as after [`Self::Io`].
    Structure { step: Step, error: Error },
}

impl<E> From<Halt<E>> for WriteError<E> {
    fn from(halt: Halt<E>) -> Self {
        match halt {
            Halt::Io { step, error } => Self::Io { step, error },
            Halt::Structure { step, error } => Self::Structure { step, error },
        }
    }
}

impl<E> From<Invalid> for WriteError<E> {
    fn from(invalid: Invalid) -> Self {
        Self::Invalid(invalid)
    }
}

impl<E> From<Error> for WriteError<E> {
    fn from(error: Error) -> Self {
        Self::Invalid(Invalid::Codec(error))
    }
}

/// An acknowledged commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Commit {
    pub sequence: u64,
    pub traffic: Traffic,
}

/// Whether a checkpoint may set the clean flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Clean {
    /// Leave it clear.
    #[default]
    Never,
    /// After the homes are durable, read the anchor and every bitmap and
    /// summary block of the group. Set the flag only if the free counts and
    /// runs agree exactly. This adds reads and no write or flush.
    Prove,
}

/// The result of a clean-flag proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proof {
    NotAsked,
    Exact {
        free: u64,
    },
    /// A summary or anchor disagrees, or a home fails its checks.
    Inexact(Error),
}

/// A finished checkpoint. With nothing to install, the traffic is zero and
/// the tail did not move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkpoint {
    /// The newest installed sequence.
    pub sequence: u64,
    pub transactions: u64,
    pub traffic: Traffic,
    pub summaries_rebuilt: u64,
    pub proof: Proof,
}

/// The single writer of one group.
#[derive(Debug)]
pub struct GroupWriter<'a, 's, P: Pages + ?Sized> {
    context: Context,
    storage: Storage<'s, P>,
    held: &'a mut [Held],
    /// The newest published tail.
    tail: Tail,
    /// The newest acknowledged sequence, its checksum and what follows it.
    newest: u64,
    chain: u32,
    position: u64,
    /// Ring blocks after the tail's next position.
    used: u64,
    data_count: u64,
    transactions: usize,
    images: usize,
    /// The first `kept_count` of them stay until a checkpoint. The others were
    /// freed by the newest transaction and stay until the next one is durable.
    /// Until then the loss of one ring block can bring the state before the
    /// newest transaction back, and that state still uses them.
    held_count: usize,
    kept_count: usize,
    usage: Usage,
    stopped: bool,
    /// A reader found damaged metadata. Set through shared references.
    faulted: AtomicBool,
    /// An allocator already keeps this group's ledger.
    has_allocator: bool,
    /// For [`Committed::instance`](crate::format2::view::Committed).
    instance: u64,
}

impl<'a, 's, P: Pages + ?Sized> GroupWriter<'a, 's, P> {
    /// Admit the writer. Recovery's retained images are no longer needed, so
    /// the same storage serves both.
    pub fn new(admission: Admission, storage: Storage<'s, P>, held: &'a mut [Held]) -> Self {
        let Admission { context, tail } = admission;
        Self {
            context,
            storage,
            held,
            tail,
            newest: tail.c,
            chain: tail.chain,
            position: tail.next,
            used: 0,
            data_count: 0,
            transactions: 0,
            images: 0,
            held_count: 0,
            kept_count: 0,
            usage: Usage::default(),
            stopped: false,
            faulted: AtomicBool::new(false),
            has_allocator: false,
            instance: unique(),
        }
    }

    /// The sequence that the next transaction's images must carry. `None`
    /// when no sequence is left.
    pub const fn next_sequence(&self) -> Option<u64> {
        self.newest.checked_add(1)
    }

    /// The newest acknowledged sequence.
    pub const fn newest(&self) -> u64 {
        self.newest
    }

    /// The newest published tail.
    pub const fn tail(&self) -> &Tail {
        &self.tail
    }

    /// Ring blocks in use after the tail.
    pub const fn ring_used(&self) -> u64 {
        self.used
    }

    /// Peak pinned images and records since admission.
    pub const fn usage(&self) -> &Usage {
        &self.usage
    }

    /// Whether the group takes no more writes.
    pub fn is_stopped(&self) -> bool {
        self.stopped || self.faulted.load(Ordering::Relaxed)
    }

    /// See [`Committed::instance`](crate::format2::view::Committed).
    pub(crate) const fn instance(&self) -> u64 {
        self.instance
    }

    /// Whether a device failure stopped the writer. What it acknowledged
    /// cannot be read through it any more. After a metadata error alone, the
    /// other blocks stay readable.
    pub(crate) const fn device_stopped(&self) -> bool {
        self.stopped
    }

    /// A metadata error in the group: refuse every later commit and
    /// checkpoint. Acknowledged transactions stay in the ring.
    pub(crate) fn fault(&self) {
        self.faulted.store(true, Ordering::Relaxed);
    }

    /// One ledger per writer. Returns whether this call took it.
    pub(crate) fn claim_allocator(&mut self) -> bool {
        !core::mem::replace(&mut self.has_allocator, true)
    }

    pub(crate) const fn context(&self) -> &Context {
        &self.context
    }

    /// Visit the extents that must keep their content for now. For every use:
    /// what live data-check transactions hold. For direct file data also what
    /// the newest transaction freed and each home with an image in the live
    /// ring. A checkpoint ends all of it. An image for a freed block is
    /// harmless: only a checkpoint writes it home, behind a floor record that
    /// covers the newest transaction.
    pub(crate) fn each_restricted(&self, data: bool, visit: &mut dyn FnMut(u64, u32)) {
        let count = if data {
            self.held_count
        } else {
            self.kept_count
        };
        for held in &self.held[..count] {
            visit(held.start, held.blocks);
        }
        if data {
            let live = &self.storage.records[..self.images];
            for image in live.iter().filter_map(Record::image) {
                visit(image.home, 1);
            }
        }
    }

    /// Why a transaction of `images` images cannot be committed before a
    /// checkpoint. [`Self::commit`] decides again with the real one.
    pub(crate) fn room(&self, images: usize) -> Option<Trigger> {
        if self.transactions == 0 {
            return None;
        }
        if self.used + 1 + images as u64 > self.context.group.ring_len() {
            return Some(Trigger::RingSpace);
        }
        let pins = (self.images + images) as u64;
        (pins > self.storage.limits.images).then_some(Trigger::Pins(Resource::Images))
    }

    /// The newest pinned image of `home`. The home itself is stale while
    /// this is `Some`.
    pub fn pinned(&self, home: u64) -> Option<&Block> {
        let live = &self.storage.records[..self.images];
        let i = live
            .iter()
            .position(|r| r.image().is_some_and(|r| r.home == home && !r.superseded))?;
        self.storage.pages.page(i)
    }

    /// The checkpoint that the ring's fill level or the pin limit asks for.
    pub fn checkpoint_due(&self) -> Option<Trigger> {
        if self.used > self.context.group.ring_len() / 2 {
            return Some(Trigger::RingHalf);
        }
        let full = self.images != 0 && self.images as u64 >= self.storage.limits.images;
        full.then_some(Trigger::Pins(Resource::Images))
    }

    /// Refuse work after a failure. A failed device ends the writer's view as
    /// well. A metadata error only ends its writes.
    fn admit<D: BlockDevice>(&mut self, device: &D) -> Result<(), WriteError<D::Error>> {
        self.stopped |= device.requires_reopen();
        if self.is_stopped() {
            return Err(WriteError::Stopped);
        }
        Ok(())
    }

    /// Commit one transaction, or refuse it before any device write. Success
    /// is the acknowledgement: the commit flush has returned.
    pub fn commit<D: BlockDevice>(
        &mut self,
        device: &mut D,
        transaction: &Transaction<'_>,
    ) -> Result<Commit, WriteError<D::Error>> {
        let Transaction {
            images,
            data,
            freed,
            order,
        } = *transaction;
        let batch = Batch {
            images,
            data,
            freed,
            order,
        };
        self.commit_batch(device, &batch)
    }

    /// [`Self::commit`] for images that need not be in one list.
    #[inline]
    pub(crate) fn commit_batch<D: BlockDevice, I: Images>(
        &mut self,
        device: &mut D,
        transaction: &Batch<'_, I>,
    ) -> Result<Commit, WriteError<D::Error>> {
        self.admit(device)?;
        // Each step is a call of its own, so that the stack holds one of them at a time. The
        // check of the images is the deepest, and so this function keeps little.
        let (sequence, data_check) = self.check(transaction)?;
        self.check_items(transaction, sequence)?;
        self.write_batch(device, transaction, sequence, data_check)
    }

    /// The transaction is valid. Refuse it if the ring or the memory has no room, else
    /// write it. Nothing before `issue` writes.
    #[inline(never)]
    fn write_batch<D: BlockDevice, I: Images>(
        &mut self,
        device: &mut D,
        transaction: &Batch<'_, I>,
        sequence: u64,
        data_check: bool,
    ) -> Result<Commit, WriteError<D::Error>> {
        let next = self.stage(transaction, sequence, data_check)?;

        let mut io = Io {
            device,
            traffic: Traffic::default(),
        };
        if let Err(halt) = self.issue(&mut io, transaction, data_check) {
            self.stopped = true;
            return Err(halt.into());
        }
        self.publish(transaction, sequence, data_check, &next);
        Ok(Commit {
            sequence,
            traffic: io.traffic,
        })
    }

    /// The sequence of the next transaction, if the counters allow a commit.
    fn sequence_of_commit<E>(&self) -> Result<u64, WriteError<E>> {
        let sequence = self
            .next_sequence()
            .ok_or(WriteError::Exhausted(Error::new(
                Structure::Descriptor,
                Field::Generation,
                Problem::Overflow,
            )))?;
        // Every commit must leave room for the checkpoint that installs it.
        self.tail
            .require_publications(2, false)
            .map_err(WriteError::Exhausted)?;
        Ok(sequence)
    }

    /// The commit flush has returned: the pins and the ring count now.
    #[inline(never)]
    fn publish<I: Images>(
        &mut self,
        transaction: &Batch<'_, I>,
        sequence: u64,
        data_check: bool,
        next: &TransactionRecord,
    ) {
        let count = transaction.images.len();
        for record in &mut self.storage.records[..self.images] {
            let home = record.image().map(|r| r.home);
            if home.is_some_and(|home| transaction.images.contains(home)) {
                record.supersede();
            }
        }
        self.transactions += 1;
        self.images += count;
        self.used += 1 + count as u64;
        self.data_count += next.data_count as u64;
        // This one is durable, so the one before it cannot be lost any more.
        self.held_count = self.kept_count;
        if data_check {
            for &(block, _) in transaction.data {
                self.hold(block, 1);
            }
        }
        for &(start, blocks) in transaction.freed {
            self.hold(start, blocks);
        }
        if data_check {
            self.kept_count = self.held_count;
        }
        self.newest = sequence;
        self.chain = next.checksum;
        self.position = self
            .context
            .group
            .next_descriptor(next.position, count as u64)
            .unwrap_or(self.position);
    }

    /// Extend the newest extent that this commit holds, or add one.
    /// [`Self::fits`] made room.
    fn hold(&mut self, start: u64, blocks: u32) {
        if let Some(last) = self.held[self.kept_count..self.held_count].last_mut()
            && last.start + u64::from(last.blocks) == start
            && let Some(sum) = last.blocks.checked_add(blocks)
        {
            last.blocks = sum;
        } else {
            self.held[self.held_count] = Held { start, blocks };
            self.held_count += 1;
        }
    }

    /// Every rule that depends on the transaction alone, before the images. Returns
    /// its sequence, and whether it is a data-check transaction: that order, with new data.
    #[inline(never)]
    fn check<E, I: Images>(&self, t: &Batch<'_, I>) -> Result<(u64, bool), WriteError<E>> {
        let sequence = self.sequence_of_commit()?;
        let group = &self.context.group;
        let data_check = t.order == CommitOrder::DataCheck && !t.data.is_empty();
        if data_check && !self.context.features.data_check() {
            return Err(Invalid::NoDataCheck.into());
        }
        let range = |field, max: usize, actual: usize| {
            let problem = Problem::Range {
                min: 1,
                max: max as u64,
                actual: actual as u64,
            };
            Invalid::Codec(Error::new(Structure::Descriptor, field, problem))
        };
        if !(1..=MAX_IMAGES).contains(&t.images.len()) {
            return Err(range(Field::Count, MAX_IMAGES, t.images.len()).into());
        }
        if data_check && t.data.len() > MAX_DATA_CHECK.into() {
            return Err(range(Field::DataCount, MAX_DATA_CHECK.into(), t.data.len()).into());
        }
        if t.data.len() > MAX_DATA || !t.data.is_sorted_by(|a, b| a.0 < b.0) {
            return Err(Invalid::DataOrder.into());
        }
        for &(start, blocks) in t.freed {
            let inside = start
                .checked_add(blocks.into())
                .is_some_and(|end| end <= group.end());
            if blocks == 0 || !group.is_dynamic(start) || !inside {
                return Err(Invalid::Extent { block: start }.into());
            }
        }
        let freed = |block| {
            t.freed
                .iter()
                .any(|&(start, blocks)| Held { start, blocks }.contains(block))
        };
        for &(block, _) in t.data {
            if !group.is_dynamic(block) {
                return Err(Invalid::Extent { block }.into());
            }
            if freed(block) || t.images.contains(block) {
                return Err(Invalid::Conflict { block }.into());
            }
        }
        if let Some(block) = t.images.homes().find(|home| freed(*home)) {
            return Err(Invalid::Conflict { block }.into());
        }
        Ok((sequence, data_check))
    }

    /// Check every image, and match the new items with the data: each block
    /// that an item names as new must be supplied once, and with digests its
    /// bytes must verify.
    #[inline(never)]
    fn check_items<E, I: Images>(
        &mut self,
        t: &Batch<'_, I>,
        sequence: u64,
    ) -> Result<(), WriteError<E>> {
        let context = &self.context;
        let seen = &mut self.storage.buffers.data;
        seen.fill(0);
        let mut items = NewItems {
            context,
            data: t.data,
            seen,
            matched: 0,
            bad: None,
        };
        for (i, home) in t.images.homes().enumerate() {
            let Some(block) = t.images.page(i) else {
                return Err(WriteError::Resource(missing_page(i)));
            };
            if let Err(error) = items.check(home, block, sequence) {
                return Err(WriteError::Invalid(Invalid::Codec(error)));
            }
        }
        let block = items.unmatched();
        block.map_or(Ok(()), |block| Err(Invalid::DataSet { block }.into()))
    }

    /// Every rule that depends on the live ring. A checkpoint empties the
    /// ring, so what still fails then is a resource error.
    #[inline(never)]
    fn fits<E, I: Images>(
        &mut self,
        t: &Batch<'_, I>,
        data_check: bool,
    ) -> Result<(), WriteError<E>> {
        use WriteError::CheckpointRequired as Required;
        let ring = self.context.group.ring_len();
        if self.used + 1 + t.images.len() as u64 > ring {
            return Err(Required(Trigger::RingSpace));
        }
        if data_check && self.data_count + t.data.len() as u64 > self.context.group.data_cap() {
            return Err(Required(Trigger::DataCount));
        }
        let held = &self.held[..self.held_count];
        let live = &self.storage.records[..self.images];
        let within = |held: &[Held], block| held.iter().any(|h| h.contains(block));
        for block in t.images.homes() {
            if within(&held[..self.kept_count], block) {
                return Err(Required(Trigger::Reuse { block }));
            }
        }
        for &(block, _) in t.data {
            if within(held, block)
                || live
                    .iter()
                    .any(|r| r.image().is_some_and(|r| r.home == block))
            {
                return Err(Required(Trigger::Reuse { block }));
            }
        }
        // What this transaction adds takes the place of what the one before it
        // freed. A checkpoint gives all other entries back.
        let runs = t.data.iter().enumerate();
        let runs = runs.filter(|&(i, d)| i == 0 || t.data[i - 1].0 + 1 != d.0);
        let runs = if data_check { runs.count() } else { 0 };
        let needed = self.kept_count + runs + t.freed.len();
        if needed > self.held.len() {
            if self.kept_count != 0 {
                return Err(Required(Trigger::Held));
            }
            return Err(WriteError::Resource(ResourceError {
                resource: Resource::HeldExtents,
                limit: self.held.len() as u64,
                needed: needed as u64,
            }));
        }
        let images = (self.images + t.images.len()) as u64;
        let charged = self.storage.charge(
            &mut self.usage,
            images,
            self.transactions as u64 + 1,
            0,
            images,
        );
        match charged {
            Ok(()) => Ok(()),
            Err(e) if self.transactions != 0 => Err(Required(Trigger::Pins(e.resource))),
            Err(e) => Err(WriteError::Resource(e)),
        }
    }

    /// Hold it against the live ring, then pin the images and encode the descriptor. No device access yet, and
    /// nothing counts as live until the commit flush returns.
    #[inline(never)]
    fn stage<E, I: Images>(
        &mut self,
        t: &Batch<'_, I>,
        sequence: u64,
        data_check: bool,
    ) -> Result<TransactionRecord, WriteError<E>> {
        self.fits(t, data_check)?;
        let (first, count) = (self.images, t.images.len());
        for (i, home) in t.images.homes().enumerate() {
            let slot = first + i;
            let block = t.images.page(i);
            let block = block.ok_or(WriteError::Resource(missing_page(i)))?;
            let page = self
                .storage
                .pages
                .page_mut(slot)
                .ok_or(WriteError::Resource(missing_page(slot)))?;
            page.copy_from_slice(block);
            let entry = Entry {
                home,
                checksum: envelope::stored(page),
                kind: Kind::Metadata,
            };
            self.storage.records[slot] = Record::from_image(&ImageRecord::new(&entry));
        }
        let data_count = if data_check { t.data.len() as u16 } else { 0 };
        let header = Header {
            position: self.position,
            sequence,
            chain: self.chain,
            data_check,
            data_count,
            epoch: self.tail.epoch,
        };
        let page = &mut self.storage.buffers.descriptors[0];
        // The entries are those of the records just made.
        let staged = &self.storage.records[first..first + count];
        let entry = |i| staged.get(i).and_then(Record::entry);
        Descriptor::encode_with(&header, count, entry, &self.context, page)?;
        let record = TransactionRecord {
            sequence,
            position: self.position,
            checksum: envelope::stored(page),
            first_image: first,
            images: count,
            data_count: data_count.into(),
            first_damage: 0,
            damage: 0,
        };
        put_transaction(self.storage.records, self.transactions, &record)
            .map_err(WriteError::Resource)?;
        Ok(record)
    }

    #[inline(never)]
    fn issue<D: BlockDevice, I: Images>(
        &self,
        io: &mut Io<'_, D>,
        t: &Batch<'_, I>,
        data_check: bool,
    ) -> Done<(), D> {
        let step = if data_check { Step::Commit } else { Step::Data };
        for &(block, data) in t.data {
            io.write(step, block, data)?;
        }
        if !data_check && !t.data.is_empty() {
            io.flush(Step::DataFlush)?;
        }
        io.write(
            Step::Commit,
            self.position,
            &self.storage.buffers.descriptors[0],
        )?;
        let group = &self.context.group;
        for (i, home) in t.images.homes().enumerate() {
            // The page was there twice since the store was borrowed. If it is gone after
            // all, a part of the transaction may be out, so this stops the writer.
            let block = t.images.page(i).ok_or(lost(Step::Commit, home))?;
            let address = group.image_address(self.position, i as u64);
            io.write(Step::Commit, address.unwrap_or(home), block)?;
        }
        io.flush(Step::CommitFlush)
    }

    /// [`GroupWriter::commit`] under the checkpoint policy: first run a
    /// checkpoint that is due or that the transaction requires. The two costs
    /// stay separate.
    pub fn submit<D: BlockDevice>(
        &mut self,
        device: &mut D,
        transaction: &Transaction<'_>,
        clean: Clean,
    ) -> Result<(Option<Checkpoint>, Commit), WriteError<D::Error>> {
        if self.checkpoint_due().is_none() {
            match self.commit(device, transaction) {
                Err(WriteError::CheckpointRequired(_)) => {}
                other => return Ok((None, other?)),
            }
        }
        let checkpoint = self.checkpoint(device, clean)?;
        Ok((Some(checkpoint), self.commit(device, transaction)?))
    }

    /// Install every acknowledged transaction and move the tail past them:
    /// floor record, homes and summaries, checkpoint tail, each flushed.
    /// Ring space and held blocks become free only after the last flush.
    /// `syncfs` and unmount each run one checkpoint.
    pub fn checkpoint<D: BlockDevice>(
        &mut self,
        device: &mut D,
        clean: Clean,
    ) -> Result<Checkpoint, WriteError<D::Error>> {
        self.admit(device)?;
        let mut done = Checkpoint {
            sequence: self.newest,
            transactions: self.transactions as u64,
            traffic: Traffic::default(),
            summaries_rebuilt: 0,
            proof: Proof::NotAsked,
        };
        if self.transactions == 0 {
            return Ok(done);
        }
        self.tail
            .require_publications(2, false)
            .map_err(WriteError::Exhausted)?;
        let mut io = Io {
            device,
            traffic: Traffic::default(),
        };
        let result = self.advance(&mut io, clean, &mut done);
        done.traffic = io.traffic;
        match result {
            Ok(tail) => {
                self.tail = tail;
                self.used = 0;
                self.data_count = 0;
                self.transactions = 0;
                self.images = 0;
                self.held_count = 0;
                self.kept_count = 0;
                Ok(done)
            }
            Err(halt) => {
                self.stopped = true;
                Err(halt.into())
            }
        }
    }

    fn advance<D: BlockDevice>(
        &mut self,
        io: &mut Io<'_, D>,
        clean: Clean,
        done: &mut Checkpoint,
    ) -> Done<Tail, D> {
        let floor = Tail {
            k: self.tail.k + 1,
            flags: 0,
            floor: self.newest,
            ..self.tail
        };
        let context = &self.context;
        let buffers = &mut *self.storage.buffers;
        io.publish(
            [Step::FloorRecord, Step::FloorFlush],
            &floor,
            context,
            &mut buffers.shared[1],
        )?;
        done.summaries_rebuilt = io.install(
            context,
            &self.storage.records[..self.images],
            self.storage.pages,
            buffers,
            self.newest,
        )?;
        if clean == Clean::Prove {
            done.proof = prove(io, context, buffers, self.newest)?;
        }
        let exact = matches!(done.proof, Proof::Exact { .. });
        let tail = Tail {
            k: floor.k + 1,
            c: self.newest,
            next: self.position,
            chain: self.chain,
            flags: if exact { CLEAN } else { 0 },
            epoch: floor.epoch,
            floor: 0,
        };
        io.publish(
            [Step::Tail, Step::TailFlush],
            &tail,
            context,
            &mut buffers.shared[1],
        )?;
        Ok(tail)
    }

    /// Checkpoint and end the writer. The next open still runs recovery.
    pub fn unmount<D: BlockDevice>(
        mut self,
        device: &mut D,
        clean: Clean,
    ) -> Result<Checkpoint, WriteError<D::Error>> {
        self.checkpoint(device, clean)
    }
}

/// Compare the durable homes with each other: every summary entry with its
/// bitmap block, and the anchor's free count with their sum. `M + S + 1`
/// reads. Only an I/O error stops the checkpoint.
fn prove<D: BlockDevice>(
    io: &mut Io<'_, D>,
    context: &Context,
    buffers: &mut super::storage::Buffers,
    sequence: u64,
) -> Done<Proof, D> {
    let group = &context.group;
    let limit = Generation::AtMost(sequence);
    let step = Step::Proof;
    let mut free = 0;
    for j in 0..group.summary_blocks() {
        let address = group.summary_start() + j;
        let page = &mut buffers.shared[0];
        io.read(step, address, page)?;
        let summary = match Summary::decode(page, address, limit, context) {
            Ok(summary) => summary,
            Err(error) => return Ok(Proof::Inexact(error)),
        };
        let first = j * SUMMARY_ENTRIES_PER_BLOCK;
        let last = (first + SUMMARY_ENTRIES_PER_BLOCK).min(group.bitmap_blocks());
        for k in first..last {
            let home = group.bitmap_start() + k;
            io.read(step, home, &mut buffers.data)?;
            let compared = Bitmap::decode(&buffers.data, home, limit, context)
                .and_then(|bitmap| summary.compare(&bitmap));
            if let Err(error) = compared {
                return Ok(Proof::Inexact(error));
            }
            free += summary
                .entry((k - first) as usize)
                .map_or(0, |e| u64::from(e.free));
        }
    }
    io.read(step, group.start(), &mut buffers.data)?;
    Ok(match Anchor::decode(&buffers.data, limit, context) {
        Ok(anchor) if anchor.free_blocks == free => Proof::Exact { free },
        Ok(anchor) => Proof::Inexact(
            Error::new(
                Structure::Anchor,
                Field::FreeBlocks,
                Problem::Recomputed {
                    stored: anchor.free_blocks,
                    computed: free,
                },
            )
            .at(group.start()),
        ),
        Err(error) => Proof::Inexact(error),
    })
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Phase 1: the read-only classification of one group.
//!
//! Writable recovery and diagnostics run this same function. It selects the
//! tail, reads the ring forward and applies the decision table of
//! `doc/format1.md`. It never writes and never flushes. It reads each ring
//! position at most once, all `R = J - 4` of them unless it refuses first,
//! and at most `J - 2` data blocks, besides the four tail blocks.
//!
//! After the accepted prefix it looks at every other ring position for gap
//! evidence: a descriptor that an honest crash cannot leave there. Evidence
//! refuses and never replays. Without any, the newest acknowledged
//! transaction can still be missing after one fault: the bytes then equal
//! those of an interrupted commit (Q6).
//!
//! Hybrid data images stay disabled. A transaction that names one refuses
//! before any of its images is read.

use super::{
    descriptor::{
        self, DataBudget, Descriptor, Detached, End, Expected, Kind, Successor, gap_evidence,
    },
    image::{self, DataBlock},
    storage::{
        self, Damage, ImageRecord, Pages, Record, Resource, ResourceError, Storage,
        TransactionRecord, Usage, pending, put_pending, put_transaction,
    },
    tail::{PairError, SlotState, Tail, TailSelection, Tails, classify_slot},
};
use crate::{
    Block, ReadBlocks,
    format2::{
        envelope::Context,
        error::{Error, Field, Problem, Structure},
        layout::TailSlot,
    },
};

/// What happens to an image once its check passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retention {
    /// Keep every image in its own page. Writable recovery needs this.
    Retain,
    /// Reuse one page. For diagnostics.
    Release,
}

/// Device reads of one classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Reads {
    pub tails: u64,
    pub ring: u64,
    pub data: u64,
}

/// Why the scan stopped at `position`, where it expected `sequence`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The block there ends the ring.
    End(End),
    /// Every ring position belongs to the transactions read. No block was
    /// read again.
    RingFull,
    /// The newest accepted sequence is `2^64 - 1`, which has no successor.
    LastSequence,
    /// The newest transaction was discarded, so nothing after it counts.
    Discarded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stop {
    pub position: u64,
    pub sequence: u64,
    pub reason: StopReason,
}

/// Why the newest, unfollowed and uncovered transaction was discarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscardCause {
    /// The first image that failed. A torn commit looks the same as damage.
    Image { entry: u16, home: u64, error: Error },
    /// The first external data block that failed: the data-check window.
    Data(Damage),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Discard {
    pub sequence: u64,
    pub position: u64,
    pub cause: DiscardCause,
}

/// A group that may recover: an accepted prefix, at most one discarded
/// transaction and the damaged blocks. The records are in the storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Classification {
    /// The four tail blocks as found.
    pub tails: Tails,
    /// The selected tail.
    pub tail: Tail,
    pub transactions: usize,
    pub images: usize,
    pub damage: usize,
    /// The newest accepted sequence, or the tail's `c`.
    pub newest: u64,
    /// The position and chain that follow `newest`.
    pub next: u64,
    pub chain: u32,
    pub discarded: Option<Discard>,
    pub stop: Stop,
    pub reads: Reads,
    pub usage: Usage,
}

impl Classification {
    /// Whether recovery must publish a floor record before it installs.
    pub const fn needs_floor(&self) -> bool {
        self.transactions != 0 && self.tail.floor < self.newest
    }

    /// The tail publications that a writable recovery needs.
    pub const fn publications(&self) -> u64 {
        if self.needs_floor() { 2 } else { 1 }
    }

    /// Accepted transaction `ordinal`, counted from zero, in the record table
    /// that this classification filled.
    pub fn transaction(
        &self,
        records: &[Record],
        context: &Context,
        ordinal: usize,
    ) -> Option<TransactionRecord> {
        if ordinal >= self.transactions {
            return None;
        }
        storage::transaction(records, ordinal, &self.tail, &context.group)
    }

    /// Accepted image `index` in ring order, from the same table.
    pub fn image(&self, records: &[Record], index: usize) -> Option<ImageRecord> {
        if index >= self.images {
            return None;
        }
        records.get(index)?.image()
    }

    /// The counter check of the preflight. A diagnostic may report it.
    pub fn require_counters(&self) -> Result<(), Error> {
        self.tail.require_publications(self.publications(), true)
    }
}

/// A typed refusal. The group stays unchanged and no writer is admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// All tail blocks are blank.
    Unformatted,
    /// No tail block is valid and at least one is not blank. The first error found.
    NoValidTail(Error),
    /// A tail block's clean flag contradicts its own fields (T1).
    CleanContradiction(Error),
    /// The two newest publications are not adjacent.
    ContradictoryTails(PairError),
    /// Two valid copies of one publication differ.
    TailCopies { k: u64, error: Error },
    /// An invalid body, a future epoch, a chain conflict or a larger sequence
    /// at `position`.
    /// Never an end of the ring and never a gap.
    Descriptor {
        position: u64,
        sequence: u64,
        refusal: descriptor::Refusal,
    },
    /// A valid successor names more ring positions than remain up to the
    /// selected tail's next position, so its images would lie on blocks of
    /// transactions before it. `required` counts its descriptor and images.
    /// The descriptor was read. None of its images or data was read or
    /// charged. The rule is `doc/format1.md`, "Descriptor past the free
    /// ring".
    RingOverlap {
        position: u64,
        sequence: u64,
        required: u64,
        remaining: u64,
    },
    /// The transaction names a kind-2 image, and hybrid stays disabled.
    Hybrid {
        sequence: u64,
        entry: u16,
        home: u64,
    },
    /// The data counts after the tail exceed `J - 2`.
    DataBudget { sequence: u64, error: Error },
    /// The metadata is valid and disagrees with the data count.
    DataCount { sequence: u64, error: Error },
    /// An image of a covered transaction failed or is missing.
    CoveredImage {
        sequence: u64,
        floor: u64,
        entry: u16,
        home: u64,
        error: Error,
    },
    /// An image failed although a valid successor follows.
    FollowedImage {
        sequence: u64,
        entry: u16,
        home: u64,
        error: Error,
    },
    /// The scan ended before the floor: covered history is missing.
    CoveredGap { floor: u64, stop: Stop },
    /// A position that no accepted transaction owns holds a valid descriptor
    /// of a later epoch, or of this epoch and above `examined`, the newest
    /// sequence that the scan judged. A tail or a transaction is lost. The
    /// position is behind the end of the ring, or holds the failed image of a
    /// transaction that would be discarded.
    GapEvidence {
        position: u64,
        epoch: u64,
        sequence: u64,
        examined: u64,
        stop: Stop,
    },
}

/// Why phase 1 gives no classification. Nothing was written or flushed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanError<E> {
    Refused(Refusal),
    Resource(ResourceError),
    /// A read failed. It is neither an end of the ring nor a failed check,
    /// and the caller may retry.
    Read {
        block: u64,
        error: E,
    },
}

impl<E> From<ResourceError> for ScanError<E> {
    fn from(error: ResourceError) -> Self {
        Self::Resource(error)
    }
}

impl<E> From<Refusal> for ScanError<E> {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

type Outcome<T, D> = Result<T, ScanError<<D as ReadBlocks>::Error>>;

fn read<D: ReadBlocks>(
    device: &mut D,
    block: u64,
    out: &mut Block,
    count: &mut u64,
) -> Outcome<(), D> {
    *count += 1;
    device
        .read(block, out)
        .map_err(|error| ScanError::Read { block, error })
}

fn choose_tail(tails: &Tails) -> Result<Tail, Refusal> {
    let first = |field, contradiction: bool| {
        let found = tails.slots.iter().find_map(|slot| match slot {
            SlotState::Invalid(error) if !contradiction => Some(*error),
            SlotState::CleanContradiction { error, .. } if contradiction => Some(*error),
            _ => None,
        });
        found.unwrap_or(Error::new(Structure::Tail, field, Problem::Blank))
    };
    Err(match &tails.selection {
        TailSelection::Pair { selected: tail, .. } | TailSelection::Sole { tail } => {
            return Ok(**tail);
        }
        TailSelection::Unformatted => Refusal::Unformatted,
        TailSelection::NoValidSlot => Refusal::NoValidTail(first(Field::Checksum, false)),
        TailSelection::CleanContradiction => {
            Refusal::CleanContradiction(first(Field::TailFlags, true))
        }
        TailSelection::Contradictory { reason, .. } => Refusal::ContradictoryTails(*reason),
        TailSelection::CopiesDiffer { k, error } => Refusal::TailCopies {
            k: *k,
            error: *error,
        },
    })
}

/// The records of one data-check transaction, collected image by image.
struct Collector {
    want: usize,
    found: usize,
    /// Kept until every image passed, because an image failure outranks it.
    error: Option<Error>,
}

impl Collector {
    fn add(&mut self, pages: &mut [Block; 3], block: DataBlock) -> Result<(), Error> {
        let seen = (0..self.found)
            .map(|i| pending(pages, i))
            .find(|b| b.physical == block.physical);
        match seen {
            Some(seen) if seen == block => return Ok(()),
            Some(_) => {
                return Err(Error::new(
                    Structure::DataCheck,
                    Field::Physical,
                    Problem::Duplicate {
                        value: block.physical,
                    },
                ));
            }
            None if self.found == self.want => return Err(self.count_error(self.found + 1)),
            None => {}
        }
        put_pending(pages, self.found, &block);
        self.found += 1;
        Ok(())
    }

    fn count_error(&self, actual: usize) -> Error {
        Error::new(
            Structure::DataCheck,
            Field::DataCount,
            Problem::Expected {
                expected: self.want as u64,
                actual: actual as u64,
            },
        )
    }

    fn finish(&self, position: u64) -> Result<(), Error> {
        let error = match self.error {
            Some(error) => error,
            None if self.found == self.want => return Ok(()),
            None => self.count_error(self.found),
        };
        Err(error.at_opt(Some(position)))
    }
}

/// The block at the expected position.
enum Look {
    Valid(Detached),
    Stop(StopReason),
    Refused(descriptor::Refusal),
}

struct Scan<'s, 'a, D, P: Pages + ?Sized> {
    device: &'s mut D,
    context: &'s Context,
    storage: &'s mut Storage<'a, P>,
    retention: Retention,
    tail: Tail,
    budget: DataBudget,
    reads: Reads,
    usage: Usage,
    transactions: usize,
    images: usize,
    damage: usize,
    /// Ring blocks from the tail's next position to the expected one.
    used: u64,
    /// Offset of the first ring block after those read in order, and the
    /// offset of the last lookahead, which may lie behind it.
    unread: u64,
    looked: Option<u64>,
    /// Newest sequence with a valid descriptor, a discarded one included.
    examined: u64,
    /// Evidence in the failed image: position, epoch and sequence.
    evidence: Option<(u64, u64, u64)>,
    /// The descriptor page of the transaction under judgement.
    current: usize,
}

/// Classify one group. On success the storage holds the accepted
/// transactions, their image records and, with [`Retention::Retain`], the
/// exact validated images in pages `0..images`.
pub fn classify<D: ReadBlocks, P: Pages + ?Sized>(
    device: &mut D,
    context: &Context,
    storage: &mut Storage<'_, P>,
    retention: Retention,
) -> Outcome<Classification, D> {
    let mut reads = Reads::default();
    let mut usage = Usage::default();
    let pages = u64::from(retention == Retention::Release);
    storage.charge(&mut usage, 0, 0, 0, pages)?;
    let mut slots = [SlotState::Blank; TailSlot::ALL.len()];
    for (state, slot) in slots.iter_mut().zip(TailSlot::ALL) {
        let address = context.group.tail_address(slot);
        let page = &mut storage.buffers.shared[0];
        read(device, address, page, &mut reads.tails)?;
        *state = classify_slot(page, slot, context);
    }
    let tails = Tails::select(slots);
    let tail = choose_tail(&tails)?;
    Scan {
        device,
        context,
        storage,
        retention,
        tail,
        budget: DataBudget::new(context),
        reads,
        usage,
        transactions: 0,
        images: 0,
        damage: 0,
        used: 0,
        unread: 0,
        looked: None,
        examined: tail.c,
        evidence: None,
        current: 0,
    }
    .run(tails)
}

impl<D: ReadBlocks, P: Pages + ?Sized> Scan<'_, '_, D, P> {
    fn run(mut self, tails: Tails) -> Outcome<Classification, D> {
        let mut expected = Expected {
            position: self.tail.next,
            sequence: self.tail.c.saturating_add(1),
            chain: self.tail.chain,
            epoch: self.tail.epoch,
        };
        let mut newest = self.tail.c;
        let mut discarded = None;
        let mut found = self.look(&expected, newest, 0, self.current)?;
        let reason = loop {
            let checked = match found {
                Look::Valid(checked) => checked,
                Look::Stop(reason) => break reason,
                Look::Refused(refusal) => return Err(refused(&expected, refusal).into()),
            };
            let (cause, following, ahead) = self.judge(checked, &expected)?;
            if let Some(cause) = cause {
                discarded = Some(Discard {
                    sequence: expected.sequence,
                    position: expected.position,
                    cause,
                });
                break StopReason::Discarded;
            }
            newest = expected.sequence;
            expected = following;
            found = ahead;
            // The lookahead moves forward without another read.
            self.current ^= 1;
        };
        let stop = Stop {
            position: expected.position,
            sequence: expected.sequence,
            reason,
        };
        if self.tail.floor > newest {
            let floor = self.tail.floor;
            return Err(Refusal::CoveredGap { floor, stop }.into());
        }
        self.gap(stop)?;
        Ok(Classification {
            tails,
            tail: self.tail,
            transactions: self.transactions,
            images: self.images,
            damage: self.damage,
            newest,
            // After a discard these still name the discarded position and
            // the chain it carried: both follow the newest accepted one.
            next: expected.position,
            chain: expected.chain,
            discarded,
            stop,
            reads: self.reads,
            usage: self.usage,
        })
    }

    /// Read every ring position that the scan did not read, and refuse on gap
    /// evidence. Without any, the scan's result stands.
    fn gap(&mut self, stop: Stop) -> Outcome<(), D> {
        let group = &self.context.group;
        let refuse = |(position, epoch, sequence)| Refusal::GapEvidence {
            position,
            epoch,
            sequence,
            examined: self.examined,
            stop,
        };
        if let Some(found) = self.evidence {
            return Err(refuse(found).into());
        }
        let first = group.ring_index(self.tail.next).unwrap_or(0);
        for offset in self.unread..group.ring_len() {
            if self.looked == Some(offset) {
                continue;
            }
            let position = group.ring_address(first + offset);
            let page = &mut self.storage.buffers.data;
            read(self.device, position, page, &mut self.reads.ring)?;
            let found = gap_evidence(page, position, self.tail.epoch, self.examined, self.context);
            if let Some((epoch, sequence)) = found {
                return Err(refuse((position, epoch, sequence)).into());
            }
        }
        Ok(())
    }

    /// Read and classify the block at `expected`, `offset` ring blocks after
    /// the tail's next position, into descriptor page `page`. The offset is
    /// not reduced by the ring length and includes the whole declared span of
    /// a predecessor that is still under judgement.
    fn look(
        &mut self,
        expected: &Expected,
        previous: u64,
        offset: u64,
        page: usize,
    ) -> Outcome<Look, D> {
        let remaining = self.context.group.ring_len().saturating_sub(offset);
        if remaining == 0 {
            return Ok(Look::Stop(StopReason::RingFull));
        }
        if previous == u64::MAX {
            return Ok(Look::Stop(StopReason::LastSequence));
        }
        self.looked = Some(offset);
        let block = &mut self.storage.buffers.descriptors[page];
        read(self.device, expected.position, block, &mut self.reads.ring)?;
        Ok(match descriptor::classify(block, expected, self.context) {
            Ok(Successor::Valid(descriptor)) => {
                let required = 1 + descriptor.len() as u64;
                if required > remaining {
                    return Err(Refusal::RingOverlap {
                        position: expected.position,
                        sequence: expected.sequence,
                        required,
                        remaining,
                    }
                    .into());
                }
                Look::Valid(descriptor.detach())
            }
            Ok(Successor::End(end)) => Look::Stop(StopReason::End(end)),
            Err(refusal) => Look::Refused(refusal),
        })
    }

    /// Apply the decision table to one transaction with a valid descriptor.
    /// [`Self::look`] proved that all its images fit the free positions.
    /// Returns the discard cause, or none when it is accepted and recorded,
    /// then what follows it and the block found there.
    fn judge(
        &mut self,
        checked: Detached,
        expected: &Expected,
    ) -> Outcome<(Option<DiscardCause>, Expected, Look), D> {
        let sequence = expected.sequence;
        let covered = sequence <= self.tail.floor;
        let block = &self.storage.buffers.descriptors[self.current];
        let descriptor = Descriptor::attach(block, checked);
        let header = descriptor.header();
        let count = descriptor.len();
        self.examined = sequence;
        for i in 0..count {
            if let Some(e) = descriptor.entry(i).filter(|e| e.kind == Kind::Data) {
                return Err(Refusal::Hybrid {
                    sequence,
                    entry: i as u16,
                    home: e.home,
                }
                .into());
            }
        }
        self.budget
            .admit(&descriptor)
            .map_err(|error| Refusal::DataBudget { sequence, error })?;
        let following = Expected {
            position: descriptor
                .next_position(self.context)
                .unwrap_or(expected.position),
            sequence: sequence.saturating_add(1),
            chain: descriptor.checksum(),
            epoch: expected.epoch,
        };
        let record = TransactionRecord {
            sequence,
            position: header.position,
            checksum: following.chain,
            first_image: self.images,
            images: count,
            data_count: header.data_count.into(),
            first_damage: self.damage,
            damage: 0,
        };

        // Reserve for this transaction before its first image is read.
        let staged = (self.images + count) as u64;
        self.charge(staged, 0)?;
        let mut collector = Collector {
            want: header.data_count.into(),
            found: 0,
            error: None,
        };
        let mut failure = None;
        for i in 0..count {
            if let Err((home, error)) = self.image(checked, i, &mut collector)? {
                failure = Some((i, home, error));
                break;
            }
        }
        let failure = failure.map(|(i, home, error)| (i as u16, home, error));
        if let Some((entry, home, error)) = failure
            && covered
        {
            return Err(Refusal::CoveredImage {
                sequence,
                floor: self.tail.floor,
                entry,
                home,
                error,
            }
            .into());
        }

        let offset = self.used + 1 + count as u64;
        let ahead = self.look(&following, sequence, offset, self.current ^ 1)?;
        let followed = match ahead {
            Look::Valid(_) => true,
            Look::Stop(_) => false,
            Look::Refused(refusal) => return Err(refused(&following, refusal).into()),
        };
        if let Some((entry, home, error)) = failure {
            if followed {
                return Err(Refusal::FollowedImage {
                    sequence,
                    entry,
                    home,
                    error,
                }
                .into());
            }
            let cause = DiscardCause::Image { entry, home, error };
            return Ok((Some(cause), following, ahead));
        }
        // Every image passed. The count is checked before any data read.
        collector
            .finish(header.position)
            .map_err(|error| Refusal::DataCount { sequence, error })?;
        let damaged = match self.data(collector.found, covered || followed)? {
            Ok(damaged) => damaged,
            Err(damage) => return Ok((Some(DiscardCause::Data(damage)), following, ahead)),
        };
        let record = TransactionRecord {
            damage: damaged,
            ..record
        };
        put_transaction(self.storage.records, self.transactions, &record)?;
        self.transactions += 1;
        self.images += count;
        self.damage += damaged;
        self.used = offset;
        Ok((None, following, ahead))
    }

    /// Charge the staged images, the transaction under judgement and `extra`
    /// damage records beyond those already kept.
    fn charge(&mut self, images: u64, damage: u64) -> Result<(), ResourceError> {
        let pages = match self.retention {
            Retention::Retain => images,
            Retention::Release => 1,
        };
        self.storage.charge(
            &mut self.usage,
            images,
            self.transactions as u64 + 1,
            self.damage as u64 + damage,
            pages,
        )
    }

    /// Read image `i` into its page and check it there. The inner error is
    /// the failed check with the image's home.
    fn image(
        &mut self,
        checked: Detached,
        i: usize,
        collector: &mut Collector,
    ) -> Outcome<Result<(), (u64, Error)>, D> {
        let slot = self.images + i;
        let index = match self.retention {
            Retention::Retain => slot,
            Retention::Release => 0,
        };
        let Storage {
            pages,
            records,
            buffers,
            ..
        } = &mut *self.storage;
        let descriptor = Descriptor::attach(&buffers.descriptors[self.current], checked);
        let (Some(entry), Some(address), Some(page)) = (
            descriptor.entry(i),
            descriptor.image_address(i, self.context),
            pages.page_mut(index),
        ) else {
            return Err(missing_page(index).into());
        };
        read(self.device, address, page, &mut self.reads.ring)?;
        let header = descriptor.header();
        self.unread = self.used + 2 + i as u64;
        if let Err(error) = image::check_metadata_image(&entry, page, header.sequence, self.context)
        {
            // Nothing else reads this block again.
            let found = gap_evidence(page, address, header.epoch, header.sequence, self.context);
            self.evidence = found.map(|(epoch, sequence)| (address, epoch, sequence));
            return Ok(Err((entry.home, error)));
        }
        records[slot] = Record::from_image(&ImageRecord::new(&entry));
        if header.data_check && collector.error.is_none() {
            let shared = &mut buffers.shared;
            let result = image::for_each_item_in(
                &entry,
                page,
                header.sequence,
                self.context,
                &mut |found| {
                    for j in 0..found.item.item().blocks {
                        collector.add(shared, found.block(j))?;
                    }
                    Ok(())
                },
            );
            collector.error = result.err();
        }
        Ok(Ok(()))
    }

    /// Verify the pending data blocks. When the transaction must be
    /// installed, every failure is recorded and their number returned.
    /// Otherwise the first failure ends the check and is the inner error.
    fn data(&mut self, count: usize, install: bool) -> Outcome<Result<usize, Damage>, D> {
        let mut damaged = 0;
        for i in 0..count {
            let block = pending(&self.storage.buffers.shared, i);
            let page = &mut self.storage.buffers.data;
            read(self.device, block.physical, page, &mut self.reads.data)?;
            if block.verify(self.context, page).is_ok() {
                continue;
            }
            let damage = Damage {
                inode: block.inode,
                logical: block.logical,
                physical: block.physical,
            };
            if !install {
                return Ok(Err(damage));
            }
            damaged += 1;
            self.charge(self.usage.images, damaged as u64)?;
            self.storage.damage[self.damage + damaged - 1] = damage;
        }
        Ok(Ok(damaged))
    }
}

const fn refused(expected: &Expected, refusal: descriptor::Refusal) -> Refusal {
    Refusal::Descriptor {
        position: expected.position,
        sequence: expected.sequence,
        refusal,
    }
}

/// A store that granted a reservation must supply the page.
pub(crate) const fn missing_page(index: usize) -> ResourceError {
    ResourceError {
        resource: Resource::Pages,
        limit: index as u64,
        needed: index as u64 + 1,
    }
}

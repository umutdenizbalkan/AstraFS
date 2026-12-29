// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The check of one group: the journal, the anchor, the trees and each inode.

use super::{
    Buffers, Code, Detail, GroupReport, InodeSlot, Memory, Part, Shortage, Table, Tally,
    names::Bucket,
    owned_words, refused,
    walk::{Pass, Walk},
};
use crate::{
    Block, ReadBlocks,
    format2::{
        anchor::Anchor,
        bytes::u64_at,
        dir::DirLeaf,
        envelope::{Context, Generation, Magic},
        error::{Error, Field, Problem, Structure},
        inode::{FileType, InodeLeaf, InodeRecord, fork},
        journal::{
            scan::{Retention, classify},
            storage::{Pages, Record},
            tail::{SlotState, TailSelection},
        },
        layout::TailSlot,
        mapping::{ExtentLeaf, ItemRef, MAX_LOGICAL, State, verify_digest},
        orphan::OrphanLeaf,
    },
};

/// A device read that failed.
type Failed<E> = (u64, E);

/// The state of a group as recovery would leave it, and what the check found.
pub(super) struct Checker<'c, 's, D, P: ?Sized> {
    pub device: &'c mut D,
    pub context: Context,
    pub newest: u64,
    pub report: &'c mut GroupReport,
    pub owned: &'c mut dyn Table<u64>,
    /// Owners that may still be recorded.
    pub claims: u64,
    /// References that failed their check.
    pub bad: u64,
    pub exhausted: bool,
    /// Compare the digests of file data.
    data: bool,
    tally: &'c mut Tally<'s>,
    records: &'c [Record],
    pages: &'c P,
    /// One bit for each value of `home % 32768` among the pinned homes.
    filter: &'c Block,
}

/// The pages of the walks.
struct Rooms<'b> {
    outer: &'b mut [Block; 8],
    inner: &'b mut [Block; 8],
    names: &'b mut [Block; 8],
    work: &'b mut [Block; 2],
}

/// What the check could not see. A rule that needs it is not judged.
#[derive(Default)]
struct Hidden {
    inodes: bool,
    entries: bool,
    owners: bool,
}

fn filter_bit(home: u64) -> (usize, u8) {
    let bit = home % (8 * 4096);
    ((bit / 8) as usize, 1 << (bit % 8))
}

pub(super) fn check<D: ReadBlocks, P: Pages + ?Sized>(
    device: &mut D,
    context: &Context,
    memory: &mut Memory<'_, P>,
    data: bool,
    tally: &mut Tally<'_>,
    report: &mut GroupReport,
) -> Result<(), Failed<D::Error>> {
    // The scan repeats these four reads. A refusal gives no tails.
    for (state, slot) in report.tails.iter_mut().zip(TailSlot::ALL) {
        let address = context.group.tail_address(slot);
        let page = &mut memory.buffers.work[0];
        report.reads += 1;
        device.read(address, page).map_err(|e| (address, e))?;
        *state = crate::format2::journal::tail::classify_slot(page, slot, context);
    }
    let result = classify(device, context, &mut memory.journal, Retention::Retain);
    let found = match result {
        Ok(found) => found,
        Err(error) => return refused(error, tally),
    };
    report.tails = TailSlot::ALL.map(|slot| *found.tails.slot(slot));
    report.tail = Some(found.tail);
    report.newest = found.newest;
    report.transactions = found.transactions as u64;
    report.images = found.images as u64;
    report.discarded = found.discarded.map(|d| (d.sequence, d.cause));
    report.reads += found.reads.tails + found.reads.ring + found.reads.data;
    tails(&found.tails.selection, report, tally);
    for damage in &memory.journal.damage[..found.damage] {
        let (block, inode) = (Some(damage.physical), Some(damage.inode));
        tally.add(Code::JournalData, block, inode, Detail::Data(*damage));
    }
    if let Err(error) = found.require_counters() {
        tally.add(Code::Counters, None, None, Detail::Error(error));
    }

    let words = owned_words(&context.group);
    if memory.owned.reserve(words as usize).is_err() {
        let detail = Detail::Shortage(Shortage::Owned { needed: words });
        tally.add(Code::Resource, None, None, detail);
        tally.add(Code::Unchecked, None, None, Detail::Part(Part::Group));
        return Ok(());
    }
    memory.owned.slots().fill(0);
    let Buffers {
        outer,
        inner,
        names,
        filter,
        work,
    } = &mut *memory.buffers;
    filter.fill(0);
    let records = &memory.journal.records[..found.images];
    for home in records.iter().filter_map(|r| r.image()).map(|i| i.home) {
        let (byte, bit) = filter_bit(home);
        filter[byte] |= bit;
    }
    let checker = Checker {
        device,
        context: *context,
        newest: found.newest,
        report,
        owned: &mut *memory.owned,
        claims: 2 * (context.group.end() - context.group.data_start()),
        bad: 0,
        exhausted: false,
        data,
        tally,
        records,
        pages: &*memory.journal.pages,
        filter,
    };
    let rooms = Rooms {
        outer,
        inner,
        names,
        work,
    };
    checker.run(memory.inodes, rooms)
}

/// Report what is wrong with the tail blocks of a group with a tail.
fn tails(selection: &TailSelection, report: &GroupReport, tally: &mut Tally<'_>) {
    let (TailSelection::Pair { selected, .. } | TailSelection::Sole { tail: selected }) = selection
    else {
        return;
    };
    for (slot, state) in TailSlot::ALL.into_iter().zip(&report.tails) {
        let address = Some(report.group.tail_address(slot));
        let detail = match state {
            SlotState::Invalid(error) | SlotState::CleanContradiction { error, .. } => {
                Detail::Error(*error)
            }
            _ => Detail::None,
        };
        if selected.slot().copies().contains(&slot) {
            if *state != SlotState::Valid(*selected) {
                tally.add(Code::TailCopy, address, None, detail);
            }
        } else if matches!(state, SlotState::Invalid(_))
            // The first publication after the format fills both.
            || (*state == SlotState::Blank && selected.k > 1)
        {
            tally.add(Code::TailBlock, address, None, detail);
        }
    }
}

impl<D: ReadBlocks, P: Pages + ?Sized> Checker<'_, '_, D, P> {
    pub fn add(&mut self, code: Code, block: Option<u64>, inode: Option<u64>, detail: Detail) {
        self.tally.add(code, block, inode, detail);
    }

    pub fn unchecked(&mut self, part: Part) {
        self.add(Code::Unchecked, None, None, Detail::Part(part));
    }

    fn image(&self, home: u64) -> Option<&Block> {
        let (byte, bit) = filter_bit(home);
        if self.filter[byte] & bit == 0 {
            return None;
        }
        let newest = |r: &Record| r.image().is_some_and(|i| i.home == home);
        self.pages.page(self.records.iter().rposition(newest)?)
    }

    /// Whether recovery installs an image at `home`.
    pub fn pinned(&self, home: u64) -> bool {
        self.image(home).is_some()
    }

    /// The bytes that `home` has after recovery.
    pub fn fetch(&mut self, home: u64, page: &mut Block) -> Result<(), Failed<D::Error>> {
        if let Some(image) = self.image(home) {
            *page = *image;
            return Ok(());
        }
        self.report.reads += 1;
        self.device.read(home, page).map_err(|e| (home, e))
    }

    fn run(
        mut self,
        inodes: &mut dyn Table<InodeSlot>,
        mut rooms: Rooms<'_>,
    ) -> Result<(), Failed<D::Error>> {
        let start = self.context.group.start();
        self.fetch(start, &mut rooms.work[0])?;
        let anchor = Anchor::decode(
            &rooms.work[0],
            Generation::AtMost(self.newest),
            &self.context,
        );
        let anchor = match anchor {
            Ok(anchor) => anchor,
            Err(error) => {
                self.add(Code::Anchor, Some(start), None, Detail::Error(error));
                self.unchecked(Part::Group);
                return Ok(());
            }
        };
        let mut hidden = Hidden::default();
        let Some(count) = self.list(&anchor, inodes, rooms.outer, &mut hidden)? else {
            self.unchecked(Part::Group);
            return Ok(());
        };
        let slots = &mut inodes.slots()[..count];
        if hidden.inodes {
            self.unchecked(Part::Inodes);
        } else {
            self.totals(&anchor, slots);
        }
        let whole = self.orphans(&anchor, slots, rooms.outer, &mut hidden)?;
        self.contents(&anchor, slots, &mut rooms, &mut hidden)?;
        if hidden.entries && !hidden.inodes {
            self.unchecked(Part::Links);
        }
        self.links(slots, !hidden.entries && !hidden.inodes, whole);
        // A tree that this code does not know may own blocks.
        let foreign = self.tally.total.of(Code::Features) != 0;
        let owners = !hidden.owners && !hidden.inodes && !foreign && anchor.quota_root == 0;
        self.space(&anchor, owners, rooms.work)
    }

    fn inode_tree(anchor: &Anchor, pass: Pass) -> Walk {
        let root = (anchor.inode_root, anchor.inode_root_level);
        Walk::new(Magic::Inode, None, root, pass)
    }

    /// Step 2. Fill the table from the inode tree. The keys of a checked walk
    /// rise, so it is sorted. `None` if the memory does not suffice.
    fn list(
        &mut self,
        anchor: &Anchor,
        inodes: &mut dyn Table<InodeSlot>,
        pages: &mut [Block; 8],
        hidden: &mut Hidden,
    ) -> Result<Option<usize>, Failed<D::Error>> {
        let mut walk = Self::inode_tree(anchor, Pass::First);
        let mut count = 0;
        while let Some(envelope) = walk.next(self, pages)? {
            let leaf = InodeLeaf::checked(&pages[0], &envelope);
            let needed = count + leaf.len();
            // The index of a slot has 32 bits.
            if u32::try_from(needed).is_err() || inodes.reserve(needed).is_err() {
                let detail = Detail::Shortage(Shortage::Inodes {
                    needed: (needed as u64).max(anchor.inodes),
                });
                self.add(Code::Resource, None, None, detail);
                return Ok(None);
            }
            for record in (0..leaf.len()).filter_map(|i| leaf.record(i)) {
                inodes.slots()[count] = InodeSlot::of(&record);
                count += 1;
                self.record(&record, anchor, envelope.address);
            }
        }
        hidden.inodes = walk.hidden;
        Ok(Some(count))
    }

    /// The rules of a record that its codec leaves open.
    fn record(&mut self, r: &InodeRecord, anchor: &Anchor, block: u64) {
        let at = (Some(block), Some(r.number));
        match r.file_type() {
            Some(FileType::Directory) => self.report.directories += 1,
            Some(FileType::Regular) => self.report.files += 1,
            Some(FileType::CharDevice | FileType::BlockDevice) => {
                if let Err(error) = r.device() {
                    self.add(Code::DeviceNumber, at.0, at.1, Detail::Error(error));
                }
            }
            _ => {}
        }
        self.report.inodes += 1;
        if r.number >= anchor.next_inode {
            let detail = Detail::Count {
                stored: anchor.next_inode,
                found: r.number,
            };
            self.add(Code::NextInode, at.0, at.1, detail);
        }
    }

    fn totals(&mut self, anchor: &Anchor, slots: &[InodeSlot]) {
        let start = Some(self.context.group.start());
        // The codec makes inode 1 a directory.
        if slots.first().is_none_or(|s| s.number() != 1) {
            self.add(Code::Root, None, Some(1), Detail::None);
        }
        for (code, stored, found) in [
            (Code::InodeCount, anchor.inodes, self.report.inodes),
            (
                Code::DirectoryCount,
                anchor.directories,
                self.report.directories,
            ),
        ] {
            if stored != found {
                self.add(code, start, None, Detail::Count { stored, found });
            }
        }
    }

    /// Step 3. Mark each orphan. Returns whether every record was seen.
    fn orphans(
        &mut self,
        anchor: &Anchor,
        slots: &mut [InodeSlot],
        pages: &mut [Block; 8],
        hidden: &mut Hidden,
    ) -> Result<bool, Failed<D::Error>> {
        if anchor.orphan_root == 0 {
            return Ok(true);
        }
        let root = (anchor.orphan_root, anchor.orphan_root_level);
        let mut walk = Walk::new(Magic::Orphan, None, root, Pass::First);
        while let Some(envelope) = walk.next(self, pages)? {
            let leaf = OrphanLeaf::checked(&pages[0], &envelope);
            for record in (0..leaf.len()).filter_map(|i| leaf.record(i)) {
                self.report.orphans += 1;
                let (block, inode) = (Some(envelope.address), Some(record.inode));
                let Some(i) = InodeSlot::find(slots, record.inode) else {
                    if !hidden.inodes {
                        self.add(Code::OrphanInode, block, inode, Detail::None);
                    }
                    continue;
                };
                let kind = record.kind;
                let slot = &mut slots[i];
                let regular = slot.is(FileType::Regular);
                slot.set_orphan();
                if kind.is_unlinked() != (slot.links == 0) || (kind.truncates() && !regular) {
                    let error = Error::new(
                        Structure::OrphanLeaf,
                        Field::OrphanKind,
                        Problem::Unknown {
                            value: kind.byte().into(),
                        },
                    );
                    self.add(Code::OrphanKind, block, inode, Detail::Error(error));
                } else if kind.truncates() {
                    slot.set_cursor(record.cursor);
                }
            }
        }
        hidden.owners |= walk.hidden;
        Ok(!walk.hidden)
    }

    /// Step 4. The blocks and the contents of each inode.
    fn contents(
        &mut self,
        anchor: &Anchor,
        slots: &mut [InodeSlot],
        rooms: &mut Rooms<'_>,
        hidden: &mut Hidden,
    ) -> Result<(), Failed<D::Error>> {
        let Rooms {
            outer,
            inner,
            names,
            work,
        } = rooms;
        let context = self.context;
        let mut walk = Self::inode_tree(anchor, Pass::Again);
        while let Some(envelope) = walk.next(self, outer)? {
            let leaf = InodeLeaf::checked(&outer[0], &envelope);
            for i in 0..leaf.len() {
                let Some(record) = leaf.record(i) else {
                    continue;
                };
                let Some(own) = InodeSlot::find(slots, record.number) else {
                    continue;
                };
                let number = record.number;
                let mut file = File {
                    record: &record,
                    end: 0,
                    blocks: 0,
                    cursor: slots[own].cursor(),
                    bad: false,
                };
                let is_dir = record.file_type() == Some(FileType::Directory);
                let (mut blocks, mut missing) = (0, false);
                if record.data_format == fork::TREE {
                    let root = u64_at(&record.fork, 0).unwrap_or(0);
                    let owner = Some((number, record.generation));
                    let magic = if is_dir {
                        Magic::Directory
                    } else {
                        Magic::Extent
                    };
                    let mut tree = Walk::new(magic, owner, (root, record.fork[8]), Pass::First);
                    let mut bucket = Bucket::new(names);
                    while let Some(envelope) = tree.next(self, inner)? {
                        if is_dir {
                            let leaf = DirLeaf::checked(&inner[0], &envelope);
                            self.names(&leaf, slots, own, &mut bucket, hidden.inodes);
                        } else {
                            let leaf = ExtentLeaf::checked(&inner[0], &envelope);
                            for item in (0..leaf.len()).filter_map(|i| leaf.item(i, &context)) {
                                self.item(&mut file, &item, envelope.address, &mut work[0])?;
                            }
                        }
                    }
                    (blocks, missing) = (tree.blocks, tree.hidden);
                } else if let Some(items) = leaf.inline_items(i, &context) {
                    for item in (0..items.len()).filter_map(|i| items.item(i, &context)) {
                        self.item(&mut file, &item, envelope.address, &mut work[0])?;
                    }
                }
                let at = (Some(envelope.address), Some(number));
                if missing {
                    hidden.owners = true;
                    hidden.entries |= is_dir;
                } else {
                    let found = blocks + file.blocks;
                    if record.blocks != found {
                        let stored = record.blocks;
                        let detail = Detail::Count { stored, found };
                        self.add(Code::BlockCount, at.0, at.1, detail);
                    }
                    if is_dir && record.size != 4096 * blocks {
                        let detail = Detail::Count {
                            stored: record.size,
                            found: 4096 * blocks,
                        };
                        self.add(Code::DirectorySize, at.0, at.1, detail);
                    }
                }
                if is_dir && record.links == 0 && record.data_format != fork::EMPTY {
                    self.add(Code::RemovedDirectory, at.0, at.1, Detail::None);
                }
                self.cursor(&file);
            }
        }
        Ok(())
    }

    /// One mapping of a file.
    fn item(
        &mut self,
        file: &mut File<'_>,
        item: &ItemRef<'_>,
        block: u64,
        page: &mut Block,
    ) -> Result<(), Failed<D::Error>> {
        let i = *item.item();
        let number = file.record.number;
        let blocks = u64::from(i.blocks);
        self.report.items += 1;
        self.report.data_blocks += blocks;
        if i.state == State::Written {
            self.report.written += blocks;
        }
        file.blocks += blocks;
        // A leaf checks its own items. This is for two leaves.
        if i.logical < file.end {
            let problem = Problem::Overlap {
                previous_end: file.end,
                start: i.logical,
            };
            let error = Error::new(Structure::MappingItem, Field::Key, problem);
            self.add(
                Code::Overlap,
                Some(block),
                Some(number),
                Detail::Error(error),
            );
        }
        file.end = file.end.max(i.end());
        if let Some(cursor) = file.cursor {
            // What lies between them would never be freed.
            let cut = file.record.size.div_ceil(4096);
            file.bad |= i.logical < cursor && i.end() > cut && cut < cursor;
        }
        if !self.claim(i.physical, blocks, Some(number))
            || !self.data
            || !i.has_digests(self.context.features.integrity())
        {
            return Ok(());
        }
        for j in 0..i.blocks {
            // The codec bounds the sum.
            let physical = i.physical + u64::from(j);
            self.report.reads += 1;
            self.device
                .read(physical, page)
                .map_err(|e| (physical, e))?;
            self.report.digests += 1;
            let generation = file.record.generation;
            if let Err(e) = verify_digest(item, j, number, generation, &self.context, page) {
                let detail = Detail::Digest {
                    logical: i.logical + u64::from(j),
                    error: e.item(j as usize),
                };
                self.add(Code::Digest, Some(physical), Some(number), detail);
            }
        }
        Ok(())
    }

    /// The cursor of a truncate lies at or behind the first block after the
    /// size, and nothing is mapped between them.
    fn cursor(&mut self, file: &File<'_>) {
        let Some(cursor) = file.cursor else {
            return;
        };
        let cut = file.record.size.div_ceil(4096);
        let range = (cut..=MAX_LOGICAL).contains(&cursor);
        if range && !file.bad {
            return;
        }
        let problem = Problem::Range {
            min: cut,
            max: if range { cut } else { MAX_LOGICAL },
            actual: cursor,
        };
        let error = Error::new(Structure::OrphanLeaf, Field::Cursor, problem);
        let inode = Some(file.record.number);
        self.add(Code::OrphanCursor, None, inode, Detail::Error(error));
    }
}

/// A file while its mappings are read.
struct File<'r> {
    record: &'r InodeRecord,
    /// The end of the last item.
    end: u64,
    blocks: u64,
    /// The cursor of a pending truncate.
    cursor: Option<u64>,
    /// The cursor has passed a mapping.
    bad: bool,
}

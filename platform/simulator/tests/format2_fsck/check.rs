// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Runs the format 2 checker over an image with memory that grows on request, and
//! compares it with the raw-block reader of the tests.

use crate::rig::Heap;
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        Context,
        fsck::{
            self, Buffers, Code, Finding, GroupReport, InodeSlot, Memory, Options, ReadError,
            Repair, RepairError, Report, Sink, Status, Table,
        },
        header::HeaderChoice,
        journal::storage::{self, Damage, Exhausted, Limits, Record, Storage},
        mkfs,
    },
};
use astrafs_simulator::Image;

/// A table that grows up to a cap.
pub struct Growing<T> {
    pub slots: Vec<T>,
    pub cap: usize,
}

impl<T: Clone + Default> Table<T> for Growing<T> {
    fn reserve(&mut self, count: usize) -> Result<(), Exhausted> {
        if count > self.cap {
            return Err(Exhausted);
        }
        if count > self.slots.len() {
            self.slots.resize(count, T::default());
        }
        Ok(())
    }
    fn slots(&mut self) -> &mut [T] {
        &mut self.slots
    }
}

/// All memory of a check.
pub struct Desk {
    pub heap: Heap,
    pub records: Vec<Record>,
    pub damage: Vec<Damage>,
    pub journal: Box<storage::Buffers>,
    pub limits: Limits,
    pub owned: Growing<u64>,
    pub inodes: Growing<InodeSlot>,
    pub buffers: Box<Buffers>,
}

impl Desk {
    pub fn new(choice: &HeaderChoice) -> Self {
        let (journal, words) = fsck::needs(choice);
        let ctx = Context::new(choice.decoded(), 1).unwrap();
        Self {
            heap: Heap {
                pages: Vec::new(),
                cap: Some(journal.pages as usize),
            },
            records: vec![Record::default(); journal.records as usize],
            damage: vec![Damage::default(); journal.damage as usize],
            journal: Box::default(),
            limits: Limits::for_group(&ctx),
            owned: Growing {
                slots: Vec::new(),
                cap: words as usize,
            },
            inodes: Growing {
                slots: Vec::new(),
                cap: usize::MAX,
            },
            buffers: Box::default(),
        }
    }

    pub fn memory(&mut self) -> Memory<'_, Heap> {
        Memory {
            journal: Storage {
                pages: &mut self.heap,
                records: &mut self.records,
                damage: &mut self.damage,
                buffers: &mut self.journal,
                limits: self.limits,
            },
            owned: &mut self.owned,
            inodes: &mut self.inodes,
            buffers: &mut self.buffers,
        }
    }
}

#[derive(Default, Debug, Clone, PartialEq)]
pub struct Findings {
    pub all: Vec<Finding>,
    pub groups: Vec<GroupReport>,
}

impl Sink for Findings {
    fn finding(&mut self, finding: &Finding) {
        self.all.push(*finding);
    }
    fn group(&mut self, report: &GroupReport) {
        self.groups.push(*report);
    }
}

impl Findings {
    /// The codes in the order of their findings, without notes.
    pub fn codes(&self) -> Vec<Code> {
        let judged = |f: &&Finding| f.code.class() != fsck::Class::Note;
        self.all.iter().filter(judged).map(|f| f.code).collect()
    }
}

/// An image that nothing can write.
pub struct Still<'i> {
    pub image: &'i Image,
    pub blocks: u64,
    pub reads: u64,
}

impl ReadBlocks for Still<'_> {
    type Error = ();
    fn capacity(&mut self) -> Result<u64, ()> {
        Ok(self.blocks)
    }
    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), ()> {
        self.reads += 1;
        *out = self.image.block(block).map_err(|_| ())?;
        Ok(())
    }
}

pub fn still(image: &Image) -> Still<'_> {
    let mut sim = astrafs_simulator::Simulator::reopen(image.clone());
    Still {
        image,
        blocks: sim.capacity().unwrap(),
        reads: 0,
    }
}

pub fn check_on<D: ReadBlocks>(
    device: &mut D,
    options: Options,
) -> Result<(Report, Findings), ReadError<D::Error>>
where
    D::Error: core::fmt::Debug,
{
    let choice = mkfs::open(device).unwrap();
    let mut desk = Desk::new(&choice);
    let mut found = Findings::default();
    let report = fsck::check(device, &choice, &mut desk.memory(), options, &mut found)?;
    let shown: u64 = found.all.len() as u64;
    let counted: u64 = report.counts.iter().map(|(_, n)| n).sum();
    assert_eq!(shown + report.omitted, counted);
    Ok((report, found))
}

pub fn check(image: &Image) -> (Report, Findings) {
    check_on(&mut still(image), Options::default()).unwrap()
}

pub fn check_data(image: &Image) -> (Report, Findings) {
    let options = Options {
        data: true,
        ..Options::default()
    };
    check_on(&mut still(image), options).unwrap()
}

/// The status and the codes of an image.
pub fn verdict(image: &Image) -> (Status, Vec<Code>) {
    let (report, found) = check(image);
    (report.status(), found.codes())
}

/// Repair on a device. Returns the planned blocks too.
#[allow(clippy::type_complexity)]
pub fn repair_on<D: BlockDevice>(
    device: &mut D,
    apply: bool,
) -> (Result<Repair, RepairError<D::Error>>, Vec<u64>)
where
    D::Error: core::fmt::Debug,
{
    let choice = mkfs::open(device).unwrap();
    let mut desk = Desk::new(&choice);
    let mut planned = Vec::new();
    let result = fsck::repair_summaries(
        device,
        &choice,
        &mut desk.memory(),
        apply,
        &mut Findings::default(),
        &mut |_, block| planned.push(block),
    );
    (result, planned)
}

/// What [`crate::world::State`] counted by itself in one group.
#[derive(Debug, PartialEq, Eq)]
pub struct Totals {
    pub inodes: u64,
    pub directories: u64,
    pub entries: u64,
    pub orphans: u64,
    pub items: u64,
    /// All blocks with an owner.
    pub used: u64,
    /// Entries in a bucket that is not that of their name.
    pub strangers: u64,
}

/// The checker finds nothing in a group that the raw reader has accepted, and counts
/// the same.
pub fn agrees(image: &Image, ctx: &Context, totals: &Totals) {
    agree(&check(image).1, ctx, totals, |_| false);
}

/// The same for findings that are there already. `expected` names those that the
/// image must be allowed to have.
pub fn agree(found: &Findings, ctx: &Context, totals: &Totals, expected: impl Fn(Code) -> bool) {
    let group = ctx.group.id();
    let report = found.groups[group as usize - 1];
    let strangers = report.counts.of(Code::EntryKey);
    let counted = Totals {
        inodes: report.inodes,
        directories: report.directories,
        entries: report.entries,
        orphans: report.orphans,
        items: report.items,
        used: report.tree_blocks + report.data_blocks,
        strangers,
    };
    assert_eq!(counted, *totals);
    let dynamic = ctx.group.end() - ctx.group.data_start();
    assert_eq!(report.free_blocks, dynamic - totals.used);
    let other = |f: &&Finding| {
        f.group == Some(group)
            && !matches!(f.code, Code::EntryKey | Code::FreeCount)
            && !expected(f.code)
    };
    let others: Vec<_> = found.all.iter().filter(other).collect();
    assert!(others.is_empty(), "{others:#?}");
}

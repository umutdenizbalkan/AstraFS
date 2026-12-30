// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What a commit of a plan costs: accesses to the pages of the caller, device calls and, on
//! request, elapsed time.

use crate::{
    desk::{Change, Desk, Writer, fill_change, metadata, plant_file},
    direct::{MODES, ground, image},
    plans::{release, two_extents},
    rig::{Heap, Memory},
    tape::{ALL, LIES, Lie, Op, Tape, ranks, session},
};
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        Context,
        alloc::{Allocator, Need, Plan, PlanError, PlanStorage, Purpose},
        journal::{
            recover::recover,
            storage::{Exhausted, Pages, Storage},
            writer::{Clean, CommitOrder, GroupWriter, Trigger},
        },
    },
};
use astrafs_simulator::Image;
use std::{cell::Cell, rc::Rc, time::Instant};

/// Counts how often each access is made.
#[derive(Default)]
struct Counting {
    heap: Heap,
    /// `page` and `page_mut`.
    calls: Rc<Cell<[u64; 2]>>,
    /// The same for each of the first pages.
    each: Rc<[Cell<[u64; 2]>; 4]>,
}

impl Counting {
    fn count(&self, index: usize, kind: usize) {
        for cell in std::iter::once(&*self.calls).chain(self.each.get(index)) {
            let mut calls = cell.get();
            calls[kind] += 1;
            cell.set(calls);
        }
    }
}

/// The calls since the last time, in all and for each of the first pages.
fn taken(calls: &Cell<[u64; 2]>, each: &[Cell<[u64; 2]>; 4]) -> ([u64; 2], [[u64; 2]; 4]) {
    (calls.take(), each.each_ref().map(Cell::take))
}

impl Pages for Counting {
    fn reserve(&mut self, count: usize) -> Result<(), Exhausted> {
        self.heap.reserve(count)
    }
    fn page(&self, index: usize) -> Option<&Block> {
        self.count(index, 0);
        self.heap.page(index)
    }
    fn page_mut(&mut self, index: usize) -> Option<&mut Block> {
        self.count(index, 1);
        self.heap.page_mut(index)
    }
}

/// A device that takes all writes and keeps none.
struct Sink(u64);

impl ReadBlocks for Sink {
    type Error = astrafs_simulator::SimError;
    fn capacity(&mut self) -> Result<u64, Self::Error> {
        Ok(self.0)
    }
    fn read(&mut self, _: u64, _: &mut Block) -> Result<(), Self::Error> {
        panic!("a commit of a plan reads nothing");
    }
}

impl BlockDevice for Sink {
    fn write(&mut self, block: u64, data: &Block) -> Result<(), Self::Error> {
        std::hint::black_box((block, data));
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Commit a plan of `images` images. Returns the page accesses, the writes and flushes, and
/// the nanoseconds that the commit took by the clock.
fn one(soil: &(Image, Context), images: usize, lie: Lie) -> ([u64; 2], [usize; 2], u64) {
    let (start, ctx) = soil;
    let leaves = images - 2;
    let base = ctx.group.data_start() + 300;
    session(start, ctx, ALL, |tape, writer, ledger| {
        let mut pages = Counting::default();
        let calls = pages.calls.clone();
        let (mut list, mut freed) = (vec![0; images], vec![(0, 0); 1]);
        let storage = PlanStorage {
            pages: &mut pages,
            homes: &mut list,
            freed: &mut freed,
            converted: &mut [],
            moved: &mut [],
        };
        let need = Need::images(images as u16).with(Purpose::TreeGrowth, leaves as u32);
        let mut plan = ledger.begin(tape, writer, storage, &need).unwrap();
        let anchor = *plan.anchor();
        for rank in ranks(leaves, lie) {
            let home = base + rank as u64;
            let request = metadata(home, Purpose::TreeGrowth);
            ledger.allocate(tape, writer, &mut plan, &request).unwrap();
            let page = image(ctx, home, plan.sequence(), home);
            ledger
                .put_new::<(), _, _>(writer, &mut plan, home, &page)
                .unwrap();
        }
        ledger
            .set_anchor::<(), _, _>(writer, &mut plan, &anchor)
            .unwrap();
        calls.set([0; 2]);
        let from = tape.log.len();
        let mut sink = Sink(4_000);
        let order = CommitOrder::TwoFlush;
        let begin = Instant::now();
        // The clock runs without the cost of the simulator, and the counts come from it.
        let done = if std::env::var_os("ASTRAFS_COMMIT_CPU").is_some() {
            ledger.commit(&mut sink, writer, &mut plan, &[], order)
        } else {
            ledger.commit(tape, writer, &mut plan, &[], order)
        };
        let nanos = begin.elapsed().as_nanos() as u64;
        done.unwrap();
        let count = |f: fn(&Op) -> bool| tape.log[from..].iter().filter(|op| f(op)).count();
        let traffic = [
            count(|op| matches!(op, Op::Write(..))),
            count(|op| matches!(op, Op::Flush)),
        ];
        let calls = calls.get();
        ledger.abort(plan);
        if std::env::var_os("ASTRAFS_COMMIT_CPU").is_none() {
            writer.checkpoint(tape, Clean::Never).unwrap();
        }
        (calls, traffic, nanos)
    })
    .0
}

/// Metadata alone, at the first attempt: the device calls are those of the format, and the
/// pages of the plan are read a fixed number of times for each image, in any order of the
/// slots. [`accesses_with_data_and_on_a_retry`] has the other cases.
#[test]
fn accesses_and_device_calls() {
    let soil = ground(512, 4_000, MODES[0]);
    for images in [3, 4, 22, 250] {
        let mut all = Vec::new();
        for lie in LIES {
            let (calls, traffic, _) = one(&soil, images, lie);
            assert_eq!(traffic, [images + 1, 1]);
            println!(
                "COST,images={images},{lie:?},page={},page_mut={}",
                calls[0], calls[1]
            );
            // Backing, presence, check, pin and write. It was 2 before AFS-KCORE1b, with
            // all pages held in a list.
            assert_eq!(calls, [5 * images as u64, 1]);
            all.push(calls);
        }
        assert!(all.iter().all(|c| *c == all[0]), "{all:?}");
    }
}

/// The seal changes each bitmap block with released bits once for each extent, and the
/// anchor once. It does so in the first attempt and in no later one, whatever that says.
#[test]
fn a_seal_happens_once() {
    let order = CommitOrder::DataCheck;
    let (start, ctx) = ground(512, 40_000, MODES[2]);
    for held in [ALL, 3] {
        session(&start, &ctx, held, |tape, writer, ledger| {
            two_extents(tape, writer, ledger, &ctx, order);
            let mut pages = Counting::default();
            let calls = pages.calls.clone();
            let (mut homes, mut freed) = ([0; 4], [(0, 0); 4]);
            let storage = PlanStorage {
                pages: &mut pages,
                homes: &mut homes,
                freed: &mut freed,
                converted: &mut [],
                moved: &mut [],
            };
            let mut plan = release(tape, writer, ledger, &ctx, storage);
            calls.take();
            let mut attempt = |tape: &mut Tape, writer: &mut Writer<'_>, what: &str| {
                let done = ledger.commit(tape, writer, &mut plan, &[], order);
                let [read, write] = calls.take();
                println!("SEAL,held={held},{what},page={read},page_mut={write}");
                (done.map(|_| ()), write)
            };
            // Two bitmap blocks and the anchor.
            let first = attempt(tape, writer, "first");
            if held == ALL {
                assert_eq!(first, (Ok(()), 3));
                return;
            }
            let refused = Err(PlanError::CheckpointRequired(Trigger::Held));
            assert_eq!(first, (refused, 3));
            assert_eq!(attempt(tape, writer, "again"), (refused, 0));
            writer.checkpoint(tape, Clean::Prove).unwrap();
            assert_eq!(attempt(tape, writer, "after a checkpoint"), (Ok(()), 0));
        });
    }
}

/// A plan for `change` with counted pages, and what a caller does with it.
fn with_change<R>(
    tape: &mut Tape,
    writer: &mut GroupWriter<'_, '_, Counting>,
    ledger: &mut Allocator<'_>,
    ctx: &Context,
    change: &Change,
    act: impl FnOnce(
        &mut Tape,
        &mut GroupWriter<'_, '_, Counting>,
        &mut Allocator<'_>,
        &mut Plan<'_, Counting>,
        &[(u64, &Block)],
        &dyn Fn() -> ([u64; 2], [[u64; 2]; 4]),
    ) -> R,
) -> R {
    let mut pages = Counting::default();
    let (calls, each) = (pages.calls.clone(), pages.each.clone());
    let (mut homes, mut freed) = ([0; 16], [(0, 0); 4]);
    let storage = PlanStorage {
        pages: &mut pages,
        homes: &mut homes,
        freed: &mut freed,
        converted: &mut [],
        moved: &mut [],
    };
    let blocks = change.add.iter().map(|a| a.1).sum();
    let need = Need::images(16).with(Purpose::Ordinary, blocks);
    let mut plan = ledger.begin(tape, writer, storage, &need).unwrap();
    let filled = fill_change(tape, writer, ledger, ctx, &mut plan, change);
    let (_, blocks) = filled.unwrap();
    let data: Vec<_> = blocks.iter().map(|(b, bytes)| (*b, &**bytes)).collect();
    let taken = || taken(&calls, &each);
    taken();
    act(tape, writer, ledger, &mut plan, &data, &taken)
}

/// 200 new blocks in 50 runs. The plan has a bitmap block and a mapping leaf. The leaf names
/// new blocks, so the check of the backing reads it once more for its only window of the
/// mask. An attempt on the sealed plan has no such check. The pins of the writer have a
/// store and counters of their own.
///
/// The last case commits the same plan after 320 blocks of checked data. Replay may have to
/// check 510 at most, so the plan has to wait for a checkpoint.
#[test]
fn accesses_with_data_and_on_a_retry() {
    for (mode, order, waits) in [
        (MODES[0], CommitOrder::TwoFlush, false),
        (MODES[1], CommitOrder::TwoFlush, false),
        (MODES[2], CommitOrder::DataCheck, false),
        (MODES[2], CommitOrder::DataCheck, true),
    ] {
        let (start, ctx) = ground(512, 4_000, mode);
        let ((), tape) = session(&start, &ctx, ALL, |tape, writer, ledger| {
            plant_file(tape, writer, ledger, &ctx).unwrap();
            writer.checkpoint(tape, Clean::Never).unwrap();
        });
        let mut tape = Tape::of(&tape.sim.into_durable());
        let mut memory = Memory::new(&ctx);
        let mut store = Counting::default();
        let (pin_calls, pin_each) = (store.calls.clone(), store.each.clone());
        let mut storage = Storage {
            pages: &mut store,
            records: &mut memory.records,
            damage: &mut memory.damage,
            buffers: &mut memory.buffers[0],
            limits: memory.limits,
        };
        let admission = recover(&mut tape, &ctx, &mut storage).unwrap().admission;
        let mut writer = GroupWriter::new(admission, storage, &mut memory.held);
        let mut desk = Desk::new(300);
        let ledger = Allocator::new(&mut writer, &mut desk.buffers, &mut desk.reserved);
        let mut ledger = ledger.unwrap();
        let goal = ctx.group.data_start() + 100;
        for round in 0..2 * u64::from(waits) {
            let far = goal + 1_000 + 200 * round;
            let add = Change {
                add: (0..4).map(|i| (50 * i, 40, far + 50 * i, 40)).collect(),
                drop: Vec::new(),
                tag: 4,
            };
            let drop = Change {
                drop: (0..4).map(|i| 50 * i).collect(),
                ..Change::default()
            };
            for change in [add, drop] {
                let (t, w, l) = (&mut tape, &mut writer, &mut ledger);
                with_change(
                    t,
                    w,
                    l,
                    &ctx,
                    &change,
                    |tape, writer, ledger, plan, data, _| {
                        ledger.commit(tape, writer, plan, data, order).unwrap();
                    },
                );
            }
        }
        let change = Change {
            add: (0..50).map(|i| (10 * i, 4, goal + 5 * i, 4)).collect(),
            drop: Vec::new(),
            tag: 5,
        };
        let (t, w, l) = (&mut tape, &mut writer, &mut ledger);
        with_change(
            t,
            w,
            l,
            &ctx,
            &change,
            |tape, writer, ledger, plan, data, plan_calls| {
                assert_eq!((plan.images(), data.len()), (2, 200));
                let mut attempt = |tape: &mut Tape, writer: &mut GroupWriter<'_, '_, Counting>| {
                    taken(&pin_calls, &pin_each);
                    let done = ledger.commit(tape, writer, plan, data, order);
                    let (sum, of) = plan_calls();
                    let (pins, _) = taken(&pin_calls, &pin_each);
                    println!("COST,{mode:?},waits={waits},{sum:?},{of:?},pins={pins:?}");
                    // The bitmap block came first into the plan, and then the leaf.
                    assert_eq!(of[2..], [[0; 2]; 2]);
                    (done.map(|_| ()), [of[0], of[1]], pins)
                };
                // Backing, presence, check, pin and write. The leaf has its window in addition.
                if !waits {
                    let fresh = attempt(tape, writer);
                    assert_eq!(fresh, (Ok(()), [[5, 0], [6, 0]], [0, 2]));
                    return;
                }
                // The writer refuses after its check, and pins nothing.
                let refused = Err(PlanError::CheckpointRequired(Trigger::DataCount));
                let first = attempt(tape, writer);
                assert_eq!(first, (refused, [[3, 0], [4, 0]], [0, 0]));
                let again = attempt(tape, writer);
                assert_eq!(again, (refused, [[2, 0], [2, 0]], [0, 0]));
                writer.checkpoint(tape, Clean::Never).unwrap();
                let done = attempt(tape, writer);
                assert_eq!(done, (Ok(()), [[4, 0], [4, 0]], [0, 2]));
            },
        );
    }
}

/// `ASTRAFS_COMMIT_CPU=1`, with nothing beside it: the shortest elapsed time of 40 rounds.
/// This is the time of a clock on the wall and not that of the processor. It has the lookup
/// of the environment variable in it, in every round.
#[test]
#[ignore = "a measurement"]
fn cpu() {
    let soil = ground(512, 4_000, MODES[0]);
    for images in [3, 4, 22, 250] {
        for lie in [Lie::Sorted, LIES[4]] {
            let rounds = (0..40).map(|_| one(&soil, images, lie).2);
            let lie = format!("{lie:?}");
            let lie = lie.split('(').next().unwrap();
            println!("CPU,{images},{lie},{}", rounds.min().unwrap());
        }
    }
}

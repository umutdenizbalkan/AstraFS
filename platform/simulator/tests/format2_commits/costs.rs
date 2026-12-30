// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What a commit of a plan costs: accesses to the pages of the caller, device calls and, on
//! request, CPU time.

use crate::{
    desk::metadata,
    direct::{MODES, ground, image},
    rig::Heap,
    tape::{ALL, LIES, Lie, Op, ranks, session},
};
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        Context,
        alloc::{Need, PlanStorage, Purpose},
        journal::{
            storage::{Exhausted, Pages},
            writer::{Clean, CommitOrder},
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
}

impl Pages for Counting {
    fn reserve(&mut self, count: usize) -> Result<(), Exhausted> {
        self.heap.reserve(count)
    }
    fn page(&self, index: usize) -> Option<&Block> {
        let [read, write] = self.calls.get();
        self.calls.set([read + 1, write]);
        self.heap.page(index)
    }
    fn page_mut(&mut self, index: usize) -> Option<&mut Block> {
        let [read, write] = self.calls.get();
        self.calls.set([read, write + 1]);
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
/// the nanoseconds of the commit alone.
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

/// The device calls are those of the format, and the pages of the plan are read a fixed
/// number of times for each image, in any order of the slots.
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

/// `ASTRAFS_COMMIT_CPU=1`, with nothing beside it: the fastest of 40 rounds.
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

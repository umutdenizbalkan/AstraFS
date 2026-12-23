// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One call takes at most 1,024 steps, also if the end of the file divides it.

use crate::{
    bench::{Bench, Mode, clean, id, step, survives, with},
    bounds::swept,
    graft::{Ext, Shape, graft, stacked},
    model::{BLOCK, FileOp},
    prefixes::{Alone, Seen, WIDE, compare},
};
use astrafs_core::format2::{
    Context,
    query::{Intent, OpenFile},
};
use astrafs_simulator::{Image, Simulator};

const STEPS: u64 = 1_024;
const BLOCKS: u64 = 2 * STEPS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tail {
    Written,
    Unwritten,
    Hole,
}

/// `blocks` items of one block that do not join, 40 in a leaf. The file ends one
/// byte into block `before`, where `tail` lies.
fn scattered(mode: Mode, before: u64, blocks: u64, tail: Tail) -> (Image, Context) {
    let (image, ctx) = clean(9000, mode, 1);
    let first = ctx.group.data_start() + 200;
    let items: Vec<Ext> = (0..blocks)
        .filter(|i| tail != Tail::Hole || *i != before)
        .map(|i| (i, first + 2 * i, 1, i == before && tail == Tail::Written))
        .collect();
    let leaves = items.chunks(40);
    let leaves = leaves.map(|c| Shape::Leaf(c[0].0, c.to_vec())).collect();
    let shape = stacked(leaves, 100);
    let size = before * BLOCK + 1;
    (graft(&image, &ctx, 2, size, &shape, first - 2), ctx)
}

/// One call. Each item here takes a step of its own, so the blocks done and the
/// walks both tell the steps.
fn call(b: &mut Bench<'_, '_, '_, '_, Simulator>, op: &FileOp) -> (u64, u64) {
    let mut visits = 0;
    let done = b.plan(|files, plan, open| {
        let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
        let from = files.counts.visits;
        let done = step(files, plan, file, op, 9)?;
        visits = files.counts.visits - from;
        Ok((done, plan.sequence()))
    });
    let (done, sequence) = done.unwrap();
    b.models.get_mut(&2).unwrap().apply(op, done, sequence);
    (done / BLOCK, visits)
}

#[test]
fn a_preallocation_has_one_allowance() {
    let mut most = 0;
    for mode in swept().iter().copied() {
        for tail in [Tail::Written, Tail::Unwritten, Tail::Hole] {
            for before in [STEPS - 1, STEPS, STEPS + 1] {
                // Slow without optimization.
                if cfg!(debug_assertions) && before != STEPS && tail != Tail::Written {
                    continue;
                }
                let (image, ctx) = scattered(mode, before, BLOCKS, tail);
                let what = format!("{mode:?},{tail:?},before={before}");
                let op = FileOp::Preallocate(0, BLOCKS * BLOCK, false);
                let ((calls, state), end) = with(&image, &ctx, mode, |b| {
                    b.learn(2);
                    let mut state = b.w.state();
                    let mut left = op.clone();
                    let mut calls = Vec::new();
                    while left.length() > 0 {
                        calls.push(call(b, &left));
                        let done = calls[calls.len() - 1].0;
                        assert!(done > 0, "{what}: {calls:?}");
                        most = most.max(done);
                        state = b.check_state(&state);
                        left = left.after(done * BLOCK);
                    }
                    b.check_reads(2);
                    b.check_map(2, false, Intent::Report);
                    (calls, state)
                });
                println!("ALLOWANCE,{what},calls (blocks, visits)={calls:?}");
                assert_eq!(state.inodes[&2].size, BLOCKS * BLOCK);
                assert!(calls.len() <= 4, "{what}");
                survives(&end, &ctx, &state);
                // Each call is one for its own prefix.
                if before != STEPS || cfg!(debug_assertions) && tail != Tail::Written {
                    continue;
                }
                let mut seen = Seen::default();
                let group = (&image, &ctx, mode);
                let mut alone = Alone::new();
                let seen_all = (&mut seen, &mut alone);
                compare(&what, group, WIDE, &[], &op, None, seen_all).unwrap();
                assert_eq!(seen.wrong, 0, "{what}");
            }
        }
    }
    println!("ALLOWANCE,most blocks in one call={most}");
    assert!(most <= STEPS, "{most} steps in one call");
}

/// With the size kept, and for a file that ends elsewhere, one loop did it all
/// before too.
#[test]
fn other_calls_stay_within_the_allowance() {
    for mode in swept().iter().copied() {
        for (before, op) in [
            (STEPS, FileOp::Preallocate(0, BLOCKS * BLOCK, true)),
            (5, FileOp::Preallocate(10 * BLOCK, 1500 * BLOCK, false)),
            (5, FileOp::Zero(10 * BLOCK, 1500 * BLOCK, false)),
            (STEPS, FileOp::Zero(0, BLOCKS * BLOCK, true)),
        ] {
            let (image, ctx) = scattered(mode, before, BLOCKS, Tail::Unwritten);
            with(&image, &ctx, mode, |b| {
                b.learn(2);
                let state = b.w.state();
                let (done, _) = call(b, &op);
                assert!(done > 0 && done <= STEPS, "{op:?}: {done}");
                b.check_state(&state);
                b.check_reads(2);
            });
        }
    }
}

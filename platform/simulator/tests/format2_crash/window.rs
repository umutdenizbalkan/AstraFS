// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The accepted window of `doc/format1.md`: one damaged ring block can cost the
//! newest acknowledged transaction until the next commit. What is left then has
//! to be the complete state before that transaction. So the blocks that it freed
//! take no direct data until the next commit is durable.

use crate::{
    bench::{MODES, Mode},
    model::{BLOCK, FileOp},
    play::{Act, Cut, SLOTS, Tape, fresh, prepared, session},
    rig::{Event, Kind, peek, reopen, store},
    world::{Op, state_of},
};
use astrafs_core::{Block, BlockDevice, format2::Context};
use astrafs_simulator::{Image, Simulator};
use std::{
    ops::Range,
    panic::{AssertUnwindSafe, catch_unwind},
};

/// What recovery makes of an image: a state by its number, a refusal, or a state
/// that none of the transactions left.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    State(usize),
    Refused,
    Broken,
}

fn outcome(image: &Image, tape: &Tape) -> Outcome {
    let Ok((_, image, _)) = reopen(image, &tape.ctx) else {
        return Outcome::Refused;
    };
    // The reader checks digests and asks FSCK too.
    let state = catch_unwind(AssertUnwindSafe(|| state_of(&image, &tape.ctx)));
    let known = |state| tape.points.iter().position(|p| *p.state == state);
    match state.ok().and_then(known) {
        Some(n) => Outcome::State(n),
        None => Outcome::Broken,
    }
}

/// Two files at rest: 2 has 40 blocks, 3 has none.
fn two_files(mode: Mode) -> (Cut, Context) {
    let (cut, ctx) = fresh(300, mode);
    let acts = [
        Act::Name(Op::Create(1, b"a".to_vec())),
        Act::Name(Op::Create(1, b"b".to_vec())),
        Act::Open(2),
        Act::File(2, FileOp::Write(0, vec![7; 40 * 4096])),
    ];
    (prepared(&cut, &ctx, mode, &acts), ctx)
}

/// Blocks that a transaction frees: file blocks, tree blocks, or both.
fn frees() -> [Act; 4] {
    [
        Act::File(2, FileOp::Truncate(BLOCK)),
        Act::File(2, FileOp::Punch(0, 8 * BLOCK)),
        Act::File(2, FileOp::Write(0, vec![8; 4096])),
        Act::File(2, FileOp::Truncate(0)),
    ]
}

/// Transactions with new data that would like to have those blocks.
fn takes() -> [Act; 3] {
    [
        Act::File(3, FileOp::Write(0, vec![9; 60 * 4096])),
        Act::File(3, FileOp::Write(0, vec![9; 4096])),
        Act::File(2, FileOp::Write(0, vec![9; 4096])),
    ]
}

fn step(tape: &Tape, point: usize) -> Range<usize> {
    let all = &tape.history.steps;
    let found = all.iter().find(|(k, _)| *k == Kind::Commit(point));
    found.unwrap().1.clone()
}

fn writes(tape: &Tape, events: Range<usize>) -> Vec<(u64, Block)> {
    let log = tape.history.log[events].iter();
    log.filter_map(|e| match e {
        Event::Write(block, bytes) => Some((*block, **bytes)),
        _ => None,
    })
    .collect()
}

/// The power fails when the file data of transaction `point` is durable and
/// nothing else of it. Returns the durable blocks and those of the data.
fn data_only(tape: &Tape, point: usize) -> (Image, Vec<u64>) {
    let events = step(tape, point);
    let mut sim = Simulator::reopen(tape.history.start.clone());
    for (block, bytes) in writes(tape, 0..events.start) {
        sim.write(block, &bytes).unwrap();
    }
    let mut data = Vec::new();
    for (block, bytes) in writes(tape, events) {
        if block >= tape.ctx.group.data_start() {
            sim.write(block, &bytes).unwrap();
            data.push(block);
        }
    }
    sim.flush().unwrap();
    assert!(!data.is_empty());
    (sim.into_durable(), data)
}

/// The image without the descriptor of transaction `point`: garbage, or what was
/// there before.
fn without_descriptor(image: &Image, tape: &Tape, point: usize) -> [Image; 2] {
    let events = step(tape, point);
    let ring = |w: &(u64, Block)| w.0 < tape.ctx.group.data_start();
    let mut own = writes(tape, events.clone()).into_iter();
    let descriptor = own.find(ring).unwrap().0;
    let mut old = writes(tape, 0..events.start).into_iter();
    let before = old.rfind(|w| w.0 == descriptor);
    let before = before.map_or_else(|| peek(&tape.history.start, descriptor), |w| w.1);
    [[0xee; 4096], before].map(|bytes| store(image, &[(descriptor, bytes)]))
}

fn reused(data: &[u64], tape: &Tape, point: usize) -> usize {
    let used = &tape.points[point].state.used;
    data.iter().filter(|b| used.contains(b)).count()
}

/// Transaction 1 frees blocks and is acknowledged. Transaction 2 is cut after its
/// data. Then one ring block of transaction 1 is lost.
#[test]
fn the_state_before_a_lost_transaction_is_whole() {
    let mut broken = Vec::new();
    for mode in MODES {
        let (cut, ctx) = two_files(mode);
        for frees in frees() {
            for takes in takes() {
                let acts = [Act::Open(2), Act::Open(3), frees.clone(), takes];
                let tape = session(&cut, &ctx, mode, SLOTS, &acts);
                let (image, data) = data_only(&tape, 2);
                assert_eq!(outcome(&image, &tape), Outcome::State(1));
                let lost = without_descriptor(&image, &tape, 1);
                let found = lost.map(|image| outcome(&image, &tape));
                let count = reused(&data, &tape, 0);
                if count != 0 || found != [Outcome::State(0), Outcome::State(0)] {
                    let acts = &tape.acts[1..];
                    broken.push(format!("{mode:?} {acts:?}: {found:?}, {count} reused"));
                }
            }
        }
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

/// One more transaction between them, with or without data, ends the hold.
#[test]
fn the_next_commit_ends_the_hold() {
    let between = [
        Act::Name(Op::Create(1, b"c".to_vec())),
        Act::File(3, FileOp::Write(100 * BLOCK, vec![5; 4096])),
    ];
    for mode in MODES {
        let (cut, ctx) = two_files(mode);
        let mut taken = 0;
        for frees in frees() {
            for between in &between {
                for takes in takes() {
                    let acts = [
                        Act::Open(2),
                        Act::Open(3),
                        frees.clone(),
                        between.clone(),
                        takes,
                    ];
                    let tape = session(&cut, &ctx, mode, SLOTS, &acts);
                    let (image, data) = data_only(&tape, 3);
                    taken += reused(&data, &tape, 0);
                    assert_eq!(reused(&data, &tape, 1), 0);
                    assert_eq!(outcome(&image, &tape), Outcome::State(2));
                    // The later transaction proves that transaction 1 was there.
                    for image in without_descriptor(&image, &tape, 1) {
                        assert_eq!(outcome(&image, &tape), Outcome::Refused);
                    }
                    // The state after transaction 1 needs nothing that it freed.
                    for image in without_descriptor(&image, &tape, 2) {
                        assert_eq!(outcome(&image, &tape), Outcome::State(1));
                    }
                }
            }
        }
        println!("WINDOW,{mode:?},blocks taken by the second next={taken}");
        assert!(taken > 0);
    }
}

/// A checkpoint ends the hold too. A lost ring block costs nothing then.
#[test]
fn a_checkpoint_ends_the_hold() {
    for mode in MODES {
        let (cut, ctx) = two_files(mode);
        let mut taken = 0;
        for frees in frees() {
            for takes in takes() {
                let acts = [
                    Act::Open(2),
                    Act::Open(3),
                    frees.clone(),
                    Act::Checkpoint,
                    takes,
                ];
                let tape = session(&cut, &ctx, mode, SLOTS, &acts);
                let (image, data) = data_only(&tape, 2);
                taken += reused(&data, &tape, 0);
                for image in without_descriptor(&image, &tape, 1) {
                    assert_eq!(outcome(&image, &tape), Outcome::State(1));
                }
            }
        }
        assert!(taken > 0);
    }
}

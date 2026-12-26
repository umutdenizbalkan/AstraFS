// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One lost journal block at every point of a history: during commits, a checkpoint,
//! and the recovery after a crash in any of them. The policy allows the right state, a
//! refusal, or the state before the newest transaction as long as nothing proves it.

use crate::{
    bench::{MODES, Mode},
    judge,
    life::{Line, Outcome},
    model::{BLOCK, FileOp},
    play::{Act, SLOTS, Tape, fresh, prepared, session},
    rig::{Event, Kind, Rng},
    world::Op,
};
use std::collections::BTreeMap;

fn tape(mode: Mode) -> Tape {
    let (cut, ctx) = fresh(300, mode);
    let name = |n: &str| n.as_bytes().to_vec();
    let write = |file: u64, at: u64, n: usize| {
        Act::File(
            file,
            FileOp::Write(at * BLOCK, vec![at as u8 + 1; n * 4096]),
        )
    };
    let cut = prepared(
        &cut,
        &ctx,
        mode,
        &[
            Act::Name(Op::Create(1, name("a"))),
            Act::Name(Op::Create(1, name("b"))),
            Act::Open(2),
            write(2, 0, 6),
            Act::Name(Op::Mkdir(1, name("d"))),
            Act::Name(Op::Create(4, name("x"))),
        ],
    );
    let acts = [
        Act::Open(2),
        Act::Open(3),
        write(2, 1, 2),
        Act::Name(Op::Rename(1, name("b"), 1, name("a"), true)),
        write(3, 0, 3),
        // The leaf of this directory has no older image in the ring. If its home is
        // new and the transaction is lost, nothing else brings the old one back.
        Act::Name(Op::Rename(4, name("x"), 4, name("y"), true)),
        Act::Checkpoint,
        Act::File(2, FileOp::Truncate(BLOCK)),
        Act::Name(Op::Create(4, name("c"))),
    ];
    session(&cut, &ctx, mode, SLOTS, &acts)
}

type Tally = BTreeMap<String, [usize; 3]>;

fn count(tally: &mut Tally, phase: &str, line: &Line) {
    let all = tally.entry(phase.to_owned()).or_default();
    for outcome in line.every_fault() {
        all[match outcome {
            Outcome::Right => 0,
            Outcome::Refused => 1,
            Outcome::Lost => 2,
        }] += 1;
    }
}

/// The step of the last event before `at`.
fn phase(tape: &Tape, at: usize) -> &'static str {
    let mut steps = tape.history.steps.iter();
    match steps.find(|s| s.1.contains(&(at.max(1) - 1))).unwrap().0 {
        Kind::Commit(_) => "commit",
        Kind::Checkpoint => "checkpoint",
        Kind::Recovery => "recovery",
    }
}

/// Cuts right behind each write and flush: none of the cache, all of it, a mixture.
fn cuts(tape: &Tape, mut visit: impl FnMut(usize, u64)) {
    for (i, event) in tape.history.log.iter().enumerate() {
        if !matches!(event, Event::Read) {
            (0..3).for_each(|how| visit(i + 1, how));
        }
    }
}

fn run(mode: Mode, every: u64, seed: u64) {
    let tape = tape(mode);
    let mut rng = Rng(seed);
    let mut tally = Tally::new();
    let mut images = 0;
    let choose = |how: u64, rng: &mut Rng| {
        let mut first = Some(how);
        let seed = rng.next() | 1;
        let mut own = Rng(seed);
        move |n: u64| first.take().unwrap_or_else(|| own.below(n))
    };
    cuts(&tape, |at, how| {
        let line = Line::cut(&tape, at, &mut choose(how, &mut rng));
        count(&mut tally, phase(&tape, at), &line);
        images += 1;
        if rng.below(every) != 0 {
            return;
        }
        // The recovery of that image is cut in the same way.
        let next = session(&line.cut, &tape.ctx, mode, SLOTS, &[]);
        judge::clean(&next.history.finished, &tape.ctx, &line.cut.old);
        cuts(&next, |at, how| {
            let line = line.next(&next, at, &mut choose(how, &mut rng));
            count(&mut tally, phase(&next, at), &line);
            images += 1;
        });
    });
    for (phase, [right, refused, lost]) in &tally {
        println!(
            "FAULTS,cut in a {phase},{mode:?},seed={seed:#x},right={right},refused={refused},\
             newest lost={lost}"
        );
    }
    println!("FAULTS,{mode:?},images={images}");
    assert!(tally["commit"].iter().all(|n| *n > 0), "{tally:?}");
}

macro_rules! runs {
    ($($short:ident $long:ident $mode:literal,)*) => { $(
        #[test]
        fn $short() {
            run(MODES[$mode], 40, 0x2c60_6001);
        }

        #[test]
        #[ignore = "the long matrix has a job of its own"]
        fn $long() {
            run(MODES[$mode], 3, 0x2c60_6002);
        }
    )* };
}

runs! {
    each_block_plain long_each_block_plain 0,
    each_block_digests long_each_block_digests 1,
    each_block_data_check long_each_block_data_check 2,
}

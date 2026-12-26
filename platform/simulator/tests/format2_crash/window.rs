// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The accepted window of `doc/format1.md`: one damaged ring block can cost the
//! newest acknowledged transaction until the next commit. What is left then has
//! to be the complete state before that transaction.

use crate::{
    bench::{MODES, Mode, started},
    lab::lab_on,
    model::{BLOCK, FileOp},
    rig::{Event, Recorder, peek, reopen, store},
    world::{State, state_of},
};
use astrafs_core::BlockDevice;
use astrafs_simulator::Simulator;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// What recovery makes of the image.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Kept,
    Lost,
    Refused,
    /// Neither state, or one that fails its digests.
    Broken,
}

/// Transaction `t` is `frees`, acknowledged. Then `t + 1` writes new data to file 3.
/// The power fails when the file data of `t + 1` is durable and nothing else of it.
/// Then the descriptor of `t` is lost, as garbage or as its previous content.
fn outcomes(mode: Mode, frees: &FileOp) -> (usize, [Outcome; 2]) {
    let (image, ctx) = started(300, mode, 2);
    let mut device = Recorder::new(Simulator::reopen(image.clone()));
    let (marks, states): (Vec<usize>, Vec<State>) = lab_on(&mut device, &ctx, mode, |l| {
        l.open(2);
        l.open(3);
        l.run(2, &FileOp::Write(0, vec![7; 40 * 4096]));
        l.b.w.checkpoint();
        let mut marks = vec![l.b.w.device.log.len()];
        let mut states = vec![l.state()];
        for (file, op) in [(2, frees), (3, &FileOp::Write(0, vec![9; 60 * 4096]))] {
            l.chunk(file, op).unwrap();
            marks.push(l.b.w.device.log.len());
            states.push(l.state());
        }
        (marks, states)
    });
    let group = ctx.group;
    let writes = |from: usize, to: usize| {
        device.log[from..to].iter().filter_map(|e| match e {
            Event::Write(block, bytes) => Some((*block, bytes.clone())),
            _ => None,
        })
    };
    // Everything up to the acknowledgement of `t` is durable.
    let mut sim = Simulator::reopen(image.clone());
    let start = states[0].clone();
    writes(0, marks[1]).for_each(|(b, bytes)| sim.write(b, &bytes).unwrap());
    let mut reused = 0;
    for (block, bytes) in writes(marks[1], marks[2]) {
        if block >= group.data_start() {
            reused += usize::from(start.used.contains(&block));
            sim.write(block, &bytes).unwrap();
        }
    }
    sim.flush().unwrap();
    let cut = sim.into_durable();

    // Without the fault nothing is lost.
    let (_, kept, _) = reopen(&cut, &ctx).unwrap();
    assert!(state_of(&kept, &ctx) == states[1]);

    let ring = |b: &u64| *b < group.data_start();
    let (descriptor, _) = writes(marks[0], marks[1]).find(|(b, _)| ring(b)).unwrap();
    let before = writes(0, marks[0]).rfind(|(b, _)| *b == descriptor);
    let before = before.map_or_else(|| peek(&image, descriptor), |(_, b)| *b);
    let found = [[0xee; 4096], before].map(|bytes| {
        let Ok((_, image, _)) = reopen(&store(&cut, &[(descriptor, bytes)]), &ctx) else {
            return Outcome::Refused;
        };
        match catch_unwind(AssertUnwindSafe(|| state_of(&image, &ctx))) {
            Ok(state) if state == states[1] => Outcome::Kept,
            Ok(state) if state == states[0] => Outcome::Lost,
            _ => Outcome::Broken,
        }
    });
    (reused, found)
}

/// Blocks that `t` freed must keep their content for as long as recovery can fall
/// back to the state before `t`.
#[test]
fn the_state_before_a_lost_transaction_is_whole() {
    let mut broken = Vec::new();
    for mode in MODES {
        for frees in [
            FileOp::Truncate(BLOCK),
            FileOp::Punch(0, 8 * BLOCK),
            FileOp::Write(0, vec![8; 4096]),
        ] {
            let (reused, found) = outcomes(mode, &frees);

            if found.contains(&Outcome::Broken) {
                let what: String = format!("{frees:?}").chars().take(20).collect();
                broken.push(format!(
                    "{mode:?} {what}: {found:?}, {reused} blocks overwritten"
                ));
            }
        }
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

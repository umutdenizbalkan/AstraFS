// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Recoveries that are interrupted again and again. The known counterexample without
//! the repair of a lost tail copy needs four crashes, so these go eight deep. Every
//! level takes all barriers of a recovery with every subset, and a stop at each
//! event with the cache alive. Then one tail block is lost as well.

use crate::{
    bench::{MODES, Mode},
    judge,
    life::Line,
    model::{BLOCK, FileOp},
    play::{Act, Cut, Point, SLOTS, Tape, fresh, prepared, session},
    rig::{Event, Reach, Rng, survivors_in},
    world::Op,
};
use astrafs_core::format2::Context;
use astrafs_simulator::Image;

const LEVELS: usize = 8;

/// Transactions that work with each other's blocks: data, trees and records of
/// orphans. The last one is only complete with its last flush.
fn tape(mode: Mode) -> (Tape, Context) {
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
        ],
    );
    let acts = [
        Act::Open(2),
        Act::Open(3),
        write(2, 1, 2),
        Act::Name(Op::Rename(1, name("b"), 1, name("a"), true)),
        write(3, 0, 3),
    ];
    (session(&cut, &ctx, mode, SLOTS, &acts), ctx)
}

fn add(all: &mut Vec<Image>, image: Image) {
    if !all.contains(&image) {
        all.push(image);
    }
}

/// Durable states of one recovery that is interrupted anywhere.
fn cuts(
    image: &Image,
    point: &Point,
    ctx: &Context,
    mode: Mode,
    limit: usize,
    seed: u64,
) -> Vec<Image> {
    let next = session(
        &Cut::rest(image.clone(), point.clone()),
        ctx,
        mode,
        SLOTS,
        &[],
    );
    judge::clean(&next.history.finished, ctx, point);
    let reach = Reach {
        limit,
        random: 4,
        tears: false,
        masks: 1,
    };
    let mut out = Vec::new();
    survivors_in(&next.history, 0, &reach, seed, |s| add(&mut out, s.image));
    // A stop of the system: the cache reaches the device in part, and then the
    // fence of the next recovery writes all of it.
    for at in 0..next.history.log.len() {
        if matches!(next.history.log[at], Event::Write(..)) {
            let cut = next.halt(at + 1);
            let again = session(&cut, ctx, mode, SLOTS, &[]);
            judge::clean(&again.history.finished, ctx, point);
        }
    }
    out
}

/// Interrupt, recover, interrupt. `width` states of each level go on.
fn chain(mode: Mode, width: usize, seed: u64) {
    let (tape, ctx) = tape(mode);
    let mut rng = Rng(seed);
    // After the last commit, before its last flush, and in the one before.
    let ends: Vec<_> = tape.history.steps.iter().map(|s| s.1.end).collect();
    let n = ends.len();
    for (at, what) in [
        (ends[n - 1], "all acknowledged"),
        (ends[n - 1] - 1, "the last one incomplete"),
        (ends[n - 2] - 1, "a rename incomplete"),
    ] {
        let mut runs = 0;
        // Of the newest transaction the descriptor is there and an image is not.
        let mut skip = usize::from(at < ends[n - 1] || what != "all acknowledged");
        let mut pick = |n: u64| {
            // `lose` asks how first, then for each block.
            if n == 6 {
                return 2;
            }
            if skip == 2 {
                skip = 0;
                return 0;
            }
            skip += usize::from(skip > 0);
            n - 1
        };
        let line = Line::cut(&tape, at, &mut pick);
        let point = line.cut.old.clone();
        let mut level = vec![line.cut.image.clone()];
        let mut sizes = Vec::new();
        for _ in 0..LEVELS {
            let mut next = Vec::new();
            for image in &level {
                runs += 1;
                let (_, _) = judge::check(image, &ctx, mode, &point);
                for image in cuts(image, &point, &ctx, mode, 64, rng.next() | 1) {
                    add(&mut next, image);
                }
            }
            sizes.push(next.len());
            // The rest of a level is a seeded choice.
            while next.len() > width {
                next.swap_remove(rng.below(next.len() as u64) as usize);
            }
            level = next;
        }
        let (mut right, mut lost, mut refused) = (0, 0, 0);
        for image in level {
            for outcome in line.with(image).every_fault() {
                match outcome {
                    crate::life::Outcome::Right => right += 1,
                    crate::life::Outcome::Lost => lost += 1,
                    crate::life::Outcome::Refused => refused += 1,
                }
            }
        }
        println!(
            "DEEP,{what},{mode:?},seed={seed:#x},levels={LEVELS},new states={sizes:?},\
             recovered={runs},then one fault: right={right} lost={lost} refused={refused}"
        );
    }
}

macro_rules! chains {
    ($($short:ident $long:ident $mode:literal,)*) => { $(
        #[test]
        fn $short() {
            chain(MODES[$mode], 4, 0x2c60_3001);
        }

        #[test]
        #[ignore = "the long matrix has a job of its own"]
        fn $long() {
            chain(MODES[$mode], 40, 0x2c60_3002);
        }
    )* };
}

chains! {
    eight_crashes_plain long_eight_crashes_plain 0,
    eight_crashes_digests long_eight_crashes_digests 1,
    eight_crashes_data_check long_eight_crashes_data_check 2,
}

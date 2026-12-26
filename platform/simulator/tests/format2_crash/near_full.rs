// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What the reuse rule costs when a group is nearly full: extra checkpoints and
//! space that waits. The lines that start with NEARFULL are the measurements of
//! `doc/format2-crash.md`.

use crate::{
    bench::{MODES, Mode, clean},
    grove::seal,
    lab::{Lab, lab_with, unlink},
    model::{BLOCK, FileOp},
    play::Failed,
    rig::{Rng, poke},
};
use astrafs_core::format2::{
    alloc::PlanError, names::NameError, query::FileError, reclaim::Reclaimed,
};
use astrafs_simulator::Simulator;

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;

fn no_space(error: &Failed) -> bool {
    matches!(
        error,
        FileError::Inode(NameError::Plan(PlanError::NoSpace { .. }))
    )
}

#[derive(Default)]
struct Tally {
    commits: u64,
    /// Blocks that the newest transaction freed: the sum and the most.
    freed: u64,
    most: u64,
    full: u64,
}

/// All chunks of an operation. A full group stays full behind a checkpoint.
fn run(l: &mut L<'_, '_, '_, '_, '_, '_>, t: &mut Tally, file: u64, op: FileOp) {
    let mut left = Some(op);
    while let Some(op) = left.take() {
        match l.chunk(file, &op) {
            Ok(done) => {
                count(l, t);
                if !matches!(op, FileOp::Truncate(_)) && done < op.length() {
                    left = Some(op.after(done));
                }
            }
            Err(error) => {
                assert!(no_space(&error), "{error:?}");
                l.b.w.checkpoint();
                let again = l.chunk(file, &op);
                assert!(
                    again.is_err_and(|e| no_space(&e)),
                    "a checkpoint was enough"
                );
                t.full += 1;
            }
        }
    }
}

fn count(l: &L<'_, '_, '_, '_, '_, '_>, t: &mut Tally) {
    let freed = l.b.w.last.freed;
    t.commits += 1;
    t.freed += freed;
    t.most = t.most.max(freed);
}

fn reclaim(l: &mut L<'_, '_, '_, '_, '_, '_>, t: &mut Tally) {
    while l.reclaim().unwrap() != Reclaimed::Idle {
        count(l, t);
    }
}

const FILE: u64 = 256;
/// The measured runs have 200 rounds: `NEARFULL_ROUNDS=200`.
fn rounds() -> u64 {
    let given = std::env::var("NEARFULL_ROUNDS").ok();
    given.map_or(24, |n| n.parse().unwrap())
}

/// One file of 256 blocks with work, and one that fills the group up to `spare`
/// blocks for ordinary data.
fn measure(mode: Mode, work: &str, reserve: Option<u64>, spare: u64) {
    let (image, ctx) = clean(1_600, mode, 0);
    // The formatter reserves 512 blocks here, half of them also from overwrites.
    let image = match reserve {
        None => image,
        Some(blocks) => poke(&image, ctx.group.start(), |anchor| {
            anchor[128..136].copy_from_slice(&blocks.to_le_bytes());
            seal(anchor);
        }),
    };
    lab_with(&image, &ctx, mode, 200, |l| {
        let filler = l.make("filler");
        let mut file = l.make("file");
        l.open(filler);
        l.open(file);
        let mut t = Tally::default();
        let whole = |n: u64, at: u64| FileOp::Write(at * BLOCK, vec![7; (n * BLOCK) as usize]);
        run(l, &mut t, file, whole(FILE, 0));
        let mut size = 0;
        while l.chunk(filler, &whole(1, size)).is_ok() {
            size += 1;
        }
        run(l, &mut t, filler, FileOp::Truncate((size - spare) * BLOCK));
        l.b.w.checkpoint();

        let mut rng = Rng(0x2c61);
        let mut t = Tally::default();
        let before = (l.b.w.checkpoints, l.b.w.waits);
        for round in 0..rounds() {
            match work {
                "overwrite 4K" => run(l, &mut t, file, whole(1, rng.below(FILE))),
                "overwrite 128K" => run(l, &mut t, file, whole(32, rng.below(FILE / 32) * 32)),
                "truncate, append 128K" => {
                    run(l, &mut t, file, FileOp::Truncate((FILE - 32) * BLOCK));
                    run(l, &mut t, file, whole(32, FILE - 32));
                }
                "reclaim, write 1M" => {
                    let name = if round == 0 {
                        "file".to_owned()
                    } else {
                        format!("new{round}")
                    };
                    l.name(&unlink(&name)).unwrap();
                    l.close(file);
                    count(l, &mut t);
                    reclaim(l, &mut t);
                    file = l.make(&format!("new{}", round + 1));
                    l.open(file);
                    count(l, &mut t);
                    run(l, &mut t, file, whole(FILE, 0));
                }
                _ => unreachable!(),
            }
        }
        let (all, waits) = (l.b.w.checkpoints - before.0, l.b.w.waits - before.1);
        println!(
            "NEARFULL,{mode:?},{work},reserve={},spare={spare},commits={},checkpoints={all},\
             for reuse={waits},freed average={:.1},freed most={},full={}",
            reserve.unwrap_or(512),
            t.commits,
            t.freed as f64 / t.commits as f64,
            t.most,
            t.full
        );
        l.checked();
    });
}

fn nearly_full(work: &str) {
    for mode in MODES {
        for spare in [0, 64] {
            measure(mode, work, None, spare);
        }
        // Without a reserve every free block can be one that waits.
        for spare in [8, 40, 80, 320] {
            measure(mode, work, Some(0), spare);
        }
    }
}

#[test]
fn small_overwrites_in_a_nearly_full_group() {
    nearly_full("overwrite 4K");
}

#[test]
fn large_overwrites_in_a_nearly_full_group() {
    nearly_full("overwrite 128K");
}

#[test]
fn truncates_in_a_nearly_full_group() {
    nearly_full("truncate, append 128K");
}

#[test]
fn reclamation_in_a_nearly_full_group() {
    nearly_full("reclaim, write 1M");
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The rows of "Deterministic limits" in `doc/format1.md` with real trees, and longer
//! workloads. All numbers come from the recorded writes and flushes of the device. The
//! lines that start with LIMIT and WORKLOAD are the results of `doc/format2-crash.md`.

use crate::{
    bench::{MODES, Mode},
    judge::{commit_from, guard},
    model::{BLOCK, FileOp},
    play::{Act, SLOTS, Tape, fresh, prepared, session},
    rig::{Event, Kind, Rng},
    world::Op,
};
use std::ops::Range;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Sync {
    blocks: u64,
    flushes: u64,
}

fn count(tape: &Tape, events: Range<usize>) -> Sync {
    let mut sync = Sync::default();
    for event in &tape.history.log[events] {
        match event {
            Event::Read => {}
            Event::Write(..) => sync.blocks += 1,
            Event::Flush => sync.flushes += 1,
        }
    }
    sync
}

/// Each commit, and what its checkpoint wrote before it.
fn commits(tape: &Tape) -> Vec<(Sync, Sync)> {
    let steps = tape.history.steps.iter();
    let commits = steps.filter(|s| matches!(s.0, Kind::Commit(_)));
    commits
        .map(|(_, events)| {
            let from = commit_from(tape, events);
            (
                count(tape, from..events.end),
                count(tape, events.start..from),
            )
        })
        .collect()
}

fn write(at: u64, fill: u8, blocks: usize) -> Act {
    Act::File(2, FileOp::Write(at * BLOCK, vec![fill; blocks * 4096]))
}

/// One row: the limit in KiB, and flushes in both orders.
fn row(what: &str, mode: Mode, tape: &Tape, kib: u64, flushes: [u64; 2]) -> bool {
    let (sync, before) = *commits(tape).last().unwrap();
    assert_eq!(before, Sync::default());
    let order =
        usize::from(mode.order == astrafs_core::format2::journal::writer::CommitOrder::DataCheck);
    let met = sync.blocks * 4 <= kib && sync.flushes <= flushes[order];
    println!(
        "LIMIT,{what},{mode:?},bytes={} KiB,limit={kib} KiB,flushes={},limit={},{}",
        sync.blocks * 4,
        sync.flushes,
        flushes[order],
        if met { "met" } else { "MISSED" }
    );
    met
}

/// The accepted results. `fdatasync` has no path of its own yet, so a file with a
/// mapping tree logs its inode too. That is a missed limit and an open item.
#[test]
fn the_deterministic_limits() {
    for mode in MODES {
        let (cut, ctx) = fresh(1_200, mode);
        let make = Act::Name(Op::Create(1, b"f".to_vec()));
        // One extent that is replaced as a whole, one that is split, and a file with
        // a tree of one leaf. The items are in the inode or in a leaf then.
        let whole = (vec![write(0, 1, 1)], write(0, 2, 1), 20);
        let split = (vec![write(0, 1, 64)], write(9, 2, 1), 20);
        let more = (0..8).map(|i| write(70 + 2 * i, 1, 1));
        let many: Vec<_> = more.chain([write(0, 1, 64)]).collect();
        let leaf = (many.clone(), write(9, 2, 1), 20);
        let large = (vec![write(0, 1, 32)], write(0, 2, 32), 144);
        let large_leaf = (many, write(9, 2, 32), 144);
        for (work, op, limit) in [whole, split, leaf, large, large_leaf] {
            let mut acts = vec![make.clone(), Act::Open(2)];
            acts.extend(work);
            let cut = prepared(&cut, &ctx, mode, &acts);
            let tape = session(&cut, &ctx, mode, SLOTS, &[Act::Open(2), op]);
            let trees = [0, 1].map(|i| tape.points[i].state.inodes[&2].tree.is_some());
            let what = match trees {
                [false, false] => "items in the inode",
                [false, true] => "items move to a leaf",
                _ => "items in a leaf",
            };
            let is = |size: &str| format!("{size} ({what})");
            if limit == 144 {
                assert!(row(
                    &is("128 KiB overwrite and sync"),
                    mode,
                    &tape,
                    144,
                    [2, 1]
                ));
                continue;
            }
            assert!(row(
                &is("4 KiB overwrite and fsync"),
                mode,
                &tape,
                20,
                [2, 1]
            ));
            let met = row(
                &is("4 KiB overwrite and fdatasync"),
                mode,
                &tape,
                16,
                [2, 1],
            );
            assert_eq!(met, !trees[1]);
        }
        // One inode leaf, or two.
        for files in [1, 40] {
            let name = |i: u64| format!("f{i}").into_bytes();
            let acts: Vec<_> = (0..files)
                .map(|i| Act::Name(Op::Create(1, name(i))))
                .collect();
            let cut = prepared(&cut, &ctx, mode, &acts);
            let op = Op::Rename(1, name(files - 1), 1, b"new".to_vec(), true);
            let tape = session(&cut, &ctx, mode, SLOTS, &[Act::Name(op)]);
            assert_eq!(tape.points[1].state.inode_root.1 > 0, files > 1);
            let what = format!("rename in one directory ({files} files)");
            assert!(row(&what, mode, &tape, 16, [1, 1]));
        }
    }
}

fn workload(what: &str, mode: Mode, tape: &Tape) {
    guard(tape);
    let all = commits(tape);
    let n = all.len() as f64;
    let sum = |f: &dyn Fn(&(Sync, Sync)) -> u64| all.iter().map(f).sum::<u64>();
    let most = |f: &dyn Fn(&(Sync, Sync)) -> u64| all.iter().map(f).max().unwrap();
    let checkpoints = all.iter().filter(|c| c.1.flushes > 0).count();
    // Four tail blocks in a checkpoint. The rest are homes and summaries.
    let homes = sum(&|c| c.1.blocks) - 4 * checkpoints as u64;
    // What a restart costs right after the last commit.
    let next = session(&tape.end(), &tape.ctx, mode, SLOTS, &[]);
    let recovery = count(&next, 0..next.opened);
    let most_homes = most(&|c| c.1.blocks.saturating_sub(4));
    println!(
        "WORKLOAD,{what},{mode:?},commits={},KiB at sync={:.1} most={},flushes={:.2} most={},\
         checkpoints={checkpoints},their flushes={},homes and summaries={homes} ({:.2} each \
         commit, most in one={most_homes}),recovery: blocks={} flushes={}",
        all.len(),
        4.0 * sum(&|c| c.0.blocks) as f64 / n,
        4 * most(&|c| c.0.blocks),
        sum(&|c| c.0.flushes) as f64 / n,
        most(&|c| c.0.flushes),
        sum(&|c| c.1.flushes),
        homes as f64 / n,
        recovery.blocks,
        recovery.flushes
    );
}

/// 200 operations of a kind by default, `COST_ROUNDS=1000` for the measured runs.
#[test]
fn longer_workloads() {
    let given = std::env::var("COST_ROUNDS").ok();
    let rounds: u64 = given.map_or(200, |n| n.parse().unwrap());
    std::thread::scope(|s| {
        for mode in MODES {
            s.spawn(move || workloads(mode, rounds));
        }
    });
}

fn workloads(mode: Mode, rounds: u64) {
    let mut rng = Rng(0x2c60_5001);
    let (cut, ctx) = fresh(3_000, mode);
    let make = Act::Name(Op::Create(1, b"f".to_vec()));
    let file = prepared(&cut, &ctx, mode, &[make, Act::Open(2), write(0, 1, 128)]);
    let run = |what: &str, acts: Vec<Act>| {
        let start = if matches!(acts[0], Act::Open(_)) {
            &file
        } else {
            &cut
        };
        workload(what, mode, &session(start, &ctx, mode, SLOTS, &acts));
    };
    let mut acts = vec![Act::Open(2)];
    acts.extend((0..rounds).map(|i| write(rng.below(128), i as u8, 1)));
    run("4 KiB overwrites at random places", acts);
    let mut acts = vec![Act::Open(2)];
    acts.extend((0..rounds).map(|i| write(i % 128, i as u8, 1)));
    run("4 KiB overwrites in order", acts);
    let mut acts = vec![Act::Open(2)];
    acts.extend((0..rounds / 4).map(|i| write(32 * rng.below(4), i as u8, 32)));
    run("128 KiB overwrites", acts);
    let mut acts = vec![Act::Open(2)];
    acts.extend((0..rounds / 4).map(|i| write(128 + i, i as u8, 1)));
    run("4 KiB appends", acts);
    let name = |i: u64| format!("file {i}").into_bytes();
    let create = |i| Act::Name(Op::Create(1, name(i)));
    let rename = |i| {
        let new = format!("new {i}").into_bytes();
        Act::Name(Op::Rename(1, name(i), 1, new, true))
    };
    let half = rounds / 2;
    run("creates", (0..half).map(create).collect());
    let mut acts: Vec<_> = (0..half).map(create).collect();
    let made = prepared(&cut, &ctx, mode, &acts);
    acts = (0..half).map(rename).collect();
    workload("renames", mode, &session(&made, &ctx, mode, SLOTS, &acts));
    acts = (0..half)
        .map(|i| Act::Name(Op::Unlink(1, name(i))))
        .collect();
    workload(
        "unlinks of empty files",
        mode,
        &session(&made, &ctx, mode, SLOTS, &acts),
    );
}

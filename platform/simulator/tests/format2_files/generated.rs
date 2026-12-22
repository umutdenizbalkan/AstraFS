// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Generated operations against the block model.

use crate::{
    bench::{MODES, Mode, name_in, started, step, survives, with},
    model::{BLOCK, FileOp},
    rig::Rng,
    world::Op,
};
use astrafs_core::format2::{
    names::NameError,
    query::{FileError, OpenFile},
};

pub fn bytes(rng: &mut Rng, length: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(length + 8);
    while out.len() < length {
        out.extend(rng.next().to_le_bytes());
    }
    out.truncate(length);
    out
}

/// A random operation in the first `blocks` blocks of a file of `size` bytes.
pub fn random_op(rng: &mut Rng, blocks: u64, size: u64) -> FileOp {
    let mut at = rng.below(blocks * BLOCK);
    if rng.below(3) == 0 {
        at -= at % BLOCK;
    }
    let mut length = match rng.below(4) {
        0 => 1 + rng.below(3 * BLOCK),
        1 => BLOCK * (1 + rng.below(4)),
        2 => 1 + rng.below(20 * BLOCK),
        _ => BLOCK * (1 + rng.below(80)),
    };
    length = length.min(blocks * BLOCK - at);
    match rng.below(16) {
        0..=6 => FileOp::Write(at, bytes(rng, length as usize)),
        7..=8 => FileOp::Preallocate(at, length, rng.below(2) == 0),
        9..=10 => FileOp::Zero(at, length, rng.below(2) == 0),
        11..=13 => FileOp::Punch(at, length),
        14 => FileOp::Truncate(at),
        _ => FileOp::Truncate(size.saturating_sub(rng.below(3 * BLOCK))),
    }
}

/// Each operation in plans of its own, with a full check after every commit.
fn single(mode: Mode, blocks: u64, rounds: u64, seed: u64) {
    let (mut image, ctx) = started(1200, mode, 2);
    let mut rng = Rng(seed);
    let mut models = Default::default();
    let (mut chunks, mut trees, mut inline) = (0, 0, 0);
    for _ in 0..4 {
        let (state, next) = with(&image, &ctx, mode, |b| {
            b.models = core::mem::take(&mut models);
            let mut state = b.w.state();
            for _ in 0..rounds / 4 {
                let number = 2 + rng.below(2);
                let size = b.models.get(&number).map_or(0, |m| m.size);
                let op = random_op(&mut rng, blocks, size);
                let mut left = op.clone();
                loop {
                    let done = b
                        .chunk(number, &left)
                        .unwrap_or_else(|e| panic!("{op:?}: {e:?}"));
                    state = b.check(&state);
                    chunks += 1;
                    if done == left.length() {
                        break;
                    }
                    assert!(done > 0);
                    left = left.after(done);
                }
                match state.files[&number].tree_blocks {
                    0 => inline += 1,
                    _ => trees += 1,
                }
                if rng.below(9) == 0 {
                    b.w.checkpoint();
                }
            }
            models = core::mem::take(&mut b.models);
            state
        });
        image = survives(&next, &ctx, &state);
    }
    println!(
        "GENERATED,{mode:?},seed={seed:#x},file blocks={blocks},operations={rounds},\
         chunks={chunks},in a tree={trees},in the inode={inline}"
    );
    assert!(trees > 0 && inline > 0);
}

const fn rounds(full: u64) -> u64 {
    crate::world::sized(full)
}

#[test]
fn single_operations_plain() {
    single(MODES[0], 6, rounds(600), 0x3c01);
    single(MODES[0], 300, rounds(400), 0x3c02);
}

#[test]
fn single_operations_digests() {
    single(MODES[1], 12, rounds(600), 0x3c03);
    single(MODES[1], 300, rounds(400), 0x3c04);
}

#[test]
fn single_operations_data_check() {
    single(MODES[2], 12, rounds(600), 0x3c05);
    single(MODES[2], 300, rounds(400), 0x3c06);
}

/// Several operations on two files and on names in one plan. Reads inside the
/// plan see what it did. A third of the plans is dropped.
fn joined(mode: Mode, blocks: u64, rounds: u64, seed: u64) {
    let (image, ctx) = started(1600, mode, 2);
    let mut rng = Rng(seed);
    let (mut operations, mut most) = (0, 0);
    let (state, image) = with(&image, &ctx, mode, |b| {
        let mut state = b.w.state();
        let mut next = 0;
        for _ in 0..rounds {
            let drop = rng.below(3) == 0;
            let start = Rng(rng.next() | 1);
            let old = b.models.clone();
            b.w.clock += 1;
            let clock = b.w.clock;
            // The plan can be repeated after a checkpoint, so it starts afresh.
            let mut done = (old.clone(), 0);
            let result = b.plan(|files, plan, open| {
                let mut rng = Rng(start.0);
                let mut models = old.clone();
                let mut count = 0;
                for k in 0..1 + rng.below(6) {
                    let number = 2 + rng.below(2);
                    if rng.below(5) == 0 {
                        let name = format!("n{next}-{k}").into_bytes();
                        name_in(files, plan, &Op::Create(1, name), clock)?;
                    }
                    let model = models.entry(number).or_default();
                    let op = random_op(&mut rng, blocks, model.size);
                    let file = open
                        .entry(number)
                        .or_insert_with(|| OpenFile::new(crate::bench::id(number)));
                    let sequence = file.sequence();
                    let bytes = match step(files, plan, file, &op, clock) {
                        Ok(bytes) => bytes,
                        // The plan is full. What it has can be committed.
                        Err(FileError::Inode(NameError::Plan(error))) => {
                            let text = format!("{error:?}");
                            assert!(
                                text.contains("Images") || text.contains("Resource"),
                                "{text}"
                            );
                            assert!(!text.contains("Unfinished"));
                            break;
                        }
                        Err(error) => panic!("{op:?}: {error:?}"),
                    };
                    let before = model.changes;
                    model.apply(&op, bytes, plan.sequence());
                    let changed = model.changes != before;
                    assert_eq!(file.sequence() != sequence, changed, "{op:?}");
                    count += 1;
                    // The plan's own view.
                    let from = rng.below(blocks * BLOCK);
                    let mut out = vec![0xee; 30_000];
                    let n = files.read(Some(&*plan), file, from, &mut out)?;
                    assert!(out[..n] == model.bytes(from, 30_000), "{op:?} at {from}");
                }
                done = (models, count);
                if drop {
                    return Err(FileError::NotRegular);
                }
                Ok(())
            });
            next += 1;
            assert_eq!(result.is_err(), drop, "{result:?}");
            if !drop {
                b.models = done.0;
                operations += done.1;
                most = most.max(b.last.images);
            }
            state = b.check(&state);
        }
        state
    });
    survives(&image, &ctx, &state);
    println!(
        "JOINED,{mode:?},seed={seed:#x},plans={rounds},operations={operations},most images={most}"
    );
}

#[test]
fn several_operations_in_one_plan() {
    joined(MODES[0], 40, rounds(300), 0x3c11);
    joined(MODES[1], 60, rounds(300), 0x3c12);
    joined(MODES[2], 60, rounds(300), 0x3c13);
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Which form a mapping takes, and where items end: the capacity of the inode,
//! the 64-block items with digests, and the longest item.

use crate::{
    bench::{Bench, DIGESTS, MODES, Mode, PLAIN, clean, started, survives, with},
    generated::bytes,
    model::{BLOCK, FileOp},
    rig::Rng,
    world::open_with,
};
use astrafs_core::format2::{
    mapping::MAX_ITEM_BLOCKS,
    query::{Intent, Kind, OpenFile},
};
use astrafs_simulator::Simulator;

fn write(at: u64, blocks: usize) -> FileOp {
    FileOp::Write(at * BLOCK, bytes(&mut Rng(at + 1), blocks * 4096))
}

/// Logical block and length of each item, and the blocks of the tree.
fn form(mode: Mode, ops: &[FileOp]) -> (Vec<(u64, u32)>, u64) {
    let (image, ctx) = started(700, mode, 1);
    let (state, image) = with(&image, &ctx, mode, |b| {
        for op in ops {
            b.checked(2, op);
        }
        b.w.state()
    });
    survives(&image, &ctx, &state);
    let file = &state.files[&2];
    let items = file.items.iter().map(|i| (i.0, i.2)).collect();
    (items, file.tree_blocks)
}

/// 112 bytes hold two items without digests, or 9 blocks in one item and 4 in
/// two with them.
#[test]
fn the_inode_holds_what_fits() {
    for (ops, items, plain, digests) in [
        (vec![write(0, 9)], 1, 0, 0),
        (vec![write(0, 10)], 1, 0, 1),
        (vec![write(0, 2), write(10, 2)], 2, 0, 0),
        (vec![write(0, 1), write(10, 3)], 2, 0, 0),
        (vec![write(0, 1), write(10, 4)], 2, 0, 1),
        (vec![write(0, 1), write(3, 1), write(5, 1)], 3, 1, 1),
        // Unwritten items have no digests.
        (
            vec![FileOp::Preallocate(0, 300 * BLOCK, false), write(400, 4)],
            2,
            0,
            0,
        ),
        (
            vec![FileOp::Preallocate(0, 300 * BLOCK, false), write(0, 1)],
            2,
            0,
            0,
        ),
        // Three items, then two and one again.
        (
            vec![
                write(0, 3),
                write(10, 1),
                write(20, 1),
                FileOp::Truncate(BLOCK),
            ],
            1,
            0,
            0,
        ),
        (
            vec![write(0, 1), write(10, 1), write(20, 1), write(0, 21)],
            1,
            0,
            1,
        ),
    ] {
        for mode in MODES {
            let (found, blocks) = form(mode, &ops);
            let expected = if mode == PLAIN { plain } else { digests };
            assert_eq!((found.len(), blocks), (items, expected), "{mode:?} {ops:?}");
        }
    }
}

/// Written items with digests end after 64 blocks. A write that fills the gap
/// in one transaction joins up to that length and no further.
#[test]
fn items_with_digests_end_after_64_blocks() {
    let lengths =
        |mode, ops: &[FileOp]| -> Vec<_> { form(mode, ops).0.iter().map(|i| i.1).collect() };
    assert_eq!(lengths(PLAIN, &[write(0, 130)]), [130]);
    for blocks in [63, 64, 65, 127, 128, 129, 200] {
        let mut expected = vec![64; blocks / 64];
        expected.extend((blocks % 64 != 0).then_some((blocks % 64) as u32));
        assert_eq!(lengths(DIGESTS, &[write(0, blocks)]), expected);
    }
    // Unwritten items are not limited.
    let reserve = FileOp::Preallocate(0, 200 * BLOCK, false);
    assert_eq!(lengths(DIGESTS, core::slice::from_ref(&reserve)), [200]);
    // Converted from block 70 on: a new item every 64 blocks from there.
    let ops = [reserve, write(70, 100)];
    assert_eq!(lengths(DIGESTS, &ops), [70, 64, 36, 30]);
}

/// Two writes of one plan next to each other make one item, up to 64 blocks.
/// Those of two plans never do.
#[test]
fn neighbors_join_within_one_transaction() {
    for (first, second, joined) in [(30, 34, vec![64]), (30, 35, vec![30, 35]), (1, 1, vec![2])] {
        for together in [true, false] {
            let (image, ctx) = started(300, DIGESTS, 1);
            let (state, _) = with(&image, &ctx, DIGESTS, |b| {
                // A tree, so that no new leaf lies between the two.
                for at in [500, 510, 520] {
                    b.batch(2, &[write(at, 1)]);
                }
                let ops = [write(0, first), write(first as u64, second)];
                if together {
                    b.batch(2, &ops);
                } else {
                    ops.iter()
                        .for_each(|op| b.batch(2, core::slice::from_ref(op)));
                }
                b.w.state()
            });
            let items = state.files[&2].items.iter().filter(|i| i.0 < 500);
            let lengths: Vec<_> = items.map(|i| i.2).collect();
            if together {
                assert_eq!(lengths, joined);
            } else {
                assert_eq!(lengths, [first as u32, second as u32]);
            }
        }
    }
}

/// Unwritten blocks of one plan join into an item of exactly 2^21 blocks. The
/// next ones start another item, and a query still answers across the two. Then
/// the long item is split near its end.
#[test]
fn the_longest_item() {
    const MOST: u64 = MAX_ITEM_BLOCKS as u64;
    const RUN: u64 = 32_224;
    let (image, ctx) = clean(MOST + 600_000, PLAIN, 1);
    // Each bitmap block gives a run of its own.
    let mut sim = Simulator::reopen(image);
    open_with(&mut sim, &ctx, PLAIN.order, 100, |w| {
        let b = &mut Bench::new(w);
        let whole = MOST / RUN * RUN;
        let calls = b
            .plan(|files, plan, open| {
                let new = || OpenFile::new(crate::bench::id(2));
                let file = open.entry(2).or_insert_with(new);
                let mut calls = 0;
                for (mut at, end) in [(0, whole), (whole, MOST), (MOST, MOST + 7)] {
                    while at < end {
                        let length = (end - at) * BLOCK;
                        let left = FileOp::Preallocate(at * BLOCK, length, false);
                        at += crate::bench::step(files, plan, file, &left, 5)? / BLOCK;
                        calls += 1;
                    }
                }
                Ok(calls)
            })
            .unwrap();
        // The first range needs more bitmap blocks than one chunk may change.
        assert_eq!(calls, 4);
        let lengths = |b: &mut Bench<'_, '_, '_, '_, Simulator>| -> Vec<_> {
            let state = b.w.state();
            let items = state.files[&2].items.iter();
            items.map(|i| (i.0, u64::from(i.2))).collect()
        };
        assert_eq!(lengths(b), [(0, MOST), (MOST, 7)]);
        let answer = b.map(2, 5 * BLOCK, 1, Intent::Read).unwrap();
        assert_eq!((answer.kind, answer.offset), (Kind::Unwritten, 0));
        assert_eq!(answer.length, (MOST + 7) * BLOCK);
        b.plan(|files, plan, open| {
            let file = open.get_mut(&2).unwrap();
            for op in [write(MOST - 1, 2), FileOp::Punch(BLOCK, BLOCK)] {
                assert_eq!(crate::bench::step(files, plan, file, &op, 6)?, op.length());
            }
            Ok(())
        })
        .unwrap();
        // The two written blocks have come from two items and are alike now.
        let parts = [(0, 1), (2, MOST - 3), (MOST - 1, 2), (MOST + 1, 6)];
        assert_eq!(lengths(b), parts);
        let end = b.read(2, (MOST - 2) * BLOCK, 5 * 4096).unwrap();
        assert!(end[..4096].iter().chain(&end[3 * 4096..]).all(|b| *b == 0));
        assert!(end[4096..3 * 4096] == bytes(&mut Rng(MOST), 8192));
    });
}

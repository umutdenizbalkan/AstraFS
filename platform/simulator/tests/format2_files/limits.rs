// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The budget of one chunk with the worst mappings and the worst free space, and
//! what a nearly full group still does.

use crate::{
    bench::{DIGESTS, MODES, Mode, PLAIN, clean, started, with},
    generated::bytes,
    graft::{Ext, Shape, deeper, graft, stacked},
    grove::seal,
    model::{BLOCK, FileOp},
    rig::{Rng, peek, store},
};
use astrafs_core::format2::{
    alloc::PlanError,
    anchor::Anchor,
    envelope::Generation,
    files::{CHUNK_BITMAPS, CHUNK_LEAVES},
    free::{Bitmap, Summary},
    names::NameError,
    query::FileError,
};
use astrafs_simulator::{Image, Simulator};

const BITS: u64 = 32_224;

/// Mark blocks as used until one in `step` is free, and keep no reserve. No file
/// names them.
fn scarce(image: &Image, ctx: &astrafs_core::format2::Context, step: u64) -> Image {
    let g = ctx.group;
    let mut blocks = Vec::new();
    let mut entries = Vec::new();
    for k in 0..g.bitmap_blocks() {
        let home = g.bitmap_start() + k;
        let mut page = peek(image, home);
        for i in (0..BITS).filter(|i| i % step != 0) {
            page[64 + (i / 8) as usize] |= 1 << (i % 8);
        }
        seal(&mut page);
        let bitmap = Bitmap::decode(&page, home, Generation::AtMost(u64::MAX), ctx);
        entries.push(bitmap.unwrap().summary());
        blocks.push((home, page));
    }
    for (j, values) in (0..).zip(entries.chunks(1007)) {
        let mut page = [0; 4096];
        Summary::encode(j, values, 1, ctx, &mut page).unwrap();
        blocks.push((g.summary_start() + j, page));
    }
    let old = Anchor::decode(&peek(image, g.start()), Generation::AtMost(u64::MAX), ctx);
    let anchor = Anchor {
        reserve_blocks: 0,
        ..old.unwrap()
    };
    let mut page = [0; 4096];
    anchor.encode(1, ctx, &mut page).unwrap();
    blocks.push((g.start(), page));
    store(image, &blocks)
}

/// Leaves of `per_leaf` one-block items, each in a bitmap block of its own.
fn scattered(
    first: u64,
    bitmaps: u64,
    leaves: u64,
    per_leaf: u64,
    gap: u64,
    written: bool,
) -> Vec<Shape> {
    (0..leaves)
        .map(|i| {
            let items = (0..per_leaf).map(|j| -> Ext {
                let n = i * per_leaf + j;
                let block = first + BITS * (n % bitmaps) + 2 * (n / bitmaps) + 1;
                (n * (1 + gap), block, 1, written)
            });
            Shape::Leaf(i * per_leaf * (1 + gap), items.collect())
        })
        .collect()
}

/// No chunk goes past 98 images, 32 mapping leaves and 48 bitmap blocks, with
/// every old block in a bitmap block of its own, every new one alone too, and
/// trees of any height. Each chunk goes on for at least one block.
#[test]
fn chunks_stay_within_their_budget() {
    const BITMAPS: u64 = 60;
    for mode in [PLAIN, DIGESTS] {
        let (image, ctx) = clean(BITMAPS * BITS + 9000, mode, 1);
        let g = ctx.group;
        let first = g.start() + BITS;
        let mut most = crate::bench::Most::default();
        for (what, leaves, per_leaf, gap, written, up) in [
            ("copy-on-write, two items a leaf", 60, 2, 0, true, 0),
            ("copy-on-write, height 8", 60, 2, 0, true, 5),
            ("copy-on-write, dense", 8, 70, 0, true, 0),
            ("conversion and holes, dense", 8, 90, 1, false, 0),
            ("conversion and holes, height 8", 8, 90, 1, false, 5),
            ("copy-on-write and holes", 60, 3, 1, true, 2),
        ] {
            let leaves = scattered(first, BITMAPS - 2, leaves, per_leaf, gap, written);
            let tall = leaves.into_iter().map(|l| deeper(l, up)).collect();
            let shape = stacked(tall, 40);
            let Shape::Node(_, all) = &shape else {
                panic!()
            };
            assert!(!all.is_empty());
            let image = graft(&image, &ctx, 2, 5000 * BLOCK, &shape, g.end() - 1);
            for (space, image) in [
                ("free", image.clone()),
                ("scarce", scarce(&image, &ctx, 9001)),
            ] {
                let mut sim = Simulator::reopen(image);
                crate::bench::with_device(&mut sim, &ctx, mode, |b| {
                    b.w.sheets = crate::desk::Sheets::new(250, 256);
                    let ops = [
                        FileOp::Write(3, vec![5; 100 * 4096]),
                        FileOp::Zero(0, 100 * BLOCK, true),
                        FileOp::Punch(0, 150 * BLOCK),
                    ];
                    for op in ops {
                        let mut left = op.clone();
                        let mut chunks = 0;
                        let mut own = crate::bench::Most::default();
                        while left.length() > 0 {
                            let done = b.chunk(2, &left).unwrap();
                            assert!(done > 0);
                            left = left.after(done);
                            chunks += 1;
                            let l = b.last;
                            assert!(l.images <= 98, "{what}: {l:?}");
                            assert!(l.leaves <= CHUNK_LEAVES, "{what}: {l:?}");
                            assert!(l.bitmaps <= CHUNK_BITMAPS, "{what}: {l:?}");
                            for (a, b) in [
                                (&mut own.images, l.images),
                                (&mut own.leaves, l.leaves),
                                (&mut own.bitmaps, l.bitmaps),
                            ] {
                                *a = (*a).max(b);
                            }
                        }
                        let op = match op {
                            FileOp::Write(..) => "write",
                            FileOp::Zero(..) => "zero",
                            _ => "punch",
                        };
                        println!(
                            "BUDGET,{mode:?},{what},{space},{op},chunks={chunks},images={},\
                             leaves={},bitmaps={}",
                            own.images, own.leaves, own.bitmaps
                        );
                        most.images = most.images.max(own.images);
                        most.leaves = most.leaves.max(own.leaves);
                        most.bitmaps = most.bitmaps.max(own.bitmaps);
                    }
                    // All of the range is a hole now.
                    assert!(b.read(2, 0, 4096 * 150).unwrap().iter().all(|b| *b == 0));
                    assert_eq!(b.w.last.walks.data_reads, 0);
                });
            }
        }
        println!("BUDGET,{mode:?},most,{most:?}");
        // The limits are close, or the shapes above are too kind.
        assert!(most.leaves >= 28 && most.bitmaps >= 40, "{most:?}");
    }
}

/// Fill a group with fresh blocks, then see what overwrites, tree growth and
/// deletion still get from the reserve.
fn nearly_full(dynamic: u64, mode: Mode) {
    let (image, ctx) = started(dynamic, mode, 1);
    with(&image, &ctx, mode, |b| {
        let space = |b: &mut crate::bench::Bench<'_, '_, '_, '_, Simulator>| {
            let used = b.w.state().used.len() as u64;
            ctx.group.end() - ctx.group.data_start() - used
        };
        let empty = space(b);
        // One block in two, so that the tree grows as well.
        let mut at = 0;
        let refusal = loop {
            match b.chunk(2, &FileOp::Write(2 * at * BLOCK, vec![7; 4096])) {
                Ok(_) => at += 1,
                Err(FileError::Inode(NameError::Plan(PlanError::NoSpace {
                    withheld,
                    free,
                    ..
                }))) => break (withheld, free),
                Err(error) => panic!("{error:?}"),
            }
        };
        let left = space(b);
        assert_eq!(refusal.1, left);
        // Overwrites go on. Their old blocks come back with a checkpoint.
        let mut rng = Rng(3);
        let mut most_new = 0;
        for _ in 0..200 {
            let block = 2 * rng.below(at);
            b.chunk(2, &FileOp::Write(block * BLOCK + 9, vec![8; 100]))
                .unwrap();
            most_new = most_new.max(b.w.last.allocated);
        }
        assert_eq!(space(b), left);
        // Zeroing and holes too. Everything can be deleted.
        b.chunk(2, &FileOp::Zero(0, 4096, true)).unwrap();
        b.chunk(2, &FileOp::Punch(4 * BLOCK, 3)).unwrap();
        b.learn(2);
        b.checked(2, &FileOp::Write(8 * BLOCK + 9, bytes(&mut rng, 3000)));
        b.run(2, &FileOp::Punch(0, 1 << 40)).unwrap();
        b.run(2, &FileOp::Truncate(0)).unwrap();
        assert_eq!(space(b), empty);
        println!(
            "NEAR FULL,{mode:?},space={empty},file blocks={at},left={left},withheld={},\
             overwrites=200,most new blocks of one={most_new}",
            refusal.0
        );
    });
}

#[test]
fn a_nearly_full_group_overwrites_and_deletes() {
    for mode in MODES {
        for dynamic in [700, 1300] {
            nearly_full(dynamic, mode);
        }
    }
}

/// The last run is shorter than asked for. A write takes what there is, and a
/// preallocation as well.
#[test]
fn short_runs_end_a_chunk_early() {
    let (image, ctx) = started(1200, PLAIN, 1);
    with(&image, &ctx, PLAIN, |b| {
        let mut done = 0;
        let all = FileOp::Preallocate(0, 5000 * BLOCK, false);
        let mut left = all;
        let error = loop {
            match b.chunk(2, &left) {
                Ok(n) => {
                    done += n;
                    left = left.after(n);
                }
                Err(error) => break error,
            }
        };
        assert!(matches!(
            error,
            FileError::Inode(NameError::Plan(PlanError::NoSpace { .. }))
        ));
        assert_eq!(b.models[&2].size, done);
        let state = b.w.state();
        assert_eq!(state.files[&2].cells.len() as u64 * BLOCK, done);
        println!("SHORT,blocks={}", done / BLOCK);
        assert!(done > 0);
    });
}

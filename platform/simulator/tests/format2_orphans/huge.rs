// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Test G of the requirements: a sparse file of more than 4 GiB on a group of more
//! than 4 GiB. The same tests run on a 32-bit target.

use crate::{
    bench::{JUNK, MODES, clean, survives},
    generated::bytes,
    graft::{Ext, Shape, graft, stacked},
    lab::{lab, restart_and_finish, unlink},
    model::{BLOCK, FileOp},
    rig::{Rng, store},
    world::state_of,
};
use astrafs_core::format2::{inode::MAX_SIZE, reclaim::Reclaimed};
use astrafs_simulator::Image;

const BITS: u64 = 32_224;
/// 4 GiB in blocks.
const FOUR: u64 = 1 << 20;

/// Fragments around these logical blocks, in ascending order: how many, and whether
/// the blocks lie above 4 GiB of the device.
const PLACES: [(u64, u64); 6] = [
    (0, 200),
    (FOUR - 330, 160),
    (FOUR + 40, 300),
    (FOUR * 9, 200),
    ((1 << 40) + 7, 200),
    (MAX_SIZE / BLOCK - 500, 200),
];

#[test]
fn a_sparse_file_beyond_four_gib() {
    for mode in MODES {
        let (image, ctx) = clean(36 * BITS, mode, 1);
        let g = ctx.group;
        assert!(g.end() > FOUR + 10_000);
        // Two runs of blocks, below and above 4 GiB, by turns.
        let mut next = [g.start() + 1_000, FOUR + 5_000];
        let mut items: Vec<Ext> = Vec::new();
        for (n, (start, count)) in PLACES.into_iter().enumerate() {
            for i in 0..count {
                let side = (i as usize + n) % 2;
                let blocks = 1 + u32::from(i % 7 == 0);
                items.push((start + 2 * i, next[side], blocks, i % 4 != 1));
                next[side] += u64::from(blocks) + i % 2;
            }
            // Over the border in one item.
            if start < FOUR && start > 0 {
                items.push((FOUR - 2, next[0], 4, true));
                next[0] += 4;
            }
        }
        let junk: Vec<_> = items
            .iter()
            .flat_map(|e| e.1..e.1 + u64::from(e.2))
            .map(|b| (b, [JUNK; 4096]))
            .collect();
        let image = store(&image, &junk);
        let leaves = items.chunks(9).map(|c| Shape::Leaf(c[0].0, c.to_vec()));
        let shape = stacked(leaves.collect(), 50);
        let image = graft(&image, &ctx, 2, MAX_SIZE, &shape, g.end() - 1);

        // Into the item that crosses the border, one block below it.
        let size = FOUR * BLOCK - BLOCK - 100;
        let (old, mut image) = lab(&image, &ctx, mode, |l| {
            l.b.learn(2);
            l.open(2);
            let before = l.state();
            assert_eq!(l.chunk(2, &FileOp::Truncate(size)), Ok(1));
            l.check(&before);
            before
        });
        let mut parts = 1;
        while !crate::world::recovered(&image, &ctx).0.orphans.is_empty() {
            (_, image) = lab(&image, &ctx, mode, |l| l.checked());
            parts += 1;
        }
        let run = |ends: bool| {
            lab(&image, &ctx, mode, |l| {
                l.b.learn(2);
                l.open(2);
                let before = l.state();
                // What stays is as it was, block by block.
                let kept = old.files[&2].cells.range(..FOUR - 1);
                assert!(before.files[&2].cells.iter().eq(kept));
                l.run(2, &FileOp::Truncate(MAX_SIZE));
                let before = l.check(&before);
                for at in [
                    size,
                    FOUR * BLOCK,
                    9 * FOUR * BLOCK,
                    1 << 52,
                    MAX_SIZE - 9_000,
                ] {
                    let zeros = l.read(2, 0, at, 9_000).unwrap();
                    assert!(
                        zeros.len() == 9_000 && zeros.iter().all(|b| *b == 0),
                        "{at}"
                    );
                }
                for (i, at) in [FOUR - 1, FOUR, FOUR + 3, 9 * FOUR].into_iter().enumerate() {
                    let data = bytes(&mut Rng(i as u64 + 1), 6_000);
                    l.run(2, &FileOp::Write(at * BLOCK - 77, data));
                }
                let before = l.check(&before);
                l.name(&unlink("file0")).unwrap();
                l.run(2, &FileOp::Write(MAX_SIZE - 5_000, vec![5; 5_000]));
                let state = l.check(&before);
                if ends {
                    l.close(2);
                    l.finish_checked();
                    let end = l.state();
                    assert_eq!((end.inodes.len(), end.used.len()), (1, 1));
                    return end;
                }
                state
            })
        };
        let (end, done) = run(true);
        survives(&done, &ctx, &end);
        // The same after a restart instead of the last close, and with a power loss
        // after each part.
        let mut open: Image = run(false).1;
        let mut finals = 0;
        while !crate::world::recovered(&open, &ctx).0.orphans.is_empty() {
            (_, open) = lab(&open, &ctx, mode, |l| {
                assert!(l.checked() != Reclaimed::Idle);
            });
            finals += 1;
        }
        let (state, steps, _) = restart_and_finish(&open, &ctx, mode);
        assert!(steps == 0 && state == end);
        assert!(state_of(&open, &ctx).inodes.contains_key(&1));
        println!("HUGE,{mode:?},parts of the truncate={parts},parts of the removal={finals}");
        assert!(parts >= 4 && finals >= 2);
    }
}

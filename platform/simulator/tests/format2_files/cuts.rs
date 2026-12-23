// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Items that go on behind the first key of the next leaf, at the end of a
//! long chunk. Cutting one changes three leaves and not two.

use crate::{
    bench::{Mode, clean, id, step, survives, with},
    bounds::{snapshot, swept, touched},
    desk::Sheets,
    evidence::write,
    graft::{Shape, deeper, graft, stacked},
    model::{BLOCK, FileOp},
};
use astrafs_core::format2::{Context, query::OpenFile};
use astrafs_simulator::Image;

/// `before` leaves with one block each, a leaf with three blocks from
/// `before` on, and one with the key `before + 1` that starts two blocks later
/// and has `next` items. 91 fill it. The root is above `up` more levels.
pub fn row(mode: Mode, before: u64, next: u64, up: usize) -> (Image, Context) {
    let (image, ctx) = clean(1500, mode, 1);
    let first = ctx.group.data_start() + 100;
    let mut leaves: Vec<_> = (0..before)
        .map(|i| Shape::Leaf(i, vec![(i, first + 2 * i, 1, true)]))
        .collect();
    leaves.push(Shape::Leaf(before, vec![(before, first + 200, 3, true)]));
    let items = (0..next).map(|j| (before + 3 + 2 * j, first + 300 + 2 * j, 1, false));
    leaves.push(Shape::Leaf(before + 1, items.collect()));
    let tall = leaves.into_iter().map(|l| deeper(l, up)).collect();
    let top = ctx.group.end() - 1;
    let image = graft(&image, &ctx, 2, 400 * BLOCK, &stacked(tall, 40), top);
    (image, ctx)
}

/// One case. Returns the counts of the first chunk, from the blocks.
fn cut_at_the_end(
    mode: Mode,
    (before, next, up): (u64, u64, usize),
    op: &FileOp,
    staged: bool,
) -> (usize, usize, usize) {
    let what = format!("{mode:?},before={before},next={next},up={up},staged={staged}");
    let (image, ctx) = row(mode, before, next, up);
    // Both leaves are images of the plan already, and as full as before.
    let last = before + 3 + 2 * (next - 1);
    let earlier = [
        FileOp::Punch(last * BLOCK, BLOCK),
        FileOp::Preallocate(last * BLOCK, BLOCK, true),
        write(before, 1),
    ];
    let earlier = if staged { &earlier[..2] } else { &[] };
    let (first, end) = with(&image, &ctx, mode, |b| {
        b.learn(2);
        b.w.sheets = Sheets::new(250, 256);
        let mut state = b.w.state();
        let mut counts = Vec::new();
        let mut left = op.clone();
        let mut own = earlier;
        loop {
            let old = snapshot(b);
            let (done, sequence, count) = b
                .plan(|files, plan, open| {
                    let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                    for op in own {
                        assert_eq!(step(files, plan, file, op, 7)?, op.length());
                    }
                    let done = step(files, plan, file, &left, 7)?;
                    Ok((done, plan.sequence(), plan.touched()))
                })
                .unwrap();
            let model = b.models.get_mut(&2).unwrap();
            for op in own {
                model.apply(op, op.length(), sequence);
            }
            model.apply(&left, done, sequence);
            own = &[];
            let (leaves, bitmaps) = touched(&old, &snapshot(b));
            println!(
                "CUT,{what},done={},plan={count:?},blocks=({leaves},{bitmaps})",
                done / BLOCK
            );
            counts.push((count.0, count.1.max(leaves), count.2.max(bitmaps)));
            state = b.check(&state);
            if done == left.length() {
                break;
            }
            assert!(done > 0, "{what}: no progress");
            left = left.after(done);
        }
        for (images, leaves, bitmaps) in &counts {
            assert!(
                *images <= 98 && *leaves <= 32 && *bitmaps <= 48,
                "{what}: {counts:?}"
            );
        }
        assert!(counts.len() <= 3, "{what}: {counts:?}");
        (counts[0], state)
    });
    // From the log, and from the homes after a checkpoint.
    let image = survives(&end, &ctx, &first.1);
    let ((), image) = with(&image, &ctx, mode, |b| {
        b.w.checkpoint();
    });
    survives(&image, &ctx, &first.1);
    first.0
}

/// The reported case: 30 leaves go, and then an item has to be cut whose next
/// leaf is full. That would make 33 leaves in one chunk.
#[test]
fn a_cut_behind_many_leaves_stays_in_the_budget() {
    for mode in swept().iter().copied() {
        for up in [0, 3, 6] {
            for before in [0, 1, 28, 29, 30, 31] {
                for next in [40, 91] {
                    for staged in [false, true] {
                        let op = FileOp::Punch(0, (before + 2) * BLOCK);
                        cut_at_the_end(mode, (before, next, up), &op, staged);
                    }
                }
            }
        }
    }
}

/// The same for the other changes of a range.
#[test]
fn other_changes_cut_within_the_budget() {
    for mode in swept().iter().copied() {
        for before in [28, 29, 30, 31] {
            let length = (before + 2) * BLOCK;
            for op in [
                FileOp::Zero(0, length, true),
                FileOp::Write(0, vec![7; length as usize]),
            ] {
                for next in [40, 91] {
                    cut_at_the_end(mode, (before, next, 0), &op, false);
                }
            }
        }
    }
}

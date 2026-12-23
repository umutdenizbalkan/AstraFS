// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A punch over an item that passes the end of its leaf's keys and the end of a
//! bitmap block. One step frees blocks of one bitmap block, so it can stop inside
//! the item although the call asks for all of it. What stays behind the stop has
//! to lie in the leaf that its key belongs to.

use crate::{
    bench::{Bench, MODES, Mode, Tools, clean, id, step, survives, with},
    bounds::{snapshot, swept, touched},
    evidence::{claim_at, mapping_of, write},
    graft::{Shape, deeper, graft, stacked},
    model::{BLOCK, FileOp},
    prefixes::{Alone, Seen, WIDE, compare},
    rig::Heap,
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        alloc::Plan,
        mapping::{Item, State as ItemState},
        query::{FileError, Intent, OpenFile},
        tree::{Cursor, Extents, FileMap, extent_root},
    },
};
use astrafs_simulator::{Image, SimError, Simulator};
use std::{
    ops::Range,
    panic::{AssertUnwindSafe, catch_unwind},
};

const BITS: u64 = 32_224;
/// Where the crossing item starts.
const AT: u64 = 40;

#[derive(Clone, Copy, Debug)]
struct Case {
    /// Blocks of the item, and how many of them lie before the boundary.
    blocks: u32,
    clip: u64,
    /// The key of the right leaf.
    high: u64,
    written: bool,
    /// Levels with one child above each leaf.
    up: usize,
}

/// 41 items in the left leaf, the last of them the crossing one, and 40 in the
/// right leaf behind it. Neither is sparse without the crossing item, so
/// no merge hides where a rest was put.
fn grafted(mode: Mode, c: Case) -> (Image, Context) {
    let (image, ctx) = clean(BITS, mode, 1);
    let g = ctx.group;
    let (first, bound) = (g.data_start() + 100, g.start() + BITS);
    let small = |i: u64| (first + 2 * i, 1, c.written);
    let mut left: Vec<_> = (0..AT).map(|i| (i, small(i).0, 1, c.written)).collect();
    left.push((AT, bound - c.clip, c.blocks, c.written));
    let from = AT + u64::from(c.blocks);
    let right = (0..40).map(|i| (from + 2 * i, small(AT + 5 + i).0, 1, c.written));
    let leaves = [Shape::Leaf(0, left), Shape::Leaf(c.high, right.collect())];
    let shape = stacked(leaves.into_iter().map(|l| deeper(l, c.up)).collect(), 40);
    (
        graft(&image, &ctx, 2, 140 * BLOCK, &shape, first + 400),
        ctx,
    )
}

/// Let a commit put both leaves into the ring.
fn pin(image: &Image, ctx: &Context, mode: Mode) -> Image {
    let ((), image) = with(image, ctx, mode, |b| {
        b.learn(2);
        b.batch(2, &[write(0, 1), write(AT + 25, 1)]);
    });
    image
}

/// Seek each block, alone and with all that follows, and compare with the cells
/// that the independent reader found.
fn walks(b: &mut Bench<'_, '_, '_, '_, Simulator>) {
    let state = b.w.state();
    let cells = &state.files[&2].cells;
    let mut view = b.w.view();
    let (record, items) = mapping_of(&mut view, 2);
    let mut seen = 0;
    for (item, _) in &items {
        for j in 0..u64::from(item.blocks) {
            assert_eq!(cells[&(item.logical + j)].physical, item.physical + j);
            seen += 1;
        }
    }
    assert_eq!(seen, cells.len());
    let FileMap::Tree(root) = extent_root(&record).unwrap() else {
        return;
    };
    for at in 0..130 {
        let mut pages = [[0; 4096]; 8];
        let mut cursor = Cursor::<Extents>::seek(&view, &root, at, &mut pages).unwrap();
        let next = cursor.next(&mut view).unwrap().map(|i| *i.item());
        // The first item that ends behind the key.
        let own = items.iter().map(|i| i.0).find(|i| i.end() > at);
        let behind = items.iter().map(|i| i.0).find(|i| i.logical >= at);
        assert!(next == own || next == behind, "seek {at}: {next:?}");
    }
}

/// What the first chunk does: its result, that of its commit, and whether the
/// group is sound afterwards and after a recovery.
fn first_chunk(
    image: &Image,
    ctx: &Context,
    mode: Mode,
    op: &FileOp,
) -> (Option<u64>, Option<FileError<SimError>>, bool) {
    let mut done = None;
    let mut commit = None;
    let sound = catch_unwind(AssertUnwindSafe(|| {
        let (state, image) = with(image, ctx, mode, |b| {
            let result = b.plan(|files, plan, open| {
                let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                done = Some(step(files, plan, file, op, 9)?);
                Ok(())
            });
            commit = result.err();
            b.w.state()
        });
        survives(&image, ctx, &state);
    }));
    (done, commit, sound.is_ok())
}

/// The whole call, chunk by chunk, against the model and the independent reader:
/// from the log, after a checkpoint and after a recovery of each.
fn whole(image: &Image, ctx: &Context, mode: Mode, op: &FileOp) -> usize {
    let mut image = image.clone();
    let mut left = op.clone();
    for chunks in 1.. {
        let ((state, done), end) = with(&image, ctx, mode, |b| {
            b.learn(2);
            let before = b.w.state();
            let old = snapshot(b);
            let done = b.chunk(2, &left).unwrap();
            let (leaves, bitmaps) = touched(&old, &snapshot(b));
            assert!(leaves <= 3 && bitmaps <= 48);
            let state = b.check_state(&before);
            b.check_map(2, true, Intent::Write);
            walks(b);
            (state, done)
        });
        survives(&end, ctx, &state);
        let ((), rest) = with(&end, ctx, mode, |b| {
            b.w.checkpoint();
            b.learn(2);
            b.check_reads(2);
            b.check_map(2, true, Intent::Report);
            b.check_map(2, true, Intent::Read);
        });
        image = survives(&rest, ctx, &state);
        if done == left.length() {
            return chunks;
        }
        assert!(done > 0);
        left = left.after(done);
    }
    0
}

fn cases() -> Vec<Case> {
    let mut all = Vec::new();
    for (blocks, high) in [(3, 41), (3, 42), (5, 42), (5, 44)] {
        for clip in 1..=u64::from(blocks) {
            all.push(Case {
                blocks,
                clip,
                high,
                written: true,
                up: 0,
            });
        }
    }
    all
}

/// Every combination of a boundary, a separator and a start, from the homes and
/// from the log.
fn sweep(written: bool, up: usize) {
    let mut wrong = 0;
    let mut count = 0;
    let mut short = 0;
    for mode in swept().iter().copied() {
        // High trees and builds without optimization are slow.
        let slow = cfg!(debug_assertions);
        let wanted = |c: &Case| match up {
            0 => !slow || c.blocks == 3,
            _ => c.blocks == 3 && (!slow || c.high == 41),
        };
        for case in cases().into_iter().filter(wanted) {
            let case = Case {
                written,
                up,
                ..case
            };
            let (home, ctx) = grafted(mode, case);
            let end = AT + u64::from(case.blocks);
            for (pinned, image) in [(false, home.clone()), (true, pin(&home, &ctx, mode))] {
                // At the start of the item and behind earlier progress, then
                // inside it, and with other ends.
                let first = [(AT, end), (AT - 4, end)];
                let more = [
                    (AT + 1, end),
                    (AT + 2, end),
                    (AT, end - 1),
                    (AT - 4, end + 3),
                ];
                let more = more.iter().filter(|_| !pinned);
                for &(a, b) in first.iter().chain(more) {
                    let op = FileOp::Punch(a * BLOCK, (b - a) * BLOCK);
                    let all = AssertUnwindSafe(|| whole(&image, &ctx, mode, &op));
                    let chunks = catch_unwind(all).ok();
                    count += 1;
                    short += usize::from(chunks.is_some_and(|c| c > 1));
                    if chunks.is_none() {
                        // Once more, for what the first call does.
                        let (done, commit, sound) = first_chunk(&image, &ctx, mode, &op);
                        wrong += 1;
                        println!(
                            "CLIP,{mode:?},{case:?},pinned={pinned},punch={a}..{b},\
                             done={:?},commit={commit:?},sound={sound}",
                            done.map(|d| d / BLOCK)
                        );
                    }
                }
            }
        }
    }
    println!("CLIPS,written={written},up={up},cases={count},short={short},wrong={wrong}");
    assert_eq!(wrong, 0);
    assert!(short > 0);
}

#[test]
fn clipped_punches_of_written_items() {
    sweep(true, 0);
}

#[test]
fn clipped_punches_of_unwritten_items() {
    sweep(false, 0);
}

#[test]
fn clipped_punches_of_written_items_in_high_trees() {
    sweep(true, 5);
}

#[test]
fn clipped_punches_of_unwritten_items_in_high_trees() {
    sweep(false, 5);
}

fn reported(mode: Mode) -> (Image, Context) {
    let case = Case {
        blocks: 3,
        clip: 1,
        high: 41,
        written: true,
        up: 0,
    };
    grafted(mode, case)
}

/// The reported file, in every mode. One call does all of it: a step that cuts the
/// item and one for each side of the boundary.
#[test]
fn the_reported_punch_takes_one_call() {
    for mode in MODES {
        let (image, ctx) = reported(mode);
        let op = FileOp::Punch(AT * BLOCK, 3 * BLOCK);
        let first = first_chunk(&image, &ctx, mode, &op);
        println!("CLIP REPORTED,{mode:?},{first:?}");
        assert!(first.1.is_none() && first.2, "{first:?}");
        assert_eq!(first.0, Some(3 * BLOCK));
        assert_eq!(whole(&image, &ctx, mode, &op), 1);
    }
}

/// The item of file 2 that covers block `at`, with its digests.
fn covering(
    files: &mut Tools<'_, '_, '_, '_, Simulator>,
    plan: &Plan<'_, Heap>,
    at: u64,
) -> (Item, Vec<u64>) {
    let mut view = plan.view(files.device, files.writer).unwrap();
    let items = mapping_of(&mut view, 2).1;
    let mut found = items.into_iter();
    found
        .find(|i| (i.0.logical..i.0.end()).contains(&at))
        .unwrap()
}

/// The leaf to which the keys in the root send block `at`, read from the blocks of the
/// plan: its address, its lowest key and the first one behind it, and its own keys.
fn leaf_for(
    files: &mut Tools<'_, '_, '_, '_, Simulator>,
    plan: &Plan<'_, Heap>,
    at: u64,
) -> (u64, Range<u64>, Vec<u64>) {
    let mut view = plan.view(files.device, files.writer).unwrap();
    let record = mapping_of(&mut view, 2).0;
    let FileMap::Tree(root) = extent_root(&record).unwrap() else {
        panic!("no tree");
    };
    assert_eq!(root.level(), 1);
    let mut pages = [[0; 4096]; 2];
    let mut cursor = Cursor::<Extents>::seek(&view, &root, at, &mut pages).unwrap();
    cursor.next(&mut view).unwrap();
    let word = |p: &Block, i: usize| u64::from_le_bytes(p[i..i + 8].try_into().unwrap());
    let count = |p: &Block| usize::from(u16::from_le_bytes([p[38], p[39]]));
    let [node, leaf] = pages;
    assert_eq!((word(&node, 8), node[36]), (root.address(), 1));
    let children: Vec<_> = (0..count(&node))
        .map(|i| (word(&node, 64 + 16 * i), word(&node, 72 + 16 * i)))
        .collect();
    let i = children.iter().rposition(|c| c.0 <= at).unwrap();
    let end = children.get(i + 1).map_or(u64::MAX, |c| c.0);
    // The walk went where the keys say.
    assert_eq!((word(&leaf, 8), leaf[36]), (children[i].1, 0));
    let keys = (0..count(&leaf)).map(|i| word(&leaf, 64 + 12 * i));
    (children[i].1, children[i].0..end, keys.collect())
}

/// Two calls in one plan, and what lies between them.
struct Between {
    /// Both calls.
    ops: [FileOp; 2],
    /// Bytes that the first one does.
    first: u64,
    /// The extent that the second one starts with: its first and last block and how
    /// many of the item's blocks lie before it.
    rest: Range<u64>,
    skipped: u32,
    /// The rest starts the right leaf. Else it still is the whole item at the end of
    /// the left one.
    moved: bool,
}

fn between() -> [Between; 2] {
    let (from, end) = (AT - 4, AT + 3);
    let all = FileOp::Punch(from * BLOCK, (end - from) * BLOCK);
    [
        // Four blocks before the item are progress, so this call cannot cut it.
        Between {
            ops: [all.clone(), all.after(4 * BLOCK)],
            first: 4 * BLOCK,
            rest: AT..end,
            skipped: 0,
            moved: false,
        },
        // The first block alone. Its step cuts the item.
        Between {
            ops: [
                FileOp::Punch(AT * BLOCK, BLOCK),
                FileOp::Punch((AT + 1) * BLOCK, 2 * BLOCK),
            ],
            first: BLOCK,
            rest: AT + 1..end,
            skipped: 1,
            moved: true,
        },
    ]
}

/// The rest of the item between two calls: the same blocks, state, generations and
/// digests at the same place in the file, in the leaf that its key belongs to.
fn check_between(
    files: &mut Tools<'_, '_, '_, '_, Simulator>,
    plan: &Plan<'_, Heap>,
    case: &Between,
    whole: &(Item, Vec<u64>),
) {
    let (rest, digests) = covering(files, plan, case.rest.start);
    let blocks = (case.rest.end - case.rest.start) as u32;
    let expected = Item {
        logical: whole.0.logical + u64::from(case.skipped),
        physical: whole.0.physical + u64::from(case.skipped),
        blocks,
        ..whole.0
    };
    assert_eq!(rest, expected);
    assert_eq!(
        digests,
        whole.1.get(case.skipped as usize..).unwrap_or_default()
    );
    assert_eq!((rest.logical, rest.end()), (case.rest.start, case.rest.end));
    assert_eq!(rest.state, ItemState::Written);
    let claim = claim_at(files, plan, 2, rest.logical);
    assert_eq!(
        (claim.start(), claim.blocks(), claim.logical()),
        (rest.physical, rest.blocks, rest.logical)
    );
    assert_eq!(
        (claim.state(), claim.allocation_generation()),
        (rest.state, whole.0.allocation_generation)
    );
    // Each block of the rest is found by its own key too.
    for at in case.rest.clone() {
        assert_eq!(covering(files, plan, at).0, rest);
    }
    let left = leaf_for(files, plan, 0);
    let right = leaf_for(files, plan, AT + 20);
    assert_ne!(left.0, right.0);
    assert_eq!((left.1.end, right.1.start), (AT + 1, AT + 1));
    for (_, bounds, keys) in [&left, &right] {
        assert!(
            keys.iter().all(|k| bounds.contains(k)),
            "{bounds:?}: {keys:?}"
        );
    }
    let own = leaf_for(files, plan, rest.logical);
    if case.moved {
        assert_eq!((own.0, own.2[0]), (right.0, rest.logical));
        assert!(!left.2.contains(&AT));
    } else {
        assert_eq!((own.0, own.2.last()), (left.0, Some(&AT)));
        assert_eq!(right.2[0], case.rest.end);
    }
}

/// Two calls, in one plan and in two. What lies between them is checked each time.
#[test]
fn a_rest_between_two_calls_stays_whole() {
    let mut checked = 0;
    for mode in MODES {
        let (image, ctx) = reported(mode);
        for case in between() {
            let (state, end) = with(&image, &ctx, mode, |b| {
                b.learn(2);
                let before = b.w.state();
                let mut seen = 0;
                let sequence = b.plan(|files, plan, open| {
                    let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                    let item = covering(files, plan, AT);
                    assert_eq!((item.0.logical, item.0.blocks), (AT, 3));
                    let done = step(files, plan, file, &case.ops[0], 9)?;
                    assert_eq!(done, case.first);
                    check_between(files, plan, &case, &item);
                    seen += 1;
                    let done = step(files, plan, file, &case.ops[1], 9)?;
                    assert_eq!(done, case.ops[1].length());
                    Ok(plan.sequence())
                });
                assert_eq!(seen, 1);
                checked += seen;
                let model = b.models.get_mut(&2).unwrap();
                model.apply(&case.ops[0], case.first, sequence.unwrap());
                model.apply(&case.ops[1], case.ops[1].length(), sequence.unwrap());
                let state = b.check(&before);
                walks(b);
                state
            });
            survives(&end, &ctx, &state);

            // The same with a commit after each call.
            let mut image = image.clone();
            for (op, done) in case.ops.iter().zip([case.first, case.ops[1].length()]) {
                let (state, end) = with(&image, &ctx, mode, |b| {
                    b.learn(2);
                    let before = b.w.state();
                    assert_eq!(b.chunk(2, op).unwrap(), done);
                    let state = b.check(&before);
                    walks(b);
                    state
                });
                image = survives(&end, &ctx, &state);
            }
        }
    }
    println!("CLIP BETWEEN,checked={checked}");
    assert_eq!(checked, 2 * MODES.len());
}

/// A step that ends before the separator needs no cut, although its rest passes the
/// end of the leaf. The next leaf does not change.
#[test]
fn a_rest_before_the_separator_needs_no_cut() {
    for mode in MODES {
        let case = Case {
            blocks: 5,
            clip: 2,
            high: 44,
            written: true,
            up: 0,
        };
        let (image, ctx) = grafted(mode, case);
        with(&image, &ctx, mode, |b| {
            b.learn(2);
            let before = b.w.state();
            let op = FileOp::Punch(AT * BLOCK, 5 * BLOCK);
            let old = snapshot(b);
            assert_eq!(b.chunk(2, &op).unwrap(), 5 * BLOCK);
            assert_eq!(touched(&old, &snapshot(b)).0, 1);
            b.check(&before);
            walks(b);
        });
    }
}

/// Each short call is a plain prefix, whatever ends it.
#[test]
fn clipped_punches_are_plain_prefixes() {
    let mut seen = Seen::default();
    for mode in swept().iter().copied() {
        // One boundary for each side of the separator, and one just at it.
        let chosen = |c: &Case| {
            matches!((c.blocks, c.clip, c.high), (3, 1, 41))
                || !cfg!(debug_assertions) && matches!((c.blocks, c.clip, c.high), (5, 1..=3, 42))
        };
        for case in cases().into_iter().filter(chosen) {
            let (image, ctx) = grafted(mode, case);
            let end = AT + u64::from(case.blocks);
            for a in [AT, AT - 4] {
                let op = FileOp::Punch(a * BLOCK, (end - a) * BLOCK);
                let mut alone = Alone::new();
                let mut check = |memory, fail| {
                    let what = format!("clip, {case:?}, from {a}");
                    let seen = (&mut seen, &mut alone);
                    let group = (&image, &ctx, mode);
                    compare(&what, group, memory, &[], &op, fail, seen)
                };
                check(WIDE, None);
                for size in 0..5 {
                    check(
                        crate::bounds::Memory {
                            freed: size,
                            ..WIDE
                        },
                        None,
                    );
                    check(
                        crate::bounds::Memory {
                            runs: size + 1,
                            ..WIDE
                        },
                        None,
                    );
                }
                let mut reads = 0;
                while check(WIDE, Some(reads)).is_some() {
                    reads += 1;
                }
                assert!(reads > 3);
            }
        }
    }
    println!("PREFIXES,clips,{seen:?}");
    assert_eq!(seen.wrong, 0);
    assert!(seen.short > 0 && seen.refused > 0);
}

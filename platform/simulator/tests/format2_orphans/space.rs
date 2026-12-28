// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The free blocks that a caller sees are the clear bits of the committed bitmap (F9 of
//! AFS-META2c-FIX3). Here the other side is the reader of the raw blocks: every block
//! that no tree and no file owns is free.

use crate::{
    bench::{MODES, Mode, clean, step},
    grove::seal,
    lab::{Lab, lab, name_with, unlink},
    model::{BLOCK, FileOp},
    rig::{Rng, mutations, peek, store},
    world::Op,
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        alloc::{PlanError, Report},
        envelope::Generation,
        free::{Bitmap, Summary, SummaryEntry},
        names::NameError,
        query::FileError,
        view::ViewError,
    },
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;

const BITS: u64 = 32_224;
/// Bitmap blocks of the group.
const HOMES: u64 = 4;

/// File 2 with a few blocks, at rest, in a group with several bitmap blocks.
fn base(mode: Mode) -> (Image, Context) {
    let (image, ctx) = clean((HOMES - 1) * BITS + 9_000, mode, 0);
    assert_eq!(ctx.group.bitmap_blocks(), HOMES);
    let ((), image) = lab(&image, &ctx, mode, |l| {
        l.make("file");
        l.open(2);
        l.run(2, &FileOp::Write(0, vec![1; 30_000]));
        l.b.w.checkpoint();
    });
    (image, ctx)
}

/// By the owners of all blocks.
fn exact(l: &mut L<'_, '_, '_, '_, '_, '_>) -> u64 {
    let used = l.state().used.len() as u64;
    let group = l.b.w.ctx.group;
    group.end() - group.data_start() - used
}

fn known(l: &L<'_, '_, '_, '_, '_, '_>) -> Option<u64> {
    l.b.w.ledger.known_free(l.b.w.writer)
}

fn ask(l: &mut L<'_, '_, '_, '_, '_, '_>) -> Result<u64, PlanError<SimError>> {
    l.b.w.ledger.free_blocks(l.b.w.device, l.b.w.writer)
}

/// Ask until the count is complete, with the calls that it took.
fn count(l: &mut L<'_, '_, '_, '_, '_, '_>) -> (u64, usize) {
    for calls in 1.. {
        match ask(l) {
            Ok(free) => return (free, calls),
            Err(PlanError::Budget { .. }) => assert!(calls < 50, "no end"),
            Err(error) => panic!("{error:?}"),
        }
    }
    unreachable!()
}

/// Reads of bitmap homes and of summary homes since event `from`, and of anything else.
fn reads(l: &L<'_, '_, '_, '_, '_, '_>, from: usize) -> (usize, usize, usize) {
    let g = l.b.w.ctx.group;
    let bitmaps = g.bitmap_start()..g.bitmap_start() + g.bitmap_blocks();
    let summary = g.summary_start();
    let mut all = (0, 0, 0);
    for operation in &l.b.w.device.trace()[from..] {
        match operation {
            Operation::Read(b) if bitmaps.contains(b) => all.0 += 1,
            Operation::Read(b) if *b == summary => all.1 += 1,
            Operation::Read(_) => all.2 += 1,
            other => panic!("{other:?}"),
        }
    }
    all
}

/// One change of the file in a plan of its own.
fn change(l: &mut L<'_, '_, '_, '_, '_, '_>, op: &FileOp) -> Result<(), FileError<SimError>> {
    let handle = l.handles[&2].last().unwrap();
    let opens = &mut l.opens;
    let done = l.b.plan(|files, plan, _| {
        let file = opens.file(handle).unwrap();
        step(files, plan, file, op, 9)
    });
    l.opens.settle();
    done.map(|_| ())
}

/// What is wrong beside the bitmap.
#[derive(Debug, Clone, Copy)]
enum Wrong {
    Nothing,
    /// The free blocks of one entry, in a block with a valid checksum.
    Entry(i16),
    /// The checksum of the summary block.
    Summary,
    /// The count in the anchor.
    Anchor(i64),
}

fn harmed(image: &Image, ctx: &Context, wrong: Wrong) -> Image {
    let g = ctx.group;
    let page: Block = match wrong {
        Wrong::Nothing => return image.clone(),
        Wrong::Anchor(by) => {
            let mut page = peek(image, g.start());
            let old = u64::from_le_bytes(page[120..128].try_into().unwrap());
            page[120..128].copy_from_slice(&old.wrapping_add_signed(by).to_le_bytes());
            seal(&mut page);
            return store(image, &[(g.start(), page)]);
        }
        Wrong::Summary => {
            let mut page = peek(image, g.summary_start());
            page[70] ^= 1;
            page
        }
        Wrong::Entry(by) => {
            let mut entries: Vec<_> = (0..HOMES)
                .map(|k| {
                    let home = g.bitmap_start() + k;
                    let page = peek(image, home);
                    let limit = Generation::AtMost(u64::MAX);
                    Bitmap::decode(&page, home, limit, ctx).unwrap().summary()
                })
                .collect();
            let entry = &mut entries[1];
            // The second bitmap block is not used at all, so its count can only fall.
            // The last one can also rise.
            let entry = if by > 0 { &mut entries[0] } else { entry };
            *entry = SummaryEntry {
                free: entry.free.checked_add_signed(by).unwrap(),
                longest: entry.longest.min(entry.free - 1),
            };
            let mut page = [0; 4096];
            Summary::encode(0, &entries, 1, ctx, &mut page).unwrap();
            page
        }
    };
    store(image, &[(g.summary_start(), page)])
}

const ALL: [Wrong; 7] = [
    Wrong::Nothing,
    Wrong::Entry(1),
    Wrong::Entry(-1),
    Wrong::Summary,
    Wrong::Anchor(1),
    Wrong::Anchor(-1),
    Wrong::Anchor(-5_000),
];

/// The first question counts the bitmap, and nothing beside it can change the answer.
/// It also holds for bitmap blocks in pins, whose homes are older.
#[test]
fn hints_decide_no_answer() {
    for mode in MODES {
        let (image, ctx) = base(mode);
        for wrong in ALL {
            let broken = harmed(&image, &ctx, wrong);
            for pinned in [false, true] {
                let what = format!("{mode:?}, {wrong:?}, pinned={pinned}");
                let ((), after) = lab(&broken, &ctx, mode, |l| {
                    l.open(2);
                    if pinned {
                        // Only for the pins. Its allocation needs no whole count.
                        change(l, &FileOp::Write(40 * BLOCK, vec![2; 9_000])).unwrap();
                        assert_eq!(l.b.w.writer.checkpoint_due(), None);
                    }
                    assert_eq!(known(l), None, "{what}: not counted yet");
                    let right = exact(l);
                    let from = l.b.w.device.trace().len();
                    let answer = ask(l).unwrap();
                    println!("SPACE,{what},answer={answer},bitmap={right}");
                    assert_eq!(answer, right, "{what}");
                    let (homes, summaries, others) = reads(l, from);
                    // A pin is in memory already.
                    assert_eq!(homes, HOMES as usize - usize::from(pinned), "{what}");
                    assert!(summaries <= 1 && others == 0, "{what}");
                    // From now on without a read.
                    let from = l.b.w.device.trace().len();
                    assert_eq!((known(l), ask(l).unwrap()), (Some(right), right));
                    assert_eq!(l.b.w.device.trace().len(), from, "{what}");
                    let found = l.b.w.ledger.take_report();
                    match wrong {
                        Wrong::Entry(by) if !(pinned && by > 0) => {
                            assert!(matches!(found, Some(Report::Entry { .. })), "{what}");
                        }
                        Wrong::Summary => {
                            assert!(matches!(found, Some(Report::Summary(_))), "{what}");
                        }
                        Wrong::Entry(_) => {}
                        _ => assert_eq!(found, None, "{what}"),
                    }
                });
                // Nor after a restart, where the pins come from the ring.
                lab(&after, &ctx, mode, |l| {
                    let right = exact(l);
                    assert_eq!(known(l), None);
                    assert_eq!(ask(l).unwrap(), right, "{what}, after a restart");
                });
            }
        }
    }
}

/// The answer in every state of a history with portions of one bitmap block, so that
/// commits, checkpoints and dropped plans come between them.
#[test]
fn a_count_follows_every_change() {
    for (mode, seed) in MODES.into_iter().zip(0xf901..) {
        let mut rng = Rng(seed);
        let (mut image, ctx) = base(mode);
        let (mut wholes, mut parts) = (0, 0);
        for round in 0..6 {
            ((), image) = lab(&image, &ctx, mode, |l| {
                l.open(2);
                l.b.w.ledger.set_budget(1);
                for turn in 0..40 {
                    let what = format!("{mode:?}, round {round}, turn {turn}");
                    let before = exact(l);
                    let had = known(l);
                    // Far apart, so that all bitmap blocks change.
                    let blocks = 1 + rng.below(3_000);
                    let at = rng.below(6) * 9_000 * BLOCK;
                    match rng.below(6) {
                        0 => loop {
                            let op = FileOp::Preallocate(at, blocks * BLOCK, false);
                            match change(l, &op) {
                                Ok(()) => break,
                                Err(FileError::Inode(NameError::Plan(PlanError::Budget {
                                    ..
                                }))) => {}
                                Err(error) => panic!("{what}: {error:?}"),
                            }
                        },
                        1 => match change(l, &FileOp::Punch(at, blocks * BLOCK)) {
                            Ok(()) => {}
                            Err(error) => panic!("{what}: {error:?}"),
                        },
                        2 => {
                            // A dropped plan has taken blocks, and they are free.
                            let handle = l.handles[&2].last().unwrap();
                            let opens = &mut l.opens;
                            let result: Result<(), _> = l.b.plan(|files, plan, _| {
                                let file = opens.file(handle).unwrap();
                                let op = FileOp::Punch(0, 5 * BLOCK);
                                step(files, plan, file, &op, 9)?;
                                let now = files.ledger.known_free(files.writer);
                                assert_eq!(now, had, "a promise is no change");
                                Err(FileError::NotRegular)
                            });
                            assert!(result.is_err());
                            l.opens.settle();
                            assert_eq!(exact(l), before);
                        }
                        3 => {
                            l.b.w.checkpoint();
                        }
                        _ => {}
                    }
                    let right = exact(l);
                    match (had, known(l)) {
                        // A whole count stays one, whatever has happened.
                        (Some(_), now) => assert_eq!(now, Some(right), "{what}"),
                        (None, Some(now)) => assert_eq!(now, right, "{what}"),
                        (None, None) => {}
                    }
                    if turn % 3 == 0 && known(l).is_none() {
                        match ask(l) {
                            Ok(answer) => assert_eq!(answer, right, "{what}"),
                            Err(PlanError::Budget { .. }) => {
                                parts += 1;
                                assert_eq!(known(l), None, "{what}: a part is no answer");
                            }
                            Err(error) => panic!("{error:?}"),
                        }
                    }
                    wholes += usize::from(known(l).is_some());
                }
                let right = exact(l);
                assert_eq!(count(l).0, right);
            });
        }
        println!("SPACE,{mode:?},seed={seed:#x},whole={wholes},parts={parts}");
        assert!(wholes > 60 && parts > 6);
    }
}

/// What happens between two portions of a count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Between {
    Commit,
    Checkpoint,
    Dropped,
    /// A commit, then a read error in the next portion.
    Retry,
}

/// One change on a chosen side of the last counted bitmap block. The count keeps its
/// progress: no home is read again, except one whose read has failed. The three modes take
/// turns, because the ledger does the same in all of them.
#[test]
fn changes_on_both_sides_of_the_frontier() {
    use Between::*;
    // One file over the first three bitmap blocks.
    let images = MODES.map(|mode| {
        let (image, ctx) = base(mode);
        let (old, image) = lab(&image, &ctx, mode, |l| {
            l.open(2);
            for part in 0..43 {
                let op = FileOp::Preallocate(part * 2_000 * BLOCK, 2_000 * BLOCK, false);
                change(l, &op).unwrap();
            }
            l.b.w.checkpoint();
            l.state().used
        });
        (mode, image, ctx, old)
    });
    let mut cases = Vec::new();
    for (frontier, limit) in [(1, 1), (2, 1), (2, 2)] {
        for ahead in [false, true] {
            for event in [Commit, Checkpoint, Dropped, Retry] {
                cases.push((frontier, limit, ahead, event));
            }
        }
    }
    for (i, (frontier, limit, ahead, event)) in cases.into_iter().enumerate() {
        // Each event and each side with every mode.
        let (mode, image, ctx, old) = &images[(i + i / 4 + i / 8) % 3];
        let what = format!("{mode:?} {frontier} {limit} {ahead} {event:?}");
        println!("FRONTIER,{what}");
        let (right, after) = lab(image, ctx, *mode, |l| {
            l.open(2);
            let from = l.b.w.device.trace().len();
            l.b.w.ledger.set_budget(limit);
            for _ in 0..frontier / limit {
                assert!(matches!(ask(l), Err(PlanError::Budget { .. })), "{what}");
            }
            assert_eq!(reads(l, from).0 as u64, frontier);
            let place = if ahead { 85_000 } else { 100 };
            let op = FileOp::Punch(place * BLOCK, 500 * BLOCK);
            if event == Dropped {
                let handle = l.handles[&2].last().unwrap();
                let opens = &mut l.opens;
                let result: Result<(), _> = l.b.plan(|files, plan, _| {
                    step(files, plan, opens.file(handle).unwrap(), &op, 9)?;
                    Err(FileError::NotRegular)
                });
                assert!(result.is_err());
                l.opens.settle();
            } else {
                change(l, &op).unwrap();
            }
            if event == Checkpoint {
                l.b.w.checkpoint();
            }
            let new = l.state().used;
            let side = |b: &&u64| ((**b - ctx.group.start()) / BITS >= frontier) == ahead;
            let freed = old.difference(&new).filter(side).count();
            assert_eq!(freed >= 500, event != Dropped, "{what}: {freed}");
            assert!(event != Dropped || *old == new, "{what}");
            let right = ctx.group.end() - ctx.group.data_start() - new.len() as u64;
            assert_eq!(known(l), None, "{what}: a part is no answer");
            let pinned = |k: &u64| {
                let home = ctx.group.bitmap_start() + k;
                l.b.w.writer.pinned(home).is_some()
            };
            let pins = (frontier..HOMES).filter(pinned).count();
            let from = l.b.w.device.trace().len();
            if event == Retry {
                l.b.w
                    .device
                    .inject_at(from, Fault::Io(Edge::Before))
                    .unwrap();
            }
            let mut failed = 0;
            let answer = loop {
                match ask(l) {
                    Ok(free) => break free,
                    Err(PlanError::Budget { .. }) => {}
                    Err(PlanError::View(ViewError::Read { .. })) => failed += 1,
                    Err(error) => panic!("{what}: {error:?}"),
                }
                assert_eq!(known(l), None, "{what}");
            };
            assert_eq!(answer, right, "{what}");
            assert_eq!(failed, usize::from(event == Retry), "{what}");
            let left = HOMES as usize - frontier as usize - pins;
            assert_eq!(reads(l, from).0, left + failed, "{what}");
            right
        });
        lab(&after, ctx, *mode, |l| {
            assert_eq!(ask(l).unwrap(), right, "{what}, after a restart");
        });
    }
}

/// A failed read of a bitmap block ends the call. No part of the count is an answer, and
/// the next call goes on.
#[test]
fn a_failed_read_leaves_no_answer() {
    for mode in MODES {
        let (image, ctx) = base(mode);
        let mut failed = 0;
        for at in 0..HOMES as usize + 1 {
            lab(&image, &ctx, mode, |l| {
                let right = exact(l);
                let from = l.b.w.device.trace().len();
                let fault = Fault::Io(Edge::Before);
                l.b.w.device.inject_at(from + at, fault).unwrap();
                let answer = ask(l);
                let io = matches!(answer, Err(PlanError::View(ViewError::Read { .. })));
                assert!(io, "{answer:?}");
                failed += 1;
                assert_eq!(known(l), None);
                assert!(!l.b.w.writer.is_stopped());
                assert_eq!(ask(l).unwrap(), right);
                assert_eq!(known(l), Some(right));
                assert_eq!(mutations(&l.b.w.device.trace()[from..]), 0);
                // The bitmap block of the failed read again. If that was the read of the
                // summary block, both.
                let homes = reads(l, from).0 + reads(l, from).1;
                assert_eq!(homes, HOMES as usize + 2 + usize::from(at == 1));
            });
        }
        assert_eq!(failed, HOMES as usize + 1);
    }
}

/// A bitmap block with a wrong checksum has no count. The group stops, as it does if an
/// allocation finds that, and no number comes out.
#[test]
fn a_damaged_bitmap_has_no_count() {
    for mode in MODES {
        let (image, ctx) = base(mode);
        let home = ctx.group.bitmap_start() + 2;
        let mut page = peek(&image, home);
        page[100] ^= 1;
        let broken = store(&image, &[(home, page)]);
        lab(&broken, &ctx, mode, |l| {
            let from = l.b.w.device.trace().len();
            for _ in 0..2 {
                assert!(ask(l).is_err());
                assert_eq!(known(l), None);
                assert!(l.b.w.writer.is_stopped());
            }
            assert_eq!(mutations(&l.b.w.device.trace()[from..]), 0);
        });
    }
}

/// Reads of ordinary changes with a count and without one. The count asks for no read
/// in a commit or a checkpoint, and an allocation needs none of its own after it.
#[test]
fn the_price_of_an_answer() {
    for mode in MODES {
        let (image, ctx) = base(mode);
        let bitmap = [false, true].map(|counts| {
            let (list, _) = lab(&image, &ctx, mode, |l| {
                l.open(2);
                let mut list = Vec::new();
                if counts {
                    let from = l.b.w.device.trace().len();
                    ask(l).unwrap();
                    list.push(reads(l, from));
                }
                for (i, op) in [
                    FileOp::Write(50 * BLOCK, vec![3; 4096]),
                    FileOp::Preallocate(100 * BLOCK, 90 * BLOCK, false),
                    FileOp::Punch(100 * BLOCK, 90 * BLOCK),
                ]
                .iter()
                .enumerate()
                {
                    let trace = l.b.w.device.trace().len();
                    change(l, op).unwrap();
                    if i == 1 {
                        l.b.w.checkpoint();
                    }
                    let g = ctx.group;
                    let homes = g.bitmap_start()..g.summary_start() + 1;
                    let all = &l.b.w.device.trace()[trace..];
                    let own = |o: &&Operation| matches!(o, Operation::Read(b) if homes.contains(b));
                    let bitmap = all.iter().filter(own).count();
                    let writes = all.iter().filter(|o| matches!(o, Operation::Write(_)));
                    list.push((bitmap, writes.count(), 0));
                    if counts {
                        let right = exact(l);
                        let from = l.b.w.device.trace().len();
                        assert_eq!(ask(l).unwrap(), right);
                        assert_eq!(l.b.w.device.trace().len(), from, "an answer reads");
                    }
                }
                list
            });
            println!("SPACE,{mode:?},counts={counts},{list:?}");
            list
        });
        assert_eq!(bitmap[1][0].0, HOMES as usize);
        for (without, with) in bitmap[0].iter().zip(&bitmap[1][1..]) {
            assert!(with.0 <= without.0, "a change reads more");
            assert_eq!(with.1, without.1, "a change writes more");
        }
    }
}

/// New and removed names keep a whole count right.
#[test]
fn names_change_the_count() {
    for mode in MODES {
        let (image, ctx) = base(mode);
        lab(&image, &ctx, mode, |l| {
            ask(l).unwrap();
            for i in 0..60 {
                let op = Op::Create(1, format!("name {i}").into());
                let opens = &l.opens;
                l.b.plan(|files, plan, _| Ok(name_with(files, plan, opens, &op, i)?))
                    .unwrap();
                let right = exact(l);
                assert_eq!(known(l), Some(right));
            }
            for i in 0..60 {
                l.name(&unlink(&format!("name {i}"))).unwrap();
                let right = exact(l);
                assert_eq!(known(l), Some(right));
            }
        });
    }
}

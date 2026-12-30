// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Commits of the allocator: the images of a plan go to the ring in home order, whatever
//! their slots are, and the sealed plan can be committed again after a checkpoint.

use crate::{
    desk::{
        Change, Sheets, Writer, change_file, file, file_leaf, fill_change, metadata, plan_move,
        plant_file,
    },
    direct::{MODES, ground, image},
    rig::{Heap, peek},
    tape::{ALL, Book, Follower, LIES, Lie, Op, Tape, Told, fate, ranks, session, states},
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        alloc::{Allocator, Need, Plan, PlanError, PlanStorage, Purpose},
        anchor::Anchor,
        envelope::Generation,
        free::Bitmap,
        journal::{
            storage::Pages,
            writer::{Clean, CommitOrder, Trigger},
        },
        view::View,
    },
};
use std::collections::BTreeMap;

/// Leaves at `homes`, in this order, then the anchor. The slots of the plan are the bitmap
/// block, the leaves and the anchor.
pub fn fill(
    tape: &mut Tape,
    writer: &Writer<'_>,
    ledger: &mut Allocator<'_>,
    ctx: &Context,
    plan: &mut Plan<'_, Heap>,
    homes: &[u64],
) -> BTreeMap<u64, Block> {
    let sequence = plan.sequence();
    let anchor = *plan.anchor();
    let mut all = BTreeMap::new();
    for home in homes {
        let request = metadata(*home, Purpose::TreeGrowth);
        let got = ledger.allocate(tape, writer, plan, &request).unwrap();
        assert_eq!(got.start(), *home);
        let page = image(ctx, *home, sequence, *home);
        ledger
            .put_new::<(), _, _>(writer, plan, *home, &page)
            .unwrap();
        all.insert(*home, page);
    }
    ledger
        .set_anchor::<(), _, _>(writer, plan, &anchor)
        .unwrap();
    all
}

/// The homes of a commit as its descriptor names them, for blocks that the test does not
/// know: it has to be the anchor or a bitmap block.
pub fn homes_of(ops: &[Op], data: usize, flush: bool) -> Vec<u64> {
    let writes: Vec<_> = ops[data + usize::from(flush)..]
        .iter()
        .filter_map(|op| match op {
            Op::Write(_, bytes) => Some(u64::from_le_bytes(*bytes[8..].first_chunk().unwrap())),
            _ => None,
        })
        .collect();
    writes[1..].to_vec()
}

/// Every image is where the home order puts it.
pub fn sorted(
    follower: &mut Follower,
    ctx: &Context,
    writer: &Writer<'_>,
    ops: &[Op],
    known: &BTreeMap<u64, Block>,
    data: &[(u64, &Block)],
    order: CommitOrder,
) -> Vec<u64> {
    let check = order == CommitOrder::DataCheck;
    let homes = homes_of(ops, data.len(), !data.is_empty() && !check);
    assert!(homes.is_sorted_by(|a, b| a < b), "{homes:?}");
    for home in known.keys() {
        assert!(homes.binary_search(home).is_ok(), "home {home} is lost");
    }
    let g = ctx.group;
    let told: Vec<Told<'_>> = homes.iter().map(|h| (*h, known.get(h))).collect();
    for (home, bytes) in &told {
        assert!(
            bytes.is_some() || *home == g.start() || g.bitmap_index(*home).is_some(),
            "home {home} is strange"
        );
    }
    let pinned = |home| writer.pinned(home).copied();
    follower.commit(ctx, ops, &told, data, check, pinned);
    homes
}

/// Plans of one leaf up to the most that a transaction takes, with the slots in any order.
#[test]
fn a_plan_goes_out_in_home_order() {
    let mut book = Book::new("plans");
    for (m, mode) in MODES.into_iter().enumerate() {
        let (start, ctx) = ground(512, 4_000, mode);
        let base = ctx.group.data_start() + 300;
        for leaves in [1, 2, 20, 247, 248] {
            for lie in LIES {
                let ranks = ranks(leaves, lie);
                let homes: Vec<_> = ranks.iter().map(|r| base + 3 * *r as u64).collect();
                let checkpoint = (leaves + m).is_multiple_of(2);
                let name = format!("{mode:?}, {leaves} leaves, {lie:?}");
                let (known, tape) = session(&start, &ctx, ALL, |tape, writer, ledger| {
                    let mut follower = Follower::at(writer);
                    let mut sheets = Sheets::new(leaves + 2, 4);
                    let need =
                        Need::images(leaves as u16 + 2).with(Purpose::TreeGrowth, leaves as u32);
                    let mut plan = ledger.begin(tape, writer, sheets.storage(), &need).unwrap();
                    let known = fill(tape, writer, ledger, &ctx, &mut plan, &homes);
                    assert_eq!(plan.images(), leaves + 2);
                    let from = tape.log.len();
                    let order = CommitOrder::TwoFlush;
                    let done = ledger.commit(tape, writer, &mut plan, &[], order);
                    assert!(done.is_ok(), "{done:?}");
                    let ops = &tape.log[from..];
                    let all = sorted(&mut follower, &ctx, writer, ops, &known, &[], order);
                    assert_eq!(all.len(), leaves + 2);
                    book.note(&name, &done, ops, &states(writer, ledger, &all));
                    // A finished plan stays finished.
                    let again = ledger.commit(tape, writer, &mut plan, &[], order);
                    assert_eq!(again, Err(PlanError::Closed));
                    ledger.abort(plan);
                    if checkpoint {
                        let from = tape.log.len();
                        let done = writer.checkpoint(tape, Clean::Prove);
                        let state = states(writer, ledger, &all);
                        book.note(
                            &format!("{name}, checkpoint"),
                            &done,
                            &tape.log[from..],
                            &state,
                        );
                    }
                    known
                });
                let image = fate(&mut book, &name, &tape.sim.into_durable(), &ctx).unwrap();
                for (home, bytes) in known {
                    assert!(peek(&image, home) == bytes, "home {home}");
                }
            }
        }
    }
    book.close(include_str!("main/plans.txt"));
}

fn bits(ctx: &Context, writer: &Writer<'_>, block: u64) -> bool {
    let g = ctx.group;
    let (k, bit) = ((block - g.start()) / 32_224, (block - g.start()) % 32_224);
    let home = g.bitmap_start() + k;
    let page = writer.pinned(home).unwrap();
    let limit = Generation::AtMost(writer.newest());
    Bitmap::decode(page, home, limit, ctx)
        .unwrap()
        .is_set(bit)
        .unwrap()
}

/// Two extents of the file, one in each of the first two bitmap blocks.
pub fn two_extents(
    tape: &mut Tape,
    writer: &mut Writer<'_>,
    ledger: &mut Allocator<'_>,
    ctx: &Context,
    order: CommitOrder,
) -> [u64; 2] {
    plant_file(tape, writer, ledger, ctx).unwrap();
    let goals = [
        ctx.group.data_start() + 500,
        ctx.group.start() + 32_224 + 700,
    ];
    let change = Change {
        add: vec![(10, 3, goals[0], 3), (20, 2, goals[1], 2)],
        drop: vec![],
        tag: 3,
    };
    let runs = change_file(tape, writer, ledger, ctx, order, &change).unwrap();
    [runs[0].start(), runs[1].start()]
}

/// Release both extents as the last step of a plan. The two bitmap blocks are its last
/// images, in descending order, although their homes are lower than that of the leaf. The
/// sealing clears their bits and sets the count in the anchor.
///
/// A release stages its bitmap block itself, and nothing else adds an entry to the table of
/// releases. So sealing changes images and adds none.
pub fn release<'p, Q: Pages + ?Sized>(
    tape: &mut Tape,
    writer: &Writer<'_>,
    ledger: &mut Allocator<'_>,
    ctx: &Context,
    storage: PlanStorage<'p, Q>,
) -> Plan<'p, Q> {
    let need = Need::images(4);
    let mut plan = ledger.begin(tape, writer, storage, &need).unwrap();
    let (leaf, items) = file(&mut View::new(tape, writer), ctx).ok().unwrap();
    assert_eq!(items.len(), 2);
    let generation = leaf.envelope().owner_generation;
    let out = file_leaf(ctx, leaf.address(), generation, plan.sequence(), &[]);
    ledger
        .put::<(), _, _>(writer, &mut plan, &leaf, &out)
        .unwrap();
    let anchor = *plan.anchor();
    ledger
        .set_anchor::<(), _, _>(writer, &mut plan, &anchor)
        .unwrap();
    assert_eq!(plan.images(), 2);
    for (_, _, claim) in items.iter().rev() {
        ledger
            .release_extent(tape, writer, &mut plan, claim)
            .unwrap();
    }
    assert_eq!(plan.images(), 4);
    plan
}

/// The table of held extents is full because of the data that the ring still needs, so the
/// sealed plan has to wait for a checkpoint. Another plan uses the scratch page of the
/// ledger in between.
#[test]
fn a_sealed_plan_waits_for_a_checkpoint() {
    let mut book = Book::new("sealed");
    let order = CommitOrder::DataCheck;
    let (start, ctx) = ground(512, 40_000, MODES[2]);
    assert_eq!(ctx.group.bitmap_blocks(), 2);
    // One plan that commits at once, and one that waits.
    for held in [ALL, 3] {
        let ((), tape) = session(&start, &ctx, held, |tape, writer, ledger| {
            let mut follower = Follower::at(writer);
            follower.sequence += 2;
            let blocks = two_extents(tape, writer, ledger, &ctx, order);
            let mut sheets = Sheets::new(4, 4);
            let mut plan = release(tape, writer, ledger, &ctx, sheets.storage());
            let g = ctx.group;
            let homes = [g.start(), g.bitmap_start(), g.bitmap_start() + 1];
            // The ledger knows the count, so a release that counts twice shows.
            let free = ledger.free_blocks(tape, writer).unwrap();
            let was = [blocks[0], blocks[0] + 2, blocks[1], blocks[1] + 1];
            assert!(was.iter().all(|b| bits(&ctx, writer, *b)));
            let from = tape.log.len();
            let first = ledger.commit(tape, writer, &mut plan, &[], order);
            let state = states(writer, ledger, &homes);
            book.note(&format!("{held}, first"), &first, &tape.log[from..], &state);
            assert_eq!(plan.images(), 4, "sealing adds no image");
            let from = if held == ALL {
                assert!(first.is_ok());
                // The position and the chain of the follower come from the descriptors
                // of the two transactions before.
                from
            } else {
                assert_eq!(first, Err(PlanError::CheckpointRequired(Trigger::Held)));
                assert_eq!(tape.log.len(), from, "a refusal issues nothing");
                // The plan is sealed.
                let anchor = *plan.anchor();
                let edit = ledger.set_anchor::<(), _, _>(writer, &mut plan, &anchor);
                assert_eq!(edit, Err(PlanError::Closed));
                // A second refusal seals nothing again. A seal of the same bits would leave
                // the same bytes, but it is an edit, and each edit counts in the version.
                let sealed = plan.view(tape, writer).unwrap().stamp();
                let before = tape.log.len();
                let again = ledger.commit(tape, writer, &mut plan, &[], order);
                assert_eq!(again, first);
                assert_eq!(tape.log.len(), before);
                let version = plan.view(tape, writer).unwrap().stamp();
                assert_eq!(version, sealed, "sealed again");
                let from = tape.log.len();
                let done = writer.checkpoint(tape, Clean::Prove);
                let state = states(writer, ledger, &homes);
                book.note(
                    &format!("{held}, checkpoint"),
                    &done,
                    &tape.log[from..],
                    &state,
                );
                let mut other = Sheets::new(4, 1);
                let goal = g.data_start() + 50;
                let (other, _) = plan_move(tape, writer, ledger, &mut other, goal).unwrap();
                ledger.abort(other);
                let from = tape.log.len();
                let second = ledger.commit(tape, writer, &mut plan, &[], order);
                let state = states(writer, ledger, &homes);
                book.note(
                    &format!("{held}, second"),
                    &second,
                    &tape.log[from..],
                    &state,
                );
                assert!(second.is_ok(), "{second:?}");
                from
            };
            let ops = &tape.log[from..];
            let position = match &ops[0] {
                Op::Write(block, _) => *block,
                _ => panic!("no descriptor"),
            };
            // One before it: the last descriptor in the log.
            let before = tape.log[..from].iter().rev().find_map(|op| match op {
                Op::Write(_, bytes) if bytes.starts_with(b"AFS2JDSC") => Some(bytes.clone()),
                _ => None,
            });
            follower.chain = u32::from_le_bytes(*before.unwrap().last_chunk().unwrap());
            follower.position = position;
            let known = BTreeMap::from([(
                file(&mut View::new(tape, writer), &ctx)
                    .ok()
                    .unwrap()
                    .0
                    .address(),
                *writer
                    .pinned(
                        file(&mut View::new(tape, writer), &ctx)
                            .ok()
                            .unwrap()
                            .0
                            .address(),
                    )
                    .unwrap(),
            )]);
            let ops = tape.log[from..from + 6].to_vec();
            let all = sorted(&mut follower, &ctx, writer, &ops, &known, &[], order);
            assert_eq!(all[..3], homes);
            assert_eq!(all.len(), 4);
            // Released once.
            assert!(was.iter().all(|b| !bits(&ctx, writer, *b)));
            assert_eq!(ledger.known_free(writer), Some(free + 5));
            ledger.abort(plan);
        });
        let image = tape.sim.into_durable();
        fate(&mut book, &format!("{held}"), &image, &ctx).unwrap();
    }
    book.close(include_str!("main/sealed.txt"));
}

/// The anchor of the transaction behind the one that waited. Its count of free blocks comes
/// from what the ledger carried over, and has to be that of the bitmap.
#[test]
fn a_plan_that_waited_counts_its_releases_once() {
    let order = CommitOrder::DataCheck;
    let (start, ctx) = ground(512, 40_000, MODES[2]);
    let g = ctx.group;
    for held in [ALL, 3] {
        session(&start, &ctx, held, |tape, writer, ledger| {
            two_extents(tape, writer, ledger, &ctx, order);
            let mut sheets = Sheets::new(4, 4);
            let mut plan = release(tape, writer, ledger, &ctx, sheets.storage());
            let free = ledger.free_blocks(tape, writer).unwrap();
            let mut done = ledger.commit(tape, writer, &mut plan, &[], order);
            if held != ALL {
                let waits = Err(PlanError::CheckpointRequired(Trigger::Held));
                assert_eq!(done, waits);
                assert_eq!(ledger.commit(tape, writer, &mut plan, &[], order), waits);
                writer.checkpoint(tape, Clean::Never).unwrap();
                done = ledger.commit(tape, writer, &mut plan, &[], order);
            }
            done.unwrap();
            ledger.abort(plan);
            // The count is of the ledger alone: this plan needs no space.
            let mut sheets = Sheets::new(1, 1);
            let need = Need::images(1);
            let mut next = ledger.begin(tape, writer, sheets.storage(), &need).unwrap();
            let anchor = *next.anchor();
            ledger
                .set_anchor::<(), _, _>(writer, &mut next, &anchor)
                .unwrap();
            ledger.commit(tape, writer, &mut next, &[], order).unwrap();
            ledger.abort(next);
            let page = writer.pinned(g.start()).unwrap();
            let newest = Generation::AtMost(u64::MAX);
            let anchor = Anchor::decode(page, newest, &ctx).unwrap();
            assert_eq!(anchor.free_blocks, free + 5, "{held}");
        });
    }
}

/// Data and digests: 200 blocks in 50 runs of 4 as in the stack test, and the 256 blocks that
/// `DATA_CHECK` allows, with one more refused. Two times 256 blocks are more than one ring
/// may have, so the second plan waits for a checkpoint as well.
#[test]
fn plans_with_data() {
    let mut book = Book::new("plan-data");
    let cases = [
        (CommitOrder::TwoFlush, MODES[0]),
        (CommitOrder::TwoFlush, MODES[1]),
        (CommitOrder::DataCheck, MODES[2]),
    ];
    for (order, mode) in cases {
        let (start, ctx) = ground(512, 4_000, mode);
        let goal = ctx.group.data_start() + 300;
        let many = (0..50).map(|i| (10 * i, 4, goal + 5 * i, 4)).collect();
        let long = |i: u64| (0..4).map(move |k| (1_000 * i + 100 * k, 64));
        let runs = |i: u64| -> Vec<_> {
            long(i)
                .map(|(at, n)| (at, n, goal + 300 * i + at % 1_000 / 100 * 70, n))
                .collect()
        };
        for (what, adds) in [("50 runs", vec![many]), ("4 runs", vec![runs(1), runs(2)])] {
            let name = format!("{order:?}, {mode:?}, {what}");
            let ((), tape) = session(&start, &ctx, ALL, |tape, writer, ledger| {
                plant_file(tape, writer, ledger, &ctx).unwrap();
                writer.checkpoint(tape, Clean::Never).unwrap();
                let mut follower = Follower::at(writer);
                for (i, add) in adds.iter().enumerate() {
                    let change = Change {
                        add: add.clone(),
                        // One leaf has no room for the digests of both.
                        drop: (0..4 * i as u64).map(|k| 1_000 + 100 * k).collect(),
                        tag: 5 + i as u64,
                    };
                    let blocks = add.iter().map(|a| a.1).sum();
                    let mut sheets = Sheets::new(16, 16);
                    let need = Need::images(16).with(Purpose::Ordinary, blocks);
                    let mut plan = ledger.begin(tape, writer, sheets.storage(), &need).unwrap();
                    let (_, data) =
                        fill_change(tape, writer, ledger, &ctx, &mut plan, &change).unwrap();
                    let data: Vec<_> = data.iter().map(|(b, bytes)| (*b, &**bytes)).collect();
                    let homes = [ctx.group.start(), ctx.group.bitmap_start()];
                    let from = tape.log.len();
                    let mut done = ledger.commit(tape, writer, &mut plan, &data, order);
                    let state = states(writer, ledger, &homes);
                    book.note(&format!("{name}, {i}"), &done, &tape.log[from..], &state);
                    let waits = i == 1 && order == CommitOrder::DataCheck;
                    let mut from = from;
                    if waits {
                        let why = PlanError::CheckpointRequired(Trigger::DataCount);
                        assert_eq!(done, Err(why));
                        assert_eq!(tape.log.len(), from);
                        writer.checkpoint(tape, Clean::Never).unwrap();
                        from = tape.log.len();
                        done = ledger.commit(tape, writer, &mut plan, &data, order);
                        let state = states(writer, ledger, &homes);
                        book.note(
                            &format!("{name}, {i}, again"),
                            &done,
                            &tape.log[from..],
                            &state,
                        );
                    }
                    assert!(done.is_ok(), "{done:?}");
                    let ops = &tape.log[from..];
                    let flush = order == CommitOrder::TwoFlush;
                    let all = homes_of(ops, data.len(), flush);
                    let known: BTreeMap<_, _> = all
                        .iter()
                        .filter(|h| ctx.group.is_dynamic(**h))
                        .map(|h| (*h, *writer.pinned(*h).unwrap()))
                        .collect();
                    sorted(&mut follower, &ctx, writer, ops, &known, &data, order);
                    ledger.abort(plan);
                }
            });
            fate(&mut book, &name, &tape.sim.into_durable(), &ctx).unwrap();
        }
        // One block more than a descriptor may count.
        let ((), tape) = session(&start, &ctx, ALL, |tape, writer, ledger| {
            plant_file(tape, writer, ledger, &ctx).unwrap();
            let mut add = runs(1);
            add.push((1_990, 1, goal + 900, 1));
            let change = Change {
                add,
                drop: vec![],
                tag: 9,
            };
            let from = tape.log.len();
            let done = change_file(tape, writer, ledger, &ctx, order, &change);
            let writes = tape.log[from..]
                .iter()
                .filter(|op| !matches!(op, Op::Read(_)));
            if order == CommitOrder::DataCheck {
                assert!(matches!(done, Err(PlanError::Write(_))), "{done:?}");
                assert_eq!(writes.count(), 0);
            } else {
                assert!(done.is_ok(), "{done:?}");
            }
            let state = states(writer, ledger, &[ctx.group.bitmap_start()]);
            let name = format!("{order:?}, {mode:?}, 257 blocks");
            book.note(&name, &done.map(|_| ()), &tape.log[from..], &state);
        });
        fate(&mut book, "257 blocks", &tape.sim.into_durable(), &ctx).unwrap();
    }
    book.close(include_str!("main/plan-data.txt"));
}

/// A full plan and then plans of three images. Nothing of the first may show in the others.
#[test]
fn a_long_plan_and_then_short_ones() {
    let mut book = Book::new("long-short");
    let (start, ctx) = ground(1_024, 4_000, MODES[1]);
    let base = ctx.group.data_start() + 300;
    let (known, tape) = session(&start, &ctx, ALL, |tape, writer, ledger| {
        let mut follower = Follower::at(writer);
        let mut known = BTreeMap::new();
        for (i, (leaves, lie)) in [
            (248, Lie::Reversed),
            (1, Lie::Sorted),
            (3, Lie::Reversed),
            (248, Lie::Alternating),
        ]
        .into_iter()
        .enumerate()
        {
            let at = |r: &usize| base + 700 * i as u64 + 2 * *r as u64;
            let homes: Vec<_> = ranks(leaves, lie).iter().map(at).collect();
            let mut sheets = Sheets::new(leaves + 2, 4);
            let need = Need::images(leaves as u16 + 2).with(Purpose::TreeGrowth, leaves as u32);
            let mut plan = ledger.begin(tape, writer, sheets.storage(), &need).unwrap();
            let own = fill(tape, writer, ledger, &ctx, &mut plan, &homes);
            let from = tape.log.len();
            let order = CommitOrder::TwoFlush;
            let done = ledger.commit(tape, writer, &mut plan, &[], order).unwrap();
            let ops = &tape.log[from..];
            let all = sorted(&mut follower, &ctx, writer, ops, &own, &[], order);
            book.note(&format!("{i}"), &done, ops, &states(writer, ledger, &all));
            ledger.abort(plan);
            known.extend(own);
        }
        known
    });
    let image = fate(&mut book, "all", &tape.sim.into_durable(), &ctx).unwrap();
    for (home, bytes) in known {
        assert!(peek(&image, home) == bytes, "home {home}");
    }
    book.close(include_str!("main/long-short.txt"));
}

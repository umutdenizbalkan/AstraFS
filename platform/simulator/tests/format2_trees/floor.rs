// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The last item at or before a key, in trees whose separators leave gaps at
//! several levels in a row, and what an error's source makes of it. A parent
//! may name a subtree by a lower key than the subtree's own first separator.

use crate::{
    desk::{Sheets, Writer, session},
    grove::{Kind, OWNER, Shelf, ShelfError, at_rest, context, extent, leaf, mapping, node, owner},
    rig::{Heap, Rng},
    source::{
        Failure, HIGH, TOP, claim, failure, inodes, need, piece, planted, refused, stopped, usable,
    },
};
use astrafs_core::{
    Block,
    format2::{
        Context, Field, Problem,
        alloc::{Allocator, Plan, PlanError},
        inode::mode,
        journal::writer::{Clean, CommitOrder, Transaction},
        mapping::Item,
        tree::{
            Cursor, Directory, ExtentClaim, Extents, Inodes, Orphans, Root, TreeError, lookup,
            lookup_floor,
        },
        view::{Counts, View, ViewError},
    },
};
use astrafs_simulator::{Edge, Fault, Simulator};
use std::collections::BTreeMap;

fn floor<K: Kind>(
    ctx: &Context,
    shelf: &mut Shelf,
    root: &Root<K>,
    key: u64,
) -> (Result<Option<u64>, TreeError<ShelfError>>, Counts) {
    let base = at_rest(ctx, 5);
    let mut view = View::new(shelf, &base);
    // Whatever the page held before does not matter.
    let mut page = [0xa5; 4096];
    let found = lookup_floor(&mut view, root, key, &mut page);
    let found = found.map(|item| item.map(|item| K::key(&item, ctx)));
    (found, view.counts)
}

/// The last of the sorted `keys` that is at most `key`.
fn model(keys: &[u64], key: u64) -> Option<u64> {
    keys.iter().copied().filter(|k| *k <= key).max()
}

const NEST: u64 = 570;

/// Two leaves below two nodes with one child each. The gap below the right
/// one is 20 at the root and 21 in the node.
fn nested(
    ctx: &Context,
    generation: u64,
    seps: [u64; 4],
    left: &[Item],
    right: &[Item],
) -> [(u64, Block); 5] {
    let [a, b, c, d] = seps;
    let n = |at, level, entries: &[(u64, u64)]| {
        (at, node::<Extents>(ctx, at, level, generation, entries))
    };
    [
        n(NEST, 2, &[(a, NEST + 1), (b, NEST + 2)]),
        n(NEST + 1, 1, &[(c, NEST + 3)]),
        n(NEST + 2, 1, &[(d, NEST + 4)]),
        (NEST + 3, mapping(ctx, NEST + 3, generation, left)),
        (NEST + 4, mapping(ctx, NEST + 4, generation, right)),
    ]
}

const GAPS: [u64; 4] = [0, 20, 0, 21];

#[test]
fn a_gap_at_two_levels_leads_to_the_subtree_before() {
    let ctx = context(1_200, 1, 512, 1);
    let blocks = nested(&ctx, 5, GAPS, &[extent(19, &ctx)], &[extent(40, &ctx)]);
    let mut shelf = Shelf::new(blocks.into());
    let root = Extents::root(NEST, 2);
    for (key, want, visits) in [
        (0, None, 3),
        (18, None, 3),
        (19, Some(19), 3),
        // Two blocks to the first gap, or three to the leaf, then two more.
        (20, Some(19), 4),
        (21, Some(19), 5),
        (39, Some(19), 5),
        (40, Some(40), 3),
        (u64::MAX, Some(40), 3),
    ] {
        shelf.reads.clear();
        let (found, counts) = floor(&ctx, &mut shelf, &root, key);
        assert_eq!(found, Ok(want), "key {key}");
        assert_eq!((counts.visits, counts.reads), (visits, visits), "key {key}");
        assert_eq!(shelf.reads.len() as u64, visits);
    }
}

/// Two chains of nodes with one child, up to the full height. In the right
/// one each node starts one key later than its parent says, so every level
/// has its own gap.
#[test]
fn gaps_at_every_level_up_to_the_full_height() {
    let ctx = context(1_200, 1, 512, 1);
    for top in 1..=7u8 {
        let levels = u64::from(top);
        let (left, right) = (600, 650);
        let mut blocks = BTreeMap::new();
        let mut put = |at, block| assert!(blocks.insert(at, block).is_none());
        put(left, leaf::<Extents>(&ctx, left, 5, &[90, 95]));
        put(right, leaf::<Extents>(&ctx, right, 5, &[140]));
        for level in 1..top {
            let l = u64::from(level);
            let down = |side, key| {
                let at = side + l;
                (at, node::<Extents>(&ctx, at, level, 5, &[(key, at - 1)]))
            };
            let (at, block) = down(left, 50 - l);
            put(at, block);
            let (at, block) = down(right, 120 - l);
            put(at, block);
        }
        let entries = [(10, left + levels - 1), (120 - levels, right + levels - 1)];
        put(NEST, node::<Extents>(&ctx, NEST, top, 5, &entries));
        let mut shelf = Shelf::new(blocks);
        let root = Extents::root(NEST, top);
        let mut most = 0;
        for key in (0..150).chain([u64::MAX]) {
            let (found, counts) = floor(&ctx, &mut shelf, &root, key);
            assert_eq!(found, Ok(model(&[90, 95, 140], key)), "{top} {key}");
            assert!(counts.visits <= 2 * levels + 1);
            most = most.max(counts.visits);
            // As cheap as a lookup when the leaf itself has the answer.
            if (90..120 - levels).contains(&key) || key >= 140 {
                assert_eq!(counts.visits, levels + 1);
            }
        }
        // The whole right path, and the left one without the root.
        assert_eq!(most, 2 * levels + 1);
        if top == 7 {
            println!("COST,predecessor at height 8,{most} visits");
        }
    }
}

/// One subtree while the tree is built.
struct Part {
    /// Its separator, not above its own first one.
    key: u64,
    address: u64,
    /// The last item before the subtree.
    before: Option<u64>,
}

/// Compare with a sorted list. Every node of every level has its own
/// separator, anywhere between the item before it and its first child's.
fn against_a_sorted_list<K: Kind>(seed: u64) {
    let ctx = context(1_200, 1, 512, 1);
    let mut dice = Rng(seed);
    let (mut fallbacks, mut most) = (0, 0);
    for round in 0..if cfg!(debug_assertions) { 40 } else { 160 } {
        let top = (round % 8) as u8;
        let mut next = ctx.group.data_start();
        let mut address = || {
            next += 1;
            next
        };
        let (mut blocks, mut keys, mut row) = (BTreeMap::new(), Vec::new(), Vec::new());
        let mut seps = Vec::new();
        let mut last: Option<u64> = None;
        let count = if top == 0 { 1 } else { 2 + dice.below(7) };
        for _ in 0..count {
            let mut own = Vec::new();
            for _ in 0..1 + dice.below(4) {
                // At least three apart, as extents need.
                let key = last.map_or(1, |l| l + 3) + dice.below(12);
                own.push(key);
                last = Some(key);
            }
            let at = address();
            blocks.insert(at, leaf::<K>(&ctx, at, 5, &own));
            let before: Option<u64> = keys.last().copied();
            let low = before.map_or(0, |b| b + 1);
            row.push(Part {
                key: own[0] - dice.below(own[0] - low + 1),
                address: at,
                before,
            });
            keys.extend(own);
        }
        for level in 1..=top {
            let mut above = Vec::new();
            let mut rest = &row[..];
            while !rest.is_empty() {
                // The root takes all. Below it at least two nodes remain.
                let take = if level == top {
                    rest.len()
                } else {
                    let spare = rest.len() - usize::from(above.is_empty());
                    1 + dice.below(spare.clamp(1, 3) as u64) as usize
                };
                let (own, others) = rest.split_at(take);
                rest = others;
                let entries: Vec<_> = own.iter().map(|p| (p.key, p.address)).collect();
                seps.extend(entries.iter().map(|e| e.0));
                let at = address();
                blocks.insert(at, node::<K>(&ctx, at, level, 5, &entries));
                let low = own[0].before.map_or(0, |b| b + 1);
                above.push(Part {
                    key: own[0].key - dice.below(own[0].key - low + 1),
                    address: at,
                    before: own[0].before,
                });
            }
            row = above;
        }
        assert_eq!(row.len(), 1);
        let root = K::root(row[0].address, top);
        let mut shelf = Shelf::new(blocks);
        let near = |k: &u64| [k.saturating_sub(1), *k, k + 1];
        let mut asked: Vec<_> = keys.iter().chain(&seps).flat_map(near).collect();
        asked.extend([0, u64::MAX]);
        for key in asked {
            let (found, counts) = floor(&ctx, &mut shelf, &root, key);
            assert_eq!(found, Ok(model(&keys, key)), "seed {seed:#x} {round} {key}");
            let height = u64::from(top) + 1;
            assert!(counts.visits < 2 * height);
            fallbacks += u64::from(counts.visits > height);
            most = most.max(counts.visits);
        }
    }
    println!(
        "SEED,{:?},{seed:#x},fallbacks {fallbacks},most {most}",
        K::MAGIC
    );
    assert!(fallbacks > 100 && most > 8);
}

#[test]
fn predecessors_against_a_sorted_list() {
    against_a_sorted_list::<Extents>(0x2c31);
    against_a_sorted_list::<Inodes>(0x2c32);
    against_a_sorted_list::<Orphans>(0x2c33);
    against_a_sorted_list::<Directory>(0x2c34);
}

/// A failed read at each step of both paths is only a read error. The same
/// question gives the right answer afterwards.
#[test]
fn a_failed_read_can_be_repeated() {
    let ctx = context(1_200, 1, 512, 1);
    let blocks = nested(&ctx, 5, GAPS, &[extent(19, &ctx)], &[extent(40, &ctx)]);
    let mut shelf = Shelf::new(blocks.into());
    let root = Extents::root(NEST, 2);
    let (found, _) = floor(&ctx, &mut shelf, &root, 21);
    assert_eq!(found, Ok(Some(19)));
    let path = shelf.reads.clone();
    assert_eq!(path, [NEST, NEST + 2, NEST + 4, NEST + 1, NEST + 3]);
    for bad in path {
        shelf.bad = Some(bad);
        let (found, _) = floor(&ctx, &mut shelf, &root, 21);
        assert!(
            matches!(
                found,
                Err(TreeError::View(ViewError::Read { error, .. })) if error == ShelfError(bad)
            ),
            "{found:?}"
        );
        shelf.bad = None;
        assert_eq!(floor(&ctx, &mut shelf, &root, 21).0, Ok(Some(19)));
    }
}

/// Commit the nested tree as the mapping of inode 77. Without a checkpoint
/// only the pins have it, and the homes stay empty.
fn plant(
    sim: &mut Simulator,
    writer: &mut Writer<'_>,
    ctx: &Context,
    left: &[Item],
    right: &[Item],
    checkpoint: bool,
) {
    let n = writer.next_sequence().unwrap();
    let tree = nested(ctx, n, GAPS, left, right);
    let record = inodes(ctx, HIGH, n, &[owner(mode::S_IFREG, NEST, 2)]);
    let mut images: Vec<_> = tree.iter().map(|(at, block)| (*at, block)).collect();
    images.insert(0, (HIGH, &record));
    let transaction = Transaction {
        images: &images,
        data: &[],
        freed: &[],
        order: CommitOrder::TwoFlush,
    };
    writer.commit(sim, &transaction).unwrap();
    if checkpoint {
        writer.checkpoint(sim, Clean::Never).unwrap();
    }
}

/// Stage new versions of blocks that keep their addresses. The key leads to
/// the old one, whose depth is the last value.
fn stage(
    sim: &mut Simulator,
    writer: &Writer<'_>,
    ledger: &mut Allocator<'_>,
    plan: &mut Plan<'_, Heap>,
    edits: &[(u64, usize, &Block)],
) {
    for (key, depth, block) in edits {
        let mut page = [0; 4096];
        let root = Extents::root(NEST, 2);
        let old = {
            let mut view = View::new(sim, writer);
            let found = lookup(&mut view, &root, *key, &mut page).unwrap();
            *found.path().nth(*depth).unwrap()
        };
        let put: Result<(), Failure> = ledger.put(writer, plan, &old, block);
        put.unwrap();
    }
}

fn extent_at(view: &mut View<'_, Simulator>, ctx: &Context, key: u64) -> ExtentClaim {
    let mut pages = [[0; 4096]; 3];
    let mut cursor = Cursor::seek(view, &Extents::root(NEST, 2), key, &mut pages).unwrap();
    assert_eq!(Extents::raw(&cursor.next(view).unwrap().unwrap()), key);
    cursor.extent(ctx).unwrap()
}

/// A plan has split [19, 22) at 21 and put the second piece into the right
/// leaf. The bitmap calls its block free. Its committed owner lies before two
/// gaps. An extent at 24, which only the plan has, stays with the plan.
#[test]
fn a_split_across_nested_gaps_keeps_its_owner() {
    let (image, ctx) = planted(&[10], &[40]);
    for checkpoint in [false, true] {
        for (key, committed) in [(21, true), (24, false)] {
            let mut sim = Simulator::reopen(image.clone());
            session(&mut sim, &ctx, |sim, writer, ledger| {
                let (left, right) = ([extent(19, &ctx)], [extent(40, &ctx)]);
                plant(sim, writer, &ctx, &left, &right, checkpoint);
                let mut sheets = Sheets::new(8, 1);
                let mut plan = ledger
                    .begin(sim, writer, sheets.storage(), &need())
                    .unwrap();
                let g = plan.sequence();
                let first = mapping(&ctx, NEST + 3, g, &[piece(19, 0, 2, &ctx)]);
                let pieces = [piece(19, 2, 1, &ctx), extent(24, &ctx), extent(40, &ctx)];
                let second = mapping(&ctx, NEST + 4, g, &pieces);
                stage(
                    sim,
                    writer,
                    ledger,
                    &mut plan,
                    &[(19, 2, &first), (40, 2, &second)],
                );
                let mut view = plan.view(sim, writer).unwrap();
                let claim = extent_at(&mut view, &ctx, key);
                let free = ledger.release_extent(sim, writer, &mut plan, &claim);
                refused(free, &plan);
                assert_eq!(writer.is_stopped(), committed);
                ledger.abort(plan);
                if committed {
                    stopped(sim, writer, ledger);
                } else {
                    usable(sim, writer, ledger, &ctx, &[19, 40]);
                }
            })
            .unwrap();
        }
    }
}

/// [19, 23) and [22, 25) overlap at home. A plan has split the first one at
/// 21 and moved the separators to 22, so its walk compares 21 with 22. With
/// [19, 22) at home the same edit is the plan's own mistake.
#[test]
fn an_overlap_across_nested_gaps_keeps_its_source() {
    let (image, ctx) = planted(&[10], &[40]);
    let long = piece(19, 0, 4, &ctx);
    for checkpoint in [false, true] {
        for committed in [true, false] {
            let mut sim = Simulator::reopen(image.clone());
            session(&mut sim, &ctx, |sim, writer, ledger| {
                let left = if committed { long } else { extent(19, &ctx) };
                plant(sim, writer, &ctx, &[left], &[extent(22, &ctx)], checkpoint);
                let mut sheets = Sheets::new(8, 1);
                let mut plan = ledger
                    .begin(sim, writer, sheets.storage(), &need())
                    .unwrap();
                let pieces = [piece(19, 0, 2, &ctx), piece(19, 2, 2, &ctx)];
                let seps = [0, 22, 0, 22];
                let new = nested(&ctx, plan.sequence(), seps, &pieces, &[extent(22, &ctx)]);
                let edits = [(22, 0, &new[0].1), (22, 1, &new[2].1), (19, 2, &new[3].1)];
                stage(sim, writer, ledger, &mut plan, &edits);
                let mut view = plan.view(sim, writer).unwrap();
                let mut pages = [[0; 4096]; 3];
                let root = Extents::root(NEST, 2);
                let mut cursor = Cursor::seek(&view, &root, 0, &mut pages).unwrap();
                let mut seen = Vec::new();
                let error = cursor.take(&mut view, 9, |i| seen.push(Extents::raw(&i)));
                assert_eq!(seen, [19, 21]);
                let error = failure(error.unwrap_err());
                assert_eq!((error.0, error.1), (Some(NEST + 4), Field::Key));
                let overlap = Problem::Overlap {
                    previous_end: 23,
                    start: 22,
                };
                assert_eq!(error.2, overlap);
                assert_eq!(writer.is_stopped(), committed);
                ledger.abort(plan);
                if committed {
                    stopped(sim, writer, ledger);
                } else {
                    usable(sim, writer, ledger, &ctx, &[19, 22]);
                }
            })
            .unwrap();
        }
    }
}

/// Every read of a release fails once, those of the second path included. No
/// failure decides anything, and the retry finds the committed owner.
#[test]
fn a_failed_second_path_leaves_the_owner_open() {
    let (image, ctx) = planted(&[10], &[40]);
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, _| {
        let (left, right) = ([extent(19, &ctx)], [extent(40, &ctx)]);
        plant(sim, writer, &ctx, &left, &right, true);
    })
    .unwrap();
    let image = sim.into_durable();
    for skip in 0..40 {
        let mut sim = Simulator::reopen(image.clone());
        let (_, reads) = session(&mut sim, &ctx, |sim, writer, ledger| {
            let mut sheets = Sheets::new(8, 1);
            let mut plan = ledger
                .begin(sim, writer, sheets.storage(), &need())
                .unwrap();
            let g = plan.sequence();
            // The plan has edited the inode as well, so its root is compared.
            let old = claim::<Inodes>(sim, writer, TOP, OWNER.0, 1);
            let record = inodes(&ctx, HIGH, g, &[owner(mode::S_IFREG, NEST, 2)]);
            let put: Result<(), Failure> = ledger.put(writer, &mut plan, &old, &record);
            put.unwrap();
            let first = mapping(&ctx, NEST + 3, g, &[piece(19, 0, 2, &ctx)]);
            let pieces = [piece(19, 2, 1, &ctx), extent(40, &ctx)];
            let second = mapping(&ctx, NEST + 4, g, &pieces);
            stage(
                sim,
                writer,
                ledger,
                &mut plan,
                &[(19, 2, &first), (40, 2, &second)],
            );
            let mut view = plan.view(sim, writer).unwrap();
            let claim = extent_at(&mut view, &ctx, 21);
            let from = sim.trace().len();
            sim.inject_at(from + skip, Fault::Io(Edge::Before)).unwrap();
            let first = ledger.release_extent(sim, writer, &mut plan, &claim);
            let done = !matches!(first, Err(PlanError::View(ViewError::Read { .. })));
            let reads = sim.trace().len() - from - 1;
            if done {
                refused(first, &plan);
            } else {
                assert!(!writer.is_stopped() && plan.released().is_empty());
                let again = ledger.release_extent(sim, writer, &mut plan, &claim);
                refused(again, &plan);
            }
            assert!(writer.is_stopped());
            ledger.abort(plan);
            stopped(sim, writer, ledger);
            done.then_some(reads)
        })
        .unwrap();
        if let Some(reads) = reads {
            println!("COST,owner before two gaps,{reads} reads");
            // Five find the committed root and the plan's, whose inode leaf
            // is staged. Five are the two paths of the mapping tree.
            assert_eq!((reads, skip), (10, 11));
            return;
        }
    }
    panic!("the search for the owner does not end");
}

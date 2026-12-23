// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Test E of the requirements: the orphan tree as it grows, changes and goes away.

use crate::{
    bench::{DIGESTS, MODES, PLAIN, survives},
    lab::{Lab, lab, lab_with, restart_and_finish},
    model::{BLOCK, FileOp},
    plant::{Plant, Plot, chain, packed, spine},
    rig::Rng,
    world::{ORDERS, Op, State, fresh, name, sized, state_of},
};
use astrafs_core::format2::{Context, names::NameError, query::FileError, reclaim::Reclaimed};
use astrafs_simulator::{Image, Simulator};

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;

fn shuffled(rng: &mut Rng, mut all: Vec<u64>) -> Vec<u64> {
    for i in (1..all.len()).rev() {
        all.swap(i, rng.below(i as u64 + 1) as usize);
    }
    all
}

fn occupancy(state: &State) -> String {
    let leaves = state.orphan_blocks.1.max(1);
    format!(
        "orphans={},height={},blocks={},leaves={},in a leaf={}",
        state.orphans.len(),
        if state.orphan_root.0 == 0 {
            0
        } else {
            state.orphan_root.1 + 1
        },
        state.orphan_blocks.0,
        state.orphan_blocks.1,
        state.orphans.len() / leaves,
    )
}

/// 500 open files lose their names in any order. Then they are closed in any order,
/// with other files that lose their names in between, and the worker takes them one by
/// one. The inode of each record has its own checks in the reader of the raw blocks.
#[test]
fn the_tree_grows_and_goes_away() {
    const FILES: u64 = 500;
    for (mode, seed) in MODES.into_iter().zip(0x3d01..) {
        let mut rng = Rng(seed);
        let (new, ctx) = fresh(2_000, mode.order);
        let new = if mode == PLAIN {
            crate::bench::clean(2_000, mode, 0).0
        } else {
            new
        };
        let ((), image) = lab_with(&new, &ctx, mode, 600, |l| {
            let all: Vec<u64> = (0..FILES).map(|i| l.b.w.make(create(i))).collect();
            all.iter().for_each(|n| l.try_open(*n).unwrap());
            let mut highest = 0;
            for (i, n) in (1..).zip(shuffled(&mut rng, all.clone())) {
                l.name(&unlink(n - 2)).unwrap();
                if i % 25 == 0 || i < 4 {
                    let state = l.state();
                    assert_eq!(state.orphans.len(), i);
                    highest = highest.max(state.orphan_root.1);
                }
            }
            println!("ORPHAN TREE,{mode:?},{}", occupancy(&l.state()));
            assert_eq!(highest, 1);
            assert_eq!(l.checked(), Reclaimed::Passed, "a bounded search");
            while l.checked() != Reclaimed::Idle {}

            let mut left = FILES as usize;
            for (i, n) in (0..).zip(shuffled(&mut rng, all)) {
                l.close(n);
                if i % 5 == 0 {
                    // Another one comes in between.
                    let more = l.b.w.make(create(FILES + i));
                    l.try_open(more).unwrap();
                    l.name(&unlink(FILES + i)).unwrap();
                    left += 1;
                    if i % 50 == 0 {
                        assert_eq!(l.state().orphans.len(), left);
                    }
                }
                let removed = |done| matches!(done, Reclaimed::Removed { inode, .. } if inode == n);
                if i % 50 == 0 {
                    while !removed(l.checked()) {}
                } else {
                    while !removed(l.reclaim().unwrap()) {}
                }
                left -= 1;
            }
            assert_eq!(left as u64, FILES / 5);
            assert_eq!(l.state().orphans.len(), left);
        });
        // The rest after a restart. The tree is the same before and after it.
        let (state, steps, _) = restart_and_finish(&image, &ctx, mode);
        assert_eq!(steps as u64, FILES / 5);
        assert_eq!((state.inodes.len(), state.used.len()), (1, 1));
    }
}

fn create(i: u64) -> Op {
    Op::Create(1, name(i, 9))
}
fn unlink(i: u64) -> Op {
    Op::Unlink(1, name(i, 9))
}

/// The records change in place: from a truncate to both, and to an unlinked file.
/// They stand among others in more than one leaf.
#[test]
fn records_change_in_place() {
    let (image, ctx) = crate::lab::fragmented(DIGESTS, 100, 8);
    let ((), image) = lab_with(&image, &ctx, DIGESTS, 200, |l| {
        l.b.learn(2);
        l.open(2);
        for i in 0..150 {
            let n = l.b.w.make(create(i));
            l.try_open(n).unwrap();
            l.name(&unlink(i)).unwrap();
        }
        assert_eq!(l.state().orphan_root.1, 1);
        let cut = FileOp::Truncate(30 * BLOCK);
        assert_eq!(l.chunk(2, &cut), Ok(1));
        assert_eq!(l.state().orphans[&2].0, 2);
        l.name(&crate::lab::unlink("file0")).unwrap();
        assert_eq!(l.state().orphans[&2].0, 3);
        while l.checked() != Reclaimed::Idle {}
        let state = l.state();
        assert_eq!((state.orphans[&2], state.orphans.len()), ((1, 0), 151));
    });
    let (_, steps, _) = restart_and_finish(&image, &ctx, DIGESTS);
    assert_eq!(steps, 151);
}

/// Files 2 and up, of which the ones in `orphans` have no name.
pub fn orphanage(ctx: &Context, files: u64, orphans: Vec<u64>, plot: Plot) -> Plant {
    let mut plant = Plant::new(ctx, files);
    let named: Vec<_> = (2..files + 2)
        .filter(|n| orphans.binary_search(n).is_err())
        .collect();
    let mut lines: Vec<_> = named
        .iter()
        .map(|n| (plant.key(&name(n - 2, 9), 0), *n, 8, name(n - 2, 9)))
        .collect();
    lines.sort_unstable();
    if !lines.is_empty() {
        let plot = packed(lines.len(), 100);
        plant.dirs.insert(1, (lines, plot));
    }
    plant.orphans = Some((orphans.into_iter().map(|n| (n, 1, 0)).collect(), plot));
    plant.count_links();
    plant
}

/// An orphan tree whose blocks are full on the way to one place, and a named file whose
/// record belongs there.
pub fn full_path(level: u8, dynamic: u64) -> (Image, Context, u64) {
    let count = 250 * u64::from(level) + 125;
    let plot = spine(level, 251, 125, 125);
    let (new, ctx) = fresh(dynamic, ORDERS[0]);
    // Every second number in the full leaf is free, and its file has a name.
    let first = 125 * u64::from(level);
    let all = (0..count).map(|i| 2 + i + i.saturating_sub(first).min(125));
    let image = orphanage(&ctx, count + 125, all.collect(), plot).image(&new);
    (image, ctx, first + 3)
}

/// The largest insertion of each height: each block on the way and the root split.
/// The record then goes again, and at the greatest height a ninth level is refused
/// before a change.
fn split_everything(level: u8) {
    let (image, ctx, file) = full_path(level, 20_000);
    let before = state_of(&image, &ctx);
    assert_eq!(before.orphan_root.1, level);
    assert_eq!(before.inodes[&file].links, 1);
    let (state, image) = lab(&image, &ctx, PLAIN, |l| {
        l.open(file);
        let op = unlink(file - 2);
        if level == 7 {
            let result = l.name(&op);
            assert_eq!(result, Err(FileError::Inode(NameError::Height)));
            assert!(l.state() == before);
            return before.clone();
        }
        l.name(&op).unwrap();
        let state = l.state();
        assert_eq!(state.orphan_root.1, level + 1);
        let grown = state.orphan_blocks.0 - before.orphan_blocks.0;
        assert_eq!(grown, u64::from(level) + 2);
        println!(
            "ORPHAN SPLIT,height={},new blocks={grown},images={},budget=53",
            level + 2,
            l.b.last.images
        );
        assert!(l.b.last.images <= 53);
        l.close(file);
        // The worker is asked for this one alone.
        let opens = &mut l.opens;
        let done =
            l.b.plan(|files, plan, _| files.reclaim_inode(plan, opens, file));
        assert!(matches!(done, Ok(Reclaimed::Removed { .. })));
        l.state()
    });
    assert_eq!(state.orphans, before.orphans);
    survives(&image, &ctx, &state);
}

#[test]
fn full_paths_split_up_to_height_five() {
    (0..4).for_each(split_everything);
}

#[test]
fn full_paths_split_at_the_greatest_heights() {
    (4..8).for_each(split_everything);
}

/// Two chains under one root, each block in a bitmap block of its own. The removal of
/// one orphan empties a chain of the orphan tree and one of the inode tree, and both
/// trees give up all their levels.
#[test]
fn the_tallest_trees_collapse_with_the_last_part() {
    for level in 1..=7 {
        let two = |items| Plot::Node(vec![chain(level - 1, items), chain(level - 1, 1)]);
        let (new, ctx) = fresh(36 * 32_224, ORDERS[0]);
        let mut plant = orphanage(&ctx, 2, vec![2, 3], two(1));
        plant.step = 32_225;
        plant.inode_plot = two(2);
        let image = plant.image(&new);
        let before = state_of(&image, &ctx);
        let (state, image) = lab(&image, &ctx, PLAIN, |l| {
            // Only the last one.
            let opens = &mut l.opens;
            let done =
                l.b.plan(|files, plan, _| files.reclaim_inode(plan, opens, 3))
                    .unwrap();
            let state = l.state();
            crate::lab::moved_on(&before, &state, done);
            assert_eq!((state.orphan_root.1, state.inode_root.1), (0, 0));
            println!(
                "ORPHAN COLLAPSE,height={},freed={},images={},budget=49",
                level + 1,
                l.b.w.last.freed,
                l.b.last.images
            );
            assert_eq!(l.b.w.last.freed, 4 * u64::from(level));
            assert!(l.b.last.images <= 49);
            assert_eq!(l.finish_checked(), 1);
            l.state()
        });
        assert_eq!((state.inodes.len(), state.orphan_root), (1, (0, 0)));
        survives(&image, &ctx, &state);
    }
}

fn any_plot(rng: &mut Rng, level: u8, is_root: bool) -> Plot {
    if level == 0 {
        return Plot::Leaf(1 + rng.below(6) as usize);
    }
    let least = 1 + u64::from(is_root);
    let width = least + if rng.below(3) == 0 { rng.below(3) } else { 0 };
    Plot::Node(
        (0..width)
            .map(|_| any_plot(rng, level - 1, false))
            .collect(),
    )
}

/// Trees of each height and any shape. Names go, files are closed and the worker works,
/// in any order. The set of records follows from the names and the uses alone.
#[test]
fn random_changes_in_tall_trees() {
    const SEED: u64 = 0x3d31;
    let mut rng = Rng(SEED);
    let mut heights = [0; 8];
    let mut most = 0;
    for round in 0..sized(56) {
        let plot = any_plot(&mut rng, (round % 7) as u8 + 1, true);
        let count = plot.items() as u64;
        let (new, ctx) = fresh(1_500, ORDERS[0]);
        let files = 2 * count + 40;
        let mut all = shuffled(&mut rng, (2..files + 2).collect());
        let mut named = all.split_off(count as usize);
        all.sort_unstable();
        let mut want: std::collections::BTreeSet<_> = all.iter().copied().collect();
        let image = orphanage(&ctx, files, all, plot).image(&new);
        let (state, image) = lab_with(&image, &ctx, PLAIN, 400, |l| {
            // The worker must leave some of them alone. A restart has ended every use.
            for _ in 0..50 {
                match rng.below(5) {
                    0..=2 if !named.is_empty() => {
                        let n = named.swap_remove(rng.below(named.len() as u64) as usize);
                        l.open(n);
                        l.name(&unlink(n - 2)).unwrap();
                        want.insert(n);
                    }
                    3 if !l.handles.is_empty() => {
                        let at = rng.below(l.handles.len() as u64) as usize;
                        let n = *l.handles.keys().nth(at).unwrap();
                        l.close(n);
                    }
                    _ => {
                        if let Reclaimed::Removed { inode, .. } = l.checked() {
                            assert!(want.remove(&inode) && !l.handles.contains_key(&inode));
                        }
                    }
                }
                let state = l.state();
                assert!(state.orphans.keys().eq(want.iter()));
                heights[usize::from(state.orphan_root.1)] += 1;
                most = most.max(l.b.last.images);
            }
            l.state()
        });
        survives(&image, &ctx, &state);
        if round < 8 {
            restart_and_finish(&image, &ctx, PLAIN);
        }
    }
    println!("ORPHAN RANDOM,seed={SEED:#x},steps at height 1 to 8={heights:?},most images={most}");
    assert!(heights[1..].iter().all(|n| *n > 0));
}

/// `count` orphans in use before one that is not. Each call reads four leaves at most
/// and the search for the next one goes on behind the last.
#[test]
fn orphans_in_use_do_not_hold_up_others() {
    let (new, ctx) = fresh(3_000, ORDERS[0]);
    let count = 1_200;
    let ((), _) = lab_with(
        &new,
        &ctx,
        PLAIN,
        1_300,
        |l: &mut L<'_, '_, '_, '_, '_, '_>| {
            let all: Vec<_> = (0..count).map(|i| l.b.w.make(create(i))).collect();
            for n in &all {
                l.try_open(*n).unwrap();
                l.name(&unlink(n - 2)).unwrap();
            }
            let state = l.state();
            println!("ORPHAN LINE,{}", occupancy(&state));
            // One at the end, one at the start and one in the middle, while the worker is
            // anywhere.
            let mut most = 0;
            for at in [count - 1, 0, count / 2] {
                let n = all[at as usize];
                l.close(n);
                let mut calls = 0;
                loop {
                    let done = l.reclaim().unwrap();
                    calls += 1;
                    most = most.max(l.b.w.last.walks.visits);
                    match done {
                        Reclaimed::Removed { inode, .. } => {
                            assert_eq!(inode, n);
                            break;
                        }
                        Reclaimed::Passed => {}
                        other => panic!("{other:?}"),
                    }
                }
                assert!(calls as usize <= state.orphan_blocks.1.div_ceil(4) + 2);
                println!("SEARCH,eligible={at} of {count},calls={calls}");
            }
            println!("SEARCH,most blocks of a call={most}");
            // The worker takes turns between files that have several parts each.
            l.close_all();
            let mut last = 0;
            for _ in 0..100 {
                if let Reclaimed::Removed { inode, .. } = l.reclaim().unwrap() {
                    assert!(inode > last || last == count + 1, "{inode} after {last}");
                    last = inode;
                }
            }
        },
    );
}

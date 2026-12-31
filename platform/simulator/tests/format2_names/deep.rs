// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Trees of every height up to eight, from planted shapes: the largest splits,
//! the largest contractions and random changes between them.

use crate::{
    plant::{Line, Plant, Plot, chain, spine},
    rig::Rng,
    world::{Done, ORDERS, Op, State, fresh, name, on, recovered, sized, state_of},
};
use astrafs_core::format2::{Context, alloc::Operation, names::NameError};

/// Names in the order of their real keys: `before` short ones, `long` ones of
/// 255 bytes, `after` short ones, all without a gap between the long ones. The
/// last value is one more long name that belongs in the middle.
fn names(plant: &Plant, before: usize, long: usize, after: usize) -> (Vec<Vec<u8>>, Vec<u8>) {
    let sorted = |tags: std::ops::Range<u64>, length| {
        let mut out: Vec<_> = tags
            .map(|i| {
                let n = name(i, length);
                (plant.key(&n, 0), n)
            })
            .collect();
        out.sort_unstable();
        out
    };
    let many = 4 * (before + after + 20) as u64;
    let short = sorted(0..many, 6);
    let mut wide = sorted(many..many + 400, 255);
    let from = 200 - long / 2;
    let mut middle: Vec<_> = wide.drain(from..=from + long).collect();
    let (low, high) = (middle[0].0, middle[long].0);
    let new = middle.remove(long / 2).1;
    let mut out: Vec<_> = short
        .iter()
        .filter(|n| n.0 < low)
        .take(before)
        .cloned()
        .collect();
    out.extend(middle);
    out.extend(short.iter().filter(|n| n.0 > high).take(after).cloned());
    assert_eq!(out.len(), before + long + after);
    (out.into_iter().map(|n| n.1).collect(), new)
}

fn files(plant: &Plant, names: Vec<Vec<u8>>, inode: impl Fn(usize) -> u64) -> Vec<Line> {
    let line = |(i, n): (usize, Vec<u8>)| (plant.key(&n, 0), inode(i), 8, n);
    names.into_iter().enumerate().map(line).collect()
}

/// Both trees have `level` levels of nodes, and every block on the way of the
/// next creation is full.
pub fn full_paths(level: u8) -> (astrafs_simulator::Image, Context, Vec<u8>) {
    let count = 250 * usize::from(level) + 14;
    let (new, ctx) = fresh(20_000, ORDERS[0]);
    let mut plant = Plant::new(&ctx, count as u64);
    plant.inode_plot = spine(level, 251, 250, 15);
    let side = 125 * usize::from(level);
    let (all, next) = names(&plant, side, 14, side);
    let lines = files(&plant, all, |i| 2 + i as u64);
    plant.dirs.insert(1, (lines, spine(level, 251, 125, 14)));
    plant.count_links();
    (plant.image(&new), ctx, next)
}

/// The largest creation of each height: all blocks of both paths split, and
/// both roots.
fn split_everything(level: u8) {
    let (image, ctx, next) = full_paths(level);
    let before = state_of(&image, &ctx);
    assert_eq!(before.inode_root.1, level);
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        if level == 7 {
            // A ninth level. Nothing is published and nothing stays promised.
            for op in [Op::Create(1, next.clone()), Op::Mkdir(1, next.clone())] {
                let sequence = w.writer.newest();
                assert_eq!(w.run(&op), Err(NameError::Height));
                assert_eq!(w.writer.newest(), sequence);
                assert_eq!(w.state(), before);
            }
            assert_eq!(w.run(&Op::Link(2, 1, next.clone())), Err(NameError::Height));
            return;
        }
        assert!(matches!(
            w.run(&Op::Create(1, next.clone())),
            Ok(Done::New(_))
        ));
        let state = w.state();
        assert_eq!(state.inode_root.1, level + 1);
        assert_eq!(state.inodes[&1].tree.unwrap().1, level + 1);
        // One new block for each block of both paths and for both roots.
        let new = 2 * (u64::from(level) + 2);
        assert_eq!(w.last.allocated, new);
        assert_eq!(state.used.len(), before.used.len() + new as usize);
        assert!(w.last.images <= usize::from(Operation::Create.images()));
        println!(
            "DEEP SPLIT,height={},allocated={new},images={},budget={}",
            level + 1,
            w.last.images,
            Operation::Create.images(),
        );
        for (key, entry) in &before.names[&1] {
            assert_eq!(state.names[&1].get(key), Some(entry));
        }
        // And back.
        w.run(&Op::Unlink(1, next.clone())).unwrap();
        let after = w.state();
        assert_eq!(after.names, before.names);
    });
    recovered(&image, &ctx);
}

#[test]
fn full_paths_split_up_to_height_four() {
    (0..4).for_each(split_everything);
}

#[test]
fn full_paths_split_at_heights_five_and_six() {
    (4..6).for_each(split_everything);
}

#[test]
fn full_paths_split_at_height_seven() {
    split_everything(6);
}

#[test]
fn a_ninth_level_is_refused() {
    split_everything(7);
}

/// Files 2 and 3 with their names in the order of the keys. Both trees are two chains of
/// `level` levels.
pub fn two_chains(level: u8) -> (astrafs_simulator::Image, Context, [Vec<u8>; 2]) {
    let two = |items| Plot::Node(vec![chain(level - 1, items), chain(level - 1, 1)]);
    let (new, ctx) = fresh(36 * 32_224, ORDERS[0]);
    let mut plant = Plant::new(&ctx, 2);
    plant.step = 32_225;
    plant.inode_plot = two(2);
    let mut all = [b"one".to_vec(), b"two".to_vec()];
    all.sort_by_key(|n| plant.key(n, 0));
    let lines = files(&plant, all.to_vec(), |i| 2 + i as u64);
    plant.dirs.insert(1, (lines, two(1)));
    plant.count_links();
    (plant.image(&new), ctx, all)
}

/// Both trees are two chains of nodes with one child each. The removal of one
/// name empties one chain and leaves nothing of the other but its leaf.
/// Consecutive blocks lie in different bitmap blocks.
#[test]
fn the_tallest_trees_collapse_in_one_step() {
    for level in 1..=7 {
        let (image, ctx, [_, last]) = two_chains(level);
        let before = state_of(&image, &ctx);
        let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
            w.run(&Op::Unlink(1, last.clone())).unwrap();
            let state = w.state();
            assert_eq!(state.inode_root.1, 0);
            assert_eq!(state.inodes[&1].tree.unwrap().1, 0);
            assert_eq!(state.used.len(), 2);
            assert_eq!(w.last.freed, before.used.len() as u64 - 2);
            assert_eq!(w.last.freed, 4 * u64::from(level));
            assert!(w.last.images <= usize::from(Operation::Unlink.images()));
            println!(
                "DEEP COLLAPSE,height={},freed={},images={},budget={}",
                level + 1,
                w.last.freed,
                w.last.images,
                Operation::Unlink.images(),
            );
        });
        recovered(&image, &ctx);
    }
}

/// Every node on the path is at the threshold and merges with its neighbor.
#[test]
fn sparse_paths_merge_at_every_level() {
    for level in 1..=6u8 {
        // Level by level: a sibling and the path, 84 children each at the most.
        fn pair(level: u8) -> Plot {
            match level {
                0 => Plot::Leaf(5),
                _ => {
                    let mut row: Vec<_> = (0..82).map(|_| chain(level - 1, 1)).collect();
                    row.push(sparse(level - 1));
                    row.push(pair(level - 1));
                    Plot::Node(row)
                }
            }
        }
        /// A sibling that has just enough room to merge.
        fn sparse(level: u8) -> Plot {
            match level {
                0 => Plot::Leaf(5),
                _ => Plot::Node((0..84).map(|_| chain(level - 1, 1)).collect()),
            }
        }
        let plot = Plot::Node(vec![sparse(level - 1), pair(level - 1)]);
        let count = plot.items();
        let (new, ctx) = fresh(20_000, ORDERS[0]);
        let mut plant = Plant::new(&ctx, count as u64 - 1);
        plant.inode_plot = plot;
        // The last file is the one to go. Its entry is alone in its leaf.
        let all: Vec<_> = (2..=count as u64).map(|i| name(i, 6)).collect();
        let last = all.last().unwrap().clone();
        let mut lines = files(&plant, all, |i| 2 + i as u64);
        lines.sort_unstable();
        plant
            .dirs
            .insert(1, (lines, crate::plant::packed(count - 1, 60)));
        plant.count_links();
        let image = plant.image(&new);
        let before = state_of(&image, &ctx);
        assert_eq!(before.inode_root.1, level);
        let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
            w.run(&Op::Unlink(1, last.clone())).unwrap();
            let state = w.state();
            assert_eq!(state.inode_root.1, level - 1, "the root gave way");
            assert_eq!(
                state.inode_blocks,
                before.inode_blocks - usize::from(level) - 1
            );
            println!("DEEP MERGE,height={},images={}", level + 1, w.last.images);
        });
        recovered(&image, &ctx);
    }
}

/// A random shape of `level` levels. Uneven, with chains and wide nodes.
fn random_plot(rng: &mut Rng, level: u8, is_root: bool, most: usize) -> Plot {
    if level == 0 {
        return Plot::Leaf(1 + rng.below(most as u64) as usize);
    }
    let least = u64::from(is_root) + 1;
    let width = least + if rng.below(3) == 0 { rng.below(3) } else { 0 };
    let next = |_| random_plot(rng, level - 1, false, most);
    Plot::Node((0..width).map(next).collect())
}

/// Random creations, removals and renames in tall, uneven trees. The checker
/// reads every block after each step, and the names must match a plain list.
#[test]
fn random_changes_in_tall_trees() {
    const SEED: u64 = 0x3c31;
    let mut rng = Rng(SEED);
    let mut levels = [0; 8];
    let mut operations = 0;
    for round in 0..sized(84) as u8 {
        let level = 1 + round % 7;
        let inode_plot = random_plot(&mut rng, level, true, 15);
        let count = inode_plot.items();
        // The names share a deep tree too, dealt to equal shares.
        let mut dir_plot = random_plot(&mut rng, 7 - round % 6, true, 12);
        while dir_plot.items() != count - 1 {
            if dir_plot.items() < count - 1 {
                let more = random_plot(&mut rng, 7 - round % 6 - 1, false, 1);
                let Plot::Node(row) = &mut dir_plot else {
                    panic!()
                };
                row.push(more);
            } else {
                shrink(&mut dir_plot);
            }
        }
        if let Plot::Node(row) = &dir_plot
            && row.len() < 2
        {
            continue;
        }
        let (new, ctx) = fresh(2_000, ORDERS[(round % 2) as usize]);
        let mut plant = Plant::new(&ctx, count as u64 - 1);
        plant.inode_plot = inode_plot;
        let mut all: Vec<_> = (0..count as u64 - 1)
            .map(|i| name(i, 6 + rng.below(250) as usize))
            .collect();
        all.sort_by_key(|n| plant.key(n, 0));
        let mut live = all.clone();
        let lines = files(&plant, all, |i| 2 + i as u64);
        plant.dirs.insert(1, (lines, dir_plot));
        plant.count_links();
        let image = plant.image(&new);
        let ((), image) = on(&image, &ctx, ORDERS[(round % 2) as usize], |w| {
            let check = |state: &State, live: &[Vec<u8>]| {
                let mut got: Vec<_> = state.names[&1].values().map(|e| e.name.clone()).collect();
                let mut want = live.to_vec();
                got.sort_unstable();
                want.sort_unstable();
                assert_eq!(got, want);
            };
            for step in 0..60 {
                let n = name(5_000 + step, 6 + rng.below(250) as usize);
                let pick = rng.below(live.len().max(1) as u64) as usize;
                match rng.below(5) {
                    0 | 1 => {
                        w.make(Op::Create(1, n.clone()));
                        live.push(n);
                    }
                    2 | 3 if !live.is_empty() => {
                        let gone = live.swap_remove(pick);
                        w.run(&Op::Unlink(1, gone)).unwrap();
                    }
                    _ if !live.is_empty() => {
                        let old = std::mem::replace(&mut live[pick], n.clone());
                        w.run(&Op::Rename(1, old, 1, n, false)).unwrap();
                    }
                    _ => continue,
                }
                operations += 1;
                let state = w.state();
                check(&state, &live);
                levels[usize::from(state.inode_root.1)] += 1;
            }
        });
        recovered(&image, &ctx);
    }
    println!("DEEP RANDOM,seed={SEED:#x},operations={operations},inode tree levels={levels:?}");
    assert!(levels.iter().all(|n| *n > 0));
}

/// Take one item away where a leaf has two, or a subtree of the root.
fn shrink(plot: &mut Plot) {
    fn leaf(plot: &mut Plot) -> bool {
        match plot {
            Plot::Leaf(n) if *n > 1 => {
                *n -= 1;
                true
            }
            Plot::Leaf(_) => false,
            Plot::Node(row) => row.iter_mut().any(leaf),
        }
    }
    if !leaf(plot)
        && let Plot::Node(row) = plot
    {
        row.pop();
    }
}

/// A removal leaves a gap below the first separator of a node. A new key in
/// that gap has to lower it.
#[test]
fn a_key_in_a_gap_lowers_the_separators_on_its_way() {
    let (new, ctx) = fresh(1_000, ORDERS[0]);
    let mut plant = Plant::new(&ctx, 174);
    let mut all: Vec<_> = (0..175).map(|i| name(i, 40)).collect();
    all.sort_by_key(|n| plant.key(n, 0));
    // The second node starts with number 84. Number 85 comes later.
    let between = all.remove(85);
    let first = all[84].clone();
    let row = |n| Plot::Node((0..n).map(|_| Plot::Leaf(1)).collect());
    let lines = files(&plant, all, |i| 2 + i as u64);
    plant
        .dirs
        .insert(1, (lines, Plot::Node(vec![row(84), row(90)])));
    plant.count_links();
    let image = plant.image(&new);
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        w.run(&Op::Unlink(1, first.clone())).unwrap();
        assert_eq!(w.state().inodes[&1].tree.unwrap().1, 2);
        let number = w.make(Op::Create(1, between.clone()));
        let state = w.state();
        assert_eq!(state.find(1, &between).unwrap().1.inode, number);
        assert_eq!(state.inodes[&1].tree.unwrap().1, 2);
        w.run(&Op::Unlink(1, between.clone())).unwrap();
        w.make(Op::Create(1, first.clone()));
    });
    recovered(&image, &ctx);
}

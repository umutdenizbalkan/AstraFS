// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Many files against the reference model: growth and contraction in several
//! orders, and random mixtures of all operations.

use crate::{
    model::{Model, refusal},
    rig::Rng,
    world::{Done, ORDERS, Op, State, World, fresh, name, on, recovered, sized},
};
use astrafs_core::format2::{journal::writer::CommitOrder, names::read_directory};
use astrafs_simulator::Simulator;
use std::collections::BTreeMap;

type Open<'w, 'a, 'l> = World<'w, 'a, 'l, Simulator>;

/// Run one operation on both sides and compare the outcomes.
fn both(w: &mut Open<'_, '_, '_>, model: &mut Model, op: &Op) -> bool {
    let got = w.run(op);
    let want = model.apply(op, w.clock, w.writer.newest());
    match (got, want) {
        (Ok(got), Ok(want)) => assert_eq!(got, want, "{op:?}"),
        (Err(got), Err(want)) => {
            assert_eq!(refusal(&got), want, "{op:?}");
            return false;
        }
        (got, want) => panic!("{op:?}: {got:?} but {want:?}"),
    }
    true
}

/// List a directory in calls of `step` lines. Every name appears once, in key
/// order, with the cookies of the format.
fn check_listing(w: &mut Open<'_, '_, '_>, state: &State, dir: u64, step: usize) {
    let mut work = std::mem::take(&mut w.work);
    let mut view = w.view();
    let mut lines: Vec<(u64, Vec<u8>, u64, u8)> = Vec::new();
    let mut cookie = Some(0);
    while let Some(from) = cookie {
        let mut left = step;
        cookie = read_directory(&mut view, dir, from, &mut work, |line| {
            if left == 0 {
                return false;
            }
            left -= 1;
            lines.push((line.cookie, line.name.to_vec(), line.inode, line.kind));
            true
        })
        .unwrap();
    }
    w.work = work;
    let parent = state.inodes[&dir].parent;
    assert_eq!(lines[0], (1, b".".to_vec(), dir, 4));
    assert_eq!(lines[1], (2, b"..".to_vec(), parent, 4));
    let want: Vec<_> = state.names[&dir]
        .iter()
        .map(|(key, e)| (key + 3, e.name.clone(), e.inode, e.kind))
        .collect();
    assert_eq!(lines[2..], want);
}

#[derive(Clone, Copy, Debug)]
enum Order {
    Ascending,
    Descending,
    Mixed,
    /// Every other one, then the rest.
    Alternating,
}

fn arrange<T: Clone + Ord>(items: &[T], order: Order, rng: &mut Rng) -> Vec<T> {
    let mut out = items.to_vec();
    out.sort_unstable();
    match order {
        Order::Ascending => {}
        Order::Descending => out.reverse(),
        Order::Mixed => {
            for i in (1..out.len()).rev() {
                out.swap(i, rng.below(i as u64 + 1) as usize);
            }
        }
        Order::Alternating => {
            let (a, b): (Vec<_>, Vec<_>) = (0..)
                .zip(out)
                .partition::<Vec<(usize, T)>, _>(|(i, _)| i % 2 == 0);
            out = a.into_iter().chain(b).map(|(_, t)| t).collect();
        }
    }
    out
}

/// More than 1,024 live files in several directories, filled and emptied in
/// every order of the directory keys, twice in a release build. Then nothing is
/// left.
fn fill_and_empty(seed: u64, fill: Order, empty: Order, files: u64, commit: CommitOrder) {
    let mut rng = Rng(seed);
    let (image, ctx) = fresh(3_000, commit);
    let mut model = Model::new();
    let key = |n: &Vec<u8>| astrafs_core::format2::dir::entry_key(&ctx.hash_key, n, 0).unwrap();
    let (highest, image) = on(&image, &ctx, commit, |w| {
        let mut highest = State::default();
        for round in 0..if cfg!(debug_assertions) { 1 } else { 2 } {
            let mut dirs = vec![1];
            for i in 0..3 {
                let op = Op::Mkdir(dirs[i as usize], name(0xd0 + i, 9));
                both(w, &mut model, &op);
                dirs.push(model.next - 1);
            }
            let names: Vec<_> = (0..files)
                .map(|i| {
                    let length = [1, 8, 30, 90, 255][(i % 5) as usize].max(6);
                    let n = name(round << 20 | i, length);
                    // Most names go to one directory.
                    let dir = dirs[if i % 4 == 0 {
                        1 + (i / 4 % 3) as usize
                    } else {
                        0
                    }];
                    (dir, key(&n), n)
                })
                .collect();
            for (dir, _, n) in arrange(&names, fill, &mut rng) {
                assert!(both(w, &mut model, &Op::Create(dir, n)));
            }
            let state = w.state();
            model.check(&state, &ctx.hash_key);
            check_listing(w, &state, 1, 100);
            check_listing(w, &state, dirs[2], 1);
            assert!(model.inodes.len() as u64 > files);
            highest = state;
            for (dir, _, n) in arrange(&names, empty, &mut rng) {
                assert!(both(w, &mut model, &Op::Unlink(dir, n)));
                if rng.below(97) == 0 {
                    model.check(&w.state(), &ctx.hash_key);
                }
            }
            for i in (0..3).rev() {
                let op = Op::Rmdir(dirs[i as usize], name(0xd0 + i, 9));
                assert!(both(w, &mut model, &op));
            }
            let state = w.state();
            model.check(&state, &ctx.hash_key);
            assert_eq!((state.used.len(), state.inode_root.1), (1, 0));
        }
        println!(
            "FILL,seed={seed:#x},{fill:?},{empty:?},files={files},blocks={},inode level={},\
             directory level={},fill={}%,most images={},checkpoints={}",
            highest.used.len(),
            highest.inode_root.1,
            highest.inodes[&1].tree.unwrap().1,
            100 * highest.filled.0 / highest.filled.1,
            w.most_images,
            w.checkpoints,
        );
        highest
    });
    assert!(highest.inodes.len() > 1_024);
    model.check(&recovered(&image, &ctx).0, &ctx.hash_key);
}

#[test]
fn ascending_names() {
    fill_and_empty(0x3c01, Order::Ascending, Order::Ascending, 1_200, ORDERS[0]);
}

#[test]
fn descending_names() {
    fill_and_empty(
        0x3c02,
        Order::Descending,
        Order::Descending,
        1_200,
        ORDERS[1],
    );
}

#[test]
fn mixed_names_and_alternating_removals() {
    fill_and_empty(0x3c03, Order::Mixed, Order::Alternating, 1_200, ORDERS[0]);
}

#[test]
fn alternating_names_and_mixed_removals() {
    fill_and_empty(0x3c04, Order::Alternating, Order::Mixed, 1_200, ORDERS[1]);
}

/// Random operations of all kinds. The mix leans towards growth, then towards
/// removal, again and again.
fn random(seed: u64, operations: u64, commit: CommitOrder) {
    let mut rng = Rng(seed);
    let (mut image, ctx) = fresh(4_000, commit);
    let mut model = Model::new();
    let mut counts: BTreeMap<&str, [u64; 2]> = BTreeMap::new();
    let (mut done, mut most, mut live, mut level, mut reopened) = (0, 0, 0, 0, 0);
    while done < operations {
        let ((), next) = on(&image, &ctx, commit, |w| {
            w.clock = 1_000 + 10 * done as i64;
            for _ in 0..(200 + rng.below(800)).min(operations - done) {
                done += 1;
                let growing = done / 1_500 % 2 == 0;
                let op = choose(&mut rng, &model, growing);
                let kind = match &op {
                    Op::Create(..) => "create",
                    Op::Mkdir(..) => "mkdir",
                    Op::Link(..) => "link",
                    Op::Unlink(..) => "unlink",
                    Op::Rmdir(..) => "rmdir",
                    Op::Rename(..) => "rename",
                };
                let ok = both(w, &mut model, &op);
                counts.entry(kind).or_default()[usize::from(!ok)] += 1;
                if rng.below(150) == 0 {
                    let state = w.state();
                    model.check(&state, &ctx.hash_key);
                    level = level.max(state.inode_root.1);
                    let dirs: Vec<_> = state.names.keys().copied().collect();
                    let dir = dirs[rng.below(dirs.len() as u64) as usize];
                    check_listing(w, &state, dir, 1 + rng.below(40) as usize);
                }
                live = live.max(model.inodes.len());
            }
            most = most.max(w.most_images);
        });
        let (state, next) = recovered(&next, &ctx);
        model.check(&state, &ctx.hash_key);
        image = next;
        reopened += 1;
    }
    println!(
        "RANDOM,seed={seed:#x},operations={operations},reopened={reopened},most inodes={live},\
         inode level={level},most images={most},done and refused={counts:?}"
    );
}

pub fn choose(rng: &mut Rng, model: &Model, growing: bool) -> Op {
    let pick = |rng: &mut Rng, n: usize| rng.below(n as u64) as usize;
    let dirs: Vec<u64> = (model.inodes.iter())
        .filter(|(_, i)| i.dir)
        .map(|(n, _)| *n)
        .collect();
    // Two of three operations go to the first directories.
    let dir = |rng: &mut Rng| {
        let n = if rng.below(3) == 0 {
            dirs.len()
        } else {
            dirs.len().min(3)
        };
        dirs[pick(rng, n)]
    };
    let new = |rng: &mut Rng| {
        let tag = rng.below(6_000);
        // One length for each tag, so that names meet again.
        name(tag, [6, 7, 20, 60, 140, 255][(tag % 6) as usize])
    };
    let old = |rng: &mut Rng| {
        if model.names.is_empty() || rng.below(20) == 0 {
            return (dir(rng), new(rng));
        }
        let from = (dir(rng), new(rng));
        let next = model.names.range(from..).next();
        let (key, _) = next.or(model.names.iter().next()).unwrap();
        key.clone()
    };
    let inode = |rng: &mut Rng| {
        let from = rng.below(model.next);
        model.inodes.range(from..).next().map_or(1, |(n, _)| *n)
    };
    let kind = |model: &Model, key: &(u64, Vec<u8>)| {
        model.names.get(key).is_some_and(|n| model.inodes[n].dir)
    };
    let (create, remove) = if growing { (55, 15) } else { (15, 55) };
    match rng.below(100) {
        n if n < create => match rng.below(12) {
            0 => Op::Mkdir(dir(rng), new(rng)),
            _ => Op::Create(dir(rng), new(rng)),
        },
        n if n < create + remove => {
            let at = old(rng);
            // Now and then the wrong call for the type.
            if kind(model, &at) != (rng.below(30) == 0) {
                Op::Rmdir(at.0, at.1)
            } else {
                Op::Unlink(at.0, at.1)
            }
        }
        n if n < create + remove + 10 => Op::Link(inode(rng), dir(rng), new(rng)),
        _ => {
            let (from, name) = old(rng);
            let (to, other) = match rng.below(3) {
                0 => old(rng),
                1 => (from, new(rng)),
                _ => (dir(rng), new(rng)),
            };
            Op::Rename(from, name, to, other, rng.below(5) != 0)
        }
    }
}

#[test]
fn random_operations_two_flush() {
    random(0x3c11, sized(20_000), ORDERS[0]);
}

#[test]
fn random_operations_data_check() {
    random(0x3c12, sized(20_000), ORDERS[1]);
}

/// Stops at a fixed place of the directory while it changes: names that stay
/// appear once, whatever happens to the others.
#[test]
fn a_listing_survives_changes_between_its_calls() {
    const SEED: u64 = 0x3c21;
    let mut rng = Rng(SEED);
    let (image, ctx) = fresh(1_000, ORDERS[0]);
    let ((), _) = on(&image, &ctx, ORDERS[0], |w| {
        for i in 0..400 {
            w.make(Op::Create(1, name(i, 40)));
        }
        let (mut cookie, mut seen, mut next) = (Some(0), BTreeMap::new(), 400);
        while let Some(from) = cookie {
            let mut work = std::mem::take(&mut w.work);
            let mut left = 7;
            cookie = read_directory(&mut w.view(), 1, from, &mut work, |line| {
                left -= 1;
                if left == 0 {
                    return false;
                }
                *seen.entry(line.name.to_vec()).or_insert(0) += 1;
                true
            })
            .unwrap();
            w.work = work;
            // Odd names below 400 stay. Even ones go, others come.
            for _ in 0..3 {
                let gone = 2 * rng.below(200);
                let _ = w.run(&Op::Unlink(1, name(gone, 40)));
                w.make(Op::Create(1, name(next, 40)));
                next += 1;
            }
        }
        assert!(seen.values().all(|n| *n == 1));
        for i in (1..400).step_by(2) {
            assert_eq!(seen.get(&name(i, 40)), Some(&1), "{i}");
        }
        assert_eq!(w.run(&Op::Unlink(1, name(1, 40))), Ok(Done::Changed));
    });
    println!("SEED,listing,{SEED:#x}");
}

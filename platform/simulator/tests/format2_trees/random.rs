// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Random files on the real writer against a model that shares nothing with
//! the allocator: a set of used blocks, the open plan, the homes with live
//! images, the blocks that data-check commits hold and those that the newest
//! transaction freed.

use crate::{
    desk::{Change, change_file, file, move_root, plant_file, session, sight, volume},
    fixture::content,
    rig::Rng,
};
use astrafs_core::{
    ReadBlocks,
    format2::{
        Context,
        alloc::PlanError,
        journal::writer::{Clean, CommitOrder, Trigger},
        mkfs::Integrity,
        view::View,
    },
};
use astrafs_simulator::Simulator;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
struct Model {
    used: BTreeSet<u64>,
    /// Logical start to run and content.
    items: BTreeMap<u64, (u64, u32, u64)>,
    /// Homes with an image in the live ring.
    live: BTreeSet<u64>,
    held: BTreeSet<u64>,
    /// Freed by the newest transaction. No data goes there yet.
    fresh: BTreeSet<u64>,
    root: u64,
    leaf: u64,
}

impl Model {
    /// Blocks that new data may take.
    fn free_for_data(&self, ctx: &Context) -> BTreeSet<u64> {
        (ctx.group.data_start()..ctx.group.end())
            .filter(|b| !self.used.contains(b) && !self.live.contains(b))
            .filter(|b| !self.held.contains(b) && !self.fresh.contains(b))
            .collect()
    }

    fn checkpoint(&mut self) {
        self.live.clear();
        self.held.clear();
        self.fresh.clear();
    }
}

/// Runs of `free`, cut where a new bitmap block starts.
fn runs(free: &BTreeSet<u64>, ctx: &Context) -> Vec<(u64, u32)> {
    let mut out: Vec<(u64, u32)> = Vec::new();
    for &b in free {
        let cut = (b - ctx.group.start()).is_multiple_of(32_224);
        match out.last_mut() {
            Some((s, n)) if *s + u64::from(*n) == b && !cut => *n += 1,
            _ => out.push((b, 1)),
        }
    }
    out
}

fn random_files(dynamic: u64, order: CommitOrder, seed: u64, steps: usize) {
    println!("SEED,random_files,{dynamic},{order:?},{seed:#x}");
    let mut rng = Rng(seed);
    let integrity = Integrity::Experimental {
        data_check: order == CommitOrder::DataCheck,
    };
    let (mut image, ctx) = volume(517 + dynamic, integrity);
    let g = ctx.group;
    let mut model = Model {
        root: g.data_start(),
        used: [g.data_start()].into(),
        ..Model::default()
    };
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        model.leaf = plant_file(sim, writer, ledger, &ctx).unwrap();
    })
    .unwrap();
    model.used.insert(model.leaf);
    image = sim.into_durable();

    let (mut commits, mut short, mut waits, mut full) = (0, 0, 0, 0);
    let mut step = 0;
    while step < steps {
        let mut sim = Simulator::reopen(image);
        model.checkpoint();
        session(&mut sim, &ctx, |sim, writer, ledger| {
            for _ in 0..1 + rng.below(30) {
                step += 1;
                if rng.below(8) == 0 {
                    writer.checkpoint(sim, Clean::Never).unwrap();
                    model.checkpoint();
                }
                if rng.below(8) == 0 {
                    // Metadata may take a freed home whose image is live, but
                    // no held block.
                    let goal = g.data_start() + rng.below(dynamic);
                    match move_root(sim, writer, ledger, goal) {
                        Ok(new) => {
                            assert!(!model.used.contains(&new) && !model.held.contains(&new));
                            model.used.remove(&model.root);
                            model.used.insert(new);
                            model.fresh = [model.root].into();
                            model.root = new;
                            let k = (new - g.start()) / 32_224;
                            model.live.extend([g.start(), g.bitmap_start() + k, new]);
                        }
                        Err(PlanError::CheckpointRequired(Trigger::Reuse { block })) => {
                            assert!(model.held.contains(&block));
                            writer.checkpoint(sim, Clean::Never).unwrap();
                            model.checkpoint();
                        }
                        Err(e) => panic!("{e:?}"),
                    }
                }
                // Drop some items, then write one or two new ones.
                let mut change = Change {
                    tag: step as u64,
                    ..Change::default()
                };
                let mut left = model.items.len();
                for &logical in model.items.keys() {
                    if left > 14 || rng.below(4) == 0 {
                        change.drop.push(logical);
                        left -= 1;
                    }
                }
                for _ in 0..rng.below(3) {
                    let mut logical = rng.below(1 << 40);
                    logical -= logical % 32;
                    let blocks = 1 + rng.below(16) as u32;
                    let least = if rng.below(3) == 0 { blocks } else { 1 };
                    // Near the boundary of the bitmap blocks if there is one.
                    let goal = match rng.below(3) {
                        0 if g.bitmap_blocks() > 1 => g.start() + 32_224 - rng.below(20),
                        _ => g.data_start() + rng.below(dynamic),
                    };
                    if !change.add.iter().any(|a| a.0 == logical)
                        && !model.items.contains_key(&logical)
                    {
                        change.add.push((logical, blocks, goal, least));
                    }
                }
                let mut free = model.free_for_data(&ctx);
                match change_file(sim, writer, ledger, &ctx, order, &change) {
                    Ok(got) => {
                        commits += 1;
                        let mut touched: BTreeSet<u64> = [model.leaf].into();
                        let mut written = Vec::new();
                        for (run, want) in got.iter().zip(&change.add) {
                            let blocks = run.start()..run.end();
                            let k = (run.start() - g.start()) / 32_224;
                            assert_eq!((run.end() - 1 - g.start()) / 32_224, k);
                            if run.blocks() < want.1 {
                                short += 1;
                                assert!(run.blocks() >= want.3);
                                // No run in the group would have been enough.
                                assert!(runs(&free, &ctx).iter().all(|r| r.1 < want.1));
                            }
                            // A free goal with room behind it is taken.
                            let fits = |s: u64| {
                                (s..s + u64::from(want.1)).all(|b| free.contains(&b))
                                    && (s - g.start()) / 32_224
                                        == (s + u64::from(want.1) - 1 - g.start()) / 32_224
                            };
                            if fits(want.2) {
                                assert_eq!(run.start(), want.2);
                            }
                            for b in blocks.clone() {
                                assert!(free.remove(&b), "{b} is busy");
                            }
                            written.extend(blocks);
                            touched.insert(g.bitmap_start() + k);
                            model
                                .items
                                .insert(want.0, (run.start(), run.blocks(), change.tag));
                        }
                        let mut freed = Vec::new();
                        for logical in &change.drop {
                            let (start, blocks, _) = model.items.remove(logical).unwrap();
                            freed.extend(start..start + u64::from(blocks));
                        }
                        for b in &freed {
                            assert!(model.used.remove(b));
                            touched.insert(g.bitmap_start() + (b - g.start()) / 32_224);
                        }
                        model.used.extend(&written);
                        model.fresh = freed.iter().copied().collect();
                        if order == CommitOrder::DataCheck && !written.is_empty() {
                            model.held.extend(written);
                            model.held.extend(freed);
                        }
                        model.live.extend(touched);
                    }
                    Err(PlanError::CheckpointRequired(why)) => {
                        waits += 1;
                        if let Trigger::Reuse { block } = why {
                            assert!(!model.used.contains(&block) && !free.contains(&block));
                        }
                        writer.checkpoint(sim, Clean::Never).unwrap();
                        model.checkpoint();
                    }
                    Err(PlanError::NoSpace { free, .. }) => {
                        full += 1;
                        assert_eq!(free, dynamic_free(&model, &ctx));
                    }
                    Err(PlanError::Fragmented { longest }) => {
                        full += 1;
                        let least = change.add.iter().map(|a| a.3).max().unwrap();
                        assert!(longest < least);
                    }
                    Err(e) => panic!("{e:?}"),
                }
                let seen = sight(sim, writer, &ctx);
                assert!(seen.used.iter().eq(&model.used), "step {step}");
                assert_eq!(seen.anchor.inode_root, model.root);
            }
            // The content is there, through the current mapping.
            let (_, items) = file(&mut View::new(sim, writer), &ctx).unwrap();
            assert_eq!(items.len(), model.items.len());
            for (item, _, claim) in items {
                let (start, blocks, tag) = model.items[&item.logical];
                assert_eq!((item.physical, item.blocks), (start, blocks));
                assert_eq!((claim.start(), claim.blocks()), (start, blocks));
                for j in 0..u64::from(blocks) {
                    let mut out = [0; 4096];
                    sim.read(start + j, &mut out).unwrap();
                    assert!(out == *content(tag * 1_000_003 + item.logical + j));
                }
            }
            assert_eq!(ledger.take_report(), None);
        })
        .unwrap();
        image = sim.into_durable();
    }
    println!("MODEL,commits={commits},short={short},waits={waits},full={full}");
    assert!(commits > steps / 3);
}

fn dynamic_free(model: &Model, ctx: &Context) -> u64 {
    ctx.group.end() - ctx.group.data_start() - model.used.len() as u64
}

const STEPS: usize = if cfg!(debug_assertions) { 60 } else { 1_000 };

#[test]
fn small_group_two_flush() {
    random_files(96, CommitOrder::TwoFlush, 0x2c21, STEPS);
}

#[test]
fn small_group_data_check() {
    random_files(96, CommitOrder::DataCheck, 0x2c22, STEPS);
}

/// The dynamic area ends 32 blocks into the second bitmap block.
#[test]
fn bitmap_boundary_data_check() {
    random_files(32_224 - 515 + 32, CommitOrder::DataCheck, 0x2c23, STEPS / 3);
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Replay of a full ring of the default size, in each mode, with and without damaged file
//! blocks. The counts are exact. `INTEGRITY1_RINGS=DIR` also writes the images, for the
//! timed mounts of `doc/integrity1.md`.

use crate::{
    bench::{DATA_CHECK, MODES, Mode, PLAIN, with, with_device},
    desk::{session, volume_with},
    generated::bytes,
    model::{BLOCK, FileOp},
    rig::{Rng, poke},
    world::{
        Op,
        check::{check_on, still},
        on,
    },
};
use astrafs_core::{
    ReadBlocks,
    format2::{
        Context,
        alloc::PlanError,
        fsck::{Code, Options},
        journal::writer::Trigger,
        names::NameError,
        query::FileError,
    },
};
use astrafs_simulator::{Image, Operation, Simulator};
use std::{collections::BTreeSet, fs::File, os::unix::fs::FileExt};

/// What `mkfs` takes by default.
const JOURNAL: u32 = 1_024;
/// Blocks of the file.
const FILE: u64 = 1_024;

struct Ring {
    image: Image,
    ctx: Context,
    transactions: u64,
    /// The blocks of the ring in use.
    used: u64,
    /// Current file blocks from all transactions but the last.
    data: Vec<u64>,
}

/// Overwrites of `blocks` blocks each, until the ring has no room for another plan.
fn full(mode: Mode, blocks: u64, dynamic: u64) -> Ring {
    let total = 2 + 3 + u64::from(JOURNAL) + dynamic;
    let (image, ctx) = volume_with(JOURNAL, total, mode.integrity);
    let ((), image) = on(&image, &ctx, mode.order, |w| {
        assert_eq!(w.make(Op::Create(1, b"file".to_vec())), 2);
    });
    let mut rng = Rng(41);
    let ((transactions, used, data), image) = with(&image, &ctx, mode, |b| {
        let source = bytes(&mut rng, (FILE * BLOCK) as usize);
        b.run(2, &FileOp::Write(0, source)).unwrap();
        b.w.checkpoint();
        b.fills = true;
        let (mut transactions, mut data) = (0, Vec::new());
        let mut last = Vec::new();
        loop {
            let at = rng.below(FILE / blocks) * blocks;
            let new = bytes(&mut rng, (blocks * BLOCK) as usize);
            let from = b.w.device.trace().len();
            match b.chunk(2, &FileOp::Write(at * BLOCK, new)) {
                Ok(done) => assert_eq!(done, blocks * BLOCK),
                Err(FileError::Inode(NameError::Plan(PlanError::CheckpointRequired(why)))) => {
                    assert_eq!(why, Trigger::RingSpace);
                    break;
                }
                Err(error) => panic!("{error:?}"),
            }
            transactions += 1;
            data.append(&mut last);
            let dynamic = |o: &Operation| match o {
                Operation::Write(b) if ctx.group.is_dynamic(*b) => Some(*b),
                _ => None,
            };
            // Before the checkpoint only file data goes to a home.
            last.extend(b.w.device.trace()[from..].iter().filter_map(dynamic));
            assert_eq!(last.len() as u64, blocks);
        }
        // An older version that a later one has replaced is no part of the file.
        let state = b.w.state();
        let now: BTreeSet<_> = state.files[&2].cells.values().map(|c| c.physical).collect();
        data.retain(|b| now.contains(b));
        // Two flushes allow a second use before the checkpoint.
        data.sort_unstable();
        data.dedup();
        (transactions, b.w.writer.ring_used(), data)
    });
    Ring {
        image,
        ctx,
        transactions,
        used,
        data,
    }
}

fn save(image: &Image, name: &str) {
    let Some(dir) = std::env::var_os("INTEGRITY1_RINGS") else {
        return;
    };
    let blocks = Simulator::reopen(image.clone()).capacity().unwrap();
    let file = File::create_new(std::path::Path::new(&dir).join(name)).unwrap();
    file.set_len(blocks * BLOCK).unwrap();
    for at in 0..blocks {
        let block = image.block(at).unwrap();
        if block != [0; 4096] {
            file.write_all_at(&block, at * BLOCK).unwrap();
        }
    }
}

#[test]
fn a_full_default_ring_is_replayed() {
    // One new block in each transaction, and nearly as many as a data-check recovery accepts.
    for (what, blocks, dynamic) in [("4 KiB", 1, 3_000), ("16 KiB", 4, 5_000)] {
        for mode in MODES {
            let ring = full(mode, blocks, dynamic);
            let ctx = &ring.ctx;
            let slots = ctx.group.ring_len();
            // Each plan needs room for the largest chunk, so real operations leave some.
            assert!(slots - ring.used < 128, "{}", ring.used);
            let mut rows = Vec::new();
            for wrong in [0, 64] {
                let step = ring.data.len() / 64;
                let bad: Vec<_> = (0..wrong).map(|i| ring.data[i * step]).collect();
                let image = bad.iter().fold(ring.image.clone(), |image, at| {
                    poke(&image, *at, |b| b[7] ^= 1)
                });
                let name = format!("{:?}-{blocks}-{wrong}", mode.order);
                let digests = if mode == PLAIN { "plain-" } else { "" };
                save(&image, &format!("{digests}{name}"));
                let mut sim = Simulator::reopen(image);
                let (class, ()) = session(&mut sim, ctx, |_, _, _| ()).unwrap();
                assert!(class.discarded.is_none());
                // One flush has to look, and finds what is wrong and nothing else.
                let seen = if mode == DATA_CHECK { wrong } else { 0 };
                assert_eq!(class.damage, seen);
                assert_eq!(class.transactions as u64, ring.transactions);
                let count = |f: &dyn Fn(&Operation) -> bool| {
                    sim.trace().iter().filter(|o| f(o)).count() as u64
                };
                let ring_blocks = |b: &u64| ctx.group.ring_index(*b).is_some();
                let journal = count(&|o| matches!(o, Operation::Read(b) if ring_blocks(b)));
                let data = count(&|o| matches!(o, Operation::Read(b) if ctx.group.is_dynamic(*b)));
                let reads = count(&|o| matches!(o, Operation::Read(_)));
                let writes = count(&|o| matches!(o, Operation::Write(_)));
                let flushes = count(&|o| matches!(o, Operation::Flush));
                println!(
                    "REPLAY,{what},{mode:?},damaged={wrong},transactions={},ring blocks={} of \
                     {slots},reads={reads} (ring {journal}, dynamic {data}),writes={writes},\
                     flushes={flushes}",
                    ring.transactions, ring.used
                );
                let new = ring.transactions * blocks;
                // Only this order has to look at the file data.
                assert_eq!(data >= new, mode == DATA_CHECK, "{data} {new}");
                rows.push((writes, flushes));
                // The damage is still there, whatever the order.
                let options = Options {
                    data: true,
                    shown: 0,
                };
                let (report, _) = check_on(&mut still(&sim.into_durable()), options).unwrap();
                let found = report.counts.of(Code::Digest);
                assert_eq!(found, if mode == PLAIN { 0 } else { wrong as u64 });
            }
            // Damaged data changes neither writes nor flushes.
            assert_eq!(rows[0], rows[1]);
        }
    }
}

/// The control: what `with_device` recovers from such a ring is the acknowledged file.
#[test]
fn a_full_ring_loses_nothing() {
    for mode in MODES {
        let ring = full(mode, 1, 3_000);
        let mut sim = Simulator::reopen(ring.image);
        with_device(&mut sim, &ring.ctx, mode, |b| {
            b.learn(2);
            assert_eq!(b.models[&2].size, FILE * BLOCK);
            b.check_reads(2);
        });
    }
}

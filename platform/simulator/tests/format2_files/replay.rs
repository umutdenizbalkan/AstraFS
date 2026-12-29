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
    rig::{Rng, peek, poke},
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
    /// The bytes of the file after the last acknowledged write, and before it. They come from
    /// the writes alone, and nothing that was stored or recovered.
    file: Vec<u8>,
    earlier: Vec<u8>,
}

/// Overwrites of `blocks` blocks each, until the ring has no room for another plan.
fn full(mode: Mode, blocks: u64, dynamic: u64) -> Ring {
    let total = 2 + 3 + u64::from(JOURNAL) + dynamic;
    let (image, ctx) = volume_with(JOURNAL, total, mode.integrity);
    let ((), image) = on(&image, &ctx, mode.order, |w| {
        assert_eq!(w.make(Op::Create(1, b"file".to_vec())), 2);
    });
    let mut rng = Rng(41);
    let mut file = bytes(&mut rng, (FILE * BLOCK) as usize);
    let mut earlier = Vec::new();
    let ((transactions, used, data), image) = with(&image, &ctx, mode, |b| {
        b.run(2, &FileOp::Write(0, file.clone())).unwrap();
        b.w.checkpoint();
        b.fills = true;
        let (mut transactions, mut data) = (0, Vec::new());
        let mut last = Vec::new();
        loop {
            let at = rng.below(FILE / blocks) * blocks;
            let new = bytes(&mut rng, (blocks * BLOCK) as usize);
            let from = b.w.device.trace().len();
            match b.chunk(2, &FileOp::Write(at * BLOCK, new.clone())) {
                Ok(done) => {
                    assert_eq!(done, blocks * BLOCK);
                    earlier.clone_from(&file);
                    file[(at * BLOCK) as usize..][..new.len()].copy_from_slice(&new);
                }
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
        file,
        earlier,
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

/// All of inode 2 after recovery: by the reads of the core, and by the raw reader.
fn recovered(image: &Image, ctx: &Context, mode: Mode) -> Vec<u8> {
    let mut sim = Simulator::reopen(image.clone());
    with_device(&mut sim, ctx, mode, |b| {
        let state = b.w.state();
        let mut raw = vec![0; state.inodes[&2].size as usize];
        for (at, cell) in &state.files[&2].cells {
            assert_ne!(cell.written, 0);
            let block = cell.bytes.as_ref().unwrap();
            raw[(at * BLOCK) as usize..][..4096].copy_from_slice(&block[..]);
        }
        let mut read = Vec::new();
        loop {
            let part = b.read(2, read.len() as u64, 1 << 18).unwrap();
            if part.is_empty() {
                break;
            }
            read.extend(part);
        }
        assert!(read == raw, "the core reads something else than is stored");
        read
    })
}

/// The file after recovery has the length and all bytes of the acknowledged writes. They were
/// kept beside the volume, so a file that is only consistent is not enough.
#[test]
fn a_full_ring_loses_nothing() {
    for (blocks, dynamic) in [(1, 3_000), (4, 5_000)] {
        for mode in MODES {
            let ring = full(mode, blocks, dynamic);
            assert_eq!(ring.file.len() as u64, FILE * BLOCK);
            let found = recovered(&ring.image, &ring.ctx, mode);
            assert_eq!(found.len(), ring.file.len());
            assert!(found == ring.file, "{mode:?} {blocks}");

            // Would it notice? Without its newest descriptor the ring ends one overwrite
            // earlier. That file has the same size, is sound, and is wrong.
            let g = ring.ctx.group;
            let is = |b: &u64| peek(&ring.image, *b).starts_with(b"AFS2JDSC");
            let sequence = |b: &u64| {
                let block = peek(&ring.image, *b);
                u64::from_le_bytes(block[48..56].try_into().unwrap())
            };
            let slots = (g.start()..g.data_start()).filter(|b| g.ring_index(*b).is_some());
            let newest = slots.filter(is).max_by_key(sequence).unwrap();
            let image = poke(&ring.image, newest, |b| b.fill(0));
            let old = recovered(&image, &ring.ctx, mode);
            assert_eq!(old.len(), ring.file.len());
            assert!(old == ring.earlier && old != ring.file, "{mode:?} {blocks}");
            // A model that is learned from the volume agrees with it all the same.
            with_device(&mut Simulator::reopen(image), &ring.ctx, mode, |b| {
                b.learn(2);
                b.check_reads(2);
            });
        }
    }
}

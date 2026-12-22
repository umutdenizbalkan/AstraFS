// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Memory and I/O of recovery, diagnostics and the writer.

use crate::{
    fixture::{Bytes, Op, Txn, Volume, content},
    rig::{
        Memory, commit, config, diagnose, formatted, mutations, peek, poke, reader, reopen, reseal,
        selected, session, sole_tail,
    },
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        free::Bitmap,
        journal::{
            recover::{RecoverError, recover},
            scan::{Retention, ScanError, StopReason, classify},
            storage::{FIXED_BYTES, Limits, PENDING_BYTES, Resource},
            writer::{Clean, CommitOrder},
        },
        mkfs::{Integrity, format},
    },
};
use astrafs_simulator::{Image, Operation, Simulator};
use std::sync::Arc;

/// `count` copies of one real leaf at distinct homes. Fixture-supplied
/// metadata: each block is valid by itself, and no tree points at the copies.
fn copies(leaf: &Block, homes: std::ops::Range<u64>, sequence: u64) -> Vec<(u64, Bytes)> {
    homes
        .map(|home| {
            let mut block = *leaf;
            block[8..16].copy_from_slice(&home.to_le_bytes());
            block[48..56].copy_from_slice(&sequence.to_le_bytes());
            reseal(&mut block);
            (home, Arc::new(block))
        })
        .collect()
}

fn metadata(images: Vec<(u64, Bytes)>) -> Txn {
    Txn {
        images,
        data: vec![],
        freed: vec![],
        order: CommitOrder::TwoFlush,
    }
}

/// Two live transactions of 250 images. `repeated` gives both the same homes.
fn full(repeated: bool) -> (Image, Context, [Txn; 2]) {
    let (image, ctx, mut v) = formatted(CommitOrder::TwoFlush, 700);
    let setup = v.apply(&[Op::Mkdir("d"), Op::Create("a")]);
    let root = setup
        .images
        .iter()
        .find(|(_, b)| b.starts_with(b"AFS2DIRT"))
        .expect("the root directory leaf");
    let free = ctx.group.end() - 600;
    let second = if repeated { free } else { free + 250 };
    let txns = [
        metadata(copies(&root.1, free..free + 250, 3)),
        metadata(copies(&root.1, second..second + 250, 4)),
    ];
    let ((), image) = session(&image, &ctx, |w, sim| {
        commit(w, sim, &setup).unwrap();
        w.checkpoint(sim, Clean::Never).unwrap();
        for t in &txns {
            commit(w, sim, t).unwrap();
        }
        assert_eq!((w.usage().images, w.ring_used()), (500, 502));
    });
    (image, ctx, txns)
}

fn reads(trace: &[Operation], of: impl Fn(u64) -> bool) -> usize {
    trace
        .iter()
        .filter(|o| matches!(o, Operation::Read(b) if of(*b)))
        .count()
}

#[test]
fn five_hundred_retained_images() {
    for repeated in [false, true] {
        let (image, ctx, txns) = full(repeated);
        let g = ctx.group;
        let ring = move |b| b >= g.ring_start() && b < g.bitmap_start();
        let tail = move |b| b > g.start() && b < g.ring_start();
        let mut sim = Simulator::reopen(image.clone());
        let mut memory = Memory::new(&ctx);
        let r = recover(&mut sim, &ctx, &mut memory.storage()).unwrap();
        let c = r.classification;
        let trace = sim.trace();
        let phase2 = trace.iter().position(|o| *o == Operation::Flush).unwrap();
        assert_eq!((c.images, c.transactions), (500, 2));
        assert_eq!((reads(trace, ring), reads(trace, tail)), (503, 2));
        assert_eq!(reads(&trace[phase2..], |_| true), 0);
        assert_eq!((c.reads.ring, c.reads.tails, c.reads.data), (503, 2, 0));
        // Fence, floor, 500 homes in transaction order, final tail.
        assert_eq!(
            (r.traffic.reads, r.traffic.writes, r.traffic.flushes),
            (0, 502, 4)
        );
        let writes: Vec<_> = trace
            .iter()
            .filter_map(|o| match o {
                Operation::Write(b) if !tail(*b) => Some(*b),
                _ => None,
            })
            .collect();
        let homes: Vec<_> = txns.iter().flat_map(|t| &t.images).map(|i| i.0).collect();
        assert_eq!(writes, homes);

        let u = c.usage;
        assert_eq!(
            (u.images, u.pages, u.transactions, u.damage),
            (500, 500, 2, 0)
        );
        assert_eq!(u.bytes, 500 * 4112 + 2 * 64 + FIXED_BYTES);
        assert_eq!(memory.heap.pages.len(), 500);
        let end = sim.into_durable();
        for (home, bytes) in &txns[1].images {
            assert_eq!(peek(&end, *home), **bytes);
        }
        println!(
            "MEMORY,repeated={repeated},image bytes={},charged={},limit={},page pointers={},tables reserved={}",
            500 * 4096,
            u.bytes,
            memory.limits.bytes,
            memory.heap.pages.capacity() * size_of::<Box<Block>>(),
            size_of_val(&memory.images[..])
                + size_of_val(&memory.transactions[..])
                + size_of_val(&memory.damage[..])
        );

        // The diagnostic needs one image page for the same answer.
        let mut memory = Memory::new(&ctx);
        let mut sim = Simulator::reopen(image);
        let mut d = classify(&mut sim, &ctx, &mut memory.storage(), Retention::Release).unwrap();
        assert_eq!((d.usage.pages, memory.heap.pages.len()), (1, 1));
        assert_eq!(d.usage.bytes, 4096 + 500 * 16 + 2 * 64 + FIXED_BYTES);
        assert_eq!(mutations(sim.trace()), 0);
        println!("MEMORY,diagnostic,charged={}", d.usage.bytes);
        d.usage = c.usage;
        assert_eq!(d, c);
    }
}

/// Take one unit away from each resource. Every failure comes before the
/// fence, and a retry with the full budget still recovers everything.
#[test]
fn every_resource_refusal_precedes_the_fence() {
    let (image, ctx, _) = full(false);
    let needed = 500 * 4112 + 2 * 64 + FIXED_BYTES;
    type Change<'a> = &'a dyn Fn(&mut Memory);
    let shrink: [(Resource, Change<'_>); 6] = [
        (Resource::Pages, &|m| m.heap.cap = Some(499)),
        (Resource::Images, &|m| m.limits.images = 499),
        (Resource::Bytes, &|m| m.limits.bytes = needed - 1),
        (Resource::ImageRecords, &|m| m.images.truncate(499)),
        (Resource::TransactionRecords, &|m| {
            m.transactions.truncate(1)
        }),
        (Resource::Bytes, &|m| m.limits.bytes = FIXED_BYTES - 1),
    ];
    let g = ctx.group;
    for (resource, change) in shrink {
        let mut memory = Memory::new(&ctx);
        change(&mut memory);
        let mut sim = Simulator::reopen(image.clone());
        match recover(&mut sim, &ctx, &mut memory.storage()) {
            Err(RecoverError::Scan(ScanError::Resource(e))) => assert_eq!(e.resource, resource),
            other => panic!("{resource:?}: {other:?}"),
        }
        assert_eq!(mutations(sim.trace()), 0);
        // No ring position was read twice.
        let mut seen: Vec<_> = sim
            .trace()
            .iter()
            .filter_map(|o| match o {
                Operation::Read(b) if *b >= g.ring_start() => Some(*b),
                _ => None,
            })
            .collect();
        let total = seen.len();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), total);
        assert!(sim.into_durable() == image);
        let (r, ..) = reopen(&image, &ctx).unwrap();
        assert_eq!(r.classification.images, 500);
    }
    // Exactly enough is enough, and diagnostics need far less.
    let mut memory = Memory::new(&ctx);
    memory.limits = Limits {
        bytes: needed,
        images: 500,
    };
    memory.heap.cap = Some(500);
    let mut sim = Simulator::reopen(image.clone());
    recover(&mut sim, &ctx, &mut memory.storage()).unwrap();
    let mut memory = Memory::new(&ctx);
    memory.limits = Limits {
        bytes: 4096 + 8000 + 128 + FIXED_BYTES,
        images: 1,
    };
    let mut sim = Simulator::reopen(image);
    classify(&mut sim, &ctx, &mut memory.storage(), Retention::Release).unwrap();
}

/// The Q8 limits cover every ring shape: any split of `R` blocks into
/// transactions, with the largest damage list that the counts allow.
#[test]
fn the_combined_budget_covers_every_ring() {
    let mut sim = Simulator::new(1 << 20).unwrap();
    let decoded = format(&mut sim, &config(1 << 20, 1, 512, Integrity::Off)).unwrap();
    let ctx = Context::new(&decoded, 1).unwrap();
    let limits = Limits::for_group(&ctx);
    assert_eq!((limits.bytes, limits.images), (2_121_792, 507));
    for journal in [512, 513, 1024, 4096, 65_536] {
        let blocks = 1 << 20;
        let mut sim = Simulator::new(blocks).unwrap();
        let decoded = format(&mut sim, &config(blocks, 1, journal, Integrity::Off)).unwrap();
        let ctx = Context::new(&decoded, 1).unwrap();
        let limits = Limits::for_group(&ctx);
        let r = ctx.group.ring_len();
        let k = r.div_ceil(251);
        let mut most = 0;
        for t in k..=r / 2 {
            // Every pending data block damaged, at most 256 a transaction.
            let damage = r.min(256 * t);
            let images = r - t;
            assert!(images <= limits.images);
            most = most.max(4112 * images + 64 * t + 24 * damage + FIXED_BYTES);
        }
        assert_eq!(most, limits.bytes, "J = {journal}");
        println!(
            "BUDGET,J={journal},bytes={},images={}",
            limits.bytes, limits.images
        );
    }
    assert_eq!((PENDING_BYTES, 256 * PENDING_BYTES), (48, 12 * 1024));
}

/// 510 data blocks, all damaged, under a floor and under a successor: every
/// one is reported, charged apart from the images, and fails its reads.
#[test]
fn the_largest_damage_report() {
    let (image, ctx, mut v) = formatted(CommitOrder::DataCheck, 900);
    let txns = [
        v.apply(&[Op::Create("a"), Op::Create("b")]),
        v.apply(&[Op::Write("a", 0, (0..256).collect())]),
        v.apply(&[Op::Write("b", 0, (300..554).collect())]),
        v.apply(&[Op::Touch("a")]),
    ];
    let ((), image) = session(&image, &ctx, |w, sim| {
        for t in &txns {
            commit(w, sim, t).unwrap();
        }
    });
    let bad: Vec<_> = txns.iter().flat_map(|t| &t.data).map(|d| d.0).collect();
    let mut image = image;
    for block in &bad {
        image = poke(&image, *block, |b| b[5] ^= 1);
    }
    let (r, end, damage) = reopen(&image, &ctx).unwrap();
    let c = r.classification;
    assert_eq!((c.transactions, c.damage, c.reads.data), (4, 510, 510));
    let mut reported: Vec<_> = damage.iter().map(|d| d.physical).collect();
    let mut want = bad.clone();
    reported.sort_unstable();
    want.sort_unstable();
    assert_eq!(reported, want);
    v.check(&mut reader(&end), &bad).unwrap();
    let images = c.usage.images;
    assert_eq!(
        c.usage.bytes,
        4112 * images + 64 * 4 + 24 * 510 + FIXED_BYTES
    );
    println!(
        "MEMORY,510 damaged blocks,images={images},charged={}",
        c.usage.bytes
    );
    for retention in [Retention::Retain, Retention::Release] {
        assert_eq!(diagnose(&image, &ctx, retention).unwrap().1, damage);
    }
    // A damage table that is one short refuses before the fence.
    let mut memory = Memory::new(&ctx);
    memory.damage.truncate(509);
    let mut sim = Simulator::reopen(image);
    match recover(&mut sim, &ctx, &mut memory.storage()) {
        Err(RecoverError::Scan(ScanError::Resource(e))) => {
            assert_eq!(e.resource, Resource::DamageRecords);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(mutations(sim.trace()), 0);
    assert_eq!(peek(&sim.into_durable(), bad[0])[5], content(0)[5] ^ 1);
}

/// Groups recover one at a time with one set of memory. The second one
/// fails its reservation after the first has finished.
#[test]
fn a_second_group_fails_alone() {
    let blocks = 2 + 2 * 640;
    let mut sim = Simulator::new(blocks).unwrap();
    let decoded = format(&mut sim, &config(blocks, 2, 512, Integrity::Off)).unwrap();
    let ctxs = [1, 2].map(|id| Context::new(&decoded, id).unwrap());
    let mut volumes = ctxs.map(|c| Volume::formatted(c, CommitOrder::TwoFlush));
    let mut image = sim.into_durable();
    // Group 2 has more to install than group 1.
    let ops: [&[Op]; 2] = [
        &[Op::Create("a")],
        &[
            Op::Create("a"),
            Op::Create("b"),
            Op::Mkdir("d"),
            Op::Write("a", 0, vec![1]),
        ],
    ];
    let mut sizes = [0; 2];
    for i in 0..2 {
        let create = volumes[i].apply(&[Op::Create("a")]);
        let (_, next) = session(&image, &ctxs[i], |w, sim| {
            commit(w, sim, &create).unwrap();
            w.checkpoint(sim, Clean::Never).unwrap();
        });
        image = next;
        volumes[i].quarantine.clear();
        let txn = volumes[i].apply(ops[i]);
        sizes[i] = txn.images.len();
        let (_, next) = session(&image, &ctxs[i], |w, sim| commit(w, sim, &txn).unwrap());
        image = next;
    }
    assert!(sizes[0] < sizes[1]);
    let before = selected(&image, &ctxs[1]);
    let mut memory = Memory::new(&ctxs[0]);
    memory.heap.cap = Some(sizes[0]);
    let mut sim = Simulator::reopen(image);
    let first = recover(&mut sim, &ctxs[0], &mut memory.storage()).unwrap();
    assert_eq!(first.classification.transactions, 1);
    let done = sim.trace().len();
    let second = recover(&mut sim, &ctxs[1], &mut memory.storage());
    match second {
        Err(RecoverError::Scan(ScanError::Resource(e))) => assert_eq!(e.resource, Resource::Pages),
        other => panic!("{other:?}"),
    }
    assert_eq!(mutations(&sim.trace()[done..]), 0);
    let image = sim.into_durable();
    volumes[0].check(&mut reader(&image), &[]).unwrap();
    assert_eq!(selected(&image, &ctxs[1]), before);
    // Group 1 has nothing left, and group 2 recovers with enough memory.
    let (r, image, _) = reopen(&image, &ctxs[0]).unwrap();
    assert_eq!(r.classification.transactions, 0);
    let (r, image, _) = reopen(&image, &ctxs[1]).unwrap();
    assert_eq!(r.classification.transactions, 1);
    for v in &volumes {
        v.check(&mut reader(&image), &[]).unwrap();
    }
}

/// Summary I/O apart: 250 bitmap images spread over one summary block, then
/// over two, and what a torn summary costs on top.
#[test]
fn summary_reads_and_writes() {
    let blocks = 2 + 1008 * 32_224;
    let mut sim = Simulator::new(blocks).unwrap();
    let decoded = format(&mut sim, &config(blocks, 1, 512, Integrity::Off)).unwrap();
    let ctx = Context::new(&decoded, 1).unwrap();
    let g = ctx.group;
    assert_eq!((g.bitmap_blocks(), g.summary_blocks()), (1008, 2));
    let image = sim.into_durable();
    // Fixture-supplied: the formatted bitmaps with a new generation.
    let bitmaps = |ks: std::ops::Range<u64>| {
        let images = ks
            .map(|k| {
                let home = g.bitmap_start() + k;
                let mut block = peek(&image, home);
                block[48..56].copy_from_slice(&2u64.to_le_bytes());
                reseal(&mut block);
                (home, Arc::new(block))
            })
            .collect();
        metadata(images)
    };
    for (ks, summaries) in [(500..750, 1), (800..1008, 2)] {
        let count = ks.end - ks.start;
        let txn = bitmaps(ks);
        let (_, cut) = session(&image, &ctx, |w, sim| commit(w, sim, &txn).unwrap());
        let (r, end, _) = reopen(&cut, &ctx).unwrap();
        assert_eq!(r.traffic.reads, summaries);
        assert_eq!(r.traffic.writes, count + summaries + 2);
        println!("SUMMARY,bitmaps={count},reads={summaries},writes={summaries}");
        let limit = astrafs_core::format2::envelope::Generation::AtMost(2);
        for i in 0..g.summary_blocks() {
            let at = g.summary_start() + i;
            let block = peek(&end, at);
            let s = astrafs_core::format2::free::Summary::decode(&block, at, limit, &ctx).unwrap();
            for k in 1007 * i..(1007 * (i + 1)).min(1008) {
                let home = g.bitmap_start() + k;
                let block = peek(&end, home);
                s.compare(&Bitmap::decode(&block, home, limit, &ctx).unwrap())
                    .unwrap();
            }
        }
        // A torn summary needs its other bitmap homes. The specification's
        // bound of min(bitmap images, S) reads does not cover this.
        let torn = poke(&cut, g.summary_start(), |b| b[600] ^= 1);
        let (r, repaired, _) = reopen(&torn, &ctx).unwrap();
        assert_eq!(r.summaries_rebuilt, 1);
        assert_eq!(
            peek(&repaired, g.summary_start()),
            peek(&end, g.summary_start())
        );
        println!("SUMMARY,torn,reads={}", r.traffic.reads);
        assert!(r.traffic.reads <= summaries + 1007);
        // A damaged bitmap home in that group stops after the floor.
        let bad = poke(&torn, g.bitmap_start() + 3, |b| b[99] ^= 1);
        let error = reopen(&bad, &ctx).unwrap_err();
        assert!(matches!(error, RecoverError::Structure { .. }), "{error:?}");
    }
}

/// The largest ring of the format, full of the smallest transactions: the
/// scan reads each position once and stops without a probe.
#[test]
fn the_largest_ring() {
    let blocks = 2 + 65_536 + 200;
    let mut sim = Simulator::new(blocks).unwrap();
    let decoded = format(&mut sim, &config(blocks, 1, 65_536, Integrity::Off)).unwrap();
    let ctx = Context::new(&decoded, 1).unwrap();
    let mut v = Volume::formatted(ctx, CommitOrder::TwoFlush);
    // Start one block before the end of the ring.
    let image = sim.into_durable();
    let mut tail = selected(&image, &ctx);
    tail.next = ctx.group.ring_start() + ctx.group.ring_len() - 1;
    let image = sole_tail(&image, &ctx, &tail);
    let create = v.apply(&[Op::Create("a")]);
    let touches: Vec<_> = (0..500).map(|_| v.apply(&[Op::Touch("a")])).collect();
    let ((), cut) = session(&image, &ctx, |w, sim| {
        for t in [&create].into_iter().chain(&touches) {
            commit(w, sim, t).unwrap();
        }
    });
    let mut memory = Memory::new(&ctx);
    let mut sim = Simulator::reopen(cut);
    let r = recover(&mut sim, &ctx, &mut memory.storage()).unwrap();
    let c = r.classification;
    assert_eq!(c.transactions, 501);
    assert!(matches!(c.stop.reason, StopReason::End(_)));
    assert_eq!(c.reads.ring, 1 + 1 + create.images.len() as u64 + 1000);
    v.check(&mut reader(&sim.into_durable()), &[]).unwrap();
}

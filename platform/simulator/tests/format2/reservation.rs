// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One reservation for every legal ring: the mixed shape that fills images
//! and damage reports together.
//!
//! The damage here is a resource stress case. It lies far outside the
//! single-fault guarantee.

use crate::{
    fixture::{Op, Txn, Volume},
    overlap::largest,
    resources::{copies, full, metadata, most_damage},
    rig::{
        Memory, commit, formatted, mutations, peek, poke, reader, ring_reads, selected, session,
        sole_tail,
    },
};
use astrafs_core::format2::{
    Context,
    envelope::canonical,
    journal::{
        recover::{RecoverError, Recovery, recover},
        scan::{Classification, Retention, ScanError, StopReason, classify},
        storage::{FIXED_BYTES, Limits, Reservation, Resource, TransactionRecord},
        tail::Tail,
        writer::{Clean, CommitOrder},
    },
    layout::Layout,
};
use astrafs_simulator::{Image, Operation, SimError, Simulator};
use std::collections::BTreeSet;

/// Two `DATA_CHECK` transactions with 256 and 254 new data blocks and a
/// metadata-only follower, padded to 250, 250 and 5 images: a full ring.
pub struct Mixed {
    pub image: Image,
    pub ctx: Context,
    pub volume: Volume,
    pub txns: [Txn; 3],
    /// Every new data block, in replay order.
    pub data: Vec<u64>,
}

pub fn mixed() -> Mixed {
    let (image, ctx, mut volume) = formatted(CommitOrder::DataCheck, 2000);
    let setup = volume.apply(&[Op::Mkdir("d"), Op::Create("a"), Op::Create("b")]);
    let leaf = setup
        .images
        .iter()
        .find(|(_, b)| b.starts_with(b"AFS2DIRT"))
        .expect("the root directory leaf")
        .1
        .clone();
    volume.quarantine.clear();
    let mut txns = [
        volume.apply(&[Op::Write("a", 0, (0..256).collect())]),
        volume.apply(&[Op::Write("b", 0, (300..554).collect())]),
        volume.apply(&[Op::Touch("a")]),
    ];
    // Pad with copies of a leaf in the free space at the end of the group.
    let mut home = ctx.group.end() - 600;
    for (txn, (sequence, count)) in txns.iter_mut().zip([(3, 250), (4, 250), (5, 5)]) {
        let more = count - txn.images.len() as u64;
        txn.images
            .extend(copies(&leaf, home..home + more, sequence));
        home += more;
    }
    assert!(home <= ctx.group.end());
    // The padding overlaps no live tree, no external data and no other image.
    let data: Vec<_> = txns.iter().flat_map(|t| &t.data).map(|d| d.0).collect();
    let padding = ctx.group.end() - 600..home;
    assert!(
        volume
            .homes
            .keys()
            .chain(&data)
            .all(|b| !padding.contains(b))
    );
    let distinct: BTreeSet<_> = data.iter().collect();
    assert_eq!((data.len(), distinct.len()), (510, 510));

    let ((), image) = session(&image, &ctx, |w, sim| {
        commit(w, sim, &setup).unwrap();
        w.checkpoint(sim, Clean::Never).unwrap();
        for t in &txns {
            commit(w, sim, t).unwrap();
        }
        assert_eq!((w.ring_used(), w.usage().images), (508, 505));
    });
    assert_eq!(selected(&image, &ctx).c, 2);
    Mixed {
        image,
        ctx,
        volume,
        txns,
        data,
    }
}

impl Mixed {
    /// Damage the first `n` new data blocks, after all commits are durable.
    pub fn damaged(&self, n: usize) -> Image {
        self.data[..n]
            .iter()
            .fold(self.image.clone(), |image, block| {
                assert!(peek(&image, *block) != [0; 4096]);
                poke(&image, *block, |b| b[5] ^= 1)
            })
    }
}

fn attempt(image: &Image, ctx: &Context, memory: &mut Memory) -> (Attempt, Simulator) {
    let mut sim = Simulator::reopen(image.clone());
    let result = recover(&mut sim, ctx, &mut memory.storage());
    ring_reads(sim.trace(), ctx);
    (result, sim)
}

type Attempt = Result<Recovery, RecoverError<SimError>>;

/// The whole report against what the history itself says: `txns` in ring
/// order with their first sequence, and `damage` by transaction.
fn check_report(
    image: &Image,
    ctx: &Context,
    c: &Classification,
    memory: &Memory,
    first: u64,
    txns: &[Txn],
    damaged: &[usize],
) {
    let g = &ctx.group;
    let (mut offset, mut images, mut damage) = (0, 0, 0);
    assert_eq!(c.transactions, txns.len());
    for (q, txn) in txns.iter().enumerate() {
        let position =
            g.ring_start() + (selected(image, ctx).next - g.ring_start() + offset) % g.ring_len();
        let checksum = peek(image, position)[4092..].try_into().unwrap();
        let data_check = txn.order == CommitOrder::DataCheck;
        let want = TransactionRecord {
            sequence: first + q as u64,
            position,
            checksum: u32::from_le_bytes(checksum),
            first_image: images,
            images: txn.images.len(),
            data_count: if data_check { txn.data.len() } else { 0 },
            first_damage: damage,
            damage: damaged[q],
        };
        assert_eq!(c.transaction(&memory.records, ctx, q), Some(want));
        for (i, (home, bytes)) in txn.images.iter().enumerate() {
            let seen = c.image(&memory.records, images + i).unwrap();
            assert_eq!((seen.home, seen.checksum), (*home, canonical(bytes)));
            assert!(seen.is_metadata());
        }
        offset += 1 + txn.images.len() as u64;
        images += txn.images.len();
        damage += damaged[q];
    }
    assert_eq!((c.images, c.damage), (images, damage));
    assert_eq!(c.transaction(&memory.records, ctx, txns.len()), None);
    assert_eq!(c.image(&memory.records, images), None);
}

fn fresh(ctx: &Context) -> Memory {
    Memory::reserved(ctx, Reservation::for_group(ctx)).unwrap()
}

/// The same capacities, chosen from the ring length alone, hold the ring with
/// the most images, the most transactions, the most damage, and the most of
/// images and damage together. None of them needs a second attempt.
#[test]
fn one_reservation_holds_every_ring() {
    let (large, large_ctx) = largest();
    let (damaged, damaged_ctx, ..) = most_damage();
    let m = mixed();
    let (many, many_ctx) = {
        let (image, ctx, mut v) = formatted(CommitOrder::TwoFlush, 64);
        let create = v.apply(&[Op::Create("a")]);
        let touches: Vec<_> = (0..254).map(|_| v.apply(&[Op::Touch("a")])).collect();
        let ((), image) = session(&image, &ctx, |w, sim| {
            commit(w, sim, &create).unwrap();
            w.checkpoint(sim, Clean::Never).unwrap();
            for t in &touches {
                commit(w, sim, t).unwrap();
            }
            assert_eq!(w.ring_used(), 508);
        });
        (image, ctx)
    };
    let mut cases = vec![
        ("505 images", large, large_ctx, [505, 3, 0]),
        ("254 transactions", many, many_ctx, [254, 254, 0]),
        ("510 damaged blocks", damaged, damaged_ctx, [11, 4, 510]),
    ];
    for n in [93, 94, 510] {
        let name =
            ["mixed, 93", "mixed, 94", "mixed, 510"][usize::from(n > 93) + usize::from(n > 94)];
        cases.push((name, m.damaged(n), m.ctx, [505, 3, n as u64]));
    }
    for (name, image, ctx, [images, transactions, damage]) in &cases {
        let size = Reservation::for_group(ctx);
        assert_eq!((size.pages, size.records, size.damage), (505, 508, 510));
        let mut memory = fresh(ctx);
        let backing = memory.backing();
        assert_eq!((backing, size.bytes()), (2_113_424, 2_113_424));
        assert_eq!(memory.limits.bytes - backing, 144);
        let (result, _) = attempt(image, ctx, &mut memory);
        let c = result.unwrap().classification;
        let u = c.usage;
        assert_eq!(
            [u.images, u.transactions, u.damage],
            [*images, *transactions, *damage]
        );
        assert_eq!(
            u.bytes,
            4112 * images + 64 * transactions + 24 * damage + FIXED_BYTES
        );
        assert!(u.bytes <= memory.limits.bytes);
        // Nothing grew.
        assert_eq!(memory.backing(), backing);
        println!(
            "RESERVED,{name},charged={},backing={backing},spare={},page pointers=0",
            u.bytes,
            memory.limits.bytes - backing
        );
        // The diagnostic gives the same report with one image page.
        let mut one = Memory::reserved(ctx, Reservation { pages: 1, ..size }).unwrap();
        let mut sim = Simulator::reopen(image.clone());
        let mut d = classify(&mut sim, ctx, &mut one.storage(), Retention::Release).unwrap();
        assert_eq!((mutations(sim.trace()), d.usage.pages), (0, 1));
        d.usage = u;
        assert_eq!(d, c);
        assert!(one.records == memory.records);
        assert_eq!(one.damage, memory.damage);
    }
}

/// The mixed ring in full: reads, installs, reports and affected files.
#[test]
fn a_full_ring_with_full_damage() {
    let m = mixed();
    let image = m.damaged(510);
    let mut memory = fresh(&m.ctx);
    let (result, sim) = attempt(&image, &m.ctx, &mut memory);
    let r = result.unwrap();
    let c = r.classification;
    assert_eq!((c.reads.ring, c.reads.data, c.reads.tails), (508, 510, 4));
    assert_eq!(c.stop.reason, StopReason::RingFull);
    assert_eq!(c.usage.bytes, memory.limits.bytes);
    assert_eq!(c.next, selected(&image, &m.ctx).next);
    check_report(&image, &m.ctx, &c, &memory, 3, &m.txns, &[256, 254, 0]);
    let reported: Vec<_> = memory.damage.iter().map(|d| d.physical).collect();
    assert_eq!(reported, m.data);
    let logical: Vec<_> = memory.damage.iter().map(|d| (d.inode, d.logical)).collect();
    let want: Vec<_> = [("a", 256), ("b", 254)]
        .iter()
        .flat_map(|(name, n)| (0..*n).map(|l| (m.volume.inode(name), l)))
        .collect();
    assert_eq!(logical, want);

    // Phase 2 reads one summary home and nothing of the ring. The homes are
    // written in ring order.
    let g = &m.ctx.group;
    let trace = sim.trace();
    let fence = trace.iter().position(|o| *o == Operation::Flush).unwrap();
    let reads: Vec<_> = trace[fence..]
        .iter()
        .filter(|o| matches!(o, Operation::Read(_)))
        .collect();
    assert_eq!(reads, [&Operation::Read(g.summary_start())]);
    let homes = m.txns.iter().flat_map(|t| &t.images).map(|i| i.0);
    let homes: Vec<_> = homes.map(Operation::Write).collect();
    assert_eq!(trace[fence + 4..fence + 4 + 505], homes);
    assert_eq!((r.traffic.writes, r.traffic.flushes), (505 + 5, 4));
    println!(
        "MIXED,ring={},data={},tails={},phase-2 reads={},writes={},flushes={}",
        c.reads.ring,
        c.reads.data,
        c.reads.tails,
        r.traffic.reads,
        r.traffic.writes,
        r.traffic.flushes
    );
    // Every damaged block fails its read. The rest of the tree is exact.
    let end = sim.into_durable();
    m.volume.check(&mut reader(&end), &m.data).unwrap();
    assert!(m.volume.check(&mut reader(&end), &m.data[1..]).is_err());
}

/// One unit less of anything refuses before the fence, and the same memory
/// then serves the same ring again.
#[test]
fn too_little_still_refuses() {
    let m = mixed();
    let image = m.damaged(510);
    let full = Reservation::for_group(&m.ctx);
    let limit = Limits::for_group(&m.ctx).bytes;
    let less = |pages, records, damage| Reservation {
        pages: full.pages - pages,
        records: full.records - records,
        damage: full.damage - damage,
    };
    for (kind, size, bytes, needed) in [
        (Resource::Pages, less(1, 0, 0), limit, 505),
        (Resource::Records, less(0, 1, 0), limit, 508),
        (Resource::DamageRecords, less(0, 0, 1), limit, 510),
        (Resource::Bytes, full, limit - 1, limit),
    ] {
        let mut memory = Memory::reserved(&m.ctx, size).unwrap();
        memory.limits.bytes = bytes;
        let (result, sim) = attempt(&image, &m.ctx, &mut memory);
        match result {
            Err(RecoverError::Scan(ScanError::Resource(e))) => {
                assert_eq!((e.resource, e.needed), (kind, needed));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(mutations(sim.trace()), 0);
        assert!(sim.into_durable() == image);
    }
}

/// The newest transaction is staged into the last free slots and then
/// discarded. The records of the accepted ones stay as they were, and it
/// still proves that its predecessor was followed.
#[test]
fn a_staged_discard_keeps_the_report() {
    let m = mixed();
    let g = &m.ctx.group;
    let next = selected(&m.image, &m.ctx).next;
    let last = g.ring_start() + (next - g.ring_start() + 507) % g.ring_len();
    let image = poke(&m.damaged(510), last, |b| b[700] ^= 1);
    let mut memory = fresh(&m.ctx);
    let (result, _) = attempt(&image, &m.ctx, &mut memory);
    let c = result.unwrap().classification;
    assert_eq!(c.discarded.unwrap().sequence, 5);
    assert_eq!((c.usage.images, c.usage.transactions), (505, 3));
    check_report(&image, &m.ctx, &c, &memory, 3, &m.txns[..2], &[256, 254]);
}

/// Homes that repeat, a ring that wraps at each boundary, and the last
/// sequences there are.
#[test]
fn reports_across_the_ring_end_and_the_last_sequences() {
    let (image, ctx, txns) = full(true);
    let mut memory = fresh(&ctx);
    let (result, _) = attempt(&image, &ctx, &mut memory);
    let c = result.unwrap().classification;
    check_report(&image, &ctx, &c, &memory, 3, &txns, &[0, 0]);

    let (base, ctx, _) = formatted(CommitOrder::TwoFlush, 700);
    let leaf = txns[0].images[0].1.clone();
    let g = ctx.group;
    let start = selected(&base, &ctx);
    for index in [0, 1, 9, 258, 259, 260, 506, 507] {
        let tail = Tail {
            c: u64::MAX - 3,
            next: g.ring_start() + index,
            ..start
        };
        let image = sole_tail(&base, &ctx, &tail);
        let mut home = g.end() - 600;
        let txns = [(2, 250), (1, 250), (0, 5)].map(|(back, count)| {
            let images = copies(&leaf, home..home + count, u64::MAX - back);
            home += count;
            metadata(images)
        });
        let ((), image) = session(&image, &ctx, |w, sim| {
            for t in &txns {
                commit(w, sim, t).unwrap();
            }
        });
        let mut memory = fresh(&ctx);
        let (result, sim) = attempt(&image, &ctx, &mut memory);
        let c = result.unwrap().classification;
        assert_eq!((c.newest, c.reads.ring), (u64::MAX, 508));
        check_report(&image, &ctx, &c, &memory, u64::MAX - 2, &txns, &[0; 3]);
        let end = sim.into_durable();
        for (home, bytes) in txns.iter().flat_map(|t| &t.images) {
            assert_eq!(peek(&end, *home), **bytes);
        }
    }
}

/// The arithmetic for every ring length of the format, and the real
/// capacities of three of them.
#[test]
fn the_reservation_fits_at_every_ring_length() {
    let (_, mut ctx, _) = formatted(CommitOrder::TwoFlush, 64);
    let mut lengths = 0;
    for journal in 512..=65_536 {
        let layout = Layout::new(1 << 20, 1, journal).unwrap();
        ctx.group = layout.group_by_id(1).unwrap();
        let r = u64::from(journal) - 4;
        let k = r.div_ceil(251);
        let size = Reservation::for_group(&ctx);
        assert_eq!(size.bytes(), 4136 * r - 4096 * k + 48 + 24_576);
        assert_eq!(Limits::for_group(&ctx).bytes - size.bytes(), 48 * k);
        assert!(size.pages * 4096 <= 256 << 20 && r <= u64::from(u16::MAX));
        if [512, 1024, 65_536].contains(&journal) {
            let memory = Memory::reserved(&ctx, size).unwrap();
            assert_eq!(memory.backing(), size.bytes());
            println!(
                "RESERVATION,J={journal},backing={},spare={}",
                memory.backing(),
                48 * k
            );
        }
        lengths += 1;
    }
    assert_eq!(lengths, 65_025);
}

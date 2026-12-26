// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Summary homes: which blocks an installation reads, the final bytes, and a
//! damaged bitmap block met during a rebuild. The bitmap transactions are
//! fixture-supplied: valid blocks that no allocation made.

use crate::{
    fixture::{Bytes, Op, Txn},
    resources::metadata,
    rig::{
        Memory, commit, config, formatted, peek, poke, reader, reseal, selected, session,
        session_in, store, tails,
    },
};
use astrafs_core::{
    Block, BlockDevice,
    format2::{
        Context, Structure,
        journal::{
            Step,
            recover::{RecoverError, recover},
            tail::TailSelection,
            writer::{Clean, CommitOrder, WriteError},
        },
        layout::TailSlot,
        mkfs::{Integrity, format},
    },
};
use astrafs_simulator::{Image, Operation, Simulator};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    sync::Arc,
};

/// 1,008 bitmap blocks: one full summary page and one with a single entry.
fn large() -> (Image, Context) {
    let blocks = 2 + 1008 * 32_224;
    let mut sim = Simulator::new(blocks).unwrap();
    let decoded = format(&mut sim, &config(blocks, 1, 512, Integrity::Off)).unwrap();
    let ctx = Context::new(&decoded, 1).unwrap();
    let g = ctx.group;
    assert_eq!((g.bitmap_blocks(), g.summary_blocks()), (1008, 2));
    (sim.into_durable(), ctx)
}

/// New versions of the bitmaps `ks`, each with two more bits set, which
/// depend on the sequence.
fn bitmaps(image: &Image, ctx: &Context, ks: Range<u64>, sequence: u64) -> Txn {
    metadata(
        ks.map(|k| {
            let home = ctx.group.bitmap_start() + k;
            let mut block = peek(image, home);
            for bit in [900 * sequence, 9000 + 7 * k] {
                block[64 + bit as usize / 8] |= 1 << (bit % 8);
            }
            block[48..56].copy_from_slice(&sequence.to_le_bytes());
            reseal(&mut block);
            (home, Arc::new(block) as Bytes)
        })
        .collect(),
    )
}

/// Free blocks and longest run, counted one bit at a time.
fn count(bitmap: &Block) -> [u8; 4] {
    let (mut free, mut longest, mut run) = (0u16, 0u16, 0u16);
    for bit in 0..32_224 {
        if bitmap[64 + bit / 8] >> (bit % 8) & 1 == 0 {
            free += 1;
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let [a, b] = free.to_le_bytes();
    let [c, d] = longest.to_le_bytes();
    [a, b, c, d]
}

/// The bytes that summary page `j` must have, from the bitmap homes alone.
/// The envelope is that of the formatted page with a new generation.
fn page(
    formatted: &Image,
    end: &Image,
    ctx: &Context,
    j: u64,
    generation: u64,
    known: &mut BTreeMap<Vec<u8>, [u8; 4]>,
) -> Block {
    let g = &ctx.group;
    let mut out = peek(formatted, g.summary_start() + j);
    for k in (1007 * j)..(1007 * (j + 1)).min(g.bitmap_blocks()) {
        let bitmap = peek(end, g.bitmap_start() + k);
        let body = bitmap[64..4092].to_vec();
        let value = *known.entry(body).or_insert_with(|| count(&bitmap));
        let at = 64 + 4 * (k - 1007 * j) as usize;
        out[at..at + 4].copy_from_slice(&value);
    }
    out[48..56].copy_from_slice(&generation.to_le_bytes());
    reseal(&mut out);
    out
}

/// Reads that a trace issues from the first home write on.
fn home_reads(trace: &[Operation], ctx: &Context) -> Vec<u64> {
    trace
        .iter()
        .filter_map(|op| match op {
            Operation::Read(b) if *b >= ctx.group.bitmap_start() => Some(*b),
            _ => None,
        })
        .collect()
}

/// A page is read once if an installed bitmap block belongs to it. A damaged
/// one also needs each bitmap home that was not installed, once.
#[test]
fn reads_follow_the_touched_pages() {
    let (image, ctx) = large();
    let g = ctx.group;
    let mut known = BTreeMap::new();
    let plain = {
        // The anchor alone, and no bitmap image at all.
        let mut anchor = peek(&image, g.start());
        anchor[48..56].copy_from_slice(&2u64.to_le_bytes());
        reseal(&mut anchor);
        metadata(vec![(g.start(), Arc::new(anchor))])
    };
    let cases = [
        ("one page", vec![bitmaps(&image, &ctx, 500..750, 2)]),
        ("both pages", vec![bitmaps(&image, &ctx, 800..1008, 2)]),
        ("last page", vec![bitmaps(&image, &ctx, 1007..1008, 2)]),
        (
            "repeated",
            vec![
                bitmaps(&image, &ctx, 900..1008, 2),
                bitmaps(&image, &ctx, 1000..1008, 3),
                bitmaps(&image, &ctx, 990..1007, 4),
            ],
        ),
        ("no bitmap", vec![plain]),
    ];
    let mut additional = BTreeMap::new();
    for (name, txns) in &cases {
        let installed: BTreeSet<_> = txns
            .iter()
            .flat_map(|t| &t.images)
            .filter_map(|i| g.bitmap_index(i.0))
            .collect();
        let newest = 1 + txns.len() as u64;
        let versions: usize = txns.iter().map(|t| t.images.len()).sum();
        let ((), cut) = session(&image, &ctx, |w, sim| {
            for t in txns {
                commit(w, sim, t).unwrap();
            }
        });
        for torn in [vec![], vec![0], vec![1], vec![0, 1]] {
            let tear = |b: &mut Block| b[600..700].fill(0xee);
            let mut want = Vec::new();
            let mut touched = 0;
            for j in 0..2 {
                let covered = 1007 * j..(1007 * (j + 1)).min(1008);
                if !covered.clone().any(|k| installed.contains(&k)) {
                    continue;
                }
                touched += 1;
                want.push(g.summary_start() + j);
                if torn.contains(&j) {
                    let rest = covered.filter(|k| !installed.contains(k));
                    want.extend(rest.map(|k| g.bitmap_start() + k));
                }
            }
            // Recovery.
            let bad = torn
                .iter()
                .fold(cut.clone(), |i, j| poke(&i, g.summary_start() + j, tear));
            let mut sim = Simulator::reopen(bad.clone());
            let r = recover(&mut sim, &ctx, &mut Memory::new(&ctx).storage()).unwrap();
            assert_eq!(home_reads(sim.trace(), &ctx), want, "{name} {torn:?}");
            assert_eq!(r.traffic.reads, want.len() as u64);
            // Every version is installed, in order.
            assert_eq!(r.traffic.writes, versions as u64 + touched + 4);
            let flushes = r.traffic.flushes;
            assert_eq!(flushes, 4);
            let recovered = sim.into_durable();

            // A checkpoint of the same transactions, from intact pages that
            // are damaged while the writer runs.
            let ((), checkpointed) = session(&image, &ctx, |w, sim| {
                for t in txns {
                    commit(w, sim, t).unwrap();
                }
                for j in &torn {
                    let mut block = peek(&image, g.summary_start() + j);
                    tear(&mut block);
                    sim.write(g.summary_start() + j, &block).unwrap();
                }
                sim.flush().unwrap();
                let from = sim.trace().len();
                let done = w.checkpoint(sim, Clean::Never).unwrap();
                assert_eq!(home_reads(&sim.trace()[from..], &ctx), want);
                assert_eq!(
                    (done.traffic.reads, done.traffic.flushes),
                    (want.len() as u64, 3)
                );
                let rebuilt = torn
                    .iter()
                    .filter(|&&j| want.contains(&(g.summary_start() + j)));
                assert_eq!(done.summaries_rebuilt, rebuilt.count() as u64);
            });
            for end in [&recovered, &checkpointed] {
                for j in 0..2 {
                    let at = g.summary_start() + j;
                    if want.contains(&at) {
                        let expected = page(&image, end, &ctx, j, newest, &mut known);
                        assert!(peek(end, at) == expected, "{name} {torn:?} {j}");
                    } else {
                        // Not touched, not read, not repaired.
                        assert!(peek(end, at) == peek(&bad, at));
                    }
                }
                for t in txns {
                    for (home, _) in &t.images {
                        let last = txns.iter().rev().flat_map(|t| &t.images);
                        let last = last.clone().find(|i| i.0 == *home).unwrap();
                        assert!(peek(end, *home) == *last.1);
                    }
                }
            }
            println!(
                "SUMMARY,{name},torn={torn:?},reads={},writes={touched}",
                want.len()
            );
            additional.insert((*name, torn), want.len());
        }
    }
    let reads = |name, torn: &[u64]| additional[&(name, torn.to_vec())];
    assert_eq!(reads("one page", &[]), 1);
    assert_eq!(reads("one page", &[0]), 758);
    assert_eq!(reads("one page", &[1]), 1);
    assert_eq!(reads("both pages", &[]), 2);
    assert_eq!(reads("both pages", &[0]), 802);
    assert_eq!(reads("both pages", &[1]), 2);
    assert_eq!(reads("both pages", &[0, 1]), 802);
    assert_eq!(reads("last page", &[0, 1]), 1);
    assert_eq!(reads("no bitmap", &[0, 1]), 0);
}

/// The most that one page can cost: one installed bitmap block of 1,007.
#[test]
fn the_largest_rebuild() {
    let (image, ctx) = large();
    let txn = bitmaps(&image, &ctx, 5..6, 2);
    let ((), cut) = session(&image, &ctx, |w, sim| {
        commit(w, sim, &txn).unwrap();
    });
    let bad = poke(&cut, ctx.group.summary_start(), |b| b[600] ^= 1);
    let mut sim = Simulator::reopen(bad);
    let r = recover(&mut sim, &ctx, &mut Memory::new(&ctx).storage()).unwrap();
    assert_eq!(r.traffic.reads, 1 + 1006);
}

/// A bitmap home that the rebuild needs is damaged. This is found after the
/// floor and the home writes: recovery stops there with that error, admits no
/// writer and issues nothing more. The next open meets it again, whether or
/// not the unflushed homes survived.
#[test]
fn a_damaged_bitmap_home_stops_a_rebuild() {
    // Two bitmap blocks. The transaction installs only the first.
    let (image, ctx, mut v) = formatted(CommitOrder::TwoFlush, 32_224 + 100);
    let g = ctx.group;
    assert_eq!((g.bitmap_blocks(), g.summary_blocks()), (2, 1));
    let txn = v.apply(&[Op::Create("a"), Op::Write("a", 0, vec![1])]);
    let other = g.bitmap_start() + 1;
    assert!(txn.images.iter().any(|i| i.0 == g.bitmap_start()));
    assert!(txn.images.iter().all(|i| i.0 != other));
    let ((), cut) = session(&image, &ctx, |w, sim| {
        commit(w, sim, &txn).unwrap();
    });
    let before = selected(&cut, &ctx);
    let good = peek(&cut, other);
    let torn = poke(&cut, g.summary_start(), |b| b[600] ^= 1);
    let bad = poke(&torn, other, |b| b[99] ^= 1);

    let stopped = |sim: &mut Simulator| {
        let mut memory = Memory::new(&ctx);
        let error = recover(sim, &ctx, &mut memory.storage()).unwrap_err();
        assert_eq!(error.refusal(), None);
        match error {
            RecoverError::Structure {
                step: Step::Homes,
                error,
            } => {
                assert_eq!(error.structure, Structure::Envelope);
                assert_eq!(error.address, Some(other));
            }
            other => panic!("{other:?}"),
        }
    };
    let homes: Vec<_> = txn.images.iter().map(|i| Operation::Write(i.0)).collect();
    let mut tail = vec![Operation::Read(g.summary_start()), Operation::Read(other)];
    let mut sim = Simulator::reopen(bad);
    stopped(&mut sim);
    // The fence, the durable floor, every home, the summary, the damage.
    let mut want = vec![Operation::Flush];
    let floor = TailSlot::for_count(before.k + 1).copies();
    want.extend(floor.map(|slot| Operation::Write(g.tail_address(slot))));
    want.push(Operation::Flush);
    want.extend(&homes);
    want.append(&mut tail);
    let fence = sim.trace().iter().position(|o| *o == Operation::Flush);
    let trace = &sim.trace()[fence.unwrap()..];
    println!("REBUILD,first,{trace:?}");
    assert_eq!(trace, want);
    // The homes are written and not flushed.
    let pending: BTreeSet<_> = sim.pending().collect();
    assert_eq!(pending, txn.images.iter().map(|i| i.0).collect());

    let mut kept = sim.restart();
    kept.flush().unwrap();
    let kept = kept.into_durable();
    let dropped = {
        // The same run again, for the device that lost its cache.
        let mut sim = Simulator::reopen(poke(&torn, other, |b| b[99] ^= 1));
        stopped(&mut sim);
        sim.into_durable()
    };
    for (name, image) in [("homes kept", kept), ("homes lost", dropped)] {
        let tail = selected(&image, &ctx);
        assert_eq!(
            (tail.floor, tail.k, tail.epoch),
            (2, before.k + 1, before.epoch)
        );
        assert!(matches!(
            tails(&image, &ctx).selection,
            TailSelection::Pair { .. }
        ));
        let survived = txn.images.iter().all(|(h, b)| peek(&image, *h) == **b);
        assert_eq!(survived, name == "homes kept");
        // Again: no second floor record, the same stop, no lost history.
        let mut sim = Simulator::reopen(image.clone());
        stopped(&mut sim);
        let fence = sim.trace().iter().position(|o| *o == Operation::Flush);
        let trace = &sim.trace()[fence.unwrap()..];
        println!("REBUILD,{name},{trace:?}");
        assert_eq!(trace[0], Operation::Flush);
        assert_eq!(&trace[1..], &want[4..]);
        // With that block repaired, the transaction is still there.
        let repaired = store(&image, &[(other, good)]);
        let mut sim = Simulator::reopen(repaired);
        let r = recover(&mut sim, &ctx, &mut Memory::new(&ctx).storage()).unwrap();
        assert_eq!((r.classification.newest, r.summaries_rebuilt), (2, 1));
        v.check(&mut reader(&sim.into_durable()), &[]).unwrap();
    }

    // A checkpoint stops in the same way, and so does its writer.
    let mut memory = Memory::new(&ctx);
    let ((), end) = session_in(&image, &mut memory, &ctx, |w, sim| {
        commit(w, sim, &txn).unwrap();
        for (at, offset) in [(g.summary_start(), 600), (other, 99)] {
            let mut block = peek(&image, at);
            block[offset] ^= 1;
            sim.write(at, &block).unwrap();
        }
        sim.flush().unwrap();
        let error = w.checkpoint(sim, Clean::Never).unwrap_err();
        assert!(matches!(
            error,
            WriteError::Structure {
                step: Step::Homes,
                error
            } if error.address == Some(other)
        ));
        let issued = sim.trace().len();
        assert_eq!(sim.trace()[issued - 1], Operation::Read(other));
        assert_eq!(w.checkpoint(sim, Clean::Never), Err(WriteError::Stopped));
        assert_eq!(sim.trace().len(), issued);
    });
    assert_eq!(selected(&end, &ctx).floor, 2);
}

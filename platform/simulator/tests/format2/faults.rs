// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Damage and lying devices: 512-byte tears, dropped and misdirected
//! writes, stale ring blocks, bit flips.
//!
//! These faults lie outside the crash contract. The tests state what each
//! one leaves. A row called `undetected` or `lost` is a limitation that they
//! keep visible. It is not evidence of durability.

use crate::{
    fixture::{Op, Txn, Volume},
    rig::{
        Memory, commit, formatted, mutations, peek, poke, reader, reopen, selected, session, store,
    },
};
use astrafs_core::{
    BLOCK_SIZE,
    format2::{
        Context,
        journal::{
            Step,
            recover::{RecoverError, recover},
            scan::{Refusal, ScanError, StopReason},
            writer::{Clean, CommitOrder, GroupWriter},
        },
        layout::TailSlot,
    },
};
use astrafs_simulator::{Fault, Image, Operation, Simulator};
use std::collections::BTreeMap;

const ORDERS: [CommitOrder; 2] = [CommitOrder::TwoFlush, CommitOrder::DataCheck];

/// Transactions 3 to 6 over a base state, with a checkpoint after 4.
struct Workload {
    image: Image,
    ctx: Context,
    states: Vec<Volume>,
    txns: Vec<Txn>,
}

const CHECKPOINT_AFTER: usize = 2;

fn workload(order: CommitOrder) -> Workload {
    workload_in(order, 64)
}

fn workload_in(order: CommitOrder, dynamic: u64) -> Workload {
    let (image, ctx, mut v) = formatted(order, dynamic);
    let setup = v.apply(&[
        Op::Create("a"),
        Op::Create("b"),
        Op::Write("a", 0, vec![1, 2]),
    ]);
    let (_, image) = session(&image, &ctx, |w, sim| {
        commit(w, sim, &setup).unwrap();
        w.checkpoint(sim, Clean::Never).unwrap();
    });
    v.quarantine.clear();
    let mut states = vec![v.clone()];
    let mut txns = Vec::new();
    for op in [
        Op::Write("a", 0, vec![3]),
        Op::Write("b", 0, vec![4, 5]),
        Op::Write("a", 1, vec![6]),
        Op::Write("b", 1, vec![7]),
    ] {
        txns.push(v.apply(&[op]));
        states.push(v.clone());
        if txns.len() == CHECKPOINT_AFTER {
            v.quarantine.clear();
        }
    }
    Workload {
        image,
        ctx,
        states,
        txns,
    }
}

/// What the next open makes of an image, against the acknowledged state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Verdict {
    /// The acknowledged state, exactly.
    Exact,
    /// The acknowledged state, except blocks whose reads fail with `EIO`.
    ReadError,
    /// A typed refusal of phase 1. No write, no flush, the bytes unchanged.
    Refused,
    /// Phase 2 stopped on a damaged bitmap home that a rebuild needed. The
    /// floor is durable and homes may be written. No writer is admitted.
    Stopped,
    /// An earlier complete state: acknowledged transactions are gone.
    Lost,
    /// Recovery succeeded and overwrote nothing wrong, but a home holds
    /// bytes that its own checks refuse when it is read next.
    DamagedHome,
    /// Recovery succeeded and a home holds an older valid version. Only a
    /// check across blocks can find it.
    StaleHome,
}

fn verdict(image: &Image, w: &Workload, acknowledged: usize) -> Verdict {
    let mut sim = Simulator::reopen(image.clone());
    let result = recover(&mut sim, &w.ctx, &mut Memory::new(&w.ctx).storage());
    let mutations = mutations(sim.trace());
    let end = sim.into_durable();
    let r = match result {
        Ok(r) => r,
        Err(RecoverError::Scan(ScanError::Refused(_))) => {
            assert_eq!(mutations, 0);
            assert!(end == *image);
            return Verdict::Refused;
        }
        Err(RecoverError::Structure {
            step: Step::Homes, ..
        }) => {
            assert!(mutations > 0);
            let tail = selected(&end, &w.ctx);
            assert!(tail.floor > tail.c);
            return Verdict::Stopped;
        }
        // The device has no fault here and the memory is the full budget.
        Err(e) => panic!("{e:?}"),
    };
    let n = (r.classification.newest - 2) as usize;
    let bad: Vec<_> = w.txns[..n]
        .iter()
        .flat_map(|t| &t.data)
        .filter(|(b, bytes)| {
            let newest = w.txns[..n]
                .iter()
                .rev()
                .flat_map(|t| &t.data)
                .find(|d| d.0 == *b);
            newest.is_some_and(|d| d.1 == *bytes) && peek(&end, *b) != **bytes
        })
        .map(|d| d.0)
        .collect();
    let exact = w.states[n].check(&mut reader(&end), &[]).is_ok();
    let partial = w.states[n].check(&mut reader(&end), &bad).is_ok();
    match (exact, partial) {
        _ if n < acknowledged && (exact || partial) => Verdict::Lost,
        (true, _) => Verdict::Exact,
        (_, true) => Verdict::ReadError,
        _ => {
            let damaged = w.states[n].homes.iter().any(|(home, bytes)| {
                let found = peek(&end, *home);
                let mut older = w.states[..n].iter().filter_map(|s| s.homes.get(home));
                found != **bytes && !older.any(|b| found == **b)
            });
            if damaged {
                Verdict::DamagedHome
            } else {
                Verdict::StaleHome
            }
        }
    }
}

/// Play the workload up to `stop` steps with one armed fault, then cut the
/// power. Returns the image and the acknowledged transactions.
fn play(w: &Workload, stop: usize, arm: &dyn Fn(&mut Simulator)) -> (Image, usize, Vec<Operation>) {
    let mut sim = Simulator::reopen(w.image.clone());
    let mut memory = Memory::new(&w.ctx);
    let r = recover(&mut sim, &w.ctx, &mut memory.storage()).unwrap();
    let (storage, held) = memory.split();
    let mut writer = GroupWriter::new(r.admission, storage, held);
    arm(&mut sim);
    let mut done = 0;
    let mut steps = 0;
    for (i, txn) in w.txns.iter().enumerate() {
        if steps == stop {
            break;
        }
        commit(&mut writer, &mut sim, txn).unwrap();
        done = i + 1;
        steps += 1;
        if done == CHECKPOINT_AFTER && steps < stop {
            // A checkpoint may stop on a damaged home that it must read.
            if writer.checkpoint(&mut sim, Clean::Never).is_err() {
                break;
            }
            steps += 1;
        }
    }
    let trace = sim.trace().to_vec();
    (sim.into_durable(), done, trace)
}

const STEPS: usize = 5;

/// The region of a written block, for the tallies.
fn region(w: &Workload, block: u64) -> &'static str {
    let g = &w.ctx.group;
    match block {
        b if g.is_tail(b) => "tail",
        b if g.ring_index(b).is_some() => "ring",
        b if b >= g.summary_start() && b < g.data_start() => "summary",
        b if w.txns.iter().flat_map(|t| &t.data).any(|d| d.0 == b) => "external data",
        _ => "home",
    }
}

/// Every single write of the workload is dropped by a device that
/// acknowledges its flush, or stored at another block, and power fails after
/// every later step.
#[test]
fn dropped_and_misdirected_writes() {
    for order in ORDERS {
        let w = workload(order);
        let (_, _, trace) = play(&w, STEPS, &|_| {});
        let first = {
            let mut sim = Simulator::reopen(w.image.clone());
            recover(&mut sim, &w.ctx, &mut Memory::new(&w.ctx).storage()).unwrap();
            sim.trace().len()
        };
        let g = &w.ctx.group;
        let next = g.ring_start() + 200;
        let targets = [
            ("free ring slot", next),
            ("free data block", g.end() - 1),
            ("oldest live descriptor", selected(&w.image, &w.ctx).next),
            ("anchor", g.start()),
        ];
        let mut tally: BTreeMap<(&str, &str, Verdict), usize> = BTreeMap::new();
        for at in first..trace.len() {
            let Operation::Write(block) = trace[at] else {
                continue;
            };
            let flush = (at..).find(|&i| trace[i] == Operation::Flush).unwrap();
            for stop in 1..=STEPS {
                let mut record = |fault, (image, done, seen): (Image, usize, Vec<Operation>)| {
                    // The fault must lie inside the part that was played.
                    if seen.len() > flush {
                        let v = verdict(&image, &w, done);
                        *tally.entry((region(&w, block), fault, v)).or_default() += 1;
                    }
                };
                let dropped = play(&w, stop, &|sim| {
                    sim.inject_lying_flush_at(flush, &[block]).unwrap()
                });
                record("dropped", dropped);
                for (name, to) in targets {
                    if to != block {
                        let moved = play(&w, stop, &|sim| {
                            sim.inject_at(at, Fault::Misdirect(to)).unwrap()
                        });
                        record(name, moved);
                    }
                }
            }
        }
        for ((region, fault, v), n) in &tally {
            println!("FAULT,{order:?},{region},{fault},{v:?},{n}");
        }
        // Neither ring nor tail faults leave a wrong home, unless the write
        // itself landed on one.
        for (region, fault, v) in tally.keys() {
            match v {
                Verdict::DamagedHome => assert_eq!(*fault, "anchor"),
                Verdict::StaleHome => assert!(["home", "summary"].contains(region)),
                // Q6: the write belongs to the ring or landed on a live
                // descriptor. Lost external data is another matter: the
                // data-check window of the newest transaction.
                Verdict::Lost if *fault == "oldest live descriptor" => {}
                Verdict::Lost if *region == "external data" => {
                    assert_eq!(order, CommitOrder::DataCheck);
                }
                Verdict::Lost => assert_eq!(*region, "ring"),
                // One bitmap block, which every transaction here installs.
                Verdict::Stopped => panic!("{region} {fault}"),
                _ => {}
            }
        }
    }
}

/// One flipped bit in each sector of every live block, one at a time.
#[test]
fn bit_flips() {
    for order in ORDERS {
        let w = workload(order);
        let (image, done, _) = play(&w, STEPS, &|_| {});
        assert_eq!((done, verdict(&image, &w, done)), (4, Verdict::Exact));
        let g = &w.ctx.group;
        let tail = selected(&image, &w.ctx);
        let a5 = tail.next;
        let a6 = a5 + 1 + w.txns[2].images.len() as u64;
        let end = a6 + 1 + w.txns[3].images.len() as u64;
        let slot = g.tail_address(tail.slot());
        let stale = g.tail_address(TailSlot::A) + g.tail_address(TailSlot::B) - slot;
        let mut tally: BTreeMap<(&str, Verdict), usize> = BTreeMap::new();
        let mut flip = |name, block| {
            for sector in 0..8 {
                let bad = poke(&image, block, |b| b[sector * 512 + 77] ^= 1 << sector);
                let v = verdict(&bad, &w, done);
                *tally.entry((name, v)).or_default() += 1;
            }
        };
        flip("selected tail", slot);
        flip("stale tail", stale);
        flip("descriptor 5", a5);
        (a5 + 1..a6).for_each(|b| flip("image of 5", b));
        flip("descriptor 6", a6);
        (a6 + 1..end).for_each(|b| flip("image of 6", b));
        w.txns[2].data.iter().for_each(|d| flip("data of 5", d.0));
        w.txns[3].data.iter().for_each(|d| flip("data of 6", d.0));
        let covered: Vec<_> = [&w.txns[2], &w.txns[3]]
            .iter()
            .flat_map(|t| &t.images)
            .map(|i| i.0)
            .collect();
        covered
            .iter()
            .for_each(|b| flip("home with a live image", *b));
        flip("end of the ring", end);
        println!("FLIP,{order:?},{tally:?}");
        let all = |name, v| {
            let total: usize = tally
                .iter()
                .filter(|((n, _), _)| *n == name)
                .map(|(_, n)| n)
                .sum();
            assert_eq!(tally.get(&(name, v)), Some(&total), "{name}");
        };
        all("stale tail", Verdict::Exact);
        all("selected tail", Verdict::Exact);
        all("image of 5", Verdict::Refused);
        // Descriptor 6 is intact behind the gap.
        all("descriptor 5", Verdict::Refused);
        // The accepted window: these look like a torn commit or an empty slot.
        all("image of 6", Verdict::Lost);
        all("descriptor 6", Verdict::Lost);
        all("data of 5", Verdict::ReadError);
        let newest = match order {
            CommitOrder::TwoFlush => Verdict::ReadError,
            // The data-check window, not a ring fault.
            CommitOrder::DataCheck => Verdict::Lost,
        };
        all("data of 6", newest);
        all("home with a live image", Verdict::Exact);
        all("end of the ring", Verdict::Exact);
    }
}

/// Tear every write of a session at every sector boundary, with the device's
/// own fault instead of the enumerator.
#[test]
fn device_tears() {
    for order in ORDERS {
        let w = workload(order);
        let (_, _, trace) = play(&w, STEPS, &|_| {});
        let mut tears = 0;
        for (at, op) in trace.iter().enumerate() {
            if !matches!(op, Operation::Write(_)) {
                continue;
            }
            for bytes in (0..=BLOCK_SIZE).step_by(512) {
                let mut sim = Simulator::reopen(w.image.clone());
                sim.inject_at(at, Fault::Tear(bytes)).unwrap();
                let mut memory = Memory::new(&w.ctx);
                let mut done = 0;
                if let Ok(r) = recover(&mut sim, &w.ctx, &mut memory.storage()) {
                    let (storage, held) = memory.split();
                    let mut writer = GroupWriter::new(r.admission, storage, held);
                    for (i, txn) in w.txns.iter().enumerate() {
                        if commit(&mut writer, &mut sim, txn).is_err() {
                            break;
                        }
                        done = i + 1;
                        if done == CHECKPOINT_AFTER
                            && writer.checkpoint(&mut sim, Clean::Never).is_err()
                        {
                            break;
                        }
                    }
                }
                assert_eq!(sim.trace().len(), at + 1);
                let image = sim.into_durable();
                assert_eq!(verdict(&image, &w, done), Verdict::Exact, "{at} {bytes}");
                tears += 1;
            }
        }
        println!("TEAR,{order:?},{tears}");
    }
}

/// Put the previous lap's block back into each live ring position.
#[test]
fn stale_ring_blocks() {
    for order in ORDERS {
        let (image, ctx, mut v) = formatted(order, 400);
        let create = v.apply(&[Op::Create("a")]);
        let mut laps = Vec::new();
        let (_, mut image) = session(&image, &ctx, |w, sim| commit(w, sim, &create).unwrap());
        // Fill a lap in one epoch, with a checkpoint halfway.
        for lap in 0..2u64 {
            v.quarantine.clear();
            ((), image) = session(&image, &ctx, |w, sim| {
                for i in 0..170 {
                    let txn = v.apply(&[Op::Write("a", 0, vec![lap * 500 + i])]);
                    crate::rig::borrow(&txn, |t| w.submit(sim, t, Clean::Never)).unwrap();
                }
            });
            let (_, next, _) = reopen(&image, &ctx).unwrap();
            image = next;
            laps.push(image.clone());
        }
        v.quarantine.clear();
        let mut states = vec![v.clone()];
        let txns: Vec<_> = (0..3)
            .map(|i| {
                let t = v.apply(&[Op::Write("a", 0, vec![9000 + i])]);
                states.push(v.clone());
                t
            })
            .collect();
        let ((), live) = session(&image, &ctx, |w, sim| {
            for t in &txns {
                commit(w, sim, t).unwrap();
            }
        });
        let next = selected(&live, &ctx).next;
        let g = &ctx.group;
        let mut at = next;
        let mut stops = BTreeMap::new();
        for (n, txn) in txns.iter().enumerate() {
            for i in 0..=txn.images.len() as u64 {
                let position = g.ring_start() + (at + i - g.ring_start()) % g.ring_len();
                let bad = store(&live, &[(position, peek(&image, position))]);
                let result = reopen(&bad, &ctx);
                if n < 2 {
                    let error = result.unwrap_err();
                    match error.refusal() {
                        Some(Refusal::FollowedImage { .. }) => assert!(i > 0),
                        Some(Refusal::GapEvidence { .. }) => assert_eq!(i, 0),
                        other => panic!("{other:?}"),
                    }
                    *stops.entry("refused").or_insert(0) += 1;
                    continue;
                }
                // The newest transaction: a prefix.
                let (r, end, _) = result.unwrap();
                let c = r.classification;
                assert_eq!(c.transactions, n);
                assert_eq!(c.discarded.is_some(), i > 0);
                states[n].check(&mut reader(&end), &[]).unwrap();
                let name = if i > 0 { "discarded" } else { "ended" };
                assert!(i > 0 || matches!(c.stop.reason, StopReason::End(_)));
                *stops.entry(name).or_insert(0) += 1;
            }
            at += 1 + txn.images.len() as u64;
        }
        println!("STALE,{order:?},{stops:?}");
    }
}

/// A torn summary home is rebuilt from the bitmap blocks, whichever sector
/// survives. With a damaged bitmap home that was not installed, recovery
/// stops after its floor, which is no refusal.
#[test]
fn torn_summary_homes() {
    let w = workload(CommitOrder::TwoFlush);
    let ((), cut) = session(&w.image, &w.ctx, |writer, sim| {
        commit(writer, sim, &w.txns[0]).unwrap();
    });
    let summary = w.ctx.group.summary_start();
    for mask in 0..=255u8 {
        let bad = poke(&cut, summary, |b| {
            for sector in (0..8).filter(|s| mask >> s & 1 == 1) {
                b[sector * 512..][..512].fill(0xee);
            }
        });
        let (r, end, _) = reopen(&bad, &w.ctx).unwrap();
        assert_eq!(r.summaries_rebuilt, u64::from(mask != 0));
        w.states[1].check(&mut reader(&end), &[]).unwrap();
    }

    let w = workload_in(CommitOrder::TwoFlush, 32_224 + 100);
    let g = w.ctx.group;
    let ((), cut) = session(&w.image, &w.ctx, |writer, sim| {
        commit(writer, sim, &w.txns[0]).unwrap();
    });
    let torn = poke(&cut, g.summary_start(), |b| b[600] ^= 1);
    let bad = |image| poke(image, g.bitmap_start() + 1, |b| b[99] ^= 1);
    assert_eq!(verdict(&torn, &w, 1), Verdict::Exact);
    assert_eq!(verdict(&bad(&torn), &w, 1), Verdict::Stopped);
    // An intact summary needs no other bitmap home, so nothing reads it.
    assert_eq!(verdict(&bad(&cut), &w, 1), Verdict::DamagedHome);
}

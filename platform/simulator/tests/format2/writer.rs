// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The ring writer and the checkpoint: order, capacity, counters, reuse,
//! triggers, failures and the clean flag.

use crate::{
    fixture::{Op, Txn, content},
    rig::{
        Memory, Shared, commit, formatted, mutations, reader, reopen, selected, session,
        session_in, sole_tail,
    },
};
use astrafs_core::format2::{
    Field,
    journal::{
        Step, Traffic,
        descriptor::End,
        recover::{RecoverError, recover},
        scan::StopReason,
        storage::Resource,
        tail::{CLEAN, Tail},
        writer::{
            Clean, CommitOrder, GroupWriter, Invalid, Proof, Trigger, WriteError, held_slots,
        },
    },
};
use astrafs_simulator::{Edge, Fault, Operation, SimError, Simulator};

const ORDERS: [CommitOrder; 2] = [CommitOrder::TwoFlush, CommitOrder::DataCheck];

fn traffic(writes: u64, flushes: u64) -> Traffic {
    Traffic {
        reads: 0,
        writes,
        flushes,
    }
}

/// The deterministic limits of the specification, on the fixture's blocks.
#[test]
fn flush_order_and_costs() {
    for order in ORDERS {
        let (image, ctx, mut v) = formatted(order, 400);
        let base = v.apply(&[
            Op::Create("a"),
            Op::Create("b"),
            Op::Write("a", 0, vec![1]),
            Op::Write("b", 0, (0..64).collect()),
        ]);
        let small = v.apply(&[Op::Write("a", 0, vec![2])]);
        let large = v.apply(&[Op::Write("b", 0, (100..132).collect())]);
        let rename = v.apply(&[Op::Rename("a", "c")]);
        let data_flushes = if order == CommitOrder::TwoFlush { 2 } else { 1 };
        let ((), end) = session(&image, &ctx, |w, sim| {
            commit(w, sim, &base).unwrap();
            for (name, txn, flushes, limit) in [
                ("4 KiB overwrite", &small, data_flushes, 5),
                ("128 KiB overwrite", &large, data_flushes, 36),
                ("rename", &rename, 1, 4),
            ] {
                let from = sim.trace().len();
                let done = commit(w, sim, txn).unwrap();
                let blocks = (txn.data.len() + 1 + txn.images.len()) as u64;
                assert_eq!(done.traffic, traffic(blocks, flushes), "{name}");
                assert!(blocks <= limit, "{name}: {blocks} blocks");
                println!("COST,{order:?},{name},{} KiB,{flushes}", blocks * 4);
                // Data, its flush in two-flush order, descriptor, images.
                let mut want: Vec<_> = txn.data.iter().map(|(b, _)| Operation::Write(*b)).collect();
                if flushes == 2 {
                    want.push(Operation::Flush);
                }
                let ring = blocks - txn.data.len() as u64;
                want.extend((0..ring).map(|i| {
                    let first = w.ring_used() - ring;
                    let at = w.tail().next + first + i;
                    Operation::Write(at)
                }));
                want.push(Operation::Flush);
                assert_eq!(sim.trace()[from..], want[..], "{name}");
            }
        });
        let (_, end, _) = reopen(&end, &ctx).unwrap();
        v.check(&mut reader(&end), &[]).unwrap();
    }
}

/// A checkpoint writes one floor record, one home per block however often it
/// changed, the summaries and one tail, both tails twice, with three flushes.
#[test]
fn checkpoint_costs_and_shared_homes() {
    let (image, ctx, mut v) = formatted(CommitOrder::TwoFlush, 64);
    let mut txns = vec![v.apply(&[Op::Create("a"), Op::Write("a", 0, vec![1])])];
    for tag in 2..12 {
        txns.push(v.apply(&[Op::Write("a", 0, vec![tag])]));
    }
    session(&image, &ctx, |w, sim| {
        for txn in &txns {
            commit(w, sim, txn).unwrap();
        }
        let images: usize = txns.iter().map(|t| t.images.len()).sum();
        assert_eq!(w.usage().images, images as u64);
        for (home, block) in &v.homes {
            if let Some(pinned) = w.pinned(*home) {
                assert_eq!(pinned, &**block);
            }
        }
        let homes = v.homes.keys().filter(|h| w.pinned(**h).is_some()).count() as u64;
        assert!(homes < images as u64 / 3);
        let from = sim.trace().len();
        let done = w.checkpoint(sim, Clean::Never).unwrap();
        assert_eq!((done.transactions, done.sequence), (11, 12));
        // One summary read: the only read of a checkpoint without a proof.
        assert_eq!(
            done.traffic,
            Traffic {
                reads: 1,
                writes: homes + 5,
                flushes: 3
            }
        );
        let order: Vec<_> = sim.trace()[from..]
            .iter()
            .enumerate()
            .filter(|(_, op)| **op == Operation::Flush)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(order[0], 2);
        assert_eq!(order[2], order[1] + 3);
        // Nothing to install costs nothing. So does an idle syncfs.
        let idle = w.checkpoint(sim, Clean::Never).unwrap();
        assert_eq!(idle.traffic, Traffic::default());
        println!("COST,checkpoint,{:?}", done.traffic);
    });
}

#[test]
fn unmount_is_one_checkpoint() {
    let (image, ctx, mut v) = formatted(CommitOrder::TwoFlush, 64);
    let txn = v.apply(&[Op::Create("a")]);
    let mut memory = Memory::new(&ctx);
    let mut sim = Simulator::reopen(image);
    let recovery = recover(&mut sim, &ctx, &mut memory.storage()).unwrap();
    let (storage, held) = memory.split();
    let mut writer = GroupWriter::new(recovery.admission, storage, held);
    commit(&mut writer, &mut sim, &txn).unwrap();
    let done = writer.unmount(&mut sim, Clean::Never).unwrap();
    assert_eq!(done.traffic.flushes, 3);
    let image = sim.into_durable();
    v.check(&mut reader(&image), &[]).unwrap();
    // The next open still runs a whole recovery.
    let (r, ..) = reopen(&image, &ctx).unwrap();
    assert_eq!((r.classification.reads.ring, r.traffic.flushes), (508, 2));
}

/// Fill the ring to its last block, fail to add one more, and recover all.
#[test]
fn exact_fit_and_no_space() {
    let (image, ctx, mut v) = formatted(CommitOrder::TwoFlush, 64);
    let ring = ctx.group.ring_len();
    assert_eq!(ring, 508);
    // Two blocks per transaction after a first one of an even length.
    let first = v.apply(&[Op::Create("a"), Op::Write("a", 0, vec![1])]);
    assert_eq!(first.images.len(), 4);
    let touches: Vec<_> = (0..251).map(|_| v.apply(&[Op::Touch("a")])).collect();
    let last = v
        .clone()
        .apply(&[Op::Touch("a"), Op::Write("a", 1, vec![2])]);
    assert_eq!(last.images.len(), 2);
    let ((), cut) = session(&image, &ctx, |w, sim| {
        commit(w, sim, &first).unwrap();
        for (i, t) in touches.iter().enumerate() {
            let due = 5 + 2 * i as u64 > ring / 2;
            assert_eq!(w.checkpoint_due(), due.then_some(Trigger::RingHalf));
            commit(w, sim, t).unwrap();
        }
        assert_eq!(w.ring_used(), 507);
        let before = sim.trace().len();
        assert_eq!(
            commit(w, sim, &last),
            Err(WriteError::CheckpointRequired(Trigger::RingSpace))
        );
        assert_eq!(sim.trace().len(), before);
        assert!(!w.is_stopped());
    });
    let (r, end, _) = reopen(&cut, &ctx).unwrap();
    let c = r.classification;
    assert_eq!((c.transactions, c.reads.ring), (252, 508));
    v.check(&mut reader(&end), &[]).unwrap();

    // One block shorter first, so that the last one fills position 508.
    let (image, ctx, mut v) = formatted(CommitOrder::TwoFlush, 64);
    let mkdir = v.apply(&[Op::Create("a")]);
    assert_eq!(mkdir.images.len(), 4);
    let odd = v.apply(&[Op::Create("b")]);
    assert_eq!(odd.images.len(), 3);
    let touches: Vec<_> = (0..248).map(|_| v.apply(&[Op::Touch("a")])).collect();
    let fit = v.apply(&[Op::Write("a", 0, vec![1])]);
    assert_eq!(fit.images.len(), 2);
    let ((), cut) = session(&image, &ctx, |w, sim| {
        for t in [&mkdir, &odd].into_iter().chain(&touches).chain([&fit]) {
            commit(w, sim, t).unwrap();
        }
        assert_eq!(w.ring_used(), 508);
    });
    let (r, end, _) = reopen(&cut, &ctx).unwrap();
    let c = r.classification;
    // The end needs no probe: every position was read once.
    assert_eq!(c.stop.reason, StopReason::RingFull);
    assert_eq!((c.transactions, c.reads.ring), (251, 508));
    assert_eq!(c.next, r.admission.tail().next);
    assert_eq!(c.next, ctx.group.ring_start());
    v.check(&mut reader(&end), &[]).unwrap();
}

/// Several laps with checkpoints. A descriptor and its images cross the end
/// of the ring, and older laps never count.
#[test]
fn wrap_with_policy_checkpoints() {
    for order in ORDERS {
        let (mut image, ctx, mut v) = formatted(order, 250);
        let mut crossed = 0;
        let mut checkpoints = 0;
        let mut stale = 0;
        let create = v.apply(&[Op::Create("a")]);
        ((), image) = session(&image, &ctx, |w, sim| {
            commit(w, sim, &create).unwrap();
        });
        for lap in 0..4u64 {
            // Three images each: inode leaf, bitmap, and the anchor or none.
            v.quarantine.clear();
            ((), image) = session(&image, &ctx, |w, sim| {
                for i in 0..130 {
                    let txn = v.apply(&[Op::Write("a", 0, vec![lap * 1000 + i])]);
                    let from = w.tail().next + w.ring_used() - ctx.group.ring_start();
                    let end = from % 508 + txn.images.len() as u64;
                    crossed += u64::from(end >= 508);
                    let (checkpoint, _) =
                        crate::rig::borrow(&txn, |t| w.submit(sim, t, Clean::Never)).unwrap();
                    if checkpoint.is_some() {
                        checkpoints += 1;
                        // Its freed blocks are free again only now.
                        let last: Vec<_> = txn.freed.iter().map(|f| f.0).collect();
                        v.quarantine.retain(|b| last.contains(b));
                    }
                }
            });
            let (r, next, _) = reopen(&image, &ctx).unwrap();
            stale += u64::from(matches!(
                r.classification.stop.reason,
                StopReason::End(End::EarlierLap { .. } | End::Retired { .. } | End::Incomplete(_))
            ));
            image = next;
            v.check(&mut reader(&image), &[]).unwrap();
        }
        assert!(crossed >= 2 && checkpoints >= 4 && stale >= 1);
        println!("WRAP,{order:?},crossed={crossed},checkpoints={checkpoints},stale={stale}");
    }
}

/// Neither `k`, the epoch nor the sequence wraps.
#[test]
fn counters_never_wrap() {
    let (image, ctx, mut v) = formatted(CommitOrder::TwoFlush, 64);
    let txn = v.apply(&[Op::Create("a")]);
    let (_, live) = session(&image, &ctx, |w, sim| commit(w, sim, &txn).unwrap());
    let tail = selected(&live, &ctx);
    let counter = |image, tail: Tail| {
        let image = sole_tail(image, &ctx, &tail);
        let mut sim = Simulator::reopen(image);
        let result = recover(&mut sim, &ctx, &mut Memory::new(&ctx).storage());
        match result {
            Err(RecoverError::Counter(e)) => {
                assert_eq!(mutations(sim.trace()), 0);
                Err(e.field)
            }
            other => Ok(other.unwrap()),
        }
    };
    let k = |k| Tail { k, ..tail };
    // Installing needs two publications, and nothing to install one.
    let field = Field::PublicationCount;
    assert_eq!(counter(&live, k(u64::MAX - 1)).unwrap_err(), field);
    assert_eq!(counter(&live, k(u64::MAX)).unwrap_err(), field);
    assert_eq!(counter(&image, k(u64::MAX)).unwrap_err(), field);
    assert_eq!(
        counter(&live, k(u64::MAX - 2)).unwrap().admission.tail().k,
        u64::MAX
    );
    assert_eq!(
        counter(&image, k(u64::MAX - 1)).unwrap().admission.tail().k,
        u64::MAX
    );
    let old = Tail {
        epoch: u64::MAX,
        ..tail
    };
    assert_eq!(counter(&image, old).unwrap_err(), Field::Epoch);
    // A diagnostic still classifies, and can report the exhaustion.
    let spent = sole_tail(&live, &ctx, &k(u64::MAX));
    let (c, _) = crate::rig::diagnose(
        &spent,
        &ctx,
        astrafs_core::format2::journal::scan::Retention::Release,
    )
    .unwrap();
    assert_eq!(c.require_counters().unwrap_err().field, field);

    // A writer whose next checkpoint would not fit commits nothing. Its tail
    // is one below the last count that allows two more.
    for (start, allowed) in [(u64::MAX - 3, true), (u64::MAX - 2, false)] {
        let image = sole_tail(&image, &ctx, &k(start));
        session(&image, &ctx, |w, sim| {
            let before = sim.trace().len();
            match commit(w, sim, &txn) {
                Ok(_) => {
                    assert!(allowed);
                    let done = w.checkpoint(sim, Clean::Never).unwrap();
                    assert_eq!((w.tail().k, done.sequence), (u64::MAX, 2));
                }
                Err(WriteError::Exhausted(e)) => {
                    assert!(!allowed);
                    assert_eq!(e.field, field);
                    assert_eq!(sim.trace().len(), before);
                }
                other => panic!("{other:?}"),
            }
        });
    }
    let last = Tail {
        c: u64::MAX,
        ..tail
    };
    let recovery = counter(&image, last).unwrap();
    assert_eq!(
        recovery.classification.stop.reason,
        StopReason::LastSequence
    );
    session(&sole_tail(&image, &ctx, &last), &ctx, |w, sim| {
        assert_eq!(w.next_sequence(), None);
        let error = commit(w, sim, &txn).unwrap_err();
        assert!(matches!(error, WriteError::Exhausted(e) if e.field == Field::Generation));
    });
}

/// Every invalid transaction is refused with no device access, and a valid
/// one still commits afterwards.
#[test]
fn invalid_transactions_issue_nothing() {
    let (image, ctx, mut v) = formatted(CommitOrder::DataCheck, 64);
    let base = v.apply(&[Op::Create("a"), Op::Write("a", 0, vec![1])]);
    let good = v.apply(&[Op::Write("a", 0, vec![2])]);
    let free = ctx.group.end() - 1;
    let mut cases: Vec<(&str, Txn)> = Vec::new();
    let mut case = |name, change: &dyn Fn(&mut Txn)| {
        let mut txn = good.clone();
        change(&mut txn);
        cases.push((name, txn));
    };
    case("no image", &|t| t.images.clear());
    case("251 images", &|t| t.images = vec![t.images[0].clone(); 251]);
    case("duplicate home", &|t| t.images.push(t.images[0].clone()));
    case("wrong home", &|t| t.images[0].0 += 1);
    case("old generation", &|t| {
        t.images[0].1 = base.images[0].1.clone()
    });
    case("missing data", &|t| t.data.clear());
    case("wrong bytes", &|t| t.data[0].1 = content(99));
    case("extra data", &|t| t.data.push((free, content(3))));
    case("data twice", &|t| t.data.push(t.data[0].clone()));
    case("data in the ring", &|t| {
        t.data[0].0 = ctx.group.ring_start()
    });
    case("freed and written", &|t| t.freed.push((t.data[0].0, 1)));
    case("freed and logged", &|t| {
        t.freed.push((ctx.group.data_start(), 1))
    });
    case("empty extent", &|t| t.freed.push((free, 0)));
    case("extent past the end", &|t| t.freed.push((free, 2)));
    session(&image, &ctx, |w, sim| {
        commit(w, sim, &base).unwrap();
        let before = sim.trace().len();
        for (name, txn) in &cases {
            match commit(w, sim, txn) {
                Err(WriteError::Invalid(_)) => {}
                other => panic!("{name}: {other:?}"),
            }
            assert_eq!(sim.trace().len(), before, "{name}");
        }
        // The block that good frees belongs to a live data-check commit but
        // gets no new content, so nothing blocks this one.
        commit(w, sim, &good).unwrap();
    });
    // The order needs its feature.
    let (image, ctx, mut v) = formatted(CommitOrder::TwoFlush, 64);
    v.order = CommitOrder::DataCheck;
    let txn = v.apply(&[Op::Create("a"), Op::Write("a", 0, vec![1])]);
    session(&image, &ctx, |w, sim| {
        let error = commit(w, sim, &txn);
        assert_eq!(error, Err(WriteError::Invalid(Invalid::NoDataCheck)));
    });
}

/// The four reuse rules.
#[test]
fn block_reuse_waits_for_the_tail() {
    // Data-check: a written or freed block takes no new content while its
    // transaction is live.
    let (image, ctx, mut v) = formatted(CommitOrder::DataCheck, 64);
    let base = v.apply(&[Op::Create("a"), Op::Write("a", 0, vec![1])]);
    let old = v.physical("a", 0);
    let over = v.apply(&[Op::Write("a", 0, vec![2])]);
    let held = v.quarantine.clone();
    v.quarantine.clear();
    let mut metadata = v.clone();
    let reuse = v.apply(&[Op::Write("a", 0, vec![3])]);
    assert!(reuse.data.iter().any(|(b, _)| *b == old));
    // A metadata home there is new content too.
    let leaf = metadata.apply(&[Op::UnlinkOpen("a")]);
    assert!(leaf.images.iter().any(|(h, _)| *h == old));
    session(&image, &ctx, |w, sim| {
        commit(w, sim, &base).unwrap();
        commit(w, sim, &over).unwrap();
        let before = sim.trace().len();
        for txn in [&reuse, &leaf] {
            let error = commit(w, sim, txn).unwrap_err();
            let reason = Trigger::Reuse { block: old };
            assert_eq!(error, WriteError::CheckpointRequired(reason));
        }
        assert_eq!(sim.trace().len(), before);
        assert!(peek_sim(sim, old) == *content(1));
        w.checkpoint(sim, Clean::Never).unwrap();
        commit(w, sim, &reuse).unwrap();
    });
    assert!(held.contains(&old));

    // Two-flush: what a transaction freed takes no data until the next one is
    // durable. Any commit will do, here one without data.
    let (image, ctx, mut v) = formatted(CommitOrder::TwoFlush, 64);
    let base = v.apply(&[Op::Create("a"), Op::Write("a", 0, vec![1])]);
    let over = v.apply(&[Op::Write("a", 0, vec![2])]);
    v.quarantine.clear();
    let early = v.clone().apply(&[Op::Write("a", 0, vec![3])]);
    let other = v.apply(&[Op::Create("b")]);
    let reuse = v.apply(&[Op::Write("a", 0, vec![3])]);
    for txn in [&early, &reuse] {
        assert!(txn.data.iter().any(|(b, _)| *b == old));
    }
    let ((), cut) = session(&image, &ctx, |w, sim| {
        for t in [&base, &over] {
            commit(w, sim, t).unwrap();
        }
        let before = sim.trace().len();
        for _ in 0..2 {
            // A refusal is no commit, so it does not end the hold.
            let error = commit(w, sim, &early).unwrap_err();
            let reason = Trigger::Reuse { block: old };
            assert_eq!(error, WriteError::CheckpointRequired(reason));
        }
        assert_eq!(sim.trace().len(), before);
        commit(w, sim, &other).unwrap();
        commit(w, sim, &reuse).unwrap();
    });
    let (_, end, _) = reopen(&cut, &ctx).unwrap();
    v.check(&mut reader(&end), &[]).unwrap();

    // Either order: a block with an image in the live ring takes no direct
    // data. Truncation frees the orphan leaf, and the next write takes it.
    let (image, ctx, mut v) = formatted(CommitOrder::TwoFlush, 64);
    let base = v.apply(&[Op::Create("a"), Op::Write("a", 0, vec![1, 2])]);
    let cut1 = v.apply(&[Op::TruncateBegin("a", 1, 1)]);
    let cut2 = v.apply(&[Op::TruncateFinish("a")]);
    let leaf = cut2.freed[0].0;
    v.quarantine.retain(|b| *b != leaf);
    let other = v.apply(&[Op::Create("b")]);
    let reuse = v.apply(&[Op::Write("a", 1, vec![3])]);
    assert_eq!(reuse.data[0].0, leaf);
    let ((), cut) = session(&image, &ctx, |w, sim| {
        for t in [&base, &cut1, &cut2, &other] {
            commit(w, sim, t).unwrap();
        }
        let error = commit(w, sim, &reuse).unwrap_err();
        let reason = Trigger::Reuse { block: leaf };
        assert_eq!(error, WriteError::CheckpointRequired(reason));
        w.checkpoint(sim, Clean::Never).unwrap();
        commit(w, sim, &reuse).unwrap();
    });
    let (_, end, _) = reopen(&cut, &ctx).unwrap();
    v.check(&mut reader(&end), &[]).unwrap();
}

fn peek_sim(sim: &mut Simulator, block: u64) -> astrafs_core::Block {
    let mut out = [0; 4096];
    astrafs_core::ReadBlocks::read(sim, block, &mut out).unwrap();
    out
}

/// Two transactions of 256 blocks exceed J - 2 = 510, and 257 never fit.
#[test]
fn data_count_and_memory_triggers() {
    let (image, ctx, mut v) = formatted(CommitOrder::DataCheck, 900);
    let base = v.apply(&[Op::Create("a"), Op::Create("b")]);
    let one = v.apply(&[Op::Write("a", 0, (0..256).collect())]);
    let mut other = v.clone();
    let big = other.apply(&[Op::Write("b", 0, (0..257).collect())]);
    let mut other = v.clone();
    let fits = other.apply(&[Op::Write("b", 0, (0..254).collect())]);
    let two = v.apply(&[Op::Write("b", 0, (0..256).collect())]);
    session(&image, &ctx, |w, sim| {
        for t in [&base, &one] {
            commit(w, sim, t).unwrap();
        }
        let before = sim.trace().len();
        let count = Trigger::DataCount;
        assert_eq!(
            commit(w, sim, &two),
            Err(WriteError::CheckpointRequired(count))
        );
        let error = commit(w, sim, &big).unwrap_err();
        assert!(matches!(error, WriteError::Invalid(Invalid::Codec(e))
            if e.field == Field::DataCount));
        assert_eq!(sim.trace().len(), before);
        // Exactly 510 is allowed.
        commit(w, sim, &fits).unwrap();
    });

    // Pin budget, held table and tables that are too small for anything.
    let mut memory = Memory::new(&ctx);
    memory.limits.images = 7;
    session_in(&image, &mut memory, &ctx, |w, sim| {
        commit(w, sim, &base).unwrap();
        assert_eq!(w.checkpoint_due(), None);
        let (checkpoint, _) = crate::rig::borrow(&one, |t| w.submit(sim, t, Clean::Never)).unwrap();
        let needed = base.images.len() + one.images.len() > 7;
        assert_eq!(checkpoint.is_some(), needed);
    });
    let mut memory = Memory::new(&ctx);
    memory.limits.images = 1;
    session_in(&image, &mut memory, &ctx, |w, sim| {
        let error = commit(w, sim, &base).unwrap_err();
        assert!(matches!(error, WriteError::Resource(e) if e.resource == Resource::Images));
    });
    let mut memory = Memory::new(&ctx);
    memory.held.truncate(1);
    session_in(&image, &mut memory, &ctx, |w, sim| {
        for t in [&base, &one] {
            commit(w, sim, t).unwrap();
        }
        let error = commit(w, sim, &fits).unwrap_err();
        assert_eq!(error, WriteError::CheckpointRequired(Trigger::Held));
    });
}

/// Room for what a transaction frees is checked before its first write, in both
/// orders. A checkpoint helps only if older holds take the room.
#[test]
fn the_held_table_is_checked_first() {
    for order in ORDERS {
        let (image, ctx, mut v) = formatted(order, 64);
        let base = v.apply(&[Op::Create("a"), Op::Write("a", 0, vec![1])]);
        let over = v.apply(&[Op::Write("a", 0, vec![2])]);
        let more = v.apply(&[Op::Write("a", 0, vec![3])]);
        let checks = order == CommitOrder::DataCheck;
        let enough = held_slots(over.freed.len(), usize::from(checks));
        for slots in 0..=enough {
            let mut memory = Memory::new(&ctx);
            memory.held.truncate(slots);
            session_in(&image, &mut memory, &ctx, |w, sim| {
                // The first one only has new data, which one order holds.
                if slots >= usize::from(checks) {
                    commit(w, sim, &base).unwrap();
                    w.checkpoint(sim, Clean::Never).unwrap();
                }
                let before = sim.trace().len();
                if slots < enough {
                    let first = if slots == 0 && checks { &base } else { &over };
                    let error = commit(w, sim, first).unwrap_err();
                    assert!(matches!(error, WriteError::Resource(e)
                        if e.resource == Resource::HeldExtents && e.limit == slots as u64));
                    assert_eq!(sim.trace().len(), before);
                    assert!(!w.is_stopped());
                    return;
                }
                commit(w, sim, &over).unwrap();
                let before = sim.trace().len();
                let result = commit(w, sim, &more);
                if checks {
                    let held = WriteError::CheckpointRequired(Trigger::Held);
                    assert_eq!(result.unwrap_err(), held);
                    assert_eq!(sim.trace().len(), before);
                    w.checkpoint(sim, Clean::Never).unwrap();
                    commit(w, sim, &more).unwrap();
                } else {
                    // The entries of the transaction before are free again.
                    result.unwrap();
                }
            });
        }
    }
}

/// Fail every device operation of two commits and a checkpoint, before and
/// after its effect. The writer keeps the error, stops, and issues nothing
/// more. The next open finds the acknowledged state or, for the interrupted
/// commit, the next one.
#[test]
fn every_failed_operation_stops_the_writer() {
    for order in ORDERS {
        let (image, ctx, v1) = formatted(order, 64);
        let mut v2 = v1.clone();
        let t2 = v2.apply(&[Op::Create("a"), Op::Write("a", 0, vec![1])]);
        let mut v3 = v2.clone();
        let t3 = v3.apply(&[Op::Write("a", 0, vec![2])]);
        let states = [&v1, &v2, &v3];
        let play = |w: &mut GroupWriter<'_, '_, _>, sim: &mut Simulator| {
            let mut acknowledged = 0;
            let error = (|| {
                commit(w, sim, &t2)?;
                acknowledged = 1;
                commit(w, sim, &t3)?;
                acknowledged = 2;
                w.checkpoint(sim, Clean::Prove).map(|_| ())
            })();
            (acknowledged, error)
        };
        let (first, last) = session(&image, &ctx, |w, sim| {
            let first = sim.trace().len();
            play(w, sim).1.unwrap();
            (first, sim.trace().len())
        })
        .0;
        let mut steps = std::collections::BTreeSet::new();
        for at in first..last {
            for fault in [
                Fault::Io(Edge::Before),
                Fault::Io(Edge::After),
                Fault::Halt(Edge::Before),
                Fault::PowerCut(Edge::Before),
                Fault::PowerCut(Edge::After),
            ] {
                let mut sim = Simulator::reopen(image.clone());
                let mut memory = Memory::new(&ctx);
                let r = recover(&mut sim, &ctx, &mut memory.storage()).unwrap();
                let (storage, held) = memory.split();
                let mut w = GroupWriter::new(r.admission, storage, held);
                sim.inject_at(at, fault).unwrap();
                let (acknowledged, error) = play(&mut w, &mut sim);
                let want = match fault {
                    Fault::Io(_) => SimError::InjectedIo,
                    Fault::Halt(_) => SimError::Halted,
                    _ => SimError::PowerLoss,
                };
                match error {
                    Err(WriteError::Io { step, error }) => {
                        assert_eq!(error, want);
                        steps.insert(format!("{step:?}"));
                    }
                    other => panic!("{at} {fault:?}: {other:?}"),
                }
                assert_eq!(sim.trace().len(), at + 1);
                assert!(w.is_stopped());
                assert_eq!(commit(&mut w, &mut sim, &t3), Err(WriteError::Stopped));
                assert_eq!(
                    w.checkpoint(&mut sim, Clean::Never),
                    Err(WriteError::Stopped)
                );
                assert_eq!(sim.trace().len(), at + 1);

                let durable =
                    matches!(fault, Fault::Io(Edge::After) | Fault::PowerCut(Edge::After))
                        && matches!(sim.trace()[at], Operation::Flush);
                let (r, end, _) = reopen(&sim.into_durable(), &ctx).unwrap();
                let found = (r.classification.newest - 1) as usize;
                assert!(found == acknowledged || (durable && found == acknowledged + 1));
                states[found].check(&mut reader(&end), &[]).unwrap();
            }
        }
        let count = if order == CommitOrder::TwoFlush {
            11
        } else {
            9
        };
        assert_eq!(steps.len(), count, "{steps:?}");
        assert!(steps.contains(&format!("{:?}", Step::Proof)));
    }
}

/// CLEAN needs a proof from the durable homes. It changes no write and no
/// flush, survives later commits, and never spares a scan.
#[test]
fn clean_flag_is_proved_and_never_trusted() {
    let run = |exact: bool, clean: Clean| {
        let (image, ctx, mut v) = formatted(CommitOrder::TwoFlush, 64);
        v.exact_anchor = exact;
        let txns = [
            v.apply(&[Op::Create("a"), Op::Write("a", 0, vec![1])]),
            v.apply(&[Op::Write("a", 1, vec![2])]),
        ];
        let checked = v.clone();
        let later = v.apply(&[Op::Touch("a")]);
        let ((proof, traffic), cut) = session(&image, &ctx, |w, sim| {
            for t in &txns {
                commit(w, sim, t).unwrap();
            }
            let done = w.checkpoint(sim, clean).unwrap();
            let tail = *w.tail();
            let slot = peek_sim(sim, ctx.group.tail_address(tail.slot()));
            commit(w, sim, &later).unwrap();
            assert_eq!(*w.tail(), tail);
            assert_eq!(peek_sim(sim, ctx.group.tail_address(tail.slot())), slot);
            (done.proof, done.traffic)
        });
        // The flag still describes the homes at c, with a newer transaction
        // in the ring.
        checked.check(&mut reader(&cut), &[]).unwrap();
        let tail = selected(&cut, &ctx);
        assert_eq!(tail.flags == CLEAN, matches!(proof, Proof::Exact { .. }));
        let (r, end, _) = reopen(&cut, &ctx).unwrap();
        assert_eq!(
            (r.classification.transactions, r.admission.tail().flags),
            (1, 0)
        );
        assert_eq!(r.traffic.flushes, 4);
        v.check(&mut reader(&end), &[]).unwrap();
        (proof, traffic, checked.free())
    };
    let (proof, plain, _) = run(true, Clean::Never);
    assert_eq!(proof, Proof::NotAsked);
    let (proof, proved, free) = run(true, Clean::Prove);
    assert_eq!(proof, Proof::Exact { free });
    assert_eq!(
        (proved.writes, proved.flushes),
        (plain.writes, plain.flushes)
    );
    // One summary, one bitmap block and the anchor.
    assert_eq!(proved.reads, plain.reads + 3);
    let (proof, ..) = run(false, Clean::Prove);
    assert!(matches!(proof, Proof::Inexact(e) if e.field == Field::FreeBlocks));

    // A summary that was wrong before stays wrong only for blocks that no
    // image touched. Here a stale longest run is recomputed and proved.
    let (image, ctx, mut v) = formatted(CommitOrder::TwoFlush, 32_224);
    v.exact_anchor = true;
    assert_eq!(ctx.group.bitmap_blocks(), 2);
    let stale = crate::rig::poke(&image, ctx.group.summary_start(), |b| {
        b[68] = b[68].wrapping_add(1);
        crate::rig::reseal(b);
    });
    let txn = v.apply(&[Op::Create("a")]);
    let (proof, end) = session(&stale, &ctx, |w, sim| {
        commit(w, sim, &txn).unwrap();
        w.checkpoint(sim, Clean::Prove).unwrap().proof
    });
    // The second bitmap block's entry was damaged and no image covers it.
    assert!(matches!(proof, Proof::Inexact(_)), "{proof:?}");
    assert_eq!(selected(&end, &ctx).flags, 0);
}

/// A sticky device failure stops the writer before it issues anything.
#[test]
fn a_shared_failure_stops_the_writer() {
    let (image, ctx, mut v) = formatted(CommitOrder::TwoFlush, 64);
    let txn = v.apply(&[Op::Create("a")]);
    let mut device = Shared {
        sim: Simulator::reopen(image),
        fails_from: usize::MAX,
    };
    let mut memory = Memory::new(&ctx);
    let r = recover(&mut device, &ctx, &mut memory.storage()).unwrap();
    let (storage, held) = memory.split();
    let mut w = GroupWriter::new(r.admission, storage, held);
    device.fails_from = 0;
    let before = device.sim.trace().len();
    assert_eq!(commit(&mut w, &mut device, &txn), Err(WriteError::Stopped));
    device.fails_from = usize::MAX;
    assert_eq!(commit(&mut w, &mut device, &txn), Err(WriteError::Stopped));
    assert_eq!(device.sim.trace().len(), before);
}

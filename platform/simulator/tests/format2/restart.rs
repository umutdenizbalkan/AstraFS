// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The restart histories of A1 and the failures between two restarts.

use crate::{
    fixture::{Op, Txn, Volume, content},
    rig::{
        Barrier, Do, History, Kind, Memory, Recorder, Rng, barriers, commit, formatted, mutations,
        reader, reopen, run, selected, session, store, survivors,
    },
};
use astrafs_core::{
    BlockDevice,
    format2::{
        Context,
        journal::{
            Step,
            descriptor::End,
            recover::{RecoverError, recover, recover_observed},
            scan::{DiscardCause, StopReason},
            writer::{Clean, CommitOrder, GroupWriter},
        },
    },
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};

const ORDERS: [CommitOrder; 2] = [CommitOrder::TwoFlush, CommitOrder::DataCheck];

/// A base state in the homes and two files.
fn base(order: CommitOrder) -> (Image, Context, Volume) {
    let (image, ctx, mut v) = formatted(order, 64);
    let setup = v.apply(&[Op::Create("a"), Op::Create("b"), Op::Write("a", 0, vec![1])]);
    let (_, image) = session(&image, &ctx, |w, sim| {
        commit(w, sim, &setup).unwrap();
        w.checkpoint(sim, Clean::Never).unwrap();
    });
    v.quarantine.clear();
    (image, ctx, v)
}

/// The barrier of the last commit of a plan.
fn last_commit(image: &Image, v: &Volume, txn: &Txn) -> Barrier {
    let history = run(image, &v.ctx, &[Do::Commit(txn.clone())]);
    let last = barriers(&history).pop().unwrap();
    assert_eq!(last.kind, Kind::Commit(1));
    last
}

/// The recovery of `image` as a history of its own.
fn recovery_of(image: &Image, state: &Volume) -> History {
    run(image, &state.ctx, &[])
}

/// A discarded transaction never returns, although a later file gets its
/// block, its bytes and its ring position.
#[test]
fn discarded_history_stays_discarded() {
    for order in ORDERS {
        let (image, ctx, v2) = base(order);
        let intended = v2.clone().apply(&[Op::Write("a", 0, vec![7])]);
        let commit3 = last_commit(&image, &v2, &intended);
        // Data-check loses the data block, two-flush order one image.
        let lost = match order {
            CommitOrder::DataCheck => 0,
            CommitOrder::TwoFlush => commit3.writes.len() - 1,
        };
        let torn = commit3.persist(!(1 << lost));
        let position = selected(&torn, &ctx).next;

        // Retirement interrupted anywhere repeats the same decision.
        let retire = recovery_of(&torn, &v2);
        let mut crashes = 0;
        survivors(&retire, 0, 256, 21, |s| {
            let (r, end, _) = reopen(&s.image, &ctx).unwrap();
            let c = r.classification;
            assert_eq!(c.transactions, 0);
            let retired = matches!(c.stop.reason, StopReason::End(End::Retired { .. }));
            assert!(retired || c.discarded.unwrap().sequence == 3, "{}", s.label);
            v2.check(&mut reader(&end), &[]).unwrap();
            crashes += 1;
        });

        // B takes the same block and writes the bytes that A intended.
        let mut v3 = v2.clone();
        let other = v3.apply(&[Op::Write("b", 0, vec![7])]);
        assert_eq!(other.data[0], intended.data[0]);
        let attempt = last_commit(&retire.finished, &v2, &other);
        let mut reused = 0;
        for mask in 0..1u64 << attempt.writes.len() {
            let after = attempt.persist(mask);
            let complete = mask + 1 == 1 << attempt.writes.len();
            // Every block of A's transaction would now pass again.
            let whole = store(&after, &[(other.data[0].0, *content(7))]);
            for image in [after, whole] {
                let (r, end, _) = reopen(&image, &ctx).unwrap();
                let c = r.classification;
                let want = if c.transactions == 1 { &v3 } else { &v2 };
                assert!(c.transactions == 1 || !complete);
                want.check(&mut reader(&end), &[]).unwrap();
                if let StopReason::End(End::Retired { epoch }) = c.stop.reason {
                    assert_eq!(c.stop.position, position);
                    // This recovery's own open and the retirement before it.
                    assert_eq!(epoch + 2, c.tail.epoch);
                    reused += 1;
                }
            }
        }
        assert!(reused > 0);
        println!("RESTART,discarded,{order:?},retirement crashes={crashes},retired ends={reused}");
    }
}

/// An observer sees what the recovery decided, once, before the first flush or
/// write. It changes no operation. It never sees a refusal or an earlier
/// failure, and always what a later failure interrupts.
#[test]
fn the_evidence_comes_before_the_first_flush() {
    for order in ORDERS {
        let (image, ctx, mut v) = base(order);
        let txns = [7, 8].map(|n| Do::Commit(v.apply(&[Op::Write("a", 0, vec![n])])));
        let history = run(&image, &ctx, &txns);
        let mut seen = [0; 4];
        survivors(&history, 0, 16, 5, |s| {
            let observed = |fault: Option<usize>| {
                let mut sim = Simulator::reopen(s.image.clone());
                if let Some(at) = fault {
                    sim.inject_at(at, Fault::Io(Edge::Before)).unwrap();
                }
                let mut memory = Memory::new(&ctx);
                let mut all = Vec::new();
                let result = recover_observed(&mut sim, &ctx, &mut memory.storage(), |e| {
                    let c = *e.classification;
                    assert_eq!(e.damage.len(), c.damage);
                    let txns = (0..c.transactions).map(|i| c.transaction(e.records, &ctx, i));
                    let txns: Vec<_> = txns.map(|t| t.unwrap().sequence).collect();
                    assert!(txns.iter().is_sorted());
                    assert_eq!(txns.last().copied().unwrap_or(c.tail.c), c.newest);
                    all.push(c);
                });
                (result, sim, all)
            };
            let mut plain = Simulator::reopen(s.image.clone());
            let expected = recover(&mut plain, &ctx, &mut Memory::new(&ctx).storage());
            let (result, sim, all) = observed(None);
            assert_eq!(result, expected, "{}", s.label);
            assert_eq!(sim.trace(), plain.trace(), "{}", s.label);
            let Ok(result) = result else {
                assert!(all.is_empty(), "{}", s.label);
                seen[2] += 1;
                return;
            };
            assert_eq!(all, [result.classification], "{}", s.label);
            seen[usize::from(result.classification.discarded.is_some())] += 1;
            if seen[0] + seen[1] > 40 {
                return;
            }
            let trace = plain.trace();
            let fence = trace.iter().position(|o| *o == Operation::Flush).unwrap();
            assert_eq!(mutations(&trace[..fence]), 0);
            for at in [0, fence - 1, fence, fence + 1, trace.len() - 1] {
                let (result, _, all) = observed(Some(at));
                assert!(result.is_err());
                assert_eq!(all.len(), usize::from(at >= fence), "{} {at}", s.label);
                seen[3] += 1;
            }
        });
        assert!(seen[0] > 0 && seen[1] > 0 && seen[3] > 0);
        println!("OBSERVED,{order:?},sound,discarded,refused,failures={seen:?}");
    }
}

/// The interrupted recoveries of a system that crashed without a power loss.
/// The device cache still holds unflushed blocks, recovery reads them, and
/// then the power fails at any operation with any of a set of subsets.
#[test]
fn kernel_crash_with_a_surviving_cache() {
    for order in ORDERS {
        let (image, ctx, v2) = base(order);
        let mut v3 = v2.clone();
        let t3 = v3.apply(&[Op::Write("a", 0, vec![7])]);
        // Halt right before the commit flush: everything is in the cache.
        let crashed = || {
            let mut sim = Simulator::reopen(image.clone());
            let mut memory = Memory::new(&ctx);
            let r = recover(&mut sim, &ctx, &mut memory.storage()).unwrap();
            let flushes = if order == CommitOrder::TwoFlush { 2 } else { 1 };
            let at = sim.trace().len() + t3.data.len() + t3.images.len() + flushes;
            sim.inject_at(at, Fault::Halt(Edge::Before)).unwrap();
            let (storage, held) = memory.split();
            let mut w = GroupWriter::new(r.admission, storage, held);
            commit(&mut w, &mut sim, &t3).unwrap_err();
            assert_eq!(sim.trace()[at], Operation::Flush);
            assert!(w.is_stopped());
            sim.restart()
        };
        // Without a power loss the whole commit is found in the cache.
        let mut sim = crashed();
        let r = recover(&mut sim, &ctx, &mut Memory::new(&ctx).storage()).unwrap();
        assert_eq!(r.classification.transactions, 1);
        let trace = sim.trace().to_vec();
        v3.check(&mut reader(&sim.into_durable()), &[]).unwrap();

        let fence = trace.iter().position(|o| *o == Operation::Flush).unwrap();
        let mut rng = Rng(31);
        let mut outcomes = [0usize; 2];
        for at in 0..trace.len() {
            for sample in 0..24 {
                let mut probe = crashed();
                // What the cache holds at this operation.
                probe.inject_at(at, Fault::Halt(Edge::Before)).unwrap();
                recover(&mut probe, &ctx, &mut Memory::new(&ctx).storage()).unwrap_err();
                let cached: Vec<_> = probe.pending().collect();
                let sectors: Vec<_> = cached
                    .iter()
                    .enumerate()
                    .filter_map(|(i, b)| match sample {
                        0 => None,
                        1 => Some((*b, 0xff)),
                        2..=9 => (i != sample - 2).then_some((*b, 0xff)),
                        10..=16 => (i == sample - 10).then_some((*b, 0xff)),
                        _ => Some((*b, rng.next() as u8)),
                    })
                    .collect();
                let mut sim = crashed();
                sim.inject_cut_at(at, &sectors).unwrap();
                match recover(&mut sim, &ctx, &mut Memory::new(&ctx).storage()) {
                    Err(RecoverError::Io {
                        error: SimError::PowerLoss,
                        ..
                    }) => {}
                    Err(RecoverError::Scan(_)) => assert!(at < fence),
                    other => panic!("{other:?}"),
                }
                assert_eq!(sim.trace().len(), at + 1);
                let (r, end, _) = reopen(&sim.into_durable(), &ctx).unwrap();
                let newest = r.classification.newest;
                // Once the fence returned, transaction 3 stays.
                assert!(newest == 3 || at <= fence);
                [&v2, &v3][newest as usize - 2]
                    .check(&mut reader(&end), &[])
                    .unwrap();
                outcomes[newest as usize - 2] += 1;
            }
        }
        assert!(outcomes.iter().all(|n| *n > 0));
        println!(
            "RESTART,surviving cache,{order:?},old={},redo={}",
            outcomes[0], outcomes[1]
        );

        // The fence fails and the cache is lost, or part of it persisted.
        let mut seen = [0usize; 2];
        let cached: Vec<_> = crashed().pending().collect();
        for mask in 0..1u64 << cached.len() {
            let mut sim = crashed();
            let kept: Vec<_> = (0..)
                .zip(&cached)
                .filter(|(i, _)| mask >> i & 1 == 1)
                .map(|(_, b)| (*b, 0xff))
                .collect();
            sim.inject_flush_failure_at(fence, &kept).unwrap();
            let error = recover(&mut sim, &ctx, &mut Memory::new(&ctx).storage()).unwrap_err();
            assert_eq!(
                error,
                RecoverError::Io {
                    step: Step::Fence,
                    error: SimError::InjectedIo
                }
            );
            assert_eq!(sim.trace().len(), fence + 1);
            assert_eq!(mutations(sim.trace()), 1);
            // A reopen on the powered device judges the bytes then present.
            let mut sim = sim.restart();
            let r = recover(&mut sim, &ctx, &mut Memory::new(&ctx).storage()).unwrap();
            let n = r.classification.transactions;
            let all = mask + 1 == 1 << cached.len();
            assert_eq!(n == 1, all);
            [&v2, &v3][n]
                .check(&mut reader(&sim.into_durable()), &[])
                .unwrap();
            seen[n] += 1;
        }
        assert_eq!(seen[1], 1);
        println!(
            "RESTART,failed fence,{order:?},old={},redo={}",
            seen[0], seen[1]
        );
    }
}

/// Fail every operation of an installing recovery. The first error is kept,
/// nothing more is issued, no writer is admitted, and the reopen installs.
#[test]
fn every_failed_recovery_operation() {
    for order in ORDERS {
        let (image, ctx, v2) = base(order);
        let mut v3 = v2.clone();
        let t3 = v3.apply(&[Op::Write("a", 0, vec![7])]);
        let ((), cut) = session(&image, &ctx, |w, sim| {
            commit(w, sim, &t3).unwrap();
        });
        // One copy of the tail is lost, so that every step has work.
        let mirror = selected(&cut, &ctx).slot().copies()[1];
        let cut = store(&cut, &[(ctx.group.tail_address(mirror), [0xee; 4096])]);
        let mut clean = Recorder::new(Simulator::reopen(cut.clone()));
        recover(&mut clean, &ctx, &mut Memory::new(&ctx).storage()).unwrap();
        let trace = clean.sim.trace().to_vec();
        let mut steps = std::collections::BTreeSet::new();
        for at in 0..trace.len() {
            for (fault, want) in [
                (Fault::Io(Edge::Before), SimError::InjectedIo),
                (Fault::Io(Edge::After), SimError::InjectedIo),
                (Fault::Halt(Edge::After), SimError::Halted),
                (Fault::PowerCut(Edge::Before), SimError::PowerLoss),
                (Fault::PowerCut(Edge::After), SimError::PowerLoss),
            ] {
                let mut sim = Simulator::reopen(cut.clone());
                sim.inject_at(at, fault).unwrap();
                let error = recover(&mut sim, &ctx, &mut Memory::new(&ctx).storage()).unwrap_err();
                match error {
                    RecoverError::Io { step, error } => {
                        assert_eq!(error, want);
                        steps.insert(format!("{step:?}"));
                    }
                    RecoverError::Scan(e) => {
                        assert!(matches!(
                            e,
                            astrafs_core::format2::journal::scan::ScanError::Read { error, .. }
                                if error == want
                        ));
                        assert_eq!(mutations(sim.trace()), 0);
                    }
                    other => panic!("{other:?}"),
                }
                assert_eq!(sim.trace().len(), at + 1);
                // Reopen twice: with the cache if the device kept its power,
                // and after a power loss.
                let survives = !matches!(fault, Fault::PowerCut(_));
                if survives {
                    let mut live = sim.restart();
                    recover(&mut live, &ctx, &mut Memory::new(&ctx).storage()).unwrap();
                    v3.check(&mut reader(&live.into_durable()), &[]).unwrap();
                    let mut again = Simulator::reopen(cut.clone());
                    again.inject_at(at, fault).unwrap();
                    recover(&mut again, &ctx, &mut Memory::new(&ctx).storage()).unwrap_err();
                    sim = again;
                }
                let (_, end, _) = reopen(&sim.into_durable(), &ctx).unwrap();
                v3.check(&mut reader(&end), &[]).unwrap();
            }
        }
        println!(
            "RESTART,recovery I/O errors,{order:?},operations={},{steps:?}",
            trace.len()
        );
        assert_eq!(steps.len(), 9);
    }
}

/// A failed final-tail flush leaves the old tail, the new one or a torn
/// slot. Every reopen fits the bytes it finds.
#[test]
fn both_outcomes_of_a_failed_final_tail_flush() {
    let (image, ctx, v2) = base(CommitOrder::TwoFlush);
    let mut v3 = v2.clone();
    let t3 = v3.apply(&[Op::Write("a", 0, vec![7])]);
    let ((), installs) = session(&image, &ctx, |w, sim| {
        commit(w, sim, &t3).unwrap();
    });
    for (start, want, has_floor) in [(&installs, &v3, true), (&image, &v2, false)] {
        let mut clean = Simulator::reopen(start.clone());
        let r = recover(&mut clean, &ctx, &mut Memory::new(&ctx).storage()).unwrap();
        let last = clean.trace().len() - 1;
        let new = *r.admission.tail();
        let slot = ctx.group.tail_address(new.slot());
        let mut outcomes = [0; 2];
        for mask in 0..=255u8 {
            let mut sim = Simulator::reopen(start.clone());
            sim.inject_flush_failure_at(last, &[(slot, mask)]).unwrap();
            let error = recover(&mut sim, &ctx, &mut Memory::new(&ctx).storage()).unwrap_err();
            assert_eq!(
                error,
                RecoverError::Io {
                    step: Step::TailFlush,
                    error: SimError::InjectedIo
                }
            );
            assert_eq!(sim.trace().len(), last + 1);
            let left = sim.into_durable();
            let found = selected(&left, &ctx);
            let complete = found == new;
            assert!(complete || (found.k, found.epoch) == (new.k - 1, new.epoch - 1));
            assert!(complete || (found.floor != 0) == has_floor);
            let (r, end, _) = reopen(&left, &ctx).unwrap();
            assert_eq!(
                r.classification.transactions,
                usize::from(!complete && has_floor)
            );
            assert_eq!(r.admission.tail().epoch, found.epoch + 1);
            want.check(&mut reader(&end), &[]).unwrap();
            outcomes[usize::from(complete)] += 1;
        }
        assert!(outcomes.iter().all(|n| *n > 0));
        println!("RESTART,final tail,old={},new={}", outcomes[0], outcomes[1]);
    }
}

/// 600 restarts: every open advances the epoch once, through discards with
/// nothing to install, ring wraps and repeated empty recoveries.
#[test]
fn epochs_across_laps() {
    let (mut image, ctx, mut v) = base(CommitOrder::DataCheck);
    let mut epoch = selected(&image, &ctx).epoch;
    let mut ends = std::collections::BTreeMap::new();
    let mut laps = 0;
    for i in 0..600u64 {
        v.quarantine.clear();
        let before = v.clone();
        let txn = v.apply(&[Op::Write("a", 0, vec![i + 100])]);
        let next = if i % 3 == 2 {
            v = before;
            image
        } else {
            let at = selected(&image, &ctx).next;
            let barrier = last_commit(&image, &before, &txn);
            if i % 3 == 1 {
                v = before;
                barrier.persist(!1)
            } else {
                laps += u64::from(at + 1 + txn.images.len() as u64 >= ctx.group.ring_start() + 508);
                epoch += 1;
                barrier.persist(!0)
            }
        };
        if i % 3 == 1 {
            // The session of the lost commit also opened the group once.
            epoch += 1;
        }
        let (r, end, _) = reopen(&next, &ctx).unwrap();
        let c = r.classification;
        epoch += 1;
        assert_eq!(r.admission.tail().epoch, epoch);
        assert_eq!(c.transactions, usize::from(i % 3 == 0));
        assert_eq!(c.discarded.is_some(), i % 3 == 1);
        if let Some(d) = c.discarded {
            assert!(matches!(d.cause, DiscardCause::Data(_)));
        }
        let name = format!("{:?}", c.stop.reason);
        let name: String = name.chars().take_while(|c| *c != '{').collect();
        *ends.entry(name).or_insert(0) += 1;
        v.check(&mut reader(&end), &[]).unwrap();
        image = end;
    }
    assert!(laps >= 1);
    println!("RESTART,epochs,laps={laps},final epoch={epoch},{ends:?}");
}

/// Damage after the acknowledgement, under every partly installed home set:
/// never mixed homes and never a claim of the old state.
#[test]
fn partial_installation_repeats_exactly() {
    for order in ORDERS {
        let (image, ctx, v2) = base(order);
        let mut v3 = v2.clone();
        let t3 = v3.apply(&[Op::Write("a", 0, vec![7])]);
        let mut v4 = v3.clone();
        let t4 = v4.apply(&[Op::Write("a", 0, vec![8])]);
        let history = run(
            &image,
            &ctx,
            &[Do::Commit(t3), Do::Commit(t4), Do::Checkpoint],
        );
        let all = barriers(&history);
        let homes = &all[all.len() - 2];
        for mask in 0..1u64 << homes.writes.len() {
            let mut image = homes.persist(mask);
            // The recovery is cut after its floor check, before its tail.
            for _ in 0..2 {
                let again = barriers(&recovery_of(&image, &v4));
                assert_eq!(again.len(), 3);
                image = again[1].persist(mask.rotate_left(1));
            }
            let (r, end, _) = reopen(&image, &ctx).unwrap();
            assert_eq!(r.classification.transactions, 2);
            v4.check(&mut reader(&end), &[]).unwrap();
        }
    }
}

/// No tail step is skipped on a device that refuses the last flush once.
#[test]
fn a_retry_needs_a_new_classification() {
    let (image, ctx, v2) = base(CommitOrder::TwoFlush);
    let mut sim = Simulator::reopen(image);
    let mut memory = Memory::new(&ctx);
    // Four tails and the whole ring come before the fence.
    sim.inject_at(4 + ctx.group.ring_len() as usize, Fault::Io(Edge::After))
        .unwrap();
    let first = recover(&mut sim, &ctx, &mut memory.storage());
    assert!(matches!(
        first,
        Err(RecoverError::Io {
            step: Step::Fence,
            ..
        })
    ));
    let r = recover(&mut sim, &ctx, &mut memory.storage()).unwrap();
    assert_eq!(r.traffic.flushes, 2);
    sim.flush().unwrap();
    v2.check(&mut reader(&sim.into_durable()), &[]).unwrap();
}

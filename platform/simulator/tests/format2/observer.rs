// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What the observer of a recovery is shown, and when: once, after the last check
//! that can refuse and before the first flush or write.

use crate::{
    fixture::{Op, Txn, Volume},
    limits::{Base, acknowledge, base},
    rig::{
        Do, Memory, Shared, both, commit, formatted, mutations, poke, run, selected, session,
        sole_tail, store, survivors,
    },
};
use astrafs_core::{
    BlockDevice,
    format2::{
        Context,
        error::Field,
        journal::{
            recover::{RecoverError, Recovery, recover, recover_observed},
            scan::{Classification, DiscardCause, Refusal, ScanError},
            storage::Damage,
            tail::Tail,
            writer::{Clean, CommitOrder},
        },
    },
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};
use std::collections::BTreeMap;

const ORDERS: [CommitOrder; 2] = [CommitOrder::TwoFlush, CommitOrder::DataCheck];

/// What one call of the observer saw: the classification, and each accepted
/// transaction with the damage that belongs to it.
type Seen = (Classification, Vec<(u64, Vec<Damage>)>);

/// Recover and keep every call of the observer.
fn observed<D: BlockDevice>(
    device: &mut D,
    ctx: &Context,
) -> (Result<Recovery, RecoverError<D::Error>>, Vec<Seen>) {
    let mut memory = Memory::new(ctx);
    let mut all = Vec::new();
    let result = recover_observed(device, ctx, &mut memory.storage(), |e| {
        let c = *e.classification;
        assert_eq!(e.damage.len(), c.damage);
        let txns: Vec<_> = (0..c.transactions)
            .map(|i| {
                let t = c.transaction(e.records, ctx, i).unwrap();
                let own = &e.damage[t.first_damage..t.first_damage + t.damage];
                (t.sequence, own.to_vec())
            })
            .collect();
        // Every report belongs to exactly one transaction.
        let owned: Vec<_> = txns.iter().flat_map(|t| t.1.clone()).collect();
        assert_eq!(owned, e.damage);
        assert!(txns.iter().is_sorted_by_key(|t| t.0));
        assert_eq!(txns.last().map_or(c.tail.c, |t| t.0), c.newest);
        all.push((c, txns));
    });
    (result, all)
}

/// Recover with and without the observer. Both must do the same operations and end
/// alike. Returns the trace and what the observer saw.
#[allow(clippy::type_complexity)]
fn alike(
    image: &Image,
    ctx: &Context,
    what: &str,
) -> (
    Result<Recovery, RecoverError<SimError>>,
    Vec<Operation>,
    Vec<Seen>,
) {
    let mut plain = Simulator::reopen(image.clone());
    let expected = recover(&mut plain, ctx, &mut Memory::new(ctx).storage());
    let mut sim = Simulator::reopen(image.clone());
    let (result, all) = observed(&mut sim, ctx);
    assert_eq!(result, expected, "{what}");
    assert_eq!(sim.trace(), plain.trace(), "{what}");
    let trace = sim.trace().to_vec();
    assert!(sim.into_durable() == plain.into_durable(), "{what}");
    (result, trace, all)
}

/// Over crashes at each barrier, and with failures of single operations around the
/// fence. An interrupted commit is never refused, so there are no refusals here.
#[test]
fn the_evidence_comes_before_the_first_flush() {
    for order in ORDERS {
        let b = base(order);
        let mut v = b.v2.clone();
        let txns = [7, 8].map(|n| Do::Commit(v.apply(&[Op::Write("a", 0, vec![n])])));
        let history = run(&b.image, &b.ctx, &txns);
        let (mut sound, mut discarded, mut failed) = (0, 0, [0; 2]);
        survivors(&history, 0, 16, 5, |s| {
            let (result, trace, all) = alike(&s.image, &b.ctx, &s.label);
            let result = result.unwrap();
            assert_eq!(all.len(), 1, "{}", s.label);
            assert_eq!(all[0].0, result.classification, "{}", s.label);
            match result.classification.discarded {
                Some(_) => discarded += 1,
                None => sound += 1,
            }
            if sound + discarded > 40 {
                return;
            }
            let fence = trace.iter().position(|o| *o == Operation::Flush).unwrap();
            assert_eq!(mutations(&trace[..fence]), 0);
            for at in [0, fence - 1, fence, fence + 1, trace.len() - 1] {
                let mut sim = Simulator::reopen(s.image.clone());
                sim.inject_at(at, Fault::Io(Edge::Before)).unwrap();
                let (result, all) = observed(&mut sim, &b.ctx);
                assert!(result.is_err());
                assert_eq!(all.len(), usize::from(at >= fence), "{} {at}", s.label);
                failed[usize::from(at >= fence)] += 1;
            }
        });
        println!(
            "OBSERVED,{order:?},sound={sound},discarded={discarded},failed before the fence={},from it on={}",
            failed[0], failed[1]
        );
        assert!(sound > 0 && discarded > 0 && failed.iter().all(|n| *n > 0));
    }
}

/// The newest tail of `image`, replaced by a floor record that covers all of it, as
/// the first step of a checkpoint leaves it.
fn covered(b: &Base, image: &Image) -> Image {
    let tail = selected(image, &b.ctx);
    let floor = Tail {
        k: tail.k + 1,
        floor: tail.c + b.next.len() as u64,
        ..tail
    };
    let mut block = [0; 4096];
    floor.encode(&b.ctx, &mut block).unwrap();
    store(image, &both(&b.ctx, floor.slot(), block))
}

/// No kind of refusal shows the observer anything, or writes or flushes.
#[test]
fn a_refusal_is_never_observed() {
    for order in ORDERS {
        let b = base(order);
        let ctx = &b.ctx;
        // Transactions 3 and 4, none installed. The descriptors lie at `at`.
        let (full, at) = acknowledge(&b, 2);
        let tail = selected(&full, ctx);
        let floor = covered(&b, &full);
        let lost = |image: &Image, block| poke(image, block, |b| b.fill(0xee));
        let sole = |image: &Image, tail| sole_tail(image, ctx, &tail);
        // The next publication, from an epoch that no step leads to.
        let stranger = Tail {
            k: tail.k + 1,
            epoch: tail.epoch + 5,
            ..tail
        };
        let mut block = [0; 4096];
        stranger.encode(ctx, &mut block).unwrap();
        let spent = Tail {
            k: u64::MAX - 1,
            ..tail
        };
        let old = Tail {
            epoch: u64::MAX,
            ..selected(&b.image, ctx)
        };
        let cases = [
            ("missing covered descriptor", lost(&floor, at[1])),
            ("missing covered image", lost(&floor, at[1] + 1)),
            ("gap evidence", lost(&full, at[0])),
            ("failed image, valid successor", lost(&full, at[0] + 1)),
            (
                "contradictory tails",
                store(&full, &both(ctx, stranger.slot(), block)),
            ),
            ("no publication left", sole(&full, spent)),
            ("no epoch left", sole(&b.image, old)),
        ];
        // The controls: each source of the cases is accepted and observed.
        for (what, image) in [("full", &full), ("floor", &floor), ("base", &b.image)] {
            let (result, _, all) = alike(image, ctx, what);
            result.unwrap();
            assert_eq!(all.len(), 1, "{what}");
        }
        let mut counts = BTreeMap::new();
        for (what, image) in &cases {
            let (result, trace, all) = alike(image, ctx, what);
            let error = result.unwrap_err();
            let right = match (*what, &error, error.refusal()) {
                ("missing covered descriptor", _, Some(Refusal::CoveredGap { floor: 4, .. })) => {
                    true
                }
                (
                    "missing covered image",
                    _,
                    Some(Refusal::CoveredImage {
                        sequence: 4,
                        floor: 4,
                        ..
                    }),
                ) => true,
                (
                    "gap evidence",
                    _,
                    Some(Refusal::GapEvidence {
                        position,
                        sequence: 4,
                        ..
                    }),
                ) => *position == at[1],
                (
                    "failed image, valid successor",
                    _,
                    Some(Refusal::FollowedImage { sequence: 3, .. }),
                ) => true,
                ("contradictory tails", _, Some(Refusal::ContradictoryTails(_))) => true,
                ("no publication left", RecoverError::Counter(e), _) => {
                    e.field == Field::PublicationCount
                }
                ("no epoch left", RecoverError::Counter(e), _) => e.field == Field::Epoch,
                _ => false,
            };
            assert!(right, "{what}: {error:?}");
            assert_eq!(all.len(), 0, "{what} was observed");
            assert_eq!(mutations(&trace), 0, "{what}");
            *counts.entry(*what).or_insert(0) += 1;
        }

        // The device fails for another user while the scan reads, or before.
        let reads = {
            let (_, trace, _) = alike(&full, ctx, "full");
            trace.iter().position(|o| *o == Operation::Flush).unwrap()
        };
        for fails_from in [0, 1, reads] {
            let mut device = Shared {
                sim: Simulator::reopen(full.clone()),
                fails_from,
            };
            let (result, all) = observed(&mut device, ctx);
            assert_eq!(result.unwrap_err(), RecoverError::ReopenRequired);
            assert_eq!((all.len(), mutations(device.sim.trace())), (0, 0));
            *counts.entry("device failed elsewhere").or_insert(0) += 1;
        }
        let mut sim = Simulator::reopen(full.clone());
        sim.inject_at(reads - 1, Fault::Io(Edge::Before)).unwrap();
        let (result, all) = observed(&mut sim, ctx);
        assert!(matches!(
            result,
            Err(RecoverError::Scan(ScanError::Read { .. }))
        ));
        assert_eq!((all.len(), mutations(sim.trace())), (0, 0));
        *counts.entry("failed read").or_insert(0) += 1;

        println!("NOT OBSERVED,{order:?},{counts:?}");
        assert_eq!(counts.len(), cases.len() + 2, "a category is missing");
        assert!(counts.values().all(|n| *n > 0));
    }
}

/// Three transactions with data in several files and at scattered places, and then
/// one more that keeps them from being the newest.
fn several() -> (Image, Context, Vec<(Txn, Volume)>) {
    let (image, ctx, mut v) = formatted(CommitOrder::DataCheck, 128);
    let setup = v.apply(&[Op::Create("a"), Op::Create("b"), Op::Create("c")]);
    let ((), image) = session(&image, &ctx, |w, sim| {
        commit(w, sim, &setup).unwrap();
        w.checkpoint(sim, Clean::Never).unwrap();
    });
    v.quarantine.clear();
    let plans = [
        vec![
            Op::Write("a", 0, vec![1, 2]),
            Op::Write("b", 40, vec![3, 4, 5]),
        ],
        vec![Op::Write("c", 7, vec![6])],
        vec![
            Op::Write("b", 3, vec![7, 8]),
            Op::Write("a", 9, vec![9]),
            Op::Write("c", 0, vec![10]),
        ],
        vec![Op::Touch("c")],
    ];
    let txns = plans.map(|ops| {
        let txn = v.apply(&ops);
        (txn, v.clone())
    });
    let ((), image) = session(&image, &ctx, |w, sim| {
        for (txn, _) in &txns {
            commit(w, sim, txn).unwrap();
        }
    });
    (image, ctx, txns.into())
}

/// Each damaged block is reported once, with the transaction that wrote it and its
/// place in the file.
#[test]
fn damage_belongs_to_its_transaction() {
    let (image, ctx, txns) = several();
    // Written here by hand: which transaction wrote which block of which file.
    let written = [
        (3, "a", 0),
        (3, "a", 1),
        (3, "b", 40),
        (3, "b", 41),
        (3, "b", 42),
        (4, "c", 7),
        (5, "b", 3),
        (5, "b", 4),
        (5, "a", 9),
        (5, "c", 0),
    ];
    let place = |&(sequence, name, logical): &(u64, &str, u64)| {
        let v = &txns[sequence as usize - 3].1;
        let damage = Damage {
            inode: v.inode(name),
            logical,
            physical: v.physical(name, logical),
        };
        (sequence, damage)
    };
    let all = written.each_ref().map(place);
    let data: usize = txns.iter().map(|t| t.0.data.len()).sum();
    assert_eq!(data, all.len());
    let mut most = (0, 0);
    // Every set of damaged blocks.
    for mask in 0..1u32 << all.len() {
        let bad: Vec<_> = (0..all.len()).filter(|i| mask & 1 << i != 0).collect();
        let blocks: Vec<_> = bad
            .iter()
            .map(|i| (all[*i].1.physical, [0xee; 4096]))
            .collect();
        let harmed = store(&image, &blocks);
        let (result, _, seen) = alike(&harmed, &ctx, "damage");
        let recovery = result.unwrap();
        let [(c, found)] = &seen[..] else {
            panic!("{} calls", seen.len());
        };
        assert_eq!((c.transactions, c.discarded), (4, None));
        assert_eq!(recovery.classification.damage, bad.len());
        assert_eq!(found.iter().map(|t| t.0).collect::<Vec<_>>(), [3, 4, 5, 6]);
        for (sequence, own) in found {
            let key = |d: &Damage| (d.inode, d.logical, d.physical);
            let mut own: Vec<_> = own.iter().map(key).collect();
            let mut want: Vec<_> = bad.iter().map(|i| &all[*i]).collect();
            want.retain(|w| w.0 == *sequence);
            let mut want: Vec<_> = want.iter().map(|w| key(&w.1)).collect();
            own.sort_unstable();
            want.sort_unstable();
            assert_eq!(own, want, "transaction {sequence}, damaged {bad:?}");
        }
        let hit = found.iter().filter(|t| !t.1.is_empty()).count();
        most = most.max((hit, bad.len()));
    }
    println!(
        "DAMAGE,sets={},most (transactions, blocks)={most:?}",
        1 << 10
    );
    assert_eq!(most, (3, 10));

    // The newest transaction with data is discarded for its first damaged block, and
    // the older ones keep their reports.
    let at = selected(&image, &ctx).next;
    let before: usize = txns[..3].iter().map(|t| 1 + t.0.images.len()).sum();
    let cut = store(&image, &[(at + before as u64, [0; 4096])]);
    let blocks = [all[1], all[4], all[5], all[8]].map(|(_, d)| (d.physical, [0xee; 4096]));
    let (result, _, seen) = alike(&store(&cut, &blocks), &ctx, "discard");
    result.unwrap();
    let (c, found) = &seen[0];
    assert_eq!((c.newest, c.transactions), (4, 2));
    let discard = c.discarded.unwrap();
    assert_eq!(
        (discard.sequence, discard.cause),
        (5, DiscardCause::Data(all[8].1))
    );
    assert_eq!(*found, [(3, vec![all[1].1, all[4].1]), (4, vec![all[5].1])]);
}

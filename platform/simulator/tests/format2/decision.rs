// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The decision table of `doc/format1.md` as a matrix, against the literal
//! table below and not against the implementation's own reasoning.
//!
//! Successor or none, crossed with no floor, a durable floor and every
//! partly installed home set under it, crossed with every failure.

use crate::{
    fixture::{Op, Volume, content},
    rig::{
        Barrier, Do, Kind, barriers, diagnose, formatted, peek, poke, reader, refusal, reopen, run,
        store,
    },
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        journal::{
            scan::{DiscardCause, Refusal, Retention, StopReason},
            storage::Damage,
            writer::CommitOrder,
        },
    },
};
use astrafs_simulator::Image;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Failure {
    None,
    Data,
    Image,
    Missing,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// Every transaction present is accepted.
    Accept,
    /// Accepted, with the damaged blocks reported.
    AcceptDamaged,
    Discard,
    /// The scan ends before the transaction.
    End,
    RefuseCovered,
    RefuseFollowed,
    RefuseGap,
}

/// The specification's table, one row per line.
fn table(failure: Failure, covered: bool, followed: bool) -> Outcome {
    match (failure, covered, followed) {
        (Failure::None, _, _) => Outcome::Accept,
        // The floor or an intact transaction past the gap proves the loss.
        (Failure::Missing, true, _) | (Failure::Missing, _, true) => Outcome::RefuseGap,
        (Failure::Missing, false, false) => Outcome::End,
        (Failure::Image, true, _) => Outcome::RefuseCovered,
        (Failure::Image, false, true) => Outcome::RefuseFollowed,
        (Failure::Image, false, false) => Outcome::Discard,
        (Failure::Data, true, _) | (Failure::Data, false, true) => Outcome::AcceptDamaged,
        (Failure::Data, false, false) => Outcome::Discard,
    }
}

struct Case<'a> {
    ctx: Context,
    /// The states after 0, 1 and perhaps 2 transactions past the tail.
    states: &'a [Volume],
    image: Image,
    covered: bool,
    data_check: bool,
}

/// Judge transaction 3 with one failure and compare everything visible.
fn judge(case: &Case<'_>, failure: Failure, bad: Option<u64>, at: u64) -> Outcome {
    let Case { ctx, states, .. } = case;
    let followed = states.len() == 3;
    // Two-flush order never looks at data. The damage shows at the read.
    let seen = if failure == Failure::Data && !case.data_check {
        Failure::None
    } else {
        failure
    };
    let want = table(seen, case.covered, followed);
    match want {
        Outcome::RefuseCovered | Outcome::RefuseFollowed | Outcome::RefuseGap => {
            let got = match refusal(&case.image, ctx) {
                Refusal::CoveredImage {
                    sequence: 3, floor, ..
                } => {
                    assert_eq!(floor, 1 + states.len() as u64);
                    Outcome::RefuseCovered
                }
                Refusal::FollowedImage { sequence: 3, .. } => Outcome::RefuseFollowed,
                Refusal::CoveredGap { stop, .. } => {
                    assert!(case.covered);
                    assert_eq!((stop.position, stop.sequence), (at, 3));
                    Outcome::RefuseGap
                }
                Refusal::GapEvidence { sequence, stop, .. } => {
                    assert!(!case.covered);
                    assert_eq!((stop.position, stop.sequence, sequence), (at, 3, 4));
                    Outcome::RefuseGap
                }
                other => panic!("{other:?}"),
            };
            assert_eq!(got, want);
        }
        _ => {
            let (r, end, damage) = reopen(&case.image, ctx).unwrap();
            let c = r.classification;
            let last = match want {
                Outcome::Discard | Outcome::End => 0,
                _ => states.len() - 1,
            };
            assert_eq!(c.transactions, last, "{failure:?}");
            let eio: Vec<_> = bad
                .filter(|_| failure == Failure::Data && last > 0)
                .into_iter()
                .collect();
            states[last].check(&mut reader(&end), &eio).unwrap();
            assert_eq!(c.discarded.is_some(), want == Outcome::Discard);
            assert_eq!(damage.len(), usize::from(want == Outcome::AcceptDamaged));
            if let (Some(physical), Outcome::AcceptDamaged | Outcome::Discard) = (bad, &want)
                && failure == Failure::Data
            {
                let v = &states[1];
                let logical = (0..2).find(|l| v.physical("a", *l) == physical).unwrap();
                let report = Damage {
                    inode: v.inode("a"),
                    logical,
                    physical,
                };
                match want {
                    Outcome::Discard => {
                        assert_eq!(c.discarded.unwrap().cause, DiscardCause::Data(report));
                    }
                    _ => assert_eq!(damage, [report]),
                }
            }
            if want == Outcome::End {
                assert!(matches!(c.stop.reason, StopReason::End(_)));
                assert_eq!(c.stop.position, at);
            }
            // The diagnostic says the same without a write or a flush.
            for retention in [Retention::Retain, Retention::Release] {
                let (mut again, reports) = diagnose(&case.image, ctx, retention).unwrap();
                again.usage = c.usage;
                assert_eq!((again, reports), (c, damage.clone()));
            }
        }
    }
    want
}

#[test]
fn the_whole_table() {
    for order in [CommitOrder::TwoFlush, CommitOrder::DataCheck] {
        let mut cells: BTreeMap<_, usize> = BTreeMap::new();
        for successor in [false, true] {
            let (image, ctx, mut v) = formatted(order, 64);
            let setup = v.apply(&[
                Op::Create("a"),
                Op::Write("a", 0, vec![1, 2]),
                Op::Create("b"),
            ]);
            v.quarantine.clear();
            let mut states = vec![v.clone()];
            let t3 = v.apply(&[Op::Write("a", 0, vec![3, 4])]);
            states.push(v.clone());
            let mut plan = vec![Do::Commit(setup), Do::Checkpoint, Do::Commit(t3.clone())];
            if successor {
                plan.push(Do::Commit(v.apply(&[Op::Touch("b")])));
                states.push(v.clone());
            }
            plan.push(Do::Checkpoint);
            let history = run(&image, &ctx, &plan);
            let all = barriers(&history);
            let [floor, homes, _]: &[Barrier; 3] = all.last_chunk().unwrap();
            assert!([floor, homes].iter().all(|b| b.kind == Kind::Checkpoint));
            let at = crate::rig::selected(&floor.base, &ctx).next;

            // Immediately before and after the floor is durable, and then
            // with every nonempty subset of homes and summaries.
            let mut stages = vec![("none", false, floor.base.clone())];
            stages.push(("durable", true, homes.base.clone()));
            let subsets = 1u64 << homes.writes.len();
            stages.extend((1..subsets).map(|m| ("partial", true, homes.persist(m))));

            for (stage, covered, base) in &stages {
                let mut go = |failure, bad: Option<u64>, image: Image| {
                    let case = Case {
                        ctx,
                        states: &states,
                        image,
                        covered: *covered,
                        data_check: order == CommitOrder::DataCheck,
                    };
                    judge(&case, failure, bad, at);
                    *cells.entry((successor, *stage, failure)).or_default() += 1;
                };
                go(Failure::None, None, base.clone());
                let damages: [&dyn Fn(&mut Block); 3] =
                    [&|b| b[2048] ^= 0x40, &|b| b.fill(0), &|b| {
                        b[3584..].fill(0x5a)
                    }];
                for change in damages {
                    for (physical, _) in &t3.data {
                        go(
                            Failure::Data,
                            Some(*physical),
                            poke(base, *physical, change),
                        );
                    }
                    for i in 0..t3.images.len() as u64 {
                        go(Failure::Image, None, poke(base, at + 1 + i, change));
                    }
                    go(Failure::Missing, None, poke(base, at, change));
                }
                // A failed image outranks failed data.
                let both = poke(base, t3.data[0].0, |b| b.fill(1));
                go(Failure::Image, None, poke(&both, at + 1, |b| b[9] ^= 1));
            }
        }
        assert_eq!(cells.len(), 24);
        println!("DECISION,{order:?},{cells:?}");
    }
}

/// Judge every transaction by itself. The newest one's failure never
/// changes what its valid descriptor proves about its predecessor.
#[test]
fn a_failed_successor_still_proves_its_predecessor() {
    let order = CommitOrder::DataCheck;
    let (image, ctx, mut v) = formatted(order, 64);
    let setup = v.apply(&[Op::Create("a"), Op::Create("b"), Op::Write("a", 0, vec![1])]);
    let t3 = v.apply(&[Op::Write("a", 0, vec![2])]);
    let v3 = v.clone();
    let t4 = v.apply(&[Op::Write("b", 0, vec![3])]);
    let mut at = 0;
    let ((), cut) = crate::rig::session(&image, &ctx, |w, sim| {
        for t in [&setup, &t3] {
            crate::rig::commit(w, sim, t).unwrap();
        }
        at = w.tail().next + w.ring_used();
        crate::rig::commit(w, sim, &t4).unwrap();
    });
    let bad = t3.data[0].0;
    let torn = store(&cut, &[(at + 1, [0; 4096]), (bad, *content(77))]);
    let (r, end, damage) = reopen(&torn, &ctx).unwrap();
    let c = r.classification;
    // Transaction 4 is discarded, and 3 is installed with its report.
    assert_eq!((c.newest, c.discarded.unwrap().sequence), (3, 4));
    assert_eq!((damage.len(), damage[0].physical), (1, bad));
    v3.check(&mut reader(&end), &[bad]).unwrap();

    // The same with transaction 3's image: a refusal, and nothing written.
    let ring3 = at - 1 - t3.images.len() as u64;
    let torn = store(&cut, &[(at + 1, [0; 4096]), (ring3 + 1, [0; 4096])]);
    assert!(matches!(
        refusal(&torn, &ctx),
        Refusal::FollowedImage { sequence: 3, .. }
    ));
    assert_eq!(peek(&torn, ring3), peek(&cut, ring3));
}

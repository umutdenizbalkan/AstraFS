// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Searches cut into small calls. Repeating a call on an unchanged state
//! gives the answer of one unrestricted search after a bounded number of
//! calls, and each call keeps its work limit.

use crate::{
    desk::{Change, Sheets, Writer, change_file, data, plant_file, session, volume},
    grove::seal,
    rig::{Heap, poke, store},
};
use astrafs_core::{
    BlockDevice, ReadBlocks,
    format2::{
        Context,
        alloc::{Allocator, Need, Plan, PlanError, Purpose, Request},
        free::{Summary, SummaryEntry},
        journal::writer::{Clean, CommitOrder, Trigger},
        mkfs::Integrity,
    },
};
use astrafs_simulator::{Image, SimError, Simulator};

const BITS: u64 = 32_224;
/// Bitmap blocks of the group.
const M: u64 = 8;
/// The bitmap block of every goal here.
const HOME: u64 = 3;

type Answer = Result<(u64, u32), PlanError<SimError>>;

fn at(ctx: &Context, k: u64, bit: u64) -> u64 {
    ctx.group.start() + k * BITS + bit
}

/// A group of eight bitmap blocks in which every other block is free, so
/// that no run is longer than one block, and `holes` as further runs. The
/// entries in `lies` replace the right ones.
fn comb(
    integrity: Integrity,
    holes: &[(u64, u64)],
    lies: &[(u64, (u16, u16))],
) -> (Image, Context) {
    let (mut image, ctx) = volume(2 + M * BITS, integrity);
    let g = ctx.group;
    assert_eq!(g.bitmap_blocks(), M);
    let mut entries = Vec::new();
    for k in 0..M {
        let first = at(&ctx, k, 0);
        let free = |i: u64| {
            let block = first + i;
            block > g.data_start()
                && (holes.iter().any(|h| (h.0..h.0 + h.1).contains(&block))
                    // A busy block on each side keeps the holes apart.
                    || i % 2 == 1 && !holes.iter().any(|h| block + 1 == h.0 || block == h.0 + h.1))
        };
        image = poke(&image, g.bitmap_start() + k, |b| {
            for i in 0..BITS {
                let mask = 1 << (i % 8);
                let byte = &mut b[64 + (i / 8) as usize];
                *byte = if free(i) { *byte & !mask } else { *byte | mask };
            }
            seal(b);
        });
        let (mut count, mut run, mut longest) = (0, 0, 0);
        for i in 0..BITS {
            run = if free(i) { run + 1 } else { 0 };
            count += u16::from(free(i));
            longest = longest.max(run);
        }
        let lie = lies.iter().find(|l| l.0 == k).map(|l| l.1);
        let (free, longest) = lie.unwrap_or((count, longest));
        entries.push(SummaryEntry { free, longest });
    }
    let mut page = [0; 4096];
    Summary::encode(0, &entries, 1, &ctx, &mut page).unwrap();
    (store(&image, &[(g.summary_start(), page)]), ctx)
}

fn plan<'p>(
    sim: &mut Simulator,
    writer: &Writer<'_>,
    ledger: &mut Allocator<'_>,
    sheets: &'p mut Sheets,
) -> Plan<'p, Heap> {
    let need = Need::images(4).with(Purpose::Ordinary, 64);
    ledger.begin(sim, writer, sheets.storage(), &need).unwrap()
}

/// One call, with its work limit checked.
fn step(
    sim: &mut Simulator,
    writer: &Writer<'_>,
    ledger: &mut Allocator<'_>,
    plan: &mut Plan<'_, Heap>,
    request: &Request,
    budget: u64,
) -> Answer {
    let before = ledger.stats;
    let reads = sim.trace().len();
    let got = ledger.allocate(sim, writer, plan, request);
    let now = ledger.stats;
    let work = now.searched - before.searched + now.summary_reads - before.summary_reads;
    assert!(work <= budget.saturating_add(1), "{work} of {budget}");
    assert!((sim.trace().len() - reads) as u64 <= budget.saturating_add(1));
    assert!(now.searched - before.searched <= budget);
    got.map(|a| (a.start(), a.blocks()))
}

/// Repeat until something other than a budget comes back, alternately with
/// the same goal and with the goal that the refusal names.
fn repeat(
    sim: &mut Simulator,
    writer: &Writer<'_>,
    ledger: &mut Allocator<'_>,
    plan: &mut Plan<'_, Heap>,
    request: &Request,
    budget: u64,
) -> (Answer, u64) {
    ledger.set_budget(budget);
    let mut next = *request;
    // Two passes over all blocks, one more block between them, and the
    // summary page once.
    let bound = (2 * M + 2).div_ceil(budget) + 1;
    for calls in 1..=bound {
        match step(sim, writer, ledger, plan, &next, budget) {
            Err(PlanError::Budget { resume }) => {
                assert!(ctx_dynamic(writer, resume));
                next.goal = if calls % 2 == 0 { request.goal } else { resume };
            }
            answer => return (answer, calls),
        }
    }
    panic!("no answer after {bound} calls");
}

fn ctx_dynamic(writer: &Writer<'_>, block: u64) -> bool {
    use astrafs_core::format2::view::Committed;
    Committed::context(writer).group.is_dynamic(block)
}

/// The answer of `request` with every budget, on equal copies of `image`
/// after `prepare`. All must be `want`.
fn same_answer(
    image: &Image,
    ctx: &Context,
    request: &Request,
    prepare: impl Fn(&mut Simulator, &mut Writer<'_>, &mut Allocator<'_>),
    want: &Answer,
) {
    for budget in [u64::MAX, 1, 2, 3, 7] {
        let mut sim = Simulator::reopen(image.clone());
        session(&mut sim, ctx, |sim, writer, ledger| {
            prepare(sim, writer, ledger);
            let mut sheets = Sheets::new(4, 0);
            let mut plan = plan(sim, writer, ledger, &mut sheets);
            let (got, calls) = repeat(sim, writer, ledger, &mut plan, request, budget);
            assert_eq!(&got, want, "budget {budget}");
            println!("CALLS,budget {budget},{calls},{got:?}");
            // Entries that lie or do not help take all of the first calls.
            assert!(budget != u64::MAX || calls == 1);
            assert!(budget != 1 || request.least < 16 || calls >= M);
            // The answer is stable, and the plan can go on.
            if got.is_err() {
                let again = repeat(sim, writer, ledger, &mut plan, request, budget);
                assert_eq!(&again.0, want);
            }
            let one = repeat(sim, writer, ledger, &mut plan, &data(0, 1, 1), budget);
            assert!(one.0.is_ok());
            ledger.abort(plan);
        })
        .unwrap();
    }
}

const LIE: (u16, u16) = (32_000, 32_000);

/// The only run lies in the last block of the order, behind entries that
/// promise it too early. Its own entry is right, silent, or too small.
#[test]
fn a_late_run_is_found_with_every_budget() {
    let last = HOME - 1;
    let early: Vec<_> = (0..M).filter(|k| *k != last).map(|k| (k, LIE)).collect();
    for own in [None, Some((0, 0)), Some((9, 3)), Some(LIE)] {
        let (_, ctx) = volume(2 + M * BITS, Integrity::Off);
        let hole = at(&ctx, last, 20_000);
        let mut lies = early.clone();
        lies.extend(own.map(|e| (last, e)));
        let (image, ctx) = comb(Integrity::Off, &[(hole, 16)], &lies);
        let request = data(at(&ctx, HOME, 500), 16, 16);
        same_answer(&image, &ctx, &request, |_, _, _| (), &Ok((hole, 16)));
    }
}

/// No run is long enough, whatever the entries promise.
#[test]
fn fragmentation_is_found_with_every_budget() {
    let all: Vec<_> = (0..M).map(|k| (k, LIE)).collect();
    let none: Vec<_> = (0..M).map(|k| (k, (0, 0))).collect();
    for lies in [&all[..], &none[..], &[]] {
        let (_, ctx) = volume(2 + M * BITS, Integrity::Off);
        let hole = at(&ctx, 6, 100);
        let (image, ctx) = comb(Integrity::Off, &[(hole, 5)], lies);
        let goal = at(&ctx, HOME, 500);
        let want = Err(PlanError::Fragmented { longest: 5 });
        same_answer(&image, &ctx, &data(goal, 16, 16), |_, _, _| (), &want);
        // A shorter run would do.
        if lies.is_empty() {
            let request = data(goal, 16, 4);
            same_answer(&image, &ctx, &request, |_, _, _| (), &Ok((hole, 5)));
        }
    }
}

/// The only long run waits for a checkpoint. The cut search says so too,
/// and finds it afterwards.
#[test]
fn held_space_is_found_with_every_budget() {
    let integrity = Integrity::Experimental { data_check: true };
    let (_, ctx) = volume(2 + M * BITS, integrity);
    let hole = at(&ctx, HOME - 1, 20_000);
    let lies: Vec<_> = (HOME..M).map(|k| (k, LIE)).collect();
    let (image, ctx) = comb(integrity, &[(hole, 16)], &lies);
    let request = data(at(&ctx, HOME, 500), 16, 16);
    let hold = |sim: &mut Simulator, writer: &mut Writer<'_>, ledger: &mut Allocator<'_>| {
        plant_file(sim, writer, ledger, &ctx).unwrap();
        let mut change = Change {
            add: vec![(0, 16, hole, 16)],
            ..Change::default()
        };
        let order = CommitOrder::DataCheck;
        change_file(sim, writer, ledger, &ctx, order, &change).unwrap();
        writer.checkpoint(sim, Clean::Never).unwrap();
        change.add = vec![(50, 1, 0, 1)];
        change.drop = vec![0];
        change_file(sim, writer, ledger, &ctx, order, &change).unwrap();
    };
    let want = Err(PlanError::CheckpointRequired(Trigger::Reuse {
        block: hole,
    }));
    same_answer(&image, &ctx, &request, hold, &want);

    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        hold(sim, writer, ledger);
        let mut sheets = Sheets::new(4, 0);
        let mut plan = plan(sim, writer, ledger, &mut sheets);
        ledger.set_budget(1);
        // The checkpoint comes in the middle: the search starts again.
        for _ in 0..12 {
            let paused = ledger.allocate(sim, writer, &mut plan, &request);
            assert!(matches!(paused, Err(PlanError::Budget { .. })));
        }
        writer.checkpoint(sim, Clean::Never).unwrap();
        let found = repeat(sim, writer, ledger, &mut plan, &request, 1).0;
        assert_eq!(found, Ok((hole, 16)));
    })
    .unwrap();
}

/// What ends a paused search: another request of the plan, a change of the
/// plan, and a run that any plan takes or gives back. Other plans' searches
/// do not disturb it.
#[test]
fn saved_progress_follows_the_state() {
    let (_, ctx) = volume(2 + M * BITS, Integrity::Off);
    let near = at(&ctx, HOME, 600);
    let far = at(&ctx, HOME - 1, 20_000);
    let lies: Vec<_> = (0..M).map(|k| (k, LIE)).collect();
    let (image, ctx) = comb(Integrity::Off, &[(near, 16), (far, 16)], &lies);
    let goal = at(&ctx, HOME, 500);
    let request = data(goal, 16, 16);
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        let mut sheets = [Sheets::new(4, 0), Sheets::new(4, 0), Sheets::new(4, 0)];
        let [a, b, c] = &mut sheets;
        let (mut a, mut b, mut c) = (
            plan(sim, writer, ledger, a),
            plan(sim, writer, ledger, b),
            plan(sim, writer, ledger, c),
        );
        let paused = |k| {
            Err(PlanError::Budget {
                resume: at(&ctx, k, 0),
            })
        };
        ledger.set_budget(1);
        // C takes the near run, and A passes it.
        assert_eq!(
            step(sim, writer, ledger, &mut c, &request, 1),
            Ok((near, 16))
        );
        for k in [4, 5, 6] {
            assert_eq!(step(sim, writer, ledger, &mut a, &request, 1), paused(k));
        }
        // B searches in between. Both go on where they were.
        assert_eq!(step(sim, writer, ledger, &mut b, &request, 1), paused(4));
        assert_eq!(step(sim, writer, ledger, &mut a, &request, 1), paused(7));
        assert_eq!(step(sim, writer, ledger, &mut b, &request, 1), paused(5));
        // Another length, least, purpose or goal is another search.
        for other in [
            data(goal, 15, 15),
            data(goal, 16, 15),
            data(goal + 1, 16, 16),
        ] {
            assert_eq!(step(sim, writer, ledger, &mut a, &other, 1), paused(4));
            assert_eq!(step(sim, writer, ledger, &mut a, &other, 1), paused(5));
        }
        assert_eq!(step(sim, writer, ledger, &mut a, &request, 1), paused(4));
        // C gives the near run back. A must not miss it.
        ledger.abort(c);
        assert_eq!(
            step(sim, writer, ledger, &mut a, &request, 1),
            Ok((near, 16))
        );
        // B had passed nothing that A changed, but A's run is new to it.
        assert_eq!(step(sim, writer, ledger, &mut b, &request, 1), paused(4));
        assert_eq!(
            repeat(sim, writer, ledger, &mut b, &request, 1).0,
            Ok((far, 16))
        );
        // A plan's own run starts its next search anew.
        let (answer, calls) = repeat(sim, writer, ledger, &mut a, &request, 1);
        assert_eq!(answer, Err(PlanError::Fragmented { longest: 1 }));
        assert!(calls >= 2 * M);
        ledger.abort(a);
        ledger.abort(b);
    })
    .unwrap();
}

/// A plan that begins and is dropped without a run changes nothing for the
/// search of another one, even between all of its calls.
#[test]
fn empty_plans_do_not_disturb_a_search() {
    let (_, ctx) = volume(2 + M * BITS, Integrity::Off);
    let last = at(&ctx, HOME - 1, 20_000);
    let mut lies: Vec<_> = (0..M).map(|k| (k, LIE)).collect();
    lies[(HOME - 1) as usize].1 = (0, 0);
    let request = data(at(&ctx, HOME, 500), 16, 16);
    let none: Answer = Err(PlanError::Fragmented { longest: 1 });
    for (holes, want) in [(&[(last, 16)][..], Ok((last, 16))), (&[], none)] {
        let (image, ctx) = comb(Integrity::Off, holes, &lies);
        let mut answers = Vec::new();
        for budget in [u64::MAX, 1, 2, 3] {
            let mut sim = Simulator::reopen(image.clone());
            session(&mut sim, &ctx, |sim, writer, ledger| {
                let mut sheets = [Sheets::new(4, 0), Sheets::new(4, 0)];
                let [a, b] = &mut sheets;
                let mut a = plan(sim, writer, ledger, a);
                ledger.set_budget(budget);
                let from = ledger.stats.searched;
                let bound = (2 * M + 2).div_ceil(budget) + 1;
                let answer = (0..bound).find_map(|_| {
                    let other = plan(sim, writer, ledger, b);
                    ledger.abort(other);
                    let got = step(sim, writer, ledger, &mut a, &request, budget);
                    (!matches!(got, Err(PlanError::Budget { .. }))).then_some(got)
                });
                answers.push(answer.expect("the search does not end"));
                // No block is examined again because of the other plan.
                assert!(ledger.stats.searched - from <= 2 * M + 1);
                ledger.abort(a);
            })
            .unwrap();
        }
        assert_eq!(answers, vec![want; 4]);
    }
}

/// Exhaustion has its own answer. A promise has counted its blocks, so this
/// needs a bitmap that changes behind the writer. The next promise counts
/// again and is refused.
#[test]
fn exhaustion_is_found_with_every_budget() {
    let (image, ctx) = comb(Integrity::Off, &[], &[]);
    let g = ctx.group;
    let request = data(at(&ctx, HOME, 500), 1, 1);
    for budget in [u64::MAX, 1, 3] {
        let mut sim = Simulator::reopen(image.clone());
        session(&mut sim, &ctx, |sim, writer, ledger| {
            let mut sheets = [Sheets::new(4, 0), Sheets::new(4, 0)];
            let [a, b] = &mut sheets;
            let mut plan = plan(sim, writer, ledger, a);
            for home in g.bitmap_start()..g.summary_start() {
                let mut page = [0; 4096];
                sim.read(home, &mut page).unwrap();
                page[64..64 + (BITS / 8) as usize].fill(0xff);
                seal(&mut page);
                sim.write(home, &page).unwrap();
            }
            let (got, _) = repeat(sim, writer, ledger, &mut plan, &request, budget);
            assert_eq!(got, Err(PlanError::Exhausted));
            ledger.abort(plan);
            ledger.set_budget(u64::MAX);
            let need = Need::images(1).with(Purpose::Deletion, 1);
            let refused = ledger.begin(sim, writer, b.storage(), &need).err();
            assert!(matches!(refused, Some(PlanError::NoSpace { free: 0, .. })));
        })
        .unwrap();
    }
}

/// A read error in the middle keeps the finished part.
#[test]
fn a_failed_read_keeps_the_progress() {
    use astrafs_simulator::{Edge, Fault};
    let (image, ctx) = comb(Integrity::Off, &[], &[]);
    let request = data(at(&ctx, HOME, 500), 16, 16);
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        let mut sheets = Sheets::new(4, 0);
        let mut plan = plan(sim, writer, ledger, &mut sheets);
        let from = ledger.stats.searched;
        sim.inject_at(sim.trace().len() + 5, Fault::Io(Edge::Before))
            .unwrap();
        let failed = ledger.allocate(sim, writer, &mut plan, &request);
        assert!(matches!(failed, Err(PlanError::View(_))));
        assert_eq!(ledger.stats.searched - from, 5);
        let done = ledger.allocate(sim, writer, &mut plan, &request);
        assert_eq!(done, Err(PlanError::Fragmented { longest: 1 }));
        assert_eq!(ledger.stats.searched - from, M);
    })
    .unwrap();
}

/// A count of the free space can go in smaller portions than the other work of the
/// ledger (P1 of AFS-METAPERF1). The limit stays set, so the caller puts the usual one
/// back. A search and a promise between two portions then do exactly their usual share.
#[test]
fn small_portions_of_a_count_leave_other_limits_alone() {
    let (image, ctx) = comb(Integrity::Off, &[], &[]);
    let request = data(at(&ctx, HOME, 500), 16, 16);
    let all: u64 = {
        let mut sim = Simulator::reopen(image.clone());
        session(&mut sim, &ctx, |sim, writer, ledger| {
            ledger.free_blocks(sim, writer).unwrap()
        })
        .unwrap()
        .1
    };
    for (usual, limit) in [(2, 1), (3, 1), (3, 2)] {
        let portion = |sim: &mut Simulator, writer: &Writer<'_>, ledger: &mut Allocator<'_>| {
            ledger.set_budget(limit);
            let from = ledger.stats.count_reads;
            let answer = ledger.free_blocks(sim, writer);
            ledger.set_budget(usual);
            let reads = ledger.stats.count_reads - from;
            match answer {
                Ok(free) => assert!(free == all && reads <= limit),
                Err(PlanError::Budget { .. }) => assert_eq!(reads, limit),
                Err(error) => panic!("{error:?}"),
            }
        };
        let mut sim = Simulator::reopen(image.clone());
        session(&mut sim, &ctx, |sim, writer, ledger| {
            let mut sheets = Sheets::new(4, 0);
            let mut plan = plan(sim, writer, ledger, &mut sheets);
            let mut calls = 0;
            loop {
                portion(sim, writer, ledger);
                let before = ledger.stats;
                let answer = step(sim, writer, ledger, &mut plan, &request, usual);
                calls += 1;
                if answer == Err(PlanError::Fragmented { longest: 1 }) {
                    break;
                }
                assert!(
                    matches!(answer, Err(PlanError::Budget { .. })),
                    "{answer:?}"
                );
                let now = ledger.stats;
                let work = now.searched - before.searched + now.summary_reads;
                assert_eq!(work - before.summary_reads, usual);
            }
            assert_eq!(calls, M.div_ceil(usual));
            ledger.abort(plan);
        })
        .unwrap();
        let mut sim = Simulator::reopen(image.clone());
        session(&mut sim, &ctx, |sim, writer, ledger| {
            portion(sim, writer, ledger);
            let mut sheets = Sheets::new(4, 0);
            // More than there is, so the promise has to count everything.
            let need = Need::images(4).with(Purpose::Ordinary, all as u32 + 1);
            let mut left = M - limit;
            loop {
                let from = ledger.stats.count_reads;
                let answer = ledger.begin(sim, writer, sheets.storage(), &need).err();
                let reads = ledger.stats.count_reads - from;
                assert_eq!(reads, left.min(usual));
                left -= reads;
                match answer {
                    Some(PlanError::Budget { .. }) => {}
                    Some(PlanError::NoSpace { free, .. }) => {
                        assert_eq!((free, left), (all, 0));
                        break;
                    }
                    other => panic!("{:?}", other.is_some()),
                }
            }
        })
        .unwrap();
    }
}

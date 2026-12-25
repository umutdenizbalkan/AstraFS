// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Reference B: two root moves through the real allocator, with the same
//! free count, before any checkpoint. Then every crash state of them.

use crate::{
    desk::{
        Desk, Sheets, Sight, bitmap, data, metadata, move_root, plan_move, session, sight,
        summary_home, volume,
    },
    rig::{
        Barrier, History, Kind, Memory, Recorder, Rng, Shared, barriers, mutations, peek, reopen,
        selected, survivors,
    },
};
use astrafs_core::{
    ReadBlocks,
    format2::{
        Context,
        alloc::{Need, PlanError, Purpose},
        free::SummaryEntry,
        journal::{
            descriptor::End,
            recover::recover,
            scan::StopReason,
            writer::{Clean, CommitOrder, GroupWriter, Trigger, WriteError},
        },
        mkfs::Integrity,
        tree::{Cursor, TreeError, inode_root, lookup},
        view::{View, ViewError},
    },
};
use astrafs_simulator::{Edge, Fault, Image, Operation, Simulator};

fn fresh() -> (Image, Context) {
    let (image, ctx) = volume(581, Integrity::Off);
    let g = ctx.group;
    assert_eq!(
        (
            g.start(),
            g.bitmap_start(),
            g.summary_start(),
            g.data_start(),
            g.end()
        ),
        (2, 515, 516, 517, 581)
    );
    (image, ctx)
}

const fn entry(free: u16, longest: u16) -> SummaryEntry {
    SummaryEntry { free, longest }
}

/// State `n` of the reference: the root's block after `n` commits.
fn check(seen: &Sight, n: usize) {
    let root = [517, 518, 519][n];
    assert_eq!(seen.anchor.inode_root, root);
    assert_eq!(seen.used, [root]);
    assert_eq!(seen.entries, [entry(63, 63 - n as u16)]);
    assert_eq!(
        (seen.anchor.free_blocks, seen.anchor.reserve_blocks),
        (63, 32)
    );
    assert_eq!((seen.root.number, seen.root.generation), (1, 1));
}

/// Recover from the bytes alone, then judge state `n` through the new view
/// and again from the raw homes and the summary.
fn verify(image: &Image, ctx: &Context, n: usize, label: &str) -> Image {
    let mut sim = Simulator::reopen(image.clone());
    let (class, seen) = session(&mut sim, ctx, |sim, writer, _| sight(sim, writer, ctx))
        .unwrap_or_else(|e| panic!("{label}: {e:?}"));
    assert_eq!(class.newest, 1 + n as u64, "{label}");
    check(&seen, n);
    let image = sim.into_durable();
    let (used, entries) = bitmap(ctx, 1 + n as u64, |b| peek(&image, b));
    assert_eq!((used, entries), (seen.used, seen.entries), "{label}");
    assert_eq!(
        summary_home(&image, ctx, 0),
        entry(63, 63 - n as u16),
        "{label}"
    );
    image
}

/// The run of the reference up to commit 3 or the checkpoint.
fn history(checkpoint: bool) -> (History, Context) {
    let (image, ctx) = fresh();
    let mut device = Recorder::new(Simulator::reopen(image.clone()));
    let mut memory = Memory::new(&ctx);
    let recovery = recover(&mut device, &ctx, &mut memory.storage()).unwrap();
    let mut steps = vec![(Kind::Recovery, 0..device.log.len())];
    let (storage, held) = memory.split();
    let mut writer = GroupWriter::new(recovery.admission, storage, held);
    let mut desk = Desk::new(4);
    let mut ledger = desk.open(&mut writer);
    for n in 1..=2 {
        let from = device.log.len();
        let new = move_root(&mut device, &mut writer, &mut ledger, 517 + n).unwrap();
        assert_eq!(new, 517 + n);
        steps.push((Kind::Commit(n as usize), from..device.log.len()));
    }
    if checkpoint {
        let from = device.log.len();
        writer.checkpoint(&mut device, Clean::Never).unwrap();
        steps.push((Kind::Checkpoint, from..device.log.len()));
    }
    let history = History {
        start: image,
        log: device.log,
        steps,
        finished: device.sim.into_durable(),
    };
    (history, ctx)
}

/// The reserve on the fresh volume, the abort, and the state after it.
#[test]
fn reserve_of_the_fresh_group() {
    let (image, ctx) = fresh();
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        let from = sim.trace().len();
        let mut sheets = Sheets::new(4, 0);
        let need = |n| Need::images(4).with(Purpose::Ordinary, n);
        let refused = ledger.begin(sim, writer, sheets.storage(), &need(32));
        assert_eq!(
            refused.err(),
            Some(PlanError::NoSpace {
                purpose: Purpose::Ordinary,
                needed: 32,
                free: 63,
                promised: 0,
                withheld: 32
            })
        );
        let mut plan = ledger
            .begin(sim, writer, sheets.storage(), &need(31))
            .unwrap();
        let one = Need::images(0).with(Purpose::Ordinary, 1);
        assert!(matches!(
            ledger.join(sim, writer, &mut plan, &one),
            Err(PlanError::NoSpace { promised: 31, .. })
        ));
        for i in 0..31 {
            let request = metadata(0, Purpose::Ordinary);
            let got = ledger.allocate(sim, writer, &mut plan, &request).unwrap();
            assert_eq!((got.start(), got.blocks()), (518 + i, 1));
        }
        let request = metadata(0, Purpose::Ordinary);
        assert_eq!(
            ledger.allocate(sim, writer, &mut plan, &request),
            Err(PlanError::Unreserved {
                purpose: Purpose::Ordinary,
                needed: 1,
                left: 0
            })
        );
        ledger.abort(plan);
        assert_eq!(ledger.promised(Purpose::Ordinary), 0);
        check(&sight(sim, writer, &ctx), 0);
        // The same space is there again.
        let mut plan = ledger
            .begin(sim, writer, sheets.storage(), &need(31))
            .unwrap();
        let got = ledger.allocate(sim, writer, &mut plan, &data(0, 31, 31));
        assert_eq!(got.map(|a| (a.start(), a.blocks())), Ok((518, 31)));
        assert_eq!(mutations(&sim.trace()[from..]), 0);
    })
    .unwrap();
}

/// The main acceptance test: each root change is visible right after its
/// commit, before the checkpoint, after it, and after a recovery from the
/// device bytes alone.
#[test]
fn reference_b_views_and_costs() {
    let (image, ctx) = fresh();
    let mut sim = Simulator::reopen(image.clone());
    let mut cut = None;
    let ((), epoch) = session(&mut sim, &ctx, |sim, writer, ledger| {
        check(&sight(sim, writer, &ctx), 0);
        for (n, position, c2) in [(1, 5, 0x4ea2_1931), (2, 9, 0xb138_f2d9)] {
            let mut sheets = Sheets::new(3, 1);
            let from = sim.trace().len();
            let stats = ledger.stats;
            let goal = 517 + n as u64;
            let (mut plan, new) = plan_move(sim, writer, ledger, &mut sheets, goal).unwrap();
            assert_eq!(new.start(), goal);
            // The planner alone sees its root. The block it releases stays
            // allocated until the commit.
            let mut page = [0; 4096];
            let mut view = plan.view(sim, writer).unwrap();
            assert_eq!(view.anchor(&mut page).unwrap().inode_root, goal);
            assert_eq!(view.counts.staged_hits, 1);
            assert_eq!(plan.released(), [(goal - 1, 1)]);
            assert_eq!(plan.images(), 3);
            check(&sight(sim, writer, &ctx), n - 1);
            assert_eq!(mutations(&sim.trace()[from..]), 0);
            if n == 1 {
                let s = ledger.stats;
                let reads = s.summary_reads - stats.summary_reads;
                assert_eq!((reads, s.bitmap_reads), (1, 1));
                println!("COST,first allocation,1 summary read,1 bitmap read");
            } else {
                assert_eq!(ledger.stats.bitmap_reads, stats.bitmap_reads);
            }

            let from = sim.trace().len();
            let done = ledger
                .commit(sim, writer, &mut plan, &[], CommitOrder::TwoFlush)
                .unwrap();
            assert_eq!(done.sequence, 1 + n as u64);
            let at = |i| Operation::Write(position + i);
            let want = [at(0), at(1), at(2), at(3), Operation::Flush];
            assert_eq!(sim.trace()[from..], want);
            assert_eq!(sim.pending().count(), 0);

            // Visible now, from the pins. The homes still name the old root.
            let from = sim.trace().len();
            check(&sight(sim, writer, &ctx), n);
            assert_eq!(sim.trace().len(), from, "a pinned block was read");
            for home in [2, 515, goal] {
                assert!(writer.pinned(home).is_some());
            }
            let durable = sim.pending().count();
            assert_eq!(durable, 0);
            let mut home = [0; 4096];
            sim.read(2, &mut home).unwrap();
            assert_eq!(home[64..72], 517u64.to_le_bytes());
            let mut block = [0; 4096];
            sim.read(position, &mut block).unwrap();
            let stored = u32::from_le_bytes(block[4092..].try_into().unwrap());
            assert_eq!(stored, c2, "descriptor {n}");
            let homes: Vec<_> = (0..3)
                .map(|i| u64::from_le_bytes(block[80 + 16 * i..88 + 16 * i].try_into().unwrap()))
                .collect();
            println!("ENTRIES,{homes:?}");
        }
        assert_eq!(writer.ring_used(), 8);
        assert_eq!(writer.tail().next + writer.ring_used(), 13);
        cut = Some(sim.trace().len());

        // 517 and 518 are free, but the ring still holds their images.
        // Metadata may use them, direct data may not.
        eligible(sim, writer, ledger, 520);

        let from = sim.trace().len();
        let done = writer.checkpoint(sim, Clean::Never).unwrap();
        assert_eq!((done.traffic.writes, done.traffic.flushes), (9, 3));
        println!("COST,checkpoint,{:?}", done.traffic);
        let written: Vec<_> = sim.trace()[from..]
            .iter()
            .filter_map(|op| match op {
                Operation::Write(b) => Some(*b),
                _ => None,
            })
            .collect();
        // Two tails, each twice, around four homes and the summary.
        let mut homes = written[2..7].to_vec();
        homes.sort_unstable();
        assert_eq!(homes, [2, 515, 516, 518, 519]);
        assert!(writer.pinned(2).is_none());
        check(&sight(sim, writer, &ctx), 2);
        eligible(sim, writer, ledger, 518);
        writer.tail().epoch
    })
    .map(|(_, epoch)| ((), epoch))
    .unwrap();
    let end = sim.into_durable();
    assert_eq!(summary_home(&end, &ctx, 0), entry(63, 61));

    // The same run without the checkpoint, recovered from its bytes.
    let (history, _) = history(false);
    let before = &history.finished;
    assert_eq!(summary_home(before, &ctx, 0), entry(63, 63));
    let (recovery, recovered, _) = reopen(before, &ctx).unwrap();
    assert_eq!((recovery.traffic.writes, recovery.traffic.flushes), (11, 4));
    println!("COST,recovery,{:?}", recovery.traffic);
    assert_eq!(recovery.classification.images, 6);
    let mut memory = Memory::new(&ctx);
    let mut sim = Simulator::reopen(before.clone());
    let class = recover(&mut sim, &ctx, &mut memory.storage())
        .unwrap()
        .classification;
    let kept: Vec<_> = (0..6)
        .map(|i| class.image(&memory.records, i).unwrap().home)
        .collect();
    assert_eq!(kept, [2, 515, 518, 2, 515, 519]);
    verify(before, &ctx, 2, "recovered");
    // Both ways give the same homes. Only the epochs differ.
    for home in [2, 515, 516, 519] {
        assert!(peek(&end, home) == peek(&recovered, home), "{home}");
    }
    assert_eq!(epoch, 1);
    assert_eq!(selected(&recovered, &ctx).epoch, 2);
}

/// Where direct data and metadata may go with the goal 518.
fn eligible(
    sim: &mut Simulator,
    writer: &crate::desk::Writer<'_>,
    ledger: &mut astrafs_core::format2::alloc::Allocator<'_>,
    first_data: u64,
) {
    let mut sheets = Sheets::new(2, 0);
    let need = Need::images(2).with(Purpose::Ordinary, 2);
    let mut plan = ledger.begin(sim, writer, sheets.storage(), &need).unwrap();
    let got = ledger
        .allocate(sim, writer, &mut plan, &data(518, 1, 1))
        .unwrap();
    assert_eq!(got.start(), first_data);
    ledger.abort(plan);
    let mut plan = ledger.begin(sim, writer, sheets.storage(), &need).unwrap();
    let got = ledger
        .allocate(sim, writer, &mut plan, &metadata(518, Purpose::Ordinary))
        .unwrap();
    assert_eq!(got.start(), 518);
    ledger.abort(plan);
}

/// All 16 subsets of both commits, the prefix before each durable.
#[test]
fn commit_subsets_are_all_or_nothing() {
    let (history, ctx) = history(false);
    let commits: Vec<Barrier> = barriers(&history)
        .into_iter()
        .filter(|b| matches!(b.kind, Kind::Commit(_)))
        .collect();
    assert_eq!(commits.len(), 2);
    for barrier in commits {
        let Kind::Commit(n) = barrier.kind else {
            unreachable!()
        };
        assert_eq!(barrier.writes.len(), 4);
        let (mut ends, mut discards, mut complete) = (0, 0, 0);
        for mask in 0..16 {
            let image = barrier.persist(mask);
            let (recovery, _, _) = reopen(&image, &ctx).unwrap();
            let class = recovery.classification;
            let n = match (class.discarded, class.stop.reason) {
                (Some(_), StopReason::Discarded) => {
                    discards += 1;
                    n - 1
                }
                (None, StopReason::End(End::Empty)) if class.transactions == n => {
                    complete += 1;
                    n
                }
                (None, StopReason::End(End::Empty)) => {
                    ends += 1;
                    n - 1
                }
                other => panic!("{other:?}"),
            };
            verify(&image, &ctx, n, &format!("subset {mask:04b}"));
        }
        assert_eq!((ends, discards, complete), (8, 7, 1));
        println!("SUBSETS,commit {n},{ends} ends,{discards} discards,{complete} complete");
    }
}

/// Every barrier of the run with its checkpoint: all whole-block subsets,
/// each block torn at each sector boundary, and seeded sector masks. Then
/// recoveries of both commits are interrupted in the same way.
#[test]
fn crash_states_of_moves_checkpoint_and_recovery() {
    let (history, ctx) = history(true);
    let mut count = 0;
    let coverage = survivors(&history, 0, 256, 0x2c1b, |s| {
        verify(&s.image, &ctx, s.expect, &s.label);
        count += 1;
    });
    assert_eq!(coverage.barriers, coverage.exhaustive);
    println!("CRASH,run,seed=0x2c1b,states={count},{coverage:?}");

    let (cut, _) = self::history(false);
    let mut device = Recorder::new(Simulator::reopen(cut.finished.clone()));
    recover(&mut device, &ctx, &mut Memory::new(&ctx).storage()).unwrap();
    let steps = vec![(Kind::Recovery, 0..device.log.len())];
    let recovery = History {
        start: cut.finished,
        log: device.log,
        steps,
        finished: device.sim.into_durable(),
    };
    let mut count = 0;
    let coverage = survivors(&recovery, 2, 256, 0x2c1c, |s| {
        verify(&s.image, &ctx, 2, &s.label);
        count += 1;
    });
    assert_eq!(coverage.barriers, coverage.exhaustive);
    println!("CRASH,recovery,seed=0x2c1c,states={count},{coverage:?}");
}

/// A write or flush whose result is unknown: the writer stops, no view of
/// it answers, and the survivors hold one of the two states.
#[test]
fn uncertain_commits_stop_every_view() {
    let (image, ctx) = fresh();
    let mut seen = [0; 2];
    for step in 0..5 {
        for edge in [Edge::Before, Edge::After] {
            let mut sim = Simulator::reopen(image.clone());
            session(&mut sim, &ctx, |sim, writer, ledger| {
                move_root(sim, writer, ledger, 518).unwrap();
                let mut sheets = Sheets::new(3, 1);
                let (mut plan, _) = plan_move(sim, writer, ledger, &mut sheets, 519).unwrap();
                sim.inject_at(sim.trace().len() + step, Fault::Io(edge))
                    .unwrap();
                let failed = ledger.commit(sim, writer, &mut plan, &[], CommitOrder::TwoFlush);
                assert!(matches!(
                    failed,
                    Err(PlanError::Write(WriteError::Io { .. }))
                ));
                assert!(writer.is_stopped());
                let trace = sim.trace().len();
                let mut page = [0; 4096];
                let stopped = View::new(sim, writer).anchor(&mut page);
                assert_eq!(stopped, Err(ViewError::Stopped));
                // The finished plan has no view, and no new one starts.
                assert_eq!(plan.view(sim, writer).err(), Some(PlanError::Closed));
                ledger.abort(plan);
                assert_eq!(
                    plan_move(sim, writer, ledger, &mut Sheets::new(3, 1), 520).err(),
                    Some(PlanError::View(ViewError::Stopped))
                );
                assert_eq!(sim.trace().len(), trace);
            })
            .unwrap();
            // The device cache is lost or kept in full.
            let lost = sim.into_durable();
            let n = reopen(&lost, &ctx).unwrap().0.classification.transactions;
            assert!((1..=2).contains(&n));
            seen[n - 1] += 1;
            verify(&lost, &ctx, n, &format!("step {step} {edge:?}"));
        }
    }
    assert!(seen[0] > 0 && seen[1] > 0, "{seen:?}");
}

/// Fail every device operation of a move and a checkpoint in turn. Reads
/// before the commit leave the plan abortable and the writer usable.
#[test]
fn every_operation_can_fail() {
    let (image, ctx) = fresh();
    let mut stages = [0; 3];
    for step in 0.. {
        let mut sim = Simulator::reopen(image.clone());
        let done = session(&mut sim, &ctx, |sim, writer, ledger| {
            let from = sim.trace().len();
            sim.inject_at(from + step, Fault::Io(Edge::Before)).unwrap();
            match move_root(sim, writer, ledger, 518) {
                Ok(_) => {}
                Err(PlanError::View(ViewError::Read { block, .. })) => {
                    assert_eq!(sim.trace().last(), Some(&Operation::Read(block)));
                    assert_eq!(mutations(&sim.trace()[from..]), 0);
                    assert!(!writer.is_stopped());
                    check(&sight(sim, writer, &ctx), 0);
                    assert_eq!(move_root(sim, writer, ledger, 518), Ok(518));
                    stages[0] += 1;
                    return false;
                }
                Err(PlanError::Write(WriteError::Io { .. })) => {
                    assert!(writer.is_stopped());
                    stages[1] += 1;
                    return false;
                }
                Err(e) => panic!("{e:?}"),
            }
            match writer.checkpoint(sim, Clean::Never) {
                Ok(_) => true,
                Err(WriteError::Io { .. }) => {
                    let mut page = [0; 4096];
                    assert_eq!(
                        View::new(sim, writer).anchor(&mut page),
                        Err(ViewError::Stopped)
                    );
                    stages[2] += 1;
                    false
                }
                Err(e) => panic!("{e:?}"),
            }
        });
        let (_, done) = done.unwrap();
        let end = sim.into_durable();
        let n = reopen(&end, &ctx).unwrap().0.classification.newest - 1;
        verify(&end, &ctx, n as usize, &format!("step {step}"));
        if done {
            break;
        }
    }
    println!(
        "FAULTS,reads={},commit={},checkpoint={}",
        stages[0], stages[1], stages[2]
    );
    // Anchor, root leaf, summary and bitmap; five and then eleven more.
    assert_eq!((stages[1], stages[0] >= 4), (5, true));
}

/// A device that another user stopped: pins need no read and still refuse.
#[test]
fn shared_failure_ends_cached_reads() {
    let (image, ctx) = fresh();
    let mut device = Shared {
        sim: Simulator::reopen(image),
        fails_from: usize::MAX,
    };
    session(&mut device, &ctx, |device, writer, ledger| {
        move_root(device, writer, ledger, 518).unwrap();
        let mut page = [0; 4096];
        let mut pages = [[0; 4096]];
        let anchor = View::new(device, writer).anchor(&mut page).unwrap();
        let root = inode_root(&anchor);
        let mut cursor = {
            let view = View::new(device, writer);
            Cursor::seek(&view, &root, 0, &mut pages).unwrap()
        };
        assert!(
            cursor
                .next(&mut View::new(device, writer))
                .unwrap()
                .is_some()
        );
        device.fails_from = device.sim.trace().len();
        let trace = device.sim.trace().len();
        let mut view = View::new(device, writer);
        assert_eq!(view.anchor(&mut page), Err(ViewError::Stopped));
        let stopped = TreeError::View(ViewError::Stopped);
        assert_eq!(lookup(&mut view, &root, 1, &mut page).err(), Some(stopped));
        assert_eq!(cursor.next(&mut view).err(), Some(stopped));
        let mut sheets = Sheets::new(3, 1);
        assert_eq!(
            plan_move(device, writer, ledger, &mut sheets, 519).err(),
            Some(PlanError::View(ViewError::Stopped))
        );
        assert_eq!(device.sim.trace().len(), trace);
    })
    .unwrap();
}

/// A cursor keeps its place only while its view stays the same.
#[test]
fn cursors_do_not_cross_views() {
    let (image, ctx) = fresh();
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        let mut page = [0; 4096];
        let root = inode_root(&View::new(sim, writer).anchor(&mut page).unwrap());
        let mut pages = [[0; 4096]];
        let mut cursor = Cursor::seek(&View::new(sim, writer), &root, 0, &mut pages).unwrap();
        // A plan's view is another view, even without a change.
        let mut sheets = Sheets::new(3, 1);
        let need = Need::images(3).with(Purpose::Ordinary, 1);
        let mut plan = ledger.begin(sim, writer, sheets.storage(), &need).unwrap();
        let mut planned = plan.view(sim, writer).unwrap();
        assert_eq!(cursor.next(&mut planned).err(), Some(TreeError::Stale));
        let mut own_pages = [[0; 4096]];
        let mut own = Cursor::seek(&planned, &root, 0, &mut own_pages).unwrap();
        ledger
            .allocate(sim, writer, &mut plan, &metadata(0, Purpose::Ordinary))
            .unwrap();
        let mut planned = plan.view(sim, writer).unwrap();
        assert_eq!(own.next(&mut planned).err(), Some(TreeError::Stale));
        ledger.abort(plan);

        move_root(sim, writer, ledger, 518).unwrap();
        let mut view = View::new(sim, writer);
        assert_eq!(cursor.next(&mut view).err(), Some(TreeError::Stale));
        let root = inode_root(&view.anchor(&mut page).unwrap());
        let mut pages = [[0; 4096]];
        let mut cursor = Cursor::seek(&view, &root, 0, &mut pages).unwrap();
        assert_eq!(cursor.next(&mut view).unwrap().unwrap().number, 1);
        // A checkpoint moves blocks and changes nothing.
        writer.checkpoint(sim, Clean::Never).unwrap();
        let mut view = View::new(sim, writer);
        assert_eq!(cursor.next(&mut view), Ok(None));
    })
    .unwrap();
}

/// A checkpoint that a plan needs is a separate step. The sealed plan
/// commits after it, and the trace shows both costs apart.
#[test]
fn full_ring_asks_for_a_checkpoint_first() {
    let (image, ctx) = fresh();
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        let mut block = 517;
        let mut commits = 0;
        // 4 of 508 ring blocks each, without the half-ring policy. A plan asks
        // for room for its most images, which is one more than a move needs.
        while writer.ring_used() + 5 <= 508 {
            block = 517 + (block - 517 + 1) % 60;
            assert_eq!(move_root(sim, writer, ledger, block), Ok(block));
            commits += 1;
        }
        assert_eq!((commits, writer.ring_used()), (126, 504));
        let from = sim.trace().len();
        let mut sheets = Sheets::new(4, 1);
        let refused = plan_move(sim, writer, ledger, &mut sheets, block + 1);
        assert_eq!(
            refused.err(),
            Some(PlanError::CheckpointRequired(Trigger::RingSpace))
        );
        assert_eq!(mutations(&sim.trace()[from..]), 0);
        let done = writer.checkpoint(sim, Clean::Never).unwrap();
        assert_eq!(done.transactions, 126);
        let from = sim.trace().len();
        move_root(sim, writer, ledger, block + 1).unwrap();
        assert_eq!(mutations(&sim.trace()[from..]), 5);
        assert_eq!(sight(sim, writer, &ctx).used, [block + 1]);
    })
    .unwrap();
}

/// Random moves with random checkpoints, cuts and reopens against one
/// number: the block of the root.
#[test]
fn random_moves() {
    const SEED: u64 = 0x2c1d;
    println!("SEED,random_moves,{SEED:#x}");
    let mut rng = Rng(SEED);
    let (mut image, ctx) = fresh();
    let mut root = 517;
    for _ in 0..20 {
        let mut sim = Simulator::reopen(image);
        let mut next = root;
        session(&mut sim, &ctx, |sim, writer, ledger| {
            for _ in 0..rng.below(12) {
                if rng.below(5) == 0 {
                    writer.checkpoint(sim, Clean::Never).unwrap();
                }
                let goal = 517 + rng.below(64);
                let got = move_root(sim, writer, ledger, goal).unwrap();
                let wrapped = if goal == 580 { 517 } else { goal + 1 };
                assert_eq!(got, if goal == next { wrapped } else { goal });
                next = got;
                assert_eq!(sight(sim, writer, &ctx).used, [next]);
            }
        })
        .unwrap();
        root = next;
        image = sim.into_durable();
    }
}

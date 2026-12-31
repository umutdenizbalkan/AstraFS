// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Power loss and device errors around real operations. The writes of each
//! barrier of a commit, a checkpoint and a recovery survive in many choices.
//! Recovery from the bytes alone must then give the whole state before the
//! operation or the whole state after it, and the latter once acknowledged.

use crate::{
    desk::Sheets,
    rig::{Coverage, History, Kind, Recorder, Rng, run, survivors},
    world::{ORDERS, Op, State, apply, fresh, name, on, open, recovered},
};
use astrafs_core::format2::{
    Context,
    alloc::{Need, PlanError},
    journal::writer::CommitOrder,
    names::NameError,
    namespace::Namespace,
    view::ViewError,
};
use astrafs_simulator::{Edge, Fault, Image, Simulator};

fn b(s: &str) -> Vec<u8> {
    s.as_bytes().to_vec()
}

/// Operations that prepare a group, then the one under test.
pub struct Case {
    pub what: &'static str,
    pub before: Vec<Op>,
    pub op: Op,
}

fn case(what: &'static str, before: Vec<Op>, op: Op) -> Case {
    Case { what, before, op }
}

pub fn cases() -> Vec<Case> {
    let long = |n: u64| {
        (0..n)
            .map(|i| Op::Create(1, name(i, 255)))
            .collect::<Vec<_>>()
    };
    // Files 2 to 21, so that directories 22 and 23 share no leaf with the root.
    let apart = |more: Vec<Op>| {
        let mut all = vec![Op::Mkdir(1, b("src"))];
        all.extend((0..20).map(|i| Op::Create(1, name(i, 60))));
        all.extend(more);
        all
    };
    let mut nearly = long(15);
    nearly.extend((0..8).map(|i| Op::Unlink(1, name(i, 255))));
    vec![
        case(
            "create with two root splits",
            long(14),
            Op::Create(1, name(14, 255)),
        ),
        case("mkdir", vec![Op::Mkdir(1, b("a"))], Op::Mkdir(2, b("b"))),
        case("hard link", long(2), Op::Link(2, 1, b("twin"))),
        case(
            "unlink with contraction and root collapse",
            nearly,
            Op::Unlink(1, name(14, 255)),
        ),
        case(
            "rename in one directory",
            long(4),
            Op::Rename(1, name(0, 255), 1, b("new"), false),
        ),
        case(
            "replacing move between directories",
            apart(vec![
                Op::Mkdir(1, b("dst")),
                Op::Mkdir(2, b("move")),
                Op::Create(24, b("marker")),
                Op::Mkdir(23, b("victim")),
            ]),
            Op::Rename(2, b("move"), 23, b("victim"), true),
        ),
        case(
            "last entry of a directory",
            vec![Op::Mkdir(1, b("d"))],
            Op::Rmdir(1, b("d")),
        ),
    ]
}

/// The group before a case, at rest and with a cold cache.
pub fn prepared(case: &Case, order: CommitOrder) -> (Image, Context) {
    let (image, ctx) = fresh(300, order);
    let ((), image) = on(&image, &ctx, order, |w| {
        for op in &case.before {
            w.run(op)
                .unwrap_or_else(|e| panic!("{}: {op:?}: {e:?}", case.what));
        }
        w.checkpoint();
    });
    (image, ctx)
}

fn add(a: &mut Coverage, b: &Coverage) {
    a.barriers += b.barriers;
    a.exhaustive += b.exhaustive;
    a.whole += b.whole;
    a.torn += b.torn;
    a.sampled += b.sampled;
}

/// Survive one case in one order: commit, checkpoint, and a recovery of the
/// committed state.
fn survive(case: &Case, order: CommitOrder, seed: u64) -> Coverage {
    let (start, ctx) = prepared(case, order);
    let mut device = Recorder::new(Simulator::reopen(start.clone()));
    let (steps, states) = open(&mut device, &ctx, order, |w| {
        let mut steps = vec![(Kind::Recovery, 0..w.device.log.len())];
        let mut states = vec![w.state()];
        let from = w.device.log.len();
        w.run(&case.op).unwrap();
        steps.push((Kind::Commit(1), from..w.device.log.len()));
        states.push(w.state());
        let from = w.device.log.len();
        w.checkpoint();
        steps.push((Kind::Checkpoint, from..w.device.log.len()));
        (steps, states)
    });
    let history = History {
        start,
        log: device.log,
        steps,
        finished: device.sim.into_durable(),
    };
    let mut rng = Rng(seed);
    let mut again = None;
    let mut total = survivors(&history, 0, 256, rng.next() | 1, |survivor| {
        let (state, _) = recovered(&survivor.image, &ctx);
        assert!(
            state == states[survivor.expect],
            "{}: {}",
            case.what,
            survivor.label
        );
        // The first image with the new state and no checkpoint yet.
        if survivor.expect == 1 && again.is_none() {
            again = Some(survivor.image);
        }
    });
    // Power fails again while a recovery replays the operation.
    let history = run(&again.unwrap(), &ctx, &[]);
    let coverage = survivors(&history, 1, 256, rng.next() | 1, |survivor| {
        let (state, _) = recovered(&survivor.image, &ctx);
        assert!(state == states[1], "{}: {}", case.what, survivor.label);
    });
    add(&mut total, &coverage);
    total
}

fn survive_all(order: CommitOrder, seed: u64) {
    for case in cases() {
        let c = survive(&case, order, seed);
        println!(
            "CRASH,{},{order:?},seed={seed:#x},barriers={},with every subset={},\
             subsets={},torn={},random={}",
            case.what, c.barriers, c.exhaustive, c.whole, c.torn, c.sampled
        );
    }
}

#[test]
fn power_loss_two_flush() {
    survive_all(ORDERS[0], 0x3c51);
}

#[test]
fn power_loss_data_check() {
    survive_all(ORDERS[1], 0x3c52);
}

/// Every device operation of every case fails once: before a commit starts,
/// inside it, or in the checkpoint after it.
#[test]
fn every_device_error() {
    for order in ORDERS {
        for case in cases() {
            let (image, ctx) = prepared(&case, order);
            // One run without a fault for the states and the trace.
            let mut sim = Simulator::reopen(image.clone());
            let (first, commit, end, states) = open(&mut sim, &ctx, order, |w| {
                let first = w.device.trace().len();
                w.run(&case.op).unwrap();
                let commit = w.device.trace().len();
                w.checkpoint();
                let end = w.device.trace().len();
                (first, commit, end, w.state())
            });
            let old = recovered(&image, &ctx).0;
            let states = [old, states];
            let (mut before, mut inside, mut after) = (0, 0, 0);
            for at in first..end {
                for edge in [Edge::Before, Edge::After] {
                    let (stage, cut) = one_error(&case, &image, &ctx, order, at, edge, &states);
                    match stage {
                        0 => before += 1,
                        1 => inside += 1,
                        _ => after += 1,
                    }
                    let (state, _) = recovered(&cut, &ctx);
                    // Unacknowledged, the operation may have happened whole.
                    let allowed = match stage {
                        0 | 2 => state == states[1],
                        _ => states.contains(&state),
                    };
                    assert!(allowed, "{}: {at} {edge:?}", case.what);
                }
            }
            assert!(before >= 2 * 2 && inside > 0 && after > 0);
            println!(
                "ERRORS,{},{order:?},operations={}..{commit}..{end},before the commit={before},\
                 in the commit={inside},in the checkpoint={after}",
                case.what, first
            );
        }
    }
}

/// Returns 0 if the plan failed with nothing issued, and the operation went
/// through afterwards. 1 for a failed commit and 2 for a failed checkpoint.
fn one_error(
    case: &Case,
    image: &Image,
    ctx: &Context,
    order: CommitOrder,
    at: usize,
    edge: Edge,
    states: &[State; 2],
) -> (u8, Image) {
    let mut sim = Simulator::reopen(image.clone());
    sim.inject_at(at, Fault::Io(edge)).unwrap();
    let stage = open(&mut sim, ctx, order, |w| {
        let clock = w.clock;
        match w.run(&case.op) {
            Err(NameError::View(ViewError::Read { .. })) => {
                assert!(!w.writer.is_stopped(), "a failed read judges nothing");
                assert!(w.state() == states[0]);
                w.clock = clock;
                w.run(&case.op).unwrap();
                assert!(w.state() == states[1]);
                0
            }
            Err(error) => {
                assert!(matches!(error, NameError::Plan(_)), "{error:?}");
                assert!(w.writer.is_stopped());
                let next = w.run(&Op::Create(1, b("later")));
                assert_eq!(next, Err(NameError::View(ViewError::Stopped)));
                1
            }
            Ok(_) => {
                let clean = astrafs_core::format2::journal::writer::Clean::Never;
                assert!(w.writer.checkpoint(w.device, clean).is_err());
                assert!(w.writer.is_stopped());
                2
            }
        }
    });
    (stage, sim.into_durable())
}

/// The cache is lost in part when a flush of the commit fails.
#[test]
fn failed_flushes_lose_part_of_the_cache() {
    const SEED: u64 = 0x3c53;
    let mut rng = Rng(SEED);
    let mut tried = 0;
    for order in ORDERS {
        for case in cases() {
            let (image, ctx) = prepared(&case, order);
            let mut sim = Simulator::reopen(image.clone());
            let (flushes, homes, new) = open(&mut sim, &ctx, order, |w| {
                let from = w.device.trace().len();
                w.run(&case.op).unwrap();
                let trace = &w.device.trace()[from..];
                let mut homes: Vec<_> = trace
                    .iter()
                    .filter_map(|op| match op {
                        astrafs_simulator::Operation::Write(b) => Some(*b),
                        _ => None,
                    })
                    .collect();
                homes.sort_unstable();
                homes.dedup();
                let flushes: Vec<_> = (from..)
                    .zip(trace)
                    .filter(|(_, op)| matches!(op, astrafs_simulator::Operation::Flush))
                    .map(|(i, _)| i)
                    .collect();
                (flushes, homes, w.state())
            });
            let old = recovered(&image, &ctx).0;
            for flush in flushes {
                for _ in 0..12 {
                    let kept: Vec<_> = homes.iter().map(|b| (*b, rng.next() as u8)).collect();
                    let mut sim = Simulator::reopen(image.clone());
                    sim.inject_flush_failure_at(flush, &kept).unwrap();
                    open(&mut sim, &ctx, order, |w| {
                        assert!(w.run(&case.op).is_err());
                        assert!(w.writer.is_stopped());
                    });
                    let (state, _) = recovered(&sim.into_durable(), &ctx);
                    assert!(state == old || state == new, "{}", case.what);
                    tried += 1;
                }
            }
        }
    }
    println!("FLUSH FAILURES,seed={SEED:#x},random subsets={tried}");
}

/// An operation that fails after its first change spoils its plan: no commit
/// and no further operation. One that fails before leaves the plan with the
/// operations before it.
#[test]
fn a_half_done_operation_cannot_be_committed() {
    let (mut kept, mut spoiled) = (0, 0);
    for case in cases() {
        let (image, ctx) = prepared(&case, ORDERS[0]);
        let first = Op::Mkdir(1, b("first"));
        for at in 0.. {
            let mut sim = Simulator::reopen(image.clone());
            let mut sheets = Sheets::new(250, 64);
            let done = open(&mut sim, &ctx, ORDERS[0], |w| {
                let writer = &mut *w.writer;
                let need = Need::default();
                let begun = w.ledger.begin(w.device, writer, sheets.storage(), &need);
                let mut plan = begun.unwrap();
                let mut ns = Namespace {
                    device: &mut *w.device,
                    writer,
                    ledger: &mut *w.ledger,
                    work: &mut *w.work,
                    is_open: &|_| false,
                    counts: Default::default(),
                };
                apply(&mut ns, &mut plan, &first, 5).unwrap();
                let from = ns.device.trace().len();
                ns.device
                    .inject_at(from + at, Fault::Io(Edge::Before))
                    .unwrap();
                match apply(&mut ns, &mut plan, &case.op, 5) {
                    Ok(_) => {
                        w.ledger.abort(plan);
                        return true;
                    }
                    Err(NameError::View(ViewError::Read { .. })) => {}
                    Err(error) => panic!("{error:?}"),
                }
                let next = apply(&mut ns, &mut plan, &Op::Create(1, b("next")), 5);
                let commit = w.ledger.commit(w.device, writer, &mut plan, &[], ORDERS[0]);
                w.ledger.abort(plan);
                let state = w.state();
                if next.is_ok() {
                    commit.unwrap();
                    assert!(state.find(1, b"first").is_some() && state.find(1, b"next").is_some());
                    kept += 1;
                } else {
                    assert_eq!(next, Err(NameError::Plan(PlanError::Unfinished)));
                    assert_eq!(commit, Err(PlanError::Unfinished));
                    assert!(state.find(1, b"first").is_none());
                    // The group itself is fine.
                    w.run(&case.op).unwrap();
                    spoiled += 1;
                }
                w.state();
                false
            });
            recovered(&sim.into_durable(), &ctx);
            if done {
                break;
            }
        }
    }
    println!("HALF DONE,plans kept={kept},plans spoiled={spoiled}");
    assert!(kept > 0 && spoiled > 0);
}

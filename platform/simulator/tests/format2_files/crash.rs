// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Power loss, device errors and failed flushes around file operations. The
//! checker compares the bytes of every block, so a state counts as the old or
//! the new one only with all file contents.

use crate::{
    bench::{Bench, DATA_CHECK, DIGESTS, MODES, Mode, started, with, with_device},
    desk::session,
    generated::bytes,
    model::{BLOCK, FileOp, Model},
    rig::{Coverage, Event, History, Kind, Recorder, Rng, poke, run, survivors},
    world::{State, recovered},
};
use astrafs_core::{
    BlockDevice,
    format2::{
        Context,
        alloc::PlanError,
        journal::writer::Clean,
        names::NameError,
        query::{FileError, OpenFile},
        view::ViewError,
    },
};
use astrafs_simulator::{Edge, Fault, Image, Operation, Simulator};

pub struct Case {
    pub what: &'static str,
    before: Vec<FileOp>,
    /// Each one is a transaction, with no checkpoint in between.
    pub ops: Vec<FileOp>,
}

fn write(at: u64, seed: u64, length: usize) -> FileOp {
    FileOp::Write(at, bytes(&mut Rng(seed), length))
}

pub fn cases() -> Vec<Case> {
    let blocks = |n: usize| n * 4096;
    // Items of one block each with holes between them.
    let holed = |n: u64| {
        (0..n)
            .map(|i| write(2 * i * BLOCK, i + 1, 4096))
            .collect::<Vec<_>>()
    };
    vec![
        Case {
            what: "inline to tree by copy-on-write, and back",
            before: vec![write(0, 1, blocks(9))],
            ops: vec![write(4 * BLOCK, 2, 4096), FileOp::Truncate(2 * BLOCK + 9)],
        },
        Case {
            what: "unaligned write into unwritten blocks, twice",
            before: vec![FileOp::Preallocate(0, 12 * BLOCK, false)],
            ops: vec![write(3 * BLOCK + 50, 3, 9000), write(5 * BLOCK, 4, 5000)],
        },
        Case {
            what: "write over all three states",
            before: vec![
                write(0, 5, blocks(4)),
                FileOp::Preallocate(8 * BLOCK, 4 * BLOCK, false),
            ],
            ops: vec![write(2 * BLOCK + 1, 6, blocks(8))],
        },
        Case {
            what: "punch, then reuse in the hole",
            before: vec![write(0, 7, blocks(12))],
            ops: vec![
                FileOp::Punch(BLOCK + 100, 7 * BLOCK),
                write(3 * BLOCK, 8, 4096),
            ],
        },
        Case {
            what: "zero, then grow over a partial tail",
            before: vec![write(0, 9, blocks(6) + 700)],
            ops: vec![
                FileOp::Zero(BLOCK, 3 * BLOCK, true),
                FileOp::Truncate(6 * BLOCK + 300),
                FileOp::Truncate(9 * BLOCK),
            ],
        },
        Case {
            what: "leaf split by copy-on-write",
            before: holed(90),
            ops: vec![write(BLOCK, 10, 4096), write(3 * BLOCK, 11, 4096)],
        },
        Case {
            what: "truncate of a tree with several leaves",
            before: holed(180),
            ops: vec![FileOp::Truncate(5 * BLOCK)],
        },
    ]
}

/// The group before a case, at rest and with a cold cache.
pub fn prepared(case: &Case, mode: Mode) -> (Image, Context) {
    let (image, ctx) = started(700, mode, 1);
    let ((), image) = with(&image, &ctx, mode, |b| {
        b.batch_all(2, &case.before);
        b.w.checkpoint();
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

/// Commits without a checkpoint, the checkpoint, and a recovery of the last
/// commit, with a power loss at each barrier.
fn survive(case: &Case, mode: Mode, seed: u64) -> Coverage {
    let (start, ctx) = prepared(case, mode);
    let mut device = Recorder::new(Simulator::reopen(start.clone()));
    let (steps, states) = with_device(&mut device, &ctx, mode, |b| {
        let mut steps = vec![(Kind::Recovery, 0..b.w.device.log.len())];
        let mut states = vec![b.w.state()];
        for (n, op) in (1..).zip(&case.ops) {
            let from = b.w.device.log.len();
            assert_eq!(b.run(2, op).unwrap(), 1);
            steps.push((Kind::Commit(n), from..b.w.device.log.len()));
            states.push(b.w.state());
        }
        let from = b.w.device.log.len();
        b.w.checkpoint();
        steps.push((Kind::Checkpoint, from..b.w.device.log.len()));
        (steps, states)
    });
    let history = History {
        start,
        log: device.log,
        steps,
        finished: device.sim.into_durable(),
    };
    let last = case.ops.len();
    let mut rng = Rng(seed);
    let mut again = None;
    let mut total = survivors(&history, 0, 128, rng.next() | 1, |survivor| {
        let (state, _) = recovered(&survivor.image, &ctx);
        assert!(
            state == states[survivor.expect],
            "{}: {}",
            case.what,
            survivor.label
        );
        if survivor.expect == last && again.is_none() {
            again = Some(survivor.image);
        }
    });
    // Power fails again while a recovery replays them, and the recovery after
    // that one finds the same.
    let history = run(&again.unwrap(), &ctx, &[]);
    let coverage = survivors(&history, last, 128, rng.next() | 1, |survivor| {
        let (state, image) = recovered(&survivor.image, &ctx);
        assert!(state == states[last], "{}: {}", case.what, survivor.label);
        assert!(recovered(&image, &ctx).0 == state);
    });
    add(&mut total, &coverage);
    total
}

fn survive_all(mode: Mode, seed: u64) {
    for case in cases() {
        let c = survive(&case, mode, seed);
        println!(
            "CRASH,{},{mode:?},seed={seed:#x},barriers={},with every subset={},\
             subsets={},torn={},random={}",
            case.what, c.barriers, c.exhaustive, c.whole, c.torn, c.sampled
        );
    }
}

#[test]
fn power_loss_plain() {
    survive_all(MODES[0], 0x3c21);
}

#[test]
fn power_loss_digests() {
    survive_all(MODES[1], 0x3c22);
}

#[test]
fn power_loss_data_check() {
    survive_all(MODES[2], 0x3c23);
}

/// The first operation of a case fails once at each device operation: while it
/// is planned, in its commit, or in the checkpoint after it.
fn device_errors(mode: Mode) {
    for case in cases() {
        let op = &case.ops[0];
        let (image, ctx) = prepared(&case, mode);
        let mut sim = Simulator::reopen(image.clone());
        let (first, commit, end, new) = with_device(&mut sim, &ctx, mode, |b| {
            let first = b.w.device.trace().len();
            b.run(2, op).unwrap();
            let commit = b.w.device.trace().len();
            b.w.checkpoint();
            (first, commit, b.w.device.trace().len(), b.w.state())
        });
        let states = [recovered(&image, &ctx).0, new];
        let (model, _) = with(&image, &ctx, mode, |b| {
            b.learn(2);
            b.models[&2].clone()
        });
        let mut stages = [0; 4];
        for at in first..end {
            for edge in [Edge::Before, Edge::After] {
                let mut sim = Simulator::reopen(image.clone());
                sim.inject_at(at, Fault::Io(edge)).unwrap();
                let (stage, end) =
                    with_device(&mut sim, &ctx, mode, |b| one_error(b, op, &states, &model));
                stages[stage] += 1;
                let (state, _) = recovered(&sim.into_durable(), &ctx);
                let allowed = match stage {
                    1 => states.contains(&state),
                    _ => Some(&state) == end.as_ref(),
                };
                assert!(allowed, "{}: {at} {edge:?}", case.what);
            }
        }
        assert!(stages[..3].iter().all(|n| *n > 0));
        println!(
            "ERRORS,{},{mode:?},operations={first}..{commit}..{end},before the commit={},\
             after a part={},in the commit={},in the checkpoint={}",
            case.what, stages[0], stages[3], stages[1], stages[2]
        );
    }
}

/// 0 if the plan failed and a second try went through, 1 for a failed commit, 2
/// for a failed checkpoint and 3 if the chunk ended early and the rest
/// followed. With the acknowledged state in the end.
fn one_error(
    b: &mut Bench<'_, '_, '_, '_, Simulator>,
    op: &FileOp,
    states: &[State; 2],
    model: &Model,
) -> (usize, Option<State>) {
    b.models.insert(2, model.clone());
    let clock = b.w.clock;
    match b.chunk(2, op) {
        Err(
            FileError::Unread { .. } | FileError::Inode(NameError::View(ViewError::Read { .. })),
        ) => {
            assert!(!b.w.writer.is_stopped(), "a failed read judges nothing");
            assert!(b.w.state() == states[0]);
            b.w.clock = clock;
            b.chunk(2, op).unwrap();
            assert!(b.w.state() == states[1]);
            (0, Some(states[1].clone()))
        }
        Err(error) => {
            assert!(
                matches!(error, FileError::Inode(NameError::Plan(_))),
                "{error:?}"
            );
            assert!(b.w.writer.is_stopped());
            let stopped = Err(FileError::Inode(NameError::View(ViewError::Stopped)));
            assert_eq!(b.chunk(2, op), stopped);
            (1, None)
        }
        Ok(done) if done < op.length() => {
            let state = b.check(&states[0]);
            assert!(state != states[1]);
            b.checked(2, &op.after(done));
            (3, Some(b.w.state()))
        }
        Ok(_) => {
            assert!(b.w.writer.checkpoint(b.w.device, Clean::Never).is_err());
            assert!(b.w.writer.is_stopped());
            (2, Some(states[1].clone()))
        }
    }
}

#[test]
fn every_device_error_plain() {
    device_errors(MODES[0]);
}

#[test]
fn every_device_error_digests() {
    device_errors(MODES[1]);
}

#[test]
fn every_device_error_data_check() {
    device_errors(MODES[2]);
}

/// The durable images of a log after each flush.
fn after_flushes(start: &Image, log: &[Event]) -> Vec<Image> {
    let mut sim = Simulator::reopen(start.clone());
    let mut images = vec![start.clone()];
    for event in log {
        match event {
            Event::Read => {}
            Event::Write(block, bytes) => sim.write(*block, bytes).unwrap(),
            Event::Flush => {
                sim.flush().unwrap();
                let image = sim.into_durable();
                images.push(image.clone());
                sim = Simulator::reopen(image);
            }
        }
    }
    images
}

/// How the block came to be that is lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Lost {
    Overwrite,
    Conversion,
    /// A few bytes in the middle of an old block.
    Short,
    /// An overwrite in a block that held data of another file.
    Reused,
}

/// A new file block loses its contents after the commit that wrote it. The
/// data-check order discards that transaction while it is the newest and not
/// covered by a durable floor. With a successor or a floor it is installed, and
/// so it always is in the other order. Then the block fails alone, and a new
/// write of it makes the file whole.
#[test]
fn a_lost_file_block_follows_the_decision_table() {
    let mut seen = std::collections::BTreeMap::new();
    for mode in [DIGESTS, DATA_CHECK] {
        for lost in [Lost::Overwrite, Lost::Conversion, Lost::Short, Lost::Reused] {
            let (image, ctx) = started(300, mode, 2);
            let base = if lost == Lost::Conversion {
                FileOp::Preallocate(0, 12 * BLOCK, false)
            } else {
                write(0, 1, 12 * 4096)
            };
            let (former, image) = with(&image, &ctx, mode, |b| {
                b.run(2, &base).unwrap();
                // Physical blocks and allocation generations of the other file.
                let mut former = std::collections::BTreeMap::new();
                if lost == Lost::Reused {
                    // The other file takes what it may have and gives it back.
                    let free = 300 - b.w.state().used.len() as u64 - 220;
                    b.run(3, &write(0, 9, free as usize * 4096)).unwrap();
                    let state = b.w.state();
                    let cells = state.files[&3].cells.values();
                    let written = cells.filter(|c| c.written != 0);
                    former.extend(written.map(|c| (c.physical, c.allocated)));
                    assert_eq!(former.len() as u64, free);
                    b.run(3, &FileOp::Truncate(0)).unwrap();
                    let state = b.w.state();
                    assert!(state.files[&3].cells.is_empty());
                    assert!(former.keys().all(|b| !state.used.contains(b)));
                }
                b.w.checkpoint();
                former
            });
            let new = match lost {
                Lost::Short => write(4 * BLOCK + 1_000, 2, 100),
                _ => write(3 * BLOCK, 2, 3 * 4096),
            };
            for followed in [false, true] {
                let mut device = Recorder::new(Simulator::reopen(image.clone()));
                let (states, model, from) = with_device(&mut device, &ctx, mode, |b| {
                    b.learn(2);
                    let mut states = vec![b.w.state()];
                    b.checked(2, &new);
                    states.push(b.w.state());
                    if followed {
                        b.checked(2, &write(9 * BLOCK, 3, 4096));
                        states.push(b.w.state());
                    }
                    let from = b.w.device.log.len();
                    b.w.checkpoint();
                    (states, b.models[&2].clone(), from)
                });
                let bad = states[1].files[&2].cells[&4].physical;
                assert_ne!(
                    states[0].files[&2].cells.get(&4),
                    states[1].files[&2].cells.get(&4)
                );
                if lost == Lost::Reused {
                    // It was data of inode 3, then free, and has a new allocation now.
                    let before = former.get(&bad);
                    let before = *before.unwrap_or_else(|| panic!("{bad} was not in inode 3"));
                    assert!(!states[0].used.contains(&bad));
                    let cell = &states[1].files[&2].cells[&4];
                    assert!(cell.allocated > before, "{} {before}", cell.allocated);
                    assert_eq!(cell.allocated, cell.written);
                    assert!(states[1].files[&3].cells.is_empty());
                }
                let committed = after_flushes(&image, &device.log[..from]).pop().unwrap();
                let mut installed = false;
                for crashed in after_flushes(&committed, &device.log[from..]) {
                    let broken = poke(&crashed, bad, |b| b[77] ^= 4);
                    let mut sim = Simulator::reopen(broken);
                    let (class, ()) = session(&mut sim, &ctx, |_, _, _| ()).unwrap();
                    let end = sim.into_durable();
                    let what = (mode.order, lost, followed, class.discarded.is_some());
                    *seen.entry(format!("{what:?}")).or_insert(0) += 1;
                    if class.discarded.is_some() {
                        assert!(mode == DATA_CHECK && !followed);
                        assert!(!installed, "a durable floor allows no discard");
                        assert!(recovered(&end, &ctx).0 == states[0]);
                        continue;
                    }
                    installed = true;
                    let last = states.last().unwrap();
                    with(&end, &ctx, mode, |b| {
                        b.models.insert(2, model.clone());
                        let error = b.read(2, 4 * BLOCK, 9).unwrap_err();
                        let damaged = FileError::Damaged {
                            inode: 2,
                            logical: 4,
                            physical: bad,
                        };
                        assert_eq!(error, damaged);
                        for (at, n) in [(0, 4), (5, 7)] {
                            let bytes = b.read(2, at * BLOCK, n * 4096).unwrap();
                            assert!(bytes == model.bytes(at * BLOCK, n * 4096));
                        }
                        assert!(!b.w.writer.is_stopped());
                        b.chunk(2, &write(4 * BLOCK, 5, 4096)).unwrap();
                        b.check(last);
                    });
                }
                assert!(installed);
            }
        }
    }
    println!("DECISION,(order, lost block, followed, discarded)={seen:?}");
    // Each kind with a discard, and without one in both orders.
    assert_eq!(seen.len(), 4 * 5);
}

/// Part of the cache is lost when a flush of the commit fails.
#[test]
fn failed_flushes_lose_part_of_the_cache() {
    const SEED: u64 = 0x3c24;
    let mut rng = Rng(SEED);
    let mut tried = 0;
    for mode in MODES {
        for case in cases() {
            let op = &case.ops[0];
            let (image, ctx) = prepared(&case, mode);
            let mut sim = Simulator::reopen(image.clone());
            let (flushes, mut homes, new) = with_device(&mut sim, &ctx, mode, |b| {
                let from = b.w.device.trace().len();
                b.run(2, op).unwrap();
                let trace = &b.w.device.trace()[from..];
                let homes: Vec<_> = trace
                    .iter()
                    .filter_map(|op| match op {
                        Operation::Write(b) => Some(*b),
                        _ => None,
                    })
                    .collect();
                let flushes: Vec<_> = (from..)
                    .zip(trace)
                    .filter(|(_, op)| matches!(op, Operation::Flush))
                    .map(|(i, _)| i)
                    .collect();
                (flushes, homes, b.w.state())
            });
            homes.sort_unstable();
            homes.dedup();
            let old = recovered(&image, &ctx).0;
            for flush in flushes {
                for _ in 0..12 {
                    let kept: Vec<_> = homes.iter().map(|b| (*b, rng.next() as u8)).collect();
                    let mut sim = Simulator::reopen(image.clone());
                    sim.inject_flush_failure_at(flush, &kept).unwrap();
                    with_device(&mut sim, &ctx, mode, |b| {
                        assert!(b.chunk(2, op).is_err());
                        assert!(b.w.writer.is_stopped());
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

/// A read that fails between two changes of an operation leaves a plan that can
/// only be dropped. One before the first change leaves the plan as it was. The
/// file in a kept plan holds a whole number of steps.
#[test]
fn a_half_done_chunk_cannot_be_committed() {
    let (mut kept, mut spoiled) = (0, 0);
    for mode in MODES {
        for case in cases() {
            let (image, ctx) = prepared(&case, mode);
            let op = &case.ops[0];
            for skip in 0.. {
                let mut sim = Simulator::reopen(image.clone());
                let end = with_device(&mut sim, &ctx, mode, |b| {
                    b.learn(2);
                    let before = b.w.state();
                    let model = b.models[&2].clone();
                    let mut outcome = None;
                    let result = b.plan(|files, plan, open| {
                        let new = || OpenFile::new(crate::bench::id(2));
                        let file = open.entry(2).or_insert_with(new);
                        let from = files.device.trace().len();
                        let fault = Fault::Io(Edge::Before);
                        files.device.inject_at(from + skip, fault).unwrap();
                        let first = crate::bench::step(files, plan, file, op, 7);
                        let hit = files.device.trace().len() > from + skip;
                        if !hit {
                            outcome = None;
                            return Err(FileError::NotRegular);
                        }
                        let mut model = model.clone();
                        let done = *first.as_ref().unwrap_or(&0);
                        if first.is_ok() {
                            model.apply(op, done, plan.sequence());
                        }
                        // The plan answers with what it has, or not at all.
                        let more = FileOp::Write(300 * BLOCK, vec![7; 10]);
                        let next = crate::bench::step(files, plan, file, &more, 7);
                        if next.is_ok() {
                            model.apply(&more, 10, plan.sequence());
                        }
                        outcome = Some((first, next, model));
                        Ok(())
                    });
                    let Some((first, next, model)) = outcome else {
                        return true;
                    };
                    if next.is_ok() {
                        result.unwrap();
                        b.models.insert(2, model);
                        kept += 1;
                    } else {
                        let unfinished = FileError::Inode(NameError::Plan(PlanError::Unfinished));
                        assert!(first.is_err());
                        assert_eq!(next, Err(unfinished));
                        assert_eq!(result, Err(unfinished));
                        assert!(!b.w.writer.is_stopped());
                        spoiled += 1;
                    }
                    b.check(&before);
                    false
                });
                recovered(&sim.into_durable(), &ctx);
                if end {
                    break;
                }
            }
        }
    }
    println!("HALF DONE,plans kept={kept},plans spoiled={spoiled}");
    assert!(kept > 0 && spoiled > 0);
}

/// Bench helpers of this module.
impl<D: BlockDevice> Bench<'_, '_, '_, '_, D>
where
    D::Error: core::fmt::Debug + PartialEq,
{
    fn batch_all(&mut self, number: u64, ops: &[FileOp]) {
        // Each write into a hole takes an entry in the ledger's table.
        ops.chunks(40).for_each(|ops| self.batch(number, ops));
    }
}

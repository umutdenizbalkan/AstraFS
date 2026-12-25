// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Power loss, device errors and failed flushes in every transaction of the life of
//! an orphan. All that a restart finds must also come to an end from there.

use crate::{
    bench::{MODES, Mode, started},
    desk::Sheets,
    lab::{Lab, lab, lab_on, restart_and_finish, unlink},
    model::{BLOCK, FileOp},
    rig::{Coverage, History, Kind, Recorder, Rng, run, survivors},
    world::{Op, State, name, recovered},
};
use astrafs_core::{
    BlockDevice,
    format2::{
        Context, journal::writer::Clean, names::NameError, query::FileError, reclaim::Reclaimed,
        view::ViewError,
    },
};
use astrafs_simulator::{Edge, Fault, Image, Operation, Simulator};

#[derive(Clone, Debug)]
enum Act {
    Name(Op),
    Open(u64),
    Close(u64),
    File(u64, FileOp),
    /// One step of the worker, which must do something.
    Reclaim,
    Checkpoint,
}
use Act::{Checkpoint, Close, File, Name, Open, Reclaim};

struct Case {
    what: &'static str,
    image: Image,
    ctx: Context,
    /// Slots for released extents, which make the steps short.
    slots: usize,
    acts: Vec<Act>,
}

fn cases(mode: Mode) -> Vec<Case> {
    let write = |n, at: u64, fill, blocks: usize| {
        File(n, FileOp::Write(at * BLOCK, vec![fill; blocks * 4096]))
    };
    // Two files with some items each.
    let two = || {
        let (image, ctx) = started(600, mode, 2);
        let ((), image) = lab(&image, &ctx, mode, |l| {
            for n in [2, 3] {
                l.open(n);
                let all: Vec<_> = (0..9)
                    .map(|i| FileOp::Write(2 * i * BLOCK, vec![n as u8; 4096]))
                    .collect();
                l.batch(n, &all);
            }
            l.b.w.checkpoint();
        });
        (image, ctx)
    };
    let (image, ctx) = two();
    let mut all = vec![
        Case {
            what: "the first record, use without a name, last close",
            image: image.clone(),
            ctx,
            slots: 128,
            acts: vec![
                Open(2),
                Name(unlink("file0")),
                write(2, 5, 9, 2),
                Close(2),
                Reclaim,
            ],
        },
        Case {
            what: "rename over a file in use, and over one that is not",
            image,
            ctx,
            slots: 128,
            acts: vec![
                Open(3),
                Name(Op::Rename(1, b"file0".to_vec(), 1, b"file1".to_vec(), true)),
                Name(Op::Create(1, b"file0".to_vec())),
                Name(Op::Rename(1, b"file0".to_vec(), 1, b"file1".to_vec(), true)),
                Close(3),
                Reclaim,
                Reclaim,
            ],
        },
    ];
    // Long truncates, which end in each of the ways.
    let (image, ctx) = crate::lab::fragmented(mode, 10, 8);
    let cut = || File(2, FileOp::Truncate(5 * BLOCK + 99));
    let long = |what, acts| Case {
        what,
        image: image.clone(),
        ctx,
        slots: 22,
        acts,
    };
    all.push(long(
        "a long truncate, then a longer file",
        vec![
            Open(2),
            cut(),
            write(2, 2, 7, 1),
            Reclaim,
            Reclaim,
            Reclaim,
            Reclaim,
            File(2, FileOp::Truncate(40 * BLOCK)),
        ],
    ));
    all.push(long(
        "a long truncate that loses its name in between",
        vec![
            Open(2),
            cut(),
            Reclaim,
            Name(unlink("file0")),
            Reclaim,
            Close(2),
            Reclaim,
            Reclaim,
        ],
    ));
    all.push(long(
        "a long removal with a checkpoint in between",
        vec![
            Name(unlink("file0")),
            Reclaim,
            Checkpoint,
            Reclaim,
            Reclaim,
            Reclaim,
            Reclaim,
        ],
    ));
    // A second leaf of records, and back.
    let (image, ctx) = started(900, mode, 0);
    let ((), image) = lab(&image, &ctx, mode, |l| {
        for i in 0..126 {
            l.b.w.make(Op::Create(1, name(i, 9)));
        }
        l.b.w.checkpoint();
    });
    let mut acts = Vec::new();
    for i in 0..126 {
        acts.extend([Open(i + 2), Name(Op::Unlink(1, name(i, 9)))]);
    }
    acts.extend([Checkpoint, Close(127), Close(3), Close(90)]);
    acts.extend([Reclaim, Reclaim, Reclaim]);
    all.push(Case {
        what: "a second leaf of records",
        image,
        ctx,
        slots: 128,
        acts,
    });
    all
}

impl Case {
    /// The acts before this one only make the start.
    fn first(&self) -> usize {
        self.acts.len().saturating_sub(10)
    }
}

fn act<D: BlockDevice>(
    l: &mut Lab<'_, '_, '_, '_, '_, '_, D>,
    act: &Act,
) -> Result<(), FileError<D::Error>>
where
    D::Error: core::fmt::Debug + PartialEq,
{
    match act {
        Name(op) => {
            // A name can also go together with its inode.
            l.name(op)?;
        }
        Open(n) => {
            l.try_open(*n)?;
            if !l.b.models.contains_key(n) {
                l.b.learn(*n);
            }
        }
        Close(n) => {
            l.close(*n);
        }
        File(n, op) => {
            l.chunk(*n, op)?;
        }
        Reclaim => loop {
            match l.reclaim()? {
                Reclaimed::Passed => {}
                Reclaimed::Idle => panic!("nothing to do"),
                _ => break,
            }
        },
        Checkpoint => {
            l.b.w.checkpoint();
        }
    }
    Ok(())
}

/// What a user sees of a state: names, sizes and contents, not what waits.
fn visible(state: &State) -> impl PartialEq + core::fmt::Debug {
    let linked = state.inodes.iter().filter(|(_, r)| r.links != 0);
    let files: Vec<_> = linked
        .map(|(n, r)| {
            let end = state.pending(*n).unwrap_or(u64::MAX);
            let cells = state.files.get(n).into_iter().flat_map(|f| &f.cells);
            let cells: Vec<_> = cells
                .filter(|(at, _)| **at < end)
                .map(|(at, c)| (*at, c.physical, c.written))
                .collect();
            (*n, r.links, r.size, cells)
        })
        .collect();
    let names: Vec<_> = state.names[&1].values().map(|e| e.name.clone()).collect();
    (names, files)
}

/// The end of a state after a restart: all work is done and nothing visible is lost.
fn converges(image: &Image, ctx: &Context, mode: Mode, state: &State) {
    let (end, steps, _) = restart_and_finish(image, ctx, mode);
    assert!(visible(&end) == visible(state));
    assert_eq!(steps == 0, state.orphans.is_empty());
    assert!(end.inodes.values().all(|r| r.links != 0));
}

fn add(a: &mut Coverage, b: &Coverage) {
    a.barriers += b.barriers;
    a.exhaustive += b.exhaustive;
    a.whole += b.whole;
    a.torn += b.torn;
    a.sampled += b.sampled;
}

fn survive(case: &Case, mode: Mode, seed: u64) -> Coverage {
    let ctx = case.ctx;
    let start = case.first();
    let mut device = Recorder::new(Simulator::reopen(case.image.clone()));
    let (steps, states, from) = lab_on(&mut device, &ctx, mode, |l| {
        l.b.w.sheets = Sheets::new(250, case.slots);
        for step in &case.acts[..start] {
            act(l, step).unwrap();
        }
        if start > 0 {
            l.b.w.checkpoint();
        }
        let begin = l.b.w.device.log.len();
        let mut steps = Vec::new();
        let mut states = vec![l.state()];
        for step in &case.acts[start..] {
            let (from, old) = (l.b.w.device.log.len(), l.b.w.writer.newest());
            act(l, step).unwrap();
            let kind = if l.b.w.writer.newest() != old {
                states.push(l.state());
                Kind::Commit(states.len() - 1)
            } else {
                Kind::Checkpoint
            };
            steps.push((kind, from..l.b.w.device.log.len()));
        }
        let from = l.b.w.device.log.len();
        l.b.w.checkpoint();
        steps.push((Kind::Checkpoint, from..l.b.w.device.log.len()));
        (steps, states, begin)
    });
    assert!(states.len() > 3);
    let base = if from == 0 {
        case.image.clone()
    } else {
        durable(&case.image, &device, from)
    };
    let mut history = History {
        start: base,
        log: device.log,
        steps,
        finished: device.sim.into_durable(),
    };
    let last = states.len() - 1;
    let mut rng = Rng(seed);
    let mut again = None;
    let mut finished = vec![0; states.len()];
    let mut total = survivors(&history, 0, 64, rng.next() | 1, |survivor| {
        let (state, image) = recovered(&survivor.image, &ctx);
        let what = || format!("{}: {}", case.what, survivor.label);
        assert!(state == states[survivor.expect], "{}", what());
        // From each state, and again from some of its other images.
        finished[survivor.expect] += 1;
        if finished[survivor.expect] < 3 || rng.below(60) == 0 {
            converges(&image, &ctx, mode, &state);
        }
        if survivor.expect == last {
            again.get_or_insert(survivor.image);
        }
    });
    assert!(finished.iter().all(|n| *n > 0));
    // Power fails again while a recovery replays the last one.
    history = run(&again.unwrap(), &ctx, &[]);
    let coverage = survivors(&history, last, 64, seed | 1, |survivor| {
        let (state, image) = recovered(&survivor.image, &ctx);
        assert!(state == states[last]);
        assert!(recovered(&image, &ctx).0 == state);
    });
    add(&mut total, &coverage);
    total
}

/// The image after the first `until` events, which end with a flush.
fn durable(start: &Image, device: &Recorder, until: usize) -> Image {
    use crate::rig::Event;
    let mut sim = Simulator::reopen(start.clone());
    for event in &device.log[..until] {
        match event {
            Event::Read => {}
            Event::Write(block, bytes) => sim.write(*block, bytes).unwrap(),
            Event::Flush => sim.flush().unwrap(),
        }
    }
    sim.into_durable()
}

fn survive_all(mode: Mode, seed: u64) {
    for case in cases(mode) {
        let c = survive(&case, mode, seed);
        println!(
            "ORPHAN CRASH,{},{mode:?},seed={seed:#x},barriers={},with every subset={},\
             subsets={},torn={},random={}",
            case.what, c.barriers, c.exhaustive, c.whole, c.torn, c.sampled
        );
    }
}

#[test]
fn power_loss_plain() {
    survive_all(MODES[0], 0x3d21);
}

#[test]
fn power_loss_digests() {
    survive_all(MODES[1], 0x3d22);
}

#[test]
fn power_loss_data_check() {
    survive_all(MODES[2], 0x3d23);
}

/// Every device operation of every act fails once, before and after its effect.
fn device_errors(mode: Mode) {
    for case in cases(mode) {
        let ctx = case.ctx;
        // The state before each act, and where its device operations start.
        let mut sim = Simulator::reopen(case.image.clone());
        let marks = lab_on(&mut sim, &ctx, mode, |l| {
            l.b.w.sheets = Sheets::new(250, case.slots);
            let mut marks = Vec::new();
            for step in &case.acts {
                // The checks of the bench read the device too.
                marks.push((l.b.w.device.trace().len(), l.state()));
                act(l, step).unwrap();
            }
            marks.push((l.b.w.device.trace().len(), l.state()));
            marks
        });
        let mut stages = [0; 4];
        for (i, step) in case.acts.iter().enumerate().skip(case.first()) {
            if matches!(step, Open(_) | Close(_) | Checkpoint) {
                continue;
            }
            let states = [&marks[i].1, &marks[i + 1].1];
            // Not in the reads of the checks around the act, but in its own.
            let mut at = 0;
            loop {
                let mut hit = false;
                for edge in [Edge::Before, Edge::After] {
                    let mut sim = Simulator::reopen(case.image.clone());
                    let (stage, end) = lab_on(&mut sim, &ctx, mode, |l| {
                        l.b.w.sheets = Sheets::new(250, case.slots);
                        case.acts[..i].iter().for_each(|a| act(l, a).unwrap());
                        one_error(l, step, at, edge, states)
                    });
                    let Some(stage) = stage else { continue };
                    hit = true;
                    stages[stage] += 1;
                    let (state, image) = recovered(&sim.into_durable(), &ctx);
                    match &end {
                        Some(end) => assert!(state == *end, "{}: {step:?} {at}", case.what),
                        None => assert!(states.contains(&&state), "{}: {step:?} {at}", case.what),
                    }
                    if at % 5 == 0 {
                        converges(&image, &ctx, mode, &state);
                    }
                }
                if !hit {
                    break;
                }
                at += 1;
            }
        }
        println!(
            "ORPHAN ERRORS,{},{mode:?},before the commit={},in the commit={},shorter step={}",
            case.what, stages[0], stages[1], stages[2]
        );
        assert!(stages[0] > 0 && stages[1] > 0);
    }
}

/// Fail operation `skip` of an act. None if the act has fewer. Else 0 if its plan
/// failed and a second try went through, 1 for a failed commit and 2 if a part of the
/// work was done without the block.
fn one_error(
    l: &mut Lab<'_, '_, '_, '_, '_, '_, Simulator>,
    step: &Act,
    skip: usize,
    edge: Edge,
    states: [&State; 2],
) -> (Option<usize>, Option<State>) {
    // `chunk` of the lab looks at the group first.
    let looks = if matches!(step, File(..)) {
        let from = l.b.w.device.trace().len();
        l.state();
        l.b.w.device.trace().len() - from
    } else {
        0
    };
    let from = l.b.w.device.trace().len() + looks;
    let clock = l.b.w.clock;
    l.b.w
        .device
        .inject_at(from + skip, Fault::Io(edge))
        .unwrap();
    // What the writer has when the act itself is over.
    let (old, uses, worker) = (l.b.w.writer.newest(), l.opens.len(), l.worker);
    let result = match step {
        Name(op) => {
            l.b.w.clock += 1;
            let (clock, opens) = (l.b.w.clock, &l.opens);
            let done = l
                .b
                .plan(|files, plan, _| Ok(crate::lab::name_with(files, plan, opens, op, clock)?));
            done.map(|_| ())
        }
        File(n, op) => {
            l.b.w.clock += 1;
            let clock = l.b.w.clock;
            // The same reads as in the lab.
            let _ = l.b.w.state();
            let (opens, handle) = (&mut l.opens, &l.handles[n][0]);
            let done = l.b.plan(|files, plan, _| {
                let file = opens.file(handle).unwrap();
                crate::bench::step(files, plan, file, op, clock)
            });
            done.map(|_| ())
        }
        Reclaim => l.reclaim().map(|_| ()),
        _ => unreachable!(),
    };
    l.opens.settle();
    let hit = l.b.w.device.trace().len() > from + skip;
    match result {
        Ok(()) if !hit => (None, None),
        Ok(()) => {
            assert!(l.b.w.writer.newest() > old && !l.b.w.writer.is_stopped());
            assert!(matches!(step, Reclaim | File(..)), "{step:?}");
            (Some(2), Some(l.state()))
        }
        Err(
            FileError::Unread { .. } | FileError::Inode(NameError::View(ViewError::Read { .. })),
        ) => {
            assert!(!l.b.w.writer.is_stopped(), "a failed read judges nothing");
            assert!(l.state() == *states[0] && l.opens.len() == uses);
            l.b.w.clock = clock;
            // The next call would go on with another record.
            l.worker = worker;
            act(l, step).unwrap();
            assert!(l.state() == *states[1], "{step:?}");
            (Some(0), Some(states[1].clone()))
        }
        Err(error) => {
            assert!(
                matches!(error, FileError::Inode(NameError::Plan(_))),
                "{error:?}"
            );
            assert!(l.b.w.writer.is_stopped());
            let stopped = Err(FileError::Inode(NameError::View(ViewError::Stopped)));
            assert_eq!(l.reclaim(), stopped);
            assert!(l.b.w.writer.checkpoint(l.b.w.device, Clean::Never).is_err());
            (Some(1), None)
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

/// Part of the cache is lost when a flush of a commit fails.
#[test]
fn failed_flushes_lose_part_of_the_cache() {
    const SEED: u64 = 0x3d24;
    let mut rng = Rng(SEED);
    let mut tried = 0;
    for mode in MODES {
        for case in cases(mode) {
            let ctx = case.ctx;
            for (i, step) in case.acts.iter().enumerate().skip(case.first()) {
                if matches!(step, Open(_) | Close(_) | Checkpoint) {
                    continue;
                }
                let run = |sim: &mut Simulator, faults: &[(usize, Vec<(u64, u8)>)]| {
                    lab_on(sim, &ctx, mode, |l| {
                        l.b.w.sheets = Sheets::new(250, case.slots);
                        case.acts[..i].iter().for_each(|a| act(l, a).unwrap());
                        let from = l.b.w.device.trace().len();
                        for (at, kept) in faults {
                            l.b.w.device.inject_flush_failure_at(*at, kept).unwrap();
                        }
                        let old = l.state();
                        let failed = act(l, step).is_err();
                        assert_eq!(failed, l.b.w.writer.is_stopped());
                        assert_eq!(failed, !faults.is_empty());
                        let new = (!failed).then(|| l.state());
                        (from, old, new)
                    })
                };
                let mut sim = Simulator::reopen(case.image.clone());
                let (from, old, new) = run(&mut sim, &[]);
                let mut homes = Vec::new();
                let mut flushes = Vec::new();
                for (at, op) in sim.trace().iter().enumerate().skip(from) {
                    match op {
                        Operation::Write(b) => homes.push(*b),
                        Operation::Flush => flushes.push(at),
                        _ => {}
                    }
                }
                homes.sort_unstable();
                homes.dedup();
                for flush in flushes {
                    for _ in 0..4 {
                        let kept = homes.iter().map(|b| (*b, rng.next() as u8)).collect();
                        let mut sim = Simulator::reopen(case.image.clone());
                        run(&mut sim, &[(flush, kept)]);
                        let (state, image) = recovered(&sim.into_durable(), &ctx);
                        assert!(state == old || Some(&state) == new.as_ref());
                        converges(&image, &ctx, mode, &state);
                        tried += 1;
                    }
                }
            }
        }
    }
    println!("ORPHAN FLUSH FAILURES,seed={SEED:#x},random subsets={tried}");
}

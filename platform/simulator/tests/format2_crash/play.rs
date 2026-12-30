// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Sessions of real operations on a recorded device. A session starts from the
//! durable blocks of a crash, or from a device that kept its cache, and each of its
//! transactions leaves a state that was held against [`Truth`].

use crate::{
    bench::{Mode, link_in, step},
    desk::Sheets,
    lab::{Lab, lab_on, names},
    model::FileOp,
    rig::{Event, History, Kind, Recorder, peek},
    truth::Truth,
    world::{Done, Op, State, apply_in, at, attributes},
};
use astrafs_core::{
    Block, BlockDevice,
    format2::{
        Context,
        alloc::PlanError,
        attributes::AttributeUpdate,
        names::{InodeId, NameError},
        namespace::NewInode,
        query::FileError,
        reclaim::Reclaimed,
    },
};
use astrafs_simulator::{Image, SimError, Simulator};
use std::{collections::BTreeMap, ops::Range, sync::Arc};

#[derive(Clone, Debug)]
pub enum Act {
    Name(Op),
    /// Directory, name, target.
    Symlink(u64, Vec<u8>, Vec<u8>),
    /// Directory, name, what it is. The last one is the word that its record holds
    /// for the device number.
    Special(u64, Vec<u8>, NewInode, u64),
    Set(u64, AttributeUpdate),
    /// A truncate and attributes in one request.
    Size(u64, u64, AttributeUpdate),
    Open(u64),
    Close(u64),
    /// All chunks of an operation, each in a transaction of its own.
    File(u64, FileOp),
    /// Several operations in one transaction. The files must be open.
    Join(Vec<Part>),
    /// One step of the worker, if there is work.
    Reclaim,
    Checkpoint,
    /// From here on a plan has room for so many blocks of data, as with a frontend
    /// that writes in chunks.
    Pages(usize),
}

#[derive(Clone, Debug)]
pub enum Part {
    Name(Op),
    Symlink(u64, Vec<u8>, Vec<u8>),
    Special(u64, Vec<u8>, NewInode, u64),
    Set(u64, AttributeUpdate),
    Size(u64, u64, AttributeUpdate),
    File(u64, FileOp),
}

pub type Failed = FileError<SimError>;
pub type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Recorder>;

/// Do the next transaction of an act and tell the truth about it. Returns what is
/// left of the act.
fn act(
    l: &mut L<'_, '_, '_, '_, '_, '_>,
    truth: &mut Truth,
    act: &Act,
) -> Result<Option<Act>, Failed> {
    let group = l.b.w.ctx.group.id();
    match act {
        Act::Open(n) => {
            l.try_open(*n)?;
            truth.open(*n);
        }
        Act::Close(n) => {
            l.close(*n);
            truth.close(*n);
        }
        Act::Name(op) => {
            return act_join(l, truth, &[Part::Name(op.clone())]).map(|()| None);
        }
        Act::Symlink(dir, name, target) => {
            let part = Part::Symlink(*dir, name.clone(), target.clone());
            return act_join(l, truth, &[part]).map(|()| None);
        }
        Act::Special(dir, name, new, word) => {
            let part = Part::Special(*dir, name.clone(), *new, *word);
            return act_join(l, truth, &[part]).map(|()| None);
        }
        Act::Set(n, update) => {
            return act_join(l, truth, &[Part::Set(*n, *update)]).map(|()| None);
        }
        Act::Size(n, size, update) => {
            return act_join(l, truth, &[Part::Size(*n, *size, *update)]).map(|()| None);
        }
        Act::Join(parts) => return act_join(l, truth, parts).map(|()| None),
        Act::File(n, op) => {
            let now = truth.clock + 1;
            let (opens, handle) = (&mut l.opens, &l.handles[n][0]);
            let (done, sequence) = l.b.plan(|files, plan, _| {
                let file = opens.file(handle).unwrap();
                Ok((step(files, plan, file, op, now)?, plan.sequence()))
            })?;
            l.opens.settle();
            l.worker.wake();
            truth.clock = now;
            truth.file(*n, op, done, now, sequence);
            // A long truncate is the worker's from here on.
            if !matches!(op, FileOp::Truncate(_)) && done < op.length() {
                assert!(done > 0, "{op:?} does not go on in group {group}");
                return Ok(Some(Act::File(*n, op.after(done))));
            }
        }
        Act::Reclaim => loop {
            let done = l.reclaim()?;
            truth.reclaimed(&done);
            if done != Reclaimed::Passed {
                break;
            }
        },
        Act::Checkpoint => {
            l.b.w.checkpoint();
        }
        Act::Pages(n) => l.b.heap.cap = Some(*n),
    }
    Ok(None)
}

fn act_join(
    l: &mut L<'_, '_, '_, '_, '_, '_>,
    truth: &mut Truth,
    parts: &[Part],
) -> Result<(), Failed> {
    let group = l.b.w.ctx.group.id();
    let now = truth.clock + 1;
    let stored = l.state();
    let (opens, handles) = (&mut l.opens, &l.handles);
    let id = |number| InodeId { group, number };
    let (done, sequence) = l.b.plan(|files, plan, _| {
        let mut done = Vec::new();
        for part in parts {
            done.push(match part {
                Part::Name(op) => {
                    let is_open = |n| opens.is_open(n);
                    let mut ns = names(files, &is_open);
                    Ok(apply_in(group, &mut ns, plan, op, now)?)
                }
                Part::Symlink(dir, name, target) => {
                    Ok(Done::New(link_in(files, plan, *dir, name, target, now)?))
                }
                Part::Special(dir, name, new, _) => {
                    let is_open = |n| opens.is_open(n);
                    let made = names(files, &is_open).create(
                        plan,
                        id(*dir),
                        name,
                        *new,
                        &attributes(now),
                        at(now),
                    )?;
                    Ok(Done::New(made.number))
                }
                Part::Set(n, update) => {
                    let is_open = |n| opens.is_open(n);
                    names(files, &is_open).set_attributes(plan, id(*n), update, at(now))?;
                    Ok(Done::Changed)
                }
                Part::Size(n, size, update) => {
                    let file = opens.file(&handles[n][0]).unwrap();
                    files.truncate_with(plan, file, *size, update, at(now))?;
                    Ok(Done::Changed)
                }
                Part::File(n, op) => {
                    let file = opens.file(&handles[n][0]).unwrap();
                    Err(step(files, plan, file, op, now)?)
                }
            });
        }
        Ok((done, plan.sequence()))
    })?;
    l.opens.settle();
    l.worker.wake();
    truth.clock = now;
    for (part, done) in parts.iter().zip(done) {
        match (part, done) {
            (Part::Name(op), Ok(done)) => {
                assert_eq!(truth.name(op, now, sequence, &stored), done);
            }
            (Part::Symlink(dir, name, target), Ok(done)) => {
                assert_eq!(truth.symlink(*dir, name, target, now, sequence), done);
            }
            (Part::Special(dir, name, new, word), Ok(done)) => {
                assert_eq!(truth.special(*dir, name, *new, *word, now, sequence), done);
            }
            (Part::Set(n, update), Ok(_)) => truth.set(*n, update, now, true),
            (Part::Size(n, size, update), Ok(_)) => {
                let alone = !truth.file(*n, &FileOp::Truncate(*size), 0, now, sequence);
                truth.set(*n, update, now, alone);
            }
            (Part::File(n, op), Err(done)) => {
                // A full group or a full plan can end it early.
                assert!(done > 0 || op.length() == 0, "{op:?} does nothing");
                truth.file(*n, op, done, now, sequence);
            }
            _ => unreachable!(),
        }
    }
    Ok(())
}

/// Recover and let the worker do all that is left.
pub fn reclaims(cut: &Cut, ctx: &Context, mode: Mode) -> Tape {
    live(cut, ctx, mode, SLOTS, &mut |_, state| {
        (!state.orphans.is_empty()).then_some(Act::Reclaim)
    })
}

/// A state that was acknowledged, or that a complete cache holds.
#[derive(Clone)]
pub struct Point {
    pub state: Arc<State>,
    pub truth: Truth,
}

/// What a crash leaves: the durable blocks, and the writes in the cache if the
/// device kept its power.
#[derive(Clone)]
pub struct Cut {
    pub image: Image,
    pub cache: Vec<(u64, Arc<Block>)>,
    /// The state of the durable blocks.
    pub old: Point,
    /// The state with the whole cache, if that completes a transaction.
    pub new: Option<Point>,
}

impl Cut {
    pub fn rest(image: Image, old: Point) -> Self {
        Self {
            image,
            cache: Vec::new(),
            old,
            new: None,
        }
    }

    /// The state that a recovery finds as long as the power stays on.
    pub fn found(&self) -> &Point {
        self.new.as_ref().unwrap_or(&self.old)
    }
}

/// A session: its history and the state after each transaction.
pub struct Tape {
    pub ctx: Context,
    pub mode: Mode,
    pub history: History,
    pub points: Vec<Point>,
    /// The act of each step, for messages.
    pub acts: Vec<String>,
    /// Events before this one belong to the recovery.
    pub opened: usize,
    /// Operations that found no space, before and after a checkpoint.
    pub full: usize,
}

/// Space for released extents. Few slots make long truncates and removals.
pub const SLOTS: usize = 128;

pub fn no_space(error: &Failed) -> bool {
    matches!(
        error,
        FileError::Inode(NameError::Plan(PlanError::NoSpace { .. }))
    )
}

/// Recover, then do `acts`.
pub fn session(cut: &Cut, ctx: &Context, mode: Mode, slots: usize, acts: &[Act]) -> Tape {
    let mut next = acts.iter();
    live(cut, ctx, mode, slots, &mut |_, _| next.next().cloned())
}

/// The same with acts that are chosen on the way.
pub fn live(
    cut: &Cut,
    ctx: &Context,
    mode: Mode,
    slots: usize,
    choose: &mut dyn FnMut(&Truth, &State) -> Option<Act>,
) -> Tape {
    let mut sim = Simulator::reopen(cut.image.clone());
    for (block, bytes) in &cut.cache {
        sim.write(*block, bytes).unwrap();
    }
    let mut device = Recorder::new(sim);
    device.log = cut
        .cache
        .iter()
        .map(|(b, bytes)| Event::Write(*b, bytes.clone()))
        .collect();
    let mut points = vec![cut.old.clone()];
    points.extend(cut.new.clone());
    points.iter_mut().for_each(|p| p.truth.restart());
    let key = ctx.hash_key;
    let mut full = 0;
    let (steps, names, points, opened) = lab_on(&mut device, ctx, mode, |l| {
        l.b.w.sheets = Sheets::new(250, slots);
        let opened = l.b.w.device.log.len();
        let mut steps = first_steps(&l.b.w.device.log, cut.new.is_some());
        let mut names = vec!["recovery".to_owned(); steps.len()];
        let state = l.state();
        let point = points.last_mut().unwrap();
        assert!(state == *point.state, "a recovery finds another state");
        let mut truth = point.truth.clone();
        truth.check(&state, &key, &state.used);
        let mut last = point.state.clone();
        while let Some(chosen) = choose(&truth, &last) {
            let mut left = Some(chosen);
            while let Some(now) = left {
                let what = format!("{now:?}");
                let (from, old) = (l.b.w.device.log.len(), l.b.w.writer.newest());
                left = act(l, &mut truth, &now).unwrap_or_else(|error| {
                    assert!(no_space(&error), "{}: {error:?}", brief(&what));
                    l.b.w.checkpoint();
                    let again = act(l, &mut truth, &now);
                    let again = again.expect_err("a checkpoint was enough");
                    assert!(no_space(&again), "{again:?}");
                    assert!(l.state() == *last, "a refused operation left something");
                    full += 1;
                    None
                });
                let to = l.b.w.device.log.len();
                let kind = if l.b.w.writer.newest() == old {
                    Kind::Checkpoint
                } else {
                    assert_eq!(l.b.w.writer.newest(), old + 1);
                    let state = l.state();
                    truth.check(&state, &key, &last.used);
                    last = Arc::new(state);
                    points.push(Point {
                        state: last.clone(),
                        truth: truth.clone(),
                    });
                    Kind::Commit(points.len() - 1)
                };
                // Uses changed, although nothing was written.
                points.last_mut().unwrap().truth.open = truth.open.clone();
                steps.push((kind, from..to));
                names.push(brief(&what));
            }
        }
        (steps, names, std::mem::take(&mut points), opened)
    });
    Tape {
        ctx: *ctx,
        mode,
        history: History {
            start: cut.image.clone(),
            log: device.log,
            steps: joined(steps),
            finished: device.sim.into_durable(),
        },
        points,
        acts: names,
        opened,
        full,
    }
}

/// The checks between two acts read the device too. Give each event to a step.
fn joined(steps: Vec<(Kind, Range<usize>)>) -> Vec<(Kind, Range<usize>)> {
    let mut from = 0;
    let mut out = Vec::new();
    for (kind, range) in steps {
        out.push((kind, from..range.end));
        from = range.end;
    }
    out
}

fn first_steps(log: &[Event], completes: bool) -> Vec<(Kind, Range<usize>)> {
    if !completes {
        return vec![(Kind::Recovery, 0..log.len())];
    }
    // The fence makes the transaction in the cache durable.
    let fence = log.iter().position(|e| matches!(e, Event::Flush)).unwrap();
    vec![
        (Kind::Commit(1), 0..fence + 1),
        (Kind::Recovery, fence + 1..log.len()),
    ]
}

pub fn brief(what: &str) -> String {
    let mut out: String = what.chars().take(160).collect();
    if out.len() < what.len() {
        out.push_str("...");
    }
    out
}

/// What the device holds right before event `at` of a tape.
pub struct Moment {
    pub durable: Image,
    /// Writes since the last flush, in order.
    pub cache: Vec<(u64, Arc<Block>)>,
    /// The newest acknowledged point.
    pub acknowledged: usize,
    /// The point that the whole cache completes.
    pub complete: Option<usize>,
    /// The transaction in progress with the final contents of all its blocks. It is
    /// complete as soon as the device has those. Some can be there from the start,
    /// when an earlier try with the same images was cut.
    pub current: Option<(usize, BTreeMap<u64, Arc<Block>>)>,
}

pub fn moment(history: &History, at: usize) -> Moment {
    let mut sim = Simulator::reopen(history.start.clone());
    let mut cache = Vec::new();
    for event in &history.log[..at] {
        match event {
            Event::Read => {}
            Event::Write(b, bytes) => {
                sim.write(*b, bytes).unwrap();
                cache.push((*b, bytes.clone()));
            }
            Event::Flush => {
                sim.flush().unwrap();
                cache.clear();
            }
        }
    }
    let durable = sim.into_durable();
    let (mut acknowledged, mut current) = (0, None);
    for (kind, range) in &history.steps {
        let Kind::Commit(n) = kind else { continue };
        let mut last = range.clone().rev();
        let last = last.find(|i| matches!(history.log[*i], Event::Flush));
        if last.unwrap() < at {
            acknowledged = *n;
        } else if range.start < at {
            let writes = history.log[range.clone()].iter();
            let writes = writes.filter_map(|e| match e {
                Event::Write(b, bytes) => Some((*b, bytes.clone())),
                _ => None,
            });
            current = Some((*n, writes.collect::<BTreeMap<_, _>>()));
        }
    }
    let there = |(block, bytes): (&u64, &Arc<Block>)| {
        let cached = cache.iter().rev().find(|(b, _)| b == block);
        cached.map_or_else(|| peek(&durable, *block), |(_, b)| **b) == **bytes
    };
    let done = |c: &&(usize, BTreeMap<u64, Arc<Block>>)| c.1.iter().all(there);
    let complete = current.as_ref().filter(done).map(|c| c.0);
    Moment {
        durable,
        cache,
        acknowledged,
        complete,
        current,
    }
}

impl Tape {
    /// The system stops before event `at` and the device keeps its cache.
    pub fn halt(&self, at: usize) -> Cut {
        let m = moment(&self.history, at);
        Cut {
            image: m.durable,
            cache: m.cache,
            old: self.points[m.acknowledged].clone(),
            new: m.complete.map(|n| self.points[n].clone()),
        }
    }

    pub fn end(&self) -> Cut {
        Cut::rest(
            self.history.finished.clone(),
            self.points.last().unwrap().clone(),
        )
    }

    pub fn has_unnamed(&self) -> bool {
        self.points.iter().any(|p| !p.truth.ghosts.is_empty())
    }
}

/// A new group at rest whose free blocks hold old bytes.
pub fn fresh(dynamic: u64, mode: Mode) -> (Cut, Context) {
    let (image, ctx) = crate::bench::started(dynamic, mode, 0);
    let state = Arc::new(crate::world::state_of(&image, &ctx));
    let truth = Truth::new();
    (Cut::rest(image, Point { state, truth }), ctx)
}

/// Do `acts` and a checkpoint, and end at rest.
pub fn prepared(cut: &Cut, ctx: &Context, mode: Mode, acts: &[Act]) -> Cut {
    let mut acts = acts.to_vec();
    acts.push(Act::Checkpoint);
    let mut end = session(cut, ctx, mode, SLOTS, &acts).end();
    end.old.truth.restart();
    end
}

pub fn made(done: Done) -> u64 {
    let Done::New(number) = done else {
        panic!("{done:?}")
    };
    number
}

/// Names, files, orphans and a checkpoint, with a restart behind each act.
#[test]
fn a_session_goes_on_after_each_restart() {
    for mode in crate::bench::MODES {
        let (mut cut, ctx) = fresh(300, mode);
        let write = |blocks: usize| FileOp::Write(0, vec![5; blocks * 4096]);
        let acts = [
            vec![Act::Name(Op::Create(1, b"a".to_vec()))],
            vec![Act::Name(Op::Mkdir(1, b"d".to_vec()))],
            vec![Act::Open(2), Act::File(2, write(40)), Act::Checkpoint],
            vec![
                Act::Open(2),
                Act::Join(vec![
                    Part::Name(Op::Link(2, 3, b"b".to_vec())),
                    Part::File(2, write(1)),
                ]),
            ],
            vec![Act::Name(Op::Unlink(3, b"b".to_vec()))],
            vec![Act::Open(2), Act::Name(Op::Unlink(1, b"a".to_vec()))],
            vec![Act::Reclaim; 4],
        ];
        for acts in &acts {
            cut = session(&cut, &ctx, mode, SLOTS, acts).end();
        }
        assert!(cut.old.truth.ghosts.is_empty());
        assert_eq!(cut.old.state.inodes.len(), 2);
    }
}

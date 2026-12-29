// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Long histories of one group: mixed operations, crashes at any event, restarts,
//! and on request one damaged block between two completed recoveries. All choices come
//! from `pick(n)`, a number below `n`. The fuzz target `format2_crash` runs the same.

use crate::{
    bench::{Mode, started},
    judge,
    model::{BLOCK, FileOp},
    play::{Act, Cut, Part, Point, Tape, live, moment},
    rig::{Event, Kind, peek, reopen, store},
    truth::Truth,
    world::{Op, State, check, state_of},
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        attributes::AttributeUpdate,
        inode::{Device, Timestamp},
        journal::{recover::RecoverError, scan::ScanError},
        namespace::NewInode,
    },
};
use astrafs_simulator::Image;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub type Pick<'p> = &'p mut dyn FnMut(u64) -> u64;

#[derive(Clone, Copy, Debug)]
pub struct Shape {
    pub mode: Mode,
    pub blocks: u64,
    /// Restarts.
    pub rounds: usize,
    /// The most operations between two of them.
    pub acts: u64,
    /// How many damaged copies of an image to try. 0 for histories without faults.
    pub faults: usize,
    pub more: More,
}

/// What an eighth or a third of the choices are. Without it the seeds of META2c.6 keep
/// their histories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum More {
    Nothing,
    Links,
    /// Attributes, also with a new size, and inodes without contents.
    Attributes,
}

pub const MORE: [More; 3] = [More::Nothing, More::Links, More::Attributes];

#[derive(Clone, Copy, Debug, Default)]
pub struct Counts {
    pub commits: usize,
    pub checkpoints: usize,
    pub full: usize,
    pub power: usize,
    pub kernel: usize,
    /// Crashes before a recovery had finished, and the most in a row.
    pub in_recovery: usize,
    pub deepest: usize,
    /// Blocks written to the ring. The smallest ring has 508.
    pub ring: u64,
    /// Damaged images by their outcome.
    pub right: usize,
    pub refused: usize,
    pub lost: usize,
    /// Damaged images on which the history went on, and those that had lost one.
    pub kept: usize,
    pub kept_lost: usize,
    deep: usize,
}

impl std::ops::AddAssign for Counts {
    fn add_assign(&mut self, o: Self) {
        self.commits += o.commits;
        self.checkpoints += o.checkpoints;
        self.full += o.full;
        self.power += o.power;
        self.kernel += o.kernel;
        self.in_recovery += o.in_recovery;
        self.deepest = self.deepest.max(o.deepest);
        self.ring += o.ring;
        self.right += o.right;
        self.refused += o.refused;
        self.lost += o.lost;
        self.kept += o.kept;
        self.kept_lost += o.kept_lost;
    }
}

/// The newest transaction of a state: what was there before, and its ring blocks.
#[derive(Clone)]
struct Newest {
    before: Point,
    ring: BTreeSet<u64>,
}

/// A group between two sessions.
#[derive(Clone)]
pub struct Line {
    ctx: Context,
    pub cut: Cut,
    /// For the state of the durable blocks, and for the one with the cache.
    old: Option<Newest>,
    new: Option<Newest>,
    /// The last contents of each journal block, the durable one at the end.
    versions: BTreeMap<u64, Vec<Arc<Block>>>,
    /// Whether a recovery has finished since the last fault.
    mended: bool,
}

fn journal(ctx: &Context, block: u64) -> bool {
    let g = ctx.group;
    let ends = |b: u64| {
        (g.tail_address(astrafs_core::format2::layout::TailSlot::A)..g.ring_start()).contains(&b)
    };
    let ring = g.ring_start()..g.ring_start() + g.ring_len();
    let mirrors = ring.end..ring.end + 2;
    ends(block) || ring.contains(&block) || mirrors.contains(&block)
}

/// One of a few names, some of them long.
fn name(pick: Pick) -> Vec<u8> {
    let n = pick(12);
    let mut name = format!("n{n}").into_bytes();
    if n % 3 == 2 {
        name.resize(230, b'x');
    }
    name
}

fn one<T: Clone>(all: &[T], pick: Pick) -> Option<T> {
    (!all.is_empty()).then(|| all[pick(all.len() as u64) as usize].clone())
}

/// An operation on names that the model accepts.
fn name_op(truth: &Truth, pick: Pick) -> Option<Op> {
    let names: Vec<_> = truth.names.names.iter().collect();
    let dir = |pick: Pick| one(&truth.directories(), pick);
    let kind = pick(14);
    let op = match kind {
        0..=3 => Op::Create(dir(pick)?, name(pick)),
        4 => Op::Mkdir(dir(pick)?, name(pick)),
        5 | 6 => Op::Link(*one(&names, pick)?.1, dir(pick)?, name(pick)),
        7..=9 => {
            let ((dir, name), number) = one(&names, pick)?;
            if truth.names.inodes[number].dir {
                Op::Rmdir(*dir, name.clone())
            } else {
                Op::Unlink(*dir, name.clone())
            }
        }
        _ => {
            let ((from, old), _) = one(&names, pick)?;
            let (to, new) = if kind < 12 {
                (dir(pick)?, name(pick))
            } else {
                one(&names, pick)?.0.clone()
            };
            Op::Rename(*from, old.clone(), to, new, pick(4) != 0)
        }
    };
    let done = truth.names.clone().apply(&op, 0, 0);
    done.is_ok_and(|d| d != crate::world::Done::Unchanged)
        .then_some(op)
}

/// An operation on a file in use, of one or several chunks.
fn file_op(pick: Pick, short: bool) -> FileOp {
    let at = pick(90) * BLOCK + [0, 0, 1, 700, 4_095][pick(5) as usize];
    let length = [100, 4_096, 9_000, 100_000][pick(if short { 2 } else { 4 }) as usize];
    let fill = pick(255) as u8 + 1;
    match pick(if short { 8 } else { 12 }) {
        0..=3 => FileOp::Write(at, vec![fill; length as usize]),
        4 => FileOp::Preallocate(at, length, fill.is_multiple_of(2)),
        5 => FileOp::Zero(at, length, fill.is_multiple_of(2)),
        6 | 7 => FileOp::Punch(at, length * 2),
        8 | 9 => FileOp::Write(0, vec![fill; 3 * length as usize]),
        _ => FileOp::Truncate(at / 4),
    }
}

/// A target around both limits of its two forms.
fn target(pick: Pick) -> Vec<u8> {
    let length = [1, 40, 111, 112, 113, 600, 4_095][pick(7) as usize];
    vec![b'a' + pick(26) as u8; length]
}

/// Any fields, with values at the limits among them.
fn update(pick: Pick) -> AttributeUpdate {
    let fields = pick(32);
    let owner = |pick: Pick| [0, 1, 1_000, u32::MAX - 1][pick(4) as usize];
    let time = |pick: Pick| Timestamp {
        // Never the seconds of the clock of a history.
        seconds: [0, -1, i64::MIN, i64::MAX, 1 << 32][pick(5) as usize],
        nanoseconds: [0, 1, 999_999_999][pick(3) as usize],
    };
    AttributeUpdate {
        permissions: (fields & 1 != 0).then(|| pick(0o10_000) as u16),
        uid: (fields & 2 != 0).then(|| owner(pick)),
        gid: (fields & 4 != 0).then(|| owner(pick)),
        atime: (fields & 8 != 0).then(|| time(pick)),
        mtime: (fields & 16 != 0).then(|| time(pick)),
    }
}

/// A change of attributes, or a FIFO, a socket or a device.
fn attribute_op(truth: &Truth, state: &State, pick: Pick) -> Option<Act> {
    let some = |update: AttributeUpdate| (!update.is_empty()).then_some(update);
    match pick(8) {
        0 | 1 => {
            let (dir, name) = (one(&truth.directories(), pick)?, name(pick));
            if truth.names.names.contains_key(&(dir, name.clone())) {
                return None;
            }
            let (major, minor) = (pick(4_096) as u32, pick(1 << 20) as u32);
            let device = Device::new(major, minor)?;
            let word = u64::from(major) | u64::from(minor) << 32;
            let (new, word) = match pick(4) {
                0 => (NewInode::Fifo, 0),
                1 => (NewInode::Socket, 0),
                2 => (NewInode::CharDevice(device), word),
                _ => (NewInode::BlockDevice(device), word),
            };
            Some(Act::Special(dir, name, new, word))
        }
        2 | 3 => {
            let ready = |n: &u64| state.pending(*n).is_none();
            let open: Vec<_> = truth.open.keys().copied().filter(ready).collect();
            let size = pick(90) * BLOCK / 3;
            Some(Act::Size(one(&open, pick)?, size, some(update(pick))?))
        }
        _ => {
            let mut all: Vec<_> = truth.names.inodes.keys().copied().collect();
            all.extend(truth.open.keys().filter(|n| truth.links_of(**n) == 0));
            Some(Act::Set(one(&all, pick)?, some(update(pick))?))
        }
    }
}

fn chosen(truth: &Truth, state: &State, more: More, pick: Pick) -> Option<Act> {
    if more == More::Attributes && pick(3) == 0 {
        return attribute_op(truth, state, pick);
    }
    if more == More::Links && pick(8) == 0 {
        let (dir, name) = (one(&truth.directories(), pick)?, name(pick));
        let free = !truth.names.names.contains_key(&(dir, name.clone()));
        return free.then(|| Act::Symlink(dir, name, target(pick)));
    }
    // A file whose truncate goes on takes no writes behind its end.
    let ready = |n: &u64| state.pending(*n).is_none();
    let open: Vec<_> = truth.open.keys().copied().collect();
    let ready: Vec<_> = open.iter().copied().filter(ready).collect();
    match pick(24) {
        0..=8 => name_op(truth, pick).map(Act::Name),
        9 | 10 => {
            let named = |n: &u64| truth.links_of(*n) > 0 && open.len() < 6;
            let files: Vec<_> = truth.usable().into_iter().filter(named).collect();
            one(&files, pick).map(Act::Open)
        }
        11 => one(&open, pick).map(Act::Close),
        12..=18 => Some(Act::File(one(&ready, pick)?, file_op(pick, false))),
        19..=21 => (!state.orphans.is_empty()).then_some(Act::Reclaim),
        22 => (pick(3) == 0).then_some(Act::Checkpoint),
        _ => {
            let mut parts = vec![Part::File(one(&ready, pick)?, file_op(pick, true))];
            parts.push(Part::Name(name_op(truth, pick)?));
            Some(Act::Join(parts))
        }
    }
}

fn next(truth: &Truth, state: &State, more: More, pick: Pick) -> Act {
    let some = (0..12).find_map(|_| chosen(truth, state, more, pick));
    some.unwrap_or(Act::Checkpoint)
}

/// The power goes before event `at`. Each block in the cache has any of its
/// versions then, whole or in part.
pub fn lose(tape: &Tape, at: usize, pick: Pick) -> (Cut, usize) {
    let m = moment(&tape.history, at);
    let mut cache: BTreeMap<u64, Vec<Arc<Block>>> = BTreeMap::new();
    for (block, bytes) in m.cache {
        cache.entry(block).or_default().push(bytes);
    }
    // Nothing, everything, or a mixture, and some torn blocks.
    let how = pick(6);
    let mut kept = Vec::new();
    for (block, versions) in &cache {
        let last = versions.len() as u64;
        let n = match how {
            0 => 0,
            1 => last,
            _ => pick(last + 1),
        };
        let content = |n: u64| match n {
            0 => peek(&m.durable, *block),
            n => *versions[n as usize - 1],
        };
        let mut bytes = content(n);
        if n > 0 && how > 3 && pick(3) == 0 {
            let old = content(n - 1);
            let mask = pick(256);
            for sector in (0..8).filter(|i| mask >> i & 1 == 0) {
                let range = sector * 512..(sector + 1) * 512;
                bytes[range.clone()].copy_from_slice(&old[range]);
            }
        }
        kept.push((*block, bytes));
    }
    let image = store(&m.durable, &kept);
    let done = |blocks: &BTreeMap<u64, Arc<Block>>| {
        let mut blocks = blocks.iter();
        blocks.all(|(b, bytes)| peek(&image, *b) == **bytes)
    };
    let point = match m.current {
        Some((n, blocks)) if done(&blocks) => n,
        _ => m.acknowledged,
    };
    (Cut::rest(image, tape.points[point].clone()), point)
}

/// What recovery makes of an image with one damaged block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Right,
    Refused,
    Lost,
}

impl Line {
    fn new(cut: Cut, ctx: Context) -> Self {
        Self {
            ctx,
            cut,
            old: None,
            new: None,
            versions: BTreeMap::new(),
            mended: true,
        }
    }

    /// A loss of power in a session that started at rest.
    pub fn cut(tape: &Tape, at: usize, pick: Pick) -> Self {
        let start = Cut::rest(tape.history.start.clone(), tape.points[0].clone());
        let mut line = Self::new(start, tape.ctx);
        let (cut, point) = lose(tape, at, pick);
        line.go(tape, at, cut, point, None);
        line
    }

    /// A loss of power in the session that began here.
    pub fn next(&self, tape: &Tape, at: usize, pick: Pick) -> Self {
        let mut line = self.clone();
        let (cut, point) = lose(tape, at, pick);
        line.go(tape, at, cut, point, None);
        line
    }

    /// The same group with other durable blocks and the same state.
    pub fn with(&self, image: Image) -> Self {
        let mut line = self.clone();
        for (block, all) in &mut line.versions {
            let now = Arc::new(peek(&image, *block));
            if all.last() != Some(&now) {
                all.push(now);
            }
        }
        line.cut.image = image;
        line
    }

    /// Lose each block of the journal in both ways.
    pub fn every_fault(&self) -> Vec<Outcome> {
        let mut targets = self.targets();
        targets.dedup();
        let mut out = Vec::new();
        for block in targets {
            for garbage in [false, true] {
                if let Some(bytes) = self.faulty(block, garbage) {
                    out.push(self.damage(block, &bytes).1);
                }
            }
        }
        out
    }

    fn newest(&self, tape: &Tape, point: usize) -> Option<Newest> {
        let kept = usize::from(self.cut.new.is_some());
        if point <= kept {
            return [&self.old, &self.new][point].clone();
        }
        let mut steps = tape.history.steps.iter();
        let step = steps.find(|s| s.0 == Kind::Commit(point)).unwrap();
        let writes = tape.history.log[step.1.clone()].iter();
        let ring = writes.filter_map(|e| match e {
            Event::Write(b, _) if journal(&self.ctx, *b) => Some(*b),
            _ => None,
        });
        Some(Newest {
            before: tape.points[point - 1].clone(),
            ring: ring.collect(),
        })
    }

    fn go(&mut self, tape: &Tape, at: usize, cut: Cut, old: usize, new: Option<usize>) {
        for event in &tape.history.log[..at] {
            if let Event::Write(b, bytes) = event
                && journal(&self.ctx, *b)
            {
                let first = || vec![Arc::new(peek(&tape.history.start, *b))];
                let all = self.versions.entry(*b).or_insert_with(first);
                if all.last() != Some(bytes) {
                    all.push(bytes.clone());
                }
            }
        }
        for (block, all) in &mut self.versions {
            let now = peek(&cut.image, *block);
            match all.iter().rposition(|b| **b == now) {
                Some(i) => all.truncate(i + 1),
                None => all.push(Arc::new(now)),
            }
            all.drain(..all.len().saturating_sub(3));
        }
        (self.old, self.new) = (
            self.newest(tape, old),
            new.and_then(|n| self.newest(tape, n)),
        );
        self.mended |= at >= tape.opened;
        self.cut = cut;
    }

    /// Damage one block, and judge what recovery makes of it. Everything but the
    /// states of the model is an error.
    fn damage(&self, block: u64, bytes: &Block) -> (Image, Outcome) {
        let ctx = &self.ctx;
        let bad = store(&self.cut.image, &[(block, *bytes)]);
        let (report, found) = check::check(&bad);
        let group = &found.groups[ctx.group.id() as usize - 1];
        let (r, end) = match reopen(&bad, ctx) {
            Ok((r, end, _)) => (r, end),
            Err(RecoverError::Scan(ScanError::Refused(_))) => {
                let status = report.status();
                let bad = astrafs_core::format2::fsck::Status::Corrupt;
                assert_eq!(status, bad, "FSCK accepts what recovery refuses");
                return (self.cut.image.clone(), Outcome::Refused);
            }
            Err(other) => panic!("block {block}: {other:?}"),
        };
        assert_eq!(
            group.newest, r.classification.newest,
            "FSCK expects another end"
        );
        let state = state_of(&end, ctx);
        if state == *self.cut.old.state {
            return (bad, Outcome::Right);
        }
        let last = self.old.as_ref().expect("no transaction to lose");
        assert!(
            state == *last.before.state,
            "damage to {block} makes a mixture"
        );
        assert!(
            last.ring.contains(&block),
            "{block} is not of the newest one"
        );
        assert_eq!(r.classification.newest + 1, {
            let (r, ..) = reopen(&self.cut.image, ctx).unwrap();
            assert!(r.classification.transactions > 0, "it was installed");
            r.classification.newest
        });
        (bad, Outcome::Lost)
    }

    /// The journal blocks that matter: the tails, the live ring and the next blocks.
    fn targets(&self) -> Vec<u64> {
        let g = self.ctx.group;
        let mut all: Vec<_> = self.versions.keys().copied().collect();
        let ring = self.old.iter().flat_map(|n| n.ring.iter().copied());
        // Those of the newest transaction count twice in a random choice.
        all.extend(ring);
        let tails = astrafs_core::format2::layout::TailSlot::ALL;
        all.extend(tails.map(|s| g.tail_address(s)));
        all.sort_unstable();
        all
    }

    /// Garbage, or what was there before.
    fn faulty(&self, block: u64, garbage: bool) -> Option<Block> {
        if garbage {
            return Some([0xee; 4096]);
        }
        let all = self.versions.get(&block)?;
        Some(**all.get(all.len().checked_sub(2)?)?)
    }

    fn faults(&mut self, shape: &Shape, counts: &mut Counts, pick: Pick) {
        if shape.faults == 0 || !self.mended || self.cut.new.is_some() {
            return;
        }
        let targets = self.targets();
        let mut last = None;
        for _ in 0..shape.faults {
            let block = targets[pick(targets.len() as u64) as usize];
            let Some(bytes) = self.faulty(block, pick(2) == 0) else {
                continue;
            };
            let (image, outcome) = self.damage(block, &bytes);
            match outcome {
                Outcome::Right => counts.right += 1,
                Outcome::Refused => counts.refused += 1,
                Outcome::Lost => counts.lost += 1,
            }
            if outcome != Outcome::Refused && (last.is_none() || outcome == Outcome::Lost) {
                last = Some((image, outcome, block, bytes));
            }
        }
        // Go on with it now and then. The next fault waits for a recovery.
        if let Some((image, outcome, block, bytes)) = last
            && pick(2) == 0
        {
            counts.kept += 1;
            let versions = self.versions.entry(block).or_default();
            versions.push(Arc::new(bytes));
            self.mended = false;
            self.cut.image = image;
            if outcome == Outcome::Lost {
                counts.kept_lost += 1;
                self.cut.old = self.old.take().unwrap().before;
            }
        }
    }
}

/// Live for some rounds. `seen` hears each act before it starts.
pub fn history(shape: &Shape, seen: &mut dyn FnMut(&Act), pick: Pick) -> Counts {
    let (mode, mut counts) = (shape.mode, Counts::default());
    let (image, ctx) = started(shape.blocks, mode, 0);
    let state = Arc::new(state_of(&image, &ctx));
    let truth = Truth::new();
    let mut line = Line::new(Cut::rest(image, Point { state, truth }), ctx);
    for round in 0..shape.rounds {
        // Some sessions end before their first operation.
        let mut left = match pick(8) {
            0 | 1 => 0,
            2 => 1,
            3 => 5 * shape.acts,
            _ => 1 + pick(shape.acts),
        };
        let slots = [22, 40, 128][pick(3) as usize];
        let tape = live(&line.cut, &ctx, mode, slots, &mut |truth, state| {
            left = left.checked_sub(1)?;
            let act = next(truth, state, shape.more, pick);
            seen(&act);
            Some(act)
        });
        judge::guard(&tape);
        let commits = tape.history.steps.iter();
        counts.commits += commits.filter(|s| matches!(s.0, Kind::Commit(_))).count();
        counts.full += tape.full;
        counts.checkpoints += tape.acts.iter().filter(|a| *a == "Checkpoint").count();
        for event in &tape.history.log {
            if let Event::Write(b, _) = event {
                let ring = ctx.group.ring_start()..ctx.group.ring_start() + ctx.group.ring_len();
                counts.ring += u64::from(ring.contains(b));
            }
        }
        // Stop at a write or a flush, often in the recovery, or at the end.
        let mutations = tape.history.log.iter().enumerate();
        let mutations: Vec<usize> = mutations
            .filter(|(_, e)| !matches!(e, Event::Read))
            .map(|(i, _)| i)
            .collect();
        let early = mutations.iter().filter(|i| **i < tape.opened).count();
        let at = match pick(8) {
            0..=2 => mutations[pick(early as u64) as usize],
            3 => tape.history.log.len(),
            _ => mutations[pick(mutations.len() as u64) as usize],
        };
        if at < tape.opened {
            counts.in_recovery += 1;
            counts.deep += 1;
            counts.deepest = counts.deepest.max(counts.deep);
        } else {
            counts.deep = 0;
        }
        if pick(4) == 0 {
            let m = moment(&tape.history, at);
            line.go(&tape, at, tape.halt(at), m.acknowledged, m.complete);
            counts.kernel += 1;
        } else {
            let (cut, point) = lose(&tape, at, pick);
            line.go(&tape, at, cut, point, None);
            counts.power += 1;
            judge::predicted(&line.cut.image, &ctx, &line.cut.old);
            line.faults(shape, &mut counts, pick);
        }
        if round + 1 == shape.rounds {
            line.cut = tape_end(&line.cut, &ctx, mode);
        }
    }
    counts
}

/// Bring a group to rest, and see that it goes on.
fn tape_end(cut: &Cut, ctx: &Context, mode: Mode) -> Cut {
    let end = crate::play::reclaims(cut, ctx, mode).end();
    judge::goes_on(&end.image, ctx, mode, &end.old);
    end
}

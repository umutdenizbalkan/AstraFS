// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What every crash image has to show. `check` is the judgement of one image, and
//! `guard` holds the writes of a whole session against the states around them.

use crate::{
    bench::Mode,
    model::{BLOCK, FileOp},
    play::{Act, Cut, Point, SLOTS, Tape, live, reclaims},
    rig::{Event, Kind},
    world::{Op, check, on, state_of, totals},
};
use astrafs_core::format2::{Context, fsck::Code};
use astrafs_simulator::Image;
use std::{
    collections::BTreeSet,
    ops::{AddAssign, Range},
};

/// How many images were judged in each way.
#[derive(Clone, Copy, Debug, Default)]
pub struct Judged {
    pub images: usize,
    /// Images on which work went on.
    pub continued: usize,
}

impl AddAssign for Judged {
    fn add_assign(&mut self, other: Self) {
        self.images += other.images;
        self.continued += other.continued;
    }
}

/// Damage that a crash may leave and recovery mends: one tail publication, and
/// summaries that are older or newer than their bitmap blocks.
fn ordinary(code: Code) -> bool {
    matches!(
        code,
        Code::TailCopy
            | Code::TailBlock
            | Code::SummaryBlock
            | Code::SummaryEntry
            | Code::CleanFlag
    )
}

/// The state that FSCK expects from recovery, and how far the journal goes.
/// Returns the newest sequence.
pub fn predicted(image: &Image, ctx: &Context, point: &Point) -> (u64, Signs) {
    let (_, found) = check::check(image);
    check::agree(&found, ctx, &totals(&point.state, ctx), ordinary);
    let report = &found.groups[ctx.group.id() as usize - 1];
    let signs = Signs {
        lone: report.counts.of(Code::TailCopy) != 0,
        discarded: report.discarded.is_some(),
        replayed: report.transactions != 0,
    };
    (report.newest, signs)
}

/// What recovery has to do with an image.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Signs {
    /// Restore the lost copy of the selected tail.
    pub lone: bool,
    /// Discard an incomplete transaction whose descriptor is there.
    pub discarded: bool,
    /// Install something.
    pub replayed: bool,
}

/// Recover from the bytes alone. The state must be the one of `point` in everything
/// that is stored, FSCK must have expected it, and with data checks it finds nothing
/// afterwards. A second recovery changes nothing.
pub fn check(image: &Image, ctx: &Context, mode: Mode, point: &Point) -> (Image, Signs) {
    let (newest, signs) = predicted(image, ctx, point);
    let (found, after) = on(image, ctx, mode.order, |w| (w.writer.newest(), w.state()));
    assert_eq!(found.0, newest, "FSCK expects another end of the journal");
    assert!(found.1 == *point.state, "another state");
    clean(&after, ctx, point);
    (after, signs)
}

/// An image after a completed recovery or a checkpoint.
pub fn clean(image: &Image, ctx: &Context, point: &Point) {
    assert!(
        state_of(image, ctx) == *point.state,
        "another state at rest"
    );
    let (_, found) = check::check_data(image);
    check::agree(&found, ctx, &totals(&point.state, ctx), |_| false);
}

/// Work goes on from there: the orphans come to an end, then more operations of each
/// kind, a checkpoint, a restart and one more look. Each step is held against the
/// model, and no write may hit a block that still counts.
pub fn goes_on(image: &Image, ctx: &Context, mode: Mode, point: &Point) {
    let mut old = point.clone();
    old.truth.restart();
    let cut = Cut::rest(image.clone(), old);
    let mut tape = reclaims(&cut, ctx, mode);
    guard(&tape);
    let mut stage = 0;
    tape = live(&tape.end(), ctx, mode, SLOTS, &mut |truth, _| {
        // A full group may have refused a step, and then those behind it have no file.
        let find = |i: u8| {
            let key = (1, vec![b'~', b'0' + i]);
            truth.names.names.get(&key).copied()
        };
        let name = |i: u8| vec![b'~', b'0' + i];
        let (file, dir) = (find(1).or(truth.open.keys().next().copied()), find(2));
        loop {
            stage += 1;
            let write = |at: u64, blocks: usize| {
                Some(Act::File(
                    file?,
                    FileOp::Write(at, vec![stage as u8; blocks * 4096]),
                ))
            };
            let act = match stage {
                1 => Some(Act::Name(Op::Create(1, name(1)))),
                2 => file.map(Act::Open),
                3 => write(100, 5),
                4 => Some(Act::Name(Op::Mkdir(1, name(2)))),
                5 => write(3 * BLOCK, 1),
                6 => dir
                    .zip(file)
                    .map(|(d, _)| Act::Name(Op::Rename(1, name(1), d, name(3), true))),
                7 => file.map(|f| Act::File(f, FileOp::Truncate(BLOCK + 1))),
                8 | 15 => Some(Act::Checkpoint),
                9 => write(2 * BLOCK, 1),
                10 => dir.map(|d| Act::Name(Op::Unlink(d, name(3)))),
                11 => file.map(Act::Close),
                12 | 13 => Some(Act::Reclaim),
                14 => dir.map(|_| Act::Name(Op::Rmdir(1, name(2)))),
                _ => return None,
            };
            let known = |act: &Act| match act {
                Act::Name(op) => truth.names.clone().apply(op, 0, 0).is_ok(),
                Act::File(n, _) | Act::Close(n) => truth.is_open(*n),
                _ => true,
            };
            if let Some(act) = act.filter(known) {
                return Some(act);
            }
        }
    });
    guard(&tape);
    let end = tape.end();
    clean(&end.image, ctx, &end.old);
}

/// Where the commit of a step starts, behind the checkpoint that it asked for.
pub fn commit_from(tape: &Tape, events: &Range<usize>) -> usize {
    let g = tape.ctx.group;
    let ring_end = g.ring_start() + g.ring_len();
    let fixed = |e: &Event| match e {
        Event::Write(b, _) => *b < g.ring_start() || (*b >= ring_end && !g.is_dynamic(*b)),
        _ => false,
    };
    let log = &tape.history.log[events.clone()];
    let Some(last) = log.iter().rposition(fixed) else {
        return events.start;
    };
    let flush = log[last..].iter().position(|e| matches!(e, Event::Flush));
    events.start + last + flush.unwrap() + 1
}

/// No write of a session hits a block that a state still needs. This follows from the
/// log and the states of the raw reader, and not from what the writer says.
///
/// - Direct data goes neither to a block of the state before, nor to one of the state
///   before that as long as only one ring block says that it is over. Unwritten
///   blocks of the file are the exception: they have no contents to lose.
/// - It goes to no block that a live transaction has as a new image either, because
///   replay would install that over it.
/// - Nothing at all goes to a block that a live data-check transaction wrote or freed.
/// - The ring takes a block once until the tail moves.
/// - Homes change only in a recovery or a checkpoint, before the data of a commit.
pub fn guard(tape: &Tape) {
    let g = tape.ctx.group;
    let checks = tape.mode.order == astrafs_core::format2::journal::writer::CommitOrder::DataCheck;
    let mut ring = BTreeSet::new();
    let mut held: BTreeSet<u64> = BTreeSet::new();
    let mut images: BTreeSet<u64> = BTreeSet::new();
    let mut live = 0;
    let mut now = 0;
    for (i, (kind, events)) in tape.history.steps.iter().enumerate() {
        let what = || format!("step {i}, {}", tape.acts[i]);
        let Kind::Commit(n) = kind else {
            ring.clear();
            held.clear();
            images.clear();
            live = 0;
            continue;
        };
        let (old, new) = (&tape.points[now].state, &tape.points[*n].state);
        now = *n;
        if events.start == 0 {
            // The rest of a transaction that a cache kept.
            continue;
        }
        // The writer asked for a checkpoint first. The commit comes behind it.
        let from = commit_from(tape, events);
        if from != events.start {
            ring.clear();
            held.clear();
            images.clear();
            live = 0;
        }
        let writes = tape.history.log[from..events.end].iter();
        let writes = writes.filter_map(|e| match e {
            Event::Write(block, _) => Some(*block),
            _ => None,
        });
        let blank: BTreeSet<u64> = old
            .files
            .values()
            .flat_map(|f| f.cells.values())
            .filter(|c| c.written == 0)
            .map(|c| c.physical)
            .collect();
        let mut wrote = BTreeSet::new();
        for block in writes {
            if !g.is_dynamic(block) {
                assert!(ring.insert(block), "ring block {block} is live, {}", what());
                continue;
            }
            wrote.insert(block);
            assert!(!images.contains(&block), "{block} has an image, {}", what());
            let before = (live > 0).then(|| &tape.points[n - 2].state.used);
            let needed = old.used.contains(&block) || before.is_some_and(|b| b.contains(&block));
            assert!(
                !needed || blank.contains(&block),
                "{block} is still needed, {}",
                what()
            );
            assert!(new.used.contains(&block), "data for nobody, {}", what());
        }
        for block in new.used.difference(&old.used) {
            assert!(!held.contains(block), "{block} is held, {}", what());
        }
        let mut fresh: BTreeSet<u64> = new.used.difference(&old.used).copied().collect();
        for cell in new.files.values().flat_map(|f| f.cells.values()) {
            fresh.remove(&cell.physical);
        }
        images.append(&mut fresh);
        if checks && !wrote.is_empty() {
            held.extend(old.used.difference(&new.used));
            held.extend(wrote);
        }
        live += 1;
    }
}

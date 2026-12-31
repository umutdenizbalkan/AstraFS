// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Lives of files in any order, against plain lists of names and uses. The fuzz
//! target `format2_orphans` runs the same with choices from its input.

use crate::{
    bench::{Mode, started, step, survives},
    desk::Sheets,
    lab::{Lab, lab, name_with, unlink},
    model::{BLOCK, FileOp, Model},
    rig::Rng,
    world::{Done, Op, State},
};
use astrafs_core::{
    ReadBlocks,
    format2::{
        alloc::{PlanError, Purpose},
        envelope::INODE_SLOTS,
        names::NameError,
        query::FileError,
        reclaim::Reclaimed,
    },
};
use astrafs_simulator::Simulator;
use std::collections::{BTreeMap, BTreeSet};

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;

type Refusal = FileError<<Simulator as ReadBlocks>::Error>;

const NAMES: u64 = 7;

/// The room of a group before a create, from its committed blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Room {
    free: u64,
    /// What ordinary work has to leave.
    reserve: u64,
    /// New blocks that the create needs.
    demand: u64,
}

impl Room {
    fn of(l: &mut L<'_, '_, '_, '_, '_, '_>, before: &State) -> Self {
        let g = l.b.w.ctx.group;
        let anchor = l.b.w.view().anchor(&mut [0; 4096]).unwrap();
        // One inode leaf with a free place needs no block. A create that is refused with
        // more inodes than that fails here, and needs its own reason first.
        assert_eq!(before.inode_blocks, 1, "what do the inodes need?");
        assert!(
            before.inodes.len() < INODE_SLOTS,
            "what do the inodes need?"
        );
        Self {
            free: g.end() - g.data_start() - before.used.len() as u64,
            reserve: anchor.reserve_blocks,
            // A directory without names has no tree. One leaf holds all names of a life.
            demand: u64::from(before.names[&1].is_empty()),
        }
    }

    /// Whether a create had to end with `error`, by these numbers and not by its own.
    fn refuses(self, error: &Refusal) -> bool {
        let expected = PlanError::NoSpace {
            purpose: Purpose::Ordinary,
            needed: self.demand,
            free: self.free,
            promised: 0,
            withheld: self.reserve,
        };
        self.demand > 0
            && self.free < self.reserve + self.demand
            && *error == FileError::Inode(NameError::Plan(expected))
    }
}

/// What a user knows: names, and the contents of files with a name or a use.
#[derive(Default)]
pub struct Life {
    names: BTreeMap<String, u64>,
    models: BTreeMap<u64, Model>,
    pub seen: BTreeMap<&'static str, usize>,
    /// Names that a full group refused, and its room then.
    refused: Vec<(String, Room)>,
}

impl Life {
    fn note(&mut self, what: &'static str) {
        *self.seen.entry(what).or_insert(0) += 1;
    }

    fn linked(&self) -> BTreeSet<u64> {
        self.names.values().copied().collect()
    }

    /// The rules between names, uses, inodes and records.
    fn check(&self, l: &L<'_, '_, '_, '_, '_, '_>, state: &State) {
        let stored: BTreeMap<_, _> = state.names[&1]
            .values()
            .map(|e| (String::from_utf8(e.name.clone()).unwrap(), e.inode))
            .collect();
        assert_eq!(stored, self.names);
        let linked = self.linked();
        for (number, record) in state.inodes.range(2..) {
            let count = self.names.values().filter(|n| *n == number).count();
            assert_eq!(record.links as usize, count, "links of {number}");
            if count == 0 {
                assert!(matches!(state.orphans[number].0, 1 | 3));
            } else if let Some((kind, _)) = state.orphans.get(number) {
                assert_eq!(*kind, 2);
            }
        }
        for number in linked.iter().chain(l.handles.keys()) {
            assert!(state.inodes.contains_key(number), "{number} is lost");
        }
        assert!(state.orphans.keys().all(|n| state.inodes.contains_key(n)));
    }

    /// One step. `pick(n)` chooses one of `n`.
    #[allow(clippy::too_many_lines)]
    fn act(&mut self, l: &mut L<'_, '_, '_, '_, '_, '_>, pick: &mut dyn FnMut(u64) -> u64) {
        let before = l.state();
        let name = format!("n{}", pick(NAMES));
        let other = format!("n{}", pick(NAMES));
        let old = self.names.get(&name).copied();
        let choice = pick(20);
        let open: Vec<_> = l.handles.keys().copied().collect();
        match choice {
            0..=3 => match old {
                None => match l.name(&Op::Create(1, name.clone().into())) {
                    Ok(Done::New(number)) => {
                        l.b.models.insert(number, Model::default());
                        self.names.insert(name, number);
                        self.note("create");
                    }
                    Err(error) => {
                        let room = Room::of(l, &before);
                        assert!(room.refuses(&error), "{error:?} with {room:?}");
                        assert!(l.state() == before);
                        assert!(!l.b.w.writer.is_stopped());
                        self.refused.push((name, room));
                        self.note("a create without space");
                    }
                    Ok(done) => panic!("{done:?}"),
                },
                Some(number) if l.handles.get(&number).is_none_or(|h| h.len() < 3) => {
                    l.try_open(number).unwrap();
                    self.note("open");
                }
                Some(_) => {}
            },
            4 if !open.is_empty() => {
                let number = open[pick(open.len() as u64) as usize];
                l.close(number);
                self.note("close");
            }
            5 | 6 if old.is_some() => {
                assert_eq!(l.name(&unlink(&name)), Ok(Done::Changed));
                self.names.remove(&name);
                let still = self.linked().contains(&old.unwrap());
                self.note(match (still, l.handles.contains_key(&old.unwrap())) {
                    (true, _) => "unlink one of several names",
                    (_, true) => "unlink while in use",
                    _ => "unlink the last name",
                });
            }
            7 if old.is_some() => {
                let op = Op::Rename(1, name.clone().into(), 1, other.clone().into(), true);
                let target = self.names.get(&other).copied();
                l.name(&op).unwrap();
                // Two names of one inode stay as they are.
                if target != old {
                    self.names.remove(&name);
                    self.names.insert(other, old.unwrap());
                    let used = target.is_some_and(|t| l.handles.contains_key(&t));
                    self.note(match (target, used) {
                        (None, _) => "rename",
                        (_, true) => "rename over a file in use",
                        _ => "rename over a file",
                    });
                }
            }
            8 if old.is_some() && !self.names.contains_key(&other) => {
                l.name(&Op::Link(old.unwrap(), 1, other.clone().into()))
                    .unwrap();
                self.names.insert(other, old.unwrap());
                self.note("link");
            }
            9..=14 if !open.is_empty() => {
                let number = open[pick(open.len() as u64) as usize];
                let at = pick(90) * BLOCK + [0, 0, 1, 700, 4095][pick(5) as usize];
                let length = [100, 4096, 9_000, 40 * 4096][pick(4) as usize];
                let fill = pick(255) as u8 + 1;
                let op = match pick(11) {
                    0..=2 => FileOp::Write(at, vec![fill; length as usize]),
                    3 => FileOp::Preallocate(at, length, fill.is_multiple_of(2)),
                    4 => FileOp::Zero(at, length, fill.is_multiple_of(2)),
                    7 | 8 => {
                        self.room(l, pick);
                        FileOp::Truncate(at / 4)
                    }
                    5 => FileOp::Punch(at, length),
                    // Many items at once.
                    6 | 9 => {
                        let all = (0..38).map(|i| {
                            let at = (at / BLOCK + 2 * i) * BLOCK;
                            FileOp::Write(at, vec![fill; 4096])
                        });
                        let g = l.b.w.ctx.group;
                        let anchor = l.b.w.view().anchor(&mut [0; 4096]).unwrap();
                        let free = g.end() - g.data_start() - before.used.len() as u64;
                        let has_room = free > anchor.reserve_blocks + 90;
                        if has_room && before.pending(number).is_none() {
                            l.batch(number, &all.collect::<Vec<_>>());
                        }
                        return;
                    }
                    _ => FileOp::Truncate(at),
                };
                self.file(l, &before, number, &op);
                l.b.w.sheets = Sheets::new(250, 128);
            }
            15 if old.is_some() && !open.is_empty() => {
                // A plan that takes names and changes files, and then ends.
                let number = open[pick(open.len() as u64) as usize];
                let (opens, handle) = (&mut l.opens, &l.handles[&number][0]);
                let result: Result<(), _> = l.b.plan(|files, plan, _| {
                    name_with(files, plan, opens, &unlink(&name), 3)?;
                    let file = opens.file(handle).unwrap();
                    let _ = step(files, plan, file, &FileOp::Truncate(BLOCK), 3);
                    Err(FileError::NotRegular)
                });
                assert_eq!(result, Err(FileError::NotRegular));
                l.opens.settle();
                assert!(l.state() == before);
                self.note("dropped plan");
            }
            16 => {
                l.b.w.checkpoint();
                self.note("checkpoint");
            }
            _ => {
                self.room(l, pick);
                let waits = |(n, o): (&u64, &(u8, u64))| o.0 != 1 || !l.handles.contains_key(n);
                let work = before.orphans.iter().any(waits);
                let done = l.checked();
                l.b.w.sheets = Sheets::new(250, 128);
                assert!(work || matches!(done, Reclaimed::Idle));
                self.note(match done {
                    Reclaimed::Idle | Reclaimed::Passed => "nothing to reclaim",
                    Reclaimed::Part { .. } => "a part",
                    Reclaimed::Truncated { .. } => "the end of a truncate",
                    Reclaimed::Removed { .. } => "a removal",
                });
            }
        }
    }

    /// The room for released extents decides how much a step can do.
    fn room(&self, l: &mut L<'_, '_, '_, '_, '_, '_>, pick: &mut dyn FnMut(u64) -> u64) {
        let freed = [9, 12, 20, 128][pick(4) as usize];
        l.b.w.sheets = Sheets::new(250, freed);
    }

    /// An operation with all its chunks, as far as the group lets it.
    fn file(&mut self, l: &mut L<'_, '_, '_, '_, '_, '_>, start: &State, number: u64, op: &FileOp) {
        let mut left = op.clone();
        for chunk in 0..6 {
            let before = l.state();
            match l.chunk(number, &left) {
                Ok(done) => {
                    self.note("file operation");
                    let after = l.state();
                    if after.pending(number).is_some() && before.pending(number).is_none() {
                        assert!(matches!(op, FileOp::Truncate(_)));
                        self.note("long truncate");
                    }
                    // The worker finishes a long one.
                    if done == left.length() || matches!(op, FileOp::Truncate(_)) {
                        return;
                    }
                    left = left.after(done);
                }
                Err(FileError::Pending { inode }) => {
                    assert!(inode == number && before.pending(number).is_some());
                    assert!(l.state() == before && (chunk > 0 || before == *start));
                    self.note("pending");
                    return;
                }
                Err(FileError::Inode(NameError::Plan(PlanError::Resource(_)))) => {
                    assert!(l.state() == before);
                    l.b.w.sheets = Sheets::new(250, 128);
                }
                Err(FileError::Inode(NameError::Plan(PlanError::NoSpace { .. }))) => {
                    assert!(l.state() == before);
                    self.note("no space");
                    return;
                }
                Err(error) => panic!("{op:?}: {error:?}"),
            }
        }
    }
}

/// `sessions` with a power loss after each one, and all work done after the last.
pub fn live(
    mode: Mode,
    blocks: u64,
    sessions: usize,
    steps: usize,
    pick: &mut dyn FnMut(u64) -> u64,
) -> Life {
    let (mut image, ctx) = started(blocks, mode, 0);
    let mut life = Life::default();
    for _ in 0..sessions {
        let models = std::mem::take(&mut life.models);
        let (state, next) = lab(&image, &ctx, mode, |l| {
            // Contents come from before the restart, not from the blocks after it.
            l.b.models = models;
            for _ in 0..steps {
                let before = l.state();
                life.act(l, pick);
                let state = l.check(&before);
                life.check(l, &state);
            }
            life.models = l.b.models.clone();
            assert!(!l.b.w.writer.is_stopped());
            l.state()
        });
        let linked = life.linked();
        life.models.retain(|n, _| linked.contains(n));
        image = survives(&next, &ctx, &state);
    }
    let models = std::mem::take(&mut life.models);
    lab(&image, &ctx, mode, |l| {
        l.b.models = models;
        l.finish_checked();
        let state = l.state();
        life.check(l, &state);
        let numbers: BTreeSet<_> = state.inodes.keys().copied().filter(|n| *n > 1).collect();
        assert_eq!(numbers, life.linked());
        assert!(state.orphans.is_empty());
    });
    life
}

fn random(mode: Mode, seed: u64) {
    let mut rng = Rng(seed);
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    for round in 0..crate::world::sized(24) {
        let blocks = [2_000, 300, 72][round as usize % 3];
        let life = live(mode, blocks, 3, 90, &mut |n| rng.below(n));
        for (what, count) in life.seen {
            *seen.entry(what).or_insert(0) += count;
        }
    }
    println!("RANDOM LIVES,{mode:?},seed={seed:#x},{seen:?}");
    for what in [
        "unlink while in use",
        "rename over a file in use",
        "a part",
        "a removal",
    ] {
        assert!(seen.contains_key(what), "{what}");
    }
}

#[test]
fn random_lives_plain() {
    random(crate::bench::MODES[0], 0x3d41);
}

#[test]
fn random_lives_digests() {
    random(crate::bench::MODES[1], 0x3d42);
}

#[test]
fn random_lives_data_check() {
    random(crate::bench::MODES[2], 0x3d43);
}

/// Run `f` with these choices, one row for each step. All have to be in range and taken.
fn play<R>(rows: &[&[u64]], f: impl FnOnce(&mut dyn FnMut(u64) -> u64) -> R) -> R {
    let mut left = rows.concat().into_iter();
    let result = f(&mut |n| {
        let choice = left.next().expect("a choice");
        assert!(choice < n, "{choice} of {n}");
        choice
    });
    assert_eq!(left.next(), None, "a choice is left");
    result
}

/// Found by the fuzz target `format2_orphans` as `crash-564c9653579f6fcf8e0d8778bd1f9d7504f0ff97`.
/// A file without a name keeps all ordinary space, and the first name of the empty
/// directory needs a block.
#[test]
fn a_create_in_a_full_group_is_refused() {
    let rows: [&[u64]; 10] = [
        &[3, 4, 9, 1],
        &[4, 4, 13, 1],
        &[4, 4, 13, 1],
        // Create `n6`, open it, let the worker look, and remove the name.
        &[6, 6, 2],
        &[6, 6, 0],
        &[4, 5, 18, 0],
        &[6, 6, 6],
        // Two preallocations. The first takes all space down to the reserve and wants more.
        &[0, 2, 10, 0, 15, 0, 3, 0, 3],
        &[0, 4, 13, 0, 83, 3, 1, 203, 3],
        // Create `n0`.
        &[0, 6, 0],
    ];
    let room = Room {
        free: 36,
        reserve: 36,
        demand: 1,
    };
    // The power fails right after the refusal, or after a checkpoint that shows a working
    // writer. Then the reclamation removes `n6`. All with the checks of a life.
    let checkpoint: &[u64] = &[0, 0, 16];
    for more in [&[][..], &[checkpoint]] {
        let rows = [&rows[..], more].concat();
        let life = play(&rows, |pick| {
            live(crate::bench::DATA_CHECK, 72, 1, rows.len(), pick)
        });
        assert_eq!(life.refused, [("n0".to_owned(), room)]);
        let seen = |what| life.seen.get(what).copied().unwrap_or(0);
        assert_eq!(seen("a create without space"), 1);
        assert_eq!(seen("create"), 1);
        assert_eq!(seen("unlink while in use"), 1);
        assert_eq!(seen("no space"), 2);
        assert_eq!(seen("checkpoint"), more.len());
        assert!(life.names.is_empty() && life.models.is_empty());
    }
}

/// The same reserve does not stop a name that needs no block, and no other refusal passes
/// for a full group.
#[test]
fn a_name_without_a_new_block_fits_at_the_reserve() {
    let mode = crate::bench::DATA_CHECK;
    let (image, ctx) = started(72, mode, 0);
    let ((), image) = lab(&image, &ctx, mode, |l| {
        let mut life = Life::default();
        let mut act = |l: &mut L<'_, '_, '_, '_, '_, '_>, row: &[u64]| {
            let before = l.state();
            play(&[row], |pick| life.act(l, pick));
            let state = l.check(&before);
            life.check(l, &state);
        };
        // `n6` keeps its name, so the directory keeps its leaf.
        act(l, &[6, 6, 2]);
        act(l, &[6, 6, 0]);
        let number = *l.handles.keys().next().unwrap();
        let mut at = 0;
        let full = loop {
            match l.chunk(number, &FileOp::Preallocate(at * BLOCK, BLOCK, false)) {
                Ok(done) => at += done / BLOCK,
                Err(error) => break error,
            }
        };
        let before = l.state();
        let room = Room::of(l, &before);
        assert_eq!((room.free, room.demand), (room.reserve, 0));
        // Create `n0`, then a hard link `n1`.
        act(l, &[0, 6, 0]);
        act(l, &[6, 1, 8]);
        assert_eq!(l.state().used.len(), before.used.len());
        assert_eq!(life.names.len(), 3);
        assert!(life.refused.is_empty());

        // What the file got is right for a create that needs a block here, and for nothing else.
        let needs = Room { demand: 1, ..room };
        assert!(needs.refuses(&full), "{full:?}");
        assert!(!room.refuses(&full), "no block is needed");
        let error = |purpose, needed, free, promised, withheld| {
            FileError::Inode(NameError::Plan(PlanError::NoSpace {
                purpose,
                needed,
                free,
                promised,
                withheld,
            }))
        };
        let (free, reserve) = (room.free, room.reserve);
        assert!(needs.refuses(&error(Purpose::Ordinary, 1, free, 0, reserve)));
        for wrong in [
            error(Purpose::Overwrite, 1, free, 0, reserve),
            error(Purpose::TreeGrowth, 1, free, 0, reserve),
            error(Purpose::Deletion, 1, free, 0, reserve),
            error(Purpose::Ordinary, 2, free, 0, reserve),
            error(Purpose::Ordinary, 1, free - 1, 0, reserve),
            error(Purpose::Ordinary, 1, free, 1, reserve),
            error(Purpose::Ordinary, 1, free, 0, reserve + 1),
            FileError::NotRegular,
        ] {
            assert!(!needs.refuses(&wrong), "{wrong:?}");
        }
        // A refusal with enough blocks, whether it tells the true count or a small one.
        let plenty = Room { free: 60, ..needs };
        for free in [60, free] {
            assert!(!plenty.refuses(&error(Purpose::Ordinary, 1, free, 0, reserve)));
        }
    });
    crate::world::recovered(&image, &ctx);
}

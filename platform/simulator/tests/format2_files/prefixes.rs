// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A call that does a part of a range leaves behind what a call for that part
//! alone does. Each case runs twice from the same image: cut short by a full
//! table or a failed read, and then with ample memory for just the bytes that
//! the first run has reported. The two are compared with each other, so that no
//! model has to know when the last block of the file needs a change.

use crate::{
    bench::{Bench, MODES, Mode, id, started, step, survives, with},
    bounds::{AMPLE, Memory, Trace, swept, trace},
    cuts::row,
    desk::Sheets,
    generated::{bytes, random_op},
    model::{BLOCK, FileOp},
    rig::Rng,
    world::{State, open_with},
};
use astrafs_core::format2::{
    Context,
    alloc::PlanError,
    names::NameError,
    query::{FileError, OpenFile},
};
use astrafs_simulator::{Edge, Fault, Image, SimError, Simulator};
use std::collections::BTreeMap;

fn write(at: u64, blocks: usize) -> FileOp {
    FileOp::Write(at * BLOCK, bytes(&mut Rng(at + 1), blocks * 4096))
}

fn part(op: &FileOp, done: u64) -> FileOp {
    match op {
        FileOp::Write(at, bytes) => FileOp::Write(*at, bytes[..done as usize].to_vec()),
        FileOp::Preallocate(at, _, keep) => FileOp::Preallocate(*at, done, *keep),
        FileOp::Zero(at, _, keep) => FileOp::Zero(*at, done, *keep),
        FileOp::Punch(at, _) => FileOp::Punch(*at, done),
        FileOp::Truncate(size) => FileOp::Truncate(*size),
    }
}

/// What a run leaves behind: in the plan, after the commit, after a power loss
/// and after a checkpoint.
#[derive(PartialEq)]
pub struct After {
    plan: Trace,
    state: State,
    pending: Image,
    at_rest: Image,
}

struct Run {
    result: Result<u64, FileError<SimError>>,
    /// `None` if the plan could only be dropped.
    after: Option<After>,
}

/// No table of this size ends a chunk.
pub const WIDE: Memory = Memory {
    freed: 512,
    runs: 512,
    ..AMPLE
};

/// `first` and `op` in one plan with this memory. `fail` breaks one device
/// operation of `op`. Returns `None` if it had fewer, or if `first` needs more
/// memory itself.
fn run(
    (image, ctx, mode): (&Image, &Context, Mode),
    memory: Memory,
    first: &[FileOp],
    op: Option<&FileOp>,
    fail: Option<usize>,
) -> Option<Run> {
    let mut sim = Simulator::reopen(image.clone());
    let done = open_with(&mut sim, ctx, mode.order, memory.runs, |w| {
        let b = &mut Bench::new(w);
        b.learn(2);
        let before = b.w.state();
        b.w.sheets = Sheets::new(memory.images, memory.freed);
        b.table = vec![(0, 0); memory.pages];
        let mut seen = None;
        let committed = b.plan(|files, plan, open| {
            seen = None;
            let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
            for op in first {
                if step(files, plan, file, op, 7)? != op.length() {
                    return Err(FileError::NotRegular);
                }
            }
            let at = files.device.trace().len();
            if let Some(skip) = fail {
                let fault = Fault::Io(Edge::Before);
                files.device.inject_at(at + skip, fault).unwrap();
            }
            let result = op.map_or(Ok(0), |op| step(files, plan, file, op, 8));
            if fail.is_some_and(|s| files.device.trace().len() <= at + s) {
                return Err(FileError::NotRegular);
            }
            let unfinished = |e: &FileError<SimError>| {
                matches!(e, FileError::Inode(NameError::Plan(PlanError::Unfinished)))
            };
            let probe = step(files, plan, file, &FileOp::Write(0, Vec::new()), 8);
            let spoiled = probe.as_ref().is_err_and(unfinished);
            // A failed read can hit between two changes. Then no bytes are reported.
            assert!(!spoiled || result.is_err());
            let kept = (!spoiled).then(|| trace(files, plan, file));
            seen = Some((result, kept));
            if spoiled {
                return Err(FileError::NotRegular);
            }
            Ok(plan.sequence())
        });
        let (result, kept) = seen?;
        let Some(plan) = kept else {
            return Some((result, None));
        };
        let sequence = committed.unwrap();
        let model = b.models.get_mut(&2).unwrap();
        for op in first {
            model.apply(op, op.length(), sequence);
        }
        if let (Ok(done), Some(op)) = (&result, op) {
            model.apply(op, *done, sequence);
        }
        Some((result, Some((plan, b.check(&before)))))
    });
    let (result, after) = done?;
    let after = after.map(|(plan, state)| {
        let pending = sim.into_durable();
        survives(&pending, ctx, &state);
        let ((), at_rest) = with(&pending, ctx, mode, |b| {
            b.w.checkpoint();
        });
        survives(&at_rest, ctx, &state);
        After {
            plan,
            state,
            pending,
            at_rest,
        }
    });
    Some(Run { result, after })
}

/// What the prefixes of one operation leave behind alone, by their length.
pub type Alone = BTreeMap<Option<u64>, After>;

#[derive(Default, Debug)]
pub struct Seen {
    pub whole: u32,
    pub short: u32,
    pub refused: u32,
    pub dropped: u32,
    pub wrong: u32,
}

/// Compare one run with its own prefix. Returns the bytes done, or `None` if the
/// run needs more memory for what comes first or has fewer reads.
pub fn compare(
    what: &str,
    group: (&Image, &Context, Mode),
    memory: Memory,
    first: &[FileOp],
    op: &FileOp,
    fail: Option<usize>,
    (seen, alone): (&mut Seen, &mut Alone),
) -> Option<u64> {
    let own = run(group, memory, first, Some(op), fail)?;
    let Some(after) = own.after else {
        seen.dropped += 1;
        return Some(0);
    };
    let done = own.result.as_ref().ok().copied();
    match done {
        Some(n) if n == op.length() => seen.whole += 1,
        Some(n) => {
            assert!(n > 0, "{what}");
            seen.short += 1;
        }
        None => seen.refused += 1,
    }
    let bytes = done.unwrap_or(0);
    let other = alone.entry(done).or_insert_with(|| {
        let alone = done.map(|n| part(op, n));
        let other = run(group, WIDE, first, alone.as_ref(), None).unwrap();
        assert_eq!(other.result.unwrap(), bytes);
        other.after.unwrap()
    });
    if after != *other {
        seen.wrong += 1;
        println!(
            "PREFIX,{what},{:?},{memory:?},fail={fail:?},done={done:?},record={},data={},\
             released={},images={},sequence={},state={}",
            group.2,
            after.plan.record == other.plan.record,
            after.plan.data == other.plan.data,
            after.plan.released == other.plan.released,
            after.plan.images == other.plan.images,
            after.plan.sequence == other.plan.sequence,
            after.state == other.state
        );
    }
    Some(bytes)
}

/// The reported file: a written block, a hole, one byte.
fn reported() -> Vec<FileOp> {
    vec![write(0, 1), FileOp::Write(2 * BLOCK, vec![9])]
}

fn homes(mode: Mode, ops: &[FileOp]) -> (Image, Context) {
    let (image, ctx) = started(900, mode, 1);
    let ((), image) = with(&image, &ctx, mode, |b| {
        for op in ops {
            b.run(2, op).unwrap();
        }
        b.w.checkpoint();
    });
    (image, ctx)
}

/// Two slots for new runs. One hole takes them, and the old tail may not
/// have used them up before, let alone have changed for nothing.
#[test]
fn the_reported_prefix_leaves_the_tail_alone() {
    let mut seen = Seen::default();
    for mode in MODES {
        let (image, ctx) = homes(mode, &reported());
        let op = FileOp::Preallocate(0, 4 * BLOCK, false);
        let mut alone = Alone::new();
        for runs in 1..6 {
            let memory = Memory { runs, ..AMPLE };
            let done = compare(
                "reported",
                (&image, &ctx, mode),
                memory,
                &[],
                &op,
                None,
                (&mut seen, &mut alone),
            );
            println!("PREFIX,reported,{mode:?},runs={runs},done={done:?}");
        }
    }
    assert_eq!(seen.wrong, 0, "{seen:?}");
}

struct Case {
    what: &'static str,
    homes: Vec<FileOp>,
    first: Vec<FileOp>,
    op: FileOp,
}

fn cases() -> Vec<Case> {
    let kept = |at: u64, n: u64| FileOp::Preallocate(at * BLOCK, n * BLOCK, true);
    let grown = |at: u64, n: u64| FileOp::Preallocate(at * BLOCK, n * BLOCK, false);
    let zero = |at: u64, n: u64, keep| FileOp::Zero(at * BLOCK, n * BLOCK, keep);
    let tail = |at: u64| FileOp::Write(at * BLOCK, vec![9; 100]);
    // Holes at 1, 3 and 5, the size inside block 6.
    let holes = || vec![write(0, 1), write(2, 1), write(4, 1), tail(6)];
    // 100 items, more than one leaf has. The last block is a part.
    let apart = || {
        let blocks = (0..99).map(|i| write(2 * i, 1));
        blocks.chain([tail(198)]).collect::<Vec<_>>()
    };
    let case = |what, homes, first, op| Case {
        what,
        homes,
        first,
        op,
    };
    vec![
        case("holes before the tail", holes(), vec![], grown(0, 12)),
        case("the size stays", holes(), vec![], kept(0, 12)),
        case(
            "an allocated prefix",
            vec![write(0, 3), tail(4)],
            vec![],
            grown(0, 9),
        ),
        case(
            "up to the byte before the end",
            holes(),
            vec![],
            FileOp::Preallocate(0, 6 * BLOCK + 99, false),
        ),
        case(
            "up to the end",
            holes(),
            vec![],
            FileOp::Preallocate(0, 6 * BLOCK + 100, false),
        ),
        case(
            "one byte past the end",
            holes(),
            vec![],
            FileOp::Preallocate(BLOCK + 7, 5 * BLOCK + 94, false),
        ),
        case(
            "blocks past the end are there",
            vec![write(0, 1), tail(2), kept(3, 2), kept(7, 1)],
            vec![],
            grown(3, 9),
        ),
        case(
            "the tail is a hole",
            vec![write(0, 1), FileOp::Truncate(3 * BLOCK + 9)],
            vec![],
            grown(0, 9),
        ),
        case(
            "the tail is unwritten",
            vec![write(0, 1), FileOp::Truncate(3 * BLOCK + 9), kept(3, 1)],
            vec![],
            grown(0, 9),
        ),
        case(
            "after other operations",
            holes(),
            vec![write(2, 1), tail(6), FileOp::Punch(0, BLOCK)],
            grown(0, 12),
        ),
        case(
            "a tail of this plan",
            vec![write(0, 1)],
            vec![write(2, 2), FileOp::Truncate(3 * BLOCK + 50)],
            grown(0, 9),
        ),
        case("zeros over the end", holes(), vec![], zero(0, 12, false)),
        case("zeros, the size stays", holes(), vec![], zero(1, 9, true)),
        case(
            "zeros past the end",
            vec![write(0, 1), tail(2), kept(4, 2)],
            vec![],
            zero(4, 6, false),
        ),
        case("a write over the end", holes(), vec![], write(1, 9)),
        case("a write past the end", holes(), vec![], write(8, 4)),
        case("over many leaves", apart(), vec![], grown(0, 300)),
        case(
            "over many leaves, up to 100",
            apart(),
            vec![],
            grown(0, 100),
        ),
        case("a write over many leaves", apart(), vec![], write(60, 200)),
        case(
            "a punch over many leaves",
            apart(),
            vec![],
            FileOp::Punch(9, 300 * BLOCK),
        ),
        case(
            "zeros over many leaves",
            apart(),
            vec![],
            FileOp::Zero(9, 300 * BLOCK, false),
        ),
        case(
            "a punch over the end",
            holes(),
            vec![],
            FileOp::Punch(9, 12 * BLOCK),
        ),
    ]
}

/// Each table of the plan at growing sizes until the call does as much as with
/// ample ones.
#[test]
fn every_shortage_leaves_a_plain_prefix() {
    type Pick = fn(&mut Memory) -> &mut usize;
    let tables: [(&str, Pick, usize); 3] = [
        ("pages", |m| &mut m.pages, 0),
        ("released", |m| &mut m.freed, 0),
        ("runs", |m| &mut m.runs, 1),
    ];
    let mut seen = Seen::default();
    for mode in swept().iter().copied() {
        for c in cases() {
            let (image, ctx) = homes(mode, &c.homes);
            // The budget of a chunk can end it too.
            let ample = run((&image, &ctx, mode), WIDE, &c.first, Some(&c.op), None);
            let most = ample.unwrap().result.unwrap();
            let mut alone = Alone::new();
            for (table, get, from) in tables {
                let mut whole = 0;
                let mut last = 0;
                // Each size at first, then larger steps.
                let first = if cfg!(debug_assertions) { 5 } else { 12 };
                let sizes = (0..first).chain([20, 40, 90, 200, 420, 512]);
                for size in sizes.filter(|s| *s >= from) {
                    let mut memory = WIDE;
                    *get(&mut memory) = size;
                    let what = format!("{}, {table}={size}", c.what);
                    let group = (&image, &ctx, mode);
                    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let mut own = Seen::default();
                        let done = compare(
                            &what,
                            group,
                            memory,
                            &c.first,
                            &c.op,
                            None,
                            (&mut own, &mut alone),
                        );
                        (done, own)
                    }));
                    let Ok((done, own)) = done else {
                        // The operations before lack memory.
                        assert!(!c.first.is_empty(), "{what}");
                        continue;
                    };
                    let done = done.unwrap_or(0);
                    seen.whole += own.whole;
                    seen.short += own.short;
                    seen.refused += own.refused;
                    seen.wrong += own.wrong;
                    // More memory never does less.
                    assert!(done >= last, "{what}: {done} after {last}");
                    last = done;
                    whole += u32::from(done == most);
                    if whole == 2 {
                        break;
                    }
                }
                assert_eq!(whole, 2, "{}: {table}", c.what);
            }
        }
    }
    println!("PREFIXES,shortages,{seen:?}");
    assert_eq!(seen.wrong, 0);
    assert!(seen.short > 0 && seen.refused > 0);
}

/// A read of the call fails, before and after it has done something: each of the
/// first 20, then every seventh, or in a debug build every fortieth.
#[test]
fn every_failed_read_leaves_a_plain_prefix() {
    let mut seen = Seen::default();
    for mode in swept().iter().copied() {
        for c in cases() {
            let (image, ctx) = homes(mode, &c.homes);
            let mut alone = Alone::new();
            let pace = if cfg!(debug_assertions) { 40 } else { 7 };
            for skip in (0..20).chain((20..).step_by(pace)) {
                let group = (&image, &ctx, mode);
                let what = c.what;
                let done = compare(
                    what,
                    group,
                    AMPLE,
                    &c.first,
                    &c.op,
                    Some(skip),
                    (&mut seen, &mut alone),
                );
                if done.is_none() {
                    break;
                }
            }
        }
    }
    println!("PREFIXES,failed reads,{seen:?}");
    assert_eq!(seen.wrong, 0);
    assert!(seen.short > 0 && seen.refused > 0);
}

/// The range goes on into an item that passes the end of its leaf. If the bytes
/// behind it are refused, it may not have been cut.
#[test]
fn a_cut_is_no_part_of_a_prefix() {
    let mut seen = Seen::default();
    for mode in swept().iter().copied() {
        for (before, next) in [(0, 91), (2, 40), (2, 91)] {
            let (image, ctx) = row(mode, before, next, 0);
            let group = (&image, &ctx, mode);
            let length = (before + 2) * BLOCK;
            for op in [
                FileOp::Punch(0, length),
                FileOp::Zero(0, length, true),
                write(0, before as usize + 2),
            ] {
                let mut alone = Alone::new();
                let mut check = |memory, fail| {
                    let what = format!("cut, before={before}, next={next}");
                    let seen = (&mut seen, &mut alone);
                    compare(&what, group, memory, &[], &op, fail, seen)
                };
                for size in 0..12 {
                    check(
                        Memory {
                            pages: size,
                            ..WIDE
                        },
                        None,
                    );
                    check(
                        Memory {
                            freed: size,
                            ..WIDE
                        },
                        None,
                    );
                    check(
                        Memory {
                            runs: size + 1,
                            ..WIDE
                        },
                        None,
                    );
                }
                let mut reads = 0;
                while check(WIDE, Some(reads)).is_some() {
                    reads += 1;
                }
                assert!(reads > 5);
            }
        }
    }
    println!("PREFIXES,cuts,{seen:?}");
    assert_eq!(seen.wrong, 0);
    assert!(seen.short > 0 && seen.refused > 0);
}

/// Random files, operations and tables.
#[test]
fn random_prefixes_are_plain() {
    const SEED: u64 = 0x3c51;
    let mut rng = Rng(SEED);
    let mut seen = Seen::default();
    let mut kinds = BTreeMap::new();
    let rounds = crate::world::sized(900);
    for round in 0..rounds {
        let mode = MODES[round as usize % 3];
        let blocks = [6, 20, 40][rng.below(3) as usize];
        let mut size = 0;
        let mut random = |rng: &mut Rng, most: u64| -> Vec<FileOp> {
            (0..rng.below(most))
                .map(|_| {
                    let op = random_op(rng, blocks, size);
                    if let FileOp::Write(at, bytes) = &op {
                        size = size.max(at + bytes.len() as u64);
                    }
                    op
                })
                .collect()
        };
        let stored = random(&mut rng, 9);
        let first = random(&mut rng, 3);
        let op = match rng.below(2) {
            0 => random(&mut rng, 2).pop(),
            _ => {
                let at = rng.below(blocks * BLOCK / 2);
                Some(FileOp::Preallocate(at, blocks * BLOCK - at, false))
            }
        };
        let Some(op) = op.filter(|o| o.length() > 0) else {
            continue;
        };
        let (image, ctx) = homes(mode, &stored);
        let memory = Memory {
            pages: [512, 1, 3, 9][rng.below(4) as usize],
            freed: [256, 2, 5, 9][rng.below(4) as usize],
            runs: [64, 2, 4, 7][rng.below(4) as usize],
            ..AMPLE
        };
        let what = format!("round {round}");
        let group = (&image, &ctx, mode);
        if run(group, memory, &first, None, None).is_none() {
            continue;
        }
        compare(
            &what,
            group,
            memory,
            &first,
            &op,
            None,
            (&mut seen, &mut Alone::new()),
        );
        let kind = match op {
            FileOp::Write(..) => "write",
            FileOp::Preallocate(..) => "preallocate",
            FileOp::Zero(..) => "zero",
            _ => "punch",
        };
        *kinds.entry(kind).or_insert(0) += 1;
    }
    println!("PREFIXES,seed={SEED:#x},random,{seen:?},{kinds:?}");
    assert_eq!(seen.wrong, 0);
    assert!(seen.short > 0 && seen.refused > 0);
}

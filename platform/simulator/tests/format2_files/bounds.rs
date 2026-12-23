// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Refusals before any progress leave no trace, a truncate knows its needs
//! before it starts, and the budgets count what a chunk really touches. The
//! counts here come from the blocks before and after the commit, not from the
//! plan.

use crate::{
    bench::{Bench, MODES, Mode, PLAIN, Tools, clean, id, started, step, with},
    desk::Sheets,
    generated::{any_shape, bytes, random_op},
    graft::{Ext, Shape, crowd, deeper, graft, graft_at, stacked},
    model::{BLOCK, FileOp},
    rig::{Heap, Rng},
    world::{PURPOSES, open_with, state_of},
};
use astrafs_core::{
    Block, ReadBlocks,
    format2::{
        Context,
        alloc::{Converted, Plan, PlanError},
        inode::InodeRecord,
        journal::storage::Resource,
        names::NameError,
        query::{FileError, OpenFile},
        tree::{inode_root, lookup},
    },
};
use astrafs_simulator::{Edge, Fault, Image, SimError, Simulator};
use std::collections::BTreeMap;

type Failed = FileError<SimError>;

const BITS: u64 = 32_224;

fn write(at: u64, blocks: usize) -> FileOp {
    FileOp::Write(at * BLOCK, bytes(&mut Rng(at + 1), blocks * 4096))
}

pub const fn plan_error(e: &Failed) -> Option<&PlanError<SimError>> {
    match e {
        FileError::Inode(NameError::Plan(e)) => Some(e),
        _ => None,
    }
}

/// Everything that a refused operation must leave as it was.
#[derive(Debug, PartialEq)]
pub struct Trace {
    pub images: usize,
    pub limit: usize,
    pub released: Vec<(u64, u32)>,
    pub converted: Vec<Converted>,
    pub drawn: Vec<(u64, u64)>,
    pub data: Vec<(u64, Block)>,
    pub sequence: u64,
    pub pending: bool,
    pub record: InodeRecord,
    pub bytes: Vec<u8>,
}

pub fn trace<D: ReadBlocks>(
    files: &mut Tools<'_, '_, '_, '_, D>,
    plan: &Plan<'_, Heap>,
    file: &OpenFile,
) -> Trace
where
    D::Error: core::fmt::Debug + PartialEq,
{
    let record = {
        let mut page = [0; 4096];
        let mut view = plan.view(files.device, files.writer).unwrap();
        let anchor = view.anchor(&mut page).unwrap();
        let number = file.id().number;
        lookup(&mut view, &inode_root(&anchor), number, &mut page)
            .unwrap()
            .item
            .unwrap()
    };
    let mut out = vec![0; record.size.min(1 << 20) as usize];
    let done = files.read(Some(plan), file, 0, &mut out).unwrap();
    assert_eq!(done, out.len());
    Trace {
        images: plan.images(),
        limit: plan.limit(),
        released: plan.released().to_vec(),
        converted: plan.converted().to_vec(),
        drawn: PURPOSES.iter().map(|p| plan.drawn(*p)).collect(),
        data: files.data.blocks().map(|(b, page)| (b, *page)).collect(),
        sequence: file.sequence(),
        pending: file.is_pending(),
        record,
        bytes: out,
    }
}

/// Every mode, or in a debug build one. The optimized run of the same tests has
/// all.
pub const fn swept() -> &'static [Mode] {
    if cfg!(debug_assertions) {
        &[crate::bench::DATA_CHECK]
    } else {
        &MODES
    }
}

/// Memory of a plan and of the ledger, for exact boundaries.
#[derive(Clone, Copy, Debug)]
pub struct Memory {
    pub pages: usize,
    pub freed: usize,
    pub runs: usize,
    pub images: usize,
}

pub const AMPLE: Memory = Memory {
    pages: 512,
    freed: 256,
    runs: 64,
    images: 250,
};

#[derive(Debug)]
struct Tried {
    result: Result<u64, Failed>,
    /// The trace is as before, and the plan can go on.
    clean: bool,
    released: usize,
}

/// `first` and then `op` in one plan with this memory. If `op` is refused, the
/// plan is committed without it and everything is checked. `fail` breaks one
/// device operation of `op`. Returns `None` if it had fewer.
fn attempt(
    image: &Image,
    ctx: &Context,
    mode: Mode,
    memory: Memory,
    first: &[FileOp],
    op: &FileOp,
    fail: Option<usize>,
) -> Option<Tried> {
    let mut sim = Simulator::reopen(image.clone());
    open_with(&mut sim, ctx, mode.order, memory.runs, |w| {
        let b = &mut Bench::new(w);
        b.learn(2);
        let before = b.w.state();
        b.w.sheets = Sheets::new(memory.images, memory.freed);
        b.table = vec![(0, 0); memory.pages];
        let mut tried = None;
        let committed = b.plan(|files, plan, open| {
            let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
            for op in first {
                assert_eq!(step(files, plan, file, op, 7)?, op.length());
            }
            let old = trace(files, plan, file);
            let at = files.device.trace().len();
            if let Some(skip) = fail {
                let fault = Fault::Io(Edge::Before);
                files.device.inject_at(at + skip, fault).unwrap();
            }
            let result = step(files, plan, file, op, 8);
            if fail.is_some_and(|s| files.device.trace().len() <= at + s) {
                return Err(FileError::NotRegular);
            }
            assert!(!files.writer.is_stopped());
            let spoiled = matches!(
                step(files, plan, file, &FileOp::Write(0, Vec::new()), 8),
                Err(FileError::Inode(NameError::Plan(PlanError::Unfinished)))
            );
            let clean = !spoiled && trace(files, plan, file) == old;
            tried = Some(Tried {
                result,
                clean,
                released: plan.released().len(),
            });
            let t = tried.as_ref().unwrap();
            if t.result.is_err() && !t.clean {
                return Err(FileError::NotRegular);
            }
            Ok(plan.sequence())
        });
        let t = tried?;
        if t.result.is_err() && !t.clean {
            return Some(t);
        }
        let sequence = committed.unwrap();
        let model = b.models.get_mut(&2).unwrap();
        for op in first {
            model.apply(op, op.length(), sequence);
        }
        if let Ok(done) = t.result {
            model.apply(op, done, sequence);
        }
        b.check(&before);
        if t.result.is_err() {
            // With enough memory and a good device the same call goes through.
            b.w.sheets = Sheets::new(250, 256);
            b.table = vec![(0, 0); 512];
            if memory.runs >= 16 {
                b.checked(2, op);
            }
        }
        Some(t)
    })
}

/// What a file is before the plan, what the plan does first, and the call.
struct Growth {
    what: &'static str,
    homes: Vec<FileOp>,
    first: Vec<FileOp>,
    op: FileOp,
}

fn growths() -> Vec<Growth> {
    let one = || vec![FileOp::Write(0, vec![9])];
    let reserve = |at: u64, n: u64| FileOp::Preallocate(at * BLOCK, n * BLOCK, false);
    let zero = |at: u64, n: u64| FileOp::Zero(at * BLOCK, n * BLOCK, false);
    let mut out = vec![
        Growth {
            what: "one byte, then one past the block",
            homes: one(),
            first: vec![],
            op: FileOp::Write(4096, vec![1]),
        },
        Growth {
            what: "the same after another operation",
            homes: vec![FileOp::Write(0, vec![9; 5000])],
            first: vec![write(0, 1)],
            op: FileOp::Write(3 * BLOCK, vec![1]),
        },
        Growth {
            what: "a tail that this plan has written and cut",
            homes: one(),
            first: vec![write(0, 2), FileOp::Truncate(BLOCK + 9)],
            op: write(4, 3),
        },
        Growth {
            what: "preallocation",
            homes: one(),
            first: vec![],
            op: reserve(5, 3),
        },
        Growth {
            what: "zeros",
            homes: one(),
            first: vec![],
            op: zero(5, 3),
        },
        Growth {
            what: "a longer size",
            homes: one(),
            first: vec![],
            op: FileOp::Truncate(3 * BLOCK),
        },
    ];
    // A tail in a mapping that the new version of the block moves into a tree.
    out.push(Growth {
        what: "a tail that makes a tree",
        homes: vec![
            write(0, 1),
            write(2, 1),
            FileOp::Write(3 * BLOCK, vec![3; 9]),
        ],
        first: vec![],
        op: write(9, 2),
    });
    out
}

fn homes_of(mode: Mode, homes: &[FileOp]) -> (Image, Context) {
    let (image, ctx) = started(300, mode, 1);
    let ((), image) = with(&image, &ctx, mode, |b| {
        for op in homes {
            b.run(2, op).unwrap();
        }
        b.w.checkpoint();
    });
    (image, ctx)
}

/// One size in [`Memory`].
type Pick = fn(&mut Memory) -> &mut usize;

/// Shrink one table until the call is refused. Every refusal is clean, and the
/// smallest table that works works for all larger ones.
fn sweep(
    what: &str,
    image: &Image,
    ctx: &Context,
    mode: Mode,
    first: &[FileOp],
    op: &FileOp,
    refusals: &mut BTreeMap<&'static str, u32>,
) {
    let tables: [(&'static str, Pick, usize); 4] = [
        ("pages", |m| &mut m.pages, 0),
        ("releases", |m| &mut m.freed, 0),
        ("runs", |m| &mut m.runs, 1),
        ("images", |m| &mut m.images, 90),
    ];
    for (table, get, from) in tables {
        let mut works = 0;
        for size in from..from + 40 {
            let mut memory = AMPLE;
            *get(&mut memory) = size;
            // The first operations need some memory themselves.
            let enough = std::panic::catch_unwind(|| {
                attempt(
                    image,
                    ctx,
                    mode,
                    memory,
                    first,
                    &FileOp::Write(0, vec![]),
                    None,
                )
            });
            if !first.is_empty() && !matches!(&enough, Ok(Some(t)) if t.result.is_ok()) {
                continue;
            }
            let t = attempt(image, ctx, mode, memory, first, op, None).unwrap();
            match t.result {
                Ok(done) => {
                    assert!(done > 0 || op.length() == 0);
                    works += 1;
                }
                Err(error) => {
                    if !t.clean {
                        println!("REFUSAL,{what},{mode:?},{table}={size},{error:?},not clean");
                    }
                    assert!(t.clean, "{what}: {table}={size}: {error:?}");
                    assert_eq!(works, 0, "{what}: {table}={size} is too small again");
                    assert!(plan_error(&error).is_some(), "{error:?}");
                    *refusals.entry(table).or_default() += 1;
                }
            }
            if works == 3 {
                break;
            }
        }
        assert!(works > 0, "{what}: {table}");
    }
}

/// A write past the end first clears the last block. If the write itself is
/// refused then, nothing of that may stay.
#[test]
fn the_reported_refusal_leaves_no_trace() {
    for mode in MODES {
        let (image, ctx) = homes_of(mode, &[FileOp::Write(0, vec![9])]);
        let op = FileOp::Write(4096, vec![1]);
        let memory = Memory { pages: 1, ..AMPLE };
        let t = attempt(&image, &ctx, mode, memory, &[], &op, None).unwrap();
        println!("REFUSAL,reported,{mode:?},{:?},clean={}", t.result, t.clean);
        assert!(matches!(
            plan_error(&t.result.unwrap_err()),
            Some(PlanError::Resource(r)) if r.resource == Resource::Pages
        ));
        assert!(t.clean);
    }
}

/// The same for each table, for each kind of growth and inside plans that
/// have done something before.
#[test]
fn refusals_before_progress_leave_no_trace() {
    let mut refusals = BTreeMap::new();
    for mode in swept().iter().copied() {
        for g in growths() {
            let (image, ctx) = homes_of(mode, &g.homes);
            sweep(g.what, &image, &ctx, mode, &g.first, &g.op, &mut refusals);
        }
    }
    println!("REFUSED,{refusals:?}");
}

/// Items that go on behind the first key of the next leaf.
fn crossing(mode: Mode) -> (Image, Context) {
    let (image, ctx) = started(300, mode, 1);
    let first = ctx.group.data_start() + 100;
    let shape = Shape::Node(
        0,
        vec![
            Shape::Leaf(0, vec![(0, first, 2, true), (4, first + 10, 8, true)]),
            // The key of the second leaf lies inside the item before it.
            Shape::Leaf(
                8,
                vec![(14, first + 30, 2, true), (18, first + 40, 1, false)],
            ),
            Shape::Leaf(
                30,
                vec![(30, first + 50, 4, true), (36, first + 60, 1, true)],
            ),
        ],
    );
    let top = ctx.group.end() - 1;
    let image = graft(&image, &ctx, 2, 36 * BLOCK + 77, &shape, top);
    (image, ctx)
}

/// An item is cut at the end of its leaf's keys before the operation. A
/// refusal after that cut undoes it.
#[test]
fn refusals_after_a_cut_leave_no_trace() {
    let mut refusals = BTreeMap::new();
    for mode in swept().iter().copied() {
        let (image, ctx) = crossing(mode);
        for (what, op) in [
            ("write", write(9, 1)),
            ("punch", FileOp::Punch(5 * BLOCK, 5 * BLOCK)),
            ("zero", FileOp::Zero(6 * BLOCK, 4 * BLOCK, true)),
            ("far write", write(40, 1)),
        ] {
            sweep(what, &image, &ctx, mode, &[], &op, &mut refusals);
            sweep(
                what,
                &image,
                &ctx,
                mode,
                &[write(31, 1)],
                &op,
                &mut refusals,
            );
        }
    }
    println!("REFUSED,after a cut,{refusals:?}");
}

/// A device read fails once inside each growth and each cut. If the call
/// returns the error, the plan is as before or can only be dropped. The first
/// is the rule unless the tree of the request itself was being changed.
#[test]
fn failed_reads_before_progress_leave_no_trace() {
    let (mut undone, mut spoiled) = (0, 0);
    for mode in swept().iter().copied() {
        let mut cases: Vec<_> = growths()
            .into_iter()
            .map(|g| (homes_of(mode, &g.homes), g.first, g.op, g.what))
            .collect();
        for op in [
            write(9, 1),
            FileOp::Punch(5 * BLOCK, 5 * BLOCK),
            write(40, 1),
        ] {
            cases.push((crossing(mode), vec![], op, "crossing"));
        }
        for ((image, ctx), first, op, what) in cases {
            for skip in 0.. {
                let Some(t) = attempt(&image, &ctx, mode, AMPLE, &first, &op, Some(skip)) else {
                    break;
                };
                if t.result.is_err() {
                    if t.clean {
                        undone += 1;
                    } else {
                        println!("NOT CLEAN,{what},{mode:?},read={skip},{:?}", t.result);
                        spoiled += 1;
                    }
                }
            }
        }
    }
    println!("FAILED READS,undone={undone},plans dropped={spoiled}");
    assert!(undone > 0);
    // Reads between two changes of one tree: the plan has a part of a step.
    assert!(spoiled * 4 < undone, "{spoiled} of {undone}");
}

/// Metadata of the file and all bitmap blocks, as acknowledged.
pub struct Touched {
    leaves: BTreeMap<u64, Block>,
    bitmaps: Vec<Block>,
}

pub fn snapshot(b: &mut Bench<'_, '_, '_, '_, Simulator>) -> Touched {
    let state = b.w.state();
    let g = b.w.ctx.group;
    let mut read = |home| match b.w.writer.pinned(home) {
        Some(block) => *block,
        None => {
            let mut out = [0; 4096];
            b.w.device.read(home, &mut out).unwrap();
            out
        }
    };
    let leaves = state.files[&2].leaf_blocks.iter();
    Touched {
        leaves: leaves.map(|a| (*a, read(*a))).collect(),
        bitmaps: (0..g.bitmap_blocks())
            .map(|k| read(g.bitmap_start() + k))
            .collect(),
    }
}

/// Leaves changed, new or gone, and bitmap blocks changed.
pub fn touched(old: &Touched, new: &Touched) -> (usize, usize) {
    let gone = old.leaves.keys().filter(|a| !new.leaves.contains_key(a));
    let changed = new
        .leaves
        .iter()
        .filter(|(a, page)| old.leaves.get(a) != Some(page));
    let bitmaps = old.bitmaps.iter().zip(&new.bitmaps).filter(|(a, b)| a != b);
    (gone.count() + changed.count(), bitmaps.count())
}

/// Run `op` in chunks and measure each.
fn measured(
    b: &mut Bench<'_, '_, '_, '_, Simulator>,
    what: &str,
    op: &FileOp,
) -> Vec<(usize, usize, usize)> {
    let mut left = op.clone();
    let mut out = Vec::new();
    let mut old = snapshot(b);
    loop {
        let done = b.chunk(2, &left).unwrap();
        let new = snapshot(b);
        let (leaves, bitmaps) = touched(&old, &new);
        out.push((b.last.images, leaves, bitmaps));
        println!(
            "TOUCHED,{what},images={},leaves={leaves},bitmaps={bitmaps}",
            b.last.images
        );
        old = new;
        if done == left.length() {
            return out;
        }
        assert!(done > 0);
        left = left.after(done);
    }
}

/// Leaves with one block each, `gap` apart, physical blocks one after the other.
fn row(first: u64, leaves: u64) -> Vec<Shape> {
    (0..leaves)
        .map(|i| Shape::Leaf(4 * i, vec![(4 * i, first + i, 1, true)]))
        .collect()
}

/// Ten leaves with one block each, one after the other on the device. The
/// releases of data and of leaves alternate, so the ten do not join. The least
/// table that works is what the truncate says it needs, and one slot less is
/// refused before any change.
#[test]
fn a_truncate_counts_its_release_slots() {
    for mode in swept().iter().copied() {
        let (image, ctx) = started(700, mode, 1);
        let first = ctx.group.data_start() + 100;
        let top = ctx.group.end() - 1;
        let put = |what: &str, shape: Shape| {
            // The first leaf lies right before the block of the second.
            let place = (what == "data behind the first leaf").then_some(top - 10);
            graft_at(&image, &ctx, 2, 400 * BLOCK, &shape, top, place)
        };
        let fragmented = |leaves: u64, items: u64| {
            let leaf = |i: u64| {
                let own = (0..items)
                    .map(|j| (8 * i * items + 2 * j, first + 2 * (i * items + j), 1, true));
                Shape::Leaf(8 * i * items, own.collect())
            };
            stacked((0..leaves).map(leaf).collect(), 40)
        };
        let packed = |leaves: u64, items: u64| {
            let leaf = |i: u64| {
                let own =
                    (0..items).map(|j| (8 * i * items + 2 * j, first + i * items + j, 1, true));
                Shape::Leaf(8 * i * items, own.collect())
            };
            stacked((0..leaves).map(leaf).collect(), 40)
        };
        let up = |leaves: Vec<Shape>, n| {
            let tall = leaves.into_iter().map(|l| deeper(l, n)).collect();
            stacked(tall, 40)
        };
        let whole = FileOp::Truncate(0);
        let cases: Vec<(&str, Shape, Vec<FileOp>, FileOp, usize)> = vec![
            (
                "the reported tree",
                stacked(row(first, 10), 40),
                vec![],
                whole.clone(),
                17,
            ),
            ("height 4", up(row(first, 10), 2), vec![], whole.clone(), 30),
            ("height 8", up(row(first, 6), 6), vec![], whole.clone(), 30),
            (
                "one leaf",
                Shape::Leaf(
                    0,
                    vec![
                        (0, first, 1, true),
                        (3, first + 1, 1, true),
                        (6, first + 2, 1, true),
                    ],
                ),
                vec![],
                whole.clone(),
                1,
            ),
            (
                "adjacent inside leaves",
                packed(6, 5),
                vec![],
                whole.clone(),
                12,
            ),
            ("fragmented", fragmented(5, 6), vec![], whole.clone(), 30),
            (
                "fragmented, a part",
                fragmented(5, 6),
                vec![],
                FileOp::Truncate(60 * BLOCK),
                12,
            ),
            (
                "adjacent, a part",
                packed(6, 5),
                vec![],
                FileOp::Truncate(81 * BLOCK),
                6,
            ),
            (
                // This block follows the first leaf on the device, but the root
                // and the second leaf go between them.
                "data behind the first leaf",
                Shape::Node(
                    0,
                    vec![
                        Shape::Leaf(0, vec![(0, first, 1, true)]),
                        Shape::Leaf(9, vec![(9, top - 9, 1, true)]),
                    ],
                ),
                vec![],
                whole.clone(),
                4,
            ),
            (
                "after other operations",
                stacked(row(first, 10), 40),
                vec![write(1, 1), write(8, 1), FileOp::Punch(20 * BLOCK, BLOCK)],
                whole,
                17,
            ),
        ];
        for (what, shape, before, op, start) in cases {
            let image = put(what, shape);
            let run = |freed| {
                let memory = Memory { freed, ..AMPLE };
                attempt(&image, &ctx, mode, memory, &before, &op, None).unwrap()
            };
            if what == "the reported tree" {
                let t = run(start);
                println!(
                    "TRUNCATE SLOTS,{mode:?},slots={start},{:?},clean={}",
                    t.result, t.clean
                );
            }
            let ample = run(256);
            assert!(ample.result.is_ok(), "{what}: {ample:?}");
            let used = ample.released;
            let mut least = None;
            for freed in used.saturating_sub(4)..used + 40 {
                // Releases of the operations before need slots themselves.
                let first = std::panic::catch_unwind(|| run(freed));
                let Ok(t) = first else { continue };
                match t.result {
                    // It goes on in another transaction.
                    Ok(1) if freed < used => assert!(least.is_none()),
                    Ok(_) => {
                        assert!(freed >= used);
                        least = least.or(Some(freed));
                        if freed > least.unwrap() + 2 {
                            break;
                        }
                    }
                    Err(error) => {
                        assert!(least.is_none(), "{what}: {freed} is too few again");
                        assert!(t.clean, "{what}: {freed} of {used}: {error:?}");
                        assert!(matches!(
                            plan_error(&error),
                            Some(PlanError::Resource(r)) if r.resource == Resource::Records
                        ));
                    }
                }
            }
            let least = least.unwrap();
            println!("SLOTS,{what},{mode:?},used={used},least={least}");
            assert_eq!(least, used, "{what}: the count is exact");
        }
    }
}

/// The same for trees of any legal shape and height, at any cut, also behind other
/// operations of the plan: the table that a truncate needs is the one it fills.
#[test]
fn truncates_of_any_tree_count_exactly() {
    const SEED: u64 = 0x3c41;
    let mut rng = Rng(SEED);
    let (mut trees, mut inline, mut refused, mut busy) = (0, 0, 0, 0);
    for round in 0..crate::world::sized(240) {
        let mode = MODES[round as usize % 3];
        let (image, ctx) = started(1500, mode, 1);
        let first = ctx.group.data_start() + 40;
        let (shape, end) = any_shape(&mut rng, round / 3 % 8, first);
        let image = graft(&image, &ctx, 2, end * BLOCK, &shape, ctx.group.end() - 1);
        let before: Vec<_> = (0..rng.below(4))
            .map(|_| write(rng.below(end + 3), 1))
            .collect();
        let cut = match rng.below(4) {
            0 => 0,
            1 => rng.below(end.min(12)),
            _ => rng.below(end),
        };
        let op = FileOp::Truncate(cut * BLOCK);
        let run = |freed| {
            let memory = Memory { freed, ..AMPLE };
            attempt(&image, &ctx, mode, memory, &before, &op, None).unwrap()
        };
        let ample = run(256);
        match ample.result {
            Ok(0) => {}
            Ok(_) => {
                refused += 1;
                continue;
            }
            Err(error) => panic!("{round}: {error:?}"),
        }
        trees += 1;
        busy += u32::from(!before.is_empty());
        inline += u32::from(cut < 3);
        // The operations before can need more than what is left in the end.
        let least = run_quiet(|| run(ample.released));
        if let Some(t) = least {
            assert!(matches!(t.result, Ok(0)), "{round}: {:?}", t.result);
        }
        if let Some(t) = ample
            .released
            .checked_sub(1)
            .and_then(|n| run_quiet(|| run(n)))
        {
            let refused = t.clean && t.result.is_err();
            assert!(
                refused || matches!(t.result, Ok(1)),
                "{round}: {:?}",
                t.result
            );
        }
    }
    println!(
        "COUNTED,seed={SEED:#x},truncates={trees},after others={busy},near the start={inline},\
         in parts={refused}"
    );
    assert!(trees > 0 && busy > 0);
}

/// `None` if the operations before the measured one lack memory themselves.
fn run_quiet(run: impl FnOnce() -> Tried) -> Option<Tried> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).ok()
}

/// On such trees, what the plan counts for a chunk is never less than
/// what the blocks show after its commit.
#[test]
fn the_plan_counts_all_that_changes() {
    const SEED: u64 = 0x3c42;
    let mut rng = Rng(SEED);
    let (mut chunks, mut most) = (0, (0, 0));
    for round in 0..crate::world::sized(120) {
        let mode = MODES[round as usize % 3];
        let (image, ctx) = started(1500, mode, 1);
        let first = ctx.group.data_start() + 40;
        let (shape, end) = any_shape(&mut rng, round / 3 % 8, first);
        let image = graft(&image, &ctx, 2, end * BLOCK, &shape, ctx.group.end() - 1);
        with(&image, &ctx, mode, |b| {
            b.learn(2);
            for _ in 0..8 {
                let size = b.models[&2].size;
                let mut left = random_op(&mut rng, end + 10, size);
                loop {
                    let old = snapshot(b);
                    let done = b.chunk(2, &left).unwrap();
                    let (leaves, bitmaps) = touched(&old, &snapshot(b));
                    assert!(leaves <= b.last.leaves && bitmaps <= b.last.bitmaps);
                    assert!(leaves <= 32 && b.last.leaves <= 32);
                    most = (most.0.max(leaves), most.1.max(b.last.leaves));
                    chunks += 1;
                    if done == left.length() {
                        break;
                    }
                    left = left.after(done);
                }
            }
        });
    }
    println!("MEASURED,seed={SEED:#x},chunks={chunks},most leaves={most:?}");
}

/// Leaves that go do not vanish from the budget of the chunk. 40 leaves
/// with one block each, all metadata and data in two bitmap blocks.
#[test]
fn retired_leaves_count_against_the_chunk() {
    let (image, ctx) = clean(1200, PLAIN, 1);
    let first = ctx.group.data_start() + 100;
    let top = ctx.group.end() - 1;
    for (what, up, leaves) in [
        ("height 2", 0, 40),
        ("height 5", 3, 40),
        ("height 8", 6, 36),
    ] {
        let tall = row(first, leaves)
            .into_iter()
            .map(|l| deeper(l, up))
            .collect();
        let image = graft(&image, &ctx, 2, 400 * BLOCK, &stacked(tall, 40), top);
        with(&image, &ctx, PLAIN, |b| {
            b.learn(2);
            b.w.sheets = Sheets::new(250, 512);
            let op = FileOp::Punch(0, 400 * BLOCK);
            let chunks = measured(b, what, &op);
            println!("CHUNK,{what},{chunks:?}");
            for (images, leaves, bitmaps) in &chunks {
                assert!(*images <= 98 && *leaves <= 32 && *bitmaps <= 48, "{what}");
            }
            // Close to the limit, or the rule is too strict.
            assert!(chunks[0].1 >= 28, "{what}: {chunks:?}");
            assert!(b.w.state().files[&2].cells.is_empty());
        });
    }
}

/// Leaves and bitmap blocks around both limits. The budget of a step is
/// its worst case, so a chunk may end a little early. It never goes past.
#[test]
fn chunks_end_at_their_limits() {
    let (image, ctx) = clean(60 * BITS, PLAIN, 1);
    let g = ctx.group;
    let top = g.end() - 1;
    let go = |what: String, shape: &Shape, op: &FileOp| {
        let image = graft(&image, &ctx, 2, 400 * BLOCK, shape, top);
        with(&image, &ctx, PLAIN, |b| {
            b.learn(2);
            b.w.sheets = Sheets::new(250, 512);
            let chunks = measured(b, &what, op);
            for (images, leaves, bitmaps) in &chunks {
                assert!(*images <= 98 && *leaves <= 32 && *bitmaps <= 48, "{what}");
            }
            chunks
        })
        .0
    };
    let first = g.data_start() + 100;
    for leaves in [30, 31, 32, 33, 34] {
        // One leaf more than the punch takes, so that the root stays.
        let shape = stacked(row(first, leaves + 2), 40);
        let punch = FileOp::Punch(0, 4 * leaves * BLOCK);
        let chunks = go(format!("punch {leaves} leaves"), &shape, &punch);
        assert_eq!(chunks.len(), if leaves < 32 { 1 } else { 2 });
        assert!(chunks[0].1 >= 30);
    }
    for regions in [43, 44, 45, 46, 47, 48, 49] {
        // All in one leaf, next to one that stays. The tree has a bitmap block
        // of its own, which changes when the leaf goes.
        let spot = |i: u64| (i, g.start() + BITS * (i + 1) + 9, 1, true);
        let far = (300, g.start() + BITS * 55 + 9, 1, true);
        let shape = Shape::Node(
            0,
            vec![
                Shape::Leaf(0, (0..regions).map(spot).collect()),
                Shape::Leaf(
                    300,
                    vec![far, (302, far.1 + 2, 1, true), (304, far.1 + 4, 1, true)],
                ),
            ],
        );
        let what = format!("{regions} regions");
        let chunks = go(
            format!("punch {what}"),
            &shape,
            &FileOp::Punch(0, 200 * BLOCK),
        );
        assert!(chunks.len() <= 2 && chunks[0].2 >= 40, "{chunks:?}");
        // The new blocks lie together, the old ones apart.
        let chunks = go(
            format!("write {what}"),
            &shape,
            &FileOp::Write(0, vec![7; regions as usize * 4096]),
        );
        assert!(chunks.len() <= 2, "{chunks:?}");
    }
}

/// What a plan counts for an operation does not depend on where the blocks
/// before it are: staged by an earlier operation of the plan, or committed.
#[test]
fn staged_blocks_count_like_committed_ones() {
    const SEED: u64 = 0x3c43;
    let mut rng = Rng(SEED);
    let mut most = (0, 0, 0);
    for round in 0..crate::world::sized(240) {
        let mode = MODES[round as usize % 3];
        let (image, ctx) = started(1500, mode, 1);
        let first = ctx.group.data_start() + 40;
        let (shape, end) = any_shape(&mut rng, round / 3 % 8, first);
        let image = graft(&image, &ctx, 2, end * BLOCK, &shape, ctx.group.end() - 1);
        // Whole blocks, so that both ways have the same items afterwards.
        let punch = |rng: &mut Rng, most: u64| {
            FileOp::Punch(rng.below(end) * BLOCK, (1 + rng.below(most)) * BLOCK)
        };
        let before: Vec<_> = (0..1 + rng.below(8)).map(|_| punch(&mut rng, 2)).collect();
        let op = punch(&mut rng, end);
        let count = |joined: bool| {
            with(&image, &ctx, mode, |b| {
                let mut run = |ops: &[FileOp]| {
                    b.plan(|files, plan, open| {
                        let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                        for op in ops {
                            step(files, plan, file, op, 9)?;
                        }
                        Ok(plan.touched())
                    })
                    .unwrap()
                };
                if joined {
                    let mut all = before.clone();
                    all.push(op.clone());
                    run(&all)
                } else {
                    run(&before);
                    run(std::slice::from_ref(&op))
                }
            })
            .0
        };
        let own = count(false);
        assert_eq!(count(true), own, "{round}: {before:?} {op:?}");
        most = (most.0.max(own.0), most.1.max(own.1), most.2.max(own.2));
    }
    println!("STAGED,seed={SEED:#x},most={most:?}");
}

/// Blocks that the plan has allocated itself, each in a bitmap block of its
/// own, because the group is full but for one block in each and the reserve at the
/// end. One step could
/// free them all, and has to stop within the budget.
#[test]
fn own_blocks_count_before_they_go() {
    let (image, ctx) = clean(60 * BITS, PLAIN, 1);
    let g = ctx.group;
    let spot = |k: u64| g.start() + BITS * k + 500;
    let items = [(0, 9), (1000, 7), (1002, 5)].map(|(at, n)| (at, spot(1) - n, 1, true));
    let shape = Shape::Leaf(0, items.to_vec());
    let image = graft(&image, &ctx, 2, 1003 * BLOCK, &shape, g.end() - 1);
    let used = state_of(&image, &ctx).used;
    let image = crowd(&image, &ctx, |b| {
        let one = (1..56).any(|k| spot(k) == b);
        (one || b >= g.end() - 20_000) && !used.contains(&b)
    });
    with(&image, &ctx, PLAIN, |b| {
        b.w.sheets = Sheets::new(250, 512);
        let mut seen = None;
        let end: Result<(), _> = b.plan(|files, plan, open| {
            let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
            for at in 1..53 {
                assert_eq!(step(files, plan, file, &write(at, 1), 7)?, BLOCK);
            }
            let bitmaps = plan.images();
            assert!(bitmaps >= 52, "{bitmaps}");
            let done = step(files, plan, file, &FileOp::Punch(BLOCK, 52 * BLOCK), 7)?;
            let (images, leaves, bitmaps) = plan.touched();
            println!("OWN,done={},{images},{leaves},{bitmaps}", done / BLOCK);
            assert!((40..=48).contains(&bitmaps) && done < 52 * BLOCK);
            seen = Some(bitmaps);
            Err(FileError::NotRegular)
        });
        assert!(seen.is_some(), "{end:?}");
    });
}

/// A leaf that an earlier operation of the plan has changed counts for
/// the next one again, as each has its own budget. The leaves are half full, so
/// that the first operations merge none.
#[test]
fn leaves_of_earlier_operations_count_again() {
    let (image, ctx) = clean(3000, PLAIN, 1);
    let first = ctx.group.data_start() + 100;
    let top = ctx.group.end() - 1;
    let leaf = |i: u64| {
        let items = (0..45).map(|j| (100 * i + 2 * j, first + 45 * i + j, 1, true));
        Shape::Leaf(100 * i, items.collect())
    };
    let shape = stacked((0..40).map(leaf).collect(), 40);
    let image = graft(&image, &ctx, 2, 4000 * BLOCK, &shape, top);
    for all in [false, true] {
        with(&image, &ctx, PLAIN, |b| {
            b.w.sheets = Sheets::new(250, 512);
            let old = snapshot(b);
            let done = b.plan(|files, plan, open| {
                let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                for i in 0..40 {
                    assert_eq!(step(files, plan, file, &write(100 * i, 1), 7)?, BLOCK);
                }
                if !all {
                    return Ok(0);
                }
                step(files, plan, file, &FileOp::Punch(0, 4000 * BLOCK), 7)
            });
            let new = snapshot(b);
            let changed = new.leaves.iter();
            let changed = changed.filter(|(a, page)| old.leaves[a] != **page);
            let (left, changed) = (new.leaves.len(), changed.count());
            println!("CHUNK,staged before,{done:?},leaves left={left},changed={changed}");
            if all {
                assert!((8..=12).contains(&left), "{left}");
            } else {
                assert_eq!((left, changed), (40, 40));
            }
        });
    }
}

/// A first leaf in a bitmap region of its own survives a truncate, or
/// moves into the inode, and the rest frees blocks in `regions` others. The
/// tree lies in one more.
struct Far {
    leaves: u64,
    regions: u64,
    /// Items of the first leaf. Two fit the inode, three do not.
    keeps: u64,
}

#[test]
fn a_truncate_counts_every_leaf_and_bitmap_block() {
    let (image, ctx) = clean(135 * BITS, PLAIN, 1);
    let g = ctx.group;
    let spot = |k: u64| g.start() + BITS * (k + 1) + 9;
    let shape = |f: &Far| {
        let own = (0..f.keeps).map(|j| -> Ext { (2 * j, spot(130) + 2 * j, 1, true) });
        let mut leaves = vec![Shape::Leaf(0, own.collect())];
        for i in 0..f.leaves {
            let items: Vec<Ext> = (0..f.regions)
                .filter(|n| n % f.leaves == i)
                .enumerate()
                .map(|(j, n)| (1000 * (i + 1) + 2 * j as u64, spot(n), 1, true))
                .collect();
            leaves.push(Shape::Leaf(1000 * (i + 1), items));
        }
        Shape::Node(0, leaves)
    };
    let cut = FileOp::Truncate(900 * BLOCK);
    // Leaves and bitmap blocks that the truncate touches. A first leaf with one
    // item moves into the inode, so it and its region count.
    for (leaves, regions, keeps, fits) in [
        (31, 125, 1, true),
        (31, 126, 1, true),
        (31, 127, 1, false),
        (31, 126, 3, true),
        (31, 127, 3, true),
        (31, 128, 3, false),
        (30, 60, 1, true),
        (31, 60, 1, true),
        (32, 60, 1, false),
        (32, 60, 3, true),
        (33, 60, 3, false),
    ] {
        let far = Far {
            leaves,
            regions,
            keeps,
        };
        // The first leaf is written after the others, at its own place.
        let image = graft_first(&image, &ctx, &shape(&far), g.end() - 1, spot(132));
        with(&image, &ctx, PLAIN, |b| {
            b.learn(2);
            b.w.sheets = Sheets::new(250, 256);
            let old = snapshot(b);
            let before = b.w.state();
            let result = b.chunk(2, &cut);
            let what = format!("leaves={leaves},regions={regions},keeps={keeps}");
            if result == Ok(0) {
                let new = snapshot(b);
                let (l, m) = touched(&old, &new);
                println!(
                    "TRUNCATE STEP,{what},done,leaves={l},bitmaps={m},images={}",
                    b.last.images
                );
                assert!(l <= 32 && m <= 128 && b.last.images <= 195, "{what}");
                assert!(fits, "{what}");
                b.check(&before);
                let own = &b.w.state().files[&2];
                assert_eq!(own.tree_blocks == 0, keeps < 3, "{what}");
            } else {
                println!("TRUNCATE STEP,{what},{result:?}");
                assert!(!fits && result == Ok(1), "{what}");
                let new = snapshot(b);
                let (l, m) = touched(&old, &new);
                println!("FIRST PART,{what},leaves={l},bitmaps={m},{:?}", b.last);
                assert!(b.last.leaves <= 32 && b.last.images <= 195, "{what}");
                let before = b.check(&before);
                assert!(before.pending(2) == Some(900));
                while b.chunk(2, &cut).unwrap() != 0 {}
                assert!(b.check(&before).orphans.is_empty());
            }
        });
    }
}

/// Like [`graft`], with the first leaf at `place`.
fn graft_first(image: &Image, ctx: &Context, shape: &Shape, top: u64, place: u64) -> Image {
    let image = graft_at(image, ctx, 2, 100_000 * BLOCK, shape, top, Some(place));
    assert!(state_of(&image, ctx).files[&2].leaf_blocks.contains(&place));
    image
}

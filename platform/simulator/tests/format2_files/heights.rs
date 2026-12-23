// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The largest first step of a chunk: a write past the end of the file into a
//! high tree, where both the last block of the file and the place of the write lie
//! in items that pass the end of their leaves, and every node on the way to the
//! next leaves is full. Only at eight levels and with every new block in another
//! bitmap block does the budget of 98 images not hold it.

use crate::{
    bench::{DATA_CHECK, DIGESTS, Mode, PLAIN, clean, id, step, survives, with, with_device},
    bounds::{plan_error, trace},
    desk::Sheets,
    evidence::write,
    graft::{Ext, Shape, crowd, deeper, graft, stacked},
    model::{BLOCK, FileOp},
    world::state_of,
};
use astrafs_core::format2::{
    Context,
    alloc::PlanError,
    journal::storage::Resource,
    query::{FileError, OpenFile},
};
use astrafs_simulator::{Edge, Fault, Image, Operation, Simulator};

const BITS: u64 = 32_224;
/// Children of a full node, and one-block items of a full leaf without digests.
const FAN: u64 = 251;
const ITEMS: u64 = 91;
/// Blocks of an item that passes the end of its leaf after the first three.
const CROSSING: u32 = 5;

/// What the leaf at one edge of a subtree is.
#[derive(Clone, Copy)]
enum Edges {
    None,
    /// The last leaf ends with an item that goes on into the next one.
    Last,
    First,
    Both,
}

struct Builder {
    /// The next separator, and the next block of data.
    key: u64,
    physical: u64,
    /// Where the crossing items start, and the last item of each full leaf
    /// behind one.
    crossing: Vec<u64>,
    behind: Vec<u64>,
    /// A region of its own for the first crossing item.
    far: u64,
}

impl Builder {
    fn block(&mut self) -> u64 {
        self.physical += 2;
        self.physical
    }

    fn leaf(&mut self, edges: Edges) -> Shape {
        let key = self.key;
        let mut items: Vec<Ext> = Vec::new();
        match edges {
            Edges::Last => {
                for i in 0..ITEMS - 2 {
                    items.push((key + 2 * i, self.block(), 1, false));
                }
                let at = key + 2 * ITEMS;
                let place = if self.crossing.is_empty() {
                    self.far
                } else {
                    self.physical += 9;
                    self.physical - 7
                };
                items.push((at, place, CROSSING, true));
                self.crossing.push(at);
                self.key = at + 3;
            }
            Edges::First => {
                // The first two blocks belong to the item before.
                for i in 0..ITEMS {
                    items.push((key + 2 + 2 * i, self.block(), 1, false));
                }
                self.key = key + 2 + 2 * ITEMS;
                self.behind.push(self.key - 2);
            }
            _ => {
                items.push((key, self.block(), 1, false));
                self.key += 2;
            }
        }
        Shape::Leaf(key, items)
    }

    /// A subtree. Along its edges all nodes are full, elsewhere they have one child.
    fn grow(&mut self, level: usize, edges: Edges) -> Shape {
        if level == 0 {
            return self.leaf(edges);
        }
        let key = self.key;
        let count = if matches!(edges, Edges::None) { 1 } else { FAN };
        let all = (0..count).map(|i| {
            let own = match edges {
                Edges::First | Edges::Both if i == 0 => Edges::First,
                Edges::Last | Edges::Both if i == count - 1 => Edges::Last,
                _ => Edges::None,
            };
            self.grow(level - 1, own)
        });
        let all = all.collect();
        Shape::Node(key, all)
    }
}

struct Fixture {
    image: Image,
    ctx: Context,
    /// Operations that come first in the plan and leave the full leaves full.
    first: Vec<FileOp>,
    op: FileOp,
}

/// `levels` in the tree. If `spread`, each new block lies in a bitmap block of
/// its own.
fn fixture(mode: Mode, levels: usize, spread: bool) -> Fixture {
    let regions = 60;
    let (image, ctx) = clean(if spread { regions * BITS } else { 45_000 }, mode, 1);
    let g = ctx.group;
    // The tree and the data lie in the first two regions.
    let top = if spread {
        g.start() + 2 * BITS - 50
    } else {
        g.end() - 50
    };
    // The old last block. No free block shares its bitmap block.
    let far = if spread {
        g.start() + 41 * BITS + 90
    } else {
        top + 9
    };
    let mut b = Builder {
        key: 0,
        physical: g.data_start() + 100,
        crossing: Vec::new(),
        behind: Vec::new(),
        far,
    };
    let below = levels - 2;
    let mut children = vec![
        b.grow(below, Edges::Last),
        b.grow(below, Edges::Both),
        b.grow(below, Edges::First),
    ];
    if levels < 8 {
        // A full root splits too. At eight levels it cannot.
        children.extend((3..FAN).map(|_| b.grow(below, Edges::None)));
    }
    let shape = Shape::Node(0, children);
    // The file ends in the middle of the first crossing item.
    let size = (b.crossing[0] + 1) * BLOCK + 100;
    let image = graft(&image, &ctx, 2, size, &shape, top);
    let image = if spread {
        let used = state_of(&image, &ctx).used;
        crowd(&image, &ctx, |at| {
            let region = (at - g.start()) / BITS;
            let one =
                (2..56).contains(&region) && region != 41 && at == g.start() + region * BITS + 500;
            (one || at >= g.end() - 20_000) && !used.contains(&at)
        })
    } else {
        image
    };
    let refill = b.behind.iter().flat_map(|at| {
        [
            FileOp::Punch(at * BLOCK, BLOCK),
            FileOp::Preallocate(at * BLOCK, BLOCK, true),
        ]
    });
    // Images, a block of data, a released one and a conversion.
    let first = [write(0, 1), FileOp::Zero(0, BLOCK, true), write(0, 1)];
    let first = first.into_iter().chain(refill).collect();
    Fixture {
        image,
        ctx,
        first,
        op: write(b.crossing[1] + 1, 1),
    }
}

/// How the call ended, and what it had changed.
struct End {
    refused: Option<FileError<astrafs_simulator::SimError>>,
    touched: (usize, usize, usize),
    durable: Image,
}

/// The operations before and then the call, in one plan. A refusal leaves no
/// trace and issues nothing, and the plan is committed without the call. With
/// `call` false it is never made.
fn attempt(
    f: &Fixture,
    mode: Mode,
    first: bool,
    call: bool,
    memory: impl Fn(&mut Sheets, &mut Vec<(u64, u32)>),
    fail: Option<usize>,
) -> Option<End> {
    let mut sim = Simulator::reopen(f.image.clone());
    let (refused, touched) = with_device(&mut sim, &f.ctx, mode, |b| {
        b.w.sheets = Sheets::new(250, 256);
        memory(&mut b.w.sheets, &mut b.table);
        let mut seen = None;
        let done = b.plan(|files, plan, open| {
            let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
            for op in f.first.iter().filter(|_| first) {
                assert_eq!(step(files, plan, file, op, 7)?, op.length());
            }
            if !call {
                seen = Some((None, (0, 0, 0)));
                return Ok(());
            }
            let old = trace(files, plan, file);
            let at = files.device.trace().len();
            if let Some(skip) = fail {
                let fault = Fault::Io(Edge::Before);
                files.device.inject_at(at + skip, fault).unwrap();
            }
            let result = step(files, plan, file, &f.op, 8);
            let touched = plan.touched();
            let issued = &files.device.trace()[at..];
            if fail.is_some_and(|skip| issued.len() <= skip) {
                return Err(FileError::NotRegular);
            }
            let quiet = |o: &Operation| !matches!(o, Operation::Write { .. } | Operation::Flush);
            assert!(issued.iter().all(quiet), "a call wrote to the device");
            assert!(!files.writer.is_stopped());
            if result.is_err() {
                assert!(trace(files, plan, file) == old, "{result:?} left a trace");
            }
            seen = Some((result.err(), touched));
            Ok(())
        });
        let seen = seen?;
        done.unwrap();
        Some(seen)
    })?;
    Some(End {
        refused,
        touched,
        durable: sim.into_durable(),
    })
}

/// Six to eight levels, first with free space in one piece and then with one free
/// block in each bitmap block. One case does not fit: 67 images are changed
/// before the last step, which could need 32 more and the inode leaf.
#[test]
fn the_largest_first_step() {
    for (mode, levels, spread) in [
        (PLAIN, 6, false),
        (PLAIN, 6, true),
        (PLAIN, 7, true),
        (PLAIN, 8, false),
        (PLAIN, 8, true),
        (DIGESTS, 7, true),
        (DIGESTS, 8, true),
        (DATA_CHECK, 8, true),
    ] {
        let f = fixture(mode, levels, spread);
        for first in [false, true] {
            let own = attempt(&f, mode, first, true, |_, _| {}, None).unwrap();
            println!(
                "HEIGHT,{mode:?},levels={levels},spread={spread},after others={first},{:?},{:?}",
                own.touched, own.refused
            );
            if levels == 8 && spread {
                assert_eq!(
                    own.refused,
                    Some(FileError::Chunk {
                        images: 100,
                        leaves: 9,
                        bitmaps: 40
                    })
                );
                // As if the call had never been made, down to the last block.
                let other = attempt(&f, mode, first, false, |_, _| {}, None).unwrap();
                assert!(own.durable == other.durable);
            } else {
                assert_eq!(own.refused, None);
                assert!(own.touched.0 <= 98 && own.touched.1 <= 32 && own.touched.2 <= 48);
            }
        }
        if levels == 8 && spread {
            // The preparations alone go through, and so does the same write once
            // the file ends behind its last blocks.
            with(&f.image, &f.ctx, mode, |b| {
                let done = b.plan(|files, plan, open| {
                    let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                    let FileOp::Write(at, bytes) = &f.op else {
                        panic!();
                    };
                    let size = at / BLOCK * BLOCK;
                    step(files, plan, file, &FileOp::Truncate(size), 9)?;
                    step(files, plan, file, &FileOp::Write(*at, bytes.clone()), 9)
                });
                assert_eq!(done.unwrap(), BLOCK);
                assert_eq!(b.read(2, f.op_start(), 4096).unwrap(), f.op_bytes());
            });
        }
    }
}

impl Fixture {
    fn op_start(&self) -> u64 {
        match self.op {
            FileOp::Write(at, _) => at,
            _ => 0,
        }
    }
    fn op_bytes(&self) -> Vec<u8> {
        match &self.op {
            FileOp::Write(_, bytes) => bytes.clone(),
            _ => Vec::new(),
        }
    }
}

/// Every other shortage and every failed read on the way through such a tree is
/// undone in the same manner, with its own reason.
#[test]
fn shortages_in_high_trees_leave_no_trace() {
    let f = fixture(DATA_CHECK, 8, false);
    let mut refusals = 0;
    for pages in 1..4 {
        let own = attempt(&f, DATA_CHECK, true, true, |_, t| t.truncate(pages), None).unwrap();
        if let Some(error) = own.refused {
            let error = plan_error(&error).unwrap();
            assert!(matches!(error, PlanError::Resource(r) if r.resource == Resource::Pages));
            refusals += 1;
        }
    }
    assert!((1..3).contains(&refusals));
    let (mut undone, mut dropped) = (0, 0);
    for skip in (0..).step_by(9) {
        let own = std::panic::catch_unwind(|| {
            attempt(&f, DATA_CHECK, false, true, |_, _| {}, Some(skip))
        });
        match own {
            Ok(None) => break,
            Ok(Some(own)) => undone += u32::from(own.refused.is_some()),
            // Between two changes of one tree.
            Err(_) => dropped += 1,
        }
    }
    println!("HEIGHT,failed reads,undone={undone},plans dropped={dropped}");
    assert!(undone > 4 * dropped && undone > 0);
}

/// A truncate merges nothing, so its right edge can stay sparse. That is legal and
/// survives a power loss. Later changes merge the leaf or take it out.
#[test]
fn a_sparse_right_edge_is_legal_and_heals() {
    for mode in [PLAIN, DIGESTS, DATA_CHECK] {
        for more in [0, 3, 6] {
            let (image, ctx) = clean(1500, mode, 1);
            let first = ctx.group.data_start() + 100;
            let leaf = |i: u64| {
                let items = (0..40).map(|j| (100 * i + 2 * j, first + 80 * i + 2 * j, 1, true));
                deeper(Shape::Leaf(100 * i, items.collect()), more)
            };
            let shape = stacked((0..4).map(leaf).collect(), 40);
            let image = graft(&image, &ctx, 2, 400 * BLOCK, &shape, ctx.group.end() - 1);
            let levels = more as u64 + 2;
            let (sparse, image) = with(&image, &ctx, mode, |b| {
                b.learn(2);
                // Two items stay in the third leaf.
                b.checked(2, &FileOp::Truncate(203 * BLOCK));
                b.w.state()
            });
            let own = &sparse.files[&2];
            assert_eq!((own.leaves, own.tree_blocks), (3, 3 * (levels - 1) + 1));
            let image = survives(&image, &ctx, &sparse);
            for op in [
                FileOp::Punch(200 * BLOCK, BLOCK),
                FileOp::Truncate(201 * BLOCK),
                write(202, 1),
                write(204, 1),
                FileOp::Punch(200 * BLOCK, 3 * BLOCK),
            ] {
                let (state, image) = with(&image, &ctx, mode, |b| {
                    b.learn(2);
                    b.checked(2, &op);
                    b.w.state()
                });
                survives(&image, &ctx, &state);
                // The leaf joins another one below the same parent. Without one
                // it stays as it is until it is empty. Then its blocks go.
                let emptied = matches!(op, FileOp::Punch(_, n) if n > BLOCK);
                let joined = more == 0 && !matches!(op, FileOp::Truncate(_));
                let own = &state.files[&2];
                let expected = if emptied || joined { 2 } else { 3 };
                assert_eq!(own.leaves, expected, "{mode:?}, {more}: {op:?}");
                let blocks = own.leaves * (levels - 1) + 1;
                assert_eq!(own.tree_blocks, blocks);
            }
        }
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A high mapping tree whose next write past the end needs the largest first step
//! of a chunk. The Linux mount tests use it, too.

use crate::{
    bench::{Mode, clean},
    graft::{Ext, Shape, crowd, graft},
    model::{BLOCK, FileOp},
    rig::Rng,
    world::state_of,
};
use astrafs_core::format2::Context;
use astrafs_simulator::Image;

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

pub struct Fixture {
    pub image: Image,
    pub ctx: Context,
    /// Operations that come first in the plan and leave the full leaves full.
    pub first: Vec<FileOp>,
    pub op: FileOp,
}

/// `levels` in the tree. If `spread`, each new block lies in a bitmap block of
/// its own.
pub fn fixture(mode: Mode, levels: usize, spread: bool) -> Fixture {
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

impl Fixture {
    pub fn op_start(&self) -> u64 {
        match self.op {
            FileOp::Write(at, _) => at,
            _ => 0,
        }
    }
    pub fn op_bytes(&self) -> Vec<u8> {
        match &self.op {
            FileOp::Write(_, bytes) => bytes.clone(),
            _ => Vec::new(),
        }
    }
}

/// The same bytes as `evidence::write`.
fn write(at: u64, blocks: usize) -> FileOp {
    let mut rng = Rng(at + 1);
    let words = (0..blocks * 512).flat_map(|_| rng.next().to_le_bytes());
    FileOp::Write(at * BLOCK, words.collect())
}

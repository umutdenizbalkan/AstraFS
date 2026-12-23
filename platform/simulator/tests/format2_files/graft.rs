// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Mapping trees of any legal shape, put into a file of an image at rest: with
//! separators below the first keys, nodes with one child, and items that pass
//! the end of their leaf's keys. This writer makes none of these.

use crate::{
    grove::seal,
    rig::{peek, store},
    world::state_of,
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        envelope::{Envelope, Expect, Generation, Magic, MagicRule, Owner, Position},
        free::{Bitmap, Summary},
        inode::record_crc,
        mapping::{Binding, ExtentLeaf, Item, ItemSpec, State},
        node::{InternalNode, NodeEntry},
    },
};
use astrafs_simulator::Image;
use std::collections::{BTreeMap, BTreeSet};

/// Logical and physical block, length, whether written.
pub type Ext = (u64, u64, u32, bool);

/// A subtree. The number is its separator in the parent.
#[derive(Clone, Debug)]
pub enum Shape {
    Leaf(u64, Vec<Ext>),
    Node(u64, Vec<Shape>),
}

impl Shape {
    pub const fn key(&self) -> u64 {
        match self {
            Self::Leaf(key, _) | Self::Node(key, _) => *key,
        }
    }
    fn items(&self) -> Vec<Ext> {
        match self {
            Self::Leaf(_, items) => items.clone(),
            Self::Node(_, all) => all.iter().flat_map(Self::items).collect(),
        }
    }
}

/// `leaves` under nodes of `fan` children until one is left, then nodes with one
/// child under a root of two up to `level`.
pub fn stacked(leaves: Vec<Shape>, fan: usize) -> Shape {
    let mut row = leaves;
    while row.len() > 1 {
        row = row
            .chunks(fan)
            .map(|c| Shape::Node(c[0].key(), c.to_vec()))
            .collect();
    }
    row.remove(0)
}

/// `shape` under `more` nodes with one child each.
pub fn deeper(mut shape: Shape, more: usize) -> Shape {
    for _ in 0..more {
        shape = Shape::Node(shape.key(), vec![shape]);
    }
    shape
}

struct Grafter<'c> {
    ctx: &'c Context,
    owner: (u64, u64),
    /// The next tree block, downwards.
    next: u64,
    /// Another place for the first leaf.
    first: Option<u64>,
    image: &'c Image,
    blocks: BTreeMap<u64, Block>,
}

impl Grafter<'_> {
    fn grow(&mut self, shape: &Shape) -> (u64, u8) {
        let children: Vec<_> = match shape {
            Shape::Leaf(..) => Vec::new(),
            Shape::Node(_, all) => all.iter().map(|s| (s.key(), self.grow(s))).collect(),
        };
        let level = children.first().map_or(0, |c| c.1.1 + 1);
        assert!(children.iter().all(|c| c.1.1 + 1 == level));
        let address = self.first.take().unwrap_or_else(|| {
            self.next -= 1;
            self.next + 1
        });
        let count = match shape {
            Shape::Leaf(_, items) => items.len(),
            Shape::Node(_, all) => all.len(),
        };
        let envelope = Envelope {
            magic: Magic::Extent,
            address,
            volume_id: self.ctx.volume_id,
            group: self.ctx.group.id(),
            level,
            count: count as u16,
            owner: self.owner.0,
            generation: 1,
            owner_generation: self.owner.1,
        };
        let expect = Expect {
            magic: MagicRule::Exactly(Magic::Extent, level),
            address,
            owner: Owner::Inode {
                number: self.owner.0,
                generation: self.owner.1,
            },
            generation: Generation::Exactly(1),
            position: Position::Unknown,
        };
        let mut page = [0; 4096];
        if let Shape::Leaf(_, items) = shape {
            let items: Vec<_> = items.iter().map(|e| (item(e), self.digests(e))).collect();
            let specs: Vec<_> = items
                .iter()
                .map(|(item, digests)| ItemSpec {
                    item: *item,
                    digests,
                })
                .collect();
            ExtentLeaf::encode(&envelope, &specs, &expect, self.ctx, &mut page).unwrap();
        } else {
            let entries: Vec<_> = children
                .iter()
                .map(|(key, (child, _))| NodeEntry {
                    key: *key,
                    child: *child,
                })
                .collect();
            InternalNode::encode(&envelope, &entries, &expect, self.ctx, &mut page).unwrap();
        }
        self.blocks.insert(address, page);
        (address, level)
    }

    fn digests(&self, e: &Ext) -> Vec<u64> {
        if !e.3 || !self.ctx.features.integrity() {
            return Vec::new();
        }
        let item = item(e);
        (0..e.2)
            .map(|j| {
                let binding = Binding::for_item(self.ctx, self.owner.0, self.owner.1, &item, j);
                binding
                    .unwrap()
                    .digest(&peek(self.image, e.1 + u64::from(j)))
            })
            .collect()
    }
}

fn item(&(logical, physical, blocks, written): &Ext) -> Item {
    Item {
        logical,
        physical,
        blocks,
        state: if written {
            State::Written
        } else {
            State::Unwritten
        },
        allocation_generation: 1,
        data_generation: u64::from(written),
    }
}

/// Give the empty file `number` this mapping and `size`. The tree blocks lie at
/// `top` and below. The contents are what the blocks hold.
pub fn graft(
    image: &Image,
    ctx: &Context,
    number: u64,
    size: u64,
    shape: &Shape,
    top: u64,
) -> Image {
    graft_at(image, ctx, number, size, shape, top, None)
}

/// The same with the first leaf at `first`.
pub fn graft_at(
    image: &Image,
    ctx: &Context,
    number: u64,
    size: u64,
    shape: &Shape,
    top: u64,
    first: Option<u64>,
) -> Image {
    let state = state_of(image, ctx);
    let record = &state.inodes[&number];
    assert_eq!(record.blocks, 0);
    let mut grafter = Grafter {
        ctx,
        owner: (number, record.generation),
        next: top,
        first,
        image,
        blocks: BTreeMap::new(),
    };
    let (root, level) = grafter.grow(shape);
    let mut blocks = grafter.blocks;
    let mut used: BTreeSet<_> = blocks.keys().copied().collect();
    for (_, physical, n, _) in shape.items() {
        used.extend(physical..physical + u64::from(n));
    }
    assert!(used.iter().all(|b| !state.used.contains(b)));

    // The inode leaf.
    let (mut at, mut left) = state.inode_root;
    while left > 0 {
        let page = peek(image, at);
        let count = usize::from(u16::from_le_bytes([page[38], page[39]]));
        let word = |at: usize| u64::from_le_bytes(page[at..at + 8].try_into().unwrap());
        let child = (0..count).rfind(|i| word(64 + 16 * i) <= number).unwrap();
        at = word(72 + 16 * child);
        left -= 1;
    }
    let mut page = peek(image, at);
    let slot = (0..15)
        .map(|i| 64 + 256 * i)
        .find(|i| page[*i..i + 8] == number.to_le_bytes())
        .unwrap();
    let r = &mut page[slot..slot + 256];
    r[18] = 2;
    r[40..48].copy_from_slice(&size.to_le_bytes());
    r[48..56].copy_from_slice(&(used.len() as u64).to_le_bytes());
    r[122..124].copy_from_slice(&16u16.to_le_bytes());
    r[136..144].copy_from_slice(&root.to_le_bytes());
    r[144] = level;
    let crc = record_crc((&*r).try_into().unwrap());
    r[252..].copy_from_slice(&crc.to_le_bytes());
    seal(&mut page);
    blocks.insert(at, page);

    let image = mark(image, ctx, blocks, |b| used.contains(&b));
    state_of(&image, ctx);
    image
}

/// Mark every block but the ones that are `free`. No file has them, so the
/// full check would fail afterwards.
pub fn crowd(image: &Image, ctx: &Context, free: impl Fn(u64) -> bool) -> Image {
    mark(image, ctx, BTreeMap::new(), |b| !free(b))
}

/// Store `blocks`, set the bits of all blocks that are `used`, and write the
/// summaries for that.
fn mark(
    image: &Image,
    ctx: &Context,
    mut blocks: BTreeMap<u64, Block>,
    used: impl Fn(u64) -> bool,
) -> Image {
    let g = ctx.group;
    let mut entries = Vec::new();
    for k in 0..g.bitmap_blocks() {
        let home = g.bitmap_start() + k;
        let first = g.start() + 32_224 * k;
        let mut page = peek(image, home);
        for block in (first..(first + 32_224).min(g.end())).filter(|b| used(*b)) {
            page[64 + ((block - first) / 8) as usize] |= 1 << ((block - first) % 8);
        }
        seal(&mut page);
        let bitmap = Bitmap::decode(&page, home, Generation::AtMost(u64::MAX), ctx).unwrap();
        entries.push(bitmap.summary());
        blocks.insert(home, page);
    }
    for (j, values) in (0..).zip(entries.chunks(1007)) {
        let mut page = [0; 4096];
        Summary::encode(j, values, 1, ctx, &mut page).unwrap();
        blocks.insert(g.summary_start() + j, page);
    }
    let blocks: Vec<_> = blocks.into_iter().collect();
    store(image, &blocks)
}

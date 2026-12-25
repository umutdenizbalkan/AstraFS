// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Groups of any tree shape. Also used by the `format2_tree_walk` fuzz target. This makes tall
//! trees out of few blocks, full buckets, extreme counters and damage. The
//! production hash is not replaced: a planted name may simply lie in a bucket
//! that is not its own, because only a scrub compares names with keys.

use crate::grove::seal;
use astrafs_core::{
    Block,
    format2::{
        Context,
        anchor::Anchor,
        dir::entry_key,
        envelope::{Envelope, Expect, Generation, Magic, MagicRule, Owner, Position},
        inode::{InodeLeaf, InodeRecord, fork, mode},
    },
};
use std::collections::BTreeMap;

/// The shape of a tree. Items are dealt to the leaves in order.
#[derive(Clone, Debug)]
pub enum Plot {
    Leaf(usize),
    Node(Vec<Plot>),
}

impl Plot {
    pub fn items(&self) -> usize {
        match self {
            Self::Leaf(n) => *n,
            Self::Node(all) => all.iter().map(Self::items).sum(),
        }
    }
}

/// One node with one child above another, down to a leaf.
pub fn chain(level: u8, items: usize) -> Plot {
    match level {
        0 => Plot::Leaf(items),
        _ => Plot::Node(vec![chain(level - 1, items)]),
    }
}

/// A path of nodes with `width` children each, whose child `at` leads on. All
/// other children are chains with one item.
pub fn spine(level: u8, width: usize, at: usize, leaf: usize) -> Plot {
    match level {
        0 => Plot::Leaf(leaf),
        _ => Plot::Node(
            (0..width)
                .map(|i| match i == at {
                    true => spine(level - 1, width, at, leaf),
                    false => chain(level - 1, 1),
                })
                .collect(),
        ),
    }
}

/// `items` in leaves of `per_leaf` under as few nodes as possible.
pub fn packed(items: usize, per_leaf: usize) -> Plot {
    let mut row: Vec<_> = (0..items.div_ceil(per_leaf))
        .map(|i| Plot::Leaf(per_leaf.min(items - i * per_leaf)))
        .collect();
    while row.len() > 1 {
        let wide = row.len().div_ceil(row.len().div_ceil(251));
        row = row.chunks(wide).map(|c| Plot::Node(c.to_vec())).collect();
    }
    row.remove(0)
}

/// Key, inode, `d_type`, name.
pub type Line = (u64, u64, u8, Vec<u8>);

/// Inode, kind, cursor.
pub type Orphan = (u64, u8, u64);

pub struct Plant {
    pub ctx: Context,
    pub inodes: BTreeMap<u64, InodeRecord>,
    pub inode_plot: Plot,
    pub dirs: BTreeMap<u64, (Vec<Line>, Plot)>,
    /// All orphans in order, and the shape of their tree.
    pub orphans: Option<(Vec<Orphan>, Plot)>,
    pub next_inode: u64,
    pub reserve: Option<u64>,
    /// The distance between two new tree blocks.
    pub step: u64,
}

impl Plant {
    /// Files 2 to `files + 1`, and the root directory.
    pub fn new(ctx: &Context, files: u64) -> Self {
        let mut plant = Self {
            ctx: *ctx,
            inodes: BTreeMap::new(),
            inode_plot: packed(files as usize + 1, 15),
            dirs: BTreeMap::new(),
            orphans: None,
            next_inode: files + 2,
            reserve: None,
            step: 1,
        };
        plant.add_dir(1, 1);
        for i in 2..files + 2 {
            plant.add_file(i);
        }
        plant
    }

    pub fn add_dir(&mut self, number: u64, parent: u64) {
        let record = InodeRecord {
            type_word: parent,
            ..record(number, mode::S_IFDIR | 0o755)
        };
        self.inodes.insert(number, record);
    }

    pub fn add_file(&mut self, number: u64) {
        self.inodes
            .insert(number, record(number, mode::S_IFREG | 0o600));
    }

    /// The real key of a name at position `c` of its bucket.
    pub fn key(&self, name: &[u8], c: u8) -> u64 {
        entry_key(&self.ctx.hash_key, name, c).unwrap()
    }

    /// Derive link counts from the names, and what the anchor counts.
    pub fn count_links(&mut self) {
        let mut names: BTreeMap<u64, u32> = BTreeMap::new();
        let mut below: BTreeMap<u64, u32> = BTreeMap::new();
        for (dir, (lines, _)) in &self.dirs {
            for (_, inode, kind, _) in lines {
                *names.entry(*inode).or_default() += 1;
                *below.entry(*dir).or_default() += u32::from(*kind == 4);
            }
        }
        for (number, record) in &mut self.inodes {
            record.links = if record.mode & 0o170_000 == mode::S_IFDIR {
                2 + below.get(number).copied().unwrap_or(0)
            } else {
                names.get(number).copied().unwrap_or(0)
            };
        }
    }

    /// All tree blocks and the anchor's view of them, without a volume.
    pub fn layout(&self) -> (BTreeMap<u64, Block>, Anchor) {
        let ctx = &self.ctx;
        let mut builder = Builder {
            ctx,
            blocks: BTreeMap::new(),
            next: ctx.group.data_start(),
            step: self.step,
        };
        let mut inodes = self.inodes.clone();
        for (number, (lines, plot)) in &self.dirs {
            let items: Vec<_> = lines
                .iter()
                .map(|(key, inode, kind, name)| {
                    let mut bytes = inode.to_le_bytes().to_vec();
                    bytes.extend([*kind, name.len() as u8]);
                    bytes.extend(name);
                    (*key, bytes)
                })
                .collect();
            let record = inodes.get_mut(number).unwrap();
            let before = builder.blocks.len();
            let owner = (*number, record.generation);
            let (root, level) = builder.tree(Magic::Directory, owner, &items, plot);
            record.data_format = fork::TREE;
            record.data_bytes = 16;
            record.fork[..8].copy_from_slice(&root.to_le_bytes());
            record.fork[8] = level;
            record.blocks = (builder.blocks.len() - before) as u64;
            record.size = 4096 * record.blocks;
        }
        let items: Vec<_> = inodes
            .iter()
            .map(|(number, record)| (*number, record_bytes(ctx, record)))
            .collect();
        let (root, level) = builder.tree(Magic::Inode, (0, 0), &items, &self.inode_plot);
        let orphans = self.orphans.as_ref().map(|(lines, plot)| {
            let items: Vec<_> = lines
                .iter()
                .map(|(inode, kind, cursor)| {
                    let mut bytes = vec![0; 32];
                    bytes[..8].copy_from_slice(&inode.to_le_bytes());
                    bytes[8] = *kind;
                    bytes[16..24].copy_from_slice(&cursor.to_le_bytes());
                    (*inode, bytes)
                })
                .collect();
            builder.tree(Magic::Orphan, (0, 0), &items, plot)
        });
        let orphans = orphans.unwrap_or_default();
        let anchor = Anchor {
            inode_root: root,
            inode_root_level: level,
            orphan_root: orphans.0,
            orphan_root_level: orphans.1,
            next_inode: self.next_inode,
            inodes: inodes.len() as u64,
            directories: (inodes.values())
                .filter(|r| r.mode & 0o170_000 == mode::S_IFDIR)
                .count() as u64,
            reserve_blocks: self.reserve.unwrap_or(0),
            ..Anchor::default()
        };
        (builder.blocks, anchor)
    }
}

pub fn record(number: u64, mode: u16) -> InodeRecord {
    InodeRecord {
        number,
        generation: 1,
        mode,
        links: 1,
        change: 1,
        ..InodeRecord::default()
    }
}

/// The bytes of a record, cut out of a leaf of its own.
fn record_bytes(ctx: &Context, record: &InodeRecord) -> Vec<u8> {
    let address = ctx.group.data_start();
    let envelope = Envelope {
        magic: Magic::Inode,
        address,
        volume_id: ctx.volume_id,
        group: ctx.group.id(),
        level: 0,
        count: 1,
        owner: 0,
        generation: 1,
        owner_generation: 0,
    };
    let expect = Expect {
        magic: MagicRule::Exactly(Magic::Inode, 0),
        address,
        owner: Owner::Group,
        generation: Generation::Exactly(1),
        position: Position::Unknown,
    };
    let mut page = [0; 4096];
    InodeLeaf::encode(&envelope, &[*record], &expect, ctx, &mut page).unwrap();
    page[64..320].to_vec()
}

struct Builder<'c> {
    ctx: &'c Context,
    blocks: BTreeMap<u64, Block>,
    next: u64,
    step: u64,
}

impl Builder<'_> {
    fn tree(
        &mut self,
        magic: Magic,
        owner: (u64, u64),
        items: &[(u64, Vec<u8>)],
        plot: &Plot,
    ) -> (u64, u8) {
        assert!(items.is_sorted_by(|a, b| a.0 < b.0));
        assert_eq!(items.len(), plot.items());
        let mut items = items.iter();
        let (_, root, level) = self.grow(magic, owner, &mut items, plot);
        (root, level)
    }

    /// Returns the first key, the address and the level.
    fn grow(
        &mut self,
        magic: Magic,
        owner: (u64, u64),
        items: &mut core::slice::Iter<'_, (u64, Vec<u8>)>,
        plot: &Plot,
    ) -> (u64, u64, u8) {
        let address = self.next;
        self.next += self.step;
        // Keep out of the way of group metadata, which has no blocks here.
        assert!(self.ctx.group.is_dynamic(address));
        let mut page = [0; 4096];
        let (first, level, count) = match plot {
            Plot::Leaf(n) => {
                let mine: Vec<_> = items.take(*n).collect();
                let mut end = 4092;
                for (i, (key, bytes)) in mine.iter().enumerate() {
                    if matches!(magic, Magic::Inode | Magic::Orphan) {
                        let at = 64 + bytes.len() * i;
                        page[at..at + bytes.len()].copy_from_slice(bytes);
                        continue;
                    }
                    end -= bytes.len();
                    let slot = 64 + 12 * i;
                    assert!(slot + 12 <= end, "an overfull leaf");
                    page[slot..slot + 8].copy_from_slice(&key.to_le_bytes());
                    page[slot + 8..slot + 10].copy_from_slice(&(end as u16).to_le_bytes());
                    page[slot + 10..slot + 12].copy_from_slice(&(bytes.len() as u16).to_le_bytes());
                    page[end..end + bytes.len()].copy_from_slice(bytes);
                }
                (mine[0].0, 0, *n)
            }
            Plot::Node(children) => {
                assert!(children.len() <= 251);
                let mut row = Vec::new();
                for child in children {
                    row.push(self.grow(magic, owner, items, child));
                }
                assert!(row.iter().all(|r| r.2 == row[0].2));
                for (i, (key, child, _)) in row.iter().enumerate() {
                    let at = 64 + 16 * i;
                    page[at..at + 8].copy_from_slice(&key.to_le_bytes());
                    page[at + 8..at + 16].copy_from_slice(&child.to_le_bytes());
                }
                (row[0].0, row[0].2 + 1, row.len())
            }
        };
        Envelope {
            magic,
            address,
            volume_id: self.ctx.volume_id,
            group: self.ctx.group.id(),
            level,
            count: count as u16,
            owner: owner.0,
            generation: 1,
            owner_generation: owner.1,
        }
        .write_to(&mut page);
        seal(&mut page);
        self.blocks.insert(address, page);
        (first, address, level)
    }
}

/// The envelope bytes, written here because the core keeps its writer private.
trait WriteTo {
    fn write_to(&self, page: &mut Block);
}

impl WriteTo for Envelope {
    fn write_to(&self, page: &mut Block) {
        let magic = match self.magic {
            Magic::Inode => b"AFS2INOD",
            Magic::Orphan => b"AFS2ORPH",
            _ => b"AFS2DIRT",
        };
        page[..8].copy_from_slice(magic);
        page[8..16].copy_from_slice(&self.address.to_le_bytes());
        page[16..32].copy_from_slice(&self.volume_id);
        page[32..36].copy_from_slice(&self.group.to_le_bytes());
        page[36] = self.level;
        page[38..40].copy_from_slice(&self.count.to_le_bytes());
        page[40..48].copy_from_slice(&self.owner.to_le_bytes());
        page[48..56].copy_from_slice(&self.generation.to_le_bytes());
        page[56..64].copy_from_slice(&self.owner_generation.to_le_bytes());
    }
}

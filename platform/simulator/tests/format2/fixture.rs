// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! **Fixture-supplied metadata.** A tiny in-memory model of one group that
//! turns operations into complete, codec-valid before and after images. It
//! stands in for the tree algorithms of META2c: one inode leaf, one leaf per
//! directory, inline items or one mapping leaf per file, one orphan leaf and
//! a first-fit bitmap. None of it is AstraFS code under test.
//!
//! Beside the blocks it keeps `view`, the logical state that each operation
//! must give. The operations write it directly and never derive it from the
//! blocks, so reading the homes back through the codecs is a real check.

use astrafs_core::{
    Block,
    format2::{
        Context, Error,
        anchor::Anchor,
        dir::{DirEntry, DirLeaf, entry_key},
        envelope::{BODY, Envelope, Expect, Generation, Magic, MagicRule, Owner, Position},
        free::{Bitmap, Summary},
        inode::{InodeLeaf, InodeRecord, Timestamp, fork, mode},
        journal::writer::CommitOrder,
        layout::BITS_PER_BITMAP_BLOCK,
        mapping::{Binding, ExtentLeaf, InlineItems, Item, ItemRef, ItemSpec, State},
        orphan::{OrphanKind, OrphanLeaf, OrphanRecord},
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub type Bytes = Arc<Block>;

/// A data block whose bytes name the content.
pub fn content(tag: u64) -> Bytes {
    let mut block = [0; 4096];
    for (i, word) in block.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        *word = (tag.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ i as u64).to_le_bytes();
    }
    Arc::new(block)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Cell {
    physical: u64,
    written: bool,
    allocated_at: u64,
    written_at: u64,
    digest: u64,
}

#[derive(Clone, Debug, Default)]
struct Node {
    mode: u16,
    generation: u64,
    links: u32,
    size: u64,
    parent: u64,
    /// Files and long symlinks.
    cells: BTreeMap<u64, Cell>,
    /// Directories.
    names: BTreeMap<String, u64>,
    /// The mapping or directory leaf, if the inode needs one.
    leaf: Option<u64>,
}

/// What a reader sees: names, inodes and nonzero blocks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct View {
    /// (directory, name) to inode.
    pub names: BTreeMap<(u64, String), u64>,
    pub inodes: BTreeMap<u64, Seen>,
    pub orphans: BTreeMap<u64, (u8, u64)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    pub mode: u16,
    pub links: u32,
    pub size: u64,
    pub data: BTreeMap<u64, Bytes>,
    /// Blocks whose digest fails: reads give `EIO`.
    pub eio: BTreeSet<u64>,
}

#[derive(Clone, Debug)]
pub enum Op {
    Create(&'static str),
    Mkdir(&'static str),
    /// Allocate unwritten blocks.
    Reserve(&'static str, u64, u64),
    /// Write whole blocks from the first content tag on. Holes get fresh
    /// blocks, unwritten blocks convert in place, written blocks copy.
    Write(&'static str, u64, Vec<u64>),
    /// Rename the first name over the second, replacing it if it exists.
    Rename(&'static str, &'static str),
    /// Remove the last name while the file is open: it becomes an orphan.
    UnlinkOpen(&'static str),
    /// Truncate to `.1` blocks but free only down to block `.2`.
    TruncateBegin(&'static str, u64, u64),
    /// Free what an interrupted truncation left.
    TruncateFinish(&'static str),
    /// A symlink whose target needs a data block.
    LongSymlink(&'static str, u64),
    /// Change only the inode: no data and no allocation.
    Touch(&'static str),
}

#[derive(Clone, Debug)]
pub struct Txn {
    pub images: Vec<(u64, Bytes)>,
    pub data: Vec<(u64, Bytes)>,
    pub freed: Vec<(u64, u32)>,
    pub order: CommitOrder,
}

#[derive(Clone, Debug)]
pub struct Volume {
    pub ctx: Context,
    pub order: CommitOrder,
    /// Log the anchor whenever the free count changes. The format does not
    /// ask for it; the CLEAN tests do.
    pub exact_anchor: bool,
    /// The newest committed sequence of this state.
    pub sequence: u64,
    pub view: View,
    nodes: BTreeMap<u64, Node>,
    orphans: BTreeMap<u64, (OrphanKind, u64)>,
    orphan_leaf: Option<u64>,
    next_inode: u64,
    anchor_free: u64,
    used: BTreeSet<u64>,
    /// Freed blocks that a test's allocator must not reuse yet.
    pub quarantine: BTreeSet<u64>,
    /// The bytes that every metadata home must hold once installed.
    pub homes: BTreeMap<u64, Bytes>,
}

/// Every time stamp, the one that the formatter gets too.
pub const TIME: Timestamp = Timestamp {
    seconds: 1_800_000_000,
    nanoseconds: 7,
};

fn tree(
    magic: Magic,
    address: u64,
    owner: Owner,
    generation: u64,
    ctx: &Context,
) -> (Envelope, Expect) {
    let (number, owner_generation) = match owner {
        Owner::Inode { number, generation } => (number, generation),
        _ => (0, 0),
    };
    let envelope = Envelope {
        magic,
        address,
        volume_id: ctx.volume_id,
        group: ctx.group.id(),
        level: 0,
        count: 0,
        owner: number,
        generation,
        owner_generation,
    };
    let expect = Expect {
        magic: MagicRule::Exactly(magic, 0),
        address,
        owner,
        generation: Generation::Exactly(generation),
        position: Position::Root,
    };
    (envelope, expect)
}

impl Volume {
    /// The state that `mkfs` must produce.
    pub fn formatted(ctx: Context, order: CommitOrder) -> Self {
        let root = Node {
            mode: mode::S_IFDIR | 0o755,
            generation: 1,
            links: 2,
            parent: 1,
            ..Node::default()
        };
        let mut view = View::default();
        view.inodes.insert(
            1,
            Seen {
                mode: root.mode,
                links: 2,
                ..Seen::default()
            },
        );
        let group = ctx.group;
        let mut volume = Self {
            ctx,
            order,
            exact_anchor: false,
            sequence: 1,
            view,
            nodes: BTreeMap::from([(1, root)]),
            orphans: BTreeMap::new(),
            orphan_leaf: None,
            next_inode: 2,
            anchor_free: group.end() - group.data_start() - 1,
            used: BTreeSet::from([group.data_start()]),
            quarantine: BTreeSet::new(),
            homes: BTreeMap::new(),
        };
        volume.homes = volume.render(1, &BTreeMap::new());
        volume
    }

    pub fn inode(&self, name: &str) -> u64 {
        self.nodes[&1].names[name]
    }

    /// The physical block of a file block.
    pub fn physical(&self, name: &str, logical: u64) -> u64 {
        self.nodes[&self.inode(name)].cells[&logical].physical
    }

    pub fn free(&self) -> u64 {
        let group = &self.ctx.group;
        group.end() - group.data_start() - self.used.len() as u64
    }

    fn allocate(&mut self) -> u64 {
        let group = self.ctx.group;
        let block = (group.data_start()..group.end())
            .find(|b| !self.used.contains(b) && !self.quarantine.contains(b))
            .expect("the fixture volume is full");
        self.used.insert(block);
        block
    }

    /// Every metadata home, rebuilt from the model. A block keeps its bytes
    /// unless something other than its generation changes.
    fn render(&self, sequence: u64, old: &BTreeMap<u64, Bytes>) -> BTreeMap<u64, Bytes> {
        let mut out = BTreeMap::new();
        let mut put = |home: u64, build: &dyn Fn(u64) -> Result<Block, Error>| {
            let block = match old.get(&home) {
                Some(before) => {
                    let generation = u64::from_le_bytes(before[48..56].try_into().unwrap());
                    // An item written now cannot live in an older leaf, so an
                    // error here also means that the block changed.
                    if build(generation).is_ok_and(|b| **before == b) {
                        before.clone()
                    } else {
                        Arc::new(build(sequence).unwrap())
                    }
                }
                None => Arc::new(build(sequence).unwrap()),
            };
            out.insert(home, block);
        };
        let ctx = &self.ctx;
        let group = &ctx.group;
        let directories = self
            .nodes
            .values()
            .filter(|n| n.mode & mode::S_IFMT == mode::S_IFDIR)
            .count() as u64;
        let anchor = Anchor {
            inode_root: group.data_start(),
            orphan_root: self.orphan_leaf.unwrap_or(0),
            next_inode: self.next_inode,
            inodes: self.nodes.len() as u64,
            directories,
            free_blocks: self.anchor_free,
            reserve_blocks: astrafs_core::format2::mkfs::default_reserve(group),
            ..Anchor::default()
        };
        put(group.start(), &|generation| {
            let mut block = [0; 4096];
            anchor.encode(generation, ctx, &mut block)?;
            Ok(block)
        });
        for k in 0..group.bitmap_blocks() {
            put(group.bitmap_start() + k, &|generation| {
                let mut bits = [0; BODY];
                for i in 0..BITS_PER_BITMAP_BLOCK {
                    let address = group.start() + k * BITS_PER_BITMAP_BLOCK + i;
                    if address < group.data_start()
                        || address >= group.end()
                        || self.used.contains(&address)
                    {
                        bits[(i / 8) as usize] |= 1 << (i % 8);
                    }
                }
                let mut block = [0; 4096];
                Bitmap::encode(k, &bits, generation, ctx, &mut block)?;
                Ok(block)
            });
        }
        put(group.data_start(), &|generation| {
            let (envelope, expect) = tree(
                Magic::Inode,
                group.data_start(),
                Owner::Group,
                generation,
                ctx,
            );
            let records: Vec<_> = self.nodes.iter().map(|(n, x)| self.record(*n, x)).collect();
            let mut block = [0; 4096];
            InodeLeaf::encode(&envelope, &records, &expect, ctx, &mut block)?;
            Ok(block)
        });
        if let Some(home) = self.orphan_leaf {
            put(home, &|generation| {
                let (envelope, expect) = tree(Magic::Orphan, home, Owner::Group, generation, ctx);
                let records: Vec<_> = self
                    .orphans
                    .iter()
                    .map(|(&inode, &(kind, cursor))| OrphanRecord {
                        inode,
                        kind,
                        cursor,
                    })
                    .collect();
                let mut block = [0; 4096];
                OrphanLeaf::encode(&envelope, &records, &expect, ctx, &mut block)?;
                Ok(block)
            });
        }
        for (&number, node) in &self.nodes {
            let Some(home) = node.leaf else { continue };
            let owner = Owner::Inode {
                number,
                generation: node.generation,
            };
            put(home, &|generation| {
                let mut block = [0; 4096];
                if node.mode & mode::S_IFMT == mode::S_IFDIR {
                    let (envelope, expect) = tree(Magic::Directory, home, owner, generation, ctx);
                    let mut entries: Vec<_> = node
                        .names
                        .iter()
                        .map(|(name, &inode)| DirEntry {
                            key: entry_key(&ctx.hash_key, name.as_bytes(), 0).unwrap(),
                            inode,
                            kind: (self.nodes[&inode].mode >> 12) as u8,
                            name: name.as_bytes(),
                        })
                        .collect();
                    entries.sort_by_key(|e| e.key);
                    DirLeaf::encode(&envelope, &entries, &expect, ctx, &mut block)?;
                } else {
                    let (envelope, expect) = tree(Magic::Extent, home, owner, generation, ctx);
                    let items = items(node);
                    let specs: Vec<_> = items
                        .iter()
                        .map(|(item, digests)| ItemSpec {
                            item: *item,
                            digests: self.digests(item, digests),
                        })
                        .collect();
                    ExtentLeaf::encode(&envelope, &specs, &expect, ctx, &mut block)?;
                }
                Ok(block)
            });
        }
        out
    }

    fn digests<'a>(&self, item: &Item, digests: &'a [u64]) -> &'a [u64] {
        if item.has_digests(self.ctx.features.integrity()) {
            digests
        } else {
            &[]
        }
    }

    fn inline(&self, node: &Node, out: &mut [u8]) -> Option<usize> {
        let items = items(node);
        let specs: Vec<_> = items
            .iter()
            .map(|(item, digests)| ItemSpec {
                item: *item,
                digests: self.digests(item, digests),
            })
            .collect();
        InlineItems::pack(&specs, self.ctx.features.integrity(), out).ok()
    }

    fn record(&self, number: u64, node: &Node) -> InodeRecord {
        let directory = node.mode & mode::S_IFMT == mode::S_IFDIR;
        let mut record = InodeRecord {
            number,
            generation: node.generation,
            mode: node.mode,
            links: node.links,
            size: node.size,
            blocks: node.cells.len() as u64 + u64::from(node.leaf.is_some()),
            atime: TIME,
            mtime: TIME,
            ctime: TIME,
            birth: TIME,
            type_word: if directory { node.parent } else { 0 },
            ..InodeRecord::default()
        };
        if let Some(leaf) = node.leaf {
            record.data_format = fork::TREE;
            record.data_bytes = 16;
            record.fork[..8].copy_from_slice(&leaf.to_le_bytes());
        } else if !node.cells.is_empty() {
            record.data_format = fork::EXTENTS;
            record.data_bytes = self.inline(node, &mut record.fork).unwrap() as u16;
        }
        // The change counter follows the visible state, so an inode-only
        // change is a real change of the record.
        let seen = &self.view.inodes[&number];
        record.change = (seen.size + u64::from(seen.links)).saturating_sub(1);
        record
    }

    fn add(&mut self, name: &str, node: Node) -> u64 {
        let number = self.next_inode;
        self.next_inode += 1;
        self.view.inodes.insert(
            number,
            Seen {
                mode: node.mode,
                links: node.links,
                size: node.size,
                ..Seen::default()
            },
        );
        self.nodes.insert(number, node);
        self.view.names.insert((1, name.into()), number);
        if self.nodes[&1].leaf.is_none() {
            let leaf = self.allocate();
            let root = self.nodes.get_mut(&1).unwrap();
            root.leaf = Some(leaf);
            root.size = 4096;
            self.view.inodes.get_mut(&1).unwrap().size = 4096;
        }
        let root = self.nodes.get_mut(&1).unwrap();
        root.names.insert(name.into(), number);
        number
    }

    fn release(&mut self, block: u64, freed: &mut Vec<u64>) {
        assert!(self.used.remove(&block));
        self.quarantine.insert(block);
        freed.push(block);
    }

    /// Give an inode a mapping leaf when its items no longer fit inline.
    fn fit(&mut self, number: u64) {
        let node = &self.nodes[&number];
        let mut fork = [0; 112];
        if node.leaf.is_none() && !node.cells.is_empty() && self.inline(node, &mut fork).is_none() {
            let leaf = self.allocate();
            self.nodes.get_mut(&number).unwrap().leaf = Some(leaf);
        }
    }

    fn write(
        &mut self,
        number: u64,
        logical: u64,
        bytes: &Bytes,
        sequence: u64,
        freed: &mut Vec<u64>,
    ) -> (u64, Bytes) {
        let old = self.nodes[&number].cells.get(&logical).cloned();
        let (physical, allocated_at) = match &old {
            Some(cell) if !cell.written => (cell.physical, cell.allocated_at),
            _ => (self.allocate(), sequence),
        };
        if let Some(cell) = old.filter(|c| c.written) {
            self.release(cell.physical, freed);
        }
        let node = self.nodes.get_mut(&number).unwrap();
        let digest = Binding {
            volume_id: self.ctx.volume_id,
            group: self.ctx.group.id(),
            inode: number,
            inode_generation: node.generation,
            logical,
            physical,
            allocation_generation: allocated_at,
        }
        .digest(bytes);
        node.cells.insert(
            logical,
            Cell {
                physical,
                written: true,
                allocated_at,
                written_at: sequence,
                digest,
            },
        );
        let seen = self.view.inodes.get_mut(&number).unwrap();
        seen.data.insert(logical, bytes.clone());
        (physical, bytes.clone())
    }

    fn resize(&mut self, number: u64, size: u64) {
        self.nodes.get_mut(&number).unwrap().size = size;
        self.view.inodes.get_mut(&number).unwrap().size = size;
    }

    fn orphan(&mut self, number: u64, kind: OrphanKind, cursor: u64) {
        if self.orphan_leaf.is_none() {
            self.orphan_leaf = Some(self.allocate());
        }
        self.orphans.insert(number, (kind, cursor));
        self.view.orphans.insert(number, (kind.byte(), cursor));
    }

    /// Apply several operations as one transaction and return its blocks.
    pub fn apply(&mut self, ops: &[Op]) -> Txn {
        let sequence = self.sequence + 1;
        let mut freed = Vec::new();
        let mut data = Vec::new();
        let file = |mode| Node {
            mode: mode | 0o644,
            generation: sequence,
            links: 1,
            ..Node::default()
        };
        for op in ops {
            match op {
                Op::Create(name) => {
                    self.add(name, file(mode::S_IFREG));
                }
                Op::Mkdir(name) => {
                    let node = Node {
                        links: 2,
                        parent: 1,
                        ..file(mode::S_IFDIR)
                    };
                    self.add(name, node);
                    self.nodes.get_mut(&1).unwrap().links += 1;
                    self.view.inodes.get_mut(&1).unwrap().links += 1;
                }
                Op::Reserve(name, first, count) => {
                    let number = self.inode(name);
                    for logical in *first..first + count {
                        let cell = Cell {
                            physical: self.allocate(),
                            written: false,
                            allocated_at: sequence,
                            written_at: 0,
                            digest: 0,
                        };
                        let cells = &mut self.nodes.get_mut(&number).unwrap().cells;
                        assert!(cells.insert(logical, cell).is_none());
                    }
                    let size = self.nodes[&number].size.max((first + count) * 4096);
                    self.resize(number, size);
                    self.fit(number);
                }
                Op::Write(name, first, tags) => {
                    let number = self.inode(name);
                    for (logical, &tag) in (*first..).zip(tags) {
                        let block =
                            self.write(number, logical, &content(tag), sequence, &mut freed);
                        data.push(block);
                    }
                    let end = (first + tags.len() as u64) * 4096;
                    let size = self.nodes[&number].size.max(end);
                    self.resize(number, size);
                    self.fit(number);
                }
                Op::Rename(from, to) => {
                    let moved = self.inode(from);
                    let root = self.nodes.get_mut(&1).unwrap();
                    root.names.remove(*from);
                    let replaced = root.names.insert((*to).into(), moved);
                    self.view.names.remove(&(1, (*from).into()));
                    self.view.names.insert((1, (*to).into()), moved);
                    if let Some(old) = replaced {
                        let node = self.nodes.remove(&old).unwrap();
                        self.view.inodes.remove(&old);
                        for block in node.cells.values().map(|c| c.physical).chain(node.leaf) {
                            self.release(block, &mut freed);
                        }
                    }
                }
                Op::UnlinkOpen(name) => {
                    let number = self.inode(name);
                    self.nodes.get_mut(&1).unwrap().names.remove(*name);
                    self.nodes.get_mut(&number).unwrap().links = 0;
                    self.view.names.remove(&(1, (*name).into()));
                    self.view.inodes.get_mut(&number).unwrap().links = 0;
                    self.orphan(number, OrphanKind::Unlinked, 0);
                }
                Op::TruncateBegin(name, keep, down_to) => {
                    let number = self.inode(name);
                    self.resize(number, keep * 4096);
                    let node = self.nodes.get_mut(&number).unwrap();
                    let gone = node.cells.split_off(down_to);
                    for cell in gone.values() {
                        self.release(cell.physical, &mut freed);
                    }
                    let seen = self.view.inodes.get_mut(&number).unwrap();
                    seen.data.retain(|l, _| l < down_to);
                    self.orphan(number, OrphanKind::Truncate, *keep);
                }
                Op::TruncateFinish(name) => {
                    let number = self.inode(name);
                    let keep = self.nodes[&number].size / 4096;
                    let node = self.nodes.get_mut(&number).unwrap();
                    let gone = node.cells.split_off(&keep);
                    for cell in gone.values() {
                        self.release(cell.physical, &mut freed);
                    }
                    let seen = self.view.inodes.get_mut(&number).unwrap();
                    seen.data.retain(|l, _| *l < keep);
                    self.orphans.remove(&number);
                    self.view.orphans.remove(&number);
                    if self.orphans.is_empty() {
                        let leaf = self.orphan_leaf.take().unwrap();
                        self.release(leaf, &mut freed);
                    }
                }
                Op::LongSymlink(name, tag) => {
                    let node = Node {
                        size: 200,
                        ..file(mode::S_IFLNK)
                    };
                    let number = self.add(name, node);
                    let block = self.write(number, 0, &content(*tag), sequence, &mut freed);
                    data.push(block);
                }
                Op::Touch(name) => {
                    let number = self.inode(name);
                    let size = self.nodes[&number].size + 1;
                    self.resize(number, size);
                }
            }
        }
        // An inode-count change logs the anchor anyway, and then the free
        // count is exact. Otherwise it stays advisory.
        let logged = |v: &Self| (v.nodes.len(), v.next_inode, v.orphan_leaf);
        let before = Anchor::decode(
            &self.homes[&self.ctx.group.start()],
            Generation::AtMost(sequence),
            &self.ctx,
        )
        .unwrap();
        let now = logged(self);
        let was = (
            before.inodes as usize,
            before.next_inode,
            Some(before.orphan_root).filter(|&r| r != 0),
        );
        if now != was || self.exact_anchor {
            self.anchor_free = self.free();
        }
        let homes = self.render(sequence, &self.homes);
        let images = homes
            .iter()
            .filter(|&(home, block)| self.homes.get(home) != Some(block))
            .map(|(home, block)| (*home, block.clone()))
            .collect();
        self.homes = homes;
        self.sequence = sequence;
        data.sort_by_key(|(block, _)| *block);
        freed.sort();
        Txn {
            images,
            data,
            freed: freed.into_iter().map(|b| (b, 1)).collect(),
            order: self.order,
        }
    }

    /// Read the volume from `read` through the codecs and compare everything:
    /// exact home bytes, the logical view, the bitmap against the blocks in
    /// use, and the summary. `eio` names the blocks that must fail.
    pub fn check(&self, read: &mut dyn FnMut(u64) -> Block, eio: &[u64]) -> Result<(), String> {
        for (&home, block) in &self.homes {
            if read(home) != **block {
                return Err(format!(
                    "home {home} differs from sequence {}",
                    self.sequence
                ));
            }
        }
        let (view, used) = decode(&self.ctx, read)?;
        let mut want = self.view.clone();
        for (number, node) in &self.nodes {
            for (logical, cell) in &node.cells {
                if eio.contains(&cell.physical) {
                    let seen = want.inodes.get_mut(number).unwrap();
                    seen.data.remove(logical);
                    seen.eio.insert(*logical);
                }
            }
        }
        if view != want {
            return Err(format!("view of sequence {}: {view:?}", self.sequence));
        }
        if used != self.used {
            return Err("blocks in use differ".into());
        }
        let group = &self.ctx.group;
        let limit = Generation::AtMost(self.sequence);
        for j in 0..group.summary_blocks() {
            let address = group.summary_start() + j;
            let block = read(address);
            let summary = Summary::decode(&block, address, limit, &self.ctx)
                .map_err(|e| format!("summary {address}: {e}"))?;
            for k in (0..group.bitmap_blocks()).filter(|k| k / 1007 == j) {
                let home = group.bitmap_start() + k;
                let block = read(home);
                let bitmap = Bitmap::decode(&block, home, limit, &self.ctx).unwrap();
                summary.compare(&bitmap).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }
}

/// Merge neighbouring cells into items of at most 64 blocks.
fn items(node: &Node) -> Vec<(Item, Vec<u64>)> {
    let mut out: Vec<(Item, Vec<u64>)> = Vec::new();
    for (&logical, cell) in &node.cells {
        let state = if cell.written {
            State::Written
        } else {
            State::Unwritten
        };
        if let Some((last, digests)) = out.last_mut() {
            let n = u64::from(last.blocks);
            if last.logical + n == logical
                && last.physical + n == cell.physical
                && last.state == state
                && last.allocation_generation == cell.allocated_at
                && last.data_generation == cell.written_at
                && n < 64
            {
                last.blocks += 1;
                digests.push(cell.digest);
                continue;
            }
        }
        out.push((
            Item {
                logical,
                physical: cell.physical,
                blocks: 1,
                state,
                allocation_generation: cell.allocated_at,
                data_generation: cell.written_at,
            },
            vec![cell.digest],
        ));
    }
    out
}

/// Walk the fixture's one-level trees from the anchor through the codecs.
fn decode(
    ctx: &Context,
    read: &mut dyn FnMut(u64) -> Block,
) -> Result<(View, BTreeSet<u64>), String> {
    let group = &ctx.group;
    let limit = Generation::AtMost(u64::MAX);
    let text = |e: Error| e.to_string();
    let anchor = Anchor::decode(&read(group.start()), limit, ctx).map_err(text)?;
    let expect = |magic, address, owner| Expect {
        magic: MagicRule::Exactly(magic, 0),
        address,
        owner,
        generation: limit,
        position: Position::Root,
    };
    let mut view = View::default();
    let mut used = BTreeSet::from([anchor.inode_root]);
    let root = read(anchor.inode_root);
    let leaf = InodeLeaf::decode(
        &root,
        &expect(Magic::Inode, anchor.inode_root, Owner::Group),
        ctx,
    )
    .map_err(text)?;
    let integrity = ctx.features.integrity();
    for i in 0..leaf.len() {
        let record = leaf.record(i).unwrap();
        let mut seen = Seen {
            mode: record.mode,
            links: record.links,
            size: record.size,
            ..Seen::default()
        };
        let mut item = |item: ItemRef<'_>, read: &mut dyn FnMut(u64) -> Block| {
            for j in 0..item.item().blocks {
                let binding =
                    Binding::for_item(ctx, record.number, record.generation, item.item(), j)
                        .unwrap();
                if !used.insert(binding.physical) {
                    return Err(format!("block {} is owned twice", binding.physical));
                }
                if item.item().state == State::Unwritten {
                    continue;
                }
                let bytes = read(binding.physical);
                if integrity && item.digest(j) != Some(binding.digest(&bytes)) {
                    seen.eio.insert(binding.logical);
                } else {
                    seen.data.insert(binding.logical, Arc::new(bytes));
                }
            }
            Ok(())
        };
        if let Some(inline) = leaf.inline_items(i, ctx) {
            for k in 0..inline.len() {
                item(inline.item(k, ctx).unwrap(), read)?;
            }
        }
        if record.data_format == fork::TREE {
            let home = u64::from_le_bytes(record.fork[..8].try_into().unwrap());
            let owner = Owner::Inode {
                number: record.number,
                generation: record.generation,
            };
            let block = read(home);
            if record.mode & mode::S_IFMT == mode::S_IFDIR {
                let leaf = DirLeaf::decode(&block, &expect(Magic::Directory, home, owner), ctx)
                    .map_err(text)?;
                leaf.check_keys(&ctx.hash_key).map_err(text)?;
                for k in 0..leaf.len() {
                    let e = leaf.entry(k).unwrap();
                    let name = String::from_utf8(e.name.to_vec()).unwrap();
                    view.names.insert((record.number, name), e.inode);
                }
            } else {
                let leaf = ExtentLeaf::decode(&block, &expect(Magic::Extent, home, owner), ctx)
                    .map_err(text)?;
                for k in 0..leaf.len() {
                    item(leaf.item(k, ctx).unwrap(), read)?;
                }
            }
            if !used.insert(home) {
                return Err(format!("leaf {home} is owned twice"));
            }
        }
        view.inodes.insert(record.number, seen);
    }
    if anchor.orphan_root != 0 {
        used.insert(anchor.orphan_root);
        let block = read(anchor.orphan_root);
        let leaf = OrphanLeaf::decode(
            &block,
            &expect(Magic::Orphan, anchor.orphan_root, Owner::Group),
            ctx,
        )
        .map_err(text)?;
        for k in 0..leaf.len() {
            let r = leaf.record(k).unwrap();
            view.orphans.insert(r.inode, (r.kind.byte(), r.cursor));
        }
    }
    let mut set = BTreeSet::new();
    for k in 0..group.bitmap_blocks() {
        let home = group.bitmap_start() + k;
        let block = read(home);
        let bitmap = Bitmap::decode(&block, home, limit, ctx).map_err(text)?;
        let first = group.start() + k * BITS_PER_BITMAP_BLOCK;
        for address in
            first.max(group.data_start())..(first + BITS_PER_BITMAP_BLOCK).min(group.end())
        {
            let i = address - first;
            if bitmap.is_set(i) == Some(true) {
                set.insert(address);
            }
        }
    }
    if set != used {
        return Err("bitmap and owners differ".into());
    }
    Ok((view, used))
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Fixture trees of all four kinds, built bottom up through the codecs. An
//! item is a pure function of its key, so a sorted list of keys is the whole
//! model of a tree. Also used by the `format2_tree_walk` fuzz target.

use astrafs_core::{
    Block, ReadBlocks,
    format2::{
        Context,
        anchor::Anchor,
        dir::{DirEntry, DirLeaf},
        envelope::{self, Envelope, Expect, Generation, MagicRule, Owner, Position},
        header::{Features, VolumeHeader},
        inode::{InodeLeaf, InodeRecord, fork, mode},
        journal::tail::Tail,
        mapping::{ExtentLeaf, Item, ItemRef, ItemSpec, State},
        node::{InternalNode, NodeEntry},
        orphan::{OrphanKind, OrphanLeaf, OrphanRecord},
        tree::{
            BlockClaim, Directory, Extents, FileMap, Inodes, Orphans, Root, Tree, TreeError,
            directory_root, extent_root, inode_root, orphan_root,
            resume::{Now, PendingError, PendingLookup, Progress},
        },
        view::{Counts, Offline, View},
    },
};
use std::collections::BTreeMap;

pub const VOLUME: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
/// The inode that owns the directory and mapping trees.
pub const OWNER: (u64, u64) = (77, 3);

pub fn context(blocks: u64, groups: u32, journal: u32, id: u32) -> Context {
    let header = VolumeHeader {
        blocks,
        volume_id: VOLUME,
        generation: 1,
        features: Features {
            compat: 0,
            ro_compat: 0,
            incompat: 0,
        },
        groups,
        journal,
        hash_key: core::array::from_fn(|i| 0xa0 + i as u8),
        label: [0; 64],
    };
    let mut block = [0; 4096];
    Context::new(&header.encode(0, &mut block).unwrap(), id).unwrap()
}

/// A tail at `c`, only to name an image at rest.
pub fn at_rest(ctx: &Context, c: u64) -> Offline {
    let tail = Tail {
        k: c,
        c,
        next: ctx.group.ring_start(),
        chain: 0,
        flags: 0,
        epoch: 1,
        floor: 0,
    };
    Offline::at(*ctx, &tail)
}

/// A tree kind with its fixture items.
pub trait Kind: Tree {
    fn owner() -> Owner;
    fn leaf(envelope: &Envelope, keys: &[u64], expect: &Expect, ctx: &Context, out: &mut Block);
    /// The key of an item, whatever else it holds.
    fn raw(item: &Self::Item<'_>) -> u64;
    /// The key of an item, after a full comparison with the expected item.
    fn key(item: &Self::Item<'_>, ctx: &Context) -> u64;
    fn root(address: u64, level: u8) -> Root<Self>
    where
        Self: Sized;
}

fn anchor(inode: (u64, u8), orphan: (u64, u8)) -> Anchor {
    Anchor {
        inode_root: inode.0,
        inode_root_level: inode.1,
        orphan_root: orphan.0,
        orphan_root_level: orphan.1,
        ..Anchor::default()
    }
}

fn inode(key: u64) -> InodeRecord {
    if key == 1 {
        // Always the root directory.
        return InodeRecord {
            number: 1,
            generation: 1,
            mode: mode::S_IFDIR | 0o755,
            links: 2,
            type_word: 1,
            ..InodeRecord::default()
        };
    }
    InodeRecord {
        number: key,
        generation: 1 + key % 7,
        mode: mode::S_IFREG | 0o600,
        links: 1,
        uid: (key >> 3) as u32,
        ..InodeRecord::default()
    }
}

/// A record whose fork names a tree of its own.
pub fn owner(kind: u16, address: u64, level: u8) -> InodeRecord {
    let mut record = InodeRecord {
        number: OWNER.0,
        generation: OWNER.1,
        mode: kind,
        data_format: fork::TREE,
        data_bytes: 16,
        ..InodeRecord::default()
    };
    record.fork[..8].copy_from_slice(&address.to_le_bytes());
    record.fork[8] = level;
    record
}

const INODE: Owner = Owner::Inode {
    number: OWNER.0,
    generation: OWNER.1,
};

impl Kind for Inodes {
    fn owner() -> Owner {
        Owner::Group
    }
    fn leaf(e: &Envelope, keys: &[u64], expect: &Expect, ctx: &Context, out: &mut Block) {
        let records: Vec<_> = keys.iter().map(|k| inode(*k)).collect();
        InodeLeaf::encode(e, &records, expect, ctx, out).unwrap();
    }
    fn raw(item: &InodeRecord) -> u64 {
        item.number
    }
    fn key(item: &InodeRecord, _: &Context) -> u64 {
        assert_eq!(*item, inode(item.number));
        item.number
    }
    fn root(address: u64, level: u8) -> Root<Self> {
        inode_root(&anchor((address, level), (0, 0)))
    }
}

/// Reference A wants this exact record.
fn orphan(key: u64) -> OrphanRecord {
    OrphanRecord {
        inode: key,
        kind: OrphanKind::Unlinked,
        cursor: 0,
    }
}

impl Kind for Orphans {
    fn owner() -> Owner {
        Owner::Group
    }
    fn leaf(e: &Envelope, keys: &[u64], expect: &Expect, ctx: &Context, out: &mut Block) {
        let records: Vec<_> = keys.iter().map(|k| orphan(*k)).collect();
        OrphanLeaf::encode(e, &records, expect, ctx, out).unwrap();
    }
    fn raw(item: &OrphanRecord) -> u64 {
        item.inode
    }
    fn key(item: &OrphanRecord, _: &Context) -> u64 {
        assert_eq!(*item, orphan(item.inode));
        item.inode
    }
    fn root(address: u64, level: u8) -> Root<Self> {
        orphan_root(&anchor((0, 0), (address, level))).unwrap()
    }
}

fn name(key: u64) -> String {
    format!("{key:x}{}", "-".repeat((key % 40) as usize))
}

impl Kind for Directory {
    fn owner() -> Owner {
        INODE
    }
    fn leaf(e: &Envelope, keys: &[u64], expect: &Expect, ctx: &Context, out: &mut Block) {
        let names: Vec<_> = keys.iter().map(|k| name(*k)).collect();
        let entries: Vec<_> = keys
            .iter()
            .zip(&names)
            .map(|(k, n)| DirEntry {
                key: *k,
                inode: 2 + k % 1000,
                kind: 8,
                name: n.as_bytes(),
            })
            .collect();
        DirLeaf::encode(e, &entries, expect, ctx, out).unwrap();
    }
    fn raw(item: &DirEntry<'_>) -> u64 {
        item.key
    }
    fn key(item: &DirEntry<'_>, _: &Context) -> u64 {
        assert_eq!(item.name, name(item.key).as_bytes());
        assert_eq!(item.inode, 2 + item.key % 1000);
        item.key
    }
    fn root(address: u64, level: u8) -> Root<Self> {
        directory_root(&owner(mode::S_IFDIR, address, level))
            .unwrap()
            .unwrap()
    }
}

/// Three blocks per item. Keys must be at least three apart.
pub fn extent(key: u64, ctx: &Context) -> Item {
    let group = &ctx.group;
    let room = group.end() - group.data_start() - 3;
    Item {
        logical: key,
        physical: group.data_start() + key.wrapping_mul(7919) % room,
        blocks: 3,
        state: State::Unwritten,
        allocation_generation: 1,
        data_generation: 0,
    }
}

impl Kind for Extents {
    fn owner() -> Owner {
        INODE
    }
    fn leaf(e: &Envelope, keys: &[u64], expect: &Expect, ctx: &Context, out: &mut Block) {
        let items: Vec<_> = keys
            .iter()
            .map(|k| ItemSpec {
                item: extent(*k, ctx),
                digests: &[],
            })
            .collect();
        ExtentLeaf::encode(e, &items, expect, ctx, out).unwrap();
    }
    fn raw(item: &ItemRef<'_>) -> u64 {
        item.item().logical
    }
    fn key(item: &ItemRef<'_>, ctx: &Context) -> u64 {
        let item = item.item();
        assert_eq!(*item, extent(item.logical, ctx));
        item.logical
    }
    fn root(address: u64, level: u8) -> Root<Self> {
        match extent_root(&owner(mode::S_IFREG, address, level)).unwrap() {
            FileMap::Tree(root) => root,
            other => panic!("{other:?}"),
        }
    }
}

fn frame<K: Kind>(
    ctx: &Context,
    address: u64,
    level: u8,
    generation: u64,
    position: Position,
) -> (Envelope, Expect) {
    let (number, inode_generation) = match K::owner() {
        Owner::Inode { number, generation } => (number, generation),
        _ => (0, 0),
    };
    (
        Envelope {
            magic: K::MAGIC,
            address,
            volume_id: ctx.volume_id,
            group: ctx.group.id(),
            level,
            count: 0,
            owner: number,
            generation,
            owner_generation: inode_generation,
        },
        Expect {
            magic: MagicRule::Exactly(K::MAGIC, level),
            address,
            owner: K::owner(),
            generation: Generation::Exactly(generation),
            position,
        },
    )
}

pub fn leaf<K: Kind>(ctx: &Context, address: u64, generation: u64, keys: &[u64]) -> Block {
    let (e, expect) = frame::<K>(ctx, address, 0, generation, Position::Unknown);
    let mut out = [0; 4096];
    K::leaf(&e, keys, &expect, ctx, &mut out);
    out
}

/// A mapping leaf with any items.
pub fn mapping(ctx: &Context, address: u64, generation: u64, items: &[Item]) -> Block {
    let (e, expect) = frame::<Extents>(ctx, address, 0, generation, Position::Unknown);
    let items: Vec<_> = items
        .iter()
        .map(|item| ItemSpec {
            item: *item,
            digests: &[],
        })
        .collect();
    let mut out = [0; 4096];
    ExtentLeaf::encode(&e, &items, &expect, ctx, &mut out).unwrap();
    out
}

pub fn node<K: Kind>(
    ctx: &Context,
    address: u64,
    level: u8,
    generation: u64,
    entries: &[(u64, u64)],
) -> Block {
    let (e, expect) = frame::<K>(ctx, address, level, generation, Position::Unknown);
    let entries: Vec<_> = entries
        .iter()
        .map(|&(key, child)| NodeEntry { key, child })
        .collect();
    let mut out = [0; 4096];
    InternalNode::encode(&e, &entries, &expect, ctx, &mut out).unwrap();
    out
}

/// Seal a changed block, whatever its type.
pub fn seal(block: &mut Block) {
    let crc = envelope::canonical(block);
    block[4092..].copy_from_slice(&crc.to_le_bytes());
}

pub struct Built<K> {
    pub root: Root<K>,
    pub blocks: BTreeMap<u64, Block>,
    pub keys: Vec<u64>,
}

/// Build a tree of `height` levels above the leaves. Leaf `i` holds
/// `leaves[i]`. `fan` children share a parent where that leaves two or more
/// for the root, and nodes with one child fill the rest. `address` names each
/// new block. The separator of a subtree is `split(last key before it, its
/// first key)`.
pub fn tree<K: Kind>(
    ctx: &Context,
    generation: u64,
    leaves: &[Vec<u64>],
    height: u8,
    fan: usize,
    mut address: impl FnMut() -> u64,
    mut split: impl FnMut(Option<u64>, u64) -> u64,
) -> Built<K> {
    let mut blocks = BTreeMap::new();
    let mut previous = None;
    let mut row = Vec::new();
    for keys in leaves {
        let at = address();
        assert!(
            blocks
                .insert(at, leaf::<K>(ctx, at, generation, keys))
                .is_none()
        );
        let first = keys.first().copied().unwrap_or(0);
        row.push((split(previous, first), at));
        previous = keys.last().copied();
    }
    for level in 1..=height {
        let width = if level == height {
            row.len()
        } else {
            fan.min(row.len() / 2).max(1)
        };
        let mut next = Vec::new();
        for children in row.chunks(width) {
            let at = address();
            let block = node::<K>(ctx, at, level, generation, children);
            assert!(blocks.insert(at, block).is_none());
            next.push((children[0].0, at));
        }
        row = next;
    }
    assert_eq!(row.len(), 1);
    Built {
        root: K::root(row[0].1, height),
        blocks,
        keys: leaves.concat(),
    }
}

/// A sparse read-only device with a trace. Blocks may lie anywhere.
#[derive(Default)]
pub struct Shelf {
    pub blocks: BTreeMap<u64, Block>,
    pub reads: Vec<u64>,
    /// Fail the read of this block.
    pub bad: Option<u64>,
    pub closed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShelfError(pub u64);

impl Shelf {
    pub fn new(blocks: BTreeMap<u64, Block>) -> Self {
        Self {
            blocks,
            ..Self::default()
        }
    }
}

impl ReadBlocks for Shelf {
    type Error = ShelfError;
    fn requires_reopen(&self) -> bool {
        self.closed
    }
    fn capacity(&mut self) -> Result<u64, ShelfError> {
        Ok(1 << 52)
    }
    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), ShelfError> {
        self.reads.push(block);
        if self.bad == Some(block) {
            // A short transfer: the start arrives, then the read fails.
            out[..512].fill(0x77);
            return Err(ShelfError(block));
        }
        *out = self.blocks.get(&block).copied().unwrap_or([0; 4096]);
        Ok(())
    }
}

/// An exact lookup that comes back here for each read. What `read` says about the item, the
/// path, or the error, and the counts.
#[allow(clippy::type_complexity)]
pub fn find_later<K: Kind>(
    base: &Offline,
    shelf: &mut Shelf,
    root: &Root<K>,
    key: u64,
    read: impl Fn(&K::Item<'_>) -> u64,
) -> (
    Result<(Option<u64>, Vec<BlockClaim>), TreeError<ShelfError>>,
    Counts,
) {
    let mut op = PendingLookup::new(&View::new(shelf, base), root, key).unwrap();
    let page = Box::new([0xa5; 4096]);
    let mut ran = op.start(Now::new(shelf, base), page).unwrap();
    let result = loop {
        let mut request = match ran {
            Ok(Progress::Read(request)) => request,
            Ok(Progress::Done(found)) => {
                break Ok((found.item().as_ref().map(&read), found.path().collect()));
            }
            Err(failed) => match failed.error {
                PendingError::Tree(error) => break Err(error),
                other => panic!("{other:?}"),
            },
        };
        let block = request.block();
        let completion = match shelf.read(block, request.page_mut()) {
            Ok(()) => request.filled(block, 4096),
            Err(error) => request.failed(error),
        };
        ran = op.resume(Now::new(shelf, base), completion).unwrap();
    };
    (result, op.counts)
}

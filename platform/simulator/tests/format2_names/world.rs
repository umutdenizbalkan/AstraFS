// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One group under test, and a checker that shares no code with the trees. The
//! checker reads raw blocks, follows the pointers with its own parser and
//! holds what it finds against the bitmap and the counters.

#[allow(dead_code)]
#[path = "../format2_fsck/check.rs"]
pub mod check;

use crate::{
    desk::{Sheets, Writer, session_with, volume},
    rig::{Heap, peek},
};
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        Context,
        alloc::{Allocator, Need, Plan, PlanError, Purpose, Stats},
        inode::{InodeRecord, Timestamp},
        journal::writer::{Checkpoint, Clean, CommitOrder, Trigger},
        mkfs::Integrity,
        mutate::Workspace,
        names::{InodeId, NameError},
        namespace::{Attributes, Namespace, NewInode, Renamed},
        view::{Counts, View},
    },
};
use astrafs_simulator::{Image, Simulator};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub const ORDERS: [CommitOrder; 2] = [CommitOrder::TwoFlush, CommitOrder::DataCheck];

/// A new group of `dynamic` or one block less, for either commit order.
pub fn fresh(dynamic: u64, order: CommitOrder) -> (Image, Context) {
    volume(
        2 + 515 + dynamic,
        Integrity::Experimental {
            data_check: order == CommitOrder::DataCheck,
        },
    )
}

/// The size of a workload. Builds without optimization do a quarter of it.
pub const fn sized(full: u64) -> u64 {
    if cfg!(debug_assertions) {
        full / 4
    } else {
        full
    }
}

pub fn at(seconds: i64) -> Timestamp {
    Timestamp {
        seconds,
        nanoseconds: 5,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    Create(u64, Vec<u8>),
    Mkdir(u64, Vec<u8>),
    /// File, directory, name.
    Link(u64, u64, Vec<u8>),
    Unlink(u64, Vec<u8>),
    Rmdir(u64, Vec<u8>),
    /// From, old name, to, new name, whether it may replace.
    Rename(u64, Vec<u8>, u64, Vec<u8>, bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Done {
    New(u64),
    Changed,
    Unchanged,
}

pub const PURPOSES: [Purpose; 4] = [
    Purpose::Ordinary,
    Purpose::Overwrite,
    Purpose::TreeGrowth,
    Purpose::Deletion,
];

pub fn attributes(seconds: i64) -> Attributes {
    Attributes {
        permissions: 0o640,
        uid: seconds as u32,
        gid: 7,
    }
}

/// Join one operation to a plan.
pub fn apply<D: ReadBlocks>(
    ns: &mut Namespace<'_, '_, '_, '_, D, Heap>,
    plan: &mut Plan<'_, Heap>,
    op: &Op,
    seconds: i64,
) -> Result<Done, NameError<D::Error>> {
    apply_in(1, ns, plan, op, seconds)
}

/// The same in any group.
pub fn apply_in<D: ReadBlocks>(
    group: u32,
    ns: &mut Namespace<'_, '_, '_, '_, D, Heap>,
    plan: &mut Plan<'_, Heap>,
    op: &Op,
    seconds: i64,
) -> Result<Done, NameError<D::Error>> {
    let id = |number| InodeId { group, number };
    let now = at(seconds);
    let attributes = attributes(seconds);
    let mut create =
        |dir: u64, name: &[u8], new| ns.create(plan, id(dir), name, new, &attributes, now);
    match op {
        Op::Create(dir, name) => create(*dir, name, NewInode::File).map(|i| Done::New(i.number)),
        Op::Mkdir(dir, name) => {
            create(*dir, name, NewInode::Directory).map(|i| Done::New(i.number))
        }
        Op::Link(file, dir, name) => ns
            .link(plan, id(*file), id(*dir), name, now)
            .map(|_| Done::Changed),
        Op::Unlink(dir, name) => ns.unlink(plan, id(*dir), name, now).map(|()| Done::Changed),
        Op::Rmdir(dir, name) => ns.rmdir(plan, id(*dir), name, now).map(|()| Done::Changed),
        Op::Rename(from, old, to, new, replace) => ns
            .rename(plan, id(*from), old, id(*to), new, *replace, now)
            .map(|done| match done {
                Renamed::Moved => Done::Changed,
                Renamed::Unchanged => Done::Unchanged,
            }),
    }
}

/// What one plan did before its commit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cost {
    pub walks: Counts,
    pub ledger: Stats,
    pub images: usize,
    pub allocated: u64,
    pub freed: u64,
}

/// An open group. Each operation is one transaction unless a test says
/// otherwise.
pub struct World<'w, 'a, 'l, D> {
    pub device: &'w mut D,
    pub writer: &'w mut Writer<'a>,
    pub ledger: &'w mut Allocator<'l>,
    pub work: Box<Workspace>,
    pub sheets: Sheets,
    pub ctx: Context,
    pub order: CommitOrder,
    /// The next time stamp.
    pub clock: i64,
    pub checkpoints: u64,
    /// Those that a refused plan asked for because freed blocks had to wait.
    pub waits: u64,
    /// The most images of one transaction.
    pub most_images: usize,
    /// Work and size of the last plan, and whether it was refused.
    pub last: Cost,
}

/// Recover `device` and use the group.
pub fn open<D: BlockDevice, R>(
    device: &mut D,
    ctx: &Context,
    order: CommitOrder,
    f: impl FnOnce(&mut World<'_, '_, '_, D>) -> R,
) -> R
where
    D::Error: core::fmt::Debug,
{
    open_with(device, ctx, order, 64, f)
}

/// The same with a ledger for `runs` new runs of open plans.
pub fn open_with<D: BlockDevice, R>(
    device: &mut D,
    ctx: &Context,
    order: CommitOrder,
    runs: usize,
    f: impl FnOnce(&mut World<'_, '_, '_, D>) -> R,
) -> R
where
    D::Error: core::fmt::Debug,
{
    session_with(device, ctx, runs, |device, writer, ledger| {
        f(&mut World {
            device,
            writer,
            ledger,
            work: Box::default(),
            sheets: Sheets::new(250, 128),
            ctx: *ctx,
            order,
            clock: 100,
            checkpoints: 0,
            waits: 0,
            most_images: 0,
            last: Cost::default(),
        })
    })
    .unwrap()
    .1
}

/// Use the group of an image, then lose power.
pub fn on<R>(
    image: &Image,
    ctx: &Context,
    order: CommitOrder,
    f: impl FnOnce(&mut World<'_, '_, '_, Simulator>) -> R,
) -> (R, Image) {
    let mut sim = Simulator::reopen(image.clone());
    let result = open(&mut sim, ctx, order, f);
    (result, sim.into_durable())
}

impl<D: BlockDevice> World<'_, '_, '_, D>
where
    D::Error: core::fmt::Debug + PartialEq,
{
    pub fn checkpoint(&mut self) -> Checkpoint {
        self.checkpoints += 1;
        self.writer.checkpoint(self.device, Clean::Never).unwrap()
    }

    /// One plan: `f`, then the commit. A refused plan is dropped. Checkpoints
    /// run when the group asks for one.
    pub fn plan<R>(
        &mut self,
        mut f: impl FnMut(
            &mut Namespace<'_, '_, '_, '_, D, Heap>,
            &mut Plan<'_, Heap>,
        ) -> Result<R, NameError<D::Error>>,
    ) -> Result<R, NameError<D::Error>> {
        if self.writer.checkpoint_due().is_some() {
            self.checkpoint();
        }
        loop {
            let need = Need::default();
            let mut plan =
                self.ledger
                    .begin(self.device, self.writer, self.sheets.storage(), &need)?;
            let mut ns = Namespace {
                device: &mut *self.device,
                writer: &*self.writer,
                ledger: &mut *self.ledger,
                work: &mut *self.work,
                is_open: &|_| false,
                counts: Default::default(),
            };
            let before = ns.ledger.stats;
            let result = f(&mut ns, &mut plan);
            let after = ns.ledger.stats;
            self.last = Cost {
                walks: ns.counts,
                ledger: Stats {
                    summary_reads: after.summary_reads - before.summary_reads,
                    bitmap_reads: after.bitmap_reads - before.bitmap_reads,
                    fallback_reads: after.fallback_reads - before.fallback_reads,
                    count_reads: after.count_reads - before.count_reads,
                    searched: after.searched - before.searched,
                    reports: after.reports - before.reports,
                },
                images: plan.images(),
                allocated: PURPOSES.iter().map(|p| plan.drawn(*p).0).sum(),
                freed: plan.released().iter().map(|r| u64::from(r.1)).sum(),
            };
            let result = result.and_then(|value| {
                self.most_images = self.most_images.max(plan.images());
                if plan.images() != 0 {
                    self.ledger
                        .commit(self.device, self.writer, &mut plan, &[], self.order)?;
                }
                Ok(value)
            });
            self.ledger.abort(plan);
            if let Err(NameError::Plan(PlanError::CheckpointRequired(why))) = result {
                self.waits += u64::from(matches!(why, Trigger::Reuse { .. }));
                self.checkpoint();
                continue;
            }
            return result;
        }
    }

    /// One change of the caller's own, with one image.
    #[allow(dead_code)]
    pub fn edit(
        &mut self,
        f: impl FnOnce(&mut Namespace<'_, '_, '_, '_, D, Heap>, &mut Plan<'_, Heap>),
    ) {
        let storage = self.sheets.storage();
        let begun = self
            .ledger
            .begin(self.device, self.writer, storage, &Need::images(1));
        let mut plan = begun.unwrap();
        let mut ns = Namespace {
            device: &mut *self.device,
            writer: &*self.writer,
            ledger: &mut *self.ledger,
            work: &mut *self.work,
            is_open: &|_| false,
            counts: Default::default(),
        };
        f(&mut ns, &mut plan);
        self.ledger
            .commit(self.device, self.writer, &mut plan, &[], self.order)
            .unwrap();
        self.ledger.abort(plan);
    }

    pub fn run(&mut self, op: &Op) -> Result<Done, NameError<D::Error>> {
        self.clock += 1;
        let clock = self.clock;
        self.plan(|ns, plan| apply(ns, plan, op, clock))
    }

    /// The number of a new inode.
    pub fn make(&mut self, op: Op) -> u64 {
        match self.run(&op).unwrap() {
            Done::New(number) => number,
            other => panic!("{other:?}"),
        }
    }

    pub fn view(&mut self) -> View<'_, D> {
        View::new(self.device, self.writer)
    }

    /// The acknowledged state, block by block through the pins.
    pub fn state(&mut self) -> State {
        let Self {
            device,
            writer,
            ctx,
            ..
        } = self;
        State::read(ctx, |home| match writer.pinned(home) {
            Some(block) => *block,
            None => {
                let mut out = [0; 4096];
                device.read(home, &mut out).unwrap();
                out
            }
        })
    }
}

/// The state in the homes of an image at rest. The format 2 checker has to accept
/// it too, with the same counts.
pub fn state_of(image: &Image, ctx: &Context) -> State {
    let state = State::read(ctx, |home| peek(image, home));
    check::agrees(image, ctx, &totals(&state, ctx));
    state
}

/// What a checker has to count in this state.
pub fn totals(state: &State, ctx: &Context) -> check::Totals {
    let entries = || state.names.values().flatten();
    let stranger = |(key, e): &(&u64, &Named)| {
        let own = astrafs_core::format2::dir::entry_key(&ctx.hash_key, &e.name, 0);
        **key >> 7 != own.unwrap() >> 7
    };
    check::Totals {
        inodes: state.inodes.len() as u64,
        directories: state.inodes.values().filter(|r| r.is_dir()).count() as u64,
        entries: entries().count() as u64,
        orphans: state.orphans.len() as u64,
        items: state.files.values().map(|f| f.items.len() as u64).sum(),
        used: state.used.len() as u64,
        strangers: entries().filter(stranger).count() as u64,
    }
}

/// Recover from the device bytes alone. The new view and the installed homes
/// must agree. Returns the state and the recovered image.
pub fn recovered(image: &Image, ctx: &Context) -> (State, Image) {
    let (state, image) = on(image, ctx, CommitOrder::TwoFlush, |w| w.state());
    assert_eq!(state_of(&image, ctx), state);
    (state, image)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rec {
    pub generation: u64,
    pub mode: u16,
    pub links: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub blocks: u64,
    /// Access, modification, change and birth time.
    pub times: [(i64, u32); 4],
    pub change: u64,
    /// The type word.
    pub parent: u64,
    /// Root and level of the directory tree.
    pub tree: Option<(u64, u8)>,
    /// The target of a short symlink, which lies in the record.
    pub target: Vec<u8>,
}

impl Rec {
    /// Whether `told` says the same: an operation returned it, and this was read from the
    /// device and the pins by the offsets of the format.
    #[allow(dead_code)]
    pub fn check(&self, told: &InodeRecord) {
        let times = [told.atime, told.mtime, told.ctime, told.birth];
        let told = (
            (told.generation, told.mode, told.links, told.uid, told.gid),
            (told.size, told.blocks, told.change, told.type_word),
            times.map(|t| (t.seconds, t.nanoseconds)),
        );
        let stored = (
            (self.generation, self.mode, self.links, self.uid, self.gid),
            (self.size, self.blocks, self.change, self.parent),
            self.times,
        );
        assert_eq!(told, stored);
    }

    pub const fn is_dir(&self) -> bool {
        self.mode & 0o170_000 == 0o040_000
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub name: Vec<u8>,
    pub inode: u64,
    pub kind: u8,
}

/// One mapped block of a file.
#[derive(Clone, PartialEq, Eq)]
pub struct Cell {
    pub physical: u64,
    pub allocated: u64,
    /// 0 for an unwritten block.
    pub written: u64,
    /// The bytes on the device, unless unwritten.
    pub bytes: Option<Arc<Block>>,
}

impl core::fmt::Debug for Cell {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}@{}/{}", self.physical, self.allocated, self.written)
    }
}

/// The mapping of a file as it is stored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mapped {
    pub cells: BTreeMap<u64, Cell>,
    /// Logical and physical block, length, whether written, both generations.
    pub items: Vec<(u64, u64, u32, bool, u64, u64)>,
    /// Blocks of the tree, 0 for a mapping in the inode.
    pub tree_blocks: u64,
    pub leaves: u64,
    /// The end of the last item of each leaf.
    pub leaf_ends: Vec<u64>,
    /// The block of each leaf.
    pub leaf_blocks: Vec<u64>,
}

/// All of a group's namespace and its accounting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub inode_root: (u64, u8),
    pub next_inode: u64,
    pub inodes: BTreeMap<u64, Rec>,
    /// Entries by key, for each directory.
    pub names: BTreeMap<u64, BTreeMap<u64, Named>>,
    /// Root and level of the orphan tree, its blocks and its leaves.
    pub orphan_root: (u64, u8),
    pub orphan_blocks: (u64, usize),
    /// Kind and cursor by inode number.
    pub orphans: BTreeMap<u64, (u8, u64)>,
    /// Mappings of the regular files.
    pub files: BTreeMap<u64, Mapped>,
    /// Allocated dynamic blocks.
    pub used: BTreeSet<u64>,
    /// Blocks of the inode tree.
    pub inode_blocks: usize,
    /// Bytes used in the bodies of blocks that have a neighbor, and how many
    /// bytes there are.
    pub filled: (u64, u64),
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn u16_at(b: &[u8], at: usize) -> usize {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap()).into()
}

/// XXH64 with seed 0, written from its specification.
pub fn xxh64(message: &[u8]) -> u64 {
    const P: [u64; 5] = [
        0x9E37_79B1_85EB_CA87,
        0xC2B2_AE3D_27D4_EB4F,
        0x1656_67B1_9E37_79F9,
        0x85EB_CA77_C2B2_AE63,
        0x27D4_EB2F_1656_67C5,
    ];
    let round = |acc: u64, lane: u64| {
        acc.wrapping_add(lane.wrapping_mul(P[1]))
            .rotate_left(31)
            .wrapping_mul(P[0])
    };
    let mut v = [P[0].wrapping_add(P[1]), P[1], 0, 0u64.wrapping_sub(P[0])];
    // Every message here is a multiple of 32 bytes.
    assert!(message.len().is_multiple_of(32) && !message.is_empty());
    for stripe in message.chunks(32) {
        for (i, v) in v.iter_mut().enumerate() {
            *v = round(*v, u64_at(stripe, 8 * i));
        }
    }
    let mut h = v[0]
        .rotate_left(1)
        .wrapping_add(v[1].rotate_left(7))
        .wrapping_add(v[2].rotate_left(12))
        .wrapping_add(v[3].rotate_left(18));
    for lane in v {
        h = (h ^ round(0, lane)).wrapping_mul(P[0]).wrapping_add(P[3]);
    }
    h = h.wrapping_add(message.len() as u64);
    h = (h ^ h >> 33).wrapping_mul(P[1]);
    h = (h ^ h >> 29).wrapping_mul(P[2]);
    h ^ h >> 32
}

/// Read the items of one leaf or fork, `(key, payload)`, into a mapping.
fn take_items<'i>(
    ctx: &Context,
    owner: (u64, u64),
    newest: u64,
    items: impl Iterator<Item = (u64, &'i [u8])>,
    read: &mut dyn FnMut(u64) -> Block,
    out: &mut Mapped,
) {
    let integrity = ctx.features.integrity();
    for (logical, p) in items {
        let (physical, blocks) = (u64_at(p, 0), u32_at(p, 8));
        let (allocated, data) = (u64_at(p, 16), u64_at(p, 24));
        let written = p[12] == 1;
        assert!(p[12] == 1 || p[12] == 2);
        assert_eq!(p[13..16], [0; 3]);
        assert!(allocated >= 1 && allocated <= newest);
        if written {
            assert!(data >= allocated && data <= newest);
        } else {
            assert_eq!(data, 0);
        }
        let digests = if written && integrity { blocks } else { 0 };
        assert!(blocks >= 1 && digests <= 64 && blocks <= 1 << 21);
        assert_eq!(p.len(), 32 + 8 * digests as usize);
        if let Some(last) = out.items.last() {
            assert!(last.0 + u64::from(last.2) <= logical, "two items overlap");
        }
        out.items
            .push((logical, physical, blocks, written, allocated, data));
        for j in 0..blocks {
            let block = physical + u64::from(j);
            let at = logical + u64::from(j);
            let bytes = written.then(|| Arc::new(read(block)));
            if let (Some(bytes), true) = (&bytes, integrity) {
                let mut message = [0; 4160];
                message[..16].copy_from_slice(&ctx.volume_id);
                message[16..20].copy_from_slice(&ctx.group.id().to_le_bytes());
                message[20..24].copy_from_slice(b"AFSD");
                let words = [owner.0, owner.1, at, block, allocated];
                for (i, word) in words.iter().enumerate() {
                    message[24 + 8 * i..32 + 8 * i].copy_from_slice(&word.to_le_bytes());
                }
                message[64..].copy_from_slice(&bytes[..]);
                let stored = u64_at(p, 32 + 8 * j as usize);
                assert_eq!(xxh64(&message), stored, "digest of block {at} at {block}");
            }
            let cell = Cell {
                physical: block,
                allocated,
                written: data,
                bytes,
            };
            out.cells.insert(at, cell);
        }
    }
}

struct Walk<'r, R> {
    read: &'r mut R,
    magic: [u8; 8],
    owner: (u64, u64),
    /// Bytes of a leaf item before its payload.
    stride: usize,
    seen: &'r mut BTreeSet<u64>,
    filled: &'r mut (u64, u64),
}

impl<R: FnMut(u64) -> Block> Walk<'_, R> {
    /// Visit the leaves in order. Returns the number of blocks.
    fn go(
        &mut self,
        address: u64,
        level: u8,
        range: (u64, Option<u64>),
        is_root: bool,
        leaf: &mut dyn FnMut(&Block, usize),
    ) -> u64 {
        assert!(self.seen.insert(address), "block {address} has two parents");
        let page = (self.read)(address);
        assert_eq!(page[..8], self.magic, "{address}");
        assert_eq!(u64_at(&page, 8), address);
        assert_eq!(page[36], level);
        assert_eq!((u64_at(&page, 40), u64_at(&page, 56)), self.owner);
        let count = u16_at(&page, 38);
        let stride = if level > 0 { 16 } else { self.stride };
        let keys: Vec<_> = (0..count).map(|i| u64_at(&page, 64 + stride * i)).collect();
        assert!(keys.is_sorted_by(|a, b| a < b));
        assert!(
            keys.iter()
                .all(|k| *k >= range.0 && range.1.is_none_or(|h| *k < h))
        );
        if is_root {
            assert!(level == 0 || count >= 2, "a root with one child");
        } else {
            assert!(count >= 1, "an empty block");
            let bytes = match (level, self.stride) {
                (0, 12) => (0..count).map(|i| 12 + u16_at(&page, 74 + 12 * i)).sum(),
                _ => stride * count,
            };
            self.filled.0 += bytes as u64;
            self.filled.1 += 4028;
        }
        if level == 0 {
            leaf(&page, count);
            return 1;
        }
        let mut blocks = 1;
        for (i, key) in keys.iter().enumerate() {
            let high = keys.get(i + 1).copied().or(range.1);
            let next = u64_at(&page, 72 + 16 * i);
            blocks += self.go(next, level - 1, (*key, high), false, leaf);
        }
        blocks
    }
}

impl State {
    /// Read everything through `read` and check every rule between the blocks:
    /// reachable blocks and the bitmap, counters, link counts, parents, sizes
    /// and types.
    pub fn read(ctx: &Context, mut read: impl FnMut(u64) -> Block) -> Self {
        let g = ctx.group;
        let anchor = read(g.start());
        assert_eq!(&anchor[..8], b"AFS2ANCH");
        let mut state = Self {
            inode_root: (u64_at(&anchor, 64), anchor[72]),
            orphan_root: (u64_at(&anchor, 80), anchor[73]),
            next_inode: u64_at(&anchor, 96),
            ..Self::default()
        };
        let mut seen = BTreeSet::new();
        let mut filled = (0, 0);
        let mut records = Vec::new();
        let mut forks = BTreeMap::new();
        let (root, level) = state.inode_root;
        state.inode_blocks = Walk {
            read: &mut read,
            magic: *b"AFS2INOD",
            owner: (0, 0),
            stride: 256,
            seen: &mut seen,
            filled: &mut filled,
        }
        .go(root, level, (0, None), true, &mut |page, count| {
            records.extend((0..count).map(|i| page[64 + 256 * i..320 + 256 * i].to_vec()));
        }) as usize;
        for r in records {
            let time = |i| (u64_at(&r, 56 + 8 * i) as i64, u32_at(&r, 88 + 4 * i));
            let record = Rec {
                generation: u64_at(&r, 8),
                mode: u16_at(&r, 16) as u16,
                links: u32_at(&r, 20),
                uid: u32_at(&r, 24),
                gid: u32_at(&r, 28),
                size: u64_at(&r, 40),
                blocks: u64_at(&r, 48),
                times: std::array::from_fn(time),
                change: u64_at(&r, 104),
                parent: u64_at(&r, 112),
                tree: (r[18] == 2).then(|| (u64_at(&r, 136), r[144])),
                target: if r[18] == 3 {
                    r[136..136 + u16_at(&r, 122)].to_vec()
                } else {
                    Vec::new()
                },
            };
            forks.insert(u64_at(&r, 0), r[..248].to_vec());
            state.inodes.insert(u64_at(&r, 0), record);
        }
        if state.orphan_root.0 != 0 {
            let (root, level) = state.orphan_root;
            let mut walk = Walk {
                read: &mut read,
                magic: *b"AFS2ORPH",
                owner: (0, 0),
                stride: 32,
                seen: &mut seen,
                filled: &mut filled,
            };
            let (orphans, leaves) = (&mut state.orphans, &mut state.orphan_blocks.1);
            state.orphan_blocks.0 = walk.go(root, level, (0, None), true, &mut |page, count| {
                *leaves += 1;
                assert!(count > 0, "an empty orphan leaf");
                for r in page[64..].chunks(32).take(count) {
                    assert_eq!((&r[9..16], &r[24..32]), (&[0; 7][..], &[0; 8][..]));
                    orphans.insert(u64_at(r, 0), (r[8], u64_at(r, 16)));
                }
            });
        } else {
            assert_eq!(state.orphan_root.1, 0);
        }
        for (number, record) in &state.inodes {
            // A long symlink keeps its target in one mapped block.
            let long = record.mode & 0o170_000 == 0o120_000 && forks[number][18] == 1;
            if record.mode & 0o170_000 == 0o100_000 || long {
                let owner = (*number, record.generation);
                let mut file = Mapped::default();
                let fork = &forks[number];
                let bytes = u16_at(fork, 122);
                if let Some((root, level)) = record.tree {
                    assert_eq!(bytes, 16);
                    // The items first, as both walks read.
                    let mut leaves = Vec::new();
                    let mut walk = Walk {
                        read: &mut read,
                        magic: *b"AFS2EXTT",
                        owner,
                        stride: 12,
                        seen: &mut seen,
                        filled: &mut filled,
                    };
                    let mut leaf = |page: &Block, _: usize| leaves.push(*page);
                    file.tree_blocks = walk.go(root, level, (0, None), true, &mut leaf);
                    file.leaves = leaves.len() as u64;
                    for page in &leaves {
                        let items = (0..u16_at(page, 38)).map(|i| {
                            let slot = 64 + 12 * i;
                            let from = u16_at(page, slot + 8);
                            let payload = &page[from..from + u16_at(page, slot + 10)];
                            (u64_at(page, slot), payload)
                        });
                        let newest = u64_at(page, 48);
                        take_items(ctx, owner, newest, items, &mut read, &mut file);
                        let last = file.items.last().unwrap();
                        file.leaf_ends.push(last.0 + u64::from(last.2));
                        file.leaf_blocks.push(u64_at(page, 8));
                    }
                    assert!(!file.items.is_empty(), "file {number} keeps an empty tree");
                } else if fork[18] == 0 {
                    assert_eq!(bytes, 0);
                } else {
                    assert_eq!(fork[18], 1, "the form of file {number}");
                    let mut at = 136;
                    let items = core::iter::from_fn(|| {
                        let p = fork[at..136 + bytes].split_at_checked(8)?.1;
                        let digests = p[12] == 1 && ctx.features.integrity();
                        let length = 32
                            + if digests {
                                8 * u32_at(p, 8) as usize
                            } else {
                                0
                            };
                        let key = u64_at(fork, at);
                        at += 8 + length;
                        Some((key, &p[..length]))
                    });
                    take_items(ctx, owner, u64::MAX, items, &mut read, &mut file);
                    assert!((1..=2).contains(&file.items.len()));
                }
                for (at, cell) in &file.cells {
                    let block = cell.physical;
                    assert!(ctx.group.is_dynamic(block));
                    assert!(seen.insert(block), "block {at} of {number} at {block}");
                }
                let blocks = file.tree_blocks + file.cells.len() as u64;
                assert_eq!(record.blocks, blocks, "blocks of file {number}");
                state.files.insert(*number, file);
            }
            if !record.is_dir() {
                if !state.files.contains_key(number) && record.target.is_empty() {
                    // A FIFO, a socket or a device: no fork, no size, no blocks.
                    assert!([0o1, 0o2, 0o6, 0o14].contains(&(record.mode >> 12)));
                    assert_eq!((record.size, record.blocks), (0, 0));
                    assert!(forks[number][18] == 0 && forks[number][136..].iter().all(|b| *b == 0));
                }
                continue;
            }
            let mut names = BTreeMap::new();
            let mut blocks = 0;
            if let Some((root, level)) = record.tree {
                blocks = Walk {
                    read: &mut read,
                    magic: *b"AFS2DIRT",
                    owner: (*number, record.generation),
                    stride: 12,
                    seen: &mut seen,
                    filled: &mut filled,
                }
                .go(root, level, (0, None), true, &mut |page, count| {
                    for i in 0..count {
                        let slot = 64 + 12 * i;
                        let from = u16_at(page, slot + 8);
                        let p = &page[from..from + u16_at(page, slot + 10)];
                        let entry = Named {
                            name: p[10..].to_vec(),
                            inode: u64_at(p, 0),
                            kind: p[8],
                        };
                        names.insert(u64_at(page, slot), entry);
                    }
                });
                assert!(!names.is_empty(), "directory {number} keeps an empty tree");
            }
            assert_eq!(record.blocks, blocks, "blocks of directory {number}");
            assert_eq!(record.size, 4096 * blocks);
            state.names.insert(*number, names);
        }
        state.filled = filled;

        for k in 0..g.bitmap_blocks() {
            let page = read(g.bitmap_start() + k);
            let first = g.start() + 32_224 * k;
            let set = |i: &u64| page[64 + (i / 8) as usize] >> (i % 8) & 1 == 1;
            let bits = (0..32_224).filter(set).map(|i| first + i);
            state.used.extend(bits.filter(|b| g.is_dynamic(*b)));
        }
        assert_eq!(state.used, seen, "bitmap and reachable blocks");
        let directories = state.names.len() as u64;
        assert_eq!(u64_at(&anchor, 104), state.inodes.len() as u64);
        assert_eq!(u64_at(&anchor, 112), directories);
        assert!(state.inodes.keys().all(|n| *n < state.next_inode));

        let mut found: BTreeMap<u64, u32> = BTreeMap::new();
        let mut subdirectories: BTreeMap<u64, u32> = BTreeMap::new();
        for (dir, names) in &state.names {
            let distinct: BTreeSet<_> = names.values().map(|e| &e.name).collect();
            assert_eq!(distinct.len(), names.len(), "a name twice in {dir}");
            for e in names.values() {
                *found.entry(e.inode).or_default() += 1;
                let target = &state.inodes[&e.inode];
                assert_eq!(u16::from(e.kind), target.mode >> 12);
                if target.is_dir() {
                    assert_eq!(target.parent, *dir, "parent of {}", e.inode);
                    *subdirectories.entry(*dir).or_default() += 1;
                }
            }
        }
        assert_eq!(state.inodes[&1].parent, 1);
        state.check_orphans();
        for (number, record) in &state.inodes {
            if record.is_dir() && record.links == 0 {
                // Removed while it was in use.
                assert!(state.names[number].is_empty() && !found.contains_key(number));
                continue;
            }
            let names = found.get(number).copied().unwrap_or(0);
            if record.is_dir() {
                assert_eq!(
                    names,
                    u32::from(*number != 1),
                    "names of directory {number}"
                );
                let below = subdirectories.get(number).copied().unwrap_or(0);
                assert_eq!(record.links, 2 + below, "links of directory {number}");
                let mut up = *number;
                for _ in 0..directories {
                    up = state.inodes[&up].parent;
                }
                assert_eq!(up, 1, "directory {number} is cut off");
            } else {
                assert_eq!(names, record.links, "links of file {number}");
            }
        }
        state
    }

    /// What `doc/format1.md` says about a record and its inode.
    fn check_orphans(&self) {
        for (number, (kind, cursor)) in &self.orphans {
            let record = self.inodes.get(number);
            let record = record.unwrap_or_else(|| panic!("orphan {number} has no inode"));
            assert!((1..=3).contains(kind));
            assert_eq!(*kind != 2, record.links == 0, "kind of orphan {number}");
            if *kind == 1 {
                assert_eq!(*cursor, 0);
                continue;
            }
            assert_eq!(record.mode & 0o170_000, 0o100_000);
            let cut = record.size.div_ceil(4096);
            assert!(cut <= *cursor, "the cursor of {number} lies in the file");
            let cells = &self.files[number].cells;
            let lost = cells.range(cut..*cursor).next();
            assert!(lost.is_none(), "orphan {number} forgets block {lost:?}");
            assert!(cells.range(cut..).next().is_some(), "{number} is done");
        }
        for (number, record) in &self.inodes {
            assert!(
                record.links != 0 || self.orphans.contains_key(number),
                "inode {number} has neither a name nor an orphan record"
            );
        }
    }

    #[allow(dead_code)]
    /// The first block that a pending truncate of a file still has to free.
    pub fn pending(&self, number: u64) -> Option<u64> {
        let (kind, _) = self.orphans.get(&number)?;
        (*kind != 1).then(|| self.inodes[&number].size.div_ceil(4096))
    }

    /// The entry `name` of a directory, by a scan.
    pub fn find(&self, dir: u64, name: &[u8]) -> Option<(u64, &Named)> {
        let mut all = self.names[&dir].iter().filter(|(_, e)| e.name == name);
        let found = all.next().map(|(k, e)| (*k, e));
        assert!(all.next().is_none());
        found
    }
}

/// A name of `length` bytes that starts with the digits of `tag`.
pub fn name(tag: u64, length: usize) -> Vec<u8> {
    let mut out = format!("{tag:06x}").into_bytes();
    // Not UTF-8, and no byte that names may not have.
    out.resize(length.max(6), 0xf0 | (tag % 11) as u8);
    out.truncate(length.max(6));
    out
}

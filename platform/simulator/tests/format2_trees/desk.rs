// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Memory for allocators and plans, a session on the simulator, and the
//! test-only move of the root inode leaf. Nothing here is an operation of the
//! filesystem.

use crate::{
    fixture::{Bytes, content},
    grove::{VOLUME, seal},
    rig::{Heap, Memory},
};
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        Context,
        alloc::{
            Allocation, Allocator, Buffers, Content, Converted, Moved, Need, Plan, PlanError,
            PlanStorage, Purpose, Request, Reserved,
        },
        anchor::Anchor,
        envelope::{Envelope, Expect, Generation, Magic, MagicRule, Owner, Position},
        free::{Bitmap, Summary, SummaryEntry},
        inode::{InodeLeaf, InodeRecord, fork, mode},
        journal::{
            recover::{RecoverError, recover},
            scan::Classification,
            storage::Pages,
            writer::{CommitOrder, GroupWriter},
        },
        mapping::{Binding, ExtentLeaf, Item, ItemSpec, State},
        mkfs::{Integrity, MkfsConfig, format},
        tree::{
            BlockClaim, Cursor, ExtentClaim, FileMap, TreeError, extent_root, inode_root, lookup,
        },
        view::View,
    },
};
use astrafs_simulator::{Image, SimError, Simulator};

pub type Writer<'a> = GroupWriter<'a, 'a, Heap>;

/// A ledger's memory.
pub struct Desk {
    pub buffers: Buffers,
    pub reserved: Vec<Reserved>,
}

impl Desk {
    pub fn new(runs: usize) -> Self {
        Self {
            buffers: Buffers::default(),
            reserved: vec![Reserved::default(); runs],
        }
    }
    pub fn open(&mut self, writer: &mut Writer<'_>) -> Allocator<'_> {
        Allocator::new(writer, &mut self.buffers, &mut self.reserved).unwrap()
    }
}

/// A plan's memory.
pub struct Sheets {
    pub heap: Heap,
    pub homes: Vec<u64>,
    pub freed: Vec<(u64, u32)>,
    pub converted: Vec<Converted>,
    pub moved: Vec<Moved>,
}

impl Sheets {
    pub fn new(images: usize, freed: usize) -> Self {
        Self {
            heap: Heap::default(),
            homes: vec![0; images],
            freed: vec![(0, 0); freed],
            converted: vec![Converted::default(); freed],
            moved: vec![Moved::default(); 8],
        }
    }
    pub fn storage(&mut self) -> PlanStorage<'_, Heap> {
        PlanStorage {
            pages: &mut self.heap,
            homes: &mut self.homes,
            freed: &mut self.freed,
            converted: &mut self.converted,
            moved: &mut self.moved,
        }
    }
}

/// Reference B: a zeroed volume of one group, zero label and times.
pub fn volume(blocks: u64, integrity: Integrity) -> (Image, Context) {
    volume_with(512, blocks, integrity)
}

pub fn volume_with(journal: u32, blocks: u64, integrity: Integrity) -> (Image, Context) {
    let config = MkfsConfig {
        blocks,
        groups: 1,
        journal,
        volume_id: VOLUME,
        hash_key: core::array::from_fn(|i| 0xa0 + i as u8),
        label: [0; 64],
        integrity,
        uid: 0,
        gid: 0,
        time: Default::default(),
    };
    let mut sim = Simulator::new(blocks).unwrap();
    let decoded = format(&mut sim, &config).unwrap();
    (sim.into_durable(), Context::new(&decoded, 1).unwrap())
}

/// Recover on `device`, then use the writer with a fresh ledger.
pub fn session<D: BlockDevice, R>(
    device: &mut D,
    ctx: &Context,
    f: impl FnOnce(&mut D, &mut Writer<'_>, &mut Allocator<'_>) -> R,
) -> Result<(Classification, R), RecoverError<D::Error>> {
    session_with(device, ctx, 64, f)
}

/// The same with a ledger for `runs` new runs of open plans.
pub fn session_with<D: BlockDevice, R>(
    device: &mut D,
    ctx: &Context,
    runs: usize,
    f: impl FnOnce(&mut D, &mut Writer<'_>, &mut Allocator<'_>) -> R,
) -> Result<(Classification, R), RecoverError<D::Error>> {
    let mut memory = Memory::new(ctx);
    let recovery = recover(device, ctx, &mut memory.storage())?;
    let (storage, held) = memory.split();
    let mut writer = GroupWriter::new(recovery.admission, storage, held);
    let mut desk = Desk::new(runs);
    let mut ledger = desk.open(&mut writer);
    let result = f(device, &mut writer, &mut ledger);
    Ok((recovery.classification, result))
}

/// What a reader sees of the group: the anchor, the exact bitmap bits, the
/// root record and its block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sight {
    pub anchor: Anchor,
    /// Allocated dynamic blocks.
    pub used: Vec<u64>,
    pub entries: Vec<SummaryEntry>,
    pub root: InodeRecord,
}

/// Bits of all bitmap blocks, read with `read`.
pub fn bitmap(
    ctx: &Context,
    newest: u64,
    mut read: impl FnMut(u64) -> Block,
) -> (Vec<u64>, Vec<SummaryEntry>) {
    let g = ctx.group;
    let mut used = Vec::new();
    let mut entries = Vec::new();
    for k in 0..g.bitmap_blocks() {
        let home = g.bitmap_start() + k;
        let block = read(home);
        let bits = Bitmap::decode(&block, home, Generation::AtMost(newest), ctx).unwrap();
        let first = g.start() + 32_224 * k;
        used.extend(
            (0..32_224)
                .filter(|i| bits.is_set(*i).unwrap())
                .map(|i| first + i)
                .filter(|b| g.is_dynamic(*b)),
        );
        entries.push(bits.summary());
    }
    (used, entries)
}

/// The acknowledged state, block by block through the pins.
pub fn sight<D: ReadBlocks<Error = SimError>>(
    device: &mut D,
    writer: &Writer<'_>,
    ctx: &Context,
) -> Sight {
    let (used, entries) = bitmap(ctx, writer.newest(), |home| {
        let mut out = [0; 4096];
        match writer.pinned(home) {
            Some(block) => out = *block,
            None => device.read(home, &mut out).unwrap(),
        }
        out
    });
    let mut view = View::new(device, writer);
    let mut page = [0; 4096];
    let anchor = view.anchor(&mut page).unwrap();
    let found = lookup(&mut view, &inode_root(&anchor), 1, &mut page).unwrap();
    Sight {
        anchor,
        used,
        entries,
        root: found.item.unwrap(),
    }
}

/// Entry `k` of the summary home, read past the writer.
pub fn summary_home(image: &Image, ctx: &Context, k: u64) -> SummaryEntry {
    let home = ctx.group.summary_start() + k / 1007;
    let block = image.block(home).unwrap();
    let summary = Summary::decode(&block, home, Generation::AtMost(u64::MAX), ctx).unwrap();
    summary.entry((k % 1007) as usize).unwrap()
}

pub fn metadata(goal: u64, purpose: Purpose) -> Request {
    Request {
        goal,
        blocks: 1,
        least: 1,
        purpose,
        content: Content::Metadata,
    }
}

pub fn data(goal: u64, blocks: u32, least: u32) -> Request {
    Request {
        goal,
        blocks,
        least,
        purpose: Purpose::Ordinary,
        content: Content::Data,
    }
}

/// The claim and the bytes of the root inode leaf, for groups with one leaf.
pub fn root_leaf<D: ReadBlocks>(
    view: &mut View<'_, D>,
) -> Result<(Anchor, BlockClaim, Block), TreeError<D::Error>> {
    let mut page = [0; 4096];
    let anchor = view.anchor(&mut page)?;
    let root = inode_root(&anchor);
    assert_eq!(root.level(), 0);
    let claim = {
        let found = lookup(view, &root, 1, &mut page)?;
        found.path().next().unwrap().to_owned()
    };
    Ok((anchor, claim, page))
}

/// Give a tree block a new address and generation.
pub fn readdress(page: &mut Block, address: u64, generation: u64) {
    page[8..16].copy_from_slice(&address.to_le_bytes());
    page[48..56].copy_from_slice(&generation.to_le_bytes());
    seal(page);
}

/// Plan the move of the root inode leaf to `goal`, unchanged but for its
/// envelope. Exists only to publish a root change before META2c.2 can. On
/// error the plan is dropped.
pub fn plan_move<'p, D: ReadBlocks>(
    device: &mut D,
    writer: &Writer<'_>,
    ledger: &mut Allocator<'_>,
    sheets: &'p mut Sheets,
    goal: u64,
) -> Result<(Plan<'p, Heap>, Allocation), PlanError<D::Error>> {
    let need = Need::images(sheets.homes.len() as u16).with(Purpose::TreeGrowth, 1);
    let mut plan = ledger.begin(device, writer, sheets.storage(), &need)?;
    match fill_move(device, writer, ledger, &mut plan, goal) {
        Ok(new) => Ok((plan, new)),
        Err(e) => {
            ledger.abort(plan);
            Err(e)
        }
    }
}

fn fill_move<D: ReadBlocks>(
    device: &mut D,
    writer: &Writer<'_>,
    ledger: &mut Allocator<'_>,
    plan: &mut Plan<'_, Heap>,
    goal: u64,
) -> Result<Allocation, PlanError<D::Error>> {
    // Claims of the committed state outlive the plan's own edits.
    let found = root_leaf(&mut View::new(device, writer));
    let (anchor, claim, mut page) = found.map_err(|e| match e {
        TreeError::View(e) => PlanError::View(e),
        _ => panic!("a lookup has no other error"),
    })?;
    let request = metadata(goal, Purpose::TreeGrowth);
    let new = ledger.allocate(device, writer, plan, &request)?;
    readdress(&mut page, new.start(), plan.sequence());
    ledger.put_new(writer, plan, new.start(), &page)?;
    ledger.release_block(device, writer, plan, &claim)?;
    let anchor = Anchor {
        inode_root: new.start(),
        ..anchor
    };
    ledger.set_anchor(writer, plan, &anchor)?;
    Ok(new)
}

/// Move the root inode leaf to `goal` and commit.
pub fn move_root<D: BlockDevice>(
    device: &mut D,
    writer: &mut Writer<'_>,
    ledger: &mut Allocator<'_>,
    goal: u64,
) -> Result<u64, PlanError<D::Error>> {
    // Anchor, leaf and one or two bitmap blocks.
    let mut sheets = Sheets::new(4, 1);
    let (mut plan, new) = plan_move(device, writer, ledger, &mut sheets, goal)?;
    ledger.commit(device, writer, &mut plan, &[], CommitOrder::TwoFlush)?;
    Ok(new.start())
}

/// The file of these tests: inode 2 with one mapping leaf.
pub const FILE: u64 = 2;

/// Give the group an empty file whose mapping tree is one root leaf.
pub fn plant_file<D: BlockDevice>(
    device: &mut D,
    writer: &mut Writer<'_>,
    ledger: &mut Allocator<'_>,
    ctx: &Context,
) -> Result<u64, PlanError<D::Error>> {
    let mut sheets = Sheets::new(4, 0);
    let need = Need::images(4).with(Purpose::TreeGrowth, 1);
    let mut plan = ledger.begin(device, writer, sheets.storage(), &need)?;
    let sequence = plan.sequence();
    let (anchor, claim, page) = root_leaf(&mut View::new(device, writer)).ok().unwrap();
    let request = metadata(claim.address() + 1, Purpose::TreeGrowth);
    let leaf = ledger
        .allocate(device, writer, &mut plan, &request)?
        .start();
    let mut record = InodeRecord {
        number: FILE,
        generation: sequence,
        mode: mode::S_IFREG | 0o600,
        links: 1,
        data_format: fork::TREE,
        data_bytes: 16,
        ..InodeRecord::default()
    };
    record.fork[..8].copy_from_slice(&leaf.to_le_bytes());
    let expect = Expect {
        magic: MagicRule::Exactly(Magic::Inode, 0),
        address: claim.address(),
        owner: Owner::Group,
        generation: Generation::AtMost(sequence),
        position: Position::Root,
    };
    let old = InodeLeaf::decode(&page, &expect, ctx).unwrap();
    let root = old.record(0).unwrap();
    let envelope = Envelope {
        generation: sequence,
        ..*claim.envelope()
    };
    let mut out = [0; 4096];
    InodeLeaf::encode(&envelope, &[root, record], &expect, ctx, &mut out).unwrap();
    ledger.put(writer, &mut plan, &claim, &out)?;
    let out = file_leaf(ctx, leaf, sequence, sequence, &[]);
    ledger.put_new(writer, &mut plan, leaf, &out)?;
    let anchor = Anchor {
        next_inode: FILE + 1,
        inodes: 2,
        ..anchor
    };
    ledger.set_anchor(writer, &mut plan, &anchor)?;
    ledger.commit(device, writer, &mut plan, &[], CommitOrder::TwoFlush)?;
    Ok(leaf)
}

pub fn file_leaf(
    ctx: &Context,
    address: u64,
    inode_generation: u64,
    sequence: u64,
    items: &[(Item, Vec<u64>)],
) -> Block {
    let expect = Expect {
        magic: MagicRule::Exactly(Magic::Extent, 0),
        address,
        owner: Owner::Inode {
            number: FILE,
            generation: inode_generation,
        },
        generation: Generation::Exactly(sequence),
        position: Position::Root,
    };
    let envelope = Envelope {
        magic: Magic::Extent,
        address,
        volume_id: ctx.volume_id,
        group: ctx.group.id(),
        level: 0,
        count: 0,
        owner: FILE,
        generation: sequence,
        owner_generation: inode_generation,
    };
    let specs: Vec<_> = items
        .iter()
        .map(|(item, digests)| ItemSpec {
            item: *item,
            digests,
        })
        .collect();
    let mut out = [0; 4096];
    ExtentLeaf::encode(&envelope, &specs, &expect, ctx, &mut out).unwrap();
    out
}

/// The file's items with their claims, and the claim of its leaf.
#[allow(clippy::type_complexity)]
pub fn file<D: ReadBlocks>(
    view: &mut View<'_, D>,
    ctx: &Context,
) -> Result<(BlockClaim, Vec<(Item, Vec<u64>, ExtentClaim)>), TreeError<D::Error>> {
    let mut page = [0; 4096];
    let anchor = view.anchor(&mut page)?;
    let found = lookup(view, &inode_root(&anchor), FILE, &mut page)?;
    let FileMap::Tree(root) = extent_root(&found.item.unwrap()).unwrap() else {
        panic!("the file has no tree")
    };
    let claim = {
        let mut page = [0; 4096];
        let found = lookup(view, &root, 0, &mut page)?;
        found.path().next().unwrap().to_owned()
    };
    let mut pages = [[0; 4096]];
    let mut cursor = Cursor::seek(view, &root, 0, &mut pages)?;
    let mut items = Vec::new();
    while let Some(found) = cursor.next(view)? {
        let item = *found.item();
        let digests = (0..item.blocks).filter_map(|j| found.digest(j)).collect();
        items.push((item, digests, cursor.extent(ctx).unwrap()));
    }
    Ok((claim, items))
}

/// One change of the file: ranges to write to new blocks, and the logical
/// starts of items to drop.
#[derive(Debug, Clone, Default)]
pub struct Change {
    /// Logical block, blocks, goal and shortest run.
    pub add: Vec<(u64, u32, u64, u32)>,
    pub drop: Vec<u64>,
    /// Names the content.
    pub tag: u64,
}

/// Apply `change` in one transaction and return its new runs. Data and
/// mapping items are real, so the writer's data checks apply. On refusal the
/// plan is dropped.
pub fn change_file<D: BlockDevice>(
    device: &mut D,
    writer: &mut Writer<'_>,
    ledger: &mut Allocator<'_>,
    ctx: &Context,
    order: CommitOrder,
    change: &Change,
) -> Result<Vec<Allocation>, PlanError<D::Error>> {
    let mut sheets = Sheets::new(16, 16);
    let blocks = change.add.iter().map(|a| a.1).sum();
    let need = Need::images(16).with(Purpose::Ordinary, blocks);
    let mut plan = ledger.begin(device, writer, sheets.storage(), &need)?;
    let result = fill_change(device, writer, ledger, ctx, &mut plan, change);
    let result = result.and_then(|(runs, blocks)| {
        let data: Vec<_> = blocks.iter().map(|(b, bytes)| (*b, &**bytes)).collect();
        ledger.commit(device, writer, &mut plan, &data, order)?;
        Ok(runs)
    });
    if result.is_err() {
        ledger.abort(plan);
    }
    result
}

type Data = Vec<(u64, Bytes)>;

/// The part of [`change_file`] before the commit.
pub fn fill_change<D: BlockDevice, P: Pages + ?Sized, Q: Pages + ?Sized>(
    device: &mut D,
    writer: &GroupWriter<'_, '_, P>,
    ledger: &mut Allocator<'_>,
    ctx: &Context,
    plan: &mut Plan<'_, Q>,
    change: &Change,
) -> Result<(Vec<Allocation>, Data), PlanError<D::Error>> {
    let sequence = plan.sequence();
    let (leaf, old) = file(&mut View::new(device, writer), ctx).map_err(|e| match e {
        TreeError::View(e) => PlanError::View(e),
        _ => panic!("the walk is short"),
    })?;
    let mut items = Vec::new();
    for (item, digests, claim) in old {
        if change.drop.contains(&item.logical) {
            ledger.release_extent(device, writer, plan, &claim)?;
        } else {
            items.push((item, digests));
        }
    }
    let (mut runs, mut data) = (Vec::new(), Data::new());
    for &(logical, blocks, goal, least) in &change.add {
        let run = ledger.allocate(device, writer, plan, &self::data(goal, blocks, least))?;
        let item = Item {
            logical,
            physical: run.start(),
            blocks: run.blocks(),
            state: State::Written,
            allocation_generation: sequence,
            data_generation: sequence,
        };
        let generation = leaf.envelope().owner_generation;
        let mut digests = Vec::new();
        for j in 0..run.blocks() {
            let bytes = content(change.tag * 1_000_003 + logical + u64::from(j));
            if ctx.features.integrity() {
                let binding = Binding::for_item(ctx, FILE, generation, &item, j).unwrap();
                digests.push(binding.digest(&bytes));
            }
            data.push((run.start() + u64::from(j), bytes));
        }
        items.push((item, digests));
        runs.push(run);
    }
    items.sort_by_key(|(item, _)| item.logical);
    // Two runs of this change that follow each other make one item.
    items.dedup_by(|(next, more), (item, digests)| {
        let n = u64::from(item.blocks);
        let joined = item.logical + n == next.logical
            && item.physical + n == next.physical
            && item.data_generation == next.data_generation;
        if joined {
            item.blocks += next.blocks;
            digests.append(more);
        }
        joined
    });
    data.sort_by_key(|(block, _)| *block);
    let generation = leaf.envelope().owner_generation;
    let out = file_leaf(ctx, leaf.address(), generation, sequence, &items);
    ledger.put(writer, plan, &leaf, &out)?;
    Ok((runs, data))
}

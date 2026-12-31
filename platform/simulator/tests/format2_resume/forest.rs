// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Trees of all kinds and heights in a real group: at home, in the pins of the writer, or
//! mixed, where each pinned block has a home that is valid and older. And a model of
//! an exact lookup that reads the raw bytes and searches from one end to the other.

use crate::{
    desk::{Writer, session, volume_with},
    grove::{Built, Kind, seal, tree},
    rig::Rng,
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        journal::writer::{Clean, CommitOrder, Transaction},
        mkfs::Integrity,
        tree::{
            BlockClaim, Lookup, Root, TreeError, lookup,
            resume::{Now, PendingError, PendingLookup, Progress},
        },
        view::{Counts, View},
    },
};
use astrafs_simulator::{Image, Operation, SimError, Simulator, delayed::DelayedReads};
use std::collections::BTreeMap;

pub type Failure = TreeError<SimError>;

/// The three modes: no digests, digests, and digests with the experimental commit order.
/// The order belongs to file data. A lookup only meets the volumes that they make.
pub const MODES: [Integrity; 3] = [
    Integrity::Off,
    Integrity::Experimental { data_check: false },
    Integrity::Experimental { data_check: true },
];

/// Where the newest version of a block is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// Every block at home.
    Homes,
    /// Every block in the pins. The homes hold nothing.
    Pins,
    /// About half of the blocks in the pins. Their homes are valid, and a stale leaf
    /// still has a key that its new version has lost.
    Mixed,
}
pub const PLACES: [Place; 3] = [Place::Homes, Place::Pins, Place::Mixed];

/// A tree and all that a test may know about it.
#[derive(Clone)]
pub struct Stand<K> {
    pub root: Root<K>,
    /// The newest version of each block.
    pub blocks: BTreeMap<u64, Block>,
    /// Those that are pinned at first. A checkpoint ends that.
    pub pinned: Vec<u64>,
    /// The keys that a lookup must find.
    pub keys: Vec<u64>,
    /// Those that only a stale home still has.
    pub lost: Vec<u64>,
}

pub fn put(writer: &mut Writer<'_>, sim: &mut Simulator, images: &[(u64, Block)]) {
    let images: Vec<_> = images.iter().map(|(home, block)| (*home, block)).collect();
    let transaction = Transaction {
        images: &images,
        data: &[],
        freed: &[],
        order: CommitOrder::TwoFlush,
    };
    writer.commit(sim, &transaction).unwrap();
}

/// A block with another generation, else unchanged.
pub fn dated(block: &Block, generation: u64) -> Block {
    let mut block = *block;
    block[48..56].copy_from_slice(&generation.to_le_bytes());
    seal(&mut block);
    block
}

/// Commit the anchor once more, to advance the sequence.
pub fn nothing(writer: &mut Writer<'_>, sim: &mut Simulator) {
    let mut page = [0; 4096];
    let anchor = View::new(sim, writer).anchor(&mut page).unwrap();
    let sequence = writer.next_sequence().unwrap();
    let ctx = *View::new(sim, writer).context();
    anchor.encode(sequence, &ctx, &mut page).unwrap();
    put(writer, sim, &[(ctx.group.start(), page)]);
}

/// A group whose newest transaction is 8, so that every fixture item is old enough.
pub fn soil(integrity: Integrity) -> (Image, Context) {
    let (image, ctx) = volume_with(1_024, 4_000, integrity);
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, _| {
        while writer.newest() < 8 {
            nothing(writer, sim);
        }
        writer.checkpoint(sim, Clean::Never).unwrap();
    })
    .unwrap();
    (sim.into_durable(), ctx)
}

/// The keys of the leaves: at least three apart, none below 40, and the last possible one.
fn keys(level: u8, rng: &mut Rng) -> Vec<Vec<u64>> {
    let leaves = if level == 0 { 1 } else { 5 + rng.below(8) };
    let mut key = 37;
    let mut all: Vec<Vec<u64>> = (0..leaves)
        .map(|_| {
            let count = 2 + rng.below(6);
            (0..count)
                .map(|_| {
                    key += 3 + rng.below(90);
                    key
                })
                .collect()
        })
        .collect();
    // All kinds accept it.
    all.last_mut().unwrap().push((1 << 51) - 8);
    all
}

/// Plant a tree of `level + 1` levels in the group of `writer`. Its newest transaction
/// follows from the place.
pub fn plant<K: Kind>(
    writer: &mut Writer<'_>,
    sim: &mut Simulator,
    ctx: &Context,
    level: u8,
    place: Place,
    seed: u64,
) -> Stand<K> {
    plant_at(writer, sim, ctx, level, place, seed, 10)
}

/// The same with all blocks behind `offset` in the dynamic area.
pub fn plant_at<K: Kind>(
    writer: &mut Writer<'_>,
    sim: &mut Simulator,
    ctx: &Context,
    level: u8,
    place: Place,
    seed: u64,
    offset: u64,
) -> Stand<K> {
    let mut rng = Rng(seed);
    let mut at = ctx.group.data_start() + offset + rng.below(50);
    let address = || {
        at += 3;
        at
    };
    let mut pick = Rng(seed ^ 0xabcd);
    // The first separator is never 0, so that some keys lie below all of them.
    let split = |before: Option<u64>, first: u64| {
        let low = before.map_or(20, |b| b + 1);
        low + pick.below(first - low + 1)
    };
    let leaves = keys(level, &mut rng);
    let generation = writer.next_sequence().unwrap();
    let fan = 2 + rng.below(3) as usize;
    let built: Built<K> = tree(ctx, generation, &leaves, level, fan, address, split);
    let mut stand = Stand {
        root: built.root,
        blocks: built.blocks,
        pinned: Vec::new(),
        keys: built.keys,
        lost: Vec::new(),
    };
    let images: Vec<_> = stand.blocks.iter().map(|(h, b)| (*h, *b)).collect();
    put(writer, sim, &images);
    if place == Place::Pins {
        stand.pinned = stand.blocks.keys().copied().collect();
        return stand;
    }
    writer.checkpoint(sim, Clean::Never).unwrap();
    if place == Place::Mixed {
        renew(writer, sim, ctx, &mut stand, &mut rng);
    }
    stand
}

/// Commit new versions of about half of the blocks, and always of one leaf.
fn renew<K: Kind>(
    writer: &mut Writer<'_>,
    sim: &mut Simulator,
    ctx: &Context,
    stand: &mut Stand<K>,
    rng: &mut Rng,
) {
    let generation = writer.next_sequence().unwrap();
    let mut images = Vec::new();
    for (home, block) in &mut stand.blocks {
        let is_leaf = block[36] == 0;
        let first_leaf = is_leaf && stand.lost.is_empty();
        if !first_leaf && rng.below(2) == 0 {
            continue;
        }
        let raw = raw_keys::<K>(block);
        *block = if is_leaf && raw.len() > 1 {
            // Without its first key. The separator above still covers the rest.
            stand.lost.push(raw[0]);
            crate::grove::leaf::<K>(ctx, *home, generation, &raw[1..])
        } else {
            dated(block, generation)
        };
        images.push((*home, *block));
    }
    stand.keys.retain(|k| !stand.lost.contains(k));
    stand.pinned = images.iter().map(|i| i.0).collect();
    put(writer, sim, &images);
}

fn word(block: &Block, at: usize) -> u64 {
    u64::from_le_bytes(block[at..at + 8].try_into().unwrap())
}

/// All keys of a block, without a codec.
pub fn raw_keys<K: Kind>(block: &Block) -> Vec<u64> {
    let stride = if block[36] == 0 { K::STRIDE } else { 16 };
    let count = usize::from(u16::from_le_bytes([block[38], block[39]]));
    (0..count).map(|i| word(block, 64 + stride * i)).collect()
}

/// Which blocks an exact lookup has to visit, and whether it finds the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    /// Address, level and generation.
    pub path: Vec<(u64, u8, u64)>,
    pub found: bool,
}

pub fn model<K: Kind>(stand: &Stand<K>, key: u64) -> Model {
    let mut at = stand.root.address();
    let mut path = Vec::new();
    loop {
        let block = &stand.blocks[&at];
        path.push((at, block[36], word(block, 48)));
        let keys = raw_keys::<K>(block);
        if block[36] == 0 {
            let found = keys.contains(&key);
            return Model { path, found };
        }
        // The last child that does not start behind the key.
        let Some(i) = (0..keys.len()).rev().find(|i| keys[*i] <= key) else {
            let found = false;
            return Model { path, found };
        };
        at = word(block, 64 + 16 * i + 8);
    }
}

/// Everything that a lookup says and does. Two drivers have to agree in all of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The key of the item, after a full comparison with what the fixture has put there.
    pub item: Option<u64>,
    pub path: Vec<BlockClaim>,
    pub error: Option<Failure>,
    pub counts: Counts,
    pub reads: Vec<u64>,
    pub stopped: bool,
}

impl Outcome {
    pub fn read<K: Kind>(found: &Lookup<'_, K>, ctx: &Context) -> (Option<u64>, Vec<BlockClaim>) {
        let item = found.item.as_ref().map(|i| K::key(i, ctx));
        (item, found.path().map(|c| c.to_owned()).collect())
    }

    /// Hold it against the model. Nothing here comes from the code under test.
    pub fn check<K: Kind>(&self, stand: &Stand<K>, key: u64) {
        self.check_with(stand, key, |b| stand.pinned.contains(&b));
    }

    /// The same for the blocks that are pinned now.
    pub fn check_with<K: Kind>(&self, stand: &Stand<K>, key: u64, pinned: impl Fn(u64) -> bool) {
        let want = model(stand, key);
        assert_eq!(self.error, None, "{key}");
        assert_eq!(self.item, want.found.then_some(key), "{key}");
        assert_eq!(self.item.is_some(), stand.keys.contains(&key), "{key}");
        let claim = |c: &BlockClaim| (c.address(), c.level(), c.envelope().generation);
        let path: Vec<_> = self.path.iter().map(claim).collect();
        assert_eq!(path, want.path, "{key}");
        let homes = want.path.iter().map(|p| p.0);
        let homes: Vec<_> = homes.filter(|h| !pinned(*h)).collect();
        assert_eq!(
            self.reads, homes,
            "only blocks without a pin, in this order"
        );
        let (visits, reads) = (want.path.len() as u64, homes.len() as u64);
        let c = &self.counts;
        assert_eq!(
            (c.visits, c.reads, c.pin_hits),
            (visits, reads, visits - reads)
        );
        assert_eq!((c.staged_hits, c.data_reads), (0, 0));
        assert!(visits <= 8 && !self.stopped);
    }
}

/// The addresses read since `from`. Nothing else may have happened.
pub fn only_reads(sim: &Simulator, from: usize) -> Vec<u64> {
    let read = |op: &Operation| match op {
        Operation::Read(block) => *block,
        other => panic!("a lookup did {other:?}"),
    };
    sim.trace()[from..].iter().map(read).collect()
}

/// One lookup by the synchronous interface.
pub fn direct<K: Kind>(
    writer: &Writer<'_>,
    sim: &mut Simulator,
    ctx: &Context,
    root: &Root<K>,
    key: u64,
) -> Outcome {
    let from = sim.trace().len();
    let mut page = [0xa5; 4096];
    let mut view = View::new(sim, writer);
    let result = lookup(&mut view, root, key, &mut page);
    let ((item, path), error) = match &result {
        Ok(found) => (Outcome::read(found, ctx), None),
        Err(error) => ((None, Vec::new()), Some(*error)),
    };
    let counts = view.counts;
    Outcome {
        item,
        path,
        error,
        counts,
        reads: only_reads(sim, from),
        stopped: writer.is_stopped(),
    }
}

/// The same lookup, back here for each read. The state goes to another place before every
/// step, as a host would keep it.
pub fn delayed<K: Kind>(
    writer: &Writer<'_>,
    sim: &mut Simulator,
    ctx: &Context,
    root: &Root<K>,
    key: u64,
) -> Outcome {
    let from = sim.trace().len();
    let mut op = PendingLookup::new(&View::new(sim, writer), root, key).unwrap();
    let mut reads = DelayedReads::default();
    let mut page = Some(Box::new([0xa5; 4096]));
    let (result, path) = loop {
        let mut here = Box::new(op);
        let now = Now::new(sim, writer);
        let ran = match page.take() {
            Some(page) => here.start(now, page).unwrap(),
            None => {
                let completion = reads.complete(sim, 0);
                here.resume(Now::new(sim, writer), completion).unwrap()
            }
        };
        match ran {
            Ok(Progress::Read(request)) => reads.submit(request),
            Ok(Progress::Done(found)) => {
                let item = found.item().map(|i| K::key(&i, ctx));
                let path = found.path().collect();
                op = *here;
                break (Ok(item), path);
            }
            Err(failed) => {
                op = *here;
                break (Err(failed.error), Vec::new());
            }
        }
        assert!(here.is_waiting() && reads.len() == 1);
        op = *here;
    };
    assert!(!op.is_waiting() && reads.is_empty());
    let (item, error) = match result {
        Ok(item) => (item, None),
        Err(PendingError::Tree(error)) => (None, Some(error)),
        Err(other) => panic!("{other:?}"),
    };
    Outcome {
        item,
        path,
        error,
        counts: op.counts,
        reads: only_reads(sim, from),
        stopped: writer.is_stopped(),
    }
}

/// Each key with its neighbors, each separator, and both ends.
pub fn probes<K: Kind>(stand: &Stand<K>) -> Vec<u64> {
    let near = |k: &u64| [k.saturating_sub(1), *k, k.saturating_add(1)];
    let mut all: Vec<_> = stand.blocks.values().flat_map(raw_keys::<K>).collect();
    all.extend(&stand.lost);
    let mut all: Vec<_> = all.iter().flat_map(near).collect();
    all.extend([0, 1, 19, u64::MAX - 1, u64::MAX]);
    all.sort_unstable();
    all.dedup();
    all
}

/// A group with one tree, and its writer.
pub fn on_stand<K: Kind, R>(
    soil: &(Image, Context),
    level: u8,
    place: Place,
    f: impl FnOnce(&mut Simulator, &mut Writer<'_>, &Stand<K>) -> R,
) -> (R, Image) {
    let mut sim = Simulator::reopen(soil.0.clone());
    let ctx = &soil.1;
    let seed = 0x6b63_6f72_6531 + u64::from(level) * 7 + place as u64;
    let result = session(&mut sim, ctx, |sim, writer, _| {
        let stand = plant::<K>(writer, sim, ctx, level, place, seed);
        f(sim, writer, &stand)
    });
    (result.unwrap().1, sim.into_durable())
}

/// Ways to damage a tree block, each under a right checksum but the first.
pub const DAMAGES: usize = 12;

pub fn damage<K: Kind>(block: &Block, how: usize, newest: u64) -> Block {
    let mut b = *block;
    let stride = if b[36] == 0 { K::STRIDE } else { 16 };
    let last = 64 + stride * (raw_keys::<K>(&b).len().max(1) - 1);
    match how {
        0 => {
            b[200] ^= 1;
            return b;
        }
        1 => b[0] ^= 1,
        2 => b[8] ^= 1,
        3 => b[16] ^= 1,
        4 => b[32] ^= 2,
        5 => b[36] ^= 1,
        6 => b[38] = 0,
        7 => b[40] ^= 4,
        8 => b[48..56].copy_from_slice(&(newest + 1).to_le_bytes()),
        9 => b[56] ^= 4,
        10 => b[64..72].copy_from_slice(&3u64.to_le_bytes()),
        11 => b[last..last + 8].copy_from_slice(&(1u64 << 50).to_le_bytes()),
        _ => unreachable!(),
    }
    // A record of the inode tree has a checksum of its own.
    if K::STRIDE == 256 && b[36] == 0 {
        for at in [64, last] {
            let record: &[u8; 256] = b[at..at + 256].try_into().unwrap();
            let crc = astrafs_core::format2::inode::record_crc(record);
            b[at + 252..at + 256].copy_from_slice(&crc.to_le_bytes());
        }
    }
    seal(&mut b);
    b
}

/// A root block without a key.
pub fn empty_root<K: Kind>(ctx: &Context, address: u64, generation: u64) -> Block {
    crate::grove::leaf::<K>(ctx, address, generation, &[])
}

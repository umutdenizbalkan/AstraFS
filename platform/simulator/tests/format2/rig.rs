// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Memory, history recording and the crash-state enumerator.
//!
//! The oracle lives here and in the tests. It decides what a crash may leave
//! by comparing surviving bytes with the bytes the writer issued, and never
//! asks the classifier. Recovery gets a device and nothing else.

use crate::fixture::{TIME, Txn, Volume};
use astrafs_core::{
    Block, BlockDevice, FreshImage, ReadBlocks,
    format2::{
        Context,
        header::Decoded,
        journal::{
            recover::{RecoverError, Recovery, recover},
            scan::{Classification, Refusal, Retention, ScanError, classify},
            storage::{Buffers, Damage, Exhausted, Limits, Pages, Record, Reservation, Storage},
            tail::{Tail, Tails, classify_slot},
            writer::{Clean, Commit, CommitOrder, GroupWriter, Held, Transaction, WriteError},
        },
        layout::TailSlot,
        mkfs::{Integrity, MkfsConfig, format},
    },
};
use astrafs_simulator::{Image, Operation, SimError, Simulator};
use std::{collections::BTreeMap, ops::Range, sync::Arc};

pub const MIN_GROUP: u64 = 579;

pub fn config(blocks: u64, groups: u32, journal: u32, integrity: Integrity) -> MkfsConfig {
    let mut label = [0; 64];
    label[..5].copy_from_slice(b"meta2");
    MkfsConfig {
        blocks,
        groups,
        journal,
        volume_id: *b"META2B-SIMULATED",
        hash_key: *b"deterministickey",
        label,
        integrity,
        uid: 0,
        gid: 0,
        time: TIME,
    }
}

/// A formatted image with one group and `dynamic` blocks of file space.
pub fn formatted(order: CommitOrder, dynamic: u64) -> (Image, Context, Volume) {
    let integrity = Integrity::Experimental {
        data_check: order == CommitOrder::DataCheck,
    };
    formatted_with(order, dynamic, integrity)
}

pub fn formatted_with(
    order: CommitOrder,
    dynamic: u64,
    integrity: Integrity,
) -> (Image, Context, Volume) {
    let blocks = 2 + 515 + dynamic;
    let mut sim = Simulator::new(blocks).unwrap();
    let decoded: Decoded = format(&mut sim, &config(blocks, 1, 512, integrity)).unwrap();
    let ctx = Context::new(&decoded, 1).unwrap();
    // A second bitmap block takes one block of the space.
    assert!(dynamic - (ctx.group.end() - ctx.group.data_start()) <= 1);
    (sim.into_durable(), ctx, Volume::formatted(ctx, order))
}

/// One contiguous page store without page pointers. All of its growth is
/// fallible, and it also fails on request.
#[derive(Default)]
pub struct Heap {
    pub pages: Vec<Block>,
    /// Refuse to grow past this many pages.
    pub cap: Option<usize>,
}

impl Pages for Heap {
    fn reserve(&mut self, count: usize) -> Result<(), Exhausted> {
        if self.cap.is_some_and(|cap| count > cap) {
            return Err(Exhausted);
        }
        if count > self.pages.len() {
            self.pages
                .try_reserve_exact(count - self.pages.len())
                .map_err(|_| Exhausted)?;
            // Within the capacity, so this allocates nothing.
            self.pages.resize(count, [0xa5; 4096]);
        }
        Ok(())
    }

    fn page(&self, index: usize) -> Option<&Block> {
        self.pages.get(index)
    }

    fn page_mut(&mut self, index: usize) -> Option<&mut Block> {
        self.pages.get_mut(index)
    }
}

fn table<T: Clone + Default>(count: usize) -> Result<Vec<T>, Exhausted> {
    let mut out = Vec::new();
    out.try_reserve_exact(count).map_err(|_| Exhausted)?;
    out.resize(count, T::default());
    Ok(out)
}

fn backing<T>(v: &Vec<T>) -> u64 {
    (v.capacity() * size_of::<T>()) as u64
}

/// All caller-owned memory of one group.
pub struct Memory {
    pub heap: Heap,
    pub records: Vec<Record>,
    pub damage: Vec<Damage>,
    /// One entry, in a vector because that can be reserved fallibly.
    pub buffers: Vec<Buffers>,
    pub held: Vec<Held>,
    pub limits: Limits,
}

impl Memory {
    pub fn new(ctx: &Context) -> Self {
        let ring = ctx.group.ring_len() as usize;
        Self {
            heap: Heap::default(),
            records: vec![Record::default(); ring],
            damage: vec![Damage::default(); ctx.group.data_cap() as usize],
            buffers: vec![Buffers::default()],
            held: vec![Held::default(); ring],
            limits: Limits::for_group(ctx),
        }
    }

    /// Everything that a recovery uses, reserved before it starts. The store
    /// never grows past it. Every allocation here is fallible.
    pub fn reserved(ctx: &Context, size: Reservation) -> Result<Self, Exhausted> {
        let mut heap = Heap {
            pages: Vec::new(),
            cap: Some(size.pages as usize),
        };
        heap.pages
            .try_reserve_exact(size.pages as usize)
            .map_err(|_| Exhausted)?;
        Ok(Self {
            heap,
            records: table(size.records as usize)?,
            damage: table(size.damage as usize)?,
            buffers: table(1)?,
            held: Vec::new(),
            limits: Limits::for_group(ctx),
        })
    }

    /// The bytes behind a recovery, from the real capacities: used or not,
    /// without what the allocator adds.
    pub fn backing(&self) -> u64 {
        backing(&self.heap.pages)
            + backing(&self.records)
            + backing(&self.damage)
            + backing(&self.buffers)
    }

    pub fn storage(&mut self) -> Storage<'_, Heap> {
        self.split().0
    }

    pub fn split(&mut self) -> (Storage<'_, Heap>, &mut [Held]) {
        (
            Storage {
                pages: &mut self.heap,
                records: &mut self.records,
                damage: &mut self.damage,
                buffers: &mut self.buffers[0],
                limits: self.limits,
            },
            &mut self.held,
        )
    }
}

/// A device that shares a failure with other users: from operation
/// `fails_from` on it reports that it must be reopened, and still works.
pub struct Shared {
    pub sim: Simulator,
    pub fails_from: usize,
}

impl ReadBlocks for Shared {
    type Error = SimError;
    fn requires_reopen(&self) -> bool {
        self.sim.trace().len() >= self.fails_from
    }
    fn capacity(&mut self) -> Result<u64, SimError> {
        self.sim.capacity()
    }
    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), SimError> {
        self.sim.read(block, out)
    }
}

impl BlockDevice for Shared {
    fn write(&mut self, block: u64, data: &Block) -> Result<(), SimError> {
        self.sim.write(block, data)
    }
    fn flush(&mut self) -> Result<(), SimError> {
        self.sim.flush()
    }
}

/// A device that records every write with its bytes.
pub struct Recorder {
    pub sim: Simulator,
    pub log: Vec<Event>,
}

#[derive(Clone)]
pub enum Event {
    Read,
    Write(u64, Arc<Block>),
    Flush,
}

impl Recorder {
    pub fn new(sim: Simulator) -> Self {
        Self {
            sim,
            log: Vec::new(),
        }
    }
}

impl ReadBlocks for Recorder {
    type Error = SimError;
    fn capacity(&mut self) -> Result<u64, SimError> {
        self.sim.capacity()
    }
    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), SimError> {
        self.log.push(Event::Read);
        self.sim.read(block, out)
    }
}

impl BlockDevice for Recorder {
    fn write(&mut self, block: u64, data: &Block) -> Result<(), SimError> {
        self.log.push(Event::Write(block, Arc::new(*data)));
        self.sim.write(block, data)
    }
    fn flush(&mut self) -> Result<(), SimError> {
        self.log.push(Event::Flush);
        self.sim.flush()
    }
}

impl FreshImage for Recorder {
    fn claim_fresh(&mut self) -> Result<bool, SimError> {
        self.sim.claim_fresh()
    }
}

pub fn peek(image: &Image, block: u64) -> Block {
    image.block(block).unwrap()
}

/// Damage while the system is down.
pub fn poke(image: &Image, block: u64, change: impl FnOnce(&mut Block)) -> Image {
    let mut bytes = peek(image, block);
    change(&mut bytes);
    store(image, &[(block, bytes)])
}

pub fn store(image: &Image, blocks: &[(u64, Block)]) -> Image {
    let mut sim = Simulator::reopen(image.clone());
    for (block, bytes) in blocks {
        sim.write(*block, bytes).unwrap();
    }
    sim.flush().unwrap();
    sim.into_durable()
}

pub fn reader(image: &Image) -> impl FnMut(u64) -> Block + '_ {
    |block| peek(image, block)
}

/// The four tail blocks, straight from the device bytes.
pub fn tails(image: &Image, ctx: &Context) -> Tails {
    Tails::select(TailSlot::ALL.map(|slot| {
        let block = peek(image, ctx.group.tail_address(slot));
        classify_slot(&block, slot, ctx)
    }))
}

/// `block` as both copies of `slot`. A sealed primary gets the address and
/// the checksum of its mirror. Other bytes stay as they are.
pub fn both(ctx: &Context, slot: TailSlot, block: Block) -> [(u64, Block); 2] {
    let [primary, mirror] = slot.copies().map(|s| ctx.group.tail_address(s));
    let mut copy = block;
    if block[8..16] == primary.to_le_bytes() {
        copy[8..16].copy_from_slice(&mirror.to_le_bytes());
        reseal(&mut copy);
    }
    [(primary, block), (mirror, copy)]
}

pub fn selected(image: &Image, ctx: &Context) -> Tail {
    let tails = tails(image, ctx);
    match tails.selected() {
        Some(tail) => **tail,
        None => panic!("no usable tail: {tails:?}"),
    }
}

/// Writes and flushes in a trace.
pub fn mutations(trace: &[Operation]) -> usize {
    trace
        .iter()
        .filter(|op| matches!(op, Operation::Write(_) | Operation::Flush))
        .count()
}

/// Recover from the surviving bytes alone.
pub fn reopen(
    image: &Image,
    ctx: &Context,
) -> Result<(Recovery, Image, Vec<Damage>), RecoverError<SimError>> {
    let mut sim = Simulator::reopen(image.clone());
    let mut memory = Memory::new(ctx);
    let recovery = recover(&mut sim, ctx, &mut memory.storage())?;
    let damage = memory.damage[..recovery.classification.damage].to_vec();
    Ok((recovery, sim.into_durable(), damage))
}

/// How many ring blocks a trace reads. No position may be read twice.
pub fn ring_reads(trace: &[Operation], ctx: &Context) -> usize {
    let ring = ctx.group.ring_start()..ctx.group.ring_start() + ctx.group.ring_len();
    let mut seen: Vec<_> = trace
        .iter()
        .filter_map(|op| match op {
            Operation::Read(b) if ring.contains(b) => Some(*b),
            _ => None,
        })
        .collect();
    let total = seen.len();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), total, "a ring position was read twice");
    total
}

/// Phase 1 alone, with its damage reports. It must not write or flush.
pub fn diagnose(
    image: &Image,
    ctx: &Context,
    retention: Retention,
) -> Result<(Classification, Vec<Damage>), ScanError<SimError>> {
    let mut sim = Simulator::reopen(image.clone());
    let mut memory = Memory::new(ctx);
    let result = classify(&mut sim, ctx, &mut memory.storage(), retention);
    assert_eq!(mutations(sim.trace()), 0);
    result.map(|c| (c, memory.damage[..c.damage].to_vec()))
}

/// The refusal of a group, after checking that a writable recovery and both
/// diagnostics agree, twice, without a write or a flush.
pub fn refusal(image: &Image, ctx: &Context) -> Refusal {
    let mut seen = Vec::new();
    for _ in 0..2 {
        let mut sim = Simulator::reopen(image.clone());
        let result = recover(&mut sim, ctx, &mut Memory::new(ctx).storage());
        assert_eq!(mutations(sim.trace()), 0);
        seen.push(*result.unwrap_err().refusal().unwrap());
        assert!(sim.into_durable() == *image);
        for retention in [Retention::Retain, Retention::Release] {
            match diagnose(image, ctx, retention) {
                Err(ScanError::Refused(refusal)) => seen.push(refusal),
                other => panic!("{other:?}"),
            }
        }
    }
    assert!(seen.iter().all(|r| *r == seen[0]), "{seen:?}");
    seen[0]
}

/// Store the checksum of any block but an inode leaf. A bitwise CRC32C that
/// shares no code with the core.
pub fn reseal(block: &mut Block) {
    let crc = !block[..4092].iter().fold(!0u32, |crc, &byte| {
        (0..8).fold(crc ^ u32::from(byte), |c, _| {
            (c >> 1) ^ if c & 1 == 1 { 0x82f6_3b78 } else { 0 }
        })
    });
    block[4092..].copy_from_slice(&crc.to_le_bytes());
}

pub fn borrow<R>(txn: &Txn, use_it: impl FnOnce(&Transaction<'_>) -> R) -> R {
    let images: Vec<_> = txn.images.iter().map(|(h, b)| (*h, &**b)).collect();
    let data: Vec<_> = txn.data.iter().map(|(h, b)| (*h, &**b)).collect();
    use_it(&Transaction {
        images: &images,
        data: &data,
        freed: &txn.freed,
        order: txn.order,
    })
}

pub fn commit<D: BlockDevice>(
    writer: &mut GroupWriter<'_, '_, Heap>,
    device: &mut D,
    txn: &Txn,
) -> Result<Commit, WriteError<D::Error>> {
    borrow(txn, |t| writer.commit(device, t))
}

/// One step of a recorded session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Recovery, checkpoint: they never change the logical state.
    Recovery,
    /// The commit that turns state `n - 1` into state `n`.
    Commit(usize),
    Checkpoint,
}

/// A run of one or more sessions with everything that the oracle needs.
#[derive(Clone)]
pub struct History {
    pub start: Image,
    pub log: Vec<Event>,
    pub steps: Vec<(Kind, Range<usize>)>,
    pub finished: Image,
}

pub enum Do {
    Commit(Txn),
    Checkpoint,
}

/// Recover, then run `plan` in one session.
pub fn run(start: &Image, ctx: &Context, plan: &[Do]) -> History {
    let mut device = Recorder::new(Simulator::reopen(start.clone()));
    let mut memory = Memory::new(ctx);
    let recovery = recover(&mut device, ctx, &mut memory.storage()).unwrap();
    let mut steps = vec![(Kind::Recovery, 0..device.log.len())];
    let (storage, held) = memory.split();
    let mut writer = GroupWriter::new(recovery.admission, storage, held);
    let mut commits = 0;
    for action in plan {
        let from = device.log.len();
        let kind = match action {
            Do::Commit(txn) => {
                commit(&mut writer, &mut device, txn).unwrap();
                commits += 1;
                Kind::Commit(commits)
            }
            Do::Checkpoint => {
                writer.checkpoint(&mut device, Clean::Never).unwrap();
                Kind::Checkpoint
            }
        };
        steps.push((kind, from..device.log.len()));
    }
    History {
        start: start.clone(),
        log: device.log,
        steps,
        finished: device.sim.into_durable(),
    }
}

/// One surviving image, what the oracle expects of it and how it arose.
pub struct Survivor {
    pub image: Image,
    /// Index into the states.
    pub expect: usize,
    pub label: String,
}

/// How many subsets of one barrier were enumerated or sampled.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coverage {
    pub barriers: usize,
    /// Barriers whose whole-block subsets were all tried.
    pub exhaustive: usize,
    pub whole: usize,
    pub torn: usize,
    pub sampled: usize,
}

/// xorshift64*, so that every sample is reproducible from its seed.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// The version of each block to persist, with a sector mask for the newest.
type Choice = BTreeMap<u64, (usize, u8)>;

fn persist(base: &Image, pending: &[(u64, Vec<Arc<Block>>)], choice: &Choice) -> Image {
    let mut blocks = Vec::new();
    for (block, versions) in pending {
        let Some(&(version, mask)) = choice.get(block) else {
            continue;
        };
        let mut bytes = match version.checked_sub(1) {
            Some(v) if mask != 0xff => *versions[v],
            _ => peek(base, *block),
        };
        for sector in (0..8).filter(|i| mask & 1 << i != 0) {
            let at = sector * 512..(sector + 1) * 512;
            bytes[at.clone()].copy_from_slice(&versions[version][at]);
        }
        blocks.push((*block, bytes));
    }
    store(base, &blocks)
}

/// Visit the crash states of every barrier of a history: power lost at any
/// point up to and including each flush, with any choice of what the cache
/// kept.
///
/// A barrier with at most `limit` whole-block outcomes is enumerated
/// completely, each block independently absent or at any version written.
/// A larger one gets none, all, every issue-order prefix, every single
/// block, every single omission and 32 random choices. Every block of every
/// barrier is also torn at each of the seven inner 512-byte boundaries, from
/// the front and from the back, once with the other blocks persisted and
/// once without, plus 16 random sector masks over all blocks. `seed` drives
/// the random part.
pub fn survivors(
    history: &History,
    initial: usize,
    limit: usize,
    seed: u64,
    visit: impl FnMut(Survivor),
) -> Coverage {
    survivors_in(history, initial, &Reach::all(limit), seed, visit)
}

/// How far [`survivors_in`] goes.
#[derive(Clone, Copy, Debug)]
pub struct Reach {
    /// The most whole-block outcomes of one barrier that are all tried.
    pub limit: usize,
    /// Random choices of whole blocks in a larger barrier.
    pub random: usize,
    /// Whether every block is torn at every sector boundary.
    pub tears: bool,
    /// Random sector masks over all blocks of a barrier.
    pub masks: usize,
}

impl Reach {
    pub const fn all(limit: usize) -> Self {
        Self {
            limit,
            random: 32,
            tears: true,
            masks: 16,
        }
    }
}

/// The same with a choice of what each barrier gets.
pub fn survivors_in(
    history: &History,
    initial: usize,
    reach: &Reach,
    seed: u64,
    mut visit: impl FnMut(Survivor),
) -> Coverage {
    let mut coverage = Coverage::default();
    let mut rng = Rng(seed);
    let mut durable = history.start.clone();
    let mut state = initial;
    let mut pending: Vec<(u64, Vec<Arc<Block>>)> = Vec::new();
    for (kind, range) in &history.steps {
        let flushes: Vec<_> = range
            .clone()
            .filter(|&i| matches!(history.log[i], Event::Flush))
            .collect();
        for i in range.clone() {
            match &history.log[i] {
                Event::Read => {}
                Event::Write(block, bytes) => match pending.iter_mut().find(|(b, _)| b == block) {
                    Some((_, versions)) => versions.push(bytes.clone()),
                    None => pending.push((*block, vec![bytes.clone()])),
                },
                Event::Flush => {
                    coverage.barriers += 1;
                    // Only the last flush of a commit can complete it.
                    let commit = match kind {
                        Kind::Commit(n) if flushes.last() == Some(&i) => Some(*n),
                        _ => None,
                    };
                    let mut emit = |choice: &Choice, what: String| {
                        let image = persist(&durable, &pending, choice);
                        let intact = pending
                            .iter()
                            .all(|(b, v)| peek(&image, *b) == **v.last().unwrap());
                        let expect = match commit {
                            Some(n) if intact => n,
                            _ => state,
                        };
                        visit(Survivor {
                            image,
                            expect,
                            label: format!("{kind:?} flush at {i}: {what}"),
                        });
                    };
                    each_choice(&pending, reach, &mut rng, &mut coverage, &mut emit);
                    if let Some(n) = commit {
                        state = n;
                    }
                    let all: Choice = pending
                        .iter()
                        .map(|(b, v)| (*b, (v.len() - 1, 0xff)))
                        .collect();
                    durable = persist(&durable, &pending, &all);
                    pending.clear();
                }
            }
        }
    }
    assert!(pending.is_empty());
    assert!(durable == history.finished || durable_equal(&durable, &history.finished));
    coverage
}

/// Zero blocks may be stored or absent.
fn durable_equal(a: &Image, b: &Image) -> bool {
    let mut x = reader(a);
    let mut y = reader(b);
    let blocks = Simulator::reopen(a.clone()).capacity().unwrap();
    (0..blocks).all(|n| x(n) == y(n))
}

fn each_choice(
    pending: &[(u64, Vec<Arc<Block>>)],
    reach: &Reach,
    rng: &mut Rng,
    coverage: &mut Coverage,
    emit: &mut dyn FnMut(&Choice, String),
) {
    let total = pending
        .iter()
        .try_fold(1usize, |n, (_, v)| n.checked_mul(v.len() + 1))
        .filter(|&n| n <= reach.limit);
    let last = |i: usize| {
        let (block, versions) = &pending[i];
        (*block, (versions.len() - 1, 0xff))
    };
    let mut whole = |choice: Choice, what: &str, coverage: &mut Coverage| {
        coverage.whole += 1;
        emit(&choice, format!("{what} {:?}", choice.keys()));
    };
    let n = pending.len();
    if let Some(total) = total {
        coverage.exhaustive += 1;
        for mut code in 0..total {
            let mut choice = Choice::new();
            for (block, versions) in pending {
                let pick = code % (versions.len() + 1);
                code /= versions.len() + 1;
                if let Some(version) = pick.checked_sub(1) {
                    choice.insert(*block, (version, 0xff));
                }
            }
            whole(choice, "subset", coverage);
        }
    } else {
        for k in 0..=n {
            whole((0..k).map(last).collect(), "prefix", coverage);
        }
        for k in 0..n {
            whole([last(k)].into(), "only", coverage);
            let rest = (0..n).filter(|&i| i != k).map(last).collect();
            whole(rest, "all but one of", coverage);
        }
        for _ in 0..reach.random {
            let mask = rng.next();
            let some = (0..n).filter(|i| mask >> (i % 64) & 1 == 1).map(last);
            whole(some.collect(), "random", coverage);
            coverage.sampled += 1;
        }
    }
    for (block, versions) in pending.iter().filter(|_| reach.tears) {
        for cut in 1..8 {
            for mask in [0xffu8 >> (8 - cut), 0xff << cut] {
                for others in [true, false] {
                    let mut choice: Choice = (0..n).filter(|_| others).map(last).collect();
                    choice.insert(*block, (versions.len() - 1, mask));
                    coverage.torn += 1;
                    emit(&choice, format!("tear {block} {mask:08b} others {others}"));
                }
            }
        }
    }
    for _ in 0..if n == 0 { 0 } else { reach.masks } {
        let choice: Choice = pending
            .iter()
            .map(|(b, v)| (*b, (v.len() - 1, rng.next() as u8)))
            .collect();
        coverage.sampled += 1;
        coverage.torn += 1;
        emit(&choice, "random sectors".into());
    }
}

/// Recover, use the writer, then lose power. Returns the durable image.
pub fn session<R>(
    image: &Image,
    ctx: &Context,
    f: impl FnOnce(&mut GroupWriter<'_, '_, Heap>, &mut Simulator) -> R,
) -> (R, Image) {
    session_in(image, &mut Memory::new(ctx), ctx, f)
}

pub fn session_in<R>(
    image: &Image,
    memory: &mut Memory,
    ctx: &Context,
    f: impl FnOnce(&mut GroupWriter<'_, '_, Heap>, &mut Simulator) -> R,
) -> (R, Image) {
    let mut sim = Simulator::reopen(image.clone());
    let recovery = recover(&mut sim, ctx, &mut memory.storage()).unwrap();
    let (storage, held) = memory.split();
    let mut writer = GroupWriter::new(recovery.admission, storage, held);
    let result = f(&mut writer, &mut sim);
    (result, sim.into_durable())
}

/// Replace all four tail blocks by both copies of one sole tail.
pub fn sole_tail(image: &Image, ctx: &Context, tail: &Tail) -> Image {
    let mut block = [0; 4096];
    tail.encode(ctx, &mut block).unwrap();
    let blank = TailSlot::ALL.map(|slot| (ctx.group.tail_address(slot), [0; 4096]));
    store(&store(image, &blank), &both(ctx, tail.slot(), block))
}

/// The writes of one flush, on top of what was durable before them.
pub struct Barrier {
    pub kind: Kind,
    pub base: Image,
    pub writes: Vec<(u64, Block)>,
}

impl Barrier {
    /// Persist the writes selected by the bits of `mask`.
    pub fn persist(&self, mask: u64) -> Image {
        let some: Vec<_> = (0..)
            .zip(&self.writes)
            .filter(|(i, _)| mask >> i & 1 == 1)
            .map(|(_, w)| *w)
            .collect();
        store(&self.base, &some)
    }
}

/// Every barrier of a history, in order.
pub fn barriers(history: &History) -> Vec<Barrier> {
    let mut out = Vec::new();
    let mut base = history.start.clone();
    for (kind, range) in &history.steps {
        let mut writes = Vec::new();
        for event in &history.log[range.clone()] {
            match event {
                Event::Read => {}
                Event::Write(block, bytes) => writes.push((*block, **bytes)),
                Event::Flush => {
                    let next = store(&base, &writes);
                    out.push(Barrier {
                        kind: *kind,
                        base: std::mem::replace(&mut base, next),
                        writes: std::mem::take(&mut writes),
                    });
                }
            }
        }
    }
    out
}

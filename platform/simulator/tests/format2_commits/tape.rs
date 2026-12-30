// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A device that keeps every operation with its bytes, the book of results and an
//! independent model of the blocks that a commit must issue.
//!
//! The files in `main` were saved with the core of `c22c19e`, before KCORE1b changed it.
//! Each line has a result or typed refusal, the counts of the device operations, the places
//! of the flushes, a hash of all operations in order with the full bytes of each write, and
//! the state of the writer with its pins. To write those of another base, with the details
//! and all written bytes:
//!
//! ```sh
//! ASTRAFS_COMMITS=DIR cargo test --release -p astrafs-simulator --test format2_commits
//! ```

use crate::{
    desk::{Desk, Writer},
    rig::{Memory, peek, reseal},
};
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        Context,
        alloc::Allocator,
        journal::{recover::recover, storage::Pages, writer::GroupWriter},
    },
};
use astrafs_simulator::{Image, SimError, Simulator};
use std::{
    fmt::{Debug, Write},
    sync::Arc,
};

#[derive(Clone, PartialEq, Eq)]
pub enum Op {
    Read(u64),
    Write(u64, Arc<Block>),
    Flush,
}

/// Keeps every attempted operation, also one that fails.
pub struct Tape {
    pub sim: Simulator,
    pub log: Vec<Op>,
}

impl Tape {
    pub fn of(image: &Image) -> Self {
        Self {
            sim: Simulator::reopen(image.clone()),
            log: Vec::new(),
        }
    }
}

impl ReadBlocks for Tape {
    type Error = SimError;
    fn capacity(&mut self) -> Result<u64, SimError> {
        self.sim.capacity()
    }
    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), SimError> {
        self.log.push(Op::Read(block));
        self.sim.read(block, out)
    }
}

impl BlockDevice for Tape {
    fn write(&mut self, block: u64, data: &Block) -> Result<(), SimError> {
        self.log.push(Op::Write(block, Arc::new(*data)));
        self.sim.write(block, data)
    }
    fn flush(&mut self) -> Result<(), SimError> {
        self.log.push(Op::Flush);
        self.sim.flush()
    }
}

/// A hash of 64-bit words. It shares nothing with the core.
#[derive(Clone, Copy, Debug)]
pub struct Hash(u64);

impl Hash {
    pub const NEW: Self = Self(0xcbf2_9ce4_8422_2325);
    pub fn word(&mut self, word: u64) {
        self.0 = (self.0 ^ word)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(29);
    }
    pub fn block(&mut self, block: &Block) {
        for word in block.as_chunks::<8>().0 {
            self.word(u64::from_le_bytes(*word));
        }
    }
    pub fn text(&mut self, text: &str) {
        text.bytes().for_each(|b| self.word(b.into()));
        self.word(u64::MAX);
    }
}

pub fn hash_of(what: &impl Debug) -> String {
    let mut hash = Hash::NEW;
    hash.text(&format!("{what:?}"));
    format!("{:016x}", hash.0)
}

/// A success by its hash, because the counts and the state follow it. An error in full.
fn short(result: &impl Debug) -> String {
    let text = format!("{result:?}");
    if text.starts_with("Err") || text.len() < 24 {
        return text;
    }
    let kind: String = text.chars().take_while(|c| c.is_alphabetic()).collect();
    format!("{kind} {}", hash_of(result))
}

/// All blocks of an image that are not zero. Of a very long one only those of `also`.
fn hash_image(image: &Image, also: &[u64]) -> String {
    let blocks = Simulator::reopen(image.clone()).capacity().unwrap();
    let mut hash = Hash::NEW;
    let all = 0..if blocks < 1 << 20 { blocks } else { 0 };
    for block in all.chain(also.iter().copied()) {
        let bytes = peek(image, block);
        if bytes != [0; 4096] {
            hash.word(block);
            hash.block(&bytes);
        }
    }
    format!("{:016x}", hash.0)
}

/// The results of one test, to hold against those of `main`.
pub struct Book {
    section: &'static str,
    lines: String,
    /// Where to write, if this run makes the file.
    dir: Option<std::path::PathBuf>,
    ops: String,
    bytes: Vec<u8>,
}

impl Book {
    pub fn new(section: &'static str) -> Self {
        Self {
            section,
            lines: String::new(),
            dir: std::env::var_os("ASTRAFS_COMMITS").map(Into::into),
            ops: String::new(),
            bytes: Vec::new(),
        }
    }

    pub fn note(&mut self, name: &str, result: &impl Debug, ops: &[Op], state: &str) {
        let mut hash = Hash::NEW;
        let (mut reads, mut writes, mut flushes) = (0, 0, Vec::new());
        for (i, op) in ops.iter().enumerate() {
            match op {
                Op::Read(block) => {
                    reads += 1;
                    hash.word(1);
                    hash.word(*block);
                }
                Op::Write(block, bytes) => {
                    writes += 1;
                    hash.word(2);
                    hash.word(*block);
                    hash.block(bytes);
                }
                Op::Flush => {
                    flushes.push(i);
                    hash.word(3);
                }
            }
            if self.dir.is_some() {
                match op {
                    Op::Read(block) => writeln!(self.ops, "{name},R,{block}").unwrap(),
                    Op::Write(block, bytes) => {
                        writeln!(self.ops, "{name},W,{block}").unwrap();
                        self.bytes.extend_from_slice(&**bytes);
                    }
                    Op::Flush => writeln!(self.ops, "{name},F").unwrap(),
                }
            }
        }
        writeln!(
            self.lines,
            "{name}|{}|r={reads},w={writes},f={flushes:?},{:016x}|{state}",
            short(result),
            hash.0
        )
        .unwrap();
    }

    /// Compare with the file, or write it.
    pub fn close(self, main: &str) {
        if let Some(dir) = self.dir {
            let path = |end| dir.join(format!("{}.{end}", self.section));
            std::fs::write(path("txt"), &self.lines).unwrap();
            std::fs::write(path("ops"), &self.ops).unwrap();
            std::fs::write(path("bytes"), &self.bytes).unwrap();
            return;
        }
        let (now, main): (Vec<_>, Vec<_>) = (self.lines.lines().collect(), main.lines().collect());
        for (now, main) in now.iter().zip(&main) {
            assert_eq!(now, main);
        }
        assert_eq!(now.len(), main.len());
        assert!(!now.is_empty());
        println!("SAME AS MAIN,{},{} results", self.section, now.len());
    }
}

/// What a writer says about itself, and its pins of `homes`.
pub fn state<P: Pages + ?Sized>(writer: &GroupWriter<'_, '_, P>, homes: &[u64]) -> String {
    let (mut hash, mut pinned) = (Hash::NEW, 0);
    for home in homes {
        hash.word(*home);
        if let Some(page) = writer.pinned(*home) {
            pinned += 1;
            hash.block(page);
        }
    }
    let usage = writer.usage();
    let rest = (writer.tail(), writer.checkpoint_due(), usage);
    format!(
        "newest={},ring={},stopped={},pinned={pinned},{:016x},{}",
        writer.newest(),
        writer.ring_used(),
        writer.is_stopped(),
        hash.0,
        hash_of(&rest)
    )
}

/// The same with the counts of the ledger.
pub fn states(writer: &Writer<'_>, ledger: &Allocator<'_>, homes: &[u64]) -> String {
    format!(
        "{},free={:?},ledger={}",
        state(writer, homes),
        ledger.known_free(writer),
        hash_of(&ledger.stats)
    )
}

/// Recover, then use the writer and a ledger. The table of held extents has `held` slots.
pub fn session<R>(
    image: &Image,
    ctx: &Context,
    held: usize,
    f: impl FnOnce(&mut Tape, &mut Writer<'_>, &mut Allocator<'_>) -> R,
) -> (R, Tape) {
    let mut tape = Tape::of(image);
    let mut memory = Memory::new(ctx);
    memory.held.truncate(held);
    let recovery = recover(&mut tape, ctx, &mut memory.storage()).unwrap();
    let (storage, held) = memory.split();
    let mut writer = GroupWriter::new(recovery.admission, storage, held);
    let mut desk = Desk::new(300);
    let mut ledger = desk.open(&mut writer);
    tape.log.clear();
    let result = f(&mut tape, &mut writer, &mut ledger);
    (result, tape)
}

pub const ALL: usize = usize::MAX;

/// Recover an image after a crash, write down how and return the homes. A refusal is a
/// result as well.
pub fn fate(book: &mut Book, name: &str, image: &Image, ctx: &Context) -> Option<Image> {
    let mut tape = Tape::of(image);
    let mut memory = Memory::new(ctx);
    let result = recover(&mut tape, ctx, &mut memory.storage());
    let told = result.as_ref().map(|r| {
        let c = &r.classification;
        let damage = hash_of(&&memory.damage[..c.damage]);
        let found = (c.newest, c.transactions, c.images, c.discarded.is_some());
        (found, hash_of(&(c, r.traffic, damage)))
    });
    let done = told.is_ok();
    let (log, image) = (std::mem::take(&mut tape.log), tape.sim.into_durable());
    let name = format!("{name}, recovery");
    let written: Vec<_> = log
        .iter()
        .filter_map(|op| match op {
            Op::Write(block, _) => Some(*block),
            _ => None,
        })
        .collect();
    let state = format!("image={}", hash_image(&image, &written));
    book.note(&name, &told, &log, &state);
    done.then_some(image)
}

/// Where the next commit goes and what its descriptor must say, from the format alone.
#[derive(Clone, Copy)]
pub struct Follower {
    pub position: u64,
    pub sequence: u64,
    pub chain: u32,
    pub epoch: u64,
}

/// An image with its home, and its bytes if the test knows them.
pub type Told<'a> = (u64, Option<&'a Block>);

impl Follower {
    pub fn at<P: Pages + ?Sized>(writer: &GroupWriter<'_, '_, P>) -> Self {
        assert_eq!(writer.ring_used(), 0, "start behind a checkpoint");
        let tail = writer.tail();
        Self {
            position: tail.next,
            sequence: tail.c + 1,
            chain: tail.chain,
            epoch: tail.epoch,
        }
    }

    /// Hold the operations of one successful commit against its transaction: the images in
    /// exactly this order. The offsets are those of `doc/format1.md`, and the checksum is
    /// the bitwise one of the tests.
    pub fn commit(
        &mut self,
        ctx: &Context,
        ops: &[Op],
        images: &[Told<'_>],
        data: &[(u64, &Block)],
        data_check: bool,
        pinned: impl Fn(u64) -> Option<Block>,
    ) {
        let group = ctx.group;
        let (first, ring) = (group.start() + 3, u64::from(group.journal()) - 4);
        let place = |i: u64| first + (self.position - first + i) % ring;
        let mut ops = ops.iter();
        let mut write = || match ops.next() {
            Some(Op::Write(block, bytes)) => (*block, bytes.clone()),
            Some(Op::Read(_)) => panic!("a read"),
            Some(Op::Flush) => (u64::MAX, Arc::new([0; 4096])),
            None => panic!("an operation is missing"),
        };
        for (block, bytes) in data {
            let (at, written) = write();
            assert!(at == *block && *written == **bytes, "data {block}");
        }
        let data_check = data_check && !data.is_empty();
        if !data.is_empty() && !data_check {
            assert_eq!(write().0, u64::MAX, "the data flush");
        }

        let (at, descriptor) = write();
        assert_eq!(at, self.position);
        let mut want = [0; 4096];
        want[..8].copy_from_slice(b"AFS2JDSC");
        want[8..16].copy_from_slice(&self.position.to_le_bytes());
        want[16..32].copy_from_slice(&ctx.volume_id);
        want[32..36].copy_from_slice(&group.id().to_le_bytes());
        want[38..40].copy_from_slice(&(images.len() as u16).to_le_bytes());
        want[48..56].copy_from_slice(&self.sequence.to_le_bytes());
        want[64..68].copy_from_slice(&self.chain.to_le_bytes());
        if data_check {
            want[68] = 1;
            want[70..72].copy_from_slice(&(data.len() as u16).to_le_bytes());
        }
        want[72..80].copy_from_slice(&self.epoch.to_le_bytes());
        for (i, (home, bytes)) in (0..).zip(images) {
            let (at, written) = write();
            assert_eq!(at, place(1 + i), "the place of image {i}");
            if let Some(bytes) = bytes {
                assert!(*written == **bytes, "the bytes of image {i}");
            }
            assert_eq!(written[8..16], home.to_le_bytes(), "the home of image {i}");
            assert_eq!(written[48..56], self.sequence.to_le_bytes());
            assert!(pinned(*home) == Some(*written), "the pin of image {i}");
            let e = 80 + 16 * i as usize;
            want[e..e + 8].copy_from_slice(&home.to_le_bytes());
            want[e + 8..e + 12].copy_from_slice(&written[4092..]);
            want[e + 12] = 1;
        }
        reseal(&mut want);
        assert!(*descriptor == want, "the descriptor");
        assert_eq!(write().0, u64::MAX, "the commit flush");
        assert!(ops.next().is_none(), "more operations");

        self.chain = u32::from_le_bytes(*want.last_chunk().unwrap());
        self.position = place(1 + images.len() as u64);
        self.sequence += 1;
    }
}

/// How the images of a transaction lie, by their rank in home order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lie {
    Sorted,
    Reversed,
    /// Sorted but for some neighbors, and the last one is first.
    Nearly,
    /// Lowest, highest, second lowest and so on.
    Alternating,
    Shuffled(u64),
}

pub const LIES: [Lie; 5] = [
    Lie::Sorted,
    Lie::Reversed,
    Lie::Nearly,
    Lie::Alternating,
    Lie::Shuffled(0x4b43_4f52_4531),
];

pub fn ranks(n: usize, lie: Lie) -> Vec<usize> {
    let mut all: Vec<_> = (0..n).collect();
    match lie {
        Lie::Sorted => {}
        Lie::Reversed => all.reverse(),
        Lie::Nearly => {
            for pair in all.as_chunks_mut::<7>().0 {
                pair.swap(2, 3);
            }
            all.rotate_right(1.min(n));
        }
        Lie::Alternating => {
            all = (0..n)
                .map(|i| if i % 2 == 0 { i / 2 } else { n - 1 - i / 2 })
                .collect();
        }
        Lie::Shuffled(seed) => {
            let mut rng = crate::rig::Rng(seed | 1);
            for i in (1..n).rev() {
                all.swap(i, rng.below(i as u64 + 1) as usize);
            }
        }
    }
    all
}

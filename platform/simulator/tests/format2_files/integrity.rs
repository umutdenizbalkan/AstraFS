// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! End-to-end integrity of file data (AFS-INTEGRITY1). One image has every form of a
//! written block. From its bytes alone, each block is changed in turn, and then the read
//! path and the offline check have to name that block and nothing else. What they should
//! say comes from the raw reader in `world.rs`, which has its own XXH64, its own binding
//! and its own walk of the trees. Without integrity the same damage is served as data,
//! which shows that the digests make the difference.

use crate::{
    bench::{Bench, DATA_CHECK, MODES, Mode, PLAIN, id, link_in, started, with, with_device},
    generated::bytes,
    model::{BLOCK, FileOp, Model},
    rig::{Rng, peek, poke, store},
    world::{
        Op, State,
        check::{Findings, check, check_on, still},
        recovered, xxh64,
    },
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        fsck::{Code, Contents, Detail, Finding, Options, Part, Report, Status},
        query::{FileError, OpenFile},
        symlink::read_link,
        view::View,
    },
};
use astrafs_simulator::{Image, Operation, SimError, Simulator};
use std::collections::{BTreeMap, BTreeSet};

/// The first block at 4 GiB.
const FAR: u64 = 1 << 20;
const INLINE: u64 = 2;
const TREE: u64 = 3;
const SPARSE: u64 = 4;
const SHRUNK: u64 = 5;
const TWIN: u64 = 6;
const EMPTY: u64 = 7;
const LINK: u64 = 8;

fn data(seed: u64, length: usize) -> Vec<u8> {
    bytes(&mut Rng(seed), length)
}

fn write(at: u64, seed: u64, length: usize) -> FileOp {
    FileOp::Write(at, data(seed, length))
}

/// All forms: both mapping forms, growth, collapse, overwrites, conversions, zeros,
/// holes, a tail that was cut and extended, both sides of 4 GiB and a long symlink.
fn histories() -> Vec<(u64, Vec<FileOp>)> {
    let twin = data(77, 4096);
    vec![
        (INLINE, vec![write(0, 1, 3 * 4096 + 100)]),
        (
            TREE,
            vec![
                write(0, 2, 12 * 4096),
                write(2 * BLOCK, 3, 4096),
                // A part of one block, and parts of two.
                write(4 * BLOCK + 700, 4, 50),
                write(7 * BLOCK - 9, 5, 20),
                FileOp::Preallocate(20 * BLOCK, 6 * BLOCK, false),
                write(22 * BLOCK + 5, 6, 4096),
                FileOp::Zero(9 * BLOCK + 10, 2 * BLOCK, false),
                FileOp::Punch(5 * BLOCK + 100, 3 * BLOCK),
            ],
        ),
        (
            SPARSE,
            vec![
                write(0, 7, 4096),
                write((FAR - 1) * BLOCK, 8, 4096),
                write(FAR * BLOCK, 9, 4096 + 33),
            ],
        ),
        (
            SHRUNK,
            vec![
                write(0, 10, 40 * 4096),
                write(3 * BLOCK, 11, 4096),
                FileOp::Truncate(2 * BLOCK + 500),
                // Clears the old bytes behind the first end.
                FileOp::Truncate(9 * BLOCK),
            ],
        ),
        (
            TWIN,
            vec![
                FileOp::Write(0, twin.clone()),
                FileOp::Write(BLOCK, twin.clone()),
                FileOp::Write(9 * BLOCK, twin),
            ],
        ),
        (EMPTY, vec![FileOp::Preallocate(0, 9 * BLOCK, false)]),
    ]
}

struct Volume {
    image: Image,
    ctx: Context,
    mode: Mode,
    state: State,
    models: BTreeMap<u64, Model>,
    target: Vec<u8>,
}

/// A written block: inode, file block, device block.
type Place = (u64, u64, u64);

impl Volume {
    /// `rest`: with a checkpoint at the end. Otherwise the last changes are only in the
    /// journal, and a later transaction follows them.
    fn new(mode: Mode, rest: bool) -> Self {
        let (image, ctx) = started(900, mode, 6);
        let target: Vec<_> = (0..200u8).map(|i| b'a' + i % 25).collect();
        let ((state, models), image) = with(&image, &ctx, mode, |b| {
            for (number, ops) in histories() {
                for op in &ops {
                    b.checked(number, op);
                }
            }
            let link = b.plan(|files, plan, _| Ok(link_in(files, plan, 1, b"link", &target, 5)?));
            assert_eq!(link, Ok(LINK));
            if rest {
                b.w.checkpoint();
            } else {
                b.w.checkpoint();
                // The same bytes again, so that the models stay as they are.
                b.checked(INLINE, &write(0, 1, 3 * 4096 + 100));
                b.checked(TREE, &write(2 * BLOCK, 3, 4096));
                b.w.run(&Op::Mkdir(1, b"later".to_vec())).unwrap();
            }
            (b.w.state(), b.models.clone())
        });
        assert_eq!(state.files[&INLINE].tree_blocks, 0);
        assert!(state.files[&TREE].tree_blocks > 0);
        assert_eq!(state.files[&SHRUNK].tree_blocks, 0);
        Self {
            image,
            ctx,
            mode,
            state,
            models,
            target,
        }
    }

    fn written(&self) -> Vec<Place> {
        let mut all = Vec::new();
        for (number, file) in &self.state.files {
            let cells = file.cells.iter().filter(|(_, c)| c.written != 0);
            all.extend(cells.map(|(at, c)| (*number, *at, c.physical)));
        }
        all
    }

    /// Read every block of every file through the core, one after another.
    fn reads(&self, image: &Image) -> BTreeMap<(u64, u64), Result<Vec<u8>, FileError<SimError>>> {
        let numbers: Vec<_> = self.models.keys().copied().collect();
        with(image, &self.ctx, self.mode, |b| {
            let mut out = BTreeMap::new();
            for number in numbers {
                let file = &self.state.files[&number];
                let size = self.models[&number].size;
                // The blocks that exist, and a hole behind each.
                let blocks: BTreeSet<_> = file.cells.keys().flat_map(|at| [*at, at + 1]).collect();
                for at in blocks.into_iter().filter(|at| at * BLOCK < size) {
                    out.insert((number, at), b.read(number, at * BLOCK, 4096));
                }
            }
            out.insert((LINK, 0), link(b));
            assert!(!b.w.writer.is_stopped());
            out
        })
        .0
    }

    fn right(&self, number: u64, at: u64) -> Vec<u8> {
        match number {
            LINK => self.target.clone(),
            _ => self.models[&number].bytes(at * BLOCK, 4096),
        }
    }

    /// Hold the reads and the check of `image` against the damaged places.
    fn judge(&self, image: &Image, damaged: &[Place]) {
        for ((number, at), found) in self.reads(image) {
            let hit = damaged.iter().find(|d| (d.0, d.1) == (number, at));
            match (hit, self.mode == PLAIN) {
                (Some(_), true) => {}
                (Some((inode, logical, physical)), false) => {
                    let (inode, logical, physical) = (*inode, *logical, *physical);
                    let expected = FileError::Damaged {
                        inode,
                        logical,
                        physical,
                    };
                    assert_eq!(found, Err(expected), "{number} {at}");
                }
                (None, _) => assert_eq!(found, Ok(self.right(number, at)), "{number} {at}"),
            }
        }
        let written = self.written();
        let (report, found) = all(image);
        // The structure is sound, and the plain check does not claim more.
        let (plain, _) = check(image);
        assert_eq!((plain.contents, plain.digests), (Contents::NotRequested, 0));
        assert_eq!(plain.written, written.len() as u64);
        assert_eq!(report.written, written.len() as u64);
        if self.mode == PLAIN {
            assert_eq!(found.codes(), []);
            assert_eq!((report.contents, report.digests), (Contents::NoDigests, 0));
            return;
        }
        assert_eq!(report.contents, Contents::Complete);
        assert_eq!(report.digests, report.written);
        assert_eq!(report.counts.of(Code::Digest), damaged.len() as u64);
        let places: BTreeSet<_> = found.all.iter().filter_map(place).collect();
        assert_eq!(places, damaged.iter().copied().collect());
        let other = |c: &Code| !matches!(c, Code::Digest | Code::JournalData);
        assert!(!found.codes().iter().any(other), "{found:?}");
        let status = report.status();
        assert_eq!(status == Status::Corrupt, !damaged.is_empty(), "{status:?}");
    }
}

fn link(b: &mut Bench<'_, '_, '_, '_, Simulator>) -> Result<Vec<u8>, FileError<SimError>> {
    let mut out = vec![0; 4096];
    b.look(|files, _| {
        let mut view = View::new(&mut *files.device, files.writer);
        let file = OpenFile::new(id(LINK));
        let work = files.work.names();
        let length = read_link(&mut view, Some(&*files.data), &file, &mut out, work)?;
        out.truncate(length);
        Ok(out)
    })
}

fn place(finding: &Finding) -> Option<Place> {
    let Detail::Digest { logical, .. } = finding.detail else {
        assert_ne!(finding.code, Code::Digest);
        return None;
    };
    assert_eq!((finding.code, finding.group), (Code::Digest, Some(1)));
    Some((finding.inode?, logical, finding.block?))
}

/// The check with all of its findings.
fn all(image: &Image) -> (Report, Findings) {
    let options = Options {
        data: true,
        shown: u64::MAX,
    };
    check_on(&mut still(image), options).unwrap()
}

/// The digest that has to be stored, from the parts and by the hash of the tests.
fn expected(ctx: &Context, place: Place, allocated: u64, generation: u64, block: &Block) -> u64 {
    let mut message = Vec::with_capacity(4160);
    message.extend(ctx.volume_id);
    message.extend(ctx.group.id().to_le_bytes());
    message.extend(b"AFSD");
    for word in [place.0, generation, place.1, place.2, allocated] {
        message.extend(word.to_le_bytes());
    }
    message.extend(block);
    xxh64(&message)
}

/// Each written block of every form, one byte at a time: at the start, in the middle, at
/// the end and so also behind the end of a file. At rest and with the last changes only
/// in the journal.
#[test]
fn each_written_block_is_guarded_alone() {
    let mut tried = 0;
    for mode in MODES {
        for rest in [true, false] {
            let volume = Volume::new(mode, rest);
            volume.judge(&volume.image, &[]);
            let written = volume.written();
            for (i, place) in written.iter().enumerate() {
                // Three images for the ends of the list, one for the others.
                let ends = i < 2 || i + 2 >= written.len();
                let bytes: &[usize] = if ends { &[0, 2_048, 4_095] } else { &[4_095] };
                for at in bytes {
                    let bad = poke(&volume.image, place.2, |b| b[*at] ^= 1 << (i % 8));
                    volume.judge(&bad, &[*place]);
                    tried += 1;
                }
            }
            println!(
                "GUARD,{mode:?},rest={rest},written blocks={}",
                written.len()
            );
        }
    }
    println!("GUARD,images={tried}");
}

/// Without digests the damage is served. This is the control for the test above.
#[test]
fn without_digests_the_damage_is_served() {
    let volume = Volume::new(PLAIN, true);
    let mut served = 0;
    for place in volume.written() {
        let bad = poke(&volume.image, place.2, |b| b[0] ^= 1);
        let found = volume.reads(&bad).remove(&(place.0, place.1)).unwrap();
        assert_ne!(found, Ok(volume.right(place.0, place.1)));
        assert!(found.is_ok());
        served += 1;
    }
    println!("CONTROL,wrong blocks served={served}");
}

/// Whole blocks that are valid somewhere else, or were valid before: a lost write, a write
/// to the wrong place and a full block of zeros. Then several at once, up to all of them.
#[test]
fn old_and_misplaced_blocks_are_found() {
    for mode in [MODES[1], DATA_CHECK] {
        let volume = Volume::new(mode, true);
        let (fresh, _) = started(900, mode, 6);
        let written = volume.written();
        let twins: Vec<_> = written.iter().filter(|p| p.0 == TWIN).collect();
        assert_eq!(twins.len(), 3);
        for (i, place) in written.iter().enumerate() {
            let own = peek(&volume.image, place.2);
            let old = peek(&fresh, place.2);
            let next = peek(&volume.image, written[(i + 1) % written.len()].2);
            for wrong in [old, next, [0; 4096]] {
                if wrong == own {
                    // The same bytes in another block of equal contents are no damage.
                    continue;
                }
                let bad = store(&volume.image, &[(place.2, wrong)]);
                volume.judge(&bad, &[*place]);
            }
        }
        // First, middle and last of the tree file, then everything.
        let tree: Vec<_> = written.iter().filter(|p| p.0 == TREE).copied().collect();
        let some = vec![tree[0], tree[tree.len() / 2], tree[tree.len() - 1]];
        for places in [some, written.clone()] {
            let mut bad = volume.image.clone();
            for place in &places {
                bad = poke(&bad, place.2, |b| b[9] ^= 0x20);
            }
            volume.judge(&bad, &places);
            for shown in [0, 1, places.len() as u64 - 1, places.len() as u64] {
                let options = Options { data: true, shown };
                let (report, found) = check_on(&mut still(&bad), options).unwrap();
                let digests = found.all.iter().filter(|f| f.code == Code::Digest).count() as u64;
                assert_eq!(digests, shown.min(places.len() as u64));
                assert_eq!(report.counts.of(Code::Digest), places.len() as u64);
                assert_eq!(report.status(), Status::Corrupt);
            }
        }
    }
}

/// The stored bytes of each digest, at the place that the format gives them, and equal
/// contents under different bindings.
#[test]
fn the_stored_digests_are_those_of_the_format() {
    let volume = Volume::new(DATA_CHECK, true);
    let mut all = BTreeMap::new();
    let (inode_root, level) = volume.state.inode_root;
    assert_eq!(level, 0);
    for place in volume.written() {
        let file = &volume.state.files[&place.0];
        let cell = &file.cells[&place.1];
        let block = peek(&volume.image, place.2);
        let generation = volume.state.inodes[&place.0].generation;
        let digest = expected(&volume.ctx, place, cell.allocated, generation, &block);
        let homes = match file.leaf_blocks.is_empty() {
            true => vec![inode_root],
            false => file.leaf_blocks.clone(),
        };
        let item =
            |i: &&(u64, u64, u32, bool, u64, u64)| (i.0..i.0 + u64::from(i.2)).contains(&place.1);
        let item = file.items.iter().find(item).unwrap();
        // The payload: physical, blocks, flags, allocation, data, then the digests.
        let mut start = Vec::new();
        start.extend(item.1.to_le_bytes());
        start.extend(item.2.to_le_bytes());
        start.extend([1, 0, 0, 0]);
        start.extend(item.4.to_le_bytes());
        start.extend(item.5.to_le_bytes());
        let mut found = 0;
        for home in homes {
            let page = peek(&volume.image, home);
            let mut at = page.windows(32).enumerate();
            if let Some((at, _)) = at.find(|(_, w)| *w == start) {
                let at = at + 32 + 8 * (place.1 - item.0) as usize;
                assert_eq!(page[at..at + 8], digest.to_le_bytes(), "{place:?}");
                found += 1;
            }
        }
        assert_eq!(found, 1, "{place:?}");
        all.insert(place, (block, digest));
    }
    let twins: Vec<_> = all.iter().filter(|(p, _)| p.0 == TWIN).collect();
    assert!(twins.iter().all(|t| t.1.0 == twins[0].1.0));
    let distinct: BTreeSet<_> = all.values().map(|v| v.1).collect();
    assert_eq!(distinct.len(), all.len());
    println!("STORED,digests={}", all.len());
}

/// A hole and an unwritten block have no digest, and nothing reads the device for them.
/// Junk below unwritten blocks is neither served nor reported.
#[test]
fn holes_and_unwritten_blocks_need_no_data() {
    for mode in MODES {
        let volume = Volume::new(mode, true);
        let mut bad = volume.image.clone();
        let mut unwritten = 0;
        for file in volume.state.files.values() {
            for cell in file.cells.values().filter(|c| c.written == 0) {
                bad = store(&bad, &[(cell.physical, [0x5a; 4096])]);
                unwritten += 1;
            }
        }
        assert!(unwritten > 12);
        volume.judge(&bad, &[]);
        let physical: BTreeSet<_> = volume
            .state
            .files
            .values()
            .flat_map(|f| f.cells.values().map(|c| c.physical))
            .collect();
        let mut sim = Simulator::reopen(bad);
        with_device(&mut sim, &volume.ctx, mode, |b| {
            for (number, at, blocks) in [(EMPTY, 0, 9), (SPARSE, 5, 64), (TREE, 13, 7)] {
                let from = b.w.device.trace().len();
                let length = blocks * 4096;
                let found = b.read(number, at * BLOCK, length).unwrap();
                assert_eq!(found, vec![0; length]);
                assert_eq!(b.w.last.walks.data_reads, 0);
                let data = |o: &Operation| matches!(o, Operation::Read(b) if physical.contains(b));
                assert!(!b.w.device.trace()[from..].iter().any(data));
            }
        });
    }
}

/// Cut a file, extend it, and look for the old bytes: in the file, and in the part of the
/// last block that no read shows. A changed byte there is found all the same.
#[test]
fn a_tail_shows_no_old_byte() {
    for mode in MODES {
        let (image, ctx) = started(300, mode, 1);
        let ((), image) = with(&image, &ctx, mode, |b| {
            b.checked(2, &write(0, 1, 5 * 4096));
            for size in [
                4 * BLOCK + 700,
                2 * BLOCK + 1,
                BLOCK,
                9 * BLOCK,
                9 * BLOCK - 3,
            ] {
                b.checked(2, &FileOp::Truncate(size));
            }
            let kept = b.read(2, 0, 4096).unwrap();
            assert_eq!(kept, data(1, 5 * 4096)[..4096]);
            assert!(b.read(2, BLOCK, 8 * 4096).unwrap().iter().all(|b| *b == 0));
            // A cut alone leaves the old bytes on the device. No read may show them.
            b.checked(2, &FileOp::Truncate(BLOCK - 9));
            let state = b.w.state();
            let block = state.files[&2].cells[&0].bytes.clone().unwrap();
            assert_eq!(block[..], data(1, 5 * 4096)[..4096]);
            assert_eq!(b.read(2, 0, 9_000).unwrap(), block[..4096 - 9]);
            b.checked(2, &write(3 * BLOCK, 2, 700));
            assert_eq!(b.read(2, BLOCK - 9, 9).unwrap(), [0; 9]);
            b.w.checkpoint();
        });
        let (state, image) = recovered(&image, &ctx);
        let tail = &state.files[&2].cells[&3];
        assert!(tail.bytes.as_ref().unwrap()[700..].iter().all(|b| *b == 0));
        let bad = poke(&image, tail.physical, |b| b[4_000] = 1);
        with(&bad, &ctx, mode, |b| {
            // Not even a read of the first bytes can use the block.
            let found = b.read(2, 3 * BLOCK, 10);
            assert_eq!(found.is_ok(), mode == PLAIN);
            // Neither can an extension, which has to clear the rest of the block.
            let longer = b.chunk(2, &FileOp::Truncate(5 * BLOCK));
            assert_eq!(longer.is_ok(), mode == PLAIN);
            assert!(!b.w.writer.is_stopped());
        });
    }
}

/// A hidden mapping can have blocks that nobody has compared, so the check does not claim
/// that it saw all contents.
#[test]
fn an_unreadable_mapping_leaves_the_contents_open() {
    for mode in MODES {
        let volume = Volume::new(mode, true);
        let leaf = volume.state.files[&TREE].leaf_blocks[0];
        let bad = poke(&volume.image, leaf, |b| b[100] ^= 1);
        let (report, found) = all(&bad);
        let hidden = |f: &Finding| f.detail == Detail::Part(Part::Leaks);
        assert!(found.all.iter().any(hidden), "{found:?}");
        assert!(report.written < volume.written().len() as u64);
        let expected = match mode == PLAIN {
            true => Contents::NoDigests,
            false => Contents::Incomplete,
        };
        assert_eq!(report.contents, expected);
        assert_eq!(report.status(), Status::Corrupt);
        // A block that the device cannot read ends the check without a report.
        let (_, _, block) = volume.written()[0];
        let mut device = Broken(still(&volume.image), block);
        let options = Options {
            data: true,
            ..Options::default()
        };
        let result = check_on(&mut device, options).map(|r| r.0.contents);
        match mode == PLAIN {
            true => assert_eq!(result.unwrap(), Contents::NoDigests),
            false => assert_eq!(result.unwrap_err().block, block),
        }
    }
}

/// One block that cannot be read.
struct Broken<'i>(crate::world::check::Still<'i>, u64);

impl astrafs_core::ReadBlocks for Broken<'_> {
    type Error = ();
    fn capacity(&mut self) -> Result<u64, ()> {
        self.0.capacity()
    }
    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), ()> {
        if block == self.1 {
            return Err(());
        }
        self.0.read(block, out)
    }
}

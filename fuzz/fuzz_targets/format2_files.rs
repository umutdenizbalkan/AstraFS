// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Operations on a file and queries of its mapping. The seeds are groups with
//! one file: empty, or with a mapping tree of one to eight levels in a legal
//! shape that this writer does not make.
//!
//! On a sound group the input chooses the operations. The block model of the
//! simulator tests then knows each byte, each answer and each block, and an
//! independent reader checks the group. On a damaged group, resealed or not,
//! every call ends within its bounds, no answer contradicts itself, and a
//! refused operation writes nothing.

#![no_main]
#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_files/bench.rs"]
mod bench;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_trees/desk.rs"]
mod desk;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2/fixture.rs"]
mod fixture;
#[allow(dead_code, unused_imports)]
#[path = "../../platform/simulator/tests/format2_files/generated.rs"]
mod generated;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_files/graft.rs"]
mod graft;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_trees/grove.rs"]
mod grove;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_files/model.rs"]
mod model;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2/rig.rs"]
mod rig;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_names/world.rs"]
mod world;

use astrafs_core::format2::{
    Context,
    alloc::PlanError,
    inode::{MAX_SIZE, record_crc},
    names::NameError,
    query::{FileError, Intent, Kind, QUERY_LEAVES},
    tree::MAX_HEIGHT,
};
use astrafs_properties::format2::Fields;
use astrafs_simulator::{Image, Operation};
use bench::{MODES, Mode, started, survives, with};
use generated::any_shape;
use graft::graft;
use libfuzzer_sys::fuzz_target;
use model::{BLOCK, FileOp};
use rig::{Rng, peek, reseal, store};
use std::sync::OnceLock;
use world::state_of;

struct Seed {
    mode: Mode,
    image: Image,
    ctx: Context,
    /// Metadata blocks in use, for damage.
    live: Vec<u64>,
    blocks: u64,
}

fn seeds() -> &'static [Seed] {
    static SEEDS: OnceLock<Vec<Seed>> = OnceLock::new();
    SEEDS.get_or_init(|| {
        let mut out = Vec::new();
        let mut rng = Rng(0x3c51);
        for mode in MODES {
            for level in [None, Some(0), Some(1), Some(2), Some(7)] {
                let (mut image, ctx) = started(500, mode, 1);
                let mut blocks = 0;
                if let Some(level) = level {
                    let first = ctx.group.data_start() + 40;
                    let (shape, end) = any_shape(&mut rng, level, first);
                    let top = ctx.group.end() - 1;
                    image = graft(&image, &ctx, 2, end * BLOCK - 1000, &shape, top);
                    blocks = end;
                }
                let used = state_of(&image, &ctx).used;
                let named = |b: &u64| peek(&image, *b).starts_with(b"AFS2");
                let g = ctx.group;
                let mut live: Vec<_> = used.into_iter().filter(named).collect();
                live.extend([g.start(), g.summary_start(), g.bitmap_start()]);
                out.push(Seed {
                    mode,
                    image,
                    ctx,
                    live,
                    blocks,
                });
            }
        }
        out
    })
}

/// An offset in the file, near a power of two or anywhere.
fn offset(fields: &mut Fields<'_>, blocks: u64) -> u64 {
    match fields.u8() % 8 {
        0 => fields.u64(),
        1 => (1 << (fields.u8() % 63)) + u64::from(fields.u16()),
        2 => MAX_SIZE.saturating_sub(u64::from(fields.u16())),
        3 | 4 => u64::from(fields.u8()) % (blocks + 9) * BLOCK,
        _ => (u64::from(fields.u8()) << 16 | u64::from(fields.u16())) % ((blocks + 9) * BLOCK),
    }
}

fn operation(fields: &mut Fields<'_>, blocks: u64) -> FileOp {
    let at = offset(fields, blocks);
    let length = match fields.u8() % 4 {
        0 => 1 + u64::from(fields.u8()),
        1 => BLOCK * (1 + u64::from(fields.u8() % 70)),
        _ => 1 + u64::from(fields.u16()),
    };
    let fill = fields.u8();
    match fields.u8() % 8 {
        0..=2 => FileOp::Write(at, vec![fill; length as usize]),
        3 => FileOp::Preallocate(at, length, fill.is_multiple_of(2)),
        4 => FileOp::Zero(at, length, fill.is_multiple_of(2)),
        5 | 6 => FileOp::Punch(at, length),
        _ => FileOp::Truncate(at),
    }
}

/// Operations in plans of their own on a sound group.
fn sound(seed: &Seed, fields: &mut Fields<'_>) {
    let (state, image) = with(&seed.image, &seed.ctx, seed.mode, |b| {
        b.learn(2);
        let mut before = b.w.state();
        for _ in 0..1 + fields.u8() % 4 {
            let op = operation(fields, seed.blocks);
            let mut left = op.clone();
            for _ in 0..4 {
                match b.chunk(2, &left) {
                    Ok(done) => {
                        before = b.check_state(&before);
                        // A long truncate that has begun counts as done here.
                        if before.pending(2).is_some() {
                            left = FileOp::Truncate(b.models[&2].size);
                            continue;
                        }
                        if done == left.length() {
                            break;
                        }
                        assert!(done > 0, "{op:?}");
                        left = left.after(done);
                    }
                    Err(FileError::Range | FileError::TooLarge) => break,
                    Err(FileError::Inode(NameError::Plan(PlanError::NoSpace { .. }))) => break,
                    Err(error) => panic!("{op:?}: {error:?}"),
                }
            }
            if fields.u8().is_multiple_of(4) {
                b.w.checkpoint();
            }
        }
        b.check_reads(2);
        let intent = [Intent::Read, Intent::Report][usize::from(fields.u8() % 2)];
        b.check_map(2, before.files[&2].leaves <= QUERY_LEAVES, intent);
        assert!(!b.w.writer.is_stopped());
        before
    });
    survives(&image, &seed.ctx, &state);
}

/// Queries, reads and one operation on a group with changed blocks.
fn damaged(seed: &Seed, fields: &mut Fields<'_>) {
    let mut blocks = Vec::new();
    for _ in 0..1 + fields.u8() % 3 {
        let home = seed.live[usize::from(fields.u8()) % seed.live.len()];
        let mut page = peek(&seed.image, home);
        for _ in 0..1 + fields.u8() % 3 {
            // An envelope field, a word near the start, any byte.
            match fields.u8() % 4 {
                0 => page[usize::from(fields.u8() % 64)] = fields.u8(),
                1 => {
                    let at = 64 + 4 * usize::from(fields.u8());
                    page[at..at + 8].copy_from_slice(&u64::from(fields.u8()).to_le_bytes());
                }
                2 => {
                    let at = 64 + 8 * usize::from(fields.u8() % 64);
                    page[at..at + 8].copy_from_slice(&fields.u64().to_le_bytes());
                }
                _ => page[usize::from(fields.u16()) % 4092] = fields.u8(),
            }
        }
        if page.starts_with(b"AFS2INOD") && page[36] == 0 {
            for record in page[64..64 + 15 * 256].as_chunks_mut::<256>().0 {
                if record.iter().any(|b| *b != 0) {
                    let crc = record_crc(record);
                    record[252..].copy_from_slice(&crc.to_le_bytes());
                }
            }
        }
        if !fields.u8().is_multiple_of(8) {
            reseal(&mut page);
        }
        blocks.push((home, page));
    }
    let image = store(&seed.image, &blocks);
    with(&image, &seed.ctx, seed.mode, |b| {
        for intent in [Intent::Read, Intent::Report] {
            let mut at = offset(fields, seed.blocks);
            for _ in 0..8 {
                let answer = b.map(2, at, 1, intent);
                // The path of the inode, the path to the first leaf and to the
                // one before, and the leaves with the nodes between them.
                let visits = b.w.last.walks.visits;
                assert!(visits <= 2 * QUERY_LEAVES + 4 * MAX_HEIGHT as u64);
                assert_eq!(b.w.last.walks.data_reads, 0);
                let Ok(answer) = answer else { break };
                if answer.kind == Kind::Eof {
                    assert_eq!(answer.length, 0);
                    break;
                }
                let end = answer.offset + answer.length;
                assert!(answer.offset <= at && at < end && end <= MAX_SIZE);
                assert_eq!(answer.physical.is_none(), answer.kind == Kind::Hole);
                at = end;
            }
        }
        let from = offset(fields, seed.blocks);
        if let Ok(bytes) = b.read(2, from, 20_000) {
            assert!(bytes.len() <= 20_000);
        }
        let op = operation(fields, seed.blocks);
        let trace = b.w.device.trace().len();
        // The model does not know this file. It only takes the result.
        b.models.clear();
        let result = b.plan(|files, plan, open| {
            let file = open.get_mut(&2).unwrap();
            bench::step(files, plan, file, &op, 5)
        });
        match result {
            Ok(done) => assert!(done <= op.length()),
            Err(_) => {
                let writes = b.w.device.trace()[trace..].iter();
                let mut writes = writes.filter(|o| matches!(o, Operation::Write(_)));
                assert!(writes.next().is_none(), "{op:?}: {result:?}");
            }
        }
    });
}

fuzz_target!(|input: &[u8]| {
    let seeds = seeds();
    let mut fields = Fields::new(input);
    let seed = &seeds[usize::from(fields.u8()) % seeds.len()];
    if fields.u8().is_multiple_of(3) {
        sound(seed, &mut fields);
    } else {
        damaged(seed, &mut fields);
    }
});

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The largest first step of a chunk: a write past the end of the file into a
//! high tree, where both the last block of the file and the place of the write lie
//! in items that pass the end of their leaves, and every node on the way to the
//! next leaves is full. Only at eight levels and with every new block in another
//! bitmap block does the budget of 98 images not hold it.

use crate::{
    bench::{DATA_CHECK, DIGESTS, Mode, PLAIN, clean, id, step, survives, with, with_device},
    bounds::{plan_error, trace},
    desk::Sheets,
    evidence::write,
    graft::{Shape, deeper, graft, stacked},
    model::{BLOCK, FileOp},
    tall::{Fixture, fixture},
};
use astrafs_core::format2::{
    alloc::PlanError,
    journal::storage::Resource,
    query::{FileError, OpenFile},
};
use astrafs_simulator::{Edge, Fault, Image, Operation, Simulator};

/// How the call ended, and what it had changed.
struct End {
    refused: Option<FileError<astrafs_simulator::SimError>>,
    touched: (usize, usize, usize),
    durable: Image,
}

/// The operations before and then the call, in one plan. A refusal leaves no
/// trace and issues nothing, and the plan is committed without the call. With
/// `call` false it is never made.
fn attempt(
    f: &Fixture,
    mode: Mode,
    first: bool,
    call: bool,
    memory: impl Fn(&mut Sheets, &mut Vec<(u64, u32)>),
    fail: Option<usize>,
) -> Option<End> {
    let mut sim = Simulator::reopen(f.image.clone());
    let (refused, touched) = with_device(&mut sim, &f.ctx, mode, |b| {
        b.w.sheets = Sheets::new(250, 256);
        memory(&mut b.w.sheets, &mut b.table);
        let mut seen = None;
        let done = b.plan(|files, plan, open| {
            let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
            for op in f.first.iter().filter(|_| first) {
                assert_eq!(step(files, plan, file, op, 7)?, op.length());
            }
            if !call {
                seen = Some((None, (0, 0, 0)));
                return Ok(());
            }
            let old = trace(files, plan, file);
            let at = files.device.trace().len();
            if let Some(skip) = fail {
                let fault = Fault::Io(Edge::Before);
                files.device.inject_at(at + skip, fault).unwrap();
            }
            let result = step(files, plan, file, &f.op, 8);
            let touched = plan.touched();
            let issued = &files.device.trace()[at..];
            if fail.is_some_and(|skip| issued.len() <= skip) {
                return Err(FileError::NotRegular);
            }
            let quiet = |o: &Operation| !matches!(o, Operation::Write { .. } | Operation::Flush);
            assert!(issued.iter().all(quiet), "a call wrote to the device");
            assert!(!files.writer.is_stopped());
            if result.is_err() {
                assert!(trace(files, plan, file) == old, "{result:?} left a trace");
            }
            seen = Some((result.err(), touched));
            Ok(())
        });
        let seen = seen?;
        done.unwrap();
        Some(seen)
    })?;
    Some(End {
        refused,
        touched,
        durable: sim.into_durable(),
    })
}

/// Six to eight levels, first with free space in one piece and then with one free
/// block in each bitmap block. One case does not fit: 67 images are changed
/// before the last step, which could need 32 more and the inode leaf.
#[test]
fn the_largest_first_step() {
    for (mode, levels, spread) in [
        (PLAIN, 6, false),
        (PLAIN, 6, true),
        (PLAIN, 7, true),
        (PLAIN, 8, false),
        (PLAIN, 8, true),
        (DIGESTS, 7, true),
        (DIGESTS, 8, true),
        (DATA_CHECK, 8, true),
    ] {
        let f = fixture(mode, levels, spread);
        for first in [false, true] {
            let own = attempt(&f, mode, first, true, |_, _| {}, None).unwrap();
            println!(
                "HEIGHT,{mode:?},levels={levels},spread={spread},after others={first},{:?},{:?}",
                own.touched, own.refused
            );
            if levels == 8 && spread {
                assert_eq!(
                    own.refused,
                    Some(FileError::Chunk {
                        images: 100,
                        leaves: 9,
                        bitmaps: 40
                    })
                );
                // As if the call had never been made, down to the last block.
                let other = attempt(&f, mode, first, false, |_, _| {}, None).unwrap();
                assert!(own.durable == other.durable);
            } else {
                assert_eq!(own.refused, None);
                assert!(own.touched.0 <= 98 && own.touched.1 <= 32 && own.touched.2 <= 48);
            }
        }
        if levels == 8 && spread {
            // The preparations alone go through, and so does the same write once
            // the file ends behind its last blocks.
            with(&f.image, &f.ctx, mode, |b| {
                let done = b.plan(|files, plan, open| {
                    let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                    let FileOp::Write(at, bytes) = &f.op else {
                        panic!();
                    };
                    let size = at / BLOCK * BLOCK;
                    step(files, plan, file, &FileOp::Truncate(size), 9)?;
                    step(files, plan, file, &FileOp::Write(*at, bytes.clone()), 9)
                });
                assert_eq!(done.unwrap(), BLOCK);
                assert_eq!(b.read(2, f.op_start(), 4096).unwrap(), f.op_bytes());
            });
        }
    }
}

/// Every other shortage and every failed read on the way through such a tree is
/// undone in the same manner, with its own reason.
#[test]
fn shortages_in_high_trees_leave_no_trace() {
    let f = fixture(DATA_CHECK, 8, false);
    let mut refusals = 0;
    for pages in 1..4 {
        let own = attempt(&f, DATA_CHECK, true, true, |_, t| t.truncate(pages), None).unwrap();
        if let Some(error) = own.refused {
            let error = plan_error(&error).unwrap();
            assert!(matches!(error, PlanError::Resource(r) if r.resource == Resource::Pages));
            refusals += 1;
        }
    }
    assert!((1..3).contains(&refusals));
    let (mut undone, mut dropped) = (0, 0);
    for skip in (0..).step_by(9) {
        let own = std::panic::catch_unwind(|| {
            attempt(&f, DATA_CHECK, false, true, |_, _| {}, Some(skip))
        });
        match own {
            Ok(None) => break,
            Ok(Some(own)) => undone += u32::from(own.refused.is_some()),
            // Between two changes of one tree.
            Err(_) => dropped += 1,
        }
    }
    println!("HEIGHT,failed reads,undone={undone},plans dropped={dropped}");
    assert!(undone > 4 * dropped && undone > 0);
}

/// A truncate merges nothing, so its right edge can stay sparse. That is legal and
/// survives a power loss. Later changes merge the leaf or take it out.
#[test]
fn a_sparse_right_edge_is_legal_and_heals() {
    for mode in [PLAIN, DIGESTS, DATA_CHECK] {
        for more in [0, 3, 6] {
            let (image, ctx) = clean(1500, mode, 1);
            let first = ctx.group.data_start() + 100;
            let leaf = |i: u64| {
                let items = (0..40).map(|j| (100 * i + 2 * j, first + 80 * i + 2 * j, 1, true));
                deeper(Shape::Leaf(100 * i, items.collect()), more)
            };
            let shape = stacked((0..4).map(leaf).collect(), 40);
            let image = graft(&image, &ctx, 2, 400 * BLOCK, &shape, ctx.group.end() - 1);
            let levels = more as u64 + 2;
            let (sparse, image) = with(&image, &ctx, mode, |b| {
                b.learn(2);
                // Two items stay in the third leaf.
                b.checked(2, &FileOp::Truncate(203 * BLOCK));
                b.w.state()
            });
            let own = &sparse.files[&2];
            assert_eq!((own.leaves, own.tree_blocks), (3, 3 * (levels - 1) + 1));
            let image = survives(&image, &ctx, &sparse);
            for op in [
                FileOp::Punch(200 * BLOCK, BLOCK),
                FileOp::Truncate(201 * BLOCK),
                write(202, 1),
                write(204, 1),
                FileOp::Punch(200 * BLOCK, 3 * BLOCK),
            ] {
                let (state, image) = with(&image, &ctx, mode, |b| {
                    b.learn(2);
                    b.checked(2, &op);
                    b.w.state()
                });
                survives(&image, &ctx, &state);
                // The leaf joins another one below the same parent. Without one
                // it stays as it is until it is empty. Then its blocks go.
                let emptied = matches!(op, FileOp::Punch(_, n) if n > BLOCK);
                let joined = more == 0 && !matches!(op, FileOp::Truncate(_));
                let own = &state.files[&2];
                let expected = if emptied || joined { 2 } else { 3 };
                assert_eq!(own.leaves, expected, "{mode:?}, {more}: {op:?}");
                let blocks = own.leaves * (levels - 1) + 1;
                assert_eq!(own.tree_blocks, blocks);
            }
        }
    }
}

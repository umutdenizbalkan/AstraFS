// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Damaged file contents and damaged structures. A wrong or unreadable file
//! block fails the call and nothing else. A bitmap or an inode that contradicts
//! the committed mapping stops the group, also when the open plan has rewritten
//! that mapping.

use crate::{
    bench::{Bench, DATA_CHECK, DIGESTS, MODES, PLAIN, started, with, with_device},
    generated::bytes,
    grove::seal,
    model::{BLOCK, FileOp},
    rig::{Rng, poke},
    world::state_of,
};
use astrafs_core::format2::{
    Context, Error, Field,
    inode::record_crc,
    names::NameError,
    query::{FileError, Intent, Kind, OpenFile},
    view::ViewError,
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};

type Failed = FileError<SimError>;

fn write(at: u64, blocks: usize) -> FileOp {
    FileOp::Write(at * BLOCK, bytes(&mut Rng(at + 1), blocks * 4096))
}

fn punch(at: u64, blocks: u64) -> FileOp {
    FileOp::Punch(at * BLOCK, blocks * BLOCK)
}

/// The bitmap calls one block free.
fn clear_bit(image: &Image, ctx: &Context, block: u64) -> Image {
    let at = block - ctx.group.start();
    poke(image, ctx.group.bitmap_start() + at / 32_224, |page| {
        let i = at % 32_224;
        page[64 + (i / 8) as usize] &= !(1 << (i % 8));
        seal(page);
    })
}

const fn structure(e: Failed) -> Option<Error> {
    match e {
        FileError::Inode(NameError::View(ViewError::Structure(e))) => Some(e),
        FileError::Inode(NameError::Plan(astrafs_core::format2::alloc::PlanError::View(
            ViewError::Structure(e),
        ))) => Some(e),
        _ => None,
    }
}

struct Case {
    what: &'static str,
    /// Commits before the checkpoint, and after it. The latter stay pinned and
    /// must not touch the bitmap.
    homes: Vec<FileOp>,
    pinned: Vec<FileOp>,
    /// Operations of one plan. Only the last one meets the damaged block.
    plan: Vec<FileOp>,
    damaged: u64,
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            what: "inline, promoted and split by the plan",
            homes: vec![write(0, 9)],
            pinned: vec![],
            plan: vec![write(2, 1), write(4, 1), punch(6, 1)],
            damaged: 6,
        },
        Case {
            what: "tree, contracted by the plan",
            homes: vec![write(0, 9), write(4, 1)],
            pinned: vec![],
            plan: vec![punch(0, 5), punch(6, 1)],
            damaged: 6,
        },
        Case {
            what: "contracted, then promoted again",
            homes: vec![write(0, 9), write(4, 1)],
            pinned: vec![],
            plan: vec![punch(0, 5), write(20, 1), write(30, 1), write(6, 1)],
            damaged: 6,
        },
        Case {
            what: "split and joined around the block",
            homes: vec![FileOp::Preallocate(0, 40 * BLOCK, false)],
            pinned: vec![],
            plan: vec![write(10, 1), write(12, 1), write(11, 1), write(20, 3)],
            damaged: 21,
        },
        Case {
            what: "in a pinned leaf",
            homes: vec![
                FileOp::Preallocate(0, 40 * BLOCK, false),
                write(30, 1),
                write(35, 1),
            ],
            pinned: vec![write(10, 1), write(12, 1)],
            plan: vec![write(9, 1), punch(20, 1)],
            damaged: 20,
        },
        Case {
            what: "a truncate of several items",
            homes: vec![write(0, 9), write(4, 1), write(20, 4)],
            pinned: vec![],
            plan: vec![write(1, 1), FileOp::Truncate(3 * BLOCK)],
            damaged: 22,
        },
    ]
}

/// The operations of a case in one plan. Returns the result of the last one and
/// how many device operations it took.
fn last_result(
    b: &mut Bench<'_, '_, '_, '_, Simulator>,
    ops: &[FileOp],
    fail: Option<usize>,
) -> (Result<u64, Failed>, Option<Result<u64, Failed>>, usize) {
    let mut out = None;
    let _: Result<(), _> = b.plan(|files, plan, open| {
        let new = || OpenFile::new(crate::bench::id(2));
        let file = open.entry(2).or_insert_with(new);
        let (last, first) = ops.split_last().unwrap();
        for op in first {
            assert_eq!(
                crate::bench::step(files, plan, file, op, 9),
                Ok(op.length())
            );
        }
        assert!(!files.writer.is_stopped());
        let from = files.device.trace().len();
        if let Some(skip) = fail {
            let fault = Fault::Io(Edge::Before);
            files.device.inject_at(from + skip, fault).unwrap();
        }
        let result = crate::bench::step(files, plan, file, last, 9);
        let took = files.device.trace().len() - from;
        let failed = matches!(
            result,
            Err(FileError::Unread { .. }
                | FileError::Inode(NameError::View(ViewError::Read { .. })))
        );
        let again = failed.then(|| {
            assert!(!files.writer.is_stopped());
            crate::bench::step(files, plan, file, last, 9)
        });
        out = Some((result, again, took));
        Err(FileError::NotRegular)
    });
    out.unwrap()
}

/// A plan rewrites the mapping, and then an operation needs the damaged block.
/// The committed mapping names it, so the group stops. With a sound bitmap the
/// same operations succeed. After each failed read a second try decides.
#[test]
fn damage_is_found_behind_the_changes_of_a_plan() {
    let mut retried = 0;
    for mode in MODES {
        for case in cases() {
            let (image, ctx) = started(700, mode, 1);
            let ((), image) = with(&image, &ctx, mode, |b| {
                for op in &case.homes {
                    b.run(2, op).unwrap();
                }
                b.w.checkpoint();
            });
            let block = state_of(&image, &ctx).files[&2].cells[&case.damaged].physical;
            let bad = clear_bit(&image, &ctx, block);
            let play = |image: &Image, fail| {
                let mut sim = Simulator::reopen(image.clone());
                with_device(&mut sim, &ctx, mode, |b| {
                    for op in &case.pinned {
                        assert_eq!(b.run(2, op).unwrap(), 1);
                    }
                    let result = last_result(b, &case.plan, fail);
                    (result, b.w.writer.is_stopped())
                })
            };
            let ((good, _, _), stopped) = play(&image, None);
            assert!(good.is_ok() && !stopped, "{}: {good:?}", case.what);

            let ((result, _, took), stopped) = play(&bad, None);
            let error = structure(result.unwrap_err());
            assert_eq!(
                error.map(|e| e.field),
                Some(Field::Bits),
                "{}: {result:?}",
                case.what
            );
            assert!(stopped, "{}: {mode:?}", case.what);
            // The search for the owner takes some reads, not the whole file.
            assert!(took <= 12, "{}: {took}", case.what);
            for fail in 0..took {
                let ((first, again, _), stopped) = play(&bad, Some(fail));
                let last = again.unwrap_or(first).unwrap_err();
                assert_eq!(structure(last).unwrap().field, Field::Bits);
                assert!(stopped, "{}: {fail}", case.what);
                retried += 1;
            }
        }
    }
    println!("ATTRIBUTION,cases={},failed reads={retried}", cases().len());
}

/// Change the inode record of file 2.
fn edit_record(image: &Image, ctx: &Context, change: impl FnOnce(&mut [u8])) -> Image {
    let (root, level) = state_of(image, ctx).inode_root;
    assert_eq!(level, 0);
    poke(image, root, |page| {
        let slot = (0..15).map(|i| 64 + 256 * i);
        let at = slot.into_iter().find(|i| page[*i] == 2).unwrap();
        let r = &mut page[at..at + 256];
        change(r);
        let crc = record_crc((&*r).try_into().unwrap());
        r[252..].copy_from_slice(&crc.to_le_bytes());
        seal(page);
    })
}

/// The block count of an inode disagrees with its mapping. In the inode this
/// shows at once, in a tree when the count would fall below zero.
#[test]
fn a_wrong_block_count_stops_the_group() {
    let (image, ctx) = started(300, PLAIN, 1);
    let prepare = |ops: &[FileOp]| {
        with(&image, &ctx, PLAIN, |b| {
            ops.iter().for_each(|op| assert_eq!(b.run(2, op), Ok(1)));
            b.w.checkpoint();
        })
        .1
    };
    let short = |r: &mut [u8]| r[48..56].copy_from_slice(&3u64.to_le_bytes());
    let inline = edit_record(&prepare(&[write(0, 9)]), &ctx, short);
    let many: Vec<_> = (0..9).map(|i| write(2 * i, 1)).collect();
    let tree = edit_record(&prepare(&many), &ctx, short);
    let empty = edit_record(&prepare(&[]), &ctx, short);
    for (image, op) in [
        (&inline, write(20, 1)),
        (&tree, punch(0, 15)),
        (&empty, write(0, 1)),
    ] {
        with(image, &ctx, PLAIN, |b| {
            let error = structure(b.chunk(2, &op).unwrap_err()).unwrap();
            assert_eq!(error.field, Field::Blocks);
            assert!(b.w.writer.is_stopped());
        });
    }
}

/// One wrong byte in a file block. Reads and partial writes of the block fail
/// and name it. Everything else goes on, and a write of the whole block needs
/// none of its old bytes.
#[test]
fn a_damaged_file_block_fails_alone() {
    for mode in [DIGESTS, DATA_CHECK] {
        let (image, ctx) = started(300, mode, 1);
        let ((), image) = with(&image, &ctx, mode, |b| {
            b.run(2, &FileOp::Write(0, bytes(&mut Rng(3), 6 * 4096 + 100)))
                .unwrap();
            b.w.checkpoint();
        });
        let cells = state_of(&image, &ctx).files[&2].cells.clone();
        for bad in [2u64, 6] {
            let physical = cells[&bad].physical;
            let broken = poke(&image, physical, |page| page[77] ^= 4);
            let mut sim = Simulator::reopen(broken);
            with_device(&mut sim, &ctx, mode, |b| {
                let damaged: Failed = FileError::Damaged {
                    inode: 2,
                    logical: bad,
                    physical,
                };
                // The bytes before the block arrive first.
                let good = b.read(2, 5, 30_000).unwrap();
                assert_eq!(good.len() as u64, bad * BLOCK - 5);
                let next = 5 + good.len() as u64;
                assert_eq!(b.read(2, next, 9), Err(damaged));
                assert!(!b.w.writer.is_stopped());
                // The mapping itself is sound.
                let answer = b.map(2, bad * BLOCK, 1, Intent::Read).unwrap();
                assert_eq!(answer.kind, Kind::Data);
                let refused = if bad == 6 {
                    vec![
                        FileOp::Write(bad * BLOCK + 9, vec![1; 50]),
                        FileOp::Truncate(9 * BLOCK),
                        FileOp::Write(8 * BLOCK, vec![1]),
                        FileOp::Preallocate(8 * BLOCK, 1, false),
                    ]
                } else {
                    vec![
                        FileOp::Write(bad * BLOCK + 9, vec![1; 50]),
                        FileOp::Punch(bad * BLOCK, 100),
                        FileOp::Zero(bad * BLOCK + 1, 100, true),
                    ]
                };
                for op in &refused {
                    assert_eq!(b.chunk(2, op), Err(damaged), "{op:?}");
                    assert_eq!(b.w.last.images, 0, "{op:?}");
                    assert!(!b.w.writer.is_stopped());
                }
                // Up to the end of the file, for the last block.
                let whole = FileOp::Write(bad * BLOCK, vec![9; 4096]);
                b.chunk(2, &whole).unwrap();
                assert_eq!(b.read(2, bad * BLOCK, 4096).unwrap(), vec![9; 4096]);
                b.w.state();
            });
        }
    }
}

/// A file block that the device cannot read. The error names the block, a second
/// try succeeds, and the group goes on.
#[test]
fn an_unreadable_file_block_fails_alone() {
    for mode in MODES {
        let (image, ctx) = started(300, mode, 1);
        let ((), image) = with(&image, &ctx, mode, |b| {
            b.run(2, &write(0, 3)).unwrap();
            b.w.checkpoint();
        });
        let physical = state_of(&image, &ctx).files[&2].cells[&1].physical;
        for op in [None, Some(FileOp::Write(BLOCK + 1, vec![3]))] {
            let play = |fault: Option<usize>| {
                let mut sim = Simulator::reopen(image.clone());
                if let Some(at) = fault {
                    sim.inject_at(at, Fault::Io(Edge::Before)).unwrap();
                }
                with_device(&mut sim, &ctx, mode, |b| {
                    let go = |b: &mut Bench<'_, '_, '_, '_, Simulator>| match &op {
                        None => b.read(2, BLOCK, 10).map(|r| r.len() as u64),
                        Some(op) => b.chunk(2, op),
                    };
                    let result = go(b);
                    assert!(!b.w.writer.is_stopped());
                    let reads = b.w.device.trace().iter();
                    let at = reads
                        .clone()
                        .position(|o| *o == Operation::Read(physical))
                        .unwrap();
                    if fault.is_some() {
                        assert!(go(b).is_ok());
                        b.w.state();
                    }
                    (result, at)
                })
            };
            let (result, at) = play(None);
            assert!(result.is_ok());
            let unread = FileError::Unread {
                inode: 2,
                logical: 1,
                physical,
                error: SimError::InjectedIo,
            };
            assert_eq!(play(Some(at)).0, Err(unread));
        }
    }
}

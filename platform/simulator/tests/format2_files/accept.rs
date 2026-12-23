// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The primary acceptance tests A to E of AFS-META2c.3.

use crate::{
    bench::{JUNK, MODES, PLAIN, started, step, survives, with},
    generated::bytes,
    graft::{Shape, graft, stacked},
    model::{BLOCK, FileOp},
    rig::{Heap, Rng},
};
use astrafs_core::format2::{
    alloc::Plan,
    inode::MAX_SIZE,
    query::{FileError, Intent, Kind},
};

fn pattern(seed: u64, blocks: u64) -> Vec<u8> {
    bytes(&mut Rng(seed), (blocks * BLOCK) as usize)
}

/// Logical block, length and state of each item.
type Layout = Vec<(u64, u32, bool)>;

/// A. One item of nine blocks fills the inode. Overwriting its middle block
/// gives three items, which need a tree. Later changes bring the mapping back
/// into the inode. Without digests one item could be longer, but three need a
/// tree as well.
#[test]
fn a_inline_to_tree_by_copy_on_write() {
    for mode in MODES {
        let (image, ctx) = started(300, mode, 1);
        let empty = crate::world::state_of(&image, &ctx).used;
        let layout = |state: &crate::world::State| -> Layout {
            let items = state.files[&2].items.iter();
            items.map(|i| (i.0, i.2, i.3)).collect()
        };
        let ((first, second), image) = with(&image, &ctx, mode, |b| {
            assert_eq!(b.checked(2, &FileOp::Write(0, pattern(1, 9))), 1);
            let first = b.w.state();
            assert_eq!(layout(&first), [(0, 9, true)]);
            assert_eq!(first.files[&2].tree_blocks, 0);
            assert_eq!(first.inodes[&2].blocks, 9);
            assert_eq!(b.last.data, 9);
            b.w.checkpoint();

            assert_eq!(b.checked(2, &FileOp::Write(4 * BLOCK, pattern(2, 1))), 1);
            let second = b.w.state();
            (first, second)
        });
        assert_eq!(layout(&second), [(0, 4, true), (4, 1, true), (5, 4, true)]);
        let (old, new) = (&first.files[&2], &second.files[&2]);
        assert_eq!((new.tree_blocks, new.leaves), (1, 1));
        assert_eq!(second.inodes[&2].blocks, 10);
        let sequence = new.cells[&4].allocated;
        for (at, cell) in &new.cells {
            if *at == 4 {
                assert_eq!((cell.allocated, cell.written), (sequence, sequence));
                assert!(sequence > old.cells[at].allocated);
                assert_ne!(cell.physical, old.cells[at].physical);
            } else {
                assert_eq!(cell, &old.cells[at]);
            }
        }
        // One data block and the leaf are new, one data block is free.
        assert_eq!(second.used.len(), first.used.len() + 1);
        assert!(!second.used.contains(&old.cells[&4].physical));

        // No checkpoint has happened: the bytes alone give the new state.
        let image = survives(&image, &ctx, &second);
        // The same after a checkpoint, then back into the inode in three ways.
        let ways = [
            vec![FileOp::Write(0, pattern(3, 9))],
            vec![FileOp::Punch(0, 5 * BLOCK)],
            vec![FileOp::Truncate(3 * BLOCK + 17)],
        ];
        for way in ways {
            let (state, image) = with(&image, &ctx, mode, |b| {
                b.learn(2);
                b.w.checkpoint();
                assert!(b.w.state() == second);
                for op in &way {
                    b.checked(2, op);
                }
                b.w.state()
            });
            assert_eq!(state.files[&2].tree_blocks, 0, "{way:?}");
            assert_eq!(state.files[&2].items.len(), 1);
            let image = survives(&image, &ctx, &state);
            // And empty in the end.
            let (state, image) = with(&image, &ctx, mode, |b| {
                b.learn(2);
                b.checked(2, &FileOp::Truncate(0));
                b.w.state()
            });
            assert_eq!(state.inodes[&2].blocks, 0);
            assert_eq!(state.used, empty);
            survives(&image, &ctx, &state);
        }
    }
}

/// B. Allocated blocks over old bytes read as zeros without a device read. A
/// write into the middle keeps the blocks where they are.
#[test]
fn b_unwritten_conversion() {
    for mode in MODES {
        let (image, ctx) = started(300, mode, 1);
        let (state, image) = with(&image, &ctx, mode, |b| {
            b.checked(2, &FileOp::Preallocate(0, 40 * BLOCK, false));
            let before = b.w.state();
            let file = &before.files[&2];
            assert_eq!(file.items.len(), 1);
            for cell in file.cells.values() {
                let mut page = [0; 4096];
                use astrafs_core::ReadBlocks;
                b.w.device.read(cell.physical, &mut page).unwrap();
                assert_eq!(page, [JUNK; 4096]);
            }
            let zeros = b.read(2, 0, 40 * 4096).unwrap();
            assert!(zeros.len() == 40 * 4096 && zeros.iter().all(|b| *b == 0));
            assert_eq!(b.w.last.walks.data_reads, 0);

            // From inside block 10 to inside block 12.
            let op = FileOp::Write(10 * BLOCK + 100, bytes(&mut Rng(5), 9000));
            b.checked(2, &op);
            let after = b.w.state();
            assert_eq!(b.w.last.walks.data_reads, 0);
            let sequence = after.files[&2].cells[&10].written;
            for (at, cell) in &after.files[&2].cells {
                let old = &file.cells[at];
                assert_eq!(cell.physical, old.physical);
                assert_eq!(cell.allocated, old.allocated);
                let expected = if (10..13).contains(at) { sequence } else { 0 };
                assert_eq!(cell.written, expected);
            }
            assert!(sequence > file.cells[&10].allocated);
            assert_eq!(before.used.len() + 1, after.used.len(), "the new leaf");
            // Only the three written blocks are read.
            b.read(2, 0, 40 * 4096).unwrap();
            assert_eq!(b.w.last.walks.data_reads, 3);
            after
        });
        survives(&image, &ctx, &state);
    }
}

/// C. One write over written blocks, holes and unwritten blocks happens in one
/// transaction and treats each portion by its state.
#[test]
fn c_mixed_range() {
    for mode in MODES {
        let (image, ctx) = started(400, mode, 1);
        let (state, image) = with(&image, &ctx, mode, |b| {
            b.checked(2, &FileOp::Write(0, pattern(1, 10)));
            b.checked(2, &FileOp::Preallocate(16 * BLOCK, 10 * BLOCK, false));
            b.checked(2, &FileOp::Write(30 * BLOCK, pattern(2, 4)));
            let before = b.w.state();
            let op = FileOp::Write(3 * BLOCK + 7, bytes(&mut Rng(3), 29 * 4096));
            assert_eq!(b.checked(2, &op), 1);
            assert!(b.last.images <= 98 && b.last.data == 30, "{:?}", b.last);
            let after = b.w.state();
            let sequence = after.files[&2].cells[&3].written;
            let (old, new) = (&before.files[&2].cells, &after.files[&2].cells);
            for at in 3..33 {
                assert_eq!(new[&at].written, sequence);
                match old.get(&at) {
                    // The hole.
                    None => assert_eq!(new[&at].allocated, sequence),
                    // Unwritten.
                    Some(cell) if cell.written == 0 => {
                        assert_eq!(new[&at].physical, cell.physical);
                        assert_eq!(new[&at].allocated, cell.allocated);
                    }
                    // Written.
                    Some(cell) => {
                        assert_ne!(new[&at].physical, cell.physical);
                        assert_eq!(new[&at].allocated, sequence);
                        assert!(!after.used.contains(&cell.physical));
                    }
                }
            }
            for at in [0, 1, 2, 33] {
                assert_eq!(new[&at], old[&at]);
            }
            after
        });
        survives(&image, &ctx, &state);
    }
}

/// D. Offsets past 4 GiB and up to the largest file size, with buffers of some
/// blocks. Holds on 32-bit targets as well.
#[test]
fn d_sparse_large_file() {
    const FAR: u64 = 5 * (1 << 30) + 123;
    for mode in MODES {
        let (image, ctx) = started(300, mode, 1);
        let (state, image) = with(&image, &ctx, mode, |b| {
            let mut rng = Rng(9);
            b.checked(2, &FileOp::Write(77, bytes(&mut rng, 5000)));
            b.checked(2, &FileOp::Write(FAR, bytes(&mut rng, 9000)));
            for around in [
                (1u64 << 32) - 2000,
                (1 << 31) - 1,
                4096,
                FAR - 5000,
                FAR + 8990,
            ] {
                let read = b.read(2, around, 20_000).unwrap();
                assert!(read == b.models[&2].bytes(around, 20_000), "{around}");
            }
            // The hole costs no read of a file block.
            assert!(b.read(2, 1 << 32, 100_000).unwrap().iter().all(|b| *b == 0));
            assert_eq!(b.w.last.walks.data_reads, 0);

            // Shrink into the last block and into the far hole, then grow.
            for size in [
                FAR + 4000,
                FAR + 9500,
                (1 << 32) + 5,
                FAR + 20_000,
                3000,
                FAR,
            ] {
                b.checked(2, &FileOp::Truncate(size));
                let from = size.min(FAR).saturating_sub(3000);
                let read = b.read(2, from, 30_000).unwrap();
                assert!(read == b.models[&2].bytes(from, 30_000), "{size}");
            }
            // The last byte that a file can have.
            b.checked(2, &FileOp::Write(MAX_SIZE - 1, vec![5]));
            assert_eq!(b.w.state().inodes[&2].size, MAX_SIZE);
            assert_eq!(b.read(2, MAX_SIZE - 3, 100).unwrap(), [0, 0, 5]);
            // A write across the limit is cut, one at the limit refused.
            let before = b.w.state();
            assert_eq!(b.chunk(2, &FileOp::Write(MAX_SIZE - 2, vec![6; 50])), Ok(2));
            b.check(&before);
            assert_eq!(b.read(2, MAX_SIZE - 3, 100).unwrap(), [0, 6, 6]);
            let refused = [
                (FileOp::Write(MAX_SIZE, vec![1]), FileError::TooLarge),
                (FileOp::Write(u64::MAX, vec![1]), FileError::TooLarge),
                (FileOp::Preallocate(MAX_SIZE, 1, true), FileError::TooLarge),
                (FileOp::Preallocate(1, u64::MAX, true), FileError::TooLarge),
                (FileOp::Zero(u64::MAX, 1, false), FileError::Range),
                (FileOp::Zero(5, 0, false), FileError::Range),
                (FileOp::Punch(9, MAX_SIZE), FileError::TooLarge),
                (FileOp::Punch(0, 0), FileError::Range),
                (FileOp::Truncate(MAX_SIZE + 1), FileError::TooLarge),
            ];
            let before = b.w.state();
            for (op, error) in refused {
                assert_eq!(b.chunk(2, &op), Err(error), "{op:?}");
            }
            assert_eq!(b.read(2, u64::MAX, 5).unwrap(), []);
            assert_eq!(
                b.map(2, MAX_SIZE + 1, 1, Intent::Read),
                Err(FileError::Range)
            );
            assert_eq!(b.map(2, 0, 0, Intent::Read), Err(FileError::Range));
            assert!(b.w.state() == before);
            // Preallocate at the very end, then drop everything.
            b.checked(2, &FileOp::Preallocate(MAX_SIZE - 5000, 5000, true));
            b.checked(2, &FileOp::Punch(FAR, MAX_SIZE - FAR));
            b.checked(2, &FileOp::Truncate(1));
            b.w.state()
        });
        assert_eq!(state.files[&2].cells.len(), 1);
        survives(&image, &ctx, &state);
    }
}

/// E. Contiguous blocks whose neighbors differ in their data generation: no two
/// items merge on disk, and an answer spans items and leaves up to the limit.
#[test]
fn e_query_merges_across_items_and_leaves() {
    const BLOCKS: u64 = 3000;
    for mode in MODES {
        let (image, ctx) = started(4200, mode, 1);
        let ((), image) = with(&image, &ctx, mode, |b| {
            b.run(2, &FileOp::Preallocate(0, BLOCKS * BLOCK, false))
                .unwrap();
            for odd in 0..2 {
                let all: Vec<_> = (0..BLOCKS / 2)
                    .map(|i| FileOp::Write((2 * i + odd) * BLOCK, vec![i as u8; 4096]))
                    .collect();
                all.chunks(100).for_each(|ops| b.batch(2, ops));
            }
            let state = b.w.state();
            b.models.get_mut(&2).unwrap().check(
                &state.inodes[&2],
                &state.files[&2],
                &Default::default(),
            );
            let file = &state.files[&2];
            assert_eq!(file.items.len() as u64, BLOCKS);
            assert!(file.leaves > 34, "{}", file.leaves);
            let run = file.items.iter().zip(&file.items[1..]);
            let (straight, same) = run.fold((0, 0), |(a, b), (x, y)| {
                (a + u32::from(x.1 + 1 == y.1), b + u32::from(x.5 == y.5))
            });
            assert_eq!((straight, same), (BLOCKS as u32 - 1, 0));

            // Follow the answers. Each one but the last visits 17 leaves.
            let depth = file.tree_blocks - file.leaves;
            let mut offset = 0;
            let mut leaf = 0;
            let mut answers = 0;
            while offset < BLOCKS * BLOCK {
                let answer = b.map(2, offset, 1, Intent::Read).unwrap();
                let visits = b.w.last.walks.visits;
                b.models[&2].check_answer(offset, BLOCKS * BLOCK, &answer, false);
                assert_eq!((answer.kind, answer.offset), (Kind::Data, offset));
                let end = file.leaf_ends.get(leaf + 16).unwrap_or(&BLOCKS);
                assert_eq!(answer.offset + answer.length, end * BLOCK);
                // The inode, and at most the upper blocks of the tree twice.
                assert!(visits <= 17 + 2 * depth + 2, "{visits} blocks");
                offset += answer.length;
                leaf += 17;
                answers += 1;
            }
            println!(
                "QUERY,{mode:?},items={BLOCKS},leaves={},answers={answers}",
                file.leaves
            );
            assert_eq!(answers, file.leaves.div_ceil(17));

            // From the middle of a leaf, too.
            for offset in [5000, 77 * BLOCK, 1234 * BLOCK + 1] {
                let answer = b.map(2, offset, 1, Intent::Report).unwrap();
                b.models[&2].check_answer(offset, MAX_SIZE, &answer, false);
                let first = file.leaf_ends.partition_point(|e| *e <= offset / BLOCK);
                let end = file.leaf_ends.get(first + 16).unwrap_or(&BLOCKS);
                assert_eq!(answer.offset + answer.length, end * BLOCK);
            }

            // A change makes the old answers invalid, one of another file not.
            let kept = b.map(2, 0, 1, Intent::Read).unwrap();
            assert!(b.open[&2].is_current(&kept, None));
            b.chunk(2, &FileOp::Write(9, vec![1])).unwrap();
            assert!(!b.open[&2].is_current(&kept, None));
            // The block has moved, so the range is cut in two.
            let answer = b.map(2, 0, 1, Intent::Read).unwrap();
            assert_eq!(answer.length, BLOCK);
            let answer = b.map(2, BLOCK, 1, Intent::Read).unwrap();
            assert_eq!(answer.offset, BLOCK);
        });
        drop(image);
    }
}

/// Items that are contiguous in both spaces stop at a change of the state, a
/// physical gap, and the size for a read.
#[test]
fn e_query_stops_at_each_border() {
    let (image, ctx) = started(600, PLAIN, 1);
    let p = ctx.group.data_start() + 50;
    let shape = Shape::Leaf(
        0,
        vec![
            (0, p, 4, true),
            (4, p + 4, 4, false),
            (8, p + 8, 4, false),
            (12, p + 20, 4, false),
            (16, p + 24, 4, true),
            (30, p + 28, 4, true),
            (34, p + 32, 4, true),
        ],
    );
    let image = graft(&image, &ctx, 2, 36 * BLOCK - 5, &shape, ctx.group.end() - 1);
    with(&image, &ctx, PLAIN, |b| {
        b.learn(2);
        b.check_answers(2, true);
        let mut seen = Vec::new();
        let mut at = 0;
        loop {
            let a = b.map(2, at, 1, Intent::Read).unwrap();
            if a.kind == Kind::Eof {
                break;
            }
            seen.push((a.kind, a.offset / BLOCK, a.length));
            at = a.offset + a.length;
        }
        assert_eq!(
            seen,
            [
                (Kind::Data, 0, 4 * BLOCK),
                (Kind::Unwritten, 4, 8 * BLOCK),
                (Kind::Unwritten, 12, 4 * BLOCK),
                (Kind::Data, 16, 4 * BLOCK),
                (Kind::Hole, 20, 10 * BLOCK),
                (Kind::Data, 30, 6 * BLOCK - 5),
            ]
        );
    });
}

/// Separators below the first keys at several levels in a row. A block in such a
/// gap can belong to an item that starts leaves before.
#[test]
fn e_query_through_nested_gaps() {
    for mode in MODES {
        let (image, ctx) = started(900, mode, 1);
        let p = ctx.group.data_start() + 50;
        // The item at 90 passes the separators 100 of three levels.
        let left = Shape::Node(
            0,
            vec![Shape::Node(
                0,
                vec![
                    Shape::Leaf(0, vec![(10, p, 5, true)]),
                    Shape::Leaf(60, vec![(70, p + 5, 3, false), (90, p + 40, 30, true)]),
                ],
            )],
        );
        let right = Shape::Node(
            100,
            vec![
                Shape::Node(100, vec![Shape::Leaf(100, vec![(120, p + 70, 9, true)])]),
                Shape::Node(
                    140,
                    vec![
                        Shape::Leaf(150, vec![(200, p + 100, 9, false)]),
                        Shape::Leaf(260, vec![(300, p + 109, 9, false)]),
                    ],
                ),
            ],
        );
        let shape = Shape::Node(0, vec![left, right]);
        let top = ctx.group.end() - 1;
        let image = graft(&image, &ctx, 2, 305 * BLOCK, &shape, top);
        let (state, image) = with(&image, &ctx, mode, |b| {
            b.learn(2);
            b.check_answers(2, true);
            for at in [
                0, 12, 50, 73, 99, 100, 105, 119, 120, 128, 129, 145, 205, 250, 299,
            ] {
                let answer = b.map(2, at * BLOCK, 1, Intent::Report).unwrap();
                b.models[&2].check_answer(at * BLOCK, MAX_SIZE, &answer, true);
                let read = b.read(2, at * BLOCK + 9, 10_000).unwrap();
                assert!(read == b.models[&2].bytes(at * BLOCK + 9, 10_000));
            }
            // Write into every kind of place, with a full check each time.
            let mut rng = Rng(77);
            for at in [105, 95, 119, 60, 100, 250, 149, 205, 300, 0] {
                let op = FileOp::Write(at * BLOCK + 11, bytes(&mut rng, 6000));
                b.checked(2, &op);
            }
            b.checked(2, &FileOp::Punch(80 * BLOCK, 60 * BLOCK));
            b.w.state()
        });
        survives(&image, &ctx, &state);
    }
}

/// The same limit for an answer that begins at an item of an earlier leaf, and
/// for a hole that no leaf of the walk ends.
#[test]
fn e_query_limit_with_planted_leaves() {
    let (image, ctx) = started(1500, PLAIN, 1);
    let p = ctx.group.data_start() + 50;
    // 40 leaves of two items, contiguous in both spaces throughout. The first
    // item of each leaf starts one block after the separator, which the item
    // before covers.
    let leaves: Vec<_> = (0..40)
        .map(|i| {
            let at = 10 * i;
            let first = if i == 0 {
                (0, p, 5, true)
            } else {
                (at + 1, p + at + 1, 4, true)
            };
            Shape::Leaf(at, vec![first, (at + 5, p + at + 5, 6, true)])
        })
        .collect();
    let shape = stacked(leaves, 7);
    let image = graft(&image, &ctx, 2, 401 * BLOCK, &shape, ctx.group.end() - 1);
    with(&image, &ctx, PLAIN, |b| {
        b.learn(2);
        b.check_answers(2, false);
        // Block 200 belongs into leaf 20 and lies in an item of leaf 19.
        let answer = b.map(2, 200 * BLOCK, 1, Intent::Read).unwrap();
        assert!(answer.offset <= 200 * BLOCK);
        let end = (answer.offset + answer.length) / BLOCK;
        // The walk has seen leaf 20 before it went back, and that counts.
        assert_eq!(end, 10 * (19 + 16) + 1);
        assert!(b.w.last.walks.visits <= 17 + 12, "{:?}", b.w.last.walks);
        let mut at = 0;
        let mut answers = 0;
        while at < 401 * BLOCK {
            let answer = b.map(2, at, 1, Intent::Read).unwrap();
            assert!(answer.offset <= at);
            at = answer.offset + answer.length;
            answers += 1;
        }
        assert_eq!((at, answers), (401 * BLOCK, 3));
    });
}

/// While a plan has changed a file, the committed state and the plan give
/// different answers under the same sequence. Each is current in its own view
/// only, and neither after the plan, whether it is committed or dropped.
#[test]
fn answers_belong_to_their_view() {
    for mode in MODES {
        for commit in [true, false] {
            let (image, ctx) = started(300, mode, 1);
            with(&image, &ctx, mode, |b| {
                b.run(2, &FileOp::Write(0, pattern(1, 4))).unwrap();
                let before = b.map(2, 0, 1, Intent::Report).unwrap();
                let mut kept = Vec::new();
                let result = b.plan(|files, plan, open| {
                    let id = Some(plan.id());
                    let file = open.get_mut(&2).unwrap();
                    // Before the change both views agree on the mapping.
                    let own = files.map(Some(&*plan), file, 0, 1, Intent::Report)?;
                    assert_eq!((own.kind, own.physical), (before.kind, before.physical));
                    assert!(file.is_current(&before, None) && file.is_current(&own, id));
                    assert!(!file.is_current(&before, id) && !file.is_current(&own, None));

                    step(files, plan, file, &FileOp::Punch(0, 2 * BLOCK), 7)?;
                    assert!(!file.is_current(&own, id) && !file.is_current(&before, None));
                    let own = files.map(Some(&*plan), file, 0, 1, Intent::Report)?;
                    let old = files.map(None::<&Plan<'_, Heap>>, file, 0, 1, Intent::Report)?;
                    assert_eq!((own.kind, old.kind), (Kind::Hole, Kind::Data));
                    assert_eq!(own.sequence, old.sequence);
                    assert!(file.is_current(&own, id) && file.is_current(&old, None));
                    assert!(!file.is_current(&own, None) && !file.is_current(&old, id));
                    kept = vec![(own, id), (old, None)];
                    if commit {
                        Ok(())
                    } else {
                        Err(FileError::NotRegular)
                    }
                });
                assert_eq!(result.is_ok(), commit);
                for (answer, view) in kept {
                    assert!(!b.open[&2].is_current(&answer, view));
                }
                let now = b.map(2, 0, 1, Intent::Report).unwrap();
                let kind = if commit { Kind::Hole } else { Kind::Data };
                assert_eq!(now.kind, kind);
            });
        }
    }
}

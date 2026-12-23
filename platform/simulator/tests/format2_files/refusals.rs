// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Every way in which a file operation is refused: nothing has changed then,
//! and the same operation succeeds once the reason is gone.

use crate::{
    bench::{Bench, DATA_CHECK, MODES, PLAIN, clean, id, name_in, started, step, with},
    desk::Sheets,
    generated::bytes,
    graft::{Shape, graft, stacked},
    model::{BLOCK, FileOp},
    rig::{Heap, Rng},
    world::{Op, at},
};
use astrafs_core::format2::{
    alloc::{Need, PlanError},
    files::{CHUNK_LEAVES, Files},
    inode::Timestamp,
    journal::storage::Resource,
    names::{InodeId, NameError},
    query::{FileData, FileError, OpenFile},
};
use astrafs_simulator::{SimError, Simulator};

type Failed = FileError<SimError>;
type B<'b, 'w, 'a, 'l> = Bench<'b, 'w, 'a, 'l, Simulator>;

fn write(at: u64, blocks: usize) -> FileOp {
    FileOp::Write(at * BLOCK, bytes(&mut Rng(at + 1), blocks * 4096))
}

const fn plan_error(e: Failed) -> Option<PlanError<SimError>> {
    match e {
        FileError::Inode(NameError::Plan(e)) => Some(e),
        _ => None,
    }
}

/// `op` is refused inside a plan that has done `first` before. The plan keeps
/// that and nothing else.
fn refused(b: &mut B<'_, '_, '_, '_>, first: Option<&FileOp>, op: &FileOp) -> Failed {
    let before = b.w.state();
    let mut seen = None;
    let sequence = b
        .plan(|files, plan, open| {
            let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
            if let Some(first) = first {
                step(files, plan, file, first, 7)?;
            }
            let images = plan.images();
            let cookie = file.sequence();
            let runs = files.data.len();
            seen = Some(step(files, plan, file, op, 7).unwrap_err());
            assert_eq!(plan.images(), images);
            assert_eq!(file.sequence(), cookie, "the mapping has not changed");
            assert_eq!(files.data.len(), runs);
            Ok(plan.sequence())
        })
        .unwrap();
    let model = b.models.entry(2).or_default();
    if let Some(first) = first {
        model.apply(first, first.length(), sequence);
    }
    b.check(&before);
    seen.unwrap()
}

/// Each bounded table of the caller, one too short.
#[test]
fn short_tables() {
    for mode in MODES {
        let (image, ctx) = started(700, mode, 1);
        let ((), image) = with(&image, &ctx, mode, |b| {
            b.run(2, &write(0, 9)).unwrap();
            b.run(2, &FileOp::Preallocate(20 * BLOCK, 10 * BLOCK, false))
                .unwrap();
            b.w.checkpoint();
        });
        let first = write(90, 1);
        let try_after = |first, op: &FileOp, change: &dyn Fn(&mut B<'_, '_, '_, '_>)| {
            with(&image, &ctx, mode, |b| {
                b.learn(2);
                change(b);
                let error = refused(b, first, op);
                // With enough memory it goes through.
                b.w.sheets = Sheets::new(250, 128);
                b.table = vec![(0, 0); 512];
                b.heap.cap = None;
                b.checked(2, op);
                plan_error(error).unwrap()
            })
            .0
        };
        let try_with =
            |op: &FileOp, change: &dyn Fn(&mut B<'_, '_, '_, '_>)| try_after(None, op, change);
        let resource = |e| match e {
            PlanError::Resource(r) => r.resource,
            other => panic!("{other:?}"),
        };
        // One data block is all that the first write leaves. A chunk promises 98
        // images, whatever it needs.
        let error = try_after(Some(&first), &write(3, 1), &|b| b.table.truncate(1));
        assert_eq!(resource(error), Resource::Pages);
        let error = try_after(Some(&first), &write(3, 1), &|b| {
            b.w.sheets.homes.truncate(100)
        });
        assert!(
            matches!(error, PlanError::Images { .. } | PlanError::Resource(_)),
            "{error:?}"
        );
        let error = try_after(Some(&first), &write(3, 1), &|b| b.heap.cap = Some(1));
        assert_eq!(resource(error), Resource::Pages);
        // Releases, conversions.
        let error = try_with(&write(3, 1), &|b| b.w.sheets.freed.clear());
        assert_eq!(resource(error), Resource::Records);
        // The old block, and the only leaf if there is one: the change could
        // have brought the mapping back into the inode.
        with(&image, &ctx, mode, |b| {
            b.learn(2);
            let leaf = b.w.state().files[&2].tree_blocks as usize;
            b.w.sheets.freed.truncate(1 + leaf);
            assert_eq!(b.checked(2, &write(3, 1)), 1);
        });
        let error = try_with(&write(22, 1), &|b| b.w.sheets.converted.clear());
        assert_eq!(resource(error), Resource::Records);
    }
}

/// A small data table shortens the chunks and does not stop the write.
#[test]
fn few_pages_make_short_chunks() {
    for mode in MODES {
        let (image, ctx) = started(300, mode, 1);
        with(&image, &ctx, mode, |b| {
            b.table = vec![(0, 0); 3];
            assert_eq!(b.checked(2, &write(0, 10)), 4);
            assert_eq!(b.checked(2, &write(0, 10)), 4);
        });
    }
}

/// The data-check order commits at most 256 blocks in one transaction.
#[test]
fn data_check_chunks_end_after_256_blocks() {
    let (image, ctx) = started(1500, DATA_CHECK, 1);
    with(&image, &ctx, DATA_CHECK, |b| {
        assert_eq!(b.checked(2, &write(0, 600)), 3);
        assert_eq!(b.most.data, 256);
        // Two files share the limit.
        let error = b.plan(|files, plan, open| {
            let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
            assert_eq!(step(files, plan, file, &write(0, 300), 5)?, 256 * BLOCK);
            step(files, plan, file, &write(300, 1), 5)
        });
        assert!(matches!(
            plan_error(error.unwrap_err()),
            Some(PlanError::Resource(r)) if r.limit == 256
        ));
    });
}

/// Inodes that are not live regular files of this group, and a bad time.
#[test]
fn wrong_inodes_and_times() {
    let (image, ctx) = started(300, PLAIN, 1);
    with(&image, &ctx, PLAIN, |b| {
        let before = b.w.state();
        let mut ask = |inode: InodeId, time: Timestamp| {
            b.plan(|files, plan, _| {
                let mut file = OpenFile::new(inode);
                let result = files.write(plan, &mut file, 0, &[1], time);
                assert_eq!(plan.images(), 0);
                result
            })
            .unwrap_err()
        };
        let far = InodeId {
            group: 2,
            number: 2,
        };
        assert_eq!(ask(far, at(1)), NameError::CrossGroup.into());
        assert_eq!(ask(id(1), at(1)), NameError::IsDirectory.into());
        assert_eq!(ask(id(3), at(1)), NameError::NotFound.into());
        let late = Timestamp {
            seconds: 0,
            nanoseconds: 1_000_000_000,
        };
        assert_eq!(ask(id(2), late), NameError::Attributes.into());
        assert!(b.w.state() == before);
    });
}

/// Two plans are open. They take different blocks. After the first commit the
/// second one is of no use, neither for an operation nor for a commit.
#[test]
fn competing_plans() {
    for mode in MODES {
        let (image, ctx) = started(300, mode, 2);
        with(&image, &ctx, mode, |b| {
            let before = b.w.state();
            let w = &mut *b.w;
            let mut sheets = [Sheets::new(250, 64), Sheets::new(250, 64)];
            let [one, two] = &mut sheets;
            let need = Need::default();
            let mut first = w
                .ledger
                .begin(w.device, w.writer, one.storage(), &need)
                .unwrap();
            let mut second = w
                .ledger
                .begin(w.device, w.writer, two.storage(), &need)
                .unwrap();
            let mut heaps = [Heap::default(), Heap::default()];
            let mut tables = [[(0, 0); 64], [(0, 0); 64]];
            let [h1, h2] = &mut heaps;
            let [t1, t2] = &mut tables;
            let mut data = [FileData::new(h1, t1), FileData::new(h2, t2)];
            let mut files = [OpenFile::new(id(2)), OpenFile::new(id(3))];
            let ops = [write(0, 5), write(3, 6)];
            let mut taken = Vec::new();
            for (n, plan) in [&mut first, &mut second].into_iter().enumerate() {
                let mut tools = Files {
                    device: &mut *w.device,
                    writer: &*w.writer,
                    ledger: &mut *w.ledger,
                    work: &mut b.work,
                    data: &mut data[n],
                    order: mode.order,
                    counts: Default::default(),
                };
                let done = step(&mut tools, plan, &mut files[n], &ops[n], 5).unwrap();
                assert_eq!(done, ops[n].length());
                taken.extend(data[n].blocks().map(|d| d.0));
            }
            taken.sort_unstable();
            taken.dedup();
            assert_eq!(taken.len(), 11, "both plans have one block");
            let sequence = first.sequence();
            let blocks: Vec<_> = data[0].blocks().collect();
            w.ledger
                .commit(w.device, w.writer, &mut first, &blocks, mode.order)
                .unwrap();
            drop(blocks);
            let mut tools = Files {
                device: &mut *w.device,
                writer: &*w.writer,
                ledger: &mut *w.ledger,
                work: &mut b.work,
                data: &mut data[1],
                order: mode.order,
                counts: Default::default(),
            };
            let stale = step(&mut tools, &mut second, &mut files[1], &write(20, 1), 6);
            assert_eq!(stale, Err(PlanError::Stale.into()));
            let blocks: Vec<_> = data[1].blocks().collect();
            let late = w
                .ledger
                .commit(w.device, w.writer, &mut second, &blocks, mode.order);
            assert_eq!(late, Err(PlanError::Stale));
            w.ledger.abort(first);
            w.ledger.abort(second);
            b.models
                .entry(2)
                .or_default()
                .apply(&ops[0], 5 * BLOCK, sequence);
            b.models.entry(3).or_default();
            let before = b.check(&before);
            b.chunk(3, &ops[1]).unwrap();
            b.check(&before);
        });
    }
}

/// The commit takes exactly the blocks that the mappings name as new.
#[test]
fn the_data_set_must_match() {
    for mode in MODES {
        let (image, ctx) = started(300, mode, 1);
        with(&image, &ctx, mode, |b| {
            b.checked(2, &FileOp::Preallocate(0, 9 * BLOCK, false));
            b.checked(2, &write(20, 2));
            let before = b.w.state();
            let old = before.files[&2].cells[&20].physical;
            let reserved = before.files[&2].cells[&0].physical;
            // Without one block, with one more, with a written or an untouched
            // unwritten block of the file.
            for change in 0..4 {
                let w = &mut *b.w;
                let mut plan = w
                    .ledger
                    .begin(w.device, w.writer, w.sheets.storage(), &Need::default())
                    .unwrap();
                let mut data = FileData::new(&mut b.heap, &mut b.table);
                let mut tools = Files {
                    device: &mut *w.device,
                    writer: &*w.writer,
                    ledger: &mut *w.ledger,
                    work: &mut b.work,
                    data: &mut data,
                    order: mode.order,
                    counts: Default::default(),
                };
                let mut file = OpenFile::new(id(2));
                step(&mut tools, &mut plan, &mut file, &write(3, 2), 5).unwrap();
                step(&mut tools, &mut plan, &mut file, &write(12, 2), 5).unwrap();
                let page = [3; 4096];
                let mut blocks: Vec<_> = data.blocks().collect();
                assert_eq!(blocks.len(), 4);
                match change {
                    0 => drop(blocks.pop()),
                    1 => blocks.push((ctx.group.end() - 1, &page)),
                    2 => blocks.push((old, &page)),
                    _ => blocks.push((reserved, &page)),
                }
                blocks.sort_unstable_by_key(|d| d.0);
                let result = w
                    .ledger
                    .commit(w.device, w.writer, &mut plan, &blocks, mode.order);
                assert!(result.is_err(), "{change}");
                w.ledger.abort(plan);
                assert!(!b.w.writer.is_stopped());
                assert!(b.w.state() == before);
            }
            b.checked(2, &write(3, 2));
        });
    }
}

/// Writes, overwrites, zeros and holes over the same blocks inside one plan. The
/// last one counts, and every block that no item names is free again.
#[test]
fn repeated_changes_in_one_plan() {
    let reserve = |a: u64, n: u64| FileOp::Preallocate(a * BLOCK, n * BLOCK, false);
    let zero = |a: u64, n: u64| FileOp::Zero(a * BLOCK, n * BLOCK, false);
    let punch = |a: u64, n: u64| FileOp::Punch(a * BLOCK, n * BLOCK);
    let plans = [
        vec![
            write(0, 6),
            write(2, 3),
            FileOp::Write(3 * BLOCK + 5, vec![1; 9]),
        ],
        vec![write(0, 6), punch(1, 3), write(2, 1)],
        vec![write(0, 6), zero(1, 3), write(2, 1), zero(0, 9)],
        vec![reserve(0, 9), write(3, 2), punch(0, 9), reserve(2, 2)],
        // Over blocks 20..30, written, and 40..50, unwritten.
        vec![write(20, 4), write(21, 2), punch(22, 1), write(22, 1)],
        vec![write(41, 3), zero(42, 1), write(42, 1), punch(41, 1)],
        vec![write(41, 3), zero(40, 10), write(44, 1), punch(43, 3)],
        vec![write(41, 3), FileOp::Truncate(42 * BLOCK + 9), write(43, 2)],
        vec![
            write(0, 9),
            FileOp::Truncate(0),
            write(0, 1),
            FileOp::Truncate(0),
        ],
    ];
    for mode in MODES {
        for ops in &plans {
            let (image, ctx) = started(300, mode, 1);
            with(&image, &ctx, mode, |b| {
                b.checked(2, &write(20, 10));
                b.checked(2, &FileOp::Preallocate(40 * BLOCK, 10 * BLOCK, false));
                let before = b.w.state();
                b.batch(2, ops);
                b.check(&before);
                b.checked(2, &write(42, 1));
            });
        }
    }
}

/// A plan with names and files is dropped. Nothing of it remains, and its blocks
/// can be used at once.
#[test]
fn an_aborted_plan_leaves_nothing() {
    for mode in MODES {
        let (image, ctx) = started(300, mode, 1);
        with(&image, &ctx, mode, |b| {
            b.checked(2, &write(0, 9));
            let before = b.w.state();
            let result: Result<(), Failed> = b.plan(|files, plan, open| {
                name_in(files, plan, &Op::Create(1, b"gone".to_vec()), 5)?;
                let mut file = OpenFile::new(id(3));
                step(files, plan, &mut file, &write(0, 20), 5)?;
                step(files, plan, open.get_mut(&2).unwrap(), &write(4, 1), 5)?;
                name_in(files, plan, &Op::Unlink(1, b"gone".to_vec()), 5).unwrap_err();
                Err(FileError::NotRegular)
            });
            assert_eq!(result, Err(FileError::NotRegular));
            assert!(b.w.state() == before);
            // The new file and its contents in one commit.
            b.plan(|files, plan, _| {
                name_in(files, plan, &Op::Create(1, b"kept".to_vec()), 5)?;
                let mut file = OpenFile::new(id(3));
                step(files, plan, &mut file, &write(0, 20), 5)
            })
            .unwrap();
            assert_eq!(b.read(3, 0, 90_000).unwrap(), bytes(&mut Rng(1), 81_920));
        });
    }
}

/// A truncate that needs more leaves or more bitmap blocks than one transaction
/// may change is refused before any change. At the limit it goes through.
#[test]
fn a_truncate_of_more_than_one_step_is_refused() {
    let (image, ctx) = clean(135 * 32_224, PLAIN, 1);
    let g = ctx.group;
    let spot = |k: u64| g.start() + 32_224 * (k + 1) + 9;
    let shape = |leaves: u64, items: u64| {
        let leaf = |i: u64| {
            let own = (0..items).map(|j| {
                let n = i * items + j;
                (2 * n, spot(n), 1, true)
            });
            Shape::Leaf(2 * i * items, own.collect())
        };
        let count = leaves * items;
        let shape = stacked((0..leaves).map(leaf).collect(), 200);
        graft(&image, &ctx, 2, 2 * count * BLOCK, &shape, g.end() - 1)
    };
    let most = CHUNK_LEAVES as u64;
    // The tree lies in the last bitmap block.
    for (leaves, items, fits) in [
        (most, 3, true),
        (most + 2, 3, false),
        (31, 4, true),
        (26, 5, false),
    ] {
        let image = shape(leaves, items);
        with(&image, &ctx, PLAIN, |b| {
            b.learn(2);
            b.w.sheets = Sheets::new(250, 256);
            let op = FileOp::Truncate(BLOCK);
            if fits {
                b.checked(2, &op);
                println!("TRUNCATE,leaves={leaves},items={items},{:?}", b.last);
                assert!(b.last.images <= 195);
            } else {
                // The write before it joins two of the leaves.
                let error = refused(b, Some(&write(90, 1)), &op);
                assert!(matches!(error, FileError::Steps { .. }), "{error:?}");
                // From the end in parts, with punches. The size follows last.
                let size = b.models[&2].size;
                b.checked(2, &FileOp::Punch(BLOCK, size));
                b.checked(2, &op);
            }
            assert_eq!(b.w.state().files[&2].cells.len(), 1);
        });
    }
}

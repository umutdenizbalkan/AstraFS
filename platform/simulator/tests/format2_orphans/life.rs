// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Who may reach an inode without a name, and for how long.

use crate::{
    bench::{MODES, PLAIN, id, started, step},
    lab::{lab, lab_with, name_with, names, table, unlink},
    model::{BLOCK, FileOp},
    rig::{Heap, Memory},
    world::{Done, Op, at, attributes, recovered},
};
use astrafs_core::format2::{
    alloc::{Plan, PlanError},
    files::Truncated,
    journal::scan::{Retention, classify},
    mutate::Workspace,
    names::NameError,
    opens::Opens,
    orphan::OrphanKind,
    query::{FileError, OpenFile},
    reclaim::{Orphan, Reclaimed, orphans},
    view::{Inspection, View},
};
use astrafs_simulator::{Operation, Simulator};

/// An open empty directory loses its name by a removal or a rename. Nothing can be
/// made in it, it holds its place in the counters, and the worker takes it.
#[test]
fn an_open_directory_outlives_its_name() {
    for replaced in [false, true] {
        let (image, ctx) = started(300, PLAIN, 0);
        let ((), image) = lab(&image, &ctx, PLAIN, |l| {
            let Done::New(dir) = l.name(&Op::Mkdir(1, b"dir".to_vec())).unwrap() else {
                panic!()
            };
            l.try_open(dir).unwrap();
            if replaced {
                l.name(&Op::Mkdir(1, b"new".to_vec())).unwrap();
                l.name(&Op::Rename(1, b"new".to_vec(), 1, b"dir".to_vec(), true))
                    .unwrap();
            } else {
                l.name(&Op::Rmdir(1, b"dir".to_vec())).unwrap();
            }
            let state = l.state();
            assert_eq!(state.orphans, [(dir, (1, 0))].into());
            assert_eq!(state.inodes[&dir].links, 0);
            assert_eq!(state.inodes[&1].links, 2 + u32::from(replaced));
            let gone = Err(FileError::Inode(NameError::NotFound));
            assert_eq!(l.name(&Op::Create(dir, b"x".to_vec())), gone);
            assert_eq!(l.name(&Op::Mkdir(dir, b"x".to_vec())), gone);
            assert!(l.try_open(dir).is_err());
            assert_eq!(l.checked(), Reclaimed::Idle);
            l.close(dir);
            assert_eq!(
                l.checked(),
                Reclaimed::Removed {
                    inode: dir,
                    blocks: 0
                }
            );
            // Without a use it goes at once.
            if replaced {
                l.name(&Op::Rmdir(1, b"dir".to_vec())).unwrap();
            }
            let state = l.state();
            assert_eq!((state.inodes.len(), state.used.len()), (1, 1));
        });
        recovered(&image, &ctx);
    }
}

/// A file for `O_TMPFILE`. Its first reference comes from the committed plan.
#[test]
fn a_file_without_a_name_from_the_start() {
    for mode in MODES {
        let (image, ctx) = started(300, mode, 0);
        let (dropped, image) = lab(&image, &ctx, mode, |l| {
            // A dropped plan has made nothing, even if a later one makes the same.
            let mut lost = None;
            let refused: Result<(), _> = l.b.plan(|files, plan, _| {
                let made = names(files, &|_| false).create_unnamed(plan, &attributes(3), at(3))?;
                lost = Some(made);
                Err(FileError::NotRegular)
            });
            assert!(refused.is_err());
            assert!(l.state().orphans.is_empty());

            let mut both = [(); 2].map(|()| crate::desk::Sheets::new(250, 64));
            let ledger = &mut *l.b.w.ledger;
            for (sheets, commits) in both.iter_mut().zip([false, true]) {
                let writer = &*l.b.w.writer;
                let mut plan = ledger
                    .begin(l.b.w.device, writer, sheets.storage(), &Default::default())
                    .unwrap();
                let made = {
                    let mut work = Box::<Workspace>::default();
                    let mut ns = astrafs_core::format2::namespace::Namespace {
                        device: &mut *l.b.w.device,
                        writer,
                        ledger: &mut *ledger,
                        work: &mut work,
                        is_open: &|_| false,
                        counts: Default::default(),
                    };
                    ns.create_unnamed(&mut plan, &attributes(3), at(3)).unwrap()
                };
                assert_eq!(
                    made.id(),
                    lost.as_ref().unwrap().id(),
                    "the number and the sequence are the same"
                );
                if !commits {
                    // Its own answer counts for nothing before the commit.
                    let early = l.opens.adopt::<(), _, _>(l.b.w.writer, &plan, made);
                    assert_eq!(early.unwrap_err(), NameError::NotFound);
                    ledger.abort(plan);
                    continue;
                }
                let early = l
                    .opens
                    .adopt::<(), _, _>(l.b.w.writer, &plan, lost.take().unwrap());
                assert_eq!(early.unwrap_err(), NameError::NotFound);
                ledger
                    .commit(l.b.w.device, l.b.w.writer, &mut plan, &[], mode.order)
                    .unwrap();
                let number = made.id().number;
                let handle = l
                    .opens
                    .adopt::<(), _, _>(l.b.w.writer, &plan, made)
                    .unwrap();
                ledger.abort(plan);
                l.handles.insert(number, vec![handle]);
                l.b.models.insert(number, Default::default());
            }
            let number = *l.handles.keys().next().unwrap();
            let before = l.state();
            assert_eq!(before.orphans, [(number, (1, 0))].into());
            l.run(number, &FileOp::Write(9, vec![7; 9_000]));
            l.check(&before);
            assert_eq!(l.checked(), Reclaimed::Idle);
            // No name for it in this stage.
            let link = l.name(&Op::Link(number, 1, b"x".to_vec()));
            assert_eq!(link, Err(FileError::Inode(NameError::NotFound)));
            l.close(number);
            assert_eq!(l.finish_checked(), 1);
            number
        });
        let (state, _) = recovered(&image, &ctx);
        assert!(state.inodes.len() == 1 && state.next_inode == dropped + 1);
    }
}

/// A dropped plan that has taken the last name changes no use, and the file is whole.
#[test]
fn a_dropped_plan_takes_no_use() {
    let (image, ctx) = started(500, PLAIN, 0);
    lab(&image, &ctx, PLAIN, |l| {
        let n = l.make("name");
        l.open(n);
        l.run(n, &FileOp::Write(0, vec![1; 20_000]));
        let before = l.state();
        let (opens, handle) = (&mut l.opens, &l.handles[&n][0]);
        let sequence = opens.file(handle).unwrap().sequence();
        let result: Result<(), _> = l.b.plan(|files, plan, _| {
            name_with(files, plan, opens, &unlink("name"), 5)?;
            let file = opens.file(handle).unwrap();
            step(files, plan, file, &FileOp::Write(BLOCK, vec![9; 5_000]), 5)?;
            assert_eq!(files.truncate(plan, file, 3, at(5)), Ok(Truncated::Done));
            Err(FileError::NotRegular)
        });
        assert_eq!(result, Err(FileError::NotRegular));
        l.opens.settle();
        assert!(l.opens.is_open(n) && l.opens.len() == 1);
        // An answer from the plan is no longer good.
        let handle = &l.handles[&n][0];
        assert_ne!(l.opens.file(handle).unwrap().sequence(), sequence);
        assert!(l.state() == before);
        l.check(&before);
        l.close(n);
        l.name(&unlink("name")).unwrap();
        assert_eq!(l.finish_checked(), 1);
    });
}

/// A reference ends with its table, and a table with its writer.
#[test]
fn references_do_not_outlive_a_restart() {
    let (image, ctx) = started(500, PLAIN, 1);
    let (old, image) = lab(&image, &ctx, PLAIN, |l| {
        l.open(2);
        l.run(2, &FileOp::Write(0, vec![1; 9_000]));
        l.name(&unlink("file0")).unwrap();
        l.handles.remove(&2).unwrap().remove(0)
    });
    let mut stale = table(4);
    lab(&image, &ctx, PLAIN, |l| {
        assert!(l.opens.file(&old).is_none() && !l.opens.is_open(2));
        let again = l.opens.again::<()>(&old);
        assert_eq!(again.unwrap_err(), NameError::NotFound);
        // The table of another recovery does not decide about this one.
        let other = {
            let mut sim = Simulator::reopen(image.clone());
            crate::desk::session(&mut sim, &ctx, |_, _, _| ()).unwrap();
            let image = sim.into_durable();
            let mut sim = Simulator::reopen(image);
            crate::desk::session(&mut sim, &ctx, |_, writer, _| {
                Opens::new(&*writer, &mut stale)
            })
            .unwrap()
            .1
        };
        let mut other = other;
        let refused =
            l.b.plan(|files, plan, _| files.reclaim(plan, &mut other, &mut l.worker));
        assert_eq!(
            refused,
            Err(FileError::Inode(NameError::Plan(PlanError::Stale)))
        );
        assert_eq!(l.finish_checked(), 1);
        assert!(!l.opens.close(old));
        let gone = l.b.read(2, 0, 9);
        assert_eq!(gone, Err(FileError::Inode(NameError::NotFound)));
    });
}

/// The table of open references has a fixed size.
#[test]
fn a_full_table_refuses_the_next_file() {
    let (image, ctx) = started(300, PLAIN, 4);
    lab_with(&image, &ctx, PLAIN, 3, |l| {
        for n in [4, 2, 3, 2] {
            l.open(n);
        }
        assert!(l.opens.is_full());
        assert_eq!(l.try_open(5), Err(NameError::TooManyOpen));
        // The name of a file that did not get in goes with its inode.
        l.name(&unlink("file3")).unwrap();
        assert!(l.state().orphans.is_empty());
        assert!(!l.close(2) && l.opens.is_full());
        assert!(l.close(3));
        assert_eq!(l.try_open(77), Err(NameError::NotFound));
        assert!(l.opens.is_open(2) && l.opens.is_open(4) && !l.opens.is_open(3));
        l.open(3);
        let numbers: Vec<_> = l.handles.keys().copied().collect();
        assert_eq!(numbers, [2, 3, 4]);
    });
    println!(
        "MEMORY,open inode={},handle={},reclaimer={},open file={}",
        size_of::<astrafs_core::format2::opens::OpenInode>(),
        size_of::<astrafs_core::format2::opens::Handle>(),
        size_of::<astrafs_core::format2::reclaim::Reclaimer>(),
        size_of::<OpenFile>(),
    );
}

/// The worker changes the mapping of a file that is in use, and the frontend learns it.
#[test]
fn a_step_ends_the_answers_of_an_open_file() {
    let (image, ctx) = crate::lab::fragmented(PLAIN, 61, 8);
    lab(&image, &ctx, PLAIN, |l| {
        l.b.learn(2);
        l.open(2);
        assert_eq!(l.chunk(2, &FileOp::Truncate(BLOCK)), Ok(1));
        let handle = &l.handles[&2][0];
        let answer = {
            let file = &*l.opens.file(handle).unwrap();
            l.b.look(|files, _| {
                let intent = astrafs_core::format2::query::Intent::Read;
                files.map(None::<&Plan<'_, Heap>>, file, 0, 1, intent)
            })
            .unwrap()
        };
        assert!(l.opens.file(handle).unwrap().is_current(&answer, None));
        assert!(matches!(l.reclaim(), Ok(Reclaimed::Part { .. })));
        let handle = &l.handles[&2][0];
        assert!(!l.opens.file(handle).unwrap().is_current(&answer, None));
    });
}

/// A volume that nobody may write to is read as recovery would show it, with what is
/// left to do, and without a write or a flush.
#[test]
fn a_report_needs_no_write() {
    for mode in MODES {
        let (image, ctx) = crate::lab::fragmented(mode, 61, 8);
        let (state, image) = lab(&image, &ctx, mode, |l| {
            l.b.learn(2);
            l.open(2);
            for i in 0..3 {
                let n = l.make(&format!("more{i}"));
                l.open(n);
                l.run(n, &FileOp::Write(0, vec![i; 5_000 * usize::from(i)]));
                l.name(&unlink(&format!("more{i}"))).unwrap();
            }
            // No checkpoint: the homes are old.
            assert_eq!(l.chunk(2, &FileOp::Truncate(BLOCK)), Ok(1));
            assert!(l.b.w.writer.newest() > l.b.w.writer.tail().c);
            l.state()
        });
        let mut sim = Simulator::reopen(image);
        let mut memory = Memory::new(&ctx);
        let mut storage = memory.storage();
        let found = classify(&mut sim, &ctx, &mut storage, Retention::Retain).unwrap();
        let base = Inspection::of(ctx, &found, storage.records, &*storage.pages);
        let mut view = View::new(&mut sim, &base);
        let mut lines: Vec<Orphan> = Vec::new();
        let mut start = Some(0);
        // Three lines at a time.
        while let Some(from) = start {
            let mut room = 3;
            start = orphans(&mut view, from, &mut Workspace::new(), |line| {
                room -= 1;
                if room >= 0 {
                    lines.push(*line);
                }
                room >= 0
            })
            .unwrap();
        }
        assert_eq!(lines.len(), state.orphans.len());
        for line in &lines {
            let record = &state.inodes[&line.inode];
            let kind = match line.kind {
                OrphanKind::Unlinked => 1,
                OrphanKind::Truncate => 2,
                OrphanKind::Both => 3,
            };
            assert_eq!(state.orphans[&line.inode], (kind, line.cursor));
            assert_eq!((line.size, line.blocks), (record.size, record.blocks));
        }
        let changes = |op: &Operation| !matches!(op, Operation::Read(_));
        assert!(!sim.trace().iter().any(changes), "a report has written");
        println!(
            "REPORT,{mode:?},lines={},device reads={}",
            lines.len(),
            sim.trace().len()
        );
        assert_eq!(id(2).number, 2);
    }
}

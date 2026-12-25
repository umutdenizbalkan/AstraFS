// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Test F of the requirements: a group without free space for new data gives its
//! space back. The lines that start with FULL are the measurements of
//! `doc/format2-orphans.md`.

use crate::{
    bench::{MODES, Mode, PLAIN, clean},
    desk::Sheets,
    generated::bytes,
    lab::{Lab, lab, lab_with, name_with, restart_and_finish, unlink},
    model::{BLOCK, FileOp},
    rig::Rng,
    world::{Op, PURPOSES, name, recovered},
};
use astrafs_core::format2::{
    alloc::{Need, PlanError, Purpose},
    names::NameError,
    query::FileError,
    reclaim::Reclaimed,
};
use astrafs_simulator::Simulator;

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;

fn no_space<E>(error: &FileError<E>) -> bool {
    matches!(
        error,
        FileError::Inode(NameError::Plan(PlanError::NoSpace { .. }))
    )
}

/// Blocks that no home, pin or pending release holds, and those that the next
/// checkpoint returns.
fn free(l: &mut L<'_, '_, '_, '_, '_, '_>) -> u64 {
    let g = l.b.w.ctx.group;
    let used = l.state().used.len() as u64;
    g.end() - g.data_start() - used
}

fn reserve(l: &mut L<'_, '_, '_, '_, '_, '_>) -> u64 {
    l.b.w.view().anchor(&mut [0; 4096]).unwrap().reserve_blocks
}

/// Files with one name each, holding as many blocks as the group gives for data.
/// Every second block is a hole, so that the trees grow too.
fn fill(l: &mut L<'_, '_, '_, '_, '_, '_>, files: u64, sparse: bool) -> Vec<u64> {
    let all: Vec<_> = (0..files).map(|i| l.make(&format!("f{i}"))).collect();
    all.iter().for_each(|n| l.open(*n));
    let mut at = 0;
    'full: loop {
        for n in &all {
            let op = FileOp::Write(at * BLOCK, vec![*n as u8 + 1; 4096]);
            match l.chunk(*n, &op) {
                Ok(done) => assert_eq!(done, 4096),
                Err(error) => {
                    assert!(no_space(&error), "{error:?}");
                    // Released blocks return with a checkpoint.
                    l.b.w.checkpoint();
                    match l.chunk(*n, &op) {
                        Ok(_) => continue,
                        Err(error) => assert!(no_space(&error)),
                    }
                    break 'full;
                }
            }
        }
        at += 1 + u64::from(sparse);
    }
    all
}

/// Short names become long ones, until the share for trees is gone too. How many did.
fn squeeze(l: &mut L<'_, '_, '_, '_, '_, '_>, names: u64) -> u64 {
    for i in 0..names {
        let op = Op::Rename(1, name(5_000 + i, 9), 1, name(5_000 + i, 255), true);
        if let Err(error) = l.name(&op) {
            assert!(no_space(&error), "{error:?}");
            return i;
        }
    }
    panic!("{names} names do not fill the share for trees");
}

/// Fill the group, remove everything while it is open, close it, let the worker go
/// on with a checkpoint only when it has to, and fill it again.
fn cycle(blocks: u64, files: u64, mode: Mode, sparse: bool) {
    let (image, ctx) = clean(blocks, mode, 0);
    let ((), image) = lab_with(&image, &ctx, mode, 200, |l| {
        let start = free(l);
        let base = l.make("base");
        l.open(base);
        let names = (start * 20).min(4_500);
        for i in 0..names {
            l.name(&Op::Link(base, 1, name(5_000 + i, 9))).unwrap();
        }
        let all = fill(l, files, sparse);
        l.checked();
        let full = free(l);
        let long = squeeze(l, names);
        let squeezed = free(l);
        let before = l.state();
        // Ordinary work is over, and has changed nothing.
        let more = FileOp::Write(1 << 40, vec![1; 9]);
        assert!(no_space(&l.chunk(all[0], &more).unwrap_err()));
        assert!(l.state() == before);
        // Each removal needs room for a record at the most.
        let mut held = 0;
        for i in 0..files {
            l.name(&unlink(&format!("f{i}"))).unwrap();
            held = held.max(l.state().orphan_blocks.0);
        }
        let state = l.check(&before);
        assert_eq!(state.orphans.len() as u64, files);
        let removed = free(l);
        // An open file still works. A new block for it is ordinary data.
        let read = l.read(all[0], 0, 0, 4096).unwrap();
        assert!(read.iter().all(|b| *b == all[0] as u8 + 1));
        assert!(no_space(
            &l.chunk(all[0], &FileOp::Write(1 << 40, vec![1; 9]))
                .unwrap_err()
        ));
        assert_eq!(l.checked(), Reclaimed::Idle);
        // The last closes. No step takes a block.
        all.iter().for_each(|n| {
            l.close(*n);
        });
        let mut steps = 0;
        loop {
            match l.reclaim() {
                Ok(Reclaimed::Idle) => break,
                Ok(_) => steps += 1,
                Err(error) => {
                    panic!("{error:?}");
                }
            }
        }
        // What came back is free only behind a checkpoint.
        let again = l.make("again");
        l.open(again);
        // What a checkpoint must return first is not taken before.
        let checkpoints = l.b.w.checkpoints;
        let (mut soon, mut at) = (None, 0);
        while l
            .chunk(again, &FileOp::Write(at * BLOCK, vec![1; 4096]))
            .is_ok()
        {
            if l.b.w.checkpoints > checkpoints {
                soon = soon.or(Some(at));
            }
            at += 1;
        }
        println!(
            "FULL,blocks={blocks},{mode:?},files={files},sparse={sparse},reserve={},start={start},\
             full={full},with {long} long names={squeezed},with all records={removed},\
             orphan blocks={held},steps={steps},new data={at},of it before a checkpoint={soon:?}",
            reserve(l)
        );
        l.close(again);
        l.name(&unlink("again")).unwrap();
        for i in 0..names {
            let length = if i < long { 255 } else { 9 };
            l.name(&Op::Unlink(1, name(5_000 + i, length))).unwrap();
        }
        l.name(&unlink("base")).unwrap();
        l.close(base);
        assert!(l.finish() > 0);
        let last = l.make("last");
        l.open(last);
        let most = (start - reserve(l)) / 2;
        l.run(last, &FileOp::Write(0, vec![3; most as usize * 4096]));
        l.name(&unlink("last")).unwrap();
        l.close(last);
        l.finish_checked();
        let end = l.state();
        assert_eq!((end.inodes.len(), end.used.len()), (1, 1));
        assert!(PURPOSES.iter().all(|p| l.b.w.ledger.promised(*p) == 0));
    });
    recovered(&image, &ctx);
}

#[test]
fn small_groups_give_their_space_back() {
    for mode in MODES {
        cycle(72, 1, mode, true);
        cycle(72, 12, mode, false);
        cycle(128, 14, mode, true);
    }
}

#[test]
fn a_medium_group_gives_its_space_back() {
    cycle(2_000, 9, PLAIN, true);
    cycle(2_000, 150, MODES[2], true);
}

#[test]
fn a_large_group_gives_its_space_back() {
    const BITS: u64 = 32_224;
    let (image, ctx) = clean(3 * BITS, PLAIN, 60);
    // Large files without holes, and then small ones with many.
    lab_with(&image, &ctx, PLAIN, 200, |l| {
        l.open(2);
        let mut at = 0;
        let mut size = 20_000;
        while size > 0 {
            match l.chunk(2, &FileOp::Preallocate(at * BLOCK, size * BLOCK, false)) {
                Ok(done) => at += done / BLOCK,
                Err(error) => {
                    assert!(no_space(&error));
                    l.b.w.checkpoint();
                    size /= 2;
                }
            }
        }
        let full = free(l);
        for i in 0..60 {
            l.try_open(2 + i).unwrap();
            l.name(&unlink(&format!("file{i}"))).unwrap();
        }
        let removed = free(l);
        l.close_all();
        let steps = l.finish_checked();
        let end = free(l);
        println!(
            "FULL,blocks={},files=60,reserve={},full={full},with all records={removed},\
             steps={steps},end={end}",
            3 * BITS,
            reserve(l),
        );
        assert_eq!(l.state().used.len(), 1);
    });
}

/// The share for deletions is the last to go. With each number of free blocks from
/// none on, an unlink of an open file works or changes nothing. A truncate and a
/// removal of the same file need no block and make room for the rest.
#[test]
fn a_record_needs_a_block_that_a_truncate_can_make() {
    let mut outcomes = [0; 2];
    for spare in 0..6u64 {
        for full_leaf in [false, true] {
            let (image, ctx) = clean(600, PLAIN, 3);
            let ((), image) = lab_with(&image, &ctx, PLAIN, 200, |l| {
                l.open(2);
                l.run(2, &FileOp::Write(0, bytes(&mut Rng(3), 30 * 4096)));
                l.open(3);
                if full_leaf {
                    // The next record splits the root, which takes two blocks.
                    for i in 0..125 {
                        let n = l.b.w.make(Op::Create(1, name(i, 9)));
                        l.try_open(n).unwrap();
                        l.name(&Op::Unlink(1, name(i, 9))).unwrap();
                    }
                    assert_eq!(l.state().orphan_blocks.0, 1);
                }
                l.b.w.checkpoint();
                // Another plan holds all but `spare` blocks. A promise counts as gone.
                let left = (free(l) - spare) as u32;
                let need = Need::images(1).with(Purpose::Deletion, left);
                let mut sheets = Sheets::new(8, 8);
                let writer = &*l.b.w.writer;
                let hold =
                    l.b.w
                        .ledger
                        .begin(l.b.w.device, writer, sheets.storage(), &need)
                        .unwrap();
                let before = l.state();
                let cost = if full_leaf { 2 } else { 1 };
                let result = l.name(&unlink("file0"));
                if spare < cost {
                    assert!(no_space(&result.unwrap_err()));
                    assert!(l.state() == before, "a refusal changes nothing");
                    outcomes[0] += 1;
                    // The file loses its blocks without a record, then waits for a
                    // checkpoint like all released blocks.
                    l.run(2, &FileOp::Truncate(0));
                    assert_eq!(l.state().orphans.len(), before.orphans.len());
                } else {
                    result.unwrap();
                    outcomes[1] += 1;
                }
                l.b.w.ledger.abort(hold);
                l.b.w.checkpoint();
                if spare < cost {
                    l.name(&unlink("file0")).unwrap();
                }
                l.close_all();
                l.finish_checked();
                assert!(l.state().orphans.is_empty());
            });
            recovered(&image, &ctx);
        }
    }
    println!("LAST BLOCKS,refused={},done={}", outcomes[0], outcomes[1]);
    assert!(outcomes.iter().all(|n| *n > 0));
}

/// The first part of a long truncate needs a record too. Without a block for it nothing
/// changes, and a shorter truncate or a punch still frees blocks.
#[test]
fn a_long_truncate_without_a_free_block() {
    for spare in [0, 1] {
        let (image, ctx) = crate::lab::fragmented(PLAIN, 31, 8);
        let ((), image) = lab(&image, &ctx, PLAIN, |l| {
            l.b.learn(2);
            l.open(2);
            let need = Need::images(1).with(Purpose::Deletion, free(l) as u32 - spare);
            let mut sheets = Sheets::new(8, 8);
            let writer = &*l.b.w.writer;
            let hold =
                l.b.w
                    .ledger
                    .begin(l.b.w.device, writer, sheets.storage(), &need)
                    .unwrap();
            l.b.w.sheets = Sheets::new(250, 30);
            let before = l.state();
            let result = l.chunk(2, &FileOp::Truncate(BLOCK));
            if spare == 0 {
                assert!(no_space(&result.unwrap_err()));
                assert!(l.state() == before);
                let size = before.inodes[&2].size;
                l.run(2, &FileOp::Truncate(size - 20 * BLOCK));
                l.run(2, &FileOp::Punch(0, 20 * BLOCK));
                let state = l.check(&before);
                assert!(state.orphans.is_empty() && state.used.len() < before.used.len());
            } else {
                assert_eq!(result, Ok(1));
            }
            // No part of the worker takes a block.
            while l.checked() != Reclaimed::Idle {}
            l.b.w.ledger.abort(hold);
        });
        recovered(&image, &ctx);
    }
}

/// A full group with a long truncate, a file in use and a replaced file. The space
/// comes back in bounded steps, also after a restart.
#[test]
fn large_truncates_go_on_in_a_full_group() {
    for mode in MODES {
        let (image, ctx) = crate::lab::fragmented(mode, 130, 8);
        let (state, image) = lab(&image, &ctx, mode, |l| {
            l.b.learn(2);
            l.open(2);
            let other = l.make("other");
            l.open(other);
            let mut at = 0;
            while l
                .chunk(other, &FileOp::Write(at * BLOCK, vec![4; 4096]))
                .is_ok()
            {
                at += 2;
            }
            let full = free(l);
            let before = l.state();
            assert_eq!(l.chunk(2, &FileOp::Truncate(3 * BLOCK + 1)), Ok(1));
            l.make("new");
            l.name(&Op::Rename(1, b"new".to_vec(), 1, b"other".to_vec(), true))
                .unwrap();
            let before = l.check(&before);
            assert_eq!(before.orphans.len(), 2);
            let first = l.checked();
            assert!(matches!(first, Reclaimed::Part { inode: 2, .. }));
            // A checkpoint and ordinary data has room again, with the truncate open.
            l.b.w.checkpoint();
            l.run(other, &FileOp::Write(9 << 30, vec![1; 9_000]));
            println!("FULL TRUNCATE,{mode:?},full={full},now={}", free(l));
            l.state()
        });
        assert!(state.orphans.len() == 2);
        let (_, steps, _) = restart_and_finish(&image, &ctx, mode);
        assert!(steps > 3);
    }
}

/// Two plans at a time, both with a promise for a record. The refusal of one leaves
/// the other as it is.
#[test]
fn plans_share_the_last_blocks() {
    let (image, ctx) = clean(300, PLAIN, 3);
    lab(&image, &ctx, PLAIN, |l| {
        let start = l.state().used.len();
        for n in [2, 3] {
            l.open(n);
            l.run(n, &FileOp::Write(0, vec![n as u8; 9_000]));
        }
        l.b.w.checkpoint();
        let mut hold = Sheets::new(8, 8);
        let left = free(l) as u32 - 1;
        let need = Need::images(1).with(Purpose::Deletion, left);
        let writer = &*l.b.w.writer;
        let hold =
            l.b.w
                .ledger
                .begin(l.b.w.device, writer, hold.storage(), &need)
                .unwrap();
        // The first plan takes the last block and stays open.
        let opens = &l.opens;
        let before = l.b.w.state();
        let refused: Result<(), _> = l.b.plan(|files, plan, _| {
            name_with(files, plan, opens, &unlink("file0"), 5)?;
            // The second record goes into the block of the first.
            name_with(files, plan, opens, &unlink("file1"), 5)?;
            let mut more = Sheets::new(64, 8);
            let mut second =
                files
                    .ledger
                    .begin(files.device, files.writer, more.storage(), &Need::default())?;
            let own = name_with(files, &mut second, opens, &unlink("file0"), 5);
            assert!(matches!(
                own,
                Err(NameError::Plan(PlanError::NoSpace { .. }))
            ));
            files.ledger.abort(second);
            Err(FileError::NotRegular)
        });
        assert_eq!(refused, Err(FileError::NotRegular));
        assert!(l.b.w.state() == before);
        l.name(&unlink("file1")).unwrap();
        l.name(&unlink("file0")).unwrap();
        l.b.w.ledger.abort(hold);
        l.close_all();
        assert_eq!(l.finish_checked(), 2);
        assert_eq!(l.state().used.len(), start);
    });
}

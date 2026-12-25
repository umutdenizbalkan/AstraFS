// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Tests A to D of the requirements.

use crate::{
    bench::{DIGESTS, JUNK, MODES, started, survives},
    generated::bytes,
    lab::{fragmented, lab, restart_and_finish, unlink},
    model::{BLOCK, FileOp},
    rig::Rng,
    world::{Op, State, state_of},
};
use astrafs_core::format2::{query::FileError, reclaim::Reclaimed};

fn write(at: u64, seed: u64, length: usize) -> FileOp {
    FileOp::Write(at, bytes(&mut Rng(seed), length))
}

/// Test A. Two references keep a file without a name.
#[test]
fn an_open_file_outlives_its_name() {
    for mode in MODES {
        let (image, ctx) = started(700, mode, 0);
        // Once to the end, and once up to the last close.
        let run = |ends: bool| {
            lab(&image, &ctx, mode, |l| {
                let old = l.make("name");
                l.open(old);
                l.run(old, &write(100, 1, 9_000));
                l.run(old, &FileOp::Preallocate(10 * BLOCK, 5 * BLOCK, false));
                l.run(old, &write(30 * BLOCK, 2, 4096));
                l.open(old);
                l.b.w.checkpoint();
                let before = l.state();
                l.name(&unlink("name")).unwrap();

                let state = l.check(&before);
                assert!(state.names[&1].is_empty());
                assert_eq!(state.orphans, [(old, (1, 0))].into());
                assert_eq!(state.inodes[&old].links, 0);
                assert!(state.files[&old] == before.files[&old]);
                assert!(l.try_open(old).is_err(), "no new open without a name");

                // The same name again is another file.
                let new = l.make("name");
                assert!(new != old);
                l.open(new);
                l.run(new, &write(0, 3, 5_000));
                l.close(new);
                let before = l.check(&state);

                // Written through one reference, read through the other.
                l.run(old, &write(12 * BLOCK + 7, 4, 6_000));
                let read = l.read(old, 0, 12 * BLOCK + 7, 6_000).unwrap();
                assert_eq!(read, bytes(&mut Rng(4), 6_000));
                l.run(old, &FileOp::Punch(0, BLOCK));
                l.run(old, &FileOp::Zero(BLOCK, BLOCK, true));
                l.run(old, &FileOp::Truncate(40 * BLOCK));
                let before = l.check(&before);
                assert_eq!(l.checked(), Reclaimed::Idle);

                assert!(!l.close(old), "one reference is left");
                assert_eq!(l.checked(), Reclaimed::Idle);
                l.check(&before);
                if !ends {
                    return l.state();
                }
                assert!(l.close(old));
                assert_eq!(l.finish_checked(), 1);
                let state = l.state();
                assert!(state.orphans.is_empty() && !state.inodes.contains_key(&old));
                assert_eq!(state.orphan_root, (0, 0));
                assert!(state.find(1, b"name").unwrap().1.inode == new);
                state
            })
        };
        let ((removed, image), (_, open)) = (run(true), run(false));
        survives(&image, &ctx, &removed);
        // Without the last close, a restart ends the use.
        let (state, steps, _) = restart_and_finish(&open, &ctx, mode);
        assert_eq!(steps, 1);
        assert!(state.files == removed.files && state.inodes == removed.inodes);
    }
}

/// Test B. Power fails after each transaction of a long truncate.
#[test]
fn a_long_truncate_goes_on_after_every_power_loss() {
    for mode in MODES {
        let (image, ctx) = fragmented(mode, 170, 7);
        let start = state_of(&image, &ctx);
        // Inside block 6, which is written.
        let size = 6 * BLOCK + 1234;
        let cut = FileOp::Truncate(size);
        let (mut state, mut image) = lab(&image, &ctx, mode, |l| {
            l.b.learn(2);
            l.open(2);
            assert_eq!(l.chunk(2, &cut), Ok(1));
            l.check(&start)
        });
        let mut parts = 1;
        let mut left = vec![state.files[&2].cells.len()];
        while let Some((kind, cursor)) = state.orphans.get(&2) {
            assert_eq!((*kind, state.inodes[&2].size), (2, size));
            assert!(*cursor > 7);
            let old = state;
            (state, image) = lab(&image, &ctx, mode, |l| {
                assert!(l.state() == old, "recovery reclaims nothing");
                l.checked();
                l.state()
            });
            parts += 1;
            left.push(state.files[&2].cells.len());
        }
        println!("LONG TRUNCATE,{mode:?},transactions={parts},blocks left={left:?}");
        assert!(parts >= 5 && left.is_sorted_by(|a, b| a > b));
        assert_eq!(left.last(), Some(&4));
        let (state, image) = lab(&image, &ctx, mode, |l| {
            assert_eq!(l.checked(), Reclaimed::Idle);
            l.b.learn(2);
            l.open(2);
            let before = l.state();
            l.run(2, &FileOp::Truncate(300 * BLOCK));
            let state = l.check(&before);
            let old = l.read(2, 0, size - 10, 20_000).unwrap();
            assert_eq!(old[..10], [JUNK; 10]);
            assert!(old[10..].iter().all(|b| *b == 0), "old bytes come back");
            state
        });
        survives(&image, &ctx, &state);
    }
}

/// While a truncate is pending, its file grows only after the end of it. All that lies
/// inside works, and so do other files.
#[test]
fn a_pending_truncate_guards_what_it_has_cut_off() {
    for mode in MODES {
        let (image, ctx) = fragmented(mode, 100, 8);
        let start = state_of(&image, &ctx);
        let size = 20 * BLOCK + 9;
        let (state, image) = lab(&image, &ctx, mode, |l| {
            l.b.learn(2);
            l.open(2);
            let other = l.make("other");
            l.open(other);
            assert_eq!(l.chunk(2, &FileOp::Truncate(size)), Ok(1));
            let mut before = l.state();
            let pending = Err(FileError::Pending { inode: 2 });
            for op in [
                write(size, 1, 1),
                write(400 * BLOCK, 1, 9),
                write(size - 5, 1, 9_000),
                FileOp::Truncate(size + 1),
                FileOp::Preallocate(50 * BLOCK, BLOCK, true),
                FileOp::Preallocate(0, size + 1, false),
                FileOp::Zero(BLOCK, 60 * BLOCK, true),
                FileOp::Zero(BLOCK, size, false),
                FileOp::Punch(BLOCK, 60 * BLOCK),
                FileOp::Punch(21 * BLOCK, 1),
            ] {
                assert_eq!(l.chunk(2, &op), pending, "{op:?}");
                assert!(l.state() == before, "{op:?}");
            }
            for op in [
                write(BLOCK + 5, 2, 9_000),
                write(size - 9, 3, 9),
                FileOp::Preallocate(0, 21 * BLOCK, true),
                FileOp::Zero(8 * BLOCK, 3 * BLOCK, true),
                FileOp::Punch(12 * BLOCK, 9 * BLOCK),
            ] {
                l.run(2, &op);
                before = l.check(&before);
                assert_eq!(before.pending(2), Some(21), "{op:?}");
            }
            l.run(other, &write(0, 4, 50_000));
            before = l.check(&before);
            // Shorter again, and the cursor stays right.
            assert_eq!(l.chunk(2, &FileOp::Truncate(3 * BLOCK)), Ok(1));
            before = l.check(&before);
            assert_eq!(before.pending(2), Some(3));
            assert!(l.finish_checked() > 0);
            l.run(2, &write(400 * BLOCK, 5, 9));
            l.check(&before)
        });
        survives(&image, &ctx, &state);
        assert!(start.orphans.is_empty());
    }
}

/// A caller can finish the truncate of one file alone.
#[test]
fn one_file_can_be_finished_first() {
    let (image, ctx) = fragmented(DIGESTS, 100, 8);
    lab(&image, &ctx, DIGESTS, |l| {
        l.b.learn(2);
        l.open(2);
        assert_eq!(l.chunk(2, &FileOp::Truncate(BLOCK)), Ok(1));
        let mut parts = 0;
        loop {
            let before = l.state();
            let opens = &mut l.opens;
            let done =
                l.b.plan(|files, plan, _| files.reclaim_inode(plan, opens, 2))
                    .unwrap();
            l.opens.settle();
            crate::lab::moved_on(&before, &l.b.w.state(), done);
            match done {
                Reclaimed::Part { .. } => parts += 1,
                Reclaimed::Truncated { .. } => break,
                other => panic!("{other:?}"),
            }
        }
        assert!(parts > 0);
        let before = l.state();
        l.run(2, &write(9 * BLOCK, 1, 5_000));
        l.check(&before);
    });
}

/// Test C. A rename over an open file.
#[test]
fn an_open_file_outlives_its_replacement() {
    for mode in MODES {
        let (image, ctx) = started(700, mode, 0);
        let prepare = |l: &mut crate::lab::Lab<'_, '_, '_, '_, '_, '_, _>| {
            let (a, b) = (l.make("a"), l.make("b"));
            l.open(a);
            l.open(b);
            l.run(a, &write(0, 1, 20_000));
            l.run(b, &write(5, 2, 30_000));
            let before = l.state();
            l.name(&Op::Rename(1, b"a".to_vec(), 1, b"b".to_vec(), true))
                .unwrap();
            let state = l.check(&before);
            assert_eq!(state.names[&1].len(), 1);
            assert_eq!(state.find(1, b"b").unwrap().1.inode, a);
            assert_eq!(state.orphans, [(b, (1, 0))].into());
            // Each has its own contents.
            l.run(a, &write(100, 3, 5_000));
            l.run(b, &write(9_000, 4, 5_000));
            l.check(&state);
            (a, b)
        };
        let (state, image) = lab(&image, &ctx, mode, |l| {
            let (a, b) = prepare(l);
            l.close(b);
            assert_eq!(l.finish_checked(), 1);
            let state = l.state();
            assert!(state.files.contains_key(&a) && !state.files.contains_key(&b));
            state
        });
        survives(&image, &ctx, &state);
        let (image, ctx) = started(700, mode, 0);
        let (_, image) = lab(&image, &ctx, mode, prepare);
        let (after, ..) = restart_and_finish(&image, &ctx, mode);
        assert_eq!(after.inodes.keys().collect::<Vec<_>>(), [&1, &2]);
        assert_eq!(
            after.files[&2].cells.keys().collect::<Vec<_>>(),
            state.files[&2].cells.keys().collect::<Vec<_>>()
        );
    }
}

/// The parts of a truncate from this state on, by the worker.
fn kinds(state: &State) -> Option<u8> {
    state.orphans.get(&2).map(|o| o.0)
}

/// Test D. A file loses its last name while a truncate is pending.
#[test]
fn a_truncate_and_a_removal_meet() {
    for mode in MODES {
        let (image, ctx) = fragmented(mode, 100, 8);
        // The truncate leaves 25 blocks below its cursor.
        let begin = |l: &mut crate::lab::Lab<'_, '_, '_, '_, '_, '_, _>| {
            l.b.learn(2);
            l.open(2);
            assert_eq!(l.chunk(2, &FileOp::Truncate(50 * BLOCK)), Ok(1));
            let state = l.state();
            assert_eq!(kinds(&state), Some(2));
            let cursor = state.orphans[&2].1;
            l.name(&unlink("file0")).unwrap();
            let state = l.check(&state);
            assert_eq!(state.orphans[&2], (3, cursor));
            state
        };
        // The truncate ends first.
        let run = |ends: bool| {
            lab(&image, &ctx, mode, |l| {
                begin(l);
                let mut parts = 1;
                while l.checked() != (Reclaimed::Idle) {
                    parts += 1;
                }
                let state = l.state();
                assert_eq!(state.orphans[&2], (1, 0));
                assert_eq!(state.files[&2].cells.len(), 25);
                println!("BOTH,{mode:?},parts of the truncate={parts}");
                // The file is as good as any other open one.
                l.run(2, &write(60 * BLOCK, 7, 5_000));
                l.check(&state);
                if ends {
                    l.close(2);
                    assert_eq!(l.finish_checked(), 1);
                    assert_eq!(l.state().inodes.len(), 1);
                }
            })
        };
        run(true);
        restart_and_finish(&run(false).1, &ctx, mode);
        // The last close comes first, and nothing below the cursor is forgotten.
        let (state, last) = lab(&image, &ctx, mode, |l| {
            begin(l);
            l.close(2);
            assert!(l.finish_checked() >= 2);
            l.state()
        });
        assert_eq!(state.inodes.len(), 1);
        survives(&last, &ctx, &state);
        // A restart with both, and power fails after each part.
        let (_, mut image) = lab(&image, &ctx, mode, begin);
        let mut parts = 0;
        loop {
            let (state, next) = lab(&image, &ctx, mode, |l| {
                l.checked();
                l.state()
            });
            parts += 1;
            image = next;
            if state.orphans.is_empty() {
                assert_eq!((state.inodes.len(), state.used.len()), (1, 1));
                break;
            }
            assert_eq!((kinds(&state), state.inodes[&2].size), (Some(3), 0));
        }
        println!("BOTH AFTER A RESTART,{mode:?},parts={parts}");
        assert!(parts >= 2);
    }
}

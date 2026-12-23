// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Truncates to every kind of place, in one transaction and in many, what follows
//! while one goes on, and many of them side by side.

use crate::{
    bench::{MODES, Mode, started, survives},
    desk::Sheets,
    lab::{Lab, lab, restart_and_finish, unlink},
    model::{BLOCK, FileOp},
    world::Op,
};
use astrafs_core::format2::{Context, query::FileError, reclaim::Reclaimed};
use astrafs_simulator::{Image, Simulator};

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;

/// `items` written or unwritten items with holes between them, two blocks each, and a
/// run past the end. The size is unaligned.
fn mixed(mode: Mode, items: u64) -> (Image, Context) {
    let (image, ctx) = started(4 * items + 400, mode, 1);
    let ((), image) = lab(&image, &ctx, mode, |l| {
        l.open(2);
        let all: Vec<_> = (0..items)
            // Neighbors in the file are none on the device.
            .map(|i| i * 7 % items)
            .map(|i| match i % 3 {
                0 => FileOp::Preallocate(4 * i * BLOCK, 2 * BLOCK, false),
                _ => FileOp::Write(4 * i * BLOCK, vec![i as u8 + 1; 8192]),
            })
            .collect();
        l.batch(2, &all);
        let end = 4 * items * BLOCK;
        l.run(2, &FileOp::Write(end, vec![0xee; 5_000]));
        l.run(2, &FileOp::Preallocate(end + 5 * BLOCK, 9 * BLOCK, true));
        l.b.w.checkpoint();
    });
    (image, ctx)
}

/// Files whose items fit into the inode, into one leaf and into several.
#[test]
fn every_place_and_every_length() {
    let mut long = 0;
    for mode in MODES {
        for (items, slots) in [(1, 128), (30, 128), (30, 9), (150, 128), (150, 12)] {
            let (image, ctx) = mixed(mode, items);
            let end = 4 * items * BLOCK + 5_000;
            let middle = items / 3 * 12;
            let sizes = [
                ("zero", 0),
                ("one byte", 1),
                ("a block boundary", (middle + 4) * BLOCK),
                ("inside an unwritten item", middle * BLOCK + 77),
                ("its second block", (middle + 1) * BLOCK + 1),
                ("inside a written item", (middle + 5) * BLOCK - 9),
                ("inside a hole", (middle + 3) * BLOCK + 5),
                ("the last item", end - 4_500),
                ("the same size", end),
            ];
            for (what, size) in sizes {
                if size > end {
                    continue;
                }
                let (state, image) = lab(&image, &ctx, mode, |l| {
                    l.b.learn(2);
                    l.open(2);
                    l.b.w.sheets = Sheets::new(250, slots);
                    let mut before = l.state();
                    let mut parts = 1;
                    l.chunk(2, &FileOp::Truncate(size)).unwrap();
                    loop {
                        // Also a larger size later shows zeros only.
                        before = l.check(&before);
                        if l.checked() == Reclaimed::Idle {
                            break;
                        }
                        parts += 1;
                    }
                    long += usize::from(parts > 1);
                    assert!(before.orphans.is_empty(), "{what}");
                    assert!(before.files[&2].cells.keys().all(|b| b * BLOCK < size));
                    l.b.w.sheets = Sheets::new(250, 128);
                    l.run(2, &FileOp::Truncate(end + 9 * BLOCK));
                    let state = l.check(&before);
                    l.run(2, &FileOp::Write(end - 60, vec![1; 9_000]));
                    l.check(&state)
                });
                survives(&image, &ctx, &state);
            }
        }
    }
    println!("PLACES,truncates of more than one transaction={long}");
    assert!(long >= 15);
}

/// While a truncate goes on: what works, and what waits with a typed answer and
/// without a change.
#[test]
fn operations_beside_a_pending_truncate() {
    for mode in MODES {
        let (image, ctx) = mixed(mode, 150);
        let cut = 300 * BLOCK + 9;
        let run = |act: &dyn Fn(&mut L<'_, '_, '_, '_, '_, '_>)| {
            let ((), image) = lab(&image, &ctx, mode, |l| {
                l.b.learn(2);
                l.open(2);
                l.b.w.sheets = Sheets::new(250, 12);
                assert_eq!(l.chunk(2, &FileOp::Truncate(cut)), Ok(1));
                assert_eq!(l.state().orphans[&2].0, 2);
                l.b.w.sheets = Sheets::new(250, 128);
                act(l);
            });
            restart_and_finish(&image, &ctx, mode);
        };
        let waits = [
            FileOp::Write(cut, vec![1; 9]),
            FileOp::Write(300 * BLOCK, vec![1; 4096]),
            FileOp::Write(400 * BLOCK, vec![1; 9]),
            FileOp::Truncate(cut + 1),
            FileOp::Truncate(1 << 40),
            FileOp::Preallocate(301 * BLOCK, BLOCK, false),
            FileOp::Preallocate(301 * BLOCK, BLOCK, true),
            FileOp::Zero(301 * BLOCK, BLOCK, false),
            FileOp::Punch(290 * BLOCK, 100 * BLOCK),
        ];
        run(&|l| {
            for op in &waits {
                let before = l.state();
                let result = l.chunk(2, op);
                assert_eq!(result, Err(FileError::Pending { inode: 2 }), "{op:?}");
                assert!(l.state() == before, "{op:?}");
            }
        });
        // Inside the file everything works.
        run(&|l| {
            for op in [
                FileOp::Write(9, vec![7; 9_000]),
                FileOp::Write(300 * BLOCK, vec![8; 9]),
                FileOp::Preallocate(2 * BLOCK, 4 * BLOCK, false),
                FileOp::Zero(20 * BLOCK, 9 * BLOCK, true),
                FileOp::Punch(40 * BLOCK + 1, 9 * BLOCK),
                FileOp::Punch(290 * BLOCK, 10 * BLOCK),
            ] {
                let before = l.state();
                l.run(2, &op);
                l.check(&before);
                assert_eq!(l.state().orphans[&2].0, 2, "{op:?}");
            }
        });
        // Shorter again: in one go, which ends the work of both, or with a new first
        // part. The same size does a part or all of the rest.
        for (size, slots, all) in [
            (5 * BLOCK, 256, true),
            (5 * BLOCK, 14, false),
            (0, 14, false),
            (cut, 14, false),
            (cut, 128, true),
        ] {
            run(&|l| {
                let before = l.state();
                l.b.w.sheets = Sheets::new(250, slots);
                l.chunk(2, &FileOp::Truncate(size)).unwrap();
                let state = l.check(&before);
                assert_eq!(state.inodes[&2].size, size);
                assert!(state.used.len() < before.used.len());
                assert_eq!(state.orphans.is_empty(), all, "{size} with {slots}");
                l.b.w.sheets = Sheets::new(250, 128);
                l.finish_checked();
                let before = l.state();
                l.run(2, &FileOp::Truncate(700 * BLOCK));
                l.check(&before);
            });
        }
        // Another file does not wait.
        run(&|l| {
            let other = l.make("other");
            l.open(other);
            let before = l.state();
            l.run(other, &FileOp::Write(1 << 30, vec![1; 20_000]));
            l.run(other, &FileOp::Truncate(1 << 20));
            l.check(&before);
        });
    }
}

/// Records of all kinds, some in use. Each call brings another file forward, so no file
/// waits for the end of a longer one, and the last close of one ends its wait.
#[test]
fn all_kinds_of_work_take_turns() {
    let mode = MODES[1];
    let files = 9;
    let (image, ctx) = started(3_000, mode, files);
    lab(&image, &ctx, mode, |l| {
        for n in 2..files + 2 {
            l.open(n);
            // The first files are the longest.
            for part in 0..files + 2 - n {
                let all: Vec<_> = (0..38)
                    .map(|i| {
                        FileOp::Write((80 * part + 2 * (i * 7 % 38)) * BLOCK, vec![n as u8; 4096])
                    })
                    .collect();
                l.batch(n, &all);
            }
        }
        l.b.w.sheets = Sheets::new(250, 14);
        for n in 2..files + 2 {
            if n % 3 != 0 {
                assert_eq!(l.chunk(n, &FileOp::Truncate(9)), Ok(1));
            }
            if n % 3 != 1 {
                l.name(&unlink(&format!("file{}", n - 2))).unwrap();
            }
        }
        for n in [3, 5] {
            l.close(n);
        }
        let kinds: Vec<_> = l.state().orphans.values().map(|o| o.0).collect();
        assert!([1, 2, 3].iter().all(|k| kinds.contains(k)), "{kinds:?}");
        // A round visits every file with work once, in order.
        let mut rounds = 0;
        loop {
            let state = l.state();
            let in_use = |n: &u64| l.handles.contains_key(n);
            let work: Vec<_> = state
                .orphans
                .iter()
                .filter(|(n, o)| o.0 != 1 || !in_use(n))
                .map(|(n, _)| *n)
                .collect();
            if work.is_empty() {
                break;
            }
            rounds += 1;
            let mut seen = Vec::new();
            for _ in &work {
                match l.checked() {
                    Reclaimed::Part { inode, .. }
                    | Reclaimed::Truncated { inode, .. }
                    | Reclaimed::Removed { inode, .. } => seen.push(inode),
                    other => panic!("{other:?}"),
                }
            }
            seen.sort_unstable();
            assert_eq!(seen, work, "round {rounds}");
        }
        println!("TURNS,rounds={rounds},steps={}", l.steps);
        assert_eq!(l.checked(), Reclaimed::Idle);
        let left = l.state().orphans;
        assert!(left.values().all(|o| *o == (1, 0)) && !left.is_empty());
        l.name(&Op::Create(1, b"after".to_vec())).unwrap();
        l.close_all();
        assert!(l.finish_checked() >= left.len());
    });
}

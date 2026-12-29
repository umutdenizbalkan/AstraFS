// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A new size and new attributes in one request (AFS-POSIX1), changes of an inode without a
//! name, and a group without space.

use crate::{
    bench::{MODES, Mode, clean, started},
    desk::Sheets,
    lab::{Lab, lab, lab_with, names, unlink},
    model::{BLOCK, FileOp},
    rig::mutations,
    verdicts::{End, Expected, Tally},
    world::{Mapped, Op, Rec, State, at, attributes, name, recovered},
};
use astrafs_core::format2::{
    alloc::{Operation, PlanError},
    attributes::AttributeUpdate,
    files::Truncated,
    inode::{InodeRecord, Timestamp},
    names::{InodeId, NameError},
    namespace::NewInode,
    query::FileError,
    reclaim::Reclaimed,
};
use astrafs_simulator::{Edge, Fault, SimError, Simulator};

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;
type Result<T> = core::result::Result<T, FileError<SimError>>;

const fn time(seconds: i64, nanoseconds: u32) -> Option<Timestamp> {
    Some(Timestamp {
        seconds,
        nanoseconds,
    })
}

const ALL: AttributeUpdate = AttributeUpdate {
    permissions: Some(0o4711),
    uid: Some(70_000),
    gid: Some(70_001),
    atime: time(-1, 500_000_000),
    mtime: time(4_102_444_800, 999_999_999),
};

const NONE: AttributeUpdate = AttributeUpdate {
    permissions: None,
    uid: None,
    gid: None,
    atime: None,
    mtime: None,
};

fn set(
    l: &mut L<'_, '_, '_, '_, '_, '_>,
    n: u64,
    update: &AttributeUpdate,
    now: i64,
) -> Result<()> {
    let opens = &l.opens;
    let id = InodeId {
        group: 1,
        number: n,
    };
    let told = l.b.plan(|files, plan, _| {
        let is_open = |n| opens.is_open(n);
        Ok(names(files, &is_open).set_attributes(plan, id, update, at(now))?)
    })?;
    l.state().inodes[&n].check(&told);
    Ok(())
}

/// A size and attributes, and what the operation tells about the file.
fn both(
    l: &mut L<'_, '_, '_, '_, '_, '_>,
    number: u64,
    size: u64,
    update: &AttributeUpdate,
    now: i64,
) -> Result<(Truncated, InodeRecord)> {
    let handle = &l.handles[&number][0];
    let opens = &mut l.opens;
    let done = l.b.plan(|files, plan, _| {
        let file = opens.file(handle).unwrap();
        files.truncate_with(plan, file, size, update, at(now))
    });
    l.opens.settle();
    l.worker.wake();
    done
}

fn size(
    l: &mut L<'_, '_, '_, '_, '_, '_>,
    number: u64,
    size: u64,
    update: &AttributeUpdate,
    now: i64,
) -> Result<Truncated> {
    let (done, told) = both(l, number, size, update, now)?;
    l.state().inodes[&number].check(&told);
    Ok(done)
}

/// `ALL` in a record that a change at `now` has reached.
fn changed(old: &Rec, size: u64, now: i64) -> Rec {
    Rec {
        mode: 0o104_711,
        uid: 70_000,
        gid: 70_001,
        size,
        times: [
            (-1, 500_000_000),
            (4_102_444_800, 999_999_999),
            (now, 5),
            old.times[3],
        ],
        change: old.change + 1,
        ..old.clone()
    }
}

/// The first transaction of a truncate has all of the request, whether more are needed or
/// not. A refused one has nothing of it, and the plan keeps what it had.
#[test]
fn a_size_and_attributes_are_one_change() {
    for mode in MODES {
        let (image, ctx) = started(900, mode, 0);
        let ((), image) = lab(&image, &ctx, mode, |l| {
            let (a, b) = (l.make("a"), l.make("b"));
            l.open(a);
            l.open(b);
            // Two files that grow in turn, so that a truncate frees many extents.
            for i in 0..60 {
                for n in [a, b] {
                    l.run(n, &FileOp::Write(i * BLOCK, vec![i as u8; 4096]));
                }
            }
            l.b.w.checkpoint();
            l.b.w.sheets = Sheets::new(250, 22);

            // Refused: nothing at all has changed, and no device call but reads.
            let old = l.state();
            let calls = (mutations(l.b.w.device.trace()), l.b.w.writer.newest());
            let wrong = AttributeUpdate {
                atime: time(1, 1_000_000_000),
                ..ALL
            };
            let refused = size(l, a, 5, &wrong, 200);
            assert_eq!(
                refused,
                Err(FileError::Inode(NameError::Attributes)),
                "{mode:?}"
            );
            let large = size(l, a, u64::MAX, &ALL, 200);
            assert_eq!(large, Err(FileError::TooLarge));
            let now = (mutations(l.b.w.device.trace()), l.b.w.writer.newest());
            assert_eq!(now, calls);
            assert!(l.state() == old);

            // The same behind something that the plan has done.
            let handle = &l.handles[&a][0];
            let opens = &mut l.opens;
            l.b.plan(|files, plan, _| {
                let id = InodeId {
                    group: 1,
                    number: b,
                };
                let busy = |_| true;
                names(files, &busy).set_attributes(plan, id, &ALL, at(201))?;
                let images = plan.images();
                let file = opens.file(handle).unwrap();
                let refused = files.truncate_with(plan, file, 5, &wrong, at(201));
                assert_eq!(refused, Err(FileError::Inode(NameError::Attributes)));
                assert_eq!(plan.images(), images);
                Ok(())
            })
            .unwrap();
            l.opens.settle();
            let state = l.state();
            assert_eq!(state.inodes[&a], old.inodes[&a]);
            assert_eq!(state.inodes[&b], changed(&old.inodes[&b], 60 * BLOCK, 201));

            // Several transactions. The first has everything that anybody can see.
            let before = l.state().inodes[&a].clone();
            assert_eq!(size(l, a, 5, &ALL, 202), Ok(Truncated::Pending), "{mode:?}");
            assert!(l.b.last.images <= usize::from(Operation::TruncateStep.images()));
            let state = l.state();
            let mut want = changed(&before, 5, 202);
            want.blocks = state.inodes[&a].blocks;
            want.tree = state.inodes[&a].tree;
            assert_eq!(state.inodes[&a], want);
            assert!(state.orphans.contains_key(&a));
            let mut steps = 0;
            while l.reclaim().unwrap() != Reclaimed::Idle {
                steps += 1;
                let r = l.state().inodes[&a].clone();
                want.blocks = r.blocks;
                want.tree = r.tree;
                assert_eq!(r, want, "the rest changes no attribute");
            }
            assert!(steps > 1);
            assert_eq!(want.blocks, 1);
            assert_eq!(l.read(a, 0, 0, 9).unwrap(), [0; 5]);

            // The same size: a change of attributes alone, or none at all. Without a time
            // of the caller's the modification time stays.
            let calls = l.b.w.writer.newest();
            assert_eq!(size(l, a, 5, &NONE, 203), Ok(Truncated::Done));
            assert_eq!(l.b.w.writer.newest(), calls);
            assert_eq!(l.state().inodes[&a], want);
            let mode_only = AttributeUpdate {
                permissions: Some(0),
                ..NONE
            };
            assert_eq!(size(l, a, 5, &mode_only, 204), Ok(Truncated::Done));
            want.mode = 0o100_000;
            want.times[2] = (204, 5);
            want.change += 1;
            assert_eq!(l.state().inodes[&a], want);

            // Longer, past 4 GiB, without a block more.
            let far = (1 << 32) + 77;
            assert_eq!(size(l, a, far, &ALL, 205), Ok(Truncated::Done));
            assert_eq!(l.state().inodes[&a], changed(&want, far, 205));
            assert_eq!(l.read(a, 0, 0, 9).unwrap(), [0; 9]);
            assert_eq!(l.read(a, 0, far - 3, 9).unwrap(), [0; 3]);
        });
        recovered(&image, &ctx);
    }
}

/// An inode that has lost its last name goes on changing as long as somebody has it open,
/// and never comes back after that.
#[test]
fn an_inode_without_a_name() {
    for mode in MODES {
        let (image, ctx) = started(600, mode, 0);
        lab(&image, &ctx, mode, |l| {
            let a = l.make("a");
            l.open(a);
            l.run(a, &FileOp::Write(0, vec![7; 9_000]));
            l.name(&Op::Mkdir(1, b"d".to_vec())).unwrap();
            let dir = a + 1;
            l.try_open(dir).unwrap();
            l.name(&unlink("a")).unwrap();
            l.name(&Op::Rmdir(1, b"d".to_vec())).unwrap();
            for (n, kind) in [(a, 0o100_000), (dir, 0o040_000)] {
                set(l, n, &ALL, 300).unwrap();
                let r = l.state().inodes[&n].clone();
                assert_eq!((r.mode, r.links), (kind | 0o4711, 0));
                assert_eq!(r.times[2].0, 300);
            }
            assert_eq!(size(l, a, 10, &ALL, 301), Ok(Truncated::Done));
            assert_eq!(l.read(a, 0, 0, 20).unwrap(), [7; 10]);
            l.close(a);
            l.close(dir);
            let before = l.b.w.writer.newest();
            for n in [a, dir] {
                let gone = set(l, n, &ALL, 302);
                assert_eq!(gone, Err(FileError::Inode(NameError::NotFound)));
            }
            assert_eq!(l.b.w.writer.newest(), before);
            l.finish();
            assert_eq!(l.state().inodes.len(), 1);
        });
    }
}

/// No block is left for a create or a write. Attributes change all the same, with one image
/// and without a block, on the way to a truncate that gives space back.
#[test]
fn a_full_group_changes_attributes() {
    for mode in MODES {
        let (image, ctx) = clean(300, mode, 0);
        let ((), image) = lab_with(&image, &ctx, mode, 200, |l| {
            let full = |e: &FileError<SimError>| {
                matches!(
                    e,
                    FileError::Inode(NameError::Plan(PlanError::NoSpace { .. }))
                )
            };
            let f = l.make("f");
            l.open(f);
            let mut at_block = 0;
            loop {
                match l.chunk(f, &FileOp::Write(at_block * BLOCK, vec![9; 4096])) {
                    Ok(_) => at_block += 1,
                    Err(e) => {
                        assert!(full(&e), "{e:?}");
                        l.b.w.checkpoint();
                        if l.chunk(f, &FileOp::Write(at_block * BLOCK, vec![9; 4096]))
                            .is_err()
                        {
                            break;
                        }
                        at_block += 1;
                    }
                }
            }
            // Names take the share of the trees.
            let mut more = 0;
            let error = loop {
                match l.name(&Op::Create(1, name(more, 255))) {
                    Ok(_) => more += 1,
                    Err(e) => break e,
                }
            };
            assert!(full(&error), "{error:?}");
            l.b.w.checkpoint();
            assert!(full(&l.name(&Op::Create(1, name(more, 255))).unwrap_err()));
            let before = l.state();
            let last = *before.inodes.keys().last().unwrap();
            for n in [1, f, last] {
                set(l, n, &ALL, 400).unwrap();
                assert_eq!(l.b.last.images, 1);
                let cost = l.b.w.last;
                assert_eq!((cost.allocated, cost.freed), (0, 0));
            }
            let state = l.state();
            assert_eq!(state.used, before.used);
            assert_eq!(size(l, f, 0, &ALL, 401), Ok(Truncated::Done));
            l.b.w.checkpoint();
            l.name(&Op::Create(1, name(more, 255))).unwrap();
            println!("FULL,{mode:?},names={more},data blocks={at_block}");
        });
        recovered(&image, &ctx);
    }
}

/// `state` after a truncate of file 2 to 5,000 bytes with `ALL` at `now`. The file has a
/// block at each even place, so only the first one stays, and its map fits in the inode.
fn after_both(old: &State, now: i64) -> State {
    let mut state = old.clone();
    let file = state.files.get_mut(&2).unwrap();
    let kept: Vec<_> = file.items.iter().filter(|i| i.0 < 2).copied().collect();
    assert_eq!((kept.len(), kept[0].0, kept[0].2), (1, 0, 1));
    for item in file.items.iter().filter(|i| i.0 >= 2) {
        assert!((item.1..item.1 + u64::from(item.2)).all(|b| state.used.remove(&b)));
    }
    assert_eq!(file.tree_blocks, file.leaf_blocks.len() as u64);
    assert!(file.leaf_blocks.iter().all(|b| state.used.remove(b)));
    *file = Mapped {
        cells: file
            .cells
            .range(..2)
            .map(|(b, c)| (*b, c.clone()))
            .collect(),
        items: kept,
        ..Mapped::default()
    };
    let r = state.inodes.get_mut(&2).unwrap();
    *r = changed(r, 5_000, now);
    (r.blocks, r.tree) = (1, None);
    state
}

/// Each device call of a combined request fails once, before or after its effect. The file
/// is as before or as asked for, never something between, and only a failure before the
/// first write lets the group go on. Then the same request works later. What is expected
/// is worked out from the state at rest: record, map, contents and used blocks.
#[test]
fn a_combined_request_on_a_failing_device() {
    for mode in MODES {
        let (image, ctx) = started(600, mode, 0);
        let (old, image) = lab(&image, &ctx, mode, |l| {
            let a = l.make("a");
            l.open(a);
            for i in 0..9 {
                l.run(a, &FileOp::Write(2 * i * BLOCK, vec![3; 4096]));
            }
            l.b.w.checkpoint();
            l.state()
        });
        assert_eq!(old.used.len(), 2 + 9 + old.files[&2].tree_blocks as usize);
        assert!(old.files[&2].tree_blocks > 0);
        let expected = Expected {
            first: after_both(&old, 500),
            retry: after_both(&old, 501),
            old,
        };
        let edit = |state: &State, f: &dyn Fn(&mut State)| {
            let mut state = state.clone();
            f(&mut state);
            state
        };
        let lost = *expected
            .old
            .used
            .difference(&expected.first.used)
            .next()
            .unwrap();
        expected.check(&[
            (
                "the size alone",
                edit(&expected.old, &|s| {
                    s.inodes.get_mut(&2).unwrap().size = 5_000;
                }),
            ),
            (
                "the attributes alone",
                edit(&expected.old, &|s| {
                    let r = s.inodes.get_mut(&2).unwrap();
                    *r = changed(r, r.size, 500);
                }),
            ),
            (
                "the time of nothing",
                edit(&expected.first, &|s| {
                    s.inodes.get_mut(&2).unwrap().times[2].0 = 499;
                }),
            ),
            (
                "a block too many",
                edit(&expected.first, &|s| {
                    s.inodes.get_mut(&2).unwrap().blocks = 2;
                }),
            ),
            (
                "a block of nobody",
                edit(&expected.first, &|s| {
                    s.used.insert(lost);
                }),
            ),
            (
                "the old map",
                edit(&expected.first, &|s| {
                    s.files.insert(2, expected.old.files[&2].clone());
                }),
            ),
        ]);
        let mut tally = Tally::default();
        for edge in [Edge::Before, Edge::After] {
            for nth in 0.. {
                let what = format!("{mode:?} {edge:?} {nth}");
                let mut last = End::First;
                for again in [true, false] {
                    let (end, left) = lab(&image, &ctx, mode, |l| {
                        l.open(2);
                        let from = l.b.w.device.trace().len();
                        l.b.w.device.inject_at(from + nth, Fault::Io(edge)).unwrap();
                        let result = both(l, 2, 5_000, &ALL, 500);
                        let hit = l.b.w.device.trace().len() > from + nth;
                        let wrote = mutations(&l.b.w.device.trace()[from..]) > 0;
                        assert_eq!(result.is_err(), hit, "{what}: {result:?}");
                        assert_eq!(l.b.w.writer.is_stopped(), hit && wrote, "{what}");
                        let done = |told: Result<(Truncated, InodeRecord)>, want: &State| {
                            let (done, told) = told.unwrap();
                            assert_eq!(done, Truncated::Done);
                            want.inodes[&2].check(&told);
                        };
                        if !hit {
                            done(result, &expected.first);
                            return End::First;
                        }
                        if wrote {
                            return End::Unresolved;
                        }
                        assert!(l.state() == expected.old, "{what}");
                        if !again {
                            return End::Refused;
                        }
                        done(both(l, 2, 5_000, &ALL, 501), &expected.retry);
                        assert!(l.state() == expected.retry, "{what}");
                        End::Retry
                    });
                    let (found, left) = recovered(&left, &ctx);
                    expected.judge(end, &found, &mut tally, &what);
                    // The same bytes through the operation that reads files.
                    lab(&left, &ctx, mode, |l| {
                        l.try_open(2).unwrap();
                        let is_old = found == expected.old;
                        let mut want = vec![3; 4096];
                        want.resize(if is_old { 8_192 } else { 5_000 }, 0);
                        assert_eq!(l.read(2, 0, 0, 8_192).unwrap(), want, "{what}");
                    });
                    last = end;
                }
                if last == End::First {
                    break;
                }
            }
        }
        println!("COMBINED FAULTS,{mode:?},{tally:?}");
        assert!(tally.retry > 0 && tally.retry == tally.refused);
        assert_eq!((tally.first, tally.kept), (4, 2));
        assert!(tally.lost > 4);
    }
}

/// The table of the times in `doc/posix1.md` for changes of contents. Seconds of access,
/// modification and change time, and the steps of the counter.
#[test]
fn times_of_changes_to_contents() {
    const MODE: Mode = MODES[0];
    let (image, ctx) = started(600, MODE, 0);
    lab(&image, &ctx, MODE, |l| {
        let a = l.make("a");
        l.open(a);
        let made = l.state().inodes[&a].times[3];
        let ops = [
            ("write", FileOp::Write(0, vec![1; 9_000]), true),
            ("write nothing", FileOp::Write(0, vec![]), false),
            ("reserve", FileOp::Preallocate(9_000, 9_000, false), true),
            ("punch", FileOp::Punch(0, 4_096), true),
            ("punch a hole", FileOp::Punch(0, 4_096), false),
            ("zero", FileOp::Zero(5_000, 100, true), true),
            ("shorter", FileOp::Truncate(6_000), true),
            ("equal", FileOp::Truncate(6_000), false),
            ("longer", FileOp::Truncate(7_000), true),
        ];
        for (what, op, changes) in ops {
            set(l, a, &ALL, 600).unwrap();
            let old = l.state().inodes[&a].clone();
            l.run(a, &op);
            let clock = l.b.w.clock;
            let r = l.state().inodes[&a].clone();
            assert_eq!(r.times[0], old.times[0], "{what}: noatime");
            assert_eq!(r.times[3], made, "{what}");
            assert_eq!((r.mode, r.uid, r.gid), (old.mode, old.uid, old.gid));
            if changes {
                assert_eq!(r.times[1..3], [(clock, 5); 2], "{what}");
                assert_eq!(r.change, old.change + 1, "{what}");
            } else {
                assert_eq!(r, old, "{what}");
            }
        }
        let special = attributes(700);
        let opens = &l.opens;
        let id = InodeId {
            group: 1,
            number: 1,
        };
        let made = l.b.plan(|files, plan, _| {
            let is_open = |n| opens.is_open(n);
            let mut names = names(files, &is_open);
            Ok(names.create(plan, id, b"p", NewInode::Fifo, &special, at(700))?)
        });
        // A FIFO has no contents to change.
        l.try_open(made.unwrap().number).unwrap();
        let refused = size(l, a + 1, 0, &ALL, 701);
        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(l.state().inodes[&(a + 1)].change, 1);
    });
}

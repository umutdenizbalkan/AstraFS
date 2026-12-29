// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Changes of attributes and inodes without contents (AFS-POSIX1): what they cost, what is
//! refused, and records at the limits. The crash matrix has the times of each operation.

use crate::{
    deep::full_paths,
    model::Model,
    review::{check_stopped, check_usable, edit_inode},
    rig::mutations,
    verdicts::{End, Expected, Tally},
    world::{ORDERS, Op, Rec, State, World, at, attributes, fresh, name, on, recovered, state_of},
};
use astrafs_core::format2::{
    alloc::{Operation, PlanError},
    attributes::AttributeUpdate,
    dir::entry_key,
    inode::{Device, Timestamp},
    journal::writer::WriteError,
    names::{InodeId, NameError, inode},
    namespace::{Attributes, NewInode},
};
use astrafs_simulator::{Edge, Fault, Operation as Call, SimError, Simulator};

type W<'w, 'a, 'l> = World<'w, 'a, 'l, Simulator>;
type Done0 = Result<(), NameError<SimError>>;

fn is_read(call: &Call) -> bool {
    matches!(call, Call::Read(_))
}

fn id(number: u64) -> InodeId {
    InodeId { group: 1, number }
}

const fn time(seconds: i64, nanoseconds: u32) -> Option<Timestamp> {
    Some(Timestamp {
        seconds,
        nanoseconds,
    })
}

const ALL: AttributeUpdate = AttributeUpdate {
    permissions: Some(0o7421),
    uid: Some(70_000),
    gid: Some(u32::MAX - 1),
    atime: time(-1, 500_000_000),
    mtime: time(1 << 40, 999_999_999),
};

const NONE: AttributeUpdate = AttributeUpdate {
    permissions: None,
    uid: None,
    gid: None,
    atime: None,
    mtime: None,
};

fn set(w: &mut W<'_, '_, '_>, number: u64, update: &AttributeUpdate, now: i64) -> Done0 {
    let told = w.plan(|ns, plan| ns.set_attributes(plan, id(number), update, at(now)))?;
    w.state().inodes[&number].check(&told);
    Ok(())
}

/// One image, whatever the height of the tree and whichever inode it is. The count is that
/// of the commit, not of the plan's budget.
#[test]
fn an_attribute_change_logs_one_block() {
    assert_eq!(Operation::AttributeChange.images(), 1);
    assert_eq!(Operation::Create.images(), 54);
    assert_eq!(Operation::LongSymlink.images(), 56);
    assert_eq!(Operation::WriteChunk.images(), 98);
    assert_eq!(Operation::TruncateStep.images(), 195);
    for level in [1, 3, 7] {
        let (image, ctx, _) = full_paths(level);
        let before = state_of(&image, &ctx);
        assert_eq!(before.inode_root.1, level);
        let last = *before.inodes.keys().last().unwrap();
        let (after, image) = on(&image, &ctx, ORDERS[0], |w| {
            for number in [1, 2, last / 2, last] {
                let sequence = w.writer.newest();
                let writes = mutations(w.device.trace());
                set(w, number, &ALL, 50).unwrap();
                assert_eq!(w.writer.newest(), sequence + 1);
                let writes = mutations(w.device.trace()) - writes;
                assert_eq!(writes, 3);
                assert_eq!((w.last.images, w.last.allocated, w.last.freed), (1, 0, 0));
                println!(
                    "ATTRIBUTES,height={},inode={number},images=1,writes and flushes={writes},blocks read={}",
                    level + 1,
                    w.last.walks.visits
                );
            }
            w.state()
        });
        assert_eq!(recovered(&image, &ctx).0, after);
        // Only the named fields of these four have changed.
        assert_eq!(after.used, before.used);
        assert_eq!(after.names, before.names);
        for (number, old) in &before.inodes {
            let mut want = old.clone();
            if [1, 2, last / 2, last].contains(number) {
                want.mode = old.mode & 0o170_000 | 0o7421;
                (want.uid, want.gid) = (70_000, u32::MAX - 1);
                want.times[0] = (-1, 500_000_000);
                want.times[1] = (1 << 40, 999_999_999);
                want.times[2] = (50, 5);
                want.change += 1;
            }
            assert_eq!(after.inodes[number], want, "inode {number}");
        }
    }
}

/// Each new kind costs what a file costs, and has the type that was asked for.
#[test]
fn special_files_cost_what_a_file_costs() {
    let device = |major, minor| Device::new(major, minor).unwrap();
    let kinds = [
        (NewInode::File, 0o100_000, 8, 0),
        (NewInode::Fifo, 0o010_000, 1, 0),
        (NewInode::Socket, 0o140_000, 12, 0),
        (NewInode::CharDevice(device(0, 0)), 0o020_000, 2, 0),
        (
            NewInode::CharDevice(device(4_095, 1_048_575)),
            0o020_000,
            2,
            0x000f_ffff_0000_0fff,
        ),
        (
            NewInode::BlockDevice(device(259, 65_537)),
            0o060_000,
            6,
            0x0001_0001_0000_0103,
        ),
    ];
    for order in ORDERS {
        let (image, ctx) = fresh(400, order);
        let (state, image) = on(&image, &ctx, order, |w| {
            for (i, (new, mode, kind, word)) in kinds.into_iter().enumerate() {
                let tag = [b'n', b'0' + i as u8];
                let given = Attributes {
                    permissions: 0o7777,
                    uid: 5,
                    gid: 6,
                };
                let made = w.plan(|ns, plan| ns.create(plan, id(1), &tag, new, &given, at(9)));
                let number = made.unwrap().number;
                // Both leaves and the anchor. The first name also takes a bit.
                let images = w.last.images;
                assert_eq!(images, if i == 0 { 4 } else { 3 }, "{new:?}");
                let r = w.state().inodes[&number].clone();
                assert_eq!((r.mode, r.parent), (mode | 0o7777, word));
                assert_eq!((r.links, r.size, r.blocks), (1, 0, 0));
                let key = entry_key(&ctx.hash_key, &tag, 0).unwrap();
                assert_eq!(w.state().names[&1][&key].kind, kind);
            }
            w.state()
        });
        assert_eq!(recovered(&image, &ctx).0, state);
        on(&image, &ctx, order, |w| {
            for i in 0..kinds.len() as u8 {
                w.run(&Op::Unlink(1, vec![b'n', b'0' + i])).unwrap();
            }
            let state = w.state();
            assert_eq!((state.inodes.len(), state.orphans.len()), (1, 0));
        });
    }
}

/// An inode is its number and its generation. Neither changes with attributes, links or
/// names, and a number never comes back.
#[test]
fn the_generation_stays() {
    let (image, ctx) = fresh(400, ORDERS[0]);
    let b = |n: &str| n.as_bytes().to_vec();
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        w.make(Op::Create(1, b("a")));
        w.make(Op::Create(1, b("A")));
        w.make(Op::Mkdir(1, b("d")));
        let made = w.state();
        assert!(made.inodes[&2].generation < made.inodes[&3].generation);
        // Names that differ in the case alone have different inodes.
        set(w, 2, &ALL, 20).unwrap();
        let state = w.state();
        assert_eq!(state.inodes[&3], made.inodes[&3]);
        assert_ne!(state.inodes[&2], made.inodes[&2]);
        w.run(&Op::Link(2, 4, b("b"))).unwrap();
        w.run(&Op::Rename(1, b("a"), 1, b("A"), true)).unwrap();
        w.run(&Op::Unlink(1, b("A"))).unwrap();
        w.checkpoint();
        assert_eq!(w.state().inodes[&2].generation, made.inodes[&2].generation);
        assert_eq!(set(w, 3, &ALL, 21), Err(NameError::NotFound));
        assert_eq!(w.make(Op::Create(1, b("a"))), 5);
    });
    let (state, _) = recovered(&image, &ctx);
    let entry = lookup(&state, 4, b"b");
    assert_eq!(entry, 2);
    let (r, new) = (&state.inodes[&2], &state.inodes[&5]);
    assert_eq!((r.mode, r.uid, r.links), (0o107_421, 70_000, 1));
    assert!(new.generation > r.generation);
}

fn lookup(state: &crate::world::State, dir: u64, name: &[u8]) -> u64 {
    state.find(dir, name).unwrap().1.inode
}

/// An explicit time that is the old one is still a change. Omitting everything is none.
#[test]
fn an_equal_value_is_a_change_and_an_empty_update_is_not() {
    let (image, ctx) = fresh(400, ORDERS[0]);
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        let file = w.make(Op::Create(1, name(1, 9)));
        let old = w.state();
        let r = &old.inodes[&file];
        let same = AttributeUpdate {
            mtime: time(r.times[1].0, r.times[1].1),
            ..NONE
        };
        let before = (w.writer.newest(), mutations(w.device.trace()));
        set(w, file, &NONE, 60).unwrap();
        assert_eq!((w.writer.newest(), mutations(w.device.trace())), before);
        assert_eq!(w.last.images, 0);
        assert!(w.state() == old);
        set(w, file, &same, 61).unwrap();
        let mut want = r.clone();
        want.times[2] = (61, 5);
        want.change += 1;
        assert_eq!(w.state().inodes[&file], want);
        // The clock can go back, and nothing repairs that.
        set(w, file, &same, -7).unwrap();
        want.times[2] = (-7, 5);
        want.change += 1;
        assert_eq!(w.state().inodes[&file], want);
    });
    recovered(&image, &ctx);
}

/// The counter counts operations and not transactions. A plan that makes a file and changes
/// it at once is one commit, and the parent changes once.
#[test]
fn the_counter_counts_operations() {
    let (image, ctx) = fresh(400, ORDERS[0]);
    let ((file, made), image) = on(&image, &ctx, ORDERS[0], |w| {
        let root = w.state().inodes[&1].change;
        let newest = w.writer.newest();
        let made = w.plan(|ns, plan| {
            let given = attributes(60);
            let made = ns.create(plan, id(1), b"new", NewInode::File, &given, at(60))?;
            let id = id(made.number);
            ns.set_attributes(plan, id, &ALL, at(61))?;
            Ok(made)
        });
        let made = made.unwrap();
        assert_eq!(w.writer.newest(), newest + 1, "one transaction");
        let state = w.state();
        assert_eq!(state.inodes[&1].change, root + 1);
        assert_eq!(state.inodes[&made.number].change, made.change + 1);
        (made.number, made)
    });
    let r = &recovered(&image, &ctx).0.inodes[&file];
    assert_eq!((r.change, r.times[2]), (made.change + 1, (61, 5)));
    assert_eq!(r.generation, made.generation);
}

/// The counter tells one state from the next one. At its end it starts again at 0.
#[test]
fn the_change_counter_wraps() {
    let (image, ctx) = fresh(400, ORDERS[0]);
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        let file = w.make(Op::Create(1, name(1, 9)));
        w.edit(|ns, plan| {
            edit_inode(ns, plan, file, |r| {
                r[104..112].copy_from_slice(&(u64::MAX - 1).to_le_bytes());
            });
        });
        for want in [u64::MAX, 0, 1] {
            set(w, file, &ALL, 70).unwrap();
            assert_eq!(w.state().inodes[&file].change, want);
        }
    });
    recovered(&image, &ctx);
}

/// What is wrong with a request comes out before anything changes, also in a plan that has
/// done something else before.
#[test]
fn a_refusal_changes_nothing_and_keeps_the_plan() {
    let bad = [
        AttributeUpdate {
            permissions: Some(0o10_000),
            ..ALL
        },
        AttributeUpdate {
            atime: time(0, 1_000_000_000),
            ..ALL
        },
        AttributeUpdate {
            mtime: time(i64::MIN, u32::MAX),
            ..ALL
        },
    ];
    let (image, ctx) = fresh(400, ORDERS[0]);
    on(&image, &ctx, ORDERS[0], |w| {
        let file = w.make(Op::Create(1, name(1, 9)));
        let old = w.state();
        let trace = w.device.trace().len();
        for update in bad {
            assert_eq!(set(w, file, &update, 5), Err(NameError::Attributes));
        }
        let late = w.plan(|ns, plan| {
            let now = Timestamp {
                seconds: 0,
                nanoseconds: 1_000_000_000,
            };
            ns.set_attributes(plan, id(file), &ALL, now)
        });
        assert_eq!(late, Err(NameError::Attributes));
        for number in [99, u64::MAX] {
            assert_eq!(set(w, number, &ALL, 5), Err(NameError::NotFound));
        }
        let trace = &w.device.trace()[trace..];
        assert!(trace.iter().all(is_read), "{trace:?}");
        assert!(w.state() == old);

        let sequence = w.writer.newest();
        let given = attributes(80);
        w.plan(|ns, plan| {
            let made = ns.create(plan, id(1), b"kept", NewInode::Fifo, &given, at(80))?;
            let made = id(made.number);
            let images = plan.images();
            let refused = ns.set_attributes(plan, made, &bad[0], at(80));
            assert_eq!(refused, Err(NameError::Attributes));
            assert_eq!(plan.images(), images);
            ns.set_attributes(plan, made, &ALL, at(81))
        })
        .unwrap();
        assert_eq!(w.writer.newest(), sequence + 1);
        let state = w.state();
        let r = &state.inodes[&lookup(&state, 1, b"kept")];
        assert_eq!((r.mode, r.change, r.times[2].0), (0o017_421, 2, 81));
    });
}

/// The record 30 as `ALL` leaves it at `now`, in a state with nothing else changed.
fn after_all(old: &State, now: i64) -> State {
    let mut state = old.clone();
    let r = state.inodes.get_mut(&30).unwrap();
    r.mode = 0o107_421;
    (r.uid, r.gid) = (70_000, u32::MAX - 1);
    r.times[0] = (-1, 500_000_000);
    r.times[1] = (1 << 40, 999_999_999);
    r.times[2] = (now, 5);
    r.change += 1;
    state
}

/// A device that fails at any call of the change, before or after the effect. A refusal
/// before the first write leaves the group usable, and the same change works later. After
/// it the group stops, and a recovery finds one of the two states. Every other state is
/// wrong, and after a success also the old one.
#[test]
fn a_failing_device() {
    for order in ORDERS {
        let (image, ctx) = fresh(400, order);
        let (old, image) = on(&image, &ctx, order, |w| {
            for i in 0..40 {
                w.make(Op::Create(1, name(i, 9)));
            }
            w.checkpoint();
            w.state()
        });
        let expected = Expected {
            first: after_all(&old, 90),
            retry: after_all(&old, 91),
            old,
        };
        let edit = |state: &State, f: &dyn Fn(&mut Rec)| {
            let mut state = state.clone();
            f(state.inodes.get_mut(&30).unwrap());
            state
        };
        expected.check(&[
            (
                "a mixed record",
                edit(&expected.old, &|r| r.mode = 0o107_421),
            ),
            (
                "the time of nothing",
                edit(&expected.first, &|r| r.times[2].0 = 89),
            ),
            (
                "no new time",
                edit(&expected.first, &|r| {
                    r.times[2] = expected.old.inodes[&30].times[2]
                }),
            ),
            ("counted twice", edit(&expected.first, &|r| r.change += 1)),
        ]);
        let mut tally = Tally::default();
        for edge in [Edge::Before, Edge::After] {
            for nth in 0.. {
                let what = format!("{order:?} {edge:?} {nth}");
                // Whether the caller tries again, or the power goes.
                let mut ends = vec![];
                for again in [true, false] {
                    let (end, left) = on(&image, &ctx, order, |w| {
                        let from = w.device.trace().len();
                        w.device.inject_at(from + nth, Fault::Io(edge)).unwrap();
                        let update = |w: &mut W<'_, '_, '_>, now| {
                            w.plan(|ns, plan| ns.set_attributes(plan, id(30), &ALL, at(now)))
                        };
                        let result = update(w, 90);
                        let trace = &w.device.trace()[from..];
                        let wrote = !trace.iter().all(is_read);
                        let hit = trace.len() > nth;
                        assert_eq!(result.is_err(), hit, "{what}: {result:?}");
                        match result {
                            Ok(told) => {
                                expected.first.inodes[&30].check(&told);
                                End::First
                            }
                            Err(error) if !wrote => {
                                assert!(matches!(error, NameError::View(_)), "{error:?}");
                                assert!(!w.writer.is_stopped());
                                if !again {
                                    return End::Refused;
                                }
                                let told = update(w, 91).unwrap();
                                expected.retry.inodes[&30].check(&told);
                                assert!(w.state() == expected.retry, "{what}");
                                End::Retry
                            }
                            Err(error) => {
                                assert!(
                                    matches!(
                                        error,
                                        NameError::Plan(PlanError::Write(WriteError::Io { .. }))
                                    ),
                                    "{what}: {error:?}"
                                );
                                check_stopped(w, "after a write error");
                                End::Unresolved
                            }
                        }
                    });
                    let (found, left) = recovered(&left, &ctx);
                    expected.judge(end, &found, &mut tally, &what);
                    if end == End::Retry {
                        // The group is as good as before.
                        on(&left, &ctx, order, |w| {
                            check_usable(w, &Op::Create(1, b"next".to_vec()), &what);
                        });
                    }
                    ends.push(end);
                }
                if ends[0] == End::First {
                    break;
                }
            }
        }
        println!("ATTRIBUTE FAULTS,{order:?},{tally:?}");
        assert!(tally.retry > 0 && tally.retry == tally.refused);
        // Twice for each edge. Two writes and a flush, of which only the flush that comes
        // back with an error can have been one.
        assert_eq!((tally.first, tally.lost, tally.kept), (4, 10, 2));
    }
}

/// A bad device number is found when somebody asks for it. The leaf that holds it and all
/// its other inodes stay readable, and the inode can be renamed and removed.
#[test]
fn a_bad_device_number_is_the_problem_of_one_inode() {
    let (image, ctx) = fresh(400, ORDERS[0]);
    for word in [0x1000u64, 1 << 52, u64::MAX] {
        on(&image, &ctx, ORDERS[0], |w| {
            let null = NewInode::CharDevice(Device::new(1, 3).unwrap());
            let given = attributes(10);
            let made = w.plan(|ns, plan| ns.create(plan, id(1), b"null", null, &given, at(10)));
            let made = made.unwrap().number;
            let other = w.make(Op::Create(1, b"other".to_vec()));
            w.edit(|ns, plan| {
                edit_inode(ns, plan, made, |r| {
                    r[112..120].copy_from_slice(&word.to_le_bytes());
                });
            });
            let mut page = [0; 4096];
            let r = inode(&mut w.view(), made, &mut page).unwrap().unwrap();
            assert!(r.device().is_err());
            let r = inode(&mut w.view(), other, &mut page).unwrap().unwrap();
            assert_eq!(r.number, other);
            assert_eq!(lookup(&w.state(), 1, b"null"), made);
            set(w, made, &ALL, 11).unwrap();
            // The change did not touch the number.
            assert_eq!(w.state().inodes[&made].parent, word);
            w.run(&Op::Unlink(1, b"null".to_vec())).unwrap();
            assert!(!w.state().inodes.contains_key(&made));
        });
    }
    assert_eq!(Device::new(4_096, 0), None);
    assert_eq!(Device::new(0, 1 << 20), None);
}

/// The model of names, with attributes that do not disturb it.
#[test]
fn directories_keep_their_relations() {
    let (image, ctx) = fresh(600, ORDERS[0]);
    let mut model = Model::new();
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        let n = |s: &str| s.as_bytes().to_vec();
        let ops = [
            Op::Mkdir(1, n("a")),
            Op::Mkdir(2, n("b")),
            Op::Create(3, n("f")),
            Op::Rename(2, n("b"), 1, n("c"), true),
            Op::Link(4, 2, n("g")),
            Op::Rmdir(1, n("c")),
        ];
        for op in &ops {
            let done = w.run(op);
            let clock = w.clock;
            let want = model.apply(op, clock, w.writer.newest());
            match (done, want) {
                (Ok(done), Ok(want)) => assert_eq!(done, want),
                (Err(NameError::NotEmpty), Err(_)) => {}
                other => panic!("{op:?}: {other:?}"),
            }
            // Directory 2 changes its attributes all the time.
            if model.inodes.contains_key(&2) {
                set(w, 2, &ALL, 5_000 + clock).unwrap();
                let i = model.inodes.get_mut(&2).unwrap();
                i.change += 1;
                (i.times[0], i.times[1]) = (1 << 40, 5_000 + clock);
            }
            let state = w.state();
            for (number, i) in &model.inodes {
                let r = &state.inodes[number];
                let got = (r.links, r.change, r.times[1].0, r.times[2].0, r.times[3].0);
                let want = (i.links, i.change, i.times[0], i.times[1], i.times[2]);
                assert_eq!(got, want, "{op:?}, inode {number}");
            }
        }
        assert!(matches!(w.make(Op::Create(1, n("z"))), 5..));
    });
    recovered(&image, &ctx);
}

/// Whatever fits in a record can be a time.
#[test]
fn every_time_of_the_record() {
    let (image, ctx) = fresh(400, ORDERS[0]);
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        let file = w.make(Op::Create(1, name(1, 9)));
        for seconds in [i64::MIN, -1, 0, 1 << 31, 1 << 34, i64::MAX] {
            for nanoseconds in [0, 1, 999_999_999] {
                let update = AttributeUpdate {
                    atime: time(seconds, nanoseconds),
                    mtime: time(!seconds, nanoseconds),
                    ..NONE
                };
                set(w, file, &update, 5).unwrap();
                let r = w.state().inodes[&file].clone();
                assert_eq!(r.times[0], (seconds, nanoseconds));
                assert_eq!(r.times[1], (!seconds, nanoseconds));
                assert_eq!(r.times[2].0, 5);
                assert_eq!(r.mode, 0o100_640);
            }
        }
    });
    recovered(&image, &ctx);
}

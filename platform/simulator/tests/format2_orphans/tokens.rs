// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! An inode without a name belongs to the plan that has made it, in one admission of
//! one group (F8 of AFS-META2c-FIX3). A new ledger counts its plans from the start, so
//! after a restart a replacement can have the same local number of the plan, the inode
//! and the generation.

use crate::{
    bench::{MODES, Mode},
    desk::Sheets,
    lab::{Lab, lab, lab_with, names, table, unlink},
    model::FileOp,
    rig::{Heap, config},
    world::{at, attributes, check::verdict, recovered},
};
use astrafs_core::format2::{
    Context,
    alloc::{Plan, PlanError},
    error::{Field, Structure},
    fsck::Status,
    inode::InodeRecord,
    journal::writer::CommitOrder,
    mkfs::{Integrity, format},
    mutate::Workspace,
    names::{InodeId, NameError},
    namespace::{Namespace, NewInode},
    opens::{Opens, Unnamed},
    query::FileError,
    reclaim::Reclaimed,
};
use astrafs_simulator::{Image, SimError, Simulator};

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;

/// Volumes with two empty groups each.
pub fn volume(mode: Mode, id: u8) -> (Image, [Context; 2]) {
    let integrity = match mode.order {
        CommitOrder::DataCheck => Integrity::Experimental { data_check: true },
        CommitOrder::TwoFlush => mode.integrity,
    };
    let mut config = config(2 + 2 * (515 + 300), 2, 512, integrity);
    config.volume_id = [id; 16];
    let mut sim = Simulator::new(config.blocks).unwrap();
    let decoded = format(&mut sim, &config).unwrap();
    let contexts = [1, 2].map(|g| Context::new(&decoded, g).unwrap());
    (sim.into_durable(), contexts)
}

/// The first plan of a session makes an inode without a name. `f` gets the token before
/// the plan ends.
fn first_plan<R>(
    l: &mut L<'_, '_, '_, '_, '_, '_>,
    commits: bool,
    mode: Mode,
    f: impl FnOnce(&mut L<'_, '_, '_, '_, '_, '_>, &Plan<'_, Heap>, Unnamed) -> R,
) -> R {
    let mut sheets = Sheets::new(250, 64);
    let w = &mut *l.b.w;
    let need = Default::default();
    let mut plan = w
        .ledger
        .begin(w.device, w.writer, sheets.storage(), &need)
        .unwrap();
    let mut names = Namespace {
        device: &mut *w.device,
        writer: &*w.writer,
        ledger: &mut *w.ledger,
        work: &mut Box::<Workspace>::default(),
        is_open: &|_| false,
        counts: Default::default(),
    };
    let made = names
        .create_unnamed(&mut plan, &attributes(3), at(3))
        .unwrap();
    if commits {
        w.ledger
            .commit(w.device, w.writer, &mut plan, &[], mode.order)
            .unwrap();
    }
    let result = f(l, &plan, made);
    l.b.w.ledger.abort(plan);
    result
}

/// The token of a plan that never committed, from a session that ends with a power
/// loss.
fn lost(image: &Image, ctx: &Context, mode: Mode) -> (Unnamed, u64, Image) {
    let ((made, sequence), image) = lab(image, ctx, mode, |l| {
        first_plan(l, false, mode, |_, plan, made| (made, plan.sequence()))
    });
    (made, sequence, image)
}

/// Present `old` to the committed first plan of a new session. `occupied` tells whether
/// the inode of the replacement has its own first reference before or after that.
fn present(
    image: &Image,
    ctx: &Context,
    mode: Mode,
    (old, sequence): (Unnamed, u64),
    occupied: bool,
    what: &str,
) {
    let ((), image) = lab(image, ctx, mode, |l| {
        let number = old.id().number;
        let handles = first_plan(l, true, mode, |l, plan, made| {
            assert_eq!(made.id().number, number, "{what}: the same number");
            assert_eq!(plan.sequence(), sequence, "{what}: the same generation");
            let mut own = Some(made);
            let mut handles = Vec::new();
            let adopt = |l: &mut L<'_, '_, '_, '_, '_, '_>, token| {
                l.opens.adopt::<SimError, _, _>(l.b.w.writer, plan, token)
            };
            if occupied {
                handles.push(adopt(l, own.take().unwrap()).unwrap());
            }
            let taken = l.opens.len();
            let answer = adopt(l, old);
            println!(
                "TOKEN,{what},{mode:?},occupied={occupied},refused={}",
                answer.is_err()
            );
            assert_eq!(answer.unwrap_err(), NameError::NotFound, "{what}");
            // No place and no reference.
            assert_eq!(l.opens.len(), taken, "{what}");
            assert_eq!(l.opens.is_open(number), occupied, "{what}");
            // The replacement's own token still counts.
            if let Some(made) = own {
                handles.push(adopt(l, made).unwrap());
            }
            handles
        });
        l.handles.insert(number, handles);
        l.b.models.insert(number, Default::default());
        l.run(number, &FileOp::Write(9, vec![7; 9_000]));
        if ctx.group.id() == 1 {
            // The strangers of this check look into the first group.
            let before = l.state();
            l.check(&before);
        }
        assert_eq!(l.checked(), Reclaimed::Idle, "{what}: in use");
        // One reference in all, so the first close is the last one.
        assert!(l.close(number), "{what}: a reference is left");
        assert!(l.opens.is_empty());
        assert_eq!(l.finish_checked(), 1, "{what}");
        assert!(l.state().orphans.is_empty());
    });
    let (state, _) = recovered(&image, ctx);
    assert_eq!(state.inodes.len(), 1, "{what}");
}

#[test]
fn a_token_does_not_survive_a_restart() {
    for mode in MODES {
        for occupied in [false, true] {
            let (image, [ctx, _]) = volume(mode, 1);
            let (old, sequence, image) = lost(&image, &ctx, mode);
            let what = "another admission";
            present(&image, &ctx, mode, (old, sequence), occupied, what);
        }
    }
}

#[test]
fn a_token_is_for_one_group() {
    for mode in MODES {
        for occupied in [false, true] {
            let (image, [first, second]) = volume(mode, 1);
            let (old, sequence, image) = lost(&image, &first, mode);
            assert_eq!(old.id().group, 1);
            let what = "another group";
            present(&image, &second, mode, (old, sequence), occupied, what);
        }
    }
}

#[test]
fn a_token_is_for_one_volume() {
    for mode in MODES {
        for occupied in [false, true] {
            let (image, [ctx, _]) = volume(mode, 1);
            let (old, sequence, _) = lost(&image, &ctx, mode);
            let (image, [ctx, _]) = volume(mode, 2);
            let what = "another volume";
            present(&image, &ctx, mode, (old, sequence), occupied, what);
        }
    }
}

/// A token whose own plan has committed is good for that plan alone, also when the
/// table that is asked belongs to another admission, and it is good after later
/// commits.
#[test]
fn a_token_needs_its_plan_and_its_table() {
    for mode in MODES {
        let (image, [ctx, _]) = volume(mode, 1);
        let mut entries = crate::lab::table(4);
        lab(&image, &ctx, mode, |l| {
            let before = astrafs_core::format2::opens::Opens::new(&*l.b.w.writer, &mut entries);
            assert!(before.is_empty());
            let number = first_plan(l, true, mode, |l, plan, made| {
                // Other commits come between the commit and the adoption.
                l.make("other");
                let number = made.id().number;
                let writer = &*l.b.w.writer;
                let handle = l.opens.adopt::<SimError, _, _>(writer, plan, made).unwrap();
                l.handles.insert(number, vec![handle]);
                number
            });
            assert!(l.opens.is_open(number) && l.opens.len() == 1);
            assert!(l.close(number));
            assert_eq!(l.finish_checked(), 1);
        });
        // The table of an earlier admission.
        let mut old = {
            let mut held = None;
            lab(&image, &ctx, mode, |l| {
                let entries = Box::leak(crate::lab::table(4).into_boxed_slice());
                held = Some(astrafs_core::format2::opens::Opens::new(
                    &*l.b.w.writer,
                    entries,
                ));
            });
            held.unwrap()
        };
        let (_, image) = lab(&image, &ctx, mode, |_| ());
        lab(&image, &ctx, mode, |l| {
            first_plan(l, true, mode, |l, plan, made| {
                let writer = &*l.b.w.writer;
                let answer = old.adopt::<SimError, _, _>(writer, plan, made);
                assert_eq!(answer.unwrap_err(), NameError::NotFound);
                assert!(old.is_empty());
            });
            // Nobody has a reference, so the worker takes the inode.
            assert_eq!(l.finish_checked(), 1);
        });
    }
}

/// Who asks for the removal of an inode in the plan that has made it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asks {
    Inode,
    Search,
}

type Answer = Result<Reclaimed, FileError<SimError>>;

fn unnamed(l: &mut L<'_, '_, '_, '_, '_, '_>, plan: &mut Plan<'_, Heap>) -> Unnamed {
    l.call(|files, _, _| {
        let mut names = names(files, &|_| false);
        names.create_unnamed(plan, &attributes(3), at(3)).unwrap()
    })
}

fn asked(
    l: &mut L<'_, '_, '_, '_, '_, '_>,
    plan: &mut Plan<'_, Heap>,
    asks: Asks,
    number: u64,
) -> Answer {
    l.call(|files, opens, worker| match asks {
        Asks::Inode => files.reclaim_inode(plan, opens, number),
        Asks::Search => files.reclaim(plan, opens, worker),
    })
}

/// Adopt, and hold the answer against the committed trees: a handle only for an inode
/// that is there, with the generation of its plan and its orphan record. A refusal takes
/// no place. Both leave the reference `control` as it was.
fn adopted(
    l: &mut L<'_, '_, '_, '_, '_, '_>,
    plan: &Plan<'_, Heap>,
    token: Unnamed,
    control: u64,
    what: &str,
) -> bool {
    let number = token.id().number;
    let state = l.state();
    let lives = state.inodes.get(&number).is_some_and(|record| {
        assert_eq!((record.links, record.generation), (0, plan.sequence()));
        true
    });
    assert_eq!(state.orphans.get(&number), lives.then_some(&(1, 0)));
    let before = l.opens.len();
    let answer = l.opens.adopt::<SimError, _, _>(l.b.w.writer, plan, token);
    println!("TOKEN,{what},inode={number},committed={lives},adopt={answer:?}");
    assert_eq!(answer.is_ok(), lives, "{what}: a handle for nothing");
    match answer {
        Ok(handle) => {
            assert_eq!(handle.generation(), plan.sequence(), "{what}");
            l.handles.insert(number, vec![handle]);
            l.b.models.insert(number, Default::default());
        }
        Err(error) => assert_eq!(error, NameError::NotFound, "{what}"),
    }
    assert_eq!(l.opens.len(), before + usize::from(lives), "{what}");
    assert_eq!(l.opens.is_open(number), lives, "{what}");
    // One reference to the control, and it can have another.
    assert_eq!(l.handles[&control].len(), 1);
    l.open(control);
    assert!(!l.close(control), "{what}: the control");
    lives
}

/// The plan that makes an inode without a name also asks for its removal, which nobody
/// has a reference against yet. The inode stays until the plan has ended, so its token
/// is good after the commit. `second` is a token of the same plan that no call named.
#[test]
fn a_plan_does_not_remove_what_it_has_made() {
    for mode in MODES {
        for asks in [Asks::Inode, Asks::Search] {
            for second in [false, true] {
                for holds in [true, false] {
                    creator(mode, asks, second, holds);
                }
            }
        }
    }
}

fn creator(mode: Mode, asks: Asks, second: bool, holds: bool) {
    let what = format!("{mode:?},{asks:?},second={second},holds={holds}");
    let (image, [ctx, _]) = volume(mode, 1);
    let ((), image) = lab(&image, &ctx, mode, |l| {
        let control = l.make("control");
        l.open(control);
        let old = l.state();
        let tokens = l.alive(|l, plan| {
            let a = unnamed(l, plan);
            let number = a.id().number;
            let b = second.then(|| unnamed(l, plan));
            let first = asked(l, plan, asks, number);
            println!("TOKEN,{what},in its plan={first:?}");
            // The same again, as a worker does that wants to come to an end.
            let again = asked(l, plan, asks, number);
            println!("TOKEN,{what},in its plan again={again:?}");
            assert!(l.state() == old, "{what}: a plan is no change");
            l.commit(plan).unwrap();
            let count = 1 + usize::from(second);
            let all: Vec<_> = [Some(a), b].into_iter().flatten().collect();
            let numbers: Vec<_> = all.iter().map(|t| t.id().number).collect();
            for token in all {
                if holds {
                    adopted(l, plan, token, control, &what);
                }
            }
            let state = l.state();
            assert_eq!(state.orphans.len(), count, "{what}: all are committed");
            let none = match asks {
                Asks::Inode => Reclaimed::Passed,
                Asks::Search => Reclaimed::Idle,
            };
            assert_eq!((first, again), (Ok(none), Ok(none)), "{what}");
            numbers
        });
        // Nothing woke the worker for these commits.
        l.worker.wake();
        if holds {
            for number in &tokens {
                l.run(*number, &FileOp::Write(9, vec![7; 9_000]));
            }
            let before = l.state();
            l.check(&before);
            while l.checked() != Reclaimed::Idle {}
            assert!(tokens.iter().all(|n| l.state().inodes.contains_key(n)));
            for number in &tokens {
                assert!(l.close(*number), "{what}: a reference is left");
            }
        }
        // Without a reference, the next plan takes them. A lost token costs nothing.
        assert_eq!(l.finish_checked(), tokens.len(), "{what}");
        let state = l.state();
        assert!(state.orphans.is_empty() && state.used == old.used, "{what}");
        assert_eq!(l.opens.len(), 1);
        assert!(l.close(control));
        l.b.w.checkpoint();
    });
    let (state, image) = recovered(&image, &ctx);
    assert_eq!((state.inodes.len(), state.orphans.len()), (2, 0), "{what}");
    assert_eq!(verdict(&image).0, Status::Clean, "{what}");
}

/// The other end of the same plan: a power loss after the commit, with the token in no
/// table. The bytes alone say that the inode is there, and the next session takes it.
#[test]
fn what_a_plan_has_kept_survives_as_an_orphan() {
    for mode in MODES {
        for asks in [Asks::Inode, Asks::Search] {
            for checkpoint in [false, true] {
                let (image, [ctx, _]) = volume(mode, 1);
                let (number, image) = lab(&image, &ctx, mode, |l| {
                    let number = l.alive(|l, plan| {
                        let token = unnamed(l, plan);
                        let number = token.id().number;
                        asked(l, plan, asks, number).unwrap();
                        l.commit(plan).unwrap();
                        number
                    });
                    if checkpoint {
                        l.b.w.checkpoint();
                    }
                    number
                });
                let (state, image) = recovered(&image, &ctx);
                println!(
                    "TOKEN,{mode:?},{asks:?},checkpoint={checkpoint},recovered={}",
                    state.inodes.contains_key(&number)
                );
                assert_eq!(state.orphans.get(&number), Some(&(1, 0)));
                assert_eq!(state.inodes[&number].links, 0);
                let (_, steps, image) = crate::lab::restart_and_finish(&image, &ctx, mode);
                assert_eq!(steps, 1);
                assert_eq!(verdict(&image).0, Status::Clean);
            }
        }
    }
}

/// Only the inodes of the plan itself wait. The search in the same plan passes them and
/// does the work that an earlier commit has left, on both sides of them.
#[test]
fn a_plan_with_a_new_inode_still_reclaims() {
    for mode in MODES {
        let (image, [ctx, _]) = volume(mode, 1);
        let ((), image) = lab(&image, &ctx, mode, |l| {
            let old = l.make("old");
            l.open(old);
            l.run(old, &FileOp::Write(0, vec![7; 9_000]));
            l.name(&unlink("old")).unwrap();
            l.close(old);
            l.alive(|l, plan| {
                let token = unnamed(l, plan);
                let number = token.id().number;
                let first = asked(l, plan, Asks::Search, number).unwrap();
                let blocks = 3;
                assert_eq!(first, Reclaimed::Removed { inode: old, blocks });
                let next = asked(l, plan, Asks::Search, number).unwrap();
                assert_eq!(next, Reclaimed::Idle);
                l.commit(plan).unwrap();
                l.b.models.remove(&old);
                let orphans: Vec<_> = l.state().orphans.into_keys().collect();
                assert_eq!(orphans, [number]);
                drop(token);
            });
            assert_eq!(l.finish_checked(), 1);
        });
        assert_eq!(recovered(&image, &ctx).0.inodes.len(), 1);
    }
}

/// Leave a gap so that next_inode = 4 with three live inodes passes the
/// anchor codec. It would exclude the second token from its plan's range.
#[test]
fn a_staged_anchor_cannot_hide_the_last_unnamed_inode() {
    for mode in MODES {
        for asks in [Asks::Inode, Asks::Search] {
            let (image, [ctx, _]) = volume(mode, 1);
            let ((), image) = lab(&image, &ctx, mode, |l| {
                assert_eq!(l.make("gone"), 2);
                l.name(&unlink("gone")).unwrap();
                l.b.w.checkpoint();
                l.alive(|l, plan| {
                    let a = unnamed(l, plan);
                    let b = unnamed(l, plan);
                    assert_eq!((a.id().number, b.id().number), (3, 4));
                    let old = *plan.anchor();
                    assert_eq!((old.inodes, old.next_inode), (3, 5));
                    let mut lower = old;
                    lower.next_inode = 4;
                    let w = &mut *l.b.w;
                    let before = (w.device.trace().len(), plan.images(), plan.limit());
                    let edit = w
                        .ledger
                        .set_anchor::<SimError, _, _>(w.writer, plan, &lower);
                    let Err(PlanError::Image(error)) = edit else {
                        panic!("expected a refused anchor, got {edit:?}");
                    };
                    assert_eq!(error.structure, Structure::Anchor);
                    assert_eq!(error.field, Field::NextInode);
                    assert_eq!(*plan.anchor(), old);
                    let after = (w.device.trace().len(), plan.images(), plan.limit());
                    assert_eq!(after, before);
                    assert!(!w.writer.is_stopped());

                    let expected = match asks {
                        Asks::Inode => Reclaimed::Passed,
                        Asks::Search => Reclaimed::Idle,
                    };
                    assert_eq!(asked(l, plan, asks, 4), Ok(expected));
                    l.commit(plan).unwrap();
                    let state = l.state();
                    assert_eq!(state.next_inode, 5);
                    for token in [a, b] {
                        let n = token.id().number;
                        assert_eq!(state.inodes[&n].generation, plan.sequence());
                        assert_eq!(state.orphans.get(&n), Some(&(1, 0)));
                        let writer = &*l.b.w.writer;
                        let result = l.opens.adopt::<SimError, _, _>(writer, plan, token);
                        let handle = result.unwrap();
                        assert_eq!(handle.id().number, n);
                        assert!(l.opens.close(handle));
                    }
                });
                l.worker.wake();
                assert_eq!(l.finish_checked(), 2);
                assert_eq!(l.make("later"), 5);
                l.b.w.checkpoint();
            });
            let (state, image) = recovered(&image, &ctx);
            assert!(state.orphans.is_empty());
            assert_eq!(state.next_inode, 6);
            assert_eq!(verdict(&image).0, Status::Clean);
        }
    }
}

/// The first reference to a file that has just been made needs no read. Only the newest
/// transaction counts, only a file with a name, and only a table of the same admission.
#[test]
fn a_new_file_is_open_without_a_read() {
    let mode = MODES[0];
    let (image, contexts) = volume(mode, 1);
    let (other_image, other) = volume(mode, 2);
    let places = 2;
    let id = |number| InodeId { group: 1, number };
    let make = |l: &mut L<'_, '_, '_, '_, '_, '_>, name: &[u8]| -> InodeRecord {
        l.b.w
            .plan(|ns, plan| {
                let new = NewInode::File;
                ns.create(plan, id(1), name, new, &attributes(3), at(3))
            })
            .unwrap()
    };
    lab_with(&image, &contexts[0], mode, places, |l| {
        let old = make(l, b"old");
        // Another transaction has come since.
        let new = make(l, b"new");
        let trace = l.b.w.device.trace().len();
        let refused = |l: &mut L<'_, '_, '_, '_, '_, '_>, record: &InodeRecord| {
            let refused = l.opens.open_new::<SimError>(&*l.b.w.writer, record);
            assert!(matches!(refused, Err(NameError::NotFound)));
        };
        refused(l, &old);
        refused(l, &InodeRecord { links: 0, ..new });
        assert!(!l.opens.is_open(old.number) && !l.opens.is_open(new.number));
        // The same number and generation in another volume.
        let mut entries = table(places);
        lab_with(&other_image, &other[0], mode, places, |o| {
            let mut foreign = Opens::new(&*o.b.w.writer, &mut entries);
            let refused = foreign.open_new::<SimError>(&*l.b.w.writer, &new);
            assert!(matches!(refused, Err(NameError::NotFound)));
        });
        let first = l.opens.open_new::<SimError>(&*l.b.w.writer, &new).unwrap();
        assert!(l.opens.is_open(new.number));
        assert_eq!(l.b.w.device.trace().len(), trace, "no read");
        // It counts with the references that begin by a name, and keeps the file.
        l.open(new.number);
        assert!(!l.opens.close(first));
        l.name(&unlink("new")).unwrap();
        assert!(l.state().inodes.contains_key(&new.number));
        // A full table is the only refusal of a good record.
        make(l, b"a");
        l.open(old.number);
        assert!(l.opens.is_full());
        let last = make(l, b"b");
        let full = l.opens.open_new::<SimError>(&*l.b.w.writer, &last);
        assert!(matches!(full, Err(NameError::TooManyOpen)), "{full:?}");
        assert!(!l.opens.is_open(last.number));
    });
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The first reference to an inode that a plan has made with a name (F3 of AFS-POSIX1).
//!
//! The committed plan is the proof. A number, a generation or a record is none: a plan can
//! remove what it has made, and another group or volume can make the same numbers. What is
//! expected comes from the committed trees, by the reader of the tests.
//!
//! A reference too many shows in the closes alone: the last good handle is not the last
//! one, and the inode never goes. The length of the table does not tell.

use crate::{
    bench::{MODES, Mode},
    desk::Sheets,
    grove::seal,
    lab::{Lab, lab, lab_with, names, table, unlink},
    model::FileOp,
    rig::{Heap, Rng, peek},
    tokens::volume,
    world::{at, attributes, check::verdict, recovered},
};
use astrafs_core::Block;
use astrafs_core::format2::{
    Context,
    alloc::{Need, Plan, PlanError},
    attributes::AttributeUpdate,
    fsck::Status,
    inode::record_crc,
    names::{InodeId, NameError},
    namespace::{Namespace, NewInode, Renamed},
    opens::{Handle, Opens},
    reclaim::Reclaimed,
    tree::{Inodes, inode_root, lookup},
};
use astrafs_simulator::{Edge, Fault, SimError, Simulator};

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;
type Names<'n, 'a, 's, 'l> = Namespace<'n, 'a, 's, 'l, Simulator, Heap>;
type Answer<T> = Result<T, NameError<SimError>>;

const fn root(group: u32) -> InodeId {
    InodeId { group, number: 1 }
}

/// One operation on names in an open plan.
fn on<R>(
    l: &mut L<'_, '_, '_, '_, '_, '_>,
    in_use: bool,
    f: impl FnOnce(&mut Names<'_, '_, '_, '_>) -> R,
) -> R {
    l.call(|files, _, _| f(&mut names(files, &|_| in_use)))
}

fn create(
    l: &mut L<'_, '_, '_, '_, '_, '_>,
    plan: &mut Plan<'_, Heap>,
    ctx: &Context,
    name: &[u8],
) -> InodeId {
    let group = ctx.group.id();
    let made = on(l, false, |names| {
        let new = NewInode::File;
        names.create(plan, root(group), name, new, &attributes(3), at(3))
    });
    let number = made.unwrap().number;
    InodeId { group, number }
}

fn can(
    l: &L<'_, '_, '_, '_, '_, '_>,
    ctx: &Context,
    plan: &Plan<'_, Heap>,
    id: InodeId,
) -> Answer<()> {
    l.opens.can_open_new(ctx, plan, id)
}

fn open(l: &mut L<'_, '_, '_, '_, '_, '_>, plan: &Plan<'_, Heap>, id: InodeId) -> Answer<Handle> {
    l.opens.open_new(&*l.b.w.writer, plan, id)
}

fn refused<T: core::fmt::Debug>(answer: Answer<T>, what: &str) {
    assert_eq!(answer.unwrap_err(), NameError::NotFound, "{what}");
}

/// A file of its own transaction, with its first reference.
fn first(l: &mut L<'_, '_, '_, '_, '_, '_>, ctx: &Context, name: &str) -> u64 {
    let id = l.alive(|l, plan| {
        let id = create(l, plan, ctx, name.as_bytes());
        assert_eq!(can(l, ctx, plan, id), Ok(()));
        l.commit(plan).unwrap();
        let handle = open(l, plan, id).unwrap();
        assert_eq!((handle.id(), handle.generation()), (id, plan.sequence()));
        l.handles.entry(id.number).or_default().push(handle);
        id
    });
    l.b.models.insert(id.number, Default::default());
    id.number
}

/// The number has exactly the references that `l.handles` knows, each of them is good, and
/// the last close gives the inode to reclamation and the place to another one.
fn ends_well(l: &mut L<'_, '_, '_, '_, '_, '_>, ctx: &Context, number: u64, name: &str) {
    for handle in &l.handles[&number] {
        assert_eq!(l.opens.get(handle).unwrap().id().number, number);
    }
    l.name(&unlink(name)).unwrap();
    assert_eq!(l.checked(), Reclaimed::Idle, "still in use");
    // [`Lab::close`] holds the answer of each close against its own list.
    while !l.close(number) {}
    assert!(!l.opens.is_open(number));
    assert_eq!(l.finish_checked(), 1, "nobody uses it any more");
    assert!(!l.state().inodes.contains_key(&number));
    let len = l.opens.len();
    let next = first(l, ctx, "in its place");
    assert_eq!(l.opens.len(), len + 1);
    assert!(l.close(next));
    l.name(&unlink("in its place")).unwrap();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Then {
    Nothing,
    Renamed,
    /// Gets a second name and loses the first one.
    OneOfTwo,
    Changed,
    Unlinked,
    /// Somebody seems to use it, so its record stays without a name.
    UnlinkedInUse,
    Replaced,
    BothNames,
}

impl Then {
    const ALL: [Self; 8] = [
        Self::Nothing,
        Self::Renamed,
        Self::OneOfTwo,
        Self::Changed,
        Self::Unlinked,
        Self::UnlinkedInUse,
        Self::Replaced,
        Self::BothNames,
    ];

    fn run(
        self,
        l: &mut L<'_, '_, '_, '_, '_, '_>,
        plan: &mut Plan<'_, Heap>,
        ctx: &Context,
        id: InodeId,
    ) {
        let dir = root(ctx.group.id());
        let new = &b"new"[..];
        match self {
            Self::Nothing => (),
            Self::Renamed => {
                let done = on(l, false, |n| {
                    n.rename(plan, dir, new, dir, b"other", false, at(4))
                });
                assert_eq!(done, Ok(Renamed::Moved));
            }
            Self::OneOfTwo | Self::BothNames => {
                on(l, false, |n| n.link(plan, id, dir, b"other", at(4))).unwrap();
                on(l, false, |n| n.unlink(plan, dir, new, at(5))).unwrap();
                if self == Self::BothNames {
                    on(l, false, |n| n.unlink(plan, dir, b"other", at(6))).unwrap();
                }
            }
            Self::Changed => {
                let update = AttributeUpdate {
                    permissions: Some(0o711),
                    ..Default::default()
                };
                on(l, false, |n| n.set_attributes(plan, id, &update, at(4))).unwrap();
            }
            Self::Unlinked | Self::UnlinkedInUse => {
                let in_use = self == Self::UnlinkedInUse;
                on(l, in_use, |n| n.unlink(plan, dir, new, at(4))).unwrap();
            }
            Self::Replaced => {
                create(l, plan, ctx, b"other");
                let done = on(l, false, |n| {
                    n.rename(plan, dir, b"other", dir, new, true, at(4))
                });
                assert_eq!(done, Ok(Renamed::Moved));
            }
        }
    }
}

/// Case A. The plan makes a file and goes on with it. Only what has a name at its end can
/// be opened, whatever the operation that made it has returned.
#[test]
fn a_plan_can_remove_what_it_has_made() {
    for mode in MODES {
        for then in Then::ALL {
            let (image, [ctx, _]) = volume(mode, 1);
            let ((), image) = lab(&image, &ctx, mode, |l| {
                let control = first(l, &ctx, "control");
                let mut other = None;
                let (id, lives) = l.alive(|l, plan| {
                    let id = create(l, plan, &ctx, b"new");
                    // At this point it could be opened.
                    assert_eq!(can(l, &ctx, plan, id), Ok(()));
                    then.run(l, plan, &ctx, id);
                    let before = can(l, &ctx, plan, id);
                    // No commit, no inode.
                    refused(open(l, plan, id), "an open plan");
                    l.commit(plan).unwrap();
                    let lives = l
                        .state()
                        .inodes
                        .get(&id.number)
                        .is_some_and(|r| r.links != 0);
                    let trace = l.b.w.device.trace().len();
                    let answer = open(l, plan, id);
                    assert_eq!(l.b.w.device.trace().len(), trace, "no read");
                    println!(
                        "FIRST,{mode:?},{then:?},lives={lives},before={before:?},opened={}",
                        answer.is_ok()
                    );
                    assert_eq!((before.is_ok(), answer.is_ok()), (lives, lives), "{then:?}");
                    match answer {
                        Ok(handle) => l.handles.entry(id.number).or_default().push(handle),
                        Err(error) => assert_eq!(error, NameError::NotFound),
                    }
                    if then == Then::Replaced {
                        let id = InodeId {
                            number: id.number + 1,
                            ..id
                        };
                        let handle = open(l, plan, id).unwrap();
                        l.handles.insert(id.number, vec![handle]);
                        other = Some(id.number);
                    }
                    (id, lives)
                });
                let gone = [
                    Then::Unlinked,
                    Then::UnlinkedInUse,
                    Then::Replaced,
                    Then::BothNames,
                ];
                assert_eq!(lives, !gone.contains(&then), "{then:?}");
                assert_eq!(l.opens.is_open(id.number), lives);
                assert_eq!(
                    l.opens.len(),
                    1 + usize::from(lives) + usize::from(other.is_some())
                );
                if then == Then::UnlinkedInUse {
                    assert_eq!(l.finish_checked(), 1, "an orphan that nobody uses");
                }
                let name = match then {
                    Then::Renamed | Then::OneOfTwo => "other",
                    _ => "new",
                };
                for number in lives.then_some(id.number).into_iter().chain(other) {
                    l.b.models.insert(number, Default::default());
                    l.run(number, &FileOp::Write(9, vec![7; 9_000]));
                    ends_well(l, &ctx, number, name);
                }
                ends_well(l, &ctx, control, "control");
                assert!(l.opens.is_empty());
                l.b.w.checkpoint();
            });
            let (state, image) = recovered(&image, &ctx);
            assert_eq!(
                (state.inodes.len(), state.orphans.len()),
                (1, 0),
                "{then:?}"
            );
            assert_eq!(verdict(&image).0, Status::Clean, "{then:?}");
        }
    }
}

/// Many files in one plan, so that leaves of the inode tree split, merge and leave the
/// tree. Every number of the group is asked before and after the commit.
#[test]
fn every_number_of_a_plan() {
    let (mut opened, mut gone, mut split) = (0, 0, 0);
    for seed in 0..60 {
        let mode = MODES[seed as usize % MODES.len()];
        let mut rng = Rng(seed + 1);
        let (image, [ctx, _]) = volume(mode, 1);
        lab_with(&image, &ctx, mode, 200, |l| {
            for i in 0..20 {
                l.make(&format!("old {i}"));
            }
            let old = l.state();
            l.alive(|l, plan| {
                let dir = root(1);
                let mut live: Vec<(Vec<u8>, InodeId)> = Vec::new();
                for i in 0..70 {
                    if plan.images() > 150 {
                        break;
                    }
                    let name = format!("n{i}").into_bytes();
                    let pick = (!live.is_empty()).then(|| rng.below(live.len() as u64) as usize);
                    match (rng.below(8), pick) {
                        (0 | 1, Some(at_)) => {
                            let (name, _) = live.swap_remove(at_);
                            let in_use = rng.below(3) == 0;
                            on(l, in_use, |n| n.unlink(plan, dir, &name, at(4))).unwrap();
                        }
                        (2, Some(at_)) => {
                            let id = live[at_].1;
                            on(l, false, |n| n.link(plan, id, dir, &name, at(4))).unwrap();
                            live.push((name, id));
                        }
                        (3, Some(at_)) => {
                            let from = &live[at_].0;
                            on(l, false, |n| {
                                n.rename(plan, dir, from, dir, &name, false, at(4))
                            })
                            .unwrap();
                            live[at_].0 = name;
                        }
                        _ => {
                            let id = create(l, plan, &ctx, &name);
                            live.push((name, id));
                        }
                    }
                }
                let end = plan.anchor().next_inode + 2;
                let id = |number| InodeId { group: 1, number };
                let before: Vec<_> = (0..end)
                    .map(|n| can(l, &ctx, plan, id(n)).is_ok())
                    .collect();
                l.commit(plan).unwrap();
                let state = l.state();
                split += usize::from(plan.anchor().inode_root_level != 0);
                for number in 0..end {
                    let new = number >= old.next_inode;
                    let there = state.inodes.get(&number).is_some_and(|r| r.links != 0);
                    let answer = open(l, plan, id(number));
                    assert_eq!(answer.is_ok(), new && there, "{seed}: {number}");
                    assert_eq!(before[number as usize], new && there, "{seed}: {number}");
                    opened += usize::from(answer.is_ok());
                    gone += usize::from(new && !there && number < state.next_inode);
                    if let Ok(handle) = answer {
                        assert_eq!(handle.generation(), state.inodes[&number].generation);
                        assert!(l.opens.close(handle));
                    }
                }
                assert!(l.opens.is_empty());
            });
        });
    }
    println!("FIRST,numbers,opened={opened},gone={gone},trees with nodes={split}");
    assert!(opened > 500 && gone > 100 && split > 30);
}

/// Advance the group by one transaction.
fn advance(l: &mut L<'_, '_, '_, '_, '_, '_>, ctx: &Context, permissions: u16) {
    let update = AttributeUpdate {
        permissions: Some(permissions),
        ..Default::default()
    };
    l.alive(|l, plan| {
        let id = root(ctx.group.id());
        on(l, false, |n| n.set_attributes(plan, id, &update, at(9))).unwrap();
        l.commit(plan).unwrap();
    });
}

/// Case B. The table, the writer and the reference of A belong together. B has really made
/// an inode with the number of A's and the newest sequence of A, or with the number and
/// the generation of A's.
#[test]
fn a_plan_is_for_one_group_of_one_volume() {
    for mode in MODES {
        for group in [0, 1] {
            // The other group of the volume, or the same group of another volume.
            for equal in [false, true] {
                for occupied in [true, false] {
                    foreign(mode, group, equal, occupied);
                }
            }
        }
    }
}

fn foreign(mode: Mode, group: usize, equal: bool, occupied: bool) {
    let what = format!(
        "{mode:?},group={},equal={equal},occupied={occupied}",
        group + 1
    );
    let (image, [ctx, _]) = volume(mode, 1);
    let (other, contexts) = volume(mode, if group == 1 { 1 } else { 2 });
    let theirs = contexts[group];
    lab_with(&image, &ctx, mode, 2, |a| {
        let (number, generation) = a.alive(|a, plan| {
            let id = create(a, plan, &ctx, b"own");
            a.commit(plan).unwrap();
            if occupied {
                let handle = open(a, plan, id).unwrap();
                a.handles.insert(id.number, vec![handle]);
            }
            (id.number, plan.sequence())
        });
        a.b.models.insert(number, Default::default());
        if !equal {
            advance(a, &ctx, 0o700);
        }
        let newest = a.b.w.writer.newest();
        assert_eq!(newest, generation + u64::from(!equal));
        lab(&other, &theirs, mode, |b| {
            if !equal {
                advance(b, &theirs, 0o700);
            }
            b.alive(|b, plan| {
                let id = create(b, plan, &theirs, b"foreign");
                b.commit(plan).unwrap();
                assert_eq!((id.number, plan.sequence()), (number, newest), "{what}");
                assert_eq!(b.b.w.writer.newest(), newest);
                let len = a.opens.len();
                let own = InodeId { group: 1, number };
                for id in [id, own] {
                    // A's table and writer, with their context or A's.
                    refused(open(a, plan, id), &what);
                    refused(can(a, &ctx, plan, id), &what);
                    refused(can(a, &theirs, plan, id), &what);
                    // A's table with the plan's own writer.
                    let mixed = a.opens.open_new(&*b.b.w.writer, plan, id);
                    refused(mixed, &what);
                }
                assert_eq!(a.opens.len(), len);
                // The plan is good where it belongs.
                let handle = open(b, plan, id).unwrap();
                // Handles do not travel either.
                assert!(a.opens.get(&handle).is_none());
                assert!(b.opens.close(handle));
            });
        });
        if !occupied {
            assert!(a.opens.is_empty());
            a.open(number);
        }
        assert_eq!(a.handles[&number].len(), 1);
        a.run(number, &FileOp::Write(9, vec![7; 9_000]));
        ends_well(a, &ctx, number, "own");
        println!("FIRST,{what},own=({number},{generation}),newest={newest},refused");
    });
}

/// A plan of its own memory, which outlives a session.
fn begin<'p>(l: &mut L<'_, '_, '_, '_, '_, '_>, sheets: &'p mut Sheets) -> Plan<'p, Heap> {
    let w = &mut *l.b.w;
    let need = Default::default();
    w.ledger
        .begin(w.device, w.writer, sheets.storage(), &need)
        .unwrap()
}

/// Two plans of one state make the same number with the same sequence, and one commits.
/// Then the same over a restart, where the plans also have the same local number.
#[test]
fn a_plan_that_has_not_committed_opens_nothing() {
    for mode in MODES {
        let (image, [ctx, _]) = volume(mode, 1);
        lab(&image, &ctx, mode, |l| {
            let (mut one, mut two) = (Sheets::new(250, 64), Sheets::new(250, 64));
            let mut lost = begin(l, &mut one);
            let id = create(l, &mut lost, &ctx, b"new");
            assert_eq!(can(l, &ctx, &lost, id), Ok(()));
            let mut plan = begin(l, &mut two);
            assert_eq!(create(l, &mut plan, &ctx, b"new"), id);
            assert_eq!(plan.sequence(), lost.sequence());
            l.commit(&mut plan).unwrap();
            for occupied in [false, true] {
                refused(open(l, &lost, id), "the plan that is lost");
                assert_eq!(l.opens.len(), usize::from(occupied));
                if !occupied {
                    let handle = open(l, &plan, id).unwrap();
                    l.handles.insert(id.number, vec![handle]);
                }
            }
            l.b.models.insert(id.number, Default::default());
            l.b.w.ledger.abort(lost);
            l.b.w.ledger.abort(plan);
            ends_well(l, &ctx, id.number, "new");
        });

        for committed in [false, true] {
            let mut sheets = Sheets::new(250, 64);
            let mut entries = table(2);
            let ((plan, id, mut before), durable) = lab(&image, &ctx, mode, |l| {
                let mut plan = begin(l, &mut sheets);
                let id = create(l, &mut plan, &ctx, b"new");
                if committed {
                    l.commit(&mut plan).unwrap();
                }
                (plan, id, Opens::new(&*l.b.w.writer, &mut entries))
            });
            lab(&durable, &ctx, mode, |l| {
                if !committed {
                    assert_eq!(first(l, &ctx, "new"), id.number);
                    assert_eq!(l.b.w.writer.newest(), plan.sequence());
                } else {
                    assert_eq!(l.b.w.writer.newest(), plan.sequence());
                    refused(open(l, &plan, id), "no reference, another admission");
                    l.open(id.number);
                }
                refused(open(l, &plan, id), "another admission");
                refused(can(l, &ctx, &plan, id), "another admission");
                let old = before.open_new::<SimError, _, _>(&*l.b.w.writer, &plan, id);
                refused(old, "the table of before");
                assert!(before.is_empty());
                assert_eq!(l.opens.len(), 1);
                ends_well(l, &ctx, id.number, "new");
            });
        }
    }
}

/// Only the newest transaction counts: a later one may have taken the inode.
#[test]
fn a_later_commit_ends_the_offer() {
    for mode in MODES {
        let (image, [ctx, _]) = volume(mode, 1);
        lab(&image, &ctx, mode, |l| {
            let (mut one, mut two) = (Sheets::new(250, 64), Sheets::new(250, 64));
            let mut plan = begin(l, &mut one);
            let id = create(l, &mut plan, &ctx, b"new");
            l.commit(&mut plan).unwrap();
            // A checkpoint is no change.
            l.b.w.checkpoint();
            let handle = open(l, &plan, id).unwrap();
            assert!(l.opens.close(handle));
            let mut later = begin(l, &mut two);
            on(l, false, |n| n.unlink(&mut later, root(1), b"new", at(4))).unwrap();
            l.commit(&mut later).unwrap();
            assert!(!l.state().inodes.contains_key(&id.number));
            refused(open(l, &plan, id), "removed since");
            refused(open(l, &later, id), "not made by this plan");
            assert!(l.opens.is_empty());
            l.b.w.ledger.abort(plan);
            l.b.w.ledger.abort(later);
        });
    }
}

/// Each device call of the commit fails once. Without a success there is no reference, and
/// the recovery finds a named file or none, but nothing in use.
#[test]
fn a_failed_commit_opens_nothing() {
    for mode in MODES {
        let (image, [ctx, _]) = volume(mode, 1);
        let mut ends = [0; 2];
        for nth in 0.. {
            let (done, durable) = lab(&image, &ctx, mode, |l| {
                l.alive(|l, plan| {
                    let id = create(l, plan, &ctx, b"new");
                    assert_eq!(can(l, &ctx, plan, id), Ok(()));
                    let from = l.b.w.device.trace().len();
                    let edge = Edge::After;
                    if l.b.w.device.inject_at(from + nth, Fault::Io(edge)).is_err() {
                        return true;
                    }
                    let commit = l.commit(plan);
                    if commit.is_ok() {
                        let handle = open(l, plan, id).unwrap();
                        assert!(l.opens.close(handle));
                        return true;
                    }
                    assert!(matches!(commit, Err(PlanError::Write(_))), "{commit:?}");
                    refused(open(l, plan, id), "a commit without an answer");
                    assert!(l.opens.is_empty());
                    false
                })
            });
            if done {
                break;
            }
            let state = recovered(&durable, &ctx).0;
            assert!(state.orphans.is_empty());
            ends[usize::from(state.inodes.len() == 2)] += 1;
        }
        println!(
            "FIRST,{mode:?},failed commits: without the file {}, with it {}",
            ends[0], ends[1]
        );
        assert!(ends[0] + ends[1] >= 3);
    }
}

/// The table has a place or the plan is refused, before anything is written. A place that
/// becomes free is as good as a new one.
#[test]
fn the_last_place_of_the_table() {
    for mode in MODES {
        let places = 3;
        let (image, [ctx, _]) = volume(mode, 1);
        lab_with(&image, &ctx, mode, places, |l| {
            let all: Vec<_> = ["a", "b", "c"]
                .map(|name| (first(l, &ctx, name), name))
                .into();
            assert!(l.opens.is_full() && l.opens.len() == places);
            // Other references to what is there need no place.
            for (number, _) in &all {
                l.open(*number);
                let again = l.opens.again::<SimError>(&l.handles[number][0]).unwrap();
                l.handles.get_mut(number).unwrap().push(again);
            }
            let (old, trace) = (l.state(), l.b.w.device.trace().len());
            l.alive(|l, plan| {
                let id = create(l, plan, &ctx, b"d");
                assert_eq!(can(l, &ctx, plan, id), Err(NameError::TooManyOpen));
            });
            let calls = &l.b.w.device.trace()[trace..];
            assert!(
                calls
                    .iter()
                    .all(|c| matches!(c, astrafs_simulator::Operation::Read(_)))
            );
            assert!(l.state() == old);
            // Without the question the file is there, and the table is as it was.
            let id = l.alive(|l, plan| {
                let id = create(l, plan, &ctx, b"d");
                l.commit(plan).unwrap();
                assert_eq!(open(l, plan, id).unwrap_err(), NameError::TooManyOpen);
                id
            });
            assert!(!l.opens.is_open(id.number) && l.opens.len() == places);
            // Close in both orders. The first handle ends first for one file, last for
            // another.
            l.handles.get_mut(&all[0].0).unwrap().reverse();
            for (number, name) in all {
                assert_eq!(l.handles[&number].len(), 3);
                ends_well(l, &ctx, number, name);
            }
            l.open(id.number);
            ends_well(l, &ctx, id.number, "d");
            assert!(l.opens.is_empty());
        });
    }
}

/// The plan can be asked twice. Each answer is a reference that counts.
#[test]
fn a_second_answer_is_a_second_reference() {
    let mode = MODES[0];
    let (image, [ctx, _]) = volume(mode, 1);
    lab(&image, &ctx, mode, |l| {
        let id = l.alive(|l, plan| {
            let id = create(l, plan, &ctx, b"new");
            l.commit(plan).unwrap();
            // A handle keeps the group that it was asked with.
            let elsewhere = InodeId { group: 2, ..id };
            refused(can(l, &ctx, plan, elsewhere), "the group of the number");
            refused(open(l, plan, elsewhere), "the group of the number");
            let all = [0; 2].map(|_| open(l, plan, id).unwrap());
            l.handles.insert(id.number, all.into());
            id
        });
        l.b.models.insert(id.number, Default::default());
        assert_eq!(l.opens.len(), 1);
        ends_well(l, &ctx, id.number, "new");
    });
}

/// Two copies of one image have the same volume, group and epoch, which nothing can tell
/// apart. If they mix, at least no entry gets the reference of another generation.
#[test]
fn a_copy_of_the_image_does_not_take_over_an_entry() {
    for mode in MODES {
        let (image, [ctx, _]) = volume(mode, 1);
        lab(&image, &ctx, mode, |a| {
            let number = first(a, &ctx, "own");
            lab(&image, &ctx, mode, |b| {
                advance(b, &ctx, 0o700);
                b.alive(|b, plan| {
                    let id = create(b, plan, &ctx, b"foreign");
                    assert_eq!(id.number, number);
                    refused(can(a, &ctx, plan, id), "a copy");
                    b.commit(plan).unwrap();
                    assert_ne!(a.handles[&number][0].generation(), plan.sequence());
                    let mixed = a.opens.open_new(&*b.b.w.writer, plan, id);
                    refused(mixed, "a copy");
                });
            });
            ends_well(a, &ctx, number, "own");
        });
    }
}

/// A ring that is full asks for a checkpoint in the middle of an attempt. The plan of that
/// attempt never opens anything, also when the next one has made the same number with the
/// same sequence, and each file has the one reference of the attempt that has committed.
#[test]
fn an_attempt_that_needs_a_checkpoint_leaves_nothing() {
    for mode in MODES {
        let (image, [ctx, _]) = volume(mode, 1);
        let ((), image) = lab_with(&image, &ctx, mode, 300, |l| {
            let mut retries = 0;
            let mut files = Vec::new();
            for i in 0..250 {
                let (mut one, mut two) = (Sheets::new(250, 64), Sheets::new(250, 64));
                let name = format!("f{i}").into_bytes();
                let make = |l: &mut L<'_, '_, '_, '_, '_, '_>, plan: &mut Plan<'_, Heap>| {
                    on(l, false, |names| {
                        let new = NewInode::File;
                        names.create(plan, root(1), &name, new, &attributes(3), at(3))
                    })
                };
                let full =
                    |error: &PlanError<SimError>| matches!(error, PlanError::CheckpointRequired(_));
                let mut plan = begin(l, &mut one);
                let next = plan.anchor().next_inode;
                let id = InodeId {
                    group: 1,
                    number: next,
                };
                let done = match make(l, &mut plan) {
                    Ok(_) => {
                        assert_eq!(can(l, &ctx, &plan, id), Ok(()));
                        l.commit(&mut plan)
                    }
                    Err(NameError::Plan(error)) => Err(error),
                    Err(error) => panic!("{error:?}"),
                };
                let handle = match done {
                    Ok(()) => open(l, &plan, id).unwrap(),
                    Err(error) => {
                        assert!(full(&error), "{error:?}");
                        retries += 1;
                        refused(open(l, &plan, id), "before the checkpoint");
                        l.b.w.checkpoint();
                        let mut again = begin(l, &mut two);
                        assert_eq!(make(l, &mut again).unwrap().number, next);
                        l.commit(&mut again).unwrap();
                        assert_eq!(again.sequence(), plan.sequence());
                        refused(open(l, &plan, id), "the attempt that is lost");
                        assert_eq!(l.opens.len(), files.len());
                        let handle = open(l, &again, id).unwrap();
                        l.b.w.ledger.abort(again);
                        handle
                    }
                };
                l.b.w.ledger.abort(plan);
                files.push(handle);
                assert_eq!(l.opens.len(), files.len());
            }
            println!("FIRST,{mode:?},attempts lost to a full ring={retries}");
            assert!(retries > 1);
            for handle in files {
                assert!(l.opens.close(handle), "one reference each");
            }
            assert!(l.opens.is_empty());
        });
        assert_eq!(recovered(&image, &ctx).0.inodes.len(), 251);
    }
}

/// Where the one leaf of the inode tree has the record of an inode.
fn record_at(leaf: &Block, number: u64) -> usize {
    let mut all = (0..15).map(|i| 64 + 256 * i);
    all.find(|at| leaf[*at..*at + 8] == number.to_le_bytes())
        .unwrap()
}

fn word(bytes: &Block, at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

/// Stage the leaf with `id` once more through the public calls, with this generation in
/// the one record and nothing else changed.
fn restage(
    l: &mut L<'_, '_, '_, '_, '_, '_>,
    plan: &mut Plan<'_, Heap>,
    id: InodeId,
    generation: u64,
) {
    l.call(|files, _, _| {
        let mut page = [0; 4096];
        let claim = {
            let mut view = plan.view(files.device, files.writer).unwrap();
            let anchor = view.anchor(&mut page).unwrap();
            let root = inode_root(&anchor);
            let found = lookup::<Inodes, _>(&mut view, &root, id.number, &mut page).unwrap();
            found.path().next().unwrap().to_owned()
        };
        let sequence = plan.sequence();
        assert_eq!(word(&page, 48), sequence, "the plan has changed this leaf");
        let old = page;
        let at = record_at(&page, id.number);
        page[at + 8..at + 16].copy_from_slice(&generation.to_le_bytes());
        let crc = record_crc(page[at..at + 256].try_into().unwrap());
        page[at + 252..at + 256].copy_from_slice(&crc.to_le_bytes());
        seal(&mut page);
        let other = |i: &usize| {
            let own = (at + 8..at + 16).contains(i) || (at + 252..at + 256).contains(i);
            !own && *i < 4092 && page[*i] != old[*i]
        };
        assert_eq!((0..4096).find(other), None, "nothing else");
        let need = Need::images(1);
        files
            .ledger
            .join(files.device, files.writer, plan, &need)
            .unwrap();
        let put = files
            .ledger
            .put::<SimError, _, _>(files.writer, plan, &claim, &page);
        put.unwrap();
    });
}

/// A new inode has the generation of its transaction, which is what a handle of
/// [`Opens::open_new`] says. The staging calls take a record with an older one, because a
/// leaf has older inodes too, and so does the commit. Such an inode gets no handle that
/// could not read it. The same leaf with the right generation is no problem.
#[test]
fn the_record_of_a_new_file_has_the_generation_of_its_plan() {
    let mut wrong = Vec::new();
    for mode in MODES {
        for held in [false, true] {
            for older in [0, 1] {
                wrong.extend(generation(mode, held, older));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Everything is seen before anything is judged, so that a failure shows all modes.
fn generation(mode: Mode, held: bool, older: u64) -> Vec<String> {
    let what = format!("{mode:?},held={held},older={older}");
    let mut wrong = Vec::new();
    let mut hold = |good: bool, rule: &str| {
        if !good {
            wrong.push(format!("{what}: {rule}"));
        }
    };
    let (image, [ctx, _]) = volume(mode, 1);
    let ((number, sequence), image) = lab_with(&image, &ctx, mode, 2, |l| {
        // An older inode in the same leaf, in use or not.
        let old = first(l, &ctx, "old");
        if !held {
            l.close(old);
        }
        advance(l, &ctx, 0o700);
        let entries = l.opens.len();
        let (id, sequence, before, answer) = l.alive(|l, plan| {
            let sequence = plan.sequence();
            assert!(sequence > 2);
            let id = create(l, plan, &ctx, b"new");
            restage(l, plan, id, sequence - older);
            let calls = l.b.w.device.trace().len();
            let before = can(l, &ctx, plan, id);
            hold(l.b.w.device.trace().len() == calls, "no call before");
            // On purpose also after a refusal. Nothing here is what a mount does.
            l.commit(plan).unwrap();
            assert_eq!(l.b.w.writer.newest(), sequence);
            let calls = l.b.w.device.trace().len();
            let answer = open(l, plan, id);
            hold(l.b.w.device.trace().len() == calls, "no call after");
            hold(
                l.opens.len() == entries + usize::from(answer.is_ok()),
                "entries",
            );
            // The older inode is in the same images, and it is not new.
            let other = InodeId { number: old, ..id };
            hold(
                can(l, &ctx, plan, other) == Err(NameError::NotFound),
                "older",
            );
            hold(open(l, plan, other).is_err(), "older after the commit");
            (id, sequence, before, answer)
        });
        assert!(!l.b.w.writer.is_stopped());
        let stored = l.state().inodes[&id.number].clone();
        assert_eq!((stored.links, stored.generation), (1, sequence - older));
        assert_ne!(l.state().inodes[&old].generation, sequence);
        let (opened, refused) = (
            answer.is_ok(),
            answer.as_ref().err() == Some(&NameError::NotFound),
        );
        let given = answer.as_ref().ok().map(Handle::generation);
        let mut read = None;
        let mut last = None;
        if let Ok(handle) = answer {
            l.handles.insert(id.number, vec![handle]);
            read = Some(l.read(id.number, 0, 0, 9));
            last = Some(
                l.opens
                    .close(l.handles.remove(&id.number).unwrap().remove(0)),
            );
        }
        println!(
            "GENERATION,{what},plan={sequence},stored={},before={before:?},opened={opened},handle={given:?},read={read:?},last close={last:?},entries={entries}->{}",
            stored.generation,
            l.opens.len()
        );
        hold(l.opens.len() == entries, "every place is back");
        if older == 0 {
            hold(
                before == Ok(()) && given == Some(sequence),
                "the right one opens",
            );
            hold(
                read == Some(Ok(Vec::new())) && last == Some(true),
                "it is good",
            );
        } else {
            hold(
                before == Err(NameError::NotFound),
                "refused before the commit",
            );
            hold(refused, "refused after the commit");
        }
        assert!(!l.b.w.writer.is_stopped(), "no refusal stops the group");
        // By its name the inode is what it says, and the older one is as it was.
        for number in [id.number, old] {
            l.open(number);
            assert_eq!(l.read(number, 0, 0, 9), Ok(Vec::new()));
        }
        assert_eq!(l.handles[&old].len(), 1 + usize::from(held));
        ends_well(l, &ctx, old, "old");
        assert!(l.close(id.number));
        assert!(l.opens.is_empty());
        l.b.w.checkpoint();
        (id.number, sequence)
    });
    // The bytes at home, without a reader of trees: a record of this generation in a leaf.
    let anchor = peek(&image, ctx.group.start());
    let leaf = peek(&image, word(&anchor, 64));
    assert_eq!(word(&leaf, record_at(&leaf, number) + 8), sequence - older);
    assert!(word(&leaf, 48) >= sequence);
    wrong
}

/// The other way round: an older inode is not new because its record says so. The plan
/// knows which numbers it has given out.
#[test]
fn an_older_inode_does_not_become_new() {
    for mode in MODES {
        let (image, [ctx, _]) = volume(mode, 1);
        lab_with(&image, &ctx, mode, 2, |l| {
            let number = first(l, &ctx, "old");
            assert!(l.close(number));
            let old = InodeId { group: 1, number };
            l.alive(|l, plan| {
                let new = create(l, plan, &ctx, b"new");
                restage(l, plan, old, plan.sequence());
                refused(can(l, &ctx, plan, old), "before the commit");
                assert_eq!(can(l, &ctx, plan, new), Ok(()));
                l.commit(plan).unwrap();
                let calls = l.b.w.device.trace().len();
                refused(open(l, plan, old), "after the commit");
                assert!(l.opens.is_empty());
                let handle = open(l, plan, new).unwrap();
                assert_eq!(l.b.w.device.trace().len(), calls);
                assert!(l.opens.close(handle));
                let stored = &l.state().inodes[&number];
                assert_eq!((stored.links, stored.generation), (1, plan.sequence()));
            });
            assert!(!l.b.w.writer.is_stopped());
        });
    }
}

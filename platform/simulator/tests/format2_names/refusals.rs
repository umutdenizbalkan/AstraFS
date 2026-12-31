// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Every refusal: what it says, that it writes nothing and that it gives its
//! promises back. Then damage, and whose fault it is.

use crate::{
    desk::{Sheets, Writer},
    graft::{Shape, graft},
    plant::{Plant, packed, record},
    rig::{Heap, mutations, poke},
    world::{Done, ORDERS, Op, PURPOSES, World, apply, at, attributes, fresh, name, on, recovered},
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        alloc::{Need, PlanError},
        envelope::MAX_INODE,
        error::{Error, Field, Structure},
        inode::{InodeRecord, fork, mode},
        journal::storage::ResourceError,
        names::{BadName, InodeId, NameError, inode, is_below, lookup_name},
        namespace::{Namespace, NewInode},
        tree::{inode_root, lookup},
        view::ViewError,
    },
};
use astrafs_simulator::{Image, SimError, Simulator};

type Fail = NameError<SimError>;

pub fn b(s: &str) -> Vec<u8> {
    s.as_bytes().to_vec()
}

fn id(number: u64) -> InodeId {
    InodeId { group: 1, number }
}

/// Run `op`, expect `error`, and check that nothing at all happened.
fn refuse(w: &mut World<'_, '_, '_, Simulator>, op: &Op, error: Fail) {
    let before = (w.state(), w.writer.newest());
    let writes = mutations(w.device.trace());
    assert_eq!(w.run(op), Err(error), "{op:?}");
    assert_eq!(mutations(w.device.trace()), writes);
    assert!(PURPOSES.iter().all(|p| w.ledger.promised(*p) == 0));
    assert!(!w.writer.is_stopped());
    assert_eq!((w.state(), w.writer.newest()), before, "{op:?}");
}

#[test]
fn namespace_errors() {
    for order in ORDERS {
        let (image, ctx) = fresh(200, order);
        let ((), image) = on(&image, &ctx, order, |w| {
            let file = w.make(Op::Create(1, b("file")));
            let dir = w.make(Op::Mkdir(1, b("dir")));
            let full = w.make(Op::Mkdir(1, b("full")));
            let deep = w.make(Op::Mkdir(full, b("deep")));
            assert_eq!(w.run(&Op::Link(file, 1, b("twin"))), Ok(Done::Changed));
            let mv = |a: u64, x: &str, c: u64, y: &str| Op::Rename(a, b(x), c, b(y), true);
            use NameError::*;
            let table = [
                // An existing destination, of either type.
                (Op::Create(1, b("file")), Exists),
                (Op::Create(1, b("dir")), Exists),
                (Op::Mkdir(1, b("file")), Exists),
                (Op::Link(file, 1, b("dir")), Exists),
                (Op::Link(file, 1, b("file")), Exists),
                (Op::Rename(1, b("file"), 1, b("dir"), false), Exists),
                (Op::Rename(1, b("file"), 1, b("file"), false), Exists),
                // A missing source, or a missing or wrong directory.
                (Op::Unlink(1, b("none")), NotFound),
                (Op::Rmdir(1, b("none")), NotFound),
                (mv(1, "none", 1, "x"), NotFound),
                (Op::Link(999, 1, b("x")), NotFound),
                (Op::Create(999, b("x")), NotFound),
                (mv(1, "file", 999, "x"), NotFound),
                (Op::Create(file, b("x")), NotDirectory),
                (Op::Unlink(file, b("x")), NotDirectory),
                (mv(1, "file", file, "x"), NotDirectory),
                // Files and directories.
                (Op::Rmdir(1, b("file")), NotDirectory),
                (Op::Unlink(1, b("dir")), IsDirectory),
                (mv(1, "file", 1, "dir"), IsDirectory),
                (mv(1, "dir", 1, "file"), NotDirectory),
                (Op::Link(dir, 1, b("x")), IsDirectory),
                (Op::Link(1, 1, b("x")), IsDirectory),
                // Entries in the way.
                (Op::Rmdir(1, b("full")), NotEmpty),
                (mv(1, "dir", 1, "full"), NotEmpty),
                // Below itself.
                (mv(1, "full", full, "x"), Cycle),
                (mv(1, "full", deep, "x"), Cycle),
                // The root.
                (Op::Rmdir(1, b(".")), Root),
                (mv(1, ".", dir, "x"), Root),
                // Names.
                (Op::Create(1, b("")), Name(BadName::Empty)),
                (Op::Create(1, vec![b'x'; 256]), Name(BadName::TooLong)),
                (Op::Create(1, b("a/b")), Name(BadName::Byte(b'/'))),
                (Op::Create(1, b("a\0b")), Name(BadName::Byte(0))),
                (Op::Mkdir(1, b(".")), Name(BadName::Dot)),
                (Op::Mkdir(1, b("..")), Name(BadName::Dot)),
                (Op::Rmdir(dir, b("..")), Name(BadName::Dot)),
                (mv(1, "file", 1, ".."), Name(BadName::Dot)),
            ];
            for (op, error) in table {
                refuse(w, &op, error);
            }
            // No operation, and no change.
            let before = w.state();
            for op in [
                mv(1, "file", 1, "file"),
                mv(1, "file", 1, "twin"),
                mv(1, "dir", 1, "dir"),
            ] {
                assert_eq!(w.run(&op), Ok(Done::Unchanged));
            }
            assert_eq!(w.state(), before);
            // The largest and the smallest name, and bytes that are no text.
            for n in [vec![0xff; 255], vec![1], b("..."), vec![b'\\', 0x80, 0xc0]] {
                let new = w.make(Op::Create(dir, n.clone()));
                assert_eq!(w.state().find(dir, &n).unwrap().1.inode, new);
            }
        });
        recovered(&image, &ctx);
    }
}

#[test]
fn other_groups_open_files_and_bad_attributes() {
    let (image, ctx) = fresh(200, ORDERS[0]);
    on(&image, &ctx, ORDERS[0], |w| {
        let file = w.make(Op::Create(1, b("file")));
        w.make(Op::Create(1, b("other")));
        let away = InodeId {
            group: 2,
            number: 1,
        };
        let (now, a) = (at(9), attributes(9));
        let before = w.state();
        type Call = for<'x> fn(
            &mut Namespace<'_, '_, '_, '_, Simulator, Heap>,
            &mut astrafs_core::format2::alloc::Plan<'_, Heap>,
            InodeId,
        ) -> Result<(), Fail>;
        let calls: [Call; 7] = [
            |ns, p, g| {
                ns.create(p, g, b"x", NewInode::File, &attributes(9), at(9))
                    .map(drop)
            },
            |ns, p, g| ns.link(p, g, id(1), b"x", at(9)).map(drop),
            |ns, p, g| ns.link(p, id(2), g, b"x", at(9)).map(drop),
            |ns, p, g| ns.unlink(p, g, b"file", at(9)),
            |ns, p, g| ns.rmdir(p, g, b"file", at(9)),
            |ns, p, g| ns.rename(p, g, b"file", id(1), b"x", true, at(9)).map(drop),
            |ns, p, g| ns.rename(p, id(1), b"file", g, b"x", true, at(9)).map(drop),
        ];
        for call in calls {
            assert_eq!(
                w.plan(|ns, p| call(ns, p, away)),
                Err(NameError::CrossGroup)
            );
        }
        let bad = [(0o10_000, 0), (0, 1_000_000_000)];
        for (permissions, nanoseconds) in bad {
            let result = w.plan(|ns, p| {
                let a = astrafs_core::format2::namespace::Attributes { permissions, ..a };
                let now = astrafs_core::format2::inode::Timestamp { nanoseconds, ..now };
                ns.create(p, id(1), b"x", NewInode::File, &a, now)
            });
            assert_eq!(result, Err(NameError::Attributes));
        }
        assert_eq!(w.state(), before);
        w.run(&Op::Link(file, 1, b("twin"))).unwrap();
        w.plan(|ns, p| {
            ns.is_open = &|n| n == 2;
            ns.unlink(p, id(1), b"file", now)
        })
        .unwrap();
        let state = w.state();
        assert_eq!(state.inodes[&file].links, 1);
        assert!(state.orphans.is_empty());
        // The last name of an open file goes, and the file stays.
        w.plan(|ns, p| {
            ns.is_open = &|n| n == 2;
            ns.rename(p, id(1), b"other", id(1), b"twin", true, now)
        })
        .unwrap();
        let state = w.state();
        assert_eq!(state.inodes[&file].links, 0);
        assert_eq!(state.orphans, [(file, (1, 0))].into());
    });
}

/// `count` files named by their numbers in the root directory.
fn simple(ctx: &Context, count: u64) -> Plant {
    let mut plant = Plant::new(ctx, count);
    let mut lines: Vec<_> = (2..count + 2)
        .map(|i| (plant.key(&name(i, 8), 0), i, 8, name(i, 8)))
        .collect();
    lines.sort_unstable();
    plant.dirs.insert(1, (lines, packed(count as usize, 100)));
    plant.count_links();
    plant
}

#[test]
fn counters_at_their_limits() {
    let (new, ctx) = fresh(200, ORDERS[0]);
    // The last inode number is issued once.
    let mut plant = simple(&ctx, 3);
    plant.next_inode = MAX_INODE;
    let ((), image) = on(&plant.image(&new), &ctx, ORDERS[0], |w| {
        assert_eq!(w.run(&Op::Create(1, b("last"))), Ok(Done::New(MAX_INODE)));
        refuse(w, &Op::Create(1, b("more")), NameError::InodeNumbers);
        w.run(&Op::Unlink(1, b("last"))).unwrap();
        refuse(w, &Op::Mkdir(1, b("more")), NameError::InodeNumbers);
    });
    recovered(&image, &ctx);

    // Link counts at their limit. The checker would miss the other names.
    let mut plant = simple(&ctx, 3);
    plant.add_dir(5, 1);
    plant.add_file(6);
    let key = plant.key(b"dir", 0);
    plant
        .dirs
        .get_mut(&1)
        .unwrap()
        .0
        .push((key, 5, 4, b("dir")));
    let key = plant.key(b"inner", 0);
    plant
        .dirs
        .insert(5, (vec![(key, 6, 8, b("inner"))], packed(1, 1)));
    let lines = &mut plant.dirs.get_mut(&1).unwrap().0;
    lines.sort_unstable();
    plant.dirs.get_mut(&1).unwrap().1 = packed(4, 100);
    plant.inode_plot = packed(6, 15);
    plant.next_inode = 7;
    plant.count_links();
    plant.inodes.get_mut(&2).unwrap().links = u32::MAX;
    plant.inodes.get_mut(&5).unwrap().links = u32::MAX;
    on(&plant.image(&new), &ctx, ORDERS[0], |w| {
        let away = w.make(Op::Mkdir(1, b("away")));
        for op in [
            Op::Link(2, 1, b("x")),
            Op::Mkdir(5, b("x")),
            Op::Rename(1, b("away"), 5, b("x"), true),
        ] {
            assert_eq!(w.run(&op), Err(NameError::Links), "{op:?}");
        }
        let _ = away;
        // One less is still allowed, once.
        w.run(&Op::Unlink(1, name(2, 8))).unwrap();
        w.run(&Op::Link(2, 1, b("x"))).unwrap();
        assert_eq!(w.run(&Op::Link(2, 1, b("y"))), Err(NameError::Links));
    });
}

/// A file with blocks keeps its last name. One with bytes in its record goes.
#[test]
fn files_with_blocks_become_orphans() {
    let (new, ctx) = fresh(200, ORDERS[0]);
    let mut plant = simple(&ctx, 4);
    let with = |number, change: fn(&mut InodeRecord)| {
        let mut r = record(number, mode::S_IFREG | 0o600);
        change(&mut r);
        r
    };
    let inline = with(2, |r| {
        r.mode = mode::S_IFLNK | 0o777;
        r.data_format = fork::INLINE;
        r.data_bytes = 3;
        r.size = 3;
        r.fork[..3].copy_from_slice(b"abc");
    });
    plant.inodes.insert(2, inline);
    let lines = &mut plant.dirs.get_mut(&1).unwrap().0;
    lines.iter_mut().filter(|l| l.1 == 2).for_each(|l| l.2 = 10);
    // One block of data and one of the mapping tree.
    let end = ctx.group.end();
    let shape = Shape::Leaf(0, vec![(0, end - 1, 1, true)]);
    let image = graft(&plant.image(&new), &ctx, 3, 4096, &shape, end - 2);
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        // Another name of it goes without a record.
        w.run(&Op::Link(3, 1, b("twin"))).unwrap();
        w.run(&Op::Rename(1, name(4, 8), 1, name(3, 8), true))
            .unwrap();
        w.run(&Op::Unlink(1, name(2, 8))).unwrap();
        let left: Vec<_> = w.state().inodes.keys().copied().collect();
        assert_eq!(left, [1, 3, 4, 5]);
        assert!(w.state().orphans.is_empty());
    });
    // The last one does not, by either operation.
    for op in [
        Op::Unlink(1, b("twin")),
        Op::Rename(1, name(5, 8), 1, b("twin"), true),
    ] {
        on(&image, &ctx, ORDERS[0], |w| {
            w.run(&op).unwrap();
            let state = w.state();
            assert_eq!(state.orphans, [(3, (1, 0))].into());
            assert_eq!((state.inodes[&3].links, state.inodes[&3].blocks), (0, 2));
        });
    }
}

/// `/a/b/c`, for damage.
pub fn nested(ctx: &Context) -> Plant {
    let mut plant = Plant::new(ctx, 0);
    for (number, parent, n) in [(2, 1, "a"), (3, 2, "b"), (4, 3, "c")] {
        plant.add_dir(number, parent);
        let key = plant.key(n.as_bytes(), 0);
        let lines = vec![(key, number, 4, b(n))];
        plant.dirs.insert(parent, (lines, packed(1, 1)));
    }
    plant.add_dir(5, 4);
    plant.add_file(6);
    let mut lines = vec![
        (plant.key(b"d", 0), 5, 4, b("d")),
        (plant.key(b"f", 0), 6, 8, b("f")),
    ];
    lines.sort_unstable();
    plant.dirs.insert(4, (lines, packed(2, 2)));
    plant.inode_plot = packed(6, 15);
    plant.next_inode = 7;
    plant.count_links();
    plant
}

/// Groups with one contradiction between their trees, the operation that meets
/// it, and the field of its error.
pub fn broken(ctx: &Context) -> Vec<(&'static str, Image, Op, Field)> {
    let (new, _) = fresh(200, ORDERS[0]);
    type Break = fn(&mut Plant);
    let mv = |a: u64, x: &str, c: u64, y: &str| Op::Rename(a, b(x), c, b(y), true);
    let cases: [(&str, Break, Op, Field); 10] = [
        (
            "an entry without an inode",
            |p| p.dirs.get_mut(&4).unwrap().0[0].1 = 40,
            mv(4, "d", 4, "x"),
            Field::EntryInode,
        ),
        (
            "a wrong type",
            |p| {
                p.dirs
                    .get_mut(&4)
                    .unwrap()
                    .0
                    .iter_mut()
                    .for_each(|l| l.2 = 12 - l.2)
            },
            Op::Unlink(4, b("f")),
            Field::EntryType,
        ),
        (
            "another parent",
            |p| p.inodes.get_mut(&5).unwrap().type_word = 2,
            Op::Rmdir(4, b("d")),
            Field::TypeWord,
        ),
        (
            "a cycle",
            |p| p.inodes.get_mut(&2).unwrap().type_word = 4,
            mv(4, "d", 3, "x"),
            Field::TypeWord,
        ),
        (
            "a parent that is a file",
            |p| p.inodes.get_mut(&3).unwrap().type_word = 6,
            mv(4, "d", 3, "x"),
            Field::TypeWord,
        ),
        (
            "a second root",
            |p| p.inodes.get_mut(&3).unwrap().type_word = 3,
            mv(4, "d", 3, "x"),
            Field::TypeWord,
        ),
        (
            "an inode without links",
            |p| p.inodes.get_mut(&6).unwrap().links = 0,
            Op::Unlink(4, b("f")),
            Field::EntryInode,
        ),
        (
            "a counter below the inodes",
            |p| {
                let mut far = p.inodes.remove(&6).unwrap();
                far.number = 9;
                p.inodes.insert(9, far);
            },
            Op::Create(1, b("x")),
            Field::NextInode,
        ),
        (
            "an empty directory with links",
            |p| p.inodes.get_mut(&5).unwrap().links = 3,
            Op::Rmdir(4, b("d")),
            Field::LinkCount,
        ),
        (
            "too few links",
            |p| p.inodes.get_mut(&4).unwrap().links = 2,
            Op::Rmdir(4, b("d")),
            Field::LinkCount,
        ),
    ];
    cases
        .into_iter()
        .map(|(what, damage, op, field)| {
            let mut plant = nested(ctx);
            damage(&mut plant);
            (what, plant.image(&new), op, field)
        })
        .collect()
}

/// Committed damage between trees stops the group, and only after the group
/// has the answer from a readable device.
#[test]
fn damage_between_trees_stops_the_group() {
    let (new, ctx) = fresh(200, ORDERS[0]);
    for (what, image, op, field) in broken(&ctx) {
        on(&image, &ctx, ORDERS[0], |w| {
            let writes = mutations(w.device.trace());
            let from = w.device.trace().len();
            let result = w.run(&op);
            let Err(NameError::View(ViewError::Structure(error))) = result else {
                panic!("{what}: {result:?}");
            };
            assert_eq!(error.field, field, "{what}");
            println!(
                "ATTRIBUTION,{what},visited={},device operations={}",
                w.last.walks.visits,
                w.device.trace().len() - from
            );
            assert!(w.writer.is_stopped(), "{what}");
            assert_eq!(mutations(w.device.trace()), writes);
            let next = w.run(&Op::Create(1, b("later")));
            assert_eq!(next, Err(NameError::View(ViewError::Stopped)), "{what}");
        });
    }
    // The same group without damage.
    let (result, image) = on(&nested(&ctx).image(&new), &ctx, ORDERS[0], |w| {
        w.run(&Op::Rename(4, b("d"), 3, b("x"), true))
    });
    assert_eq!(result, Ok(Done::Changed));
    recovered(&image, &ctx);
}

/// A directory record whose size does not count its blocks.
#[test]
fn a_directory_record_that_contradicts_itself() {
    let (new, ctx) = fresh(200, ORDERS[0]);
    let image = nested(&ctx).image(&new);
    // The inode leaf is the last tree block of the fixture.
    let leaf = ctx.group.data_start() + 4;
    let damaged = poke(&image, leaf, |page: &mut Block| {
        assert_eq!(&page[..8], b"AFS2INOD");
        let record = 64 + 256 * 3;
        page[record + 40..record + 48].copy_from_slice(&8192u64.to_le_bytes());
        crate::inode_seal(page, 3);
    });
    on(&damaged, &ctx, ORDERS[0], |w| {
        let mut work = std::mem::take(&mut w.work);
        let found = lookup_name(&mut w.view(), 4, b"f", &mut work);
        let Err(NameError::View(ViewError::Structure(error))) = found else {
            panic!("{found:?}");
        };
        assert_eq!(error.structure, Structure::InodeRecord);
        assert!(w.writer.is_stopped());
    });
}

/// A block that a caller stages wrongly in its own plan is the plan's problem.
/// The committed group goes on.
#[test]
fn a_mistake_in_a_plan_stays_in_the_plan() {
    let (new, ctx) = fresh(200, ORDERS[0]);
    let image = nested(&ctx).image(&new);
    let mut sheets = Sheets::new(250, 64);
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        let mut page = [0; 4096];
        let root = {
            let mut view = w.view();
            inode_root(&view.anchor(&mut page).unwrap())
        };
        let writer: &Writer<'_> = w.writer;
        let need = Need::images(1);
        let mut plan = w
            .ledger
            .begin(w.device, writer, sheets.storage(), &need)
            .unwrap();
        let claim = {
            let mut view = plan.view(w.device, writer).unwrap();
            lookup(&mut view, &root, 1, &mut page)
                .unwrap()
                .path()
                .next()
                .unwrap()
                .to_owned()
        };
        // Directory 5 names another parent now.
        let record = 64 + 256 * 4;
        page[record + 112..record + 120].copy_from_slice(&2u64.to_le_bytes());
        page[48..56].copy_from_slice(&plan.sequence().to_le_bytes());
        crate::inode_seal(&mut page, 4);
        w.ledger
            .put::<SimError, _, _>(writer, &mut plan, &claim, &page)
            .unwrap();
        let mut ns = Namespace {
            device: &mut *w.device,
            writer,
            ledger: &mut *w.ledger,
            work: &mut *w.work,
            is_open: &|_| false,
            counts: Default::default(),
        };
        let op = Op::Rmdir(4, b("d"));
        let result = apply(&mut ns, &mut plan, &op, 7);
        assert!(matches!(
            result,
            Err(NameError::View(ViewError::Structure(Error {
                field: Field::TypeWord,
                ..
            })))
        ));
        w.ledger.abort(plan);
        assert!(!w.writer.is_stopped());
        assert_eq!(w.run(&op), Ok(Done::Changed));
    });
    recovered(&image, &ctx);
}

/// Parent walks end at the root, find ancestors and stay within the count of
/// directories.
#[test]
fn parent_walks_are_bounded() {
    let (new, ctx) = fresh(200, ORDERS[0]);
    let image: Image = nested(&ctx).image(&new);
    on(&image, &ctx, ORDERS[0], |w| {
        let mut page = [0; 4096];
        for (start, ancestor, want) in [
            (5, 1, true),
            (5, 2, true),
            (5, 5, true),
            (2, 5, false),
            (1, 2, false),
            (5, 6, false),
        ] {
            assert_eq!(
                is_below(&mut w.view(), start, ancestor, &mut page),
                Ok(want)
            );
        }
        let mut view = w.view();
        assert_eq!(is_below(&mut view, 5, 77, &mut page), Ok(false));
        // The anchor and one lookup for each of the five directories.
        assert_eq!(view.counts.visits, 5);
        assert_eq!(
            is_below(&mut view, 6, 1, &mut page),
            Err(NameError::NotDirectory)
        );
        assert_eq!(
            is_below(&mut view, 60, 1, &mut page),
            Err(NameError::NotFound)
        );
        assert_eq!(inode(&mut view, 60, &mut page), Ok(None));
        let mut work = std::mem::take(&mut w.work);
        let up = lookup_name(&mut w.view(), 5, b"..", &mut work)
            .unwrap()
            .unwrap();
        assert_eq!((up.0, up.1.number), (None, 4));
        let same = lookup_name(&mut w.view(), 1, b"..", &mut work)
            .unwrap()
            .unwrap();
        assert_eq!(same.1.number, 1);
    });
}

/// Images, storage and space run out before anything changes, and the plan
/// keeps its earlier operations.
#[test]
fn budgets_refuse_whole_operations() {
    let (image, ctx) = fresh(200, ORDERS[0]);
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        // One operation fits in 56 pages of storage and three of them stay in
        // use. The next refusal leaves them in place. In 250 pages all nine
        // fit, because each gives its unused images back.
        for (homes, freed, fits) in [(56, 128, 1), (53, 128, 0), (250, 128, 9)] {
            w.sheets = Sheets::new(homes, freed);
            let mut done = 0;
            w.plan(|ns, plan| {
                for i in 0..9 {
                    let op = Op::Create(1, name(1_000 * homes as u64 + i, 9));
                    let images = plan.images();
                    match apply(ns, plan, &op, 5) {
                        Ok(_) => done += 1,
                        Err(NameError::Plan(PlanError::Resource(ResourceError {
                            limit, ..
                        }))) => {
                            assert_eq!(limit, homes as u64);
                            assert_eq!(plan.images(), images);
                            break;
                        }
                        other => panic!("{other:?}"),
                    }
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(done, fits);
            assert!(PURPOSES.iter().all(|p| w.ledger.promised(*p) == 0));
        }
        assert_eq!(w.state().inodes.len(), 11);
        // No room to note released blocks.
        w.sheets = Sheets::new(250, 1);
        let before = w.state();
        let result = w.run(&Op::Unlink(1, name(56_000, 9)));
        assert!(matches!(
            result,
            Err(NameError::Plan(PlanError::Resource(_)))
        ));
        assert_eq!(w.state(), before);
        // More than one transaction holds.
        w.sheets = Sheets::new(300, 128);
        let result = w.plan(|ns, plan| {
            let need = Need::images(200);
            ns.ledger.join(ns.device, ns.writer, plan, &need)?;
            apply(ns, plan, &Op::Create(1, b("x")), 5)
        });
        assert_eq!(
            result,
            Err(NameError::Plan(PlanError::Images {
                needed: 254,
                limit: 250
            }))
        );
        assert_eq!(w.state(), before);
        w.make(Op::Create(1, b("x")));
    });
    recovered(&image, &ctx);
}

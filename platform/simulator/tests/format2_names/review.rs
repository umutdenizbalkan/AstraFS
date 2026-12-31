// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Regressions of the first PR #48 review: checks before a promotion to root,
//! promises of a plan that shrinks, the source of a contradiction next to
//! other edits, a rename in a full leaf at the greatest height, and a rename
//! between two names of one inode.

use crate::{
    desk::Sheets,
    grove::seal,
    plant::{Plant, Plot, chain, packed},
    refusals::{b, broken, nested},
    rig::{Heap, mutations, poke},
    world::{
        Done, ORDERS, Op, PURPOSES, World, apply, fresh, name, on, recovered, sized, state_of,
    },
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        alloc::{Need, Plan, PlanError, Purpose, ReleaseError},
        anchor::Anchor,
        error::Field,
        journal::writer::Clean,
        names::NameError,
        namespace::Namespace,
        tree::{BlockClaim, Root, directory_root, inode_root, lookup},
        view::ViewError,
    },
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};

pub type Fail = NameError<SimError>;
pub type Desk<'n, 'a, 's, 'l> = Namespace<'n, 'a, 's, 'l, Simulator, Heap>;
pub type OwnEdit = Box<dyn Fn(&mut Desk<'_, '_, '_, '_>, &mut Plan<'_, Heap>)>;
/// An edit that a caller stages itself, next to the operations.
pub type Edit<'e> = &'e dyn Fn(&mut Desk<'_, '_, '_, '_>, &mut Plan<'_, Heap>);

pub fn field(error: &Fail) -> Field {
    match error {
        NameError::View(ViewError::Structure(error)) => error.field,
        other => panic!("{other:?}"),
    }
}

/// What a plan with `edits` of the caller's own says about each of `ops`. The
/// plan is dropped.
pub fn planned(
    w: &mut World<'_, '_, '_, Simulator>,
    edits: &[Edit<'_>],
    ops: &[Op],
) -> Vec<Result<Done, Fail>> {
    let mut sheets = Sheets::new(250, 64);
    let writer = &*w.writer;
    let need = Need::images(20);
    let begun = w.ledger.begin(w.device, writer, sheets.storage(), &need);
    let mut plan = begun.unwrap();
    let mut ns = Namespace {
        device: &mut *w.device,
        writer,
        ledger: &mut *w.ledger,
        work: &mut *w.work,
        is_open: &|_| false,
        counts: Default::default(),
    };
    for edit in edits {
        edit(&mut ns, &mut plan);
    }
    let results = ops
        .iter()
        .map(|op| apply(&mut ns, &mut plan, op, 7))
        .collect();
    w.ledger.abort(plan);
    assert!(PURPOSES.iter().all(|p| w.ledger.promised(*p) == 0));
    results
}

/// The block at `level` on the way to `key`, as the plan sees it.
fn block<K: astrafs_core::format2::tree::Tree>(
    ns: &mut Desk<'_, '_, '_, '_>,
    plan: &Plan<'_, Heap>,
    root: &Root<K>,
    key: u64,
    level: u8,
) -> (BlockClaim, Block) {
    let mut page = [0; 4096];
    let claim = {
        let mut view = plan.view(ns.device, ns.writer).unwrap();
        let found = lookup(&mut view, root, key, &mut page).unwrap();
        found
            .path()
            .find(|c| c.level() == level)
            .unwrap()
            .to_owned()
    };
    let home = claim.address();
    // The lookup leaves the leaf in the page. An upper block is read again.
    let page = match level {
        0 => page,
        _ => match ns.writer.pinned(home) {
            Some(pin) => *pin,
            None => {
                let mut out = [0; 4096];
                astrafs_core::ReadBlocks::read(ns.device, home, &mut out).unwrap();
                out
            }
        },
    };
    (claim, page)
}

/// Stage a changed copy of a tree block, sealed.
fn put(
    ns: &mut Desk<'_, '_, '_, '_>,
    plan: &mut Plan<'_, Heap>,
    claim: &BlockClaim,
    mut page: Block,
    change: impl FnOnce(&mut Block),
) {
    change(&mut page);
    page[48..56].copy_from_slice(&plan.sequence().to_le_bytes());
    seal(&mut page);
    ns.ledger
        .put::<SimError, _, _>(ns.writer, plan, claim, &page)
        .unwrap();
}

/// Stage inode `number` with other bytes in its record.
pub fn edit_inode(
    ns: &mut Desk<'_, '_, '_, '_>,
    plan: &mut Plan<'_, Heap>,
    number: u64,
    change: impl FnOnce(&mut [u8]),
) {
    let root = inode_root(plan.anchor());
    let (claim, page) = block(ns, plan, &root, number, 0);
    let count = usize::from(claim.envelope().count);
    let slot = (0..count)
        .find(|i| page[64 + 256 * i..72 + 256 * i] == number.to_le_bytes())
        .unwrap();
    put(ns, plan, &claim, page, |page| {
        change(&mut page[64 + 256 * slot..320 + 256 * slot]);
        crate::inode_seal(page, slot);
    });
}

fn tree_of(
    ns: &mut Desk<'_, '_, '_, '_>,
    plan: &Plan<'_, Heap>,
    number: u64,
) -> Root<astrafs_core::format2::tree::Directory> {
    let mut page = [0; 4096];
    let root = inode_root(plan.anchor());
    let mut view = plan.view(ns.device, ns.writer).unwrap();
    let record = lookup(&mut view, &root, number, &mut page).unwrap().item;
    directory_root(&record.unwrap()).unwrap().unwrap()
}

/// Stage the leaf of directory `number` that holds `key`.
fn edit_dir(
    ns: &mut Desk<'_, '_, '_, '_>,
    plan: &mut Plan<'_, Heap>,
    number: u64,
    key: u64,
    change: impl FnOnce(&mut Block),
) {
    let root = tree_of(ns, plan, number);
    let (claim, page) = block(ns, plan, &root, key, 0);
    put(ns, plan, &claim, page, change);
}

pub fn same_anchor(ns: &mut Desk<'_, '_, '_, '_>, plan: &mut Plan<'_, Heap>) {
    let anchor = *plan.anchor();
    ns.ledger
        .set_anchor::<SimError, _, _>(ns.writer, plan, &anchor)
        .unwrap();
}

pub fn edit_anchor(
    change: fn(&mut Anchor),
) -> impl Fn(&mut Desk<'_, '_, '_, '_>, &mut Plan<'_, Heap>) {
    move |ns, plan| {
        let mut anchor = *plan.anchor();
        change(&mut anchor);
        ns.ledger
            .set_anchor::<SimError, _, _>(ns.writer, plan, &anchor)
            .unwrap();
    }
}

/// The group is stopped for commits and checkpoints, and wrote nothing.
pub fn check_stopped(w: &mut World<'_, '_, '_, Simulator>, what: &str) {
    assert!(w.writer.is_stopped(), "{what}");
    let writes = mutations(w.device.trace());
    let next = w.run(&Op::Create(1, b("later")));
    assert_eq!(next, Err(NameError::View(ViewError::Stopped)), "{what}");
    assert!(
        w.writer.checkpoint(w.device, Clean::Never).is_err(),
        "{what}"
    );
    assert_eq!(mutations(w.device.trace()), writes);
}

/// The group goes on: `op` commits, and a checkpoint works.
pub fn check_usable(w: &mut World<'_, '_, '_, Simulator>, op: &Op, what: &str) {
    assert!(!w.writer.is_stopped(), "{what}");
    let done = w.run(op);
    assert!(done.is_ok(), "{what}: {done:?}");
    w.checkpoint();
    w.state();
}

// ---- F1: promotion to root ----

/// A directory whose root has two children of `level - 1` nodes in a row with
/// one item each. Returns the group and both names in key order.
fn two_branches(level: u8) -> (Plant, Image, Context, [Vec<u8>; 2]) {
    let (new, ctx) = fresh(400, ORDERS[0]);
    let mut plant = Plant::new(&ctx, 2);
    let mut all = [b("one"), b("two")];
    all.sort_by_key(|n| plant.key(n, 0));
    let mut lines: Vec<_> = (2..)
        .zip(&all)
        .map(|(i, n)| (plant.key(n, 0), i, 8, n.clone()))
        .collect();
    lines.sort_unstable();
    let plot = Plot::Node(vec![chain(level - 1, 1), chain(level - 1, 1)]);
    plant.dirs.insert(1, (lines, plot));
    plant.count_links();
    (plant, new, ctx, all)
}

/// Blocks of the branch `side` of [`two_branches`], from the top to the leaf.
/// The fixture numbers its blocks in the order of a walk.
fn branch(ctx: &Context, level: u8, side: u64) -> Vec<u64> {
    let first = ctx.group.data_start() + 1 + side * u64::from(level);
    (first..first + u64::from(level)).collect()
}

/// Damage for a block below the root, which its own checks and checksum
/// cannot show or can.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Harm {
    /// A first key outside of what the parents say.
    Interval,
    Checksum,
    Owner,
    /// The bitmap calls the block free.
    Free,
}

fn set_first_key(page: &mut Block, key: u64) {
    page[64..72].copy_from_slice(&key.to_le_bytes());
}

/// A key on the other side of the separator between both branches. The low
/// branch gets a key of the high one and the other way round.
fn foreign_key(plant: &Plant, all: &[Vec<u8>; 2], survivor: usize) -> u64 {
    let high = plant.key(&all[1], 0);
    if survivor == 0 { high + 5 } else { high - 5 }
}

fn harm(image: &Image, ctx: &Context, home: u64, how: Harm, key: u64) -> Image {
    if how == Harm::Free {
        let bit = home - ctx.group.start();
        let image = poke(image, ctx.group.bitmap_start(), |page| {
            page[64 + (bit / 8) as usize] &= !(1 << (bit % 8));
            seal(page);
        });
        return image;
    }
    poke(image, home, |page| {
        match how {
            Harm::Interval => set_first_key(page, key),
            Harm::Owner => page[40..48].copy_from_slice(&2u64.to_le_bytes()),
            _ => page[300] ^= 1,
        }
        if how != Harm::Checksum {
            seal(page);
        }
    })
}

/// Every block of the branch that becomes the tree is checked before one of
/// them becomes its root, the leaf included.
#[test]
fn a_damaged_survivor_does_not_become_the_root() {
    let mut cases = 0;
    for level in [1u8, 2, 4, 7] {
        for survivor in [0usize, 1] {
            let (plant, new, ctx, all) = two_branches(level);
            let image = plant.image(&new);
            let op = Op::Unlink(1, all[1 - survivor].clone());
            let key = foreign_key(&plant, &all, survivor);
            for home in branch(&ctx, level, survivor as u64) {
                for how in [Harm::Interval, Harm::Checksum, Harm::Owner, Harm::Free] {
                    // The bitmap only matters for the block that stays. The
                    // others are released, which META2c.1 checks.
                    let bad = harm(&image, &ctx, home, how, key);
                    on(&bad, &ctx, ORDERS[0], |w| {
                        let writes = mutations(w.device.trace());
                        let what = format!("{level} {survivor} {home} {how:?}");
                        let result = w.run(&op);
                        assert!(
                            matches!(result, Err(NameError::View(ViewError::Structure(_)))),
                            "{what}: {result:?}"
                        );
                        assert_eq!(mutations(w.device.trace()), writes, "{what}");
                        check_stopped(w, &what);
                    });
                    cases += 1;
                }
            }
            // The same branches without damage.
            let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
                w.run(&op).unwrap();
                let state = w.state();
                let leaf = *branch(&ctx, level, survivor as u64).last().unwrap();
                assert_eq!(state.inodes[&1].tree, Some((leaf, 0)));
                assert!(state.used.contains(&leaf));
            });
            recovered(&image, &ctx);
        }
    }
    println!("PROMOTION,damaged survivors={cases}");
}

/// The same with the bad block in a pin, over a sound home.
#[test]
fn a_damaged_pin_does_not_become_the_root() {
    for level in [1u8, 2, 4] {
        for survivor in [0usize, 1] {
            let (plant, new, ctx, all) = two_branches(level);
            let image = plant.image(&new);
            let names = plant.key(&all[survivor], 0);
            let key = foreign_key(&plant, &all, survivor);
            on(&image, &ctx, ORDERS[0], |w| {
                w.plan(|ns, plan| {
                    let need = Need::images(1);
                    ns.ledger.join(ns.device, ns.writer, plan, &need)?;
                    edit_dir(ns, plan, 1, names, |page| set_first_key(page, key));
                    Ok(())
                })
                .unwrap();
                assert!(!w.writer.is_stopped());
                let result = w.run(&Op::Unlink(1, all[1 - survivor].clone()));
                assert!(
                    matches!(result, Err(NameError::View(ViewError::Structure(_)))),
                    "{level} {survivor}: {result:?}"
                );
                check_stopped(w, "pin");
            });
        }
    }
}

/// A bad survivor that only the plan has staged spoils the plan alone, and a
/// sound staged one is promoted.
#[test]
fn a_staged_survivor_is_judged_in_the_plan() {
    for level in [1u8, 2, 4, 7] {
        for survivor in [0usize, 1] {
            let (plant, new, ctx, all) = two_branches(level);
            let image = plant.image(&new);
            let names = plant.key(&all[survivor], 0);
            let key = foreign_key(&plant, &all, survivor);
            let op = Op::Unlink(1, all[1 - survivor].clone());
            let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
                for at in 0..level {
                    // Any block of the branch.
                    let bad: Edit<'_> = &|ns, plan| {
                        let root = tree_of(ns, plan, 1);
                        let (claim, page) = block(ns, plan, &root, names, at);
                        put(ns, plan, &claim, page, |page| set_first_key(page, key));
                    };
                    let what = format!("{level} {survivor} {at}");
                    let result = planned(w, &[bad], std::slice::from_ref(&op)).remove(0);
                    assert!(
                        matches!(result, Err(NameError::View(ViewError::Structure(_)))),
                        "{what}: {result:?}"
                    );
                    assert!(!w.writer.is_stopped(), "{what}");
                }
                let same: Edit<'_> = &|ns, plan| edit_dir(ns, plan, 1, names, |_| ());
                let result = planned(w, &[same], std::slice::from_ref(&op)).remove(0);
                assert_eq!(result, Ok(Done::Changed));
                check_usable(w, &op, "sound");
            });
            recovered(&image, &ctx);
        }
    }
}

/// A block that this plan already gives back cannot become the root.
#[test]
fn a_released_block_does_not_become_the_root() {
    for level in [1u8, 3] {
        let (plant, new, ctx, all) = two_branches(level);
        let image = plant.image(&new);
        let op = Op::Unlink(1, all[1].clone());
        let key = plant.key(&all[0], 0);
        let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
            let give: Edit<'_> = &|ns, plan| {
                let root = tree_of(ns, plan, 1);
                let (claim, _) = block(ns, plan, &root, key, 0);
                ns.ledger
                    .release_block(ns.device, ns.writer, plan, &claim)
                    .unwrap();
            };
            let result = planned(w, &[give], std::slice::from_ref(&op)).remove(0);
            let leaf = *branch(&ctx, level, 0).last().unwrap();
            assert_eq!(
                result,
                Err(NameError::Plan(PlanError::Release {
                    block: leaf,
                    reason: ReleaseError::Twice
                }))
            );
            check_usable(w, &op, "released");
        });
        recovered(&image, &ctx);
    }
}

/// Each read of a collapse fails once. Nothing is judged, the group goes on,
/// and the same operation works in the next plan.
#[test]
fn failed_reads_of_a_survivor_decide_nothing() {
    for level in [1u8, 2, 4] {
        let (plant, new, ctx, all) = two_branches(level);
        let image = plant.image(&new);
        let op = Op::Unlink(1, all[1].clone());
        let leaf = *branch(&ctx, level, 0).last().unwrap();
        let mut leaf_failed = false;
        for at in 0.. {
            let (done, after) = on(&image, &ctx, ORDERS[0], |w| {
                let fail: Edit<'_> = &|ns, _| {
                    let from = ns.device.trace().len();
                    let fault = Fault::Io(Edge::Before);
                    ns.device.inject_at(from + at, fault).unwrap();
                };
                let result = planned(w, &[fail], std::slice::from_ref(&op)).remove(0);
                let done = result.is_ok();
                if !done {
                    assert!(
                        matches!(result, Err(NameError::View(ViewError::Read { .. }))),
                        "{result:?}"
                    );
                    leaf_failed |= w.device.trace().last() == Some(&Operation::Read(leaf));
                    check_usable(w, &op, "after a failed read");
                }
                done
            });
            recovered(&after, &ctx);
            if done {
                break;
            }
        }
        assert!(leaf_failed, "the last leaf is never read");
    }
}

/// A rename splits the root and then removes the old name below the new root,
/// which no record names yet. A neighbor there that only the plan has wrong is
/// still the plan's mistake, and a committed one still stops the group.
#[test]
fn a_new_root_does_not_hide_the_source() {
    let (new, ctx) = fresh(2_000, ORDERS[0]);
    let count = 14 + 2 * 250;
    let mut plant = Plant::new(&ctx, count);
    let mut wide: Vec<_> = (0..1_000).map(|i| name(i, 255)).collect();
    wide.sort_by_key(|n| plant.key(n, 0));
    wide.truncate(15);
    let next = wide.remove(7);
    let last = plant.key(&wide[13], 0);
    let mut rest: Vec<_> = (100_000..102_000)
        .map(|i| name(i, 6))
        .filter(|n| plant.key(n, 0) > last)
        .collect();
    rest.sort_by_key(|n| plant.key(n, 0));
    rest.truncate(500);
    let (neighbor, old) = (plant.key(&rest[200], 0), rest[202].clone());
    let lines = wide
        .into_iter()
        .chain(rest)
        .zip(2..)
        .map(|(n, i)| (plant.key(&n, 0), i, 8, n))
        .collect();
    let mut leaves = vec![Plot::Leaf(14)];
    leaves.extend((0..250).map(|_| Plot::Leaf(2)));
    plant.dirs.insert(1, (lines, Plot::Node(leaves)));
    plant.count_links();
    let image = plant.image(&new);
    let op = Op::Rename(1, old, 1, next, false);
    let gid: Edit<'_> = &|ns, plan| edit_inode(ns, plan, 1, |r| r[28] = 9);
    let bad: Edit<'_> = &|ns, plan| {
        edit_dir(ns, plan, 1, neighbor, |page| set_first_key(page, 5));
    };
    let ((), after) = on(&image, &ctx, ORDERS[0], |w| {
        for edits in [&[bad][..], &[gid, bad]] {
            let result = planned(w, edits, std::slice::from_ref(&op)).remove(0);
            assert!(
                matches!(result, Err(NameError::View(ViewError::Structure(_)))),
                "{result:?}"
            );
            assert!(!w.writer.is_stopped());
        }
        check_usable(w, &op, "new root");
        assert_eq!(w.state().inodes[&1].tree.unwrap().1, 2);
    });
    recovered(&after, &ctx);

    // The same block, wrong on the device.
    let home = ctx.group.data_start();
    let home = (home..home + 300)
        .find(|b| {
            let page = crate::rig::peek(&image, *b);
            page[..4] == crate::rig::peek(&image, home)[..4]
                && page[64..72] == neighbor.to_le_bytes()
        })
        .unwrap();
    let broken = harm(&image, &ctx, home, Harm::Interval, 5);
    for edits in [&[][..], &[gid]] {
        on(&broken, &ctx, ORDERS[0], |w| {
            let result = planned(w, edits, std::slice::from_ref(&op)).remove(0);
            assert!(matches!(
                result,
                Err(NameError::View(ViewError::Structure(_)))
            ));
            check_stopped(w, "neighbor");
        });
    }
}

// ---- F2: promises of a plan that shrinks ----

/// One block above the reserve: a file, its removal and another file in one
/// plan.
#[test]
fn a_returned_block_can_be_promised_again() {
    for order in ORDERS {
        let (new, ctx) = fresh(200, order);
        let mut plant = Plant::new(&ctx, 0);
        plant.count_links();
        // One block is the inode leaf.
        let space = ctx.group.end() - ctx.group.data_start();
        plant.reserve = Some(space - 2);
        let image = plant.image(&new);
        let ((), image) = on(&image, &ctx, order, |w| {
            // A plan that is dropped, and one that commits.
            for keep in [false, true] {
                let mut sheets = Sheets::new(250, 64);
                let writer = &mut *w.writer;
                let begun = w
                    .ledger
                    .begin(w.device, writer, sheets.storage(), &Need::default());
                let mut plan = begun.unwrap();
                let mut ns = Namespace {
                    device: &mut *w.device,
                    writer,
                    ledger: &mut *w.ledger,
                    work: &mut *w.work,
                    is_open: &|_| false,
                    counts: Default::default(),
                };
                for op in [
                    Op::Create(1, b("a")),
                    Op::Unlink(1, b("a")),
                    Op::Create(1, b("b")),
                ] {
                    let done = apply(&mut ns, &mut plan, &op, 5);
                    assert!(done.is_ok(), "{op:?}: {done:?}");
                }
                assert_eq!(plan.drawn(Purpose::Ordinary), (1, 1));
                // Another block is really not there, and the refusal is exact.
                let sub = apply(&mut ns, &mut plan, &Op::Mkdir(1, b("c")), 5).unwrap();
                let Done::New(sub) = sub else { panic!() };
                let more = apply(&mut ns, &mut plan, &Op::Create(sub, b("d")), 5);
                assert!(matches!(
                    more,
                    Err(NameError::Plan(PlanError::NoSpace {
                        needed: 1,
                        promised: 1,
                        ..
                    }))
                ));
                assert_eq!(plan.drawn(Purpose::Ordinary), (1, 1));
                assert_eq!(ns.ledger.promised(Purpose::Ordinary), 1);
                if keep {
                    w.ledger
                        .commit(w.device, writer, &mut plan, &[], order)
                        .unwrap();
                }
                w.ledger.abort(plan);
                assert!(PURPOSES.iter().all(|p| w.ledger.promised(*p) == 0));
            }
            assert_eq!(w.state().names[&1].len(), 2);
        });
        recovered(&image, &ctx);
    }
}

/// 57 images: three stay in use after the removal, and 54 fit again.
#[test]
fn returned_images_can_be_promised_again() {
    let (image, ctx) = fresh(200, ORDERS[0]);
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        w.sheets = Sheets::new(57, 64);
        w.plan(|ns, plan| {
            apply(ns, plan, &Op::Create(1, b("a")), 5)?;
            assert_eq!((plan.images(), plan.limit()), (4, 4));
            apply(ns, plan, &Op::Unlink(1, b("a")), 5)?;
            assert_eq!((plan.images(), plan.limit()), (3, 3));
            apply(ns, plan, &Op::Create(1, b("b")), 5)
        })
        .unwrap();
        assert_eq!(w.state().names[&1].len(), 1);
    });
    recovered(&image, &ctx);
}

/// What a plan holds after many cycles is what it holds after one.
#[test]
fn promises_do_not_pile_up() {
    const CYCLES: u64 = 600;
    for order in ORDERS {
        let (image, ctx) = fresh(400, order);
        let ((), image) = on(&image, &ctx, order, |w| {
            let mut most = (0, 0);
            w.plan(|ns, plan| {
                // The caller's own promise, which no operation may use up.
                let need = Need::images(7)
                    .with(Purpose::Ordinary, 5)
                    .with(Purpose::Overwrite, 2);
                ns.ledger.join(ns.device, ns.writer, plan, &need)?;
                for i in 0..CYCLES {
                    // Every tenth cycle grows both trees first.
                    let many = if i % 10 == 0 { 20 } else { 1 };
                    for k in 0..many {
                        apply(ns, plan, &Op::Create(1, name(k, 255)), 5)?;
                    }
                    most = most.max((plan.images(), plan.drawn(Purpose::Ordinary).1));
                    for k in 0..many {
                        apply(ns, plan, &Op::Unlink(1, name(k, 255)), 5)?;
                    }
                    assert_eq!((plan.images(), plan.limit()), (3, 3 + 7), "cycle {i}");
                    assert_eq!(plan.drawn(Purpose::Ordinary), (0, 5));
                    assert_eq!(plan.drawn(Purpose::Overwrite), (0, 2));
                    assert_eq!(ns.ledger.promised(Purpose::Ordinary), 5);
                    assert_eq!(ns.ledger.promised(Purpose::Overwrite), 2);
                }
                Ok(())
            })
            .unwrap();
            println!(
                "CYCLES,count={CYCLES},most images={},most promised={}",
                most.0, most.1
            );
            assert!(PURPOSES.iter().all(|p| w.ledger.promised(*p) == 0));
            let state = w.state();
            assert_eq!((state.used.len(), state.inodes.len()), (1, 1));
            // The numbers of the dropped files are spent.
            let made = CYCLES + CYCLES / 10 * 19;
            assert_eq!(state.next_inode, 2 + made);
        });
        recovered(&image, &ctx);
    }
}

/// Another open plan keeps its promise while the first one shrinks and is
/// refused, and gets it back only from its own end.
#[test]
fn a_shrinking_plan_leaves_other_promises_alone() {
    let (new, ctx) = fresh(200, ORDERS[0]);
    let mut plant = Plant::new(&ctx, 0);
    plant.count_links();
    let space = ctx.group.end() - ctx.group.data_start();
    // Three blocks above the reserve.
    plant.reserve = Some(space - 4);
    let image = plant.image(&new);
    let mut sheets = [Sheets::new(250, 64), Sheets::new(250, 64)];
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        let [one, two] = &mut sheets;
        let writer = &*w.writer;
        let held = Need::images(4).with(Purpose::Ordinary, 2);
        let other = w
            .ledger
            .begin(w.device, writer, two.storage(), &held)
            .unwrap();
        let begun = w
            .ledger
            .begin(w.device, writer, one.storage(), &Need::default());
        let mut plan = begun.unwrap();
        let mut ns = Namespace {
            device: &mut *w.device,
            writer,
            ledger: &mut *w.ledger,
            work: &mut *w.work,
            is_open: &|_| false,
            counts: Default::default(),
        };
        for i in 0..5 {
            let (a, c) = (b("a"), name(i, 9));
            apply(&mut ns, &mut plan, &Op::Mkdir(1, a.clone()), 5).unwrap();
            assert_eq!(ns.ledger.promised(Purpose::Ordinary), 3);
            let sub = plan.anchor().next_inode - 1;
            let full = apply(&mut ns, &mut plan, &Op::Create(sub, c), 5);
            assert!(matches!(
                full,
                Err(NameError::Plan(PlanError::NoSpace { promised: 3, .. }))
            ));
            apply(&mut ns, &mut plan, &Op::Rmdir(1, a), 5).unwrap();
            assert_eq!(ns.ledger.promised(Purpose::Ordinary), 2);
            assert_eq!(other.drawn(Purpose::Ordinary), (0, 2));
        }
        w.ledger.abort(other);
        assert_eq!(w.ledger.promised(Purpose::Ordinary), 0);
        w.ledger.abort(plan);
        assert!(PURPOSES.iter().all(|p| w.ledger.promised(*p) == 0));
        w.make(Op::Create(1, b("x")));
    });
    recovered(&image, &ctx);
}

// ---- F3: the source of a contradiction ----

/// Edits of the caller that have nothing to do with the damage.
pub fn unrelated(ctx: &Context) -> [(&'static str, OwnEdit); 4] {
    // `/a` holds only the name `b`.
    let key = Plant::new(ctx, 0).key(b"b", 0);
    let gid = |ns: &mut Desk<'_, '_, '_, '_>, plan: &mut Plan<'_, Heap>| {
        edit_inode(ns, plan, 1, |r| {
            r[28..32].copy_from_slice(&9u32.to_le_bytes())
        });
    };
    [
        ("the same anchor", Box::new(same_anchor)),
        ("another inode", Box::new(gid)),
        (
            "another directory",
            Box::new(move |ns, plan| edit_dir(ns, plan, 2, key, |_| ())),
        ),
        (
            "all three",
            Box::new(move |ns, plan| {
                same_anchor(ns, plan);
                gid(ns, plan);
                edit_dir(ns, plan, 2, key, |_| ());
            }),
        ),
    ]
}

/// Damage that no plant can make, on top of the cases in `refusals`.
pub fn poked(ctx: &Context) -> Vec<(&'static str, Image, Op, Field)> {
    let (new, _) = fresh(200, ORDERS[0]);
    let image = nested(ctx).image(&new);
    let anchor = |at: usize, value: u64| {
        poke(&image, ctx.group.start(), |page| {
            page[at..at + 8].copy_from_slice(&value.to_le_bytes());
            seal(page);
        })
    };
    let leaf = ctx.group.data_start() + 4;
    // Directory 3 has the one name `c` in one block and claims two.
    let blocks = poke(&image, leaf, |page| {
        let record = 64 + 256 * 2;
        page[record + 40..record + 48].copy_from_slice(&8192u64.to_le_bytes());
        page[record + 48..record + 56].copy_from_slice(&2u64.to_le_bytes());
        crate::inode_seal(page, 2);
    });
    let both = poke(&anchor(104, 1), ctx.group.start(), |page| {
        page[112..120].copy_from_slice(&1u64.to_le_bytes());
        seal(page);
    });
    vec![
        (
            "one inode counted",
            both,
            Op::Unlink(4, b("f")),
            Field::Inodes,
        ),
        (
            "one directory counted",
            anchor(112, 1),
            Op::Rmdir(4, b("d")),
            Field::Inodes,
        ),
        (
            "blocks that no tree has",
            blocks,
            Op::Rename(3, b("c"), 1, b("c"), true),
            Field::Blocks,
        ),
    ]
}

/// Committed damage stops the group whatever else the plan has staged.
#[test]
fn unrelated_edits_do_not_hide_committed_damage() {
    let (_, ctx) = fresh(200, ORDERS[0]);
    let mut all = broken(&ctx);
    all.extend(poked(&ctx));
    let mut cases = 0;
    let mut most = 0;
    for (what, image, op, wrong) in &all {
        for (edit_name, edit) in &unrelated(&ctx) {
            let what = format!("{what} beside {edit_name}");
            on(image, &ctx, ORDERS[0], |w| {
                let writes = mutations(w.device.trace());
                let from = w.device.trace().len();
                let result = planned(w, &[&**edit], std::slice::from_ref(op)).remove(0);
                let reads = w.device.trace().len() - from;
                most = most.max(reads);
                assert_eq!(field(&result.unwrap_err()), *wrong, "{what}");
                assert_eq!(mutations(w.device.trace()), writes, "{what}");
                check_stopped(w, &what);
            });
            cases += 1;
        }
    }
    println!("CONTRADICTION,committed={cases},most device operations={most}");
}

/// Contradictions that only the plan of the caller has made, in the group of [`nested`].
pub fn staged() -> Vec<(&'static str, OwnEdit, Op, Field)> {
    let set = |number: u64, at: usize, value: u64| {
        move |ns: &mut Desk<'_, '_, '_, '_>, plan: &mut Plan<'_, Heap>| {
            edit_inode(ns, plan, number, |r| {
                let bytes = value.to_le_bytes();
                let width = if at == 20 { 4 } else { 8 };
                r[at..at + width].copy_from_slice(&bytes[..width]);
            });
        }
    };
    let few = edit_anchor(|a| (a.inodes, a.directories) = (1, 1));
    let one_dir = edit_anchor(|a| a.directories = 1);
    // set_anchor refuses a decreasing counter. Stage the same collision
    // in the last inode record so that create still has to detect it.
    let low = set(6, 0, 7);
    let size_and_blocks = |ns: &mut Desk<'_, '_, '_, '_>, plan: &mut Plan<'_, Heap>| {
        edit_inode(ns, plan, 3, |r| {
            r[40..48].copy_from_slice(&8192u64.to_le_bytes());
            r[48..56].copy_from_slice(&2u64.to_le_bytes());
        });
    };
    let gone = |ns: &mut Desk<'_, '_, '_, '_>, plan: &mut Plan<'_, Heap>| {
        edit_inode(ns, plan, 6, |r| r[20..24].fill(0));
    };
    let away = Op::Rename(3, b("c"), 1, b("c"), true);
    let rmdir = Op::Rmdir(4, b("d"));
    let unlink = Op::Unlink(4, b("f"));
    vec![
        (
            "counted inodes",
            Box::new(few),
            unlink.clone(),
            Field::Inodes,
        ),
        (
            "counted directories",
            Box::new(one_dir),
            rmdir.clone(),
            Field::Inodes,
        ),
        (
            "next inode",
            Box::new(low),
            Op::Create(1, b("x")),
            Field::NextInode,
        ),
        (
            "size",
            Box::new(set(3, 40, 8192)),
            away.clone(),
            Field::Blocks,
        ),
        ("blocks", Box::new(size_and_blocks), away, Field::Blocks),
        (
            "links",
            Box::new(set(5, 20, 3)),
            rmdir.clone(),
            Field::LinkCount,
        ),
        (
            "links of the parent",
            Box::new(set(4, 20, 2)),
            rmdir.clone(),
            Field::LinkCount,
        ),
        ("parent", Box::new(set(5, 112, 2)), rmdir, Field::TypeWord),
        ("no links", Box::new(gone), unlink, Field::EntryInode),
    ]
}

/// The same contradictions, staged by the caller. The committed group is fine
/// and stays so.
#[test]
fn contradictions_of_a_plan_stay_in_the_plan() {
    let (new, ctx) = fresh(200, ORDERS[0]);
    let image = nested(&ctx).image(&new);
    for (what, edit, op, wrong) in &staged() {
        let ((), after) = on(&image, &ctx, ORDERS[0], |w| {
            let result = planned(w, &[&**edit], std::slice::from_ref(op)).remove(0);
            assert_eq!(field(&result.unwrap_err()), *wrong, "{what}");
            // The next refusal has a reason of its own, in the same working memory.
            let none = Op::Unlink(1, b("none"));
            assert_eq!(
                planned(w, &[], &[none]),
                [Err(NameError::NotFound)],
                "{what}"
            );
            check_usable(w, op, what);
        });
        recovered(&after, &ctx);
    }
}

/// Every read of the search for the source fails once. Nothing is blamed, and
/// the next try finds the damage.
#[test]
fn a_failed_read_leaves_a_contradiction_open() {
    let (_, ctx) = fresh(200, ORDERS[0]);
    let mut all = broken(&ctx);
    all.extend(poked(&ctx));
    let (mut again, mut anew) = (0, 0);
    for (what, image, op, wrong) in &all {
        for at in 0.. {
            let (done, _) = on(image, &ctx, ORDERS[0], |w| {
                let mut sheets = Sheets::new(250, 64);
                let writer = &*w.writer;
                let need = Need::images(20);
                let begun = w.ledger.begin(w.device, writer, sheets.storage(), &need);
                let mut plan = begun.unwrap();
                let mut ns = Namespace {
                    device: &mut *w.device,
                    writer,
                    ledger: &mut *w.ledger,
                    work: &mut *w.work,
                    is_open: &|_| false,
                    counts: Default::default(),
                };
                same_anchor(&mut ns, &mut plan);
                let from = ns.device.trace().len();
                ns.device
                    .inject_at(from + at, Fault::Io(Edge::Before))
                    .unwrap();
                let first = apply(&mut ns, &mut plan, op, 5).unwrap_err();
                if matches!(first, NameError::View(ViewError::Structure(_))) {
                    // No read is left to fail, so the damage is found.
                    assert_eq!(field(&first), *wrong, "{what}");
                    assert!(writer.is_stopped(), "{what} {at}");
                    w.ledger.abort(plan);
                    return true;
                }
                assert!(matches!(first, NameError::View(ViewError::Read { .. })));
                assert!(!writer.is_stopped(), "{what} {at}");
                let second = apply(&mut ns, &mut plan, op, 5).unwrap_err();
                w.ledger.abort(plan);
                if second == NameError::Plan(PlanError::Unfinished) {
                    // The read failed behind the first change.
                    assert!(!w.writer.is_stopped());
                    let third = planned(w, &[&same_anchor], std::slice::from_ref(op)).remove(0);
                    assert_eq!(field(&third.unwrap_err()), *wrong, "{what} {at}");
                    anew += 1;
                } else {
                    assert_eq!(field(&second), *wrong, "{what} {at}");
                    again += 1;
                }
                check_stopped(w, what);
                false
            });
            if done {
                break;
            }
        }
    }
    println!("CONTRADICTION,failed reads repeated in the plan={again},in a new plan={anew}");
    assert!(again > 0 && anew > 0);
}

/// Damage that shows only after several operations beside the caller's own
/// edit: each removal is right by itself, and the last one finds no link left.
#[test]
fn a_wrong_count_shows_after_several_operations() {
    let (new, ctx) = fresh(200, ORDERS[0]);
    let mut plant = Plant::new(&ctx, 0);
    let mut lines = Vec::new();
    for i in 2..5 {
        plant.add_dir(i, 1);
        lines.push((plant.key(&name(i, 8), 0), i, 4, name(i, 8)));
    }
    lines.sort_unstable();
    plant.dirs.insert(1, (lines, packed(3, 3)));
    plant.inode_plot = packed(4, 15);
    plant.next_inode = 5;
    plant.count_links();
    // Three subdirectories and two links too few.
    plant.inodes.get_mut(&1).unwrap().links = 3;
    let image = plant.image(&new);
    let ops: Vec<_> = (2..5).map(|i| Op::Rmdir(1, name(i, 8))).collect();
    for edit in [None, Some(&same_anchor as Edit<'_>)] {
        on(&image, &ctx, ORDERS[0], |w| {
            let edits: Vec<_> = edit.into_iter().collect();
            let results = planned(w, &edits, &ops[..2]);
            assert_eq!(results[0], Ok(Done::Changed));
            assert_eq!(field(results[1].as_ref().unwrap_err()), Field::LinkCount);
            check_stopped(w, "links");
        });
    }
}

/// Trees of more blocks than a recount reads. The removed directory, which
/// comes last in both, is the evidence then. A sound group is not blamed.
#[test]
fn a_recount_of_a_large_tree_is_bounded() {
    let (new, ctx) = fresh(2_000, ORDERS[0]);
    const FILES: u64 = 600;
    let mut plant = Plant::new(&ctx, FILES);
    let last = FILES + 2;
    plant.add_dir(last, 1);
    let mut all: Vec<_> = (0..=FILES).map(|i| name(i, 255)).collect();
    all.sort_by_key(|n| plant.key(n, 0));
    let gone = all[FILES as usize].clone();
    let lines: Vec<_> = (2..)
        .zip(&all)
        .map(|(i, n)| {
            let kind = if i == last { 4 } else { 8 };
            (plant.key(n, 0), i, kind, n.clone())
        })
        .collect();
    plant.dirs.insert(1, (lines, packed(all.len(), 14)));
    plant.inode_plot = packed(FILES as usize + 2, 15);
    plant.next_inode = last + 1;
    plant.count_links();
    let sound = plant.image(&new);
    plant.inodes.get_mut(&1).unwrap().links = 2;
    let links = plant.image(&new);
    let counts = poke(&sound, ctx.group.start(), |page| {
        page[112..120].copy_from_slice(&1u64.to_le_bytes());
        seal(page);
    });
    let few_links: Edit<'_> = &|ns, plan| {
        edit_inode(ns, plan, 1, |r| {
            r[20..24].copy_from_slice(&2u32.to_le_bytes())
        });
    };
    let one_dir = edit_anchor(|a| a.directories = 1);
    let op = Op::Rmdir(1, gone);
    for (what, damaged, staged, wrong) in [
        ("links", &links, few_links, Field::LinkCount),
        ("directories", &counts, &one_dir as Edit<'_>, Field::Inodes),
    ] {
        on(damaged, &ctx, ORDERS[0], |w| {
            let from = w.device.trace().len();
            let result = planned(w, &[&same_anchor], std::slice::from_ref(&op)).remove(0);
            println!("RECOUNT,{what},reads={}", w.device.trace().len() - from);
            assert_eq!(field(&result.unwrap_err()), wrong);
            check_stopped(w, what);
        });
        let ((), after) = on(&sound, &ctx, ORDERS[0], |w| {
            let result = planned(w, &[staged], std::slice::from_ref(&op)).remove(0);
            assert_eq!(field(&result.unwrap_err()), wrong);
            check_usable(w, &op, what);
        });
        recovered(&after, &ctx);
    }
}

/// Two removals show a missing link that a bounded recount cannot. Without an
/// edit of the caller the group is stopped. With one the plan fails alone,
/// which is the documented limit.
#[test]
fn whole_operations_need_no_recount() {
    let (new, ctx) = fresh(2_000, ORDERS[0]);
    const FILES: u64 = 600;
    let mut plant = Plant::new(&ctx, FILES);
    let mut all: Vec<_> = (0..FILES + 2).map(|i| name(i, 255)).collect();
    all.sort_by_key(|n| plant.key(n, 0));
    let dirs = FILES + 2..FILES + 4;
    dirs.clone().for_each(|i| plant.add_dir(i, 1));
    let lines: Vec<_> = (2..)
        .zip(&all)
        .map(|(i, n)| {
            let kind = if dirs.contains(&i) { 4 } else { 8 };
            (plant.key(n, 0), i, kind, n.clone())
        })
        .collect();
    plant.dirs.insert(1, (lines, packed(all.len(), 14)));
    plant.inode_plot = packed(FILES as usize + 3, 15);
    plant.next_inode = dirs.end;
    plant.count_links();
    // Two subdirectories need four.
    plant.inodes.get_mut(&1).unwrap().links = 3;
    let image = plant.image(&new);
    let ops: Vec<_> = all[FILES as usize..]
        .iter()
        .map(|n| Op::Rmdir(1, n.clone()))
        .collect();
    for alone in [true, false] {
        on(&image, &ctx, ORDERS[0], |w| {
            let edits = [&same_anchor as Edit<'_>];
            let edits = if alone { &[][..] } else { &edits[..] };
            let results = planned(w, edits, &ops);
            assert_eq!(results[0], Ok(Done::Changed));
            assert_eq!(field(results[1].as_ref().unwrap_err()), Field::LinkCount);
            assert_eq!(w.writer.is_stopped(), alone);
        });
    }
}

// ---- F4: a full leaf at the greatest height ----

/// A name of `length` bytes whose key lies in `range`.
fn name_in(ctx: &Context, range: std::ops::Range<u64>, length: usize) -> Vec<u8> {
    let plant = Plant::new(ctx, 0);
    (1_000_000..9_000_000)
        .map(|tag| {
            let mut n = name(tag, length);
            n[..7].copy_from_slice(format!("{tag:07}").as_bytes());
            n
        })
        .find(|n| range.contains(&plant.key(n, 0)))
        .unwrap()
}

#[test]
fn a_rename_inside_a_full_leaf_needs_no_ninth_level() {
    let (image, ctx, next) = crate::deep::full_paths(7);
    let before = state_of(&image, &ctx);
    let long: Vec<_> = before.names[&1]
        .iter()
        .filter(|(_, e)| e.name.len() == 255)
        .map(|(k, e)| (*k, e.name.clone()))
        .collect();
    assert_eq!(long.len(), 14);
    let short = before.names[&1].values().next().unwrap().name.clone();
    // From the first long name to the next leaf.
    let end = *before.names[&1].range(long[13].0 + 1..).next().unwrap().0;
    let leaf = long[0].0..end;
    let tree = before.inodes[&1].tree;
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        // An entry of another leaf brings its bytes along: real growth.
        let grow = Op::Rename(1, short, 1, next.clone(), true);
        assert_eq!(w.run(&grow), Err(NameError::Height));
        assert_eq!(w.state(), before);

        let mut old = long[3].1.clone();
        let mut free = 150;
        for (length, fits) in [(255, true), (120, true), (30, true), (255, true)] {
            let new = if length == 255 && fits && old == long[3].1 {
                next.clone()
            } else {
                name_in(&ctx, leaf.clone(), length)
            };
            let keys = w.state().names[&1].clone();
            let result = w.run(&Op::Rename(1, old.clone(), 1, new.clone(), false));
            assert_eq!(result, Ok(Done::Changed), "{length}");
            assert_eq!((w.last.allocated, w.last.freed), (0, 0));
            println!("FULL LEAF,length={length},images={}", w.last.images);
            free = free + old.len() - length;
            let state = w.state();
            assert_eq!(state.inodes[&1].tree, tree);
            assert_eq!(state.used, before.used);
            // All other names keep their keys, so their cookies hold.
            for (key, entry) in keys.iter().filter(|(_, e)| e.name != old) {
                assert_eq!(state.names[&1].get(key), Some(entry));
            }
            assert_eq!(state.names[&1].len(), keys.len());
            old = new;
        }
        assert_eq!(free, 150);

        // A second name takes the rest of the leaf. Then a longer name does
        // not fit in the place of a short one.
        let small = name_in(&ctx, leaf.clone(), 100);
        w.run(&Op::Link(2, 1, small.clone())).unwrap();
        let state = w.state();
        let longer = name_in(&ctx, leaf.clone(), 254);
        let grow = Op::Rename(1, small.clone(), 1, longer, false);
        assert_eq!(w.run(&grow), Err(NameError::Height));
        assert_eq!(w.state(), state);
        assert!(PURPOSES.iter().all(|p| w.ledger.promised(*p) == 0));
        // A few bytes more still fit.
        let few = name_in(&ctx, leaf.clone(), 110);
        assert_eq!(
            w.run(&Op::Rename(1, small, 1, few, false)),
            Ok(Done::Changed)
        );
    });
    recovered(&image, &ctx);
}

/// The new key lies below every separator of the way, which all change without
/// a new block.
#[test]
fn a_rename_to_the_first_place_of_a_full_leaf() {
    let level = 7;
    let (new, ctx) = fresh(20_000, ORDERS[0]);
    let count = 14 + 250 * usize::from(level);
    let mut plant = Plant::new(&ctx, count as u64);
    let mut wide: Vec<_> = (0..sized(4_000).max(1_000)).map(|i| name(i, 255)).collect();
    wide.sort_by_key(|n| plant.key(n, 0));
    let first = wide.remove(0);
    wide.truncate(14);
    let last = plant.key(&wide[13], 0);
    let mut rest: Vec<_> = (100_000..104_000)
        .map(|i| name(i, 6))
        .filter(|n| plant.key(n, 0) > last)
        .collect();
    rest.sort_by_key(|n| plant.key(n, 0));
    rest.truncate(250 * usize::from(level));
    let old = wide[9].clone();
    let lines = wide
        .into_iter()
        .chain(rest)
        .zip(2..)
        .map(|(n, i)| (plant.key(&n, 0), i, 8, n))
        .collect();
    let plot = crate::plant::spine(level, 251, 0, 14);
    plant.dirs.insert(1, (lines, plot));
    plant.count_links();
    let image = plant.image(&new);
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        let before = w.state();
        let result = w.run(&Op::Rename(1, old.clone(), 1, first.clone(), false));
        assert_eq!(result, Ok(Done::Changed));
        assert_eq!((w.last.allocated, w.last.freed), (0, 0));
        // Eight blocks of the directory and one inode leaf or two.
        assert!((9..=10).contains(&w.last.images), "{}", w.last.images);
        let state = w.state();
        assert_eq!(state.used, before.used);
        assert_eq!(state.inodes[&1].tree, before.inodes[&1].tree);
        assert_eq!(state.names[&1].values().next().unwrap().name, first);
        w.run(&Op::Rename(1, first.clone(), 1, old.clone(), false))
            .unwrap();
        assert_eq!(w.state().names, before.names);
    });
    recovered(&image, &ctx);
}

// ---- F5: two names of one inode ----

/// File 2 with the names `a` and `b` in the root directory, and `c` in the
/// directory 3.
fn twins(ctx: &Context) -> Plant {
    let mut plant = Plant::new(ctx, 1);
    plant.add_dir(3, 1);
    let mut lines = vec![
        (plant.key(b"a", 0), 2, 8, b("a")),
        (plant.key(b"b", 0), 2, 8, b("b")),
        (plant.key(b"dir", 0), 3, 4, b("dir")),
    ];
    lines.sort_unstable();
    plant.dirs.insert(1, (lines, packed(3, 3)));
    let line = (plant.key(b"c", 0), 2, 8, b("c"));
    plant.dirs.insert(3, (vec![line], packed(1, 1)));
    plant.inode_plot = packed(3, 15);
    plant.next_inode = 4;
    plant.count_links();
    plant
}

fn retype(plant: &mut Plant, dir: u64, name: &str, kind: u8) {
    let lines = &mut plant.dirs.get_mut(&dir).unwrap().0;
    lines
        .iter_mut()
        .filter(|l| l.3 == name.as_bytes())
        .for_each(|l| l.2 = kind);
}

#[test]
fn a_rename_between_two_names_checks_both() {
    let (new, ctx) = fresh(200, ORDERS[0]);
    let mv = |from: u64, old: &str, to: u64, new: &str| Op::Rename(from, b(old), to, b(new), true);
    type Break = fn(&mut Plant);
    let cases: [(&str, Break, Op, Field); 5] = [
        (
            "the new name says symlink",
            |p| retype(p, 1, "b", 10),
            mv(1, "a", 1, "b"),
            Field::EntryType,
        ),
        (
            "the new name in another directory says directory",
            |p| retype(p, 3, "c", 4),
            mv(1, "a", 3, "c"),
            Field::EntryType,
        ),
        (
            "one link for two names",
            |p| p.inodes.get_mut(&2).unwrap().links = 1,
            mv(1, "a", 1, "b"),
            Field::EntryInode,
        ),
        (
            "a directory with two names in one directory",
            |p| {
                let lines = &mut p.dirs.get_mut(&1).unwrap().0;
                lines
                    .iter_mut()
                    .filter(|l| l.3 != b"dir")
                    .for_each(|l| (l.1, l.2) = (3, 4));
            },
            mv(1, "a", 1, "b"),
            Field::EntryInode,
        ),
        (
            "a directory with names in two directories",
            |p| {
                p.add_dir(4, 1);
                p.inode_plot = packed(4, 15);
                p.next_inode = 5;
                for (dir, name) in [(1, "a"), (3, "c")] {
                    let lines = &mut p.dirs.get_mut(&dir).unwrap().0;
                    let mut mine = lines.iter_mut().filter(|l| l.3 == name.as_bytes());
                    let line = mine.next().unwrap();
                    (line.1, line.2) = (4, 4);
                }
                p.count_links();
            },
            mv(1, "a", 3, "c"),
            Field::TypeWord,
        ),
    ];
    for (what, damage, op, wrong) in &cases {
        let mut plant = twins(&ctx);
        damage(&mut plant);
        let image = plant.image(&new);
        for edits in [&[][..], &[&same_anchor as Edit<'_>][..]] {
            on(&image, &ctx, ORDERS[0], |w| {
                let result = planned(w, edits, std::slice::from_ref(op)).remove(0);
                let Err(error) = result else {
                    panic!("{what}: {result:?}");
                };
                assert_eq!(field(&error), *wrong, "{what}");
                check_stopped(w, what);
            });
        }
    }

    // Without damage: no write, no flush, no image, nothing promised.
    let image = twins(&ctx).image(&new);
    let ((), after) = on(&image, &ctx, ORDERS[0], |w| {
        let before = w.state();
        let from = w.device.trace().len();
        for op in [
            mv(1, "a", 1, "b"),
            mv(1, "b", 3, "c"),
            mv(3, "c", 1, "a"),
            mv(1, "a", 1, "a"),
            mv(1, "dir", 1, "dir"),
        ] {
            assert_eq!(w.run(&op), Ok(Done::Unchanged), "{op:?}");
            assert_eq!(w.last.images, 0);
            println!(
                "UNCHANGED,visited={},reads={}",
                w.last.walks.visits, w.last.walks.reads
            );
        }
        let trace = &w.device.trace()[from..];
        assert!(trace.iter().all(|op| matches!(op, Operation::Read(_))));
        assert_eq!(w.state(), before);

        // The wrong type is only staged. The plan fails, the group does not.
        let key = twins(&ctx).key(b"b", 0);
        let bad: Edit<'_> = &|ns, plan| {
            edit_dir(ns, plan, 1, key, |page| {
                let slot = (0..3).find(|i| page[64 + 12 * i..72 + 12 * i] == key.to_le_bytes());
                let at = 64 + 12 * slot.unwrap() + 8;
                let from = usize::from(u16::from_le_bytes([page[at], page[at + 1]]));
                page[from + 8] = 10;
            });
        };
        let op = mv(1, "a", 1, "b");
        let result = planned(w, &[bad], std::slice::from_ref(&op)).remove(0);
        assert_eq!(field(&result.unwrap_err()), Field::EntryType);
        assert!(!w.writer.is_stopped());
        assert_eq!(w.run(&op), Ok(Done::Unchanged));
        check_usable(w, &Op::Unlink(1, b("a")), "types");
    });
    recovered(&after, &ctx);
}

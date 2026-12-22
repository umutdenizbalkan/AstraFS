// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Extents that a plan has given another logical block (AFS-META2c.3). The
//! bitmap of the fixture calls all their blocks free. An extent that the
//! committed state has is damage there, wherever the plan has put it. One that
//! only the plan has is the plan's mistake.

use crate::{
    desk::{Sheets, Writer, session},
    floor::{NEST, extent_at, plant, stage},
    grove::{OWNER, extent, mapping, owner},
    rig::Heap,
    source::{Failure, HIGH, TOP, claim, inodes, need, piece, planted, refused, stopped, usable},
};
use astrafs_core::format2::{
    Context,
    alloc::{Allocator, Plan, PlanError},
    inode::{InodeRecord, fork, mode},
    journal::{
        storage::Resource,
        writer::{Clean, CommitOrder, Transaction},
    },
    mapping::Item,
    tree::{ExtentClaim, Inodes, inline_extent},
    view::{View, ViewError},
};
use astrafs_simulator::{Edge, Fault, Image, SimError, Simulator};

type Released = Result<(), PlanError<SimError>>;

/// `item` at another logical block.
const fn moved(item: Item, logical: u64) -> Item {
    Item { logical, ..item }
}

/// Use a group whose inode 77 maps [19, 22) and [40, 43), with a plan.
fn planned(
    image: &Image,
    ctx: &Context,
    checkpoint: bool,
    slots: usize,
    f: impl FnOnce(&mut Simulator, &Writer<'_>, &mut Allocator<'_>, &mut Plan<'_, Heap>) -> Released,
) -> Released {
    let mut sim = Simulator::reopen(image.clone());
    session(&mut sim, ctx, |sim, writer, ledger| {
        let (left, right) = ([extent(19, ctx)], [extent(40, ctx)]);
        plant(sim, writer, ctx, &left, &right, checkpoint);
        let mut sheets = Sheets::new(8, 1);
        sheets.moved.truncate(slots);
        let mut plan = ledger
            .begin(sim, writer, sheets.storage(), &need())
            .unwrap();
        let result = f(sim, writer, ledger, &mut plan);
        ledger.abort(plan);
        if writer.is_stopped() {
            stopped(sim, writer, ledger);
            assert!(result.is_err());
            return Err(PlanError::Closed);
        }
        usable(sim, writer, ledger, ctx, &[19, 40]);
        result
    })
    .unwrap()
    .1
}

fn is_damage(result: Released) -> bool {
    match result {
        Err(PlanError::Closed) => true,
        Err(PlanError::View(ViewError::Structure(_))) => false,
        other => panic!("{other:?}"),
    }
}

/// The middle of [19, 22) goes to 45, then to 50. Both the committed place and
/// each part of the new one lead to the owner. A plan-only extent beside it
/// stays a mistake of the plan. Without a record the search looks at the extent
/// before the new place, which is another one here.
#[test]
fn a_moved_extent_keeps_its_committed_owner() {
    let (image, ctx) = planted(&[10], &[40]);
    let whole = extent(19, &ctx);
    for checkpoint in [false, true] {
        // Whether the first move is recorded, the key to release, damage.
        for (recorded, key, damage) in [
            (true, 50, true),
            (true, 19, true),
            (true, 60, false),
            (false, 50, false),
            (false, 19, true),
        ] {
            let result = planned(&image, &ctx, checkpoint, 2, |sim, writer, ledger, plan| {
                let g = plan.sequence();
                let rest = Item { blocks: 1, ..whole };
                let middle = Item {
                    physical: whole.physical + 1,
                    blocks: 2,
                    ..whole
                };
                let left = mapping(&ctx, NEST + 3, g, &[rest]);
                for to in [45, 50] {
                    let mut view = plan.view(sim, writer).unwrap();
                    let from = if to == 45 { 19 } else { 45 };
                    let old = extent_at(&mut view, &ctx, from);
                    if recorded {
                        // The whole extent, though only a part of it moves. The
                        // second record changes nothing.
                        let done: Released = ledger.relocate_extent(writer, plan, &old);
                        done.unwrap();
                    }
                    let own = extent(60, &ctx);
                    let right = [extent(40, &ctx), moved(middle, to), own];
                    let right = mapping(&ctx, NEST + 4, g, &right);
                    let keys = [(19, 2, &left), (40, 2, &right)];
                    if to == 45 {
                        stage(sim, writer, ledger, plan, &keys);
                    } else {
                        restage(sim, writer, ledger, plan, NEST + 4, &right);
                    }
                }
                let mut view = plan.view(sim, writer).unwrap();
                let found = extent_at(&mut view, &ctx, key);
                let last = found.part(found.blocks() - 1, 1).unwrap();
                let free = ledger.release_extent(sim, writer, plan, &last);
                refused(free, plan);
                free
            });
            assert_eq!(is_damage(result), damage, "{recorded} {key}");
        }
    }
}

/// Another version of a block that the plan has staged.
fn restage(
    sim: &mut Simulator,
    writer: &Writer<'_>,
    ledger: &mut Allocator<'_>,
    plan: &mut Plan<'_, Heap>,
    address: u64,
    block: &astrafs_core::Block,
) {
    let mut pages = [[0; 4096]; 3];
    let mut view = plan.view(sim, writer).unwrap();
    let root = <astrafs_core::format2::tree::Extents as crate::grove::Kind>::root(NEST, 2);
    let cursor = astrafs_core::format2::tree::Cursor::seek(&view, &root, 40, &mut pages);
    let mut cursor = cursor.unwrap();
    cursor.next(&mut view).unwrap().unwrap();
    let old = cursor.path().last().unwrap();
    assert_eq!(old.address(), address);
    let put: Released = ledger.put(writer, plan, &old, block);
    put.unwrap();
}

/// Two extents change places. Each block still finds its own committed item,
/// not the one that was at its new place.
#[test]
fn swapped_extents_are_judged_by_their_own_records() {
    let (image, ctx) = planted(&[10], &[40]);
    let (a, b) = (extent(19, &ctx), extent(40, &ctx));
    for (key, recorded, damage) in [
        (19, true, true),
        (40, true, true),
        (19, false, false),
        (40, false, false),
    ] {
        let result = planned(&image, &ctx, true, 2, |sim, writer, ledger, plan| {
            for from in [19, 40] {
                let mut view = plan.view(sim, writer).unwrap();
                let old = extent_at(&mut view, &ctx, from);
                if recorded {
                    let done: Released = ledger.relocate_extent(writer, plan, &old);
                    done.unwrap();
                }
            }
            let g = plan.sequence();
            let left = mapping(&ctx, NEST + 3, g, &[moved(b, 19)]);
            let right = mapping(&ctx, NEST + 4, g, &[moved(a, 40)]);
            stage(
                sim,
                writer,
                ledger,
                plan,
                &[(19, 2, &left), (40, 2, &right)],
            );
            let mut view = plan.view(sim, writer).unwrap();
            let found = extent_at(&mut view, &ctx, key);
            let free = ledger.release_extent(sim, writer, plan, &found);
            refused(free, plan);
            free
        });
        assert_eq!(is_damage(result), damage, "{key} {recorded}");
    }
}

/// The table of moves is bounded. A full one refuses with nothing changed, and
/// a subrange that is known takes no entry.
#[test]
fn a_full_table_of_moves_changes_nothing() {
    let (image, ctx) = planted(&[10], &[40]);
    let result = planned(&image, &ctx, true, 2, |sim, writer, ledger, plan| {
        let mut view = plan.view(sim, writer).unwrap();
        let first = extent_at(&mut view, &ctx, 19);
        let second = extent_at(&mut view, &ctx, 40);
        let mut add = |plan: &mut Plan<'_, Heap>, claim: &ExtentClaim| -> Released {
            ledger.relocate_extent(writer, plan, claim)
        };
        // The middle first: the whole then needs an entry on either side.
        add(plan, &first.part(1, 1).unwrap()).unwrap();
        let again = |plan: &Plan<'_, Heap>, sim: &mut Simulator, key| {
            extent_at(&mut plan.view(sim, writer).unwrap(), &ctx, key)
        };
        assert_eq!(add(plan, &second), Err(PlanError::Stale));
        let first = again(plan, sim, 19);
        let images = plan.images();
        let full = add(plan, &first);
        assert!(
            matches!(full, Err(PlanError::Resource(e)) if e.resource == Resource::Records),
            "{full:?}"
        );
        // Nothing has changed, so the claim is still good.
        add(plan, &first.part(0, 2).unwrap()).unwrap();
        let second = again(plan, sim, 40);
        assert!(add(plan, &second).is_err());
        let first = again(plan, sim, 19);
        add(plan, &first.part(0, 2).unwrap()).unwrap();
        assert_eq!(plan.images(), images);
        Ok(())
    });
    assert_eq!(result, Ok(()));
}

/// Each read of the failed release fails once. A failed read decides nothing and
/// the next try finds the owner. The number of reads is bounded by the paths.
#[test]
fn a_failed_read_leaves_the_owner_of_a_moved_extent_open() {
    let (image, ctx) = planted(&[10], &[40]);
    let whole = extent(19, &ctx);
    for skip in 0..40 {
        let mut reads = None;
        let result = planned(&image, &ctx, true, 2, |sim, writer, ledger, plan| {
            let mut view = plan.view(sim, writer).unwrap();
            let old = extent_at(&mut view, &ctx, 19);
            let done: Released = ledger.relocate_extent(writer, plan, &old);
            done.unwrap();
            let g = plan.sequence();
            let left = mapping(&ctx, NEST + 3, g, &[moved(piece(19, 0, 1, &ctx), 3)]);
            let last = Item {
                physical: whole.physical + 1,
                blocks: 2,
                ..moved(whole, 60)
            };
            let right = mapping(&ctx, NEST + 4, g, &[extent(40, &ctx), last]);
            stage(
                sim,
                writer,
                ledger,
                plan,
                &[(19, 2, &left), (40, 2, &right)],
            );
            let mut view = plan.view(sim, writer).unwrap();
            let found = extent_at(&mut view, &ctx, 60);
            let from = sim.trace().len();
            sim.inject_at(from + skip, Fault::Io(Edge::Before)).unwrap();
            let first = ledger.release_extent(sim, writer, plan, &found);
            if matches!(first, Err(PlanError::View(ViewError::Read { .. }))) {
                assert!(!writer.is_stopped() && plan.released().is_empty());
                let again = ledger.release_extent(sim, writer, plan, &found);
                refused(again, plan);
                return again;
            }
            reads = Some(sim.trace().len() - from);
            refused(first, plan);
            first
        });
        assert!(is_damage(result));
        if let Some(reads) = reads {
            println!("COST,owner of a moved extent,{reads} reads");
            // The bitmap, three to the inode, and the mapping tree of height 3.
            assert!(reads == skip && reads <= 7, "{reads}");
            return;
        }
    }
    panic!("the search for the owner does not end");
}

/// A record of inode 77 with one inline item.
fn inline(item: Option<&Item>) -> InodeRecord {
    let mut record = owner(mode::S_IFREG, NEST, 2);
    if let Some(item) = item {
        record.data_format = fork::EXTENTS;
        record.data_bytes = 40;
        record.fork = [0; 112];
        record.fork[..8].copy_from_slice(&item.logical.to_le_bytes());
        record.fork[8..16].copy_from_slice(&item.physical.to_le_bytes());
        record.fork[16..20].copy_from_slice(&item.blocks.to_le_bytes());
        record.fork[20] = 2;
        record.fork[24..32].copy_from_slice(&item.allocation_generation.to_le_bytes());
    }
    record
}

/// The mapping goes from the tree into the inode, or the other way, and moves
/// to another logical block in the same plan.
#[test]
fn a_move_together_with_a_change_of_the_representation() {
    let (image, ctx) = planted(&[10], &[40]);
    let whole = extent(19, &ctx);
    for into_inode in [true, false] {
        for recorded in [true, false] {
            let mut sim = Simulator::reopen(image.clone());
            session(&mut sim, &ctx, |sim, writer, ledger| {
                let (left, right) = ([extent(19, &ctx)], [extent(40, &ctx)]);
                plant(sim, writer, &ctx, &left, &right, true);
                if !into_inode {
                    // The committed state has the item in the inode.
                    let n = writer.next_sequence().unwrap();
                    let page = inodes(&ctx, HIGH, n, &[inline(Some(&whole))]);
                    let transaction = Transaction {
                        images: &[(HIGH, &page)],
                        data: &[],
                        freed: &[],
                        order: CommitOrder::TwoFlush,
                    };
                    writer.commit(sim, &transaction).unwrap();
                    writer.checkpoint(sim, Clean::Never).unwrap();
                }
                let mut sheets = Sheets::new(8, 1);
                let mut plan = ledger
                    .begin(sim, writer, sheets.storage(), &need())
                    .unwrap();
                let g = plan.sequence();
                let high = claim::<Inodes>(sim, writer, TOP, OWNER.0, 1);
                let new = Item {
                    physical: whole.physical + 1,
                    blocks: 2,
                    ..moved(whole, 100)
                };
                let mut view = plan.view(sim, writer).unwrap();
                let old = if into_inode {
                    extent_at(&mut view, &ctx, 19)
                } else {
                    inline_extent(&view, &inline(Some(&whole)), 0).unwrap()
                };
                if recorded {
                    let done: Released = ledger.relocate_extent(writer, &mut plan, &old);
                    done.unwrap();
                }
                let record = inline(into_inode.then_some(&new));
                let page = inodes(&ctx, HIGH, g, &[record]);
                let put: Result<(), Failure> = ledger.put(writer, &mut plan, &high, &page);
                put.unwrap();
                let found = if into_inode {
                    let view = plan.view(sim, writer).unwrap();
                    inline_extent(&view, &record, 0).unwrap()
                } else {
                    let page = mapping(&ctx, NEST + 4, g, &[extent(40, &ctx), new]);
                    stage(sim, writer, ledger, &mut plan, &[(40, 2, &page)]);
                    let mut view = plan.view(sim, writer).unwrap();
                    extent_at(&mut view, &ctx, 100)
                };
                assert_eq!((found.logical(), found.blocks()), (100, 2));
                let free = ledger.release_extent(sim, writer, &mut plan, &found);
                refused(free, &plan);
                // The committed inode has only this one item, so there every
                // place leads to it.
                let damage = recorded || !into_inode;
                assert_eq!(writer.is_stopped(), damage);
                ledger.abort(plan);
                if damage {
                    stopped(sim, writer, ledger);
                } else {
                    writer.checkpoint(sim, Clean::Never).unwrap();
                    View::new(sim, writer);
                }
            })
            .unwrap();
        }
    }
}

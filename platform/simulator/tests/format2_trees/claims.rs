// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Whose edit a finding or a claim comes from. A claim from a plan's view
//! belongs to that plan in that version, and damage that a plan has staged
//! is the plan's own.

use crate::{
    desk::{
        Change, Sheets, Writer, change_file, file, file_leaf, move_root, plant_file, session,
        volume,
    },
    grove::{Kind, extent, leaf, node},
    rig::Heap,
};
use astrafs_core::{
    Block,
    format2::{
        Context, Field, Problem,
        alloc::{Allocator, Need, Plan, PlanError, Purpose, ReleaseError},
        journal::writer::{Clean, CommitOrder, Transaction, WriteError},
        mkfs::Integrity,
        tree::{BlockClaim, Cursor, ExtentClaim, Extents, TreeError, lookup},
        view::{View, ViewError},
    },
};
use astrafs_simulator::{SimError, Simulator};

type Failure = PlanError<SimError>;

/// Every way to use a claim, each of which must be refused as stale and
/// leave the plan as it was.
fn refused(
    sim: &mut Simulator,
    writer: &Writer<'_>,
    ledger: &mut Allocator<'_>,
    plan: &mut Plan<'_, Heap>,
    block: &BlockClaim,
    extents: &[ExtentClaim],
) {
    let state = |plan: &Plan<'_, Heap>| {
        let drawn = plan.drawn(Purpose::Ordinary);
        (plan.images(), plan.released().to_vec(), drawn)
    };
    let before = state(plan);
    let promised = ledger.promised(Purpose::Ordinary);
    let mut page = [0; 4096];
    if let Some(pin) = writer.pinned(block.address()) {
        page = *pin;
    }
    crate::desk::readdress(&mut page, block.address(), plan.sequence());
    let put: Result<(), Failure> = ledger.put(writer, plan, block, &page);
    assert_eq!(put, Err(PlanError::Stale));
    assert_eq!(
        ledger.release_block(sim, writer, plan, block),
        Err(PlanError::Stale)
    );
    for extent in extents {
        for claim in [*extent, extent.part(1, 2).unwrap()] {
            assert_eq!(
                ledger.release_extent(sim, writer, plan, &claim),
                Err(PlanError::Stale)
            );
        }
    }
    assert_eq!(state(plan), before);
    assert_eq!(ledger.promised(Purpose::Ordinary), promised);
    assert!(!writer.is_stopped());
}

/// Two plans on one committed state, with claims from each view.
#[test]
fn claims_belong_to_their_view() {
    let (image, ctx) = volume(1_200, Integrity::Off);
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        plant_file(sim, writer, ledger, &ctx).unwrap();
        let change = Change {
            add: vec![(0, 8, 600, 8), (50, 8, 700, 8)],
            ..Change::default()
        };
        let order = CommitOrder::TwoFlush;
        change_file(sim, writer, ledger, &ctx, order, &change).unwrap();

        let mut sheets = [Sheets::new(4, 4), Sheets::new(4, 4)];
        let [a, b] = &mut sheets;
        let need = Need::images(4).with(Purpose::Ordinary, 4);
        let mut a = ledger.begin(sim, writer, a.storage(), &need).unwrap();
        let mut b = ledger.begin(sim, writer, b.storage(), &need).unwrap();
        let seen = |view: &mut View<'_, Simulator>| {
            let (block, items) = file(view, &ctx).unwrap();
            let extents: Vec<_> = items.iter().map(|i| i.2).collect();
            (block, extents)
        };
        let (base, base_extents) = seen(&mut View::new(sim, writer));

        // Before any edit, A's view shows the same bytes. Its claims are A's
        // all the same.
        let (block, extents) = seen(&mut a.view(sim, writer).unwrap());
        refused(sim, writer, ledger, &mut b, &block, &extents);

        // A stages a new version of the leaf.
        let mut page = *writer.pinned(base.address()).unwrap();
        crate::desk::readdress(&mut page, base.address(), a.sequence());
        let put: Result<(), Failure> = ledger.put(writer, &mut a, &block, &page);
        put.unwrap();
        // That edit ended the claims of the older version, also for A.
        refused(sim, writer, ledger, &mut a, &block, &extents);
        let (block, extents) = seen(&mut a.view(sim, writer).unwrap());
        refused(sim, writer, ledger, &mut b, &block, &extents);

        // In this version A can use one of them, whole or in part.
        let part = extents[0].part(2, 3).unwrap();
        ledger.release_extent(sim, writer, &mut a, &part).unwrap();
        assert_eq!(a.released(), [(602, 3)]);
        refused(sim, writer, ledger, &mut a, &block, &extents);
        // Claims of the committed base outlive the edits, in both plans.
        let rest = base_extents[1];
        ledger.release_extent(sim, writer, &mut a, &rest).unwrap();
        assert_eq!(
            ledger.release_extent(sim, writer, &mut a, &base_extents[0]),
            Err(PlanError::Release {
                block: 602,
                reason: ReleaseError::Twice
            })
        );
        ledger.release_block(sim, writer, &mut b, &base).unwrap();
        ledger.release_extent(sim, writer, &mut b, &rest).unwrap();
        assert_eq!(b.released(), [(base.address(), 1), (700, 8)]);

        // The leaf of A still names what A releases. The commit refuses that, and A
        // can go on with a leaf that does not.
        ledger.abort(b);
        assert_eq!(
            ledger.commit(sim, writer, &mut a, &[], CommitOrder::TwoFlush),
            Err(PlanError::Data { block: 602 })
        );
        assert!(!writer.is_stopped());
        let mut view = a.view(sim, writer).unwrap();
        let (block, items) = file(&mut view, &ctx).unwrap();
        let old = items[0].0;
        let (mut start, mut end) = (old, old);
        start.blocks = 2;
        end.blocks = 3;
        end.logical += 5;
        end.physical += 5;
        let generation = block.envelope().owner_generation;
        let left = [(start, vec![]), (end, vec![])];
        let page = file_leaf(&ctx, block.address(), generation, a.sequence(), &left);
        let put: Result<(), Failure> = ledger.put(writer, &mut a, &block, &page);
        put.unwrap();

        // After a commit no earlier claim holds, whatever it came from.
        let (block, mut extents) = seen(&mut a.view(sim, writer).unwrap());
        extents.retain(|e| e.blocks() > 2);
        assert_eq!(extents.len(), 1);
        ledger
            .commit(sim, writer, &mut a, &[], CommitOrder::TwoFlush)
            .unwrap();
        let mut sheets = Sheets::new(4, 4);
        let mut c = ledger.begin(sim, writer, sheets.storage(), &need).unwrap();
        refused(sim, writer, ledger, &mut c, &block, &extents);
        refused(sim, writer, ledger, &mut c, &base, &base_extents);
        let (block, _) = seen(&mut View::new(sim, writer));
        ledger.release_block(sim, writer, &mut c, &block).unwrap();
        ledger.abort(c);
        move_root(sim, writer, ledger, 900).unwrap();
    })
    .unwrap();
}

const NODE: u64 = 560;
const FIRST: u64 = 561;
const SECOND: u64 = 562;

/// A committed mapping tree of two leaves, as fixture images in the ring.
/// `[18, 21)` ends where the second leaf starts.
fn two_leaves(writer: &mut Writer<'_>, sim: &mut Simulator, ctx: &Context, second: u64) {
    let sequence = writer.next_sequence().unwrap();
    let images = [
        node::<Extents>(ctx, NODE, 1, sequence, &[(0, FIRST), (20, SECOND)]),
        leaf::<Extents>(ctx, FIRST, sequence, &[10, 17]),
        leaf::<Extents>(ctx, SECOND, sequence, &[second, 40]),
    ];
    let images: Vec<_> = (NODE..).zip(&images).collect();
    let transaction = Transaction {
        images: &images,
        data: &[],
        freed: &[],
        order: CommitOrder::TwoFlush,
    };
    writer.commit(sim, &transaction).unwrap();
}

/// Scan from `start`: the keys, or the overlap or other failed check.
fn scan(view: &mut View<'_, Simulator>, start: u64) -> Result<Vec<u64>, (u64, Field, bool)> {
    let mut pages = [[0; 4096]; 2];
    let root = Extents::root(NODE, 1);
    let mut cursor = Cursor::seek(view, &root, start, &mut pages).unwrap();
    let mut keys = Vec::new();
    match cursor.take(view, 9, |i| keys.push(Extents::raw(&i))) {
        Ok(_) => Ok(keys),
        Err(TreeError::View(ViewError::Structure(e))) => {
            let overlap = matches!(e.problem, Problem::Overlap { .. });
            Err((e.address.unwrap(), e.field, overlap))
        }
        Err(e) => panic!("{e:?}"),
    }
}

/// The claims of the node and both leaves in the committed state.
fn claims(sim: &mut Simulator, writer: &Writer<'_>) -> [BlockClaim; 3] {
    let root = Extents::root(NODE, 1);
    let mut view = View::new(sim, writer);
    let mut page = [0; 4096];
    let mut path = |key| {
        let found = lookup(&mut view, &root, key, &mut page).unwrap();
        let mut path = found.path().map(|c| c.to_owned());
        (path.next().unwrap(), path.next().unwrap())
    };
    let ((node, first), (_, second)) = (path(10), path(40));
    [node, first, second]
}

/// Damage that only a plan has staged, on either side of the comparison or
/// above both. The scan of the plan's view finds it. The group goes on.
#[test]
fn staged_damage_stays_with_the_plan() {
    let (image, ctx) = volume(1_200, Integrity::Off);
    assert_eq!(extent(18, &ctx).blocks, 3);
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        two_leaves(writer, sim, &ctx, 20);
        assert_eq!(
            scan(&mut View::new(sim, writer), 0),
            Ok(vec![10, 17, 20, 40])
        );
        let next = writer.next_sequence().unwrap();
        let overlap = Err((SECOND, Field::Key, true));
        let good = [
            leaf::<Extents>(&ctx, FIRST, next, &[10, 17]),
            leaf::<Extents>(&ctx, SECOND, next, &[20, 40]),
        ];
        let long = leaf::<Extents>(&ctx, FIRST, next, &[10, 18]);
        let early = node::<Extents>(&ctx, NODE, 1, next, &[(0, FIRST), (19, SECOND)]);
        let low = leaf::<Extents>(&ctx, SECOND, next, &[19, 40]);
        // The parent sends the walk to a leaf that does not fit there.
        let swapped = node::<Extents>(&ctx, NODE, 1, next, &[(0, SECOND), (20, FIRST)]);
        let twice = node::<Extents>(&ctx, NODE, 1, next, &[(0, FIRST), (20, FIRST)]);
        type Case<'a> = (
            &'a [(usize, &'a Block)],
            Result<Vec<u64>, (u64, Field, bool)>,
        );
        let cases: [Case<'_>; 7] = [
            // The edit is on the left, on the right, and on both sides.
            (&[(1, &long)], overlap.clone()),
            (&[(0, &early), (2, &low)], overlap.clone()),
            (&[(1, &long), (2, &good[1])], overlap.clone()),
            (&[(1, &good[0]), (2, &good[1])], Ok(vec![10, 17, 20, 40])),
            (&[(0, &swapped)], Err((SECOND, Field::Key, false))),
            (&[(0, &twice)], Err((FIRST, Field::Key, false))),
            (&[(0, &early)], Ok(vec![10, 17, 20, 40])),
        ];
        for (n, (edits, want)) in cases.iter().enumerate() {
            let claims = claims(sim, writer);
            let from = sim.trace().len();
            let mut sheets = Sheets::new(4, 1);
            let need = Need::images(4);
            let mut plan = ledger.begin(sim, writer, sheets.storage(), &need).unwrap();
            for (i, image) in *edits {
                let put: Result<(), Failure> = ledger.put(writer, &mut plan, &claims[*i], image);
                put.unwrap();
            }
            let found = scan(&mut plan.view(sim, writer).unwrap(), 0);
            assert_eq!(&found, want, "case {n}");
            assert!(!writer.is_stopped(), "case {n}");
            // Nobody else sees any of it.
            assert!(scan(&mut View::new(sim, writer), 0).is_ok());
            ledger.abort(plan);
            assert_eq!(crate::rig::mutations(&sim.trace()[from..]), 0);
        }
        move_root(sim, writer, ledger, 900).unwrap();
        writer.checkpoint(sim, Clean::Never).unwrap();
        move_root(sim, writer, ledger, 901).unwrap();
    })
    .unwrap();
}

/// The same overlap in committed leaves stops the group, whether a plain
/// reader finds it or a plan that has edited something else.
#[test]
fn committed_overlaps_stop_the_group() {
    let (image, ctx) = volume(1_200, Integrity::Off);
    for planned in [false, true] {
        for checkpoint in [false, true] {
            let mut sim = Simulator::reopen(image.clone());
            session(&mut sim, &ctx, |sim, writer, ledger| {
                two_leaves(writer, sim, &ctx, 20);
                // Then a longer first leaf, which nothing checks on its way.
                let next = writer.next_sequence().unwrap();
                let long = leaf::<Extents>(&ctx, FIRST, next, &[10, 18]);
                let transaction = Transaction {
                    images: &[(FIRST, &long)],
                    data: &[],
                    freed: &[],
                    order: CommitOrder::TwoFlush,
                };
                writer.commit(sim, &transaction).unwrap();
                if checkpoint {
                    writer.checkpoint(sim, Clean::Never).unwrap();
                }
                let overlap = Err((SECOND, Field::Key, true));
                if planned {
                    // A bitmap block is staged, and nothing of the tree.
                    let mut sheets = Sheets::new(4, 1);
                    let need = Need::images(4).with(Purpose::Ordinary, 1);
                    let mut plan = ledger.begin(sim, writer, sheets.storage(), &need).unwrap();
                    let request = crate::desk::data(950, 1, 1);
                    ledger.allocate(sim, writer, &mut plan, &request).unwrap();
                    assert_eq!(scan(&mut plan.view(sim, writer).unwrap(), 0), overlap);
                    ledger.abort(plan);
                } else {
                    assert_eq!(scan(&mut View::new(sim, writer), 0), overlap);
                }
                assert!(writer.is_stopped());
                let from = sim.trace().len();
                assert!(matches!(
                    move_root(sim, writer, ledger, 900),
                    Err(PlanError::View(ViewError::Stopped))
                ));
                assert!(matches!(
                    writer.checkpoint(sim, Clean::Never),
                    Err(WriteError::Stopped)
                ));
                assert_eq!(crate::rig::mutations(&sim.trace()[from..]), 0);
            })
            .unwrap();
        }
    }
}

/// A committed block with a broken checksum is damage under a staged parent
/// as well, also if the plan has moved the block's separator.
#[test]
fn a_staged_parent_does_not_hide_broken_homes() {
    use astrafs_core::BlockDevice;
    let (image, ctx) = volume(1_200, Integrity::Off);
    for (bad, low) in [(FIRST, 20), (SECOND, 20), (SECOND, 19)] {
        let mut sim = Simulator::reopen(image.clone());
        session(&mut sim, &ctx, |sim, writer, ledger| {
            two_leaves(writer, sim, &ctx, 20);
            writer.checkpoint(sim, Clean::Never).unwrap();
            let claims = claims(sim, writer);
            let next = writer.next_sequence().unwrap();
            let mut sheets = Sheets::new(4, 1);
            let need = Need::images(4);
            let mut plan = ledger.begin(sim, writer, sheets.storage(), &need).unwrap();
            let node = node::<Extents>(&ctx, NODE, 1, next, &[(0, FIRST), (low, SECOND)]);
            let put: Result<(), Failure> = ledger.put(writer, &mut plan, &claims[0], &node);
            put.unwrap();
            let mut page = [0; 4096];
            astrafs_core::ReadBlocks::read(sim, bad, &mut page).unwrap();
            page[100] ^= 1;
            sim.write(bad, &page).unwrap();
            let found = scan(&mut plan.view(sim, writer).unwrap(), 0);
            assert_eq!(found, Err((bad, Field::Checksum, false)));
            assert!(writer.is_stopped());
        })
        .unwrap();
    }
}

/// An extent that the bitmap calls free is damage if the committed tree
/// names it, and the plan's mistake if only the plan does.
#[test]
fn free_extents_are_judged_by_who_names_them() {
    let (image, ctx) = volume(1_200, Integrity::Off);
    for (key, committed) in [(10, true), (13, false)] {
        let mut sim = Simulator::reopen(image.clone());
        session(&mut sim, &ctx, |sim, writer, ledger| {
            two_leaves(writer, sim, &ctx, 20);
            let claims = claims(sim, writer);
            let next = writer.next_sequence().unwrap();
            let mut sheets = Sheets::new(4, 1);
            let need = Need::images(4);
            let mut plan = ledger.begin(sim, writer, sheets.storage(), &need).unwrap();
            let edited = leaf::<Extents>(&ctx, FIRST, next, &[10, 13, 17]);
            let put: Result<(), Failure> = ledger.put(writer, &mut plan, &claims[1], &edited);
            put.unwrap();
            let mut pages = [[0; 4096]; 2];
            let claim = {
                let mut view = plan.view(sim, writer).unwrap();
                let root = Extents::root(NODE, 1);
                let mut cursor = Cursor::seek(&view, &root, key, &mut pages).unwrap();
                cursor.next(&mut view).unwrap();
                cursor.extent(&ctx).unwrap()
            };
            let part = claim.part(1, 1).unwrap();
            let free = ledger.release_extent(sim, writer, &mut plan, &part);
            assert!(matches!(
                free,
                Err(PlanError::View(ViewError::Structure(e))) if e.field == Field::Bits
            ));
            assert!(plan.released().is_empty());
            assert_eq!(writer.is_stopped(), committed);
            ledger.abort(plan);
            if !committed {
                move_root(sim, writer, ledger, 900).unwrap();
                writer.checkpoint(sim, Clean::Never).unwrap();
            }
        })
        .unwrap();
    }
}

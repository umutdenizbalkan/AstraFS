// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The view rule with committed images: the pin first, and never an older
//! version behind a bad one. Reference A through the real writer.

use crate::{
    desk::{Desk, Sheets, metadata, move_root, session, volume},
    grove::{Kind, leaf, seal},
    rig::{Memory, config, peek, poke, reopen, store},
    walk::reference,
};
use astrafs_core::{
    Block,
    format2::{
        Context, Field,
        alloc::{Need, PlanError, Purpose},
        anchor::Anchor,
        envelope::Generation,
        journal::{
            recover::recover,
            writer::{Clean, CommitOrder, GroupWriter, Transaction, WriteError},
        },
        mkfs::{Integrity, format},
        tree::{Cursor, Orphans, TreeError, inode_root, lookup, orphan_root},
        view::{View, ViewError},
    },
};
use astrafs_simulator::{Image, Simulator};

fn commit(writer: &mut crate::desk::Writer<'_>, sim: &mut Simulator, images: &[(u64, &Block)]) {
    let transaction = Transaction {
        images,
        data: &[],
        freed: &[],
        order: CommitOrder::TwoFlush,
    };
    writer.commit(sim, &transaction).unwrap();
}

fn anchor_at(
    writer: &crate::desk::Writer<'_>,
    sim: &mut Simulator,
    ctx: &Context,
    change: impl FnOnce(&mut Anchor),
) -> Block {
    let mut page = [0; 4096];
    let mut anchor = View::new(sim, writer).anchor(&mut page).unwrap();
    change(&mut anchor);
    anchor
        .encode(writer.next_sequence().unwrap(), ctx, &mut page)
        .unwrap();
    page
}

/// The tree of reference A as the group's orphan tree: generation 5 at the
/// homes, and a view whose newest sequence is 5.
fn planted() -> (Image, Context) {
    let mut label = [0; 64];
    label[..5].copy_from_slice(b"tree5");
    let config = astrafs_core::format2::mkfs::MkfsConfig {
        volume_id: crate::grove::VOLUME,
        label,
        ..config(32_226, 1, 1_024, Integrity::Off)
    };
    let mut sim = Simulator::new(32_226).unwrap();
    let decoded = format(&mut sim, &config).unwrap();
    let ctx = Context::new(&decoded, 1).unwrap();
    let mut memory = Memory::new(&ctx);
    let admission = recover(&mut sim, &ctx, &mut memory.storage())
        .unwrap()
        .admission;
    let (storage, held) = memory.split();
    let mut writer = GroupWriter::new(admission, storage, held);
    for _ in 2..5 {
        let same = anchor_at(&writer, &mut sim, &ctx, |_| {});
        commit(&mut writer, &mut sim, &[(2, &same)]);
    }
    let anchor = anchor_at(&writer, &mut sim, &ctx, |a| {
        (a.orphan_root, a.orphan_root_level) = (1030, 2);
    });
    let tree = reference(&ctx);
    let mut images = vec![(2, &anchor)];
    images.extend(tree.blocks.iter().map(|(home, block)| (*home, block)));
    commit(&mut writer, &mut sim, &images);
    assert_eq!(writer.newest(), 5);
    writer.checkpoint(&mut sim, Clean::Never).unwrap();
    (sim.into_durable(), ctx)
}

#[test]
fn reference_a_through_committed_pins() {
    let (image, ctx) = planted();
    let mut sim = Simulator::reopen(image);
    let newer = leaf::<Orphans>(&ctx, 1034, 6, &[24, 48]);
    session(&mut sim, &ctx, |sim, writer, _| {
        let old = [3, 8, 24, 49, 51, 72, 90, 99];
        let new = [3, 8, 24, 48, 51, 72, 90, 99];
        for (sequence, keys, pins) in [(5, old, 0), (6, new, 1), (6, new, 0)] {
            assert_eq!(writer.newest(), sequence);
            let mut view = View::new(sim, writer);
            let mut page = [0; 4096];
            let root = orphan_root(&view.anchor(&mut page).unwrap()).unwrap();
            view.counts = Default::default();
            let mut pages = [[0; 4096]; 3];
            let mut cursor = Cursor::seek(&view, &root, 0, &mut pages).unwrap();
            let mut seen = Vec::new();
            cursor.take(&mut view, 9, |r| seen.push(r.inode)).unwrap();
            assert_eq!(seen, keys);
            // The parents at generation 5 stay as they are.
            assert_eq!(view.counts.visits, 7);
            assert_eq!(view.counts.pin_hits, pins);
            assert_eq!(view.counts.reads, 7 - pins);
            for key in [48, 49] {
                let found = lookup(&mut view, &root, key, &mut page).unwrap();
                assert_eq!(found.item.is_some(), keys.contains(&key), "{key}");
            }
            if sequence == 5 {
                commit(writer, sim, &[(1034, &newer)]);
                let mut home = [0; 4096];
                astrafs_core::ReadBlocks::read(sim, 1034, &mut home).unwrap();
                assert_eq!(home[48], 5, "the home is valid and stale");
            } else if pins == 1 {
                writer.checkpoint(sim, Clean::Never).unwrap();
            }
        }
    })
    .unwrap();
    let image = sim.into_durable();
    let (recovery, _, _) = reopen(&image, &ctx).unwrap();
    assert_eq!(recovery.classification.newest, 6);
}

/// The wrong leaf of reference A as the current pin, over a valid home. The
/// codec rules cannot see it, the interval can, and the home is no answer.
/// The group then takes no more writes, and other blocks stay readable.
#[test]
fn a_bad_pin_does_not_expose_its_home() {
    let (image, ctx) = planted();
    let mut sim = Simulator::reopen(image);
    let bad = leaf::<Orphans>(&ctx, 1034, 6, &[24, 50]);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        commit(writer, sim, &[(1034, &bad)]);
        let root = Orphans::root(1030, 2);
        let mut page = [0; 4096];
        let mut view = View::new(sim, writer);
        // A path that avoids the leaf says nothing about it.
        assert!(
            lookup(&mut view, &root, 51, &mut page)
                .unwrap()
                .item
                .is_some()
        );
        assert!(!writer.is_stopped());
        let error = lookup(&mut view, &root, 24, &mut page).err().unwrap();
        let cause = error.structure().unwrap();
        assert_eq!((cause.address, cause.field), (Some(1034), Field::Key));
        assert_eq!(view.counts.pin_hits, 1);
        let mut pages = [[0; 4096]; 3];
        let mut cursor = Cursor::seek(&view, &root, 24, &mut pages).unwrap();
        assert_eq!(cursor.next(&mut view).err(), Some(error));

        assert!(writer.is_stopped());
        let same = anchor_at(writer, sim, &ctx, |_| {});
        let transaction = Transaction {
            images: &[(2, &same)],
            data: &[],
            freed: &[],
            order: CommitOrder::TwoFlush,
        };
        let trace = sim.trace().len();
        assert_eq!(writer.commit(sim, &transaction), Err(WriteError::Stopped));
        assert_eq!(
            writer.checkpoint(sim, Clean::Never),
            Err(WriteError::Stopped)
        );
        assert_eq!(
            move_root(sim, writer, ledger, 1100),
            Err(PlanError::View(ViewError::Stopped))
        );
        assert_eq!(sim.trace().len(), trace);
        let mut view = View::new(sim, writer);
        assert!(
            lookup(&mut view, &root, 51, &mut page)
                .unwrap()
                .item
                .is_some()
        );
    })
    .unwrap();
}

/// A stale but valid home of every kind of block: anchor, internal node,
/// leaf and bitmap. The home is changed under the writer, so an answer from
/// it would show.
#[test]
fn every_kind_of_block_prefers_its_pin() {
    let (image, ctx) = planted();
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        let tree = reference(&ctx);
        let mut images: Vec<_> = tree.blocks.clone().into_iter().collect();
        for (_, block) in &mut images {
            block[48] = 6;
            seal(block);
        }
        let images: Vec<_> = images.iter().map(|(h, b)| (*h, b)).collect();
        commit(writer, sim, &images);
        // The anchor and the bitmap come from the real allocator.
        let goal = 1_100;
        assert_eq!(move_root(sim, writer, ledger, goal), Ok(goal));
        let trace = sim.trace().len();
        let mut view = View::new(sim, writer);
        let mut page = [0; 4096];
        let anchor = view.anchor(&mut page).unwrap();
        assert_eq!(anchor.inode_root, goal);
        let found = lookup(&mut view, &inode_root(&anchor), 1, &mut page).unwrap();
        assert_eq!(found.item.unwrap().number, 1);
        let mut pages = [[0; 4096]; 3];
        let root = orphan_root(&anchor).unwrap();
        let mut cursor = Cursor::seek(&view, &root, 0, &mut pages).unwrap();
        assert_eq!(cursor.take(&mut view, 9, |_| ()).unwrap(), 8);
        assert_eq!((view.counts.reads, view.counts.pin_hits), (0, 9));
        // The next allocation reads neither the summary nor the bitmap.
        assert_eq!(move_root(sim, writer, ledger, goal), Ok(goal + 1));
        let reads = sim.trace()[trace..]
            .iter()
            .filter(|op| matches!(op, astrafs_simulator::Operation::Read(_)))
            .count();
        assert_eq!(reads, 0);
    })
    .unwrap();
}

/// Damage to the current home of each metadata block. It is reported with
/// its block, and it stops the group's writer. Damage behind a pin does not
/// matter before the checkpoint replaces it.
#[test]
fn damaged_homes_stop_the_group() {
    let (image, ctx) = volume(581, Integrity::Off);
    // Recovery of an empty ring reads no home, so it admits the group.
    for home in [2, 515, 517] {
        let bad = poke(&image, home, |b| b[200] ^= 1);
        let mut sim = Simulator::reopen(bad);
        session(&mut sim, &ctx, |sim, writer, ledger| {
            let before = sim.trace().len();
            match move_root(sim, writer, ledger, 518) {
                Err(PlanError::View(ViewError::Structure(e))) => {
                    assert_eq!((e.address, e.field), (Some(home), Field::Checksum));
                }
                other => panic!("{other:?}"),
            }
            assert!(writer.is_stopped());
            assert_eq!(crate::rig::mutations(&sim.trace()[before..]), 0);
            for purpose in [Purpose::Ordinary, Purpose::TreeGrowth] {
                assert_eq!(ledger.promised(purpose), 0);
            }
        })
        .unwrap();
    }
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        move_root(sim, writer, ledger, 518).unwrap();
        for home in [2, 515] {
            astrafs_core::BlockDevice::write(sim, home, &[0xff; 4096]).unwrap();
        }
        astrafs_core::BlockDevice::flush(sim).unwrap();
        move_root(sim, writer, ledger, 519).unwrap();
        writer.checkpoint(sim, Clean::Never).unwrap();
        move_root(sim, writer, ledger, 520).unwrap();
    })
    .unwrap();
}

/// Two groups. The second one fails after the first recovered and committed:
/// the first keeps its state, and nothing resets it.
#[test]
fn a_failure_in_group_two_leaves_group_one() {
    let config = config(2 + 2 * 700 + 1, 2, 512, Integrity::Off);
    let mut sim = Simulator::new(config.blocks).unwrap();
    let decoded = format(&mut sim, &config).unwrap();
    let [one, two] = [1, 2].map(|id| Context::new(&decoded, id).unwrap());
    assert_ne!(one.group.size(), two.group.size());
    let image = sim.into_durable();
    let bad = poke(&image, two.group.bitmap_start(), |b| b[99] ^= 1);
    let mut sim = Simulator::reopen(bad);

    let mut memory = [Memory::new(&one), Memory::new(&two)];
    let [first, second] = &mut memory;
    let open = |memory: &mut Memory, sim: &mut Simulator, ctx| {
        recover(sim, ctx, &mut memory.storage()).unwrap().admission
    };
    let admission = open(first, &mut sim, &one);
    let (storage, held) = first.split();
    let mut writer_one = GroupWriter::new(admission, storage, held);
    let admission = open(second, &mut sim, &two);
    let (storage, held) = second.split();
    let mut writer_two = GroupWriter::new(admission, storage, held);
    let (mut desk_one, mut desk_two) = (Desk::new(4), Desk::new(4));
    let mut ledger_one = desk_one.open(&mut writer_one);
    let mut ledger_two = desk_two.open(&mut writer_two);

    let start = one.group.data_start();
    move_root(&mut sim, &mut writer_one, &mut ledger_one, start + 1).unwrap();
    // The wrong ledger, and a claim of the other group.
    let mut sheets = Sheets::new(3, 1);
    let need = Need::images(3).with(Purpose::Ordinary, 1);
    assert_eq!(
        ledger_one
            .begin(&mut sim, &writer_two, sheets.storage(), &need)
            .err(),
        Some(PlanError::Closed)
    );
    let goal = two.group.data_start() + 1;
    let failed = move_root(&mut sim, &mut writer_two, &mut ledger_two, goal);
    assert!(matches!(
        failed,
        Err(PlanError::View(ViewError::Structure(e))) if e.address == Some(two.group.bitmap_start())
    ));
    assert!(writer_two.is_stopped() && !writer_one.is_stopped());
    // A goal in the other group means no goal at all.
    let mut plan = ledger_one
        .begin(&mut sim, &writer_one, sheets.storage(), &need)
        .unwrap();
    let request = metadata(goal, Purpose::Ordinary);
    let got = ledger_one
        .allocate(&mut sim, &writer_one, &mut plan, &request)
        .unwrap();
    assert_eq!(got.start(), start);
    ledger_one.abort(plan);
    move_root(&mut sim, &mut writer_one, &mut ledger_one, start + 2).unwrap();
    writer_one.checkpoint(&mut sim, Clean::Never).unwrap();
    let end = sim.into_durable();
    let anchor = peek(&end, one.group.start());
    let anchor = Anchor::decode(&anchor, Generation::AtMost(3), &one).unwrap();
    assert_eq!(anchor.inode_root, start + 2);
    // Group two still holds what mkfs wrote.
    for block in [two.group.start(), two.group.data_start()] {
        assert!(peek(&end, block) == peek(&image, block));
    }
    let repaired = store(
        &end,
        &[(
            two.group.bitmap_start(),
            peek(&image, two.group.bitmap_start()),
        )],
    );
    reopen(&repaired, &two).unwrap();
}

/// A view of one plan never shows another plan's blocks.
#[test]
fn plans_do_not_see_each_other() {
    let (image, ctx) = volume(581, Integrity::Off);
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        let mut sheets = [Sheets::new(3, 1), Sheets::new(3, 1)];
        let [a, b] = &mut sheets;
        let (mut first, x) = crate::desk::plan_move(sim, writer, ledger, a, 518).unwrap();
        let (mut second, y) = crate::desk::plan_move(sim, writer, ledger, b, 518).unwrap();
        assert_eq!((x.start(), y.start()), (518, 519));
        let mut page = [0; 4096];
        for (plan, root) in [(&first, 518), (&second, 519)] {
            let anchor = plan.view(sim, writer).unwrap().anchor(&mut page);
            assert_eq!(anchor.unwrap().inode_root, root);
        }
        let anchor = View::new(sim, writer).anchor(&mut page).unwrap();
        assert_eq!(anchor.inode_root, 517);
        ledger
            .commit(sim, writer, &mut second, &[], CommitOrder::TwoFlush)
            .unwrap();
        // The first started from a state that is gone.
        let trace = sim.trace().len();
        assert_eq!(
            ledger.commit(sim, writer, &mut first, &[], CommitOrder::TwoFlush),
            Err(PlanError::Stale)
        );
        assert_eq!(first.view(sim, writer).err(), Some(PlanError::Stale));
        ledger.abort(first);
        assert_eq!(sim.trace().len(), trace);
        assert_eq!(crate::desk::sight(sim, writer, &ctx).used, [519]);
        let _ = TreeError::<()>::Stale;
    })
    .unwrap();
}

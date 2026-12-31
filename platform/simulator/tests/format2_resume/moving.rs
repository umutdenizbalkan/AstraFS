// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A root that a real allocator moves: the lookups before and after the checkpoint and
//! after a recovery, with a stale home that would give another answer.

use crate::{
    desk::{Change, FILE, Writer, change_file, move_root, plant_file, session, volume_with},
    forest::{MODES, only_reads},
};
use astrafs_core::{
    Block, ReadBlocks,
    format2::{
        journal::writer::{Clean, CommitOrder},
        mkfs::Integrity,
        tree::{
            FileMap, Inodes, Root, extent_root, inode_root, lookup,
            resume::{Now, PendingLookup, Progress},
        },
        view::View,
    },
};
use astrafs_simulator::{SimError, Simulator, delayed::DelayedReads};

fn root(sim: &mut Simulator, writer: &Writer<'_>) -> Root<Inodes> {
    let mut page = [0; 4096];
    inode_root(&View::new(sim, writer).anchor(&mut page).unwrap())
}

/// The committed file: where its inode is and where its mappings are, as the changes have
/// reported them, and the first logical blocks of its items.
struct Truth {
    inode_leaf: u64,
    extent_leaf: u64,
    items: Vec<u64>,
}

/// Look the inode up and then its mappings, each with a read that waits where `homes` says
/// so. Both drivers have to agree.
fn check(sim: &mut Simulator, writer: &Writer<'_>, t: &Truth, homes: [bool; 2]) {
    let root = root(sim, writer);
    assert_eq!(root.address(), t.inode_leaf);
    let from = sim.trace().len();
    let mut op = PendingLookup::new(&View::new(sim, writer), &root, FILE).unwrap();
    let mut reads = DelayedReads::default();
    let page: Box<Block> = Box::new([0; 4096]);
    let mut suspended = 0;
    let mut ran = op.start(Now::new(sim, writer), page).unwrap();
    let (record, claims, page) = loop {
        match ran.unwrap() {
            Progress::Read(request) => {
                suspended += 1;
                reads.submit(request);
            }
            Progress::Done(found) => {
                let claims: Vec<_> = found.path().collect();
                break (found.item().unwrap(), claims, found.into_page());
            }
        }
        let completion = reads.complete(sim, 0);
        ran = op.resume(Now::new(sim, writer), completion).unwrap();
    };
    assert_eq!(suspended, usize::from(homes[0]));
    assert_eq!(record.number, FILE);
    let FileMap::Tree(map) = extent_root(&record).unwrap() else {
        panic!("the file has a tree")
    };
    assert_eq!(map.address(), t.extent_leaf);

    // The next lookup starts from what the first one has found, in the same state.
    for logical in &t.items {
        let mut next = op.follow(&map, *logical);
        let ran = next
            .start::<_, SimError>(Now::new(sim, writer), page.clone())
            .unwrap();
        let found = match ran.unwrap() {
            Progress::Done(found) => {
                assert!(!homes[1]);
                found
            }
            Progress::Read(request) => {
                assert!(homes[1]);
                reads.submit(request);
                let completion = reads.complete(sim, 0);
                match next.resume(Now::new(sim, writer), completion).unwrap() {
                    Ok(Progress::Done(found)) => found,
                    _ => panic!("one block is all"),
                }
            }
        };
        let item = found.item().unwrap();
        assert_eq!(item.item().logical, *logical);
        assert_eq!(found.path().next().unwrap().address(), t.extent_leaf);
    }
    println!(
        "TRACE,inode leaf {} {},mapping leaf {} {},home reads {:?}",
        t.inode_leaf,
        if homes[0] { "waited for" } else { "pinned" },
        t.extent_leaf,
        if homes[1] { "waited for" } else { "pinned" },
        only_reads(sim, from),
    );
    let want = homes[0].then_some(t.inode_leaf);
    let want = want
        .into_iter()
        .chain(t.items.iter().filter(|_| homes[1]).map(|_| t.extent_leaf));
    assert_eq!(only_reads(sim, from), want.collect::<Vec<_>>());

    let mut page = [0; 4096];
    let mut view = View::new(sim, writer);
    let found = lookup(&mut view, &root, FILE, &mut page).unwrap();
    assert_eq!(found.item, Some(record));
    let path: Vec<_> = found.path().map(|c| c.to_owned()).collect();
    assert_eq!(path, claims);
}

fn moving(mode: Integrity) {
    let order = match mode {
        Integrity::Experimental { data_check: true } => CommitOrder::DataCheck,
        _ => CommitOrder::TwoFlush,
    };
    let (image, ctx) = volume_with(512, 4_000, mode);
    let mut sim = Simulator::reopen(image);
    let data = ctx.group.data_start();
    let truth = session(&mut sim, &ctx, |sim, writer, ledger| {
        let before = root(sim, writer);
        // The inode leaf gets the file and stays in its place. Its home is valid and does
        // not have the file.
        let extent_leaf = plant_file(sim, writer, ledger, &ctx).unwrap();
        assert_eq!(root(sim, writer), before);
        let mut stale: Block = [0; 4096];
        sim.read(before.address(), &mut stale).unwrap();
        assert_eq!(
            u16::from_le_bytes([stale[38], stale[39]]),
            1,
            "only the root inode"
        );
        let mut t = Truth {
            inode_leaf: before.address(),
            extent_leaf,
            items: Vec::new(),
        };
        check(sim, writer, &t, [false, false]);

        let change = Change {
            add: vec![(3, 2, data + 200, 2), (9, 1, data + 210, 1)],
            drop: Vec::new(),
            tag: 1,
        };
        change_file(sim, writer, ledger, &ctx, order, &change).unwrap();
        writer.checkpoint(sim, Clean::Never).unwrap();
        t.items = vec![3, 9];
        check(sim, writer, &t, [true, true]);

        // Now the root moves. Its new home has never been written, and the old one is a
        // valid root. The mappings stay at home: a path through a pin and a home.
        t.inode_leaf = move_root(sim, writer, ledger, data + 300).unwrap();
        assert_ne!(t.inode_leaf, before.address());
        assert!(writer.pinned(t.inode_leaf).is_some());
        assert!(writer.pinned(t.extent_leaf).is_none());
        let mut home = [1; 4096];
        sim.read(t.inode_leaf, &mut home).unwrap();
        assert_eq!(home, [0; 4096]);
        check(sim, writer, &t, [false, true]);

        // And one more change, whose stale home is a valid leaf without the new item.
        let change = Change {
            add: vec![(20, 1, data + 220, 1)],
            drop: vec![9],
            tag: 2,
        };
        change_file(sim, writer, ledger, &ctx, order, &change).unwrap();
        t.items = vec![3, 20];
        check(sim, writer, &t, [false, false]);
        t
    });
    let truth = truth.unwrap().1;

    // From the bytes of the device alone. The recovery installs both transactions.
    let mut sim = Simulator::reopen(sim.into_durable());
    let (found, ()) = session(&mut sim, &ctx, |sim, writer, _| {
        check(sim, writer, &truth, [true, true]);
    })
    .unwrap();
    assert_eq!(found.transactions, 2);
    // The same after a checkpoint, and from its device bytes.
    let mut sim = Simulator::reopen(sim.into_durable());
    session(&mut sim, &ctx, |sim, writer, ledger| {
        let mut t = Truth {
            items: truth.items.clone(),
            ..truth
        };
        t.inode_leaf = move_root(sim, writer, ledger, data + 400).unwrap();
        check(sim, writer, &t, [false, true]);
        writer.checkpoint(sim, Clean::Prove).unwrap();
        check(sim, writer, &t, [true, true]);
    })
    .unwrap();
}

#[test]
fn a_moved_root_is_found_through_its_pin_then_at_home() {
    for mode in MODES {
        moving(mode);
    }
}

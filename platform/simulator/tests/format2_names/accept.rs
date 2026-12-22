// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The two acceptance tests, from a new group through real operations only.

use crate::world::{Done, ORDERS, Op, State, World, fresh, name, on, recovered, state_of};
use astrafs_core::{
    BlockDevice,
    format2::names::{NameError, lookup_name, read_directory},
};

/// Fourteen files, and what the fifteenth one must give.
#[test]
fn inode_and_directory_roots_split_together() {
    for order in ORDERS {
        let (image, ctx) = fresh(400, order);
        let long = |i: u64| name(i, 255);
        let ((full, split), cut) = on(&image, &ctx, order, |w| {
            for i in 0..14 {
                assert_eq!(w.run(&Op::Create(1, long(i))), Ok(Done::New(2 + i)));
            }
            let full = w.state();
            // Both roots are full leaves.
            assert_eq!(full.inode_root.1, 0);
            assert_eq!(full.inodes.len(), 15);
            assert_eq!(full.inodes[&1].tree.unwrap().1, 0);
            assert_eq!(full.names[&1].len() * (12 + 10 + 255), 3_878);
            assert_eq!(full.used.len(), 2);
            let sequence = w.writer.newest();
            assert_eq!(w.run(&Op::Create(1, long(14))), Ok(Done::New(16)));
            assert_eq!(w.writer.newest(), sequence + 1, "one transaction");
            println!("SPLIT,{order:?},images={}", w.most_images);
            let split = w.state();
            check_split(&full, &split);
            look_up_all(w, 15);
            (full, split)
        });
        // Recovery without the checkpoint, and with it.
        let (state, image_a) = recovered(&cut, &ctx);
        assert_eq!(state, split);
        assert_eq!(recovered(&image_a, &ctx).0, split);
        let ((), rested) = on(&cut, &ctx, order, |w| {
            w.run(&Op::Create(1, b"x".to_vec())).unwrap();
            w.run(&Op::Unlink(1, b"x".to_vec())).unwrap();
            w.checkpoint();
        });
        assert_eq!(state_of(&rested, &ctx).names, split.names);

        // The same run with a checkpoint while it is open.
        let (after, end) = on(&image, &ctx, order, |w| {
            for i in 0..15 {
                w.run(&Op::Create(1, long(i))).unwrap();
            }
            assert_eq!(w.state(), split);
            w.checkpoint();
            assert!(w.writer.pinned(ctx.group.start()).is_none());
            look_up_all(w, 15);
            w.state()
        });
        assert_eq!(after, split);
        let (first, once) = recovered(&end, &ctx);
        let (second, twice) = recovered(&once, &ctx);
        assert_eq!((&first, &second), (&split, &split));

        // Down again, in an order that empties leaves from the inside.
        let (last, end) = on(&twice, &ctx, order, |w| {
            let mut before = w.state();
            for i in (0..15).map(|i| i * 7 % 15) {
                w.run(&Op::Unlink(1, long(i))).unwrap();
                let state = w.state();
                for (key, entry) in &state.names[&1] {
                    assert_eq!(before.names[&1][key], *entry, "a key moved");
                }
                before = state;
            }
            before
        });
        assert_eq!(last.inodes.len(), 1);
        assert_eq!(last.inodes[&1].tree, None);
        assert_eq!((last.inodes[&1].size, last.inodes[&1].blocks), (0, 0));
        assert_eq!(last.inode_root.1, 0);
        assert_eq!(last.used.len(), 1, "every other block is free");
        assert_eq!(last.next_inode, 17);
        let ((), _) = on(&end, &ctx, order, |w| {
            assert_eq!(w.state(), last);
            assert_eq!(w.run(&Op::Create(1, long(0))), Ok(Done::New(17)));
        });
    }
}

fn check_split(full: &State, split: &State) {
    assert_eq!(split.inodes.len(), 16);
    assert_eq!(split.names.len(), 1, "one directory");
    assert_eq!(split.next_inode, 17);
    assert_eq!(split.inode_root.1, 1);
    let root = &split.inodes[&1];
    assert_eq!(root.tree.unwrap().1, 1);
    assert_eq!(root.links, 2);
    assert_eq!((root.size, root.blocks), (3 * 4096, 3));
    // Three blocks for each tree: a root and two leaves.
    assert_eq!((split.inode_blocks, split.used.len()), (3, 6));
    for (key, entry) in &full.names[&1] {
        assert_eq!(split.names[&1].get(key), Some(entry));
    }
    let new: Vec<_> = split.names[&1].values().filter(|e| e.inode == 16).collect();
    assert_eq!(new.len(), 1);
    assert_eq!(new[0].name, name(14, 255));
    for (number, record) in full.inodes.iter().filter(|(n, _)| **n != 1) {
        assert_eq!(split.inodes[number], *record);
    }
}

fn look_up_all<D: BlockDevice>(w: &mut World<'_, '_, '_, D>, count: u64)
where
    D::Error: core::fmt::Debug + PartialEq,
{
    let mut work = std::mem::take(&mut w.work);
    let mut view = w.view();
    for i in 0..count {
        let found = lookup_name(&mut view, 1, &name(i, 255), &mut work).unwrap();
        let (entry, record) = found.unwrap();
        assert_eq!((entry.unwrap().inode, record.number), (2 + i, 2 + i));
    }
    assert_eq!(
        lookup_name(&mut view, 1, &name(99, 255), &mut work),
        Ok(None)
    );
    let mut listed = Vec::new();
    let end = read_directory(&mut view, 1, 0, &mut work, |line| {
        listed.push(line.inode);
        true
    });
    assert_eq!(end, Ok(None));
    assert_eq!(listed[..2], [1, 1]);
    listed[2..].sort_unstable();
    assert_eq!(listed[2..], (2..2 + count).collect::<Vec<_>>());
    w.work = work;
}

/// `/src/move` over the empty `/dst/victim`, with both parents in one inode
/// leaf and in different ones.
#[test]
fn a_directory_moves_over_an_empty_one() {
    for order in ORDERS {
        for apart in [false, true] {
            let (image, ctx) = fresh(400, order);
            let n = |s: &str| s.as_bytes().to_vec();
            let ((before, after, ids), cut) = on(&image, &ctx, order, |w| {
                let src = w.make(Op::Mkdir(1, n("src")));
                if apart {
                    for i in 0..20 {
                        w.make(Op::Create(1, name(i, 40)));
                    }
                }
                let dst = w.make(Op::Mkdir(1, n("dst")));
                let moved = w.make(Op::Mkdir(src, n("move")));
                let marker = w.make(Op::Create(moved, n("marker")));
                let victim = w.make(Op::Mkdir(dst, n("victim")));
                let before = w.state();
                assert_eq!(before.inode_root.1, u8::from(apart));
                let sequence = w.writer.newest();
                let op = Op::Rename(src, n("move"), dst, n("victim"), true);
                assert_eq!(w.run(&op), Ok(Done::Changed));
                assert_eq!(w.writer.newest(), sequence + 1);
                (before, w.state(), [src, dst, moved, marker, victim])
            });
            let [src, dst, moved, marker, victim] = ids;
            assert_eq!(src / 16 != dst / 16, apart);
            let (found, _) = (after.find(dst, b"victim").unwrap().1, ());
            assert_eq!((found.inode, found.kind), (moved, 4));
            assert_eq!(after.find(moved, b"marker").unwrap().1.inode, marker);
            assert!(after.names[&src].is_empty());
            assert_eq!(after.inodes[&src].tree, None);
            assert!(!after.inodes.contains_key(&victim));
            assert_eq!(after.inodes[&moved].parent, dst);
            assert_eq!(
                after.inodes[&moved].generation,
                before.inodes[&moved].generation
            );
            let links = |s: &State, n| s.inodes[&n].links;
            assert_eq!((links(&before, src), links(&after, src)), (3, 2));
            assert_eq!((links(&before, dst), links(&after, dst)), (3, 3));
            assert_eq!(after.names.len(), before.names.len() - 1);
            // The leaf of `/src` is free, and nothing else.
            assert_eq!(after.used.len(), before.used.len() - 1);
            let (state, image) = recovered(&cut, &ctx);
            assert_eq!(state, after);

            // Below itself, directly and two levels down.
            let ((), image) = on(&image, &ctx, order, |w| {
                let deep = w.make(Op::Mkdir(moved, n("deep")));
                let state = w.state();
                let sequence = w.writer.newest();
                for to in [moved, deep] {
                    let op = Op::Rename(dst, n("victim"), to, n("loop"), true);
                    assert_eq!(w.run(&op), Err(NameError::Cycle));
                }
                let up = Op::Rename(moved, n("deep"), 1, n("dst"), true);
                assert_eq!(w.run(&up), Err(NameError::NotEmpty));
                assert_eq!(w.writer.newest(), sequence);
                assert_eq!(w.state(), state);
            });
            recovered(&image, &ctx);
        }
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One working memory for two volumes, the first without digests and the second with them. A
//! written item of a volume without digests can have more blocks than any item with them. What
//! such an operation leaves in the memory is no part of the next one.

use crate::{
    bench::{DATA_CHECK, DIGESTS, Mode, PLAIN, id, started},
    cuts::row,
    memory::{Step, run},
    model::{BLOCK, FileOp},
    world::{State, on, recovered},
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        files::{FILE_PAGES, FileNotes, FileSpace, FileWork},
        mapping::MAX_DIGEST_BLOCKS,
        query::OpenFile,
    },
};
use astrafs_simulator::Image;

/// The memory under test.
enum Host {
    Owned(Box<FileWork>),
    Supplied(Vec<Block>, Box<FileNotes>),
}

impl Host {
    fn both() -> [Self; 2] {
        let pages = vec![[0xa5; 4096]; FILE_PAGES];
        [
            Self::Owned(Box::default()),
            Self::Supplied(pages, Box::default()),
        ]
    }

    /// The blocks of the item in each slot, in use or not.
    fn slots(&self) -> Vec<u64> {
        let text = match self {
            Self::Owned(work) => format!("{work:?}"),
            Self::Supplied(_, notes) => format!("{notes:?}"),
        };
        let (_, items) = text.split_once(" items: [").unwrap();
        let counts = items.split(" blocks: ").skip(1);
        let slots: Vec<u64> = counts
            .map(|c| c.split(',').next().unwrap().parse().unwrap())
            .collect();
        assert_eq!(slots.len(), 4);
        slots
    }

    /// One operation on file 2, in a session of its own. The pages are lent anew.
    fn act(&mut self, at: &At, op: &FileOp) -> (String, Image) {
        let (image, ctx, mode) = at;
        on(image, ctx, mode.order, |w| {
            let (mut file, step) = (OpenFile::new(id(2)), Step::File(op.clone()));
            let told = match self {
                Self::Owned(work) => run(w, &mut **work, &mut file, &step),
                Self::Supplied(pages, notes) => {
                    let mut space = FileSpace::new(pages, notes).unwrap();
                    run(w, &mut space, &mut file, &step)
                }
            };
            assert!(!told.contains("Err("), "{told}");
            told
        })
    }
}

type At = (Image, Context, Mode);

fn bytes(tag: u8, blocks: u64) -> Vec<u8> {
    let n = blocks * BLOCK;
    (0..n)
        .map(|i| (i / 7) as u8 ^ (i / BLOCK) as u8 ^ tag)
        .collect()
}

/// `ops` on file 2, each with a new memory, so that the one under test never sees them.
fn prepared(mode: Mode, ops: &[FileOp]) -> At {
    let (image, ctx) = started(1200, mode, 2);
    let mut at = (image, ctx, mode);
    for op in ops {
        at.0 = Host::Owned(Box::default()).act(&at, op).1;
    }
    at
}

fn stored(at: &At, image: &Image) -> State {
    recovered(image, &at.1).0
}

/// Leave a written item of `n` blocks in `slot` of the memory, and nothing else of a
/// volume that is gone.
fn leave(host: &mut Host, slot: usize, n: u64) {
    let write = |at: u64, blocks| FileOp::Write(at * BLOCK, bytes(1, blocks));
    let (before, last, from): (Vec<_>, _, _) = match slot {
        0 => (vec![], write(0, n), 0),
        1 => (vec![write(0, 1)], write(2, n), 2),
        2 => (vec![write(0, 3 + n)], write(2, 1), 3),
        _ => (vec![write(0, 1), write(2, 3 + n)], write(4, 1), 5),
    };
    let at = prepared(PLAIN, &before);
    let (_, image) = host.act(&at, &last);
    let state = stored(&at, &image);
    let items = &state.files[&2].items;
    let long = items.iter().find(|i| i.0 == from).unwrap();
    assert_eq!((long.2, long.3), (n as u32, true), "{items:?}");
    assert_eq!(host.slots()[slot], n);
}

/// The first bytes of block `at` of file 2, `None` for a hole.
fn block(state: &State, at: u64) -> Option<&Block> {
    state.files[&2].cells.get(&at)?.bytes.as_deref()
}

/// An operation on a volume with digests, and how many parts it puts in the place of what it
/// changes. A chunk that cuts an item puts two parts and then goes on.
fn cases(mode: Mode) -> Vec<(&'static str, usize, At, FileOp)> {
    let mut ops: Vec<_> = (0..12)
        .map(|i| FileOp::Write(2 * i * BLOCK, bytes(i as u8, 1)))
        .collect();
    ops.push(FileOp::Write(40 * BLOCK, bytes(99, 3)));
    let tree = prepared(mode, &ops);
    let state = stored(&tree, &tree.0);
    assert!(state.files[&2].tree_blocks > 0);
    let (image, ctx) = row(mode, 1, 40, 0);
    vec![
        ("nothing", 0, tree.clone(), FileOp::Punch(8 * BLOCK, BLOCK)),
        (
            "one",
            1,
            tree.clone(),
            FileOp::Write(8 * BLOCK, bytes(7, 1)),
        ),
        ("two", 2, tree, FileOp::Punch(41 * BLOCK, BLOCK)),
        ("cut", 2, (image, ctx, mode), FileOp::Punch(0, 3 * BLOCK)),
    ]
}

/// The same result, blocks and contents as in a new memory, whatever slot has the long item.
#[test]
fn a_long_item_of_another_volume_is_no_part() {
    let limit = u64::from(MAX_DIGEST_BLOCKS);
    let mut runs = 0;
    for mode in [DIGESTS, DATA_CHECK] {
        for (what, count, at, op) in cases(mode) {
            let (told, image) = Host::Owned(Box::default()).act(&at, &op);
            let state = stored(&at, &image);
            if what != "cut" {
                let after = &state.files[&2];
                assert!(after.tree_blocks > 0, "{what}: the tree goes on");
                assert_eq!(after.items.len(), [12, 13, 14][count], "{what}");
                let new = bytes(7, 1);
                let expected = (what == "one").then_some(&new[..]);
                if what != "two" {
                    assert_eq!(block(&state, 8).map(|b| &b[..]), expected);
                }
                assert_eq!(block(&state, 6).unwrap()[..], bytes(3, 1)[..]);
                assert_eq!(block(&state, 42).unwrap()[..], bytes(99, 3)[8192..]);
                assert_eq!(block(&state, 41).is_none(), what == "two");
            }
            for slot in 0..4 {
                for n in [limit, limit + 1, limit + 6] {
                    for mut host in Host::both() {
                        leave(&mut host, slot, n);
                        let (again, used) = host.act(&at, &op);
                        let what = format!("{what}, {mode:?}, slot {slot}, {n} blocks");
                        assert_eq!(told, again, "{what}");
                        assert!(image == used, "{what}");
                        assert_eq!(state, stored(&at, &used), "{what}");
                        if slot >= count && what != "cut" {
                            assert_eq!(host.slots()[slot], n, "{what}: still there");
                        }
                        runs += 1;
                    }
                }
            }
        }
    }
    assert_eq!(runs, 2 * 4 * 4 * 3 * 2);
}

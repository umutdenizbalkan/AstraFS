// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The volumes behind the golden images. Each is made from nothing, with fixed
//! identities and times, by the format 2 code or by the block builders of the tests.

use crate::{
    bench::{DATA_CHECK, DIGESTS, Mode, PLAIN, clean, link_in},
    desk::volume,
    fixture::{self, Volume},
    graft::{Ext, Shape, deeper, graft, stacked},
    lab::{Lab, fragments, lab, name_with, unlink},
    model::{BLOCK, FileOp},
    plant::{Plant, Plot, chain, record},
    rig::{Do, config, formatted_with, run},
    world::{Done, Op},
};
use astrafs_core::format2::{
    Context,
    inode::{fork, mode},
    journal::writer::CommitOrder,
    mkfs::{Integrity, format},
};
use astrafs_simulator::{Image, Simulator};

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;

/// `blocks` blocks whose first bytes name them. The rest is zero, to keep the
/// stored images small.
fn text(first: u64, blocks: u64) -> Vec<u8> {
    let block = |i: u64| {
        let mut block = vec![0; 4096];
        let line = format!("AstraFS golden block {i}\n");
        block[..line.len()].copy_from_slice(line.as_bytes());
        block
    };
    (first..first + blocks).flat_map(block).collect()
}

/// Several operations on names in one transaction.
fn names(l: &mut L<'_, '_, '_, '_, '_, '_>, ops: &[Op]) -> Vec<Done> {
    l.b.w.clock += 1;
    let clock = l.b.w.clock;
    let opens = &l.opens;
    let done = l.b.plan(|files, plan, _| {
        let each = |op| Ok(name_with(files, plan, opens, op, clock)?);
        ops.iter().map(each).collect()
    });
    l.opens.settle();
    done.unwrap()
}

/// Inodes 2 to 5 are regular files, 6 and 7 directories, and the rest are files with
/// long names in directory 6. Files 2 and 3 have several names.
fn tree(l: &mut L<'_, '_, '_, '_, '_, '_>) {
    let make = |name: &str| Op::Create(1, name.into());
    let mut ops: Vec<_> = ["plain", "sparse", "reserved", "tree"].map(make).into();
    ops.push(Op::Mkdir(1, b"docs".to_vec()));
    ops.push(Op::Mkdir(6, b"inner".to_vec()));
    ops.push(Op::Link(2, 6, b"second name".to_vec()));
    ops.push(Op::Link(3, 7, b"far away".to_vec()));
    ops.push(Op::Link(3, 1, b"sparse too".to_vec()));
    let done = names(l, &ops);
    assert_eq!(done[5], Done::New(7));
    let long = |i: u64| Op::Create(6, format!("{i:03}-{}", "x".repeat(200)).into_bytes());
    let many: Vec<_> = (0..24).map(long).collect();
    names(l, &many);
}

/// Small, sparse, reserved and tree-mapped contents.
fn contents(l: &mut L<'_, '_, '_, '_, '_, '_>) {
    for number in 2..=5 {
        l.open(number);
    }
    l.run(2, &FileOp::Write(0, text(0, 2)[..5_000].to_vec()));
    l.run(3, &FileOp::Write(7 * BLOCK, text(7, 1)));
    l.run(3, &FileOp::Write(1 << 32, text(1 << 20, 1)));
    l.run(4, &FileOp::Preallocate(0, 6 * BLOCK, false));
    l.run(4, &FileOp::Write(2 * BLOCK, text(2, 1)));
    let parts = (0..12).map(|i| FileOp::Write(3 * i * BLOCK, text(3 * i, 1)));
    let mut parts: Vec<_> = parts.collect();
    parts.push(FileOp::Preallocate(40 * BLOCK, 5 * BLOCK, true));
    l.batch(5, &parts);
    l.close_all();
}

fn filled(mode: Mode) -> (Image, Context) {
    let (image, ctx) = clean(300, mode, 0);
    let ((), image) = lab(&image, &ctx, mode, |l| {
        tree(l);
        contents(l);
        l.b.w.checkpoint();
    });
    (image, ctx)
}

/// The same volume with four transactions that only the ring holds.
fn pending(mode: Mode) -> (Image, Context) {
    let (image, ctx) = filled(mode);
    let ((), image) = lab(&image, &ctx, mode, |l| {
        l.name(&Op::Create(1, b"late".to_vec())).unwrap();
        l.name(&Op::Rename(
            1,
            b"plain".to_vec(),
            7,
            b"moved".to_vec(),
            false,
        ))
        .unwrap();
        l.b.learn(5);
        l.open(5);
        l.run(5, &FileOp::Write(3 * BLOCK, text(100, 2)));
        l.close_all();
        l.name(&unlink("reserved")).unwrap();
    });
    (image, ctx)
}

/// Inode 2 with a truncate that goes on, file 3 and directory 5 without a name, and
/// file 4 as `Both`.
fn orphans() -> (Image, Context) {
    // As `fragmented`, with free blocks of zeros.
    let (image, ctx) = clean(31 * 9 + 700, PLAIN, 1);
    let shape = fragments(&ctx, 31, 8);
    let size = 2 * 31 * 8 * BLOCK;
    let image = graft(&image, &ctx, 2, size, &shape, ctx.group.end() - 1);
    let ((), image) = lab(&image, &ctx, PLAIN, |l| {
        l.b.learn(2);
        l.open(2);
        names(
            l,
            &[
                Op::Create(1, b"a".to_vec()),
                Op::Create(1, b"b".to_vec()),
                Op::Mkdir(1, b"d".to_vec()),
            ],
        );
        for number in [3, 4] {
            l.b.models.insert(number, Default::default());
            l.open(number);
            l.run(number, &FileOp::Write(0, text(number, 3)));
        }
        l.try_open(5).unwrap();
        for op in [unlink("a"), unlink("b"), Op::Rmdir(1, b"d".to_vec())] {
            l.name(&op).unwrap();
        }
        l.b.w.sheets = crate::desk::Sheets::new(250, 30);
        assert_eq!(l.chunk(2, &FileOp::Truncate(9 * BLOCK)), Ok(1));
        l.b.w.checkpoint();
        let state = l.state();
        assert_eq!(state.orphans.len(), 4);
        assert_eq!(state.orphans[&2].0, 2);
    });
    (image, ctx)
}

/// One group at rest, one with pending transactions of which the newest has lost an
/// image, and a fresh one.
fn groups() -> (Image, Context) {
    use fixture::Op::{Create, LongSymlink, Mkdir, Rename, Reserve, UnlinkOpen, Write};
    let blocks = 2 + 3 * 700;
    let integrity = Integrity::Experimental { data_check: true };
    let mut sim = Simulator::new(blocks).unwrap();
    let decoded = format(&mut sim, &config(blocks, 3, 512, integrity)).unwrap();
    let ctx = |id| Context::new(&decoded, id).unwrap();
    let image = sim.into_durable();

    let mut first = Volume::formatted(ctx(1), CommitOrder::DataCheck);
    let commits = [
        vec![Create("a"), Mkdir("d"), Write("a", 0, vec![1, 2])],
        vec![LongSymlink("l", 3), Reserve("a", 5, 3)],
        vec![Create("gone"), Write("gone", 0, vec![4])],
        vec![UnlinkOpen("gone")],
    ];
    let mut plan: Vec<_> = commits.iter().map(|c| Do::Commit(first.apply(c))).collect();
    plan.push(Do::Checkpoint);
    let image = run(&image, &ctx(1), &plan).finished;

    let mut second = Volume::formatted(ctx(2), CommitOrder::DataCheck);
    let mut plan = vec![
        Do::Commit(second.apply(&[Create("x"), Write("x", 0, vec![5])])),
        Do::Checkpoint,
    ];
    for ops in [
        [Create("y"), Write("y", 0, vec![6])],
        [Create("z"), Rename("y", "x")],
    ] {
        plan.push(Do::Commit(second.apply(&ops)));
    }
    let image = run(&image, &ctx(2), &plan).finished;
    // Its last image block, which the end of the ring's newest part holds.
    let tail = crate::rig::selected(&image, &ctx(2));
    let last = (tail.next..ctx(2).group.end())
        .take_while(|b| crate::rig::peek(&image, *b) != [0; 4096])
        .last();
    let image = crate::rig::poke(&image, last.unwrap(), |b| b[100] ^= 1);
    (image, ctx(1))
}

/// Trees that this writer does not make and that are valid: nodes with one child,
/// leaves with one record, separators below the first key, an item beyond the end of
/// its leaf, and every type of inode.
fn sparse() -> (Image, Context) {
    let (new, ctx) = volume(2 + 515 + 300, Integrity::Off);
    let mut plant = Plant::new(&ctx, 11);
    plant.add_dir(3, 1);
    plant.add_dir(4, 3);
    let kinds = [
        (5, mode::S_IFIFO, 1),
        (6, mode::S_IFSOCK, 12),
        (7, mode::S_IFCHR, 2),
        (8, mode::S_IFBLK, 6),
        (9, mode::S_IFLNK, 10),
    ];
    for (number, kind, _) in kinds {
        let mut r = record(number, kind | 0o644);
        match kind {
            mode::S_IFCHR | mode::S_IFBLK => r.type_word = 8 | 3 << 32,
            mode::S_IFLNK => {
                (r.data_format, r.size, r.data_bytes) = (fork::INLINE, 6, 6);
                r.fork[..6].copy_from_slice(b"target");
            }
            _ => {}
        }
        plant.inodes.insert(number, r);
    }
    let line = |dir: &Plant, inode: u64, kind, name: &str| {
        let key = dir.key(name.as_bytes(), 0);
        (key, inode, kind, name.as_bytes().to_vec())
    };
    let mut root = vec![line(&plant, 3, 4, "below")];
    for (number, _, kind) in kinds {
        root.push(line(&plant, number, kind, &format!("kind-{kind}")));
    }
    root.extend([2, 10, 11, 12].map(|n| line(&plant, n, 8, &format!("file-{n}"))));
    root.sort();
    let shape = Plot::Node(vec![chain(1, 1), chain(1, 8), chain(1, 1)]);
    plant.dirs.insert(1, (root, shape));
    let below = vec![line(&plant, 4, 4, "deeper")];
    plant.dirs.insert(3, (below, Plot::Leaf(1)));
    let mut deep: Vec<_> = (0..4)
        .map(|i| line(&plant, 2, 8, &format!("again-{i}")))
        .collect();
    deep.sort();
    let one = || chain(2, 1);
    let shape = Plot::Node(vec![one(), one(), one(), one()]);
    plant.dirs.insert(4, (deep, shape));
    plant.count_links();
    plant.inode_plot = Plot::Node(vec![chain(1, 1), chain(1, 10), chain(1, 1)]);
    let image = plant.image(&new);

    // The first item of the second leaf starts where the first leaf's last item ends.
    let at = ctx.group.data_start() + 150;
    let leaf = |key: u64, items: &[Ext]| Shape::Leaf(key, items.to_vec());
    let leaves = vec![
        deeper(leaf(0, &[(5, at, 1, true), (9, at + 10, 30, true)]), 1),
        deeper(leaf(12, &[(39, at + 50, 1, false)]), 1),
        deeper(
            leaf(50, &[(60, at + 60, 2, true), (70, at + 70, 9, false)]),
            1,
        ),
    ];
    let shape = stacked(leaves, 251);
    let image = graft(&image, &ctx, 2, 61 * BLOCK, &shape, ctx.group.end() - 1);
    (image, ctx)
}

/// Targets of 1, 112, 113 and 4,095 bytes as inodes 2 to 5, then a long one with a
/// second name (6), and one that waits for its removal (7).
fn symlinks() -> (Image, Context) {
    let (image, ctx) = clean(300, DATA_CHECK, 0);
    let ((), image) = lab(&image, &ctx, DATA_CHECK, |l| {
        let made = l.b.plan(|files, plan, _| {
            let mut made = Vec::new();
            for length in [1, 112, 113, 4_095, 500, 501] {
                let target = &b"../some/other/place/".repeat(205)[..length];
                let name = format!("to-{length}");
                made.push(link_in(files, plan, 1, name.as_bytes(), target, 20)?);
            }
            Ok(made)
        });
        assert_eq!(made.unwrap(), [2, 3, 4, 5, 6, 7]);
        l.name(&Op::Link(6, 1, b"again".to_vec())).unwrap();
        l.name(&unlink("to-501")).unwrap();
        l.b.w.checkpoint();
        assert_eq!(l.state().orphans.len(), 1);
    });
    (image, ctx)
}

fn fresh() -> (Image, Context) {
    let (image, ctx, _) = formatted_with(CommitOrder::TwoFlush, 100, Integrity::Off);
    (image, ctx)
}

/// One golden image: its name, how to make it, and whether its homes are at rest.
pub struct Piece {
    pub name: &'static str,
    pub make: fn() -> (Image, Context),
    pub at_rest: bool,
}

const fn piece(name: &'static str, make: fn() -> (Image, Context), at_rest: bool) -> Piece {
    Piece {
        name,
        make,
        at_rest,
    }
}

/// All golden images. `filled` and `pending` exist for each kind of integrity and
/// commit order.
pub const GALLERY: [Piece; 11] = [
    piece("fresh", fresh, true),
    piece("filled-plain", || filled(PLAIN), true),
    piece("filled-digests", || filled(DIGESTS), true),
    piece("filled-data-check", || filled(DATA_CHECK), true),
    piece("pending-plain", || pending(PLAIN), false),
    piece("pending-digests", || pending(DIGESTS), false),
    piece("pending-data-check", || pending(DATA_CHECK), false),
    piece("orphans", orphans, true),
    piece("groups", groups, false),
    piece("sparse-trees", sparse, true),
    piece("symlinks", symlinks, true),
];

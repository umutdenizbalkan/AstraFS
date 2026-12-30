// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Every operation, in every mode, interrupted at every point: during its commits, the
//! checkpoint behind them and the recovery after them. The lines that start with CRASH
//! are the counts of `doc/format2-crash.md`.

use crate::{
    bench::Mode,
    grove::seal,
    judge::{self, Judged, Signs},
    model::{BLOCK, FileOp},
    play::{Act, Cut, Part, Point, SLOTS, Tape, fresh, prepared, session},
    rig::{Coverage, Kind, Reach, Rng, peek, store, survivors_in},
    world::{Op, name, state_of},
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        attributes::AttributeUpdate,
        inode::{Device, Timestamp, record_crc},
        namespace::NewInode,
    },
};
use std::{collections::BTreeMap, sync::Arc};

pub struct Case {
    pub what: &'static str,
    pub cut: Cut,
    pub ctx: Context,
    pub slots: usize,
    pub acts: Vec<Act>,
    /// Whether a session has really done what the name says.
    pub shows: fn(&Tape) -> bool,
}

/// Level of the tree of names in the root, of inodes, and of mappings in file 2.
/// A mapping without a tree is level 0, and a leaf is 1.
fn levels(tape: &Tape) -> Vec<[u8; 3]> {
    let state = tape.points.iter().map(|p| &p.state);
    let level = |s: &crate::world::State, n: u64| {
        let tree = s.inodes.get(&n).and_then(|r| r.tree);
        tree.map_or(0, |t| t.1 + 1)
    };
    state
        .map(|s| [level(s, 1), s.inode_root.1 + 1, level(s, 2)])
        .collect()
}

fn grows_and_shrinks(tape: &Tape, tree: usize) -> bool {
    let all: Vec<u8> = levels(tape).iter().map(|l| l[tree]).collect();
    let most = *all.iter().max().unwrap();
    all[0] < most && all[all.len() - 1] < most
}

fn has_waiting(tape: &Tape, kind: u8) -> bool {
    let mut all = tape.points.iter().flat_map(|p| p.state.orphans.values());
    all.any(|o| o.0 == kind)
}

fn commits(tape: &Tape) -> usize {
    tape.points.len() - 1
}

fn n(name: &str) -> Vec<u8> {
    name.as_bytes().to_vec()
}

fn write(file: u64, at: u64, fill: u8, blocks: usize) -> Act {
    Act::File(file, FileOp::Write(at * BLOCK, vec![fill; blocks * 4096]))
}

fn create(dir: u64, name: &str) -> Act {
    Act::Name(Op::Create(dir, n(name)))
}

fn rename(from: (u64, &str), to: (u64, &str)) -> Act {
    Act::Name(Op::Rename(from.0, n(from.1), to.0, n(to.1), true))
}

/// Directories 2 `d` and 3 `e`, and files 4 `a`, 5 `b` and 6 `c` with some blocks.
fn small(mode: Mode) -> (Cut, Context) {
    let (cut, ctx) = fresh(600, mode);
    let mut acts = vec![
        Act::Name(Op::Mkdir(1, n("d"))),
        Act::Name(Op::Mkdir(1, n("e"))),
    ];
    acts.extend(["a", "b", "c"].map(|f| create(1, f)));
    for file in 4..=6 {
        acts.push(Act::Open(file));
        acts.push(write(file, 0, file as u8, 3));
    }
    acts.push(Act::File(
        6,
        FileOp::Preallocate(8 * BLOCK, 4 * BLOCK, false),
    ));
    (prepared(&cut, &ctx, mode, &acts), ctx)
}

/// Blocks from the root of a tree down to the leaf that holds `key`.
fn leaf(cut: &Cut, (mut at, mut level): (u64, u8), key: u64) -> u64 {
    while level > 0 {
        let page = peek(&cut.image, at);
        let count = usize::from(u16::from_le_bytes([page[38], page[39]]));
        let word = |at: usize| u64::from_le_bytes(page[at..at + 8].try_into().unwrap());
        let child = (0..count).rfind(|i| word(64 + 16 * i) <= key).unwrap();
        at = word(72 + 16 * child);
        level -= 1;
    }
    at
}

/// A symlink with bytes that this core did not write: `file` becomes one on the
/// device, with the target in its record or in its first block.
fn plant_link(cut: &mut Cut, ctx: &Context, file: u64, target: &[u8], long: bool) {
    let state = cut.old.state.clone();
    let at = leaf(cut, state.inode_root, file);
    let mut page = peek(&cut.image, at);
    let mut slots = page[64..].chunks_mut(256);
    let r = slots.find(|r| r[..8] == file.to_le_bytes()).unwrap();
    let kind = u16::from_le_bytes([r[16], r[17]]) & 0o7777 | 0o120_000;
    r[16..18].copy_from_slice(&kind.to_le_bytes());
    if !long {
        r[18] = 3;
        r[40..48].copy_from_slice(&(target.len() as u64).to_le_bytes());
        r[122..124].copy_from_slice(&(target.len() as u16).to_le_bytes());
        r[136..136 + target.len()].copy_from_slice(target);
    }
    let crc = record_crc((&*r).try_into().unwrap());
    r[252..].copy_from_slice(&crc.to_le_bytes());
    seal(&mut page);
    let mut blocks: Vec<(u64, Block)> = vec![(at, page)];
    for (dir, names) in &state.names {
        for (key, _) in names.iter().filter(|(_, e)| e.inode == file) {
            let at = leaf(cut, state.inodes[dir].tree.unwrap(), *key);
            let mut page = match blocks.iter().find(|b| b.0 == at) {
                Some(b) => b.1,
                None => peek(&cut.image, at),
            };
            let count = usize::from(u16::from_le_bytes([page[38], page[39]]));
            let slot = (0..count).map(|i| 64 + 12 * i);
            let slot = slot.clone().find(|s| page[*s..s + 8] == key.to_le_bytes());
            let slot = slot.unwrap();
            let from = usize::from(u16::from_le_bytes([page[slot + 8], page[slot + 9]]));
            page[from + 8] = 10;
            seal(&mut page);
            blocks.retain(|b| b.0 != at);
            blocks.push((at, page));
        }
    }
    cut.image = store(&cut.image, &blocks);
    let mut truth = cut.old.truth.clone();
    truth.links.insert(file, target.to_vec());
    if !long {
        truth.files.remove(&file);
    }
    let state = state_of(&cut.image, ctx);
    truth.check(&state, &ctx.hash_key, &state.used);
    cut.old = Point {
        state: Arc::new(state),
        truth,
    };
}

/// Operations on names, and what follows from the last one.
fn names(mode: Mode) -> Vec<Case> {
    let (cut, ctx) = small(mode);
    let case = |what, acts| Case {
        what,
        cut: cut.clone(),
        ctx,
        slots: SLOTS,
        shows: |tape| tape.points.len() > 3,
        acts,
    };
    let mut all = vec![
        case(
            "create, mkdir, link, unlink one name",
            vec![
                create(2, "new"),
                Act::Name(Op::Mkdir(2, n("sub"))),
                Act::Name(Op::Link(4, 3, n("again"))),
                Act::Name(Op::Unlink(1, n("a"))),
            ],
        ),
        case(
            "unlink the last name, and one in use",
            vec![
                Act::Name(Op::Unlink(1, n("a"))),
                Act::Open(5),
                Act::Name(Op::Unlink(1, n("b"))),
                write(5, 1, 0x5b, 2),
                Act::Reclaim,
                Act::Close(5),
                Act::Reclaim,
            ],
        ),
        case(
            "rename in a directory, across, and of a directory",
            vec![
                rename((1, "a"), (1, "aa")),
                rename((1, "aa"), (2, "a")),
                rename((1, "e"), (2, "e")),
                Act::Name(Op::Rmdir(2, n("e"))),
            ],
        ),
        case(
            "rename with replacement: idle, in use, a directory",
            vec![
                rename((1, "a"), (1, "b")),
                Act::Open(6),
                rename((1, "b"), (1, "c")),
                rename((1, "d"), (1, "e")),
                Act::Reclaim,
                Act::Close(6),
                Act::Reclaim,
            ],
        ),
    ];
    // Planted symlinks: 7 short, 8 long.
    let (cut, ctx) = small(mode);
    let target: Vec<u8> = (0..3_000).map(|i| b'a' + (i % 23) as u8).collect();
    let acts = [
        create(1, "short"),
        create(1, "long"),
        Act::Open(8),
        Act::File(8, FileOp::Write(0, target.clone())),
    ];
    let mut cut = prepared(&cut, &ctx, mode, &acts);
    plant_link(&mut cut, &ctx, 7, b"../some/where", false);
    plant_link(&mut cut, &ctx, 8, &target, true);
    all.push(Case {
        what: "planted symlinks: link, rename, unlink, replace, reclaim",
        cut,
        ctx,
        slots: SLOTS,
        shows: |tape| commits(tape) == 10 && has_waiting(tape, 1),
        acts: vec![
            Act::Name(Op::Link(7, 2, n("s2"))),
            rename((1, "short"), (3, "s")),
            Act::Name(Op::Unlink(2, n("s2"))),
            Act::Name(Op::Link(8, 2, n("l2"))),
            rename((1, "long"), (1, "a")),
            Act::Name(Op::Unlink(3, n("s"))),
            Act::Name(Op::Unlink(2, n("l2"))),
            Act::Name(Op::Unlink(1, n("a"))),
            Act::Reclaim,
            Act::Reclaim,
        ],
    });
    all
}

/// Symlinks that the core creates.
fn symlinks(mode: Mode) -> Vec<Case> {
    let mut all = Vec::new();
    let (cut, ctx) = small(mode);
    let link = |dir, name, length: usize| {
        let target: Vec<u8> = (0..length).map(|i| b'a' + (i % 23) as u8).collect();
        Act::Symlink(dir, n(name), target)
    };
    all.push(Case {
        what: "short symlinks: create, rename, replace, unlink",
        cut: cut.clone(),
        ctx,
        slots: SLOTS,
        shows: |tape| commits(tape) == 6,
        acts: vec![
            link(1, "s", 1),
            link(2, "s", 112),
            rename((1, "s"), (1, "t")),
            rename((2, "s"), (1, "a")),
            Act::Name(Op::Unlink(1, n("t"))),
            Act::Reclaim,
        ],
    });
    all.push(Case {
        what: "long symlinks: create, rename, replace, unlink, reclaim",
        cut: cut.clone(),
        ctx,
        slots: SLOTS,
        shows: |tape| {
            let blocks = tape.points.iter().map(|p| p.state.inodes.get(&8));
            blocks.flatten().any(|r| r.blocks == 1) && has_waiting(tape, 1)
        },
        acts: vec![
            link(1, "s", 113),
            link(2, "s", 4_095),
            Act::Checkpoint,
            rename((1, "s"), (2, "s")),
            // A long target can take the blocks of one that is gone.
            Act::Reclaim,
            link(3, "u", 2_000),
            Act::Name(Op::Unlink(2, n("s"))),
            Act::Reclaim,
            link(3, "v", 3_000),
        ],
    });
    all.push(Case {
        what: "symlinks with other operations in one transaction",
        cut,
        ctx,
        slots: SLOTS,
        shows: |tape| commits(tape) == 3,
        acts: vec![
            Act::Open(4),
            join(vec![
                write(4, 0, 0x77, 2),
                Act::Symlink(2, n("l"), vec![b'l'; 900]),
                Act::Symlink(2, n("s"), n("../a")),
            ]),
            join(vec![
                Act::Symlink(1, n("m"), vec![b'm'; 901]),
                rename((1, "m"), (2, "l")),
                write(4, 1, 0x78, 1),
            ]),
            Act::Reclaim,
        ],
    });
    // 15 inodes with the longest names fill a leaf of each tree. The next inode is
    // a long symlink, which splits both roots.
    let (cut, ctx) = fresh(600, mode);
    let acts: Vec<_> = (0..14)
        .map(|i| Act::Name(Op::Create(1, name(i, 255))))
        .collect();
    let cut = prepared(&cut, &ctx, mode, &acts);
    all.push(Case {
        what: "a long symlink splits the roots of names and inodes",
        cut,
        ctx,
        slots: SLOTS,
        shows: |tape| {
            let levels = levels(tape);
            levels.windows(2).any(|w| w[0][0] < w[1][0]) && commits(tape) == 2
        },
        acts: (14..16)
            .map(|i| Act::Symlink(1, name(i, 255), vec![b'x'; 4_095]))
            .collect(),
    });
    all
}

fn files(mode: Mode) -> Vec<Case> {
    let (cut, ctx) = small(mode);
    let case = |what, slots, acts| Case {
        what,
        cut: cut.clone(),
        ctx,
        slots,
        shows: |tape| commits(tape) > 1,
        acts,
    };
    let open = |more: Vec<Act>| {
        let mut acts = vec![Act::Open(4), Act::Open(5), Act::Open(6)];
        acts.extend(more);
        acts
    };
    let mut all = vec![
        case(
            "write into a hole, append, overwrite, convert",
            SLOTS,
            open(vec![
                write(4, 6, 0x41, 2),
                Act::File(4, FileOp::Write(8 * BLOCK - 1_000, vec![0x42; 3_000])),
                Act::File(5, FileOp::Write(BLOCK + 7, vec![0x51; 5_000])),
                Act::File(6, FileOp::Write(9 * BLOCK + 5, vec![0x61; 4_096])),
            ]),
        ),
        case(
            "punch, zero, short truncate, longer file",
            SLOTS,
            open(vec![
                Act::File(4, FileOp::Punch(BLOCK - 9, BLOCK + 20)),
                Act::File(5, FileOp::Zero(5, 2 * BLOCK, false)),
                Act::File(6, FileOp::Truncate(BLOCK + 9)),
                Act::File(6, FileOp::Truncate(5 * BLOCK)),
            ]),
        ),
        case(
            "a write of several chunks",
            SLOTS,
            open(vec![Act::Pages(32), write(4, 1, 0x4c, 70)]),
        ),
    ];
    // Two files that grow in turn, so that a truncate frees many extents.
    let mut acts = vec![Act::Open(4)];
    acts.push(Act::Open(5));
    acts.extend((0..60).flat_map(|i| [4, 5].map(|f| write(f, 10 + i, i as u8, 1))));
    let cut = prepared(&cut, &ctx, mode, &acts);
    all.push(Case {
        what: "a truncate of several steps, then the removal",
        cut,
        ctx,
        slots: 22,
        shows: |tape| has_waiting(tape, 2) && has_waiting(tape, 3),
        acts: vec![
            Act::Open(4),
            Act::File(4, FileOp::Truncate(11 * BLOCK + 5)),
            Act::Reclaim,
            Act::Name(Op::Unlink(1, n("a"))),
            Act::Close(4),
            Act::Reclaim,
            Act::Reclaim,
            Act::Reclaim,
            Act::Reclaim,
        ],
    });
    all
}

/// Growth, splits and the way back in the trees of names, inodes and mappings.
/// `format2_orphans` does it for the tree of orphans.
fn trees(mode: Mode) -> Vec<Case> {
    let mut all = Vec::new();
    // 15 entries of the longest name fill a leaf. 15 inodes fill another.
    let (cut, ctx) = fresh(600, mode);
    let long = |i: u64| name(i, 255);
    let acts: Vec<_> = (0..14).map(|i| Act::Name(Op::Create(1, long(i)))).collect();
    let cut = prepared(&cut, &ctx, mode, &acts);
    let mut acts: Vec<_> = (14..17)
        .map(|i| Act::Name(Op::Create(1, long(i))))
        .collect();
    acts.extend((3..14).map(|i| Act::Name(Op::Unlink(1, long(i)))));
    all.push(Case {
        what: "trees of names and inodes: root split and collapse",
        cut,
        ctx,
        slots: SLOTS,
        shows: |tape| grows_and_shrinks(tape, 0) && grows_and_shrinks(tape, 1),
        acts,
    });
    let mut acts: Vec<_> = (14..32)
        .map(|i| Act::Name(Op::Create(1, long(i))))
        .collect();
    let (cut, ctx) = (all[0].cut.clone(), all[0].ctx);
    acts.truncate(16);
    let cut = prepared(&cut, &ctx, mode, &acts);
    all.push(Case {
        what: "trees of names and inodes: a leaf below the root splits and merges",
        cut,
        ctx,
        slots: SLOTS,
        shows: |tape| {
            let blocks = |i: usize| tape.points[i].state.inodes[&1].blocks;
            let most = (0..tape.points.len()).map(blocks).max().unwrap();
            blocks(0) > 1 && most > blocks(0) && most > blocks(commits(tape))
        },
        acts: (30..38)
            .map(|i| Act::Name(Op::Create(1, long(i))))
            .chain((5..22).map(|i| Act::Name(Op::Unlink(1, long(i)))))
            .collect(),
    });
    // One mapping lies in the inode, then a leaf, then a root above two leaves.
    let (cut, ctx) = fresh(900, mode);
    let start = prepared(&cut, &ctx, mode, &[create(1, "f")]);
    let block = |i: u64| write(2, 2 * i, i as u8, 1);
    all.push(Case {
        what: "tree of mappings: out of the inode and back",
        cut: start.clone(),
        ctx,
        slots: SLOTS,
        shows: |tape| grows_and_shrinks(tape, 2),
        acts: vec![
            Act::Open(2),
            block(0),
            block(1),
            block(2),
            Act::File(2, FileOp::Truncate(BLOCK)),
        ],
    });
    // The capacity of a leaf depends on the digests, so go up to the split.
    let mut fill = vec![Act::Open(2)];
    fill.extend((0..200).map(block));
    let tape = session(&start, &ctx, mode, SLOTS, &fill);
    let split = tape.points.iter();
    let split = split.clone().position(|p| p.state.files[&2].leaves == 2);
    let split = split.unwrap() as u64;
    fill.truncate(split as usize);
    let cut = prepared(&start, &ctx, mode, &fill);
    let last = 2 * split * BLOCK;
    all.push(Case {
        what: "tree of mappings: root split and collapse",
        cut,
        ctx,
        slots: SLOTS,
        shows: |tape| grows_and_shrinks(tape, 2),
        acts: vec![
            Act::Open(2),
            block(split - 1),
            block(split),
            Act::File(2, FileOp::Punch(last / 2, last / 4 * 2)),
            Act::File(2, FileOp::Punch(20 * BLOCK, last / 2)),
        ],
    });
    all
}

fn join(acts: Vec<Act>) -> Act {
    let part = |act: Act| match act {
        Act::Name(op) => Part::Name(op),
        Act::File(n, op) => Part::File(n, op),
        Act::Symlink(dir, name, target) => Part::Symlink(dir, name, target),
        Act::Special(dir, name, new, word) => Part::Special(dir, name, new, word),
        Act::Set(n, update) => Part::Set(n, update),
        Act::Size(n, size, update) => Part::Size(n, size, update),
        _ => unreachable!(),
    };
    Act::Join(acts.into_iter().map(part).collect())
}

/// Attributes, alone and with a new size, and inodes without contents.
fn attributes(mode: Mode) -> Vec<Case> {
    let (cut, ctx) = small(mode);
    let time = |seconds, nanoseconds| {
        Some(Timestamp {
            seconds,
            nanoseconds,
        })
    };
    let chmod = |permissions| AttributeUpdate {
        permissions: Some(permissions),
        ..AttributeUpdate::default()
    };
    let chown = |uid, gid| AttributeUpdate {
        uid: Some(uid),
        gid: Some(gid),
        ..AttributeUpdate::default()
    };
    let early = AttributeUpdate {
        atime: time(-1, 500_000_000),
        mtime: time(-2_208_988_800, 999_999_999),
        ..AttributeUpdate::default()
    };
    let all_of_it = AttributeUpdate {
        permissions: Some(0o4711),
        uid: Some(0),
        gid: Some(u32::MAX - 1),
        atime: time(4_102_444_800, 1),
        mtime: time(i64::MAX, 7),
    };
    let device = |major, minor| Device::new(major, minor).unwrap();
    let mut all = vec![
        Case {
            what: "attributes of a file, a directory, the root and a file without a name",
            cut: cut.clone(),
            ctx,
            slots: SLOTS,
            shows: |tape| commits(tape) == 10,
            acts: vec![
                Act::Set(4, chmod(0)),
                Act::Set(1, all_of_it),
                Act::Set(2, early),
                create(2, "after"),
                Act::Set(4, chown(1, 2)),
                Act::Set(4, all_of_it),
                Act::Open(5),
                Act::Name(Op::Unlink(1, n("b"))),
                Act::Set(5, early),
                write(5, 0, 0x5c, 1),
                Act::Close(5),
                Act::Reclaim,
            ],
        },
        Case {
            what: "FIFO, socket and devices: create, attributes, link, replace, unlink",
            cut: cut.clone(),
            ctx,
            slots: SLOTS,
            shows: |tape| {
                let last = &tape.points.last().unwrap().state;
                commits(tape) == 10 && last.inodes.values().any(|r| r.mode >> 12 == 0o6)
            },
            acts: vec![
                Act::Special(1, n("fifo"), NewInode::Fifo, 0),
                Act::Special(2, n("sock"), NewInode::Socket, 0),
                Act::Special(
                    1,
                    n("null"),
                    NewInode::CharDevice(device(1, 3)),
                    1 | 3 << 32,
                ),
                Act::Special(
                    3,
                    n("disk"),
                    NewInode::BlockDevice(device(4_095, 1_048_575)),
                    4_095 | 1_048_575 << 32,
                ),
                Act::Set(9, all_of_it),
                Act::Name(Op::Link(7, 2, n("same"))),
                rename((1, "null"), (1, "a")),
                rename((1, "fifo"), (2, "sock")),
                Act::Name(Op::Unlink(2, n("sock"))),
                Act::Name(Op::Unlink(2, n("same"))),
            ],
        },
        Case {
            what: "one transaction with sizes, attributes and new names",
            cut: cut.clone(),
            ctx,
            slots: SLOTS,
            shows: |tape| commits(tape) == 3,
            acts: vec![
                Act::Open(4),
                join(vec![
                    write(4, 1, 0x79, 2),
                    Act::Set(4, early),
                    Act::Special(2, n("p"), NewInode::Fifo, 0),
                    Act::Set(7, chmod(0o7777)),
                ]),
                join(vec![
                    Act::Size(4, 100, all_of_it),
                    Act::Set(2, chown(9, 9)),
                    rename((2, "p"), (1, "b")),
                ]),
                // The last of several changes in one plan wins.
                join(vec![
                    Act::Set(4, chmod(0o600)),
                    Act::Set(4, chmod(0o640)),
                    Act::Size(4, 100, early),
                ]),
            ],
        },
    ];
    let mut acts = vec![Act::Open(4), Act::Open(5)];
    acts.extend((0..60).flat_map(|i| [4, 5].map(|f| write(f, 10 + i, i as u8, 1))));
    let cut = prepared(&cut, &ctx, mode, &acts);
    all.push(Case {
        what: "a new size with attributes: equal, longer, shorter in several steps",
        cut,
        ctx,
        slots: 22,
        shows: |tape| {
            // The first transaction of the long one has it all, and more are to come.
            let whole = |p: &Point| {
                let r = &p.state.inodes[&4];
                let waits = p.state.orphans.contains_key(&4);
                waits && (r.size, r.mode, r.uid) == (11 * BLOCK + 5, 0o104_711, 0)
            };
            tape.points.iter().any(whole)
        },
        acts: vec![
            Act::Open(4),
            Act::Size(4, 70 * BLOCK, chmod(0o600)),
            Act::Size(4, 80 * BLOCK, early),
            Act::Size(4, 11 * BLOCK + 5, all_of_it),
            Act::Set(4, chown(3, 4)),
            Act::Reclaim,
            Act::Reclaim,
            Act::Reclaim,
        ],
    });
    all
}

/// Plans that combine operations.
fn joins(mode: Mode) -> Vec<Case> {
    let (cut, ctx) = small(mode);
    vec![Case {
        what: "several operations in one transaction",
        cut,
        ctx,
        slots: SLOTS,
        shows: |tape| commits(tape) == 4,
        acts: vec![
            Act::Open(4),
            Act::Open(5),
            // A new version takes the place of a file.
            join(vec![
                write(4, 0, 0x77, 4),
                Act::Name(Op::Link(4, 2, n("keep"))),
                rename((1, "a"), (1, "b")),
            ]),
            join(vec![
                create(2, "x"),
                Act::Name(Op::Mkdir(2, n("y"))),
                rename((2, "x"), (1, "x")),
                Act::Name(Op::Rmdir(2, n("y"))),
            ]),
            join(vec![
                Act::File(5, FileOp::Truncate(BLOCK)),
                write(4, 9, 0x78, 2),
                Act::File(4, FileOp::Punch(0, 2 * BLOCK)),
                Act::Name(Op::Unlink(1, n("b"))),
            ]),
            Act::Close(5),
            Act::Reclaim,
        ],
    }]
}

pub fn cases(mode: Mode) -> Vec<Case> {
    let mut all = names(mode);
    all.extend(files(mode));
    all.extend(trees(mode));
    all.extend(joins(mode));
    // Seeds follow the order, so new cases go behind the old ones.
    all.extend(symlinks(mode));
    all.extend(attributes(mode));
    all
}

/// The whole matrix takes minutes. The core job runs a part of it.
#[derive(Clone, Copy, Debug)]
pub struct Depth {
    pub reach: Reach,
    /// One of so many images also goes on.
    pub every: u64,
    /// One of so many kernel crashes is followed by a power loss in its recovery.
    pub again: u64,
}

pub const SHORT: Depth = Depth {
    reach: Reach {
        limit: 32,
        random: 4,
        tears: false,
        masks: 4,
    },
    every: 200,
    again: 60,
};

pub const LONG: Depth = Depth {
    reach: Reach {
        limit: 256,
        random: 32,
        tears: true,
        masks: 16,
    },
    every: 40,
    again: 8,
};

fn add(a: &mut Coverage, b: &Coverage) {
    a.barriers += b.barriers;
    a.exhaustive += b.exhaustive;
    a.whole += b.whole;
    a.torn += b.torn;
    a.sampled += b.sampled;
}

/// Power loss at every barrier of a session. Returns some images for the next round.
pub fn power_loss(
    tape: &Tape,
    reach: &Reach,
    every: u64,
    rng: &mut Rng,
    judged: &mut Judged,
) -> (Coverage, BTreeMap<Signs, Cut>) {
    let mut left = BTreeMap::new();
    let mut seen = vec![0; tape.points.len()];
    let seed = rng.next() | 1;
    let coverage = survivors_in(&tape.history, 0, reach, seed, |survivor| {
        let point = &tape.points[survivor.expect];
        let (after, signs) = judge::check(&survivor.image, &tape.ctx, tape.mode, point);
        judged.images += 1;
        seen[survivor.expect] += 1;
        if seen[survivor.expect] == 2 || rng.below(every) == 0 {
            judge::goes_on(&after, &tape.ctx, tape.mode, point);
            judged.continued += 1;
        }
        // One for each kind of work that a recovery can have.
        let cut = Cut::rest(survivor.image, point.clone());
        left.entry(signs).or_insert(cut);
    });
    (coverage, left)
}

pub fn crash(case: &Case, mode: Mode, depth: &Depth, seed: u64) {
    let mut rng = Rng(seed);
    let mut acts = case.acts.clone();
    acts.push(Act::Checkpoint);
    let tape = session(&case.cut, &case.ctx, mode, case.slots, &acts);
    judge::guard(&tape);
    judge::clean(
        &tape.history.finished,
        &case.ctx,
        tape.points.last().unwrap(),
    );
    let mut judged = Judged::default();
    assert!((case.shows)(&tape), "{} does not do it", case.what);
    let (mut total, left) = power_loss(&tape, &depth.reach, depth.every, &mut rng, &mut judged);

    // Power goes again in the recoveries behind that: replays, discards, repairs.
    let small = Reach {
        limit: depth.reach.limit.min(64),
        ..SHORT.reach
    };
    let mut works = left.len();
    for cut in left.values() {
        let next = session(cut, &case.ctx, mode, case.slots, &[]);
        judge::clean(&next.history.finished, &case.ctx, &cut.old);
        let (c, _) = power_loss(&next, &small, depth.every, &mut rng, &mut judged);
        add(&mut total, &c);
    }
    works -= left.keys().filter(|s| **s == Signs::default()).count();
    let any = |f: fn(&Signs) -> bool| left.keys().any(f);
    assert!(
        works >= 3,
        "a kind of recovery is missing: {:?}",
        left.keys()
    );
    assert!(any(|s| s.lone) && any(|s| s.discarded) && any(|s| s.replayed));

    // The system stops at each event and the device keeps its cache.
    let (mut kernel, mut twice) = (0, 0);
    for at in 0..=tape.history.log.len() {
        let changed = at.checked_sub(1).map(|i| &tape.history.log[i]);
        if matches!(changed, Some(crate::rig::Event::Read)) {
            continue;
        }
        let cut = tape.halt(at);
        let next = session(&cut, &case.ctx, mode, case.slots, &[]);
        judge::clean(&next.history.finished, &case.ctx, cut.found());
        kernel += 1;
        // Power goes in that recovery.
        if rng.below(depth.again) == 0 {
            let (c, _) = power_loss(&next, &small, depth.every, &mut rng, &mut judged);
            add(&mut total, &c);
            twice += 1;
        }
    }
    let commits = tape.history.steps.iter();
    let commits = commits.filter(|s| matches!(s.0, Kind::Commit(_))).count();
    println!(
        "CRASH,{},{mode:?},seed={seed:#x},commits={commits},barriers={},every subset={},\
         subsets={},torn={},random={},recoveries cut again={},kernel crashes={kernel},\
         then power loss={twice},\
         continued={}",
        case.what,
        total.barriers,
        total.exhaustive,
        total.whole,
        total.torn,
        total.sampled,
        left.len(),
        judged.continued
    );
}

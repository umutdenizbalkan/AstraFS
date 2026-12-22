// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The source of a failed check in a plan's view. Damage that the committed
//! state shows by itself stops the group, whatever the plan has edited. A
//! mistake that only the plan has made leaves the group usable.
//!
//! The group has a two-level inode tree and, for inode 77, a two-level
//! mapping tree that the inode names. Both are fixture images. Plans, walks,
//! commits and checkpoints are real.

use crate::{
    desk::{Sheets, Writer, data, move_root, session, volume},
    grove::{Kind, OWNER, leaf, node, owner, seal},
    rig::{Heap, mutations},
};
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        Context, Field, Problem,
        alloc::{Allocator, Need, Plan, PlanError, Purpose},
        anchor::Anchor,
        envelope::{Envelope, Expect, Generation, Magic, MagicRule, Owner, Position},
        inode::{InodeLeaf, InodeRecord, mode},
        journal::writer::{Clean, CommitOrder, Transaction, WriteError},
        mkfs::Integrity,
        tree::{
            BlockClaim, Cursor, Extents, FileMap, Inodes, TreeError, extent_root, inode_root,
            lookup,
        },
        view::{View, ViewError},
    },
};
use astrafs_simulator::{Edge, Fault, Image, SimError, Simulator};

type Failure = PlanError<SimError>;
type Failed = (Option<u64>, Field, Problem);

/// The inode tree: a node over a leaf with inode 1 and one with 77.
const TOP: u64 = 550;
const LOW: u64 = 551;
const HIGH: u64 = 552;
/// The mapping tree of inode 77.
const NODE: u64 = 560;
const FIRST: u64 = 561;
const SECOND: u64 = 562;

/// An inode leaf with any records.
fn inodes(ctx: &Context, address: u64, generation: u64, records: &[InodeRecord]) -> Block {
    let envelope = Envelope {
        magic: Magic::Inode,
        address,
        volume_id: ctx.volume_id,
        group: ctx.group.id(),
        level: 0,
        count: 0,
        owner: 0,
        generation,
        owner_generation: 0,
    };
    let expect = Expect {
        magic: MagicRule::Exactly(Magic::Inode, 0),
        address,
        owner: Owner::Group,
        generation: Generation::Exactly(generation),
        position: Position::NonRoot,
    };
    let mut out = [0; 4096];
    InodeLeaf::encode(&envelope, records, &expect, ctx, &mut out).unwrap();
    out
}

fn put64(block: &mut Block, at: usize, value: u64) {
    block[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

/// A volume whose homes hold both trees. The mapping leaves end with the
/// extents of `left` and start with those of `right`.
fn planted(left: &[u64], right: &[u64]) -> (Image, Context) {
    let (image, ctx) = volume(1_200, Integrity::Off);
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, _| {
        let n = writer.next_sequence().unwrap();
        let mut page = [0; 4096];
        let mut view = View::new(sim, writer);
        let old = view.anchor(&mut page).unwrap();
        let found = lookup(&mut view, &inode_root(&old), 1, &mut page).unwrap();
        let first = found.item.unwrap();
        let anchor = Anchor {
            inode_root: TOP,
            inode_root_level: 1,
            next_inode: OWNER.0 + 1,
            inodes: 2,
            ..old
        };
        anchor.encode(n, &ctx, &mut page).unwrap();
        let images = [
            (ctx.group.start(), page),
            (
                TOP,
                node::<Inodes>(&ctx, TOP, 1, n, &[(1, LOW), (50, HIGH)]),
            ),
            (LOW, inodes(&ctx, LOW, n, &[first])),
            (
                HIGH,
                inodes(&ctx, HIGH, n, &[owner(mode::S_IFREG, NODE, 1)]),
            ),
            (
                NODE,
                node::<Extents>(&ctx, NODE, 1, n, &[(0, FIRST), (20, SECOND)]),
            ),
            (FIRST, leaf::<Extents>(&ctx, FIRST, n, left)),
            (SECOND, leaf::<Extents>(&ctx, SECOND, n, right)),
        ];
        let images: Vec<_> = images.iter().map(|(h, b)| (*h, b)).collect();
        let transaction = Transaction {
            images: &images,
            data: &[],
            freed: &[],
            order: CommitOrder::TwoFlush,
        };
        writer.commit(sim, &transaction).unwrap();
        writer.checkpoint(sim, Clean::Never).unwrap();
    })
    .unwrap();
    (sim.into_durable(), ctx)
}

fn failure(e: TreeError<SimError>) -> Failed {
    match e {
        TreeError::View(ViewError::Structure(e)) => (e.address, e.field, e.problem),
        e => panic!("{e:?}"),
    }
}

/// Inode `key` through the view's own anchor.
fn find(view: &mut View<'_, Simulator>, key: u64) -> Result<Option<InodeRecord>, Failed> {
    let mut page = [0; 4096];
    let anchor = view.anchor(&mut page).unwrap();
    let found = lookup(view, &inode_root(&anchor), key, &mut page);
    found.map(|f| f.item).map_err(failure)
}

/// All extents of inode 77, from the anchor on.
fn scan(view: &mut View<'_, Simulator>) -> Result<Vec<u64>, Failed> {
    let record = find(view, OWNER.0)?.unwrap();
    let FileMap::Tree(root) = extent_root(&record).unwrap() else {
        panic!("no tree")
    };
    let mut pages = [[0; 4096]; 2];
    let mut cursor = Cursor::seek(view, &root, 0, &mut pages).unwrap();
    let mut keys = Vec::new();
    let walked = cursor.take(view, 99, |i| keys.push(Extents::raw(&i)));
    walked.map(|_| keys).map_err(failure)
}

/// The claim of the block at `depth` on the way to `key`.
fn claim<K: Kind>(
    sim: &mut Simulator,
    writer: &Writer<'_>,
    root: u64,
    key: u64,
    depth: usize,
) -> BlockClaim {
    let mut page = [0; 4096];
    let root = K::root(root, 1);
    let found = lookup(&mut View::new(sim, writer), &root, key, &mut page).unwrap();
    *found.path().nth(depth).unwrap()
}

/// What a plan can edit without touching what the tests compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unrelated {
    Bitmap,
    Anchor,
    /// The leaf of inode 1.
    OtherLeaf,
    /// The leaf that names the mapping tree, but not its root.
    SameLeaf,
    All,
}

const UNRELATED: [Unrelated; 5] = [
    Unrelated::Bitmap,
    Unrelated::Anchor,
    Unrelated::OtherLeaf,
    Unrelated::SameLeaf,
    Unrelated::All,
];

fn edit(
    sim: &mut Simulator,
    writer: &Writer<'_>,
    ledger: &mut Allocator<'_>,
    ctx: &Context,
    plan: &mut Plan<'_, Heap>,
    what: Unrelated,
) {
    let all = what == Unrelated::All;
    let n = plan.sequence();
    let touch = |sim: &mut Simulator, key| {
        let record = find(&mut View::new(sim, writer), key).unwrap().unwrap();
        InodeRecord {
            change: record.change + 1,
            ..record
        }
    };
    if all || what == Unrelated::Bitmap {
        ledger
            .allocate(sim, writer, plan, &data(1_000, 1, 1))
            .unwrap();
    }
    if all || what == Unrelated::OtherLeaf {
        let block = inodes(ctx, LOW, n, &[touch(sim, 1)]);
        let low = claim::<Inodes>(sim, writer, TOP, 1, 1);
        let put: Result<(), Failure> = ledger.put(writer, plan, &low, &block);
        put.unwrap();
    }
    if all || what == Unrelated::SameLeaf {
        let block = inodes(ctx, HIGH, n, &[touch(sim, OWNER.0)]);
        let high = claim::<Inodes>(sim, writer, TOP, 60, 1);
        let put: Result<(), Failure> = ledger.put(writer, plan, &high, &block);
        put.unwrap();
    }
    if all || what == Unrelated::Anchor {
        let anchor = Anchor {
            next_inode: 200,
            ..*plan.anchor()
        };
        let set: Result<(), Failure> = ledger.set_anchor(writer, plan, &anchor);
        set.unwrap();
    }
}

fn need() -> Need {
    Need::images(8).with(Purpose::Ordinary, 4)
}

/// Nothing is written any more.
fn stopped(sim: &mut Simulator, writer: &mut Writer<'_>, ledger: &mut Allocator<'_>) {
    assert!(writer.is_stopped());
    let from = sim.trace().len();
    let mut sheets = Sheets::new(8, 1);
    let begun = ledger.begin(sim, writer, sheets.storage(), &need());
    assert_eq!(begun.err(), Some(PlanError::View(ViewError::Stopped)));
    let empty = Transaction {
        images: &[],
        data: &[],
        freed: &[],
        order: CommitOrder::TwoFlush,
    };
    assert_eq!(writer.commit(sim, &empty), Err(WriteError::Stopped));
    assert_eq!(
        writer.checkpoint(sim, Clean::Never),
        Err(WriteError::Stopped)
    );
    assert_eq!(mutations(&sim.trace()[from..]), 0);
}

/// A fresh transaction and a checkpoint succeed, and the trees are whole.
fn usable(
    sim: &mut Simulator,
    writer: &mut Writer<'_>,
    ledger: &mut Allocator<'_>,
    ctx: &Context,
    keys: &[u64],
) {
    assert!(!writer.is_stopped());
    let mut sheets = Sheets::new(8, 1);
    let mut plan = ledger
        .begin(sim, writer, sheets.storage(), &need())
        .unwrap();
    edit(sim, writer, ledger, ctx, &mut plan, Unrelated::All);
    ledger
        .commit(sim, writer, &mut plan, &[], CommitOrder::TwoFlush)
        .unwrap();
    writer.checkpoint(sim, Clean::Never).unwrap();
    assert_eq!(scan(&mut View::new(sim, writer)), Ok(keys.to_vec()));
    assert!(find(&mut View::new(sim, writer), 1).unwrap().is_some());
}

/// Damage at home: N3, which only C4 finds, a plain checksum error, and a
/// block that is sealed but wrong. Every unrelated edit leaves it damage.
#[test]
fn committed_damage_stops_the_group_whatever_a_plan_edits() {
    let (image, ctx) = planted(&[10, 17], &[20, 40]);
    // N3 as in core/tests/format2/fixtures.rs: C3 masks the record's CRC.
    let n3 = |b: &mut Block| b[316] ^= 1;
    let c2 = |b: &mut Block| b[100] ^= 1;
    let order = |b: &mut Block| {
        put64(b, 80, 0);
        seal(b);
    };
    let level = |b: &mut Block| {
        b[36] = 2;
        seal(b);
    };
    type Damage<'a> = (u64, &'a dyn Fn(&mut Block), Field);
    let cases: [Damage<'_>; 6] = [
        (LOW, &n3, Field::RecordChecksum),
        (HIGH, &n3, Field::RecordChecksum),
        (FIRST, &c2, Field::Checksum),
        (TOP, &order, Field::Key),
        // These fit nowhere below their committed parents.
        (NODE, &level, Field::Level),
        (
            FIRST,
            &|b| *b = leaf::<Extents>(&ctx, FIRST, 2, &[30, 40]),
            Field::Key,
        ),
    ];
    for (home, damage, field) in cases {
        for what in UNRELATED {
            let mut sim = Simulator::reopen(image.clone());
            session(&mut sim, &ctx, |sim, writer, ledger| {
                let mut sheets = Sheets::new(8, 1);
                let mut plan = ledger
                    .begin(sim, writer, sheets.storage(), &need())
                    .unwrap();
                edit(sim, writer, ledger, &ctx, &mut plan, what);
                let staged = match what {
                    Unrelated::OtherLeaf => home == LOW,
                    Unrelated::SameLeaf => home == HIGH,
                    Unrelated::All => home == LOW || home == HIGH,
                    _ => false,
                };
                let mut page = [0; 4096];
                sim.read(home, &mut page).unwrap();
                damage(&mut page);
                sim.write(home, &page).unwrap();
                let mut view = plan.view(sim, writer).unwrap();
                let found = find(&mut view, 1).and_then(|_| scan(&mut view));
                if staged {
                    // The plan has its own, sound version of this block. Its
                    // view has not met the damage.
                    assert!(found.is_ok());
                    assert!(!writer.is_stopped());
                    ledger.abort(plan);
                    return;
                }
                let (address, seen, _) = found.unwrap_err();
                assert_eq!((address, seen), (Some(home), field), "{what:?}");
                ledger.abort(plan);
                stopped(sim, writer, ledger);
            })
            .unwrap();
        }
    }
}

/// The plan has widened a damaged block's interval on both sides, so that its
/// ends lead to sound neighbors in the committed tree.
#[test]
fn a_wider_interval_does_not_hide_damage() {
    let (image, ctx) = planted(&[10, 17], &[20, 40]);
    let third = 563;
    for edited in [false, true] {
        let mut sim = Simulator::reopen(image.clone());
        session(&mut sim, &ctx, |sim, writer, ledger| {
            // Three leaves, of which the middle one will be damaged.
            let n = writer.next_sequence().unwrap();
            let parent = [(0, FIRST), (20, SECOND), (50, third)];
            let parent = node::<Extents>(&ctx, NODE, 1, n, &parent);
            let last = leaf::<Extents>(&ctx, third, n, &[60]);
            let transaction = Transaction {
                images: &[(NODE, &parent), (third, &last)],
                data: &[],
                freed: &[],
                order: CommitOrder::TwoFlush,
            };
            writer.commit(sim, &transaction).unwrap();
            writer.checkpoint(sim, Clean::Never).unwrap();
            let mut sheets = Sheets::new(8, 1);
            let mut plan = ledger
                .begin(sim, writer, sheets.storage(), &need())
                .unwrap();
            if edited {
                let old = claim::<Extents>(sim, writer, NODE, 10, 0);
                let block =
                    node::<Extents>(&ctx, NODE, 1, plan.sequence(), &[(0, SECOND), (100, third)]);
                let put: Result<(), Failure> = ledger.put(writer, &mut plan, &old, &block);
                put.unwrap();
            }
            let mut page = [0; 4096];
            sim.read(SECOND, &mut page).unwrap();
            page[2_000] ^= 1;
            sim.write(SECOND, &page).unwrap();
            let found = scan(&mut plan.view(sim, writer).unwrap()).unwrap_err();
            assert_eq!((found.0, found.1), (Some(SECOND), Field::Checksum));
            ledger.abort(plan);
            stopped(sim, writer, ledger);
        })
        .unwrap();
    }
}

/// Two committed extents overlap, and the plan has edited anything else:
/// the anchor, an inode leaf, the parent, or a part of a leaf with one of
/// both extents.
#[test]
fn committed_overlaps_are_found_behind_unrelated_edits() {
    let (image, ctx) = planted(&[10, 18], &[20, 40]);
    let overlap = Problem::Overlap {
        previous_end: 21,
        start: 20,
    };
    let want = Err((Some(SECOND), Field::Key, overlap));
    for case in 0..UNRELATED.len() + 3 {
        let mut sim = Simulator::reopen(image.clone());
        session(&mut sim, &ctx, |sim, writer, ledger| {
            let mut sheets = Sheets::new(8, 1);
            let mut plan = ledger
                .begin(sim, writer, sheets.storage(), &need())
                .unwrap();
            let n = plan.sequence();
            if let Some(what) = UNRELATED.get(case) {
                edit(sim, writer, ledger, &ctx, &mut plan, *what);
            } else {
                let (key, depth, block) = match case - UNRELATED.len() {
                    0 => (10, 1, leaf::<Extents>(&ctx, FIRST, n, &[2, 10, 18])),
                    1 => (40, 1, leaf::<Extents>(&ctx, SECOND, n, &[20, 50])),
                    _ => {
                        let entries = [(1, FIRST), (19, SECOND)];
                        (10, 0, node::<Extents>(&ctx, NODE, 1, n, &entries))
                    }
                };
                let old = claim::<Extents>(sim, writer, NODE, key, depth);
                let put: Result<(), Failure> = ledger.put(writer, &mut plan, &old, &block);
                put.unwrap();
            }
            let found = scan(&mut plan.view(sim, writer).unwrap());
            assert_eq!(found, want, "case {case}");
            ledger.abort(plan);
            stopped(sim, writer, ledger);
        })
        .unwrap();
    }
}

/// Only the right leaf is staged, below a committed parent. The committed left
/// extent reaches past the separator, which is no error by itself.
#[test]
fn an_overlap_from_the_right_leaf_alone_stays_with_the_plan() {
    let (image, ctx) = planted(&[10, 18], &[40]);
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        let committed = Ok(vec![10, 18, 40]);
        assert_eq!(scan(&mut View::new(sim, writer)), committed);
        let mut sheets = Sheets::new(8, 1);
        let mut plan = ledger
            .begin(sim, writer, sheets.storage(), &need())
            .unwrap();
        let old = claim::<Extents>(sim, writer, NODE, 40, 1);
        let block = leaf::<Extents>(&ctx, SECOND, plan.sequence(), &[20, 40]);
        let put: Result<(), Failure> = ledger.put(writer, &mut plan, &old, &block);
        put.unwrap();
        let found = scan(&mut plan.view(sim, writer).unwrap()).unwrap_err();
        assert_eq!(found.0, Some(SECOND));
        assert!(matches!(found.2, Problem::Overlap { .. }));
        assert!(!writer.is_stopped());
        ledger.abort(plan);
        assert_eq!(scan(&mut View::new(sim, writer)), committed);
        usable(sim, writer, ledger, &ctx, &[10, 18, 40]);
    })
    .unwrap();
}

/// A plan's mistakes about sound committed blocks: a wrong level from the
/// anchor or from a parent, which selects the other checksum coverage, a
/// link to a block of no tree, to another tree and to the wrong leaf, and
/// an inode that names the wrong root.
#[test]
fn staged_mistakes_leave_the_group_usable() {
    let (image, ctx) = planted(&[10, 17], &[20, 40]);
    type Stage<'a> = &'a dyn Fn(u64) -> Vec<(u64, u64, usize, Block)>;
    let top = |level, n, entries: &[(u64, u64)]| {
        vec![(TOP, 1, 0, node::<Inodes>(&ctx, TOP, level, n, entries))]
    };
    let file = |n, root, level| {
        let record = owner(mode::S_IFREG, root, level);
        vec![(TOP, 60, 1, inodes(&ctx, HIGH, n, &[record]))]
    };
    let mapped =
        |n, entries: &[(u64, u64)]| vec![(NODE, 10, 0, node::<Extents>(&ctx, NODE, 1, n, entries))];
    // Name, staged blocks, the root's level and address in the anchor, the
    // failing block and field, and whether the other coverage matches.
    type Case<'a> = (&'a str, Stage<'a>, (u64, u8), (u64, Field), bool);
    let leaf_as_node = |n| top(2, n, &[(1, LOW), (50, HIGH)]);
    let nothing = |_| Vec::new();
    let free = |n| top(1, n, &[(1, LOW), (50, 1_100)]);
    let foreign = |n| top(1, n, &[(1, LOW), (50, FIRST)]);
    let swapped = |n| top(1, n, &[(1, HIGH), (50, LOW)]);
    let narrow = |n| mapped(n, &[(0, FIRST), (15, SECOND)]);
    let twice = |n| mapped(n, &[(0, FIRST), (20, FIRST)]);
    let level = |n| file(n, NODE, 0);
    let deeper = |n| file(n, FIRST, 1);
    let other = |n| file(n, LOW, 0);
    let cases: [Case<'_>; 11] = [
        (
            "level by parent",
            &leaf_as_node,
            (TOP, 2),
            (LOW, Field::Checksum),
            true,
        ),
        (
            "level by anchor",
            &nothing,
            (LOW, 1),
            (LOW, Field::Checksum),
            true,
        ),
        (
            "level of a node",
            &nothing,
            (TOP, 0),
            (TOP, Field::Level),
            false,
        ),
        (
            "free block",
            &free,
            (TOP, 1),
            (1_100, Field::Checksum),
            false,
        ),
        (
            "foreign tree",
            &foreign,
            (TOP, 1),
            (FIRST, Field::Magic),
            false,
        ),
        ("wrong leaf", &swapped, (TOP, 1), (HIGH, Field::Key), false),
        (
            "moved separator",
            &narrow,
            (TOP, 1),
            (FIRST, Field::Key),
            false,
        ),
        (
            "repeated child",
            &twice,
            (TOP, 1),
            (FIRST, Field::Key),
            false,
        ),
        (
            "file root level",
            &level,
            (TOP, 1),
            (NODE, Field::Level),
            false,
        ),
        (
            "leaf as file root",
            &deeper,
            (TOP, 1),
            (FIRST, Field::Level),
            false,
        ),
        (
            "file root elsewhere",
            &other,
            (TOP, 1),
            (LOW, Field::Checksum),
            true,
        ),
    ];
    for (name, stage, (root, height), want, coverage) in cases {
        let mut sim = Simulator::reopen(image.clone());
        session(&mut sim, &ctx, |sim, writer, ledger| {
            let mut sheets = Sheets::new(8, 1);
            let mut plan = ledger
                .begin(sim, writer, sheets.storage(), &need())
                .unwrap();
            for (tree, key, depth, block) in stage(plan.sequence()) {
                let old = if tree == TOP {
                    claim::<Inodes>(sim, writer, tree, key, depth)
                } else {
                    claim::<Extents>(sim, writer, tree, key, depth)
                };
                let put: Result<(), Failure> = ledger.put(writer, &mut plan, &old, &block);
                put.unwrap();
            }
            let anchor = Anchor {
                inode_root: root,
                inode_root_level: height,
                ..*plan.anchor()
            };
            let set: Result<(), Failure> = ledger.set_anchor(writer, &mut plan, &anchor);
            set.unwrap();
            let mut view = plan.view(sim, writer).unwrap();
            let found = find(&mut view, 1).and_then(|_| scan(&mut view));
            let (address, field, problem) = found.expect_err(name);
            println!(
                "LOCAL,{name},{address:?},{field:?},{problem:?},{:?}",
                view.counts
            );
            assert_eq!((address, field), (Some(want.0), want.1), "{name}");
            if coverage {
                assert!(matches!(problem, Problem::OtherCoverage { .. }), "{name}");
            }
            ledger.abort(plan);
            usable(sim, writer, ledger, &ctx, &[10, 17, 20, 40]);
        })
        .unwrap();
    }
}

/// A one-leaf group from mkfs alone: the anchor gives a wrong level, or an
/// unrelated change goes with N3 in the root leaf.
#[test]
fn the_root_leaf_of_a_fresh_group() {
    let (image, ctx) = volume(581, Integrity::Off);
    for damaged in [false, true] {
        let mut sim = Simulator::reopen(image.clone());
        session(&mut sim, &ctx, |sim, writer, ledger| {
            let mut sheets = Sheets::new(2, 0);
            let need = Need::images(2);
            let mut plan = ledger.begin(sim, writer, sheets.storage(), &need).unwrap();
            let anchor = Anchor {
                inode_root_level: u8::from(!damaged),
                next_inode: 3,
                ..*plan.anchor()
            };
            let set: Result<(), Failure> = ledger.set_anchor(writer, &mut plan, &anchor);
            set.unwrap();
            if damaged {
                let mut page = [0; 4096];
                sim.read(517, &mut page).unwrap();
                page[316] ^= 1;
                sim.write(517, &page).unwrap();
            }
            let error = find(&mut plan.view(sim, writer).unwrap(), 1).unwrap_err();
            ledger.abort(plan);
            if damaged {
                assert_eq!((error.0, error.1), (Some(517), Field::RecordChecksum));
                stopped(sim, writer, ledger);
            } else {
                assert!(matches!(error.2, Problem::OtherCoverage { .. }));
                move_root(sim, writer, ledger, 530).unwrap();
                writer.checkpoint(sim, Clean::Never).unwrap();
            }
        })
        .unwrap();
    }
}

/// A read that fails while the source is looked for decides nothing. The
/// same cursor, or a repeated lookup, answers afterwards.
#[test]
fn a_failed_read_leaves_the_source_open() {
    let (image, ctx) = planted(&[10, 18], &[20, 40]);
    // All reads after the walk itself, until none is left.
    for skip in 0..99 {
        let mut sim = Simulator::reopen(image.clone());
        let (_, more) = session(&mut sim, &ctx, |sim, writer, ledger| {
            let mut sheets = Sheets::new(8, 1);
            let mut plan = ledger
                .begin(sim, writer, sheets.storage(), &need())
                .unwrap();
            edit(sim, writer, ledger, &ctx, &mut plan, Unrelated::All);
            let n = plan.sequence();
            let old = claim::<Extents>(sim, writer, NODE, 10, 1);
            let block = leaf::<Extents>(&ctx, FIRST, n, &[2, 10, 18]);
            let put: Result<(), Failure> = ledger.put(writer, &mut plan, &old, &block);
            put.unwrap();
            let mut view = plan.view(sim, writer).unwrap();
            let mut pages = [[0; 4096]; 2];
            let root = Extents::root(NODE, 1);
            let mut cursor = Cursor::seek(&view, &root, 0, &mut pages).unwrap();
            assert_eq!(cursor.take(&mut view, 3, |_| ()), Ok(3));
            // One more tree block, then the search for the source.
            let from = sim.trace().len();
            sim.inject_at(from + 1 + skip, Fault::Io(Edge::Before))
                .unwrap();
            let mut view = plan.view(sim, writer).unwrap();
            let first = cursor.next(&mut view).map(|_| ()).unwrap_err();
            let failed = matches!(first, TreeError::View(ViewError::Read { .. }));
            let reads = view.counts.reads;
            assert_eq!(writer.is_stopped(), !failed);
            if failed {
                let mut view = plan.view(sim, writer).unwrap();
                let again = cursor.next(&mut view).map(|_| ()).unwrap_err();
                assert_eq!(failure(again).1, Field::Key);
                assert!(cursor.extent(&ctx).is_none());
                assert!(writer.is_stopped());
            } else {
                println!("COST,source of an overlap,{} reads", reads - 1);
            }
            failed
        })
        .unwrap();
        if !more {
            assert!(skip > 4);
            return;
        }
    }
    panic!("the search for the source does not end");
}

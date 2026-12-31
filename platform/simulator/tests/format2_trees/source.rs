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
    grove::{Kind, OWNER, extent, leaf, mapping, node, owner, seal},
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
        mapping::Item,
        mkfs::Integrity,
        tree::{
            BlockClaim, Cursor, ExtentClaim, Extents, FileMap, Inodes, TreeError, extent_root,
            inode_root, lookup,
        },
        view::{View, ViewError},
    },
};
use astrafs_simulator::{Edge, Fault, Image, SimError, Simulator};

pub type Failure = PlanError<SimError>;
pub type Failed = (Option<u64>, Field, Problem);

/// The inode tree: a node over a leaf with inode 1 and one with 77.
pub const TOP: u64 = 550;
const LOW: u64 = 551;
pub const HIGH: u64 = 552;
/// The mapping tree of inode 77.
const NODE: u64 = 560;
const FIRST: u64 = 561;
const SECOND: u64 = 562;

/// An inode leaf with any records.
pub fn inodes(ctx: &Context, address: u64, generation: u64, records: &[InodeRecord]) -> Block {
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
pub fn planted(left: &[u64], right: &[u64]) -> (Image, Context) {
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

pub fn failure(e: TreeError<SimError>) -> Failed {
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
    let mut pages = [[0; 4096]; 3];
    let mut cursor = Cursor::seek(view, &root, 0, &mut pages).unwrap();
    let mut keys = Vec::new();
    let walked = cursor.take(view, 99, |i| keys.push(Extents::raw(&i)));
    walked.map(|_| keys).map_err(failure)
}

/// The claim of the block at `depth` on the way to `key`.
pub fn claim<K: Kind>(
    sim: &mut Simulator,
    writer: &Writer<'_>,
    root: u64,
    key: u64,
    depth: usize,
) -> BlockClaim {
    let mut page = [0; 4096];
    let root = K::root(root, 1);
    let found = lookup(&mut View::new(sim, writer), &root, key, &mut page).unwrap();
    found.path().nth(depth).unwrap().to_owned()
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

pub fn need() -> Need {
    Need::images(8).with(Purpose::Ordinary, 4)
}

/// Nothing is written any more.
pub fn stopped(sim: &mut Simulator, writer: &mut Writer<'_>, ledger: &mut Allocator<'_>) {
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
pub fn usable(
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

/// The same for a lookup, whose search for the source starts after the walk. Each of its reads
/// fails once: that blames nobody. The next lookup finds what one without a fault finds, for
/// damage behind a plan's sound edits and for a mistake of the plan alone.
#[test]
fn a_failed_read_decides_nothing_about_a_lookup() {
    let (image, ctx) = planted(&[10], &[20, 40]);
    // Reads of a run without a fault, of which the first ones belong to the walk.
    let mut reads = Vec::new();
    for (damaged, all) in [(true, false), (true, true), (false, false), (false, true)] {
        let mut last = 0;
        for fail in 0.. {
            let mut sim = Simulator::reopen(image.clone());
            let (_, more) = session(&mut sim, &ctx, |sim, writer, ledger| {
                let mut sheets = Sheets::new(8, 1);
                let mut plan = ledger
                    .begin(sim, writer, sheets.storage(), &need())
                    .unwrap();
                if all {
                    edit(sim, writer, ledger, &ctx, &mut plan, Unrelated::All);
                }
                let old = claim::<Extents>(sim, writer, NODE, 40, 0);
                let second = if damaged { 20 } else { 30 };
                let entries = [(0, FIRST), (second, SECOND)];
                let block = node::<Extents>(&ctx, NODE, 1, plan.sequence(), &entries);
                let put: Result<(), Failure> = ledger.put(writer, &mut plan, &old, &block);
                put.unwrap();
                let mut page = [0; 4096];
                if damaged {
                    sim.read(SECOND, &mut page).unwrap();
                    page[2_000] ^= 1;
                    sim.write(SECOND, &page).unwrap();
                }
                let root = Extents::root(NODE, 1);
                let from = sim.trace().len();
                sim.inject_at(from + fail, Fault::Io(Edge::Before)).unwrap();
                let mut view = plan.view(sim, writer).unwrap();
                let first = lookup(&mut view, &root, 40, &mut page).map(|_| ());
                last = view.counts.reads;
                let unread = matches!(first, Err(TreeError::View(ViewError::Read { .. })));
                let mut found = first;
                if unread {
                    assert!(!writer.is_stopped(), "{damaged}, {all}, read {fail}");
                    let mut view = plan.view(sim, writer).unwrap();
                    found = lookup(&mut view, &root, 40, &mut page).map(|_| ());
                }
                let (address, field, _) = failure(found.unwrap_err());
                let wrong = if damaged { Field::Checksum } else { Field::Key };
                assert_eq!((address, field), (Some(SECOND), wrong));
                assert_eq!(writer.is_stopped(), damaged, "{all}, read {fail}");
                unread
            })
            .unwrap();
            if !more {
                break;
            }
        }
        reads.push(last);
    }
    // One read of the walk, and the search.
    println!("READS,{reads:?}");
    assert!(reads.iter().all(|r| *r > 2));
}

/// Part of an extent, with the physical blocks that belong to it.
pub fn piece(key: u64, offset: u32, blocks: u32, ctx: &Context) -> Item {
    let whole = extent(key, ctx);
    Item {
        logical: whole.logical + u64::from(offset),
        physical: whole.physical + u64::from(offset),
        blocks,
        ..whole
    }
}

/// The claim of the last block on the way to `key` in a plan's own tree.
fn planned<K: Kind>(
    view: &mut View<'_, Simulator>,
    root: u64,
    key: u64,
    by_cursor: bool,
) -> BlockClaim {
    let root = K::root(root, 1);
    let mut pages = [[0; 4096]; 2];
    if by_cursor {
        let mut cursor = Cursor::seek(view, &root, key, &mut pages).unwrap();
        assert!(cursor.next(view).unwrap().is_some());
        return cursor.path().last().unwrap();
    }
    let found = lookup(view, &root, key, &mut pages[0]).unwrap();
    found.path().last().unwrap().to_owned()
}

/// The claim of the extent at or after `key` in a plan's own tree.
fn planned_extent(view: &mut View<'_, Simulator>, ctx: &Context, key: u64) -> ExtentClaim {
    let root = Extents::root(NODE, 1);
    let mut pages = [[0; 4096]; 2];
    let mut cursor = Cursor::seek(view, &root, key, &mut pages).unwrap();
    assert_eq!(Extents::raw(&cursor.next(view).unwrap().unwrap()), key);
    cursor.extent(ctx).unwrap()
}

/// The release found the block free and changed nothing.
pub fn refused(result: Result<(), Failure>, plan: &Plan<'_, Heap>) {
    assert!(
        matches!(
            result,
            Err(PlanError::View(ViewError::Structure(e))) if e.field == Field::Bits
        ),
        "{result:?}"
    );
    assert!(plan.released().is_empty());
}

/// The bitmap calls the fixture's tree blocks free. A staged parent has moved
/// the separator of a leaf that stays as it is, in either direction. The
/// committed tree still names the leaf, so that is damage.
#[test]
fn moved_separators_do_not_hide_committed_blocks() {
    let (image, ctx) = planted(&[10, 17], &[24, 40]);
    for by_cursor in [false, true] {
        for files in [false, true] {
            // Committed separators: 50 for the inodes, 20 for the extents.
            for low in if files { [18, 24] } else { [49, 77] } {
                let mut sim = Simulator::reopen(image.clone());
                session(&mut sim, &ctx, |sim, writer, ledger| {
                    let mut sheets = Sheets::new(8, 1);
                    let mut plan = ledger
                        .begin(sim, writer, sheets.storage(), &need())
                        .unwrap();
                    let n = plan.sequence();
                    let (old, parent) = if files {
                        let entries = [(0, FIRST), (low, SECOND)];
                        (
                            claim::<Extents>(sim, writer, NODE, 10, 0),
                            node::<Extents>(&ctx, NODE, 1, n, &entries),
                        )
                    } else {
                        let entries = [(1, LOW), (low, HIGH)];
                        (
                            claim::<Inodes>(sim, writer, TOP, 1, 0),
                            node::<Inodes>(&ctx, TOP, 1, n, &entries),
                        )
                    };
                    let put: Result<(), Failure> = ledger.put(writer, &mut plan, &old, &parent);
                    put.unwrap();
                    let mut view = plan.view(sim, writer).unwrap();
                    let (leaf, home) = if files {
                        (planned::<Extents>(&mut view, NODE, 24, by_cursor), SECOND)
                    } else {
                        (planned::<Inodes>(&mut view, TOP, 77, by_cursor), HIGH)
                    };
                    assert_eq!(leaf.address(), home);
                    refused(ledger.release_block(sim, writer, &mut plan, &leaf), &plan);
                    ledger.abort(plan);
                    stopped(sim, writer, ledger);
                })
                .unwrap();
            }
        }
    }
}

/// A plan links a leaf in a free block, which the committed tree does not
/// know. Only the plan is wrong, wherever the separator is.
#[test]
fn a_free_leaf_of_a_plan_stays_with_the_plan() {
    let (image, ctx) = planted(&[10, 17], &[20, 40]);
    for by_cursor in [false, true] {
        for low in [49, 60, 80] {
            let mut sim = Simulator::reopen(image.clone());
            session(&mut sim, &ctx, |sim, writer, ledger| {
                let record = InodeRecord {
                    number: 80,
                    ..find(&mut View::new(sim, writer), 1).unwrap().unwrap()
                };
                sim.write(1_100, &inodes(&ctx, 1_100, 2, &[record]))
                    .unwrap();
                let mut sheets = Sheets::new(8, 1);
                let mut plan = ledger
                    .begin(sim, writer, sheets.storage(), &need())
                    .unwrap();
                let old = claim::<Inodes>(sim, writer, TOP, 1, 0);
                let entries = [(1, LOW), (low, 1_100)];
                let parent = node::<Inodes>(&ctx, TOP, 1, plan.sequence(), &entries);
                let put: Result<(), Failure> = ledger.put(writer, &mut plan, &old, &parent);
                put.unwrap();
                let mut view = plan.view(sim, writer).unwrap();
                let leaf = planned::<Inodes>(&mut view, TOP, 80, by_cursor);
                assert_eq!(leaf.address(), 1_100);
                refused(ledger.release_block(sim, writer, &mut plan, &leaf), &plan);
                ledger.abort(plan);
                usable(sim, writer, ledger, &ctx, &[10, 17, 20, 40]);
            })
            .unwrap();
        }
    }
}

/// A plan has split, moved or lengthened extents of the committed tree, whose
/// blocks the bitmap calls free. The release is damage exactly if a committed
/// extent holds the first free block of the claim.
#[test]
fn split_extents_keep_their_committed_owner() {
    let (image, ctx) = planted(&[10, 18], &[40]);
    let p = |key, offset, blocks| piece(key, offset, blocks, &ctx);
    let split = [p(10, 0, 1), p(10, 1, 2), p(18, 0, 3)];
    let long = [p(10, 0, 5), p(18, 0, 3)];
    let own = [p(10, 0, 3), p(14, 0, 3), p(18, 0, 3)];
    // Leaves, separator, the claim's key, its part, and whose block it is.
    type Case<'a> = (&'a [Item], &'a [Item], u64, u64, (u32, u32), bool);
    let cases: [Case<'_>; 12] = [
        (&split, &[p(40, 0, 3)], 20, 10, (0, 1), true),
        (&split, &[p(40, 0, 3)], 20, 11, (0, 2), true),
        (&split, &[p(40, 0, 3)], 20, 11, (0, 1), true),
        (&split, &[p(40, 0, 3)], 20, 11, (1, 1), true),
        // The second half has gone to the next leaf.
        (
            &split[..1],
            &[p(10, 1, 2), p(18, 0, 3)],
            11,
            11,
            (1, 1),
            true,
        ),
        // The committed tree looks for 20 in the second leaf, and the extent
        // that covers it is the last one of the first leaf.
        (
            &[p(10, 0, 3), p(18, 0, 2)],
            &[p(18, 2, 1), p(40, 0, 3)],
            20,
            20,
            (0, 1),
            true,
        ),
        // Longer than at home: only the committed part is damage.
        (&long, &[p(40, 0, 3)], 20, 10, (0, 5), true),
        (&long, &[p(40, 0, 3)], 20, 10, (2, 1), true),
        (&long, &[p(40, 0, 3)], 20, 10, (3, 2), false),
        (&long, &[p(40, 0, 3)], 20, 10, (4, 1), false),
        // An extent of the plan alone, whole and in part.
        (&own, &[p(40, 0, 3)], 20, 14, (0, 3), false),
        (&own, &[p(40, 0, 3)], 20, 14, (2, 1), false),
    ];
    for (n, (left, right, low, key, (offset, blocks), committed)) in cases.iter().enumerate() {
        let mut sim = Simulator::reopen(image.clone());
        session(&mut sim, &ctx, |sim, writer, ledger| {
            let mut sheets = Sheets::new(8, 1);
            let mut plan = ledger
                .begin(sim, writer, sheets.storage(), &need())
                .unwrap();
            let g = plan.sequence();
            let old = [
                claim::<Extents>(sim, writer, NODE, 10, 0),
                claim::<Extents>(sim, writer, NODE, 10, 1),
                claim::<Extents>(sim, writer, NODE, 40, 1),
            ];
            let new = [
                node::<Extents>(&ctx, NODE, 1, g, &[(0, FIRST), (*low, SECOND)]),
                mapping(&ctx, FIRST, g, left),
                mapping(&ctx, SECOND, g, right),
            ];
            for (old, new) in old.iter().zip(&new) {
                let put: Result<(), Failure> = ledger.put(writer, &mut plan, old, new);
                put.unwrap();
            }
            let mut view = plan.view(sim, writer).unwrap();
            let whole = planned_extent(&mut view, &ctx, *key);
            // A part of a part is the same place.
            let part = whole.part(*offset, whole.blocks() - offset).unwrap();
            let part = part.part(0, *blocks).unwrap();
            let free = ledger.release_extent(sim, writer, &mut plan, &part);
            refused(free, &plan);
            assert_eq!(writer.is_stopped(), *committed, "case {n}");
            ledger.abort(plan);
            if *committed {
                stopped(sim, writer, ledger);
            } else {
                usable(sim, writer, ledger, &ctx, &[10, 18, 40]);
            }
        })
        .unwrap();
    }
}

/// Two committed extents overlap, and a plan has split or joined them.
/// Neither of its keys has to exist in the committed tree.
#[test]
fn split_extents_do_not_hide_a_committed_overlap() {
    let (image, ctx) = planted(&[10, 18], &[20, 40]);
    let p = |key, offset, blocks| piece(key, offset, blocks, &ctx);
    let first = [p(10, 0, 3), p(18, 0, 1), p(18, 1, 2)];
    let whole = [p(10, 0, 3), p(18, 0, 3)];
    // As if joined with a block before it.
    let earlier = Item {
        logical: 17,
        physical: extent(18, &ctx).physical - 1,
        blocks: 4,
        ..extent(18, &ctx)
    };
    let joined = [p(10, 0, 3), earlier];
    let cases: [(&[Item], &[Item]); 4] = [
        (&joined, &[p(20, 0, 3), p(40, 0, 3)]),
        (&first, &[p(20, 0, 3), p(40, 0, 3)]),
        (&whole, &[p(20, 0, 1), p(20, 1, 2), p(40, 0, 3)]),
        (&first, &[p(20, 0, 1), p(20, 1, 2), p(40, 0, 3)]),
    ];
    for (left, right) in cases {
        let mut sim = Simulator::reopen(image.clone());
        session(&mut sim, &ctx, |sim, writer, ledger| {
            let mut sheets = Sheets::new(8, 1);
            let mut plan = ledger
                .begin(sim, writer, sheets.storage(), &need())
                .unwrap();
            let g = plan.sequence();
            for (key, home, items) in [(10, FIRST, left), (40, SECOND, right)] {
                let old = claim::<Extents>(sim, writer, NODE, key, 1);
                let block = mapping(&ctx, home, g, items);
                let put: Result<(), Failure> = ledger.put(writer, &mut plan, &old, &block);
                put.unwrap();
            }
            let found = scan(&mut plan.view(sim, writer).unwrap()).unwrap_err();
            assert!(matches!(found.2, Problem::Overlap { .. }));
            ledger.abort(plan);
            stopped(sim, writer, ledger);
        })
        .unwrap();
    }
}

/// An extent of a plan that starts one block before a committed one, as after
/// a join. Its own first block is the plan's, the others are committed.
#[test]
fn joined_extents_are_judged_block_by_block() {
    let (image, ctx) = planted(&[10, 18], &[40]);
    let whole = extent(18, &ctx);
    let joined = Item {
        logical: 17,
        physical: whole.physical - 1,
        blocks: 4,
        ..whole
    };
    // The claim's part, whether the bitmap has the first block, and whether
    // the first free block is a committed one.
    for ((offset, blocks), marked, committed) in [
        ((0, 4), false, false),
        ((0, 1), false, false),
        ((1, 1), false, true),
        ((3, 1), false, true),
        ((0, 4), true, true),
    ] {
        let mut sim = Simulator::reopen(image.clone());
        if marked {
            let home = ctx.group.bitmap_start();
            let bit = (joined.physical - ctx.group.start()) as usize;
            let mut page = [0; 4096];
            sim.read(home, &mut page).unwrap();
            page[64 + bit / 8] |= 1 << (bit % 8);
            seal(&mut page);
            sim.write(home, &page).unwrap();
        }
        session(&mut sim, &ctx, |sim, writer, ledger| {
            let mut sheets = Sheets::new(8, 1);
            let mut plan = ledger
                .begin(sim, writer, sheets.storage(), &need())
                .unwrap();
            let old = claim::<Extents>(sim, writer, NODE, 10, 1);
            let block = mapping(
                &ctx,
                FIRST,
                plan.sequence(),
                &[piece(10, 0, 3, &ctx), joined],
            );
            let put: Result<(), Failure> = ledger.put(writer, &mut plan, &old, &block);
            put.unwrap();
            let claim = planned_extent(&mut plan.view(sim, writer).unwrap(), &ctx, 17);
            let part = claim.part(offset, blocks).unwrap();
            let free = ledger.release_extent(sim, writer, &mut plan, &part);
            refused(free, &plan);
            assert_eq!(writer.is_stopped(), committed, "{offset} {blocks} {marked}");
            ledger.abort(plan);
            if committed {
                stopped(sim, writer, ledger);
            } else {
                usable(sim, writer, ledger, &ctx, &[10, 18, 40]);
            }
        })
        .unwrap();
    }
}

/// A long committed extent overlaps two others. A plan has removed the nearer
/// one, and the overlap with the other stays damage.
#[test]
fn a_long_committed_overlap_is_found_past_a_removed_extent() {
    let (image, ctx) = planted(&[10], &[20]);
    let third = 563;
    let long = Item {
        blocks: 40,
        ..extent(10, &ctx)
    };
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        let n = writer.next_sequence().unwrap();
        let first = mapping(&ctx, FIRST, n, &[long]);
        let last = leaf::<Extents>(&ctx, third, n, &[40]);
        let entries = [(0, FIRST), (20, SECOND), (40, third)];
        let parent = node::<Extents>(&ctx, NODE, 1, n, &entries);
        let transaction = Transaction {
            images: &[(NODE, &parent), (FIRST, &first), (third, &last)],
            data: &[],
            freed: &[],
            order: CommitOrder::TwoFlush,
        };
        writer.commit(sim, &transaction).unwrap();
        let mut sheets = Sheets::new(8, 1);
        let mut plan = ledger
            .begin(sim, writer, sheets.storage(), &need())
            .unwrap();
        let old = claim::<Extents>(sim, writer, NODE, 10, 0);
        let entries = [(0, FIRST), (40, third)];
        let block = node::<Extents>(&ctx, NODE, 1, plan.sequence(), &entries);
        let put: Result<(), Failure> = ledger.put(writer, &mut plan, &old, &block);
        put.unwrap();
        let found = scan(&mut plan.view(sim, writer).unwrap()).unwrap_err();
        assert_eq!(found.0, Some(third));
        assert!(matches!(found.2, Problem::Overlap { .. }));
        ledger.abort(plan);
        stopped(sim, writer, ledger);
    })
    .unwrap();
}

/// A read that fails while a release looks for the owner decides nothing.
#[test]
fn a_failed_read_leaves_the_owner_open() {
    let (image, ctx) = planted(&[10, 18], &[40]);
    let p = |key, offset, blocks| piece(key, offset, blocks, &ctx);
    let left = [p(10, 0, 3), p(18, 0, 2)];
    let right = [p(18, 2, 1), p(40, 0, 3)];
    for extents in [false, true] {
        let mut ended = false;
        for skip in 0..40 {
            let mut sim = Simulator::reopen(image.clone());
            session(&mut sim, &ctx, |sim, writer, ledger| {
                let mut sheets = Sheets::new(8, 1);
                let mut plan = ledger
                    .begin(sim, writer, sheets.storage(), &need())
                    .unwrap();
                let g = plan.sequence();
                edit(sim, writer, ledger, &ctx, &mut plan, Unrelated::SameLeaf);
                let old = [
                    claim::<Extents>(sim, writer, NODE, 10, 0),
                    claim::<Extents>(sim, writer, NODE, 10, 1),
                    claim::<Extents>(sim, writer, NODE, 40, 1),
                ];
                let new = [
                    node::<Extents>(&ctx, NODE, 1, g, &[(0, FIRST), (19, SECOND)]),
                    mapping(&ctx, FIRST, g, &left),
                    mapping(&ctx, SECOND, g, &right),
                ];
                for (old, new) in old.iter().zip(&new).take(if extents { 3 } else { 1 }) {
                    let put: Result<(), Failure> = ledger.put(writer, &mut plan, old, new);
                    put.unwrap();
                }
                let mut view = plan.view(sim, writer).unwrap();
                let block = planned::<Extents>(&mut view, NODE, 40, true);
                let extent = extents.then(|| planned_extent(&mut view, &ctx, 20));
                let mut release = |sim: &mut Simulator, plan: &mut Plan<'_, Heap>| match &extent {
                    Some(claim) => ledger.release_extent(sim, writer, plan, claim),
                    None => ledger.release_block(sim, writer, plan, &block),
                };
                let from = sim.trace().len();
                sim.inject_at(from + skip, Fault::Io(Edge::Before)).unwrap();
                let first = release(sim, &mut plan);
                if matches!(first, Err(PlanError::View(ViewError::Read { .. }))) {
                    assert!(!writer.is_stopped() && plan.released().is_empty());
                    refused(release(sim, &mut plan), &plan);
                } else {
                    refused(first, &plan);
                    // The first read is the bitmap block.
                    let reads = sim.trace().len() - from - 1;
                    println!("COST,owner of a free block,extent {extents},{reads} reads");
                    assert_eq!(skip, reads + 1);
                    ended = true;
                }
                assert!(writer.is_stopped());
            })
            .unwrap();
            if ended {
                break;
            }
        }
        assert!(ended);
    }
}

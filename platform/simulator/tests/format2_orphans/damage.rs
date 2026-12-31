// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Records, inodes and blocks that contradict each other. Committed damage stops the
//! group before a write. A mistake in a plan ends only the call that meets it.

use crate::{
    bench::{PLAIN, step},
    grove::seal,
    lab::{Lab, lab, name_with, unlink},
    model::{BLOCK, FileOp},
    rig::{Heap, mutations, peek, reseal, store},
    world::{Op, State, recovered},
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        alloc::{Need, Plan, PlanError},
        error::{Error, Field, Structure},
        inode::record_crc,
        names::NameError,
        query::FileError,
        reclaim::{Reclaimed, orphans},
        tree::{Orphans, lookup, orphan_root},
        view::{Inspection, ViewError},
    },
};
use astrafs_simulator::{Image, SimError, Simulator};

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;
type Result<T> = core::result::Result<T, FileError<astrafs_simulator::SimError>>;

/// Inode 2 with a truncate that goes on, 3 without a name, 4 a file and 5 an empty
/// directory without a name. At rest.
fn base() -> (Image, Context, State) {
    let (image, ctx) = crate::lab::fragmented(PLAIN, 31, 8);
    let (state, image) = lab(&image, &ctx, PLAIN, |l| {
        l.b.learn(2);
        l.open(2);
        l.make("a");
        l.make("b");
        l.name(&Op::Mkdir(1, b"d".to_vec())).unwrap();
        l.open(3);
        l.run(3, &FileOp::Write(0, vec![3; 9_000]));
        l.try_open(5).unwrap();
        l.name(&unlink("a")).unwrap();
        l.name(&Op::Rmdir(1, b"d".to_vec())).unwrap();
        l.b.w.sheets = crate::desk::Sheets::new(250, 30);
        assert_eq!(l.chunk(2, &FileOp::Truncate(9 * BLOCK)), Ok(1));
        l.b.w.checkpoint();
        l.state()
    });
    assert_eq!(state.orphans.len(), 3);
    (image, ctx, state)
}

/// The number of the record in its leaf, and the leaf.
fn record(page: &mut Block, number: u64) -> &mut [u8] {
    let is_inode = page.starts_with(b"AFS2INOD");
    let stride = if is_inode { 256 } else { 32 };
    page[64..64 + 15 * stride]
        .chunks_mut(stride)
        .find(|r| r[..8] == number.to_le_bytes())
        .unwrap()
}

/// Change blocks so that each of them passes its own checks.
fn damage(image: &Image, homes: [u64; 2], change: impl Fn(&mut Block, &mut Block)) -> Image {
    let [mut orphans, mut inodes] = homes.map(|b| peek(image, b));
    change(&mut orphans, &mut inodes);
    for record in inodes[64..64 + 15 * 256].as_chunks_mut::<256>().0 {
        if record.iter().any(|b| *b != 0) {
            let crc = record_crc(record);
            record[252..].copy_from_slice(&crc.to_le_bytes());
        }
    }
    let mut blocks = vec![(homes[0], orphans), (homes[1], inodes)];
    blocks.iter_mut().for_each(|b| seal(&mut b.1));
    store(image, &blocks)
}

fn put(record: &mut [u8], at: usize, value: u64) {
    record[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn structure<T: core::fmt::Debug>(result: &Result<T>, what: &str) -> Error {
    match result {
        Err(FileError::Inode(NameError::View(ViewError::Structure(error)))) => *error,
        other => panic!("{what}: {other:?}"),
    }
}

type Change = fn(&mut Block, &mut Block);
type Use = fn(&mut L<'_, '_, '_, '_, '_, '_>) -> Result<()>;

fn only(l: &mut L<'_, '_, '_, '_, '_, '_>, number: u64) -> Result<()> {
    loop {
        let opens = &mut l.opens;
        let done =
            l.b.plan(|files, plan, _| files.reclaim_inode(plan, opens, number))?;
        if !matches!(done, Reclaimed::Part { .. }) {
            return Ok(());
        }
    }
}

const LEAF: Structure = Structure::OrphanLeaf;
const INODE: Structure = Structure::InodeRecord;

#[test]
#[allow(clippy::too_many_lines)]
fn committed_contradictions_stop_the_group() {
    let (image, ctx, state) = base();
    let homes = [state.orphan_root.0, state.inode_root.0];
    let cases: [(&str, Change, Use, Structure, Field); 16] = [
        (
            "a record without an inode",
            |o, _| put(record(o, 5), 0, 5_000_000),
            |l| only(l, 5_000_000),
            LEAF,
            Field::InodeNumber,
        ),
        (
            "a record whose inode is gone",
            |o, _| put(record(o, 5), 0, 6),
            |l| only(l, 6),
            LEAF,
            Field::InodeNumber,
        ),
        (
            "an inode without links or record",
            |_, i| record(i, 4)[20..24].fill(0),
            |l| Ok(l.try_open(4)?),
            INODE,
            Field::LinkCount,
        ),
        (
            "no name in the record, but links",
            |_, i| record(i, 3)[20] = 1,
            |l| only(l, 3),
            LEAF,
            Field::OrphanKind,
        ),
        (
            "a truncate of an inode without links",
            |o, _| {
                record(o, 3)[8] = 2;
                put(record(o, 3), 16, 9);
            },
            |l| only(l, 3),
            LEAF,
            Field::OrphanKind,
        ),
        (
            "both for an inode with links",
            |o, _| record(o, 2)[8] = 3,
            |l| only(l, 2),
            LEAF,
            Field::OrphanKind,
        ),
        (
            "a truncate of a directory",
            |o, _| {
                record(o, 5)[8] = 3;
                put(record(o, 5), 16, 9);
            },
            |l| only(l, 5),
            LEAF,
            Field::OrphanKind,
        ),
        (
            "a cursor inside the file",
            |o, _| put(record(o, 2), 16, 8),
            |l| only(l, 2),
            LEAF,
            Field::Cursor,
        ),
        (
            "a cursor behind blocks that wait",
            |o, _| {
                let r = record(o, 2);
                let cursor = u64::from_le_bytes(r[16..24].try_into().unwrap());
                put(r, 16, cursor + 40);
            },
            |l| only(l, 2),
            LEAF,
            Field::Cursor,
        ),
        (
            "the same, seen by a write",
            |o, _| {
                let r = record(o, 2);
                let cursor = u64::from_le_bytes(r[16..24].try_into().unwrap());
                put(r, 16, cursor + 40);
            },
            |l| {
                l.try_open(2)?;
                let (opens, handle) = (&mut l.opens, &l.handles[&2][0]);
                l.b.plan(|files, plan, _| {
                    let file = opens.file(handle).unwrap();
                    step(files, plan, file, &FileOp::Write(0, vec![1; 9]), 5)
                })
                .map(|_| ())
            },
            LEAF,
            Field::Cursor,
        ),
        (
            "a cursor past every file",
            |o, _| put(record(o, 2), 16, u64::MAX),
            |l| only(l, 2),
            LEAF,
            Field::Cursor,
        ),
        (
            "a cursor without a truncate",
            |o, _| put(record(o, 3), 16, 1),
            |l| only(l, 3),
            LEAF,
            Field::Cursor,
        ),
        (
            "an unknown kind",
            |o, _| record(o, 3)[8] = 4,
            |l| only(l, 3),
            LEAF,
            Field::OrphanKind,
        ),
        (
            "records out of order",
            |o, _| put(record(o, 2), 0, 4),
            |l| only(l, 3),
            LEAF,
            Field::Key,
        ),
        (
            "a block too many in the count",
            |_, i| {
                let r = record(i, 3);
                let blocks = u64::from_le_bytes(r[48..56].try_into().unwrap());
                put(r, 48, blocks + 1);
            },
            |l| only(l, 3),
            INODE,
            Field::Blocks,
        ),
        (
            "a block too few in the count",
            |_, i| {
                let r = record(i, 3);
                let blocks = u64::from_le_bytes(r[48..56].try_into().unwrap());
                put(r, 48, blocks - 1);
            },
            |l| only(l, 3),
            INODE,
            Field::Blocks,
        ),
    ];
    for (what, change, act, structure_of, field) in cases {
        let broken = damage(&image, homes, change);
        lab(&broken, &ctx, PLAIN, |l| {
            let writes = mutations(l.b.w.device.trace());
            let error = structure(&act(l), what);
            println!(
                "ORPHAN DAMAGE,{what},{:?} {:?}",
                error.structure, error.field
            );
            let found = (error.structure, error.field);
            assert_eq!(found, (structure_of, field), "{what}");
            assert!(l.b.w.writer.is_stopped(), "{what}");
            assert_eq!(mutations(l.b.w.device.trace()), writes, "{what}");
            let next = l.name(&Op::Create(1, b"later".to_vec()));
            let stopped = NameError::View(ViewError::Stopped);
            assert_eq!(next, Err(FileError::Inode(stopped)), "{what}");
        });
    }
    // The same calls without damage.
    let ((), end) = lab(&image, &ctx, PLAIN, |l| {
        for n in [2, 3, 5] {
            only(l, n).unwrap();
        }
        assert!(l.state().orphans.is_empty());
        // No record: nothing to do, and no reason to stop.
        only(l, 4).unwrap();
        let unknown = Err(FileError::Inode(NameError::NotFound));
        assert_eq!(only(l, 77), unknown);
    });
    recovered(&end, &ctx);
}

/// A block that the bitmap calls free is found before its second release: the leaf of
/// the orphan tree and a block of the file.
#[test]
fn a_free_block_in_use_stops_the_group() {
    let (image, ctx, state) = base();
    let cells = &state.files[&3].cells;
    let g = ctx.group;
    for (what, block) in [
        ("the orphan leaf", state.orphan_root.0),
        ("a file block", cells[&0].physical),
    ] {
        // Clear its bit and give the counters another one instead.
        let bitmap = g.bitmap_start();
        let mut page = peek(&image, bitmap);
        let bit = (block - g.start()) as usize;
        assert_ne!(page[64 + bit / 8] & 1 << (bit % 8), 0);
        page[64 + bit / 8] ^= 1 << (bit % 8);
        reseal(&mut page);
        let broken = store(&image, &[(bitmap, page)]);
        lab(&broken, &ctx, PLAIN, |l| {
            let result = if what == "a file block" {
                only(l, 3)
            } else {
                // The leaf goes with its last record.
                only(l, 5)
                    .and_then(|()| only(l, 2))
                    .and_then(|()| only(l, 3))
            };
            println!("ORPHAN DAMAGE,{what} is free,{result:?}");
            assert!(result.is_err());
            assert!(l.b.w.writer.is_stopped());
        });
    }
}

/// A record that the caller stages wrongly ends the call. The plan and the group go on,
/// and with the right record the same plan does a part of the work.
#[test]
fn a_mistake_in_a_plan_ends_only_the_call() {
    let (image, ctx, state) = base();
    let (_, image) = lab(&image, &ctx, PLAIN, |l| {
        l.alive(|l, plan| {
            // An operation of its own first, so that the plan has the leaf.
            l.call(|files, opens, _| name_with(files, plan, opens, &unlink("b"), 3))
                .unwrap();
            let right = stage(l, plan, 3);
            assert_ne!(right, 3);
            let result = l.call(|files, opens, _| files.reclaim_inode(plan, opens, 2));
            let error = structure(&result, "a staged record");
            assert_eq!(error.field, Field::OrphanKind);
            assert!(!l.b.w.writer.is_stopped());
            assert!(l.state() == state);
            stage(l, plan, right);
            let result = l.call(|files, opens, _| files.reclaim_inode(plan, opens, 2));
            println!("ORPHAN DAMAGE,a staged record,the same plan={result:?}");
            assert!(matches!(result, Ok(Reclaimed::Part { inode: 2, .. })));
            l.commit(plan).unwrap();
        });
        assert!(l.finish_checked() > 2);
    });
    recovered(&image, &ctx);
}

/// Stage the record of inode 2 with another kind, and return the one that it had.
fn stage(
    l: &mut Lab<'_, '_, '_, '_, '_, '_, Simulator>,
    plan: &mut Plan<'_, Heap>,
    kind: u8,
) -> u8 {
    l.call(|files, _, _| {
        let mut page = [0; 4096];
        let claim = {
            let mut view = plan.view(files.device, files.writer).unwrap();
            let anchor = view.anchor(&mut page).unwrap();
            let root = orphan_root(&anchor).unwrap();
            let found = lookup::<Orphans, _>(&mut view, &root, 3, &mut page).unwrap();
            found.path().next().unwrap().to_owned()
        };
        let old = std::mem::replace(&mut record(&mut page, 2)[8], kind);
        page[48..56].copy_from_slice(&plan.sequence().to_le_bytes());
        reseal(&mut page);
        let need = Need::images(1);
        let ledger = &mut *files.ledger;
        ledger
            .join(files.device, files.writer, plan, &need)
            .unwrap();
        let put: core::result::Result<_, PlanError<SimError>> =
            ledger.put(files.writer, plan, &claim, &page);
        put.unwrap();
        old
    })
}

/// A report of a volume at rest finds the same contradictions and writes nothing.
#[test]
fn a_report_finds_contradictions() {
    use crate::rig::Memory;
    use astrafs_core::format2::{
        journal::scan::{Retention, classify},
        mutate::Workspace,
        view::View,
    };
    let (image, ctx, state) = base();
    let homes = [state.orphan_root.0, state.inode_root.0];
    let broken = damage(&image, homes, |o, _| put(record(o, 2), 16, 8));
    let mut sim = Simulator::reopen(broken);
    let mut memory = Memory::new(&ctx);
    let mut storage = memory.storage();
    let found = classify(&mut sim, &ctx, &mut storage, Retention::Retain).unwrap();
    let base = Inspection::of(ctx, &found, storage.records, &*storage.pages);
    let mut view = View::new(&mut sim, &base);
    let result = orphans(&mut view, 0, &mut Workspace::new(), |_| true);
    let Err(NameError::View(ViewError::Structure(error))) = result else {
        panic!("{result:?}");
    };
    assert_eq!(error.field, Field::Cursor);
    // The other records are still there for a reader.
    let mut count = 0;
    let end = orphans(&mut view, 3, &mut Workspace::new(), |_| {
        count += 1;
        true
    });
    assert_eq!((end, count), (Ok(None), 2));
    assert_eq!(mutations(sim.trace()), 0);
}

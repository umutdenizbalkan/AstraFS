// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! An inode with a wrong count of its blocks is not removed (F6 of AFS-META2c-FIX3).
//! Its record is the only trace of the contradiction. A count alone does not say that
//! a block is lost: the bitmap of these groups agrees with all owners.

use crate::{
    bench::{DATA_CHECK, MODES, Mode, PLAIN, started},
    grove::seal,
    lab::{Lab, lab, name_with, unlink},
    model::{BLOCK, FileOp},
    rig::{Heap, mutations, peek, store},
    world::{Done, Op, apply_in, check::verdict, open, recovered},
};
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        Context,
        alloc::{Need, Plan, PlanError, Purpose},
        error::{Error, Field, Structure},
        fsck::{Code, Status},
        inode::record_crc,
        journal::writer::CommitOrder,
        mkfs::{Integrity, MkfsConfig, format},
        names::NameError,
        query::FileError,
        reclaim::Reclaimed,
        tree::{Inodes, inode_root, lookup},
        view::ViewError,
    },
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};
use std::cell::RefCell;

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;
type Result<T> = core::result::Result<T, FileError<SimError>>;

/// 2 a file without a name or blocks, 3 one with blocks in its inode, 4 one with a
/// tree, 5 a directory without a name, 6 and 7 healthy files without names or blocks,
/// 8 a file with a name and without blocks. At rest, and nobody uses any of them.
fn base(mode: Mode) -> (Image, Context) {
    let (image, ctx) = started(600, mode, 0);
    let ((), image) = lab(&image, &ctx, mode, |l| {
        for name in ["a", "b", "c"] {
            l.make(name);
        }
        l.name(&Op::Mkdir(1, b"d".to_vec())).unwrap();
        for name in ["e", "f", "g"] {
            l.make(name);
        }
        for n in 2..8 {
            l.try_open(n).unwrap();
        }
        l.run(3, &FileOp::Write(0, vec![3; 9_000]));
        let all: Vec<_> = (0..9)
            .map(|i| FileOp::Write(2 * i * BLOCK, vec![4; 4096]))
            .collect();
        l.batch(4, &all);
        for name in ["a", "b", "c", "e", "f"] {
            l.name(&unlink(name)).unwrap();
        }
        l.name(&Op::Rmdir(1, b"d".to_vec())).unwrap();
        l.b.w.checkpoint();
        let state = l.state();
        assert_eq!(state.orphans.len(), 6);
        assert_eq!(state.inode_root.1, 0);
        assert!(state.files[&3].tree_blocks == 0 && state.files[&4].tree_blocks == 1);
    });
    (image, ctx)
}

/// Add `by` to the count of `number` and give record and leaf new checksums.
fn miscount(leaf: &mut Block, number: u64, by: i64) {
    let record = leaf[64..64 + 15 * 256]
        .chunks_mut(256)
        .find(|r| r[..8] == number.to_le_bytes())
        .unwrap();
    let old = u64::from_le_bytes(record[48..56].try_into().unwrap());
    let new = old.checked_add_signed(by).unwrap();
    record[48..56].copy_from_slice(&new.to_le_bytes());
    let crc = record_crc((&*record).try_into().unwrap());
    record[252..].copy_from_slice(&crc.to_le_bytes());
}

/// The same in an image at rest.
pub fn damaged(image: &Image, ctx: &Context, number: u64, by: i64) -> Image {
    let anchor = peek(image, ctx.group.start());
    let home = u64::from_le_bytes(anchor[64..72].try_into().unwrap());
    let mut leaf = peek(image, home);
    miscount(&mut leaf, number, by);
    seal(&mut leaf);
    store(image, &[(home, leaf)])
}

fn only(l: &mut L<'_, '_, '_, '_, '_, '_>, number: u64) -> Result<Reclaimed> {
    let opens = &mut l.opens;
    l.b.plan(|files, plan, _| files.reclaim_inode(plan, opens, number))
}

fn structure<T: core::fmt::Debug>(result: &Result<T>, what: &str) -> Error {
    match result {
        Err(FileError::Inode(NameError::View(ViewError::Structure(error)))) => *error,
        other => panic!("{what}: {other:?}"),
    }
}

fn flushes(trace: &[Operation]) -> usize {
    let is = |o: &&Operation| matches!(o, Operation::Flush);
    trace.iter().filter(is).count()
}

/// The group has stopped because of the count, and nothing went to the device.
fn stopped(l: &mut L<'_, '_, '_, '_, '_, '_>, number: u64, what: &str) {
    let trace = l.b.w.device.trace();
    let before = (mutations(trace), flushes(trace));
    let result = only(l, number);
    println!("COUNT,{what},{result:?}");
    let error = structure(&result, what);
    let found = (error.structure, error.field);
    assert_eq!(found, (Structure::InodeRecord, Field::Blocks), "{what}");
    assert!(l.b.w.writer.is_stopped(), "{what}");
    let trace = l.b.w.device.trace();
    assert_eq!((mutations(trace), flushes(trace)), before, "{what}");
    let next = l.name(&Op::Create(1, b"later".to_vec()));
    let ended = NameError::View(ViewError::Stopped);
    assert_eq!(next, Err(FileError::Inode(ended)), "{what}");
}

/// Number of the inode and the change of its count.
const CASES: [(&str, u64, i64); 8] = [
    ("no mapping, one block", 2, 1),
    ("no mapping, many blocks", 2, 400),
    ("blocks in the inode, one more", 3, 1),
    ("blocks in the inode, one less", 3, -1),
    ("blocks in the inode, none", 3, -3),
    ("a tree with less than a tree has", 4, -9),
    ("a tree without a count", 4, -10),
    ("a directory with a block", 5, 1),
];

/// The checker, a look at the file and reclamation agree about the same bytes.
#[test]
fn a_wrong_count_at_home_stops_the_group() {
    for mode in MODES {
        let (image, ctx) = base(mode);
        assert_eq!(verdict(&image), (Status::Clean, vec![]));
        for (what, number, by) in CASES {
            let broken = damaged(&image, &ctx, number, by);
            assert_eq!(
                verdict(&broken),
                (Status::Corrupt, vec![Code::BlockCount]),
                "{what}"
            );
            let ((), after) = lab(&broken, &ctx, mode, |l| stopped(l, number, what));
            // The contradiction is still there for the checker.
            assert_eq!(
                verdict(&after),
                (Status::Corrupt, vec![Code::BlockCount]),
                "{what}"
            );
        }
        // The same count in a file with a name, in ordinary use.
        let broken = damaged(&image, &ctx, 8, 1);
        lab(&broken, &ctx, mode, |l| {
            l.try_open(8).unwrap();
            let read = l.read(8, 0, 0, 9);
            let error = structure(&read, "a read");
            let found = (error.structure, error.field);
            assert_eq!(found, (Structure::InodeRecord, Field::Blocks));
            assert!(l.b.w.writer.is_stopped());
        });
        // Without damage all of them go.
        let ((), image) = lab(&image, &ctx, mode, |l| {
            for number in 2..8 {
                let blocks = l.state().inodes[&number].blocks;
                let done = only(l, number).unwrap();
                assert_eq!(
                    done,
                    Reclaimed::Removed {
                        inode: number,
                        blocks
                    }
                );
            }
            assert!(l.state().orphans.is_empty());
        });
        let (state, image) = recovered(&image, &ctx);
        assert_eq!((state.inodes.len(), state.used.len()), (2, 2));
        assert_eq!(verdict(&image).0, Status::Clean);
    }
}

/// Stage the inode leaf with a wrong count in the open plan, as no operation does.
fn stage<D: ReadBlocks>(
    files: &mut crate::bench::Tools<'_, '_, '_, '_, D>,
    plan: &mut Plan<'_, Heap>,
    number: u64,
    by: i64,
) -> core::result::Result<(), PlanError<D::Error>> {
    let mut page = [0; 4096];
    let claim = {
        let mut view = plan.view(files.device, files.writer)?;
        let anchor = view.anchor(&mut page)?;
        let root = inode_root(&anchor);
        let found = lookup::<Inodes, _>(&mut view, &root, number, &mut page);
        found.ok().unwrap().path().next().unwrap().to_owned()
    };
    miscount(&mut page, number, by);
    page[48..56].copy_from_slice(&plan.sequence().to_le_bytes());
    seal(&mut page);
    let need = Need::images(1);
    files.ledger.join(files.device, files.writer, plan, &need)?;
    files.ledger.put(files.writer, plan, &claim, &page)
}

/// The same in the pins of a commit, before a checkpoint, after it, and after a
/// recovery from the ring.
#[test]
fn a_wrong_count_in_a_pin_stops_the_group() {
    for mode in MODES {
        let (image, ctx) = base(mode);
        for (what, number, by) in CASES {
            for place in ["pin", "checkpoint", "recovery"] {
                let ((), after) = lab(&image, &ctx, mode, |l| {
                    let done: Result<()> =
                        l.b.plan(|files, plan, _| Ok(stage(files, plan, number, by)?));
                    done.unwrap();
                    match place {
                        "pin" => stopped(l, number, what),
                        "checkpoint" => {
                            l.b.w.checkpoint();
                            stopped(l, number, what);
                        }
                        _ => {}
                    }
                });
                if place == "recovery" {
                    lab(&after, &ctx, mode, |l| stopped(l, number, what));
                }
            }
        }
    }
}

/// Only the plan has the wrong count, which its caller has staged. The refusal ends the
/// call and neither the plan nor the group: other work of the plan stays, more can
/// follow, and with the right count the same call removes the inode.
#[test]
fn a_wrong_count_in_a_plan_ends_only_the_call() {
    for mode in MODES {
        let (image, ctx) = base(mode);
        for (what, number, by) in CASES {
            for retries in [true, false] {
                refused_in_a_plan(&image, &ctx, mode, (what, number, by), retries);
            }
        }
    }
}

/// A new file in an open plan.
fn create(
    l: &mut L<'_, '_, '_, '_, '_, '_>,
    plan: &mut Plan<'_, Heap>,
    name: &str,
) -> core::result::Result<Done, NameError<SimError>> {
    let op = Op::Create(1, name.into());
    l.call(|files, opens, _| name_with(files, plan, opens, &op, 5))
}

fn refused_in_a_plan(
    image: &Image,
    ctx: &Context,
    mode: Mode,
    (what, number, by): (&str, u64, i64),
    retries: bool,
) {
    let what = format!("{what}, {mode:?}, retries={retries}");
    let ((), image) = lab(image, ctx, mode, |l| {
        let before = l.state();
        l.alive(|l, plan| {
            create(l, plan, "earlier").unwrap();
            l.call(|files, _, _| stage(files, plan, number, by))
                .unwrap();
            let trace = l.b.w.device.trace();
            let (at, images) = (trace.len(), plan.images());
            let (freed, limit) = (plan.released().len(), plan.drawn(Purpose::Deletion));

            let refused = l.call(|files, opens, _| files.reclaim_inode(plan, opens, number));
            println!("COUNT,{what},{refused:?}");
            let error = structure(&refused, &what);
            let found = (error.structure, error.field);
            assert_eq!(found, (Structure::InodeRecord, Field::Blocks), "{what}");
            assert!(!l.b.w.writer.is_stopped(), "{what}");
            let after = (plan.released().len(), plan.drawn(Purpose::Deletion));
            assert_eq!((plan.images(), after), (images, (freed, limit)), "{what}");

            // The plan is alive. It takes work, and says the same again.
            let more = create(l, plan, "later");
            println!("COUNT,{what},the same plan={more:?}");
            assert!(more.is_ok(), "{what}");
            let again = l.call(|files, opens, _| files.reclaim_inode(plan, opens, number));
            assert_eq!(again, refused, "{what}");
            // With the right count it goes on.
            l.call(|files, _, _| stage(files, plan, number, -by))
                .unwrap();
            if retries {
                let done = l.call(|files, opens, _| files.reclaim_inode(plan, opens, number));
                let blocks = before.inodes[&number].blocks;
                let removed = Reclaimed::Removed {
                    inode: number,
                    blocks,
                };
                assert_eq!(done, Ok(removed), "{what}");
            }
            let trace = &l.b.w.device.trace()[at..];
            assert_eq!((mutations(trace), flushes(trace)), (0, 0), "{what}");
            assert!(l.state() == before, "{what}: before the commit");
            l.commit(plan).unwrap();
        });
        let state = l.state();
        assert_eq!(state.names[&1].len(), before.names[&1].len() + 2, "{what}");
        assert_eq!(state.inodes.contains_key(&number), !retries, "{what}");
        assert_eq!(state.orphans.contains_key(&number), !retries, "{what}");
        if !retries {
            let blocks = |s: &crate::world::State| s.inodes[&number].blocks;
            assert_eq!(blocks(&state), blocks(&before), "{what}");
        }
        l.b.w.checkpoint();
    });
    let (state, image) = recovered(&image, ctx);
    assert_eq!(verdict(&image), (Status::Clean, vec![]), "{what}");
    assert_eq!(state.orphans.len(), if retries { 5 } else { 6 }, "{what}");
    let ((), image) = lab(&image, ctx, mode, |l| {
        assert_eq!(l.finish_checked(), state.orphans.len(), "{what}");
    });
    assert_eq!(recovered(&image, ctx).0.inodes.len(), 4, "{what}");
}

/// A failed read decides nothing, wherever it comes. The next call removes the healthy
/// inode, and refuses the one with the wrong count.
#[test]
fn a_failed_read_decides_nothing() {
    let (image, ctx) = base(PLAIN);
    for (number, by) in [
        (2, 0),
        (6, 0),
        (3, 0),
        (4, 0),
        (5, 0),
        (2, 1),
        (4, -9),
        (5, 1),
    ] {
        let image = if by == 0 {
            image.clone()
        } else {
            damaged(&image, &ctx, number, by)
        };
        let mut failed = 0;
        for at in 0.. {
            let (hit, after) = lab(&image, &ctx, PLAIN, |l| {
                let now = l.b.w.device.trace().len();
                let fault = Fault::Io(Edge::Before);
                l.b.w.device.inject_at(now + at, fault).unwrap();
                let before = mutations(l.b.w.device.trace());
                let result = only(l, number);
                let trace = &l.b.w.device.trace()[now..];
                if !matches!(trace.get(at), Some(Operation::Read(_))) {
                    // Past the last read of the call.
                    return false;
                }
                assert!(result.is_err(), "{number}: read {at}, {result:?}");
                assert!(!l.b.w.writer.is_stopped());
                assert_eq!(mutations(l.b.w.device.trace()), before);
                if by == 0 {
                    let done = only(l, number).unwrap();
                    assert!(matches!(done, Reclaimed::Removed { inode, .. } if inode == number));
                } else {
                    stopped(l, number, "after a failed read");
                }
                true
            });
            if !hit {
                break;
            }
            failed += 1;
            if by == 0 {
                recovered(&after, &ctx);
            }
        }
        println!(
            "COUNT,failed reads,inode={number},wrong={},{failed}",
            by != 0
        );
        assert!(failed >= 3);
    }
}

/// One device under two groups.
struct Half<'a>(&'a RefCell<Simulator>);

impl ReadBlocks for Half<'_> {
    type Error = SimError;
    fn capacity(&mut self) -> core::result::Result<u64, SimError> {
        self.0.borrow_mut().capacity()
    }
    fn read(&mut self, block: u64, out: &mut Block) -> core::result::Result<(), SimError> {
        self.0.borrow_mut().read(block, out)
    }
}

impl BlockDevice for Half<'_> {
    fn write(&mut self, block: u64, data: &Block) -> core::result::Result<(), SimError> {
        self.0.borrow_mut().write(block, data)
    }
    fn flush(&mut self) -> core::result::Result<(), SimError> {
        self.0.borrow_mut().flush()
    }
}

/// The other group of the volume goes on, before and after a restart.
#[test]
fn the_other_group_goes_on() {
    let mode = DATA_CHECK;
    let blocks = 2 + 2 * (515 + 400);
    let config = MkfsConfig {
        blocks,
        groups: 2,
        journal: 512,
        volume_id: [7; 16],
        hash_key: [9; 16],
        label: [0; 64],
        integrity: Integrity::Experimental { data_check: true },
        uid: 0,
        gid: 0,
        time: Default::default(),
    };
    let mut sim = Simulator::new(blocks).unwrap();
    let decoded = format(&mut sim, &config).unwrap();
    let [first, second] = [1, 2].map(|g| Context::new(&decoded, g).unwrap());
    let ((), image) = lab(&sim.into_durable(), &first, mode, |l| {
        l.make("a");
        l.open(2);
        l.name(&unlink("a")).unwrap();
        l.b.w.checkpoint();
    });
    let image = damaged(&image, &first, 2, 1);
    let sim = RefCell::new(Simulator::reopen(image));
    let make = |w: &mut crate::world::World<'_, '_, '_, Half<'_>>, name: &str| {
        let op = Op::Create(1, name.into());
        w.plan(|ns, plan| apply_in(2, ns, plan, &op, 5)).unwrap();
    };
    let order = CommitOrder::DataCheck;
    open(&mut Half(&sim), &second, order, |w| {
        make(w, "before");
        crate::lab::lab_on(&mut Half(&sim), &first, mode, |l| {
            let opens = &mut l.opens;
            let result =
                l.b.plan(|files, plan, _| files.reclaim_inode(plan, opens, 2));
            assert!(result.is_err() && l.b.w.writer.is_stopped());
            make(w, "during");
            assert!(l.b.w.writer.is_stopped());
        });
        make(w, "after");
        w.checkpoint();
        make(w, "last");
    });
    let mut sim = sim.into_inner();
    let names = open(&mut sim, &second, order, |w| {
        assert!(!w.writer.is_stopped());
        w.state().names[&1].len()
    });
    assert_eq!(names, 4);
    let (_, codes) = verdict(&sim.into_durable());
    assert_eq!(codes, vec![Code::BlockCount]);
}

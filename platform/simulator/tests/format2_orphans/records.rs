// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A change of attributes alone looks at the record that it changes as the other
//! operations on that inode do (AFS-POSIX1). It never stores a new version of a record
//! that contradicts itself, under a checksum that is right.

use crate::{
    bench::{MODES, Mode, PLAIN, Tools, link_in, started},
    grove::seal,
    lab::{Lab, lab, name_with, names, unlink},
    model::FileOp,
    rig::{Heap, mutations, peek, store},
    world::{Op, State, at, attributes, check::verdict, recovered},
};
use astrafs_core::{
    Block, ReadBlocks,
    format2::{
        Context,
        alloc::{Need, Plan, PlanError, Purpose},
        attributes::AttributeUpdate,
        error::{Error, Field, Structure},
        fsck::{Code, Status},
        inode::{Device, record_crc},
        journal::writer::Clean,
        mutate::Workspace,
        names::{InodeId, NameError},
        namespace::NewInode,
        query::{FileData, FileError, OpenFile},
        symlink::read_link,
        tree::{Inodes, inode_root, lookup},
        view::ViewError,
    },
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;
type Result<T> = core::result::Result<T, FileError<SimError>>;

const NEW_MODE: AttributeUpdate = AttributeUpdate {
    permissions: Some(0o4711),
    uid: None,
    gid: None,
    atime: None,
    mtime: None,
};

const fn id(number: u64) -> InodeId {
    InodeId { group: 1, number }
}

fn set_in(l: &mut L<'_, '_, '_, '_, '_, '_>, plan: &mut Plan<'_, Heap>, number: u64) -> Result<()> {
    l.call(|files, opens, _| {
        let is_open = |n| opens.is_open(n);
        let done = names(files, &is_open).set_attributes(plan, id(number), &NEW_MODE, at(90));
        Ok(done.map(drop)?)
    })
}

/// A plan of its own.
fn set(l: &mut L<'_, '_, '_, '_, '_, '_>, number: u64) -> Result<()> {
    let opens = &l.opens;
    l.b.plan(|files, plan, _| {
        let is_open = |n| opens.is_open(n);
        let done = names(files, &is_open).set_attributes(plan, id(number), &NEW_MODE, at(90));
        Ok(done.map(drop)?)
    })
}

const FILE: u64 = 2;
const DIR: u64 = 3;
const LONG_LINK: u64 = 5;
const FIFO: u64 = 6;
const DATA: u64 = 8;
const LOST_FILE: u64 = 9;
const LOST_DIR: u64 = 10;
const LOST_DATA: u64 = 11;

/// One inode of each kind, 4 a short link and 7 a device among them, at rest. The last three are about to lose their names.
fn base(mode: Mode) -> (Image, Context) {
    let (image, ctx) = started(600, mode, 0);
    let ((), image) = lab(&image, &ctx, mode, |l| {
        assert_eq!(l.make("file"), FILE);
        l.name(&Op::Mkdir(1, b"dir".to_vec())).unwrap();
        for (name, target) in [("link", vec![b'x'; 9]), ("long", vec![b'y'; 900])] {
            l.b.plan(|files, plan, _| Ok(link_in(files, plan, 1, name.as_bytes(), &target, 5)?))
                .unwrap();
        }
        let device = NewInode::CharDevice(Device::new(259, 65_537).unwrap());
        for (name, new) in [("fifo", NewInode::Fifo), ("device", device)] {
            let given = attributes(6);
            l.b.plan(|files, plan, _| {
                let mut names = names(files, &|_| false);
                Ok(names.create(plan, id(1), name.as_bytes(), new, &given, at(6))?)
            })
            .unwrap();
        }
        assert_eq!(l.make("data"), DATA);
        l.open(DATA);
        l.run(DATA, &FileOp::Write(0, vec![3; 9_000]));
        l.close(DATA);
        assert_eq!(l.make("lost file"), LOST_FILE);
        l.name(&Op::Mkdir(1, b"lost dir".to_vec())).unwrap();
        assert_eq!(l.make("lost data"), LOST_DATA);
        l.open(LOST_DATA);
        l.run(LOST_DATA, &FileOp::Write(0, vec![4; 9_000]));
        l.close(LOST_DATA);
        l.b.w.checkpoint();
        assert_eq!(l.state().inode_root.1, 0);
    });
    assert_eq!(verdict(&image), (Status::Clean, vec![]));
    (image, ctx)
}

/// Open the last three and take their names, so that they are open orphans.
fn lose(l: &mut L<'_, '_, '_, '_, '_, '_>) {
    for number in [LOST_FILE, LOST_DATA, LOST_DIR] {
        l.try_open(number).unwrap();
    }
    l.name(&unlink("lost file")).unwrap();
    l.name(&unlink("lost data")).unwrap();
    l.name(&Op::Rmdir(1, b"lost dir".to_vec())).unwrap();
    l.b.w.checkpoint();
}

/// Offset in the record and the wrong value.
#[derive(Clone, Copy, Debug)]
struct Wrong {
    what: &'static str,
    number: u64,
    at: usize,
    width: usize,
    value: u64,
    field: Field,
}

const LINKS: usize = 20;
const BLOCKS: usize = 48;

const fn blocks(what: &'static str, number: u64, value: u64) -> Wrong {
    Wrong {
        what,
        number,
        at: BLOCKS,
        width: 8,
        value,
        field: Field::Blocks,
    }
}

const fn links(what: &'static str, number: u64, value: u64) -> Wrong {
    Wrong {
        what,
        number,
        at: LINKS,
        width: 4,
        value,
        field: Field::LinkCount,
    }
}

const CASES: [Wrong; 10] = [
    links("an empty root with three links", 1, 3),
    links("an empty directory with three links", DIR, 3),
    blocks("a directory with a block and no tree", DIR, 1),
    blocks("a file with a block and no mapping", FILE, 1),
    blocks("a file with a block too few", DATA, 2),
    blocks("a long link without its block", LONG_LINK, 0),
    blocks(
        "an open file without a name, a block too many",
        LOST_FILE,
        1,
    ),
    blocks("the same with blocks", LOST_DATA, 4),
    blocks(
        "an open directory without a name, with a block",
        LOST_DIR,
        1,
    ),
    links("an open file without links or an orphan record", FILE, 0),
];

/// Put `value` into the record, give record and leaf new checksums, and return what was
/// there.
fn patch(leaf: &mut Block, wrong: &Wrong, value: u64) -> u64 {
    let record = leaf[64..64 + 15 * 256]
        .chunks_mut(256)
        .find(|r| r[..8] == wrong.number.to_le_bytes())
        .unwrap();
    let field = &mut record[wrong.at..wrong.at + wrong.width];
    let mut old = [0; 8];
    old[..wrong.width].copy_from_slice(field);
    field.copy_from_slice(&value.to_le_bytes()[..wrong.width]);
    let crc = record_crc((&*record).try_into().unwrap());
    record[252..].copy_from_slice(&crc.to_le_bytes());
    u64::from_le_bytes(old)
}

/// The one leaf of the inode tree.
fn leaf(image: &Image, ctx: &Context) -> u64 {
    let anchor = peek(image, ctx.group.start());
    u64::from_le_bytes(anchor[64..72].try_into().unwrap())
}

/// The same in an image at rest.
fn damaged(image: &Image, ctx: &Context, wrong: &Wrong) -> Image {
    let home = leaf(image, ctx);
    let mut leaf = peek(image, home);
    patch(&mut leaf, wrong, wrong.value);
    seal(&mut leaf);
    store(image, &[(home, leaf)])
}

/// Stage the inode leaf with `value` in the open plan, as no operation does.
fn stage<D: ReadBlocks>(
    files: &mut Tools<'_, '_, '_, '_, D>,
    plan: &mut Plan<'_, Heap>,
    wrong: &Wrong,
    value: u64,
) -> core::result::Result<u64, PlanError<D::Error>> {
    let mut page = [0; 4096];
    let claim = {
        let mut view = plan.view(files.device, files.writer)?;
        let anchor = view.anchor(&mut page)?;
        let found = lookup::<Inodes, _>(&mut view, &inode_root(&anchor), wrong.number, &mut page);
        found.ok().unwrap().path().next().unwrap().to_owned()
    };
    let old = patch(&mut page, wrong, value);
    page[48..56].copy_from_slice(&plan.sequence().to_le_bytes());
    seal(&mut page);
    let need = Need::images(1);
    files.ledger.join(files.device, files.writer, plan, &need)?;
    files.ledger.put(files.writer, plan, &claim, &page)?;
    Ok(old)
}

fn structure<T: core::fmt::Debug>(result: &Result<T>, what: &str) -> Error {
    match result {
        Err(FileError::Inode(NameError::View(ViewError::Structure(error)))) => *error,
        other => panic!("{what}: {other:?}"),
    }
}

fn traffic(l: &L<'_, '_, '_, '_, '_, '_>) -> (usize, usize) {
    let trace = l.b.w.device.trace();
    let flush = |o: &&Operation| matches!(o, Operation::Flush);
    (mutations(trace), trace.iter().filter(flush).count())
}

/// What an older operation on the inode says about it.
fn diagnosis(l: &mut L<'_, '_, '_, '_, '_, '_>, number: u64) -> Result<()> {
    match number {
        1 | DIR => l.name(&Op::Create(number, b"new".to_vec())).map(drop),
        LONG_LINK => {
            let mut work = Workspace::default();
            let staged = None::<&FileData<'_, Heap>>;
            let file = OpenFile::new(id(number));
            read_link(&mut l.b.w.view(), staged, &file, &mut [0; 4096], &mut work).map(drop)
        }
        // It takes no name, so only its reclamation looks at it.
        LOST_DIR => {
            l.close(number);
            let opens = &mut l.opens;
            l.b.plan(|files, plan, _| files.reclaim_inode(plan, opens, number))
                .map(drop)
        }
        _ => {
            if !l.handles.contains_key(&number) {
                l.try_open(number)?;
            }
            l.read(number, 0, 0, 9).map(drop)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// In an image at rest.
    Home,
    /// Only in the memory and the journal of the group.
    Pin,
    /// At home, by a checkpoint of this session.
    Checkpoint,
}

/// Use a group whose committed state has the wrong record.
fn with_wrong<R>(
    (image, ctx): &(Image, Context),
    mode: Mode,
    wrong: &Wrong,
    place: Place,
    f: impl FnOnce(&mut L<'_, '_, '_, '_, '_, '_>) -> R,
) -> (R, Image) {
    if place == Place::Home {
        return lab(&damaged(image, ctx, wrong), ctx, mode, f);
    }
    lab(image, ctx, mode, |l| {
        if wrong.number >= LOST_FILE {
            lose(l);
        }
        // Later nobody could open it.
        if wrong.at == LINKS && wrong.value == 0 {
            l.try_open(wrong.number).unwrap();
        }
        l.b.plan(|files, plan, _| Ok(stage(files, plan, wrong, wrong.value)?))
            .unwrap();
        if place == Place::Checkpoint {
            l.b.w.checkpoint();
        }
        f(l)
    })
}

fn bases(mode: Mode) -> [(Image, Context); 2] {
    [started(600, mode, 0), base(mode)]
}

/// The places where a wrong record of this inode can be.
fn places(wrong: &Wrong) -> &'static [Place] {
    // An open inode without a name exists only in the session that has it open.
    if wrong.number >= LOST_FILE || wrong.value == 0 && wrong.at == LINKS {
        &[Place::Pin, Place::Checkpoint]
    } else {
        &[Place::Home, Place::Pin, Place::Checkpoint]
    }
}

/// Committed damage: the same diagnosis as before by another operation, a stopped group,
/// no write, and the evidence is still there. Other work in the plan changes nothing.
#[test]
fn a_committed_contradiction_is_not_edited() {
    let (mut refused, mut accepted) = (0, Vec::new());
    for mode in MODES {
        let bases = bases(mode);
        for wrong in &CASES {
            let base = &bases[usize::from(wrong.number != 1)];
            for place in places(wrong) {
                let what = format!("{}, {mode:?}, {place:?}", wrong.what);
                let (expected, _) = with_wrong(base, mode, wrong, *place, |l| {
                    structure(&diagnosis(l, wrong.number), &what)
                });
                let found = (expected.structure, expected.field);
                assert_eq!(found, (Structure::InodeRecord, wrong.field), "{what}");
                for others in [false, true] {
                    let what = format!("{what}, others={others}");
                    let (done, after) = with_wrong(base, mode, wrong, *place, |l| {
                        let before = traffic(l);
                        let result = if others {
                            l.alive(|l, plan| {
                                // The group of an inode in the same leaf, by the caller.
                                let other = Wrong {
                                    at: 28,
                                    width: 4,
                                    number: if wrong.number == 1 { 1 } else { FIFO },
                                    ..*wrong
                                };
                                l.call(|files, _, _| stage(files, plan, &other, 77))
                                    .unwrap();
                                let result = set_in(l, plan, wrong.number);
                                if result.is_ok() {
                                    l.commit(plan).unwrap();
                                }
                                result
                            })
                        } else {
                            set(l, wrong.number)
                        };
                        if result.is_ok() {
                            return true;
                        }
                        assert_eq!(structure(&result, &what), expected, "{what}");
                        assert!(l.b.w.writer.is_stopped(), "{what}");
                        let next = l.name(&Op::Create(1, b"later".to_vec()));
                        let ended = NameError::View(ViewError::Stopped);
                        assert_eq!(next, Err(FileError::Inode(ended)), "{what}");
                        let done = l.b.w.writer.checkpoint(l.b.w.device, Clean::Never);
                        assert!(done.is_err());
                        assert_eq!(traffic(l), before, "{what}");
                        false
                    });
                    if done {
                        accepted.push(what);
                        continue;
                    }
                    refused += 1;
                    if *place == Place::Home {
                        // The bytes of the evidence are those of before.
                        let bad = damaged(&base.0, &base.1, wrong);
                        let home = leaf(&bad, &base.1);
                        assert!(peek(&after, home) == peek(&bad, home), "{what}");
                        let code = if wrong.at == LINKS {
                            Code::LinkCount
                        } else {
                            Code::BlockCount
                        };
                        assert_eq!(verdict(&after), (Status::Corrupt, vec![code]), "{what}");
                    }
                }
            }
        }
    }
    println!("RECORD,refused={refused},stored again={}", accepted.len());
    assert!(accepted.is_empty(), "stored again: {accepted:#?}");
}

fn create(l: &mut L<'_, '_, '_, '_, '_, '_>, plan: &mut Plan<'_, Heap>, name: &str) {
    let op = Op::Create(1, name.into());
    l.call(|files, opens, _| name_with(files, plan, opens, &op, 5))
        .unwrap();
}

/// Only the plan has the wrong record, which its caller has staged. The refusal ends the
/// call. The group goes on, and so does the plan with its earlier work.
#[test]
fn a_contradiction_of_the_plan_ends_only_the_call() {
    for mode in MODES {
        let (image, ctx) = base(mode);
        // The root of this image is not empty.
        for wrong in &CASES[1..] {
            let what = format!("{}, {mode:?}", wrong.what);
            let ((), image) = lab(&image, &ctx, mode, |l| {
                lose(l);
                if wrong.number == FILE {
                    l.try_open(FILE).unwrap();
                }
                let before = l.state();
                l.alive(|l, plan| {
                    create(l, plan, "earlier");
                    let old = l
                        .call(|files, _, _| stage(files, plan, wrong, wrong.value))
                        .unwrap();
                    let calls = traffic(l);
                    let share = |plan: &Plan<'_, Heap>| {
                        (
                            plan.images(),
                            plan.released().len(),
                            plan.drawn(Purpose::Deletion),
                        )
                    };
                    let had = share(plan);
                    let refused = set_in(l, plan, wrong.number);
                    let error = structure(&refused, &what);
                    let found = (error.structure, error.field);
                    assert_eq!(found, (Structure::InodeRecord, wrong.field), "{what}");
                    assert!(!l.b.w.writer.is_stopped(), "{what}");
                    assert_eq!(share(plan), had, "{what}");
                    create(l, plan, "later");
                    assert_eq!(set_in(l, plan, wrong.number), refused, "{what}");
                    l.call(|files, _, _| stage(files, plan, wrong, old))
                        .unwrap();
                    set_in(l, plan, wrong.number).unwrap();
                    assert_eq!(traffic(l), calls, "{what}");
                    assert!(l.state() == before, "{what}: before the commit");
                    l.commit(plan).unwrap();
                });
                let state = l.state();
                assert_eq!(state.names[&1].len(), before.names[&1].len() + 2, "{what}");
                changed(&before, &state, wrong.number);
                l.close_all();
                l.finish();
                l.b.w.checkpoint();
            });
            assert_eq!(verdict(&image), (Status::Clean, vec![]), "{what}");
        }
    }
}

/// `number` has the new mode and nothing else is different in it.
fn changed(before: &State, after: &State, number: u64) {
    let mut want = before.inodes[&number].clone();
    want.mode = want.mode & 0o170_000 | 0o4711;
    want.times[2] = (90, 5);
    want.change += 1;
    assert_eq!(after.inodes[&number], want, "inode {number}");
}

/// A failed read decides nothing, wherever it comes. The next call changes the healthy
/// inode, and refuses the one with the wrong record.
#[test]
fn a_failed_read_decides_nothing() {
    for wrong in [
        None,
        Some(CASES[1]),
        Some(CASES[3]),
        Some(CASES[6]),
        Some(CASES[8]),
    ] {
        let base = base(PLAIN);
        let number = wrong.map_or(DATA, |w| w.number);
        let mut failed = 0;
        for nth in 0.. {
            let run = |l: &mut L<'_, '_, '_, '_, '_, '_>| {
                let from = l.b.w.device.trace().len();
                let before = traffic(l);
                let fault = Fault::Io(Edge::Before);
                l.b.w.device.inject_at(from + nth, fault).unwrap();
                let result = set(l, number);
                let trace = &l.b.w.device.trace()[from..];
                if !matches!(trace.get(nth), Some(Operation::Read(_))) {
                    return false;
                }
                assert!(
                    matches!(
                        result,
                        Err(FileError::Inode(NameError::View(ViewError::Read { .. })))
                    ),
                    "read {nth}: {result:?}"
                );
                assert!(!l.b.w.writer.is_stopped());
                assert_eq!(traffic(l), before);
                match wrong {
                    None => set(l, number).unwrap(),
                    Some(wrong) => {
                        let error = structure(&set(l, number), wrong.what);
                        assert_eq!(error.field, wrong.field);
                        assert!(l.b.w.writer.is_stopped());
                    }
                }
                true
            };
            let hit = match &wrong {
                None => lab(&base.0, &base.1, PLAIN, run).0,
                Some(wrong) => {
                    let place = if wrong.number >= LOST_FILE {
                        Place::Checkpoint
                    } else {
                        Place::Home
                    };
                    with_wrong(&base, PLAIN, wrong, place, run).0
                }
            };
            if !hit {
                break;
            }
            failed += 1;
        }
        println!(
            "RECORD,failed reads,inode={number},wrong={},{failed}",
            wrong.is_some()
        );
        assert!(failed >= 2);
    }
}

/// Every kind of sound inode changes with one logged block and no new one, with a name
/// or open without one.
#[test]
fn sound_inodes_change_with_one_block() {
    for mode in MODES {
        // The root of a new group is an empty directory.
        for (all, (image, ctx)) in [(1..=1, started(600, mode, 0)), (1..=LOST_DATA, base(mode))] {
            let ((), image) = lab(&image, &ctx, mode, |l| {
                if *all.end() != 1 {
                    lose(l);
                }
                for number in all {
                    let before = l.state();
                    let calls = traffic(l);
                    set(l, number).unwrap();
                    let now = traffic(l);
                    assert_eq!((now.0 - calls.0, now.1 - calls.1), (3, 1));
                    assert_eq!(l.b.last.images, 1);
                    let cost = l.b.w.last;
                    assert_eq!((cost.allocated, cost.freed), (0, 0));
                    let after = l.state();
                    changed(&before, &after, number);
                    assert_eq!(after.used, before.used);
                }
                l.close_all();
                l.finish();
                l.b.w.checkpoint();
            });
            recovered(&image, &ctx);
            assert_eq!(verdict(&image), (Status::Clean, vec![]));
        }
    }
}

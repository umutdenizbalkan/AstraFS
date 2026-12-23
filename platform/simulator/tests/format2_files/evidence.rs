// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What the committed state has to confirm. Data may go into an existing block
//! only if the committed mapping calls it unwritten, whatever the open plan
//! says. And the block count of an inode has to agree with its mapping as soon
//! as that is in the inode again.

use crate::{
    bench::{MODES, Mode, PLAIN, Tools, id, started, step, survives, with, with_device},
    desk::root_leaf,
    generated::bytes,
    graft::{Shape, graft, stacked},
    grove::seal,
    model::{BLOCK, FileOp},
    rig::{Heap, Rng, poke},
    world::{recovered, state_of},
};
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        Context, Error, Field,
        alloc::{Need, Plan, PlanError},
        envelope::{Expect, Generation, Magic, MagicRule, Owner, Position},
        inode::{FORK, InodeRecord, fork, record_crc},
        mapping::{DIGEST, ExtentLeaf, ITEM_HEADER, Item, ItemSpec, State},
        names::NameError,
        query::{FileError, OpenFile},
        tree::{
            Cursor, ExtentClaim, Extents, FileMap, extent_root, inline_extent, inode_root, lookup,
        },
        view::{View, ViewError},
    },
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};

pub type Failed = FileError<SimError>;
pub type Items = Vec<(Item, Vec<u64>)>;

pub fn write(at: u64, blocks: usize) -> FileOp {
    FileOp::Write(at * BLOCK, bytes(&mut Rng(at + 1), blocks * 4096))
}

pub fn reserve(at: u64, blocks: u64) -> FileOp {
    FileOp::Preallocate(at * BLOCK, blocks * BLOCK, false)
}

const fn structure(e: Failed) -> Option<Error> {
    match e {
        FileError::Inode(
            NameError::View(ViewError::Structure(e))
            | NameError::Plan(PlanError::View(ViewError::Structure(e))),
        ) => Some(e),
        _ => None,
    }
}

pub const fn is_data(e: &Failed) -> bool {
    matches!(e, FileError::Inode(NameError::Plan(PlanError::Data { .. })))
}

/// The record of file `number` and its items, as a view has them.
pub fn mapping_of<D: ReadBlocks>(view: &mut View<'_, D>, number: u64) -> (InodeRecord, Items)
where
    D::Error: core::fmt::Debug + PartialEq,
{
    let ctx = *view.context();
    let mut page = [0; 4096];
    let anchor = view.anchor(&mut page).unwrap();
    let found = lookup(view, &inode_root(&anchor), number, &mut page).unwrap();
    let record = found.item.unwrap();
    let words = |payload: &[u8]| -> Vec<u64> {
        let (words, _) = payload[ITEM_HEADER..].as_chunks::<DIGEST>();
        words.iter().map(|w| u64::from_le_bytes(*w)).collect()
    };
    let mut items = Items::new();
    match extent_root(&record).unwrap() {
        FileMap::Tree(root) => {
            let mut pages = [[0; 4096]; 8];
            let mut cursor = Cursor::<Extents>::seek(view, &root, 0, &mut pages).unwrap();
            while let Some(item) = cursor.next(view).unwrap() {
                items.push((*item.item(), words(item.payload())));
            }
        }
        FileMap::Inline => {
            let mut at = 0;
            while at < usize::from(record.data_bytes) {
                let claim = inline_extent(view, &record, items.len()).unwrap();
                let word = |i: usize| {
                    u64::from_le_bytes(record.fork[at + i..at + i + 8].try_into().unwrap())
                };
                let item = Item {
                    logical: word(0),
                    physical: claim.start(),
                    blocks: claim.blocks(),
                    state: claim.state(),
                    allocation_generation: claim.allocation_generation(),
                    data_generation: word(32),
                };
                let end = at + 8 + item.payload_len(ctx.features.integrity());
                items.push((item, words(&record.fork[at + 8..end])));
                at = end;
            }
        }
        _ => {}
    }
    (record, items)
}

/// Put other items into the mapping of file `number`, which has one leaf at
/// most, with the public calls of the allocator. This is the caller's edit and
/// no operation.
pub fn edit<D: ReadBlocks>(
    files: &mut Tools<'_, '_, '_, '_, D>,
    plan: &mut Plan<'_, Heap>,
    number: u64,
    change: impl FnOnce(&mut InodeRecord, &mut Items),
) where
    D::Error: core::fmt::Debug + PartialEq,
{
    let need = Need::images(2);
    files
        .ledger
        .join(files.device, files.writer, plan, &need)
        .unwrap();
    let mut view = plan.view(files.device, files.writer).unwrap();
    let ctx = *view.context();
    let (mut record, mut items) = mapping_of(&mut view, number);
    change(&mut record, &mut items);
    let sequence = plan.sequence();
    if let FileMap::Tree(root) = extent_root(&record).unwrap() {
        assert_eq!(root.level(), 0);
        let claim = {
            let mut pages = [[0; 4096]; 1];
            let mut view = plan.view(files.device, files.writer).unwrap();
            let mut cursor = Cursor::<Extents>::seek(&view, &root, 0, &mut pages).unwrap();
            cursor.next(&mut view).unwrap();
            cursor.path().last().unwrap()
        };
        let specs: Vec<_> = items
            .iter()
            .map(|(item, digests)| ItemSpec {
                item: *item,
                digests,
            })
            .collect();
        let mut envelope = *claim.envelope();
        envelope.generation = sequence;
        envelope.count = items.len() as u16;
        let expect = Expect {
            magic: MagicRule::Exactly(Magic::Extent, 0),
            address: claim.address(),
            owner: Owner::Inode {
                number,
                generation: record.generation,
            },
            generation: Generation::Exactly(sequence),
            position: Position::Root,
        };
        let mut page = [0; 4096];
        ExtentLeaf::encode(&envelope, &specs, &expect, &ctx, &mut page).unwrap();
        let put: Result<(), PlanError<D::Error>> =
            files.ledger.put(files.writer, plan, &claim, &page);
        put.unwrap();
    } else {
        record.fork = [0; FORK];
        let mut at = 0;
        for (item, digests) in &items {
            let mut body = Vec::new();
            body.extend(item.logical.to_le_bytes());
            body.extend(item.physical.to_le_bytes());
            body.extend(item.blocks.to_le_bytes());
            body.extend([item.state.byte(), 0, 0, 0]);
            body.extend(item.allocation_generation.to_le_bytes());
            body.extend(item.data_generation.to_le_bytes());
            digests.iter().for_each(|d| body.extend(d.to_le_bytes()));
            record.fork[at..at + body.len()].copy_from_slice(&body);
            at += body.len();
        }
        record.data_format = if at == 0 { fork::EMPTY } else { fork::EXTENTS };
        record.data_bytes = at as u16;
    }
    put_record(files, plan, &record);
}

/// Stage a record in the only inode leaf.
fn put_record<D: ReadBlocks>(
    files: &mut Tools<'_, '_, '_, '_, D>,
    plan: &mut Plan<'_, Heap>,
    record: &InodeRecord,
) where
    D::Error: core::fmt::Debug + PartialEq,
{
    let mut view = plan.view(files.device, files.writer).unwrap();
    let (_, claim, mut page) = root_leaf(&mut view).unwrap();
    set_record(&mut page, record.number, |r| {
        r[8..16].copy_from_slice(&record.generation.to_le_bytes());
        r[48..56].copy_from_slice(&record.blocks.to_le_bytes());
        r[18] = record.data_format;
        r[122..124].copy_from_slice(&record.data_bytes.to_le_bytes());
        r[136..136 + FORK].copy_from_slice(&record.fork);
    });
    page[48..56].copy_from_slice(&plan.sequence().to_le_bytes());
    seal(&mut page);
    let put: Result<(), PlanError<D::Error>> = files.ledger.put(files.writer, plan, &claim, &page);
    put.unwrap();
}

fn set_record(page: &mut Block, number: u64, change: impl FnOnce(&mut [u8])) {
    let slot = (0..15).map(|i| 64 + 256 * i);
    let at = slot
        .into_iter()
        .find(|i| page[*i..*i + 8] == number.to_le_bytes())
        .unwrap();
    let r = &mut page[at..at + 256];
    change(r);
    let crc = record_crc((&*r).try_into().unwrap());
    r[252..].copy_from_slice(&crc.to_le_bytes());
}

pub fn unwritten(item: &mut (Item, Vec<u64>)) {
    item.0.state = State::Unwritten;
    item.0.data_generation = 0;
    item.1.clear();
}

/// The claim on the item of file `number` that starts at `logical`, in the
/// plan's own view.
pub fn claim_at<D: ReadBlocks>(
    files: &mut Tools<'_, '_, '_, '_, D>,
    plan: &Plan<'_, Heap>,
    number: u64,
    logical: u64,
) -> ExtentClaim
where
    D::Error: core::fmt::Debug + PartialEq,
{
    let mut view = plan.view(files.device, files.writer).unwrap();
    let (record, items) = mapping_of(&mut view, number);
    let index = items.iter().position(|i| i.0.logical == logical).unwrap();
    match extent_root(&record).unwrap() {
        FileMap::Tree(root) => {
            let ctx = *view.context();
            let mut pages = [[0; 4096]; 8];
            let mut cursor = Cursor::<Extents>::seek(&view, &root, logical, &mut pages).unwrap();
            cursor.next(&mut view).unwrap();
            cursor.extent(&ctx).unwrap()
        }
        _ => inline_extent(&view, &record, index).unwrap(),
    }
}

fn extents(plan: &Plan<'_, Heap>) -> Vec<(u64, u32)> {
    plan.converted().iter().map(|c| c.extent()).collect()
}

/// File 2 with `homes`, at rest. File 3 has two blocks.
pub fn prepared(mode: Mode, homes: &[FileOp]) -> (Image, Context) {
    let (image, ctx) = started(300, mode, 2);
    let ((), image) = with(&image, &ctx, mode, |b| {
        for op in homes {
            b.run(2, op).unwrap();
        }
        b.run(3, &write(0, 2)).unwrap();
        b.w.checkpoint();
    });
    (image, ctx)
}

/// The plan calls written blocks of the committed state unwritten, and a
/// write asks to fill them in place. A power loss before the commit is durable
/// would leave the old mapping with the new bytes. The write is refused, the
/// group goes on, and the old contents survive.
#[test]
fn a_plan_cannot_turn_written_blocks_into_a_conversion() {
    let inline = vec![write(0, 9)];
    let tree = vec![write(0, 9), write(4, 1)];
    let pinned = write(2, 1);
    for mode in MODES {
        for (what, homes, pin) in [
            ("inline", &inline, false),
            ("tree", &tree, false),
            ("pinned tree", &inline, true),
        ] {
            let (image, ctx) = prepared(mode, homes);
            let before = state_of(&image, &ctx);
            let play = |cut: Option<(usize, u64)>| {
                let mut sim = Simulator::reopen(image.clone());
                if let Some((at, block)) = cut {
                    sim.inject_cut_at(at, &[(block, 0xff)]).unwrap();
                }
                let result = with_device(&mut sim, &ctx, mode, |b| {
                    if pin {
                        b.run(2, &pinned).unwrap();
                    }
                    let old = b.w.state().files[&2].cells[&1].physical;
                    let from = b.w.device.trace().len();
                    let result = b.plan(|files, plan, open| {
                        edit(files, plan, 2, |_, items| {
                            assert!(items[0].0.blocks >= 2);
                            unwritten(&mut items[0]);
                        });
                        let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                        step(files, plan, file, &write(1, 1), 9)
                    });
                    let flush = b.w.device.trace()[from..]
                        .iter()
                        .position(|o| *o == Operation::Flush);
                    if cut.is_none() {
                        assert!(!b.w.writer.is_stopped(), "{what}: the plan is at fault");
                    }
                    if result.is_err() && cut.is_none() {
                        b.learn(2);
                        b.checked(2, &write(1, 1));
                    }
                    (result, old, flush.map(|f| f + from))
                });
                (result, sim.into_durable())
            };
            let ((result, old, flush), _) = play(None);
            if result.is_ok() {
                // Should it ever pass: show the damage.
                let (_, durable) = play(Some((flush.unwrap(), old)));
                let (state, _) = std::panic::catch_unwind(|| recovered(&durable, &ctx))
                    .map_or((None, ()), |r| (Some(r.0), ()));
                let lost = state.is_none_or(|s| s.files[&2] != before.files[&2]);
                println!("CONVERT,{what},{mode:?},written in place,old contents lost={lost}");
            }
            assert!(result.is_err_and(|e| is_data(&e)), "{what}: {mode:?}");
        }
    }
}

/// One case of evidence: what the committed file has, what the caller's edit
/// makes of it, the claim to convert and whether that is allowed.
struct Case {
    what: &'static str,
    homes: Vec<FileOp>,
    edit: fn(&mut InodeRecord, &mut Items),
    /// The item of the plan by its first block, and the part of it.
    claim: (u64, u32, u32),
    allowed: bool,
}

fn evidence_cases() -> Vec<Case> {
    fn one(items: &mut Items) {
        // All items of the leaf are one, from the first block on.
        let blocks = items.iter().map(|i| i.0.blocks).sum();
        items.truncate(1);
        items[0].0.blocks = blocks;
        unwritten(&mut items[0]);
    }
    let mixed = || {
        // Unwritten blocks around written ones, contiguous on the device.
        vec![reserve(0, 12), write(4, 1), write(8, 1)]
    };
    vec![
        Case {
            what: "untouched",
            homes: vec![reserve(0, 12)],
            edit: |_, _| {},
            claim: (0, 3, 4),
            allowed: true,
        },
        Case {
            what: "split by the plan",
            homes: vec![reserve(0, 12)],
            edit: |_, items| {
                let whole = items[0].0;
                items[0].0.blocks = 5;
                items.push((
                    Item {
                        logical: 5,
                        physical: whole.physical + 5,
                        blocks: 7,
                        ..whole
                    },
                    Vec::new(),
                ));
            },
            claim: (5, 0, 7),
            allowed: true,
        },
        Case {
            what: "joined over a written block, the whole",
            homes: mixed(),
            edit: |_, items| one(items),
            claim: (0, 0, 12),
            allowed: false,
        },
        Case {
            what: "joined over a written block, only that one",
            homes: mixed(),
            edit: |_, items| one(items),
            claim: (0, 4, 1),
            allowed: false,
        },
        Case {
            what: "joined over a written block, up to it",
            homes: mixed(),
            edit: |_, items| one(items),
            claim: (0, 0, 4),
            allowed: true,
        },
        Case {
            what: "joined over a written block, the end behind it",
            homes: mixed(),
            edit: |_, items| one(items),
            claim: (0, 9, 3),
            allowed: true,
        },
        Case {
            what: "another allocation generation",
            homes: vec![reserve(0, 12), write(20, 1), write(30, 1)],
            edit: |_, items| items[0].0.allocation_generation -= 1,
            claim: (0, 0, 2),
            allowed: false,
        },
        Case {
            what: "moved without a record",
            homes: vec![reserve(0, 12)],
            edit: |_, items| items[0].0.logical = 40,
            claim: (40, 0, 2),
            allowed: false,
        },
        Case {
            what: "the next block of the same extent",
            homes: vec![reserve(0, 12)],
            edit: |_, items| {
                items[0].0.physical += 1;
                items[0].0.blocks -= 1;
            },
            claim: (0, 0, 2),
            allowed: false,
        },
        Case {
            what: "a block that no file has",
            homes: vec![reserve(0, 12)],
            edit: |_, items| items[0].0.physical += 60,
            claim: (0, 0, 2),
            allowed: false,
        },
    ]
}

/// Each part of the evidence: the whole range, the generation, the place and
/// the state. A refusal keeps the plan usable and changes nothing.
#[test]
fn conversions_need_the_committed_mapping() {
    for mode in MODES {
        for case in evidence_cases() {
            let what = case.what;
            let (image, ctx) = prepared(mode, &case.homes);
            with(&image, &ctx, mode, |b| {
                let mut seen = None;
                let _: Result<(), _> = b.plan(|files, plan, _| {
                    edit(files, plan, 2, case.edit);
                    let (logical, offset, blocks) = case.claim;
                    let claim = claim_at(files, plan, 2, logical);
                    let part = claim.part(offset, blocks).unwrap();
                    let images = plan.images();
                    let result =
                        files
                            .ledger
                            .convert_extent(files.device, files.writer, plan, &part);
                    if result.is_ok() {
                        assert_eq!(extents(plan), [(part.start(), part.blocks())]);
                    } else {
                        assert!(plan.converted().is_empty(), "{what}");
                    }
                    assert_eq!(plan.images(), images);
                    seen = Some(result);
                    Err(FileError::NotRegular)
                });
                let seen = seen.unwrap();
                if seen.is_ok() != case.allowed {
                    println!("CONVERT,{what},{mode:?},{seen:?}");
                }
                match (case.allowed, seen) {
                    (true, seen) => assert_eq!(seen, Ok(()), "{what}"),
                    (false, Err(PlanError::Data { .. } | PlanError::View(_))) => {}
                    (false, seen) => panic!("{what}: {seen:?}"),
                }
                let stopped = b.w.writer.is_stopped();
                assert!(!stopped, "{what}: a mistake of the plan");
                b.learn(2);
                b.checked(2, &write(1, 2));
            });
        }
    }
}

/// A recorded move of an unwritten extent leads to its committed item. The
/// blocks of another file do not become this file's by an edit.
#[test]
fn moved_extents_convert_and_other_owners_do_not() {
    for mode in MODES {
        let (image, ctx) = prepared(mode, &[reserve(0, 12)]);
        with(&image, &ctx, mode, |b| {
            let done: Result<(), Failed> = b.plan(|files, plan, open| {
                let old = claim_at(files, plan, 2, 0);
                let record: Result<(), PlanError<SimError>> =
                    files.ledger.relocate_extent(files.writer, plan, &old);
                record.unwrap();
                edit(files, plan, 2, |_, items| items[0].0.logical = 40);
                let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                assert_eq!(step(files, plan, file, &write(43, 2), 9)?, 2 * BLOCK);
                assert_eq!(extents(plan), [(old.start() + 3, 2)]);
                // Zeroed and written again. The evidence stays.
                step(files, plan, file, &FileOp::Zero(43 * BLOCK, BLOCK, true), 9)?;
                assert_eq!(step(files, plan, file, &write(43, 1), 9)?, BLOCK);
                Ok(())
            });
            done.unwrap();
            let state = b.w.state();
            assert_eq!(state.files[&2].cells[&43].physical % 4096, {
                let first = state.files[&2].cells[&40].physical;
                (first + 3) % 4096
            });

            // File 3 claims an unwritten block of file 2.
            let foreign = state.files[&2].cells[&41].physical;
            let stolen = b.plan(|files, plan, open| {
                edit(files, plan, 3, |_, items| {
                    items[0].0.physical = foreign;
                    items[0].0.blocks = 2;
                    unwritten(&mut items[0]);
                });
                let file = open.entry(3).or_insert_with(|| OpenFile::new(id(3)));
                step(files, plan, file, &write(0, 1), 9)
            });
            if stolen.is_ok() {
                println!("CONVERT,another owner,{mode:?},written in place");
            }
            assert!(stolen.is_err_and(|e| is_data(&e)));
            assert!(!b.w.writer.is_stopped());
            assert!(b.w.state() == state);
        });
    }
}

/// Existing blocks and new ones stay apart: a plan cannot call an old block
/// its own by the generation, neither when it writes nor at the commit.
#[test]
fn a_false_generation_makes_no_new_block() {
    for mode in MODES {
        let (image, ctx) = prepared(mode, &[write(0, 4)]);
        let before = state_of(&image, &ctx);
        with(&image, &ctx, mode, |b| {
            let result = b.plan(|files, plan, open| {
                let sequence = plan.sequence();
                edit(files, plan, 2, |_, items| {
                    items[0].0.allocation_generation = sequence;
                    unwritten(&mut items[0]);
                });
                let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                step(files, plan, file, &write(1, 1), 9)
            });
            assert!(result.is_err_and(|e| is_data(&e)));
            assert!(!b.w.writer.is_stopped());
            assert!(b.w.state() == before);
        });
    }
}

/// A record of a move covers a part of the item that the plan has now. Only
/// that part has evidence.
#[test]
fn a_record_of_a_move_backs_its_own_blocks() {
    for mode in MODES {
        let (image, ctx) = prepared(mode, &[reserve(0, 12)]);
        with(&image, &ctx, mode, |b| {
            let _: Result<(), _> = b.plan(|files, plan, _| {
                let old = claim_at(files, plan, 2, 0).part(0, 4).unwrap();
                let record: Result<(), PlanError<SimError>> =
                    files.ledger.relocate_extent(files.writer, plan, &old);
                record.unwrap();
                edit(files, plan, 2, |_, items| items[0].0.logical = 40);
                let all = claim_at(files, plan, 2, 40);
                let mut convert = |from, blocks| {
                    let claim = all.part(from, blocks).unwrap();
                    files
                        .ledger
                        .convert_extent(files.device, files.writer, plan, &claim)
                };
                for (from, blocks) in [(0, 12), (3, 2), (4, 1)] {
                    let refused = convert(from, blocks);
                    assert!(
                        matches!(refused, Err(PlanError::Data { .. })),
                        "{refused:?}"
                    );
                }
                assert_eq!(convert(0, 4), Ok(()));
                Err(FileError::NotRegular)
            });
            assert!(!b.w.writer.is_stopped());
        });
    }
}

/// The committed inode is damaged where the evidence has to come from, behind
/// the plan's own version of its block. That stops the group.
#[test]
fn damage_behind_the_evidence_stops_the_group() {
    for mode in MODES {
        for damaged in [false, true] {
            let (image, ctx) = prepared(mode, &[reserve(0, 12)]);
            with(&image, &ctx, mode, |b| {
                let (leaf, level) = b.w.state().inode_root;
                assert_eq!(level, 0);
                let _: Result<(), _> = b.plan(|files, plan, _| {
                    edit(files, plan, 2, |_, items| items[0].0.blocks = 6);
                    let claim = claim_at(files, plan, 2, 0);
                    if damaged {
                        files.device.write(leaf, &[0xa5; 4096]).unwrap();
                    }
                    let result =
                        files
                            .ledger
                            .convert_extent(files.device, files.writer, plan, &claim);
                    if damaged {
                        let found = matches!(result, Err(PlanError::View(ViewError::Structure(_))));
                        assert!(found, "{result:?}");
                    } else {
                        assert_eq!(result, Ok(()));
                    }
                    Err(FileError::NotRegular)
                });
                assert_eq!(b.w.writer.is_stopped(), damaged);
            });
        }
    }
}

/// Each read of the search for evidence fails once and decides nothing.
#[test]
fn the_search_for_evidence_survives_failed_reads() {
    let mut retried = 0;
    for mode in MODES {
        let homes = [reserve(0, 12), write(4, 1), write(8, 1)];
        let (image, ctx) = prepared(mode, &homes);
        for (legal, from) in [(true, 1), (false, 4)] {
            for skip in 0.. {
                let mut sim = Simulator::reopen(image.clone());
                let end = with_device(&mut sim, &ctx, mode, |b| {
                    let mut end = false;
                    let _: Result<(), _> = b.plan(|files, plan, _| {
                        edit(files, plan, 2, |_, items| {
                            let blocks = items.iter().map(|i| i.0.blocks).sum();
                            items.truncate(1);
                            items[0].0.blocks = blocks;
                            unwritten(&mut items[0]);
                        });
                        let claim = claim_at(files, plan, 2, 0).part(from, 1).unwrap();
                        let at = files.device.trace().len();
                        files
                            .device
                            .inject_at(at + skip, Fault::Io(Edge::Before))
                            .unwrap();
                        let convert = |plan: &mut Plan<'_, Heap>, files: &mut Tools<'_, '_, '_, '_, Simulator>| {
                            files
                                .ledger
                                .convert_extent(files.device, files.writer, plan, &claim)
                        };
                        let mut result = convert(plan, files);
                        if matches!(result, Err(PlanError::View(ViewError::Read { .. }))) {
                            assert!(plan.converted().is_empty());
                            retried += 1;
                            result = convert(plan, files);
                        } else {
                            end = true;
                            assert!(files.device.trace().len() - at <= skip);
                        }
                        assert_eq!(result.is_ok(), legal, "{result:?}");
                        Err(FileError::NotRegular)
                    });
                    assert!(!b.w.writer.is_stopped());
                    end
                });
                if end {
                    break;
                }
            }
        }
    }
    println!("EVIDENCE,failed reads={retried}");
}

/// Change the block count of file 2.
fn miscount(image: &Image, ctx: &Context, blocks: u64) -> Image {
    let (root, level) = state_of(image, ctx).inode_root;
    assert_eq!(level, 0);
    poke(image, root, |page| {
        set_record(page, 2, |r| {
            r[48..56].copy_from_slice(&blocks.to_le_bytes());
        });
        seal(page);
    })
}

/// Three one-block extents at 0, 2 and 4 in a tree with one leaf: four blocks.
fn three(mode: Mode) -> (Image, Context) {
    let (image, ctx) = started(300, mode, 2);
    let first = ctx.group.data_start() + 60;
    let items = (0..3).map(|i| (2 * i, first + 5 * i, 1, true)).collect();
    let top = ctx.group.end() - 1;
    let image = graft(&image, &ctx, 2, 5 * BLOCK, &Shape::Leaf(0, items), top);
    assert_eq!(state_of(&image, &ctx).inodes[&2].blocks, 4);
    (image, ctx)
}

/// The count is one too high. No operation may put it into a record that the
/// next lookup rejects. The committed state is wrong, so the group stops, also
/// if the plan has other edits of the caller. Each failed read decides nothing.
#[test]
fn a_wrong_count_is_found_when_the_mapping_returns_to_the_inode() {
    let ops = [
        ("punch", FileOp::Punch(4 * BLOCK, BLOCK)),
        ("truncate", FileOp::Truncate(3 * BLOCK)),
        ("truncate to zero", FileOp::Truncate(0)),
        ("punch everything", FileOp::Punch(0, 5 * BLOCK)),
    ];
    let mut retried = 0;
    for mode in MODES {
        let (image, ctx) = three(mode);
        let bad = miscount(&image, &ctx, 5);
        for (what, op) in &ops {
            // The healthy control, also after a power loss.
            let (state, healthy) = with(&image, &ctx, mode, |b| {
                b.learn(2);
                b.checked(2, op);
                b.w.state()
            });
            assert_eq!(state.files[&2].tree_blocks, 0);
            survives(&healthy, &ctx, &state);
            for (pinned, unrelated) in [(false, false), (true, false), (false, true), (true, true)]
            {
                for fail in [None].into_iter().chain((0..).map(Some)) {
                    let mut sim = Simulator::reopen(bad.clone());
                    let (result, hit) = with_device(&mut sim, &ctx, mode, |b| {
                        if pinned {
                            // The wrong record is in a pin, not only at home.
                            b.run(3, &write(7, 1)).unwrap();
                        }
                        let mut go = |fail: Option<usize>| {
                            let mut hit = false;
                            let result = b.plan(|files, plan, open| {
                                if unrelated {
                                    edit(files, plan, 3, |_, _| {});
                                }
                                let at = files.device.trace().len();
                                if let Some(skip) = fail {
                                    let fault = Fault::Io(Edge::Before);
                                    files.device.inject_at(at + skip, fault).unwrap();
                                }
                                let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                                let result = step(files, plan, file, op, 9);
                                hit = fail.is_some_and(|s| files.device.trace().len() > at + s);
                                result
                            });
                            (result, hit)
                        };
                        let (mut result, hit) = go(fail);
                        if hit && !b.w.writer.is_stopped() {
                            retried += 1;
                            assert!(result.is_err());
                            result = b.plan(|files, plan, open| {
                                if unrelated {
                                    edit(files, plan, 3, |_, _| {});
                                }
                                let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                                step(files, plan, file, op, 9)
                            });
                        }
                        if result.is_ok() {
                            let next = b.read(2, 0, 1);
                            println!("COUNT,{what},{mode:?},published,then {next:?}");
                        }
                        let error = structure(result.unwrap_err());
                        assert_eq!(error.map(|e| e.field), Some(Field::Blocks), "{what}");
                        assert!(b.w.writer.is_stopped(), "{what}");
                        ((), hit)
                    });
                    let () = result;
                    if fail.is_some() && !hit {
                        break;
                    }
                }
            }
        }
    }
    println!("COUNT,failed reads={retried}");
}

/// The caller's own edit makes the count wrong, too high or too low. The
/// operation fails, and the healthy group goes on.
#[test]
fn a_wrong_count_of_the_plan_stays_with_the_plan() {
    for mode in MODES {
        let (image, ctx) = three(mode);
        let before = state_of(&image, &ctx);
        with(&image, &ctx, mode, |b| {
            for (blocks, op) in [
                (5, FileOp::Punch(4 * BLOCK, BLOCK)),
                (3, FileOp::Punch(4 * BLOCK, BLOCK)),
                (5, FileOp::Truncate(0)),
                (3, FileOp::Truncate(0)),
            ] {
                let result = b.plan(|files, plan, open| {
                    edit(files, plan, 2, |record, _| record.blocks = blocks);
                    let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                    step(files, plan, file, &op, 9)
                });
                if result.is_ok() {
                    println!("COUNT,count {blocks} of the plan,{mode:?},published");
                }
                let error = structure(result.unwrap_err()).unwrap();
                assert_eq!(error.field, Field::Blocks);
                assert!(!b.w.writer.is_stopped());
                assert!(b.w.state() == before);
            }
            b.learn(2);
            b.checked(2, &FileOp::Punch(4 * BLOCK, BLOCK));
        });
    }
}

/// A tree that stays has a block per level and one mapped block at least.
/// Losing leaves must not leave a count below that.
#[test]
fn a_tree_keeps_its_least_count() {
    let (image, ctx) = started(300, PLAIN, 1);
    let first = ctx.group.data_start() + 60;
    let leaf = |i: u64| {
        let items = (0..3).map(|j| (8 * i + 2 * j, first + 3 * i + j, 1, true));
        Shape::Leaf(8 * i, items.collect())
    };
    let shape = stacked((0..3).map(leaf).collect(), 4);
    let top = ctx.group.end() - 1;
    let image = graft(&image, &ctx, 2, 24 * BLOCK, &shape, top);
    assert_eq!(state_of(&image, &ctx).inodes[&2].blocks, 13);
    // One leaf and three blocks remain: four in truth. The false counts leave
    // one and none, and the least for a tree of one leaf is two. The third cut
    // takes one block and no leaf, and leaves two where two levels need three.
    for (blocks, size) in [(9, 8), (10, 8), (3, 20)] {
        let bad = miscount(&image, &ctx, blocks);
        with(&bad, &ctx, PLAIN, |b| {
            let result = b.plan(|files, plan, open| {
                let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                step(files, plan, file, &FileOp::Truncate(size * BLOCK), 9)
            });
            if result.is_ok() {
                println!("COUNT,least count,{blocks},then {:?}", b.read(2, 0, 1));
            }
            assert_eq!(structure(result.unwrap_err()).unwrap().field, Field::Blocks);
            assert!(b.w.writer.is_stopped());
        });
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Evidence for one mapping is none for another. A plan has written into
//! unwritten blocks of file 2, and then the caller's edit names the same blocks
//! in another file, at another place or with other generations.

use crate::{
    bench::{MODES, Mode, id, started, step, survives, with},
    evidence::{Items, claim_at, edit, is_data, prepared, reserve, unwritten, write},
    model::{BLOCK, FileOp},
};
use astrafs_core::format2::{
    Context, alloc::PlanError, inode::InodeRecord, mapping::State, query::OpenFile,
};
use astrafs_simulator::{Image, SimError};

/// What the edit makes of the item of file 2 that the plan has just written.
type Change = fn(&mut InodeRecord, &mut Items);

/// Digests of `blocks` written blocks that nobody reads.
fn written(items: &mut Items, i: usize, sequence: u64) {
    items[i].0.state = State::Written;
    items[i].0.data_generation = sequence;
    items[i].1 = vec![0; items[i].0.blocks as usize];
}

/// How an item names the converted blocks.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Named {
    /// Unwritten, as before the plan.
    Unwritten,
    /// Written by this plan.
    Written,
    /// Unwritten blocks that this plan has allocated.
    New,
    /// The same with contents.
    NewWritten,
}

/// File 3 names a block that the plan has converted for file 2. Neither a write
/// nor zeros may touch it for that.
#[test]
fn another_owner_cannot_use_the_evidence() {
    let mut accepted = 0;
    for mode in MODES {
        let (image, ctx) = prepared(mode, &[reserve(0, 12)]);
        let integrity = ctx.features.integrity();
        for named in [
            Named::Unwritten,
            Named::Written,
            Named::New,
            Named::NewWritten,
        ] {
            // At another logical block than in file 2, and at the same one.
            for (public, zeroed, place) in [
                (false, false, 0),
                (true, false, 0),
                (false, true, 0),
                (false, false, 4),
                (true, false, 4),
                (false, true, 4),
            ] {
                for op in [
                    write(place, 1),
                    FileOp::Write(place * BLOCK + 9, vec![1; 9]),
                    FileOp::Zero(place * BLOCK, BLOCK, true),
                ] {
                    if matches!(op, FileOp::Zero(..))
                        && matches!(named, Named::Unwritten | Named::New)
                    {
                        // Nothing to do.
                        continue;
                    }
                    with(&image, &ctx, mode, |b| {
                        let before = b.w.state();
                        let mut step_done = false;
                        let result = b.plan(|files, plan, open| {
                            let sequence = plan.sequence();
                            let (start, generation) = {
                                let claim = claim_at(files, plan, 2, 0);
                                (claim.start(), claim.allocation_generation())
                            };
                            if public {
                                let claim = claim_at(files, plan, 2, 0).part(4, 2).unwrap();
                                let done: Result<(), PlanError<SimError>> = files
                                    .ledger
                                    .convert_extent(files.device, files.writer, plan, &claim);
                                done.unwrap();
                            }
                            let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                            step(files, plan, file, &write(4, 2), 9)?;
                            if zeroed {
                                // No page of file 2 is left, only the evidence.
                                let zero = FileOp::Zero(4 * BLOCK, 2 * BLOCK, true);
                                step(files, plan, file, &zero, 9)?;
                            }
                            edit(files, plan, 3, |_, items| {
                                items.truncate(1);
                                items[0].0.logical = place;
                                items[0].0.physical = start + 4;
                                items[0].0.blocks = 2;
                                items[0].0.allocation_generation = generation;
                                match named {
                                    Named::Unwritten | Named::New => unwritten(&mut items[0]),
                                    _ => written(items, 0, sequence),
                                }
                                if matches!(named, Named::New | Named::NewWritten) {
                                    items[0].0.allocation_generation = sequence;
                                }
                                if !integrity {
                                    items[0].1.clear();
                                }
                            });
                            let file = open.entry(3).or_insert_with(|| OpenFile::new(id(3)));
                            let result = step(files, plan, file, &op, 9);
                            step_done = result.is_ok();
                            result
                        });
                        if step_done {
                            accepted += 1;
                            let bytes = op.length();
                            println!(
                                "REUSED,{named:?},{mode:?},public={public},zeroed={zeroed},place={place},{bytes},commit={result:?}"
                            );
                        } else {
                            assert!(result.is_err_and(|e| is_data(&e)));
                            assert!(!b.w.writer.is_stopped());
                            assert!(b.w.state() == before);
                            b.learn(2);
                            b.learn(3);
                            b.checked(2, &write(4, 2));
                            b.checked(3, &write(0, 2));
                        }
                    });
                }
            }
        }
    }
    assert_eq!(accepted, 0);
}

/// The same file names its converted block with other generations or at another
/// place, without a record of a move.
#[test]
fn a_changed_mapping_cannot_use_the_evidence() {
    fn at(items: &Items, logical: u64) -> usize {
        items.iter().position(|i| i.0.logical == logical).unwrap()
    }
    let older: Change = |_, items| {
        let i = at(items, 4);
        unwritten(&mut items[i]);
        items[i].0.allocation_generation -= 1;
    };
    let older_written: Change = |_, items| {
        let i = at(items, 4);
        items[i].0.allocation_generation -= 1;
    };
    let new: Change = |_, items| {
        let i = at(items, 4);
        items[i].0.allocation_generation = items[i].0.data_generation;
    };
    let new_unwritten: Change = |_, items| {
        let i = at(items, 4);
        items[i].0.allocation_generation = items[i].0.data_generation;
        unwritten(&mut items[i]);
    };
    let moved: Change = |_, items| {
        let mut item = items.remove(at(items, 4));
        unwritten(&mut item);
        item.0.logical = 40;
        items.push(item);
    };
    let moved_written: Change = |_, items| {
        let mut item = items.remove(at(items, 4));
        item.0.logical = 40;
        items.push(item);
    };
    // The next blocks of the extent, of which one has evidence.
    let shifted: Change = |_, items| {
        let i = at(items, 4);
        unwritten(&mut items[i]);
        items[i].0.physical += 1;
        items[i].0.blocks = 1;
    };
    let mut accepted = 0;
    for mode in MODES {
        let homes = [reserve(0, 12), write(20, 1), write(30, 1)];
        let (image, ctx) = prepared(mode, &homes);
        for (what, change, at) in [
            ("older allocation", older, 4),
            ("older allocation, written", older_written, 4),
            ("new allocation", new_unwritten, 4),
            ("new allocation, written", new, 4),
            ("moved", moved, 40),
            ("moved, written", moved_written, 40),
            ("another block of the evidence", shifted, 4),
        ] {
            with(&image, &ctx, mode, |b| {
                let before = b.w.state();
                let mut step_done = false;
                let result = b.plan(|files, plan, open| {
                    let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                    step(files, plan, file, &write(4, 2), 9)?;
                    edit(files, plan, 2, change);
                    let result = step(files, plan, file, &write(at, 1), 9);
                    step_done = result.is_ok();
                    result
                });
                if step_done {
                    accepted += 1;
                    println!("REUSED,{what},{mode:?},commit={result:?}");
                } else {
                    assert!(result.is_err_and(|e| is_data(&e)), "{what}");
                    assert!(!b.w.writer.is_stopped());
                    assert!(b.w.state() == before);
                    b.learn(2);
                    b.checked(2, &write(4, 2));
                }
            });
        }
    }
    assert_eq!(accepted, 0);
}

/// Conversions that are repeated, also in parts, over several committed items
/// and while the mapping moves between the inode and a tree.
#[test]
fn repeated_conversions_keep_working() {
    let zero = |at: u64, n: u64| FileOp::Zero(at * BLOCK, n * BLOCK, true);
    let homes = [
        vec![reserve(0, 12)],
        // Several committed items, the last from another transaction.
        vec![reserve(0, 12), write(5, 1), reserve(12, 6)],
        vec![reserve(0, 12), write(20, 1), write(30, 1)],
    ];
    let plans = [
        vec![write(1, 1), zero(1, 1), write(1, 1)],
        vec![write(1, 6), zero(2, 3), write(3, 1), write(0, 12)],
        // Into a tree and back into the inode, then the same again.
        vec![
            write(1, 1),
            write(4, 1),
            write(7, 1),
            write(10, 1),
            zero(0, 12),
            write(1, 1),
            write(4, 1),
            write(7, 1),
            FileOp::Write(3 * BLOCK + 5, vec![8; 9000]),
        ],
        vec![
            FileOp::Write(2 * BLOCK + 9, vec![5; 100]),
            FileOp::Write(2 * BLOCK + 99, vec![6; 100]),
            FileOp::Write(BLOCK + 99, vec![7; 9000]),
            zero(0, 18),
            write(0, 18),
        ],
        vec![
            write(0, 12),
            FileOp::Punch(3 * BLOCK, 2 * BLOCK),
            write(2, 5),
        ],
    ];
    for mode in MODES {
        for homes in &homes {
            let (image, ctx) = prepared(mode, homes);
            for ops in &plans {
                let (state, image) = with(&image, &ctx, mode, |b| {
                    b.learn(2);
                    let before = b.w.state();
                    let old = b.models[&2].clone();
                    let mut model = old.clone();
                    b.plan(|files, plan, open| {
                        model = old.clone();
                        let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                        for op in ops {
                            let mut left = op.clone();
                            loop {
                                let done = step(files, plan, file, &left, 9)?;
                                model.apply(&left, done, plan.sequence());
                                let mut out = vec![0; model.size as usize];
                                files.read(Some(plan), file, 0, &mut out)?;
                                assert!(out == model.bytes(0, out.len()));
                                if done == left.length() {
                                    break;
                                }
                                assert!(done > 0);
                                left = left.after(done);
                            }
                        }
                        Ok(())
                    })
                    .unwrap();
                    b.models.insert(2, model);
                    b.check(&before)
                });
                let image = survives(&image, &ctx, &state);
                let ((), image) = with(&image, &ctx, mode, |b| {
                    b.w.checkpoint();
                });
                survives(&image, &ctx, &state);
            }
        }
    }
}

/// A recorded move keeps the evidence, for each of its blocks and also when the
/// move comes after the first write. The public call and an operation share it.
#[test]
fn a_recorded_move_keeps_the_evidence() {
    for mode in MODES {
        for first in [false, true] {
            let (image, ctx) = prepared(mode, &[reserve(0, 12)]);
            let (state, image) = with(&image, &ctx, mode, |b| {
                let done = b.plan(|files, plan, open| {
                    let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                    if first {
                        step(files, plan, file, &write(3, 4), 9)?;
                        step(files, plan, file, &FileOp::Zero(0, 12 * BLOCK, true), 9)?;
                    }
                    let old = claim_at(files, plan, 2, 0);
                    assert_eq!(old.blocks(), 12);
                    let record: Result<(), PlanError<SimError>> =
                        files.ledger.relocate_extent(files.writer, plan, &old);
                    record.unwrap();
                    edit(files, plan, 2, |_, items| items[0].0.logical = 40);
                    if !first {
                        let claim = claim_at(files, plan, 2, 40).part(2, 6).unwrap();
                        let done: Result<(), PlanError<SimError>> =
                            files
                                .ledger
                                .convert_extent(files.device, files.writer, plan, &claim);
                        done.unwrap();
                    }
                    for op in [
                        write(43, 2),
                        FileOp::Zero(44 * BLOCK, BLOCK, true),
                        write(42, 6),
                        FileOp::Write(43 * BLOCK + 7, vec![3; 100]),
                    ] {
                        let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                        assert_eq!(step(files, plan, file, &op, 9)?, op.length());
                    }
                    Ok(old.start())
                });
                let start = done.unwrap();
                let state = b.w.state();
                for (at, cell) in &state.files[&2].cells {
                    assert_eq!(cell.physical, start + at - 40);
                    assert_eq!(cell.written != 0, (42..48).contains(at));
                }
                state
            });
            survives(&image, &ctx, &state);
        }
    }
}

/// The search for evidence runs once for a mapping, and only if the plan has staged
/// an inode leaf or the anchor, no matter for which file.
#[test]
fn repeated_conversions_search_once() {
    for mode in MODES {
        let homes = [reserve(0, 12), write(20, 1), write(30, 1)];
        let (image, ctx) = prepared(mode, &homes);
        let reads = |other: bool, at: u64| {
            with(&image, &ctx, mode, |b| {
                b.plan(|files, plan, open| {
                    if other {
                        let file = open.entry(3).or_insert_with(|| OpenFile::new(id(3)));
                        step(files, plan, file, &write(0, 1), 9)?;
                    }
                    let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                    let mut cost = |op: &FileOp| {
                        let from = files.device.trace().len();
                        step(files, plan, file, op, 9)?;
                        Ok(files.device.trace().len() - from)
                    };
                    // Twice, zeros, twice again.
                    let zero = FileOp::Zero(at * BLOCK, 2 * BLOCK, true);
                    let ops = [&write(at, 2), &write(at, 2), &zero, &write(at, 2)];
                    ops.into_iter()
                        .map(&mut cost)
                        .collect::<Result<Vec<_>, _>>()
                })
                .unwrap()
            })
            .0
        };
        let (alone, after) = (reads(false, 4), reads(true, 4));
        // New blocks need no evidence.
        let (hole, hole_after) = (reads(false, 14), reads(true, 14));
        println!("EVIDENCE READS,{mode:?},{alone:?},{after:?},holes={hole:?},{hole_after:?}");
        assert_eq!(alone[1..], hole[1..], "found again without a read");
        assert_eq!(after[1..], hole_after[1..]);
    }
}

/// Two extents that lie next to each other on the device, of one transaction:
/// blocks 0 and 1 of file 2 with 10 and 11, or 0 to 3 with 4 to 7 of file 3.
fn adjacent(mode: Mode, owners: bool) -> (Image, Context) {
    let (image, ctx) = started(300, mode, 2);
    let ((), image) = with(&image, &ctx, mode, |b| {
        let parts = if owners {
            [(2, reserve(0, 4)), (3, reserve(4, 4))]
        } else {
            [(2, reserve(0, 2)), (2, reserve(10, 2))]
        };
        b.plan(|files, plan, open| {
            for (number, op) in &parts {
                let file = open
                    .entry(*number)
                    .or_insert_with(|| OpenFile::new(id(*number)));
                step(files, plan, file, op, 7)?;
            }
            Ok(())
        })
        .unwrap();
        b.w.checkpoint();
        let state = b.w.state();
        let at = |file: u64, block: u64| state.files[&file].cells[&block].physical;
        if owners {
            assert_eq!(at(3, 4), at(2, 3) + 1);
        } else {
            assert_eq!(at(2, 10), at(2, 1) + 1);
        }
    });
    (image, ctx)
}

/// Evidence for two mappings does not grow together, however well the blocks fit.
#[test]
fn evidence_of_neighbors_stays_apart() {
    for mode in MODES {
        for owners in [false, true] {
            let (image, ctx) = adjacent(mode, owners);
            with(&image, &ctx, mode, |b| {
                let result = b.plan(|files, plan, open| {
                    let parts = if owners {
                        [(2, write(0, 4)), (3, write(4, 4))]
                    } else {
                        [(2, write(0, 2)), (2, write(10, 2))]
                    };
                    let start = claim_at(files, plan, 2, 0).start();
                    for (number, op) in &parts {
                        let file = open
                            .entry(*number)
                            .or_insert_with(|| OpenFile::new(id(*number)));
                        step(files, plan, file, op, 9)?;
                    }
                    assert_eq!(plan.converted().len(), 2);
                    // The second extent goes on where the first one of file 2 ends.
                    let end = if owners { 4 } else { 2 };
                    edit(files, plan, 2, |record, items| {
                        items.truncate(1);
                        record.blocks = items[0].0.blocks.into();
                        unwritten(&mut items[0]);
                        items[0].0.logical = end;
                        items[0].0.physical = start + end;
                    });
                    let file = open.get_mut(&2).unwrap();
                    step(files, plan, file, &write(end, 1), 9)
                });
                assert!(result.as_ref().is_err_and(is_data), "{owners}: {result:?}");
                assert!(!b.w.writer.is_stopped());
            });
        }
    }
}

/// The record of a move speaks for its own blocks alone, and the evidence is
/// found through it without another search.
#[test]
fn evidence_ends_with_the_record_of_a_move() {
    for mode in MODES {
        for recorded in [1, 2] {
            let (image, ctx) = prepared(mode, &[reserve(0, 12)]);
            with(&image, &ctx, mode, |b| {
                let result = b.plan(|files, plan, open| {
                    let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                    step(files, plan, file, &write(4, 2), 9)?;
                    let old = claim_at(files, plan, 2, 4).part(0, recorded).unwrap();
                    let record: Result<(), PlanError<SimError>> =
                        files.ledger.relocate_extent(files.writer, plan, &old);
                    record.unwrap();
                    edit(files, plan, 2, |_, items| {
                        let i = items.iter().position(|i| i.0.logical == 4).unwrap();
                        let mut item = items.remove(i);
                        item.0.logical = 40;
                        items.push(item);
                    });
                    let from = files.device.trace().len();
                    let done = step(files, plan, file, &write(40, 2), 9)?;
                    let reads = files.device.trace().len() - from;
                    assert_eq!(done, u64::from(recorded) * BLOCK);
                    if recorded == 2 {
                        assert!(reads <= 1, "{reads} reads");
                        return Ok(done);
                    }
                    step(files, plan, file, &write(41, 1), 9)
                });
                if recorded == 2 {
                    result.unwrap();
                } else {
                    assert!(result.is_err_and(|e| is_data(&e)));
                }
                assert!(!b.w.writer.is_stopped());
            });
        }
    }
}

/// One claim over two committed extents needs two entries. If the table holds
/// one, the call keeps neither.
#[test]
fn a_full_table_keeps_no_part_of_a_claim() {
    for mode in MODES {
        let (image, ctx) = adjacent(mode, false);
        for entries in [1, 2] {
            with(&image, &ctx, mode, |b| {
                b.w.sheets.converted.truncate(entries);
                b.plan(|files, plan, _| {
                    let second = claim_at(files, plan, 2, 10);
                    let record: Result<(), PlanError<SimError>> =
                        files.ledger.relocate_extent(files.writer, plan, &second);
                    record.unwrap();
                    edit(files, plan, 2, |_, items| {
                        items.truncate(1);
                        items[0].0.blocks = 4;
                    });
                    let claim = claim_at(files, plan, 2, 0);
                    let done: Result<(), PlanError<SimError>> =
                        files
                            .ledger
                            .convert_extent(files.device, files.writer, plan, &claim);
                    if entries == 2 {
                        done.unwrap();
                        assert_eq!(plan.converted().len(), 2);
                    } else {
                        assert!(matches!(done, Err(PlanError::Resource(_))), "{done:?}");
                        assert!(plan.converted().is_empty());
                    }
                    Ok(())
                })
                .unwrap();
            });
        }
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What a commit takes from a caller that has edited its staged mappings last. No
//! operation of the plan sees them again, so the commit itself has to hold them
//! against the blocks that the plan has allocated, converted and released.

use crate::{
    bench::{Bench, DATA_CHECK, MODES, Mode, Tools, id, started, step, survives, with},
    desk::Sheets,
    evidence::{Items, claim_at, edit, is_data, mapping_of, prepared, reserve, unwritten, write},
    model::{BLOCK, FileOp},
    rig::Heap,
    world::State as Group,
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        alloc::{Need, Plan, PlanError},
        files::Files,
        inode::InodeRecord,
        journal::writer::Clean,
        mapping::{Binding, Item},
        query::{FileData, OpenFile},
        view::Counts,
    },
};
use astrafs_simulator::{Image, Operation, SimError, Simulator};
use std::collections::BTreeMap;

type On<'n, 'a, 'l, 'd> = Tools<'n, 'a, 'l, 'd, Simulator>;
type Change = fn(&mut On<'_, '_, '_, '_>, &mut Plan<'_, Heap>);
type Commit = Result<(), PlanError<SimError>>;

fn at(items: &Items, logical: u64) -> usize {
    items.iter().position(|i| i.0.logical == logical).unwrap()
}

/// Edit file 2.
fn two(
    files: &mut On<'_, '_, '_, '_>,
    plan: &mut Plan<'_, Heap>,
    change: impl FnOnce(&mut InodeRecord, &mut Items),
) {
    edit(files, plan, 2, change);
}

/// Put an item into file 3, behind all others.
fn three(files: &mut On<'_, '_, '_, '_>, plan: &mut Plan<'_, Heap>, item: (Item, Vec<u64>)) {
    edit(files, plan, 3, |_, items| {
        let mut item = item;
        item.0.logical = 90;
        items.push(item);
    });
}

fn item_of(
    files: &mut On<'_, '_, '_, '_>,
    plan: &Plan<'_, Heap>,
    logical: u64,
) -> (Item, Vec<u64>) {
    let mut view = plan.view(files.device, files.writer).unwrap();
    let items = mapping_of(&mut view, 2).1;
    let i = at(&items, logical);
    items[i].clone()
}

/// The blocks that both files call written by this plan.
fn new_blocks(
    files: &mut On<'_, '_, '_, '_>,
    plan: &Plan<'_, Heap>,
    pages: &mut BTreeMap<u64, Block>,
) {
    let sequence = plan.sequence();
    let mut wanted = Vec::new();
    for number in [2, 3] {
        let mut view = plan.view(files.device, files.writer).unwrap();
        for (item, _) in mapping_of(&mut view, number).1 {
            if item.data_generation == sequence {
                wanted.extend((0..u64::from(item.blocks)).map(|j| item.physical + j));
            }
        }
    }
    pages.retain(|b, _| wanted.contains(b));
    for block in wanted {
        pages.entry(block).or_insert([block as u8; 4096]);
    }
}

/// Bind the digests to what the items say now, so that only the ownership can be
/// wrong.
fn bind(files: &mut On<'_, '_, '_, '_>, plan: &mut Plan<'_, Heap>, pages: &BTreeMap<u64, Block>) {
    let ctx = *plan.view(files.device, files.writer).unwrap().context();
    if !ctx.features.integrity() {
        return;
    }
    let sequence = plan.sequence();
    for number in [2, 3] {
        edit(files, plan, number, |record, items| {
            for (item, digests) in items.iter_mut() {
                if item.data_generation != sequence {
                    continue;
                }
                let one = |j: u32| {
                    let owner = (record.number, record.generation);
                    let binding = Binding::for_item(&ctx, owner.0, owner.1, item, j).unwrap();
                    binding.digest(&pages[&(item.physical + u64::from(j))])
                };
                *digests = (0..item.blocks).map(one).collect();
            }
        });
    }
}

/// One plan of `ops` on file 2 and then `change`, and nothing after it. The data
/// is just what the final mappings call new.
fn attempt(b: &mut Bench<'_, '_, '_, '_, Simulator>, ops: &[FileOp], change: Change) -> Commit {
    let w = &mut *b.w;
    let mut plan = w
        .ledger
        .begin(w.device, w.writer, w.sheets.storage(), &Need::default())
        .unwrap();
    let mut data = FileData::new(&mut b.heap, &mut b.table);
    let mut files = Files {
        device: &mut *w.device,
        writer: &*w.writer,
        ledger: &mut *w.ledger,
        work: &mut *b.work,
        data: &mut data,
        order: w.order,
        counts: Counts::default(),
    };
    let mut file = OpenFile::new(id(2));
    for op in ops {
        let done = step(&mut files, &mut plan, &mut file, op, 9).unwrap();
        assert_eq!(done, op.length());
    }
    let mut pages: BTreeMap<u64, Block> = files.data.blocks().map(|(b, p)| (b, *p)).collect();
    change(&mut files, &mut plan);
    new_blocks(&mut files, &plan, &mut pages);
    bind(&mut files, &mut plan, &pages);
    let blocks: Vec<_> = pages.iter().map(|(b, p)| (*b, p)).collect();
    let from = w.device.trace().len();
    let result = w
        .ledger
        .commit(w.device, w.writer, &mut plan, &blocks, w.order);
    if result.is_err() {
        let trace = &w.device.trace()[from..];
        let quiet = |o: &Operation| matches!(o, Operation::Read { .. });
        assert!(trace.iter().all(quiet), "{result:?}: {trace:?}");
        assert!(!w.writer.is_stopped(), "{result:?}");
    }
    w.ledger.abort(plan);
    result.map(|_| ())
}

struct Case {
    what: &'static str,
    ops: Vec<FileOp>,
    change: Change,
}

fn case(what: &'static str, ops: &[FileOp], change: Change) -> Case {
    Case {
        what,
        ops: ops.to_vec(),
        change,
    }
}

fn homes() -> [FileOp; 5] {
    [
        reserve(0, 12),
        write(20, 1),
        write(30, 1),
        write(34, 1),
        write(37, 1),
    ]
}

/// The edits that must not reach the device. File 2 has the committed unwritten
/// blocks 0 to 11.
fn wrong() -> Vec<Case> {
    let one = [write(4, 2)];
    let apart = [write(2, 1), write(8, 1)];
    let fresh = [reserve(50, 3)];
    vec![
        // One written conversion under another name.
        case("older allocation", &one, |f, p| {
            two(f, p, |_, x| {
                let i = at(x, 4);
                x[i].0.allocation_generation -= 1;
            });
        }),
        case("moved, not recorded", &one, |f, p| {
            two(f, p, |_, x| {
                let mut item = x.remove(at(x, 4));
                item.0.logical = 40;
                x.push(item);
            });
        }),
        case("as a new allocation", &one, |f, p| {
            two(f, p, |_, x| {
                let i = at(x, 4);
                x[i].0.allocation_generation = x[i].0.data_generation;
            });
        }),
        case("another file", &one, |f, p| {
            let item = item_of(f, p, 4);
            two(f, p, |_, x| {
                x.remove(at(x, 4));
            });
            three(f, p, item);
        }),
        case("two conversions change places", &apart, |f, p| {
            two(f, p, |_, x| {
                let (i, j) = (at(x, 2), at(x, 8));
                let first = x[i].0.physical;
                x[i].0.physical = x[j].0.physical;
                x[j].0.physical = first;
            });
        }),
        case(
            "one block further, half of it converted",
            &[write(4, 2), write(7, 1)],
            |f, p| {
                two(f, p, |_, x| {
                    // Blocks 5 and 6 of the extent at 4 and 5: 6 has no evidence.
                    let i = at(x, 4);
                    x[i].0.physical += 1;
                });
            },
        ),
        case("a recorded move that ends elsewhere", &one, |f, p| {
            let old = claim_at(f, p, 2, 4).part(0, 1).unwrap();
            let done: Commit = f.ledger.relocate_extent(f.writer, p, &old);
            done.unwrap();
            two(f, p, |_, x| {
                let mut item = x.remove(at(x, 4));
                item.0.logical = 40;
                x.push(item);
            });
        }),
        case("a conversion with old contents", &one, |f, p| {
            two(f, p, |_, x| {
                let i = at(x, 4);
                x[i].0.data_generation -= 1;
            });
        }),
        case(
            "zeroed again, under another allocation",
            &[write(4, 2), FileOp::Zero(4 * BLOCK, 2 * BLOCK, true)],
            |f, p| {
                two(f, p, |_, x| {
                    let i = at(x, 0);
                    x[i].0.allocation_generation -= 1;
                });
            },
        ),
        // New blocks.
        case("a new extent that nobody allocated", &one, |f, p| {
            let now = p.sequence();
            two(f, p, |_, x| {
                let i = at(x, 0);
                x[i].0.allocation_generation = now;
            });
        }),
        case("past the end of the new blocks", &fresh, |f, p| {
            two(f, p, |_, x| {
                let i = at(x, 50);
                x[i].0.blocks += 1;
            });
        }),
        case("new blocks of an old allocation", &fresh, |f, p| {
            two(f, p, |_, x| {
                let i = at(x, 50);
                x[i].0.allocation_generation -= 1;
            });
        }),
        // One block in two places.
        case("new unwritten blocks in two files", &fresh, |f, p| {
            let item = item_of(f, p, 50);
            three(f, p, item);
        }),
        case("new unwritten blocks twice in one file", &fresh, |f, p| {
            two(f, p, |_, x| {
                let mut item = x[at(x, 50)].clone();
                item.0.logical = 60;
                item.0.physical += 2;
                item.0.blocks = 1;
                x.push(item);
            });
        }),
        case(
            "new written blocks, unwritten in another file",
            &[write(50, 2)],
            |f, p| {
                let mut item = item_of(f, p, 50);
                unwritten(&mut item);
                three(f, p, item);
            },
        ),
        case(
            "new written blocks in two files",
            &[write(50, 2)],
            |f, p| {
                let item = item_of(f, p, 50);
                three(f, p, item);
            },
        ),
        case("a conversion, unwritten in another file", &one, |f, p| {
            let mut item = item_of(f, p, 4);
            unwritten(&mut item);
            three(f, p, item);
        }),
        case("a conversion that stays unwritten too", &one, |f, p| {
            two(f, p, |_, x| {
                let mut item = x[at(x, 4)].clone();
                unwritten(&mut item);
                item.0.logical = 60;
                x.push(item);
            });
        }),
        case("a recorded move to two places", &one, |f, p| {
            let old = claim_at(f, p, 2, 4);
            let done: Commit = f.ledger.relocate_extent(f.writer, p, &old);
            done.unwrap();
            two(f, p, |_, x| {
                let mut item = x.remove(at(x, 4));
                item.0.logical = 40;
                x.push(item.clone());
                unwritten(&mut item);
                item.0.logical = 60;
                x.push(item);
            });
        }),
        case(
            "a released block with its old contents",
            &[FileOp::Punch(20 * BLOCK, BLOCK)],
            |f, p| {
                let block = p.released()[0].0;
                two(f, p, |record, x| {
                    let mut item = x[at(x, 30)].clone();
                    item.0.physical = block;
                    item.0.logical = 60;
                    record.blocks += 1;
                    x.push(item);
                });
            },
        ),
        case("a tree block as file data", &one, |f, p| {
            let mut view = p.view(f.device, f.writer).unwrap();
            let root = view.anchor(&mut [0; 4096]).unwrap().inode_root;
            two(f, p, |_, x| {
                let mut item = x[at(x, 0)].clone();
                item.0.logical = 60;
                item.0.physical = root;
                item.0.blocks = 1;
                x.push(item);
            });
        }),
    ]
}

fn play(mode: Mode, homes: &[FileOp], case: &Case, wrong: bool) -> bool {
    let (image, ctx) = prepared(mode, homes);
    let run = std::panic::AssertUnwindSafe(|| judge(&image, &ctx, mode, case));
    let (result, state) = match std::panic::catch_unwind(run) {
        Ok(done) => done,
        Err(_) => {
            println!("BACKING,{},{mode:?},panic", case.what);
            return false;
        }
    };
    let good = match &result {
        Ok(()) => !wrong,
        Err(error) => wrong && matches!(error, PlanError::Data { .. }),
    };
    println!(
        "BACKING,{},{mode:?},commit={result:?},readable={},good={good}",
        case.what,
        state.is_some()
    );
    good
}

/// The result, and the group if it can be read afterwards and recovered. After a
/// refusal the group goes on.
fn judge(image: &Image, ctx: &Context, mode: Mode, case: &Case) -> (Commit, Option<Group>) {
    let ((result, state), end) = with(image, ctx, mode, |b| {
        let before = b.w.state();
        let result = attempt(b, &case.ops, case.change);
        let state = std::panic::AssertUnwindSafe(|| b.w.state());
        let state = std::panic::catch_unwind(state).ok();
        if result.is_err() {
            assert!(state.as_ref() == Some(&before));
            b.learn(2);
            b.learn(3);
            b.checked(2, &write(4, 2));
            b.checked(3, &write(1, 2));
            b.w.checkpoint();
            return (result, Some(b.w.state()));
        }
        (result, state)
    });
    if let Some(state) = &state {
        survives(&end, ctx, state);
    }
    (result, state)
}

#[test]
fn a_last_edit_cannot_change_the_owner() {
    let mut bad = 0;
    for mode in MODES {
        for case in wrong() {
            bad += usize::from(!play(mode, &homes(), &case, true));
        }
    }
    assert_eq!(bad, 0);
}

/// With the mapping in the inode, where the edit can also change the generation of
/// the file.
#[test]
fn a_last_edit_cannot_change_an_inline_owner() {
    let cases = [
        case("inline, older allocation", &[write(4, 2)], |f, p| {
            two(f, p, |_, x| x[0].0.allocation_generation -= 1);
        }),
        case("inline, another generation", &[write(4, 2)], |f, p| {
            two(f, p, |record, _| record.generation += 1);
        }),
        case("inline, moved", &[write(4, 2)], |f, p| {
            two(f, p, |_, x| x[0].0.logical = 5);
        }),
        case("inline, new twice", &[write(8, 1)], |f, p| {
            let item = item_of(f, p, 8);
            three(f, p, item);
        }),
    ];
    let mut bad = 0;
    for mode in MODES {
        for case in &cases {
            bad += usize::from(!play(mode, &[reserve(4, 2)], case, true));
        }
    }
    assert_eq!(bad, 0);
}

/// What an operation or a caller may do.
#[test]
fn sound_final_mappings_pass() {
    let none: Change = |_, _| ();
    let zero = |at: u64, n: u64| FileOp::Zero(at * BLOCK, n * BLOCK, true);
    let punch = |at: u64, n: u64| FileOp::Punch(at * BLOCK, n * BLOCK);
    let cases = [
        case("a conversion", &[write(4, 2)], none),
        case("one mapping of two", &[write(4, 2), write(6, 3)], none),
        case("one mapping in two", &[write(4, 6), zero(6, 1)], none),
        case(
            "written, zeroed, written",
            &[write(4, 2), zero(4, 2), write(4, 1)],
            none,
        ),
        case("converted and freed", &[write(4, 2), punch(3, 4)], none),
        case(
            "new blocks",
            &[write(50, 3), reserve(60, 4), write(61, 1), punch(50, 1)],
            none,
        ),
        case("copy on write", &[write(20, 1), write(20, 1)], none),
        case(
            "everything",
            &[write(0, 40), zero(3, 30), punch(5, 9)],
            none,
        ),
        case("split by hand", &[write(4, 4)], |f, p| {
            two(f, p, |_, x| {
                let i = at(x, 4);
                let mut rest = x[i].clone();
                x[i].0.blocks = 1;
                x[i].1.truncate(1);
                rest.0.logical += 1;
                rest.0.physical += 1;
                rest.0.blocks -= 1;
                rest.1.truncate(3);
                x.insert(i + 1, rest);
            });
        }),
        case("a recorded move", &[write(4, 2)], |f, p| {
            let old = claim_at(f, p, 2, 4);
            let done: Commit = f.ledger.relocate_extent(f.writer, p, &old);
            done.unwrap();
            two(f, p, |_, x| {
                let mut item = x.remove(at(x, 4));
                item.0.logical = 40;
                x.push(item);
            });
        }),
        case("two moves, one of them before", &[write(4, 1)], |f, p| {
            for logical in [0, 4] {
                let old = claim_at(f, p, 2, logical);
                let done: Commit = f.ledger.relocate_extent(f.writer, p, &old);
                done.unwrap();
            }
            two(f, p, |_, x| {
                for (from, to) in [(4, 44), (0, 40)] {
                    let mut item = x.remove(at(x, from));
                    item.0.logical = to;
                    let i = x.iter().position(|i| i.0.logical > to).unwrap_or(x.len());
                    x.insert(i, item);
                }
            });
        }),
        case("a conversion that is left out", &[write(4, 2)], |f, p| {
            let need = Need::images(4);
            f.ledger.join(f.device, f.writer, p, &need).unwrap();
            let old = claim_at(f, p, 2, 4);
            let done: Commit = f.ledger.release_extent(f.device, f.writer, p, &old);
            done.unwrap();
            two(f, p, |record, x| {
                x.remove(at(x, 4));
                record.blocks -= 2;
            });
        }),
    ];
    let mut bad = 0;
    for mode in MODES {
        for case in &cases {
            bad += usize::from(!play(mode, &homes(), case, false));
        }
    }
    assert_eq!(bad, 0);
}

/// More new blocks than one pass has bits for. The second name of a block is found
/// in every pass, and a single one passes.
#[test]
fn new_blocks_are_counted_past_one_pass() {
    const BLOCKS: u64 = 80_000;
    for mode in MODES {
        let (image, ctx) = crate::bench::clean(4 * 32_224, mode, 2);
        for twice in [None, Some(0), Some(32_767), Some(32_768), Some(BLOCKS - 1)] {
            with(&image, &ctx, mode, |b| {
                let before = b.w.state();
                let result = b.plan(|files, plan, open| {
                    let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                    let done = step(files, plan, file, &reserve(0, BLOCKS), 9)?;
                    assert_eq!(done, BLOCKS * BLOCK);
                    let Some(n) = twice else {
                        return Ok(());
                    };
                    let mut view = plan.view(files.device, files.writer).unwrap();
                    let items = mapping_of(&mut view, 2).1;
                    let of = |i: &&(Item, _)| (i.0.logical..i.0.end()).contains(&n);
                    let mut item = items.iter().find(of).unwrap().clone();
                    item.0.physical += n - item.0.logical;
                    item.0.logical = 7;
                    item.0.blocks = 1;
                    edit(files, plan, 3, |_, items| items.push(item));
                    Ok(())
                });
                if twice.is_none() {
                    result.unwrap();
                    assert_eq!(b.w.state().files[&2].cells.len() as u64, BLOCKS);
                } else {
                    assert!(result.as_ref().is_err_and(is_data), "{twice:?}: {result:?}");
                    assert!(!b.w.writer.is_stopped());
                    assert!(b.w.state() == before);
                }
            });
        }
    }
}

/// One plan with 200 converted blocks, the `n`th in the file, and if the writer
/// asks for a checkpoint, the same plan once more. Returns whether it did.
fn converts(b: &mut Bench<'_, '_, '_, '_, Simulator>, n: u64, wrong: bool) -> (Commit, bool) {
    let w = &mut *b.w;
    let mut plan = w
        .ledger
        .begin(w.device, w.writer, w.sheets.storage(), &Need::default())
        .unwrap();
    let mut data = FileData::new(&mut b.heap, &mut b.table);
    let mut files = Files {
        device: &mut *w.device,
        writer: &*w.writer,
        ledger: &mut *w.ledger,
        work: &mut *b.work,
        data: &mut data,
        order: w.order,
        counts: Counts::default(),
    };
    let mut file = OpenFile::new(id(2));
    let op = write(200 * n, 200);
    let done = step(&mut files, &mut plan, &mut file, &op, 9).unwrap();
    assert_eq!(done, op.length());
    if wrong {
        // One more, in the inode of file 3.
        let mut other = OpenFile::new(id(3));
        step(&mut files, &mut plan, &mut other, &write(40, 1), 9).unwrap();
        edit(&mut files, &mut plan, 3, |_, x| {
            x[0].0.allocation_generation -= 1;
        });
    }
    let blocks: Vec<_> = data.blocks().collect();
    let mut result = w
        .ledger
        .commit(w.device, w.writer, &mut plan, &blocks, w.order);
    let waits = matches!(result, Err(PlanError::CheckpointRequired(_)));
    if waits {
        w.writer.checkpoint(w.device, Clean::Never).unwrap();
        result = w
            .ledger
            .commit(w.device, w.writer, &mut plan, &blocks, w.order);
    }
    w.ledger.abort(plan);
    (result.map(|_| ()), waits)
}

/// A plan that the writer sends to a checkpoint first is committed as it is. A
/// wrong one is refused before that question comes up.
#[test]
fn a_checkpoint_comes_between_the_check_and_the_commit() {
    let mode = DATA_CHECK;
    let (image, ctx) = started(1_600, mode, 2);
    let (state, image) = with(&image, &ctx, mode, |b| {
        b.w.sheets = Sheets::new(250, 256);
        b.run(2, &reserve(0, 900)).unwrap();
        b.run(3, &reserve(40, 1)).unwrap();
        b.w.checkpoint();
        let mut waited = 0;
        for n in 0..4 {
            let before = b.w.state();
            let (refused, _) = converts(b, n, true);
            assert!(
                matches!(refused, Err(PlanError::Data { .. })),
                "{refused:?}"
            );
            assert!(b.w.state() == before);
            let (done, waits) = converts(b, n, false);
            done.unwrap();
            waited += u32::from(waits);
        }
        assert!(waited > 0);
        b.learn(2);
        b.check_reads(2);
        b.w.state()
    });
    survives(&image, &ctx, &state);
}

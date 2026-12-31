// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What a file operation gives back at once. New file data of the same plan is free
//! again as soon as no mapping names it. A new tree block is not, whatever a mapping
//! says that the caller has staged by hand.

use crate::{
    bench::{Bench, MODES, Mode, Opens, Tools, id, started, step, survives, with},
    desk::{Sheets, data},
    evidence::{Items, edit, is_data, mapping_of, reserve, write},
    grove::seal,
    model::{BLOCK, FileOp},
    rig::Heap,
    world::recovered,
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        alloc::{Need, Plan, PlanError, Purpose},
        inode::InodeRecord,
        journal::storage::Pages,
        mapping::{Item, State},
        names::NameError,
        query::{FileData, FileError, OpenFile},
        tree::{BlockClaim, Cursor, Extents, FileMap, Root, extent_root},
        view::Counts,
    },
};
use astrafs_simulator::{Image, SimError, Simulator};
use std::panic::{AssertUnwindSafe, catch_unwind};

type On<'n, 'a, 'l, 'd> = Tools<'n, 'a, 'l, 'd, Simulator>;
type Failed = FileError<SimError>;

const fn is_unfinished(e: &Failed) -> bool {
    matches!(e, FileError::Inode(NameError::Plan(PlanError::Unfinished)))
}

fn punch(at: u64, blocks: u64) -> FileOp {
    FileOp::Punch(at * BLOCK, blocks * BLOCK)
}

/// One operation of the plan, in one chunk.
fn act(
    files: &mut On<'_, '_, '_, '_>,
    plan: &mut Plan<'_, Heap>,
    open: &mut Opens,
    number: u64,
    op: &FileOp,
) -> Result<(), Failed> {
    let file = open
        .entry(number)
        .or_insert_with(|| OpenFile::new(id(number)));
    let done = step(files, plan, file, op, 9)?;
    assert_eq!(done, op.length());
    Ok(())
}

fn tree_of(
    files: &mut On<'_, '_, '_, '_>,
    plan: &Plan<'_, Heap>,
    number: u64,
) -> Option<Root<Extents>> {
    let mut view = plan.view(files.device, files.writer).unwrap();
    match extent_root(&mapping_of(&mut view, number).0).unwrap() {
        FileMap::Tree(root) => Some(root),
        _ => None,
    }
}

/// The leaf of a file that holds block `at`, as the plan has it.
fn leaf_at(
    files: &mut On<'_, '_, '_, '_>,
    plan: &Plan<'_, Heap>,
    number: u64,
    at: u64,
) -> (BlockClaim, Block) {
    let root = tree_of(files, plan, number).unwrap();
    let mut pages = [[0; 4096]; 8];
    let claim = {
        let mut view = plan.view(files.device, files.writer).unwrap();
        let mut cursor = Cursor::<Extents>::seek(&view, &root, at, &mut pages).unwrap();
        cursor.next(&mut view).unwrap();
        cursor.path().last().unwrap()
    };
    let page = pages
        .iter()
        .find(|p| p[8..16] == claim.address().to_le_bytes());
    let page = *page.unwrap();
    (claim, page)
}

/// How the mapping of file 3 comes to name the new tree block of file 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Form {
    Alone,
    /// Behind two new data blocks of file 3 in the same extent.
    Behind,
    /// The same, each data block allocated on its own.
    BehindTwo,
    /// Before a new data block.
    Before,
}

const FORMS: [Form; 4] = [Form::Alone, Form::Behind, Form::BehindTwo, Form::Before];

impl Form {
    const fn blocks(self) -> u64 {
        match self {
            Self::Alone => 1,
            Self::Behind | Self::BehindTwo => 3,
            Self::Before => 2,
        }
    }
}

/// Two small files at rest.
fn healthy(mode: Mode) -> (Image, Context) {
    let (image, ctx) = started(700, mode, 2);
    let ((), image) = with(&image, &ctx, mode, |b| {
        b.run(2, &write(0, 9)).unwrap();
        b.run(3, &FileOp::Write(50 * BLOCK, vec![5; 4096])).unwrap();
        b.w.checkpoint();
    });
    (image, ctx)
}

/// Two holes make three items of one, which the inode cannot hold. That needs a tree
/// block and no data.
fn growth() -> [FileOp; 2] {
    [punch(2, 1), punch(5, 1)]
}

/// File 2 gets a tree with ordinary operations. Then file 3 maps its new root from block
/// 0 on, or its own new blocks and that. Returns the root.
fn mistake(
    files: &mut On<'_, '_, '_, '_>,
    plan: &mut Plan<'_, Heap>,
    open: &mut Opens,
    form: Form,
) -> u64 {
    let mut own = |files: &mut On<'_, '_, '_, '_>, plan: &mut Plan<'_, Heap>, at| {
        act(files, plan, open, 3, &at).unwrap();
    };
    match form {
        Form::Behind => own(files, plan, reserve(0, 2)),
        Form::BehindTwo => {
            own(files, plan, reserve(0, 1));
            own(files, plan, reserve(1, 1));
        }
        _ => {}
    }
    assert!(tree_of(files, plan, 2).is_none());
    for op in growth() {
        act(files, plan, open, 2, &op).unwrap();
    }
    let tree = tree_of(files, plan, 2).unwrap();
    assert_eq!(tree.level(), 0);
    let tree = tree.address();
    if form == Form::Before {
        act(files, plan, open, 3, &reserve(1, 1)).unwrap();
    }
    act(files, plan, open, 2, &write(20, 2)).unwrap();
    let now = plan.sequence();
    edit(files, plan, 3, |record, items| {
        record.blocks += 1;
        if form == Form::Alone {
            let item = Item {
                logical: 0,
                physical: tree,
                blocks: 1,
                state: State::Unwritten,
                allocation_generation: now,
                data_generation: 0,
            };
            items.insert(0, (item, Vec::new()));
            return;
        }
        let item = &mut items[0].0;
        item.blocks += 1;
        if form == Form::Before {
            item.logical -= 1;
            item.physical -= 1;
            assert_eq!(item.physical, tree, "the data does not follow the tree");
        } else {
            assert_eq!(item.end(), 3);
            assert_eq!(item.physical + 2, tree, "the tree does not follow the data");
        }
    });
    tree
}

/// The bit of `block` and whether it has an image, in the pages that the last plan
/// has left behind.
fn left_behind(b: &Bench<'_, '_, '_, '_, Simulator>, images: usize, block: u64) -> (bool, bool) {
    let group = b.w.ctx.group;
    let at = block - group.start();
    let homes = &b.w.sheets.homes[..images];
    let image = |home| {
        let i = homes.iter().position(|h| *h == home)?;
        b.w.sheets.heap.page(i)
    };
    let bitmap = image(group.bitmap_start() + at / 32_224).unwrap();
    let bit = at % 32_224;
    let set = bitmap[64 + (bit / 8) as usize] >> (bit % 8) & 1 == 1;
    (set, image(block).is_some())
}

#[derive(Debug)]
struct Seen {
    result: Result<(), Failed>,
    /// What the plan says to a new image for the tree block: it takes one only for a
    /// block that it has allocated for a tree.
    reserved: Result<(), PlanError<SimError>>,
    bit: bool,
    image: bool,
    named: bool,
}

/// The state of the plan just after `op`.
fn look(image: &Image, ctx: &Context, mode: Mode, form: Form, op: &FileOp) -> Seen {
    with(image, ctx, mode, |b| {
        let before = b.w.state();
        let mut seen = None;
        let mut images = 0;
        let mut block = 0;
        let dropped = b.plan(|files, plan, open| {
            let tree = mistake(files, plan, open, form);
            let result = act(files, plan, open, 3, op);
            let (_, page) = leaf_at(files, plan, 2, 0);
            let named = tree_of(files, plan, 2).unwrap().address() == tree;
            images = plan.images();
            block = tree;
            seen = Some(Seen {
                result,
                reserved: files.ledger.put_new(files.writer, plan, tree, &page),
                bit: false,
                image: false,
                named,
            });
            Err::<(), _>(FileError::TooLarge)
        });
        assert!(dropped.is_err());
        let mut seen = seen.unwrap();
        (seen.bit, seen.image) = left_behind(b, images, block);
        assert!(b.w.state() == before, "a dropped plan changes nothing");
        seen
    })
    .0
}

/// The mistake, `op`, and the commit of what is there then. Returns both results and
/// whether the group is sound afterwards, before and after a checkpoint and a recovery.
fn finish(
    image: &Image,
    ctx: &Context,
    mode: Mode,
    form: Form,
    op: Option<&FileOp>,
) -> (Option<Failed>, Option<Failed>, [bool; 3]) {
    let mut refused = None;
    let mut commit = None;
    let mut sound = [false; 3];
    let ((), end) = with(image, ctx, mode, |b| {
        let result = b.plan(|files, plan, open| {
            mistake(files, plan, open, form);
            refused = op.and_then(|op| act(files, plan, open, 3, op).err());
            Ok(())
        });
        commit = result.err();
        assert!(!b.w.writer.is_stopped());
        sound[0] = catch_unwind(AssertUnwindSafe(|| b.w.state())).is_ok();
        b.w.checkpoint();
        sound[1] = catch_unwind(AssertUnwindSafe(|| b.w.state())).is_ok();
    });
    let recovers = AssertUnwindSafe(|| recovered(&end, ctx));
    sound[2] = catch_unwind(recovers).is_ok();
    (refused, commit, sound)
}

/// The same with the mistake taken back after the refusal. The rest of the plan is
/// committed: the tree of file 2 and what file 3 has allocated.
fn repaired(image: &Image, ctx: &Context, mode: Mode, form: Form, op: &FileOp) {
    let (state, end) = with(image, ctx, mode, |b| {
        b.learn(2);
        b.learn(3);
        let before = b.w.state();
        let sequence = b.plan(|files, plan, open| {
            mistake(files, plan, open, form);
            let error = act(files, plan, open, 3, op).unwrap_err();
            assert!(is_data(&error), "{error:?}");
            edit(files, plan, 3, |record, items| {
                record.blocks -= 1;
                match form {
                    Form::Alone => drop(items.remove(0)),
                    Form::Before => {
                        let item = &mut items[0].0;
                        item.logical += 1;
                        item.physical += 1;
                        item.blocks -= 1;
                    }
                    _ => items[0].0.blocks -= 1,
                }
            });
            act(files, plan, open, 3, &write(20, 2))?;
            act(files, plan, open, 2, &write(40, 2))?;
            Ok(plan.sequence())
        });
        let sequence = sequence.unwrap();
        let mut apply = |number, op: FileOp| {
            let model = b.models.get_mut(&number).unwrap();
            model.apply(&op, op.length(), sequence);
        };
        for op in growth() {
            apply(2, op);
        }
        apply(2, write(20, 2));
        apply(2, write(40, 2));
        match form {
            Form::Alone => {}
            Form::Before => apply(3, reserve(1, 1)),
            _ => apply(3, reserve(0, 2)),
        }
        apply(3, write(20, 2));
        b.check(&before);
        b.w.checkpoint();
        b.w.state()
    });
    survives(&end, ctx, &state);
}

/// A file operation meets a mapping that names a new tree block of another file. It
/// must refuse that and leave the plan as it was, because the commit cannot know any
/// more what the block was once its reservation and its bit are gone.
#[test]
fn a_file_cannot_give_back_a_tree_block() {
    let mut wrong = 0;
    for mode in MODES {
        let (image, ctx) = healthy(mode);
        for form in FORMS {
            // Without an operation the commit refuses the mapping.
            let (_, commit, sound) = finish(&image, &ctx, mode, form, None);
            assert!(commit.as_ref().is_some_and(is_data), "{commit:?}");
            assert_eq!(sound, [true; 3]);
            for op in [punch(0, form.blocks()), FileOp::Truncate(0)] {
                let seen = look(&image, &ctx, mode, form, &op);
                let (refused, commit, sound) = finish(&image, &ctx, mode, form, Some(&op));
                let good = seen.result.as_ref().is_err_and(is_data)
                    && seen.reserved.is_ok()
                    && (seen.bit, seen.image, seen.named) == (true, true, true)
                    && refused.as_ref().is_some_and(is_data)
                    && commit.as_ref().is_some_and(is_data)
                    && sound == [true; 3];
                println!(
                    "CANCEL,{mode:?},{form:?},{op:?},{seen:?},commit={commit:?},\
                     sound={sound:?},good={good}"
                );
                wrong += usize::from(!good);
                if good {
                    repaired(&image, &ctx, mode, form, &op);
                }
            }
        }
    }
    println!("CANCELS,wrong={wrong}");
    assert_eq!(wrong, 0);
}

/// The blocks of the mapping tree of file 2, the root first.
fn blocks_of(files: &mut On<'_, '_, '_, '_>, plan: &Plan<'_, Heap>, end: u64) -> Vec<u64> {
    let mut blocks = vec![tree_of(files, plan, 2).unwrap().address()];
    for at in 0..end {
        let leaf = leaf_at(files, plan, 2, at).0.address();
        if !blocks.contains(&leaf) {
            blocks.push(leaf);
        }
    }
    blocks
}

/// The root of a tree with two levels, and each of its leaves.
#[test]
fn no_block_of_a_higher_tree_can_be_given_back() {
    const HOLES: u64 = 110;
    for mode in MODES {
        let (image, ctx) = started(1_200, mode, 2);
        let ((), image) = with(&image, &ctx, mode, |b| {
            b.run(2, &reserve(0, 2 * HOLES + 3)).unwrap();
            b.w.checkpoint();
        });
        let mut most = 1;
        let mut n = 0;
        while n < most {
            for op in [punch(0, 1), FileOp::Truncate(0)] {
                let ((), end) = with(&image, &ctx, mode, |b| {
                    b.learn(2);
                    let before = b.w.state();
                    let mut sequence = 0;
                    let mut grown = |b: &mut Bench<'_, '_, '_, '_, Simulator>, repair| {
                        b.plan(|files, plan, open| {
                            sequence = plan.sequence();
                            for i in 0..HOLES {
                                act(files, plan, open, 2, &punch(2 * i + 1, 1))?;
                            }
                            assert_eq!(tree_of(files, plan, 2).unwrap().level(), 1);
                            let tree = blocks_of(files, plan, 2 * HOLES);
                            assert!(tree.len() > 2);
                            most = tree.len();
                            edit(files, plan, 3, |record, items| {
                                let item = Item {
                                    logical: 0,
                                    physical: tree[n],
                                    blocks: 1,
                                    state: State::Unwritten,
                                    allocation_generation: sequence,
                                    data_generation: 0,
                                };
                                items.push((item, Vec::new()));
                                record.blocks += 1;
                            });
                            let error = act(files, plan, open, 3, &op).unwrap_err();
                            assert!(is_data(&error), "{error:?}");
                            if repair {
                                edit(files, plan, 3, |record, items| {
                                    items.clear();
                                    record.blocks -= 1;
                                });
                            }
                            Ok(())
                        })
                    };
                    assert!(is_data(&grown(b, false).unwrap_err()));
                    assert!(b.w.state() == before);
                    grown(b, true).unwrap();
                    let model = b.models.get_mut(&2).unwrap();
                    for i in 0..HOLES {
                        model.apply(&punch(2 * i + 1, 1), BLOCK, sequence);
                    }
                    b.check_state(&before);
                });
                let (state, _) = recovered(&end, &ctx);
                survives(&end, &ctx, &state);
            }
            n += 1;
        }
        assert!(most > 2);
    }
}

/// A range of new data that goes on into a free block, into an old block, or into new
/// data of another open plan. None of it is given back, and the plan goes on.
#[test]
fn a_range_is_given_back_as_a_whole_or_not_at_all() {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Next {
        Free,
        Old,
        OtherPlan,
    }
    for mode in MODES {
        let (image, ctx) = healthy(mode);
        for next in [Next::Free, Next::Old, Next::OtherPlan] {
            for op in [punch(0, 4), FileOp::Truncate(0)] {
                let (state, end) = with(&image, &ctx, mode, |b| {
                    b.learn(3);
                    let before = b.w.state();
                    let w = &mut *b.w;
                    let mut sheets = Sheets::new(250, 128);
                    let need = Need::images(100).with(Purpose::Ordinary, 2);
                    let mut other = w
                        .ledger
                        .begin(w.device, w.writer, sheets.storage(), &need)
                        .unwrap();
                    let mut plan = w
                        .ledger
                        .begin(w.device, w.writer, w.sheets.storage(), &Need::default())
                        .unwrap();
                    let mut table = FileData::new(&mut b.heap, &mut b.table);
                    let mut files = Tools {
                        device: &mut *w.device,
                        writer: &*w.writer,
                        ledger: &mut *w.ledger,
                        work: &mut *b.work,
                        data: &mut table,
                        order: w.order,
                        counts: Counts::default(),
                    };
                    act(&mut files, &mut plan, &mut b.open, 3, &reserve(0, 2)).unwrap();
                    let mut view = plan.view(files.device, files.writer).unwrap();
                    let own = mapping_of(&mut view, 3).1[0].0;
                    if next == Next::OtherPlan {
                        let run = files
                            .ledger
                            .allocate(
                                files.device,
                                files.writer,
                                &mut other,
                                &data(own.physical + 2, 2, 2),
                            )
                            .unwrap();
                        assert_eq!(run.start(), own.physical + 2);
                    }
                    let old = *before.used.iter().next_back().unwrap();
                    let widen = |more: bool| {
                        move |record: &mut InodeRecord, items: &mut Items| {
                            if next == Next::Old {
                                // The new blocks lie just behind the old one.
                                assert_eq!(old + 1, own.physical);
                                items[0].0 = Item {
                                    physical: own.physical - u64::from(more),
                                    blocks: 2 + u32::from(more),
                                    ..own
                                };
                                record.blocks = 3 + u64::from(more);
                                return;
                            }
                            items[0].0.blocks = if more { 4 } else { 2 };
                            record.blocks = if more { 5 } else { 3 };
                        }
                    };
                    // Nor does the plan take a tree block at the place of new data.
                    let none: Result<(), PlanError<SimError>> =
                        files
                            .ledger
                            .put_new(files.writer, &mut plan, own.physical, &[0; 4096]);
                    assert!(matches!(none, Err(PlanError::Home { .. })), "{none:?}");
                    edit(&mut files, &mut plan, 3, widen(true));
                    let error = act(&mut files, &mut plan, &mut b.open, 3, &op).unwrap_err();
                    assert!(is_data(&error), "{next:?}: {error:?}");
                    // The two blocks still belong to the plan.
                    edit(&mut files, &mut plan, 3, widen(false));
                    act(&mut files, &mut plan, &mut b.open, 3, &write(1, 1)).unwrap();
                    if next == Next::OtherPlan {
                        let again = files.ledger.allocate(
                            files.device,
                            files.writer,
                            &mut other,
                            &data(own.physical + 2, 1, 1),
                        );
                        assert!(again.is_err(), "its promise is used");
                    }
                    let sequence = plan.sequence();
                    let blocks: Vec<_> = table.blocks().collect();
                    w.ledger
                        .commit(w.device, w.writer, &mut plan, &blocks, w.order)
                        .unwrap();
                    w.ledger.abort(plan);
                    w.ledger.abort(other);
                    b.open.values_mut().for_each(OpenFile::settle);
                    let model = b.models.get_mut(&3).unwrap();
                    for op in [reserve(0, 2), write(1, 1)] {
                        model.apply(&op, op.length(), sequence);
                    }
                    b.check(&before);
                    b.w.checkpoint();
                    b.w.state()
                });
                survives(&end, &ctx, &state);
            }
        }
    }
}

/// A truncate frees leaf after leaf. A mistake in the last one is found before the
/// first one changes, so the refusal undoes nothing and spoils nothing.
#[test]
fn a_truncate_looks_at_all_leaves_first() {
    const BLOCKS: u64 = 230;
    for mode in MODES {
        let (image, ctx) = started(1_200, mode, 2);
        let ((), image) = with(&image, &ctx, mode, |b| {
            b.run(3, &reserve(0, BLOCKS)).unwrap();
            b.run(2, &write(0, 9)).unwrap();
            b.w.checkpoint();
        });
        with(&image, &ctx, mode, |b| {
            // Slots for all holes of file 3 and for the truncate.
            b.w.sheets = Sheets::new(250, 512);
            b.learn(2);
            b.learn(3);
            let before = b.w.state();
            let sequence = b.plan(|files, plan, open| {
                for i in 0..BLOCKS / 2 - 1 {
                    act(files, plan, open, 3, &punch(2 * i + 1, 1))?;
                }
                act(files, plan, open, 3, &reserve(BLOCKS + 5, 1))?;
                for op in growth() {
                    act(files, plan, open, 2, &op)?;
                }
                let tree = tree_of(files, plan, 2).unwrap().address();
                let root = tree_of(files, plan, 3).unwrap();
                assert_eq!(root.level(), 1);
                let (claim, page) = leaf_at(files, plan, 3, BLOCKS + 5);
                let mut view = plan.view(files.device, files.writer).unwrap();
                let last = mapping_of(&mut view, 3).1.last().unwrap().0;
                assert_eq!((last.logical, last.blocks), (BLOCKS + 5, 1));
                // The physical block in the last item becomes that of the tree.
                let old = last.physical.to_le_bytes();
                let mut wrong = page;
                let places: Vec<_> = (64..4085).filter(|i| page[*i..*i + 8] == old).collect();
                assert_eq!(places.len(), 1);
                wrong[places[0]..places[0] + 8].copy_from_slice(&tree.to_le_bytes());
                seal(&mut wrong);
                let put: Result<(), PlanError<SimError>> =
                    files.ledger.put(files.writer, plan, &claim, &wrong);
                put.unwrap();
                let error = act(files, plan, open, 3, &FileOp::Truncate(BLOCK)).unwrap_err();
                assert!(is_data(&error), "{error:?}");
                // Nothing has changed: with the old leaf the plan is as before.
                let (claim, now) = leaf_at(files, plan, 3, BLOCKS + 5);
                assert!(now == wrong);
                let put: Result<(), PlanError<SimError>> =
                    files.ledger.put(files.writer, plan, &claim, &page);
                put.unwrap();
                Ok(plan.sequence())
            });
            let sequence = sequence.unwrap();
            let model = b.models.get_mut(&3).unwrap();
            for i in 0..BLOCKS / 2 - 1 {
                model.apply(&punch(2 * i + 1, 1), BLOCK, sequence);
            }
            model.apply(&reserve(BLOCKS + 5, 1), BLOCK, sequence);
            let model = b.models.get_mut(&2).unwrap();
            for op in growth() {
                model.apply(&op, op.length(), sequence);
            }
            b.check(&before);
        });
    }
}

/// One new block in two items of the same step. The first item gives it back, and then
/// it is not the plan's any more. That is found in the middle of a change, so the plan
/// is of no use, but nothing else is.
#[test]
fn a_block_is_given_back_once() {
    for mode in MODES {
        let (image, ctx) = healthy(mode);
        for op in [punch(0, 9), FileOp::Truncate(0)] {
            let (state, end) = with(&image, &ctx, mode, |b| {
                let before = b.w.state();
                let result = b.plan(|files, plan, open| {
                    act(files, plan, open, 3, &FileOp::Truncate(0))?;
                    act(files, plan, open, 3, &reserve(0, 1))?;
                    edit(files, plan, 3, |record, items| {
                        let mut item = items[0].clone();
                        item.0.logical = 5;
                        items.push(item);
                        record.blocks += 1;
                    });
                    let error = act(files, plan, open, 3, &op).unwrap_err();
                    assert!(is_data(&error), "{error:?}");
                    let error = act(files, plan, open, 2, &write(1, 1)).unwrap_err();
                    assert!(is_unfinished(&error), "{error:?}");
                    Ok(())
                });
                assert!(is_unfinished(&result.unwrap_err()));
                assert!(b.w.state() == before);
                b.learn(2);
                b.checked(2, &write(1, 1));
                b.w.state()
            });
            survives(&end, &ctx, &state);
        }
    }
}

/// What a plan may give back: whole runs, parts at each side and in the middle, ranges
/// over several runs, tree blocks of a tree that goes away, and converted blocks at the
/// commit. The checker compares the bitmap with all reachable blocks.
#[test]
fn new_blocks_of_a_plan_are_given_back() {
    let single = |at: u64, n: u64| (at..at + n).map(|i| reserve(i, 1)).collect::<Vec<_>>();
    let join = |parts: &[&[FileOp]]| parts.concat();
    let cases = [
        ("whole run", join(&[&[reserve(10, 4), punch(10, 4)]])),
        ("start", join(&[&[reserve(10, 4), punch(10, 1)]])),
        ("end", join(&[&[reserve(10, 4), punch(12, 2)]])),
        ("middle", join(&[&[reserve(10, 4), punch(11, 2)]])),
        ("several runs", join(&[&single(10, 6), &[punch(10, 6)]])),
        (
            "parts of the first and last run",
            join(&[&[reserve(10, 3), reserve(13, 1), reserve(14, 3), punch(12, 3)]]),
        ),
        (
            "written",
            join(&[&[write(10, 3), write(13, 2), punch(12, 2)]]),
        ),
        (
            "written, then unwritten",
            join(&[&[
                write(10, 3),
                FileOp::Zero(10 * BLOCK, 3 * BLOCK, false),
                punch(11, 1),
            ]]),
        ),
        (
            "truncate through a run",
            join(&[
                &single(10, 3),
                &[reserve(13, 4), FileOp::Truncate(12 * BLOCK)],
            ]),
        ),
        (
            "truncate to nothing",
            join(&[&[write(10, 3), FileOp::Truncate(0)]]),
        ),
        (
            "converted and freed",
            join(&[&[write(2, 2), punch(2, 1), write(10, 1), punch(10, 1)]]),
        ),
        (
            "a tree that comes and goes",
            join(&[
                &growth(),
                &[write(20, 1), write(30, 1), FileOp::Truncate(BLOCK)],
            ]),
        ),
        (
            "a tree, back in the inode by a punch",
            join(&[&growth(), &[write(20, 1), punch(1, 30)]]),
        ),
        (
            "freed and taken again",
            join(&[&[write(10, 2), punch(10, 2), write(12, 2), reserve(10, 2)]]),
        ),
    ];
    for mode in MODES {
        let (image, ctx) = started(700, mode, 2);
        let ((), image) = with(&image, &ctx, mode, |b| {
            b.run(2, &reserve(0, 8)).unwrap();
            b.run(3, &write(0, 1)).unwrap();
            b.w.checkpoint();
        });
        for (what, ops) in &cases {
            let (state, end) = with(&image, &ctx, mode, |b| {
                b.learn(2);
                b.learn(3);
                let before = b.w.state();
                // An operation on another file comes first.
                let sequence = b.plan(|files, plan, open| {
                    act(files, plan, open, 3, &write(4, 1))?;
                    for op in ops {
                        act(files, plan, open, 2, op)?;
                    }
                    Ok(plan.sequence())
                });
                let sequence = sequence.unwrap_or_else(|e| panic!("{what}: {e:?}"));
                let op = write(4, 1);
                let other = b.models.get_mut(&3).unwrap();
                other.apply(&op, op.length(), sequence);
                let model = b.models.get_mut(&2).unwrap();
                for op in ops {
                    model.apply(op, op.length(), sequence);
                }
                b.check(&before);
                b.w.checkpoint();
                b.w.state()
            });
            survives(&end, &ctx, &state);
        }
    }
}

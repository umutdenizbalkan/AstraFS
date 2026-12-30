// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Commits that are refused before any write or flush, with the exact error, and what still
//! works after each one.

use crate::{
    desk::{
        Change, Desk, FILE, Sheets, change_file, data, fill_change, metadata, move_root, plan_move,
        plant_file, volume,
    },
    direct::{MODES, ground, image, told},
    fixture::{Op as Act, Txn, content},
    rig::{Heap, Memory, borrow, formatted, reseal},
    tape::{ALL, Book, Follower, Op, Tape, fate, session, state, states},
};
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        Context,
        alloc::{Need, PlanError, PlanStorage, Purpose},
        journal::{
            Step,
            recover::recover,
            storage::{Exhausted, Pages, Storage},
            writer::{Clean, CommitOrder, GroupWriter, Transaction, WriteError},
        },
    },
};
use astrafs_simulator::{Image, SimError};
use std::{cell::Cell, collections::BTreeSet, rc::Rc, sync::Arc};

/// A store that has promised its pages and lacks some of them.
#[derive(Default)]
struct Holey {
    heap: Heap,
    lost: Rc<Cell<[usize; 2]>>,
}

const NONE: [usize; 2] = [usize::MAX; 2];

impl Pages for Holey {
    fn reserve(&mut self, count: usize) -> Result<(), Exhausted> {
        self.heap.reserve(count)
    }
    fn page(&self, index: usize) -> Option<&Block> {
        if self.lost.get().contains(&index) {
            return None;
        }
        self.heap.page(index)
    }
    fn page_mut(&mut self, index: usize) -> Option<&mut Block> {
        if self.lost.get().contains(&index) {
            return None;
        }
        self.heap.page_mut(index)
    }
}

fn silent(ops: &[Op]) -> bool {
    ops.iter().all(|op| matches!(op, Op::Read(_)))
}

/// Transactions that break a rule, each with a good one behind it.
#[test]
fn a_transaction_that_breaks_a_rule() {
    let mut book = Book::new("refused");
    let (start, ctx) = ground(512, 4_000, MODES[0]);
    let g = ctx.group;
    let base = g.data_start() + 200;
    let make = |homes: &[u64], sequence| -> Vec<(u64, Block)> {
        let images = homes.iter().map(|h| (*h, image(&ctx, *h, sequence, *h)));
        images.collect()
    };
    let up: Vec<u64> = (0..250).map(|i| base + i).collect();
    let down: Vec<u64> = up.iter().rev().copied().collect();
    let with = |list: &[u64], at: usize, home: u64| {
        let mut list = list.to_vec();
        list[at] = home;
        list
    };
    type Break = fn(&mut Vec<(u64, Block)>);
    let none: Break = |_| {};
    let cases: Vec<(&str, Vec<u64>, Break)> = vec![
        ("no image", vec![], none),
        ("251 images", (0..251).map(|i| base + i).collect(), none),
        ("one home twice", vec![base, base], none),
        ("twice, far apart", with(&up, 249, base), none),
        ("twice, downwards", with(&down, 1, base + 249), none),
        (
            "twice, two pairs",
            with(&with(&down, 9, base + 100), 200, base + 7),
            none,
        ),
        ("a home in the ring", vec![base + 5, base], |i| i[1].0 = 12),
        ("a home that is no image's", vec![base + 5, base], |i| {
            i[0].0 += 1
        }),
        ("a home past the end", vec![base + 5, base], |i| {
            i[1].0 = u64::MAX
        }),
        (
            "a wrong checksum",
            vec![base + 5, base + 1, base + 3],
            |i| i[1].1[4095] ^= 1,
        ),
        ("a wrong byte", vec![base + 5, base + 1, base + 3], |i| {
            i[2].1[90] ^= 1
        }),
        ("another sequence", vec![base + 9, base + 1], |i| {
            i[1].1[48] ^= 1;
            reseal(&mut i[1].1);
        }),
        (
            "two bad images, the second home first",
            vec![base + 9, base],
            |i| {
                i[0].1[4095] ^= 1;
                i[1].1[4095] ^= 1;
            },
        ),
    ];
    for (name, homes, change) in cases {
        let ((), tape) = session(&start, &ctx, ALL, |tape, writer, _| {
            let mut follower = Follower::at(writer);
            let old = make(&[base + 249, base], 9);
            crate::direct::put(tape, writer, &old);
            let pinned = |home| writer.pinned(home).copied();
            follower.commit(&ctx, &tape.log, &told(&old), &[], false, pinned);
            let before = state(writer, &up);

            let mut images = make(&homes, 10);
            change(&mut images);
            let refs: Vec<_> = images.iter().map(|(home, b)| (*home, b)).collect();
            let transaction = Transaction {
                images: &refs,
                data: &[],
                freed: &[],
                order: CommitOrder::TwoFlush,
            };
            let from = tape.log.len();
            let result = writer.commit(tape, &transaction);
            assert!(
                matches!(result, Err(WriteError::Invalid(_))),
                "{name}: {result:?}"
            );
            assert_eq!(tape.log.len(), from, "{name}");
            let after = state(writer, &up);
            book.note(name, &result, &[], &after);
            // All but the peak of the memory, which is in the last part.
            let own = |s: &str| s.rsplit_once(',').unwrap().0.to_string();
            assert_eq!(own(&before), own(&after), "{name}");

            let good = make(&[base + 3, base + 249, base + 1], 10);
            crate::direct::put(tape, writer, &good);
            let pinned = |home| writer.pinned(home).copied();
            follower.commit(&ctx, &tape.log[from..], &told(&good), &[], false, pinned);
        });
        fate(&mut book, name, &tape.sim.into_durable(), &ctx).unwrap();
    }
    book.close(include_str!("main/refused.txt"));
}

/// The rules between the images, the data and the released extents, with real mappings.
#[test]
fn data_that_does_not_belong() {
    let mut book = Book::new("refused-data");
    for order in [CommitOrder::TwoFlush, CommitOrder::DataCheck] {
        type Break = fn(&mut Txn);
        let cases: Vec<(&str, Break)> = vec![
            ("data in descending order", |t| t.data.reverse()),
            ("one block of data twice", |t| t.data[1].0 = t.data[0].0),
            ("data is missing", |t| drop(t.data.pop())),
            ("data that nothing names", |t| {
                let last = t.data.last().unwrap().0;
                t.data.push((last + 1, content(1)));
            }),
            ("a digest that is wrong", |t| {
                let mut block = *t.data[1].1;
                block[7] ^= 1;
                t.data[1].1 = Arc::new(block);
            }),
            ("data on an image", |t| {
                let last = t.images.iter().map(|i| i.0).max().unwrap();
                t.data[0].0 = last;
                t.data.sort_by_key(|d| d.0);
            }),
            ("an image is freed", |t| {
                t.freed = t
                    .images
                    .iter()
                    .map(|i| (i.0, 1))
                    .filter(|f| f.0 > 516)
                    .collect();
                t.freed.reverse();
            }),
            ("data is freed", |t| t.freed.push((t.data[2].0, 1))),
            ("an empty extent", |t| t.freed.push((t.data[2].0, 0))),
            ("an extent past the end", |t| {
                t.freed.push((t.data[2].0, 9_000))
            }),
            ("too many data blocks", |t| {
                t.data = (0..32_769).map(|i| (5_000 + i, content(0))).collect();
            }),
        ];
        for (what, change) in cases {
            let (start, ctx, mut volume) = formatted(order, 128);
            let name = format!("{order:?}, {what}");
            let ((), tape) = session(&start, &ctx, ALL, |tape, writer, _| {
                let setup = volume.apply(&[Act::Create("a"), Act::Create("b")]);
                borrow(&setup, |t| writer.commit(tape, t)).unwrap();
                let good = volume.apply(&[
                    Act::Write("a", 0, vec![1, 2, 3]),
                    Act::Write("b", 0, vec![4]),
                ]);
                let mut bad = good.clone();
                bad.images.reverse();
                change(&mut bad);
                let homes: Vec<_> = volume.homes.keys().copied().collect();
                let from = tape.log.len();
                let result = borrow(&bad, |t| writer.commit(tape, t));
                assert!(
                    matches!(result, Err(WriteError::Invalid(_))),
                    "{name}: {result:?}"
                );
                assert_eq!(tape.log.len(), from, "{name}");
                book.note(&name, &result, &[], &state(writer, &homes));
                borrow(&good, |t| writer.commit(tape, t)).unwrap();
            });
            let image = fate(&mut book, &name, &tape.sim.into_durable(), &ctx).unwrap();
            volume.check(&mut crate::rig::reader(&image), &[]).unwrap();
        }
    }
    book.close(include_str!("main/refused-data.txt"));
}

/// The writer's own pages: a store that refuses to grow, and one that has promised a page
/// and lacks it. The pins of the older transaction stay as they are.
#[test]
fn the_pins_have_no_page() {
    let mut book = Book::new("refused-pins");
    let (start, ctx) = ground(512, 4_000, MODES[0]);
    let base = ctx.group.data_start() + 200;
    let up: Vec<u64> = (0..12).map(|i| base + i).collect();
    for (name, cap, lost) in [
        ("no room for the last", Some(6), NONE),
        ("the first is lost", None, [2, usize::MAX]),
        ("the last is lost", None, [6, usize::MAX]),
        ("two are lost", None, [6, 4]),
    ] {
        let mut tape = Tape::of(&start);
        let mut memory = Memory::new(&ctx);
        let recovery = recover(&mut tape, &ctx, &mut memory.storage()).unwrap();
        tape.log.clear();
        let (storage, held) = memory.split();
        let mut pages = Holey::default();
        let hole = pages.lost.clone();
        hole.set(NONE);
        pages.heap.cap = cap;
        let storage = Storage {
            pages: &mut pages,
            records: storage.records,
            damage: storage.damage,
            buffers: storage.buffers,
            limits: storage.limits,
        };
        let mut writer = GroupWriter::new(recovery.admission, storage, held);
        let put =
            |tape: &mut Tape, writer: &mut GroupWriter<'_, '_, Holey>, homes: &[u64], sequence| {
                let images: Vec<_> = homes
                    .iter()
                    .map(|h| (*h, image(&ctx, *h, sequence, *h)))
                    .collect();
                let refs: Vec<_> = images.iter().map(|(home, b)| (*home, b)).collect();
                let transaction = Transaction {
                    images: &refs,
                    data: &[],
                    freed: &[],
                    order: CommitOrder::TwoFlush,
                };
                writer.commit(tape, &transaction)
            };
        put(&mut tape, &mut writer, &[base + 7, base + 1], 9).unwrap();
        let before = [7, 1].map(|i| *writer.pinned(base + i).unwrap());
        hole.set(lost);
        let from = tape.log.len();
        let homes = [base + 7, base + 3, base + 11, base, base + 5];
        let result = put(&mut tape, &mut writer, &homes, 10);
        assert!(result.is_err(), "{name}");
        assert_eq!(tape.log.len(), from, "{name}");
        book.note(name, &result, &[], &state(&writer, &up));
        assert_eq!([7, 1].map(|i| *writer.pinned(base + i).unwrap()), before);
        assert!(!writer.is_stopped());
        hole.set(NONE);
        // Fewer images fit in any case, or a checkpoint makes room.
        let result = put(&mut tape, &mut writer, &homes[..3], 10);
        book.note(
            &format!("{name}, then"),
            &result,
            &tape.log[from..],
            &state(&writer, &up),
        );
        result.unwrap();
        let from = tape.log.len();
        let done = writer.checkpoint(&mut tape, Clean::Never);
        book.note(
            &format!("{name}, checkpoint"),
            &done,
            &tape.log[from..],
            &state(&writer, &up),
        );
        let from = tape.log.len();
        let result = put(&mut tape, &mut writer, &homes, 11);
        book.note(
            &format!("{name}, all"),
            &result,
            &tape.log[from..],
            &state(&writer, &up),
        );
        result.unwrap();
        fate(&mut book, name, &tape.sim.into_durable(), &ctx).unwrap();
    }
    book.close(include_str!("main/refused-pins.txt"));
}

/// A page of the plan is missing. The refusal names the lowest slot, not the lowest home,
/// and the plan can be committed once the page is back. Slots: the bitmap block, six
/// leaves in descending order and the anchor.
#[test]
fn a_plan_lacks_a_page() {
    let mut book = Book::new("refused-page");
    let (start, ctx) = ground(512, 4_000, MODES[1]);
    let base = ctx.group.data_start() + 300;
    let homes: Vec<_> = (0..6).map(|i| base + 10 - i).collect();
    for lost in (0..8)
        .map(|i| [i, usize::MAX])
        .chain([[6, 2], [5, 0], [7, 1], [1, 2]])
    {
        let name = format!("{:?}", lost.map(|l| l.min(99)));
        let ((), tape) = session(&start, &ctx, ALL, |tape, writer, ledger| {
            let mut follower = Follower::at(writer);
            let mut pages = Holey::default();
            let hole = pages.lost.clone();
            hole.set(NONE);
            let (mut list, mut freed) = (vec![0; 8], vec![(0, 0); 2]);
            let storage = PlanStorage {
                pages: &mut pages,
                homes: &mut list,
                freed: &mut freed,
                converted: &mut [],
                moved: &mut [],
            };
            let need = Need::images(8).with(Purpose::TreeGrowth, 6);
            let mut plan = ledger.begin(tape, writer, storage, &need).unwrap();
            let anchor = *plan.anchor();
            let mut known = std::collections::BTreeMap::new();
            for home in &homes {
                let request = metadata(*home, Purpose::TreeGrowth);
                ledger.allocate(tape, writer, &mut plan, &request).unwrap();
                let page = image(&ctx, *home, plan.sequence(), *home);
                ledger
                    .put_new::<(), _, _>(writer, &mut plan, *home, &page)
                    .unwrap();
                known.insert(*home, page);
            }
            ledger
                .set_anchor::<(), _, _>(writer, &mut plan, &anchor)
                .unwrap();
            hole.set(lost);
            let order = CommitOrder::TwoFlush;
            for i in 0..2 {
                let result = ledger.commit(tape, writer, &mut plan, &[], order);
                assert!(
                    matches!(result, Err(PlanError::Resource(_))),
                    "{name}: {result:?}"
                );
                assert!(tape.log.iter().all(|op| matches!(op, Op::Read(_))));
                book.note(
                    &format!("{name}, {i}"),
                    &result,
                    &[],
                    &states(writer, ledger, &homes),
                );
            }
            hole.set(NONE);
            let from = tape.log.len();
            let done = ledger.commit(tape, writer, &mut plan, &[], order);
            let ops = &tape.log[from..];
            let all = crate::plans::sorted(&mut follower, &ctx, writer, ops, &known, &[], order);
            book.note(
                &format!("{name}, then"),
                &done,
                ops,
                &states(writer, ledger, &all),
            );
            ledger.abort(plan);
        });
        fate(&mut book, &name, &tape.sim.into_durable(), &ctx).unwrap();
    }
    book.close(include_str!("main/refused-page.txt"));
}

/// A store that breaks its promise: it gives the page of an image `left` times more.
#[derive(Default)]
struct Fading {
    heap: Heap,
    left: Rc<Cell<usize>>,
}

impl Pages for Fading {
    fn reserve(&mut self, count: usize) -> Result<(), Exhausted> {
        self.heap.reserve(count)
    }
    fn page(&self, index: usize) -> Option<&Block> {
        let left = self.left.get().checked_sub(1)?;
        self.left.set(left);
        self.heap.page(index)
    }
    fn page_mut(&mut self, index: usize) -> Option<&mut Block> {
        self.heap.page_mut(index)
    }
}

/// A commit asks for each page more than once. If the store loses one between two of the
/// calls, then before the first write this is a refusal that leaves the plan as it was, and
/// behind it an uncertain commit that stops the writer. The code before AFS-KCORE1b had all
/// pages in hand before the first write, so there are no results of it to compare with.
#[test]
fn a_page_goes_away_between_two_looks() {
    let (start, ctx) = ground(512, 4_000, MODES[0]);
    let base = ctx.group.data_start() + 300;
    let homes: Vec<_> = (0..4).map(|i| base + 10 - i).collect();
    let (mut refused, mut uncertain, mut looks) = (0, 0, None);
    for left in 0.. {
        let (done, tape) = session(&start, &ctx, ALL, |tape, writer, ledger| {
            let mut pages = Fading::default();
            let calls = pages.left.clone();
            calls.set(ALL);
            let (mut list, mut freed) = ([0; 6], [(0, 0); 2]);
            let storage = PlanStorage {
                pages: &mut pages,
                homes: &mut list,
                freed: &mut freed,
                converted: &mut [],
                moved: &mut [],
            };
            let need = Need::images(6).with(Purpose::TreeGrowth, 4);
            let mut plan = ledger.begin(tape, writer, storage, &need).unwrap();
            for home in &homes {
                let request = metadata(*home, Purpose::TreeGrowth);
                ledger.allocate(tape, writer, &mut plan, &request).unwrap();
                let page = image(&ctx, *home, plan.sequence(), *home);
                ledger
                    .put_new::<(), _, _>(writer, &mut plan, *home, &page)
                    .unwrap();
            }
            let order = CommitOrder::TwoFlush;
            let from = tape.log.len();
            calls.set(left);
            let result = ledger.commit(tape, writer, &mut plan, &[], order);
            let wrote = !silent(&tape.log[from..]);
            calls.set(ALL);
            assert_eq!(writer.is_stopped(), wrote && result.is_err(), "{left}");
            match result {
                Ok(_) => return true,
                Err(PlanError::Write(WriteError::Structure { step, .. })) => {
                    assert!(wrote, "{left}");
                    assert_eq!(step, Step::Commit);
                    assert!(!tape.log[from..].contains(&Op::Flush));
                    assert!(homes.iter().all(|home| writer.pinned(*home).is_none()));
                    let again = ledger.commit(tape, writer, &mut plan, &[], order);
                    again.unwrap_err();
                    uncertain += 1;
                }
                Err(PlanError::Resource(_) | PlanError::Write(WriteError::Resource(_))) => {
                    assert!(!wrote, "{left}");
                    refused += 1;
                    ledger.commit(tape, writer, &mut plan, &[], order).unwrap();
                }
                Err(other) => panic!("{left}: {other:?}"),
            }
            false
        });
        let mut after = Tape::of(&tape.sim.into_durable());
        let mut memory = Memory::new(&ctx);
        recover(&mut after, &ctx, &mut memory.storage()).unwrap();
        if done {
            looks = Some(left);
            break;
        }
    }
    println!("LOOKS,{looks:?},refused={refused},uncertain={uncertain}");
    // The bitmap block and the leaves, each while it is written.
    assert_eq!(uncertain, 5);
    assert_eq!(Some(refused + uncertain), looks);
}

/// The refusals of the allocator itself, in their order, and that of a stopped group.
#[test]
fn a_plan_that_cannot_commit() {
    let mut book = Book::new("refused-plan");
    let order = CommitOrder::DataCheck;
    let (start, ctx) = ground(512, 4_000, MODES[2]);
    let goal = ctx.group.data_start() + 300;
    let homes = [ctx.group.start(), ctx.group.bitmap_start()];
    let ((), tape) = session(&start, &ctx, ALL, |tape, writer, ledger| {
        plant_file(tape, writer, ledger, &ctx).unwrap();
        let mut note =
            |name: &str, result: &Result<_, PlanError<SimError>>, ops: &[Op], state: String| {
                assert!(result.is_err() && silent(ops), "{name}");
                book.note(name, result, ops, &state);
            };
        // An empty plan, and a block without its image.
        let mut sheets = Sheets::new(8, 8);
        let need = Need::images(8)
            .with(Purpose::TreeGrowth, 2)
            .with(Purpose::Ordinary, 4);
        let mut plan = ledger.begin(tape, writer, sheets.storage(), &need).unwrap();
        let from = tape.log.len();
        let result = ledger.commit(tape, writer, &mut plan, &[], order);
        note(
            "empty",
            &result,
            &tape.log[from..],
            states(writer, ledger, &homes),
        );
        ledger.abort(plan);
        let mut plan = ledger.begin(tape, writer, sheets.storage(), &need).unwrap();
        let from = tape.log.len();
        ledger
            .allocate(
                tape,
                writer,
                &mut plan,
                &metadata(goal, Purpose::TreeGrowth),
            )
            .unwrap();
        let result = ledger.commit(tape, writer, &mut plan, &[], order);
        note(
            "no image for a new block",
            &result,
            &tape.log[from..],
            states(writer, ledger, &homes),
        );
        ledger.abort(plan);

        // Data that the plan has not allocated, or that no mapping names.
        let mut plan = ledger.begin(tape, writer, sheets.storage(), &need).unwrap();
        let from = tape.log.len();
        let run = ledger
            .allocate(tape, writer, &mut plan, &data(goal, 2, 2))
            .unwrap();
        let bytes = content(5);
        let result = ledger.commit(tape, writer, &mut plan, &[(run.end(), &bytes)], order);
        note(
            "foreign data",
            &result,
            &tape.log[from..],
            states(writer, ledger, &homes),
        );
        let result = ledger.commit(tape, writer, &mut plan, &[(run.start(), &bytes)], order);
        note(
            "data without a mapping",
            &result,
            &tape.log[from..],
            states(writer, ledger, &homes),
        );
        ledger.abort(plan);

        // The images are fine and the data is not complete.
        let change = Change {
            add: vec![(3, 4, goal, 4)],
            drop: vec![],
            tag: 2,
        };
        let mut plan = ledger.begin(tape, writer, sheets.storage(), &need).unwrap();
        let from = tape.log.len();
        let (_, blocks) = fill_change(tape, writer, ledger, &ctx, &mut plan, &change).unwrap();
        let all: Vec<_> = blocks.iter().map(|(b, bytes)| (*b, &**bytes)).collect();
        let turned: Vec<_> = all.iter().rev().copied().collect();
        for (name, part) in [
            ("a part of the data", &all[1..]),
            ("no data", &[][..]),
            ("turned", &turned),
        ] {
            let result = ledger.commit(tape, writer, &mut plan, part, order);
            note(
                name,
                &result,
                &tape.log[from..],
                states(writer, ledger, &homes),
            );
        }
        // It still commits.
        let from = tape.log.len();
        ledger.commit(tape, writer, &mut plan, &all, order).unwrap();
        assert_eq!(tape.log[from..].len(), 4 + 1 + plan.images() + 1);
        let from = tape.log.len();
        let result = ledger.commit(tape, writer, &mut plan, &all, order);
        note(
            "closed",
            &result,
            &tape.log[from..],
            states(writer, ledger, &homes),
        );
        ledger.abort(plan);

        // Another transaction came first.
        let mut own = Sheets::new(8, 8);
        let (mut plan, _) = plan_move(tape, writer, ledger, &mut own, goal + 50).unwrap();
        move_root(tape, writer, ledger, goal + 60).unwrap();
        let from = tape.log.len();
        let result = ledger.commit(tape, writer, &mut plan, &[], order);
        note(
            "stale",
            &result,
            &tape.log[from..],
            states(writer, ledger, &homes),
        );
        ledger.abort(plan);
        change_file(tape, writer, ledger, &ctx, order, &Change::default()).unwrap();
        assert_eq!(FILE, 2);
    });
    fate(&mut book, "all", &tape.sim.into_durable(), &ctx).unwrap();
    book.close(include_str!("main/refused-plan.txt"));
}

/// A device that has failed for somebody else.
struct Failed {
    tape: Tape,
    failed: bool,
}

impl ReadBlocks for Failed {
    type Error = SimError;
    fn requires_reopen(&self) -> bool {
        self.failed
    }
    fn capacity(&mut self) -> Result<u64, SimError> {
        self.tape.capacity()
    }
    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), SimError> {
        self.tape.read(block, out)
    }
}

impl BlockDevice for Failed {
    fn write(&mut self, block: u64, data: &Block) -> Result<(), SimError> {
        self.tape.write(block, data)
    }
    fn flush(&mut self) -> Result<(), SimError> {
        self.tape.flush()
    }
}

/// The group must be reopened. A plan that lacks a page says that first, as before.
#[test]
fn the_device_has_failed_elsewhere() {
    let mut book = Book::new("refused-device");
    let (start, ctx): (Image, Context) = volume(1_200, MODES[0]);
    let mut seen = BTreeSet::new();
    for lost in [NONE, [1, usize::MAX]] {
        let mut device = Failed {
            tape: Tape::of(&start),
            failed: false,
        };
        let mut memory = Memory::new(&ctx);
        let recovery = recover(&mut device, &ctx, &mut memory.storage()).unwrap();
        let (storage, held) = memory.split();
        let mut writer = GroupWriter::new(recovery.admission, storage, held);
        let mut desk = Desk::new(8);
        let mut ledger = desk.open(&mut writer);
        let mut pages = Holey::default();
        let hole = pages.lost.clone();
        hole.set(NONE);
        let (mut list, mut freed) = (vec![0; 4], vec![(0, 0); 1]);
        let storage = PlanStorage {
            pages: &mut pages,
            homes: &mut list,
            freed: &mut freed,
            converted: &mut [],
            moved: &mut [],
        };
        let need = Need::images(4).with(Purpose::TreeGrowth, 1);
        let mut plan = ledger.begin(&mut device, &writer, storage, &need).unwrap();
        let home = ctx.group.data_start() + 9;
        let request = metadata(home, Purpose::TreeGrowth);
        ledger
            .allocate(&mut device, &writer, &mut plan, &request)
            .unwrap();
        let page = image(&ctx, home, plan.sequence(), 1);
        // A leaf of any kind with small keys, from the first sequences.
        ledger
            .put_new::<(), _, _>(&writer, &mut plan, home, &page)
            .unwrap();
        hole.set(lost);
        device.failed = true;
        let from = device.tape.log.len();
        for i in 0..3 {
            let order = CommitOrder::TwoFlush;
            let result = ledger.commit(&mut device, &mut writer, &mut plan, &[], order);
            assert!(result.is_err());
            assert_eq!(device.tape.log.len(), from);
            seen.insert(format!("{result:?}"));
            let state = states(&writer, &ledger, &[home]);
            book.note(&format!("{}, {i}", lost == NONE), &result, &[], &state);
            hole.set(NONE);
        }
        ledger.abort(plan);
    }
    assert!(seen.len() >= 2, "{seen:?}");
    book.close(include_str!("main/refused-device.txt"));
}

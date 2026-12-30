// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Commits that fail at each operation, and power that fails at each flush. What a restart
//! finds comes from the bytes of the device alone.

use crate::{
    desk::{Change, Sheets, Writer, change_file, fill_change, plan_move, plant_file},
    direct::{MODES, ground, laid},
    fixture::{Op as Act, Txn, Volume},
    rig::{Do, Kind, borrow, formatted, peek, reader, run, survivors},
    tape::{ALL, Book, Hash, Lie, Op, Tape, fate, session, states},
    world::{self, World, state_of},
};
use astrafs_core::format2::{
    Context,
    alloc::{Allocator, Need, PlanError, Purpose},
    journal::writer::{CommitOrder, WriteError},
    view::View,
};
use astrafs_simulator::{Edge, Fault, Image};
use std::collections::BTreeSet;

const FAULTS: [Fault; 4] = [
    Fault::Io(Edge::Before),
    Fault::Io(Edge::After),
    Fault::PowerCut(Edge::Before),
    Fault::PowerCut(Edge::After),
];

/// A direct transaction with data and its images out of order.
fn mixed(order: CommitOrder) -> (Image, Context, Vec<Volume>, Vec<Txn>) {
    let (start, ctx, mut volume) = formatted(order, 128);
    let mut states = vec![volume.clone()];
    let mut txns = Vec::new();
    for acts in [
        vec![Act::Mkdir("d"), Act::Create("a"), Act::Create("b")],
        vec![Act::Write("a", 0, vec![1, 2]), Act::Write("b", 3, vec![3])],
        vec![Act::Write("a", 1, vec![4]), Act::Rename("a", "b")],
    ] {
        txns.push(laid(&volume.apply(&acts), Lie::Reversed));
        states.push(volume.clone());
    }
    (start, ctx, states, txns)
}

/// Every operation of the last commit of `mixed` fails, before or after its effect. The
/// writer stops, the error names the step, and a restart finds the last acknowledged state,
/// or the new one if its flush had its effect.
#[test]
fn every_operation_of_a_direct_commit_fails() {
    let mut book = Book::new("faults-direct");
    for order in [CommitOrder::TwoFlush, CommitOrder::DataCheck] {
        let (start, ctx, states, txns) = mixed(order);
        let homes: Vec<_> = states[3].homes.keys().copied().collect();
        let mut run = |fault: Option<(usize, Fault)>, total: usize| -> usize {
            let name = format!("{order:?}, {fault:?}");
            let (ops, tape) = session(&start, &ctx, ALL, |tape, writer, _| {
                for txn in &txns[..2] {
                    borrow(txn, |t| writer.commit(tape, t)).unwrap();
                }
                let (from, at) = (tape.log.len(), tape.sim.trace().len());
                if let Some((i, fault)) = fault {
                    tape.sim.inject_at(at + i, fault).unwrap();
                }
                let result = borrow(&txns[2], |t| writer.commit(tape, t));
                assert_eq!(result.is_err(), fault.is_some());
                assert_eq!(writer.is_stopped(), fault.is_some());
                assert!(
                    matches!(result, Ok(_) | Err(WriteError::Io { .. })),
                    "{result:?}"
                );
                if fault.is_some() {
                    // No pin is newer than the last success.
                    for (home, bytes) in &states[2].homes {
                        let pin = writer
                            .pinned(*home)
                            .map_or_else(|| peek(&start, *home), |p| *p);
                        assert!(pin == **bytes, "{name}: the pin of {home}");
                    }
                    let again = borrow(&txns[2], |t| writer.commit(tape, t));
                    assert_eq!(again, Err(WriteError::Stopped));
                }
                let state = crate::tape::state(writer, &homes);
                book.note(&name, &result, &tape.log[from..], &state);
                tape.log.len() - from
            });
            let image = fate(&mut book, &name, &tape.sim.into_durable(), &ctx).unwrap();
            let last = fault.is_none_or(|(i, f)| {
                let after = matches!(f, Fault::Io(Edge::After) | Fault::PowerCut(Edge::After));
                after && i + 1 == total
            });
            let state = &states[if last { 3 } else { 2 }];
            state.check(&mut reader(&image), &[]).unwrap();
            ops
        };
        let ops = run(None, 0);
        for i in 0..ops {
            for fault in FAULTS {
                assert_eq!(run(Some((i, fault)), ops), i + 1);
            }
        }
        println!("FAULTS,direct,{order:?},operations={ops}");
    }
    book.close(include_str!("main/faults-direct.txt"));
}

/// The same for a plan with data and for one without. The plan is finished after a failure,
/// its blocks stay reserved until it is dropped, and the group takes no more work.
#[test]
fn every_operation_of_a_plan_fails() {
    let mut book = Book::new("faults-plan");
    for (order, mode) in [
        (CommitOrder::TwoFlush, MODES[0]),
        (CommitOrder::TwoFlush, MODES[1]),
        (CommitOrder::DataCheck, MODES[2]),
    ] {
        let (start, ctx) = ground(512, 4_000, mode);
        let goal = ctx.group.data_start() + 300;
        let homes = [ctx.group.start(), ctx.group.bitmap_start(), goal];
        for with_data in [false, true] {
            let act = |tape: &mut Tape,
                       writer: &mut Writer<'_>,
                       ledger: &mut Allocator<'_>,
                       book: &mut Book,
                       fault: Option<(usize, Fault)>| {
                let name = format!("{order:?}, {mode:?}, data {with_data}, {fault:?}");
                plant_file(tape, writer, ledger, &ctx).unwrap();
                let old = Change {
                    add: vec![(0, 2, goal + 40, 2)],
                    drop: vec![],
                    tag: 1,
                };
                change_file(tape, writer, ledger, &ctx, order, &old).unwrap();
                let mut sheets = Sheets::new(16, 16);
                let (mut plan, blocks) = if with_data {
                    let change = Change {
                        add: vec![(5, 2, goal + 9, 2), (9, 1, goal, 1)],
                        drop: vec![0],
                        tag: 2,
                    };
                    let need = Need::images(16).with(Purpose::Ordinary, 3);
                    let mut plan = ledger.begin(tape, writer, sheets.storage(), &need).unwrap();
                    let filled = fill_change(tape, writer, ledger, &ctx, &mut plan, &change);
                    (plan, filled.unwrap().1)
                } else {
                    (
                        plan_move(tape, writer, ledger, &mut sheets, goal)
                            .unwrap()
                            .0,
                        vec![],
                    )
                };
                let data: Vec<_> = blocks.iter().map(|(b, bytes)| (*b, &**bytes)).collect();
                let (from, at) = (tape.log.len(), tape.sim.trace().len());
                if let Some((i, fault)) = fault {
                    tape.sim.inject_at(at + i, fault).unwrap();
                }
                let result = ledger.commit(tape, writer, &mut plan, &data, order);
                assert_eq!(result.is_err(), fault.is_some());
                let state = states(writer, ledger, &homes);
                let ops = tape.log.len() - from;
                let again = ledger.commit(tape, writer, &mut plan, &data, order);
                assert!(again.is_err());
                if fault.is_some() {
                    assert!(matches!(
                        result,
                        Err(PlanError::Write(WriteError::Io { .. }))
                    ));
                }
                ledger.abort(plan);
                let need = Need::images(2);
                let next = ledger.begin(tape, writer, sheets.storage(), &need);
                let next = next.map(|p| p.id());
                let state = format!("{state}|again {again:?}|next {next:?}");
                book.note(&name, &result, &tape.log[from..], &state);
                (ops, name)
            };
            let ((ops, name), tape) =
                session(&start, &ctx, ALL, |t, w, l| act(t, w, l, &mut book, None));
            fate(&mut book, &name, &tape.sim.into_durable(), &ctx).unwrap();
            for i in 0..ops {
                for fault in FAULTS {
                    let ((_, name), tape) = session(&start, &ctx, ALL, |t, w, l| {
                        act(t, w, l, &mut book, Some((i, fault)))
                    });
                    let image = tape.sim.into_durable();
                    let after =
                        matches!(fault, Fault::Io(Edge::After) | Fault::PowerCut(Edge::After));
                    let image = fate(&mut book, &name, &image, &ctx).unwrap();
                    // Acknowledged were 10 and 11. The last flush makes 12 durable.
                    let newest = 10 + u64::from(after && i + 1 == ops);
                    let ((), _) = session(&image, &ctx, ALL, |tape, writer, _| {
                        assert_eq!(writer.newest(), newest, "{name}");
                        let mut page = [0; 4096];
                        View::new(tape, writer).anchor(&mut page).unwrap();
                    });
                }
            }
            println!("FAULTS,plan,{order:?},{mode:?},data={with_data},operations={ops}");
        }
    }
    book.close(include_str!("main/faults-plan.txt"));
}

/// Power fails at every flush of `mixed`, with any choice of what the cache kept: all of
/// them for a flush of up to 8 blocks, and a sample with torn blocks for the rest.
#[test]
fn power_fails_at_every_flush() {
    let mut book = Book::new("cuts");
    for order in [CommitOrder::TwoFlush, CommitOrder::DataCheck] {
        let (start, ctx, states, txns) = mixed(order);
        let mut plan: Vec<_> = txns.into_iter().map(Do::Commit).collect();
        plan.push(Do::Checkpoint);
        let history = run(&start, &ctx, &plan);
        let mut hash = Hash::NEW;
        let coverage = survivors(&history, 0, 256, 0x4b31, |s| {
            let (recovery, image, damage) = crate::rig::reopen(&s.image, &ctx).unwrap();
            let state = &states[s.expect];
            assert_eq!(
                recovery.classification.newest, state.sequence,
                "{}",
                s.label
            );
            assert!(damage.is_empty());
            state.check(&mut reader(&image), &[]).unwrap();
            hash.text(&s.label);
            hash.text(&format!("{:?}", recovery.classification));
            for home in state.homes.keys() {
                hash.block(&peek(&image, *home));
            }
        });
        println!("CUTS,{order:?},{coverage:?}");
        let commits = history
            .steps
            .iter()
            .filter(|s| matches!(s.0, Kind::Commit(_)));
        assert_eq!(commits.count(), 3);
        book.note(&format!("{order:?}"), &coverage, &[], &format!("{hash:?}"));
    }
    book.close(include_str!("main/cuts.txt"));
}

/// Real namespace operations with names in no order. After each, and after a crash and a
/// restart, the raw reader of the tests and the format 2 checker agree and find nothing.
#[test]
fn names_and_a_clean_check() {
    let mut book = Book::new("names");
    for order in world::ORDERS {
        let (start, ctx) = world::fresh(900, order);
        let mut tape = Tape::of(&start);
        let told = world::open(&mut tape, &ctx, order, |w: &mut World<'_, '_, '_, Tape>| {
            use crate::world::Op::{Create, Link, Mkdir, Rename, Rmdir, Unlink};
            let name = |i: u64| world::name(i, 9 + i as usize % 40);
            let mut lengths = BTreeSet::new();
            let mut go = |w: &mut World<'_, '_, '_, Tape>, op: world::Op| {
                let from = w.device.log.len();
                let what = format!("{order:?}, {}", crate::tape::hash_of(&op));
                let done = w.run(&op).unwrap();
                let homes: Vec<_> = (ctx.group.start()..ctx.group.start() + 20)
                    .chain(ctx.group.bitmap_start()..ctx.group.end())
                    .collect();
                let state = states(w.writer, w.ledger, &homes);
                lengths.insert(w.last.images);
                book.note(&what, &done, &w.device.log[from..], &state);
                match done {
                    world::Done::New(number) => number,
                    _ => 0,
                }
            };
            let dir = go(w, Mkdir(1, name(0)));
            let mut files = Vec::new();
            for i in [7, 3, 9, 1, 8, 2, 6, 4, 5] {
                files.push(go(w, Create(if i % 2 == 0 { 1 } else { dir }, name(i))));
            }
            for i in 10..60 {
                go(w, Create(dir, name(i)));
            }
            go(w, Link(files[0], 1, name(70)));
            go(w, Rename(dir, name(3), 1, name(71), false));
            go(w, Rename(dir, name(9), 1, name(8), true));
            go(w, Unlink(dir, name(1)));
            let empty = go(w, Mkdir(dir, name(72)));
            assert!(empty > 0);
            go(w, Rmdir(dir, name(72)));
            assert!(lengths.len() > 2, "{lengths:?}");
            w.state()
        });
        assert!(tape.log.contains(&Op::Flush));
        let image = tape.sim.into_durable();
        let (state, homes) = world::recovered(&image, &ctx);
        assert_eq!(state, told);
        // `recovered` ran the checker over the homes. Once more by name.
        let (status, codes) = world::check::verdict(&homes);
        println!("FSCK,{order:?},{status:?},{codes:?}");
        assert_eq!(status, astrafs_core::format2::fsck::Status::Clean);
        assert_eq!(state_of(&homes, &ctx), told);
        fate(&mut book, &format!("{order:?}"), &image, &ctx).unwrap();
    }
    book.close(include_str!("main/names.txt"));
}

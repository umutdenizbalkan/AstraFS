// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Several operations in one plan, dropped plans and competing plans.

use crate::{
    desk::Sheets,
    model::Model,
    rig::Rng,
    world::{Done, ORDERS, Op, PURPOSES, apply, fresh, name, on, recovered, sized},
};
use astrafs_core::format2::{
    alloc::{Need, PlanError, Purpose},
    names::NameError,
    namespace::Namespace,
};

fn b(s: &str) -> Vec<u8> {
    s.as_bytes().to_vec()
}

/// Operations that meet in the same blocks: both trees split, later changes
/// use the new roots, and blocks of this plan become unnecessary again.
#[test]
fn one_plan_grows_and_shrinks_the_same_trees() {
    for order in ORDERS {
        let (image, ctx) = fresh(300, order);
        let ((), image) = on(&image, &ctx, order, |w| {
            for i in 0..13 {
                w.make(Op::Create(1, name(i, 255)));
            }
            let before = w.state();
            let sequence = w.writer.newest();
            let mut most = 0;
            w.plan(|ns, plan| {
                for i in 13..40 {
                    apply(ns, plan, &Op::Create(1, name(i, 255)), 50)?;
                    most = most.max(plan.images());
                }
                for i in (0..40).map(|i| i * 11 % 40) {
                    apply(ns, plan, &Op::Unlink(1, name(i, 255)), 50)?;
                    most = most.max(plan.images());
                }
                // The anchor, the inode leaf and the bitmap block. Every new
                // block of this plan is gone again.
                assert_eq!(plan.images(), 3);
                assert!(PURPOSES.iter().all(|p| plan.drawn(*p).0 == 0));
                Ok(())
            })
            .unwrap();
            println!("ONE PLAN,operations=67,most images={most}");
            assert_eq!(w.writer.newest(), sequence + 1);
            let after = w.state();
            assert_eq!((after.used.len(), after.inodes.len()), (1, 1));
            assert_eq!(after.next_inode, before.next_inode + 27);
            // A whole small tree in one step.
            w.plan(|ns, plan| {
                let Done::New(a) = apply(ns, plan, &Op::Mkdir(1, b("a")), 60)? else {
                    panic!()
                };
                let Done::New(c) = apply(ns, plan, &Op::Mkdir(a, b("c")), 60)? else {
                    panic!()
                };
                let Done::New(f) = apply(ns, plan, &Op::Create(c, b("f")), 60)? else {
                    panic!()
                };
                apply(ns, plan, &Op::Link(f, a, b("g")), 60)?;
                apply(ns, plan, &Op::Rename(a, b("c"), 1, b("c"), true), 60)?;
                apply(ns, plan, &Op::Rename(c, b("f"), a, b("g2"), true), 60)?;
                // A refusal between two steps harms neither.
                let refused = apply(ns, plan, &Op::Rmdir(1, b("a")), 60);
                assert_eq!(refused, Err(NameError::NotEmpty));
                apply(ns, plan, &Op::Unlink(a, b("g")), 60)
            })
            .unwrap();
            let state = w.state();
            let a = state.find(1, b"a").unwrap().1.inode;
            assert_eq!(state.names[&a].len(), 1);
            assert_eq!(state.find(a, b"g2").unwrap().1.kind, 8);
        });
        recovered(&image, &ctx);
    }
}

/// The ledger has no slot for one more new block. The refused operation gives
/// back its promise and the blocks it already had, and the plan commits.
#[test]
fn a_refusal_between_two_new_blocks_undoes_the_first() {
    let (mut partly, mut plans) = (0, 0);
    // Different numbers of blocks before the last slot.
    for short in 0..12 {
        let (image, ctx) = fresh(600, ORDERS[0]);
        let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
            for i in 0..short {
                w.make(Op::Create(1, name(9_000 + i, 9)));
            }
            let mut files = 0;
            w.plan(|ns, plan| {
                loop {
                    let before = (plan.drawn(Purpose::Ordinary), plan.images());
                    let op = Op::Create(1, name(files, 255));
                    let runs = ns.ledger.stats.searched;
                    match apply(ns, plan, &op, 5) {
                        Ok(_) => files += 1,
                        Err(NameError::Plan(PlanError::Resource(_))) => {
                            assert_eq!((plan.drawn(Purpose::Ordinary), plan.images()), before);
                            assert_eq!(ns.ledger.promised(Purpose::Ordinary), before.0.1);
                            partly += u64::from(ns.ledger.stats.searched > runs);
                            return Ok(());
                        }
                        Err(error) => return Err(error),
                    }
                }
            })
            .unwrap();
            plans += 1;
            assert_eq!(w.state().names[&1].len() as u64, short + files);
            w.make(Op::Create(1, b("after")));
        });
        recovered(&image, &ctx);
    }
    println!("LAST SLOT,plans={plans},after a first new block={partly}");
    assert!(partly > 0);
}

/// Random groups of operations against the model. A third of the plans is
/// dropped, which must leave no trace.
#[test]
fn random_groups_of_operations() {
    const SEED: u64 = 0x3c41;
    let mut rng = Rng(SEED);
    let (image, ctx) = fresh(1_500, ORDERS[0]);
    let mut model = Model::new();
    let (mut plans, mut dropped, mut operations, mut most) = (0, 0, 0, 0);
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        for step in 0..sized(800) as i64 {
            let growing = step / 100 % 2 == 0;
            let drop = rng.below(3) == 0;
            let wanted = 1 + rng.below(25);
            let sequence = w.writer.newest() + 1;
            let mut next = model.clone();
            let result = w.plan(|ns, plan| {
                next = model.clone();
                let mut done = 0;
                for i in 0..wanted {
                    let op = crate::scale::choose(&mut rng, &next, growing);
                    let mut trial = next.clone();
                    match apply(ns, plan, &op, 100 + step) {
                        Ok(got) => {
                            assert_eq!(trial.apply(&op, 100 + step, sequence), Ok(got));
                            next = trial;
                            done += 1;
                        }
                        // The plan is full. What it holds is still whole.
                        Err(NameError::Plan(PlanError::Images { .. } | PlanError::Resource(_))) => {
                            break;
                        }
                        Err(NameError::Plan(PlanError::CheckpointRequired(_))) if i > 0 => break,
                        Err(error @ NameError::Plan(_)) => return Err(error),
                        Err(error) => {
                            let want = trial.apply(&op, 100 + step, sequence);
                            assert_eq!(want, Err(crate::model::refusal(&error)));
                        }
                    }
                }
                most = most.max(plan.images());
                if drop {
                    // Any error drops the plan.
                    return Err(NameError::Root);
                }
                Ok(done)
            });
            plans += 1;
            match result {
                Ok(done) => {
                    model = next;
                    operations += done;
                }
                Err(NameError::Root) => dropped += 1,
                Err(error) => panic!("{error:?}"),
            }
            assert!(PURPOSES.iter().all(|p| w.ledger.promised(*p) == 0));
            if step % 5 == 0 || drop {
                model.check(&w.state(), &ctx.hash_key);
            }
        }
    });
    println!(
        "GROUPS,seed={SEED:#x},plans={plans},dropped={dropped},operations={operations},\
         most images={most}"
    );
    model.check(&recovered(&image, &ctx).0, &ctx.hash_key);
}

/// Two plans from one state. The second to commit is stale, publishes nothing
/// and returns its promises.
#[test]
fn a_competing_plan_is_stale() {
    for order in ORDERS {
        let (image, ctx) = fresh(200, order);
        let ((), image) = on(&image, &ctx, order, |w| {
            let mut other = Sheets::new(250, 64);
            let mut sheets = Sheets::new(250, 64);
            let need = Need::default();
            let writer = &mut *w.writer;
            let mut first = w
                .ledger
                .begin(w.device, writer, sheets.storage(), &need)
                .unwrap();
            let mut second = w
                .ledger
                .begin(w.device, writer, other.storage(), &need)
                .unwrap();
            let mut ns = Namespace {
                device: &mut *w.device,
                writer,
                ledger: &mut *w.ledger,
                work: &mut *w.work,
                is_open: &|_| false,
                counts: Default::default(),
            };
            // Both take number 2, and different blocks.
            let one = apply(&mut ns, &mut first, &Op::Create(1, b("one")), 5);
            let two = apply(&mut ns, &mut second, &Op::Create(1, b("two")), 5);
            assert_eq!((one, two), (Ok(Done::New(2)), Ok(Done::New(2))));
            w.ledger
                .commit(w.device, writer, &mut second, &[], order)
                .unwrap();
            let mut ns = Namespace {
                device: &mut *w.device,
                writer,
                ledger: &mut *w.ledger,
                work: &mut *w.work,
                is_open: &|_| false,
                counts: Default::default(),
            };
            let late = apply(&mut ns, &mut first, &Op::Create(1, b("late")), 5);
            assert_eq!(late, Err(NameError::Plan(PlanError::Stale)));
            let commit = w.ledger.commit(w.device, writer, &mut first, &[], order);
            assert_eq!(commit, Err(PlanError::Stale));
            w.ledger.abort(first);
            w.ledger.abort(second);
            assert!(PURPOSES.iter().all(|p| w.ledger.promised(*p) == 0));
            let state = w.state();
            assert_eq!(state.names[&1].len(), 1);
            assert_eq!(w.run(&Op::Create(1, b("one"))), Ok(Done::New(3)));
        });
        recovered(&image, &ctx);
    }
}

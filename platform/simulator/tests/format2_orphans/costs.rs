// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Work, memory and time of the operations with orphans. The lines that start with
//! ORPHAN COST, STACK and CPU are the tables of `doc/format2-orphans.md`.

use crate::{
    bench::{Bench, MODES, PLAIN, step},
    desk::Sheets,
    lab::{Lab, fragmented, lab, name_with, names, table, unlink},
    model::{BLOCK, FileOp},
    stack,
    tree::orphanage,
    world::{ORDERS, Op, at, attributes, fresh, name},
};
use astrafs_core::format2::{
    alloc::Need, files::Files, opens::Opens, query::FileData, reclaim::Reclaimer,
};
use astrafs_simulator::{Operation, Simulator};
use std::time::{Duration, Instant};

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;

fn cost(
    l: &mut L<'_, '_, '_, '_, '_, '_>,
    what: &str,
    act: impl FnOnce(&mut L<'_, '_, '_, '_, '_, '_>),
) {
    l.b.w.checkpoint();
    let from = l.b.w.device.trace().len();
    act(l);
    let trace = &l.b.w.device.trace()[from..];
    let count = |f: fn(&Operation) -> bool| trace.iter().filter(|op| f(op)).count();
    let (c, m) = (l.b.w.last, l.b.last);
    println!(
        "ORPHAN COST,{what},reads={},images={},writes={},flushes={},leaves={},bitmaps={},\
         new={},freed={}",
        count(|op| matches!(op, Operation::Read(_))),
        m.images,
        count(|op| matches!(op, Operation::Write(_))),
        count(|op| matches!(op, Operation::Flush)),
        m.leaves,
        m.bitmaps,
        c.allocated,
        c.freed
    );
}

/// The reads of a step do not grow with what is left.
#[test]
fn ordinary_steps() {
    for mode in MODES {
        let (image, ctx) = fragmented(mode, 140, 8);
        lab(&image, &ctx, mode, |l| {
            let what = |s: &str| format!("{mode:?},{s}");
            l.try_open(2).unwrap();
            let number = l.b.w.make(Op::Create(1, b"small".to_vec()));
            l.try_open(number).unwrap();
            cost(l, &what("unlink of a file in use"), |l| {
                l.name(&unlink("small")).unwrap();
            });
            l.close(number);
            cost(l, &what("removal of an empty file"), |l| {
                l.reclaim().unwrap();
            });
            cost(l, &what("first part of a truncate"), |l| {
                let (opens, handle) = (&mut l.opens, &l.handles[&2][0]);
                let op = FileOp::Truncate(3 * BLOCK);
                l.b.plan(|files, plan, _| step(files, plan, opens.file(handle).unwrap(), &op, 5))
                    .unwrap();
            });
            for part in 1..4 {
                cost(l, &what(&format!("part {part}")), |l| {
                    l.reclaim().unwrap();
                });
            }
            cost(l, &what("unlink during a truncate"), |l| {
                l.name(&unlink("file0")).unwrap();
            });
            l.close(2);
            cost(l, &what("part of a removal"), |l| {
                l.reclaim().unwrap();
            });
        });
    }
    // Trees of three levels.
    let (new, ctx) = fresh(4_000, ORDERS[0]);
    let mut plant = orphanage(&ctx, 600, (2..502).collect(), crate::plant::packed(500, 4));
    plant.inode_plot = crate::plant::packed(601, 3);
    let image = plant.image(&new);
    lab(&image, &ctx, PLAIN, |l| {
        cost(l, "one of 500 orphans", |l| {
            l.reclaim().unwrap();
        });
        l.try_open(550).unwrap();
        cost(l, "unlink beside 499 orphans", |l| {
            l.name(&Op::Unlink(1, name(548, 9))).unwrap();
        });
        cost(l, "a call with nothing to do", |l| {
            l.b.plan(|files, plan, _| {
                let mut worker = Reclaimer::new();
                let mut entries = table(1);
                let mut none = Opens::new(files.writer, &mut entries);
                // The number is not an orphan.
                files.reclaim_inode(plan, &mut none, 560)?;
                worker.wake();
                Ok(())
            })
            .unwrap();
        });
    });
}

/// Time for the parts of a long truncate by the slots for released extents. The check
/// of a commit compares released extents with each other.
#[test]
fn processor_time() {
    let (image, ctx) = fragmented(PLAIN, 220, 8);
    for slots in [16, 32, 64, 128, 256] {
        lab(&image, &ctx, PLAIN, |l| {
            l.b.w.sheets = Sheets::new(250, slots);
            l.try_open(2).unwrap();
            let (opens, handle) = (&mut l.opens, &l.handles[&2][0]);
            let op = FileOp::Truncate(BLOCK);
            l.b.plan(|files, plan, _| step(files, plan, opens.file(handle).unwrap(), &op, 5))
                .unwrap();
            let (mut plans, mut commits, mut steps, mut freed) =
                (Duration::ZERO, Duration::ZERO, 0, 0);
            loop {
                if l.b.w.writer.checkpoint_due().is_some() {
                    l.b.w.checkpoint();
                }
                let start = Instant::now();
                let mut middle = start;
                let (opens, worker) = (&mut l.opens, &mut l.worker);
                let result = l.b.plan(|files, plan, _| {
                    let done = files.reclaim(plan, opens, worker);
                    middle = Instant::now();
                    done
                });
                let done = result.unwrap();
                if matches!(done, astrafs_core::format2::reclaim::Reclaimed::Idle) {
                    break;
                }
                plans += middle - start;
                commits += middle.elapsed();
                steps += 1;
                freed += l.b.w.last.freed;
            }
            println!(
                "CPU,slots={slots},steps={steps},blocks={freed},us in a step={},us in a commit={}",
                plans.as_micros() / steps,
                commits.as_micros() / steps
            );
        });
    }
}

#[test]
fn stack_use() {
    let used = stack::measure("costs::stack_child");
    assert!(used <= if cfg!(debug_assertions) { 128 } else { 24 });
}

/// Names, files without names, long truncates and every kind of step in one plan each,
/// on a thread with some of its stack taken. Runs only as a child of [`stack_use`].
#[test]
fn stack_child() {
    if !stack::is_child() {
        return;
    }
    let (image, ctx) = fragmented(MODES[1], 61, 8);
    lab(&image, &ctx, MODES[1], |l| {
        l.try_open(2).unwrap();
        l.b.w.sheets = Sheets::new(250, 40);
        let handle = l.handles.remove(&2).unwrap().pop().unwrap();
        let mut handle = Some(handle);
        let Lab {
            b, opens, worker, ..
        } = l;
        let Bench {
            w,
            work,
            heap,
            table,
            ..
        } = &mut **b;
        for part in 0..8 {
            if w.writer.checkpoint_due().is_some() {
                w.checkpoint();
            }
            let need = Need::default();
            let mut plan = w
                .ledger
                .begin(w.device, w.writer, w.sheets.storage(), &need)
                .unwrap();
            let mut data = FileData::new(heap, table);
            let mut files = Files {
                device: &mut *w.device,
                writer: &*w.writer,
                ledger: &mut *w.ledger,
                work,
                data: &mut data,
                order: w.order,
                counts: Default::default(),
            };
            stack::on_thread(|| {
                match part {
                    0 => {
                        let _ = names(&mut files, &|_| false)
                            .create_unnamed(&mut plan, &attributes(3), at(3))
                            .unwrap();
                    }
                    1 => {
                        let file = opens.file(handle.as_ref().unwrap()).unwrap();
                        step(&mut files, &mut plan, file, &FileOp::Truncate(9), 5).unwrap();
                    }
                    2 => {
                        let op = unlink("file0");
                        name_with(&mut files, &mut plan, opens, &op, 5).unwrap();
                    }
                    _ => {
                        files.reclaim(&mut plan, opens, worker).unwrap();
                    }
                }
                if part == 3
                    && let Some(handle) = handle.take()
                {
                    opens.close(handle);
                }
            });
            if plan.images() != 0 {
                w.ledger
                    .commit(w.device, w.writer, &mut plan, &[], w.order)
                    .unwrap();
            }
            w.ledger.abort(plan);
            opens.settle();
        }
    });
}

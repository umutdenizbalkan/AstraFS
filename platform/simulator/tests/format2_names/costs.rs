// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Work, memory and space of the operations. The lines that start with COST,
//! STACK and RESERVE are the tables of `doc/format2-namespace.md`.

use crate::{
    crash::{cases, prepared},
    world::{Done, ORDERS, Op, World, fresh, name, on, recovered, sized},
};
use astrafs_core::format2::{
    alloc::{PlanError, Purpose},
    mutate::{Notes, WORK_PAGES, Workspace},
    names::NameError,
};
use astrafs_simulator::{Operation, Simulator};

/// Run one operation and print what it did. Returns the device reads.
fn cost(w: &mut World<'_, '_, '_, Simulator>, what: &str, op: &Op) -> u64 {
    let from = w.device.trace().len();
    let result = w.run(op);
    let trace = &w.device.trace()[from..];
    let count = |f: fn(&Operation) -> bool| trace.iter().filter(|op| f(op)).count() as u64;
    let reads = count(|op| matches!(op, Operation::Read(_)));
    let writes = count(|op| matches!(op, Operation::Write(_)));
    let flushes = count(|op| matches!(op, Operation::Flush));
    let c = w.last;
    println!(
        "COST,{what},{},visited={},reads={reads},pins={},staged={},images={},new={},freed={},\
         bitmaps searched={},summary reads={},bytes written={},flushes={flushes}",
        if result.is_ok() { "done" } else { "refused" },
        c.walks.visits,
        c.walks.pin_hits,
        c.walks.staged_hits,
        c.images,
        c.allocated,
        c.freed,
        c.ledger.searched,
        c.ledger.summary_reads,
        4096 * writes,
    );
    // A point operation reads a few paths, whatever the group holds.
    assert!(reads <= 60, "{what}: {reads}");
    assert_eq!(result.is_ok(), writes > 0 || result == Ok(Done::Unchanged));
    reads
}

/// All operations in a group of 4,000 files, with homes on the device only and
/// then with the newest blocks in memory.
#[test]
fn ordinary_operations() {
    let (image, ctx) = fresh(4_000, ORDERS[0]);
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        let sub = w.make(Op::Mkdir(1, b"sub".to_vec()));
        let other = w.make(Op::Mkdir(1, b"other".to_vec()));
        for i in 0..4_000 {
            w.make(Op::Create(1, name(i, 40)));
        }
        for i in 0..20 {
            w.make(Op::Create(sub, name(i, 40)));
        }
        w.make(Op::Mkdir(sub, b"leaf".to_vec()));
        let n = |i| name(i, 40);
        let ops = [
            ("create", Op::Create(1, n(10_000))),
            ("mkdir", Op::Mkdir(1, n(10_001))),
            ("link", Op::Link(100, 1, n(10_002))),
            ("unlink one of two names", Op::Unlink(1, n(10_002))),
            ("unlink the last name", Op::Unlink(1, n(1_500))),
            ("rmdir", Op::Rmdir(1, n(10_001))),
            (
                "rename in one directory",
                Op::Rename(1, n(2_000), 1, n(10_003), true),
            ),
            (
                "rename between directories",
                Op::Rename(1, n(2_001), sub, n(10_004), true),
            ),
            ("replacing rename", Op::Rename(1, n(2_002), sub, n(3), true)),
            (
                "directory move",
                Op::Rename(sub, b"leaf".to_vec(), other, n(1), true),
            ),
            ("refused: name exists", Op::Create(1, n(5))),
            ("refused: no such name", Op::Unlink(1, n(77_777))),
            (
                "refused: below itself",
                Op::Rename(1, b"other".to_vec(), other, n(2), true),
            ),
        ];
        for warm in [false, true] {
            for (what, op) in &ops {
                if !warm {
                    w.checkpoint();
                }
                // The same operations again, on other names.
                let op = if warm { shift(op) } else { op.clone() };
                let what = format!("{what},{}", if warm { "pinned" } else { "cold" });
                if warm && matches!(op, Op::Rmdir(..)) {
                    let Op::Rmdir(dir, name) = op.clone() else {
                        panic!()
                    };
                    w.run(&Op::Mkdir(dir, name)).ok();
                }
                cost(w, &what, &op);
            }
        }
    });
    recovered(&image, &ctx);
}

/// Another name of the same kind, for a second round.
fn shift(op: &Op) -> Op {
    let next =
        |n: &Vec<u8>| match u64::from_str_radix(&String::from_utf8_lossy(&n[..6.min(n.len())]), 16)
        {
            Ok(tag) if tag >= 1_500 && tag != 10_002 => name(tag + 100, 40),
            _ => n.clone(),
        };
    match op {
        Op::Create(d, n) => Op::Create(*d, next(n)),
        Op::Mkdir(d, n) => Op::Mkdir(*d, next(n)),
        Op::Link(f, d, n) => Op::Link(*f, *d, next(n)),
        Op::Unlink(d, n) => Op::Unlink(*d, next(n)),
        Op::Rmdir(d, n) => Op::Rmdir(*d, next(n)),
        Op::Rename(a, x, b, y, r) if x == b"leaf" => Op::Rename(*b, y.clone(), *a, x.clone(), *r),
        Op::Rename(a, x, b, y, r) if y == &name(3, 40) => {
            Op::Rename(*a, next(x), *b, name(4, 40), *r)
        }
        Op::Rename(a, x, b, y, r) => Op::Rename(*a, next(x), *b, next(y), *r),
    }
}

/// The cases with splits, merges and root changes.
#[test]
fn operations_that_change_the_shape() {
    for case in cases() {
        let (image, ctx) = prepared(&case, ORDERS[0]);
        on(&image, &ctx, ORDERS[0], |w| {
            cost(w, case.what, &case.op);
        });
    }
}

/// Working memory is one fixed value: 19 pages, and what the operations note about them.
#[test]
fn working_memory_is_fixed() {
    assert_eq!(WORK_PAGES, 19);
    let notes = size_of::<Notes>();
    assert!(notes <= 1920, "{notes}");
    assert_eq!(size_of::<Workspace>(), WORK_PAGES * 4096 + notes);
    println!("MEMORY,notes={notes}");
    println!("MEMORY,workspace={}", size_of::<Workspace>());
}

const BALLAST: &str = "ASTRAFS_TEST_BALLAST";
/// Start the thread and do nothing, to know what the thread itself takes.
const IDLE: &str = "ASTRAFS_TEST_BALLAST_IDLE";
const THREAD: usize = 512 * 1024;

/// Take at least `bytes` of the stack, then call `f`.
#[inline(never)]
fn sink(bytes: usize, f: &mut dyn FnMut()) {
    let page = std::hint::black_box([1u8; 240]);
    if bytes > 0 {
        let here = std::ptr::from_ref(&page).addr();
        sink_from(here, bytes, f);
    } else {
        f();
    }
    std::hint::black_box(&page);
}

/// Descend until the stack has grown by `bytes` since `top`.
#[inline(never)]
fn sink_from(top: usize, bytes: usize, f: &mut dyn FnMut()) {
    let page = std::hint::black_box([1u8; 240]);
    if top.abs_diff(std::ptr::from_ref(&page).addr()) < bytes {
        sink_from(top, bytes, f);
    } else {
        f();
    }
    std::hint::black_box(&page);
}

/// The most ballast, in KiB, with which all cases still succeed on a stack of
/// [`THREAD`] bytes.
fn most_ballast(idle: bool) -> usize {
    let works = |size: usize| {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "costs::stack_child", "--test-threads=1"]);
        child.env(BALLAST, (size * 1024).to_string());
        if idle {
            child.env(IDLE, "1");
        }
        child.output().unwrap().status.success()
    };
    // A C library may round the requested size up, so start well above it.
    let (mut low, mut high) = (0, THREAD / 1024 + 64);
    assert!(works(low) && !works(high));
    while high - low > 1 {
        let middle = usize::midpoint(low, high);
        if works(middle) {
            low = middle;
        } else {
            high = middle;
        }
    }
    low
}

/// An overflow ends the child process, which the parent sees. The difference
/// between the ballast with and without the operation is what it takes.
#[test]
fn stack_use() {
    let (idle, all) = (most_ballast(true), most_ballast(false));
    let build = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    println!("STACK,{build},KiB={}", idle - all);
    // The ceilings of `format2/stack.rs`. This harness stays as it was, because another
    // one moves the result by 1 KiB.
    let ceiling = if cfg!(debug_assertions) { 128 } else { 4 };
    assert!(idle - all <= ceiling, "{} KiB of stack", idle - all);
}

/// The operations of all cases on a thread with some of its stack taken. Runs
/// only as a child of [`stack_use`].
#[test]
fn stack_child() {
    let Ok(size) = std::env::var(BALLAST) else {
        return;
    };
    let prepared: Vec<_> = cases()
        .into_iter()
        .map(|case| {
            let (image, ctx) = prepared(&case, ORDERS[0]);
            (case, image, ctx)
        })
        .collect();
    // Recovery and the test's own frames run on a large stack. Only the
    // operation runs on the small one.
    for (case, image, ctx) in prepared {
        let size: usize = size.parse().unwrap();
        on(&image, &ctx, ORDERS[0], |w| {
            let mut heap = crate::desk::Sheets::new(250, 64);
            let need = astrafs_core::format2::alloc::Need::default();
            let writer = &*w.writer;
            let mut plan = w
                .ledger
                .begin(w.device, writer, heap.storage(), &need)
                .unwrap();
            let (device, ledger, work) = (&mut *w.device, &mut *w.ledger, &mut *w.work);
            let idle = std::env::var(IDLE).is_ok();
            let mut act = || {
                if idle {
                    return;
                }
                let mut ns = astrafs_core::format2::namespace::Namespace {
                    device: &mut *device,
                    writer,
                    ledger: &mut *ledger,
                    work: &mut *work,
                    is_open: &|_| false,
                    counts: Default::default(),
                };
                crate::world::apply(&mut ns, &mut plan, &case.op, 5).unwrap();
            };
            std::thread::scope(|scope| {
                let thread = std::thread::Builder::new().stack_size(THREAD);
                let run = move || sink(size, &mut act);
                thread.spawn_scoped(scope, run).unwrap().join().unwrap();
            });
            w.ledger.abort(plan);
        });
    }
}

/// Fill a group until creation is refused, then use what the other purposes
/// may still take, then remove everything.
fn fill(dynamic: u64) {
    let (image, ctx) = fresh(dynamic, ORDERS[0]);
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        let mut page = [0; 4096];
        let reserve = w.view().anchor(&mut page).unwrap().reserve_blocks;
        let space = ctx.group.end() - ctx.group.data_start();
        let free = |w: &mut World<'_, '_, '_, Simulator>| space - w.state().used.len() as u64;
        let dirs: Vec<_> = (0..4).map(|i| w.make(Op::Mkdir(1, name(i, 6)))).collect();
        let (mut files, mut most) = (0, 0);
        let mut names = Vec::new();
        let withheld = loop {
            let at = (dirs[files % 4], name(1_000 + files as u64, 10));
            match w.run(&Op::Create(at.0, at.1.clone())) {
                Ok(_) => names.push(at),
                Err(NameError::Plan(PlanError::NoSpace {
                    purpose, withheld, ..
                })) => {
                    assert_eq!(purpose, Purpose::Ordinary);
                    break withheld;
                }
                other => panic!("{other:?}"),
            }
            files += 1;
            most = most.max(w.last.allocated);
        };
        assert_eq!(withheld, reserve);
        let after_create = free(w);
        assert!(after_create >= reserve);
        // Renames may split into a part of the reserve. Give the names their
        // full length until one of them would need more.
        let (mut renames, mut grown) = (0, 0);
        for (i, at) in names.iter_mut().enumerate() {
            let new = name(1_000_000 + i as u64, 255);
            match w.run(&Op::Rename(at.0, at.1.clone(), at.0, new.clone(), false)) {
                Ok(_) => at.1 = new,
                Err(NameError::Plan(PlanError::NoSpace { purpose, .. })) => {
                    assert_eq!(purpose, Purpose::TreeGrowth);
                    break;
                }
                other => panic!("{other:?}"),
            }
            renames += 1;
            grown = grown.max(w.last.allocated);
        }
        let after_rename = free(w);
        assert!(renames < files && after_rename >= reserve / 4);
        // Deletion needs no block at any time.
        for (i, (dir, n)) in names.iter().enumerate() {
            w.run(&Op::Unlink(*dir, n.clone())).unwrap();
            assert_eq!(w.last.allocated, 0);
            if i == 0 {
                assert!(free(w) >= after_rename);
            }
        }
        for i in 0..4 {
            w.run(&Op::Rmdir(1, name(i, 6))).unwrap();
        }
        assert_eq!(free(w), space - 1);
        println!(
            "RESERVE,space={space},reserve={reserve},files={files},most new blocks of a creation=\
             {most},free after creations={after_create},renames={renames},most new blocks of a \
             rename={grown},free after renames={after_rename},checkpoints={}",
            w.checkpoints
        );
    });
    recovered(&image, &ctx);
}

#[test]
fn nearly_full_small_groups() {
    fill(64);
    fill(128);
}

#[test]
fn a_nearly_full_group() {
    fill(sized(1_200));
}

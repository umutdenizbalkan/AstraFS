// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Work and memory of file operations. The lines that start with COST, MEMORY
//! and STACK are the tables of `doc/format2-mappings.md`.

use crate::{
    bench::{Bench, DIGESTS, MODES, PLAIN, id, started, step, with},
    crash::{cases, prepared},
    desk::Sheets,
    generated::bytes,
    model::{BLOCK, FileOp},
    rig::{Heap, Rng},
};
use astrafs_core::format2::{
    alloc::{Converted, Need, Plan},
    files::{FileWork, Files},
    mutate::Workspace,
    query::{FileData, Intent, OpenFile},
};
use astrafs_simulator::{Operation, Simulator};

type B<'b, 'w, 'a, 'l> = Bench<'b, 'w, 'a, 'l, Simulator>;

/// Do something from cold homes and print what the device saw.
fn cost(b: &mut B<'_, '_, '_, '_>, what: &str, act: impl FnOnce(&mut B<'_, '_, '_, '_>)) -> u64 {
    b.w.checkpoint();
    b.w.last = Default::default();
    b.last = Default::default();
    let from = b.w.device.trace().len();
    act(b);
    let trace = &b.w.device.trace()[from..];
    let count = |f: fn(&Operation) -> bool| trace.iter().filter(|op| f(op)).count() as u64;
    let reads = count(|op| matches!(op, Operation::Read(_)));
    let writes = count(|op| matches!(op, Operation::Write(_)));
    let flushes = count(|op| matches!(op, Operation::Flush));
    let (c, l) = (b.w.last, b.last);
    println!(
        "COST,{what},visited={},reads={reads},file reads={},images={},data={},new={},freed={},\
         writes={writes},flushes={flushes}",
        c.walks.visits, c.walks.data_reads, l.images, l.data, c.allocated, c.freed
    );
    reads
}

/// A file with some thousand items, so that its tree has two levels, in each
/// mode. The reads do not grow with the file.
#[test]
fn ordinary_operations() {
    for mode in MODES {
        let name = match mode {
            PLAIN => "plain",
            DIGESTS => "digests",
            _ => "data check",
        };
        let (image, ctx) = started(6000, mode, 1);
        with(&image, &ctx, mode, |b| {
            let holed: Vec<_> = (0..1000)
                .map(|i| FileOp::Write(3 * i * BLOCK, vec![i as u8; 4096]))
                .collect();
            holed.chunks(40).for_each(|ops| b.batch(2, ops));
            b.run(2, &FileOp::Preallocate(4000 * BLOCK, 500 * BLOCK, false))
                .unwrap();
            b.run(2, &FileOp::Write(5000 * BLOCK, vec![3; 64 * 4096]))
                .unwrap();
            let leaves = b.w.state().files[&2].leaves;
            assert!(leaves > 8);
            println!("COST FILE,{name},leaves={leaves}");
            let some = |blocks: usize| bytes(&mut Rng(3), blocks * 4096);
            let ops = [
                ("4 KiB into a hole", FileOp::Write(1501 * BLOCK, some(1))),
                ("4 KiB overwrite", FileOp::Write(1500 * BLOCK, some(1))),
                (
                    "100 bytes overwrite",
                    FileOp::Write(1503 * BLOCK + 9, vec![1; 100]),
                ),
                ("4 KiB conversion", FileOp::Write(4100 * BLOCK, some(1))),
                ("256 KiB overwrite", FileOp::Write(5000 * BLOCK, some(64))),
                ("256 KiB append", FileOp::Write(5064 * BLOCK, some(64))),
                (
                    "1 MiB preallocation",
                    FileOp::Preallocate(6000 * BLOCK, 256 * BLOCK, false),
                ),
                ("4 KiB zero", FileOp::Zero(1506 * BLOCK, BLOCK, false)),
                ("4 KiB punch", FileOp::Punch(1509 * BLOCK, BLOCK)),
                ("truncate by 256 blocks", FileOp::Truncate(6000 * BLOCK)),
            ];
            for (what, op) in ops {
                let reads = cost(b, &format!("{name},{what}"), |b| {
                    assert_eq!(b.run(2, &op).unwrap(), 1);
                });
                // Paths of the inode and the mapping tree, bitmap, summary, and
                // the old blocks that stay in part.
                assert!(reads <= 24, "{what}: {reads}");
            }
            let reads = cost(b, &format!("{name},query"), |b| {
                b.map(2, 1501 * BLOCK, 1, Intent::Read).unwrap();
            });
            assert!(reads <= 6, "{reads}");
            let reads = cost(b, &format!("{name},read 4 KiB"), |b| {
                b.read(2, 1500 * BLOCK, 4096).unwrap();
            });
            assert!(reads <= 6, "{reads}");
            cost(b, &format!("{name},read 256 KiB"), |b| {
                b.read(2, 5000 * BLOCK, 64 * 4096).unwrap();
            });
        });
    }
}

/// Working memory is one fixed value. What a plan needs besides grows with the
/// blocks that one transaction may write, not with a file.
#[test]
fn working_memory_is_fixed() {
    assert_eq!(size_of::<Workspace>(), 19 * 4096);
    let own = size_of::<FileWork>() - size_of::<Workspace>();
    println!(
        "MEMORY,workspace={},own parts={own},entry of the data table={},open file={},converted={}",
        size_of::<FileWork>(),
        size_of::<(u64, u32)>(),
        size_of::<OpenFile>(),
        size_of::<Converted>()
    );
    assert!(own <= 4096);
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
/// between the ballast with and without the operations is what they take.
#[test]
fn stack_use() {
    let (idle, all) = (most_ballast(true), most_ballast(false));
    let build = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    println!("STACK,{build},KiB={}", idle - all);
    assert!(idle - all <= if cfg!(debug_assertions) { 128 } else { 24 });
}

/// The operations of all crash cases, a query and a read, on a thread with some
/// of its stack taken. Runs only as a child of [`stack_use`].
#[test]
fn stack_child() {
    let Ok(size) = std::env::var(BALLAST) else {
        return;
    };
    let size: usize = size.parse().unwrap();
    let idle = std::env::var(IDLE).is_ok();
    for case in cases() {
        let (image, ctx) = prepared(&case, DIGESTS);
        with(&image, &ctx, DIGESTS, |b| {
            let w = &mut *b.w;
            let mut sheets = Sheets::new(250, 128);
            let mut plan = w
                .ledger
                .begin(w.device, w.writer, sheets.storage(), &Need::default())
                .unwrap();
            let mut data = FileData::new(&mut b.heap, &mut b.table);
            let mut files = Files {
                device: &mut *w.device,
                writer: &*w.writer,
                ledger: &mut *w.ledger,
                work: &mut b.work,
                data: &mut data,
                order: DIGESTS.order,
                counts: Default::default(),
            };
            let mut file = OpenFile::new(id(2));
            let mut out = vec![0; 20_000];
            let mut act = || {
                if idle {
                    return;
                }
                for op in &case.ops {
                    step(&mut files, &mut plan, &mut file, op, 5).unwrap();
                }
                let seen: Option<&Plan<'_, Heap>> = Some(&plan);
                files.map(seen, &file, 9, 1, Intent::Read).unwrap();
                files.read(seen, &file, 9, &mut out).unwrap();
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

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Work and memory of file operations. The lines that start with COST, MEMORY
//! and STACK are the tables of `doc/format2-mappings.md`.

use crate::{
    bench::{Bench, DATA_CHECK, DIGESTS, MODES, PLAIN, id, link_in, name_in, started, step, with},
    crash::{cases, prepared},
    desk::Sheets,
    generated::bytes,
    model::{BLOCK, FileOp},
    rig::{Heap, Rng},
    stack,
    world::{Op, name},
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

#[test]
fn stack_use() {
    let used = stack::measure("costs::stack_child");
    stack::assert_within(used, 14_224);
}

/// The operations of all crash cases, a query and a read, on a thread with some
/// of its stack taken. Runs only as a child of [`stack_use`].
#[test]
fn stack_child() {
    if !stack::is_child() {
        return;
    }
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
            stack::on_thread(|| {
                for op in &case.ops {
                    step(&mut files, &mut plan, &mut file, op, 5).unwrap();
                }
                let seen: Option<&Plan<'_, Heap>> = Some(&plan);
                files.map(seen, &file, 9, 1, Intent::Read).unwrap();
                files.read(seen, &file, 9, &mut out).unwrap();
            });
            w.ledger.abort(plan);
        });
    }
}

/// Symlinks of both forms. They create an inode and a name like the operations that
/// `format2_names/stacks.rs` measures, and the record of the new inode in between.
#[test]
fn stack_use_of_symlinks() {
    let used = stack::measure("costs::symlink_child");
    // 15,030 with Rust 1.97 and 14,976 with 1.101, before KCORE1d.
    stack::assert_within(used, 15_120);
}

#[test]
fn symlink_child() {
    if !stack::is_child() {
        return;
    }
    let (image, ctx) = started(300, DATA_CHECK, 1);
    for length in [112, 113] {
        with(&image, &ctx, DATA_CHECK, |b| {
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
                order: DATA_CHECK.order,
                counts: Default::default(),
            };
            // 15 inodes and 14 long names, so that both roots split.
            for i in 0..13 {
                link_in(&mut files, &mut plan, 1, &name(i, 255), b"to", 5).unwrap();
            }
            name_in(&mut files, &mut plan, &Op::Link(2, 1, name(13, 255)), 5).unwrap();
            let (target, name) = (vec![b'x'; length], name(14, 255));
            let mut made = None;
            stack::on_thread(|| {
                made = Some(link_in(&mut files, &mut plan, 1, &name, &target, 5).unwrap());
            });
            w.ledger.abort(plan);
            assert!(made.is_none_or(|number| number == 16));
        });
    }
}

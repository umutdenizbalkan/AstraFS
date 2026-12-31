// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! File operations in pages that the host supplies (AFS-KCORE1d), dirty and never cleaned,
//! against the same ones in a new `FileWork` for each.

use crate::{
    bench::{DATA_CHECK, MODES, id, started},
    desk::Sheets,
    model::{BLOCK, FileOp},
    rig::Heap,
    stack,
    world::{World, at, attributes, name, on, recovered},
};
use astrafs_core::format2::{
    alloc::Need,
    files::{FILE_PAGES, FileMemory, FileNotes, FileSpace, FileWork, Files},
    journal::storage::Resource,
    names::InodeId,
    namespace::Namespace,
    query::{FileData, OpenFile},
    view::Counts,
};
use astrafs_simulator::Simulator;

pub enum Step {
    File(FileOp),
    Link(Vec<u8>),
}

fn steps() -> Vec<Step> {
    let bytes = |n: usize| (0..n).map(|i| i as u8 ^ 0x5a).collect::<Vec<u8>>();
    let mut all = Vec::new();
    // Separate items, so that the mapping leaves the inode and its leaves split.
    for i in 0..90 {
        all.push(Step::File(FileOp::Write(i * 2 * BLOCK, bytes(4096))));
    }
    all.extend([
        Step::File(FileOp::Preallocate(200 * BLOCK, 40 * BLOCK, false)),
        Step::File(FileOp::Write(205 * BLOCK + 9, bytes(9000))),
        Step::File(FileOp::Zero(3 * BLOCK, 30 * BLOCK, true)),
        Step::File(FileOp::Punch(20 * BLOCK + 1, 90 * BLOCK)),
        Step::Link(b"short".to_vec()),
        Step::Link(vec![b'x'; 3000]),
        Step::File(FileOp::Truncate(100 * BLOCK + 7)),
        Step::File(FileOp::Truncate(0)),
    ]);
    all
}

/// One plan and its commit. Returns what can be seen of the step.
pub fn run<W: FileMemory>(
    w: &mut World<'_, '_, '_, Simulator>,
    work: &mut W,
    file: &mut OpenFile,
    step: &Step,
) -> String {
    if w.writer.checkpoint_due().is_some() {
        w.checkpoint();
    }
    let (mut heap, mut table) = (Heap::default(), vec![(0, 0); 512]);
    let storage = w.sheets.storage();
    let mut plan = w
        .ledger
        .begin(w.device, w.writer, storage, &Need::default())
        .unwrap();
    let mut data = FileData::new(&mut heap, &mut table);
    let mut files = Files {
        device: &mut *w.device,
        writer: &*w.writer,
        ledger: &mut *w.ledger,
        work,
        data: &mut data,
        order: w.order,
        counts: Counts::default(),
    };
    let now = at(7);
    let mut done = match step {
        Step::File(op) => match op {
            FileOp::Write(at, bytes) => {
                format!("{:?}", files.write(&mut plan, file, *at, bytes, now))
            }
            FileOp::Preallocate(at, n, keep) => {
                let done = files.preallocate(&mut plan, file, *at, *n, *keep, now);
                format!("{done:?}")
            }
            FileOp::Zero(at, n, keep) => {
                format!("{:?}", files.zero(&mut plan, file, *at, *n, *keep, now))
            }
            FileOp::Punch(at, n) => format!("{:?}", files.punch(&mut plan, file, *at, *n, now)),
            FileOp::Truncate(size) => {
                format!("{:?}", files.truncate(&mut plan, file, *size, now))
            }
        },
        Step::Link(target) => {
            let root = InodeId {
                group: 1,
                number: 1,
            };
            let name = format!("link{}", target.len());
            let new = attributes(7);
            let done = files.symlink(&mut plan, root, name.as_bytes(), target, &new, now);
            format!("{done:?}")
        }
    };
    done += &format!("{:?}{}", files.counts, plan.images());
    if plan.images() != 0 {
        let blocks: Vec<_> = data.blocks().collect();
        let committed = w
            .ledger
            .commit(w.device, w.writer, &mut plan, &blocks, w.order);
        done += &format!("{committed:?}");
    }
    w.ledger.abort(plan);
    file.settle();
    done
}

#[test]
fn file_operations_agree_in_supplied_pages() {
    let mut pages = vec![[0xa5; 4096]; FILE_PAGES];
    let mut notes = FileNotes::new();
    for mode in MODES {
        let (image, ctx) = started(1200, mode, 2);
        let (new, image_new) = on(&image, &ctx, mode.order, |w| {
            let mut file = OpenFile::new(id(2));
            let run = |s: &Step| run(w, &mut *Box::<FileWork>::default(), &mut file, s);
            steps().iter().map(run).collect::<Vec<_>>()
        });
        let (used, image_used) = on(&image, &ctx, mode.order, |w| {
            let mut file = OpenFile::new(id(2));
            let mut run = |s: &Step| {
                let mut space = FileSpace::new(&mut pages, &mut notes).unwrap();
                run(w, &mut space, &mut file, s)
            };
            steps().iter().map(&mut run).collect::<Vec<_>>()
        });
        for (i, (new, used)) in new.iter().zip(&used).enumerate() {
            assert_eq!(new, used, "{mode:?}, step {i}");
            assert!(!new.contains("Err("), "step {i}: {new}");
        }
        assert!(image_new == image_used, "{mode:?}");
    }
}

#[test]
fn too_few_pages_are_refused() {
    let (mut pages, mut notes) = (vec![[0xa5; 4096]; FILE_PAGES], FileNotes::new());
    let before = format!("{notes:?}");
    for few in 0..FILE_PAGES {
        let error = FileSpace::new(&mut pages[..few], &mut notes).unwrap_err();
        assert_eq!(error.resource, Resource::Pages);
        assert_eq!((error.limit, error.needed), (few as u64, FILE_PAGES as u64));
        assert_eq!(format!("{notes:?}"), before, "{few} pages");
    }
    assert!(pages.iter().flatten().all(|b| *b == 0xa5));
    assert!(FileSpace::new(&mut pages, &mut notes).is_ok());
}

/// Symlinks of both forms, with 14 long names and 15 inodes before them, so that both roots split.
/// The `FileSpace` is made on the thread that is measured.
#[test]
fn stack_use_of_symlinks_in_supplied_pages() {
    let used = stack::measure("memory::symlink_child");
    stack::assert_within(used, 4_096);
}

#[test]
fn symlink_child() {
    if !stack::is_child() {
        return;
    }
    let (image, ctx) = started(300, DATA_CHECK, 1);
    let root = InodeId {
        group: 1,
        number: 1,
    };
    let (mut pages, mut notes) = (vec![[0xa5; 4096]; FILE_PAGES], FileNotes::new());
    for length in [112, 113] {
        let (target, new, last) = (vec![b'x'; length], attributes(7), name(14, 255));
        let ((made, state), after) = on(&image, &ctx, DATA_CHECK.order, |w| {
            let (mut heap, mut table) = (Heap::default(), vec![(0, 0); 512]);
            let mut sheets = Sheets::new(250, 128);
            let need = Need::default();
            let begun = w.ledger.begin(w.device, w.writer, sheets.storage(), &need);
            let mut plan = begun.unwrap();
            let mut data = FileData::new(&mut heap, &mut table);
            for i in 0..13 {
                let mut space = FileSpace::new(&mut pages, &mut notes).unwrap();
                let mut files = Files {
                    device: &mut *w.device,
                    writer: &*w.writer,
                    ledger: &mut *w.ledger,
                    work: &mut space,
                    data: &mut data,
                    order: w.order,
                    counts: Counts::default(),
                };
                files
                    .symlink(&mut plan, root, &name(i, 255), b"to", &new, at(5))
                    .unwrap();
            }
            let mut ns = Namespace {
                device: &mut *w.device,
                writer: &*w.writer,
                ledger: &mut *w.ledger,
                work: &mut FileSpace::new(&mut pages, &mut notes).unwrap(),
                is_open: &|_| false,
                counts: Counts::default(),
            };
            ns.link(&mut plan, id(2), root, &name(13, 255), at(5))
                .unwrap();
            let (device, ledger) = (&mut *w.device, &mut *w.ledger);
            let (writer, order) = (&*w.writer, w.order);
            let mut made = None;
            stack::on_thread(|| {
                let mut space = FileSpace::new(&mut pages, &mut notes).unwrap();
                let mut files = Files {
                    device: &mut *device,
                    writer,
                    ledger: &mut *ledger,
                    work: &mut space,
                    data: &mut data,
                    order,
                    counts: Counts::default(),
                };
                let done = files.symlink(&mut plan, root, &last, &target, &new, at(5));
                made = done.map(|record| record.number).ok();
            });
            assert_eq!(made.is_none(), stack::is_idle());
            if made.is_some() {
                let blocks: Vec<_> = data.blocks().collect();
                w.ledger
                    .commit(w.device, w.writer, &mut plan, &blocks, order)
                    .unwrap();
            }
            w.ledger.abort(plan);
            (made, w.state())
        });
        let Some(number) = made else { continue };
        assert_eq!(recovered(&after, &ctx).0, state, "{length}");
        let named = state.names[&1].values().find(|n| n.name == last).unwrap();
        assert_eq!(number, 16);
        assert_eq!((named.inode, state.names[&1].len()), (16, 16));
        // The short form is in the record, and the long one has a block of its own.
        let inline = if length == 112 { target } else { Vec::new() };
        assert_eq!(state.inodes[&number].target, inline, "{length}");
        assert_eq!(state.inodes[&number].blocks, u64::from(length == 113));
    }
}

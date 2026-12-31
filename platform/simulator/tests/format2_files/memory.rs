// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! File operations in pages that the host supplies (AFS-KCORE1d), dirty and never cleaned,
//! against the same ones in a new `FileWork` for each.

use crate::{
    bench::{MODES, id, started},
    model::{BLOCK, FileOp},
    rig::Heap,
    world::{World, at, attributes, on},
};
use astrafs_core::format2::{
    alloc::Need,
    files::{FILE_PAGES, FileMemory, FileNotes, FileSpace, FileWork, Files},
    journal::storage::Resource,
    names::InodeId,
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

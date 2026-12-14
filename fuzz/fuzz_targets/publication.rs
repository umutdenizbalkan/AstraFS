// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![no_main]
#![forbid(unsafe_code)]

// Compare the file and publication clocks with a byte-vector model. The
// only shared fixture is an immutable, simulator-created checkpoint.
use astrafs_core::{
    InodeId,
    fs::{Access, FileStorage, FileSystem, HandleTable},
    journal::{self, JournalState},
};
use astrafs_properties::{Bank, ID, ZERO};
use astrafs_simulator::{Edge, Fault, Image, Operation, Simulator};
use std::sync::OnceLock;

const ROOT: InodeId = InodeId::ROOT;
static BASE: OnceLock<Image> = OnceLock::new();

fn session(
    sim: &mut Simulator,
    fresh: bool,
    run: impl FnOnce(&mut FileSystem<'_, '_, Simulator, 11, 4>),
) {
    let mut a = Bank::default();
    let mut b = Bank::default();
    let mut handles = HandleTable::<1>::default();
    let mut scratch = ZERO;
    let storage = FileStorage {
        banks: [a.storage(), b.storage()],
        scratch: &mut scratch,
        images: &mut [ZERO; 11],
        reclaim: &mut [None; 2],
    };
    let mut fs = if fresh {
        FileSystem::format_incremental(sim, ID, storage, &mut handles)
    } else {
        FileSystem::reopen(sim, storage, &mut handles)
    }
    .unwrap();
    run(&mut fs);
}

fn base() -> Image {
    let mut sim = Simulator::new(24).unwrap();
    session(&mut sim, true, |fs| {
        let file = fs.create(ROOT, b"x", Access::ReadWrite).unwrap();
        fs.write(file, &[0xab; 64]).unwrap();
        fs.write_at(file, 0, &[0xcd; 64]).unwrap();
    });
    sim.into_durable()
}

libfuzzer_sys::fuzz_target!(|input: &[u8]| {
    let Some((&control, data)) = input.split_first() else {
        return;
    };
    if data.is_empty() {
        return;
    }
    let offset = usize::from(control & 127);
    let bytes = &data[..data.len().min(64)];
    let end = offset + bytes.len();
    let grows = end > 64;
    let published = control & 128 != 0;
    let mut sim = Simulator::reopen(BASE.get_or_init(base).clone());
    // Seven open calls, one partial read, a fence, one or three images,
    // log flush, commit, publish flush.
    let at = if grows { 14 } else { 12 };
    let edge = if published { Edge::After } else { Edge::Before };
    sim.inject_at(at, Fault::PowerCut(edge)).unwrap();
    session(&mut sim, false, |fs| {
        let file = fs.open(ROOT, b"x", Access::ReadWrite).unwrap();
        assert!(fs.write_at(file, offset as u64, bytes).is_err());
    });
    assert_eq!(
        &sim.trace()[at - 1..],
        &[Operation::Write(3), Operation::Flush]
    );
    let mut expected = vec![0xcd; 64];
    if published {
        expected.resize(end.max(64), 0);
        expected[offset..end].copy_from_slice(bytes);
    }
    let image = sim.into_durable();
    let mut sim = Simulator::reopen(image.clone());
    let mut scratch = ZERO;
    let report = journal::inspect(
        &mut sim,
        &mut scratch,
        &mut [ZERO; 11],
        Bank::default().storage(),
    )
    .unwrap();
    let mut check = Simulator::reopen(image);
    let diagnosis = journal::fsck(
        &mut check,
        &mut scratch,
        &mut [ZERO; 11],
        Bank::default().storage(),
    )
    .unwrap();
    assert_eq!(diagnosis.inspection, report);
    assert_eq!(diagnosis.accounting.allocated_blocks, 1);
    assert_eq!(check.trace(), sim.trace());
    assert_eq!(
        report.metadata_generation,
        if grows && published { 5 } else { 3 }
    );
    assert_eq!(
        report.state,
        if published {
            JournalState::Committed {
                sequence: 5,
                count: if grows { 3 } else { 1 },
            }
        } else {
            JournalState::Clean { sequence: 4 }
        }
    );
    session(&mut sim, false, |fs| {
        let file = fs.open(ROOT, b"x", Access::Read).unwrap();
        let mut actual = [0; 192];
        let n = fs.read(file, &mut actual).unwrap();
        assert_eq!(&actual[..n], expected.as_slice());
    });
});

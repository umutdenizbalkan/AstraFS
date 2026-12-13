// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![no_main]
#![forbid(unsafe_code)]

// Vary where a name or free-space record crosses the page boundary. Only
// an immutable, simulator-created checkpoint is shared between executions.
use astrafs_core::{
    DirEntry, InodeId, MetadataError,
    fs::{Access, FileStorage, FileSystem, HandleTable},
    journal::JournalState,
};
use astrafs_properties::{Bank, ID, ZERO};
use astrafs_simulator::{Edge, Fault, Image, Operation, Simulator};
use std::sync::OnceLock;

const ROOT: InodeId = InodeId::ROOT;
static BASE: OnceLock<Image> = OnceLock::new();

fn session(
    sim: &mut Simulator,
    fresh: bool,
    run: impl FnOnce(&mut FileSystem<'_, '_, Simulator, 6, 4>),
) {
    let mut a = Bank::default();
    let mut b = Bank::default();
    let mut handles = HandleTable::<1>::default();
    let mut banks = [a.storage(), b.storage()];
    let mut entries = [[None::<DirEntry>; 16]; 2];
    for (bank, names) in banks.iter_mut().zip(&mut entries) {
        bank.entries = names;
    }
    let mut scratch = ZERO;
    let storage = FileStorage {
        banks,
        scratch: &mut scratch,
        images: &mut [ZERO; 6],
        reclaim: &mut [None; 2],
    };
    let mut fs = if fresh {
        FileSystem::format_paged(sim, ID, storage, &mut handles)
    } else {
        FileSystem::reopen(sim, storage, &mut handles)
    }
    .unwrap();
    run(&mut fs);
}

fn base() -> Image {
    let mut sim = Simulator::new(32).unwrap();
    session(&mut sim, true, |fs| {
        let file = fs.create(ROOT, b"x", Access::Read).unwrap();
        let id = fs.stat(file).unwrap().id;
        for byte in b'A'..=b'N' {
            fs.link(ROOT, &[byte; 255], id).unwrap();
        }
    });
    sim.into_durable()
}

libfuzzer_sys::fuzz_target!(|input: &[u8]| {
    let mut sim = Simulator::reopen(BASE.get_or_init(base).clone());
    let len = 1 + usize::from(input.first().copied().unwrap_or(0) % 255);
    let mut name = vec![0xfe; len];
    for (dst, &byte) in name.iter_mut().skip(1).zip(input.iter().skip(2)) {
        if byte != 0 && byte != b'/' {
            *dst = byte;
        }
    }
    let control = input.get(1).copied().unwrap_or(0);
    let edge = if control & 1 == 0 {
        Edge::Before
    } else {
        Edge::After
    };
    let cut = control & 2 != 0;
    // Seven open calls, one fence, pages, root, flush, commit, flush.
    let pages = (3938 + 17 + len).div_ceil(4028);
    if cut {
        sim.inject_at(11 + pages, Fault::PowerCut(edge)).unwrap();
    }
    session(&mut sim, false, |fs| {
        let id = fs.lookup(ROOT, b"x").unwrap();
        assert_eq!(fs.link(ROOT, &name, id).is_err(), cut);
    });
    if cut {
        assert_eq!(sim.trace().last(), Some(&Operation::Flush));
    }
    let published = !cut || edge == Edge::After;
    let mut sim = Simulator::reopen(sim.into_durable());
    session(&mut sim, false, |fs| {
        let id = fs.lookup(ROOT, b"x").unwrap();
        assert_eq!(
            fs.state(),
            JournalState::Clean {
                sequence: 16 + u64::from(published)
            }
        );
        assert_eq!(fs.inode(id).unwrap().links, 15 + u64::from(published));
        assert_eq!(
            fs.lookup(ROOT, &name),
            if published {
                Ok(id)
            } else {
                Err(MetadataError::EntryNotFound.into())
            }
        );
        assert_eq!(fs.free_blocks(), Ok(17));
    });
});

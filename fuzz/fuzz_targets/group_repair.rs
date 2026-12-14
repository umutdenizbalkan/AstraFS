// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

// Exercise the bounded restart view, proposed replacement and actual
// installation against complete images from ordinary group transactions.
#![no_main]
#![forbid(unsafe_code)]

use astrafs_core::{
    Block, BlockDevice, InodeId, ReadBlocks, RecoveryLimits,
    fs::{Access, FileStorage, FileSystem, HandleTable},
    journal::repair::{Action, Buffers, Change},
};
use astrafs_properties::{Bank, ID, ZERO};
use astrafs_simulator::{Edge, Fault, Image, Operation, Simulator};
use std::sync::OnceLock;

type Fs<'a> = FileSystem<'a, 'a, Simulator, 11, 4>;

fn storage<'a>(
    a: &'a mut Bank,
    b: &'a mut Bank,
    scratch: &'a mut Block,
    images: &'a mut [Block; 11],
) -> FileStorage<'a, 11, 4> {
    FileStorage {
        banks: [a.storage(), b.storage()],
        scratch,
        images,
        reclaim: &mut [],
    }
}

struct Fixture {
    formatted: Image,
    clean: Image,
}

fn fixture() -> Fixture {
    let mut sim = Simulator::new(34).unwrap();
    let mut a = Bank::default();
    let mut b = Bank::default();
    let mut handles = HandleTable::<1>::default();
    let mut scratch = ZERO;
    let mut images = [ZERO; 11];
    Fs::format_grouped(
        &mut sim,
        ID,
        2,
        storage(&mut a, &mut b, &mut scratch, &mut images),
        &mut handles,
    )
    .unwrap();
    let formatted = sim.into_durable();
    let mut sim = Simulator::reopen(formatted.clone());
    for id in 1..=2 {
        let mut handles = HandleTable::<1>::default();
        let mut fs = Fs::reopen_group(
            &mut sim,
            id,
            storage(&mut a, &mut b, &mut scratch, &mut images),
            &mut handles,
        )
        .unwrap();
        let f = fs.create(InodeId::ROOT, b"x", Access::ReadWrite).unwrap();
        fs.write(f, &[id as u8; 32]).unwrap();
    }
    Fixture {
        formatted,
        clean: sim.into_durable(),
    }
}

fn read(image: &Image, n: u64) -> Block {
    let mut b = ZERO;
    Simulator::reopen(image.clone()).read(n, &mut b).unwrap();
    b
}

fn only_reads(sim: &Simulator) {
    assert!(
        sim.trace()
            .iter()
            .all(|op| matches!(op, Operation::Read(_) | Operation::Capacity))
    );
    assert!(sim.trace().len() <= 32);
}

libfuzzer_sys::fuzz_target!(|input: &[u8]| {
    static BASE: OnceLock<Fixture> = OnceLock::new();
    let Some((&flags, rest)) = input.split_first() else {
        return;
    };
    let get = |i: usize| rest.get(i).copied().unwrap_or(0);
    let fixture = BASE.get_or_init(fixture);
    let mut sim = Simulator::reopen(fixture.clean.clone());
    let id = 1 + u32::from(flags & 1);
    let group = Some(id);
    // Two equal 16-block groups. Each commit logs data, page, root
    // at offsets 2, 3, 4. Their homes are data at 13, page at 9, root at 8.
    let start = 2 + 16 * u64::from(id - 1);
    let root = start + 8;
    let page = u64::from(flags >> 1 & 1);
    let target = if flags & 4 == 0 { root + page } else { page };
    let action = if target < 2 {
        Action::Header
    } else {
        Action::Catalog { group }
    };
    let position = usize::from(u16::from_le_bytes([get(0), get(1)])) % 4096;
    let mut damaged = read(&fixture.clean, target);
    damaged[position] ^= 1 << (get(2) & 7);
    sim.write(target, &damaged).unwrap();
    let mut limits = RecoveryLimits::default();
    let refuse = match (flags >> 3) & 7 {
        0 => {
            limits.scan_groups = 1;
            true
        }
        1 => {
            limits.catalog_pages = 0;
            true
        }
        2 => {
            limits.mappings = 0;
            true
        }
        3 => {
            // Remove the only acceptable source.
            let source = if target < 2 {
                1 - target
            } else {
                start + 4 - page
            };
            sim.write(source, &ZERO).unwrap();
            true
        }
        4 => {
            // Refuse a stale replacement or independent damage in a sibling.
            if target >= 2 {
                let old = read(&fixture.formatted, target);
                sim.write(start + 4 - page, &old).unwrap();
            } else {
                let sibling_root = if id == 1 { 26 } else { 10 };
                sim.write(sibling_root, &ZERO).unwrap();
            }
            true
        }
        _ => false,
    };
    sim.flush().unwrap();
    let initial = sim.into_durable();
    let mut bank = Bank::default();
    let mut scratch = ZERO;
    let mut spare = ZERO;
    let mut images = [ZERO; 11];
    let mut buffers = Buffers {
        scratch: &mut scratch,
        spare: &mut spare,
        images: &mut images,
        storage: bank.storage(),
        limits,
    };
    let mut sim = Simulator::reopen(initial.clone());
    let preview = buffers.preview(&mut sim, action);
    only_reads(&sim);
    assert_eq!(sim.into_durable(), initial);
    let mut sim = Simulator::reopen(initial.clone());
    if refuse {
        assert!(preview.is_err());
        assert_eq!(buffers.apply(&mut sim, action), preview);
        only_reads(&sim);
        assert_eq!(sim.into_durable(), initial);
        return;
    }
    let plan = preview.unwrap();
    let done = buffers.apply(&mut sim, action).unwrap();
    assert_eq!(done.change, plan.change);
    assert_ne!(done.change, Change::Unchanged);
    let at = usize::from(get(3)) % sim.trace().len();
    let fault = match (sim.trace()[at], flags >> 6) {
        (Operation::Write(_), 0) => Fault::Tear(position),
        (_, 1) => Fault::Io(Edge::After),
        (_, 2) => Fault::PowerCut(Edge::Before),
        _ => Fault::PowerCut(Edge::After),
    };
    assert_eq!(sim.into_durable(), fixture.clean);
    let mut cut = Simulator::reopen(initial);
    cut.inject_at(at, fault).unwrap();
    assert!(buffers.apply(&mut cut, action).is_err());
    let mut retry = Simulator::reopen(cut.into_durable());
    buffers.apply(&mut retry, action).unwrap();
    assert_eq!(retry.into_durable(), fixture.clean);
    let mut again = Simulator::reopen(fixture.clean.clone());
    assert_eq!(
        buffers.apply(&mut again, action).unwrap().change,
        Change::Unchanged
    );
    only_reads(&again);
});

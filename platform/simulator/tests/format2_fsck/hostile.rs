// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Edits of any image with good seals, and what must hold for a check of the result.
//! Also used by the `format2_fsck` fuzz target.

use crate::{
    cases::word,
    grove::seal,
    rig::{peek, poke, store},
    world::{
        check::{Desk, Findings, check_on, repair_on, still},
        recovered, state_of,
    },
};
use astrafs_core::{
    Block, ReadBlocks,
    format2::{
        Context,
        fsck::{self, Class, Code, Counts, Options, Report, Status},
        inode::record_crc,
        layout::SUMMARY_ENTRIES_PER_BLOCK,
        mkfs,
    },
};
use astrafs_simulator::{Image, Simulator};

/// The blocks that start with a magic of format 2, sorted by type.
pub fn metadata(image: &Image) -> Vec<u64> {
    let blocks = still(image).capacity().unwrap();
    let mut all: Vec<_> = (2..blocks)
        .filter(|b| peek(image, *b).starts_with(b"AFS2"))
        .collect();
    all.sort_by_key(|b| peek(image, *b)[..8].to_vec());
    all
}

/// Change one place in one of the blocks and seal it again.
pub fn edit(image: &Image, blocks: &[u64], next: &mut impl FnMut() -> u64) -> Image {
    let block = blocks[(next() % blocks.len() as u64) as usize];
    let page = peek(image, block);
    let used = page.iter().rposition(|b| *b != 0).unwrap().min(4091) as u64;
    // Often the start of the block, where the fields are.
    let span = if next().is_multiple_of(2) { 256 } else { used };
    let at = (next() % span) as usize;
    let wide = (at & !7).min(4080);
    let from = blocks[(next() % blocks.len() as u64) as usize];
    let (kind, r) = (next() % 4, next());
    poke(image, block, |b| {
        match kind {
            0 => b[at] ^= 1 << (r % 8),
            1 => b[at] = r as u8,
            2 => {
                let value = word(b, wide).wrapping_add(r % 5).wrapping_sub(2);
                b[wide..wide + 8].copy_from_slice(&value.to_le_bytes());
            }
            // The address of another block.
            _ => b[wide..wide + 8].copy_from_slice(&from.to_le_bytes()),
        }
        records(b);
        seal(b);
    })
}

/// Seal the inode records of a leaf.
fn records(b: &mut Block) {
    if !b.starts_with(b"AFS2INOD") || b[36] != 0 {
        return;
    }
    for record in b[64..64 + 15 * 256].as_chunks_mut::<256>().0 {
        if record[..252] != [0; 252] {
            let crc = record_crc(record);
            record[252..].copy_from_slice(&crc.to_le_bytes());
        }
    }
}

/// Check an image. The reads are bounded. If nothing is wrong, the raw-block reader
/// accepts the state after recovery, or panics. If only summaries are wrong, the
/// repair changes nothing else and leaves a clean volume. `None` if the volume does
/// not open.
pub fn judge(image: &Image) -> Option<Status> {
    let options = Options {
        data: true,
        ..Options::default()
    };
    let mut device = still(image);
    let choice = mkfs::open(&mut device).ok()?;
    let (report, found) = check_on(&mut device, options).unwrap();
    // Blocks are read once for the scan of the journal and a few times by the walks.
    let most = 4 * device.blocks + 1_100 * u64::from(report.groups);
    assert!(device.reads < most, "{} reads", device.reads);
    let status = report.status();
    if report.counts.class().is_none_or(|c| c == Class::Note) {
        let mut state = image.clone();
        for group in &found.groups {
            let ctx = Context::new(choice.decoded(), group.group.id()).unwrap();
            state = recovered(&state, &ctx).1;
            state_of(&state, &ctx);
        }
    }
    let summary = |c: Code| matches!(c, Code::SummaryBlock | Code::SummaryEntry);
    if status == Status::Degraded && found.codes().into_iter().all(summary) {
        let mut sim = Simulator::reopen(image.clone());
        let (repair, planned) = repair_on(&mut sim, true);
        assert!(repair.unwrap().applied);
        let mut end = sim.into_durable();
        let homes = found.groups.iter().flat_map(|g| {
            let first = g.group.summary_start();
            first..first + g.group.bitmap_blocks().div_ceil(SUMMARY_ENTRIES_PER_BLOCK)
        });
        let homes: Vec<_> = homes.collect();
        assert!(planned.iter().all(|b| homes.contains(b)));
        assert_eq!(
            check_on(&mut still(&end), options).unwrap().0.status(),
            Status::Clean
        );
        let old: Vec<_> = planned.iter().map(|b| (*b, peek(image, *b))).collect();
        end = store(&end, &old);
        let blocks = device.blocks;
        assert!((0..blocks).all(|b| peek(&end, b) == peek(image, b)));
    }
    Some(status)
}

/// The status that a shortage or a broken rule forces: a broken rule comes first.
/// `None` if neither was found.
pub fn forced(counts: &Counts) -> Option<Status> {
    let any = |class| counts.iter().any(|(code, _)| code.class() == class);
    if any(Class::Corrupt) {
        Some(Status::Corrupt)
    } else if any(Class::ResourceLimit) {
        Some(Status::ResourceLimit)
    } else {
        None
    }
}

/// Check an image with less memory and compare the result with that of a full check.
/// The status of the volume and of each group follows from their findings, a shortage
/// comes with a part that was not checked, and a rule that is broken here is broken
/// there too. Without a shortage both are the same.
pub fn starved(
    image: &Image,
    options: Options,
    change: impl FnOnce(&mut Desk),
) -> (Report, Findings) {
    let mut device = still(image);
    let (full, all) = check_on(&mut device, options).unwrap();
    let choice = mkfs::open(&mut device).unwrap();
    let mut desk = Desk::new(&choice);
    change(&mut desk);
    let mut found = Findings::default();
    let memory = &mut desk.memory();
    let report = fsck::check(&mut device, &choice, memory, options, &mut found).unwrap();
    let volume = (report.status(), report.counts, full.counts);
    let groups = found.groups.iter().zip(&all.groups);
    let groups = groups.map(|(few, all)| (few.status(), few.counts, all.counts));
    for (status, few, all) in std::iter::once(volume).chain(groups) {
        match forced(&few) {
            Some(forced) => assert_eq!(status, forced, "{few:?}"),
            None => assert!(!matches!(status, Status::Corrupt | Status::ResourceLimit)),
        }
        assert!(few.of(Code::Resource) <= few.of(Code::Unchecked));
        for (code, count) in few.iter().filter(|(c, _)| c.class() == Class::Corrupt) {
            assert!(count <= all.of(code), "{code:?}: {count}");
        }
        if few.of(Code::Resource) == 0 && report.counts.of(Code::Resource) == 0 {
            assert_eq!(few, all);
        }
    }
    (report, found)
}

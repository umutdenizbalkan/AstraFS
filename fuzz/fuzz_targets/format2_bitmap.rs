// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![no_main]
#![forbid(unsafe_code)]

use astrafs_core::{
    Block,
    format2::{
        Context, Field,
        envelope::{BODY, Generation, Magic},
        free::{Bitmap, Summary, SummaryEntry},
        layout::{BITS_PER_BITMAP_BLOCK, SUMMARY_ENTRIES_PER_BLOCK},
    },
};
use astrafs_properties::format2::{
    Fields, block_of, context, mutate, past_checksum, refused, reseal, round_trip, same_coverage,
};
use libfuzzer_sys::fuzz_target;

fn bitmap(
    block: &Block,
    address: u64,
    generation: Generation,
    context: &Context,
) -> Option<SummaryEntry> {
    let result = Bitmap::decode(block, address, generation, context)
        .map(|b| (b.index(), b.envelope().generation, b.summary()));
    round_trip(block, result, address, |(index, generation, _), out| {
        let bits: &[u8; BODY] = block[64..4092].try_into().unwrap();
        Bitmap::encode(*index, bits, *generation, context, out)
    })
    .map(|(_, _, summary)| summary)
}

fn summary(
    block: &Block,
    address: u64,
    generation: Generation,
    context: &Context,
) -> Option<Vec<SummaryEntry>> {
    let result = Summary::decode(block, address, generation, context).map(|s| {
        let entries: Vec<_> = (0..usize::from(s.envelope().count))
            .filter_map(|i| s.entry(i))
            .collect();
        (s.index(), s.envelope().generation, entries)
    });
    round_trip(
        block,
        result,
        address,
        |(index, generation, entries), out| {
            Summary::encode(*index, entries, *generation, context, out)
        },
    )
    .map(|(_, _, entries)| entries)
}

/// An independent count of free bits and the longest free run.
fn count(bits: &[u8; BODY]) -> SummaryEntry {
    let (mut free, mut run, mut longest) = (0, 0, 0);
    for i in 0..BITS_PER_BITMAP_BLOCK as usize {
        if bits[i / 8] & (1 << (i % 8)) == 0 {
            free += 1;
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    SummaryEntry { free, longest }
}

fuzz_target!(|input: &[u8]| {
    let mut f = Fields::new(input);
    let context = context(&mut f);
    let group = context.group;
    let m = group.bitmap_blocks();
    let index = f.u64() % m;
    let address = group.bitmap_start() + index;
    let j = index / SUMMARY_ENTRIES_PER_BLOCK;
    let summary_address = group.summary_start() + j;
    let newest = f.edge(1, u64::MAX);
    let generation = Generation::AtMost(newest);

    // Arbitrary bytes as read and resealed, as a bitmap and as a summary.
    let mut raw = block_of(input);
    bitmap(&raw, address, generation, &context);
    summary(&raw, summary_address, generation, &context);
    reseal(&mut raw);
    let result = Bitmap::decode(&raw, address, generation, &context).map(|_| ());
    if same_coverage(&raw, Magic::Bitmap, 0) {
        past_checksum(&result);
    }
    bitmap(&raw, address, generation, &context);
    summary(&raw, summary_address, generation, &context);
    if newest == 0 {
        return;
    }

    // A structured bitmap: drawn bits, with the fixed region and the bits
    // past the group end set. Clearing one of those refuses.
    let mut bits = [0u8; BODY];
    let fill = f.u8();
    match f.u8() % 4 {
        0 => bits.fill(fill),
        1 => bits.iter_mut().for_each(|b| *b = f.u8()),
        2 => {
            let (used, free) = (1 + u64::from(f.u8()), 1 + u64::from(f.u8()));
            for i in 0..BITS_PER_BITMAP_BLOCK {
                if i % (used + free) < used {
                    bits[(i / 8) as usize] |= 1 << (i % 8);
                }
            }
        }
        _ => {}
    }
    let first = index * BITS_PER_BITMAP_BLOCK;
    let fixed = group.data_start() - group.start();
    let required: Vec<u64> = (0..BITS_PER_BITMAP_BLOCK)
        .filter(|&i| first + i < fixed || first + i >= group.size())
        .collect();
    for &i in &required {
        bits[(i / 8) as usize] |= 1 << (i % 8);
    }
    let cleared = (!required.is_empty() && f.u8().is_multiple_of(8)).then(|| {
        let i = required[usize::from(f.u16()) % required.len()];
        bits[(i / 8) as usize] &= !(1 << (i % 8));
        i
    });
    let written = f.within(1, newest.max(1));
    let mut seed = [0; 4096];
    match (
        Bitmap::encode(index, &bits, written, &context, &mut seed),
        cleared,
    ) {
        (Ok(()), None) => {}
        (Err(e), Some(i)) => {
            refused(&seed);
            assert_eq!((e.address, e.field), (Some(address), Field::Bits));
            assert_eq!(e.index, Some(i as u16));
            return;
        }
        (result, cleared) => panic!("{result:?} with fixed bit {cleared:?} cleared"),
    }
    let computed = count(&bits);
    assert_eq!(bitmap(&seed, address, generation, &context), Some(computed));
    // The wrong home refuses.
    bitmap(&seed, summary_address, generation, &context);

    // Its summary block: this entry recomputed, the others drawn. The
    // comparison only reports; rebuilding is later work.
    let entries = (m - j * SUMMARY_ENTRIES_PER_BLOCK).min(SUMMARY_ENTRIES_PER_BLOCK);
    let values: Vec<SummaryEntry> = (0..entries)
        .map(|k| {
            if j * SUMMARY_ENTRIES_PER_BLOCK + k == index {
                computed
            } else {
                let free = f.u16() % (BITS_PER_BITMAP_BLOCK as u16 + 1);
                SummaryEntry {
                    free,
                    longest: f.u16() % (free + 1),
                }
            }
        })
        .collect();
    let mut block = [0; 4096];
    Summary::encode(j, &values, written, &context, &mut block).expect("a valid summary");
    assert_eq!(
        summary(&block, summary_address, generation, &context),
        Some(values)
    );
    let decoded = Bitmap::decode(&seed, address, generation, &context).expect("the seed");
    let s = Summary::decode(&block, summary_address, generation, &context).expect("summary");
    assert_eq!(s.compare(&decoded), Ok(()));
    // S1: the stored count is the number of bitmap blocks left to cover.
    let covered = (0..m).filter(|k| k / 1007 == j).count();
    assert_eq!(
        usize::from(u16::from_le_bytes([block[38], block[39]])),
        covered
    );
    // The same bitmap in another volume: index and totals agree.
    let mut foreign = context;
    foreign.volume_id[usize::from(f.u8() % 16)] ^= 1 << (f.u8() % 8);
    let mut moved = [0; 4096];
    Bitmap::encode(index, &bits, written, &foreign, &mut moved).expect("the same bits");
    let other = Bitmap::decode(&moved, address, generation, &foreign).expect("the same bits");
    assert_eq!(other.summary(), computed);
    assert_eq!(s.compare(&other).unwrap_err().field, Field::VolumeId);

    // Mutations of both, resealed or not. A changed entry fails the
    // comparison and names the field that differs.
    let mut changed = mutate(&block, &mut f);
    if f.u8() & 1 == 1 {
        reseal(&mut changed);
    }
    if summary(&changed, summary_address, generation, &context).is_some() {
        let s = Summary::decode(&changed, summary_address, generation, &context).unwrap();
        let stored = s.entry((index - j * SUMMARY_ENTRIES_PER_BLOCK) as usize);
        assert_eq!(s.compare(&decoded).is_ok(), stored == Some(computed));
    }
    let mut changed = mutate(&seed, &mut f);
    if f.u8() & 1 == 1 {
        reseal(&mut changed);
    }
    bitmap(&changed, address, generation, &context);
});

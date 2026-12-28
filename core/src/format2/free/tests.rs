// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The checks of a bitmap body against a model that looks at one bit at a time.

extern crate std;

use super::*;
use crate::format2::{header::Features, layout::Layout};
use std::vec::Vec;

const BITS: u64 = BITS_PER_BITMAP_BLOCK;

fn context(blocks: u64, journal: u32) -> Context {
    Context {
        volume_id: [1; 16],
        hash_key: [2; 16],
        group: Layout::new(blocks, 1, journal).unwrap().group(0).unwrap(),
        features: Features::default(),
    }
}

/// By the words of the format: bit `i mod 8` of byte `64 + floor(i / 8)`.
fn model_bit(page: &Block, i: u64) -> bool {
    page[64 + i as usize / 8] & [1, 2, 4, 8, 16, 32, 64, 128][i as usize % 8] != 0
}

fn put(page: &mut Block, i: u64, set: bool) {
    let mask = 1 << (i % 8);
    let byte = &mut page[64 + i as usize / 8];
    *byte = *byte & !mask | if set { mask } else { 0 };
}

fn model_summary(page: &Block) -> SummaryEntry {
    let free = (0..BITS).filter(|i| !model_bit(page, *i)).count();
    let (mut longest, mut start) = (0, 0);
    for i in 0..=BITS {
        if i == BITS || model_bit(page, i) {
            longest = longest.max(i - start);
            start = i + 1;
        }
    }
    SummaryEntry {
        free: free as u16,
        longest: longest as u16,
    }
}

fn model_error(page: &Block, k: u64, context: &Context) -> Option<u64> {
    let group = &context.group;
    let fixed = group.data_start() - group.start();
    (0..BITS).find(|i| {
        let block = k * BITS + i;
        (block < fixed || block >= group.size()) && !model_bit(page, *i)
    })
}

fn checked<'a>(page: &'a Block, k: u64, context: &Context) -> Result<Bitmap<'a>> {
    let address = context.group.bitmap_start() + k;
    let envelope = envelope_for(Magic::Bitmap, address, 0, 1, context);
    Bitmap::check_body(page, &envelope, context)
}

/// The result of the check against the model, with every part of an error.
fn compare(page: &Block, k: u64, context: &Context) -> Option<u64> {
    let expected = model_error(page, k, context);
    let error = expected.map(|i| Error {
        structure: Structure::Bitmap,
        address: Some(context.group.bitmap_start() + k),
        index: Some(i as u16),
        field: Field::Bits,
        problem: Problem::Expected {
            expected: 1,
            actual: 0,
        },
    });
    assert_eq!(checked(page, k, context).err(), error);
    expected
}

fn summary(page: &Block) -> SummaryEntry {
    // Block 1 of three has neither a fixed bit nor one past the end.
    let context = context(3 * BITS, 512);
    checked(page, 1, &context).unwrap().summary()
}

struct Noise(u64);

impl Noise {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 8) % n
    }
}

/// Bits around the ends of a byte, a word, the last word and the body.
const PLACES: [u64; 6] = [0, 3, 58, 127, 32_186, 32_212];

/// Every pattern of 12 bits with all others allocated, and every one of 7 bits with all
/// others free.
#[test]
fn summaries_of_all_small_patterns() {
    for place in PLACES {
        let mut page = [0xff; 4096];
        for pattern in 0..1u64 << 12 {
            let (mut free, mut run, mut longest) = (0, 0, 0);
            for i in 0..12 {
                let set = pattern >> i & 1 != 0;
                put(&mut page, place + i, set);
                run = if set { 0 } else { run + 1 };
                free += u16::from(!set);
                longest = longest.max(run);
            }
            let found = summary(&page);
            assert_eq!((found.free, found.longest), (free, longest), "{place}");
        }
        let mut page = [0; 4096];
        for pattern in 0..1u64 << 7 {
            (0..7).for_each(|i| put(&mut page, place + i, pattern >> i & 1 != 0));
            assert_eq!(summary(&page), model_summary(&page), "{place} {pattern:b}");
        }
    }
}

/// One run of each length from starts all over a word, alone and beside a shorter one.
#[test]
fn summaries_of_single_runs() {
    for start in [0, 1, 31, 63, 64, 8_000, 32_224 - 200] {
        let mut page = [0xff; 4096];
        for length in 1..=200 {
            put(&mut page, start + length - 1, false);
            let expected = SummaryEntry {
                free: length as u16,
                longest: length as u16,
            };
            assert_eq!(summary(&page), expected, "{start} {length}");
        }
        let gap = start + 77;
        put(&mut page, gap, true);
        assert_eq!(summary(&page), model_summary(&page));
    }
}

/// Whole pages: uniform, periodic, and random runs of many sizes.
#[test]
fn summaries_of_whole_pages() {
    for fill in 0..=255 {
        assert_eq!(summary(&[fill; 4096]), model_summary(&[fill; 4096]));
    }
    for period in [63, 64, 65, 127, 128, 129, 4_096] {
        for free in [1, period / 2, period - 1] {
            let mut page = [0xff; 4096];
            let clear = (0..BITS).filter(|i| i % period < free);
            clear.for_each(|i| put(&mut page, i, false));
            assert_eq!(summary(&page), model_summary(&page), "{period} {free}");
        }
    }
    let mut noise = Noise(0x5eed);
    // The greatest lengths of an allocated and of a free run.
    for (set, clear) in [
        (1, 1),
        (2, 2),
        (9, 9),
        (70, 3),
        (3, 70),
        (100, 100),
        (5, 900),
        (900, 5),
        (4_000, 1),
        (1, 9_000),
        (9_000, 9_000),
    ] {
        for _ in 0..4 {
            let mut page = [0xff; 4096];
            let mut at = 0;
            while at < BITS {
                at += 1 + noise.below(set);
                let end = (at + 1 + noise.below(clear)).min(BITS);
                (at..end).for_each(|i| put(&mut page, i, false));
                at = end;
            }
            assert_eq!(summary(&page), model_summary(&page), "{set} {clear}");
        }
    }
}

/// Groups that end, and fixed regions that end, at many places in a word. All blocks of
/// each group, sound and with damage in several places at once.
#[test]
fn bodies_match_the_model_in_every_part_of_a_group() {
    let mut noise = Noise(0xb0d1e5);
    let (mut found, mut sound, mut ends) = ([0; 2], 0, [false; 64]);
    let sizes = (0..64).map(|i| (2_000 + 977 * i, 512 + i as u32));
    let whole = [(BITS, 512), (2 * BITS, 512), (2 * BITS + 1, 700)];
    // The last one has fixed regions over three bitmap blocks.
    let large = [(4 * BITS - 31, 32_224 - 8), (150_000, 65_536)];
    for (blocks, journal) in sizes.chain(whole).chain(large) {
        let context = context(blocks, journal);
        let group = &context.group;
        let fixed = group.data_start() - group.start();
        ends[(group.size() % 64) as usize] = true;
        for k in 0..group.bitmap_blocks() {
            // As free as it can be, so that a check of too many bits fails.
            let mut page = [0; 4096];
            let must = |i: &u64| k * BITS + i < fixed || k * BITS + i >= group.size();
            let needed: Vec<u64> = (0..BITS).filter(must).collect();
            needed.iter().for_each(|i| put(&mut page, *i, true));
            assert_eq!(compare(&page, k, &context), None);
            assert_eq!(
                usize::from(checked(&page, k, &context).unwrap().summary().free),
                BITS as usize - needed.len()
            );
            sound += 1;
            let Some(last) = needed.last() else {
                continue;
            };
            // The first, the last and the ones around the borders, then some at once.
            let border = needed.windows(2).find(|w| w[1] != w[0] + 1);
            let borders = border.map_or([needed[0]; 2], |w| [w[0], w[1]]);
            for i in [needed[0], *last, borders[0], borders[1]] {
                put(&mut page, i, false);
                assert_eq!(compare(&page, k, &context), Some(i));
                put(&mut page, i, true);
            }
            for count in 1..4 {
                let mut bad = page;
                for _ in 0..count {
                    let i = needed[noise.below(needed.len() as u64) as usize];
                    put(&mut bad, i, false);
                }
                let i = compare(&bad, k, &context).unwrap();
                found[usize::from(k * BITS + i >= group.size())] += 1;
            }
            // Nothing outside the needed bits matters.
            let mut other = [0xff; 4096];
            assert_eq!(compare(&other, k, &context), None);
            put(&mut other, noise.below(BITS), false);
            compare(&other, k, &context);
        }
    }
    assert!(found[0] > 100 && found[1] > 100 && sound > 100, "{found:?}");
    assert!(ends.iter().all(|e| *e), "{ends:?}");
}

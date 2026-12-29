// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Processor time of the checksum and bitmap work of doc/metaperf1.md, without a
//! device. Not a test, and no CI job runs it.
//!
//! `metaperf crc` compares ways to compute CRC32C that are written here. They are
//! prototypes: the core has the loop of `halves16`, but takes a rest of four bytes or
//! more in words.
//! `metaperf short` times each length below 48 with the old loop, that prototype and
//! `core copy`, which has the same steps as `core/src/checksum.rs`. That one is private.
//! `metaperf library` times the checks of the core as this build has them. Run the
//! same example from two builds to compare them.
//! `metaperf digest` times the XXH64 digest of a file block for doc/integrity1.md, as the
//! core computes it with its binding, and the CRC32C of a metadata block beside it.
//!
//! One CSV row for each case: the median, the least and the greatest of the rounds in
//! nanoseconds a call. Each round takes the cases in another order.
#![forbid(unsafe_code)]

use astrafs_core::{
    Block,
    format2::{
        Context,
        envelope::{self, Coverage, Expect, Generation, Magic},
        free::Bitmap,
        header::{Features, VolumeHeader},
        mapping::Binding,
    },
};
use std::{hint::black_box, time::Instant};

const POLYNOMIAL: u32 = 0x82f6_3b78;
const ROUNDS: usize = 31;
/// The time of one case in one round.
const SLICE_NS: u128 = 2_000_000;

/// Table `k` advances a byte by `k` further zero bytes.
const fn tables<const N: usize>() -> [[u32; 256]; N] {
    let mut t = [[0; 256]; N];
    let mut i = 0;
    while i < 256 {
        let mut rem = i as u32;
        let mut bit = 0;
        while bit < 8 {
            rem = (rem >> 1) ^ (POLYNOMIAL & 0u32.wrapping_sub(rem & 1));
            bit += 1;
        }
        t[0][i] = rem;
        i += 1;
    }
    let mut k = 1;
    while k < N {
        let mut i = 0;
        while i < 256 {
            let below = t[k - 1][i];
            t[k][i] = (below >> 8) ^ t[0][(below & 0xff) as usize];
            i += 1;
        }
        k += 1;
    }
    t
}

static T16: [[u32; 256]; 16] = tables();
static T8: [[u32; 256]; 8] = tables();
static T4: [[u32; 256]; 4] = tables();
/// Two tables of 16 entries for the halves of a byte.
static NIBBLE: [[u32; 16]; 2] = {
    let (t, mut n, mut i) = (tables::<1>(), [[0; 16]; 2], 0);
    while i < 16 {
        n[0][i] = t[0][i];
        n[1][i] = t[0][i << 4];
        i += 1;
    }
    n
};

fn bytewise(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc = T8[0][usize::from(crc as u8 ^ b)] ^ (crc >> 8);
    }
    crc
}

fn nibbles(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        let i = usize::from(crc as u8 ^ b);
        crc = NIBBLE[0][i & 15] ^ NIBBLE[1][i >> 4] ^ (crc >> 8);
    }
    crc
}

fn slicing4(mut crc: u32, bytes: &[u8]) -> u32 {
    let (words, rest) = bytes.as_chunks::<4>();
    for w in words {
        let [a, b, c, d] = (crc ^ u32::from_le_bytes(*w)).to_le_bytes();
        crc = T4[3][usize::from(a)]
            ^ T4[2][usize::from(b)]
            ^ T4[1][usize::from(c)]
            ^ T4[0][usize::from(d)];
    }
    bytewise(crc, rest)
}

fn slicing8(mut crc: u32, bytes: &[u8]) -> u32 {
    let (words, rest) = bytes.as_chunks::<8>();
    for w in words {
        let x = (u64::from_le_bytes(*w) ^ u64::from(crc)).to_le_bytes();
        crc = T8[7][usize::from(x[0])]
            ^ T8[6][usize::from(x[1])]
            ^ T8[5][usize::from(x[2])]
            ^ T8[4][usize::from(x[3])]
            ^ T8[3][usize::from(x[4])]
            ^ T8[2][usize::from(x[5])]
            ^ T8[1][usize::from(x[6])]
            ^ T8[0][usize::from(x[7])];
    }
    bytewise(crc, rest)
}

/// Four bytes that end `after` tables before the end of the step.
fn four(t: &[[u32; 256]], w: u32) -> u32 {
    let [a, b, c, d] = w.to_le_bytes();
    (t[3][usize::from(a)] ^ t[2][usize::from(b)]) ^ (t[1][usize::from(c)] ^ t[0][usize::from(d)])
}

/// Only the first half waits for the step before it.
fn halves8(mut crc: u32, bytes: &[u8]) -> u32 {
    let (words, rest) = bytes.as_chunks::<8>();
    for [a, b, c, d, e, f, g, h] in words {
        let second = four(&T8[..4], u32::from_le_bytes([*e, *f, *g, *h]));
        crc = four(&T8[4..], crc ^ u32::from_le_bytes([*a, *b, *c, *d])) ^ second;
    }
    bytewise(crc, rest)
}

fn halves16(mut crc: u32, bytes: &[u8]) -> u32 {
    let (blocks, rest) = bytes.as_chunks::<16>();
    for block in blocks {
        let w = |i: usize| u32::from_le_bytes([block[i], block[i + 1], block[i + 2], block[i + 3]]);
        let others = four(&T16[8..12], w(4)) ^ (four(&T16[4..8], w(8)) ^ four(&T16[..4], w(12)));
        crc = four(&T16[12..], crc ^ w(0)) ^ others;
    }
    bytewise(crc, rest)
}

/// The steps of `Crc32c::update` in the core, with the tables of this file. A copy: only
/// `metaperf library` times the function that ships.
fn core_copy(crc: u32, bytes: &[u8]) -> u32 {
    let (whole, rest) = bytes.split_at(bytes.len() & !15);
    let mut crc = halves16(crc, whole);
    let (words, rest) = rest.as_chunks::<4>();
    for w in words {
        crc = four(&T16[..4], crc ^ u32::from_le_bytes(*w));
    }
    bytewise(crc, rest)
}

/// The same with one step of four tables for a rest of four bytes or more.
fn slicing8_4(crc: u32, bytes: &[u8]) -> u32 {
    let whole = bytes.len() & !7;
    let crc = slicing8(crc, &bytes[..whole]);
    let rest = &bytes[whole..];
    match rest.split_first_chunk::<4>() {
        Some((w, rest)) => {
            let [a, b, c, d] = (crc ^ u32::from_le_bytes(*w)).to_le_bytes();
            let crc = T8[3][usize::from(a)]
                ^ T8[2][usize::from(b)]
                ^ T8[1][usize::from(c)]
                ^ T8[0][usize::from(d)];
            bytewise(crc, rest)
        }
        None => bytewise(crc, rest),
    }
}

fn slicing16(mut crc: u32, bytes: &[u8]) -> u32 {
    let (words, rest) = bytes.as_chunks::<16>();
    for w in words {
        let x = (u128::from_le_bytes(*w) ^ u128::from(crc)).to_le_bytes();
        crc = 0;
        for (i, b) in x.into_iter().enumerate() {
            crc ^= T16[15 - i][usize::from(b)];
        }
    }
    bytewise(crc, rest)
}

type Way = fn(u32, &[u8]) -> u32;

struct Case<'a> {
    name: String,
    bytes: usize,
    call: Box<dyn FnMut() + 'a>,
    calls: u32,
    times: Vec<f64>,
}

#[derive(Default)]
struct Cases<'a>(Vec<Case<'a>>);

impl<'a> Cases<'a> {
    fn add<R>(&mut self, name: String, bytes: usize, mut f: impl FnMut() -> R + 'a) {
        self.0.push(Case {
            name,
            bytes,
            call: Box::new(move || drop(black_box(f()))),
            calls: 1,
            times: Vec::new(),
        });
    }

    fn run(mut self) {
        for case in &mut self.0 {
            loop {
                let start = Instant::now();
                (0..case.calls).for_each(|_| (case.call)());
                let took = start.elapsed().as_nanos();
                if took >= SLICE_NS / 4 {
                    let per = (took / u128::from(case.calls)).max(1);
                    case.calls = (SLICE_NS / per).max(1) as u32;
                    break;
                }
                case.calls *= 4;
            }
        }
        let n = self.0.len();
        for round in 0..ROUNDS {
            for i in 0..n {
                let i = (i + round * 7) % n;
                let i = if round % 2 == 0 { i } else { n - 1 - i };
                let case = &mut self.0[i];
                let start = Instant::now();
                (0..case.calls).for_each(|_| (case.call)());
                let took = start.elapsed().as_nanos() as f64;
                case.times.push(took / f64::from(case.calls));
            }
        }
        println!("case,bytes,rounds,calls,median_ns,min_ns,max_ns");
        for case in &mut self.0 {
            case.times.sort_by(f64::total_cmp);
            let t = &case.times;
            println!(
                "{},{},{ROUNDS},{},{:.1},{:.1},{:.1}",
                case.name,
                case.bytes,
                case.calls,
                t[t.len() / 2],
                t[0],
                t[t.len() - 1]
            );
        }
    }
}

fn noise(len: usize, mut x: u64) -> Vec<u8> {
    let next = |_| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 32) as u8
    };
    (0..len).map(next).collect()
}

fn crc() {
    let ways: [(&str, Way); 8] = [
        ("bytewise", bytewise),
        ("nibbles", nibbles),
        ("slicing4", slicing4),
        ("slicing8", slicing8),
        ("slicing8+4", slicing8_4),
        ("slicing16", slicing16),
        ("halves8", halves8),
        ("halves16", halves16),
    ];
    let data = noise(4096 + 64, 7);
    for len in 0..300 {
        let want = bytewise(!0, &data[3..3 + len]);
        assert!(ways.iter().all(|w| w.1(!0, &data[3..3 + len]) == want));
    }
    let mut cases = Cases::default();
    for (name, way) in ways {
        let data = &data;
        for len in [0, 1, 4, 7, 8, 15, 24, 60, 252, 4092, 4096] {
            cases.add(format!("{name},warm"), len, move || {
                way(black_box(!0), black_box(&data[..len]))
            });
        }
        // A start that is no multiple of eight.
        cases.add(format!("{name},offset 3"), 4092, move || {
            way(black_box(!0), black_box(&data[3..4095]))
        });
        // Other work has the first cache between two calls. 96 KiB in lines of 64 bytes.
        let mut other = vec![1u8; 96 * 1024];
        for len in [4, 60, 252, 4092] {
            let mut other = std::mem::take(&mut other);
            if other.is_empty() {
                other = vec![1; 96 * 1024];
            }
            cases.add(format!("{name},cold"), len, move || {
                for line in other.chunks_mut(64) {
                    line[0] = line[0].wrapping_add(1);
                }
                way(black_box(!0), black_box(&data[..len]))
            });
        }
    }
    let mut other = vec![1u8; 96 * 1024];
    cases.add("none,cold".into(), 0, move || {
        for line in other.chunks_mut(64) {
            line[0] = line[0].wrapping_add(1);
        }
    });
    cases.run();
}

/// All short lengths, and those of the records and blocks of format 2.
fn short() {
    let ways: [(&str, Way); 3] = [
        ("bytewise", bytewise),
        ("halves16", halves16),
        ("core copy", core_copy),
    ];
    let data = noise(4096, 7);
    let mut cases = Cases::default();
    for (name, way) in ways {
        for len in (0..48).chain([60, 252, 4092]) {
            assert_eq!(way(!0, &data[..len]), bytewise(!0, &data[..len]));
            let data = &data;
            cases.add(format!("{name},warm"), len, move || {
                way(black_box(!0), black_box(&data[..len]))
            });
        }
    }
    // The copy computes what the core does.
    let page: Block = data[..].try_into().unwrap();
    assert_eq!(
        !core_copy(!0, &page[..4092]),
        envelope::checksum(&page, Coverage::C2)
    );
    cases.run();
}

/// A body of bitmap block 1, which has no fixed bit.
fn body(set: impl Fn(u64) -> bool) -> [u8; 4028] {
    let mut bits = [0; 4028];
    for i in (0..32_224).filter(|i| set(*i)) {
        bits[(i / 8) as usize] |= 1 << (i % 8);
    }
    bits
}

fn library() {
    // Four bitmap blocks. The last one covers part of its range.
    let header = VolumeHeader {
        volume_id: [7; 16],
        hash_key: [9; 16],
        label: [0; 64],
        blocks: 100_000,
        groups: 1,
        journal: 512,
        features: Features {
            compat: 0,
            ro_compat: 0,
            incompat: 0,
        },
        generation: 1,
    };
    let mut out = [0; 4096];
    let decoded = header.encode(0, &mut out).unwrap();
    let context = Context::new(&decoded, 1).unwrap();
    let home = context.group.bitmap_start();
    let fixed = context.group.data_start() - context.group.start();
    let end = context.group.size() - 3 * 32_224;
    let random = noise(4028, 11);
    let some = noise(32_224, 13);
    let bodies = [
        ("empty", 1, body(|_| false)),
        ("full", 1, body(|_| true)),
        ("alternating", 1, body(|i| i % 2 == 0)),
        ("random", 1, random.try_into().unwrap()),
        ("sparse 1/64", 1, body(|i| some[i as usize] < 4)),
        ("near full 63/64", 1, body(|i| some[i as usize] >= 4)),
        ("one extent", 1, body(|i| i < 9_000)),
        ("first block", 0, body(|i| i < fixed + 3_000)),
        ("fixed only", 0, body(|i| i < fixed)),
        ("last block", 3, body(|i| i >= end || i < 700)),
    ];
    let pages: Vec<(&str, u64, Block)> = bodies
        .iter()
        .map(|(name, k, bits)| {
            let mut page = [0; 4096];
            Bitmap::encode(*k, bits, 5, &context, &mut page).unwrap();
            (*name, *k, page)
        })
        .collect();
    let mut cases = Cases::default();
    let any = Generation::AtMost(9);
    for (name, k, page) in &pages {
        let expected = Expect::group(Magic::Bitmap, home + k, any);
        cases.add(format!("envelope,{name}"), 4092, move || {
            envelope::check(black_box(page), &expected, &context).is_ok()
        });
        cases.add(format!("decode,{name}"), 4092, move || {
            Bitmap::decode(black_box(page), home + k, any, &context).is_ok()
        });
        let checked = Bitmap::decode(page, home + k, any, &context).unwrap();
        cases.add(format!("summary,{name}"), 4028, move || {
            black_box(checked).summary()
        });
        println!("# {name}: {:?}", checked.summary());
    }
    let page = &pages[3].2;
    for coverage in [Coverage::C2, Coverage::C3] {
        cases.add(format!("checksum,{coverage:?}"), 4092, move || {
            envelope::checksum(black_box(page), coverage)
        });
    }
    cases.run();
}

/// The digests of file data. The cold case fills the first level of the data cache
/// with other bytes before each call, and `fill` is what that costs alone.
fn digest() {
    let binding = Binding {
        volume_id: *b"metaperf digests",
        group: 1,
        inode: 2,
        inode_generation: 3,
        logical: 4,
        physical: 5_000,
        allocation_generation: 6,
    };
    let block: Block = noise(4096, 11).try_into().unwrap();
    let zeros = [0; 4096];
    let blocks = noise(4096 * 32, 12);
    let other = noise(64 << 10, 13);
    let fill = || other.iter().step_by(64).fold(0u8, |a, b| a ^ b);
    let mut cases = Cases::default();
    cases.add("xxh64/bound block".into(), 4096, || {
        binding.digest(black_box(&block))
    });
    cases.add("xxh64/bound block of zeros".into(), 4096, || {
        binding.digest(black_box(&zeros))
    });
    cases.add("xxh64/bound block, cold".into(), 4096, || {
        black_box(fill());
        binding.digest(black_box(&block))
    });
    cases.add("fill the cache".into(), 0, fill);
    cases.add("xxh64/32 bound blocks".into(), 4096 * 32, || {
        let all = blocks.as_chunks::<4096>().0.iter().zip(0..);
        all.fold(0, |sum, (block, j)| {
            let own = Binding {
                logical: 4 + j,
                physical: 5_000 + j,
                ..binding
            };
            sum ^ own.digest(black_box(block))
        })
    });
    cases.add("crc32c/metadata block".into(), 4092, || {
        envelope::checksum(black_box(&block), Coverage::C2)
    });
    cases.run();
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("crc") => crc(),
        Some("library") => library(),
        Some("short") => short(),
        Some("digest") => digest(),
        _ => {
            eprintln!("usage: metaperf crc | short | library");
            std::process::exit(2);
        }
    }
}

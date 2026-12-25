// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The stored form of a golden image: its geometry and its bytes that are not zero.
//!
//! ```text
//! 0   8  "AFS2GOLD"
//! 8   8  blocks of the image, LE
//! 16     for each part, in ascending order: offset in bytes LE64,
//!        length LE16, then the bytes
//! ```
//!
//! A part ends at 8 zero bytes or more, so the form is the same for the same image.
//! `tools/format2_golden.py` reads it with code of its own.

use std::fmt::Write as _;

pub const MAGIC: &[u8; 8] = b"AFS2GOLD";
const GAP: usize = 8;
const PART: usize = u16::MAX as usize;

/// Pack a whole image.
pub fn pack(image: &[u8]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend((image.len() as u64 / 4096).to_le_bytes());
    let mut at = 0;
    while let Some(skip) = image[at..].iter().position(|b| *b != 0) {
        let start = at + skip;
        let mut end = start + 1;
        let mut zeros = 0;
        for (i, b) in image.iter().enumerate().skip(start) {
            if *b == 0 {
                zeros += 1;
            } else {
                zeros = 0;
                end = i + 1;
            }
            if zeros == GAP || i + 1 - start == PART {
                break;
            }
        }
        out.extend((start as u64).to_le_bytes());
        out.extend(((end - start) as u16).to_le_bytes());
        out.extend(&image[start..end]);
        at = end;
    }
    out
}

/// The bytes of the whole image.
pub fn unpack(packed: &[u8]) -> Vec<u8> {
    let word = |at: usize| u64::from_le_bytes(packed[at..at + 8].try_into().unwrap());
    assert_eq!(&packed[..8], MAGIC);
    let mut image = vec![0; word(8) as usize * 4096];
    let mut at = 16;
    while at < packed.len() {
        let start = word(at) as usize;
        let length = usize::from(u16::from_le_bytes([packed[at + 8], packed[at + 9]]));
        at += 10;
        image[start..start + length].copy_from_slice(&packed[at..at + length]);
        at += length;
    }
    image
}

/// SHA-256 from FIPS 180-4, as hexadecimal digits.
pub fn sha256(message: &[u8]) -> String {
    // The first 32 bits of the fractional parts of the roots of the first primes.
    let primes = || (2u64..).filter(|n| (2..*n).take_while(|d| d * d <= *n).all(|d| n % d != 0));
    let root = |n: u64, power: u32| {
        // The largest r with r^power <= n * 2^(32 * power).
        let target = u128::from(n) << (32 * power);
        let (mut low, mut high) = (0u128, 1u128 << 36);
        while high - low > 1 {
            let mid = (low + high) / 2;
            match mid.pow(power) <= target {
                true => low = mid,
                false => high = mid,
            }
        }
        low as u32
    };
    let mut h: Vec<u32> = primes().take(8).map(|n| root(n, 2)).collect();
    let k: Vec<u32> = primes().take(64).map(|n| root(n, 3)).collect();
    let mut tail = message[message.len() / 64 * 64..].to_vec();
    tail.push(0x80);
    while tail.len() % 64 != 56 {
        tail.push(0);
    }
    tail.extend((8 * message.len() as u64).to_be_bytes());
    let whole = message.as_chunks::<64>().0;
    for chunk in whole.iter().chain(tail.as_chunks::<64>().0) {
        let mut w: Vec<u32> = chunk
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| u32::from_be_bytes(*b))
            .collect();
        for i in 16..64 {
            let (a, b) = (w[i - 15], w[i - 2]);
            let s0 = a.rotate_right(7) ^ a.rotate_right(18) ^ a >> 3;
            let s1 = b.rotate_right(17) ^ b.rotate_right(19) ^ b >> 10;
            let sum = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]);
            w.push(sum.wrapping_add(s1));
        }
        let mut v = h.clone();
        for i in 0..64 {
            let (a, e) = (v[0], v[4]);
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = e & v[5] ^ !e & v[6];
            let sum = [s1, choice, k[i], w[i]]
                .iter()
                .fold(v[7], |s, x| s.wrapping_add(*x));
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = a & v[1] ^ a & v[2] ^ v[1] & v[2];
            v.rotate_right(1);
            v[0] = sum.wrapping_add(s0).wrapping_add(majority);
            v[4] = v[4].wrapping_add(sum);
        }
        for (h, v) in h.iter_mut().zip(v) {
            *h = h.wrapping_add(v);
        }
    }
    h.iter().fold(String::new(), |mut out, word| {
        write!(out, "{word:08x}").unwrap();
        out
    })
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Classic XXH64 as the upstream specification 0.2.0 defines it. Safe,
//! without allocation, with a fixed 32-byte stripe buffer. Format 2 uses
//! seed 0 and stores the numeric result as `LE64`.

const P1: u64 = 0x9e37_79b1_85eb_ca87;
const P2: u64 = 0xc2b2_ae3d_27d4_eb4f;
const P3: u64 = 0x1656_67b1_9e37_79f9;
const P4: u64 = 0x85eb_ca77_c2b2_ae63;
const P5: u64 = 0x27d4_eb2f_1656_67c5;

const fn round(acc: u64, lane: u64) -> u64 {
    acc.wrapping_add(lane.wrapping_mul(P2))
        .rotate_left(31)
        .wrapping_mul(P1)
}

const fn merge(acc: u64, lane: u64) -> u64 {
    (acc ^ round(0, lane)).wrapping_mul(P1).wrapping_add(P4)
}

fn lane(bytes: &[u8], at: usize) -> u64 {
    let mut word = [0; 8];
    word.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(word)
}

/// Streaming XXH64. Feed any number of slices, then call `finish`.
#[derive(Clone)]
pub struct Xxh64 {
    seed: u64,
    acc: [u64; 4],
    stripe: [u8; 32],
    buffered: usize,
    total: u64,
}

impl Xxh64 {
    pub const fn new(seed: u64) -> Self {
        Self {
            seed,
            acc: [
                seed.wrapping_add(P1).wrapping_add(P2),
                seed.wrapping_add(P2),
                seed,
                seed.wrapping_sub(P1),
            ],
            stripe: [0; 32],
            buffered: 0,
            total: 0,
        }
    }

    fn consume(acc: &mut [u64; 4], stripe: &[u8]) {
        for (i, a) in acc.iter_mut().enumerate() {
            *a = round(*a, lane(stripe, 8 * i));
        }
    }

    pub fn update(&mut self, mut bytes: &[u8]) {
        self.total = self.total.wrapping_add(bytes.len() as u64);
        if self.buffered > 0 {
            let take = (32 - self.buffered).min(bytes.len());
            self.stripe[self.buffered..self.buffered + take].copy_from_slice(&bytes[..take]);
            self.buffered += take;
            bytes = &bytes[take..];
            if self.buffered < 32 {
                return;
            }
            let stripe = self.stripe;
            Self::consume(&mut self.acc, &stripe);
            self.buffered = 0;
        }
        let mut stripes = bytes.chunks_exact(32);
        for stripe in &mut stripes {
            Self::consume(&mut self.acc, stripe);
        }
        let rest = stripes.remainder();
        self.stripe[..rest.len()].copy_from_slice(rest);
        self.buffered = rest.len();
    }

    pub fn finish(&self) -> u64 {
        let mut hash = if self.total >= 32 {
            let [a, b, c, d] = self.acc;
            let mut h = a
                .rotate_left(1)
                .wrapping_add(b.rotate_left(7))
                .wrapping_add(c.rotate_left(12))
                .wrapping_add(d.rotate_left(18));
            for lane in self.acc {
                h = merge(h, lane);
            }
            h
        } else {
            self.seed.wrapping_add(P5)
        };
        hash = hash.wrapping_add(self.total);
        let mut rest = &self.stripe[..self.buffered];
        while rest.len() >= 8 {
            hash ^= round(0, lane(rest, 0));
            hash = hash.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
            rest = &rest[8..];
        }
        if rest.len() >= 4 {
            let mut word = [0; 4];
            word.copy_from_slice(&rest[..4]);
            hash ^= u64::from(u32::from_le_bytes(word)).wrapping_mul(P1);
            hash = hash.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
            rest = &rest[4..];
        }
        for &byte in rest {
            hash ^= u64::from(byte).wrapping_mul(P5);
            hash = hash.rotate_left(11).wrapping_mul(P1);
        }
        hash ^= hash >> 33;
        hash = hash.wrapping_mul(P2);
        hash ^= hash >> 29;
        hash = hash.wrapping_mul(P3);
        hash ^ (hash >> 32)
    }
}

/// XXH64 of one slice.
pub fn xxh64(seed: u64, bytes: &[u8]) -> u64 {
    let mut state = Xxh64::new(seed);
    state.update(bytes);
    state.finish()
}

#[cfg(test)]
mod tests {
    use super::{Xxh64, xxh64};

    #[test]
    fn upstream_sanity_values() {
        assert_eq!(xxh64(0, b""), 0xef46_db37_51d8_e999);
        assert_eq!(xxh64(0, b"abc"), 0x44bc_2cf5_ad77_0999);
    }

    #[test]
    fn pieces_match_one_slice() {
        let message: [u8; 100] = core::array::from_fn(|i| (i * 7 + 3) as u8);
        for split in [0, 1, 7, 31, 32, 33, 64, 99, 100] {
            for len in [0, 3, 4, 8, 12, 31, 32, 63, 100] {
                let whole = &message[..len];
                let (a, b) = whole.split_at(split.min(len));
                let mut state = Xxh64::new(0);
                state.update(a);
                state.update(b);
                assert_eq!(state.finish(), xxh64(0, whole), "split {split} len {len}");
            }
        }
    }
}

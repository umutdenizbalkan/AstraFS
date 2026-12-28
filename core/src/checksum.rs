// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! CRC-32C (Castagnoli), reflected, all-ones initial and final XOR.

/// Bytes of one step of the main loop.
const STEP: usize = 16;

/// `TABLES[0]` advances the remainder by one byte, and `TABLES[k]` by `k` zero bytes
/// more. 16 KiB.
static TABLES: [[u32; 256]; STEP] = {
    let mut tables = [[0; 256]; STEP];
    let mut i = 0;
    while i < 256 {
        let mut rem = i as u32;
        let mut bit = 0;
        while bit < 8 {
            rem = if rem & 1 == 1 {
                (rem >> 1) ^ 0x82f6_3b78
            } else {
                rem >> 1
            };
            bit += 1;
        }
        tables[0][i] = rem;
        i += 1;
    }
    let mut k = 1;
    while k < STEP {
        let mut i = 0;
        while i < 256 {
            let rem = tables[k - 1][i];
            tables[k][i] = tables[0][(rem & 0xff) as usize] ^ (rem >> 8);
            i += 1;
        }
        k += 1;
    }
    tables
};

/// The remainder of the bytes of `word`, with `after` more bytes in the step.
#[inline(always)]
fn advance(after: usize, word: u32) -> u32 {
    let [a, b, c, d] = word.to_le_bytes();
    (TABLES[after + 3][usize::from(a)] ^ TABLES[after + 2][usize::from(b)])
        ^ (TABLES[after + 1][usize::from(c)] ^ TABLES[after][usize::from(d)])
}

pub(crate) fn crc32c(bytes: &[u8]) -> u32 {
    let mut crc = Crc32c::new();
    crc.update(bytes);
    crc.finish()
}

/// The same CRC fed in pieces, for inputs that are not one contiguous slice,
/// such as an inode leaf with its record checksum fields masked.
#[derive(Clone, Copy)]
pub(crate) struct Crc32c(u32);

impl Crc32c {
    pub(crate) const fn new() -> Self {
        Self(!0)
    }

    pub(crate) fn update(&mut self, bytes: &[u8]) {
        let (steps, rest) = bytes.as_chunks::<STEP>();
        for step in steps {
            let word =
                |i: usize| u32::from_le_bytes([step[i], step[i + 1], step[i + 2], step[i + 3]]);
            // Only the first word waits for the step before. The others go together.
            let others = advance(8, word(4)) ^ (advance(4, word(8)) ^ advance(0, word(12)));
            self.0 = advance(12, self.0 ^ word(0)) ^ others;
        }
        // A record or a masked field ends with a few words, and hardly ever with bytes.
        let (words, rest) = rest.as_chunks::<4>();
        for word in words {
            self.0 = advance(0, self.0 ^ u32::from_le_bytes(*word));
        }
        for &byte in rest {
            self.0 = TABLES[0][usize::from(self.0 as u8 ^ byte)] ^ (self.0 >> 8);
        }
    }

    pub(crate) const fn finish(self) -> u32 {
        !self.0
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::{Crc32c, crc32c};
    use std::vec::Vec;

    #[test]
    fn castagnoli_check_values() {
        assert_eq!(crc32c(b""), 0);
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
    }

    #[test]
    fn pieces_match_one_slice() {
        let mut crc = Crc32c::new();
        for piece in [&b"1234"[..], b"", b"5", b"6789"] {
            crc.update(piece);
        }
        assert_eq!(crc.finish(), 0xe306_9283);
    }

    /// Shares nothing with the tables.
    fn bitwise(bytes: &[u8]) -> u32 {
        !bytes.iter().fold(!0, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |crc: u32, _| {
                (crc >> 1) ^ (0x82f6_3b78 & (crc & 1).wrapping_neg())
            })
        })
    }

    /// The code before AFS-METAPERF1, with its own table.
    fn bytewise(bytes: &[u8]) -> u32 {
        const TABLE: [u32; 256] = {
            let mut table = [0; 256];
            let mut i = 0;
            while i < table.len() {
                let mut rem = i as u32;
                let mut bit = 0;
                while bit < 8 {
                    rem = if rem & 1 == 1 {
                        (rem >> 1) ^ 0x82f6_3b78
                    } else {
                        rem >> 1
                    };
                    bit += 1;
                }
                table[i] = rem;
                i += 1;
            }
            table
        };
        !bytes.iter().fold(!0, |crc: u32, byte| {
            TABLE[usize::from(crc as u8 ^ byte)] ^ (crc >> 8)
        })
    }

    fn noise(len: usize) -> Vec<u8> {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let next = |_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        };
        (0..len).map(next).collect()
    }

    /// Every rest of a step, from every start in one.
    #[test]
    fn all_lengths_and_offsets_match_the_references() {
        let data = noise(4096 + 16);
        for offset in 0..16 {
            let lengths = (0..=3 * 16 + 1).chain([252, 255, 4091, 4092, 4093, 4096]);
            for len in lengths {
                let bytes = &data[offset..offset + len];
                let expected = bitwise(bytes);
                assert_eq!(crc32c(bytes), expected, "{offset} {len}");
                assert_eq!(bytewise(bytes), expected, "{offset} {len}");
            }
        }
        for fill in [0, 0xff] {
            let bytes = [fill; 4092];
            assert_eq!(crc32c(&bytes), bitwise(&bytes));
        }
    }

    /// The value never depends on how the bytes come.
    #[test]
    fn all_splits_match_one_update() {
        let data = noise(4092);
        let pieces = |cuts: &[usize], len: usize| {
            let mut crc = Crc32c::new();
            let mut at = 0;
            for cut in cuts {
                crc.update(&data[at..*cut]);
                at = *cut;
            }
            crc.update(&data[at..len]);
            crc.finish()
        };
        let len = 41;
        let expected = bitwise(&data[..len]);
        for a in 0..=len {
            for b in a..=len {
                assert_eq!(pieces(&[a, b], len), expected, "{a} {b}");
            }
        }
        let expected = bitwise(&data);
        for size in 1..=33 {
            let cuts: Vec<_> = (size..4092).step_by(size).collect();
            assert_eq!(pieces(&cuts, 4092), expected, "{size}");
        }
    }
}

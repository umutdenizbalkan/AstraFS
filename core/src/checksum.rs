// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! CRC-32C (Castagnoli), reflected, all-ones initial and final XOR.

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
        for &byte in bytes {
            self.0 = TABLE[usize::from(self.0 as u8 ^ byte)] ^ (self.0 >> 8);
        }
    }

    pub(crate) const fn finish(self) -> u32 {
        !self.0
    }
}

#[cfg(test)]
mod tests {
    use super::{Crc32c, crc32c};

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
}

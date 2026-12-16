// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Seeded access plans and file contents shared by the PERF and READ1
//! examples. Counter-free, so both instrumented and plain builds use it.
use astrafs_core::BLOCK_SIZE as B;

/// Distance between epochs in 64-bit words. Fixed by the original
/// 4 MiB PERF stream so that its contents stay byte-identical.
const EPOCH_WORDS: u64 = 4 * 1024 * 1024;

/// Fisher-Yates over `blocks` with a fixed seed per trial. Returns byte
/// offsets. The original 1,024-block plan is unchanged.
pub fn shuffle(trial: u32, blocks: usize) -> Vec<usize> {
    let mut v: Vec<_> = (0..blocks).collect();
    let mut x = 0x9e37_79b9_7f4a_7c15 ^ u64::from(trial);
    for i in (1..blocks).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.swap(i, (x % (i + 1) as u64) as usize);
    }
    v.into_iter().map(|i| i * B).collect()
}

/// Every 64-bit word of every epoch is distinct, so each 4 KiB block of
/// a stream of at most 32 MiB is unique and can be located on disk.
pub fn pattern(epoch: u64, len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    for (i, word) in bytes.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        let n = (i as u64 + epoch * EPOCH_WORDS).wrapping_mul(0xa24b_aed4_963e_e407);
        word.copy_from_slice(&n.rotate_right(17).to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fnv(bytes: impl IntoIterator<Item = u8>) -> u64 {
        bytes.into_iter().fold(0xcbf2_9ce4_8422_2325, |x, c| {
            (x ^ u64::from(c)).wrapping_mul(0x0100_0000_01b3)
        })
    }

    // Digests of the PERF3 generator before it moved here.
    #[test]
    fn original_plans_and_contents_are_unchanged() {
        for (trial, head, digest) in [
            (1, [2220032, 634880, 2842624, 491520], 0x76b7_7d86_c935_97e5),
            (
                12,
                [1507328, 2916352, 1830912, 3166208],
                0x82cb_e92e_4b6c_a625,
            ),
        ] {
            let plan = shuffle(trial, 1024);
            assert_eq!(plan[..4], head);
            assert_eq!(
                fnv(plan.iter().flat_map(|&v| (v as u64).to_le_bytes())),
                digest
            );
        }
        let size = 1024 * B;
        assert_eq!(fnv(pattern(0, size)), 0x8137_0394_fcf2_87ae);
        assert_eq!(fnv(pattern(2, size)), 0xe3c8_6dbd_6f09_8c9f);
        // Longer streams extend the same sequence.
        assert_eq!(pattern(0, 2 * size)[..size], pattern(0, size));
    }
}

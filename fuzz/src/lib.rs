// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What the targets share: [`format2`], and a checksum that is independent of the core.
#![forbid(unsafe_code)]

pub mod format2;

use astrafs_core::Block;

/// Write CRC32C, one bit at a time, into the last four bytes.
pub fn seal(out: &mut Block) {
    let mut crc = !0u32;
    for &byte in &out[..4092] {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ ((crc & 1) * 0x82f6_3b78);
        }
    }
    out[4092..].copy_from_slice(&(!crc).to_le_bytes());
}

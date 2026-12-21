// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Test-only helpers. The CRC32C and SHA-256 here share no code with the
//! codecs, so a resealed or hashed block does not depend on the code under
//! test. Fixture blocks are built through the codecs' own encoders.

use astrafs_core::{
    Block,
    format2::{
        Context,
        envelope::{Envelope, Expect, Generation, Magic, MagicRule, Owner, Position},
        header::{Decoded, Features, VolumeHeader, feature},
        inode::{InodeRecord, mode},
    },
};

/// Bitwise reflected CRC32C with a chosen initial value and final XOR.
pub fn crc_with(data: &[u8], init: u32, xorout: u32) -> u32 {
    let mut crc = init;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0x82f6_3b78
            } else {
                crc >> 1
            };
        }
    }
    crc ^ xorout
}

pub fn crc(data: &[u8]) -> u32 {
    crc_with(data, !0, !0)
}

/// C3 computed independently: zero the 15 record CRC fields, then CRC32C.
pub fn masked(block: &Block) -> u32 {
    let mut copy = *block;
    for i in 0..15 {
        copy[316 + 256 * i..320 + 256 * i].fill(0);
    }
    crc(&copy[..4092])
}

/// Store the canonical checksum the stored magic and level select.
pub fn reseal(block: &mut Block) {
    let value = if &block[..8] == b"AFS2INOD" && block[36] == 0 {
        masked(block)
    } else {
        crc(&block[..4092])
    };
    block[4092..].copy_from_slice(&value.to_le_bytes());
}

/// Recompute the C4 of the record at `slot` of an inode leaf.
pub fn reseal_record(block: &mut Block, slot: usize) {
    let at = 64 + 256 * slot;
    let value = crc(&block[at..at + 252]);
    block[at + 252..at + 256].copy_from_slice(&value.to_le_bytes());
}

pub fn stored(block: &Block) -> u32 {
    u32::from_le_bytes(block[4092..].try_into().unwrap())
}

pub fn le64(block: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(block[at..at + 8].try_into().unwrap())
}

pub fn le32(block: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(block[at..at + 4].try_into().unwrap())
}

pub fn put64(block: &mut [u8], at: usize, value: u64) {
    block[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

pub fn put32(block: &mut [u8], at: usize, value: u32) {
    block[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

pub fn put16(block: &mut [u8], at: usize, value: u16) {
    block[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

const K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// SHA-256 (FIPS 180-4), for comparing encoded blocks with published hashes.
pub fn sha256(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&(data.len() as u64 * 8).to_be_bytes());
    for chunk in message.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[4 * i..4 * i + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let [a, b, c, d, e, f, g, hh] = v;
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            v = [
                t1.wrapping_add(s0.wrapping_add(maj)),
                a,
                b,
                c,
                d.wrapping_add(t1),
                e,
                f,
                g,
            ];
        }
        for (x, y) in h.iter_mut().zip(v) {
            *x = x.wrapping_add(y);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

pub const VOLUME: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
pub const HASH_KEY: [u8; 16] = [
    0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xab, 0xac, 0xad, 0xae, 0xaf,
];
/// The fixtures' group: `s = 2`, `J = 1024`, one group of 32,224 blocks, so
/// one bitmap block (1027), one summary block (1028) and data from 1029.
pub const BLOCKS: u64 = 32_226;
pub const JOURNAL: u32 = 1024;

pub const PLAIN: Features = Features {
    compat: 0,
    ro_compat: 0,
    incompat: 0,
};
pub const DIGESTS: Features = Features {
    compat: 0,
    ro_compat: 0,
    incompat: feature::INTEGRITY | feature::DATA_XXH64,
};
pub const DATA_CHECK: Features = Features {
    compat: 0,
    ro_compat: 0,
    incompat: feature::INTEGRITY | feature::DATA_XXH64 | feature::DATA_CHECK,
};

pub fn label(text: &str) -> [u8; 64] {
    let mut out = [0; 64];
    out[..text.len()].copy_from_slice(text.as_bytes());
    out
}

pub fn volume_header(features: Features) -> VolumeHeader {
    VolumeHeader {
        blocks: BLOCKS,
        volume_id: VOLUME,
        generation: 1,
        features,
        groups: 1,
        journal: JOURNAL,
        hash_key: HASH_KEY,
        label: label("astrafs-golden"),
    }
}

pub fn decoded(features: Features) -> Decoded {
    let mut block = [0; 4096];
    volume_header(features).encode(0, &mut block).unwrap()
}

/// The fixture group with the given features.
pub fn context(features: Features) -> Context {
    Context::new(&decoded(features), 1).unwrap()
}

/// The fixture group with `INTEGRITY`, `DATA_XXH64` and `DATA_CHECK`.
pub fn ctx() -> Context {
    context(DATA_CHECK)
}

pub fn envelope(magic: Magic, address: u64, generation: u64) -> Envelope {
    Envelope {
        magic,
        address,
        volume_id: VOLUME,
        group: 1,
        level: 0,
        count: 0,
        owner: 0,
        generation,
        owner_generation: 0,
    }
}

pub fn owned(
    magic: Magic,
    address: u64,
    generation: u64,
    owner: u64,
    owner_generation: u64,
) -> Envelope {
    Envelope {
        owner,
        owner_generation,
        ..envelope(magic, address, generation)
    }
}

/// A tree block that any newest sequence up to `newest` accepts.
pub fn tree(magic: Magic, level: u8, address: u64, owner: Owner, newest: u64) -> Expect {
    Expect {
        magic: MagicRule::Exactly(magic, level),
        address,
        owner,
        generation: Generation::AtMost(newest),
        position: Position::Unknown,
    }
}

/// A regular file record like the fixtures' record A.
pub fn regular(number: u64, permissions: u16) -> InodeRecord {
    InodeRecord {
        number,
        generation: 2,
        mode: mode::S_IFREG | permissions,
        links: 1,
        ..InodeRecord::default()
    }
}

/// The data pattern: byte `j` is `(7j + 3) mod 256`.
pub fn data() -> Block {
    core::array::from_fn(|j| (7 * j + 3) as u8)
}

/// Write `block` as `name.bin` when `ASTRAFS_FORMAT2_DUMP` names a directory,
/// for `tools/format2_vectors.py --compare`.
pub fn dump(name: &str, block: &Block) {
    if let Some(dir) = std::env::var_os("ASTRAFS_FORMAT2_DUMP") {
        let path = std::path::Path::new(&dir).join(format!("{name}.bin"));
        std::fs::write(path, block).unwrap();
    }
}

#[test]
fn sha256_and_crc_reference_values() {
    assert_eq!(
        sha256(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256(&[b'a'; 1000]),
        "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"
    );
    assert_eq!(crc(b"123456789"), 0xe306_9283);
    assert_eq!(crc(b""), 0);
}

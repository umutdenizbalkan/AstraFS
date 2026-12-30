// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! `other_versions.txt` holds what its names say. The refusals look at the headers and at
//! no journal, so an image without its pending commit would pass them all. This looks at
//! the bytes of the control blocks. It is no engine and replays nothing.

use crate::other_versions::retired;
use astrafs_core::{BLOCK_SIZE, Block};

/// CRC32C by its definition, one bit at a time and without the core.
fn crc32c(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            let carry = crc & 1;
            (crc >> 1) ^ (carry * 0x82f6_3b78)
        })
    })
}

/// FNV-1a with 64 bits by its definition.
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3)
    })
}

fn word<const N: usize>(block: &Block, at: usize) -> [u8; N] {
    block[at..at + N].try_into().unwrap()
}

/// Name, blocks, header version, journal version, sequences of the two control blocks, and
/// the FNV-1a hash of the whole image, computed once by a program that is not in this
/// workspace. A CRC32C would not do: it is the same for `paged` and `incremental`, because
/// a change that is sealed again inside its block does not change the CRC around it.
type Known = (&'static str, usize, u32, u16, [u64; 2], u64);
const KNOWN: [Known; 6] = [
    ("compact", 80, 0, 1, [1, 1], 0xb25b_abee_abe3_97de),
    ("paged", 80, 0, 2, [1, 1], 0xd2ef_7d20_de15_a7a1),
    ("incremental", 80, 0, 3, [1, 1], 0x5201_00e0_7b63_e152),
    ("grouped", 100, 1, 4, [1, 1], 0x2252_ee51_2af0_0cbd),
    ("pending_1", 80, 0, 1, [1, 2], 0x76a3_70f9_0993_b13c),
    ("pending_3", 80, 0, 3, [1, 2], 0x3322_5800_a55e_ef7e),
];

/// What is wrong with the archive, if anything.
fn verify(images: &[(&str, Vec<Block>)]) -> Result<(), String> {
    if images.len() != KNOWN.len() {
        return Err(format!("{} images", images.len()));
    }
    for ((name, blocks), known) in images.iter().zip(KNOWN) {
        let (expected, count, header, journal, sequences, all) = known;
        let same = |what: &str, at: usize, same: bool| {
            if same {
                Ok(())
            } else {
                Err(format!("{name}, block {at}: {what}"))
            }
        };
        same("name", 0, *name == expected)?;
        same("size", 0, blocks.len() == count)?;
        for (at, block) in blocks[..2].iter().enumerate() {
            same("magic", at, block[..8] == *b"ASTRAFS\0")?;
            same("version", at, word(block, 8) == header.to_le_bytes())?;
            let sum = crc32c(&block[..4092]).to_le_bytes();
            same("checksum", at, word(block, 4092) == sum)?;
        }
        // A grouped image has two journals.
        let journals: &[usize] = if journal == 4 { &[2, 51] } else { &[2] };
        for first in journals {
            // The checkpoint and then the commit, each with its role.
            for (role, sequence) in [(2u16, sequences[0]), (3, sequences[1])] {
                let at = first + usize::from(role) - 2;
                let block = &blocks[at];
                same("magic", at, block[1..8] == *b"AFSJRNL")?;
                same("version", at, word(block, 8) == journal.to_le_bytes())?;
                same("role", at, word(block, 10) == role.to_le_bytes())?;
                same("sequence", at, word(block, 56) == sequence.to_le_bytes())?;
                // The last byte is a tag of its own.
                let sum = crc32c(&block[..4091]).to_le_bytes();
                same("checksum", at, word(block, 4091) == sum)?;
            }
        }
        same("other bytes", 0, fnv(blocks.as_flattened()) == all)?;
    }
    Ok(())
}

#[test]
fn the_archive_holds_what_its_names_say() {
    assert_eq!(crc32c(b"123456789"), 0xe306_9283);
    assert_eq!(crc32c(&[0; 32]), 0x8a91_36aa);
    assert_eq!(fnv(b"a"), 0xaf63_dc4c_8601_ec8c);
    assert_eq!(verify(&retired()), Ok(()));
}

/// The first three blocks of a pending image are those of the clean one, so only the
/// commit block tells them apart.
#[test]
fn a_clean_image_is_no_pending_one() {
    for (clean, pending) in [(0, 4), (2, 5)] {
        let mut images = retired();
        assert!(images[clean].1[..3] == images[pending].1[..3]);
        images[pending].1 = images[clean].1.clone();
        let name = images[pending].0;
        assert_eq!(verify(&images), Err(format!("{name}, block 3: sequence")));
    }
}

/// Each byte that says what a block is, and one without a meaning here.
#[test]
fn a_changed_byte_is_noticed() {
    for image in 0..KNOWN.len() {
        let grouped = KNOWN[image].0 == "grouped";
        let journals: &[usize] = if grouped { &[2, 3, 51, 52] } else { &[2, 3] };
        let bytes = [1, 8, 9, 10, 11, 56, 63, 64, 4090, 4091, 4094];
        let headers = [0, 1].map(|at| (at, &[0, 8, 11, 100, 4091, 4092, 4095][..]));
        for (at, bytes) in headers
            .into_iter()
            .chain(journals.iter().map(|at| (*at, &bytes[..])))
        {
            for byte in bytes {
                let mut images = retired();
                images[image].1[at][*byte] ^= 1;
                let error = verify(&images).unwrap_err();
                let place = format!("{}, block {at}: ", images[image].0);
                assert!(error.starts_with(&place), "{byte}: {error}");
            }
        }
        // Everything else has only the hash of the image.
        for (at, byte) in [(journals[1], BLOCK_SIZE - 1), (journals[1] + 1, 0)] {
            let mut images = retired();
            images[image].1[at][byte] ^= 1;
            let error = verify(&images).unwrap_err();
            assert!(error.ends_with("other bytes"), "{error}");
        }
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Header copies of another version. The selector refuses every pair that has one, and
//! says apart from damage when nothing of version 2 is there.

use super::support::*;
use astrafs_core::{
    Block,
    format2::{
        error::{Field, Problem},
        fsck::{Status, header_status},
        header::{CopiesError, Damage, HeaderChoice, select_copies},
    },
};

/// A sealed header with the fields that every version has had: magic, version, block
/// size, blocks, volume ID and generation. From the bytes alone.
fn other(version: u32) -> Block {
    let mut block = [0; 4096];
    block[..8].copy_from_slice(b"ASTRAFS\0");
    put32(&mut block, 8, version);
    put32(&mut block, 12, 4096);
    put64(&mut block, 16, 80);
    block[24..40].fill(0x42);
    put64(&mut block, 40, 1);
    let sum = crc(&block[..4092]);
    put32(&mut block, 4092, sum);
    block
}

fn ours() -> [Block; 2] {
    let mut copies = [[0; 4096]; 2];
    for (copy, block) in (0..).zip(&mut copies) {
        volume_header(DATA_CHECK).encode(copy, block).unwrap();
    }
    copies
}

/// The same with the checksum broken.
fn torn(mut block: Block) -> Block {
    block[100] ^= 4;
    block
}

const BLANK: Block = [0; 4096];

/// `select_copies` in both orders, with the status of a check.
fn refused(a: &Block, b: &Block) -> [(CopiesError, Status); 2] {
    [(a, b), (b, a)].map(|(a, b)| {
        let error = select_copies(a, b).unwrap_err();
        (error, header_status(&error))
    })
}

#[test]
fn other_versions_are_unsupported_and_not_damaged() {
    for found in [0, 1, 3, 9, u32::MAX] {
        let expected = (CopiesError::OtherVersion { found }, Status::Unsupported);
        let it = other(found);
        for second in [it, BLANK, torn(it), torn(ours()[1])] {
            assert_eq!(refused(&it, &second), [expected; 2], "{found}");
        }
    }
    // Two of them. The first copy names the version.
    let pair = refused(&other(0), &other(1)).map(|(e, _)| e);
    let named = |found| CopiesError::OtherVersion { found };
    assert_eq!(pair, [named(0), named(1)]);
}

/// Neither copy wins. Nobody can say which of them is the volume.
#[test]
fn a_valid_copy_beside_another_version_is_refused_in_both_orders() {
    let ours = ours();
    for found in [0, 1, 9] {
        for (copy, valid) in ours.iter().enumerate() {
            let foreign = other(found);
            let pair = if copy == 0 {
                select_copies(valid, &foreign)
            } else {
                select_copies(&foreign, valid)
            };
            let Err(error @ CopiesError::Invalid(e)) = pair else {
                panic!("{pair:?}")
            };
            assert_eq!(
                (e.address, e.field),
                (Some(1 - copy as u64), Field::Version)
            );
            let actual = found.into();
            assert_eq!(
                e.problem,
                Problem::Expected {
                    expected: 2,
                    actual
                }
            );
            assert_eq!(header_status(&error), Status::Corrupt);
        }
    }
}

/// These rules are as before: blank and torn copies leave a valid one in use, and nothing
/// but them is no volume.
#[test]
fn blank_and_torn_copies_are_no_other_version() {
    let [first, second] = ours();
    for (bad, damage) in [
        (BLANK, Damage::Blank),
        (torn(second), Damage::BadChecksum),
        // A version without its checksum is not evidence.
        (torn(other(0)), Damage::BadChecksum),
    ] {
        for (copy, choice) in [
            (0, select_copies(&first, &bad)),
            (1, select_copies(&bad, &second)),
        ] {
            assert!(
                matches!(choice, Ok(HeaderChoice::Degraded { copy: c, other, .. }) if (c, other) == (copy, damage)),
                "{choice:?}"
            );
        }
        for (error, status) in refused(&bad, &BLANK) {
            assert!(matches!(error, CopiesError::NoValidCopy(_)));
            assert_eq!(status, Status::Corrupt);
        }
    }
}

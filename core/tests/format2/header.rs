// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Version-2 header, feature combinations, copy comparison and the computed
//! layout. Boundaries are recomputed here with independent arithmetic.

use super::support::*;
use astrafs_core::{
    Block,
    format2::{
        Error, Field, Problem, Structure,
        header::{
            Access, CopiesError, CopyState, Damage, DigestAlgorithm, Features, HeaderChoice,
            VolumeHeader, classify_copy, feature, select_copies,
        },
        layout::{self, Layout, MAX_VOLUME_BLOCKS, TailSlot},
    },
};

fn header_block(header: &VolumeHeader, copy: u64) -> Block {
    let mut block = [0xa5; 4096];
    header.encode(copy, &mut block).unwrap();
    block
}

/// A C1 checksum from the test's own CRC.
fn reseal_header(block: &mut Block) {
    let value = crc(&block[..4092]);
    block[4092..].copy_from_slice(&value.to_le_bytes());
}

fn header_error(
    copy: u64,
    structure: Structure,
    index: Option<u16>,
    field: Field,
    problem: Problem,
) -> Error {
    Error {
        structure,
        address: Some(copy),
        index,
        field,
        problem,
    }
}

/// Patch a valid copy 0, reseal it and decode it.
fn patched(patch: impl FnOnce(&mut Block)) -> Result<(), Error> {
    let mut block = header_block(&volume_header(DATA_CHECK), 0);
    patch(&mut block);
    reseal_header(&mut block);
    VolumeHeader::decode(&block, 0).map(|_| ())
}

fn uneven() -> VolumeHeader {
    VolumeHeader {
        blocks: 3304,
        volume_id: VOLUME,
        generation: 7,
        features: Features {
            compat: 1 << 63,
            ro_compat: 0,
            incompat: 0,
        },
        groups: 3,
        journal: 512,
        hash_key: HASH_KEY,
        label: [0; 64],
    }
}

#[test]
fn golden_headers() {
    let copy0 = header_block(&volume_header(DATA_CHECK), 0);
    let copy1 = header_block(&volume_header(DATA_CHECK), 1);
    let odd = header_block(&uneven(), 0);
    assert_eq!(
        sha256(&copy0),
        "cf23dd13efeeddb753c3aafa98b8c18da8e6a894d54c5f0eda0615b2ac8e6f35"
    );
    assert_eq!(
        sha256(&copy1),
        "607583220da60500dab67e10bcfd236f24c0f639e11742c9c56ec0f90696d6c0"
    );
    assert_eq!(
        sha256(&odd),
        "d795533106e27050409c2274e4dc0c481612af98cfde76399ef5923a29c4d517"
    );
    dump("header_copy0", &copy0);
    dump("header_copy1", &copy1);
    dump("header_uneven", &odd);

    assert_eq!(&copy0[..16], b"ASTRAFS\0\x02\0\0\0\0\x10\0\0");
    assert_eq!(&copy0[16..24], &BLOCKS.to_le_bytes());
    assert_eq!(
        &copy0[64..88],
        &[
            0x31, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 4, 0, 0
        ]
    );
    assert_eq!(&copy1[72..80], &1u64.to_le_bytes());
    assert_eq!(&copy0[104..108], &[1, 2, 0, 1]);
    assert_eq!(&copy0[128..142], b"astrafs-golden");
    let row: Vec<u64> = (0..5)
        .map(|i| u64::from_le_bytes(copy0[264 + 8 * i..272 + 8 * i].try_into().unwrap()))
        .collect();
    assert_eq!(&copy0[256..264], &[1, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(row, [2, 32_226, 1027, 1028, 1029]);
    assert!(copy0[304..4092].iter().all(|&b| b == 0));
    assert_eq!(crc(&copy0), 0x4867_4bc7);

    let decoded = VolumeHeader::decode(&copy0, 0).unwrap();
    assert_eq!(decoded.digest, DigestAlgorithm::Xxh64);
    assert_eq!(decoded.access, Access::ReadWrite);
    assert_eq!(decoded.header, volume_header(DATA_CHECK));
    let d = VolumeHeader::decode(&odd, 0).unwrap();
    assert_eq!(
        (d.digest, d.access),
        (DigestAlgorithm::None, Access::ReadWrite),
        "unknown compat bits are ignored"
    );
}

/// `boundary(i) = 2 + i * floor((B - 2) / N) + min(i, (B - 2) mod N)`,
/// recomputed in 128-bit arithmetic.
fn expected_rows(blocks: u64, groups: u32, journal: u32) -> Vec<[u64; 5]> {
    let span = u128::from(blocks - 2);
    let n = u128::from(groups);
    let boundary = |i: u128| 2 + i * (span / n) + i.min(span % n);
    (0..n)
        .map(|i| {
            let (start, end) = (boundary(i), boundary(i + 1));
            let m = (end - start).div_ceil(32_224);
            let s = m.div_ceil(1007);
            let bitmap = start + 1 + u128::from(journal);
            [start, end, bitmap, bitmap + m, bitmap + m + s].map(|v| u64::try_from(v).unwrap())
        })
        .collect()
}

fn rows_of(layout: &Layout) -> Vec<[u64; 5]> {
    (0..layout.groups())
        .map(|i| {
            let g = layout.group(i).unwrap();
            assert_eq!(g.id(), i + 1);
            [
                g.start(),
                g.end(),
                g.bitmap_start(),
                g.summary_start(),
                g.data_start(),
            ]
        })
        .collect()
}

#[test]
fn layouts_recompute_every_boundary() {
    let cases = [
        (32_226, 1, 1024),
        (3304, 3, 512),
        (581, 1, 512),
        (2 + 64 * 1091, 64, 1024),
        (2 + 64 * 1091 + 63, 64, 1024),
        (65_607, 1, 65_536),
        (1 << 40, 7, 9000),
        (MAX_VOLUME_BLOCKS, 64, 1024),
        (MAX_VOLUME_BLOCKS, 1, 65_536),
        (MAX_VOLUME_BLOCKS, 2, 32_768),
    ];
    for (blocks, groups, journal) in cases {
        let layout = Layout::new(blocks, groups, journal).unwrap();
        let rows = rows_of(&layout);
        assert_eq!(
            rows,
            expected_rows(blocks, groups, journal),
            "{blocks} {groups} {journal}"
        );
        assert_eq!(rows.last().unwrap()[1], blocks);
        for pair in rows.windows(2) {
            assert_eq!(pair[0][1], pair[1][0]);
            let sizes = (pair[0][1] - pair[0][0], pair[1][1] - pair[1][0]);
            assert!(
                sizes.0 == sizes.1 || sizes.0 == sizes.1 + 1,
                "uneven groups differ by at most one"
            );
        }
        for (i, r) in rows.iter().enumerate() {
            assert!(r[1] - r[4] >= 64, "group {i} keeps 64 dynamic blocks");
            assert_eq!(layout.group_of(r[0]).map(|g| g.id()), Some(i as u32 + 1));
            assert_eq!(
                layout.group_of(r[1] - 1).map(|g| g.id()),
                Some(i as u32 + 1)
            );
        }
        assert_eq!(layout.group(groups), None);
        assert_eq!(layout.group_by_id(0), None);
        assert_eq!(layout.group_of(1), None);
        assert_eq!(layout.group_of(blocks), None);
    }
    // Large geometry: groups of about 2^46 blocks need thousands of bitmap
    // and summary blocks.
    let g = Layout::new(MAX_VOLUME_BLOCKS, 64, 1024)
        .unwrap()
        .group(0)
        .unwrap();
    assert_eq!(g.bitmap_blocks(), g.size().div_ceil(32_224));
    assert_eq!(g.summary_blocks(), g.bitmap_blocks().div_ceil(1007));
    assert!(g.summary_blocks() > 2000);
}

fn layout_error(field: Field, problem: Problem) -> Result<(), Error> {
    Err(Error {
        structure: Structure::Layout,
        address: None,
        index: None,
        field,
        problem,
    })
}

#[test]
fn layout_limits_and_minima() {
    let check = |b, n, j| Layout::new(b, n, j).map(|_| ());
    assert_eq!(layout::minimum_group_size(512), 579);
    assert_eq!(layout::minimum_group_size(1024), 1091);
    assert_eq!(
        layout::minimum_group_size(65_536),
        65_605,
        "a group this large needs three bitmap blocks"
    );
    // A group must hold its own bitmap and summary: 32,224 bits per block.
    assert_eq!(layout::required_group_size(32_224, 512), 579);
    assert_eq!(layout::required_group_size(32_225, 512), 580);
    assert_eq!(
        layout::required_group_size(1007 * 32_224 + 1, 512),
        1 + 512 + 1008 + 2 + 64
    );

    assert_eq!(check(581, 1, 512), Ok(()));
    assert_eq!(
        check(580, 1, 512),
        layout_error(
            Field::BlockCount,
            Problem::Range {
                min: 581,
                max: MAX_VOLUME_BLOCKS,
                actual: 580
            }
        )
    );
    assert_eq!(
        check(2 + 64 * 1091 - 1, 64, 1024),
        layout_error(
            Field::BlockCount,
            Problem::Range {
                min: 2 + 64 * 1091,
                max: MAX_VOLUME_BLOCKS,
                actual: 2 + 64 * 1091 - 1
            }
        )
    );
    assert_eq!(
        check(MAX_VOLUME_BLOCKS + 1, 1, 512),
        layout_error(
            Field::BlockCount,
            Problem::Range {
                min: 581,
                max: MAX_VOLUME_BLOCKS,
                actual: MAX_VOLUME_BLOCKS + 1
            }
        )
    );
    assert_eq!(
        check(u64::MAX, 1, 512),
        layout_error(
            Field::BlockCount,
            Problem::Range {
                min: 581,
                max: MAX_VOLUME_BLOCKS,
                actual: u64::MAX
            }
        )
    );
    assert_eq!(
        check(0, 1, 512),
        layout_error(
            Field::BlockCount,
            Problem::Range {
                min: 581,
                max: MAX_VOLUME_BLOCKS,
                actual: 0
            }
        )
    );
    assert_eq!(MAX_VOLUME_BLOCKS, (1 << 52) - 1);

    assert_eq!(
        check(1 << 30, 0, 512),
        layout_error(
            Field::GroupCount,
            Problem::Range {
                min: 1,
                max: 64,
                actual: 0
            }
        )
    );
    assert_eq!(
        check(1 << 30, 65, 512),
        layout_error(
            Field::GroupCount,
            Problem::Range {
                min: 1,
                max: 64,
                actual: 65
            }
        )
    );
    assert_eq!(
        check(1 << 30, 1, 511),
        layout_error(
            Field::JournalBlocks,
            Problem::Range {
                min: 512,
                max: 65_536,
                actual: 511
            }
        )
    );
    assert_eq!(
        check(1 << 30, 1, 65_537),
        layout_error(
            Field::JournalBlocks,
            Problem::Range {
                min: 512,
                max: 65_536,
                actual: 65_537
            }
        )
    );

    // J * N <= 65,536 at its edges.
    for (n, j) in [
        (1, 65_536),
        (2, 32_768),
        (64, 1024),
        (32, 2048),
        (3, 21_845),
    ] {
        assert_eq!(check(1 << 40, n, j), Ok(()), "{n} x {j}");
    }
    for (n, j) in [(2, 32_769), (64, 1025), (3, 21_846), (64, 65_536)] {
        assert_eq!(
            check(1 << 40, n, j),
            layout_error(
                Field::JournalBlocks,
                Problem::JournalLimit {
                    journal: j,
                    groups: n
                }
            )
        );
    }
    let message = Layout::new(1 << 40, 64, 1025).unwrap_err().to_string();
    assert_eq!(
        message,
        "journal blocks 1025 times group count 64 exceeds the 65,536-block replay limit"
    );
}

#[test]
fn group_geometry_of_the_fixture_volume() {
    let g = ctx().group;
    assert_eq!((g.start(), g.end(), g.size()), (2, 32_226, 32_224));
    assert_eq!(
        (g.tail_address(TailSlot::A), g.tail_address(TailSlot::B)),
        (3, 4)
    );
    assert_eq!(
        (TailSlot::for_count(2), TailSlot::for_count(3)),
        (TailSlot::A, TailSlot::B)
    );
    assert_eq!((g.ring_start(), g.ring_len()), (5, 1020));
    assert_eq!(
        (
            g.ring_index(4),
            g.ring_index(5),
            g.ring_index(1024),
            g.ring_index(1025)
        ),
        (None, Some(0), Some(1019), None)
    );
    assert_eq!(g.image_address(5, 0), Some(6));
    assert_eq!(g.next_descriptor(5, 1), Some(7));
    assert_eq!(
        g.image_address(1024, 0),
        Some(5),
        "images wrap to the ring start"
    );
    assert_eq!(g.next_descriptor(1020, 10), Some(11));
    assert_eq!(g.image_address(1027, 0), None);
    assert_eq!(
        (g.bitmap_index(1027), g.bitmap_index(1028)),
        (Some(0), None)
    );
    assert_eq!(
        (g.summary_index(1028), g.summary_index(1029)),
        (Some(0), None)
    );
    assert_eq!(
        (
            g.is_dynamic(1028),
            g.is_dynamic(1029),
            g.is_dynamic(32_225),
            g.is_dynamic(32_226)
        ),
        (false, true, true, false)
    );
    assert_eq!(g.floor_span(), 510);
    assert_eq!(g.data_cap(), 1022);
    // The mirrors end the journal region, right before the bitmap.
    assert_eq!(TailSlot::ALL.map(|s| g.tail_address(s)), [3, 4, 1025, 1026]);
    let tails = (0..1030).filter(|&a| g.is_tail(a));
    assert!(tails.eq([3, 4, 1025, 1026]));
}

#[test]
fn feature_combinations() {
    let with = |incompat: u64, algorithm: u8| {
        patched(|b| {
            b[64..72].copy_from_slice(&incompat.to_le_bytes());
            b[105] = algorithm;
        })
    };
    let refused = |problem| {
        Err(header_error(
            0,
            Structure::Header,
            None,
            Field::IncompatFeatures,
            problem,
        ))
    };
    for (incompat, algorithm) in [(0, 0), (0x21, 2), (0x31, 2)] {
        assert_eq!(
            with(incompat, algorithm),
            Ok(()),
            "{incompat:#x} {algorithm}"
        );
    }
    assert_eq!(with(0x40, 0), refused(Problem::Unknown { value: 0x40 }));
    assert_eq!(
        with(1 << 63 | 0x21, 2),
        refused(Problem::Unknown { value: 1 << 63 })
    );
    assert_eq!(
        with(feature::XATTR, 0),
        refused(Problem::Unsupported { value: 2 })
    );
    assert_eq!(
        with(feature::DELTA_LOG | 0x21, 2),
        refused(Problem::Unsupported { value: 8 })
    );
    for (incompat, algorithm) in [
        (feature::NOCOW, 0),
        (0x25, 2),
        (feature::INTEGRITY, 0),
        (feature::INTEGRITY, 2),
        (feature::DATA_XXH64, 2),
        (0x21, 0),
        (0x21, 1),
        (0x21, 3),
        (0, 2),
        (0, 1),
        (feature::DATA_CHECK, 0),
        (feature::DATA_CHECK | feature::INTEGRITY, 2),
    ] {
        assert_eq!(
            with(incompat, algorithm),
            refused(Problem::Features {
                incompat,
                algorithm
            }),
            "{incompat:#x} {algorithm}"
        );
    }

    let access = |ro_compat: u64| {
        let mut block = header_block(&volume_header(DIGESTS), 0);
        block[56..64].copy_from_slice(&ro_compat.to_le_bytes());
        reseal_header(&mut block);
        VolumeHeader::decode(&block, 0).map(|d| d.access)
    };
    assert_eq!(access(0), Ok(Access::ReadWrite));
    assert_eq!(
        access(feature::QUOTA),
        Ok(Access::ReadOnly { unsupported: 1 })
    );
    assert_eq!(access(0x20), Ok(Access::ReadOnly { unsupported: 0x20 }));
}

#[test]
fn every_header_field_is_checked_in_order() {
    use Field as F;
    let at = |field, problem| Err(header_error(0, Structure::Header, None, field, problem));
    let row = |index, field, problem| {
        Err(header_error(
            0,
            Structure::GroupRow,
            Some(index),
            field,
            problem,
        ))
    };
    assert_eq!(
        patched(|b| b[0] = b'X'),
        at(
            F::Magic,
            Problem::Unknown {
                value: u64::from_le_bytes(*b"XSTRAFS\0")
            }
        )
    );
    assert_eq!(
        patched(|b| b[8] = 1),
        at(
            F::Version,
            Problem::Expected {
                expected: 2,
                actual: 1
            }
        )
    );
    assert_eq!(
        patched(|b| b[8] = 0),
        at(
            F::Version,
            Problem::Expected {
                expected: 2,
                actual: 0
            }
        )
    );
    assert_eq!(
        patched(|b| b[13] = 2),
        at(
            F::BlockSize,
            Problem::Expected {
                expected: 4096,
                actual: 512
            }
        )
    );
    assert_eq!(
        patched(|b| b[24..40].fill(0)),
        at(F::VolumeId, Problem::Zero)
    );
    assert_eq!(
        patched(|b| b[40..48].fill(0)),
        at(F::HeaderGeneration, Problem::Zero)
    );
    assert_eq!(
        patched(|b| b[72] = 1),
        at(
            F::CopyAddress,
            Problem::Expected {
                expected: 0,
                actual: 1
            }
        )
    );
    assert_eq!(
        patched(|b| b[80] = 0),
        at(
            F::GroupCount,
            Problem::Range {
                min: 1,
                max: 64,
                actual: 0
            }
        )
    );
    assert_eq!(
        patched(|b| b[84..88].copy_from_slice(&511u32.to_le_bytes())),
        at(
            F::JournalBlocks,
            Problem::Range {
                min: 512,
                max: 65_536,
                actual: 511
            }
        )
    );
    assert_eq!(
        patched(|b| b[16..24].copy_from_slice(&1092u64.to_le_bytes())),
        at(
            F::BlockCount,
            Problem::Range {
                min: 1093,
                max: MAX_VOLUME_BLOCKS,
                actual: 1092
            }
        )
    );
    assert_eq!(
        patched(|b| b[104] = 0),
        at(
            F::MetadataChecksum,
            Problem::Expected {
                expected: 1,
                actual: 0
            }
        )
    );
    assert_eq!(
        patched(|b| b[107] = 2),
        at(
            F::InodeRecordSize,
            Problem::Expected {
                expected: 256,
                actual: 512
            }
        )
    );
    for offset in [108, 127, 192, 255, 3328, 4091] {
        assert_eq!(
            patched(|b| b[offset] = 1),
            at(
                F::Reserved,
                Problem::NonzeroReserved {
                    offset: offset as u16
                }
            )
        );
    }
    assert_eq!(
        patched(|b| b[143] = b'x'),
        at(F::Label, Problem::NonzeroReserved { offset: 143 })
    );
    assert_eq!(
        patched(|b| b[128..192].fill(b'z')),
        Ok(()),
        "a label may fill all 64 bytes"
    );
    assert_eq!(
        patched(|b| b[256] = 2),
        row(
            0,
            F::GroupId,
            Problem::Expected {
                expected: 1,
                actual: 2
            }
        )
    );
    assert_eq!(
        patched(|b| b[260] = 1),
        row(
            0,
            F::GroupFlags,
            Problem::Expected {
                expected: 0,
                actual: 1
            }
        )
    );
    assert_eq!(
        patched(|b| b[264] = 3),
        row(
            0,
            F::GroupStart,
            Problem::Expected {
                expected: 2,
                actual: 3
            }
        )
    );
    assert_eq!(
        patched(|b| b[272] = 0),
        row(
            0,
            F::GroupEnd,
            Problem::Expected {
                expected: 32_226,
                actual: 32_226 - 0xe2
            }
        )
    );
    assert_eq!(
        patched(|b| b[280] = 4),
        row(
            0,
            F::BitmapStart,
            Problem::Expected {
                expected: 1027,
                actual: 1028
            }
        )
    );
    assert_eq!(
        patched(|b| b[288] = 3),
        row(
            0,
            F::SummaryStart,
            Problem::Expected {
                expected: 1028,
                actual: 1027
            }
        )
    );
    assert_eq!(
        patched(|b| b[296] = 6),
        row(
            0,
            F::DataStart,
            Problem::Expected {
                expected: 1029,
                actual: 1030
            }
        )
    );
    assert_eq!(
        patched(|b| b[310] = 1),
        row(1, F::Reserved, Problem::NonzeroReserved { offset: 310 })
    );
    // Several faults: the earliest check in the order wins.
    assert_eq!(
        patched(|b| {
            b[8] = 3;
            b[24..40].fill(0);
            b[4091] = 1
        }),
        at(
            F::Version,
            Problem::Expected {
                expected: 2,
                actual: 3
            }
        )
    );
}

#[test]
fn blank_damaged_and_misplaced_copies() {
    let copy0 = header_block(&volume_header(DATA_CHECK), 0);
    let copy1 = header_block(&volume_header(DATA_CHECK), 1);
    let blank = [0; 4096];
    let mut damaged = copy1;
    damaged[100] ^= 4;
    assert_eq!(classify_copy(&blank, 1), CopyState::Damaged(Damage::Blank));
    assert_eq!(
        classify_copy(&damaged, 1),
        CopyState::Damaged(Damage::BadChecksum)
    );
    assert!(matches!(classify_copy(&copy0, 0), CopyState::Valid(_)));
    assert_eq!(
        VolumeHeader::decode(&blank, 1),
        Err(header_error(
            1,
            Structure::Header,
            None,
            Field::Checksum,
            Problem::Blank
        ))
    );
    assert_eq!(
        VolumeHeader::decode(&copy0, 2),
        Err(header_error(
            2,
            Structure::Header,
            None,
            Field::CopyAddress,
            Problem::Range {
                min: 0,
                max: 1,
                actual: 2
            }
        ))
    );

    let decoded = VolumeHeader::decode(&copy0, 0).unwrap();
    assert_eq!(
        select_copies(&copy0, &copy1),
        Ok(HeaderChoice::Both(decoded))
    );
    assert_eq!(
        select_copies(&copy0, &blank),
        Ok(HeaderChoice::Degraded {
            copy: 0,
            decoded,
            other: Damage::Blank
        })
    );
    let decoded1 = VolumeHeader::decode(&copy1, 1).unwrap();
    assert_eq!(
        select_copies(&damaged, &copy1),
        Ok(HeaderChoice::Degraded {
            copy: 1,
            decoded: decoded1,
            other: Damage::BadChecksum
        })
    );
    assert_eq!(
        select_copies(&blank, &blank),
        Err(CopiesError::NoValidCopy([Damage::Blank, Damage::Blank]))
    );
    assert_eq!(
        select_copies(&damaged, &blank),
        Err(CopiesError::NoValidCopy([
            Damage::BadChecksum,
            Damage::Blank
        ]))
    );
    // Copy 0's bytes at block 1: valid bytes, wrong place.
    assert_eq!(
        select_copies(&copy0, &copy0),
        Err(CopiesError::Invalid(header_error(
            1,
            Structure::Header,
            None,
            Field::CopyAddress,
            Problem::Expected {
                expected: 1,
                actual: 0
            }
        )))
    );
    // An invalid copy refuses even when the other is valid.
    let mut invalid = copy1;
    invalid[8] = 9;
    reseal_header(&mut invalid);
    assert!(
        matches!(select_copies(&copy0, &invalid), Err(CopiesError::Invalid(e)) if e.field == Field::Version)
    );
}

#[test]
fn contradictory_valid_copies() {
    let copy0 = header_block(&volume_header(DATA_CHECK), 0);
    let newer = VolumeHeader {
        generation: 2,
        ..volume_header(DATA_CHECK)
    };
    assert_eq!(
        select_copies(&copy0, &header_block(&newer, 1)),
        Err(CopiesError::Contradictory { offset: 40 })
    );
    let relabelled = VolumeHeader {
        label: label("astrafs-goldeN"),
        ..volume_header(DATA_CHECK)
    };
    assert_eq!(
        select_copies(&copy0, &header_block(&relabelled, 1)),
        Err(CopiesError::Contradictory { offset: 141 })
    );
    let plain = header_block(&volume_header(PLAIN), 1);
    assert_eq!(
        select_copies(&copy0, &plain),
        Err(CopiesError::Contradictory { offset: 64 })
    );
}

#[test]
fn device_capacity_and_encoder_refusals() {
    let decoded = decoded(DATA_CHECK);
    assert_eq!(decoded.check_device(BLOCKS), Ok(()));
    assert_eq!(
        decoded.check_device(BLOCKS - 1),
        Err(Error {
            structure: Structure::Header,
            address: None,
            index: None,
            field: Field::DeviceBlocks,
            problem: Problem::Range {
                min: BLOCKS,
                max: u64::MAX,
                actual: BLOCKS - 1
            },
        })
    );
    // The encoder writes nothing it would refuse.
    let mut out = [0xa5; 4096];
    let bad = VolumeHeader {
        generation: 0,
        ..volume_header(DATA_CHECK)
    };
    assert!(bad.encode(0, &mut out).is_err());
    assert!(out.iter().all(|&b| b == 0));
    let too_many = VolumeHeader {
        groups: 65,
        ..volume_header(DATA_CHECK)
    };
    assert_eq!(
        too_many.encode(1, &mut out).unwrap_err().field,
        Field::GroupCount
    );
    let huge = VolumeHeader {
        blocks: MAX_VOLUME_BLOCKS,
        groups: 64,
        ..volume_header(PLAIN)
    };
    let block = header_block(&huge, 0);
    let rows = expected_rows(MAX_VOLUME_BLOCKS, 64, JOURNAL);
    for (i, r) in rows.iter().enumerate() {
        for (j, value) in r.iter().enumerate() {
            let at = 256 + 48 * i + 8 + 8 * j;
            assert_eq!(
                u64::from_le_bytes(block[at..at + 8].try_into().unwrap()),
                *value
            );
        }
    }
}

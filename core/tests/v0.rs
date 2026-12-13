// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use astrafs_core::{
    BLOCK_SIZE, Block, Damage, DecodeError, Error, Geometry, GeometryError, Header, ReadBlocks,
    Redundancy, probe,
};
use std::num::NonZeroU64;

const COUNT: u64 = 0x0001_0203_0405_0607;

fn sample() -> Header {
    Header {
        geometry: Geometry::new(COUNT).unwrap(),
        volume_id: std::array::from_fn(|i| i as u8),
        generation: NonZeroU64::new(0xffee_ddcc_bbaa_9988).unwrap(),
    }
}

// Independent test vector. The CRC was computed by MSB-first polynomial
// division (0x11edc6f41) over bit-reversed bytes, reversing the final result.
fn golden() -> Block {
    let mut block = [0; 4096];
    block[..48].copy_from_slice(&[
        0x41, 0x53, 0x54, 0x52, 0x41, 0x46, 0x53, 0x00, 0, 0, 0, 0, 0, 0x10, 0, 0, 7, 6, 5, 4, 3,
        2, 1, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 0x88, 0x99, 0xaa, 0xbb,
        0xcc, 0xdd, 0xee, 0xff,
    ]);
    block[4092..].copy_from_slice(&[0xe9, 0x15, 0x24, 0xb4]);
    block
}

// Deliberately independent of the production table and the header encoder.
// Malformed but checksummed fixtures must reach semantic validation.
fn reseal(block: &mut Block) {
    let mut crc = !0u32;
    for byte in &block[..4092] {
        crc ^= u32::from(byte.reverse_bits()) << 24;
        for _ in 0..8 {
            let high = crc >> 31;
            crc = (crc << 1) ^ (high * 0x1edc_6f41);
        }
    }
    block[4092..].copy_from_slice(&(!crc).reverse_bits().to_le_bytes());
}

#[test]
fn exact_bytes_in_both_directions() {
    let mut bytes = [0xa5; BLOCK_SIZE];
    sample().encode(&mut bytes);
    assert_eq!(bytes, golden());
    assert_eq!(Header::decode(&golden()), Ok(sample()));
    let mut independent = golden();
    reseal(&mut independent);
    assert_eq!(independent, golden());
}

#[test]
fn reject_every_truncation_and_an_overlong_buffer() {
    let full = golden();
    for n in 0..BLOCK_SIZE {
        assert_eq!(Header::decode(&full[..n]), Err(DecodeError::Length(n)));
    }
    assert_eq!(Header::decode(&[0; 4097]), Err(DecodeError::Length(4097)));
}

#[test]
fn every_single_bit_flip_is_detected_including_the_stored_crc() {
    let mut bytes = golden();
    for i in 0..BLOCK_SIZE {
        for bit in 0..8 {
            bytes[i] ^= 1 << bit;
            assert_eq!(
                Header::decode(&bytes),
                Err(DecodeError::Damaged(Damage::BadChecksum)),
                "byte {i} bit {bit}"
            );
            bytes[i] ^= 1 << bit;
        }
    }
}

#[test]
fn block_and_byte_bounds_are_distinct() {
    for count in [0, 1] {
        assert_eq!(Geometry::new(count), Err(GeometryError::TooSmall));
    }
    let max = u64::MAX / 4096;
    for count in [max + 1, u64::MAX] {
        assert_eq!(Geometry::new(count), Err(GeometryError::ByteLengthOverflow));
    }
    let g = Geometry::new(max).unwrap();
    assert_eq!(g.byte_offset(max - 1), Ok((max - 1) * 4096));
    for block in [max, u64::MAX] {
        assert_eq!(g.byte_offset(block), Err(GeometryError::OutOfBounds(block)));
    }
}

// This device cannot write or flush. Its capacity can deliberately be invalid.
struct ReadOnly {
    count: u64,
    blocks: [Block; 2],
    reads: Vec<u64>,
}

impl ReadOnly {
    fn new(a: Block, b: Block) -> Self {
        Self {
            count: COUNT,
            blocks: [a, b],
            reads: vec![],
        }
    }
}

impl ReadBlocks for ReadOnly {
    type Error = ();

    fn capacity(&mut self) -> Result<u64, ()> {
        Ok(self.count)
    }

    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), ()> {
        self.reads.push(block);
        out.copy_from_slice(&self.blocks[block as usize]);
        Ok(())
    }
}

#[test]
fn invalid_device_geometry_fails_before_reading() {
    let mut dev = ReadOnly::new(golden(), golden());
    for (bad, reason) in [
        (1, GeometryError::TooSmall),
        (u64::MAX, GeometryError::ByteLengthOverflow),
    ] {
        dev.count = bad;
        assert_eq!(
            probe(&mut dev, &mut [0; BLOCK_SIZE]),
            Err(Error::Geometry(reason))
        );
        assert!(dev.reads.is_empty());
    }
}

#[test]
fn checksummed_semantic_errors_are_fatal_even_with_a_good_sibling() {
    use DecodeError::*;
    let cases: &[(usize, &[u8], DecodeError)] = &[
        (0, b"X", WrongMagic),
        (8, &1u32.to_le_bytes(), UnsupportedVersion(1)),
        (12, &512u32.to_le_bytes(), BlockSize(512)),
        (16, &1u64.to_le_bytes(), Geometry(GeometryError::TooSmall)),
        (
            16,
            &u64::MAX.to_le_bytes(),
            Geometry(GeometryError::ByteLengthOverflow),
        ),
        (40, &[0; 8], ZeroGeneration),
        (48, &1u64.to_le_bytes(), UnsupportedFeatures(1)),
        (55, &[128], UnsupportedFeatures(1 << 63)),
        (56, &[1], NonzeroReserved),
        (4091, &[1], NonzeroReserved),
    ];
    for &(offset, raw, reason) in cases {
        let mut bad = golden();
        bad[offset..offset + raw.len()].copy_from_slice(raw);
        reseal(&mut bad);
        assert_eq!(Header::decode(&bad), Err(reason));
        for block in 0..=1 {
            let mut dev = ReadOnly::new(golden(), golden());
            dev.blocks[block as usize] = bad;
            assert_eq!(
                probe(&mut dev, &mut [0; BLOCK_SIZE]),
                Err(Error::InvalidHeader { block, reason })
            );
            assert_eq!(dev.reads, [0, 1]);
        }
    }
}

fn encoded(h: Header) -> Block {
    let mut bytes = [0; BLOCK_SIZE];
    h.encode(&mut bytes);
    bytes
}

#[test]
fn highest_generation_wins_in_either_slot_and_identical_ties_choose_zero() {
    let mut latest = sample();
    latest.generation = NonZeroU64::MAX;
    for (a, b, slot, expected) in [
        (sample(), latest, 1, latest),
        (latest, sample(), 0, latest),
        (sample(), sample(), 0, sample()),
    ] {
        let mut dev = ReadOnly::new(encoded(a), encoded(b));
        let result = probe(&mut dev, &mut [0; BLOCK_SIZE]).unwrap();
        assert_eq!(result.header, expected);
        assert_eq!(result.selected_block, slot);
        assert_eq!(result.redundancy, Redundancy::Both);
        assert_eq!(dev.reads, [0, 1]);
    }
}

#[test]
fn never_select_across_identities_or_incompatible_geometry() {
    let base = sample();
    let different = Header {
        geometry: Geometry::new(COUNT - 1).unwrap(),
        ..base
    };
    let foreign = Header {
        volume_id: [0xab; 16],
        ..base
    };
    let older = NonZeroU64::MIN;
    for (other, error) in [
        (foreign, Error::IdentityConflict),
        (
            Header {
                generation: older,
                ..foreign
            },
            Error::IdentityConflict,
        ),
        (different, Error::GenerationConflict),
        (
            Header {
                generation: older,
                ..different
            },
            Error::GeometryConflict,
        ),
    ] {
        for (a, b) in [(other, base), (base, other)] {
            let mut dev = ReadOnly::new(encoded(a), encoded(b));
            assert_eq!(probe(&mut dev, &mut [0; BLOCK_SIZE]), Err(error));
        }
    }
}

#[test]
fn capacity_must_match_in_both_healthy_and_degraded_cases() {
    for b in [golden(), [0; BLOCK_SIZE]] {
        for actual in [COUNT - 1, COUNT + 1] {
            let mut dev = ReadOnly::new(golden(), b);
            dev.count = actual;
            assert_eq!(
                probe(&mut dev, &mut [0; BLOCK_SIZE]),
                Err(Error::CapacityMismatch {
                    declared: COUNT,
                    actual
                })
            );
        }
    }
}

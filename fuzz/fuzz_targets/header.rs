// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![no_main]
#![forbid(unsafe_code)]

use astrafs_core::{BLOCK_SIZE, Damage, DecodeError, Geometry, GeometryError, Header};
use astrafs_properties::{put, seal};
use libfuzzer_sys::fuzz_target;
use std::num::NonZeroU64;

fuzz_target!(|input: &[u8]| {
    // Direct decoder contract, including oversized and truncated slices.
    match Header::decode(input) {
        Ok(header) => {
            let mut canonical = [0; BLOCK_SIZE];
            header.encode(&mut canonical);
            assert_eq!(input, canonical);
        }
        Err(DecodeError::Length(n)) => {
            assert_eq!(n, input.len());
            assert_ne!(n, BLOCK_SIZE);
        }
        Err(_) => assert_eq!(input.len(), BLOCK_SIZE),
    }

    // Reach the checksummed path even from an empty corpus.
    let mut fields = [0; 32];
    let n = fields.len().min(input.len());
    fields[..n].copy_from_slice(&input[..n]);
    let number = u64::from_le_bytes(fields[..8].try_into().unwrap());
    let max = u64::MAX / BLOCK_SIZE as u64;
    let header = Header {
        geometry: Geometry::new(number.clamp(2, max)).unwrap(),
        generation: NonZeroU64::new(u64::from_le_bytes(fields[8..16].try_into().unwrap()))
            .unwrap_or(NonZeroU64::MIN),
        volume_id: fields[16..].try_into().unwrap(),
    };
    let mut bytes = [0xff; BLOCK_SIZE];
    header.encode(&mut bytes);
    assert_eq!(Header::decode(&bytes), Ok(header));
    let pos = number as usize % BLOCK_SIZE;
    assert_eq!(Header::decode(&bytes[..pos]), Err(DecodeError::Length(pos)));
    bytes[pos] ^= 1 << (fields[8] % 8);
    assert_eq!(
        Header::decode(&bytes),
        Err(DecodeError::Damaged(Damage::BadChecksum))
    );

    // Verify error classification separately from checksum damage.
    header.encode(&mut bytes);
    let expected = match fields[0] % 8 {
        0 => {
            bytes[0] = 0;
            DecodeError::WrongMagic
        }
        1 => {
            bytes[8] = 1;
            DecodeError::UnsupportedVersion(1)
        }
        2 => {
            bytes[12..16].fill(0);
            DecodeError::BlockSize(0)
        }
        3 => {
            put(&mut bytes, 16, &[1]);
            DecodeError::Geometry(GeometryError::TooSmall)
        }
        4 => {
            put(&mut bytes, 16, &[max + 1]);
            DecodeError::Geometry(GeometryError::ByteLengthOverflow)
        }
        5 => {
            put(&mut bytes, 40, &[0]);
            DecodeError::ZeroGeneration
        }
        6 => {
            put(&mut bytes, 48, &[1]);
            DecodeError::UnsupportedFeatures(1)
        }
        _ => {
            bytes[56 + pos % (4092 - 56)] = 1;
            DecodeError::NonzeroReserved
        }
    };
    seal(&mut bytes);
    assert_eq!(Header::decode(&bytes), Err(expected));
});

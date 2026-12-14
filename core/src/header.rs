// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Canonical little-endian encoding. Only fixed offsets index a full Block.
use core::num::NonZeroU64;

use crate::{
    BLOCK_SIZE, Block, Geometry, GeometryError,
    checksum::crc32c,
    group::{self, GroupTable},
};

const MAGIC: &[u8; 8] = b"ASTRAFS\0";
const VERSION: u32 = 0;
const CRC_POS: usize = BLOCK_SIZE - 4;

/// Only these failures permit fallback to a valid sibling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Damage {
    Blank,
    BadChecksum,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    Length(usize),
    Damaged(Damage),
    WrongMagic,
    UnsupportedVersion(u32),
    BlockSize(u32),
    Geometry(GeometryError),
    ZeroGeneration,
    UnsupportedFeatures(u64),
    NonzeroReserved,
    InvalidGroupTable,
}

/// Every v0 field that varies between well-formed headers. The ID is opaque.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub geometry: Geometry,
    pub volume_id: [u8; 16],
    pub generation: NonZeroU64,
}

pub(crate) fn field<const N: usize>(block: &Block, start: usize) -> [u8; N] {
    let mut value = [0; N];
    value.copy_from_slice(&block[start..start + N]);
    value
}

impl Header {
    /// Initialize all bytes, including reserved space and the zero feature mask.
    pub fn encode(&self, out: &mut Block) {
        out[..8].copy_from_slice(MAGIC);
        out[8..12].copy_from_slice(&VERSION.to_le_bytes());
        out[12..16].copy_from_slice(&(BLOCK_SIZE as u32).to_le_bytes());
        out[16..24].copy_from_slice(&self.geometry.blocks().to_le_bytes());
        out[24..40].copy_from_slice(&self.volume_id);
        out[40..48].copy_from_slice(&self.generation.get().to_le_bytes());
        out[48..CRC_POS].fill(0);
        let checksum = crc32c(&out[..CRC_POS]);
        out[CRC_POS..].copy_from_slice(&checksum.to_le_bytes());
    }

    /// Verify the checksum before interpreting the version or feature bits.
    /// A torn header can contain arbitrary values in those fields.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        Self::decode_volume(bytes, false).map(|(header, _)| header)
    }

    pub(crate) fn decode_volume(
        bytes: &[u8],
        allow_groups: bool,
    ) -> Result<(Self, Option<GroupTable>), DecodeError> {
        let block: &Block = bytes
            .try_into()
            .map_err(|_| DecodeError::Length(bytes.len()))?;
        if block.iter().all(|&b| b == 0) {
            return Err(DecodeError::Damaged(Damage::Blank));
        }
        if crc32c(&block[..CRC_POS]) != u32::from_le_bytes(field(block, CRC_POS)) {
            return Err(DecodeError::Damaged(Damage::BadChecksum));
        }
        if &block[..8] != MAGIC {
            return Err(DecodeError::WrongMagic);
        }
        let version = u32::from_le_bytes(field(block, 8));
        if version != VERSION && !(allow_groups && version == group::VERSION) {
            return Err(DecodeError::UnsupportedVersion(version));
        }
        let size = u32::from_le_bytes(field(block, 12));
        if size != BLOCK_SIZE as u32 {
            return Err(DecodeError::BlockSize(size));
        }
        let flags = u64::from_le_bytes(field(block, 48));
        if flags != 0 {
            return Err(DecodeError::UnsupportedFeatures(flags));
        }
        if version == VERSION && block[56..CRC_POS].iter().any(|&b| b != 0) {
            return Err(DecodeError::NonzeroReserved);
        }
        let blocks = u64::from_le_bytes(field(block, 16));
        let generation = u64::from_le_bytes(field(block, 40));
        let header = Self {
            geometry: Geometry::new(blocks).map_err(DecodeError::Geometry)?,
            volume_id: field(block, 24),
            generation: NonZeroU64::new(generation).ok_or(DecodeError::ZeroGeneration)?,
        };
        let groups = if version == group::VERSION {
            Some(GroupTable::decode(header, block)?)
        } else {
            None
        };
        Ok((header, groups))
    }
}

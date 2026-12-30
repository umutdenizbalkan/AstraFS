// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Version-2 volume header, its feature flags and the comparison of its two
//! copies. Decoding reads one block and never touches a device.

use super::{
    bytes::{self, u8_at, u16_at, u32_at, u64_at},
    error::{Error, Field, Problem, Result, Structure, expect, range},
    layout::{Layout, MAX_GROUPS},
};
use crate::{Block, checksum::crc32c};

pub const MAGIC: [u8; 8] = *b"ASTRAFS\0";
pub const VERSION: u32 = 2;
pub const METADATA_CRC32C: u8 = 1;
pub const INODE_RECORD_SIZE: u16 = 256;
const BLOCK_SIZE: u32 = 4096;
const ROWS: usize = 256;
const ROW_SIZE: usize = 48;
const ROWS_END: usize = ROWS + ROW_SIZE * MAX_GROUPS as usize;
const CRC: usize = 4092;

const H: Structure = Structure::Header;

/// Feature bits defined by the format.
pub mod feature {
    /// incompat 0: written items carry per-block digests.
    pub const INTEGRITY: u64 = 1 << 0;
    /// incompat 1: reserved for POSIX2.
    pub const XATTR: u64 = 1 << 1;
    /// incompat 2: reserved, undefined until the owner enables it.
    pub const NOCOW: u64 = 1 << 2;
    /// incompat 3: reserved, undefined.
    pub const DELTA_LOG: u64 = 1 << 3;
    /// incompat 4: one-flush data-check commits. Requires `INTEGRITY`.
    pub const DATA_CHECK: u64 = 1 << 4;
    /// incompat 5: data digests are XXH64, algorithm 2.
    pub const DATA_XXH64: u64 = 1 << 5;
    /// Every incompat bit the format names.
    pub const KNOWN_INCOMPAT: u64 = 0x3f;
    /// ro_compat 0: reserved for POSIX2.
    pub const QUOTA: u64 = 1 << 0;
}

/// The data digest algorithm at header offset 105.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestAlgorithm {
    /// 0: no digests.
    None,
    /// 2: XXH64, seed 0.
    Xxh64,
}

impl DigestAlgorithm {
    pub const fn byte(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Xxh64 => 2,
        }
    }
}

/// The three feature words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Features {
    pub compat: u64,
    pub ro_compat: u64,
    pub incompat: u64,
}

/// What a reader may do with a volume, from its ro_compat bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    ReadWrite,
    /// Inspection, check and read-only mounts only. The bits are those this
    /// codec does not implement: unknown bits and the reserved `QUOTA`.
    ReadOnly {
        unsupported: u64,
    },
}

impl Features {
    pub const fn integrity(&self) -> bool {
        self.incompat & feature::INTEGRITY != 0
    }

    pub const fn data_check(&self) -> bool {
        self.incompat & feature::DATA_CHECK != 0
    }

    pub const fn quota(&self) -> bool {
        self.ro_compat & feature::QUOTA != 0
    }

    /// Check the incompat bits and the algorithm byte against the allowed
    /// combinations. Unknown incompat bits refuse with their value. `NOCOW`
    /// refuses as a combination outside the table. `XATTR` and `DELTA_LOG`
    /// are reserved, and this provisional codec refuses them.
    pub fn check(&self, algorithm: u8) -> Result<DigestAlgorithm> {
        let unknown = self.incompat & !feature::KNOWN_INCOMPAT;
        if unknown != 0 {
            return Err(Error::new(
                H,
                Field::IncompatFeatures,
                Problem::Unknown { value: unknown },
            ));
        }
        let reserved = self.incompat & (feature::XATTR | feature::DELTA_LOG);
        if reserved != 0 {
            return Err(Error::new(
                H,
                Field::IncompatFeatures,
                Problem::Unsupported { value: reserved },
            ));
        }
        let digest_bits = self.incompat & (feature::INTEGRITY | feature::DATA_XXH64);
        let nocow = self.incompat & feature::NOCOW != 0;
        match (digest_bits, algorithm, self.data_check(), nocow) {
            (0, 0, false, false) => Ok(DigestAlgorithm::None),
            (bits, 2, _, false) if bits == feature::INTEGRITY | feature::DATA_XXH64 => {
                Ok(DigestAlgorithm::Xxh64)
            }
            _ => Err(Error::new(
                H,
                Field::IncompatFeatures,
                Problem::Features {
                    incompat: self.incompat,
                    algorithm,
                },
            )),
        }
    }

    pub const fn access(&self) -> Access {
        if self.ro_compat == 0 {
            Access::ReadWrite
        } else {
            Access::ReadOnly {
                unsupported: self.ro_compat,
            }
        }
    }
}

/// Every field of a version-2 header that varies between valid headers.
/// The copy address is a property of the block, not of the header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeHeader {
    pub blocks: u64,
    pub volume_id: [u8; 16],
    pub generation: u64,
    pub features: Features,
    pub groups: u32,
    pub journal: u32,
    pub hash_key: [u8; 16],
    pub label: [u8; 64],
}

/// A header that passed every local check, with its derived layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decoded {
    pub header: VolumeHeader,
    pub layout: Layout,
    pub digest: DigestAlgorithm,
    pub access: Access,
}

impl Decoded {
    /// Context check: the volume must fit the device, `B <= device blocks`.
    pub fn check_device(&self, device_blocks: u64) -> Result<()> {
        if self.header.blocks <= device_blocks {
            Ok(())
        } else {
            Err(Error::new(
                H,
                Field::DeviceBlocks,
                Problem::Range {
                    min: self.header.blocks,
                    max: u64::MAX,
                    actual: device_blocks,
                },
            ))
        }
    }
}

fn reserved(block: &Block, from: usize, to: usize) -> Result<()> {
    bytes::zero(block, from, to).map_err(|offset| {
        Error::new(
            H,
            Field::Reserved,
            Problem::NonzeroReserved {
                offset: offset as u16,
            },
        )
    })
}

impl VolumeHeader {
    /// Write copy `copy` (0 or 1). The result is decoded again before return,
    /// so an invalid header never leaves the encoder: on error `out` is zero.
    pub fn encode(&self, copy: u64, out: &mut Block) -> Result<Decoded> {
        out.fill(0);
        let layout = match Layout::new(self.blocks, self.groups, self.journal) {
            Ok(layout) => layout,
            Err(e) => return Err(e.at(copy)),
        };
        let algorithm = if self.features.integrity() {
            DigestAlgorithm::Xxh64
        } else {
            DigestAlgorithm::None
        };
        out[..8].copy_from_slice(&MAGIC);
        out[8..12].copy_from_slice(&VERSION.to_le_bytes());
        out[12..16].copy_from_slice(&BLOCK_SIZE.to_le_bytes());
        out[16..24].copy_from_slice(&self.blocks.to_le_bytes());
        out[24..40].copy_from_slice(&self.volume_id);
        out[40..48].copy_from_slice(&self.generation.to_le_bytes());
        out[48..56].copy_from_slice(&self.features.compat.to_le_bytes());
        out[56..64].copy_from_slice(&self.features.ro_compat.to_le_bytes());
        out[64..72].copy_from_slice(&self.features.incompat.to_le_bytes());
        out[72..80].copy_from_slice(&copy.to_le_bytes());
        out[80..84].copy_from_slice(&self.groups.to_le_bytes());
        out[84..88].copy_from_slice(&self.journal.to_le_bytes());
        out[88..104].copy_from_slice(&self.hash_key);
        out[104] = METADATA_CRC32C;
        out[105] = algorithm.byte();
        out[106..108].copy_from_slice(&INODE_RECORD_SIZE.to_le_bytes());
        out[128..192].copy_from_slice(&self.label);
        for index in 0..self.groups {
            let Some(group) = layout.group(index) else {
                break;
            };
            let at = ROWS + ROW_SIZE * index as usize;
            let row = [
                u64::from(group.id()),
                group.start(),
                group.end(),
                group.bitmap_start(),
                group.summary_start(),
                group.data_start(),
            ];
            out[at..at + 4].copy_from_slice(&group.id().to_le_bytes());
            for (i, value) in row[1..].iter().enumerate() {
                let field = at + 8 + 8 * i;
                out[field..field + 8].copy_from_slice(&value.to_le_bytes());
            }
        }
        let crc = crc32c(&out[..CRC]);
        out[CRC..].copy_from_slice(&crc.to_le_bytes());
        match Self::decode(out, copy) {
            Ok(decoded) => Ok(decoded),
            Err(e) => {
                out.fill(0);
                Err(e)
            }
        }
    }

    /// Decode copy `copy` (0 or 1, the block read). Checks run in this order:
    /// blank, C1, magic, version, block size, volume ID, generation, the
    /// feature and algorithm combination, copy address, the layout (`N`, `J`,
    /// `J * N`, `B` and every group's minimum), metadata checksum, inode record
    /// size, reserved bytes, label, group rows and the remaining reserved bytes.
    pub fn decode(block: &Block, copy: u64) -> Result<Decoded> {
        Self::decode_inner(block, copy).map_err(|e| e.at_opt(Some(copy)))
    }

    fn decode_inner(block: &Block, copy: u64) -> Result<Decoded> {
        if block.iter().all(|&b| b == 0) {
            return Err(Error::new(H, Field::Checksum, Problem::Blank));
        }
        let stored = u32_at(block, CRC).unwrap_or(0);
        let computed = crc32c(&block[..CRC]);
        if stored != computed {
            return Err(Error::new(
                H,
                Field::Checksum,
                Problem::Checksum { stored, computed },
            ));
        }
        if block[..8] != MAGIC {
            return Err(Error::new(
                H,
                Field::Magic,
                Problem::Unknown {
                    value: u64_at(block, 0).unwrap_or(0),
                },
            ));
        }
        let version = u32_at(block, 8).unwrap_or(0);
        expect(H, Field::Version, VERSION.into(), version.into())?;
        let size = u32_at(block, 12).unwrap_or(0);
        expect(H, Field::BlockSize, BLOCK_SIZE.into(), size.into())?;
        let blocks = u64_at(block, 16).unwrap_or(0);
        let mut volume_id = [0; 16];
        volume_id.copy_from_slice(&block[24..40]);
        if volume_id == [0; 16] {
            return Err(Error::new(H, Field::VolumeId, Problem::Zero));
        }
        let generation = u64_at(block, 40).unwrap_or(0);
        if generation == 0 {
            return Err(Error::new(H, Field::HeaderGeneration, Problem::Zero));
        }
        let features = Features {
            compat: u64_at(block, 48).unwrap_or(0),
            ro_compat: u64_at(block, 56).unwrap_or(0),
            incompat: u64_at(block, 64).unwrap_or(0),
        };
        let algorithm = u8_at(block, 105).unwrap_or(0);
        let digest = features.check(algorithm)?;
        range(H, Field::CopyAddress, 0, 1, copy)?;
        expect(H, Field::CopyAddress, copy, u64_at(block, 72).unwrap_or(0))?;
        let groups = u32_at(block, 80).unwrap_or(0);
        let journal = u32_at(block, 84).unwrap_or(0);
        let layout = Layout::new(blocks, groups, journal).map_err(|mut e| {
            e.structure = H;
            e
        })?;
        expect(
            H,
            Field::MetadataChecksum,
            METADATA_CRC32C.into(),
            u8_at(block, 104).unwrap_or(0).into(),
        )?;
        expect(
            H,
            Field::InodeRecordSize,
            INODE_RECORD_SIZE.into(),
            u16_at(block, 106).unwrap_or(0).into(),
        )?;
        reserved(block, 108, 128)?;
        let mut label = [0; 64];
        label.copy_from_slice(&block[128..192]);
        if let Some(end) = label.iter().position(|&b| b == 0)
            && let Some(i) = label[end..].iter().position(|&b| b != 0)
        {
            return Err(Error::new(
                H,
                Field::Label,
                Problem::NonzeroReserved {
                    offset: (128 + end + i) as u16,
                },
            ));
        }
        reserved(block, 192, ROWS)?;
        check_rows(block, &layout)?;
        reserved(block, ROWS_END, CRC)?;
        let mut hash_key = [0; 16];
        hash_key.copy_from_slice(&block[88..104]);
        Ok(Decoded {
            header: VolumeHeader {
                blocks,
                volume_id,
                generation,
                features,
                groups,
                journal,
                hash_key,
                label,
            },
            layout,
            digest,
            access: features.access(),
        })
    }
}

fn check_rows(block: &Block, layout: &Layout) -> Result<()> {
    const R: Structure = Structure::GroupRow;
    for index in 0..MAX_GROUPS as usize {
        let at = ROWS + ROW_SIZE * index;
        let Some(group) = layout.group(index as u32) else {
            bytes::zero(block, at, at + ROW_SIZE).map_err(|offset| {
                Error::new(
                    R,
                    Field::Reserved,
                    Problem::NonzeroReserved {
                        offset: offset as u16,
                    },
                )
                .item(index)
            })?;
            continue;
        };
        let read = |offset: usize| u64_at(block, at + offset).unwrap_or(0);
        let checks = [
            (
                Field::GroupId,
                u64::from(group.id()),
                u32_at(block, at).unwrap_or(0).into(),
            ),
            (
                Field::GroupFlags,
                0,
                u32_at(block, at + 4).unwrap_or(0).into(),
            ),
            (Field::GroupStart, group.start(), read(8)),
            (Field::GroupEnd, group.end(), read(16)),
            (Field::BitmapStart, group.bitmap_start(), read(24)),
            (Field::SummaryStart, group.summary_start(), read(32)),
            (Field::DataStart, group.data_start(), read(40)),
        ];
        for (field, expected, actual) in checks {
            expect(R, field, expected, actual).map_err(|e| e.item(index))?;
        }
    }
    Ok(())
}

/// Why a copy cannot be used while the other copy may still be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Damage {
    Blank,
    BadChecksum,
}

/// The state of one header copy, classified without reference to the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyState {
    Damaged(Damage),
    /// The checksum passes but a field is invalid. This refuses the image
    /// even when the other copy is valid.
    Invalid(Error),
    Valid(Decoded),
}

pub fn classify_copy(block: &Block, copy: u64) -> CopyState {
    match VolumeHeader::decode(block, copy) {
        Ok(decoded) => CopyState::Valid(decoded),
        Err(Error {
            field: Field::Checksum,
            problem: Problem::Blank,
            ..
        }) => CopyState::Damaged(Damage::Blank),
        Err(Error {
            field: Field::Checksum,
            problem: Problem::Checksum { .. },
            ..
        }) => CopyState::Damaged(Damage::BadChecksum),
        Err(e) => CopyState::Invalid(e),
    }
}

/// The copy a reader uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderChoice {
    /// Both copies are valid and agree. Copy 0 is reported.
    Both(Decoded),
    /// One copy is valid. `other` says why the other cannot be used.
    Degraded {
        copy: u64,
        decoded: Decoded,
        other: Damage,
    },
}

impl HeaderChoice {
    /// The header in use.
    pub const fn decoded(&self) -> &Decoded {
        match self {
            Self::Both(decoded) | Self::Degraded { decoded, .. } => decoded,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopiesError {
    /// A copy passed its checksum and failed a field check.
    Invalid(Error),
    /// Neither copy is ours. Both blank means the volume is not formatted.
    NoValidCopy([Damage; 2]),
    /// Two valid copies differ outside the copy address and the checksum.
    /// The offset is the first differing byte.
    Contradictory { offset: u16 },
    /// A copy with a good checksum names another version of AstraFS, and no copy names
    /// this one. The volume is not damaged as far as anybody can tell from here. A pair
    /// of both versions is [`Self::Invalid`].
    OtherVersion { found: u32 },
}

/// The version of a copy that passed its checksum and names another one.
fn other_version(error: &Error) -> Option<u32> {
    match (error.field, error.problem) {
        (Field::Version, Problem::Expected { actual, .. }) => u32::try_from(actual).ok(),
        _ => None,
    }
}

/// Whether the header blocks belong to format 2 and not to an older version.
/// Only the magic, the version and the checksum are judged. A copy with a good
/// checksum decides. Without one, any copy that names version 2 does.
pub fn is_format2(copies: &[Block; 2]) -> bool {
    let named = |b: &&Block| b[..8] == MAGIC;
    let ours = |b: &Block| u32_at(b, 8) == Some(VERSION);
    let sealed = |b: &&Block| u32_at(*b, CRC) == Some(crc32c(&b[..CRC]));
    let mut good = copies.iter().filter(named).filter(sealed).peekable();
    if good.peek().is_some() {
        good.any(ours)
    } else {
        copies.iter().filter(named).any(ours)
    }
}

/// Compare the two copies of a header, already read from blocks 0 and 1.
/// Pure: the caller does the reads, and this function only judges bytes.
pub fn select_copies(
    copy0: &Block,
    copy1: &Block,
) -> core::result::Result<HeaderChoice, CopiesError> {
    use CopyState::{Damaged, Invalid, Valid};
    match (classify_copy(copy0, 0), classify_copy(copy1, 1)) {
        (Invalid(e), other) | (other, Invalid(e)) => {
            let ours = match &other {
                Damaged(_) => false,
                Invalid(e) => other_version(e).is_none(),
                Valid(_) => true,
            };
            Err(match other_version(&e) {
                Some(found) if !ours => CopiesError::OtherVersion { found },
                _ => CopiesError::Invalid(e),
            })
        }
        (Damaged(a), Damaged(b)) => Err(CopiesError::NoValidCopy([a, b])),
        (Valid(decoded), Damaged(other)) => Ok(HeaderChoice::Degraded {
            copy: 0,
            decoded,
            other,
        }),
        (Damaged(other), Valid(decoded)) => Ok(HeaderChoice::Degraded {
            copy: 1,
            decoded,
            other,
        }),
        (Valid(decoded), Valid(_)) => {
            let differs =
                |range: core::ops::Range<usize>| range.clone().find(|&i| copy0[i] != copy1[i]);
            match differs(0..72).or_else(|| differs(80..CRC)) {
                Some(offset) => Err(CopiesError::Contradictory {
                    offset: offset as u16,
                }),
                None => Ok(HeaderChoice::Both(decoded)),
            }
        }
    }
}

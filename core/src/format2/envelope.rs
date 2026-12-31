// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The 64-byte block envelope, the canonical checksum (C2 or C3) and the
//! context a caller supplies for envelope and body checks.

use super::{
    bytes::{u8_at, u16_at, u32_at, u64_at},
    error::{Error, Field, Problem, Result, Structure, expect, range},
    header::{Decoded, Features},
    layout::GroupLayout,
};
use crate::{
    Block,
    checksum::{Crc32c, crc32c},
};

/// Bytes before the body.
pub const ENVELOPE: usize = 64;
/// Where the canonical checksum is stored.
pub const CHECKSUM: usize = 4092;
/// Body bytes, `[64, 4092)`.
pub const BODY: usize = CHECKSUM - ENVELOPE;
/// The highest tree level. Trees have at most eight levels.
pub const MAX_LEVEL: u8 = 7;
/// Inode numbers lie in `1 ..= 2^56 - 1`.
pub const MAX_INODE: u64 = (1 << 56) - 1;
/// Inode leaf slots, `[64 + 256i, 320 + 256i)`.
pub const INODE_SLOTS: usize = 15;
/// The record CRC of inode slot `i` is at `316 + 256i`.
pub const fn record_crc_offset(slot: usize) -> usize {
    316 + 256 * slot
}

/// The block types. Magic bytes are the ASCII names in `doc/format1.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Magic {
    Anchor,
    Inode,
    Orphan,
    Directory,
    Extent,
    /// Reserved for POSIX2. This codec refuses it.
    Xattr,
    /// Reserved for POSIX2. This codec refuses it.
    Quota,
    Bitmap,
    Summary,
    Tail,
    Descriptor,
}

impl Magic {
    pub const ALL: [Self; 11] = [
        Self::Anchor,
        Self::Inode,
        Self::Orphan,
        Self::Directory,
        Self::Extent,
        Self::Xattr,
        Self::Quota,
        Self::Bitmap,
        Self::Summary,
        Self::Tail,
        Self::Descriptor,
    ];

    pub const fn bytes(self) -> [u8; 8] {
        *match self {
            Self::Anchor => b"AFS2ANCH",
            Self::Inode => b"AFS2INOD",
            Self::Orphan => b"AFS2ORPH",
            Self::Directory => b"AFS2DIRT",
            Self::Extent => b"AFS2EXTT",
            Self::Xattr => b"AFS2XATT",
            Self::Quota => b"AFS2QUOT",
            Self::Bitmap => b"AFS2BMAP",
            Self::Summary => b"AFS2SUMM",
            Self::Tail => b"AFS2JTAL",
            Self::Descriptor => b"AFS2JDSC",
        }
    }

    pub fn from_bytes(bytes: [u8; 8]) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.bytes() == bytes)
    }

    /// Tree nodes may have levels 1 to 7.
    pub const fn is_tree(self) -> bool {
        matches!(
            self,
            Self::Inode | Self::Orphan | Self::Directory | Self::Extent | Self::Xattr | Self::Quota
        )
    }

    /// Per-inode trees carry the inode number and generation as owner.
    pub const fn per_inode(self) -> bool {
        matches!(self, Self::Directory | Self::Extent | Self::Xattr)
    }

    /// Kind-1 journal images: anchor, bitmap or tree node.
    pub const fn loggable(self) -> bool {
        matches!(self, Self::Anchor | Self::Bitmap) || self.is_tree()
    }

    /// Reserved for POSIX2 and refused by this provisional codec.
    pub const fn reserved(self) -> bool {
        matches!(self, Self::Xattr | Self::Quota)
    }
}

/// Which bytes the canonical checksum covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    /// `CRC32C(block[0, 4092))`.
    C2,
    /// `CRC32C` of `[0, 4092)` with the 15 inode record CRC fields zeroed.
    C3,
}

/// Only the magic `[0, 8)` and the level `[36]` select the coverage.
pub fn coverage(magic: [u8; 8], level: u8) -> Coverage {
    if magic == Magic::Inode.bytes() && level == 0 {
        Coverage::C3
    } else {
        Coverage::C2
    }
}

/// The checksum value of `block` under `coverage`.
pub fn checksum(block: &Block, coverage: Coverage) -> u32 {
    match coverage {
        Coverage::C2 => crc32c(&block[..CHECKSUM]),
        Coverage::C3 => {
            let mut crc = Crc32c::new();
            let mut at = 0;
            for slot in 0..INODE_SLOTS {
                let field = record_crc_offset(slot);
                crc.update(&block[at..field]);
                crc.update(&[0; 4]);
                at = field + 4;
            }
            crc.update(&block[at..CHECKSUM]);
            crc.finish()
        }
    }
}

/// The coverage that the stored magic and level select.
pub fn stored_coverage(block: &Block) -> Coverage {
    let mut magic = [0; 8];
    magic.copy_from_slice(&block[..8]);
    coverage(magic, block[36])
}

/// The canonical checksum: C3 for an inode leaf, C2 otherwise, selected by
/// the stored magic and level.
pub fn canonical(block: &Block) -> u32 {
    checksum(block, stored_coverage(block))
}

/// The checksum stored at `[4092, 4096)`.
pub fn stored(block: &Block) -> u32 {
    u32_at(block, CHECKSUM).unwrap_or(0)
}

/// Store the canonical checksum.
pub(crate) fn seal(block: &mut Block) {
    let value = canonical(block);
    block[CHECKSUM..].copy_from_slice(&value.to_le_bytes());
}

/// Give an edited block its generation and checksum.
pub(crate) fn renew(block: &mut Block, sequence: u64) {
    block[48..56].copy_from_slice(&sequence.to_le_bytes());
    seal(block);
}

/// Seal `out`, then run the full decoder on it. An encoder never returns
/// bytes its own decoder refuses: on error `out` is zeroed.
pub(crate) fn finish<T>(out: &mut Block, decode: impl FnOnce(&Block) -> Result<T>) -> Result<T> {
    seal(out);
    let result = decode(out);
    if result.is_err() {
        out.fill(0);
    }
    result
}

/// Map a body check failure to the reserved-byte problem at `offset`.
pub(crate) fn reserved(structure: Structure, from: usize, to: usize, block: &[u8]) -> Result<()> {
    super::bytes::zero(block, from, to).map_err(|offset| {
        Error::new(
            structure,
            Field::Reserved,
            Problem::NonzeroReserved {
                offset: offset as u16,
            },
        )
    })
}

/// `address` must lie in the group's dynamic area.
pub(crate) fn dynamic(
    structure: Structure,
    field: Field,
    context: &Context,
    address: u64,
) -> Result<()> {
    let group = &context.group;
    range(
        structure,
        field,
        group.data_start(),
        group.end() - 1,
        address,
    )
}

/// The envelope fields. Construct one to encode a block. Checked views keep
/// theirs private and lend it read-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Envelope {
    pub magic: Magic,
    pub address: u64,
    pub volume_id: [u8; 16],
    pub group: u32,
    pub level: u8,
    pub count: u16,
    pub owner: u64,
    pub generation: u64,
    pub owner_generation: u64,
}

impl Envelope {
    /// Write `[0, 64)`. Flags are always zero.
    pub(crate) fn write(&self, out: &mut Block) {
        out[..8].copy_from_slice(&self.magic.bytes());
        out[8..16].copy_from_slice(&self.address.to_le_bytes());
        out[16..32].copy_from_slice(&self.volume_id);
        out[32..36].copy_from_slice(&self.group.to_le_bytes());
        out[36] = self.level;
        out[37] = 0;
        out[38..40].copy_from_slice(&self.count.to_le_bytes());
        out[40..48].copy_from_slice(&self.owner.to_le_bytes());
        out[48..56].copy_from_slice(&self.generation.to_le_bytes());
        out[56..64].copy_from_slice(&self.owner_generation.to_le_bytes());
    }
}

/// What a caller knows about the volume and group it reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Context {
    pub volume_id: [u8; 16],
    pub hash_key: [u8; 16],
    pub group: GroupLayout,
    pub features: Features,
}

impl Context {
    /// The context of the group with one-based `group_id`.
    pub fn new(decoded: &Decoded, group_id: u32) -> Option<Self> {
        Some(Self {
            volume_id: decoded.header.volume_id,
            hash_key: decoded.header.hash_key,
            group: decoded.layout.group_by_id(group_id)?,
            features: decoded.header.features,
        })
    }
}

/// The type a caller expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MagicRule {
    /// A tree walk, tail read or descriptor read knows the type and level.
    Exactly(Magic, u8),
    /// A kind-1 journal image: anchor, bitmap or tree node at any allowed
    /// level. The stored magic and level select the coverage.
    Loggable,
}

/// The owner a caller expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// Group structures: owner 0 and owner generation 0. A per-inode tree
    /// never matches.
    Group,
    /// A per-inode tree of this inode. A group structure never matches.
    Inode { number: u64, generation: u64 },
    /// Unknown owner, as for a journal image. Only the type's local rule
    /// applies: 0 for group structures, a valid inode number and a nonzero
    /// generation for per-inode trees. The caller must still bind the owner.
    TypeRule,
}

/// A typed decoder's own magic. It holds whatever type the caller's
/// [`Expect`] named, so an expectation cannot send a block to the wrong
/// decoder.
pub(crate) fn typed(envelope: &Envelope, magic: Magic) -> Result<()> {
    expect(
        Structure::Envelope,
        Field::Magic,
        u64::from_le_bytes(magic.bytes()),
        u64::from_le_bytes(envelope.magic.bytes()),
    )
}

/// The generation a caller expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Generation {
    /// `1 ..= newest sequence known to the mount`.
    AtMost(u64),
    /// A journal image carries its transaction's sequence; a tail carries
    /// its checkpoint sequence.
    Exactly(u64),
}

/// Where the block sits in its tree, which bounds its count from below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position {
    /// An internal root holds at least two entries. A root leaf may be empty.
    Root,
    /// Non-root nodes are never empty.
    NonRoot,
    /// Not known, as for a journal image: only the type's own minimum.
    Unknown,
    /// Not a tree block.
    None,
}

/// A caller's expectation for one block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expect {
    pub magic: MagicRule,
    pub address: u64,
    pub owner: Owner,
    pub generation: Generation,
    pub position: Position,
}

impl Expect {
    /// A group structure that is not a tree node.
    pub const fn group(magic: Magic, address: u64, generation: Generation) -> Self {
        Self {
            magic: MagicRule::Exactly(magic, 0),
            address,
            owner: Owner::Group,
            generation,
            position: Position::None,
        }
    }
}

/// The count range of a type at a level, before the position is applied.
/// Summary blocks are refined by their body check.
pub(crate) fn count_range(magic: Magic, level: u8) -> (u64, u64) {
    match magic {
        Magic::Anchor | Magic::Bitmap | Magic::Tail => (0, 0),
        Magic::Summary => (1, super::layout::SUMMARY_ENTRIES_PER_BLOCK),
        Magic::Descriptor => (1, 250),
        _ if level > 0 => (1, 251),
        Magic::Inode => (0, INODE_SLOTS as u64),
        Magic::Orphan => (0, 125),
        Magic::Directory => (0, 175),
        Magic::Extent => (0, 91),
        Magic::Xattr | Magic::Quota => (0, 0),
    }
}

/// Check the checksum, then the envelope fields in the order the format
/// gives: magic, address, volume ID, group, level, flags, count, owner,
/// generation and owner generation. The body is not checked here.
pub fn check(block: &Block, expected: &Expect, context: &Context) -> Result<Envelope> {
    check_inner(block, expected, context).map_err(|e| e.at_opt(Some(expected.address)))
}

fn check_inner(block: &Block, expected: &Expect, context: &Context) -> Result<Envelope> {
    const E: Structure = Structure::Envelope;
    let mut magic_bytes = [0; 8];
    magic_bytes.copy_from_slice(&block[..8]);
    let selected = match expected.magic {
        MagicRule::Exactly(magic, level) => coverage(magic.bytes(), level),
        MagicRule::Loggable => coverage(magic_bytes, block[36]),
    };
    let stored = stored(block);
    let computed = checksum(block, selected);
    if stored != computed {
        let other = match selected {
            Coverage::C2 => Coverage::C3,
            Coverage::C3 => Coverage::C2,
        };
        let problem = if checksum(block, other) == stored {
            Problem::OtherCoverage { stored, computed }
        } else {
            Problem::Checksum { stored, computed }
        };
        return Err(Error::new(E, Field::Checksum, problem));
    }
    let raw = u64_at(block, 0).unwrap_or(0);
    let magic = Magic::from_bytes(magic_bytes).ok_or(Error::new(
        E,
        Field::Magic,
        Problem::Unknown { value: raw },
    ))?;
    match expected.magic {
        MagicRule::Exactly(want, _) if want != magic => {
            return Err(Error::new(
                E,
                Field::Magic,
                Problem::Expected {
                    expected: u64::from_le_bytes(want.bytes()),
                    actual: raw,
                },
            ));
        }
        MagicRule::Loggable if !magic.loggable() => {
            return Err(Error::new(E, Field::Magic, Problem::Unknown { value: raw }));
        }
        _ => {}
    }
    if magic.reserved() {
        return Err(Error::new(
            E,
            Field::Magic,
            Problem::Unsupported { value: raw },
        ));
    }
    let address = u64_at(block, 8).unwrap_or(0);
    expect(E, Field::Address, expected.address, address)?;
    let mut volume_id = [0; 16];
    volume_id.copy_from_slice(&block[16..32]);
    if volume_id != context.volume_id {
        return Err(Error::new(
            E,
            Field::VolumeId,
            Problem::Identity {
                expected: context.volume_id,
                actual: volume_id,
            },
        ));
    }
    let group = u32_at(block, 32).unwrap_or(0);
    expect(E, Field::Group, context.group.id().into(), group.into())?;
    if !context.group.contains(address) {
        return Err(Error::new(
            E,
            Field::Address,
            Problem::Range {
                min: context.group.start(),
                max: context.group.end() - 1,
                actual: address,
            },
        ));
    }
    // A tree node lies in the dynamic area, whatever address the caller
    // expects.
    if magic.is_tree() {
        dynamic(E, Field::Address, context, address)?;
    }
    let level = u8_at(block, 36).unwrap_or(0);
    let max_level = if magic.is_tree() { MAX_LEVEL } else { 0 };
    range(E, Field::Level, 0, max_level.into(), level.into())?;
    if let MagicRule::Exactly(_, want) = expected.magic {
        expect(E, Field::Level, want.into(), level.into())?;
    }
    expect(E, Field::Flags, 0, u8_at(block, 37).unwrap_or(0).into())?;
    let count = u16_at(block, 38).unwrap_or(0);
    let (mut min, max) = count_range(magic, level);
    match expected.position {
        Position::Root if level > 0 => min = 2,
        Position::NonRoot => min = min.max(1),
        _ => {}
    }
    range(E, Field::Count, min, max, count.into())?;
    let owner = u64_at(block, 40).unwrap_or(0);
    let owner_generation = u64_at(block, 56).unwrap_or(0);
    let generation = u64_at(block, 48).unwrap_or(0);
    // The type's own owner rule comes first and holds under every
    // expectation. The expectation can only narrow it.
    if magic.per_inode() {
        range(E, Field::Owner, 1, MAX_INODE, owner)?;
    } else {
        expect(E, Field::Owner, 0, owner)?;
    }
    match expected.owner {
        Owner::TypeRule => {}
        Owner::Group => expect(E, Field::Owner, 0, owner)?,
        Owner::Inode { number, .. } => {
            expect(E, Field::Owner, number, owner)?;
            // No inode owns a group structure, not even inode 0.
            range(E, Field::Owner, 1, MAX_INODE, owner)?;
        }
    }
    match expected.generation {
        Generation::AtMost(newest) => range(E, Field::Generation, 1, newest, generation)?,
        Generation::Exactly(value) => {
            range(E, Field::Generation, 1, u64::MAX, generation)?;
            expect(E, Field::Generation, value, generation)?;
        }
    }
    if !magic.per_inode() {
        expect(E, Field::OwnerGeneration, 0, owner_generation)?;
    } else if owner_generation == 0 {
        return Err(Error::new(E, Field::OwnerGeneration, Problem::Zero));
    }
    if let Owner::Inode { generation, .. } = expected.owner {
        expect(E, Field::OwnerGeneration, generation, owner_generation)?;
    }
    Ok(Envelope {
        magic,
        address,
        volume_id,
        group,
        level,
        count,
        owner,
        generation,
        owner_generation,
    })
}

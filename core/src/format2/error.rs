// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Typed corruption errors. Every failed check names the structure, the
//! block address when one is known, the item index when the structure has
//! items, the field and the problem.

use core::fmt;

/// The structure whose check failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Structure {
    /// A version-2 volume header copy.
    Header,
    /// Two header copies compared with each other.
    HeaderCopies,
    /// The group layout derived from the header.
    Layout,
    /// One stored group row of the header.
    GroupRow,
    /// The 64-byte block envelope.
    Envelope,
    Anchor,
    InternalNode,
    InodeLeaf,
    InodeRecord,
    DataFork,
    OrphanLeaf,
    /// The slot table and payload area of a directory or mapping leaf.
    SlottedLeaf,
    DirEntry,
    MappingItem,
    Bitmap,
    Summary,
    Tail,
    /// Two valid tail slots judged together.
    TailPair,
    Descriptor,
    /// A journal image judged against its descriptor entry.
    Image,
    /// The binding of a kind-2 data image to its mapping item.
    HybridBinding,
    /// The data-check block set of a transaction.
    DataCheck,
    /// A file data digest (C8).
    DataDigest,
}

/// The field a check concerns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Checksum,
    Magic,
    Version,
    BlockSize,
    BlockCount,
    DeviceBlocks,
    VolumeId,
    HeaderGeneration,
    CompatFeatures,
    RoCompatFeatures,
    IncompatFeatures,
    CopyAddress,
    CopyContents,
    GroupCount,
    JournalBlocks,
    MetadataChecksum,
    DigestAlgorithm,
    InodeRecordSize,
    Reserved,
    Label,
    GroupId,
    GroupFlags,
    GroupStart,
    GroupEnd,
    BitmapStart,
    SummaryStart,
    DataStart,
    GroupSize,
    Address,
    Group,
    Level,
    Flags,
    Count,
    Owner,
    Generation,
    OwnerGeneration,
    Key,
    Child,
    InodeRoot,
    InodeRootLevel,
    OrphanRoot,
    OrphanRootLevel,
    QuotaRoot,
    QuotaRootLevel,
    NextInode,
    Inodes,
    Directories,
    ReserveBlocks,
    InodeNumber,
    InodeGeneration,
    Mode,
    DataForkFormat,
    AttrForkFormat,
    LinkCount,
    ProjectId,
    InodeFlags,
    Size,
    Blocks,
    Nanoseconds,
    TypeWord,
    DeviceNumber,
    AttrForkOffset,
    DataForkBytes,
    AttrForkBytes,
    RecordChecksum,
    ForkArea,
    TreeRoot,
    TreeRootLevel,
    SlotOffset,
    SlotLength,
    EntryInode,
    EntryType,
    NameLength,
    Name,
    Physical,
    ItemBlocks,
    State,
    ItemFlags,
    AllocationGeneration,
    DataGeneration,
    Digest,
    OrphanKind,
    Cursor,
    Bits,
    FreeBlocks,
    LongestRun,
    PublicationCount,
    NextPosition,
    Chain,
    TailFlags,
    Epoch,
    InstallFloor,
    DescriptorFlags,
    DataCount,
    Home,
    ImageChecksum,
    Kind,
    Sequence,
    Position,
    Item,
}

/// What is wrong with the field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// All 4,096 bytes are zero.
    Blank,
    /// The stored checksum differs from the value its coverage prescribes.
    Checksum { stored: u32, computed: u32 },
    /// The stored checksum matches only the coverage that the magic and level
    /// do not select. The block is corrupt all the same.
    OtherCoverage { stored: u32, computed: u32 },
    /// The field must equal a value fixed by the format or by the context.
    Expected { expected: u64, actual: u64 },
    /// The volume ID differs. Both values are complete, so a difference in
    /// any byte is visible.
    Identity {
        expected: [u8; 16],
        actual: [u8; 16],
    },
    /// The field lies outside an inclusive range.
    Range { min: u64, max: u64, actual: u64 },
    /// A reserved or unused byte is nonzero. The offset is within the block,
    /// or within the record or payload when no block is known.
    NonzeroReserved { offset: u16 },
    /// Values must strictly increase: keys in a block, or an install floor
    /// above the checkpoint or the stale floor.
    Order { previous: u64, actual: u64 },
    /// A range starts before the previous one ends.
    Overlap { previous_end: u64, start: u64 },
    /// Checked arithmetic on decoded values overflowed.
    Overflow,
    /// More items than the structure can hold.
    Capacity { capacity: u64, actual: u64 },
    /// A value the format does not define.
    Unknown { value: u64 },
    /// A value the format reserves and this provisional codec refuses.
    Unsupported { value: u64 },
    /// A value that must be unique appears twice.
    Duplicate { value: u64 },
    /// `J * N` exceeds 65,536 ring blocks per volume.
    JournalLimit { journal: u32, groups: u32 },
    /// A feature and algorithm combination outside the allowed table.
    Features { incompat: u64, algorithm: u8 },
    /// A value that must be nonzero is zero.
    Zero,
    /// A stored value differs from the value recomputed from other data.
    Recomputed { stored: u64, computed: u64 },
}

/// A typed corruption error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error {
    pub structure: Structure,
    /// The block address, when the check knows it.
    pub address: Option<u64>,
    /// The row, slot, record or entry index within the block.
    pub index: Option<u16>,
    pub field: Field,
    pub problem: Problem,
}

impl Error {
    pub(crate) const fn new(structure: Structure, field: Field, problem: Problem) -> Self {
        Self {
            structure,
            address: None,
            index: None,
            field,
            problem,
        }
    }

    pub(crate) const fn at(mut self, address: u64) -> Self {
        self.address = Some(address);
        self
    }

    pub(crate) const fn item(mut self, index: usize) -> Self {
        // Indexes come from fixed per-block maxima, all far below u16::MAX.
        self.index = Some(index as u16);
        self
    }

    pub(crate) const fn at_opt(mut self, address: Option<u64>) -> Self {
        if self.address.is_none() {
            self.address = address;
        }
        self
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Problem::JournalLimit { journal, groups } = self.problem {
            return write!(
                f,
                "journal blocks {journal} times group count {groups} exceeds the 65,536-block replay limit"
            );
        }
        write!(f, "{:?}", self.structure)?;
        if let Some(address) = self.address {
            write!(f, " at block {address}")?;
        }
        if let Some(index) = self.index {
            write!(f, " item {index}")?;
        }
        write!(f, ": {:?}: {:?}", self.field, self.problem)
    }
}

pub(crate) type Result<T> = core::result::Result<T, Error>;

/// Shorthand for a field that must equal a fixed or expected value.
pub(crate) fn expect(structure: Structure, field: Field, expected: u64, actual: u64) -> Result<()> {
    if expected == actual {
        Ok(())
    } else {
        Err(Error::new(
            structure,
            field,
            Problem::Expected { expected, actual },
        ))
    }
}

/// Shorthand for an inclusive range check.
pub(crate) fn range(
    structure: Structure,
    field: Field,
    min: u64,
    max: u64,
    actual: u64,
) -> Result<()> {
    if (min..=max).contains(&actual) {
        Ok(())
    } else {
        Err(Error::new(
            structure,
            field,
            Problem::Range { min, max, actual },
        ))
    }
}

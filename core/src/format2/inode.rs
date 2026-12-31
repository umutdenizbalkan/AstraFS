// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Inode leaves (`AFS2INOD`, level 0) and 256-byte inode records.
//!
//! The leaf checksum is C3, which masks the 15 record CRC fields. Every live
//! record's own CRC (C4) is checked independently, and every byte of the
//! unused slots and of the padding `[3904, 4092)` must be zero.
//!
//! Local checks: record CRCs, number order, field ranges, the type table
//! and the data fork. Context checks: `blocks <= G`, roots and physical
//! ranges in the dynamic area, and the features. Deferred to META2c: link
//! counts against directories and orphans, directory sizes against tree
//! blocks, parents, and the device number limits at use (see
//! [`InodeRecord::device`]).

use super::{
    bytes::{u8_at, u16_at, u32_at, u64_at},
    envelope::{
        self, CHECKSUM, Context, ENVELOPE, Envelope, Expect, INODE_SLOTS, MAX_INODE, MAX_LEVEL,
        Magic, dynamic, finish, reserved,
    },
    error::{Error, Field, Problem, Result, Structure, expect, range},
    mapping::{InlineItems, State},
};
use crate::{Block, checksum::crc32c};

const R: Structure = Structure::InodeRecord;
const F: Structure = Structure::DataFork;
/// Bytes per inode record.
pub const RECORD: usize = 256;
/// The fork area `[136, 248)` of a record.
pub const FORK_OFFSET: usize = 136;
pub const FORK: usize = 112;
/// The end of the slots and start of the zero padding.
pub const SLOTS_END: usize = ENVELOPE + RECORD * INODE_SLOTS;
/// The largest regular file size and the largest symlink target.
pub const MAX_SIZE: u64 = (1 << 63) - 1;
pub const MAX_SYMLINK: u64 = 4095;
/// Flags bits 0 to 5 are defined; bit 6 needs `NOCOW`, bit 7 needs `QUOTA`.
pub const FLAG_NOCOW: u32 = 1 << 6;
pub const FLAG_PROJECT: u32 = 1 << 7;
const DEFINED_FLAGS: u32 = 0x3f;

/// `S_IFMT` and the file types.
pub mod mode {
    pub const S_IFMT: u16 = 0o170_000;
    pub const S_IFSOCK: u16 = 0o140_000;
    pub const S_IFLNK: u16 = 0o120_000;
    pub const S_IFREG: u16 = 0o100_000;
    pub const S_IFBLK: u16 = 0o060_000;
    pub const S_IFDIR: u16 = 0o040_000;
    pub const S_IFCHR: u16 = 0o020_000;
    pub const S_IFIFO: u16 = 0o010_000;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    Regular,
    Directory,
    Symlink,
    CharDevice,
    BlockDevice,
    Fifo,
    Socket,
}

impl FileType {
    /// The type of a mode. Permission bits are the low 12 bits, so every
    /// `u16` mode is a type and permissions; only the type can be invalid.
    pub const fn from_mode(value: u16) -> Option<Self> {
        Some(match value & mode::S_IFMT {
            mode::S_IFREG => Self::Regular,
            mode::S_IFDIR => Self::Directory,
            mode::S_IFLNK => Self::Symlink,
            mode::S_IFCHR => Self::CharDevice,
            mode::S_IFBLK => Self::BlockDevice,
            mode::S_IFIFO => Self::Fifo,
            mode::S_IFSOCK => Self::Socket,
            _ => return None,
        })
    }

    /// The type bits of a mode.
    pub const fn mode(self) -> u16 {
        match self {
            Self::Regular => mode::S_IFREG,
            Self::Directory => mode::S_IFDIR,
            Self::Symlink => mode::S_IFLNK,
            Self::CharDevice => mode::S_IFCHR,
            Self::BlockDevice => mode::S_IFBLK,
            Self::Fifo => mode::S_IFIFO,
            Self::Socket => mode::S_IFSOCK,
        }
    }

    /// The Linux `d_type` that a directory entry stores for this type.
    pub const fn entry_kind(self) -> u8 {
        match self {
            Self::Fifo => 1,
            Self::CharDevice => 2,
            Self::Directory => 4,
            Self::BlockDevice => 6,
            Self::Regular => 8,
            Self::Symlink => 10,
            Self::Socket => 12,
        }
    }
}

/// The number of a device inode, within the limits of [`InodeRecord::device`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Device {
    major: u32,
    minor: u32,
}

impl Device {
    pub const MAX_MAJOR: u32 = (1 << 12) - 1;
    pub const MAX_MINOR: u32 = (1 << 20) - 1;

    /// None if a number is out of range. Nothing is cut off.
    pub const fn new(major: u32, minor: u32) -> Option<Self> {
        if major > Self::MAX_MAJOR || minor > Self::MAX_MINOR {
            return None;
        }
        Some(Self { major, minor })
    }

    /// The major number in the low half.
    pub(crate) const fn type_word(self) -> u64 {
        self.major as u64 | (self.minor as u64) << 32
    }
}

/// Data fork formats.
pub mod fork {
    pub const EMPTY: u8 = 0;
    pub const EXTENTS: u8 = 1;
    pub const TREE: u8 = 2;
    pub const INLINE: u8 = 3;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timestamp {
    pub seconds: i64,
    pub nanoseconds: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InodeRecord {
    pub number: u64,
    pub generation: u64,
    pub mode: u16,
    pub data_format: u8,
    pub attr_format: u8,
    pub links: u32,
    pub uid: u32,
    pub gid: u32,
    pub project: u32,
    pub flags: u32,
    pub size: u64,
    pub blocks: u64,
    pub atime: Timestamp,
    pub mtime: Timestamp,
    pub ctime: Timestamp,
    pub birth: Timestamp,
    pub change: u64,
    pub type_word: u64,
    pub attr_offset: u8,
    pub data_bytes: u16,
    pub attr_bytes: u16,
    pub fork: [u8; FORK],
}

impl Default for InodeRecord {
    fn default() -> Self {
        Self {
            number: 0,
            generation: 0,
            mode: 0,
            data_format: 0,
            attr_format: 0,
            links: 0,
            uid: 0,
            gid: 0,
            project: 0,
            flags: 0,
            size: 0,
            blocks: 0,
            atime: Timestamp::default(),
            mtime: Timestamp::default(),
            ctime: Timestamp::default(),
            birth: Timestamp::default(),
            change: 0,
            type_word: 0,
            attr_offset: 0,
            data_bytes: 0,
            attr_bytes: 0,
            fork: [0; FORK],
        }
    }
}

/// C4: `CRC32C(record[0, 252))`.
pub fn record_crc(record: &[u8; RECORD]) -> u32 {
    crc32c(&record[..252])
}

/// Move a record-relative reserved-byte offset into the block.
fn rebase(mut e: Error, base: usize) -> Error {
    if let Problem::NonzeroReserved { offset } = &mut e.problem {
        *offset = offset.saturating_add(base as u16);
    }
    e
}

impl InodeRecord {
    pub fn file_type(&self) -> Option<FileType> {
        FileType::from_mode(self.mode)
    }

    /// Name the root of a tree in the data fork, or empty it.
    pub(crate) fn set_tree(&mut self, root: Option<(u64, u8)>) {
        self.fork = [0; FORK];
        self.data_format = fork::EMPTY;
        self.data_bytes = 0;
        if let Some((address, level)) = root {
            self.data_format = fork::TREE;
            self.data_bytes = 16;
            self.fork[..8].copy_from_slice(&address.to_le_bytes());
            self.fork[8] = level;
        }
    }

    /// Write the record and its C4. Field validity is checked when the leaf
    /// that holds it is encoded or decoded.
    pub(crate) fn write(&self, out: &mut [u8; RECORD]) {
        out.fill(0);
        out[0..8].copy_from_slice(&self.number.to_le_bytes());
        out[8..16].copy_from_slice(&self.generation.to_le_bytes());
        out[16..18].copy_from_slice(&self.mode.to_le_bytes());
        out[18] = self.data_format;
        out[19] = self.attr_format;
        out[20..24].copy_from_slice(&self.links.to_le_bytes());
        out[24..28].copy_from_slice(&self.uid.to_le_bytes());
        out[28..32].copy_from_slice(&self.gid.to_le_bytes());
        out[32..36].copy_from_slice(&self.project.to_le_bytes());
        out[36..40].copy_from_slice(&self.flags.to_le_bytes());
        out[40..48].copy_from_slice(&self.size.to_le_bytes());
        out[48..56].copy_from_slice(&self.blocks.to_le_bytes());
        let times = [self.atime, self.mtime, self.ctime, self.birth];
        for (i, t) in times.iter().enumerate() {
            out[56 + 8 * i..64 + 8 * i].copy_from_slice(&t.seconds.to_le_bytes());
            out[88 + 4 * i..92 + 4 * i].copy_from_slice(&t.nanoseconds.to_le_bytes());
        }
        out[104..112].copy_from_slice(&self.change.to_le_bytes());
        out[112..120].copy_from_slice(&self.type_word.to_le_bytes());
        out[120] = self.attr_offset;
        out[122..124].copy_from_slice(&self.data_bytes.to_le_bytes());
        out[124..126].copy_from_slice(&self.attr_bytes.to_le_bytes());
        out[FORK_OFFSET..FORK_OFFSET + FORK].copy_from_slice(&self.fork);
        let crc = record_crc(out);
        out[252..].copy_from_slice(&crc.to_le_bytes());
    }

    pub(crate) fn read(record: &[u8]) -> Self {
        let r64 = |at| u64_at(record, at).unwrap_or(0);
        let r32 = |at| u32_at(record, at).unwrap_or(0);
        let time = |i: usize| Timestamp {
            seconds: r64(56 + 8 * i) as i64,
            nanoseconds: r32(88 + 4 * i),
        };
        let mut fork = [0; FORK];
        if let Some(bytes) = record.get(FORK_OFFSET..FORK_OFFSET + FORK) {
            fork.copy_from_slice(bytes);
        }
        Self {
            number: r64(0),
            generation: r64(8),
            mode: u16_at(record, 16).unwrap_or(0),
            data_format: u8_at(record, 18).unwrap_or(0),
            attr_format: u8_at(record, 19).unwrap_or(0),
            links: r32(20),
            uid: r32(24),
            gid: r32(28),
            project: r32(32),
            flags: r32(36),
            size: r64(40),
            blocks: r64(48),
            atime: time(0),
            mtime: time(1),
            ctime: time(2),
            birth: time(3),
            change: r64(104),
            type_word: r64(112),
            attr_offset: u8_at(record, 120).unwrap_or(0),
            data_bytes: u16_at(record, 122).unwrap_or(0),
            attr_bytes: u16_at(record, 124).unwrap_or(0),
            fork,
        }
    }

    /// Check a record: C4 first, then every field in offset order, then the
    /// type table and the data fork. `leaf_generation` bounds the
    /// generations of inline mapping items. Reserved-byte offsets in errors
    /// are relative to the record.
    pub fn decode(record: &[u8; RECORD], leaf_generation: u64, context: &Context) -> Result<Self> {
        Self::check(record, leaf_generation, context)?;
        Ok(Self::read(record))
    }

    /// Every check of [`Self::decode`]. Returns the inode number. The fields and the fork
    /// are checked one after the other, so the copy of the fields, 256 bytes, is gone from
    /// the stack when the items in the fork are read.
    fn check(record: &[u8; RECORD], leaf_generation: u64, context: &Context) -> Result<u64> {
        let fork = Self::check_fields(record, context)?;
        fork.check_type()?;
        fork.check(record, leaf_generation, context)?;
        Ok(fork.number)
    }

    #[inline(never)]
    fn check_fields(record: &[u8; RECORD], context: &Context) -> Result<DataFork> {
        let r = Self::read(record);
        let stored = u32_at(record, 252).unwrap_or(0);
        let computed = record_crc(record);
        if stored != computed {
            return Err(Error::new(
                R,
                Field::RecordChecksum,
                Problem::Checksum { stored, computed },
            ));
        }
        range(R, Field::InodeNumber, 1, MAX_INODE, r.number)?;
        if r.generation == 0 {
            return Err(Error::new(R, Field::InodeGeneration, Problem::Zero));
        }
        let kind = r.file_type().ok_or(Error::new(
            R,
            Field::Mode,
            Problem::Unknown {
                value: (r.mode & mode::S_IFMT).into(),
            },
        ))?;
        if r.attr_format != 0 {
            return Err(Error::new(
                R,
                Field::AttrForkFormat,
                Problem::Unsupported {
                    value: r.attr_format.into(),
                },
            ));
        }
        if !context.features.quota() {
            expect(R, Field::ProjectId, 0, r.project.into())?;
        }
        let undefined = r.flags & !(DEFINED_FLAGS | FLAG_NOCOW | FLAG_PROJECT);
        if undefined != 0 {
            return Err(Error::new(
                R,
                Field::InodeFlags,
                Problem::Unknown {
                    value: undefined.into(),
                },
            ));
        }
        if r.flags & FLAG_NOCOW != 0 {
            return Err(Error::new(
                R,
                Field::InodeFlags,
                Problem::Unsupported {
                    value: FLAG_NOCOW.into(),
                },
            ));
        }
        if r.flags & FLAG_PROJECT != 0 && !context.features.quota() {
            return Err(Error::new(
                R,
                Field::InodeFlags,
                Problem::Unsupported {
                    value: FLAG_PROJECT.into(),
                },
            ));
        }
        range(R, Field::Size, 0, MAX_SIZE, r.size)?;
        range(R, Field::Blocks, 0, context.group.size(), r.blocks)?;
        for (i, t) in [&r.atime, &r.mtime, &r.ctime, &r.birth].iter().enumerate() {
            range(R, Field::Nanoseconds, 0, 999_999_999, t.nanoseconds.into())
                .map_err(|e| e.item(i))?;
        }
        if r.attr_offset != 0 {
            return Err(Error::new(
                R,
                Field::AttrForkOffset,
                Problem::Unsupported {
                    value: r.attr_offset.into(),
                },
            ));
        }
        reserved(R, 121, 122, record)?;
        range(R, Field::DataForkBytes, 0, FORK as u64, r.data_bytes.into())?;
        expect(R, Field::AttrForkBytes, 0, r.attr_bytes.into())?;
        reserved(R, 126, FORK_OFFSET, record)?;
        reserved(
            R,
            FORK_OFFSET + usize::from(r.data_bytes),
            FORK_OFFSET + FORK,
            record,
        )?;
        reserved(R, 248, 252, record)?;
        Ok(DataFork {
            number: r.number,
            type_word: r.type_word,
            links: r.links,
            size: r.size,
            kind,
            format: r.data_format,
            used: r.data_bytes,
        })
    }

    /// Use-time check of a device inode: the kernel accepts majors below
    /// 4,096 and minors below 2^20. A larger value fails this inode, not
    /// the mount, so leaf decoding accepts it.
    pub fn device(&self) -> Result<(u32, u32)> {
        let major = self.type_word as u32;
        let minor = (self.type_word >> 32) as u32;
        range(
            R,
            Field::DeviceNumber,
            0,
            Device::MAX_MAJOR.into(),
            major.into(),
        )
        .map_err(|e| e.item(0))?;
        range(
            R,
            Field::DeviceNumber,
            0,
            Device::MAX_MINOR.into(),
            minor.into(),
        )
        .map_err(|e| e.item(1))?;
        Ok((major, minor))
    }
}

/// What the type table and the check of a data fork need from the fields.
struct DataFork {
    number: u64,
    type_word: u64,
    links: u32,
    size: u64,
    kind: FileType,
    format: u8,
    used: u16,
}

impl DataFork {
    #[inline(never)]
    fn check_type(&self) -> Result<()> {
        use FileType::{BlockDevice, CharDevice, Directory, Fifo, Regular, Socket, Symlink};
        let kind = self.kind;
        if self.number == 1 && kind != Directory {
            return Err(Error::new(
                R,
                Field::Mode,
                Problem::Expected {
                    expected: mode::S_IFDIR.into(),
                    actual: kind.mode().into(),
                },
            ));
        }
        let allowed: &[u8] = match kind {
            Regular => &[fork::EMPTY, fork::EXTENTS, fork::TREE],
            Directory => &[fork::EMPTY, fork::TREE],
            Symlink => &[fork::EXTENTS, fork::INLINE],
            CharDevice | BlockDevice | Fifo | Socket => &[fork::EMPTY],
        };
        if !allowed.contains(&self.format) {
            return Err(Error::new(
                R,
                Field::DataForkFormat,
                Problem::Unknown {
                    value: self.format.into(),
                },
            ));
        }
        match kind {
            Regular | Fifo | Socket | Symlink => expect(R, Field::TypeWord, 0, self.type_word)?,
            Directory => {
                range(R, Field::TypeWord, 1, MAX_INODE, self.type_word)?;
                if self.number == 1 {
                    expect(R, Field::TypeWord, 1, self.type_word)?;
                }
            }
            // Device numbers are judged at use, not at decode.
            CharDevice | BlockDevice => {}
        }
        match kind {
            Regular => {}
            Directory => {
                if self.links == 1 {
                    return Err(Error::new(
                        R,
                        Field::LinkCount,
                        Problem::Range {
                            min: 2,
                            max: u32::MAX.into(),
                            actual: 1,
                        },
                    ));
                }
                if self.format == fork::EMPTY {
                    expect(R, Field::Size, 0, self.size)?;
                } else if self.size == 0 || !self.size.is_multiple_of(4096) {
                    return Err(Error::new(
                        R,
                        Field::Size,
                        Problem::Unknown { value: self.size },
                    ));
                }
            }
            Symlink => range(R, Field::Size, 1, MAX_SYMLINK, self.size)?,
            CharDevice | BlockDevice | Fifo | Socket => expect(R, Field::Size, 0, self.size)?,
        }
        Ok(())
    }

    #[inline(never)]
    fn check(&self, record: &[u8; RECORD], leaf_generation: u64, context: &Context) -> Result<()> {
        let used = usize::from(self.used);
        let fork = record.get(FORK_OFFSET..FORK_OFFSET + FORK).unwrap_or(&[]);
        match self.format {
            fork::EMPTY => expect(F, Field::DataForkBytes, 0, used as u64),
            fork::TREE => {
                expect(F, Field::DataForkBytes, 16, used as u64)?;
                let root = u64_at(fork, 0).unwrap_or(0);
                dynamic(F, Field::TreeRoot, context, root)?;
                range(
                    F,
                    Field::TreeRootLevel,
                    0,
                    MAX_LEVEL.into(),
                    u8_at(fork, 8).unwrap_or(0).into(),
                )?;
                reserved(F, 9, 16, fork).map_err(|e| rebase(e, FORK_OFFSET))
            }
            fork::INLINE => {
                // Only symlinks reach here. The target stays inline when it
                // fits in the data fork, and bytes used equals the size.
                expect(F, Field::DataForkBytes, self.size, used as u64)
            }
            fork::EXTENTS => {
                let items = InlineItems::parse(fork, used, FORK_OFFSET, leaf_generation, context)?;
                if self.kind == FileType::Symlink {
                    if self.size <= FORK as u64 {
                        return Err(Error::new(
                            F,
                            Field::Size,
                            Problem::Range {
                                min: FORK as u64 + 1,
                                max: MAX_SYMLINK,
                                actual: self.size,
                            },
                        ));
                    }
                    let one = items.only(context).is_some_and(|i| {
                        i.logical == 0 && i.blocks == 1 && i.state == State::Written
                    });
                    if !one {
                        return Err(Error::new(
                            F,
                            Field::Item,
                            Problem::Expected {
                                expected: 1,
                                actual: items.len() as u64,
                            },
                        ));
                    }
                }
                Ok(())
            }
            other => Err(Error::new(
                F,
                Field::DataForkFormat,
                Problem::Unknown {
                    value: other.into(),
                },
            )),
        }
    }
}

/// A checked inode leaf.
#[derive(Debug, Clone, Copy)]
pub struct InodeLeaf<'a> {
    block: &'a Block,
    envelope: Envelope,
}

fn slot(block: &Block, index: usize) -> &[u8; RECORD] {
    let at = ENVELOPE + RECORD * index;
    block[at..at + RECORD].try_into().unwrap_or(&[0; RECORD])
}

impl<'a> InodeLeaf<'a> {
    pub fn encode(
        envelope: &Envelope,
        records: &[InodeRecord],
        expected: &Expect,
        context: &Context,
        out: &mut Block,
    ) -> Result<()> {
        out.fill(0);
        if records.len() > INODE_SLOTS {
            return Err(Error::new(
                Structure::InodeLeaf,
                Field::Count,
                Problem::Capacity {
                    capacity: INODE_SLOTS as u64,
                    actual: records.len() as u64,
                },
            )
            .at(envelope.address));
        }
        let mut header = *envelope;
        header.count = records.len() as u16;
        header.write(out);
        for (i, r) in records.iter().enumerate() {
            let at = ENVELOPE + RECORD * i;
            let mut record = [0; RECORD];
            r.write(&mut record);
            out[at..at + RECORD].copy_from_slice(&record);
        }
        finish(out, |block| {
            InodeLeaf::decode(block, expected, context).map(|_| ())
        })
    }

    pub fn decode(block: &'a Block, expected: &Expect, context: &Context) -> Result<Self> {
        let envelope = envelope::check(block, expected, context)?;
        Self::check_body(block, &envelope, context)
    }

    /// [`Self::check_records`], then the view.
    pub(crate) fn check_body(
        block: &'a Block,
        envelope: &Envelope,
        context: &Context,
    ) -> Result<Self> {
        Self::check_records(block, envelope, context)?;
        Ok(Self::checked(block, envelope))
    }

    /// Body checks after a passing envelope: for each live slot C4 and its
    /// fields, then strictly increasing numbers; then zero unused slots and
    /// zero padding.
    pub(crate) fn check_records(
        block: &Block,
        envelope: &Envelope,
        context: &Context,
    ) -> Result<()> {
        // An error is completed where it lies, so that it is on the stack once.
        let mut checked = Self::check_slots(block, envelope, context);
        if let Err(error) = &mut checked {
            error.address.get_or_insert(envelope.address);
        }
        checked
    }

    fn check_slots(block: &Block, envelope: &Envelope, context: &Context) -> Result<()> {
        const S: Structure = Structure::InodeLeaf;
        envelope::typed(envelope, Magic::Inode)?;
        expect(S, Field::Level, 0, envelope.level.into())?;
        let count = usize::from(envelope.count);
        let mut previous = None;
        for i in 0..count {
            let actual = InodeRecord::check(slot(block, i), envelope.generation, context)
                .map_err(|e| rebase(e, ENVELOPE + RECORD * i).item(i))?;
            if let Some(previous) = previous
                && actual <= previous
            {
                let problem = Problem::Order { previous, actual };
                return Err(Error::new(S, Field::InodeNumber, problem).item(i));
            }
            previous = Some(actual);
        }
        reserved(S, ENVELOPE + RECORD * count, SLOTS_END, block)?;
        reserved(S, SLOTS_END, CHECKSUM, block)
    }

    /// The bytes of record `index`, to change them.
    pub(crate) fn slot(block: &mut Block, index: usize) -> Option<&mut [u8; RECORD]> {
        let body = block.get_mut(ENVELOPE..CHECKSUM)?;
        body.as_chunks_mut().0.get_mut(index)
    }

    /// The view of a page that passed [`Self::decode`] and did not change.
    pub(crate) const fn checked(block: &'a Block, envelope: &Envelope) -> Self {
        Self {
            block,
            envelope: *envelope,
        }
    }

    /// The checked envelope.
    pub const fn envelope(&self) -> &Envelope {
        &self.envelope
    }

    pub fn len(&self) -> usize {
        usize::from(self.envelope.count)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn record(&self, index: usize) -> Option<InodeRecord> {
        (index < self.len()).then(|| InodeRecord::read(slot(self.block, index)))
    }

    /// The number and the generation of record `index`, without a copy of the rest.
    pub(crate) fn owner(&self, index: usize) -> Option<(u64, u64)> {
        let record = (index < self.len()).then(|| slot(self.block, index))?;
        Some((u64_at(record, 0)?, u64_at(record, 8)?))
    }

    /// The inline mapping items of record `index`, with digest offsets
    /// relative to the block.
    pub fn inline_items(&self, index: usize, context: &Context) -> Option<InlineItems<'a>> {
        let record = (index < self.len()).then(|| slot(self.block, index))?;
        if record[18] != fork::EXTENTS {
            return None;
        }
        let base = ENVELOPE + RECORD * index + FORK_OFFSET;
        let fork = self.block.get(base..base + FORK)?;
        InlineItems::parse(
            fork,
            u16_at(record, 122).unwrap_or(0).into(),
            base,
            self.envelope.generation,
            context,
        )
        .ok()
    }
}

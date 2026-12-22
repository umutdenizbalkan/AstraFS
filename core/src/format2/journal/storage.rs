// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Caller-owned memory for recovery, diagnostics and the writer.
//!
//! The core allocates nothing. The caller supplies record tables and a
//! [`Pages`] store, and every growth is a fallible request made before the
//! first device write. [`Usage`] charges the sizes of `doc/format1.md`
//! (recovery bounds): 4,112 bytes per retained image, 64 per transaction, 24
//! per damaged data block and six fixed pages.

use super::{
    descriptor::{Entry, Kind, MAX_DATA_CHECK, MAX_IMAGES},
    image::DataBlock,
};
use crate::{BLOCK_SIZE, Block, format2::envelope::Context};

/// A page store that grows on request. Pages keep their content until the
/// caller drops the store.
pub trait Pages {
    /// Make pages `0..count` available and keep the earlier ones. A failure
    /// changes nothing that the core relies on.
    fn reserve(&mut self, count: usize) -> Result<(), Exhausted>;
    fn page(&self, index: usize) -> Option<&Block>;
    fn page_mut(&mut self, index: usize) -> Option<&mut Block>;
}

/// The store cannot supply the requested pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exhausted;

/// A fixed store. It never grows.
impl Pages for [Block] {
    fn reserve(&mut self, count: usize) -> Result<(), Exhausted> {
        if count <= self.len() {
            Ok(())
        } else {
            Err(Exhausted)
        }
    }

    fn page(&self, index: usize) -> Option<&Block> {
        self.get(index)
    }

    fn page_mut(&mut self, index: usize) -> Option<&mut Block> {
        self.get_mut(index)
    }
}

/// Where a retained image goes: 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImageRecord {
    pub home: u64,
    pub checksum: u32,
    /// The kind byte, always 1 while hybrid images stay disabled.
    kind: u8,
    /// A later image of the same home follows. Only the writer sets it.
    pub(crate) superseded: bool,
}

impl ImageRecord {
    pub(crate) const fn new(entry: &Entry) -> Self {
        Self {
            home: entry.home,
            checksum: entry.checksum,
            kind: entry.kind.byte(),
            superseded: false,
        }
    }

    pub const fn is_metadata(&self) -> bool {
        self.kind == Kind::Metadata.byte()
    }
}

/// One accepted or live transaction: at most 64 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TransactionRecord {
    pub sequence: u64,
    /// The ring position of the descriptor.
    pub position: u64,
    /// The checksum of the descriptor (C2).
    pub checksum: u32,
    pub first_image: u32,
    pub images: u16,
    pub data_count: u16,
    pub first_damage: u32,
    pub damage: u32,
}

/// One damaged external data block: 24 bytes. The transaction record names
/// the sequence. Reads of this block must fail with `EIO`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Damage {
    pub inode: u64,
    pub logical: u64,
    pub physical: u64,
}

/// The bytes of a pending `DATA_CHECK` record.
pub const PENDING_BYTES: usize = 48;

/// The six fixed pages. During the scan the three shared pages first hold
/// the two tails and then up to 256 pending `DATA_CHECK` records of 48
/// bytes, which is exactly 12 KiB. The two descriptor pages hold the
/// transaction under judgement and its lookahead. During installation the
/// shared pages hold one summary page, one tail page and one bit for each
/// entry of the summary page, and the data page holds one bitmap home.
#[derive(Debug, Clone)]
pub struct Buffers {
    pub(crate) shared: [Block; 3],
    pub(crate) descriptors: [Block; 2],
    pub(crate) data: Block,
}

/// The size of [`Buffers`].
pub const FIXED_BYTES: u64 = 24_576;
const _: () = assert!(size_of::<Buffers>() as u64 == FIXED_BYTES);
const _: () = assert!(3 * BLOCK_SIZE == MAX_DATA_CHECK as usize * PENDING_BYTES);
const _: () = assert!(size_of::<ImageRecord>() == 16);
const _: () = assert!(size_of::<TransactionRecord>() <= 64);
const _: () = assert!(size_of::<Damage>() == 24);

impl Default for Buffers {
    fn default() -> Self {
        Self {
            shared: [[0; BLOCK_SIZE]; 3],
            descriptors: [[0; BLOCK_SIZE]; 2],
            data: [0; BLOCK_SIZE],
        }
    }
}

pub(crate) fn put_pending(pages: &mut [Block; 3], index: usize, block: &DataBlock) {
    let fields = [
        block.inode,
        block.inode_generation,
        block.logical,
        block.physical,
        block.allocation_generation,
        block.digest,
    ];
    let bytes = pages.as_flattened_mut();
    for (i, field) in fields.into_iter().enumerate() {
        let at = PENDING_BYTES * index + 8 * i;
        bytes[at..at + 8].copy_from_slice(&field.to_le_bytes());
    }
}

pub(crate) fn pending(pages: &[Block; 3], index: usize) -> DataBlock {
    let bytes = pages.as_flattened();
    let field = |i: usize| {
        let mut out = [0; 8];
        let at = PENDING_BYTES * index + 8 * i;
        out.copy_from_slice(&bytes[at..at + 8]);
        u64::from_le_bytes(out)
    };
    DataBlock {
        inode: field(0),
        inode_generation: field(1),
        logical: field(2),
        physical: field(3),
        allocation_generation: field(4),
        digest: field(5),
    }
}

/// A resource whose budget or table is too small.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resource {
    /// The page store refused.
    Pages,
    /// The image ceiling in [`Limits::images`].
    Images,
    ImageRecords,
    TransactionRecords,
    DamageRecords,
    /// The writer's table of blocks that wait for a checkpoint.
    HeldExtents,
    /// The combined budget in [`Limits::bytes`].
    Bytes,
}

/// A typed resource refusal. The caller may retry with more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceError {
    pub resource: Resource,
    pub limit: u64,
    pub needed: u64,
}

/// The two memory limits of one group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// All charged bytes, fixed pages included.
    pub bytes: u64,
    /// Image pages alone, the pin limit.
    pub images: u64,
}

impl Limits {
    /// The Q8 bounds for a group: `4136 R - 4048 K + 24,576` bytes with
    /// `K = ceil(R / 251)`, and `R - K` image pages. No recovery of a ring
    /// that the format allows needs more.
    pub const fn for_group(context: &Context) -> Self {
        let r = context.group.ring_len();
        let k = r.div_ceil(MAX_IMAGES as u64 + 1);
        Self {
            bytes: 4136 * r - 4048 * k + FIXED_BYTES,
            images: r - k,
        }
    }
}

/// Peak records and bytes in use, staged images of a transaction that is
/// later discarded included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usage {
    pub images: u64,
    pub transactions: u64,
    pub damage: u64,
    /// Image pages held at once.
    pub pages: u64,
    pub bytes: u64,
}

/// All memory of one group's recovery, diagnostic or writer. Reusable for
/// the next group once that group is done.
#[derive(Debug)]
pub struct Storage<'a, P: Pages + ?Sized> {
    pub pages: &'a mut P,
    pub images: &'a mut [ImageRecord],
    pub transactions: &'a mut [TransactionRecord],
    pub damage: &'a mut [Damage],
    pub buffers: &'a mut Buffers,
    pub limits: Limits,
}

impl<P: Pages + ?Sized> Storage<'_, P> {
    /// Check every limit for these totals, then ask the store for pages, and
    /// record the peak. `pages` is `images` when images are retained.
    pub(crate) fn charge(
        &mut self,
        peak: &mut Usage,
        images: u64,
        transactions: u64,
        damage: u64,
        pages: u64,
    ) -> Result<(), ResourceError> {
        let bytes =
            BLOCK_SIZE as u64 * pages + 16 * images + 64 * transactions + 24 * damage + FIXED_BYTES;
        let checks = [
            (Resource::ImageRecords, self.images.len() as u64, images),
            (
                Resource::TransactionRecords,
                self.transactions.len() as u64,
                transactions,
            ),
            (Resource::DamageRecords, self.damage.len() as u64, damage),
            (Resource::Images, self.limits.images, pages),
            (Resource::Bytes, self.limits.bytes, bytes),
        ];
        for (resource, limit, needed) in checks {
            if needed > limit {
                return Err(ResourceError {
                    resource,
                    limit,
                    needed,
                });
            }
        }
        self.pages
            .reserve(pages as usize)
            .map_err(|Exhausted| ResourceError {
                resource: Resource::Pages,
                limit: peak.pages,
                needed: pages,
            })?;
        peak.images = peak.images.max(images);
        peak.transactions = peak.transactions.max(transactions);
        peak.damage = peak.damage.max(damage);
        peak.pages = peak.pages.max(pages);
        peak.bytes = peak.bytes.max(bytes);
        Ok(())
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Caller-owned memory for recovery, diagnostics and the writer.
//!
//! The core allocates nothing. The caller supplies two record tables and a
//! [`Pages`] store, and every growth is a fallible request made before the
//! first device write. [`Usage`] charges the sizes of `doc/format1.md`
//! (recovery bounds): 4,112 bytes per retained image, 64 per transaction, 24
//! per damaged data block and six fixed pages. [`Reservation`] gives the
//! capacities that hold any ring.

use super::{
    descriptor::{Entry, Kind, MAX_DATA_CHECK, MAX_IMAGES},
    image::DataBlock,
    tail::Tail,
};
use crate::{
    BLOCK_SIZE, Block,
    format2::{envelope::Context, layout::GroupLayout},
};

/// A page store that grows on request. Pages keep their content until the
/// caller drops the store. So `page` gives the same bytes for the same index until
/// `page_mut` changes them. The core asks more than once: a commit checks, pins and writes
/// an image of a plan with a call for each.
///
/// The core handles a page that is gone, which is `None`. It does not notice a store that
/// gives other bytes without a `page_mut` in between.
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

/// A retained image of the report: where it goes and its checksum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// One accepted or live transaction of the report. Its record keeps what the
/// tail and the image counts cannot give back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransactionRecord {
    pub sequence: u64,
    /// The ring position of the descriptor.
    pub position: u64,
    /// The checksum of the descriptor (C2).
    pub checksum: u32,
    pub first_image: usize,
    pub images: usize,
    pub data_count: usize,
    pub first_damage: usize,
    pub damage: usize,
}

/// One 16-byte slot of the record table, for an image or a transaction.
///
/// Images fill the table from the front, in ring order. Transactions fill it
/// from the back. Every image and every descriptor takes one ring position,
/// so `R = J - 4` slots hold any ring, whatever its mixture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Record {
    /// An image's home, or `first_image`, `images`, `data_count` and
    /// `first_damage` in 16 bits each, the first one lowest.
    wide: u64,
    checksum: u32,
    /// An image's kind byte, or a transaction's `damage`.
    narrow: u16,
    tag: Tag,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
enum Tag {
    #[default]
    Empty,
    Image,
    /// An image whose home a later one of the live ring also has.
    Superseded,
    Transaction,
}

impl Record {
    pub(crate) const fn from_image(image: &ImageRecord) -> Self {
        Self {
            wide: image.home,
            checksum: image.checksum,
            narrow: image.kind as u16,
            tag: if image.superseded {
                Tag::Superseded
            } else {
                Tag::Image
            },
        }
    }

    /// The image in this slot, if it holds one.
    pub const fn image(&self) -> Option<ImageRecord> {
        let superseded = match self.tag {
            Tag::Image => false,
            Tag::Superseded => true,
            Tag::Empty | Tag::Transaction => return None,
        };
        Some(ImageRecord {
            home: self.wide,
            checksum: self.checksum,
            kind: self.narrow.to_le_bytes()[0],
            superseded,
        })
    }

    /// The entry of a descriptor for the image in this slot.
    pub(crate) fn entry(&self) -> Option<Entry> {
        let image = self.image()?;
        Some(Entry {
            home: image.home,
            checksum: image.checksum,
            kind: if image.is_metadata() {
                Kind::Metadata
            } else {
                Kind::Data
            },
        })
    }

    pub(crate) fn supersede(&mut self) {
        if self.tag == Tag::Image {
            self.tag = Tag::Superseded;
        }
    }

    /// `None` when a count or an offset needs more than 16 bits. No ring of
    /// the format has one: it is at most 65,534 blocks long.
    fn from_transaction(t: &TransactionRecord) -> Option<Self> {
        let mut wide = 0;
        for field in [t.first_damage, t.data_count, t.images, t.first_image] {
            wide = wide << 16 | u64::from(u16::try_from(field).ok()?);
        }
        Some(Self {
            wide,
            checksum: t.checksum,
            narrow: u16::try_from(t.damage).ok()?,
            tag: Tag::Transaction,
        })
    }
}

/// The slot of zero-based transaction `ordinal`, counted from the back.
fn transaction_slot(len: usize, ordinal: usize) -> Option<usize> {
    len.checked_sub(1)?.checked_sub(ordinal)
}

/// Keep transaction `ordinal`. The caller charged its slot.
pub(crate) fn put_transaction(
    records: &mut [Record],
    ordinal: usize,
    transaction: &TransactionRecord,
) -> Result<(), ResourceError> {
    let len = records.len();
    let slot = transaction_slot(len, ordinal).and_then(|i| records.get_mut(i));
    match (slot, Record::from_transaction(transaction)) {
        (Some(slot), Some(record)) => {
            *slot = record;
            Ok(())
        }
        _ => Err(ResourceError {
            resource: Resource::Records,
            limit: len as u64,
            needed: ordinal as u64 + 1,
        }),
    }
}

/// Transaction `ordinal` after `tail`, from the same table that recovery or
/// the writer filled. The sequence and the position follow from the tail and
/// the images before it.
pub(crate) fn transaction(
    records: &[Record],
    ordinal: usize,
    tail: &Tail,
    group: &GroupLayout,
) -> Option<TransactionRecord> {
    let record = records.get(transaction_slot(records.len(), ordinal)?)?;
    if record.tag != Tag::Transaction {
        return None;
    }
    let field = |i: u32| usize::from((record.wide >> (16 * i)) as u16);
    let first_image = field(0);
    let q = ordinal as u64;
    let index = group
        .ring_index(tail.next)?
        .checked_add(q)?
        .checked_add(first_image as u64)?;
    Some(TransactionRecord {
        sequence: tail.c.checked_add(q)?.checked_add(1)?,
        position: group.ring_address(index),
        checksum: record.checksum,
        first_image,
        images: field(1),
        data_count: field(2),
        first_damage: field(3),
        damage: record.narrow.into(),
    })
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
/// one tail block at a time and then up to 256 pending `DATA_CHECK` records of 48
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

/// The size of one [`Record`].
pub const RECORD_BYTES: u64 = 16;

/// The size of one [`Damage`].
pub const DAMAGE_BYTES: u64 = 24;

/// The size of [`Buffers`].
pub const FIXED_BYTES: u64 = 24_576;
const _: () = assert!(size_of::<Buffers>() as u64 == FIXED_BYTES);
const _: () = assert!(3 * BLOCK_SIZE == MAX_DATA_CHECK as usize * PENDING_BYTES);
const _: () = assert!(size_of::<Record>() == RECORD_BYTES as usize);
const _: () = assert!(size_of::<Damage>() == DAMAGE_BYTES as usize);

impl Default for Buffers {
    fn default() -> Self {
        // A constant, see `Workspace::new`.
        const {
            Self {
                shared: [[0; BLOCK_SIZE]; 3],
                descriptors: [[0; BLOCK_SIZE]; 2],
                data: [0; BLOCK_SIZE],
            }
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
    /// The table that image and transaction records share.
    Records,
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
    /// The Q8 bounds for a group: `4112 R - 4048 K + 24 D + 24,576` bytes
    /// with `K = ceil(R / 251)` and `D = J - 2`, and `R - K` image pages. No recovery of a ring
    /// that the format allows needs more.
    pub const fn for_group(context: &Context) -> Self {
        let r = context.group.ring_len();
        let k = r.div_ceil(MAX_IMAGES as u64 + 1);
        Self {
            bytes: 4112 * r - 4048 * k + DAMAGE_BYTES * context.group.data_cap() + FIXED_BYTES,
            images: r - k,
        }
    }
}

/// What one group's recovery may need at once, whatever its ring holds. It
/// follows from the ring length alone, so a caller can reserve it before the
/// scan and never has to retry with another mixture.
///
/// These are capacities. [`Usage`] charges the live records at the sizes of
/// the specification, and stays the measure for [`Limits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reservation {
    /// Image pages: `R - K`.
    pub pages: u64,
    /// [`Record`] slots: `R`.
    pub records: u64,
    /// [`Damage`] records: `J - 2`.
    pub damage: u64,
}

impl Reservation {
    pub const fn for_group(context: &Context) -> Self {
        let r = context.group.ring_len();
        Self {
            pages: Limits::for_group(context).images,
            records: r,
            damage: context.group.data_cap(),
        }
    }

    /// The bytes of these capacities and the fixed pages, which is `48 K`
    /// less than [`Limits::bytes`]. An allocator may add its own.
    pub const fn bytes(&self) -> u64 {
        BLOCK_SIZE as u64 * self.pages
            + RECORD_BYTES * self.records
            + DAMAGE_BYTES * self.damage
            + FIXED_BYTES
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
    pub records: &'a mut [Record],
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
            (
                Resource::Records,
                self.records.len() as u64,
                images.saturating_add(transactions),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format2::layout::Layout;

    /// Every field at its limits, against values that the slot did not make.
    #[test]
    fn records_round_trip() {
        assert_eq!(size_of::<Record>(), 16);
        for (home, checksum, superseded) in [
            (0, 0, false),
            (u64::MAX, u32::MAX, true),
            (0x0123_4567_89ab_cdef, 0x8000_0001, false),
        ] {
            let image = ImageRecord {
                home,
                checksum,
                kind: 1,
                superseded,
            };
            let mut record = Record::from_image(&image);
            let seen = record.image().unwrap();
            assert_eq!((seen.home, seen.checksum), (home, checksum));
            assert!(seen.is_metadata());
            assert_eq!(seen.superseded, superseded);
            record.supersede();
            assert!(record.image().unwrap().superseded);
        }
        assert_eq!(Record::default().image(), None);

        // The largest ring, from its last position on.
        let layout = Layout::new(2 + 65_536 + 200, 1, 65_536).unwrap();
        let group = layout.group_by_id(1).unwrap();
        let start = group.ring_start();
        let tail = Tail {
            k: 1,
            c: u64::MAX - 2,
            next: start + 65_531,
            chain: 0,
            flags: 0,
            epoch: 1,
            floor: 0,
        };
        let most = 65_534;
        let mut records = [Record::default(); 4];
        // Distinct values, so that no two fields can be exchanged.
        let cases = [
            (0, 0, 1, 2, 3, 4, u64::MAX - 1, start + 65_531),
            (1, 65_000, 250, 256, most, 255, u64::MAX, start + 65_000),
        ];
        for (q, first_image, images, data_count, first_damage, damage, sequence, position) in cases
        {
            let t = TransactionRecord {
                sequence,
                position,
                checksum: 0xfeed_beef,
                first_image,
                images,
                data_count,
                first_damage,
                damage,
            };
            put_transaction(&mut records, q, &t).unwrap();
            assert_eq!(transaction(&records, q, &tail, &group), Some(t));
            assert_eq!(records[3 - q].image(), None);
        }
        // Not a transaction, past the table, past the last sequence.
        assert_eq!(transaction(&records, 2, &tail, &group), None);
        assert_eq!(transaction(&records, 4, &tail, &group), None);
        let t = transaction(&records, 0, &tail, &group).unwrap();
        put_transaction(&mut records, 2, &t).unwrap();
        assert_eq!(transaction(&records, 2, &tail, &group), None);
        assert!(put_transaction(&mut records, 4, &t).is_err());
        for i in 0..5 {
            let mut wide = t;
            let field = [
                &mut wide.first_image,
                &mut wide.images,
                &mut wide.data_count,
                &mut wide.first_damage,
                &mut wide.damage,
            ];
            *field.into_iter().nth(i).unwrap() = 65_536;
            assert!(put_transaction(&mut records, 0, &wide).is_err());
        }
    }
}

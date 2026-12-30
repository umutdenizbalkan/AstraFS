// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! File mapping items, in `AFS2EXTT` leaves and inline in an inode's data
//! fork, with the data binding and digest (C8).
//!
//! Local checks: block counts, state, flags, reserved bytes, both
//! generations against the leaf generation, payload length, the logical
//! bound and item order. Context checks: physical ranges in the group's
//! dynamic area, `INTEGRITY` for digests, and the owner. Verifying a digest
//! needs the data block, which the caller supplies. Queries across items and
//! leaves are in [`query`](super::query), changes in [`files`](super::files).
//! Deferred: ownership and the bitmap for a whole tree.

use super::{
    bytes::{u8_at, u32_at, u64_at},
    envelope::{self, Context, Envelope, Expect, Magic, finish, reserved},
    error::{Error, Field, Problem, Result, Structure, expect, range},
    slotted,
    xxh64::Xxh64,
};
use crate::Block;

const I: Structure = Structure::MappingItem;
/// `l + n <= 2^51` for every item.
pub const MAX_LOGICAL: u64 = 1 << 51;
/// Blocks per item without digests.
pub const MAX_ITEM_BLOCKS: u32 = 1 << 21;
/// Blocks per written item with `INTEGRITY`.
pub const MAX_DIGEST_BLOCKS: u32 = 64;
/// Payload bytes before the digests.
pub const ITEM_HEADER: usize = 32;
/// Bytes per digest.
pub const DIGEST: usize = 8;
/// Bytes of the key before an inline item's payload.
pub const INLINE_KEY: usize = 8;
/// Items per mapping leaf: the smallest payload is 32 bytes.
pub const EXTENT_CAPACITY: usize = slotted::capacity(ITEM_HEADER);
/// Items in an inode data fork.
pub const INLINE_ITEMS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Written,
    Unwritten,
}

impl State {
    pub const fn byte(self) -> u8 {
        match self {
            Self::Written => 1,
            Self::Unwritten => 2,
        }
    }
}

/// One mapping item without its digests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item {
    /// The key: the first logical block.
    pub logical: u64,
    pub physical: u64,
    pub blocks: u32,
    pub state: State,
    pub allocation_generation: u64,
    pub data_generation: u64,
}

impl Item {
    /// Whether the payload carries one digest per block.
    pub const fn has_digests(&self, integrity: bool) -> bool {
        integrity && matches!(self.state, State::Written)
    }

    /// `32 + 8n` for a written item with `INTEGRITY`, otherwise 32.
    pub const fn payload_len(&self, integrity: bool) -> usize {
        if self.has_digests(integrity) {
            // An unchecked block count may be any u32. No payload that long
            // fits a block.
            DIGEST
                .saturating_mul(self.blocks as usize)
                .saturating_add(ITEM_HEADER)
        } else {
            ITEM_HEADER
        }
    }

    /// The first logical block after the item. For a checked item.
    pub const fn end(&self) -> u64 {
        self.logical + self.blocks as u64
    }

    /// Blocks `[offset, offset + blocks)` of the item, with its generations.
    pub(crate) const fn part(&self, offset: u32, blocks: u32) -> Self {
        Self {
            logical: self.logical + offset as u64,
            physical: self.physical + offset as u64,
            blocks,
            ..*self
        }
    }

    /// The item with `next` appended, if one item may hold both: adjacent
    /// logically and physically, the same state and both generations, and short
    /// enough.
    pub(crate) fn join(&self, next: &Self, integrity: bool) -> Option<Self> {
        let cap = if self.has_digests(integrity) {
            MAX_DIGEST_BLOCKS
        } else {
            MAX_ITEM_BLOCKS
        };
        let blocks = self.blocks.checked_add(next.blocks)?;
        let own = (self.state, self.allocation_generation, self.data_generation);
        let their = (next.state, next.allocation_generation, next.data_generation);
        let follows = self.end() == next.logical
            && self.physical + u64::from(self.blocks) == next.physical
            && own == their;
        (follows && blocks <= cap).then_some(Self { blocks, ..*self })
    }

    /// The payload before the digests.
    pub(crate) fn header(&self) -> [u8; ITEM_HEADER] {
        let mut out = [0; ITEM_HEADER];
        out[..8].copy_from_slice(&self.physical.to_le_bytes());
        out[8..12].copy_from_slice(&self.blocks.to_le_bytes());
        out[12] = self.state.byte();
        out[16..24].copy_from_slice(&self.allocation_generation.to_le_bytes());
        out[24..32].copy_from_slice(&self.data_generation.to_le_bytes());
        out
    }

    /// Write the payload. `digests` must hold one value per block exactly
    /// when the item has digests, and none otherwise. `out` is the payload.
    pub(crate) fn write_payload(
        &self,
        digests: &[u64],
        integrity: bool,
        out: &mut [u8],
    ) -> Result<()> {
        let want = if self.has_digests(integrity) {
            self.blocks as usize
        } else {
            0
        };
        expect(I, Field::Digest, want as u64, digests.len() as u64)?;
        let need = self.payload_len(integrity);
        let Some(out) = out.get_mut(..need) else {
            return Err(Error::new(
                I,
                Field::Item,
                Problem::Capacity {
                    capacity: out.len() as u64,
                    actual: need as u64,
                },
            ));
        };
        out[..ITEM_HEADER].copy_from_slice(&self.header());
        for (j, d) in digests.iter().enumerate() {
            let at = ITEM_HEADER + DIGEST * j;
            out[at..at + DIGEST].copy_from_slice(&d.to_le_bytes());
        }
        Ok(())
    }

    /// Decode and check one payload. `leaf_generation` bounds both
    /// generations. The payload slice must be exactly the item's payload.
    pub(crate) fn read_payload(
        logical: u64,
        payload: &[u8],
        leaf_generation: u64,
        context: &Context,
    ) -> Result<Self> {
        let integrity = context.features.integrity();
        if payload.len() < ITEM_HEADER {
            return Err(Error::new(
                I,
                Field::SlotLength,
                Problem::Range {
                    min: ITEM_HEADER as u64,
                    max: u64::MAX,
                    actual: payload.len() as u64,
                },
            ));
        }
        let physical = u64_at(payload, 0).unwrap_or(0);
        let blocks = u32_at(payload, 8).unwrap_or(0);
        let state = match u8_at(payload, 12).unwrap_or(0) {
            1 => State::Written,
            2 => State::Unwritten,
            other => {
                return Err(Error::new(
                    I,
                    Field::State,
                    Problem::Unknown {
                        value: other.into(),
                    },
                ));
            }
        };
        let cap = if integrity && state == State::Written {
            MAX_DIGEST_BLOCKS
        } else {
            MAX_ITEM_BLOCKS
        };
        range(I, Field::ItemBlocks, 1, cap.into(), blocks.into())?;
        expect(
            I,
            Field::ItemFlags,
            0,
            u8_at(payload, 13).unwrap_or(0).into(),
        )?;
        reserved(I, 14, 16, payload)?;
        let allocation_generation = u64_at(payload, 16).unwrap_or(0);
        let data_generation = u64_at(payload, 24).unwrap_or(0);
        range(
            I,
            Field::AllocationGeneration,
            1,
            leaf_generation,
            allocation_generation,
        )?;
        match state {
            State::Written => range(
                I,
                Field::DataGeneration,
                allocation_generation,
                leaf_generation,
                data_generation,
            )?,
            State::Unwritten => expect(I, Field::DataGeneration, 0, data_generation)?,
        }
        let item = Self {
            logical,
            physical,
            blocks,
            state,
            allocation_generation,
            data_generation,
        };
        expect(
            I,
            Field::SlotLength,
            item.payload_len(integrity) as u64,
            payload.len() as u64,
        )?;
        let group = &context.group;
        range(
            I,
            Field::Physical,
            group.data_start(),
            group.end() - 1,
            physical,
        )?;
        let last = physical.checked_add(blocks.into()).ok_or(Error::new(
            I,
            Field::Physical,
            Problem::Overflow,
        ))?;
        range(
            I,
            Field::Physical,
            group.data_start() + 1,
            group.end(),
            last,
        )?;
        let end = logical.checked_add(blocks.into()).ok_or(Error::new(
            I,
            Field::Key,
            Problem::Overflow,
        ))?;
        range(I, Field::Key, 1, MAX_LOGICAL, end)?;
        Ok(item)
    }
}

/// An item with its payload, located in its block.
#[derive(Debug, Clone, Copy)]
pub struct ItemRef<'a> {
    item: Item,
    payload: &'a [u8],
    payload_offset: usize,
}

impl ItemRef<'_> {
    /// The checked item.
    pub const fn item(&self) -> &Item {
        &self.item
    }

    /// Offset of the payload in the block. Digest offsets are relative to it.
    pub const fn payload_offset(&self) -> usize {
        self.payload_offset
    }

    /// Digest `j` (C8), stored at payload `[32 + 8j, 40 + 8j)`.
    pub fn digest(&self, j: u32) -> Option<u64> {
        if j >= self.item.blocks {
            return None;
        }
        u64_at(self.payload, ITEM_HEADER + DIGEST * j as usize)
    }

    /// The block offset of digest `j`, if the item has digests.
    pub fn digest_offset(&self, j: u32) -> Option<usize> {
        self.digest(j)?;
        Some(self.payload_offset + ITEM_HEADER + DIGEST * j as usize)
    }

    pub fn payload(&self) -> &[u8] {
        self.payload
    }
}

/// The 64-byte binding of one data block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    pub volume_id: [u8; 16],
    pub group: u32,
    pub inode: u64,
    pub inode_generation: u64,
    pub logical: u64,
    pub physical: u64,
    pub allocation_generation: u64,
}

impl Binding {
    pub fn bytes(&self) -> [u8; 64] {
        let mut out = [0; 64];
        out[..16].copy_from_slice(&self.volume_id);
        out[16..20].copy_from_slice(&self.group.to_le_bytes());
        out[20..24].copy_from_slice(b"AFSD");
        out[24..32].copy_from_slice(&self.inode.to_le_bytes());
        out[32..40].copy_from_slice(&self.inode_generation.to_le_bytes());
        out[40..48].copy_from_slice(&self.logical.to_le_bytes());
        out[48..56].copy_from_slice(&self.physical.to_le_bytes());
        out[56..64].copy_from_slice(&self.allocation_generation.to_le_bytes());
        out
    }

    /// C8: `XXH64(binding || block)`, seed 0, one 4,160-byte message.
    pub fn digest(&self, block: &Block) -> u64 {
        let mut state = Xxh64::new(0);
        state.update(&self.bytes());
        state.update(block);
        state.finish()
    }

    /// The binding of block `j` of an item owned by `inode`. `None` when `j`
    /// lies past the item or an address overflows, which an unchecked item
    /// can cause. It does not validate the item.
    pub fn for_item(
        context: &Context,
        inode: u64,
        inode_generation: u64,
        item: &Item,
        j: u32,
    ) -> Option<Self> {
        if j >= item.blocks {
            return None;
        }
        Some(Self {
            volume_id: context.volume_id,
            group: context.group.id(),
            inode,
            inode_generation,
            logical: item.logical.checked_add(j.into())?,
            physical: item.physical.checked_add(j.into())?,
            allocation_generation: item.allocation_generation,
        })
    }
}

/// Verify `data` against digest `j` of `item`, computing the binding the
/// reader expects now. The caller supplies the inode and its generation:
/// the leaf's owner fields, or the record that holds the inline item.
pub fn verify_digest(
    item: &ItemRef<'_>,
    j: u32,
    inode: u64,
    inode_generation: u64,
    context: &Context,
    data: &Block,
) -> Result<()> {
    const D: Structure = Structure::DataDigest;
    let stored = item.digest(j).ok_or(Error::new(
        D,
        Field::Digest,
        Problem::Range {
            min: 0,
            max: u64::from(item.item.blocks).saturating_sub(1),
            actual: j.into(),
        },
    ))?;
    let binding = Binding::for_item(context, inode, inode_generation, &item.item, j)
        .ok_or(Error::new(D, Field::Digest, Problem::Overflow))?;
    let computed = binding.digest(data);
    if stored == computed {
        Ok(())
    } else {
        Err(
            Error::new(D, Field::Digest, Problem::Recomputed { stored, computed })
                .at(binding.physical),
        )
    }
}

fn order(
    previous_end: Option<u64>,
    item: &Item,
    index: usize,
    structure: Structure,
) -> Result<u64> {
    if let Some(previous_end) = previous_end
        && item.logical < previous_end
    {
        return Err(Error::new(
            structure,
            Field::Key,
            Problem::Overlap {
                previous_end,
                start: item.logical,
            },
        )
        .item(index));
    }
    // read_payload has bounded logical + blocks by 2^51.
    Ok(item.logical + u64::from(item.blocks))
}

/// A checked `AFS2EXTT` leaf.
#[derive(Debug, Clone, Copy)]
pub struct ExtentLeaf<'a> {
    block: &'a Block,
    envelope: Envelope,
}

/// An item to encode with its digests.
#[derive(Debug, Clone, Copy)]
pub struct ItemSpec<'a> {
    pub item: Item,
    pub digests: &'a [u64],
}

impl<'a> ExtentLeaf<'a> {
    pub fn encode(
        envelope: &Envelope,
        items: &[ItemSpec<'_>],
        expected: &Expect,
        context: &Context,
        out: &mut Block,
    ) -> Result<()> {
        const S: Structure = Structure::SlottedLeaf;
        out.fill(0);
        if items.len() > EXTENT_CAPACITY {
            return Err(Error::new(
                S,
                Field::Count,
                Problem::Capacity {
                    capacity: EXTENT_CAPACITY as u64,
                    actual: items.len() as u64,
                },
            )
            .at(envelope.address));
        }
        let integrity = context.features.integrity();
        let mut header = *envelope;
        header.count = items.len() as u16;
        header.write(out);
        slotted::write(
            out,
            S,
            ITEM_HEADER,
            items
                .iter()
                .map(|s| (s.item.logical, s.item.payload_len(integrity))),
            |i, at, out| {
                let spec = &items[i];
                let len = spec.item.payload_len(integrity);
                spec.item
                    .write_payload(spec.digests, integrity, &mut out[at..at + len])
                    .map_err(|e| e.item(i))
            },
        )
        .map_err(|e| e.at_opt(Some(envelope.address)))?;
        finish(out, |block| {
            ExtentLeaf::decode(block, expected, context).map(|_| ())
        })
    }

    pub fn decode(block: &'a Block, expected: &Expect, context: &Context) -> Result<Self> {
        let envelope = envelope::check(block, expected, context)?;
        Self::check_body(block, &envelope, context)
    }

    pub(crate) fn check_body(
        block: &'a Block,
        envelope: &Envelope,
        context: &Context,
    ) -> Result<Self> {
        let at = |e: Error| e.at_opt(Some(envelope.address));
        envelope::typed(envelope, Magic::Extent).map_err(at)?;
        let count = usize::from(envelope.count);
        expect(
            Structure::SlottedLeaf,
            Field::Level,
            0,
            envelope.level.into(),
        )
        .map_err(at)?;
        slotted::check(block, Structure::SlottedLeaf, count, ITEM_HEADER).map_err(at)?;
        let mut end = None;
        for i in 0..count {
            let s = slotted::slot(block, i);
            let payload = &block[s.offset..s.offset + s.length];
            let item = Item::read_payload(s.key, payload, envelope.generation, context)
                .map_err(|e| at(e.item(i)))?;
            end = Some(order(end, &item, i, I).map_err(at)?);
        }
        Ok(Self {
            block,
            envelope: *envelope,
        })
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

    /// Item `index`. The leaf passed its checks, so decoding cannot fail.
    pub fn item(&self, index: usize, context: &Context) -> Option<ItemRef<'a>> {
        if index >= self.len() {
            return None;
        }
        let s = slotted::slot(self.block, index);
        let payload = self.block.get(s.offset..s.offset + s.length)?;
        let item = Item::read_payload(s.key, payload, self.envelope.generation, context).ok()?;
        Some(ItemRef {
            item,
            payload,
            payload_offset: s.offset,
        })
    }
}

/// Inline items in a data fork: each an 8-byte key, then its payload.
#[derive(Debug, Clone, Copy)]
pub struct InlineItems<'a> {
    fork: &'a [u8],
    /// The block offset of the fork, for digest offsets.
    base: usize,
    count: usize,
    leaf_generation: u64,
}

impl<'a> InlineItems<'a> {
    /// Pack one or two items into `fork` and return the bytes used. This only
    /// lays out bytes. It checks the item count, the number of digests per
    /// item and that the items fit, and leaves `fork` zero on an error. It
    /// has no leaf generation, group or features, so it accepts items that
    /// the format forbids, such as a zero length or overlapping keys. The
    /// caller must encode the record with [`InodeLeaf::encode`], whose
    /// decoder applies every item rule.
    ///
    /// [`InodeLeaf::encode`]: super::inode::InodeLeaf::encode
    pub fn pack(items: &[ItemSpec<'_>], integrity: bool, fork: &mut [u8]) -> Result<usize> {
        fork.fill(0);
        let result = Self::write(items, integrity, fork);
        if result.is_err() {
            fork.fill(0);
        }
        result
    }

    fn write(items: &[ItemSpec<'_>], integrity: bool, fork: &mut [u8]) -> Result<usize> {
        const F: Structure = Structure::DataFork;
        range(F, Field::Count, 1, INLINE_ITEMS as u64, items.len() as u64)?;
        let mut used = 0;
        for (i, spec) in items.iter().enumerate() {
            let len = spec.item.payload_len(integrity);
            let end = (used + INLINE_KEY).saturating_add(len);
            if end > fork.len() {
                return Err(Error::new(
                    F,
                    Field::DataForkBytes,
                    Problem::Capacity {
                        capacity: fork.len() as u64,
                        actual: end as u64,
                    },
                )
                .item(i));
            }
            fork[used..used + INLINE_KEY].copy_from_slice(&spec.item.logical.to_le_bytes());
            spec.item
                .write_payload(spec.digests, integrity, &mut fork[used + INLINE_KEY..end])
                .map_err(|e| e.item(i))?;
            used = end;
        }
        Ok(used)
    }

    /// Parse and check the items in `fork[..used]`. `base` is the fork's
    /// offset in its block.
    pub(crate) fn parse(
        fork: &'a [u8],
        used: usize,
        base: usize,
        leaf_generation: u64,
        context: &Context,
    ) -> Result<Self> {
        const F: Structure = Structure::DataFork;
        let integrity = context.features.integrity();
        let mut at = 0;
        let mut count = 0;
        let mut end = None;
        while at < used {
            if count == INLINE_ITEMS {
                return Err(Error::new(
                    F,
                    Field::DataForkBytes,
                    Problem::Capacity {
                        capacity: at as u64,
                        actual: used as u64,
                    },
                ));
            }
            let item = Self::read(fork, used, at, leaf_generation, context, integrity)
                .map_err(|e| e.item(count))?;
            end = Some(order(end, &item, count, I)?);
            at += INLINE_KEY + item.payload_len(integrity);
            count += 1;
        }
        if count == 0 {
            return Err(Error::new(F, Field::DataForkBytes, Problem::Zero));
        }
        Ok(Self {
            fork,
            base,
            count,
            leaf_generation,
        })
    }

    fn read(
        fork: &[u8],
        used: usize,
        at: usize,
        leaf_generation: u64,
        context: &Context,
        integrity: bool,
    ) -> Result<Item> {
        const F: Structure = Structure::DataFork;
        let truncated = || {
            Error::new(
                F,
                Field::DataForkBytes,
                Problem::Range {
                    min: (at + INLINE_KEY + ITEM_HEADER) as u64,
                    max: fork.len() as u64,
                    actual: used as u64,
                },
            )
        };
        let header_end = at + INLINE_KEY + ITEM_HEADER;
        if header_end > used {
            return Err(truncated());
        }
        let logical = u64_at(fork, at).unwrap_or(0);
        let payload_start = at + INLINE_KEY;
        // Read the header fields first to learn the payload length.
        let blocks = u32_at(fork, payload_start + 8).unwrap_or(0);
        let written = u8_at(fork, payload_start + 12) == Some(1);
        let len = if integrity && written {
            ITEM_HEADER + DIGEST * (blocks.min(MAX_DIGEST_BLOCKS) as usize)
        } else {
            ITEM_HEADER
        };
        let payload_end = (payload_start + len).min(used);
        let payload = fork.get(payload_start..payload_end).ok_or_else(truncated)?;
        Item::read_payload(logical, payload, leaf_generation, context)
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The item, if there is just one.
    pub(crate) fn only(&self, context: &Context) -> Option<Item> {
        let integrity = context.features.integrity();
        let (fork, generation) = (self.fork, self.leaf_generation);
        let item = || Self::read(fork, fork.len(), 0, generation, context, integrity).ok();
        (self.count == 1).then(item)?
    }

    pub fn item(&self, index: usize, context: &Context) -> Option<ItemRef<'a>> {
        let integrity = context.features.integrity();
        let mut at = 0;
        for i in 0..self.count {
            let used = self.fork.len();
            let item = Self::read(
                self.fork,
                used,
                at,
                self.leaf_generation,
                context,
                integrity,
            )
            .ok()?;
            let len = item.payload_len(integrity);
            if i == index {
                let start = at + INLINE_KEY;
                return Some(ItemRef {
                    item,
                    payload: self.fork.get(start..start + len)?,
                    payload_offset: self.base + start,
                });
            }
            at += INLINE_KEY + len;
        }
        None
    }
}

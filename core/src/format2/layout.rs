// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Volume and group layout derived from the block count `B`, the group
//! count `N` and the journal size `J`. Every boundary is recomputed with
//! checked arithmetic. Decoders compare stored rows with these values.

use super::error::{Error, Field, Problem, Result, Structure, range};

/// Group block bits per bitmap block: 4,028 body bytes.
pub const BITS_PER_BITMAP_BLOCK: u64 = 32_224;
/// Four-byte summary entries per summary block.
pub const SUMMARY_ENTRIES_PER_BLOCK: u64 = 1_007;
/// `B * 4096` must fit in a `u64`.
pub const MAX_VOLUME_BLOCKS: u64 = u64::MAX / 4096;
pub const MAX_GROUPS: u32 = 64;
pub const MIN_JOURNAL_BLOCKS: u32 = 512;
pub const MAX_JOURNAL_BLOCKS: u32 = 65_536;
/// `J * N` limit, the replay bound per volume.
pub const MAX_VOLUME_JOURNAL_BLOCKS: u64 = 65_536;
/// Blocks a group's dynamic area must hold at least.
pub const MIN_DYNAMIC_BLOCKS: u64 = 64;
/// The first group starts after the two header copies.
pub const FIRST_GROUP_BLOCK: u64 = 2;

const S: Structure = Structure::Layout;

/// `M = ceil(G / 32,224)`.
pub const fn bitmap_blocks(group_size: u64) -> u64 {
    group_size.div_ceil(BITS_PER_BITMAP_BLOCK)
}

/// `S = ceil(M / 1,007)`.
pub const fn summary_blocks(bitmap_blocks: u64) -> u64 {
    bitmap_blocks.div_ceil(SUMMARY_ENTRIES_PER_BLOCK)
}

/// The bitmap blocks that summary block `index` covers in a group of `m`
/// bitmap blocks: `min(1,007, m - 1,007 * index)`. `None` past the last
/// summary block.
pub const fn summary_count(m: u64, index: u64) -> Option<u16> {
    if index >= summary_blocks(m) {
        return None;
    }
    // In range, so `1,007 * index < m`.
    let left = m - SUMMARY_ENTRIES_PER_BLOCK * index;
    if left < SUMMARY_ENTRIES_PER_BLOCK {
        Some(left as u16)
    } else {
        Some(SUMMARY_ENTRIES_PER_BLOCK as u16)
    }
}

/// The blocks a group of `size` blocks needs: `1 + J + M + S + 64`.
pub const fn required_group_size(size: u64, journal: u32) -> u64 {
    let m = bitmap_blocks(size);
    // Every term is small: J <= 65,536, M <= 2^52 / 32,224.
    1 + journal as u64 + m + summary_blocks(m) + MIN_DYNAMIC_BLOCKS
}

/// The smallest group size that meets its own requirement for journal `J`.
pub const fn minimum_group_size(journal: u32) -> u64 {
    let mut size = 1 + journal as u64 + 1 + 1 + MIN_DYNAMIC_BLOCKS;
    loop {
        let need = required_group_size(size, journal);
        if size >= need {
            return size;
        }
        size = need;
    }
}

/// A validated volume layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    blocks: u64,
    groups: u32,
    journal: u32,
}

impl Layout {
    /// Validate `B`, `N` and `J` in this order: group count, journal size,
    /// `J * N`, block count, then every group's minimum size.
    pub fn new(blocks: u64, groups: u32, journal: u32) -> Result<Self> {
        range(S, Field::GroupCount, 1, MAX_GROUPS.into(), groups.into())?;
        range(
            S,
            Field::JournalBlocks,
            MIN_JOURNAL_BLOCKS.into(),
            MAX_JOURNAL_BLOCKS.into(),
            journal.into(),
        )?;
        if u64::from(journal) * u64::from(groups) > MAX_VOLUME_JOURNAL_BLOCKS {
            return Err(Error::new(
                S,
                Field::JournalBlocks,
                Problem::JournalLimit { journal, groups },
            ));
        }
        let floor = minimum_group_size(journal)
            .checked_mul(groups.into())
            .and_then(|n| n.checked_add(FIRST_GROUP_BLOCK))
            .ok_or(Error::new(S, Field::BlockCount, Problem::Overflow))?;
        range(S, Field::BlockCount, floor, MAX_VOLUME_BLOCKS, blocks)?;
        let layout = Self {
            blocks,
            groups,
            journal,
        };
        // Uneven groups differ by one block. Check both sizes against their
        // own requirement, which grows with the bitmap and summary.
        for index in [0, groups - 1] {
            let group =
                layout
                    .group(index)
                    .ok_or(Error::new(S, Field::GroupCount, Problem::Overflow))?;
            let need = required_group_size(group.size(), journal);
            if group.size() < need {
                return Err(Error::new(
                    S,
                    Field::GroupSize,
                    Problem::Range {
                        min: need,
                        max: MAX_VOLUME_BLOCKS,
                        actual: group.size(),
                    },
                )
                .item(index as usize));
            }
        }
        Ok(layout)
    }

    pub const fn blocks(&self) -> u64 {
        self.blocks
    }

    pub const fn groups(&self) -> u32 {
        self.groups
    }

    pub const fn journal(&self) -> u32 {
        self.journal
    }

    /// `boundary(i) = 2 + i * floor((B - 2) / N) + min(i, (B - 2) mod N)`.
    pub fn boundary(&self, index: u32) -> Option<u64> {
        if index > self.groups {
            return None;
        }
        let span = self.blocks.checked_sub(FIRST_GROUP_BLOCK)?;
        let n = u64::from(self.groups);
        let i = u64::from(index);
        FIRST_GROUP_BLOCK
            .checked_add(i.checked_mul(span / n)?)?
            .checked_add(i.min(span % n))
    }

    /// The group at zero-based `index`, with ID `index + 1`.
    pub fn group(&self, index: u32) -> Option<GroupLayout> {
        if index >= self.groups {
            return None;
        }
        let start = self.boundary(index)?;
        let end = self.boundary(index + 1)?;
        let size = end.checked_sub(start)?;
        let bitmap_start = start.checked_add(1)?.checked_add(self.journal.into())?;
        let m = bitmap_blocks(size);
        let summary_start = bitmap_start.checked_add(m)?;
        let data_start = summary_start.checked_add(summary_blocks(m))?;
        Some(GroupLayout {
            id: index + 1,
            start,
            end,
            journal: self.journal,
            bitmap_start,
            summary_start,
            data_start,
        })
    }

    /// The group with this one-based ID.
    pub fn group_by_id(&self, id: u32) -> Option<GroupLayout> {
        self.group(id.checked_sub(1)?)
    }

    /// The group whose range contains `address`.
    pub fn group_of(&self, address: u64) -> Option<GroupLayout> {
        (0..self.groups)
            .filter_map(|i| self.group(i))
            .find(|g| g.contains(address))
    }
}

/// One group's fixed regions, built only from a validated [`Layout`].
/// Addresses are absolute device blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupLayout {
    id: u32,
    start: u64,
    end: u64,
    journal: u32,
    bitmap_start: u64,
    summary_start: u64,
    data_start: u64,
}

/// Blocks of the journal region that hold tail records and not the ring.
pub const TAIL_BLOCKS: u32 = 4;

/// One of the four tail record blocks. Each publication goes to a slot and to
/// its mirror at the other end of the ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailSlot {
    /// Block `s + 1`, even publication counts.
    A,
    /// Block `s + 2`, odd publication counts.
    B,
    /// Block `s + J - 1`, the copy of A.
    MirrorA,
    /// Block `s + J`, the copy of B.
    MirrorB,
}

impl TailSlot {
    /// Every tail block in address order.
    pub const ALL: [Self; TAIL_BLOCKS as usize] = [Self::A, Self::B, Self::MirrorA, Self::MirrorB];

    /// A or B: the parity that this block holds.
    pub const fn primary(self) -> Self {
        match self {
            Self::A | Self::MirrorA => Self::A,
            Self::B | Self::MirrorB => Self::B,
        }
    }

    /// Both blocks of this parity, the primary first.
    pub const fn copies(self) -> [Self; 2] {
        match self.primary() {
            Self::B => [Self::B, Self::MirrorB],
            _ => [Self::A, Self::MirrorA],
        }
    }

    /// The primary slot that holds publication count `k`.
    pub const fn for_count(k: u64) -> Self {
        if k.is_multiple_of(2) {
            Self::A
        } else {
            Self::B
        }
    }
}

impl GroupLayout {
    /// The one-based group ID.
    pub const fn id(&self) -> u32 {
        self.id
    }

    /// The anchor address `s`.
    pub const fn start(&self) -> u64 {
        self.start
    }

    /// The first block after the group, `e`.
    pub const fn end(&self) -> u64 {
        self.end
    }

    pub const fn journal(&self) -> u32 {
        self.journal
    }

    pub const fn bitmap_start(&self) -> u64 {
        self.bitmap_start
    }

    pub const fn summary_start(&self) -> u64 {
        self.summary_start
    }

    pub const fn data_start(&self) -> u64 {
        self.data_start
    }

    pub const fn size(&self) -> u64 {
        self.end - self.start
    }

    pub const fn bitmap_blocks(&self) -> u64 {
        self.summary_start - self.bitmap_start
    }

    pub const fn summary_blocks(&self) -> u64 {
        self.data_start - self.summary_start
    }

    pub const fn contains(&self, address: u64) -> bool {
        self.start <= address && address < self.end
    }

    /// Tree, attribute and file data blocks.
    pub const fn is_dynamic(&self, address: u64) -> bool {
        self.data_start <= address && address < self.end
    }

    pub const fn tail_address(&self, slot: TailSlot) -> u64 {
        match slot {
            TailSlot::A => self.start + 1,
            TailSlot::B => self.start + 2,
            TailSlot::MirrorA => self.start + self.journal as u64 - 1,
            TailSlot::MirrorB => self.start + self.journal as u64,
        }
    }

    /// Whether `address` holds a tail record.
    pub const fn is_tail(&self, address: u64) -> bool {
        self.start < address && address < self.bitmap_start && self.ring_index(address).is_none()
    }

    /// `R = J - 4` ring positions, between the two pairs of tail blocks.
    pub const fn ring_len(&self) -> u64 {
        (self.journal - TAIL_BLOCKS) as u64
    }

    /// `J - 2`: the most external data blocks that the transactions after the
    /// tail may ask replay to verify.
    pub const fn data_cap(&self) -> u64 {
        self.journal as u64 - 2
    }

    pub const fn ring_start(&self) -> u64 {
        self.start + 3
    }

    /// The ring index `r = address - (s + 3)` of a ring block.
    pub const fn ring_index(&self, address: u64) -> Option<u64> {
        if address >= self.ring_start() && address - self.ring_start() < self.ring_len() {
            Some(address - self.ring_start())
        } else {
            None
        }
    }

    /// The block at ring index `index mod R`.
    pub const fn ring_address(&self, index: u64) -> u64 {
        self.ring_start() + index % self.ring_len()
    }

    /// Image `i` of the descriptor at `descriptor`: index `(r + 1 + i) mod R`.
    pub fn image_address(&self, descriptor: u64, image: u64) -> Option<u64> {
        let r = self.ring_index(descriptor)?;
        Some(self.ring_address(r.checked_add(1)?.checked_add(image)?))
    }

    /// The descriptor after one with `images` images: `(r + 1 + n) mod R`.
    pub fn next_descriptor(&self, descriptor: u64, images: u64) -> Option<u64> {
        self.image_address(descriptor, images)
    }

    /// Bitmap block index `k` of a bitmap address.
    pub const fn bitmap_index(&self, address: u64) -> Option<u64> {
        if self.bitmap_start <= address && address < self.summary_start {
            Some(address - self.bitmap_start)
        } else {
            None
        }
    }

    /// Summary block index of a summary address.
    pub const fn summary_index(&self, address: u64) -> Option<u64> {
        if self.summary_start <= address && address < self.data_start {
            Some(address - self.summary_start)
        } else {
            None
        }
    }

    /// How far an install floor may lie above the checkpoint sequence:
    /// `floor(R / 2)`, since a transaction takes two ring blocks.
    pub const fn floor_span(&self) -> u64 {
        self.ring_len() / 2
    }
}

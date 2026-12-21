// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Allocation bitmap blocks (`AFS2BMAP`) and free summary blocks
//! (`AFS2SUMM`).
//!
//! Bit `i` of bitmap block `k` covers group block `k * 32,224 + i`, as bit
//! `i mod 8` of byte `64 + floor(i / 8)`. A set bit means allocated. Context
//! checks: the bits of the anchor, journal, bitmap and summary are set, and
//! bits past the group end are set. A summary is compared with a bitmap
//! block only when the caller supplies it ([`Summary::compare`]). Rebuilding
//! summaries and checking ownership against the trees are deferred.
//!
//! **Provisional, needs an owner decision:** the format does not state the
//! envelope count of a summary block. This codec requires the number of
//! entries the block describes, `min(1,007, M - 1,007 j)` for summary block
//! `j` (`doc/format2-codecs.md`, open question S1).

use super::{
    bytes::u16_at,
    envelope::{
        self, BODY, CHECKSUM, Context, ENVELOPE, Envelope, Expect, Generation, Magic, finish,
        reserved,
    },
    error::{Error, Field, Problem, Result, Structure, expect, range},
    layout::{BITS_PER_BITMAP_BLOCK, SUMMARY_ENTRIES_PER_BLOCK},
};
use crate::Block;

const BM: Structure = Structure::Bitmap;
const SM: Structure = Structure::Summary;

fn bit(block: &Block, i: u64) -> bool {
    let byte = block[ENVELOPE + (i / 8) as usize];
    byte >> (i % 8) & 1 == 1
}

/// Free blocks and the longest free run of one bitmap block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SummaryEntry {
    pub free: u16,
    pub longest: u16,
}

/// A checked bitmap block.
#[derive(Debug, Clone, Copy)]
pub struct Bitmap<'a> {
    block: &'a Block,
    pub envelope: Envelope,
    /// The bitmap block index `k`.
    pub index: u64,
}

fn envelope_for(
    magic: Magic,
    address: u64,
    count: u16,
    generation: u64,
    context: &Context,
) -> Envelope {
    Envelope {
        magic,
        address,
        volume_id: context.volume_id,
        group: context.group.id(),
        level: 0,
        count,
        owner: 0,
        generation,
        owner_generation: 0,
    }
}

impl<'a> Bitmap<'a> {
    /// Encode bitmap block `index` with the body `bits`.
    pub fn encode(
        index: u64,
        bits: &[u8; BODY],
        generation: u64,
        context: &Context,
        out: &mut Block,
    ) -> Result<()> {
        out.fill(0);
        let address = Self::address(index, context)?;
        envelope_for(Magic::Bitmap, address, 0, generation, context).write(out);
        out[ENVELOPE..CHECKSUM].copy_from_slice(bits);
        finish(out, |block| {
            Bitmap::decode(block, address, Generation::Exactly(generation), context).map(|_| ())
        })
    }

    fn address(index: u64, context: &Context) -> Result<u64> {
        let group = &context.group;
        range(BM, Field::Address, 0, group.bitmap_blocks() - 1, index)?;
        Ok(group.bitmap_start() + index)
    }

    pub fn decode(
        block: &'a Block,
        address: u64,
        generation: Generation,
        context: &Context,
    ) -> Result<Self> {
        let envelope = envelope::check(
            block,
            &Expect::group(Magic::Bitmap, address, generation),
            context,
        )?;
        Self::check_body(block, &envelope, context)
    }

    /// Context check of the body: fixed regions and bits past the group
    /// end are set.
    pub fn check_body(block: &'a Block, envelope: &Envelope, context: &Context) -> Result<Self> {
        let group = &context.group;
        let index = group.bitmap_index(envelope.address).ok_or(
            Error::new(
                BM,
                Field::Address,
                Problem::Range {
                    min: group.bitmap_start(),
                    max: group.summary_start() - 1,
                    actual: envelope.address,
                },
            )
            .at(envelope.address),
        )?;
        let first = index * BITS_PER_BITMAP_BLOCK;
        let fixed = group.data_start() - group.start();
        let size = group.size();
        for i in 0..BITS_PER_BITMAP_BLOCK {
            let block_index = first + i;
            if (block_index < fixed || block_index >= size) && !bit(block, i) {
                return Err(Error::new(
                    BM,
                    Field::Bits,
                    Problem::Expected {
                        expected: 1,
                        actual: 0,
                    },
                )
                .item(i as usize)
                .at(envelope.address));
            }
        }
        Ok(Self {
            block,
            envelope: *envelope,
            index,
        })
    }

    /// Whether bit `i` of this block is set.
    pub fn is_set(&self, i: u64) -> Option<bool> {
        (i < BITS_PER_BITMAP_BLOCK).then(|| bit(self.block, i))
    }

    /// Recompute the summary entry of this bitmap block.
    pub fn summary(&self) -> SummaryEntry {
        let (mut free, mut run, mut longest) = (0u16, 0u16, 0u16);
        for i in 0..BITS_PER_BITMAP_BLOCK {
            if bit(self.block, i) {
                run = 0;
            } else {
                free += 1;
                run += 1;
                longest = longest.max(run);
            }
        }
        SummaryEntry { free, longest }
    }
}

/// A checked summary block.
#[derive(Debug, Clone, Copy)]
pub struct Summary<'a> {
    block: &'a Block,
    pub envelope: Envelope,
    /// The summary block index `j`. Entry `i` describes bitmap block
    /// `1,007 j + i`.
    pub index: u64,
}

fn entry(block: &Block, i: usize) -> SummaryEntry {
    let at = ENVELOPE + 4 * i;
    SummaryEntry {
        free: u16_at(block, at).unwrap_or(0),
        longest: u16_at(block, at + 2).unwrap_or(0),
    }
}

/// The entries summary block `j` describes.
fn entries(context: &Context, index: u64) -> u64 {
    let m = context.group.bitmap_blocks();
    (m - index * SUMMARY_ENTRIES_PER_BLOCK).min(SUMMARY_ENTRIES_PER_BLOCK)
}

impl<'a> Summary<'a> {
    pub fn encode(
        index: u64,
        values: &[SummaryEntry],
        generation: u64,
        context: &Context,
        out: &mut Block,
    ) -> Result<()> {
        out.fill(0);
        let group = &context.group;
        range(SM, Field::Address, 0, group.summary_blocks() - 1, index)?;
        let address = group.summary_start() + index;
        expect(
            SM,
            Field::Count,
            entries(context, index),
            values.len() as u64,
        )
        .map_err(|e| e.at(address))?;
        envelope_for(
            Magic::Summary,
            address,
            values.len() as u16,
            generation,
            context,
        )
        .write(out);
        for (i, e) in values.iter().enumerate() {
            let at = ENVELOPE + 4 * i;
            out[at..at + 2].copy_from_slice(&e.free.to_le_bytes());
            out[at + 2..at + 4].copy_from_slice(&e.longest.to_le_bytes());
        }
        finish(out, |block| {
            Summary::decode(block, address, Generation::Exactly(generation), context).map(|_| ())
        })
    }

    pub fn decode(
        block: &'a Block,
        address: u64,
        generation: Generation,
        context: &Context,
    ) -> Result<Self> {
        let envelope = envelope::check(
            block,
            &Expect::group(Magic::Summary, address, generation),
            context,
        )?;
        Self::check_body(block, &envelope, context)
    }

    pub fn check_body(block: &'a Block, envelope: &Envelope, context: &Context) -> Result<Self> {
        let at = |e: Error| e.at_opt(Some(envelope.address));
        let group = &context.group;
        let index = group.summary_index(envelope.address).ok_or(at(Error::new(
            SM,
            Field::Address,
            Problem::Range {
                min: group.summary_start(),
                max: group.data_start() - 1,
                actual: envelope.address,
            },
        )))?;
        let count = entries(context, index);
        expect(SM, Field::Count, count, envelope.count.into()).map_err(at)?;
        for i in 0..count as usize {
            let e = entry(block, i);
            range(
                SM,
                Field::FreeBlocks,
                0,
                BITS_PER_BITMAP_BLOCK,
                e.free.into(),
            )
            .map_err(|x| at(x.item(i)))?;
            range(SM, Field::LongestRun, 0, e.free.into(), e.longest.into())
                .map_err(|x| at(x.item(i)))?;
        }
        reserved(SM, ENVELOPE + 4 * count as usize, CHECKSUM, block).map_err(at)?;
        Ok(Self {
            block,
            envelope: *envelope,
            index,
        })
    }

    pub fn entry(&self, i: usize) -> Option<SummaryEntry> {
        (i < usize::from(self.envelope.count)).then(|| entry(self.block, i))
    }

    /// Compare the entry for `bitmap` with the value recomputed from it. A
    /// difference means the summary must be rebuilt, which is later work.
    pub fn compare(&self, bitmap: &Bitmap<'_>) -> Result<()> {
        let first = self.index * SUMMARY_ENTRIES_PER_BLOCK;
        let offset = bitmap
            .index
            .checked_sub(first)
            .filter(|&o| o < u64::from(self.envelope.count));
        let i = offset.ok_or(
            Error::new(
                SM,
                Field::Item,
                Problem::Range {
                    min: first,
                    max: first + u64::from(self.envelope.count) - 1,
                    actual: bitmap.index,
                },
            )
            .at(self.envelope.address),
        )? as usize;
        let stored = entry(self.block, i);
        let computed = bitmap.summary();
        let pack = |e: SummaryEntry| u64::from(e.free) << 16 | u64::from(e.longest);
        if stored == computed {
            Ok(())
        } else {
            let field = if stored.free == computed.free {
                Field::LongestRun
            } else {
                Field::FreeBlocks
            };
            Err(Error::new(
                SM,
                field,
                Problem::Recomputed {
                    stored: pack(stored),
                    computed: pack(computed),
                },
            )
            .item(i)
            .at(self.envelope.address))
        }
    }
}

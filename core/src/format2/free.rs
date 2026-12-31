// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Allocation bitmap blocks (`AFS2BMAP`) and free summary blocks
//! (`AFS2SUMM`).
//!
//! Bit `i` of bitmap block `k` covers group block `k * 32,224 + i`, as bit
//! `i mod 8` of byte `64 + floor(i / 8)`. A set bit means allocated. Context
//! checks: the bits of the anchor, journal, bitmap and summary are set, and
//! bits past the group end are set. A summary is compared with a bitmap
//! block only when the caller supplies it ([`Summary::compare`]). The
//! checkpoint and recovery rewrite the entries of installed bitmap blocks.
//! Checking ownership against the trees is deferred to FSCK (META2c.5).
//!
//! **S1:** the envelope count of summary block `j` is
//! the exact number of bitmap blocks it covers, `min(1,007, M - 1,007 j)`,
//! derived from the geometry. Every byte after those entries is zero. A
//! bitmap block's count stays 0 (`doc/format2-codecs.md`).

use super::{
    bytes::u16_at,
    envelope::{
        self, BODY, CHECKSUM, Context, ENVELOPE, Envelope, Expect, Generation, Magic, finish,
        reserved,
    },
    error::{Error, Field, Problem, Result, Structure, expect, range},
    layout::{BITS_PER_BITMAP_BLOCK, SUMMARY_ENTRIES_PER_BLOCK, summary_count},
};
use crate::Block;

const BM: Structure = Structure::Bitmap;
const SM: Structure = Structure::Summary;

fn bit(block: &Block, i: u64) -> bool {
    let byte = block[ENVELOPE + (i / 8) as usize];
    byte >> (i % 8) & 1 == 1
}

/// Whole 64-bit words of a body. A last one of 32 bits remains.
const WORDS: usize = BODY / 8;

/// The bits of a body in words, low bit first. The last word has its upper half set,
/// so a bit that does not exist counts as allocated.
fn words(block: &Block) -> impl Iterator<Item = u64> + '_ {
    const { assert!(BODY == 8 * WORDS + 4) };
    let (whole, rest) = block[ENVELOPE..CHECKSUM].as_chunks::<8>();
    let rest = rest
        .iter()
        .rev()
        .fold(u64::MAX, |w, b| w << 8 | u64::from(*b));
    let whole = whole.iter().map(|w| u64::from_le_bytes(*w));
    whole.chain([rest])
}

/// The first clear bit in `from..to`, a range inside the body.
fn first_clear(block: &Block, from: u64, to: u64) -> Option<u64> {
    if from >= to {
        return None;
    }
    let first = from / 64;
    let count = to.div_ceil(64) - first;
    for (at, word) in (first..).zip(words(block).skip(first as usize).take(count as usize)) {
        // The bits before the range count as set.
        let before = from.saturating_sub(at * 64);
        let clear = !word & (u64::MAX << before);
        if clear != 0 {
            let i = at * 64 + u64::from(clear.trailing_zeros());
            return (i < to).then_some(i);
        }
    }
    None
}

/// Whether `bits` has a run of `n` set bits, `n` from 1 to 64.
const fn has_run(mut bits: u64, n: u32) -> bool {
    let mut length = 1;
    while length < n {
        let step = if length < n - length {
            length
        } else {
            n - length
        };
        bits &= bits >> step;
        length += step;
    }
    bits != 0
}

/// Set or clear `count` bits from `first` on in a bitmap page. The caller
/// seals the page again.
pub(crate) fn assign(page: &mut Block, first: u64, count: u64, set: bool) {
    for i in first..(first + count).min(BITS_PER_BITMAP_BLOCK) {
        let byte = &mut page[ENVELOPE + (i / 8) as usize];
        let bit = 1 << (i % 8);
        *byte = if set { *byte | bit } else { *byte & !bit };
    }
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
    envelope: Envelope,
    /// The bitmap block index `k`.
    index: u64,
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

    /// [`Self::decode`] for a caller that has its own way to read the bits.
    #[inline(never)]
    pub(crate) fn check(
        block: &Block,
        address: u64,
        generation: Generation,
        context: &Context,
    ) -> Result<()> {
        Bitmap::decode(block, address, generation, context).map(|_| ())
    }

    /// Context check of the body: fixed regions and bits past the group
    /// end are set.
    pub(crate) fn check_body(
        block: &'a Block,
        envelope: &Envelope,
        context: &Context,
    ) -> Result<Self> {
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
        // The parts of this block before the end of the fixed region and past the end of
        // the group. Most blocks have neither.
        let fixed = fixed.saturating_sub(first).min(BITS_PER_BITMAP_BLOCK);
        let end = size.saturating_sub(first).min(BITS_PER_BITMAP_BLOCK);
        let clear = first_clear(block, 0, fixed)
            .or_else(|| first_clear(block, end.max(fixed), BITS_PER_BITMAP_BLOCK));
        if let Some(i) = clear {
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
        Ok(Self {
            block,
            envelope: *envelope,
            index,
        })
    }

    /// The checked envelope.
    pub const fn envelope(&self) -> &Envelope {
        &self.envelope
    }

    /// The bitmap block index `k`.
    pub const fn index(&self) -> u64 {
        self.index
    }

    /// Whether bit `i` of this block is set.
    pub fn is_set(&self, i: u64) -> Option<bool> {
        (i < BITS_PER_BITMAP_BLOCK).then(|| bit(self.block, i))
    }

    /// Recompute the summary entry of this bitmap block.
    pub fn summary(&self) -> SummaryEntry {
        let (mut free, mut run, mut longest) = (0, 0, 0);
        for word in words(self.block) {
            let clear = !word;
            // Most words are uniform.
            if clear == 0 {
                longest = longest.max(run);
                run = 0;
                continue;
            }
            if clear == u64::MAX {
                free += 64;
                run += 64;
                continue;
            }
            // The run that comes from the word before ends here.
            longest = longest.max(run + clear.trailing_ones());
            run = clear.leading_ones();
            let count = clear.count_ones();
            free += count;
            // Runs inside the word. Few words have one longer than all before.
            while count > longest && has_run(clear, longest + 1) {
                longest += 1;
            }
        }
        // The last word ends with set bits, so no run is left. At most 32,224 of each.
        let (free, longest) = (free as u16, longest as u16);
        SummaryEntry { free, longest }
    }
}

/// A checked summary block.
#[derive(Debug, Clone, Copy)]
pub struct Summary<'a> {
    block: &'a Block,
    envelope: Envelope,
    /// The summary block index `j`. Entry `i` describes bitmap block
    /// `1,007 j + i`.
    index: u64,
}

pub(crate) fn entry(block: &Block, i: usize) -> SummaryEntry {
    let at = ENVELOPE + 4 * i;
    SummaryEntry {
        free: u16_at(block, at).unwrap_or(0),
        longest: u16_at(block, at + 2).unwrap_or(0),
    }
}

impl<'a> Summary<'a> {
    fn required(index: u64, context: &Context) -> Result<u16> {
        let group = &context.group;
        summary_count(group.bitmap_blocks(), index).ok_or(Error::new(
            SM,
            Field::Address,
            Problem::Range {
                min: 0,
                max: group.summary_blocks() - 1,
                actual: index,
            },
        ))
    }

    pub fn encode(
        index: u64,
        values: &[SummaryEntry],
        generation: u64,
        context: &Context,
        out: &mut Block,
    ) -> Result<()> {
        out.fill(0);
        let group = &context.group;
        let count = Self::required(index, context)?;
        let address = group.summary_start() + index;
        expect(SM, Field::Count, count.into(), values.len() as u64).map_err(|e| e.at(address))?;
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

    pub(crate) fn check_body(
        block: &'a Block,
        envelope: &Envelope,
        context: &Context,
    ) -> Result<Self> {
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
        let count = Self::required(index, context).map_err(at)?;
        expect(SM, Field::Count, count.into(), envelope.count.into()).map_err(at)?;
        for i in 0..usize::from(count) {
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
        reserved(SM, ENVELOPE + 4 * usize::from(count), CHECKSUM, block).map_err(at)?;
        Ok(Self {
            block,
            envelope: *envelope,
            index,
        })
    }

    /// Set entry `i` of a summary page that [`Self::reseal`] seals later.
    pub(crate) fn set(page: &mut Block, i: usize, e: SummaryEntry) {
        debug_assert!(i < SUMMARY_ENTRIES_PER_BLOCK as usize);
        let at = ENVELOPE + 4 * i;
        page[at..at + 2].copy_from_slice(&e.free.to_le_bytes());
        page[at + 2..at + 4].copy_from_slice(&e.longest.to_le_bytes());
    }

    /// Seal an edited summary page at `generation` and check all of it. On
    /// error the page is zero.
    pub(crate) fn reseal(
        page: &mut Block,
        address: u64,
        generation: u64,
        context: &Context,
    ) -> Result<()> {
        page[48..56].copy_from_slice(&generation.to_le_bytes());
        finish(page, |block| {
            Summary::decode(block, address, Generation::Exactly(generation), context).map(|_| ())
        })
    }

    /// A page with the right envelope and all entries zero, to rebuild into.
    pub(crate) fn blank(address: u64, context: &Context, page: &mut Block) -> Result<()> {
        page.fill(0);
        let index = context.group.summary_index(address).unwrap_or(u64::MAX);
        let count = Self::required(index, context)?;
        envelope_for(Magic::Summary, address, count, 1, context).write(page);
        Ok(())
    }

    /// The checked envelope.
    pub const fn envelope(&self) -> &Envelope {
        &self.envelope
    }

    /// The summary block index `j`.
    pub const fn index(&self) -> u64 {
        self.index
    }

    pub fn entry(&self, i: usize) -> Option<SummaryEntry> {
        (i < usize::from(self.envelope.count)).then(|| entry(self.block, i))
    }

    /// Compare the entry for `bitmap` with the value recomputed from it. The
    /// bitmap must belong to the same volume and group. A difference means
    /// the summary must be rebuilt, which is later work.
    pub fn compare(&self, bitmap: &Bitmap<'_>) -> Result<()> {
        let at = |e: Error| e.at(self.envelope.address);
        if bitmap.envelope.volume_id != self.envelope.volume_id {
            return Err(at(Error::new(
                SM,
                Field::VolumeId,
                Problem::Identity {
                    expected: self.envelope.volume_id,
                    actual: bitmap.envelope.volume_id,
                },
            )));
        }
        expect(
            SM,
            Field::Group,
            self.envelope.group.into(),
            bitmap.envelope.group.into(),
        )
        .map_err(at)?;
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

#[cfg(test)]
mod tests;

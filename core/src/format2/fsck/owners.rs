// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One owner for each block, against the bitmap, and the bitmap against the
//! summaries.

use super::{Code, Detail, Part, group::Checker};
use crate::{
    Block, ReadBlocks,
    format2::{
        anchor::Anchor,
        envelope::Generation,
        free::{Bitmap, Summary},
        journal::{storage::Pages, tail::CLEAN},
        layout::{BITS_PER_BITMAP_BLOCK, SUMMARY_ENTRIES_PER_BLOCK},
    },
};

/// A run of equal findings.
#[derive(Default)]
struct Run {
    start: u64,
    blocks: u64,
}

impl Run {
    /// Add `block`, and return the run before it if it does not follow.
    fn push(&mut self, block: u64) -> Option<Self> {
        if self.blocks != 0 && self.start + self.blocks == block {
            self.blocks += 1;
            return None;
        }
        let new = Self {
            start: block,
            blocks: 1,
        };
        let old = core::mem::replace(self, new);
        (old.blocks != 0).then_some(old)
    }
}

impl<D: ReadBlocks, P: Pages + ?Sized> Checker<'_, '_, D, P> {
    /// The blocks that trees and files can use.
    pub fn dynamic(&self) -> u64 {
        self.context.group.end() - self.context.group.data_start()
    }

    fn blocks(&mut self, code: Code, run: &Run, inode: Option<u64>) {
        if run.blocks != 0 {
            self.add(code, Some(run.start), inode, Detail::Blocks(run.blocks));
        }
    }

    /// Record an owner for each block. The codecs have checked that they lie in
    /// the dynamic area. Returns false when nothing more is recorded: with
    /// twice as many claims as blocks, double use is already certain.
    pub fn claim(&mut self, start: u64, blocks: u64, inode: Option<u64>) -> bool {
        let first = self.context.group.data_start();
        let Some(left) = self.claims.checked_sub(blocks) else {
            if self.claims != 0 {
                self.claims = 0;
                self.unchecked(Part::Owners);
            }
            return false;
        };
        self.claims = left;
        let mut twice = Run::default();
        for block in start..start.saturating_add(blocks) {
            let Some(i) = block.checked_sub(first).filter(|i| *i < self.dynamic()) else {
                continue;
            };
            let word = &mut self.owned.slots()[(i / 64) as usize];
            let bit = 1 << (i % 64);
            if *word & bit == 0 {
                *word |= bit;
            } else if let Some(run) = twice.push(block) {
                self.blocks(Code::DoubleUse, &run, inode);
            }
        }
        self.blocks(Code::DoubleUse, &twice, inode);
        true
    }

    /// Step 6. `leaks` is false when an owner may have been missed.
    pub fn space(
        &mut self,
        anchor: &Anchor,
        leaks: bool,
        pages: &mut [Block; 2],
    ) -> Result<(), (u64, D::Error)> {
        if !leaks || self.claims == 0 {
            self.unchecked(Part::Leaks);
        }
        let leaks = leaks && self.claims != 0;
        let group = self.context.group;
        let context = self.context;
        let newest = Generation::AtMost(self.newest);
        let [page, summary_page] = pages;
        let (mut leaked, mut lost) = (Run::default(), Run::default());
        let mut complete = true;
        let mut exact = true;
        for k in 0..group.bitmap_blocks() {
            let home = group.bitmap_start() + k;
            let j = k / SUMMARY_ENTRIES_PER_BLOCK;
            let at = group.summary_start() + j;
            if k.is_multiple_of(SUMMARY_ENTRIES_PER_BLOCK) {
                self.fetch(at, summary_page)?;
                // Recovery rebuilds a damaged summary that it has to touch.
                let last = home + SUMMARY_ENTRIES_PER_BLOCK.min(group.bitmap_blocks() - k);
                let touched = (home..last).any(|b| self.pinned(b));
                let judged = Summary::decode(summary_page, at, newest, &context);
                if let Err(error) = judged
                    && !touched
                {
                    exact = false;
                    self.add(Code::SummaryBlock, Some(at), None, Detail::Error(error));
                }
            }
            self.fetch(home, page)?;
            let bitmap = match Bitmap::decode(page, home, newest, &context) {
                Ok(bitmap) => bitmap,
                Err(error) => {
                    complete = false;
                    self.add(Code::Bitmap, Some(home), None, Detail::Error(error));
                    continue;
                }
            };
            let entry = bitmap.summary();
            self.report.free_blocks += u64::from(entry.free);
            // Recovery writes the entries of the bitmap blocks that it installs.
            if !self.pinned(home)
                && let Ok(summary) = Summary::decode(summary_page, at, newest, &context)
                && let Err(error) = summary.compare(&bitmap)
            {
                exact = false;
                self.add(Code::SummaryEntry, Some(at), None, Detail::Error(error));
            }
            let first = group.start() + BITS_PER_BITMAP_BLOCK * k;
            let last = (first + BITS_PER_BITMAP_BLOCK).min(group.end());
            for block in first.max(group.data_start())..last {
                let i = block - group.data_start();
                let word = self.owned.slots()[(i / 64) as usize];
                let owned = word >> (i % 64) & 1 == 1;
                let used = bitmap.is_set(block - first) == Some(true);
                if owned && !used {
                    if let Some(run) = lost.push(block) {
                        self.blocks(Code::MarkedFree, &run, None);
                    }
                } else if used
                    && !owned
                    && leaks
                    && let Some(run) = leaked.push(block)
                {
                    self.blocks(Code::Leak, &run, None);
                }
            }
        }
        self.blocks(Code::MarkedFree, &lost, None);
        self.blocks(Code::Leak, &leaked, None);
        if !complete {
            self.unchecked(Part::FreeCount);
            return Ok(());
        }
        if anchor.free_blocks != self.report.free_blocks {
            exact = false;
            let detail = Detail::Count {
                stored: anchor.free_blocks,
                found: self.report.free_blocks,
            };
            self.add(Code::FreeCount, Some(group.start()), None, detail);
        }
        // The flag describes the homes at `c`, so only without live images.
        if !exact
            && self.report.transactions == 0
            && self.report.tail.is_some_and(|t| t.flags & CLEAN != 0)
        {
            self.add(Code::CleanFlag, None, None, Detail::None);
        }
        Ok(())
    }
}

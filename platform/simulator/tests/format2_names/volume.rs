// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A planted group as an image at rest, with its bitmap and summary.

use crate::{
    grove::seal,
    plant::Plant,
    rig::{peek, store},
};
use astrafs_core::format2::{
    anchor::Anchor,
    envelope::Generation,
    free::{Bitmap, Summary},
};
use astrafs_simulator::Image;
use std::collections::BTreeSet;

impl Plant {
    /// Write the group over the root leaf of a new image.
    pub fn image(&self, new: &Image) -> Image {
        let ctx = &self.ctx;
        let g = ctx.group;
        let (blocks, anchor) = self.layout();
        let used: BTreeSet<_> = blocks.keys().copied().collect();
        let mut blocks: Vec<_> = blocks.into_iter().collect();
        let old = Anchor::decode(&peek(new, g.start()), Generation::AtMost(1), ctx).unwrap();
        let anchor = Anchor {
            reserve_blocks: self.reserve.unwrap_or(old.reserve_blocks),
            free_blocks: old.free_blocks,
            ..anchor
        };
        let mut page = [0; 4096];
        anchor.encode(1, ctx, &mut page).unwrap();
        blocks.push((g.start(), page));

        let mut entries = Vec::new();
        for k in 0..g.bitmap_blocks() {
            let home = g.bitmap_start() + k;
            let first = g.start() + 32_224 * k;
            let mut page = peek(new, home);
            let mut set = |block: u64, on: bool| {
                let i = block - first;
                let bit = 1 << (i % 8);
                let byte = &mut page[64 + (i / 8) as usize];
                *byte = if on { *byte | bit } else { *byte & !bit };
            };
            // The root leaf of the format.
            if k == (g.data_start() - g.start()) / 32_224 {
                set(g.data_start(), false);
            }
            for block in used.range(first..first + 32_224) {
                set(*block, true);
            }
            seal(&mut page);
            let bitmap = Bitmap::decode(&page, home, Generation::AtMost(1), ctx).unwrap();
            entries.push(bitmap.summary());
            blocks.push((home, page));
        }
        for (j, values) in (0..).zip(entries.chunks(1007)) {
            Summary::encode(j, values, 1, ctx, &mut page).unwrap();
            blocks.push((g.summary_start() + j, page));
        }
        store(new, &blocks)
    }
}

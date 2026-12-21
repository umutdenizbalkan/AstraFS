// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![no_main]
#![forbid(unsafe_code)]

use astrafs_core::{
    Block,
    format2::{
        Context,
        anchor::Anchor,
        envelope::{Generation, MAX_INODE, Magic},
    },
};
use astrafs_properties::format2::{
    Fields, block_of, context, dynamic, mutate, past_checksum, refused, reseal, round_trip,
    same_coverage,
};
use libfuzzer_sys::fuzz_target;

/// The anchor holds no generation, so the round trip takes the stored one.
fn decode(block: &Block, generation: Generation, context: &Context) -> Option<Anchor> {
    let stored = u64::from_le_bytes(block[48..56].try_into().unwrap());
    let result = Anchor::decode(block, generation, context);
    round_trip(block, result, context.group.start(), |a, out| {
        a.encode(stored, context, out)
    })
}

/// A root that is mostly absent or valid, sometimes out of range.
fn root(f: &mut Fields<'_>, context: &Context) -> (u64, u8) {
    match f.u8() % 8 {
        0..=3 => (0, 0),
        4 => (f.u64(), f.u8()),
        _ => (dynamic(f, context), f.u8() % 8),
    }
}

fuzz_target!(|input: &[u8]| {
    let mut f = Fields::new(input);
    let context = context(&mut f);
    let newest = f.edge(1, u64::MAX);
    let generation = if f.u8() & 1 == 0 {
        Generation::AtMost(newest)
    } else {
        Generation::Exactly(newest)
    };

    // Arbitrary bytes as read, then resealed.
    let mut raw = block_of(input);
    decode(&raw, generation, &context);
    reseal(&mut raw);
    let address = context.group.start();
    let result = Anchor::decode(&raw, generation, &context);
    if same_coverage(&raw, Magic::Anchor, 0) {
        past_checksum(&result);
    }
    decode(&raw, generation, &context);

    // A structured anchor, valid when its fields are.
    let (orphan_root, orphan_root_level) = root(&mut f, &context);
    let (quota_root, quota_root_level) = root(&mut f, &context);
    let next_inode = f.edge(2, MAX_INODE + 1);
    let inodes = f.edge(1, next_inode.saturating_sub(1).max(1));
    let anchor = Anchor {
        inode_root: if f.u8().is_multiple_of(8) {
            f.u64()
        } else {
            dynamic(&mut f, &context)
        },
        inode_root_level: f.u8() % 9,
        orphan_root,
        orphan_root_level,
        quota_root,
        quota_root_level,
        next_inode,
        inodes,
        directories: f.edge(1, inodes.max(1)),
        free_blocks: f.u64(),
        reserve_blocks: f.edge(0, context.group.size() - 1),
    };
    let written = match generation {
        Generation::Exactly(n) => n,
        Generation::AtMost(n) => f.within(1, n.max(1)),
    };
    let mut seed = [0; 4096];
    if let Err(e) = anchor.encode(written, &context, &mut seed) {
        refused(&seed);
        assert_eq!(e.address, Some(address));
        return;
    }
    if newest > 0 {
        assert_eq!(Anchor::decode(&seed, generation, &context), Ok(anchor));
    }

    // Mutations of the valid anchor, resealed or not.
    let mut block = mutate(&seed, &mut f);
    if f.u8() & 1 == 1 {
        reseal(&mut block);
    }
    decode(&block, generation, &context);
});

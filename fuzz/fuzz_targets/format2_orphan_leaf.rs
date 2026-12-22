// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![no_main]
#![forbid(unsafe_code)]

use astrafs_core::{
    Block,
    format2::{
        Context,
        envelope::{Expect, Generation, MAX_INODE, Magic, MagicRule, Owner, Position},
        orphan::{ORPHAN_CAPACITY, OrphanKind, OrphanLeaf, OrphanRecord},
    },
};
use astrafs_properties::format2::{
    Fields, block_of, context, dynamic, envelope, mutate, past_checksum, refused, reseal,
    round_trip, same_coverage, tree_rules,
};
use libfuzzer_sys::fuzz_target;

fn decode(block: &Block, expected: &Expect, context: &Context) -> Option<Vec<OrphanRecord>> {
    let result = OrphanLeaf::decode(block, expected, context).map(|leaf| {
        let records: Vec<_> = (0..leaf.len()).filter_map(|i| leaf.record(i)).collect();
        (*leaf.envelope(), records)
    });
    round_trip(block, result, expected.address, |(header, records), out| {
        OrphanLeaf::encode(header, records, expected, context, out)
    })
    .map(|(_, records)| records)
}

fuzz_target!(|input: &[u8]| {
    let mut f = Fields::new(input);
    let context = context(&mut f);
    let address = dynamic(&mut f, &context);
    let newest = f.edge(1, u64::MAX);
    let expected = Expect {
        magic: MagicRule::Exactly(Magic::Orphan, 0),
        address,
        owner: if f.u8().is_multiple_of(4) {
            Owner::TypeRule
        } else {
            Owner::Group
        },
        generation: Generation::AtMost(newest),
        position: [Position::Root, Position::NonRoot, Position::Unknown][usize::from(f.u8() % 3)],
    };

    // Arbitrary bytes as read, then resealed.
    let mut raw = block_of(input);
    decode(&raw, &expected, &context);
    reseal(&mut raw);
    let result = OrphanLeaf::decode(&raw, &expected, &context).map(|_| ());
    if same_coverage(&raw, Magic::Orphan, 0) {
        past_checksum(&result);
    }
    decode(&raw, &expected, &context);

    // A structured leaf: increasing inodes, and a cursor only for truncation.
    let header = envelope(Magic::Orphan, address, f.within(1, newest.max(1)), &context);
    let mut inode = f.edge(1, MAX_INODE);
    let mut records = Vec::new();
    for _ in 0..usize::from(f.u8()) % (ORPHAN_CAPACITY + 2) {
        let kind =
            [OrphanKind::Unlinked, OrphanKind::Truncate, OrphanKind::Both][usize::from(f.u8() % 3)];
        let cursor = match (kind, f.u8() % 16) {
            (OrphanKind::Unlinked, 0) => 1,
            (OrphanKind::Unlinked, _) => 0,
            _ => f.u64(),
        };
        records.push(OrphanRecord {
            inode,
            kind,
            cursor,
        });
        inode = inode.saturating_add(1 + u64::from(f.u8()));
    }
    let mut seed = [0; 4096];
    if let Err(e) = OrphanLeaf::encode(&header, &records, &expected, &context, &mut seed) {
        refused(&seed);
        if records.len() <= ORPHAN_CAPACITY {
            assert_eq!(e.address, Some(address));
        }
        return;
    }
    assert_eq!(decode(&seed, &expected, &context), Some(records));

    // Mutations of the valid leaf, resealed or not.
    let mut block = mutate(&seed, &mut f);
    if f.u8() & 1 == 1 {
        reseal(&mut block);
    }
    decode(&block, &expected, &context);
    tree_rules(&seed, &mut f, &context);
    tree_rules(&block, &mut f, &context);
});

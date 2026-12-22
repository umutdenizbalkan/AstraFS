// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![no_main]
#![forbid(unsafe_code)]

use astrafs_core::{
    Block,
    format2::{
        Context,
        envelope::{Envelope, Expect, Generation, MAX_INODE, Magic, MagicRule, Owner, Position},
        node::{InternalNode, NODE_CAPACITY, NodeEntry},
    },
};
use astrafs_properties::format2::{
    Fields, block_of, context, dynamic, envelope, mutate, past_checksum, refused, reseal,
    round_trip, same_coverage, tree_rules,
};
use libfuzzer_sys::fuzz_target;

fn decode(block: &Block, expected: &Expect, context: &Context) -> Option<Vec<NodeEntry>> {
    let result = InternalNode::decode(block, expected, context)
        .map(|node| (*node.envelope(), node.entries().collect::<Vec<_>>()));
    round_trip(block, result, expected.address, |(header, entries), out| {
        InternalNode::encode(header, entries, expected, context, out)
    })
    .map(|(_, entries)| entries)
}

fuzz_target!(|input: &[u8]| {
    let mut f = Fields::new(input);
    let context = context(&mut f);
    let magic =
        [Magic::Inode, Magic::Orphan, Magic::Directory, Magic::Extent][usize::from(f.u8() % 4)];
    let level = 1 + f.u8() % 8;
    let address = dynamic(&mut f, &context);
    let (number, owner_generation) = (f.edge(1, MAX_INODE), f.edge(1, u64::MAX));
    let owner = match (magic.per_inode(), f.u8() % 8) {
        (false, _) => Owner::Group,
        (true, 0) => Owner::TypeRule,
        (true, _) => Owner::Inode {
            number,
            generation: owner_generation,
        },
    };
    let newest = f.edge(1, u64::MAX);
    let loggable = f.u8().is_multiple_of(8);
    let expected = Expect {
        magic: if loggable {
            MagicRule::Loggable
        } else {
            MagicRule::Exactly(magic, level)
        },
        address,
        owner,
        generation: Generation::AtMost(newest),
        position: [Position::Root, Position::NonRoot, Position::Unknown][usize::from(f.u8() % 3)],
    };

    // Arbitrary bytes as read, then resealed.
    let mut raw = block_of(input);
    decode(&raw, &expected, &context);
    reseal(&mut raw);
    let result = InternalNode::decode(&raw, &expected, &context).map(|_| ());
    if loggable || same_coverage(&raw, magic, level) {
        past_checksum(&result);
    }
    decode(&raw, &expected, &context);

    // A structured node, valid when its keys, children and count are.
    let mut header = Envelope {
        level,
        ..envelope(magic, address, f.within(1, newest.max(1)), &context)
    };
    if magic.per_inode() {
        (header.owner, header.owner_generation) = (number, owner_generation);
    }
    let mut key = f.u64() >> 8;
    let mut entries = Vec::new();
    for _ in 0..usize::from(f.u8()) % (NODE_CAPACITY + 2) {
        entries.push(NodeEntry {
            key,
            child: dynamic(&mut f, &context),
        });
        key = key.saturating_add(1 + u64::from(f.u8()));
    }
    let mut seed = [0; 4096];
    if let Err(e) = InternalNode::encode(&header, &entries, &expected, &context, &mut seed) {
        refused(&seed);
        if entries.len() <= NODE_CAPACITY {
            assert_eq!(e.address, Some(address));
        }
        return;
    }
    assert_eq!(decode(&seed, &expected, &context), Some(entries.clone()));
    let node = InternalNode::decode(&seed, &expected, &context).expect("the seed");
    if let (Some(first), Some(last)) = (entries.first(), entries.last()) {
        assert!(node.check_range(first.key, last.key.checked_add(1)).is_ok());
        if first.key > 0 {
            let below = node.check_range(first.key + 1, None);
            assert_eq!(below.map_err(|e| e.index), Err(Some(0)));
        }
    }

    // Mutations of the valid node, resealed or not.
    let mut block = mutate(&seed, &mut f);
    if f.u8() & 1 == 1 {
        reseal(&mut block);
    }
    decode(&block, &expected, &context);
    tree_rules(&seed, &mut f, &context);
    tree_rules(&block, &mut f, &context);
});

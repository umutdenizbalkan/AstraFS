// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![no_main]
#![forbid(unsafe_code)]

use astrafs_core::{
    Block,
    format2::{
        Context, Field, Problem,
        envelope::{BODY, Expect, Generation, MAX_INODE, Magic, MagicRule, Owner, Position},
        mapping::{Binding, ExtentLeaf, Item, State, verify_digest},
    },
};
use astrafs_properties::format2::{
    Fields, block_of, context, dynamic, envelope, items, mutate, past_checksum, refused, reseal,
    round_trip, same_coverage, specs, tree_rules,
};
use libfuzzer_sys::fuzz_target;

type Items = Vec<(Item, Vec<u64>)>;

/// Decode under the contract. Every digest of an accepted item lies inside
/// its own payload.
fn decode(block: &Block, expected: &Expect, context: &Context) -> Option<Items> {
    let result = ExtentLeaf::decode(block, expected, context).map(|leaf| {
        let items: Items = (0..leaf.len())
            .map(|i| {
                let item = leaf.item(i, context).expect("an accepted item");
                let digests: Vec<u64> = (0..item.item().blocks)
                    .filter_map(|j| item.digest(j))
                    .collect();
                for j in 0..digests.len() as u32 {
                    let at = item.digest_offset(j).expect("a digest offset");
                    let value = u64::from_le_bytes(block[at..at + 8].try_into().unwrap());
                    assert_eq!(item.digest(j), Some(value));
                }
                (*item.item(), digests)
            })
            .collect();
        (*leaf.envelope(), items)
    });
    round_trip(block, result, expected.address, |(header, items), out| {
        ExtentLeaf::encode(header, &specs(items), expected, context, out)
    })
    .map(|(_, items)| items)
}

fuzz_target!(|input: &[u8]| {
    let mut f = Fields::new(input);
    let context = context(&mut f);
    let address = dynamic(&mut f, &context);
    let (number, owner_generation) = (f.edge(1, MAX_INODE), f.edge(1, u64::MAX));
    let newest = f.edge(1, u64::MAX);
    let expected = Expect {
        magic: MagicRule::Exactly(Magic::Extent, 0),
        address,
        owner: if f.u8().is_multiple_of(8) {
            Owner::TypeRule
        } else {
            Owner::Inode {
                number,
                generation: owner_generation,
            }
        },
        generation: Generation::AtMost(newest),
        position: [Position::Root, Position::NonRoot, Position::Unknown][usize::from(f.u8() % 3)],
    };

    // Arbitrary bytes as read, then resealed.
    let mut raw = block_of(input);
    decode(&raw, &expected, &context);
    reseal(&mut raw);
    let result = ExtentLeaf::decode(&raw, &expected, &context).map(|_| ());
    if same_coverage(&raw, Magic::Extent, 0) {
        past_checksum(&result);
    }
    decode(&raw, &expected, &context);

    // A structured leaf. With INTEGRITY, block 0 of the first written item
    // carries the true C8 digest of the raw input block.
    let generation = f.within(1, newest.max(1));
    let mut header = envelope(Magic::Extent, address, generation, &context);
    (header.owner, header.owner_generation) = (number, owner_generation);
    let mut drawn = items(&mut f, &context, generation, 92, 64);
    let bound = drawn
        .iter()
        .position(|(item, digests)| item.state == State::Written && !digests.is_empty());
    if let Some(k) = bound {
        let (item, digests) = &mut drawn[k];
        let binding = Binding::for_item(&context, number, owner_generation, item, 0)
            .expect("an item that fits its group");
        digests[0] = binding.digest(&raw);
    }
    let integrity = context.features.integrity();
    let fits = drawn
        .iter()
        .map(|(item, _)| 12 + item.payload_len(integrity))
        .sum::<usize>()
        <= BODY;
    let mut seed = [0; 4096];
    if let Err(e) = ExtentLeaf::encode(&header, &specs(&drawn), &expected, &context, &mut seed) {
        refused(&seed);
        assert_eq!(e.address, Some(address));
        return;
    }
    assert!(fits);
    assert_eq!(decode(&seed, &expected, &context), Some(drawn.clone()));

    // C8: the bound block verifies; any change to the data or to a bound
    // field refuses; a new data generation alone keeps the binding.
    if let Some(k) = bound {
        let leaf = ExtentLeaf::decode(&seed, &expected, &context).expect("the seed");
        let item = leaf.item(k, &context).expect("the bound item");
        let verify = |data: &Block, owner: u64| {
            verify_digest(&item, 0, owner, owner_generation, &context, data)
        };
        assert_eq!(verify(&raw, number), Ok(()));
        let mut data = raw;
        data[usize::from(f.u16()) % 4096] ^= 1 << (f.u8() % 8);
        let refused = verify(&data, number).expect_err("a changed block");
        assert!(matches!(
            (refused.field, refused.problem),
            (Field::Digest, Problem::Recomputed { .. })
        ));
        assert!(verify(&raw, number ^ 1).is_err());
        let (mut later, digests) = drawn[k].clone();
        later.data_generation = f.within(later.allocation_generation, generation);
        let moved = Binding::for_item(&context, number, owner_generation, &later, 0);
        let kept = Binding::for_item(&context, number, owner_generation, &drawn[k].0, 0);
        assert_eq!(moved, kept);
        assert_eq!(moved.map(|b| b.digest(&raw)), Some(digests[0]));
    }

    // Mutations of the valid leaf, resealed or not.
    let mut block = mutate(&seed, &mut f);
    if f.u8() & 1 == 1 {
        reseal(&mut block);
    }
    decode(&block, &expected, &context);
    tree_rules(&seed, &mut f, &context);
    tree_rules(&block, &mut f, &context);
});

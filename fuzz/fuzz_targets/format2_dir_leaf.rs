// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![no_main]
#![forbid(unsafe_code)]

use astrafs_core::{
    Block,
    format2::{
        Context,
        dir::DirLeaf,
        envelope::{BODY, Expect, Generation, MAX_INODE, Magic, MagicRule, Owner, Position},
    },
};
use astrafs_properties::format2::{
    Fields, block_of, context, dynamic, entries, envelope, mutate, names, past_checksum, refused,
    reseal, round_trip, same_coverage, tree_rules,
};
use libfuzzer_sys::fuzz_target;

type Names = Vec<(u64, u64, u8, Vec<u8>)>;

/// Decode under the contract. The key check needs the hash key, so it is a
/// context check, run apart from the decoder.
fn decode(block: &Block, expected: &Expect, context: &Context) -> Option<(bool, Names)> {
    let result = DirLeaf::decode(block, expected, context).map(|leaf| {
        let names: Names = (0..leaf.len())
            .filter_map(|i| leaf.entry(i))
            .map(|e| (e.key, e.inode, e.kind, e.name.to_vec()))
            .collect();
        (
            *leaf.envelope(),
            leaf.check_keys(&context.hash_key).is_ok(),
            names,
        )
    });
    round_trip(
        block,
        result,
        expected.address,
        |(header, _, names), out| DirLeaf::encode(header, &entries(names), expected, context, out),
    )
    .map(|(_, keys, names)| (keys, names))
}

fuzz_target!(|input: &[u8]| {
    let mut f = Fields::new(input);
    let context = context(&mut f);
    let address = dynamic(&mut f, &context);
    let (number, owner_generation) = (f.edge(1, MAX_INODE), f.edge(1, u64::MAX));
    let newest = f.edge(1, u64::MAX);
    let expected = Expect {
        magic: MagicRule::Exactly(Magic::Directory, 0),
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
    let result = DirLeaf::decode(&raw, &expected, &context).map(|_| ());
    if same_coverage(&raw, Magic::Directory, 0) {
        past_checksum(&result);
    }
    decode(&raw, &expected, &context);

    // A structured leaf with keys derived from its names.
    let mut header = envelope(
        Magic::Directory,
        address,
        f.within(1, newest.max(1)),
        &context,
    );
    (header.owner, header.owner_generation) = (number, owner_generation);
    let names = names(&mut f, 176);
    let fits = names.iter().map(|n| 22 + n.3.len()).sum::<usize>() <= BODY;
    let mut seed = [0; 4096];
    if let Err(e) = DirLeaf::encode(&header, &entries(&names), &expected, &context, &mut seed) {
        refused(&seed);
        assert_eq!(e.address, Some(address));
        return;
    }
    assert!(fits);
    assert_eq!(decode(&seed, &expected, &context), Some((true, names)));

    // Mutations of the valid leaf, resealed or not.
    let mut block = mutate(&seed, &mut f);
    if f.u8() & 1 == 1 {
        reseal(&mut block);
    }
    decode(&block, &expected, &context);
    tree_rules(&seed, &mut f, &context);
    tree_rules(&block, &mut f, &context);
});

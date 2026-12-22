// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![no_main]
#![forbid(unsafe_code)]

use astrafs_core::{
    Block,
    format2::{
        Context,
        envelope::{Expect, Generation, INODE_SLOTS, Magic, MagicRule, Owner, Position},
        inode::{self, FORK, FORK_OFFSET, InodeLeaf, InodeRecord, RECORD, fork},
    },
};
use astrafs_properties::format2::{
    Fields, block_of, context, dynamic, envelope, mutate, past_checksum, records, refused, reseal,
    reseal_records, round_trip, same_coverage, tree_rules,
};
use libfuzzer_sys::fuzz_target;

/// Decode under the contract. An accepted leaf also yields the inline items
/// of each extents-format record, with digests inside that record's fork.
fn decode(block: &Block, expected: &Expect, context: &Context) -> Option<Vec<InodeRecord>> {
    let result = InodeLeaf::decode(block, expected, context).map(|leaf| {
        let records: Vec<_> = (0..leaf.len()).filter_map(|i| leaf.record(i)).collect();
        for (i, record) in records.iter().enumerate() {
            let items = leaf.inline_items(i, context);
            assert_eq!(items.is_some(), record.data_format == fork::EXTENTS);
            let base = 64 + RECORD * i + FORK_OFFSET;
            for k in 0..items.map_or(0, |items| items.len()) {
                let item = items
                    .and_then(|items| items.item(k, context))
                    .expect("item");
                for j in 0..item.item().blocks {
                    if let Some(at) = item.digest_offset(j) {
                        assert!((base..=base + FORK - 8).contains(&at));
                        assert_eq!(
                            item.digest(j),
                            Some(u64::from_le_bytes(block[at..at + 8].try_into().unwrap()))
                        );
                    }
                }
            }
        }
        (*leaf.envelope(), records)
    });
    round_trip(block, result, expected.address, |(header, records), out| {
        InodeLeaf::encode(header, records, expected, context, out)
    })
    .map(|(_, records)| records)
}

fuzz_target!(|input: &[u8]| {
    let mut f = Fields::new(input);
    let context = context(&mut f);
    let address = dynamic(&mut f, &context);
    let newest = f.edge(1, u64::MAX);
    // A journal image's owner is known only by its type's rule.
    let expected = Expect {
        magic: MagicRule::Exactly(Magic::Inode, 0),
        address,
        owner: if f.u8().is_multiple_of(4) {
            Owner::TypeRule
        } else {
            Owner::Group
        },
        generation: Generation::AtMost(newest),
        position: [Position::Root, Position::NonRoot, Position::Unknown][usize::from(f.u8() % 3)],
    };

    // Arbitrary bytes as read, resealed, and with every live C4 restored.
    let mut raw = block_of(input);
    decode(&raw, &expected, &context);
    reseal(&mut raw);
    decode(&raw, &expected, &context);
    reseal_records(&mut raw);
    let result = InodeLeaf::decode(&raw, &expected, &context).map(|_| ());
    let count = u16::from_le_bytes([raw[38], raw[39]]);
    if same_coverage(&raw, Magic::Inode, 0) && usize::from(count) <= INODE_SLOTS {
        past_checksum(&result);
    }
    decode(&raw, &expected, &context);

    // One arbitrary record with its C4 restored. An accepted record is
    // canonical inside a leaf of its own.
    let generation = f.within(1, newest.max(1));
    let at = usize::from(f.u16()) % (4096 - RECORD);
    let mut record: [u8; RECORD] = raw[at..at + RECORD].try_into().unwrap();
    let crc = inode::record_crc(&record);
    record[252..].copy_from_slice(&crc.to_le_bytes());
    let header = envelope(Magic::Inode, address, generation, &context);
    let single = Expect {
        generation: Generation::AtMost(generation),
        position: Position::Unknown,
        ..expected
    };
    if let Ok(r) = InodeRecord::decode(&record, generation, &context) {
        let mut leaf = [0; 4096];
        InodeLeaf::encode(&header, &[r], &single, &context, &mut leaf)
            .expect("an accepted record forms a leaf");
        assert!(leaf[64..64 + RECORD] == record);
    }

    // A structured leaf, valid when its records are.
    let records = records(&mut f, generation, &context, INODE_SLOTS + 1);
    let mut seed = [0; 4096];
    if let Err(e) = InodeLeaf::encode(&header, &records, &expected, &context, &mut seed) {
        refused(&seed);
        if records.len() <= INODE_SLOTS {
            assert_eq!(e.address, Some(address));
        }
        return;
    }
    assert_eq!(decode(&seed, &expected, &context), Some(records));

    // Mutations of the valid leaf: as read, resealed, or with C4 restored.
    let mut block = mutate(&seed, &mut f);
    match f.u8() % 3 {
        0 => {}
        1 => reseal(&mut block),
        _ => reseal_records(&mut block),
    }
    decode(&block, &expected, &context);
    tree_rules(&seed, &mut f, &context);
    tree_rules(&block, &mut f, &context);
});

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Every fixture of `doc/format1-crc.md`, built through the codecs'
//! encoders and checked against the published checksums, hashes and stored
//! bytes, then the negative cases N1 to N11 through the decoders.

use super::support::*;
use astrafs_core::{
    Block,
    format2::{
        Error, Field, Problem, Structure,
        envelope::{self, Coverage, Generation, Magic, Owner},
        free::Bitmap,
        inode::{InodeLeaf, InodeRecord},
        journal::{
            descriptor::{self, Descriptor, Entry, Expected, Header, Kind, Refusal},
            image::{self, ImageError},
            tail::Tail,
        },
        mapping::Binding,
        node::{InternalNode, NodeEntry},
        xxh64::xxh64,
    },
};

pub fn bitmap(extra: u64, generation: u64) -> Block {
    let mut bits = [0; 4028];
    for i in (0..1028).chain([extra]) {
        bits[i as usize / 8] |= 1 << (i % 8);
    }
    let mut out = [0; 4096];
    Bitmap::encode(0, &bits, generation, &ctx(), &mut out).unwrap();
    out
}

pub fn metadata(home: u64, checksum: u32) -> Entry {
    Entry {
        home,
        checksum,
        kind: Kind::Metadata,
    }
}

pub fn descriptor_at(
    position: u64,
    sequence: u64,
    chain: u32,
    epoch: u64,
    entries: &[Entry],
) -> Block {
    let header = Header {
        position,
        sequence,
        chain,
        data_check: false,
        data_count: 0,
        epoch,
    };
    let mut out = [0; 4096];
    Descriptor::encode(&header, entries, &ctx(), &mut out).unwrap();
    out
}

pub fn leaf(records: &[InodeRecord], generation: u64) -> Block {
    let mut out = [0; 4096];
    InodeLeaf::encode(
        &envelope(Magic::Inode, 1030, generation),
        records,
        &tree(Magic::Inode, 0, 1030, Owner::Group, generation),
        &ctx(),
        &mut out,
    )
    .unwrap();
    out
}

pub fn full_leaf() -> Block {
    let records: Vec<_> = (2..17).map(|n| regular(n, 0o600)).collect();
    leaf(&records, 5)
}

pub fn internal_node() -> Block {
    let entries: Vec<_> = (0..16)
        .map(|i| NodeEntry {
            key: 2 + 15 * i,
            child: 2000 + i,
        })
        .collect();
    let mut node = envelope(Magic::Inode, 1031, 5);
    node.level = 1;
    let mut out = [0; 4096];
    InternalNode::encode(
        &node,
        &entries,
        &tree(Magic::Inode, 1, 1031, Owner::Group, 5),
        &ctx(),
        &mut out,
    )
    .unwrap();
    out
}

pub fn tail(k: u64, c: u64, next: u64, chain: u32, epoch: u64, floor: u64) -> Block {
    let mut out = [0; 4096];
    Tail {
        k,
        c,
        next,
        chain,
        flags: 0,
        epoch,
        floor,
    }
    .encode(&ctx(), &mut out)
    .unwrap();
    out
}

/// The fixtures, in the page's order.
pub struct Fixtures {
    pub bitmap_a: Block,
    pub bitmap_b: Block,
    pub descriptor_a: Block,
    pub descriptor_b: Block,
    pub leaf_a: Block,
    pub leaf_b: Block,
    pub leaf_a6: Block,
    pub successor: Block,
    pub tail: Block,
    pub first_after_format: Block,
    pub bitmap_a2: Block,
    pub valid_pair: Block,
    pub full_leaf: Block,
    pub internal_node: Block,
    pub data: Block,
}

pub const C2_A: u32 = 0x5c4e_d587;
pub const C2_B: u32 = 0x78b7_2612;

pub fn fixtures() -> Fixtures {
    let bitmap_a = bitmap(1500, 5);
    let bitmap_b = bitmap(2000, 5);
    let descriptor_a = descriptor_at(5, 5, 0x1122_3344, 0, &[metadata(1027, stored(&bitmap_a))]);
    let descriptor_b = descriptor_at(5, 5, 0x1122_3344, 0, &[metadata(1027, stored(&bitmap_b))]);
    let leaf_a6 = leaf(&[regular(2, 0o600)], 6);
    let successor = descriptor_at(
        7,
        6,
        stored(&descriptor_a),
        0,
        &[metadata(1030, stored(&leaf_a6))],
    );
    let bitmap_a2 = bitmap(1500, 2);
    Fixtures {
        tail: tail(2, 5, 7, stored(&descriptor_a), 0, 0),
        first_after_format: descriptor_at(5, 2, 0, 0, &[metadata(1027, stored(&bitmap_a))]),
        valid_pair: descriptor_at(5, 2, 0, 0, &[metadata(1027, stored(&bitmap_a2))]),
        leaf_a: leaf(&[regular(2, 0o600)], 5),
        leaf_b: leaf(&[regular(2, 0o640)], 5),
        full_leaf: full_leaf(),
        internal_node: internal_node(),
        data: data(),
        bitmap_a,
        bitmap_b,
        descriptor_a,
        descriptor_b,
        leaf_a6,
        successor,
        bitmap_a2,
    }
}

fn envelope_error(address: u64, field: Field, problem: Problem) -> Error {
    Error {
        structure: Structure::Envelope,
        address: Some(address),
        index: None,
        field,
        problem,
    }
}

#[test]
fn fixtures_match_published_checksums_hashes_and_bytes() {
    let f = fixtures();
    let table: [(&str, &Block, u32, &str); 14] = [
        (
            "Bitmap A",
            &f.bitmap_a,
            0x2bc2_aa2e,
            "302558798e6481d99d997fa4cd951f875adaa5cadec5cc6f797ea7bab4517b8c",
        ),
        (
            "Bitmap B",
            &f.bitmap_b,
            0x84eb_c478,
            "0dd7d85bbdbc25f102c7710e273a98f0f18c893fe6455e39695774ae53f80a35",
        ),
        (
            "Descriptor A",
            &f.descriptor_a,
            C2_A,
            "483a1187dc2c57e6eda0fdb793ce7bacc5a91f11d59233b38671b8b48c1e1329",
        ),
        (
            "Descriptor B",
            &f.descriptor_b,
            C2_B,
            "e2572d5384afb987e803b54b3efce898c012a6228e6440d3a255bbab7fa8ed1e",
        ),
        (
            "Leaf A",
            &f.leaf_a,
            0xcd54_cfcd,
            "8f89d973037e27a4c60b463a9d2928c9f7b3a3e37e6773a4e7fa3ecfce5df0cc",
        ),
        (
            "Leaf B",
            &f.leaf_b,
            0x14d5_f139,
            "0f2a2ab613c66aca4db9ec8b379874742871789ce52b1f91b02abefd7dfa698e",
        ),
        (
            "Successor",
            &f.successor,
            0xa0ee_e6eb,
            "bf5d2a2478ee16d67ce300eae4c390b65bc49433c7387f8d1343a43942f769f8",
        ),
        (
            "Tail",
            &f.tail,
            0xdd4a_2a23,
            "803d761956e0d5ab0231c494638dde2c3ebf9fb50ce73f966671499949627052",
        ),
        (
            "First after format",
            &f.first_after_format,
            0x150f_d630,
            "46c44fd44c7f647d140693958eab8cf780cf5f04c44d5c68eaad26575b931df3",
        ),
        (
            "Bitmap A at generation 2",
            &f.bitmap_a2,
            0xd5df_1aef,
            "4cf19c4917579efb270cb0612777157db92a0507915176de6ac06b49b54f90fd",
        ),
        (
            "First after format, valid pair",
            &f.valid_pair,
            0x3654_d645,
            "d8f6e543c1bf94721c178a2a04826371809471483a4298516d773a91a88327c9",
        ),
        (
            "Full leaf",
            &f.full_leaf,
            0x3c05_f519,
            "e0be1cc3ececeda850d28967f1e7d4d9d45df66f8c2f4bb0733258fa81774878",
        ),
        (
            "Internal node",
            &f.internal_node,
            0x283f_3909,
            "3afebea8d6bacac9430de9a0118cfa247d2e5e31fb357ad69dabba30c8299159",
        ),
        (
            "Data",
            &f.data,
            0xed96_b643,
            "7486da8f1e13943fae21a0b043f1e99640d7d8ebafb25266478b5cddae1272b5",
        ),
    ];
    for (name, block, checksum, hash) in table {
        assert_eq!(sha256(block), hash, "{name}");
        if name == "Data" {
            // C7 covers all 4,096 raw bytes.
            assert_eq!(crc(block), checksum, "{name}");
        } else {
            assert_eq!(stored(block), checksum, "{name}");
            assert_eq!(envelope::canonical(block), checksum, "{name}");
        }
    }
    assert_eq!(stored(&f.leaf_a6), 0xa035_8960);

    // Stored bytes the page lists, independent of the hashes.
    assert!(f.bitmap_a[64..192].iter().all(|&b| b == 0xff));
    assert_eq!(
        (f.bitmap_a[192], f.bitmap_a[251], f.bitmap_a[314]),
        (0x0f, 0x10, 0)
    );
    assert_eq!((f.bitmap_b[251], f.bitmap_b[314]), (0, 0x01));
    assert_eq!(le32(&f.descriptor_a, 64), 0x1122_3344);
    assert_eq!(
        &f.descriptor_a[80..93],
        &[0x03, 0x04, 0, 0, 0, 0, 0, 0, 0x2e, 0xaa, 0xc2, 0x2b, 1]
    );
    assert_eq!(
        &f.leaf_a[64..88],
        &[
            2, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0x80, 0x81, 0, 0, 1, 0, 0, 0
        ]
    );
    assert_eq!(le32(&f.leaf_a, 316), 0x5073_f0c7);
    assert_eq!(le32(&f.leaf_b, 316), 0xc1cb_4947);
    assert_eq!(le32(&f.successor, 64), C2_A);
    assert_eq!(
        &f.tail[64..84],
        &[
            2, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0x87, 0xd5, 0x4e, 0x5c
        ]
    );
    assert_eq!(&f.tail[8..16], &3u64.to_le_bytes());
    assert_eq!(
        &f.internal_node[304..320],
        &[227, 0, 0, 0, 0, 0, 0, 0, 0xdf, 0x07, 0, 0, 0, 0, 0, 0]
    );

    // C1/C2 blocks are codewords; C3 leaves are not.
    for block in [
        &f.bitmap_a,
        &f.bitmap_b,
        &f.bitmap_a2,
        &f.descriptor_a,
        &f.descriptor_b,
        &f.successor,
        &f.tail,
        &f.first_after_format,
        &f.valid_pair,
        &f.internal_node,
    ] {
        assert_eq!(crc(block), 0x4867_4bc7);
    }
    assert_eq!(crc(&f.leaf_a), 0x5be7_f30e);
    assert_eq!(crc(&f.leaf_b), 0xdc84_e736);
    // As first written: C2 over inode leaves.
    assert_eq!(envelope::checksum(&f.leaf_a, Coverage::C2), 0x8ae8_7ebb);
    assert_eq!(envelope::checksum(&f.leaf_b, Coverage::C2), 0x8ae8_7ebb);
    assert_eq!(envelope::checksum(&f.full_leaf, Coverage::C2), 0x948e_1b2f);
    assert_eq!(
        crc(&f.bitmap_a),
        crc(&f.bitmap_b),
        "the whole-image entry cannot tell them apart"
    );
}

#[test]
fn fixture_decoders_accept_every_fixture() {
    let f = fixtures();
    let c = ctx();
    Bitmap::decode(&f.bitmap_a, 1027, Generation::Exactly(5), &c).unwrap();
    Bitmap::decode(&f.bitmap_a2, 1027, Generation::Exactly(2), &c).unwrap();
    for (block, generation) in [
        (&f.leaf_a, 5),
        (&f.leaf_b, 5),
        (&f.leaf_a6, 6),
        (&f.full_leaf, 5),
    ] {
        InodeLeaf::decode(
            block,
            &tree(Magic::Inode, 0, 1030, Owner::Group, generation),
            &c,
        )
        .unwrap();
    }
    let node = InternalNode::decode(
        &f.internal_node,
        &tree(Magic::Inode, 1, 1031, Owner::Group, 5),
        &c,
    )
    .unwrap();
    assert_eq!(node.len(), 16);
    let a = Descriptor::decode(&f.descriptor_a, 5, Generation::Exactly(5), &c).unwrap();
    assert_eq!(a.checksum(), C2_A);
    assert_eq!(a.image_address(0, &c), Some(6));
    assert_eq!(a.next_position(&c), Some(7));
    let t = Tail::decode(
        &f.tail,
        Tail {
            k: 2,
            ..zero_tail()
        }
        .slot(),
        &c,
    )
    .unwrap();
    assert_eq!((t.k, t.c, t.next, t.chain), (2, 5, 7, C2_A));
}

fn zero_tail() -> Tail {
    Tail {
        k: 0,
        c: 0,
        next: 0,
        chain: 0,
        flags: 0,
        epoch: 0,
        floor: 0,
    }
}

#[test]
fn generation_two_pair_and_isolated_mismatch() {
    let f = fixtures();
    let c = ctx();
    let valid = Descriptor::decode(&f.valid_pair, 5, Generation::Exactly(2), &c).unwrap();
    assert_eq!(image::check_images(&valid, &[&f.bitmap_a2], &c), Ok(()));
    // The first descriptor after format names bitmap A at generation 5: its
    // entry matches, and the envelope check finds generation 5, not 2.
    let isolated =
        Descriptor::decode(&f.first_after_format, 5, Generation::Exactly(2), &c).unwrap();
    assert_eq!(
        image::check_images(&isolated, &[&f.bitmap_a], &c),
        Err(ImageError::Failure {
            entry: 0,
            error: envelope_error(
                1027,
                Field::Generation,
                Problem::Expected {
                    expected: 2,
                    actual: 5
                }
            ),
        })
    );
}

#[test]
fn n1_substituted_image() {
    let f = fixtures();
    let c = ctx();
    let a = Descriptor::decode(&f.descriptor_a, 5, Generation::Exactly(5), &c).unwrap();
    assert_eq!(image::check_images(&a, &[&f.bitmap_a], &c), Ok(()));
    assert_eq!(
        image::check_images(&a, &[&f.bitmap_b], &c),
        Err(ImageError::Failure {
            entry: 0,
            error: Error {
                structure: Structure::Image,
                address: Some(1027),
                index: None,
                field: Field::ImageChecksum,
                problem: Problem::Recomputed {
                    stored: 0x2bc2_aa2e,
                    computed: 0x84eb_c478,
                },
            },
        })
    );
}

#[test]
fn n2_n3_n5_n6_n10_inode_leaf_coverage() {
    let f = fixtures();
    let c = ctx();
    let expect = tree(Magic::Inode, 0, 1030, Owner::Group, 5);
    let decode = |block: &Block| InodeLeaf::decode(block, &expect, &c).map(|_| ());

    // N2: leaf B's bytes under leaf A's stored checksum.
    let mut n2 = f.leaf_b;
    n2[4092..].copy_from_slice(&f.leaf_a[4092..]);
    assert_eq!(
        decode(&n2),
        Err(envelope_error(
            1030,
            Field::Checksum,
            Problem::Checksum {
                stored: 0xcd54_cfcd,
                computed: 0x14d5_f139
            }
        ))
    );

    // N3: C3 masks the damaged record CRC, and C4 catches it.
    let mut n3 = f.leaf_a;
    n3[316] ^= 1;
    assert_eq!(masked(&n3), 0xcd54_cfcd);
    assert_eq!(crc(&n3[..4092]), 0x11c3_5078);
    assert_eq!(
        decode(&n3),
        Err(Error {
            structure: Structure::InodeRecord,
            address: Some(1030),
            index: Some(0),
            field: Field::RecordChecksum,
            problem: Problem::Checksum {
                stored: 0x5073_f0c6,
                computed: 0x5073_f0c7
            },
        })
    );

    // N5: the last live slot's change reaches C3.
    let changed = {
        let mut records: Vec<_> = (2..16).map(|n| regular(n, 0o600)).collect();
        records.push(regular(16, 0o640));
        leaf(&records, 5)
    };
    let mut n5 = f.full_leaf;
    n5[64 + 256 * 14..64 + 256 * 15].copy_from_slice(&changed[64 + 256 * 14..64 + 256 * 15]);
    assert_eq!(crc(&n5[..4092]), 0x948e_1b2f, "C2 would accept it");
    assert_eq!(
        decode(&n5),
        Err(envelope_error(
            1030,
            Field::Checksum,
            Problem::Checksum {
                stored: 0x3c05_f519,
                computed: 0x22a7_5a49
            }
        ))
    );

    // N6: a nonzero byte in an unused slot's masked CRC field.
    let mut n6 = f.leaf_a;
    n6[572] = 1;
    assert_eq!(masked(&n6), 0xcd54_cfcd);
    assert_eq!(crc(&n6[..4092]), 0x6e7a_74cc);
    assert_eq!(
        decode(&n6),
        Err(Error {
            structure: Structure::InodeLeaf,
            address: Some(1030),
            index: None,
            field: Field::Reserved,
            problem: Problem::NonzeroReserved { offset: 572 },
        })
    );

    // N6b: padding is covered by C3 and by the zero rule.
    let mut n6b = f.leaf_a;
    n6b[3904] = 1;
    assert_eq!(crc(&n6b[..4092]), 0xbb21_38b3);
    assert_eq!(
        decode(&n6b),
        Err(envelope_error(
            1030,
            Field::Checksum,
            Problem::Checksum {
                stored: 0xcd54_cfcd,
                computed: 0xfc9d_89c5
            }
        ))
    );
    reseal(&mut n6b);
    assert_eq!(stored(&n6b), 0xfc9d_89c5);
    assert_eq!(
        decode(&n6b),
        Err(Error {
            structure: Structure::InodeLeaf,
            address: Some(1030),
            index: None,
            field: Field::Reserved,
            problem: Problem::NonzeroReserved { offset: 3904 },
        })
    );

    // N10: an inode leaf sealed with C2. Only the magic and level choose the
    // coverage; the matching other candidate is reported, not accepted.
    let mut n10 = f.leaf_a;
    n10[4092..].copy_from_slice(&0x8ae8_7ebbu32.to_le_bytes());
    assert_eq!(
        decode(&n10),
        Err(envelope_error(
            1030,
            Field::Checksum,
            Problem::OtherCoverage {
                stored: 0x8ae8_7ebb,
                computed: 0xcd54_cfcd
            }
        ))
    );
    let mut n10b = f.leaf_b;
    n10b[4092..].copy_from_slice(&0x8ae8_7ebbu32.to_le_bytes());
    assert_eq!(
        decode(&n10b),
        Err(envelope_error(
            1030,
            Field::Checksum,
            Problem::OtherCoverage {
                stored: 0x8ae8_7ebb,
                computed: 0x14d5_f139
            }
        ))
    );
    assert_eq!(crc(&n10), 0x4867_4bc7);
}

#[test]
fn n4_n4b_trailer_and_body_damage() {
    let f = fixtures();
    let c = ctx();
    let entry = metadata(1027, 0x2bc2_aa2e);
    let mut n4 = f.bitmap_a;
    n4[4092] ^= 1;
    assert_eq!(crc(&n4), 0x9522_e17f);
    assert_eq!(
        Bitmap::decode(&n4, 1027, Generation::Exactly(5), &c).map(|_| ()),
        Err(envelope_error(
            1027,
            Field::Checksum,
            Problem::Checksum {
                stored: 0x2bc2_aa2f,
                computed: 0x2bc2_aa2e
            }
        ))
    );
    let image_error = |stored, computed| Error {
        structure: Structure::Image,
        address: Some(1027),
        index: None,
        field: Field::Checksum,
        problem: Problem::Checksum { stored, computed },
    };
    assert_eq!(
        image::check_metadata_image(&entry, &n4, 5, &c).map(|_| ()),
        Err(image_error(0x2bc2_aa2f, 0x2bc2_aa2e))
    );
    // N4b: stored and entry agree, and only the recomputation finds it.
    let mut n4b = f.bitmap_a;
    n4b[376] ^= 0x10;
    assert_eq!(crc(&n4b), 0x4364_ee79);
    assert_eq!((stored(&n4b), entry.checksum), (0x2bc2_aa2e, 0x2bc2_aa2e));
    assert_eq!(
        image::check_metadata_image(&entry, &n4b, 5, &c).map(|_| ()),
        Err(image_error(0x2bc2_aa2e, 0xbe42_8ed1))
    );
    assert_eq!(
        image::check_metadata_image(&entry, &f.bitmap_a, 5, &c).map(|e| e.address),
        Ok(1027)
    );
}

#[test]
fn n7_internal_node_is_not_masked() {
    let f = fixtures();
    let mut n7 = f.internal_node;
    n7[316] ^= 1;
    assert_eq!(crc(&n7[..4092]), 0xb314_17ca);
    assert_eq!(
        masked(&n7),
        0x283f_3909,
        "a mask at level 1 would accept it"
    );
    assert_eq!(
        InternalNode::decode(&n7, &tree(Magic::Inode, 1, 1031, Owner::Group, 5), &ctx())
            .map(|_| ()),
        Err(envelope_error(
            1031,
            Field::Checksum,
            Problem::OtherCoverage {
                stored: 0x283f_3909,
                computed: 0xb314_17ca
            }
        ))
    );
}

#[test]
fn n8_raw_data_image_final_byte() {
    let f = fixtures();
    let entry = Entry {
        home: 1029,
        checksum: 0xed96_b643,
        kind: Kind::Data,
    };
    assert_eq!(image::check_data_image(&entry, &f.data), Ok(()));
    let mut n8 = f.data;
    n8[4095] ^= 0xff;
    assert_eq!(crc(&f.data[..4092]), 0x20db_77bc);
    assert_eq!(
        crc(&n8[..4092]),
        0x20db_77bc,
        "a [0, 4092) rule would miss it"
    );
    assert_eq!(
        image::check_data_image(&entry, &n8),
        Err(Error {
            structure: Structure::Image,
            address: Some(1029),
            index: None,
            field: Field::ImageChecksum,
            problem: Problem::Recomputed {
                stored: 0xed96_b643,
                computed: 0x40eb_e512
            },
        })
    );
}

#[test]
fn n9_wrong_predecessor_is_a_typed_chain_conflict() {
    let f = fixtures();
    let c = ctx();
    let n9 = descriptor_at(7, 6, C2_B, 0, &[metadata(1030, 0xa035_8960)]);
    assert_eq!(stored(&n9), 0xa7b8_75ae);
    let expected = Expected {
        position: 7,
        sequence: 6,
        chain: C2_A,
        epoch: 0,
    };
    assert!(matches!(
        descriptor::classify(&f.successor, &expected, &c),
        Ok(descriptor::Successor::Valid(d)) if d.header().sequence == 6
    ));
    assert_eq!(
        descriptor::classify(&n9, &expected, &c).err(),
        Some(Refusal::ChainConflict {
            position: 7,
            sequence: 6,
            expected: 0x5c4e_d587,
            stored: 0x78b7_2612,
        })
    );
}

fn b5() -> Binding {
    Binding {
        volume_id: VOLUME,
        group: 1,
        inode: 2,
        inode_generation: 2,
        logical: 0,
        physical: 1029,
        allocation_generation: 5,
    }
}

fn embed(message: &[u8], init: u32, xorout: u32) -> Block {
    let mut block = data();
    block[1000..1496].copy_from_slice(message);
    put32(&mut block, 1496, crc_with(message, init, xorout));
    block
}

#[test]
fn n11_codeword_controls_and_xxh64_digests() {
    let f = fixtures();
    let binding = b5().bytes();
    let mut leaf_a_c2 = f.leaf_a;
    leaf_a_c2[4092..].copy_from_slice(&0x8ae8_7ebbu32.to_le_bytes());
    let with = |prefix: &[u8], block: &Block| {
        let mut message = prefix.to_vec();
        message.extend_from_slice(block);
        message
    };
    // The CRC32C digest of the first correction cannot tell them apart.
    for block in [&f.bitmap_a, &f.bitmap_b, &leaf_a_c2] {
        assert_eq!(crc(&with(&binding, block)), 0x0270_407b);
    }
    assert_eq!(crc(&with(&binding, &f.data)), 0xa781_bdff);
    let b3 = Binding {
        allocation_generation: 3,
        ..b5()
    };
    assert_eq!(crc(&with(&b3.bytes(), &f.bitmap_a)), 0xc7f6_6acc);
    let m1: Vec<u8> = (0..400).map(|i| (i % 200) as u8).chain([0; 96]).collect();
    let m2 = [0u8; 496];
    let (e1, e2) = (embed(&m1, !0, !0), embed(&m2, !0, !0));
    assert_eq!(crc(&with(&binding, &e1)), 0x375e_ebf1);
    assert_eq!(crc(&with(&binding, &e2)), 0x375e_ebf1);
    assert_eq!(
        crc(&with(&binding, &embed(&m1, 0x1234_5678, 0))),
        0x6519_1d4f
    );
    assert_eq!(
        crc(&with(&binding, &embed(&m2, 0x1234_5678, 0))),
        0x6519_1d4f
    );
    let mut damaged = e1;
    damaged[1499] ^= 1;
    assert_eq!(crc(&with(&binding, &damaged)), 0x27af_b0ea);
    let suffix: Vec<u8> = (0..37).collect();
    for block in [&f.bitmap_a, &f.bitmap_b] {
        let mut message = b"pre".to_vec();
        message.extend_from_slice(block);
        message.extend_from_slice(&suffix);
        assert_eq!(crc(&message), 0x0b4a_5b2e);
    }

    // C8: XXH64 of the binding and the block as one message, seed 0.
    for (block, digest, bytes) in [
        (
            &f.bitmap_a,
            0x60a3_f719_6c40_34ca_u64,
            [0xca, 0x34, 0x40, 0x6c, 0x19, 0xf7, 0xa3, 0x60],
        ),
        (
            &f.bitmap_b,
            0xd6fe_78ff_2103_2308,
            [0x08, 0x23, 0x03, 0x21, 0xff, 0x78, 0xfe, 0xd6],
        ),
        (
            &leaf_a_c2,
            0x1644_1074_1360_71ea,
            [0xea, 0x71, 0x60, 0x13, 0x74, 0x10, 0x44, 0x16],
        ),
        (
            &e1,
            0xbab3_10b9_c0dc_0599,
            [0x99, 0x05, 0xdc, 0xc0, 0xb9, 0x10, 0xb3, 0xba],
        ),
        (
            &e2,
            0x7644_3710_fc10_ed86,
            [0x86, 0xed, 0x10, 0xfc, 0x10, 0x37, 0x44, 0x76],
        ),
        (
            &f.data,
            0x08d3_fc8d_7e6c_c0ec,
            [0xec, 0xc0, 0x6c, 0x7e, 0x8d, 0xfc, 0xd3, 0x08],
        ),
    ] {
        assert_eq!(b5().digest(block), digest);
        assert_eq!(xxh64(0, &with(&binding, block)), digest);
        assert_eq!(digest.to_le_bytes(), bytes);
    }
    let mut last = f.data;
    last[4095] ^= 0xff;
    assert_eq!(b5().digest(&last), 0xf905_5ff2_e101_6aeb);
    let mut first = f.data;
    first[0] ^= 1;
    assert_eq!(b5().digest(&first), 0xcb6c_409a_2931_da66);
}

#[test]
fn binding_fields_each_change_the_digest() {
    let f = fixtures();
    let mut volume = VOLUME;
    volume[0] = 1;
    for (binding, digest) in [
        (
            Binding {
                allocation_generation: 3,
                ..b5()
            },
            0x61f6_47c0_5b84_60ae_u64,
        ),
        (Binding { inode: 3, ..b5() }, 0xaf25_7604_1621_fdff),
        (
            Binding {
                inode_generation: 3,
                ..b5()
            },
            0xaaba_db48_bc7e_0446,
        ),
        (Binding { logical: 1, ..b5() }, 0x7a99_8412_6f9c_5239),
        (
            Binding {
                physical: 1030,
                ..b5()
            },
            0xfd23_9297_8cb4_df2b,
        ),
        (Binding { group: 2, ..b5() }, 0xd249_90f6_d7bd_a13d),
        (
            Binding {
                volume_id: volume,
                ..b5()
            },
            0xa8fa_8587_ba8c_af9e,
        ),
    ] {
        assert_eq!(binding.digest(&f.bitmap_a), digest);
    }
    let bytes = b5().bytes();
    assert_eq!(&bytes[..16], &VOLUME);
    assert_eq!(&bytes[16..24], &[1, 0, 0, 0, b'A', b'F', b'S', b'D']);
    assert_eq!(&bytes[48..56], &1029u64.to_le_bytes());
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Golden blocks for structures without published fixtures, the envelope
//! checks, and malformed input for every block type. Malformed blocks are
//! patched and resealed here, so each reaches the check it targets.

use super::fixtures::{self, Fixtures, metadata};
use super::support::*;
use astrafs_core::{
    Block,
    format2::{
        Context, Error, Field, Problem, Structure,
        anchor::Anchor,
        dir::{self, DIR_CAPACITY, DirEntry, DirLeaf},
        envelope::{
            self, Coverage, Envelope, Expect, Generation, MAX_INODE, Magic, MagicRule, Owner,
            Position,
        },
        free::{Bitmap, Summary, SummaryEntry},
        header::{Decoded, Features, VolumeHeader},
        inode::{FileType, InodeLeaf, InodeRecord, Timestamp, fork, mode},
        journal::{
            descriptor::{Descriptor, Entry, Header, Kind},
            image,
        },
        mapping::{EXTENT_CAPACITY, ExtentLeaf, InlineItems, Item, ItemSpec, MAX_LOGICAL, State},
        node::{InternalNode, NODE_CAPACITY, NodeEntry},
        orphan::{ORPHAN_CAPACITY, OrphanKind, OrphanLeaf, OrphanRecord},
        xxh64::xxh64,
    },
};

pub fn err(
    structure: Structure,
    address: u64,
    index: Option<u16>,
    field: Field,
    problem: Problem,
) -> Error {
    Error {
        structure,
        address: Some(address),
        index,
        field,
        problem,
    }
}

pub fn patch(base: &Block, change: impl FnOnce(&mut Block)) -> Block {
    let mut block = *base;
    change(&mut block);
    reseal(&mut block);
    block
}

pub fn anchor() -> Anchor {
    Anchor {
        inode_root: 1035,
        inode_root_level: 0,
        orphan_root: 1032,
        orphan_root_level: 0,
        quota_root: 0,
        quota_root_level: 0,
        next_inode: 7,
        inodes: 6,
        directories: 1,
        free_blocks: 31_195,
        reserve_blocks: 512,
    }
}

pub fn anchor_block(value: &Anchor) -> Block {
    let mut out = [0; 4096];
    value.encode(5, &ctx(), &mut out).unwrap();
    out
}

const ORPHANS: [OrphanRecord; 3] = [
    OrphanRecord {
        inode: 3,
        kind: OrphanKind::Unlinked,
        cursor: 0,
    },
    OrphanRecord {
        inode: 5,
        kind: OrphanKind::Truncate,
        cursor: 7,
    },
    OrphanRecord {
        inode: 6,
        kind: OrphanKind::Both,
        cursor: 1,
    },
];

fn orphan_expect() -> Expect {
    tree(Magic::Orphan, 0, 1032, Owner::Group, 5)
}

pub fn orphan_block(records: &[OrphanRecord]) -> Result<Block, Error> {
    let mut out = [0; 4096];
    OrphanLeaf::encode(
        &envelope(Magic::Orphan, 1032, 5),
        records,
        &orphan_expect(),
        &ctx(),
        &mut out,
    )?;
    Ok(out)
}

pub const ROOT: Owner = Owner::Inode {
    number: 1,
    generation: 1,
};
pub const FILE: Owner = Owner::Inode {
    number: 2,
    generation: 2,
};

fn dir_expect() -> Expect {
    tree(Magic::Directory, 0, 1033, ROOT, 5)
}

fn dir_names() -> Vec<DirEntry<'static>> {
    let mut entries: Vec<_> = [
        (&b"a"[..], 2, 8),
        (b"hello.txt", 3, 10),
        (b"zz", 4, 2),
        (b"sub", 5, 1),
    ]
    .into_iter()
    .map(|(name, inode, kind)| DirEntry {
        key: dir::entry_key(&HASH_KEY, name, 0).unwrap(),
        inode,
        kind,
        name,
    })
    .collect();
    entries.sort_by_key(|e| e.key);
    entries
}

pub fn dir_block(entries: &[DirEntry<'_>]) -> Result<Block, Error> {
    let mut out = [0; 4096];
    DirLeaf::encode(
        &owned(Magic::Directory, 1033, 5, 1, 1),
        entries,
        &dir_expect(),
        &ctx(),
        &mut out,
    )?;
    Ok(out)
}

fn extent_expect() -> Expect {
    tree(Magic::Extent, 0, 1034, FILE, 5)
}

fn extent_with(items: &[ItemSpec<'_>], context: &Context) -> Result<Block, Error> {
    let mut out = [0; 4096];
    ExtentLeaf::encode(
        &owned(Magic::Extent, 1034, 5, 2, 2),
        items,
        &extent_expect(),
        context,
        &mut out,
    )?;
    Ok(out)
}

fn written(logical: u64, physical: u64, blocks: u32) -> Item {
    Item {
        logical,
        physical,
        blocks,
        state: State::Written,
        allocation_generation: 5,
        data_generation: 5,
    }
}

fn unwritten(logical: u64, physical: u64, blocks: u32) -> Item {
    Item {
        state: State::Unwritten,
        data_generation: 0,
        ..written(logical, physical, blocks)
    }
}

/// The densest leaf: seven 64-block items and one 11-block item.
pub fn dense_extent_block() -> Block {
    let digests: Vec<Vec<u64>> = (0..8u64)
        .map(|i| {
            let n = if i < 7 { 64 } else { 11 };
            (0..n).map(|j| ((i + 1) << 32) | j).collect()
        })
        .collect();
    let items: Vec<_> = (0..8u64)
        .map(|i| ItemSpec {
            item: written(64 * i, 2000 + 64 * i, digests[i as usize].len() as u32),
            digests: &digests[i as usize],
        })
        .collect();
    extent_with(&items, &ctx()).unwrap()
}

pub fn summary_block() -> Block {
    let mut out = [0; 4096];
    let entry = SummaryEntry {
        free: 31_195,
        longest: 30_723,
    };
    Summary::encode(0, &[entry], 5, &ctx(), &mut out).unwrap();
    out
}

fn fork_of(items: &[ItemSpec<'_>]) -> ([u8; 112], u16) {
    let mut fork = [0; 112];
    let used = InlineItems::pack(items, true, &mut fork).unwrap();
    (fork, used as u16)
}

fn bytes_fork(bytes: &[u8]) -> ([u8; 112], u16) {
    let mut fork = [0; 112];
    fork[..bytes.len()].copy_from_slice(bytes);
    (fork, bytes.len() as u16)
}

/// The six records of the mixed leaf. Record 2's first inline item was last
/// written by `data_generation`.
pub fn mixed_records(data_generation: u64) -> Vec<InodeRecord> {
    let digest = [xxh64(0, &[&b5_bytes()[..], &data()[..]].concat())];
    let (inline, inline_used) = fork_of(&[
        ItemSpec {
            item: Item {
                data_generation,
                ..written(0, 1029, 1)
            },
            digests: &digest,
        },
        ItemSpec {
            item: Item {
                allocation_generation: 4,
                ..unwritten(5, 3000, 2)
            },
            digests: &[],
        },
    ]);
    let (long_link, long_used) = fork_of(&[ItemSpec {
        item: Item {
            allocation_generation: 3,
            data_generation: 4,
            ..written(0, 1040, 1)
        },
        digests: &[0x1122_3344_5566_7788],
    }]);
    let (tree_root, _) = bytes_fork(&1033u64.to_le_bytes());
    let (target, target_used) = bytes_fork(b"target");
    let time = |seconds, nanoseconds| Timestamp {
        seconds,
        nanoseconds,
    };
    vec![
        InodeRecord {
            number: 1,
            generation: 1,
            mode: mode::S_IFDIR | 0o755,
            data_format: fork::TREE,
            links: 3,
            size: 4096,
            blocks: 1,
            atime: time(1_700_000_000, 1),
            mtime: time(-1, 999_999_999),
            ctime: time(0, 0),
            birth: time(5, 500),
            type_word: 1,
            data_bytes: 16,
            fork: tree_root,
            ..InodeRecord::default()
        },
        InodeRecord {
            number: 2,
            generation: 2,
            mode: mode::S_IFREG | 0o644,
            data_format: fork::EXTENTS,
            links: 1,
            uid: 1000,
            gid: 1000,
            size: 3 * 4096,
            blocks: 3,
            data_bytes: inline_used,
            fork: inline,
            ..InodeRecord::default()
        },
        InodeRecord {
            number: 3,
            generation: 7,
            mode: mode::S_IFLNK | 0o777,
            data_format: fork::INLINE,
            links: 1,
            size: 6,
            data_bytes: target_used,
            fork: target,
            ..InodeRecord::default()
        },
        InodeRecord {
            number: 4,
            generation: 1,
            mode: mode::S_IFCHR | 0o600,
            links: 1,
            type_word: 1 | 3 << 32,
            ..InodeRecord::default()
        },
        InodeRecord {
            number: 5,
            generation: 1,
            mode: mode::S_IFIFO | 0o644,
            links: 1,
            change: 9,
            ..InodeRecord::default()
        },
        InodeRecord {
            number: 6,
            generation: 1,
            mode: mode::S_IFLNK | 0o777,
            data_format: fork::EXTENTS,
            links: 1,
            size: 200,
            blocks: 1,
            data_bytes: long_used,
            fork: long_link,
            ..InodeRecord::default()
        },
    ]
}

fn b5_bytes() -> [u8; 64] {
    astrafs_core::format2::mapping::Binding {
        volume_id: VOLUME,
        group: 1,
        inode: 2,
        inode_generation: 2,
        logical: 0,
        physical: 1029,
        allocation_generation: 5,
    }
    .bytes()
}

pub fn inode_expect(generation: u64) -> Expect {
    tree(Magic::Inode, 0, 1035, Owner::Group, generation)
}

pub fn inode_block(
    records: &[InodeRecord],
    generation: u64,
    context: &Context,
) -> Result<Block, Error> {
    let mut out = [0; 4096];
    InodeLeaf::encode(
        &envelope(Magic::Inode, 1035, generation),
        records,
        &inode_expect(generation),
        context,
        &mut out,
    )?;
    Ok(out)
}

/// Transaction 7: the image of the mixed leaf, and its data-check descriptor
/// with a hybrid data image of block 1029.
pub fn data_check_transaction() -> (Block, Block) {
    let image = inode_block(&mixed_records(7), 7, &ctx()).unwrap();
    let header = Header {
        position: 5,
        sequence: 7,
        chain: 0x1122_3344,
        data_check: true,
        data_count: 1,
        epoch: 1,
    };
    let entries = [
        metadata(1035, stored(&image)),
        Entry {
            home: 1029,
            checksum: crc(&data()),
            kind: Kind::Data,
        },
    ];
    let mut out = [0; 4096];
    Descriptor::encode(&header, &entries, &ctx(), &mut out).unwrap();
    (image, out)
}

pub struct Goldens {
    pub anchor: Block,
    pub orphan_leaf: Block,
    pub dir_leaf: Block,
    pub extent_leaf_dense: Block,
    pub summary: Block,
    pub inode_leaf_mixed: Block,
    pub inode_leaf_image: Block,
    pub descriptor_data_check: Block,
}

pub fn goldens() -> Goldens {
    let (image, descriptor) = data_check_transaction();
    Goldens {
        anchor: anchor_block(&anchor()),
        orphan_leaf: orphan_block(&ORPHANS).unwrap(),
        dir_leaf: dir_block(&dir_names()).unwrap(),
        extent_leaf_dense: dense_extent_block(),
        summary: summary_block(),
        inode_leaf_mixed: inode_block(&mixed_records(5), 5, &ctx()).unwrap(),
        inode_leaf_image: image,
        descriptor_data_check: descriptor,
    }
}

#[test]
fn goldens_match_the_independent_encoder() {
    let g = goldens();
    for (name, block, hash) in [
        (
            "anchor",
            &g.anchor,
            "e50a7128c23f7f110a5fb9ac6344f2d5d107735e28ad1f5ab616aef52ec998b6",
        ),
        (
            "orphan_leaf",
            &g.orphan_leaf,
            "5ad53a09483e7dd7932e4e7572a529b5f19900e8b271cc199086f7c85147cca0",
        ),
        (
            "dir_leaf",
            &g.dir_leaf,
            "4f1ffc9a37a9a1adee6e14ac821abd739bef73dbd7a3db81d1c3eaa1486a908a",
        ),
        (
            "extent_leaf_dense",
            &g.extent_leaf_dense,
            "c9913db23c39ff56d39f5e4905164c60d3f03424e4dae564d6a0ad3ab2269b1b",
        ),
        (
            "summary",
            &g.summary,
            "3a8c59c565b8a65a419ac2ed2714849d3dee3fd1821c216bb8937a555108b100",
        ),
        (
            "inode_leaf_mixed",
            &g.inode_leaf_mixed,
            "7c3c8c7cadd9b1396a07288c4df915f66706a4d2ce82b85d230176bb0ef9dbc7",
        ),
        (
            "inode_leaf_image",
            &g.inode_leaf_image,
            "03d802e582872d95992057d6eff2122ed52c415df373c0be5c524fe5b99d1358",
        ),
        (
            "descriptor_data_check",
            &g.descriptor_data_check,
            "31e9ec4a39135fa988b7fbc108f8f3a38e737380c9f294956673ad5506969ddf",
        ),
    ] {
        assert_eq!(sha256(block), hash, "{name}");
        dump(name, block);
    }
}

#[test]
fn golden_bytes_at_known_offsets() {
    let g = goldens();
    // Anchor: inode root, orphan root and counts.
    assert_eq!(&g.anchor[64..72], &1035u64.to_le_bytes());
    assert_eq!(&g.anchor[80..88], &1032u64.to_le_bytes());
    assert_eq!(
        &g.anchor[96..136],
        &[
            7, 0, 0, 0, 0, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0xdb, 0x79, 0,
            0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0
        ]
    );
    // Orphan record 1: inode 5, kind 2, cursor 7.
    assert_eq!(
        &g.orphan_leaf[96..128],
        &[
            5, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0
        ]
    );
    assert_eq!(
        u16::from_le_bytes([g.orphan_leaf[38], g.orphan_leaf[39]]),
        3
    );

    // The dense leaf: 4,024 of 4,028 body bytes, 459 blocks, 4 spare bytes.
    let leaf = ExtentLeaf::decode(&g.extent_leaf_dense, &extent_expect(), &ctx()).unwrap();
    assert_eq!(leaf.len(), 8);
    let items: Vec<_> = (0..8).map(|i| leaf.item(i, &ctx()).unwrap()).collect();
    assert_eq!(
        items
            .iter()
            .map(|i| u64::from(i.item().blocks))
            .sum::<u64>(),
        459
    );
    assert_eq!(
        items.iter().map(|i| 12 + i.payload().len()).sum::<usize>(),
        4024
    );
    assert_eq!(items[0].payload_offset(), 4092 - 544);
    assert_eq!(items[7].payload_offset(), 164);
    assert!(g.extent_leaf_dense[160..164].iter().all(|&b| b == 0));
    // Slotted digest offsets are payload-relative: [32 + 8j, 40 + 8j).
    assert_eq!(items[0].digest_offset(0), Some(3580));
    assert_eq!(items[0].digest_offset(63), Some(3580 + 8 * 63));
    assert_eq!(items[0].digest_offset(64), None);
    assert_eq!(items[7].digest_offset(10), Some(164 + 32 + 80));
    assert_eq!(&g.extent_leaf_dense[3580..3588], &[0, 0, 0, 0, 1, 0, 0, 0]);
    assert_eq!(items[7].digest(10), Some(8 << 32 | 10));
    assert_eq!(
        &g.extent_leaf_dense[64..76],
        &[0, 0, 0, 0, 0, 0, 0, 0, 0xdc, 0x0d, 0x20, 0x02]
    );

    // Inline digest offset: record 2 is slot 1, its fork at 456, the item
    // payload after the 8-byte key at 464 and digest 0 at 496. The payload
    // is the published expected item.
    let mixed = InodeLeaf::decode(&g.inode_leaf_mixed, &inode_expect(5), &ctx()).unwrap();
    let inline = mixed.inline_items(1, &ctx()).unwrap();
    assert_eq!(inline.len(), 2);
    let first = inline.item(0, &ctx()).unwrap();
    assert_eq!(
        (first.payload_offset(), first.digest_offset(0)),
        (464, Some(496))
    );
    assert_eq!(
        &g.inode_leaf_mixed[464..504],
        &[
            5, 4, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0, 0,
            0, 0, 0, 0xec, 0xc0, 0x6c, 0x7e, 0x8d, 0xfc, 0xd3, 0x08
        ]
    );
    assert_eq!(
        sha256(&g.inode_leaf_mixed[464..504]),
        "33b2147ff2d8f1d461b3f850489317181ddf8eba71bfd1e0370ede4ae39b371e"
    );
    let second = inline.item(1, &ctx()).unwrap();
    assert_eq!(
        (second.payload_offset(), second.item().state),
        (512, State::Unwritten)
    );
    assert_eq!(second.digest_offset(0), None);
    assert_eq!(
        &g.inode_leaf_mixed[64 + 256 * 2 + 136..64 + 256 * 2 + 142],
        b"target"
    );

    // Directory keys are bucket << 7 with slot 0.
    let leaf = DirLeaf::decode(&g.dir_leaf, &dir_expect(), &ctx()).unwrap();
    assert_eq!(leaf.check_keys(&HASH_KEY), Ok(()));
    let names: Vec<_> = (0..4).map(|i| leaf.entry(i).unwrap()).collect();
    assert!(
        names
            .iter()
            .all(|e| e.key & 0x7f == 0 && e.key < dir::KEY_LIMIT)
    );
    assert_eq!(
        names.iter().map(|e| e.name.len()).sum::<usize>(),
        1 + 9 + 2 + 3
    );

    // Summary entry: bitmap A has 31,195 free blocks, longest run 30,723.
    assert_eq!(&g.summary[64..68], &[0xdb, 0x79, 0x03, 0x78]);
    let (_, descriptor) = data_check_transaction();
    assert_eq!(
        &descriptor[64..80],
        &[0x44, 0x33, 0x22, 0x11, 1, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0, 0]
    );
    assert_eq!(
        &descriptor[96..109],
        &[0x05, 0x04, 0, 0, 0, 0, 0, 0, 0x43, 0xb6, 0x96, 0xed, 2]
    );
}

#[test]
fn goldens_decode_to_their_values() {
    let g = goldens();
    let c = ctx();
    assert_eq!(
        Anchor::decode(&g.anchor, Generation::Exactly(5), &c),
        Ok(anchor())
    );
    let orphans = OrphanLeaf::decode(&g.orphan_leaf, &orphan_expect(), &c).unwrap();
    assert_eq!(
        (0..3)
            .map(|i| orphans.record(i).unwrap())
            .collect::<Vec<_>>(),
        ORPHANS
    );
    let dir = DirLeaf::decode(&g.dir_leaf, &dir_expect(), &c).unwrap();
    assert_eq!(
        (0..4).map(|i| dir.entry(i).unwrap()).collect::<Vec<_>>(),
        dir_names()
    );
    let mixed = InodeLeaf::decode(&g.inode_leaf_mixed, &inode_expect(5), &c).unwrap();
    let records: Vec<_> = (0..6).map(|i| mixed.record(i).unwrap()).collect();
    assert_eq!(records, mixed_records(5));
    let types: Vec<_> = records.iter().map(|r| r.file_type().unwrap()).collect();
    use FileType::*;
    assert_eq!(
        types,
        [Directory, Regular, Symlink, CharDevice, Fifo, Symlink]
    );
    assert_eq!(records[3].device(), Ok((1, 3)));
    let link = mixed.inline_items(5, &c).unwrap().item(0, &c).unwrap();
    assert_eq!(
        (
            link.item().allocation_generation,
            link.item().data_generation
        ),
        (3, 4)
    );
    let summary = Summary::decode(&g.summary, 1028, Generation::Exactly(5), &c).unwrap();
    let f = fixtures::fixtures();
    let bitmap_a = Bitmap::decode(&f.bitmap_a, 1027, Generation::Exactly(5), &c).unwrap();
    assert_eq!(summary.compare(&bitmap_a), Ok(()));
    assert_eq!(
        bitmap_a.summary(),
        SummaryEntry {
            free: 31_195,
            longest: 30_723
        }
    );
    // Bitmap B's longest run is 30,223: a comparison, not a rebuild.
    let bitmap_b = Bitmap::decode(&f.bitmap_b, 1027, Generation::Exactly(5), &c).unwrap();
    assert_eq!(
        summary.compare(&bitmap_b),
        Err(err(
            Structure::Summary,
            1028,
            Some(0),
            Field::LongestRun,
            Problem::Recomputed {
                stored: 31_195 << 16 | 30_723,
                computed: 31_195 << 16 | 30_223
            }
        ))
    );
}

/// A decoder's verdict on one block.
type Accepts = Box<dyn Fn(&Block) -> bool>;

/// Every golden and fixture, with the decoder that must refuse any change.
fn decoders(f: &Fixtures, g: &Goldens) -> Vec<(&'static str, Block, Accepts)> {
    let c = ctx();
    let header = {
        let mut out = [0; 4096];
        volume_header(DATA_CHECK).encode(0, &mut out).unwrap();
        out
    };
    vec![
        (
            "header",
            header,
            Box::new(|b: &Block| VolumeHeader::decode(b, 0).is_ok()),
        ),
        (
            "anchor",
            g.anchor,
            Box::new(move |b: &Block| Anchor::decode(b, Generation::Exactly(5), &c).is_ok()),
        ),
        (
            "orphan",
            g.orphan_leaf,
            Box::new(move |b: &Block| OrphanLeaf::decode(b, &orphan_expect(), &c).is_ok()),
        ),
        (
            "dir",
            g.dir_leaf,
            Box::new(move |b: &Block| DirLeaf::decode(b, &dir_expect(), &c).is_ok()),
        ),
        (
            "extent",
            g.extent_leaf_dense,
            Box::new(move |b: &Block| ExtentLeaf::decode(b, &extent_expect(), &c).is_ok()),
        ),
        (
            "summary",
            g.summary,
            Box::new(move |b: &Block| Summary::decode(b, 1028, Generation::Exactly(5), &c).is_ok()),
        ),
        (
            "mixed",
            g.inode_leaf_mixed,
            Box::new(move |b: &Block| InodeLeaf::decode(b, &inode_expect(5), &c).is_ok()),
        ),
        (
            "full leaf",
            f.full_leaf,
            Box::new(move |b: &Block| {
                InodeLeaf::decode(b, &tree(Magic::Inode, 0, 1030, Owner::Group, 5), &c).is_ok()
            }),
        ),
        (
            "node",
            f.internal_node,
            Box::new(move |b: &Block| {
                InternalNode::decode(b, &tree(Magic::Inode, 1, 1031, Owner::Group, 5), &c).is_ok()
            }),
        ),
        (
            "bitmap",
            f.bitmap_a,
            Box::new(move |b: &Block| Bitmap::decode(b, 1027, Generation::Exactly(5), &c).is_ok()),
        ),
        (
            "descriptor",
            g.descriptor_data_check,
            Box::new(move |b: &Block| Descriptor::decode(b, 5, Generation::Exactly(7), &c).is_ok()),
        ),
    ]
}

#[test]
fn single_bit_flips_are_refused() {
    let (f, g) = (fixtures::fixtures(), goldens());
    for (name, block, accepts) in decoders(&f, &g) {
        assert!(accepts(&block), "{name}");
        for i in 0..4096 {
            // One bit per byte, and every bit of the masked record CRC
            // fields, which only C4 or the zero rule can catch.
            let masked_field = (316..4092).contains(&i) && (i - 316) % 256 < 4;
            let bits = if masked_field { 0..8 } else { i % 8..i % 8 + 1 };
            for bit in bits {
                let mut changed = block;
                changed[i] ^= 1 << bit;
                assert!(!accepts(&changed), "{name}: byte {i} bit {bit}");
            }
        }
    }
}

#[test]
fn envelope_checks_in_order() {
    use Field as F;
    let f = fixtures::fixtures();
    let c = ctx();
    let e = |field, problem| Err(err(Structure::Envelope, 1027, None, field, problem));
    let check = |block: &Block| Bitmap::decode(block, 1027, Generation::AtMost(5), &c).map(|_| ());
    let bm = f.bitmap_a;
    let raw = |bytes: &[u8; 8]| u64::from_le_bytes(*bytes);
    assert_eq!(
        check(&patch(&bm, |b| b[4..8].copy_from_slice(b"ZZZZ"))),
        e(
            F::Magic,
            Problem::Unknown {
                value: raw(b"AFS2ZZZZ")
            }
        )
    );
    assert_eq!(
        check(&patch(&bm, |b| b[4..8].copy_from_slice(b"SUMM"))),
        e(
            F::Magic,
            Problem::Expected {
                expected: raw(b"AFS2BMAP"),
                actual: raw(b"AFS2SUMM")
            }
        )
    );
    assert_eq!(
        check(&patch(&bm, |b| b[8] = 4)),
        e(
            F::Address,
            Problem::Expected {
                expected: 1027,
                actual: 1028
            }
        )
    );
    assert_eq!(
        check(&patch(&bm, |b| b[23] = 9)),
        e(
            F::VolumeId,
            Problem::Identity {
                expected: VOLUME,
                actual: [0, 1, 2, 3, 4, 5, 6, 9, 8, 9, 10, 11, 12, 13, 14, 15]
            }
        )
    );
    assert_eq!(
        check(&patch(&bm, |b| b[32] = 2)),
        e(
            F::Group,
            Problem::Expected {
                expected: 1,
                actual: 2
            }
        )
    );
    assert_eq!(
        check(&patch(&bm, |b| b[36] = 1)),
        e(
            F::Level,
            Problem::Range {
                min: 0,
                max: 0,
                actual: 1
            }
        )
    );
    assert_eq!(
        check(&patch(&bm, |b| b[37] = 1)),
        e(
            F::Flags,
            Problem::Expected {
                expected: 0,
                actual: 1
            }
        )
    );
    assert_eq!(
        check(&patch(&bm, |b| b[38] = 1)),
        e(
            F::Count,
            Problem::Range {
                min: 0,
                max: 0,
                actual: 1
            }
        )
    );
    assert_eq!(
        check(&patch(&bm, |b| b[40] = 1)),
        e(
            F::Owner,
            Problem::Expected {
                expected: 0,
                actual: 1
            }
        )
    );
    assert_eq!(
        check(&patch(&bm, |b| b[48] = 0)),
        e(
            F::Generation,
            Problem::Range {
                min: 1,
                max: 5,
                actual: 0
            }
        )
    );
    assert_eq!(
        check(&patch(&bm, |b| b[48] = 6)),
        e(
            F::Generation,
            Problem::Range {
                min: 1,
                max: 5,
                actual: 6
            }
        )
    );
    assert_eq!(
        check(&patch(&bm, |b| b[56] = 1)),
        e(
            F::OwnerGeneration,
            Problem::Expected {
                expected: 0,
                actual: 1
            }
        )
    );
    // Two faults: magic before address.
    assert_eq!(
        check(&patch(&bm, |b| {
            b[4] = b'Q';
            b[8] = 9
        }))
        .unwrap_err()
        .field,
        F::Magic
    );
    // A bitmap sealed with C3 is refused even though C3 matches.
    let mut c3 = bm;
    c3[4092..].copy_from_slice(&masked(&bm).to_le_bytes());
    assert_eq!(
        masked(&bm),
        crc(&bm[..4092]),
        "no record CRC field is nonzero"
    );
    assert_eq!(
        check(&c3),
        Ok(()),
        "the values coincide when the masked bytes are zero"
    );
    let mut c3 = patch(&bm, |b| b[316] = 0xff);
    let value = masked(&c3);
    c3[4092..].copy_from_slice(&value.to_le_bytes());
    assert!(matches!(
        check(&c3),
        Err(Error {
            field: F::Checksum,
            problem: Problem::OtherCoverage { .. },
            ..
        })
    ));

    // Address outside the group, with a matching stored address.
    let far = patch(&bm, |b| put64(b, 8, 40_000));
    assert_eq!(
        Bitmap::decode(&far, 40_000, Generation::AtMost(5), &c).map(|_| ()),
        Err(err(
            Structure::Envelope,
            40_000,
            None,
            F::Address,
            Problem::Range {
                min: 2,
                max: 32_225,
                actual: 40_000
            }
        ))
    );
    // Reserved magics are refused, whatever the caller expects.
    let xattr = patch(&f.leaf_a, |b| b[4..8].copy_from_slice(b"XATT"));
    let loggable = Expect {
        magic: MagicRule::Loggable,
        address: 1030,
        owner: Owner::TypeRule,
        generation: Generation::Exactly(5),
        position: Position::Unknown,
    };
    assert_eq!(
        envelope::check(&xattr, &loggable, &c),
        Err(err(
            Structure::Envelope,
            1030,
            None,
            F::Magic,
            Problem::Unsupported {
                value: raw(b"AFS2XATT")
            }
        ))
    );
    let quota = patch(&f.bitmap_a, |b| b[4..8].copy_from_slice(b"QUOT"));
    assert!(matches!(
        envelope::check(
            &quota,
            &Expect::group(Magic::Quota, 1027, Generation::AtMost(5)),
            &c
        ),
        Err(Error {
            problem: Problem::Unsupported { .. },
            ..
        })
    ));
    // A tail is not loggable.
    let tail = fixtures::fixtures().tail;
    let as_image = Expect {
        address: 3,
        ..loggable
    };
    assert_eq!(
        envelope::check(&tail, &as_image, &c).unwrap_err().field,
        F::Magic
    );
}

#[test]
fn tree_envelopes_levels_counts_and_owners() {
    use Field as F;
    let f = fixtures::fixtures();
    let g = goldens();
    let c = ctx();
    let node = f.internal_node;
    let node_at =
        |expect: &Expect, block: &Block| InternalNode::decode(block, expect, &c).map(|_| ());
    let e = |address, field, problem| Err(err(Structure::Envelope, address, None, field, problem));
    let mut deep = tree(Magic::Inode, 8, 1031, Owner::Group, 5);
    assert_eq!(
        node_at(&deep, &patch(&node, |b| b[36] = 8)),
        e(
            1031,
            F::Level,
            Problem::Range {
                min: 0,
                max: 7,
                actual: 8
            }
        )
    );
    deep = tree(Magic::Inode, 2, 1031, Owner::Group, 5);
    assert_eq!(
        node_at(&deep, &node),
        e(
            1031,
            F::Level,
            Problem::Expected {
                expected: 2,
                actual: 1
            }
        )
    );
    // Wrong level selects the other coverage: a leaf read as a node.
    assert!(matches!(
        node_at(&tree(Magic::Inode, 1, 1030, Owner::Group, 5), &f.leaf_a),
        Err(Error {
            problem: Problem::OtherCoverage { .. },
            ..
        })
    ));
    let root = Expect {
        position: Position::Root,
        ..tree(Magic::Inode, 1, 1031, Owner::Group, 5)
    };
    assert_eq!(node_at(&root, &node), Ok(()));
    let one = patch(&node, |b| {
        b[38] = 1;
        b[80..320].fill(0)
    });
    assert_eq!(
        node_at(&root, &one),
        e(
            1031,
            F::Count,
            Problem::Range {
                min: 2,
                max: 251,
                actual: 1
            }
        )
    );
    let non_root = Expect {
        position: Position::NonRoot,
        ..root
    };
    assert_eq!(node_at(&non_root, &one), Ok(()));
    let zero = patch(&node, |b| {
        b[38] = 0;
        b[64..320].fill(0)
    });
    assert_eq!(
        node_at(&non_root, &zero),
        e(
            1031,
            F::Count,
            Problem::Range {
                min: 1,
                max: 251,
                actual: 0
            }
        )
    );
    // Leaves: a root leaf may be empty, other leaves may not.
    let empty = fixtures::leaf(&[], 5);
    let leaf_at = |position| {
        InodeLeaf::decode(
            &empty,
            &Expect {
                position,
                ..tree(Magic::Inode, 0, 1030, Owner::Group, 5)
            },
            &c,
        )
        .map(|_| ())
    };
    assert_eq!(leaf_at(Position::Root), Ok(()));
    assert_eq!(
        leaf_at(Position::NonRoot),
        e(
            1030,
            F::Count,
            Problem::Range {
                min: 1,
                max: 15,
                actual: 0
            }
        )
    );
    let sixteen = patch(&f.full_leaf, |b| b[38] = 16);
    assert_eq!(
        InodeLeaf::decode(&sixteen, &tree(Magic::Inode, 0, 1030, Owner::Group, 5), &c).map(|_| ()),
        e(
            1030,
            F::Count,
            Problem::Range {
                min: 0,
                max: 15,
                actual: 16
            }
        )
    );

    // Per-inode owners.
    let dir = |expect: &Expect, block: &Block| DirLeaf::decode(block, expect, &c).map(|_| ());
    let other = tree(
        Magic::Directory,
        0,
        1033,
        Owner::Inode {
            number: 9,
            generation: 1,
        },
        5,
    );
    assert_eq!(
        dir(&other, &g.dir_leaf),
        e(
            1033,
            F::Owner,
            Problem::Expected {
                expected: 9,
                actual: 1
            }
        )
    );
    let regen = tree(
        Magic::Directory,
        0,
        1033,
        Owner::Inode {
            number: 1,
            generation: 4,
        },
        5,
    );
    assert_eq!(
        dir(&regen, &g.dir_leaf),
        e(
            1033,
            F::OwnerGeneration,
            Problem::Expected {
                expected: 4,
                actual: 1
            }
        )
    );
    let type_rule = tree(Magic::Directory, 0, 1033, Owner::TypeRule, 5);
    assert_eq!(dir(&type_rule, &g.dir_leaf), Ok(()));
    assert_eq!(
        dir(&type_rule, &patch(&g.dir_leaf, |b| b[40] = 0)),
        e(
            1033,
            F::Owner,
            Problem::Range {
                min: 1,
                max: MAX_INODE,
                actual: 0
            }
        )
    );
    assert_eq!(
        dir(&type_rule, &patch(&g.dir_leaf, |b| b[56] = 0)),
        e(1033, F::OwnerGeneration, Problem::Zero)
    );
    assert_eq!(
        dir(
            &tree(Magic::Directory, 0, 1033, Owner::Group, 5),
            &g.dir_leaf
        ),
        e(
            1033,
            F::Owner,
            Problem::Expected {
                expected: 0,
                actual: 1
            }
        )
    );
    // Exact generation.
    let exact = Expect {
        generation: Generation::Exactly(4),
        ..dir_expect()
    };
    assert_eq!(
        dir(&exact, &g.dir_leaf),
        e(
            1033,
            F::Generation,
            Problem::Expected {
                expected: 4,
                actual: 5
            }
        )
    );
}

/// A two-group volume, for wrong-context checks.
fn second_group() -> Context {
    let header = VolumeHeader {
        blocks: 2 * BLOCKS,
        groups: 2,
        ..volume_header(DATA_CHECK)
    };
    let mut block = [0; 4096];
    let decoded: Decoded = header.encode(0, &mut block).unwrap();
    Context::new(&decoded, 2).unwrap()
}

#[test]
fn wrong_context_is_refused() {
    let f = fixtures::fixtures();
    let mut other = ctx();
    other.volume_id[15] = 0xee;
    assert_eq!(
        Bitmap::decode(&f.bitmap_a, 1027, Generation::Exactly(5), &other)
            .unwrap_err()
            .field,
        Field::VolumeId,
        "the first 8 bytes agree; all 16 are compared"
    );
    let two = second_group();
    assert_eq!(
        Bitmap::decode(&f.bitmap_a, 1027, Generation::Exactly(5), &two).map(|_| ()),
        Err(err(
            Structure::Envelope,
            1027,
            None,
            Field::Group,
            Problem::Expected {
                expected: 2,
                actual: 1
            }
        ))
    );
    // Without the digest features, digests make the payload too long.
    let plain = context(PLAIN);
    let g = goldens();
    assert_eq!(
        ExtentLeaf::decode(&g.extent_leaf_dense, &extent_expect(), &plain).map(|_| ()),
        Err(err(
            Structure::MappingItem,
            1034,
            Some(0),
            Field::SlotLength,
            Problem::Expected {
                expected: 32,
                actual: 544
            }
        ))
    );
    // The data-check flag needs the feature.
    let digests_only = context(DIGESTS);
    assert_eq!(
        Descriptor::decode(
            &g.descriptor_data_check,
            5,
            Generation::Exactly(7),
            &digests_only
        )
        .map(|_| ()),
        Err(err(
            Structure::Descriptor,
            5,
            None,
            Field::DescriptorFlags,
            Problem::Unsupported { value: 1 }
        ))
    );
}

#[test]
fn anchor_fields() {
    use Field as F;
    let base = anchor_block(&anchor());
    let c = ctx();
    let check = |change: fn(&mut Block)| {
        Anchor::decode(&patch(&base, change), Generation::Exactly(5), &c).map(|_| ())
    };
    let e = |field, problem| Err(err(Structure::Anchor, 2, None, field, problem));
    assert_eq!(
        check(|b| put64(b, 64, 1028)),
        e(
            F::InodeRoot,
            Problem::Range {
                min: 1029,
                max: 32_225,
                actual: 1028
            }
        )
    );
    assert_eq!(
        check(|b| put64(b, 64, 32_226)),
        e(
            F::InodeRoot,
            Problem::Range {
                min: 1029,
                max: 32_225,
                actual: 32_226
            }
        )
    );
    assert_eq!(
        check(|b| b[72] = 8),
        e(
            F::InodeRootLevel,
            Problem::Range {
                min: 0,
                max: 7,
                actual: 8
            }
        )
    );
    assert_eq!(
        check(|b| {
            put64(b, 80, 0);
            b[73] = 1
        }),
        e(
            F::OrphanRootLevel,
            Problem::Expected {
                expected: 0,
                actual: 1
            }
        )
    );
    assert_eq!(
        check(|b| put64(b, 80, 5)),
        e(
            F::OrphanRoot,
            Problem::Range {
                min: 1029,
                max: 32_225,
                actual: 5
            }
        )
    );
    assert_eq!(
        check(|b| b[74] = 1),
        e(
            F::QuotaRootLevel,
            Problem::Expected {
                expected: 0,
                actual: 1
            }
        )
    );
    assert_eq!(
        check(|b| put64(b, 88, 1040)),
        e(
            F::QuotaRoot,
            Problem::Expected {
                expected: 0,
                actual: 1040
            }
        )
    );
    assert_eq!(
        check(|b| b[79] = 1),
        e(F::Reserved, Problem::NonzeroReserved { offset: 79 })
    );
    assert_eq!(
        check(|b| put64(b, 96, 1)),
        e(
            F::NextInode,
            Problem::Range {
                min: 2,
                max: 1 << 56,
                actual: 1
            }
        )
    );
    assert_eq!(
        check(|b| put64(b, 96, (1 << 56) + 1)),
        e(
            F::NextInode,
            Problem::Range {
                min: 2,
                max: 1 << 56,
                actual: (1 << 56) + 1
            }
        )
    );
    assert_eq!(
        check(|b| put64(b, 104, 0)),
        e(
            F::Inodes,
            Problem::Range {
                min: 1,
                max: 6,
                actual: 0
            }
        )
    );
    assert_eq!(
        check(|b| put64(b, 104, 7)),
        e(
            F::Inodes,
            Problem::Range {
                min: 1,
                max: 6,
                actual: 7
            }
        )
    );
    assert_eq!(
        check(|b| put64(b, 112, 7)),
        e(
            F::Directories,
            Problem::Range {
                min: 1,
                max: 6,
                actual: 7
            }
        )
    );
    assert_eq!(
        check(|b| put64(b, 128, 32_224)),
        e(
            F::ReserveBlocks,
            Problem::Range {
                min: 0,
                max: 32_223,
                actual: 32_224
            }
        )
    );
    assert_eq!(check(|b| put64(b, 128, 32_223)), Ok(()));
    assert_eq!(
        check(|b| put64(b, 120, u64::MAX)),
        Ok(()),
        "the free count is advisory here"
    );
    assert_eq!(
        check(|b| b[136] = 1),
        e(F::Reserved, Problem::NonzeroReserved { offset: 136 })
    );
    assert_eq!(
        check(|b| b[4091] = 1),
        e(F::Reserved, Problem::NonzeroReserved { offset: 4091 })
    );
    // With QUOTA the quota root follows the orphan root's rule.
    let quota = Context {
        features: Features {
            ro_compat: 1,
            ..c.features
        },
        ..c
    };
    let rooted = patch(&base, |b| put64(b, 88, 1040));
    assert_eq!(
        Anchor::decode(&rooted, Generation::Exactly(5), &quota).map(|a| a.quota_root),
        Ok(1040)
    );
    // The encoder refuses what the decoder refuses, and leaves zeros.
    let mut out = [0xa5; 4096];
    assert!(
        Anchor {
            next_inode: 1,
            ..anchor()
        }
        .encode(5, &c, &mut out)
        .is_err()
    );
    assert!(out.iter().all(|&b| b == 0));
}

#[test]
fn internal_node_capacity_and_body() {
    use Field as F;
    let c = ctx();
    let node_env = Envelope {
        level: 1,
        ..envelope(Magic::Orphan, 1031, 5)
    };
    let expect = tree(Magic::Orphan, 1, 1031, Owner::Group, 5);
    let entries = |n: u64| {
        (0..n)
            .map(|i| NodeEntry {
                key: 10 * i,
                child: 1029 + i,
            })
            .collect::<Vec<_>>()
    };
    let mut out = [0; 4096];
    assert_eq!(
        InternalNode::encode(&node_env, &entries(251), &expect, &c, &mut out),
        Ok(())
    );
    assert_eq!(NODE_CAPACITY, 251);
    let full = out;
    let node = InternalNode::decode(&full, &expect, &c).unwrap();
    assert_eq!(
        (node.len(), node.entry(250).map(|e| e.child)),
        (251, Some(1279))
    );
    assert!(full[64 + 16 * 251..4092].iter().all(|&b| b == 0));
    assert_eq!(
        InternalNode::encode(&node_env, &entries(252), &expect, &c, &mut out),
        Err(Error {
            structure: Structure::InternalNode,
            address: Some(1031),
            index: None,
            field: F::Count,
            problem: Problem::Capacity {
                capacity: 251,
                actual: 252
            }
        })
    );
    let e = |index, field, problem| Err(err(Structure::InternalNode, 1031, index, field, problem));
    let check = |block: &Block| InternalNode::decode(block, &expect, &c).map(|_| ());
    assert_eq!(
        check(&patch(&full, |b| put64(b, 80, 0))),
        e(
            Some(1),
            F::Key,
            Problem::Order {
                previous: 0,
                actual: 0
            }
        )
    );
    assert_eq!(
        check(&patch(&full, |b| put64(b, 88, 1028))),
        e(
            Some(1),
            F::Child,
            Problem::Range {
                min: 1029,
                max: 32_225,
                actual: 1028
            }
        )
    );
    let short = patch(&full, |b| {
        b[38] = 250;
    });
    assert_eq!(
        check(&short),
        e(
            None,
            F::Reserved,
            Problem::NonzeroReserved {
                offset: 64 + 16 * 250
            }
        )
    );
    // Context check of key ranges from the parent.
    assert_eq!(node.check_range(0, None), Ok(()));
    assert_eq!(node.check_range(0, Some(2501)), Ok(()));
    assert_eq!(
        node.check_range(0, Some(2500)),
        e(
            Some(250),
            F::Key,
            Problem::Range {
                min: 0,
                max: 2499,
                actual: 2500
            }
        )
    );
    assert_eq!(
        node.check_range(5, None),
        e(
            Some(0),
            F::Key,
            Problem::Range {
                min: 5,
                max: u64::MAX,
                actual: 0
            }
        )
    );
}

#[test]
fn inode_records() {
    use Field as F;
    let c = ctx();
    let base = goldens().inode_leaf_mixed;
    // Change slot `slot`, recompute its C4 and the leaf's C3.
    let check = |slot: usize, change: &dyn Fn(&mut [u8])| {
        let mut block = base;
        change(&mut block[64 + 256 * slot..320 + 256 * slot]);
        reseal_record(&mut block, slot);
        reseal(&mut block);
        InodeLeaf::decode(&block, &inode_expect(5), &c).map(|_| ())
    };
    let r = |slot: u16, field, problem| {
        Err(err(
            Structure::InodeRecord,
            1035,
            Some(slot),
            field,
            problem,
        ))
    };
    let d =
        |slot: u16, field, problem| Err(err(Structure::DataFork, 1035, Some(slot), field, problem));
    assert_eq!(
        check(0, &|x| x[0..8].fill(0)),
        r(
            0,
            F::InodeNumber,
            Problem::Range {
                min: 1,
                max: MAX_INODE,
                actual: 0
            }
        )
    );
    assert_eq!(
        check(0, &|x| x[8..16].fill(0)),
        r(0, F::InodeGeneration, Problem::Zero)
    );
    assert_eq!(
        check(4, &|x| x[17] = 0x30),
        r(4, F::Mode, Problem::Unknown { value: 0o030_000 })
    );
    assert_eq!(
        check(1, &|x| x[17] = 0x41),
        r(1, F::DataForkFormat, Problem::Unknown { value: 1 }),
        "regular mode bits changed to a directory"
    );
    assert_eq!(
        check(0, &|x| x[17] = 0x81),
        r(
            0,
            F::Mode,
            Problem::Expected {
                expected: 0o040_000,
                actual: 0o100_000
            }
        )
    );
    assert_eq!(
        check(4, &|x| x[19] = 1),
        r(4, F::AttrForkFormat, Problem::Unsupported { value: 1 })
    );
    assert_eq!(
        check(4, &|x| x[32] = 1),
        r(
            4,
            F::ProjectId,
            Problem::Expected {
                expected: 0,
                actual: 1
            }
        )
    );
    assert_eq!(
        check(4, &|x| x[37] = 1),
        r(4, F::InodeFlags, Problem::Unknown { value: 0x100 })
    );
    assert_eq!(
        check(4, &|x| x[36] = 0x40),
        r(4, F::InodeFlags, Problem::Unsupported { value: 0x40 })
    );
    assert_eq!(
        check(4, &|x| x[36] = 0x80),
        r(4, F::InodeFlags, Problem::Unsupported { value: 0x80 })
    );
    assert_eq!(check(4, &|x| x[36] = 0x3f), Ok(()));
    assert_eq!(
        check(1, &|x| put64(x, 40, 1 << 63)),
        r(
            1,
            F::Size,
            Problem::Range {
                min: 0,
                max: (1 << 63) - 1,
                actual: 1 << 63
            }
        )
    );
    assert_eq!(
        check(1, &|x| put64(x, 48, 32_225)),
        r(
            1,
            F::Blocks,
            Problem::Range {
                min: 0,
                max: 32_224,
                actual: 32_225
            }
        )
    );
    assert_eq!(
        check(1, &|x| put32(x, 92, 1_000_000_000)),
        Err(err(
            Structure::InodeRecord,
            1035,
            Some(1),
            F::Nanoseconds,
            Problem::Range {
                min: 0,
                max: 999_999_999,
                actual: 1_000_000_000
            }
        ))
    );
    assert_eq!(
        check(4, &|x| x[120] = 8),
        r(4, F::AttrForkOffset, Problem::Unsupported { value: 8 })
    );
    assert_eq!(
        check(4, &|x| x[121] = 1),
        r(
            4,
            F::Reserved,
            Problem::NonzeroReserved {
                offset: 64 + 256 * 4 + 121
            }
        )
    );
    assert_eq!(
        check(1, &|x| put16(x, 122, 113)),
        r(
            1,
            F::DataForkBytes,
            Problem::Range {
                min: 0,
                max: 112,
                actual: 113
            }
        )
    );
    assert_eq!(
        check(4, &|x| put16(x, 124, 8)),
        r(
            4,
            F::AttrForkBytes,
            Problem::Expected {
                expected: 0,
                actual: 8
            }
        )
    );
    assert_eq!(
        check(4, &|x| x[130] = 1),
        r(
            4,
            F::Reserved,
            Problem::NonzeroReserved {
                offset: 64 + 256 * 4 + 130
            }
        )
    );
    assert_eq!(
        check(2, &|x| x[136 + 6] = b'!'),
        r(
            2,
            F::Reserved,
            Problem::NonzeroReserved {
                offset: 64 + 256 * 2 + 142
            }
        ),
        "bytes after bytes used"
    );
    assert_eq!(
        check(4, &|x| x[250] = 1),
        r(
            4,
            F::Reserved,
            Problem::NonzeroReserved {
                offset: 64 + 256 * 4 + 250
            }
        )
    );
    // The type table.
    assert_eq!(
        check(0, &|x| put32(x, 20, 1)),
        r(
            0,
            F::LinkCount,
            Problem::Range {
                min: 2,
                max: u64::from(u32::MAX),
                actual: 1
            }
        )
    );
    assert_eq!(
        check(0, &|x| put64(x, 40, 4097)),
        r(0, F::Size, Problem::Unknown { value: 4097 })
    );
    assert_eq!(
        check(0, &|x| put64(x, 112, 2)),
        r(
            0,
            F::TypeWord,
            Problem::Expected {
                expected: 1,
                actual: 2
            }
        ),
        "inode 1 is its own parent"
    );
    assert_eq!(
        check(1, &|x| put64(x, 112, 1)),
        r(
            1,
            F::TypeWord,
            Problem::Expected {
                expected: 0,
                actual: 1
            }
        )
    );
    assert_eq!(
        check(2, &|x| put64(x, 40, 7)),
        d(
            2,
            F::DataForkBytes,
            Problem::Expected {
                expected: 7,
                actual: 6
            }
        )
    );
    assert_eq!(
        check(2, &|x| put64(x, 40, 4096)),
        r(
            2,
            F::Size,
            Problem::Range {
                min: 1,
                max: 4095,
                actual: 4096
            }
        )
    );
    assert_eq!(
        check(4, &|x| put64(x, 40, 1)),
        r(
            4,
            F::Size,
            Problem::Expected {
                expected: 0,
                actual: 1
            }
        )
    );
    assert_eq!(
        check(4, &|x| x[18] = fork::TREE),
        r(4, F::DataForkFormat, Problem::Unknown { value: 2 })
    );
    assert_eq!(
        check(5, &|x| put64(x, 40, 112)),
        d(
            5,
            F::Size,
            Problem::Range {
                min: 113,
                max: 4095,
                actual: 112
            }
        )
    );
    assert_eq!(
        check(0, &|x| put16(x, 122, 17)),
        d(
            0,
            F::DataForkBytes,
            Problem::Expected {
                expected: 16,
                actual: 17
            }
        )
    );
    assert_eq!(
        check(0, &|x| put64(x, 136, 1000)),
        d(
            0,
            F::TreeRoot,
            Problem::Range {
                min: 1029,
                max: 32_225,
                actual: 1000
            }
        )
    );
    assert_eq!(
        check(0, &|x| x[144] = 8),
        d(
            0,
            F::TreeRootLevel,
            Problem::Range {
                min: 0,
                max: 7,
                actual: 8
            }
        )
    );
    assert_eq!(
        check(0, &|x| x[145] = 1),
        d(
            0,
            F::Reserved,
            Problem::NonzeroReserved { offset: 64 + 145 }
        )
    );
    // Inline mapping items are checked as items.
    assert_eq!(
        check(1, &|x| x[136 + 8 + 12] = 3),
        Err(err(
            Structure::MappingItem,
            1035,
            Some(1),
            F::State,
            Problem::Unknown { value: 3 }
        ))
    );
    // Device numbers are judged at use, not at decode.
    let big = mixed_records(5)
        .into_iter()
        .nth(3)
        .map(|r| InodeRecord {
            type_word: 4096,
            ..r
        })
        .unwrap();
    assert_eq!(
        big.device(),
        Err(Error {
            structure: Structure::InodeRecord,
            address: None,
            index: Some(0),
            field: F::DeviceNumber,
            problem: Problem::Range {
                min: 0,
                max: 4095,
                actual: 4096
            }
        })
    );
    let mut records = mixed_records(5);
    records[3] = big;
    assert!(inode_block(&records, 5, &c).is_ok());
}

#[test]
fn inode_leaf_slots_order_and_capacity() {
    let c = ctx();
    let f = fixtures::fixtures();
    // C4 is checked on every live record, not only the first.
    let mut damaged = f.full_leaf;
    damaged[316 + 256 * 9] ^= 0x80;
    assert_eq!(masked(&damaged), stored(&damaged));
    assert_eq!(
        InodeLeaf::decode(&damaged, &tree(Magic::Inode, 0, 1030, Owner::Group, 5), &c).unwrap_err(),
        err(
            Structure::InodeRecord,
            1030,
            Some(9),
            Field::RecordChecksum,
            Problem::Checksum {
                stored: le32(&f.full_leaf, 316 + 256 * 9) ^ 0x80,
                computed: le32(&f.full_leaf, 316 + 256 * 9)
            }
        )
    );
    // Strictly increasing numbers.
    let mut out = [0; 4096];
    let swapped = [regular(5, 0o600), regular(4, 0o600)];
    assert_eq!(
        InodeLeaf::encode(
            &envelope(Magic::Inode, 1030, 5),
            &swapped,
            &tree(Magic::Inode, 0, 1030, Owner::Group, 5),
            &c,
            &mut out
        ),
        Err(err(
            Structure::InodeLeaf,
            1030,
            Some(1),
            Field::InodeNumber,
            Problem::Order {
                previous: 5,
                actual: 4
            }
        ))
    );
    let sixteen: Vec<_> = (2..18).map(|n| regular(n, 0o600)).collect();
    assert_eq!(
        InodeLeaf::encode(
            &envelope(Magic::Inode, 1030, 5),
            &sixteen,
            &tree(Magic::Inode, 0, 1030, Owner::Group, 5),
            &c,
            &mut out
        )
        .unwrap_err()
        .problem,
        Problem::Capacity {
            capacity: 15,
            actual: 16
        }
    );
    // A record in an unused slot with its own valid C4 is still nonzero.
    let mut stray = f.leaf_a;
    stray[320..576].copy_from_slice(&f.leaf_b[64..320]);
    reseal(&mut stray);
    assert_eq!(
        InodeLeaf::decode(&stray, &tree(Magic::Inode, 0, 1030, Owner::Group, 5), &c).unwrap_err(),
        err(
            Structure::InodeLeaf,
            1030,
            None,
            Field::Reserved,
            Problem::NonzeroReserved { offset: 320 }
        )
    );
}

#[test]
fn inline_items_capacity() {
    let c = ctx();
    let spec = |item: Item, digests: &'static [u64]| ItemSpec { item, digests };
    const NINE: [u64; 9] = [7; 9];
    const TEN: [u64; 10] = [7; 10];
    const TWO: [u64; 2] = [7; 2];
    const THREE: [u64; 3] = [7; 3];
    let mut fork = [0; 112];
    // One item of up to 9 blocks, or two of up to 4 blocks together.
    assert_eq!(
        InlineItems::pack(&[spec(written(0, 1029, 9), &NINE)], true, &mut fork),
        Ok(112)
    );
    assert_eq!(
        InlineItems::pack(&[spec(written(0, 1029, 10), &TEN)], true, &mut fork),
        Err(Error {
            structure: Structure::DataFork,
            address: None,
            index: Some(0),
            field: Field::DataForkBytes,
            problem: Problem::Capacity {
                capacity: 112,
                actual: 120
            }
        })
    );
    let two = [
        spec(written(0, 1029, 2), &TWO),
        spec(written(2, 1031, 2), &TWO),
    ];
    assert_eq!(InlineItems::pack(&two, true, &mut fork), Ok(112));
    let over = [
        spec(written(0, 1029, 3), &THREE),
        spec(written(3, 1032, 2), &TWO),
    ];
    assert_eq!(
        InlineItems::pack(&over, true, &mut fork)
            .unwrap_err()
            .problem,
        Problem::Capacity {
            capacity: 112,
            actual: 120
        }
    );
    assert_eq!(
        InlineItems::pack(&[], true, &mut fork).unwrap_err().field,
        Field::Count
    );
    let three = [
        spec(unwritten(0, 1029, 1), &[]),
        spec(unwritten(1, 1030, 1), &[]),
        spec(unwritten(2, 1031, 1), &[]),
    ];
    assert_eq!(
        InlineItems::pack(&three, true, &mut fork)
            .unwrap_err()
            .problem,
        Problem::Range {
            min: 1,
            max: 2,
            actual: 3
        }
    );
    // Without INTEGRITY an item needs no digests and may be long.
    let plain = context(PLAIN);
    let long = Item {
        blocks: 1 << 21,
        ..written(0, 1029, 1)
    };
    assert_eq!(
        InlineItems::pack(&[spec(long, &[])], false, &mut fork),
        Ok(40)
    );
    let record = InodeRecord {
        data_format: fork::EXTENTS,
        size: 1 << 33,
        blocks: 0,
        data_bytes: 40,
        fork,
        ..regular(2, 0o600)
    };
    let refused = inode_block(&[record], 5, &plain).unwrap_err();
    assert_eq!(
        (refused.structure, refused.field),
        (Structure::MappingItem, Field::Physical),
        "2^21 blocks overrun the group"
    );
    // Two inline items in order, overlapping.
    let overlap = [
        spec(unwritten(0, 1029, 4), &[]),
        spec(unwritten(3, 1040, 1), &[]),
    ];
    let used = InlineItems::pack(&overlap, true, &mut fork).unwrap();
    let record = InodeRecord {
        data_format: fork::EXTENTS,
        data_bytes: used as u16,
        fork,
        ..regular(2, 0o600)
    };
    assert_eq!(
        inode_block(&[record], 5, &c).unwrap_err(),
        err(
            Structure::MappingItem,
            1035,
            Some(0),
            Field::Key,
            Problem::Overlap {
                previous_end: 4,
                start: 3
            }
        )
    );
}

#[test]
fn mapping_items_in_extent_leaves() {
    use Field as F;
    let c = ctx();
    let one =
        |item: Item, digests: &[u64]| extent_with(&[ItemSpec { item, digests }], &c).map(|_| ());
    // Refusals of the caller's items, found while encoding, and refusals
    // found by the decoder both name the leaf.
    let at = |field, problem| Err(err(Structure::MappingItem, 1034, Some(0), field, problem));
    let i = at;
    // Capacity: 91 32-byte items fit, 92 do not.
    let items: Vec<_> = (0..91)
        .map(|k| ItemSpec {
            item: unwritten(k, 1029 + k, 1),
            digests: &[],
        })
        .collect();
    let full = extent_with(&items, &c).unwrap();
    assert_eq!(EXTENT_CAPACITY, 91);
    assert!(full[64 + 12 * 91..4092 - 32 * 91].iter().all(|&b| b == 0));
    let mut items = items;
    items.push(ItemSpec {
        item: unwritten(91, 1120, 1),
        digests: &[],
    });
    assert_eq!(
        extent_with(&items, &c).unwrap_err().problem,
        Problem::Capacity {
            capacity: 91,
            actual: 92
        }
    );
    // Digest count and block limits.
    assert_eq!(
        one(written(0, 1029, 2), &[1]),
        i(
            F::Digest,
            Problem::Expected {
                expected: 2,
                actual: 1
            }
        )
    );
    assert_eq!(
        one(unwritten(0, 1029, 2), &[1, 2]),
        i(
            F::Digest,
            Problem::Expected {
                expected: 0,
                actual: 2
            }
        )
    );
    assert_eq!(one(written(0, 1029, 64), &[0; 64]), Ok(()));
    assert_eq!(
        one(written(0, 1029, 65), &[0; 65]),
        at(
            F::ItemBlocks,
            Problem::Range {
                min: 1,
                max: 64,
                actual: 65
            }
        )
    );
    assert_eq!(
        one(unwritten(0, 1029, 0), &[]),
        at(
            F::ItemBlocks,
            Problem::Range {
                min: 1,
                max: 1 << 21,
                actual: 0
            }
        )
    );
    assert_eq!(
        one(unwritten(0, 1029, (1 << 21) + 1), &[]),
        at(
            F::ItemBlocks,
            Problem::Range {
                min: 1,
                max: 1 << 21,
                actual: (1 << 21) + 1
            }
        )
    );
    // Generations: allocation 1 ..= leaf, data allocation ..= leaf, and 0
    // for unwritten items. Distinct values are allowed.
    assert_eq!(
        one(
            Item {
                allocation_generation: 3,
                data_generation: 5,
                ..written(0, 1029, 1)
            },
            &[9]
        ),
        Ok(())
    );
    assert_eq!(
        one(
            Item {
                allocation_generation: 0,
                ..unwritten(0, 1029, 1)
            },
            &[]
        ),
        at(
            F::AllocationGeneration,
            Problem::Range {
                min: 1,
                max: 5,
                actual: 0
            }
        )
    );
    assert_eq!(
        one(
            Item {
                allocation_generation: 6,
                data_generation: 6,
                ..written(0, 1029, 1)
            },
            &[9]
        ),
        at(
            F::AllocationGeneration,
            Problem::Range {
                min: 1,
                max: 5,
                actual: 6
            }
        )
    );
    assert_eq!(
        one(
            Item {
                allocation_generation: 4,
                data_generation: 3,
                ..written(0, 1029, 1)
            },
            &[9]
        ),
        at(
            F::DataGeneration,
            Problem::Range {
                min: 4,
                max: 5,
                actual: 3
            }
        )
    );
    assert_eq!(
        one(
            Item {
                data_generation: 6,
                ..written(0, 1029, 1)
            },
            &[9]
        ),
        at(
            F::DataGeneration,
            Problem::Range {
                min: 5,
                max: 5,
                actual: 6
            }
        )
    );
    assert_eq!(
        one(
            Item {
                data_generation: 5,
                ..unwritten(0, 1029, 1)
            },
            &[]
        ),
        at(
            F::DataGeneration,
            Problem::Expected {
                expected: 0,
                actual: 5
            }
        )
    );
    // Physical and logical ranges.
    assert_eq!(
        one(unwritten(0, 1028, 1), &[]),
        at(
            F::Physical,
            Problem::Range {
                min: 1029,
                max: 32_225,
                actual: 1028
            }
        )
    );
    assert_eq!(one(unwritten(0, 32_225, 1), &[]), Ok(()));
    assert_eq!(
        one(unwritten(0, 32_225, 2), &[]),
        at(
            F::Physical,
            Problem::Range {
                min: 1030,
                max: 32_226,
                actual: 32_227
            }
        )
    );
    assert_eq!(one(unwritten(MAX_LOGICAL - 1, 1029, 1), &[]), Ok(()));
    assert_eq!(
        one(unwritten(MAX_LOGICAL - 1, 1029, 2), &[]),
        at(
            F::Key,
            Problem::Range {
                min: 1,
                max: MAX_LOGICAL,
                actual: MAX_LOGICAL + 1
            }
        )
    );
    assert_eq!(
        one(unwritten(u64::MAX, 1029, 2), &[]),
        at(F::Key, Problem::Overflow)
    );
    // Order: l(i) + n(i) <= l(i + 1).
    let pair = |second: u64| {
        extent_with(
            &[
                ItemSpec {
                    item: unwritten(0, 1029, 4),
                    digests: &[],
                },
                ItemSpec {
                    item: unwritten(second, 1040, 1),
                    digests: &[],
                },
            ],
            &c,
        )
        .map(|_| ())
    };
    assert_eq!(pair(4), Ok(()));
    assert_eq!(
        pair(3),
        Err(err(
            Structure::MappingItem,
            1034,
            Some(1),
            F::Key,
            Problem::Overlap {
                previous_end: 4,
                start: 3
            }
        ))
    );
    // State, flags and reserved bytes, resealed.
    let base = extent_with(
        &[ItemSpec {
            item: unwritten(0, 1029, 1),
            digests: &[],
        }],
        &c,
    )
    .unwrap();
    let decode = |b: &Block| ExtentLeaf::decode(b, &extent_expect(), &c).map(|_| ());
    assert_eq!(
        decode(&patch(&base, |b| b[4060 + 12] = 0)),
        at(F::State, Problem::Unknown { value: 0 })
    );
    assert_eq!(
        decode(&patch(&base, |b| b[4060 + 13] = 1)),
        at(
            F::ItemFlags,
            Problem::Expected {
                expected: 0,
                actual: 1
            }
        )
    );
    assert_eq!(
        decode(&patch(&base, |b| b[4060 + 15] = 1)),
        at(F::Reserved, Problem::NonzeroReserved { offset: 15 })
    );
}

#[test]
fn slotted_layout_is_dense() {
    use Field as F;
    let c = ctx();
    let g = goldens();
    let decode = |b: &Block| DirLeaf::decode(b, &dir_expect(), &c).map(|_| ());
    let s = |index, field, problem| Err(err(Structure::SlottedLeaf, 1033, index, field, problem));
    // Slot 0's payload must end at 4092, each next one where the previous
    // starts, and the gap must be zero.
    let first_offset = u16::from_le_bytes([g.dir_leaf[72], g.dir_leaf[73]]);
    assert_eq!(
        decode(&patch(&g.dir_leaf, |b| put16(b, 72, first_offset - 1))),
        s(
            Some(0),
            F::SlotOffset,
            Problem::Expected {
                expected: u64::from(first_offset),
                actual: u64::from(first_offset) - 1
            }
        )
    );
    assert_eq!(
        decode(&patch(&g.dir_leaf, |b| put16(b, 74, 4000))),
        s(
            Some(0),
            F::SlotLength,
            Problem::Range {
                min: 11,
                max: 4092 - 112,
                actual: 4000
            }
        )
    );
    assert_eq!(
        decode(&patch(&g.dir_leaf, |b| put16(b, 74, 10))),
        s(
            Some(0),
            F::SlotLength,
            Problem::Range {
                min: 11,
                max: 4092 - 112,
                actual: 10
            }
        )
    );
    assert_eq!(
        decode(&patch(&g.dir_leaf, |b| b[112] = 1)),
        s(None, F::Reserved, Problem::NonzeroReserved { offset: 112 })
    );
    let k0 = u64::from_le_bytes(g.dir_leaf[64..72].try_into().unwrap());
    assert_eq!(
        decode(&patch(&g.dir_leaf, |b| put64(b, 76, k0))),
        s(
            Some(1),
            F::Key,
            Problem::Order {
                previous: k0,
                actual: k0
            }
        )
    );
    // A count past the table's room.
    assert_eq!(
        decode(&patch(&g.dir_leaf, |b| put16(b, 38, 175))),
        s(
            Some(4),
            F::Key,
            Problem::Order {
                previous: le64(&g.dir_leaf, 100),
                actual: 0
            }
        )
    );
    assert_eq!(
        decode(&patch(&g.dir_leaf, |b| put16(b, 38, 176))),
        Err(err(
            Structure::Envelope,
            1033,
            None,
            F::Count,
            Problem::Range {
                min: 0,
                max: 175,
                actual: 176
            }
        ))
    );
}

#[test]
fn directory_entries() {
    use Field as F;
    let c = ctx();
    let one = |name: &'static [u8], inode, kind, key| {
        dir_block(&[DirEntry {
            key,
            inode,
            kind,
            name,
        }])
        .map(|_| ())
    };
    let d = |field, problem| Err(err(Structure::DirEntry, 1033, Some(0), field, problem));
    assert_eq!(one(b"x", 2, 8, 5), Ok(()));
    assert_eq!(
        one(b"x", 0, 8, 5),
        d(
            F::EntryInode,
            Problem::Range {
                min: 1,
                max: MAX_INODE,
                actual: 0
            }
        )
    );
    assert_eq!(
        one(b"x", 2, 3, 5),
        d(F::EntryType, Problem::Unknown { value: 3 })
    );
    assert_eq!(
        one(b"x", 2, 0, 5),
        d(F::EntryType, Problem::Unknown { value: 0 })
    );
    assert_eq!(
        one(b"x", 2, 8, 1 << 62),
        d(
            F::Key,
            Problem::Range {
                min: 0,
                max: (1 << 62) - 1,
                actual: 1 << 62
            }
        )
    );
    assert_eq!(
        one(b"a/b", 2, 8, 5),
        d(
            F::Name,
            Problem::Unknown {
                value: u64::from(b'/')
            }
        )
    );
    assert_eq!(one(b"a\0", 2, 8, 5).unwrap_err().field, F::Name);
    assert_eq!(
        one(b".", 2, 4, 5),
        d(F::Name, Problem::Unsupported { value: 1 })
    );
    assert_eq!(
        one(b"..", 2, 4, 5),
        d(F::Name, Problem::Unsupported { value: 2 })
    );
    assert_eq!(one(b"...", 2, 4, 5), Ok(()));
    let long: &'static [u8] = Box::leak(vec![b'n'; 255].into_boxed_slice());
    assert_eq!(one(long, 2, 8, 5), Ok(()));
    let longer: &'static [u8] = Box::leak(vec![b'n'; 256].into_boxed_slice());
    assert_eq!(
        one(longer, 2, 8, 5).unwrap_err().problem,
        Problem::Range {
            min: 1,
            max: 255,
            actual: 256
        }
    );
    // Payload length and the name length must agree.
    let base = dir_block(&[DirEntry {
        key: 5,
        inode: 2,
        kind: 8,
        name: b"xy",
    }])
    .unwrap();
    assert_eq!(
        DirLeaf::decode(&patch(&base, |b| b[4092 - 12 + 9] = 1), &dir_expect(), &c).map(|_| ()),
        d(
            F::SlotLength,
            Problem::Expected {
                expected: 11,
                actual: 12
            }
        )
    );
    assert_eq!(
        DirLeaf::decode(&patch(&base, |b| b[4092 - 12 + 9] = 0), &dir_expect(), &c).map(|_| ()),
        d(
            F::NameLength,
            Problem::Range {
                min: 1,
                max: 255,
                actual: 0
            }
        )
    );
    // Capacity: 175 one-byte names fit, 176 do not.
    let names: Vec<_> = (0..176u64)
        .map(|k| DirEntry {
            key: k,
            inode: 2,
            kind: 8,
            name: b"n",
        })
        .collect();
    assert_eq!(DIR_CAPACITY, 175);
    assert!(dir_block(&names[..175]).is_ok());
    assert_eq!(
        dir_block(&names).unwrap_err().problem,
        Problem::Capacity {
            capacity: 175,
            actual: 176
        }
    );
    // Keys must come from the names under the volume's hash key.
    let g = goldens();
    let leaf = DirLeaf::decode(&g.dir_leaf, &dir_expect(), &c).unwrap();
    let mut other_key = HASH_KEY;
    other_key[0] ^= 1;
    assert_eq!(leaf.check_keys(&other_key).unwrap_err().field, F::Key);
    let relabelled = patch(&g.dir_leaf, |b| b[64] |= 0x7f);
    let slot_bits = DirLeaf::decode(&relabelled, &dir_expect(), &c).unwrap();
    assert_eq!(
        slot_bits.check_keys(&HASH_KEY),
        Ok(()),
        "the low 7 bits are the slot in the bucket"
    );
    assert_eq!(dir::entry_key(&HASH_KEY, b"a", 128), None);
}

#[test]
fn orphan_records() {
    use Field as F;
    let c = ctx();
    let g = goldens();
    let decode = |b: &Block| OrphanLeaf::decode(b, &orphan_expect(), &c).map(|_| ());
    let o = |index, field, problem| Err(err(Structure::OrphanLeaf, 1032, index, field, problem));
    assert_eq!(
        decode(&patch(&g.orphan_leaf, |b| put64(b, 64, 0))),
        o(
            Some(0),
            F::InodeNumber,
            Problem::Range {
                min: 1,
                max: MAX_INODE,
                actual: 0
            }
        )
    );
    assert_eq!(
        decode(&patch(&g.orphan_leaf, |b| b[72] = 4)),
        o(Some(0), F::OrphanKind, Problem::Unknown { value: 4 })
    );
    assert_eq!(
        decode(&patch(&g.orphan_leaf, |b| b[80] = 1)),
        o(
            Some(0),
            F::Cursor,
            Problem::Expected {
                expected: 0,
                actual: 1
            }
        )
    );
    assert_eq!(
        decode(&patch(&g.orphan_leaf, |b| b[73] = 1)),
        o(
            Some(0),
            F::Reserved,
            Problem::NonzeroReserved { offset: 73 }
        )
    );
    assert_eq!(
        decode(&patch(&g.orphan_leaf, |b| b[88] = 1)),
        o(
            Some(0),
            F::Reserved,
            Problem::NonzeroReserved { offset: 88 }
        )
    );
    assert_eq!(
        decode(&patch(&g.orphan_leaf, |b| put64(b, 96, 3))),
        o(
            Some(1),
            F::Key,
            Problem::Order {
                previous: 3,
                actual: 3
            }
        )
    );
    assert_eq!(
        decode(&patch(&g.orphan_leaf, |b| b[160] = 1)),
        o(None, F::Reserved, Problem::NonzeroReserved { offset: 160 })
    );
    assert_eq!(
        decode(&patch(&g.orphan_leaf, |b| b[4064] = 1)),
        o(None, F::Reserved, Problem::NonzeroReserved { offset: 4064 })
    );
    let full: Vec<_> = (1..=125)
        .map(|inode| OrphanRecord {
            inode,
            kind: OrphanKind::Truncate,
            cursor: inode,
        })
        .collect();
    assert_eq!(ORPHAN_CAPACITY, 125);
    let block = orphan_block(&full).unwrap();
    assert!(block[4064..4092].iter().all(|&b| b == 0));
    assert_eq!(
        decode(&patch(&block, |b| b[4091] = 1)),
        o(None, F::Reserved, Problem::NonzeroReserved { offset: 4091 })
    );
    let mut more = full;
    more.push(OrphanRecord {
        inode: 126,
        kind: OrphanKind::Both,
        cursor: 0,
    });
    assert_eq!(
        orphan_block(&more).unwrap_err().problem,
        Problem::Capacity {
            capacity: 125,
            actual: 126
        }
    );
}

#[test]
fn bitmap_and_summary_bodies() {
    use Field as F;
    let c = ctx();
    let f = fixtures::fixtures();
    let decode = |b: &Block| Bitmap::decode(b, 1027, Generation::Exactly(5), &c).map(|_| ());
    // The fixed region: anchor, journal, bitmap and summary, bits 0 to 1026.
    let mut bits = [0; 4028];
    for i in 0..1027 {
        bits[i / 8] |= 1 << (i % 8);
    }
    let mut out = [0; 4096];
    assert_eq!(Bitmap::encode(0, &bits, 5, &c, &mut out), Ok(()));
    let minimal = out;
    assert_eq!(
        decode(&patch(&minimal, |b| b[64 + 1026 / 8] &= !(1 << (1026 % 8)))),
        Err(err(
            Structure::Bitmap,
            1027,
            Some(1026),
            F::Bits,
            Problem::Expected {
                expected: 1,
                actual: 0
            }
        ))
    );
    assert_eq!(
        decode(&patch(&f.bitmap_a, |b| b[64] = 0xfe)),
        Err(err(
            Structure::Bitmap,
            1027,
            Some(0),
            F::Bits,
            Problem::Expected {
                expected: 1,
                actual: 0
            }
        ))
    );
    assert_eq!(
        Bitmap::encode(1, &bits, 5, &c, &mut out).unwrap_err().field,
        F::Address
    );
    // Bits past the group end must be set: an uneven three-group volume.
    let header = VolumeHeader {
        blocks: 3304,
        groups: 3,
        journal: 512,
        ..volume_header(PLAIN)
    };
    let mut block = [0; 4096];
    let decoded = header.encode(0, &mut block).unwrap();
    let last = Context::new(&decoded, 3).unwrap();
    assert_eq!(
        (
            last.group.start(),
            last.group.size(),
            last.group.bitmap_start()
        ),
        (2204, 1100, 2717)
    );
    let mut tail_bits = [0; 4028];
    for i in (0..515).chain(1100..32_224) {
        tail_bits[i / 8] |= 1 << (i % 8);
    }
    assert_eq!(Bitmap::encode(0, &tail_bits, 5, &last, &mut out), Ok(()));
    tail_bits[1100 / 8] &= !(1 << (1100 % 8));
    assert_eq!(
        Bitmap::encode(0, &tail_bits, 5, &last, &mut out).unwrap_err(),
        err(
            Structure::Bitmap,
            2717,
            Some(1100),
            F::Bits,
            Problem::Expected {
                expected: 1,
                actual: 0
            }
        )
    );

    // Summary: count, entry bounds and trailing zeros.
    let g = goldens();
    let summary = |b: &Block| Summary::decode(b, 1028, Generation::Exactly(5), &c).map(|_| ());
    let s = |index, field, problem| Err(err(Structure::Summary, 1028, index, field, problem));
    assert_eq!(
        summary(&patch(&g.summary, |b| put16(b, 64, 32_225))),
        s(
            Some(0),
            F::FreeBlocks,
            Problem::Range {
                min: 0,
                max: 32_224,
                actual: 32_225
            }
        )
    );
    assert_eq!(
        summary(&patch(&g.summary, |b| put16(b, 66, 31_196))),
        s(
            Some(0),
            F::LongestRun,
            Problem::Range {
                min: 0,
                max: 31_195,
                actual: 31_196
            }
        )
    );
    assert_eq!(
        summary(&patch(&g.summary, |b| b[68] = 1)),
        s(None, F::Reserved, Problem::NonzeroReserved { offset: 68 })
    );
    assert_eq!(
        summary(&patch(&g.summary, |b| b[38] = 2)),
        s(
            None,
            F::Count,
            Problem::Expected {
                expected: 1,
                actual: 2
            }
        )
    );
    assert_eq!(
        summary(&patch(&g.summary, |b| b[38] = 0)),
        Err(err(
            Structure::Envelope,
            1028,
            None,
            F::Count,
            Problem::Range {
                min: 1,
                max: 1007,
                actual: 0
            }
        ))
    );
    assert_eq!(
        Summary::encode(0, &[], 5, &c, &mut out).unwrap_err().field,
        F::Count
    );
}

#[test]
fn digests_in_leaves_verify_against_data() {
    use astrafs_core::format2::mapping::{Binding, verify_digest};
    let c = ctx();
    let g = goldens();
    let mixed = InodeLeaf::decode(&g.inode_leaf_mixed, &inode_expect(5), &c).unwrap();
    let item = mixed.inline_items(1, &c).unwrap().item(0, &c).unwrap();
    assert_eq!(verify_digest(&item, 0, 2, 2, &c, &data()), Ok(()));
    let mut changed = data();
    changed[100] ^= 1;
    assert!(matches!(
        verify_digest(&item, 0, 2, 2, &c, &changed),
        Err(Error {
            structure: Structure::DataDigest,
            address: Some(1029),
            ..
        })
    ));
    // The binding names inode generation and allocation generation.
    assert!(verify_digest(&item, 0, 2, 3, &c, &data()).is_err());
    assert!(verify_digest(&item, 1, 2, 2, &c, &data()).is_err());
    // A data generation change alone keeps the binding.
    let rewritten = Item {
        data_generation: 7,
        ..*item.item()
    };
    assert_eq!(
        Binding::for_item(&c, 2, 2, &rewritten, 0),
        Binding::for_item(&c, 2, 2, item.item(), 0)
    );
    let moved = Item {
        allocation_generation: 3,
        ..*item.item()
    };
    assert_ne!(
        Binding::for_item(&c, 2, 2, &moved, 0),
        Binding::for_item(&c, 2, 2, item.item(), 0)
    );
    assert_eq!(Binding::for_item(&c, 2, 2, item.item(), 1), None);
}

#[test]
fn journal_image_bodies_use_their_type_checks() {
    let c = ctx();
    let g = goldens();
    let f = fixtures::fixtures();
    // A loggable block is judged by its stored magic and level.
    let entry = |block: &Block, home| metadata(home, stored(block));
    for (block, home) in [
        (&g.anchor, 2),
        (&g.orphan_leaf, 1032),
        (&g.dir_leaf, 1033),
        (&g.extent_leaf_dense, 1034),
        (&g.inode_leaf_mixed, 1035),
        (&f.bitmap_a, 1027),
        (&f.internal_node, 1031),
    ] {
        assert!(image::check_metadata_image(&entry(block, home), block, 5, &c).is_ok());
    }
    // Summaries are not loggable.
    assert_eq!(
        image::check_metadata_image(&entry(&g.summary, 1028), &g.summary, 5, &c)
            .unwrap_err()
            .field,
        Field::Magic
    );
    // A tree node must sit in the dynamic area, a bitmap in the bitmap.
    let moved = patch(&f.bitmap_a, |b| put64(b, 8, 1029));
    assert_eq!(
        image::check_metadata_image(&entry(&moved, 1029), &moved, 5, &c),
        Err(err(
            Structure::Image,
            1029,
            None,
            Field::Home,
            Problem::Unsupported { value: 1029 }
        ))
    );
    // Body failures surface with the image's address.
    let bad = patch(&g.orphan_leaf, |b| b[72] = 9);
    assert_eq!(
        image::check_metadata_image(&entry(&bad, 1032), &bad, 5, &c)
            .unwrap_err()
            .field,
        Field::OrphanKind
    );
}

#[test]
fn coverage_is_selected_by_magic_and_level_only() {
    let f = fixtures::fixtures();
    assert_eq!(envelope::coverage(*b"AFS2INOD", 0), Coverage::C3);
    for level in 1..=7 {
        assert_eq!(envelope::coverage(*b"AFS2INOD", level), Coverage::C2);
    }
    for magic in Magic::ALL.iter().filter(|m| **m != Magic::Inode) {
        assert_eq!(envelope::coverage(magic.bytes(), 0), Coverage::C2);
    }
    assert_eq!(envelope::stored_coverage(&f.leaf_a), Coverage::C3);
    assert_eq!(
        envelope::checksum(&f.leaf_a, Coverage::C3),
        masked(&f.leaf_a)
    );
    assert_eq!(
        envelope::checksum(&f.bitmap_a, Coverage::C2),
        crc(&f.bitmap_a[..4092])
    );
}

/// C2 and C3 of arbitrary bytes, and exactly which bytes each of them covers.
#[test]
fn both_coverages_match_the_reference_byte_by_byte() {
    let mut block = [0u8; 4096];
    let mut x = 0x1234_5678_9abc_def1u64;
    for byte in &mut block {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *byte = (x >> 32) as u8;
    }
    let sums = |b: &Block| [Coverage::C2, Coverage::C3].map(|c| envelope::checksum(b, c));
    let before = sums(&block);
    assert_eq!(before, [crc(&block[..4092]), masked(&block)]);
    let mut masked_bytes = 0;
    for at in 0..4096 {
        block[at] ^= 0x10;
        let after = sums(&block);
        let field = (0..15).any(|i| (316 + 256 * i..320 + 256 * i).contains(&at));
        masked_bytes += usize::from(field);
        assert_eq!(after[0] != before[0], at < 4092, "C2 {at}");
        assert_eq!(after[1] != before[1], at < 4092 && !field, "C3 {at}");
        // The references need most of the time, so only around the fields.
        if at % 256 > 57 && at % 256 < 67 || at > 4088 {
            assert_eq!(after, [crc(&block[..4092]), masked(&block)], "{at}");
        }
        block[at] ^= 0x10;
    }
    assert_eq!(masked_bytes, 60);
}

/// Every encoder refusal leaves the whole output zero, including refusals
/// found after the envelope and earlier payloads were written. The fuzz
/// target `format2_extent_leaf` found the late slotted refusal.
#[test]
fn refused_encodings_leave_nothing_behind() {
    let c = ctx();
    let dirty = || [0xa5u8; 4096];
    let zero = |out: &[u8]| assert!(out.iter().all(|&b| b == 0));
    // Every block encoder refusal names the field and the block's address.
    let named = |refused: Result<(), Error>, field, address| {
        let e = refused.unwrap_err();
        assert_eq!((e.field, e.address), (field, Some(address)), "{e}");
    };

    // Payloads that outgrow the body after the envelope and early slots.
    let digests: Vec<u64> = (0..64).collect();
    let big: Vec<_> = (0..8u64)
        .map(|k| ItemSpec {
            item: written(64 * k, 1029 + 64 * k, 64),
            digests: &digests,
        })
        .collect();
    let mut out = dirty();
    let refused = ExtentLeaf::encode(
        &owned(Magic::Extent, 1034, 5, 2, 2),
        &big,
        &extent_expect(),
        &c,
        &mut out,
    );
    named(refused, Field::Count, 1034);
    zero(&out);
    // A digest count error in the second payload, after the first.
    let short = [
        ItemSpec {
            item: written(0, 1029, 1),
            digests: &[1],
        },
        ItemSpec {
            item: written(1, 1030, 2),
            digests: &[1],
        },
    ];
    let mut out = dirty();
    let refused = ExtentLeaf::encode(
        &owned(Magic::Extent, 1034, 5, 2, 2),
        &short,
        &extent_expect(),
        &c,
        &mut out,
    );
    named(refused, Field::Digest, 1034);
    zero(&out);
    // Long names that outgrow a directory leaf, and a name that is too long.
    let name = [b'n'; 256];
    let names: Vec<_> = (0..16u64)
        .map(|k| DirEntry {
            key: k << 7,
            inode: 2,
            kind: 8,
            name: &name[..255],
        })
        .collect();
    let mut out = dirty();
    let refused = DirLeaf::encode(
        &owned(Magic::Directory, 1033, 5, 1, 1),
        &names,
        &dir_expect(),
        &c,
        &mut out,
    );
    named(refused, Field::Count, 1033);
    zero(&out);
    let long = [DirEntry {
        name: &name,
        ..names[0]
    }];
    let mut out = dirty();
    let refused = DirLeaf::encode(
        &owned(Magic::Directory, 1033, 5, 1, 1),
        &long,
        &dir_expect(),
        &c,
        &mut out,
    );
    named(refused, Field::NameLength, 1033);
    zero(&out);
    // An inline fork whose second item does not fit. A fork has no address.
    let mut fork = [0xa5u8; 112];
    let over = [
        ItemSpec {
            item: written(0, 1029, 3),
            digests: &[7; 3],
        },
        ItemSpec {
            item: written(3, 1032, 2),
            digests: &[7; 2],
        },
    ];
    assert!(InlineItems::pack(&over, true, &mut fork).is_err());
    zero(&fork);

    // More records or entries than a block holds.
    let mut out = dirty();
    let sixteen: Vec<_> = (2..18).map(|n| regular(n, 0o600)).collect();
    let refused = InodeLeaf::encode(
        &envelope(Magic::Inode, 1030, 5),
        &sixteen,
        &tree(Magic::Inode, 0, 1030, Owner::Group, 5),
        &c,
        &mut out,
    );
    named(refused, Field::Count, 1030);
    zero(&out);
    let mut out = dirty();
    let entries: Vec<_> = (0..252)
        .map(|i| NodeEntry {
            key: i,
            child: 1029 + i,
        })
        .collect();
    let refused = InternalNode::encode(
        &Envelope {
            level: 1,
            ..envelope(Magic::Inode, 1035, 5)
        },
        &entries,
        &tree(Magic::Inode, 1, 1035, Owner::Group, 5),
        &c,
        &mut out,
    );
    named(refused, Field::Count, 1035);
    zero(&out);
    let mut out = dirty();
    let orphans: Vec<_> = (0..126)
        .map(|i| OrphanRecord {
            inode: 2 + i,
            kind: OrphanKind::Unlinked,
            cursor: 0,
        })
        .collect();
    let refused = OrphanLeaf::encode(
        &envelope(Magic::Orphan, 1032, 5),
        &orphans,
        &orphan_expect(),
        &c,
        &mut out,
    );
    named(refused, Field::Count, 1032);
    zero(&out);

    // Refusals found by each encoder's own decode.
    let mut out = dirty();
    let bad = Anchor {
        inode_root: 0,
        ..anchor()
    };
    named(bad.encode(5, &c, &mut out), Field::InodeRoot, 2);
    zero(&out);
    let mut out = dirty();
    let node = InternalNode::encode(
        &Envelope {
            level: 1,
            ..envelope(Magic::Inode, 1035, 5)
        },
        &[NodeEntry { key: 0, child: 1 }],
        &tree(Magic::Inode, 1, 1035, Owner::Group, 5),
        &c,
        &mut out,
    );
    named(node, Field::Child, 1035);
    zero(&out);
    let mut out = dirty();
    let orphan = OrphanLeaf::encode(
        &envelope(Magic::Orphan, 1032, 5),
        &[OrphanRecord {
            inode: 3,
            kind: OrphanKind::Unlinked,
            cursor: 1,
        }],
        &orphan_expect(),
        &c,
        &mut out,
    );
    named(orphan, Field::Cursor, 1032);
    zero(&out);
    let mut out = dirty();
    named(Summary::encode(0, &[], 5, &c, &mut out), Field::Count, 1028);
    zero(&out);
    let mut out = dirty();
    named(
        Bitmap::encode(0, &[0; 4028], 5, &c, &mut out),
        Field::Bits,
        1027,
    );
    zero(&out);
    let mut out = dirty();
    let header = Header {
        position: 5,
        sequence: 7,
        chain: 1,
        data_check: false,
        data_count: 0,
        epoch: 1,
    };
    let descriptor = Descriptor::encode(
        &header,
        &[Entry {
            home: 3,
            checksum: 0,
            kind: Kind::Metadata,
        }],
        &c,
        &mut out,
    );
    named(descriptor, Field::Home, 5);
    zero(&out);
    let mut out = dirty();
    named(
        Descriptor::encode(&header, &[], &c, &mut out),
        Field::Count,
        5,
    );
    zero(&out);
}

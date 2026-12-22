// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What each typed decoder enforces whatever expectation the caller passes,
//! the S1 summary count over larger geometries, and the contracts of the
//! small helpers. Blocks named `case_*` are also built by
//! `tools/format2_vectors.py`.

use super::blocks::{FILE, ROOT, err, goldens, patch};
use super::fixtures;
use super::support::*;
use astrafs_core::{
    Block,
    format2::{
        Context, Error, Field, Problem, Structure,
        dir::DirLeaf,
        envelope::{
            self, Envelope, Expect, Generation, MAX_INODE, Magic, MagicRule, Owner, Position,
        },
        free::{Bitmap, Summary, SummaryEntry},
        header::VolumeHeader,
        inode::{FORK, InodeLeaf, InodeRecord, fork},
        journal::{descriptor::Entry, descriptor::Kind, image},
        layout::summary_count,
        mapping::{Binding, ExtentLeaf, InlineItems, Item, ItemSpec, State},
        node::{InternalNode, NodeEntry},
        orphan::OrphanLeaf,
    },
};

const E: Structure = Structure::Envelope;

/// A decoder reduced to its verdict.
type Verdict = fn(&Block, &Expect, &Context) -> Result<(), Error>;

const LEAVES: [(Magic, Verdict); 4] = [
    (Magic::Inode, |b, e, c| InodeLeaf::decode(b, e, c).map(drop)),
    (Magic::Orphan, |b, e, c| {
        OrphanLeaf::decode(b, e, c).map(drop)
    }),
    (Magic::Directory, |b, e, c| {
        DirLeaf::decode(b, e, c).map(drop)
    }),
    (Magic::Extent, |b, e, c| {
        ExtentLeaf::decode(b, e, c).map(drop)
    }),
];

/// An encoder that writes no items, reduced to its verdict.
type Empty = fn(&Envelope, &Expect, &Context, &mut Block) -> Result<(), Error>;

const EMPTY: [(Magic, Empty); 4] = [
    (Magic::Inode, |v, e, c, o| {
        InodeLeaf::encode(v, &[], e, c, o)
    }),
    (Magic::Orphan, |v, e, c, o| {
        OrphanLeaf::encode(v, &[], e, c, o)
    }),
    (Magic::Directory, |v, e, c, o| {
        DirLeaf::encode(v, &[], e, c, o)
    }),
    (Magic::Extent, |v, e, c, o| {
        ExtentLeaf::encode(v, &[], e, c, o)
    }),
];

fn raw(magic: Magic) -> u64 {
    u64::from_le_bytes(magic.bytes())
}

/// An envelope with the owner its type needs.
fn typical(magic: Magic, address: u64) -> Envelope {
    if magic.per_inode() {
        owned(magic, address, 5, 2, 2)
    } else {
        envelope(magic, address, 5)
    }
}

fn owner_of(magic: Magic) -> Owner {
    if magic.per_inode() {
        FILE
    } else {
        Owner::Group
    }
}

/// A sealed block that is all zero outside its envelope.
fn empty(v: &Envelope) -> Block {
    let mut b = [0; 4096];
    b[..8].copy_from_slice(&v.magic.bytes());
    put64(&mut b, 8, v.address);
    b[16..32].copy_from_slice(&v.volume_id);
    put32(&mut b, 32, v.group);
    b[36] = v.level;
    put16(&mut b, 38, v.count);
    put64(&mut b, 40, v.owner);
    put64(&mut b, 48, v.generation);
    put64(&mut b, 56, v.owner_generation);
    reseal(&mut b);
    b
}

/// An empty leaf of each type against every leaf decoder and encoder, with
/// the expectation that fits the block and with the loggable one.
#[test]
fn a_leaf_decoder_takes_only_its_own_type() {
    let c = ctx();
    dump("case_orphan_empty", &empty(&typical(Magic::Orphan, 1032)));
    dump("case_extent_empty", &empty(&typical(Magic::Extent, 1034)));
    for (stored_magic, _) in LEAVES {
        let address = if stored_magic == Magic::Extent {
            1034
        } else {
            1032
        };
        let v = typical(stored_magic, address);
        let block = empty(&v);
        let fitting = Expect {
            position: Position::Root,
            ..tree(stored_magic, 0, address, owner_of(stored_magic), 5)
        };
        let loggable = Expect {
            magic: MagicRule::Loggable,
            ..fitting
        };
        assert!(envelope::check(&block, &fitting, &c).is_ok());
        for expect in [fitting, loggable] {
            for ((magic, decode), (_, encode)) in LEAVES.into_iter().zip(EMPTY) {
                let want = if magic == stored_magic {
                    Ok(())
                } else {
                    Err(err(
                        E,
                        address,
                        None,
                        Field::Magic,
                        Problem::Expected {
                            expected: raw(magic),
                            actual: raw(stored_magic),
                        },
                    ))
                };
                assert_eq!(decode(&block, &expect, &c), want, "{magic:?}");
                let mut out = [0xa5; 4096];
                assert_eq!(encode(&v, &expect, &c, &mut out), want, "{magic:?}");
                assert_eq!(out, if want.is_ok() { block } else { [0; 4096] });
            }
            // A leaf is not an internal node either.
            assert_eq!(
                InternalNode::decode(&block, &expect, &c).unwrap_err().field,
                Field::Level
            );
        }
        // A non-root leaf still may not be empty.
        let inner = Expect {
            position: Position::NonRoot,
            ..fitting
        };
        for (_, decode) in LEAVES {
            assert_eq!(decode(&block, &inner, &c).unwrap_err().field, Field::Count);
        }
    }
    // An internal node through every leaf decoder.
    let node = fixtures::internal_node();
    let expect = tree(Magic::Inode, 1, 1031, Owner::Group, 5);
    assert!(InternalNode::decode(&node, &expect, &c).is_ok());
    for (magic, decode) in LEAVES {
        let e = decode(&node, &expect, &c).unwrap_err();
        let field = if magic == Magic::Inode {
            Field::Level
        } else {
            Field::Magic
        };
        assert_eq!((e.field, e.address), (field, Some(1031)));
    }
}

/// Every address of the group that no tree may use, and its edges.
#[test]
fn tree_blocks_lie_in_the_dynamic_area() {
    let c = ctx();
    let moved = patch(&fixtures::leaf(&[regular(2, 0o600)], 5), |b| {
        put64(b, 8, 1027)
    });
    dump("case_inode_leaf_1027", &moved);
    let range = |address| {
        Err(err(
            E,
            address,
            None,
            Field::Address,
            Problem::Range {
                min: 1029,
                max: 32_225,
                actual: address,
            },
        ))
    };
    let expect = tree(Magic::Inode, 0, 1027, Owner::Group, 5);
    assert_eq!(
        InodeLeaf::decode(&moved, &expect, &c).map(drop),
        range(1027)
    );
    for (magic, decode) in LEAVES {
        for address in [2, 3, 4, 5, 1026, 1027, 1028] {
            let v = typical(magic, address);
            let expect = tree(magic, 0, address, owner_of(magic), 5);
            assert_eq!(decode(&empty(&v), &expect, &c), range(address));
        }
        for address in [1029, 32_225] {
            let v = typical(magic, address);
            let expect = tree(magic, 0, address, owner_of(magic), 5);
            assert_eq!(decode(&empty(&v), &expect, &c), Ok(()));
        }
        // Internal nodes of the same tree.
        let v = Envelope {
            level: 1,
            ..typical(magic, 1028)
        };
        let expect = tree(magic, 1, 1028, owner_of(magic), 5);
        let mut out = [0xa5; 4096];
        assert_eq!(
            InternalNode::encode(
                &v,
                &[NodeEntry {
                    key: 1,
                    child: 1029
                }],
                &expect,
                &c,
                &mut out
            ),
            range(1028)
        );
        assert_eq!(out, [0; 4096]);
    }
    // The image check judges the same bytes the same way.
    let entry = Entry {
        home: 1027,
        checksum: stored(&moved),
        kind: Kind::Metadata,
    };
    assert_eq!(
        image::check_metadata_image(&entry, &moved, 5, &c).map(drop),
        range(1027)
    );
}

/// The type's owner rule holds under every expectation. An expectation can
/// only narrow it.
#[test]
fn owner_rules_hold_under_every_expectation() {
    let c = ctx();
    let owners = [
        (0, 0),
        (0, 2),
        (2, 0),
        (2, 2),
        (MAX_INODE, u64::MAX),
        (MAX_INODE + 1, 2),
        (u64::MAX, 2),
    ];
    let mut expectations = vec![Owner::Group, Owner::TypeRule];
    expectations.extend(owners.map(|(number, generation)| Owner::Inode { number, generation }));
    for ((magic, decode), (_, encode)) in LEAVES.into_iter().zip(EMPTY) {
        let per_inode = matches!(magic, Magic::Directory | Magic::Extent);
        for level in [0, 1] {
            for (owner, owner_generation) in owners {
                let v = Envelope {
                    owner,
                    owner_generation,
                    level,
                    count: level.into(),
                    ..envelope(magic, 1040, 5)
                };
                let mut block = empty(&v);
                if level == 1 {
                    put64(&mut block, 72, 1029);
                    reseal(&mut block);
                }
                let local = if per_inode {
                    (1..=0x00ff_ffff_ffff_ffff).contains(&owner) && owner_generation != 0
                } else {
                    owner == 0 && owner_generation == 0
                };
                for &expected in &expectations {
                    let fits = match expected {
                        Owner::TypeRule => true,
                        Owner::Group => !per_inode,
                        Owner::Inode { number, generation } => {
                            per_inode && (number, generation) == (owner, owner_generation)
                        }
                    };
                    let expect = tree(magic, level, 1040, expected, 5);
                    let mut out = [0xa5; 4096];
                    let (decoded, encoded) = if level == 0 {
                        (
                            decode(&block, &expect, &c),
                            encode(&v, &expect, &c, &mut out),
                        )
                    } else {
                        let entry = [NodeEntry {
                            key: 0,
                            child: 1029,
                        }];
                        (
                            InternalNode::decode(&block, &expect, &c).map(drop),
                            InternalNode::encode(&v, &entry, &expect, &c, &mut out),
                        )
                    };
                    let row = format!("{magic:?} {level} {owner} {owner_generation} {expected:?}");
                    assert_eq!(decoded.is_ok(), local && fits, "{row}: {decoded:?}");
                    assert_eq!(encoded, decoded, "{row}");
                    assert_eq!(
                        out,
                        if decoded.is_ok() { block } else { [0; 4096] },
                        "{row}"
                    );
                    if let Err(e) = decoded {
                        assert!(
                            matches!(e.field, Field::Owner | Field::OwnerGeneration),
                            "{row}: {e}"
                        );
                        assert_eq!(e.address, Some(1040));
                    }
                }
            }
        }
    }
    // A group structure that is no tree, under a per-inode expectation.
    let bitmap = fixtures::bitmap(1500, 5);
    for (number, generation) in [(0, 0), (2, 2)] {
        let expect = Expect {
            owner: Owner::Inode { number, generation },
            ..Expect::group(Magic::Bitmap, 1027, Generation::Exactly(5))
        };
        assert_eq!(
            envelope::check(&bitmap, &expect, &c).unwrap_err().field,
            Field::Owner
        );
    }
}

/// For blocks whose owner is unknown, direct decoding under the type rule
/// and the image check agree.
#[test]
fn direct_and_image_checks_agree() {
    let c = ctx();
    let g = goldens();
    let blocks = [
        (Magic::Directory, 1033, g.dir_leaf),
        (Magic::Extent, 1034, g.extent_leaf_dense),
        (Magic::Orphan, 1032, g.orphan_leaf),
        (Magic::Inode, 1035, g.inode_leaf_mixed),
    ];
    let changes: [&dyn Fn(&mut Block); 12] = [
        &|_| {},
        &|b| put64(b, 8, 1027),
        &|b| put64(b, 40, 0),
        &|b| put64(b, 40, 9),
        &|b| put64(b, 40, 1 << 56),
        &|b| put64(b, 56, 0),
        &|b| put64(b, 56, 3),
        &|b| put64(b, 48, 0),
        &|b| b[36] = 1,
        &|b| b[37] = 1,
        &|b| b[38] = 200,
        &|b| b[31] ^= 1,
    ];
    let mut accepted = 0;
    for (magic, home, block) in blocks {
        for change in changes {
            let block = patch(&block, change);
            let expect = Expect {
                magic: MagicRule::Loggable,
                generation: Generation::Exactly(5),
                ..tree(magic, 0, home, Owner::TypeRule, 5)
            };
            let direct = match (magic, block[36]) {
                (_, 1) => InternalNode::decode(&block, &expect, &c).map(drop),
                (m, _) => LEAVES.iter().find(|l| l.0 == m).unwrap().1(&block, &expect, &c),
            };
            let entry = Entry {
                home,
                checksum: stored(&block),
                kind: Kind::Metadata,
            };
            let imaged = image::check_metadata_image(&entry, &block, 5, &c).map(drop);
            assert_eq!(direct, imaged, "{magic:?}");
            accepted += u32::from(direct.is_ok());
        }
    }
    // Unchanged in all four; a zero owner or owner generation in the two
    // group trees, which they hold already; and another owner or generation
    // in the two per-inode trees, where only the type's rule is known.
    assert_eq!(accepted, 4 + 2 * 2 + 2 * 2);
}

// S1 ------------------------------------------------------------------------

/// One group from block 2 with `J = 1024` and `m` full bitmap blocks.
fn with_bitmaps(m: u64) -> Context {
    let header = VolumeHeader {
        blocks: 2 + m * 32_224,
        ..volume_header(PLAIN)
    };
    let mut block = [0; 4096];
    let decoded = header.encode(0, &mut block).unwrap();
    let c = Context::new(&decoded, 1).unwrap();
    assert_eq!((c.group.bitmap_start(), c.group.bitmap_blocks()), (1027, m));
    c
}

#[test]
fn summary_counts_follow_the_geometry() {
    let table: [(u64, &[u16]); 6] = [
        (1, &[1]),
        (1006, &[1006]),
        (1007, &[1007]),
        (1008, &[1007, 1]),
        (2014, &[1007, 1007]),
        (2015, &[1007, 1007, 1]),
    ];
    for (m, counts) in table {
        let c = with_bitmaps(m);
        assert_eq!(c.group.summary_blocks(), counts.len() as u64);
        assert_eq!(counts.iter().map(|&n| u64::from(n)).sum::<u64>(), m);
        for (j, &count) in counts.iter().enumerate() {
            let address = 1027 + m + j as u64;
            assert_eq!(summary_count(m, j as u64), Some(count));
            let values: Vec<_> = (1..=count)
                .map(|i| SummaryEntry {
                    free: i,
                    longest: 1,
                })
                .collect();
            let mut out = [0; 4096];
            Summary::encode(j as u64, &values, 5, &c, &mut out).unwrap();
            dump(&format!("case_summary_{m}_{j}"), &out);
            assert_eq!(u16::from_le_bytes([out[38], out[39]]), count);
            let decode = |b: &Block| {
                Summary::decode(b, address, Generation::Exactly(5), &c).map(|s| {
                    (
                        s.index(),
                        s.envelope().count,
                        s.entry(usize::from(count) - 1),
                    )
                })
            };
            let last = values.last().copied();
            assert_eq!(decode(&out), Ok((j as u64, count, last)));
            // Every other count in range, resealed, and one past the block.
            for wrong in [1, 2, count - 1, count + 1, 1006, 1007] {
                if wrong == count || !(1..=1007).contains(&wrong) {
                    continue;
                }
                assert_eq!(
                    decode(&patch(&out, |b| put16(b, 38, wrong))),
                    Err(err(
                        Structure::Summary,
                        address,
                        None,
                        Field::Count,
                        Problem::Expected {
                            expected: count.into(),
                            actual: wrong.into(),
                        },
                    ))
                );
            }
            for outside in [0, 1008, u16::MAX] {
                assert_eq!(
                    decode(&patch(&out, |b| put16(b, 38, outside))),
                    Err(err(
                        E,
                        address,
                        None,
                        Field::Count,
                        Problem::Range {
                            min: 1,
                            max: 1007,
                            actual: outside.into(),
                        },
                    ))
                );
            }
            // Each unused byte: the first, and the last before the checksum.
            // 1,007 entries fill the body, so a full block has none.
            let end = 64 + 4 * usize::from(count);
            assert_eq!(end == 4092, count == 1007);
            for offset in [end, 4091].into_iter().filter(|&o| o >= end && o < 4092) {
                assert_eq!(
                    decode(&patch(&out, |b| b[offset] = 0x80)),
                    Err(err(
                        Structure::Summary,
                        address,
                        None,
                        Field::Reserved,
                        Problem::NonzeroReserved {
                            offset: offset as u16
                        },
                    ))
                );
            }
            // The encoder takes exactly this many entries.
            let mut out = [0xa5; 4096];
            let short = &values[1..];
            assert_eq!(
                Summary::encode(j as u64, short, 5, &c, &mut out)
                    .unwrap_err()
                    .field,
                Field::Count
            );
            assert_eq!(out, [0; 4096]);
        }
        // An index past the last block is refused before any subtraction.
        for index in [counts.len() as u64, counts.len() as u64 + 1, u64::MAX] {
            assert_eq!(summary_count(m, index), None);
            let mut out = [0xa5; 4096];
            let e = Summary::encode(index, &[], 5, &c, &mut out).unwrap_err();
            assert_eq!(e.field, Field::Address);
            assert_eq!(out, [0; 4096]);
        }
    }
    assert_eq!(summary_count(0, 0), None);
}

/// Index and totals agree, and the bitmap is still the wrong one.
#[test]
fn a_summary_compares_only_with_its_own_group() {
    let c = ctx();
    let bits = |context: &Context| {
        let mut bits = [0; 4028];
        let fixed = context.group.data_start() - context.group.start();
        for i in (0..fixed).chain(context.group.size()..32_224) {
            bits[i as usize / 8] |= 1 << (i % 8);
        }
        bits
    };
    let bitmap = |context: &Context| {
        let mut out = [0; 4096];
        Bitmap::encode(0, &bits(context), 5, context, &mut out).unwrap();
        out
    };
    let mut volume = c;
    volume.volume_id[15] = 0xee;
    // Two groups the size of the fixture's, so their bitmaps can agree.
    let two = VolumeHeader {
        blocks: 2 + 2 * 32_224,
        groups: 2,
        ..volume_header(DATA_CHECK)
    };
    let group = Context::new(&two.encode(0, &mut [0; 4096]).unwrap(), 2).unwrap();
    let own = bitmap(&c);
    let at = |context: &Context| context.group.bitmap_start();
    let own = Bitmap::decode(&own, at(&c), Generation::Exactly(5), &c).unwrap();
    let mut out = [0; 4096];
    Summary::encode(0, &[own.summary()], 5, &c, &mut out).unwrap();
    let summary = Summary::decode(&out, 1028, Generation::Exactly(5), &c).unwrap();
    assert_eq!(summary.compare(&own), Ok(()));
    assert_eq!(group.volume_id, c.volume_id);
    for (context, field, problem) in [
        (
            volume,
            Field::VolumeId,
            Problem::Identity {
                expected: VOLUME,
                actual: volume.volume_id,
            },
        ),
        (
            group,
            Field::Group,
            Problem::Expected {
                expected: 1,
                actual: 2,
            },
        ),
    ] {
        let block = bitmap(&context);
        let other = Bitmap::decode(&block, at(&context), Generation::Exactly(5), &context).unwrap();
        assert_eq!((other.index(), other.summary()), (0, own.summary()));
        assert_eq!(
            summary.compare(&other),
            Err(err(Structure::Summary, 1028, None, field, problem))
        );
    }
}

/// Every byte of the volume ID shows in the error.
#[test]
fn a_volume_mismatch_shows_all_sixteen_bytes() {
    let c = ctx();
    let bitmap = fixtures::bitmap(1500, 5);
    let mut texts = vec![];
    for byte in 0..16 {
        let mut other = c;
        other.volume_id[byte] ^= 0x80;
        let e = Bitmap::decode(&bitmap, 1027, Generation::Exactly(5), &other).unwrap_err();
        let problem = Problem::Identity {
            expected: other.volume_id,
            actual: VOLUME,
        };
        assert_eq!(e, err(E, 1027, None, Field::VolumeId, problem));
        texts.push(e.to_string());
    }
    texts.sort();
    texts.dedup();
    assert_eq!(texts.len(), 16);
}

// Helpers on public inputs --------------------------------------------------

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

#[test]
fn a_binding_never_wraps_an_address() {
    let c = ctx();
    let binding =
        |item: Item, j| Binding::for_item(&c, 2, 2, &item, j).map(|b| (b.logical, b.physical));
    let top = u64::MAX;
    for (item, j, want) in [
        (written(10, 1029, 3), 2, Some((12, 1031))),
        (written(10, 1029, 3), 3, None),
        (written(10, 1029, 0), 0, None),
        (written(top - 1, 1029, 3), 1, Some((top, 1030))),
        (written(top - 1, 1029, 3), 2, None),
        (written(0, top - 1, 3), 1, Some((1, top))),
        (written(0, top - 1, 3), 2, None),
        (written(top, top, u32::MAX), u32::MAX - 1, None),
        (written(top, top, 1), 0, Some((top, top))),
    ] {
        assert_eq!(binding(item, j), want, "{item:?} {j}");
    }
}

/// `pack` lays out bytes only. The record's own decoder refuses what the
/// format forbids, and the leaf encoder runs it.
#[test]
fn packed_items_are_validated_by_the_leaf() {
    let c = ctx();
    let spec = |item, digests| ItemSpec { item, digests };
    let bad: [(&[ItemSpec<'_>], Field); 5] = [
        (&[spec(written(0, 1029, 0), &[])], Field::ItemBlocks),
        (
            &[
                spec(written(5, 1029, 1), &[1]),
                spec(written(4, 1030, 1), &[1]),
            ],
            Field::Key,
        ),
        (
            &[
                spec(written(0, 1029, 2), &[1, 2]),
                spec(written(1, 1040, 1), &[1]),
            ],
            Field::Key,
        ),
        (&[spec(written(0, 1028, 1), &[1])], Field::Physical),
        (
            &[spec(
                Item {
                    data_generation: 6,
                    ..written(0, 1029, 1)
                },
                &[1],
            )],
            Field::DataGeneration,
        ),
    ];
    for (items, field) in bad {
        let mut data_fork = [0xa5; FORK];
        let used = InlineItems::pack(items, true, &mut data_fork).unwrap();
        let record = InodeRecord {
            data_format: fork::EXTENTS,
            size: 4096,
            blocks: 1,
            data_bytes: used as u16,
            fork: data_fork,
            ..regular(2, 0o600)
        };
        let mut out = [0xa5; 4096];
        let e = InodeLeaf::encode(
            &envelope(Magic::Inode, 1030, 5),
            &[record],
            &tree(Magic::Inode, 0, 1030, Owner::Group, 5),
            &c,
            &mut out,
        )
        .unwrap_err();
        assert_eq!((e.field, e.address), (field, Some(1030)));
        assert_eq!(out, [0; 4096]);
    }
    // An absurd block count is a capacity refusal, not an overflow.
    let huge = written(0, 1029, u32::MAX);
    let mut data_fork = [0xa5; FORK];
    let e = InlineItems::pack(&[spec(huge, &[])], true, &mut data_fork).unwrap_err();
    assert!(matches!(e.problem, Problem::Capacity { capacity: 112, .. }));
    assert_eq!(data_fork, [0; FORK]);
}

#[test]
fn root_expectations_still_bound_the_fan_out() {
    // ROOT owns the golden directory; the typed gate leaves Position alone.
    let c = ctx();
    let v = owned(Magic::Directory, 1033, 5, 1, 1);
    for (position, ok) in [
        (Position::Root, true),
        (Position::Unknown, true),
        (Position::None, true),
        (Position::NonRoot, false),
    ] {
        let expect = Expect {
            position,
            ..tree(Magic::Directory, 0, 1033, ROOT, 5)
        };
        assert_eq!(DirLeaf::decode(&empty(&v), &expect, &c).is_ok(), ok);
    }
}

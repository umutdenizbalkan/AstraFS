// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Shared pieces of the provisional format 2 properties (META2a).
//!
//! Every target feeds its decoder three kinds of block: the input bytes as
//! read, the same bytes resealed so the block checksum passes, and a valid
//! seed built by the production encoders and then mutated. Seeds come only
//! from encoders, and malformed bytes come only from input or mutation, so
//! the encoders stay strict.

use astrafs_core::{
    Block,
    format2::{
        Context, Error, Field, Structure,
        dir::{self, DirEntry, DirLeaf},
        envelope::{
            self, CHECKSUM, Envelope, Expect, Generation, INODE_SLOTS, MAX_INODE, Magic, MagicRule,
            Owner, Position,
        },
        header::{Features, VolumeHeader, feature},
        inode::{self, FORK, InodeLeaf, InodeRecord, Timestamp, fork, mode},
        mapping::{
            ExtentLeaf, INLINE_ITEMS, InlineItems, Item, ItemSpec, MAX_DIGEST_BLOCKS, State,
        },
        node::InternalNode,
        orphan::OrphanLeaf,
    },
};

pub const VOLUME: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
pub const HASH_KEY: [u8; 16] = [
    0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xab, 0xac, 0xad, 0xae, 0xaf,
];
pub const PLAIN: Features = Features {
    compat: 0,
    ro_compat: 0,
    incompat: 0,
};
pub const DIGESTS: Features = Features {
    incompat: feature::INTEGRITY | feature::DATA_XXH64,
    ..PLAIN
};
pub const DATA_CHECK: Features = Features {
    incompat: feature::INTEGRITY | feature::DATA_XXH64 | feature::DATA_CHECK,
    ..PLAIN
};
/// The fixture geometry of `doc/format1-crc.md`: `B`, `N` and `J`.
pub const FIXTURE: (u64, u32, u32) = (32_226, 1, 1_024);
/// Three uneven groups of three bitmap blocks each.
pub const WIDE: (u64, u32, u32) = (200_000, 3, 512);

/// Input bytes read as fields. Reads past the end return zero.
pub struct Fields<'a> {
    input: &'a [u8],
    at: usize,
}

impl<'a> Fields<'a> {
    pub const fn new(input: &'a [u8]) -> Self {
        Self { input, at: 0 }
    }

    pub fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0; N];
        let rest = self.input.get(self.at..).unwrap_or(&[]);
        let n = rest.len().min(N);
        out[..n].copy_from_slice(&rest[..n]);
        self.at = self.at.saturating_add(N);
        out
    }

    pub fn u8(&mut self) -> u8 {
        self.bytes::<1>()[0]
    }

    pub fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.bytes())
    }

    pub fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.bytes())
    }

    pub fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.bytes())
    }

    /// A value in `[low, high]`, or `low` when the range is empty.
    pub fn within(&mut self, low: u64, high: u64) -> u64 {
        let value = self.u64();
        match high.checked_sub(low).map(|span| span.checked_add(1)) {
            None => low,
            Some(Some(n)) => low + value % n,
            Some(None) => value,
        }
    }

    /// Mostly a value in `[low, high]`, sometimes one just outside it.
    pub fn edge(&mut self, low: u64, high: u64) -> u64 {
        match self.u8() % 16 {
            0 => low,
            1 => high,
            2 => low.wrapping_sub(1),
            3 => high.wrapping_add(1),
            4 => u64::MAX,
            _ => self.within(low, high),
        }
    }
}

/// The input's first 4,096 bytes, zero-padded.
pub fn block_of(input: &[u8]) -> Block {
    let mut block = [0; 4096];
    let n = input.len().min(4096);
    block[..n].copy_from_slice(&input[..n]);
    block
}

pub fn volume_header(geometry: (u64, u32, u32), features: Features) -> VolumeHeader {
    let (blocks, groups, journal) = geometry;
    VolumeHeader {
        blocks,
        volume_id: VOLUME,
        generation: 1,
        features,
        groups,
        journal,
        hash_key: HASH_KEY,
        label: [0; 64],
    }
}

/// One of six contexts: three feature sets, and the fixture group or one
/// of the three groups of the wide geometry.
pub fn context(f: &mut Fields<'_>) -> Context {
    let choice = f.u8();
    let features = [PLAIN, DIGESTS, DATA_CHECK][usize::from(choice % 3)];
    let (geometry, group) = if choice & 4 == 0 {
        (FIXTURE, 1)
    } else {
        (WIDE, 1 + u32::from(choice >> 3) % 3)
    };
    let mut out = [0; 4096];
    let decoded = volume_header(geometry, features)
        .encode(0, &mut out)
        .expect("a valid fixture header");
    Context::new(&decoded, group).expect("a group of the layout")
}

/// An envelope of this context. Encoders set the count.
pub fn envelope(magic: Magic, address: u64, generation: u64, context: &Context) -> Envelope {
    Envelope {
        magic,
        address,
        volume_id: context.volume_id,
        group: context.group.id(),
        level: 0,
        count: 0,
        owner: 0,
        generation,
        owner_generation: 0,
    }
}

/// A dynamic-area address of this context.
pub fn dynamic(f: &mut Fields<'_>, context: &Context) -> u64 {
    f.within(context.group.data_start(), context.group.end() - 1)
}

const BOUNDARIES: [u64; 12] = [
    0,
    1,
    2,
    7,
    0xff,
    0xffff,
    1 << 32,
    1 << 51,
    1 << 56,
    1 << 62,
    u64::MAX - 1,
    u64::MAX,
];

/// One to eight edits of a valid seed: a byte XOR, a boundary value over an
/// aligned word, or an input value over an aligned half-word. Offsets
/// favour the first 512 bytes, where envelopes, tables and records start.
pub fn mutate(seed: &Block, f: &mut Fields<'_>) -> Block {
    let mut block = *seed;
    for _ in 0..=f.u8() % 8 {
        let kind = f.u8();
        let span = if kind & 1 == 0 { 512 } else { 4096 };
        let at = usize::from(f.u16()) % span;
        match (kind >> 1) % 4 {
            0 | 1 => block[at] ^= f.u8(),
            2 => {
                let at = at & !7;
                let value = BOUNDARIES[usize::from(f.u8()) % BOUNDARIES.len()];
                block[at..at + 8].copy_from_slice(&value.to_le_bytes());
            }
            _ => {
                let at = at & !1;
                block[at..at + 2].copy_from_slice(&f.u16().to_le_bytes());
            }
        }
    }
    block
}

/// CRC32C, bitwise and independent of the core: the C7 of a raw image.
pub fn crc32c(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ ((crc & 1) * 0x82f6_3b78);
        }
    }
    !crc
}

/// Store the canonical checksum that the stored magic and level select.
pub fn reseal(block: &mut Block) {
    let value = envelope::canonical(block);
    block[CHECKSUM..].copy_from_slice(&value.to_le_bytes());
}

/// Recompute C4 for each record the stored count names, then reseal.
pub fn reseal_records(block: &mut Block) {
    let count = usize::from(u16::from_le_bytes([block[38], block[39]])).min(INODE_SLOTS);
    for i in 0..count {
        let at = 64 + inode::RECORD * i;
        let record: &mut [u8; inode::RECORD] = (&mut block[at..at + inode::RECORD])
            .try_into()
            .expect("a record");
        let crc = inode::record_crc(record);
        record[252..].copy_from_slice(&crc.to_le_bytes());
    }
    reseal(block);
}

/// Whether a reseal gives the coverage a decoder expecting `magic` at
/// `level` selects, so that the decoder reaches its field checks.
pub fn same_coverage(block: &Block, magic: Magic, level: u8) -> bool {
    envelope::stored_coverage(block) == envelope::coverage(magic.bytes(), level)
}

/// The decoder contract. An accepted block is canonical: re-encoding the
/// decoded value reproduces every byte. A refused block names the address
/// the caller expected.
pub fn round_trip<T>(
    block: &Block,
    result: Result<T, Error>,
    address: u64,
    encode: impl FnOnce(&T, &mut Block) -> Result<(), Error>,
) -> Option<T> {
    match result {
        Ok(value) => {
            let mut again = [0x5a; 4096];
            if let Err(e) = encode(&value, &mut again) {
                panic!("an accepted block does not re-encode: {e}");
            }
            assert!(again == *block, "an accepted block is not canonical");
            Some(value)
        }
        Err(e) => {
            assert_eq!(e.address, Some(address), "{e}");
            None
        }
    }
}

/// A resealed block never fails its block checksum or a record C4.
pub fn past_checksum<T>(result: &Result<T, Error>) {
    if let Err(e) = result {
        let block = e.field == Field::Checksum
            && matches!(e.structure, Structure::Envelope | Structure::Header);
        assert!(!block && e.field != Field::RecordChecksum, "{e}");
    }
}

/// An encoder that refuses leaves nothing behind.
pub fn refused(out: &Block) {
    assert!(out.iter().all(|&b| b == 0), "a refused encoding left bytes");
}

fn word(block: &Block, at: usize) -> u64 {
    u64::from_le_bytes(block[at..at + 8].try_into().expect("eight bytes"))
}

/// What a typed tree decoder may accept, judged from the raw bytes: only its
/// own type and level, only in the dynamic area, and only an owner that its
/// type allows and the expectation names. Runs every tree decoder on `block`
/// under every owner expectation and both magic rules, all of which name the
/// stored address, type and level.
fn own_type_only(block: &Block, context: &Context) {
    let (address, owner, owner_generation) = (word(block, 8), word(block, 40), word(block, 56));
    let stored = Magic::ALL.into_iter().find(|m| m.bytes() == block[..8]);
    let Some(magic) = stored else { return };
    let level = block[36];
    let per_inode = [b"AFS2DIRT", b"AFS2EXTT"].contains(&(&magic.bytes()));
    let local = if per_inode {
        owner != 0 && owner < 1 << 56 && owner_generation != 0
    } else {
        owner == 0 && owner_generation == 0
    };
    let placed = context.group.data_start() <= address && address < context.group.end();
    let named = Owner::Inode {
        number: owner,
        generation: owner_generation,
    };
    let zero = Owner::Inode {
        number: 0,
        generation: 0,
    };
    for (owner, fits) in [
        (Owner::TypeRule, true),
        (Owner::Group, !per_inode),
        (named, per_inode),
        (zero, false),
    ] {
        for rule in [MagicRule::Exactly(magic, level), MagicRule::Loggable] {
            let expected = Expect {
                magic: rule,
                address,
                owner,
                generation: Generation::AtMost(u64::MAX),
                position: Position::Unknown,
            };
            let node = InternalNode::decode(block, &expected, context).is_ok();
            let leaves = [
                (
                    b"AFS2INOD",
                    InodeLeaf::decode(block, &expected, context).is_ok(),
                ),
                (
                    b"AFS2ORPH",
                    OrphanLeaf::decode(block, &expected, context).is_ok(),
                ),
                (
                    b"AFS2DIRT",
                    DirLeaf::decode(block, &expected, context).is_ok(),
                ),
                (
                    b"AFS2EXTT",
                    ExtentLeaf::decode(block, &expected, context).is_ok(),
                ),
            ];
            if node {
                assert!(
                    (1..=7).contains(&level),
                    "a node decoder took level {level}"
                );
            }
            for (own, accepted) in leaves {
                assert!(
                    !accepted || (block[..8] == own[..] && level == 0),
                    "another type's decoder took {magic:?} at level {level}"
                );
            }
            if node || leaves.iter().any(|l| l.1) {
                assert!(placed, "a tree block at {address}");
                assert!(local && fits, "{owner:?} for {magic:?}");
            }
        }
    }
}

/// [`own_type_only`] for a tree block, for the same bytes moved to any block
/// of the group, retyped as another tree and with another owner, each
/// resealed.
pub fn tree_rules(block: &Block, f: &mut Fields<'_>, context: &Context) {
    own_type_only(block, context);
    let change = f.u8();
    let mut other = *block;
    if change & 1 == 1 {
        let address = f.edge(context.group.start(), context.group.data_start());
        other[8..16].copy_from_slice(&address.to_le_bytes());
    }
    if change & 2 == 2 {
        let magic =
            [Magic::Inode, Magic::Orphan, Magic::Directory, Magic::Extent][usize::from(f.u8() % 4)];
        other[..8].copy_from_slice(&magic.bytes());
    }
    if change & 4 == 4 {
        let owner = f.edge(1, MAX_INODE);
        other[40..48].copy_from_slice(&owner.to_le_bytes());
    }
    if change & 8 == 8 {
        let generation = u64::from(f.u8() % 3);
        other[56..64].copy_from_slice(&generation.to_le_bytes());
    }
    reseal(&mut other);
    own_type_only(&other, context);
}

/// Up to `limit` written or unwritten items of at most `most` blocks, in
/// increasing, disjoint logical order, in the dynamic area, with
/// generations at most `newest`. Written items carry one drawn digest per
/// block when `INTEGRITY` is on, which caps them at 64 blocks.
pub fn items(
    f: &mut Fields<'_>,
    context: &Context,
    newest: u64,
    limit: usize,
    most: u32,
) -> Vec<(Item, Vec<u64>)> {
    let integrity = context.features.integrity();
    let group = &context.group;
    let mut next = u64::from(f.u8());
    let mut out = Vec::new();
    for _ in 0..usize::from(f.u8()) % (limit + 1) {
        let state = if f.u8().is_multiple_of(4) {
            State::Unwritten
        } else {
            State::Written
        };
        let cap = if integrity && state == State::Written {
            most.min(MAX_DIGEST_BLOCKS)
        } else {
            most
        };
        let blocks = 1 + f.u32() % cap;
        let room = group.end() - group.data_start();
        let physical = group.data_start() + f.u64() % (room - u64::from(blocks) + 1);
        let allocation_generation = f.within(1, newest);
        let data_generation = match state {
            State::Written => f.within(allocation_generation, newest),
            State::Unwritten => 0,
        };
        let item = Item {
            logical: next,
            physical,
            blocks,
            state,
            allocation_generation,
            data_generation,
        };
        let digests = if item.has_digests(integrity) {
            (0..blocks).map(|_| f.u64()).collect()
        } else {
            Vec::new()
        };
        next += u64::from(blocks) + u64::from(f.u8() % 4);
        out.push((item, digests));
    }
    out
}

pub fn specs(items: &[(Item, Vec<u64>)]) -> Vec<ItemSpec<'_>> {
    items
        .iter()
        .map(|(item, digests)| ItemSpec {
            item: *item,
            digests,
        })
        .collect()
}

fn time(f: &mut Fields<'_>) -> Timestamp {
    Timestamp {
        seconds: f.u64() as i64,
        nanoseconds: f.u32() % 1_000_000_000,
    }
}

/// One record of each type in turn, mostly valid. Numbers increase from
/// `first`. Inline items that do not fit fall back to an empty fork.
pub fn record(f: &mut Fields<'_>, number: u64, newest: u64, context: &Context) -> InodeRecord {
    let mut r = InodeRecord {
        number,
        generation: 1 + u64::from(f.u32()),
        links: 1 + u32::from(f.u8()),
        uid: f.u32(),
        gid: f.u32(),
        blocks: f.within(0, context.group.size()),
        atime: time(f),
        mtime: time(f),
        ctime: time(f),
        birth: time(f),
        change: f.u64(),
        ..InodeRecord::default()
    };
    let permissions = f.u16() & 0o7777;
    let kind = if number == 1 { 1 } else { f.u8() % 8 };
    match kind {
        0 => {
            r.mode = mode::S_IFREG | permissions;
            r.size = f.u64() >> 1;
            let drawn = items(f, context, newest, INLINE_ITEMS, 9);
            let mut fork = [0; FORK];
            let integrity = context.features.integrity();
            if !drawn.is_empty()
                && let Ok(used) = InlineItems::pack(&specs(&drawn), integrity, &mut fork)
            {
                r.data_format = fork::EXTENTS;
                r.data_bytes = used as u16;
                r.fork = fork;
            }
        }
        1 => {
            r.mode = mode::S_IFDIR | permissions;
            r.links = 2 + u32::from(f.u8());
            r.type_word = if number == 1 {
                1
            } else {
                f.within(1, MAX_INODE)
            };
            if f.u8() & 1 == 1 {
                r.data_format = fork::TREE;
                r.size = 4096 * f.within(1, 1 << 20);
                r.data_bytes = 16;
                r.fork[..8].copy_from_slice(&dynamic(f, context).to_le_bytes());
                r.fork[8] = f.u8() % 8;
            }
        }
        2 => {
            r.mode = mode::S_IFLNK | 0o777;
            let length = 1 + usize::from(f.u8()) % FORK;
            r.data_format = fork::INLINE;
            r.size = length as u64;
            r.data_bytes = length as u16;
            for byte in &mut r.fork[..length] {
                *byte = f.u8();
            }
        }
        3 | 4 => {
            r.mode = if kind == 3 {
                mode::S_IFCHR
            } else {
                mode::S_IFBLK
            } | permissions;
            r.type_word = f.u64();
        }
        5 => r.mode = mode::S_IFIFO | permissions,
        6 => r.mode = mode::S_IFSOCK | permissions,
        _ => {
            r.mode = mode::S_IFLNK | 0o777;
            r.size = f.within(FORK as u64 + 1, inode::MAX_SYMLINK);
            r.data_format = fork::EXTENTS;
            let allocation_generation = f.within(1, newest);
            let item = Item {
                logical: 0,
                physical: dynamic(f, context),
                blocks: 1,
                state: State::Written,
                allocation_generation,
                data_generation: f.within(allocation_generation, newest),
            };
            let digests = [f.u64()];
            let digests = &digests[..usize::from(item.has_digests(context.features.integrity()))];
            let spec = [ItemSpec { item, digests }];
            let integrity = context.features.integrity();
            match InlineItems::pack(&spec, integrity, &mut r.fork) {
                Ok(used) => r.data_bytes = used as u16,
                Err(e) => panic!("one block always fits: {e}"),
            }
        }
    }
    r
}

/// Up to `limit` records with increasing numbers, from 1 or later.
pub fn records(
    f: &mut Fields<'_>,
    newest: u64,
    context: &Context,
    limit: usize,
) -> Vec<InodeRecord> {
    let mut number = 1 + u64::from(f.u8() % 3);
    let mut out = Vec::new();
    for _ in 0..usize::from(f.u8()) % (limit + 1) {
        out.push(record(f, number, newest, context));
        number += 1 + u64::from(f.u8() % 4);
    }
    out
}

/// Directory entries with valid names and keys, sorted by key. Names use
/// one to sixteen input bytes, with 0 and `/` replaced.
pub fn names(f: &mut Fields<'_>, limit: usize) -> Vec<(u64, u64, u8, Vec<u8>)> {
    let mut out: Vec<(u64, u64, u8, Vec<u8>)> = Vec::new();
    for _ in 0..usize::from(f.u8()) % (limit + 1) {
        let length = 1 + usize::from(f.u8() % 16);
        let mut name: Vec<u8> = (0..length)
            .map(|_| match f.u8() {
                0 | b'/' => b'_',
                b => b,
            })
            .collect();
        if name == b"." || name == b".." {
            name.push(b'x');
        }
        if out.iter().any(|e| e.3 == name) {
            continue;
        }
        // The collision counter makes each key unique among equal hashes.
        let mut c = 0;
        let key = loop {
            match dir::entry_key(&HASH_KEY, &name, c) {
                Some(key) if out.iter().all(|e| e.0 != key) => break Some(key),
                Some(_) if c < 127 => c += 1,
                _ => break None,
            }
        };
        let Some(key) = key else { continue };
        let inode = f.within(1, MAX_INODE);
        let kind = dir::ENTRY_TYPES[usize::from(f.u8()) % dir::ENTRY_TYPES.len()];
        out.push((key, inode, kind, name));
    }
    out.sort_by_key(|e| e.0);
    out
}

pub fn entries(names: &[(u64, u64, u8, Vec<u8>)]) -> Vec<DirEntry<'_>> {
    names
        .iter()
        .map(|(key, inode, kind, name)| DirEntry {
            key: *key,
            inode: *inode,
            kind: *kind,
            name,
        })
        .collect()
}

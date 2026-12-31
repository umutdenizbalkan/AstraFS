// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Traversal against a sorted list of keys: reference A, all four kinds,
//! boundaries, malformed trees and random shapes.

use crate::{
    grove::{
        Built, Kind, Shelf, ShelfError, at_rest, context, extent, find_later, leaf, node, seal,
        tree,
    },
    rig::Rng,
};
use astrafs_core::{
    Block,
    format2::{
        Context, Error, Field, Problem, Structure,
        anchor::Anchor,
        inode::{InodeRecord, fork, mode},
        tree::{
            Cursor, Directory, Extents, FileMap, Inodes, MAX_HEIGHT, Orphans, Root, TreeError,
            directory_root, extent_root, lookup, orphan_root,
        },
        view::{Counts, View, ViewError},
    },
};
use std::collections::BTreeMap;

type Failure = TreeError<ShelfError>;

fn pages() -> Vec<Block> {
    vec![[0xa5; 4096]; MAX_HEIGHT]
}

fn stored(block: &Block) -> u32 {
    u32::from_le_bytes(block[4092..].try_into().unwrap())
}

/// A bitwise CRC32C, for reference A.
fn crc(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0u32, |crc, &byte| {
        (0..8).fold(crc ^ u32::from(byte), |c, _| {
            (c >> 1) ^ if c & 1 == 1 { 0x82f6_3b78 } else { 0 }
        })
    })
}

/// Exact lookup of `key`: found or not, and what it cost. The lookup that waits for its
/// reads has to agree in everything (AFS-KCORE1a).
fn find<K: Kind>(
    ctx: &Context,
    newest: u64,
    shelf: &mut Shelf,
    root: &Root<K>,
    key: u64,
) -> Result<(Option<u64>, Counts), Failure> {
    let base = at_rest(ctx, newest);
    let before = shelf.reads.len();
    let mut view = View::new(shelf, &base);
    let mut page = [0xa5; 4096];
    let result = lookup(&mut view, root, key, &mut page).map(|found| {
        let path: Vec<_> = found.path().map(|c| c.to_owned()).collect();
        (found.item.as_ref().map(|i| K::key(i, ctx)), path)
    });
    let counts = view.counts;
    let between = shelf.reads.len();
    let (later, later_counts) = find_later(&base, shelf, root, key, |i| K::key(i, ctx));
    assert_eq!((&later, later_counts), (&result, counts), "{key}");
    assert_eq!(shelf.reads[between..], shelf.reads[before..between]);
    // The callers count those of one lookup.
    shelf.reads.truncate(between);
    let (item, path) = result?;
    let path: Vec<_> = path.iter().map(|c| (c.address(), c.level())).collect();
    assert_eq!(path[0], (root.address(), root.level()));
    assert!(path.is_sorted_by(|a, b| a.1 == b.1 + 1));
    assert_eq!(path.len() as u64, counts.visits);
    Ok((item, counts))
}

/// All keys from `start` on, `step` items per call.
fn scan<K: Kind>(
    ctx: &Context,
    newest: u64,
    shelf: &mut Shelf,
    root: &Root<K>,
    start: u64,
    step: usize,
) -> Result<(Vec<u64>, Counts), Failure> {
    let base = at_rest(ctx, newest);
    let mut view = View::new(shelf, &base);
    let mut pages = pages();
    let mut cursor = Cursor::seek(&view, root, start, &mut pages)?;
    let mut out = Vec::new();
    loop {
        let n = cursor.take(&mut view, step, |item| {
            assert_eq!(K::raw(&item), K::key(&item, ctx));
            out.push(K::raw(&item));
        })?;
        if n < step {
            break;
        }
    }
    // The end is final and costs nothing.
    let before = view.counts;
    assert!(cursor.next(&mut view)?.is_none());
    assert_eq!(view.counts, before);
    assert_eq!(cursor.visits(), before.visits);
    Ok((out, before))
}

/// Compare a tree with its key list at `probes` and in full.
fn compare<K: Kind>(ctx: &Context, built: &Built<K>, probes: impl Iterator<Item = u64>) {
    let mut shelf = Shelf::new(built.blocks.clone());
    let height = u64::from(built.root.level()) + 1;
    for probe in probes {
        let (item, counts) = find(ctx, 5, &mut shelf, &built.root, probe).unwrap();
        assert_eq!(
            item,
            built.keys.binary_search(&probe).ok().map(|_| probe),
            "{probe}"
        );
        assert!(counts.visits <= height && counts.reads == counts.visits);
        let base = at_rest(ctx, 5);
        let mut view = View::new(&mut shelf, &base);
        let mut pages = pages();
        let mut cursor = Cursor::seek(&view, &built.root, probe, &mut pages).unwrap();
        let next = cursor.next(&mut view).unwrap().map(|i| K::key(&i, ctx));
        let model = built.keys.iter().find(|k| **k >= probe).copied();
        assert_eq!(next, model, "seek {probe}");
        // One path, and at most the way to the next leaf.
        assert!(view.counts.visits < 2 * height);
    }
    for step in [1, 3, usize::MAX] {
        shelf.reads.clear();
        let (keys, counts) = scan(ctx, 5, &mut shelf, &built.root, 0, step).unwrap();
        assert_eq!(keys, built.keys);
        let blocks = built.blocks.len() as u64;
        assert_eq!((counts.visits, counts.reads), (blocks, blocks));
        let mut reads = shelf.reads.clone();
        reads.sort_unstable();
        assert!(reads.iter().eq(built.blocks.keys()));
    }
}

/// Reference A, entry by entry. The bytes are written here without the
/// codecs and compared with theirs.
#[allow(clippy::type_complexity)]
pub fn reference(ctx: &Context) -> Built<Orphans> {
    let rows: [(u64, u8, &[(u64, u64)], u32); 7] = [
        (1030, 2, &[(2, 1031), (50, 1032)], 0xf4b7_2a5a),
        (1031, 1, &[(2, 1033), (20, 1034)], 0x4cd4_3598),
        (1032, 1, &[(50, 1035), (90, 1036)], 0xc4dc_1a82),
        (1033, 0, &[(3, 0), (8, 0)], 0xf933_87e4),
        (1034, 0, &[(24, 0), (49, 0)], 0x6ce7_08d0),
        (1035, 0, &[(51, 0), (72, 0)], 0x1042_b609),
        (1036, 0, &[(90, 0), (99, 0)], 0xf9f7_1b9a),
    ];
    let mut blocks = BTreeMap::new();
    for (home, level, entries, c2) in rows {
        let mut raw = [0; 4096];
        raw[..8].copy_from_slice(b"AFS2ORPH");
        raw[8..16].copy_from_slice(&home.to_le_bytes());
        raw[16..32].copy_from_slice(&core::array::from_fn::<u8, 16, _>(|i| i as u8));
        raw[32] = 1;
        raw[36] = level;
        raw[38] = entries.len() as u8;
        raw[48] = 5;
        for (i, (key, child)) in entries.iter().enumerate() {
            let at = 64 + if level == 0 { 32 } else { 16 } * i;
            raw[at..at + 8].copy_from_slice(&key.to_le_bytes());
            if level == 0 {
                raw[at + 8] = 1; // unlinked
            } else {
                raw[at + 8..at + 16].copy_from_slice(&child.to_le_bytes());
            }
        }
        let sum = crc(&raw[..4092]);
        raw[4092..].copy_from_slice(&sum.to_le_bytes());
        assert_eq!(sum, c2, "{home}");
        let keys: Vec<_> = entries.iter().map(|e| e.0).collect();
        let encoded = if level == 0 {
            leaf::<Orphans>(ctx, home, 5, &keys)
        } else {
            node::<Orphans>(ctx, home, level, 5, entries)
        };
        assert!(raw == encoded, "{home}");
        blocks.insert(home, raw);
    }
    Built {
        root: Orphans::root(1030, 2),
        blocks,
        keys: vec![3, 8, 24, 49, 51, 72, 90, 99],
    }
}

fn reference_context() -> Context {
    context(32_226, 1, 1_024, 1)
}

/// The error of a scan that must fail, and how many items came first.
fn broken<K: Kind>(
    ctx: &Context,
    newest: u64,
    shelf: &mut Shelf,
    root: &Root<K>,
) -> (Error, Vec<u64>) {
    let base = at_rest(ctx, newest);
    let mut view = View::new(shelf, &base);
    let mut pages = pages();
    let mut cursor = Cursor::seek(&view, root, 0, &mut pages).unwrap();
    let mut keys = Vec::new();
    let error = loop {
        match cursor.next(&mut view) {
            Ok(Some(item)) => keys.push(K::key(&item, ctx)),
            Ok(None) => panic!("the scan passed: {keys:?}"),
            Err(e) => break *e.structure().unwrap_or_else(|| panic!("{e:?}")),
        }
    };
    // Final: a second call neither reads nor passes the bad block.
    let reads = view.counts;
    let again = cursor.next(&mut view).err().unwrap();
    assert_eq!(*again.structure().unwrap(), error);
    assert_eq!(view.counts, reads);
    (error, keys)
}

fn out_of_range(at: u64, index: u16, min: u64, max: u64, actual: u64) -> Error {
    Error {
        structure: Structure::OrphanLeaf,
        address: Some(at),
        index: Some(index),
        field: Field::Key,
        problem: Problem::Range { min, max, actual },
    }
}

#[test]
fn reference_a_lookups_seeks_and_scan() {
    let ctx = reference_context();
    let built = reference(&ctx);
    compare(&ctx, &built, 0..=100);
    let mut shelf = Shelf::new(built.blocks.clone());
    assert_eq!(find(&ctx, 5, &mut shelf, &built.root, 50).unwrap().0, None);
    for (start, want) in [(49, &[49, 51][..]), (50, &[51, 72])] {
        let (keys, _) = scan(&ctx, 5, &mut shelf, &built.root, start, 1).unwrap();
        assert_eq!(keys[..2], *want);
    }
    // Below the first separator no leaf is needed.
    let (item, counts) = find(&ctx, 5, &mut shelf, &built.root, 1).unwrap();
    assert_eq!((item, counts.visits), (None, 1));
    // The first items cost one path.
    shelf.reads.clear();
    let base = at_rest(&ctx, 5);
    let mut view = View::new(&mut shelf, &base);
    let mut pages = pages();
    let mut cursor = Cursor::seek(&view, &built.root, 0, &mut pages).unwrap();
    for (key, visits) in [(3, 3), (8, 3), (24, 4), (49, 4), (51, 6)] {
        let item = cursor.next(&mut view).unwrap().unwrap();
        assert_eq!(item.inode, key);
        assert_eq!(cursor.visits(), visits);
    }
    assert_eq!(cursor.path().count(), 3);
}

/// Every key of a leaf must respect the interval that its ancestors leave,
/// even if nobody asked for it.
#[test]
fn reference_a_inherited_interval() {
    let ctx = reference_context();
    let built = reference(&ctx);
    let edit = |home: u64, block: Block| {
        let mut shelf = Shelf::new(built.blocks.clone());
        shelf.blocks.insert(home, block);
        shelf
    };
    let at_1034 = |keys: &[u64]| leaf::<Orphans>(&ctx, 1034, 5, keys);

    let high = at_1034(&[24, 50]);
    assert_eq!(stored(&high), 0x7216_82da);
    let mut shelf = edit(1034, high);
    let want = out_of_range(1034, 1, 20, 49, 50);
    assert_eq!(broken(&ctx, 5, &mut shelf, &built.root), (want, vec![3, 8]));
    let error = find(&ctx, 5, &mut shelf, &built.root, 24).unwrap_err();
    assert_eq!(error.structure(), Some(&want));
    // Lookups that never reach the leaf cannot see it.
    assert_eq!(
        find(&ctx, 5, &mut shelf, &built.root, 51).unwrap().0,
        Some(51)
    );

    let mut shelf = edit(1034, at_1034(&[19, 49]));
    let want = out_of_range(1034, 0, 20, 49, 19);
    assert_eq!(broken(&ctx, 5, &mut shelf, &built.root).0, want);
    let error = find(&ctx, 5, &mut shelf, &built.root, 49).unwrap_err();
    assert_eq!(error.structure(), Some(&want));

    // A separator equal to the inherited upper bound.
    let bad = node::<Orphans>(&ctx, 1031, 1, 5, &[(2, 1033), (50, 1034)]);
    let mut shelf = edit(1031, bad);
    let (error, _) = broken(&ctx, 5, &mut shelf, &built.root);
    assert_eq!(
        (error.structure, error.address, error.field),
        (Structure::InternalNode, Some(1031), Field::Key)
    );

    // The same child under two parents: its keys fit only one of them.
    let bad = node::<Orphans>(&ctx, 1032, 1, 5, &[(50, 1034), (90, 1036)]);
    let mut shelf = edit(1032, bad);
    let (error, keys) = broken(&ctx, 5, &mut shelf, &built.root);
    assert_eq!(error, out_of_range(1034, 0, 50, 89, 24));
    assert_eq!(keys, [3, 8, 24, 49]);
    // An empty child would fit anywhere, so the envelope forbids it.
    let mut empty = at_1034(&[24]);
    empty[38] = 0;
    empty[64..96].fill(0);
    seal(&mut empty);
    let mut shelf = edit(1034, empty);
    let (error, _) = broken(&ctx, 5, &mut shelf, &built.root);
    assert_eq!((error.address, error.field), (Some(1034), Field::Count));
}

/// The generation bound of the view, without a journal. `pins.rs` repeats
/// this with committed images.
#[test]
fn reference_a_generation_bound() {
    let ctx = reference_context();
    let built = reference(&ctx);
    let mut shelf = Shelf::new(built.blocks.clone());
    let newer = leaf::<Orphans>(&ctx, 1034, 6, &[24, 48]);
    assert_eq!(stored(&newer), 0x0bd6_c87b);
    shelf.blocks.insert(1034, newer);
    let (error, _) = broken(&ctx, 5, &mut shelf, &built.root);
    assert_eq!(
        (error.address, error.field),
        (Some(1034), Field::Generation)
    );
    let (keys, _) = scan(&ctx, 6, &mut shelf, &built.root, 0, 2).unwrap();
    assert_eq!(keys, [3, 8, 24, 48, 51, 72, 90, 99]);
}

/// Shapes with gaps, exact separators and scattered addresses.
fn shapes<K: Kind>(ctx: &Context, keys: &[u64], per_leaf: usize, rng: &mut Rng) {
    for (height, fan) in [(1, 251), (2, 4), (3, 3), (7, 2)] {
        let leaves: Vec<_> = keys.chunks(per_leaf).map(<[u64]>::to_vec).collect();
        let group = ctx.group;
        let room = group.end() - group.data_start();
        let offset = rng.below(room);
        let mut n = 0;
        // A prime that divides no group size here, so no address repeats.
        let address = || {
            n += 1;
            group.data_start() + (offset + n * 7919) % room
        };
        let mut pick = Rng(rng.next() | 1);
        let split = |previous: Option<u64>, first: u64| {
            let low = previous.map_or(0, |p| p + 1);
            low + pick.below(first - low + 1)
        };
        let built = tree::<K>(ctx, 5, &leaves, height, fan, address, split);
        let mut probes: Vec<_> = keys
            .iter()
            .flat_map(|k| [k.saturating_sub(1), *k, k.saturating_add(1)])
            .collect();
        probes.extend([0, 1, u64::MAX - 1, u64::MAX]);
        for block in built.blocks.values().filter(|b| b[36] != 0) {
            let entries = block[64..4080].as_chunks::<16>().0;
            let separators = entries
                .iter()
                .map(|e| u64::from_le_bytes(e[..8].try_into().unwrap()));
            probes.extend(separators);
        }
        if keys.len() > 50 {
            let all = std::mem::take(&mut probes);
            probes = (0..if cfg!(debug_assertions) { 30 } else { 300 })
                .map(|_| all[rng.below(all.len() as u64) as usize])
                .collect();
        }
        compare(ctx, &built, probes.into_iter());
    }
}

/// `count` distinct sorted keys at least `gap` apart, below `limit`, with
/// the last possible one.
fn random_keys(rng: &mut Rng, count: usize, gap: u64, first: u64, limit: u64) -> Vec<u64> {
    let mut keys: Vec<_> = (0..count)
        .map(|i| match i % 3 {
            0 => first + rng.below(limit - first),
            1 => first + rng.below(4096),
            _ => limit - 1 - rng.below(4096),
        })
        .chain([first, limit - 1])
        .collect();
    keys.sort_unstable();
    keys.reverse();
    keys.dedup_by(|a, b| b.abs_diff(*a) < gap);
    keys.reverse();
    if keys[0] != first && keys[0] - first >= gap {
        keys.insert(0, first);
    }
    keys
}

/// One group of the minimum size, then the last of three uneven groups. A
/// debug build runs smaller trees and fewer probes.
fn against_sorted_models<K: Kind>(seed: u64, per_leaf: usize, gap: u64, first: u64, limit: u64) {
    println!("SEED,{:?},{seed:#x}", K::MAGIC);
    let mut rng = Rng(seed);
    for ctx in [context(581, 1, 512, 1), context(200_000, 3, 512, 3)] {
        let large = if cfg!(debug_assertions) { 100 } else { 600 };
        let most = if ctx.group.size() < 1000 { 12 } else { large };
        for count in [6, most] {
            let keys = random_keys(&mut rng, count, gap, first, limit);
            shapes::<K>(&ctx, &keys, per_leaf.min(count / 4 + 1), &mut rng);
        }
    }
}

#[test]
fn inodes_against_sorted_models() {
    against_sorted_models::<Inodes>(0x2c11, 15, 1, 1, 1 << 56);
}

#[test]
fn orphans_against_sorted_models() {
    against_sorted_models::<Orphans>(0x2c12, 125, 1, 2, 1 << 56);
}

#[test]
fn directories_against_sorted_models() {
    against_sorted_models::<Directory>(0x2c13, 40, 1, 0, 1 << 62);
}

#[test]
fn extents_against_sorted_models() {
    against_sorted_models::<Extents>(0x2c14, 91, 3, 0, (1 << 51) - 8);
}

/// Full nodes, full leaves and a root at level 7 above nodes with one child.
#[test]
fn full_fanout_and_full_height() {
    let ctx = context(1 << 36, 4, 512, 4);
    // Blocks beyond 2^32, at both ends of the group's dynamic area.
    assert!(ctx.group.data_start() > 1 << 35);
    let mut low = ctx.group.data_start() - 1;
    let mut high = ctx.group.end();
    let mut address = || {
        std::mem::swap(&mut low, &mut high);
        if low < high {
            low += 1;
            low
        } else {
            low -= 1;
            low
        }
    };
    let leaves: Vec<Vec<u64>> = (0..251 * 3)
        .map(|i| (0..15).map(|j| 1 + 40 * i + 2 * j).collect())
        .collect();
    let built = tree::<Inodes>(&ctx, 5, &leaves, 2, 251, &mut address, |_, first| first);
    let full = |b: &&Block| b[36] == 1 && b[38..40] == 251u16.to_le_bytes();
    assert_eq!(built.blocks.values().filter(full).count(), 3);
    assert_eq!(built.blocks.len(), 251 * 3 + 3 + 1);
    compare(
        &ctx,
        &built,
        (0..30_200).step_by(if cfg!(debug_assertions) { 1_997 } else { 97 }),
    );

    let leaves: Vec<Vec<u64>> = (0..251).map(|i| vec![3 + 10 * i]).collect();
    let built = tree::<Orphans>(&ctx, 5, &leaves, 1, 251, &mut address, |_, first| first - 1);
    compare(
        &ctx,
        &built,
        (0..2_600).step_by(if cfg!(debug_assertions) { 37 } else { 1 }),
    );

    // Two leaves under two chains of nodes with one child.
    let leaves = [vec![10], vec![20, 30]];
    let built = tree::<Extents>(&ctx, 5, &leaves, 7, 251, &mut address, |_, first| first);
    assert_eq!(built.blocks.len(), 1 + 2 * 7);
    compare(&ctx, &built, 0..40);
    let mut shelf = Shelf::new(built.blocks.clone());
    let (_, counts) = find(&ctx, 5, &mut shelf, &built.root, 20).unwrap();
    assert_eq!((counts.visits, counts.reads), (8, 8));
    // Seven pages are one too few for eight levels.
    let base = at_rest(&ctx, 5);
    let view = View::new(&mut shelf, &base);
    let mut few = vec![[0; 4096]; 7];
    assert_eq!(
        Cursor::seek(&view, &built.root, 0, &mut few).err(),
        Some(TreeError::Pages {
            needed: 8,
            available: 7
        })
    );
    println!(
        "COST,height 8,lookup,8 visits,8 reads,1 page,{} steps",
        counts.steps
    );
}

/// Absent trees, a root leaf without items, and forks without a tree.
#[test]
fn absent_and_empty_trees() {
    let ctx = context(581, 1, 512, 1);
    assert_eq!(orphan_root(&Anchor::default()), None);
    let start = ctx.group.data_start();
    // `mkfs` never writes an empty inode root, but the codec allows one.
    let mut shelf = Shelf::new([(start, leaf::<Inodes>(&ctx, start, 5, &[]))].into());
    let root = Inodes::root(start, 0);
    assert_eq!(find(&ctx, 5, &mut shelf, &root, 1).unwrap().0, None);
    assert_eq!(scan(&ctx, 5, &mut shelf, &root, 0, 1).unwrap().0, []);
    // Neither do the other kinds, whose absent tree has no root at all.
    let kinds = [
        leaf::<Orphans>(&ctx, start, 5, &[]),
        leaf::<Directory>(&ctx, start, 5, &[]),
        leaf::<Extents>(&ctx, start, 5, &[]),
    ];
    for (i, block) in kinds.into_iter().enumerate() {
        shelf.blocks.insert(start, block);
        let found = match i {
            0 => scan(&ctx, 5, &mut shelf, &Orphans::root(start, 0), 0, 1),
            1 => scan(&ctx, 5, &mut shelf, &Directory::root(start, 0), 0, 1),
            _ => scan(&ctx, 5, &mut shelf, &Extents::root(start, 0), 0, 1),
        };
        assert_eq!(found.unwrap().0, []);
    }

    let record = |mode, data_format| InodeRecord {
        mode,
        data_format,
        ..InodeRecord::default()
    };
    let (dir, file, link) = (mode::S_IFDIR, mode::S_IFREG, mode::S_IFLNK);
    assert_eq!(directory_root(&record(dir, fork::EMPTY)), Ok(None));
    assert_eq!(extent_root(&record(file, fork::EMPTY)), Ok(FileMap::Empty));
    assert_eq!(
        extent_root(&record(file, fork::EXTENTS)),
        Ok(FileMap::Inline)
    );
    assert_eq!(
        extent_root(&record(link, fork::EXTENTS)),
        Ok(FileMap::Inline)
    );
    assert_eq!(
        extent_root(&record(link, fork::INLINE)),
        Ok(FileMap::Target)
    );
    assert_eq!(
        directory_root(&record(file, fork::TREE)).unwrap_err().field,
        Field::Mode
    );
    for (mode, format) in [(dir, fork::TREE), (link, fork::TREE), (file, fork::INLINE)] {
        let error = extent_root(&record(mode, format)).unwrap_err();
        assert_eq!(error.field, Field::DataForkFormat);
    }
}

/// Structural damage with correct checksums. Each fails with the block and
/// the field, reads nothing outside the group, and stops.
#[test]
fn malformed_trees() {
    let ctx = context(200_000, 3, 512, 2);
    let start = ctx.group.data_start();
    let leaves = [vec![10, 14], vec![20, 24], vec![30, 34], vec![40, 44]];
    let mut next = start;
    let address = || {
        next += 5;
        next
    };
    let built = tree::<Extents>(&ctx, 5, &leaves, 2, 2, address, |_, first| first);
    let root = built.root.address();
    let child = |block: u64, i: usize| {
        let b = &built.blocks[&block];
        u64::from_le_bytes(b[72 + 16 * i..80 + 16 * i].try_into().unwrap())
    };
    let (left, right) = (child(root, 0), child(root, 1));
    let first = child(left, 0);
    type Change = (&'static str, u64, Box<dyn Fn(&mut Block)>, (u64, Field));
    let put = |at: usize, value: u64| {
        move |b: &mut Block| b[at..at + 8].copy_from_slice(&value.to_le_bytes())
    };
    let elsewhere = context(200_000, 3, 512, 1).group.data_start();
    let other_group = leaf::<Extents>(&context(200_000, 3, 512, 1), elsewhere, 5, &[10]);
    let changes: Vec<Change> = vec![
        (
            "self link",
            root,
            Box::new(put(72, root)),
            (root, Field::Level),
        ),
        (
            "link up",
            left,
            Box::new(put(72, root)),
            (root, Field::Level),
        ),
        (
            "level skipped",
            root,
            Box::new(put(72, first)),
            (first, Field::Level),
        ),
        (
            "other group",
            left,
            Box::new(put(72, elsewhere)),
            (left, Field::Child),
        ),
        (
            "fixed area",
            left,
            Box::new(put(72, ctx.group.start())),
            (left, Field::Child),
        ),
        (
            "zero child",
            left,
            Box::new(put(72, 0)),
            (left, Field::Child),
        ),
        (
            "past the end",
            left,
            Box::new(put(72, ctx.group.end())),
            (left, Field::Child),
        ),
        (
            "group number",
            first,
            Box::new(|b| b[32] = 1),
            (first, Field::Group),
        ),
        ("owner", first, Box::new(put(40, 78)), (first, Field::Owner)),
        (
            "owner generation",
            left,
            Box::new(put(56, 4)),
            (left, Field::OwnerGeneration),
        ),
        (
            "address",
            first,
            Box::new(put(8, first + 1)),
            (first, Field::Address),
        ),
        (
            "volume",
            right,
            Box::new(|b| b[16] ^= 1),
            (right, Field::VolumeId),
        ),
        (
            "generation",
            right,
            Box::new(put(48, 6)),
            (right, Field::Generation),
        ),
        (
            "level byte",
            first,
            Box::new(|b| b[36] = 1),
            (first, Field::Level),
        ),
        (
            "no item",
            first,
            Box::new(|b| b[38] = 0),
            (first, Field::Count),
        ),
        (
            "copied block",
            first,
            Box::new(move |b| *b = other_group),
            (first, Field::Address),
        ),
    ];
    for (name, block, change, want) in &changes {
        let mut shelf = Shelf::new(built.blocks.clone());
        let bytes = shelf.blocks.get_mut(block).unwrap();
        change(bytes);
        seal(bytes);
        let (error, _) = broken(&ctx, 5, &mut shelf, &built.root);
        assert_eq!(
            (error.address, error.field),
            (Some(want.0), want.1),
            "{name}"
        );
        assert!(
            shelf.reads.iter().all(|b| ctx.group.is_dynamic(*b)),
            "{name}"
        );
        assert!(shelf.reads.len() <= built.blocks.len(), "{name}");
    }
    // A root of one child, which only a node below the root may have.
    let mut shelf = Shelf::new(built.blocks.clone());
    let single = node::<Extents>(&ctx, root, 2, 5, &[(10, left)]);
    shelf.blocks.insert(root, single);
    assert_eq!(
        broken(&ctx, 5, &mut shelf, &built.root).0.field,
        Field::Count
    );
    // A root that nothing checked, outside the group: refused unread.
    for address in [0, 1, ctx.group.end(), u64::MAX] {
        let mut shelf = Shelf::default();
        let error = find(&ctx, 5, &mut shelf, &Orphans::root(address.max(1), 0), 1);
        assert_eq!(
            error.unwrap_err().structure().unwrap().field,
            Field::Address
        );
        assert!(shelf.reads.is_empty());
    }
    // An inode root of zero comes from an anchor that nothing decoded.
    let error = find(&ctx, 5, &mut Shelf::default(), &Inodes::root(0, 0), 1).unwrap_err();
    assert_eq!(error.structure().unwrap().field, Field::Address);
}

/// Items of two leaves can be in key order and still overlap.
#[test]
fn extents_overlap_across_leaves() {
    let ctx = context(581, 1, 512, 1);
    let start = ctx.group.data_start();
    let build = |second: u64| {
        let blocks = BTreeMap::from([
            (
                start,
                node::<Extents>(&ctx, start, 1, 5, &[(0, start + 1), (20, start + 2)]),
            ),
            (start + 1, leaf::<Extents>(&ctx, start + 1, 5, &[10, 18])),
            (
                start + 2,
                leaf::<Extents>(&ctx, start + 2, 5, &[second, 40]),
            ),
        ]);
        Shelf::new(blocks)
    };
    let root = Extents::root(start, 1);
    // [18, 21) touches the next leaf, and [21, 24) follows it exactly.
    assert_eq!(
        scan(&ctx, 5, &mut build(21), &root, 0, 1).unwrap().0,
        [10, 18, 21, 40]
    );
    let (error, keys) = broken(&ctx, 5, &mut build(20), &root);
    assert_eq!(
        error,
        Error {
            structure: Structure::MappingItem,
            address: Some(start + 2),
            index: Some(0),
            field: Field::Key,
            problem: Problem::Overlap {
                previous_end: 21,
                start: 20
            }
        }
    );
    assert_eq!(keys, [10, 18]);
    // A point lookup sees one leaf and cannot find this.
    let found = find(&ctx, 5, &mut build(20), &root, 20).unwrap();
    assert_eq!(found.0, Some(20));
    assert_eq!(extent(20, &ctx).blocks, 3);
}

/// A failed read names its block and keeps the position. A limit does too.
#[test]
fn failed_reads_and_limits_keep_the_position() {
    let ctx = reference_context();
    let built = reference(&ctx);
    let mut shelf = Shelf::new(built.blocks.clone());
    shelf.bad = Some(1034);
    let read = TreeError::View(ViewError::Read {
        block: 1034,
        error: ShelfError(1034),
    });
    assert_eq!(
        find(&ctx, 5, &mut shelf, &built.root, 24).unwrap_err(),
        read
    );
    let base = at_rest(&ctx, 5);
    let mut pages = pages();
    let start = View::new(&mut shelf, &base);
    let mut cursor = Cursor::seek(&start, &built.root, 0, &mut pages).unwrap();
    let mut keys = Vec::new();
    for bad in [Some(1034), Some(1034), None] {
        shelf.bad = bad;
        let mut view = View::new(&mut shelf, &base);
        // An equal view of an equal state continues the walk.
        let result = cursor.take(&mut view, usize::MAX, |i| keys.push(i.inode));
        match bad {
            Some(_) => assert_eq!(result, Err(read)),
            None => assert_eq!(result, Ok(6)),
        }
    }
    assert_eq!(keys, built.keys);
    assert_eq!(cursor.visits(), 7);

    let mut view = View::new(&mut shelf, &base);
    let mut pages = self::pages();
    let mut cursor = Cursor::seek(&view, &built.root, 0, &mut pages).unwrap();
    let mut keys = Vec::new();
    for limit in 0..7 {
        cursor.limit_visits(limit);
        let result = cursor.take(&mut view, usize::MAX, |i| keys.push(i.inode));
        assert_eq!(result, Err(TreeError::Limit { visits: limit }));
    }
    cursor.limit_visits(7);
    cursor
        .take(&mut view, usize::MAX, |i| keys.push(i.inode))
        .unwrap();
    assert_eq!(keys, built.keys);
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Lookups, seeks and scans over damaged trees of several levels. The seed
//! is a valid tree of one of the four kinds. The input edits its blocks and
//! seals them again, so the edits reach the checks behind the checksum.
//!
//! Whatever the bytes are, a walk ends, accepts no block twice, returns
//! ascending keys and agrees with itself.
//!
//! A fifth kind of seed is a small group with nested directories and a shared
//! hash bucket. There the input also asks for names, listings and ancestors.
//! These end within their bounds and never give an answer that contradicts the
//! blocks they have read.

#![no_main]
#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_trees/grove.rs"]
mod grove;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_names/plant.rs"]
mod plant;

use astrafs_core::{
    Block,
    format2::{
        Context,
        mutate::Workspace,
        names::{NameError, inode, is_below, lookup_name, read_directory},
        tree::{Cursor, Directory, Extents, Inodes, MAX_HEIGHT, Orphans, TreeError, lookup},
        view::{View, ViewError},
    },
};
use astrafs_properties::format2::Fields;
use grove::{Built, Kind, Shelf, at_rest, context, find_later, leaf, node, seal, tree};
use libfuzzer_sys::fuzz_target;
use plant::{Plant, chain, packed};
use std::{collections::BTreeMap, sync::OnceLock};

/// Valid trees of one kind with every height from 1 to 7, some with one
/// child per node, some with the widest nodes that this few leaves allow.
fn built<K: Kind>(ctx: &Context) -> Vec<Built<K>> {
    (0..16)
        .map(|shape: u64| {
            let height = 1 + (shape % 7) as u8;
            let per_leaf = 1 + shape % 5;
            let count = 2 + shape % 6;
            let gap = 3 + shape * shape;
            let leaves: Vec<Vec<u64>> = (0..count)
                .map(|i| {
                    (0..per_leaf)
                        .map(|j| 2 + gap * (i * per_leaf + j))
                        .collect()
                })
                .collect();
            let mut at = ctx.group.data_start();
            let address = || {
                at += 1;
                at
            };
            let fan = 1 + (shape % 4) as usize;
            // Separators at the first key, or some way below it.
            tree(ctx, 5, &leaves, height, fan, address, |_, first| {
                first.saturating_sub(shape % gap)
            })
        })
        .collect()
}

fn walk<K: Kind>(ctx: &Context, built: &[Built<K>], fields: &mut Fields<'_>) {
    let built = &built[usize::from(fields.u8()) % built.len()];
    let homes: Vec<_> = built.blocks.keys().copied().collect();
    let mut shelf = Shelf::new(built.blocks.clone());
    let edits = fields.u8() % 5;
    for _ in 0..edits {
        let home = homes[usize::from(fields.u8()) % homes.len()];
        let other = homes[usize::from(fields.u8()) % homes.len()];
        let block = shelf.blocks.get_mut(&home).unwrap();
        let at = fields.u16() as usize;
        match fields.u8() % 8 {
            // A key or a child, small or arbitrary.
            0 => put(block, 64 + at % 64 * 8, u64::from(fields.u16())),
            1 => put(block, 64 + at % 64 * 8, fields.u64()),
            // A child that exists somewhere else.
            2 => put(block, 72 + at % 8 * 16, other),
            // An envelope field.
            3 => block[at % 64] = fields.u8(),
            4 => block[at % 4092] ^= 1 << (fields.u8() % 8),
            5 => put(block, 48, u64::from(fields.u8() % 8)),
            // A complete block with other keys.
            6 => {
                let first = u64::from(fields.u16()).max(2);
                *block = leaf::<K>(ctx, home, 5, &[first, first + 3]);
            }
            _ => {
                let first = u64::from(fields.u16()).max(2);
                let level = 1 + fields.u8() % 7;
                *block = node::<K>(ctx, home, level, 5, &[(first, other), (first + 3, home)]);
            }
        }
        if !fields.u8().is_multiple_of(8) {
            seal(block);
        }
    }

    let base = at_rest(ctx, 5);
    let mut pages = pages();
    let mut keys = Vec::new();
    let result = {
        let mut view = View::new(&mut shelf, &base);
        let mut cursor = Cursor::seek(&view, &built.root, 0, &mut pages).unwrap();
        cursor.take(&mut view, usize::MAX, |item| keys.push(K::raw(&item)))
    };
    assert!(keys.is_sorted_by(|a, b| a < b));
    let mut reads = std::mem::take(&mut shelf.reads);
    if result.is_err() {
        // A block with two parents fits one of them. The second visit fails.
        reads.pop();
    }
    let visits = reads.len();
    reads.sort_unstable();
    reads.dedup();
    assert_eq!(reads.len(), visits, "a block passed twice");
    assert!(reads.iter().all(|b| ctx.group.is_dynamic(*b)));
    if edits == 0 {
        assert_eq!(result, Ok(built.keys.len()));
        assert_eq!(keys, built.keys);
    }

    let mut probes = vec![0, 1, u64::MAX, fields.u64(), u64::from(fields.u16())];
    for key in keys.iter().chain(&built.keys).take(3) {
        probes.extend([key.wrapping_sub(1), *key, key.wrapping_add(1)]);
    }
    for probe in probes {
        let mut view = View::new(&mut shelf, &base);
        let mut page = [0xa5; 4096];
        let found = lookup(&mut view, &built.root, probe, &mut page).map(|found| {
            let path: Vec<_> = found.path().copied().collect();
            (found.item.as_ref().map(K::raw), path)
        });
        let counts = view.counts;
        assert!(counts.visits <= MAX_HEIGHT as u64);
        // The lookup that waits for its reads says and does the same.
        let later = find_later(&base, &mut shelf, &built.root, probe, K::raw);
        assert_eq!(later, (found.clone(), counts));
        let found = found.map(|(item, _)| item);
        let mut view = View::new(&mut shelf, &base);
        let mut cursor = Cursor::seek(&view, &built.root, probe, &mut pages).unwrap();
        let next = cursor
            .next(&mut view)
            .map(|item| item.map(|item| K::raw(&item)));
        match &result {
            // A tree that a full scan accepts answers every question alike.
            Ok(_) => {
                assert_eq!(found, Ok(keys.binary_search(&probe).ok().map(|_| probe)));
                assert_eq!(next, Ok(keys.iter().find(|k| **k >= probe).copied()));
            }
            // Otherwise a path can be sound or not, but no answer is wrong.
            Err(e) => {
                assert!(matches!(e, TreeError::View(ViewError::Structure(_))));
                assert!(!matches!(found, Ok(Some(key)) if key != probe));
                assert!(!matches!(next, Ok(Some(key)) if key < probe));
            }
        }
    }
}

/// Directories 1, 2, 3 and 4, each in the one before, and files 5 to 12. The
/// root has a tall tree with eight names in one bucket.
fn group(ctx: &Context) -> BTreeMap<u64, Block> {
    let mut plant = Plant::new(ctx, 11);
    for number in 2..=4 {
        plant.add_dir(number, number - 1);
        let name = b"down".to_vec();
        let line = (plant.key(&name, 0), number, 4, name);
        plant.dirs.insert(number - 1, (vec![line], packed(1, 1)));
    }
    let mut lines = plant.dirs.remove(&1).unwrap().0;
    // Position 6 holds the name whose bucket this is, 0 and 1 are holes.
    for i in 0..8 {
        let name = if i == 4 {
            b"here".to_vec()
        } else {
            vec![b'x', b'0' + i]
        };
        let key = plant.key(b"here", i + 2);
        lines.push((key, 5 + u64::from(i), 8, name));
    }
    lines.sort_unstable();
    let row = |n| (0..n).map(|_| chain(1, 1)).collect();
    plant.dirs.insert(1, (lines, plant::Plot::Node(row(9))));
    plant.inode_plot = packed(12, 5);
    plant.count_links();
    let (mut blocks, anchor) = plant.layout();
    let mut page = [0; 4096];
    anchor.encode(1, ctx, &mut page).unwrap();
    blocks.insert(ctx.group.start(), page);
    blocks
}

fn names(ctx: &Context, group: &BTreeMap<u64, Block>, fields: &mut Fields<'_>) {
    let homes: Vec<_> = group.keys().copied().collect();
    let mut shelf = Shelf::new(group.clone());
    let edits = fields.u8() % 4;
    for _ in 0..edits {
        let home = homes[usize::from(fields.u8()) % homes.len()];
        let block = shelf.blocks.get_mut(&home).unwrap();
        let slot = usize::from(fields.u8()) % 15;
        let is_leaf = &block[..8] == b"AFS2INOD" && block[36] == 0;
        match fields.u8() % 6 {
            // A parent, a link count, a type or a fork of an inode.
            0 if is_leaf => put(block, 64 + 256 * slot + 112, u64::from(fields.u8() % 14)),
            1 if is_leaf => block[64 + 256 * slot + 20] = fields.u8() % 4,
            2 if is_leaf => {
                block[64 + 256 * slot + 17] = [0x41, 0x81][usize::from(fields.u8() % 2)]
            }
            3 if is_leaf => {
                block[64 + 256 * slot + usize::from(fields.u8())] = fields.u8();
            }
            // Counters of the anchor, separators, slots and entries.
            4 => put(
                block,
                64 + usize::from(fields.u8() % 16) * 8,
                u64::from(fields.u8()),
            ),
            _ => block[usize::from(fields.u16()) % 4092] = fields.u8(),
        }
        if is_leaf {
            for slot in 0..15 {
                let at = 64 + 256 * slot;
                if block[at..at + 256].iter().any(|b| *b != 0) {
                    let record = block[at..at + 256].try_into().unwrap();
                    let crc = astrafs_core::format2::inode::record_crc(record);
                    block[at + 252..at + 256].copy_from_slice(&crc.to_le_bytes());
                }
            }
        }
        if !fields.u8().is_multiple_of(8) {
            seal(block);
        }
    }
    let base = at_rest(ctx, 5);
    let mut work = Box::<Workspace>::default();
    let mut page = [0; 4096];
    let damaged = |error: &NameError<_>| match error {
        NameError::View(ViewError::Structure(_)) => true,
        NameError::NotFound | NameError::NotDirectory => false,
        other => panic!("{other:?}"),
    };

    let any = [fields.u8()];
    for dir in [1 + u64::from(fields.u8() % 5), u64::from(fields.u8())] {
        for name in [&b"down"[..], b"here", b"none", b"..", &any] {
            let mut view = View::new(&mut shelf, &base);
            let found = lookup_name(&mut view, dir, name, &mut work);
            // A bucket of at most ten names here, two records and an anchor.
            assert!(view.counts.visits <= 400);
            match found {
                Ok(Some((entry, record))) => {
                    assert_ne!(record.links, 0);
                    let kind = record.file_type().unwrap().entry_kind();
                    assert!(entry.is_none_or(|e| e.inode == record.number && e.kind == kind));
                    if edits == 0 {
                        let want = match name {
                            b"down" => dir + 1,
                            b"here" => 9,
                            // The free name can be this one.
                            b"." => dir,
                            _ => (dir - 1).max(1),
                        };
                        assert_eq!(record.number, want);
                    }
                    let again = inode(&mut view, record.number, &mut page).unwrap();
                    assert_eq!(again, Some(record));
                }
                Ok(None) => assert!(edits > 0 || name == b"none" || dir > 1 || name == any),
                Err(NameError::Name(_)) => assert_eq!(name, any),
                Err(error) => assert!(!damaged(&error) || edits > 0, "{dir}: {error:?}"),
            }
        }
        // A listing in one call and in calls of one line.
        let mut whole = Vec::new();
        let mut view = View::new(&mut shelf, &base);
        let end = read_directory(&mut view, dir, 0, &mut work, |line| {
            whole.push((line.cookie, line.inode, line.name.to_vec()));
            true
        });
        assert!(whole.is_sorted_by(|a, b| a.0 < b.0));
        if end.is_ok() {
            let (mut cookie, mut lines) = (Some(0), 0);
            while let Some(from) = cookie {
                let mut taken = false;
                cookie = read_directory(&mut view, dir, from, &mut work, |line| {
                    if taken {
                        return false;
                    }
                    taken = true;
                    assert_eq!(whole[lines].0, line.cookie);
                    lines += 1;
                    true
                })
                .unwrap();
            }
            assert_eq!(lines, whole.len());
        } else {
            assert!(edits > 0 || !(1..=4).contains(&dir));
        }
    }

    let directories = {
        let mut view = View::new(&mut shelf, &base);
        view.anchor(&mut page).map_or(0, |a| a.directories)
    };
    for _ in 0..3 {
        let start = 1 + u64::from(fields.u8() % 4);
        for ancestor in [1 + u64::from(fields.u8() % 4), 9] {
            let mut view = View::new(&mut shelf, &base);
            let below = is_below(&mut view, start, ancestor, &mut page);
            // One lookup for each directory that the anchor counts.
            let most = (directories + 1).saturating_mul(MAX_HEIGHT as u64);
            assert!(view.counts.visits <= most);
            if edits == 0 {
                assert_eq!(below, Ok(ancestor <= start));
            }
            if below == Ok(true) && start != ancestor {
                let record = inode(&mut view, start, &mut page).unwrap().unwrap();
                let up = is_below(&mut view, record.type_word, ancestor, &mut page);
                assert_eq!(up, Ok(true));
            }
        }
    }
}

fn put(block: &mut Block, at: usize, value: u64) {
    block[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn pages() -> Vec<Block> {
    vec![[0xa5; 4096]; MAX_HEIGHT]
}

struct Seeds {
    ctx: Context,
    inodes: Vec<Built<Inodes>>,
    orphans: Vec<Built<Orphans>>,
    directories: Vec<Built<Directory>>,
    extents: Vec<Built<Extents>>,
    group: BTreeMap<u64, Block>,
}

fuzz_target!(|input: &[u8]| {
    static SEEDS: OnceLock<Seeds> = OnceLock::new();
    let seeds = SEEDS.get_or_init(|| {
        let ctx = context(581 + 128, 1, 512, 1);
        Seeds {
            inodes: built(&ctx),
            orphans: built(&ctx),
            directories: built(&ctx),
            extents: built(&ctx),
            group: group(&ctx),
            ctx,
        }
    });
    let ctx = &seeds.ctx;
    let mut fields = Fields::new(input);
    match fields.u8() % 6 {
        0 => walk(ctx, &seeds.inodes, &mut fields),
        1 => walk(ctx, &seeds.orphans, &mut fields),
        2 => walk(ctx, &seeds.directories, &mut fields),
        3 => walk(ctx, &seeds.extents, &mut fields),
        _ => names(ctx, &seeds.group, &mut fields),
    }
});

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The path of a walk in a working memory that other walks have used before. Every answer
//! is held against the fixture's blocks and against a walk in new memory.

#[allow(dead_code)]
#[path = "../../../../platform/simulator/tests/format2_trees/grove.rs"]
mod grove;

use super::*;
use crate::format2::{
    envelope::Context,
    error::Problem,
    tree::{Directory, Extents, Inodes, Orphans, TreeError, settled},
};
use grove::{Built, Kind, Shelf, ShelfError, at_rest, context, seal, tree};

type Failure = ViewError<ShelfError>;

/// What a walk says about each block, root first: address, level, index, whether the key
/// lies below every separator, whether the leaf has it, and the limit on the right.
type Told = Vec<(u64, u8, usize, bool, bool, Option<u64>)>;

fn told(work: &Work<'_>, side: usize) -> Told {
    let of = |s: &Stop| (s.address, s.level, s.index(), s.below, s.exact, s.high);
    work.path(side).stops().map(of).collect()
}

/// Four leaves with gaps, `height` levels of nodes above them. No separator covers keys
/// below 20.
fn stand<K: Kind>(ctx: &Context, height: u8, offset: u64) -> Built<K> {
    let leaves: Vec<Vec<u64>> = (0..if height == 0 { 1 } else { 4 })
        .map(|i| (0..3).map(|j| 40 + 100 * i + 10 * j).collect())
        .collect();
    let mut at = ctx.group.data_start() + offset;
    let address = || {
        at += 3;
        at
    };
    tree(ctx, 5, &leaves, height, 2, address, |_, first| first - 20)
}

/// The same from the raw bytes alone.
fn expected(built: &Built<impl Kind>, stride: usize, key: u64) -> Told {
    let word = |b: &Block, at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
    let (mut at, mut high, mut out) = (built.root.address(), None, Vec::new());
    loop {
        let b = &built.blocks[&at];
        let count = usize::from(u16::from_le_bytes([b[38], b[39]]));
        let step = if b[36] == 0 { stride } else { 16 };
        let keys: Vec<_> = (0..count).map(|i| word(b, 64 + i * step)).collect();
        if b[36] == 0 {
            let i = keys.iter().filter(|k| **k < key).count();
            out.push((at, 0, i, false, keys.contains(&key), high));
            return out;
        }
        let covers = keys.iter().filter(|k| **k <= key).count();
        let i = covers.saturating_sub(1);
        out.push((at, b[36], i, covers == 0, false, high));
        high = keys.get(i + 1).copied().or(high);
        at = word(b, 64 + i * 16 + 8);
    }
}

fn walk<K: Kind>(
    work: &mut Work<'_>,
    ctx: &Context,
    shelf: &mut Shelf,
    side: usize,
    root: &Root<K>,
    key: u64,
) -> Result<(), Failure> {
    let base = at_rest(ctx, 5);
    let mut view = View::new(shelf, &base);
    let result = work.walk(&mut view, side, root, key);
    settled(&mut view, work.near, result)
}

const KEYS: [u64; 9] = [0, 19, 20, 40, 45, 60, 141, 340, u64::MAX];

/// Deep, shallow, absent and failed walks in one memory, then the next kind and tree.
fn one_memory_for_all<K: Kind>(ctx: &Context, stride: usize, work: &mut Work<'_>) {
    for height in [7, 0, 5, 1, 6, 2, 4, 3] {
        let built = stand::<K>(ctx, height, 40 * u64::from(height));
        let mut shelf = Shelf::new(built.blocks.clone());
        for key in KEYS {
            let right = expected(&built, stride, key);
            assert_eq!(right.len(), usize::from(height) + 1);
            walk(work, ctx, &mut shelf, 1, &built.root, key).unwrap();
            assert_eq!(told(work, 1), right, "height {height}, key {key}");
            // The bytes beside the path are those of its blocks.
            for (i, stop) in right.iter().enumerate() {
                assert_eq!(work.page(1, i), &built.blocks[&stop.0]);
            }
            let leaf = work.leaf(1).unwrap();
            assert_eq!(leaf.0.address, right.last().unwrap().0);
            assert_eq!(work.place(1), Some(leaf.0.address));

            // Each block fails once, as a read and as damage. Nothing of the last walk is
            // left, and nothing of the part that this one has done.
            for (at, ..) in &right {
                shelf.bad = Some(*at);
                let failed = walk(work, ctx, &mut shelf, 1, &built.root, key);
                assert_eq!(
                    failed,
                    Err(ViewError::Read {
                        block: *at,
                        error: ShelfError(*at)
                    })
                );
                assert!(work.leaf(1).is_none() && told(work, 1).is_empty());
                assert_eq!(work.place(1), None);
                shelf.bad = None;
                let block = shelf.blocks.get_mut(at).unwrap();
                block[56] ^= 4;
                seal(block);
                let failed = walk(work, ctx, &mut shelf, 1, &built.root, key);
                let Err(ViewError::Structure(error)) = failed else {
                    panic!("{failed:?}")
                };
                assert_eq!(error.address, Some(*at));
                assert_eq!(work.path(1).depth(), 0);
                shelf.blocks.insert(*at, built.blocks[at]);
            }
            walk(work, ctx, &mut shelf, 1, &built.root, key).unwrap();
            assert_eq!(told(work, 1), right, "a retry");
        }
    }
}

#[test]
fn a_reused_path_is_the_path_of_its_last_walk() {
    let ctx = context(4_000, 1, 512, 1);
    let (mut pages, mut notes) = (vec![[0xa5; 4096]; WORK_PAGES], Notes::new());
    let mut work = Work::new(&mut pages, &mut notes).unwrap();
    one_memory_for_all::<Inodes>(&ctx, 256, &mut work);
    one_memory_for_all::<Extents>(&ctx, Extents::STRIDE, &mut work);
    one_memory_for_all::<Directory>(&ctx, Directory::STRIDE, &mut work);
    one_memory_for_all::<Orphans>(&ctx, Orphans::STRIDE, &mut work);
}

/// Two paths of different trees at a time. A walk on one side, a failed one too, leaves the
/// other as it was. Whoever takes the pages ends the path that they had.
#[test]
fn two_paths_do_not_disturb_each_other() {
    let ctx = context(4_000, 1, 512, 1);
    let (mut pages, mut notes) = (vec![[0; 4096]; WORK_PAGES], Notes::new());
    let mut work = Work::new(&mut pages, &mut notes).unwrap();
    let deep = stand::<Inodes>(&ctx, 6, 0);
    let flat = stand::<Directory>(&ctx, 1, 3 * 40);
    let mut shelf = Shelf::new(deep.blocks.clone());
    shelf.blocks.extend(flat.blocks.clone());
    let paths = |deep_key, flat_key| {
        (
            expected(&deep, 256, deep_key),
            expected(&flat, Directory::STRIDE, flat_key),
        )
    };
    for (i, key) in KEYS.into_iter().enumerate() {
        let other = KEYS[KEYS.len() - 1 - i];
        let (left, right) = paths(key, other);
        walk(&mut work, &ctx, &mut shelf, 0, &deep.root, key).unwrap();
        walk(&mut work, &ctx, &mut shelf, 1, &flat.root, other).unwrap();
        assert_eq!(
            (told(&work, 0), told(&work, 1)),
            (left.clone(), right.clone())
        );
        shelf.bad = Some(right[1].0);
        assert!(walk(&mut work, &ctx, &mut shelf, 1, &flat.root, other).is_err());
        shelf.bad = None;
        assert_eq!((told(&work, 0), told(&work, 1)), (left.clone(), vec![]));
        for (i, stop) in left.iter().enumerate() {
            assert_eq!(work.page(0, i), &deep.blocks[&stop.0]);
        }
        walk(&mut work, &ctx, &mut shelf, 1, &flat.root, other).unwrap();
        work.pages(0);
        assert_eq!((told(&work, 0), told(&work, 1)), (vec![], right));
    }
    // A cursor takes the place of a path. So does the page for lookups beside one.
    let base = at_rest(&ctx, 5);
    walk(&mut work, &ctx, &mut shelf, 0, &deep.root, 40).unwrap();
    let mut view = View::new(&mut shelf, &base);
    let mut cursor = work.cursor(&view, 0, &deep.root, 0);
    let mut keys = Vec::new();
    while let Some(item) = cursor.next(&mut view).unwrap() {
        keys.push(Inodes::raw(&item));
    }
    assert_eq!(keys, deep.keys);
    assert!(work.leaf(0).is_none() && work.leaf(1).is_some());
    work.split(1);
    assert!(work.leaf(1).is_none());
}

/// A walk in order knows nothing of the one before it in the same pages: how far that got, the
/// end of its last extent, and what has stopped it.
#[test]
fn a_walk_in_order_begins_anew() {
    let ctx = context(4_000, 1, 512, 1);
    let (mut pages, mut notes) = (vec![[0xa5; 4096]; WORK_PAGES], Notes::new());
    let mut work = Work::new(&mut pages, &mut notes).unwrap();
    let base = at_rest(&ctx, 5);
    let mut scan = |built: &Built<Extents>, blocks: &Shelf| {
        let mut shelf = Shelf::new(blocks.blocks.clone());
        shelf.bad = blocks.bad;
        let mut view = View::new(&mut shelf, &base);
        let mut cursor = work.cursor(&view, 0, &built.root, 0);
        let mut keys = Vec::new();
        loop {
            match cursor.next(&mut view) {
                Ok(Some(item)) => keys.push(Extents::raw(&item)),
                Ok(None) => return Ok(keys),
                Err(error) => return Err((keys, error)),
            }
        }
    };
    let sound = stand::<Extents>(&ctx, 2, 0);
    let whole = Shelf::new(sound.blocks.clone());
    for _ in 0..2 {
        // The last extent ends far behind the first one.
        assert_eq!(scan(&sound, &whole), Ok(sound.keys.clone()));
    }
    // 142 is inside the extent before it, which is in another leaf.
    let mut at = ctx.group.data_start() + 100;
    let address = || {
        at += 1;
        at
    };
    let leaves = [vec![40, 141], vec![142, 200]];
    let crossed = tree::<Extents>(&ctx, 5, &leaves, 1, 2, address, |_, first| first);
    let overlap = scan(&crossed, &Shelf::new(crossed.blocks.clone())).unwrap_err();
    assert_eq!(overlap.0, [40, 141]);
    assert!(matches!(
        overlap.1,
        TreeError::View(ViewError::Structure(e)) if matches!(e.problem, Problem::Overlap { .. })
    ));
    assert_eq!(scan(&sound, &whole), Ok(sound.keys.clone()));
    for home in sound.blocks.keys() {
        let mut broken = Shelf::new(sound.blocks.clone());
        broken.blocks.get_mut(home).unwrap()[100] ^= 1;
        assert!(scan(&sound, &broken).is_err());
        assert_eq!(scan(&sound, &whole), Ok(sound.keys.clone()));
        broken = Shelf::new(sound.blocks.clone());
        broken.bad = Some(*home);
        assert!(scan(&sound, &broken).is_err());
        assert_eq!(scan(&sound, &whole), Ok(sound.keys.clone()));
    }
}

/// Too few pages are refused before anything has changed: neither new notes nor those of an
/// earlier operation, nor a page. The check for the last pages is one of its own, so each
/// length has its turn.
#[test]
fn too_few_pages_change_nothing() {
    let ctx = context(4_000, 1, 512, 1);
    let built = stand::<Inodes>(&ctx, 3, 0);
    let mut shelf = Shelf::new(built.blocks.clone());
    let mut pages = vec![[0xa5; 4096]; WORK_PAGES];
    let mut notes = Notes::new();
    let refuse = |pages: &mut Vec<Block>, notes: &mut Notes, used: bool| {
        let before = (pages.clone(), std::format!("{notes:?}"));
        for few in 0..WORK_PAGES {
            let error = Work::new(&mut pages[..few], notes).unwrap_err();
            let expected = ResourceError {
                resource: Resource::Pages,
                limit: few as u64,
                needed: WORK_PAGES as u64,
            };
            assert_eq!(error, expected);
            assert_eq!(matches!(notes.0, Noted::Filled(_)), used, "{few} pages");
            assert_eq!(std::format!("{notes:?}"), before.1, "{few} pages");
            assert!(*pages == before.0, "{few} pages");
        }
    };
    refuse(&mut pages, &mut notes, false);
    let mut work = Work::new(&mut pages, &mut notes).unwrap();
    walk(&mut work, &ctx, &mut shelf, 0, &built.root, 141).unwrap();
    walk(&mut work, &ctx, &mut shelf, 1, &built.root, 45).unwrap();
    let paths = [told(&work, 0), told(&work, 1)];
    assert_eq!(paths.each_ref().map(Vec::len), [4, 4]);
    refuse(&mut pages, &mut notes, true);
    // They still describe the pages, and a whole memory serves the next walk.
    let mut work = Work::new(&mut pages, &mut notes).unwrap();
    assert_eq!(paths, [told(&work, 0), told(&work, 1)]);
    walk(&mut work, &ctx, &mut shelf, 0, &built.root, 340).unwrap();
    assert_eq!(told(&work, 0), expected(&built, Inodes::STRIDE, 340));
}

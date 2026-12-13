// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use astrafs_core::{
    BLOCK_SIZE, BPlusTree, Extent, FreeSpace, Geometry, SizeIndexPage,
    TreeError::{InvalidFanout, OutOfPages},
    TreePage,
};
use std::ops::Bound::{Excluded, Included, Unbounded};

#[test]
fn reject_invalid_pools_and_keep_a_full_leaf_usable() {
    assert!(size_of::<TreePage>() <= BLOCK_SIZE);
    assert!(size_of::<SizeIndexPage>() <= BLOCK_SIZE);
    assert!(matches!(BPlusTree::<u64>::new(&mut []), Err(OutOfPages)));
    assert!(matches!(
        BPlusTree::new(&mut [TreePage::<u64, 2>::default()]),
        Err(InvalidFanout)
    ));
    assert!(matches!(
        BPlusTree::new(&mut [TreePage::<u64, 5>::default()]),
        Err(InvalidFanout)
    ));
    let mut pages = [TreePage::<u64, 4>::default(); 2];
    {
        let mut tree = BPlusTree::new(&mut pages).unwrap();
        assert_eq!(tree.get(0), None);
        assert_eq!(tree.lower_bound(0), None);
        assert_eq!(tree.floor(u64::MAX), None);
        assert_eq!(tree.range(..).next(), None);
        for k in [0, 1, 3, u64::MAX] {
            assert_eq!(tree.insert(k, k), Ok(None));
        }
        // A sibling alone cannot finish the root split.
        assert_eq!(tree.insert(2, 42), Err(OutOfPages));
        assert_eq!(tree.pages_used(), 1);
        assert_eq!(tree.insert(0, u64::MAX), Ok(Some(0)));
        assert_eq!(tree.insert(u64::MAX, 0), Ok(Some(u64::MAX)));
        assert_eq!(tree.remove(2), None);
        assert!(
            tree.range(..)
                .eq([(0, u64::MAX), (1, 1), (3, 3), (u64::MAX, 0)])
        );
    }
    let tree = BPlusTree::new(&mut pages).unwrap();
    assert!(tree.is_empty());
    assert_eq!(tree.get(0), None);
}

#[test]
fn range_endpoints_and_gaps_across_leaves_cover_the_whole_u64_domain() {
    let mut pages = [TreePage::<u64, 4>::default(); 16];
    let mut tree = BPlusTree::new(&mut pages).unwrap();
    let keys = [0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, u64::MAX];
    for &k in keys.iter().rev() {
        tree.insert(k, !k).unwrap();
    }
    for start in [0, 1, 4, 5, 10, 17, 20, 21, u64::MAX] {
        for end in [0, 1, 2, 8, 9, 19, 20, 21, u64::MAX] {
            for a in [Unbounded, Included(start), Excluded(start)] {
                for b in [Unbounded, Included(end), Excluded(end)] {
                    use std::ops::RangeBounds;
                    let bounds = (a, b);
                    let expected = keys
                        .into_iter()
                        .filter(|k| bounds.contains(k))
                        .map(|k| (k, !k));
                    assert!(tree.range(bounds).eq(expected), "{bounds:?}");
                }
            }
        }
    }
    assert_eq!(tree.lower_bound(11), Some((12, !12)));
    assert_eq!(tree.floor(11), Some((10, !10)));
    assert_eq!(tree.get(11), None);
    tree.remove(0);
    tree.remove(u64::MAX);
    assert_eq!(tree.floor(1), None);
    assert_eq!(tree.lower_bound(21), None);
    assert_eq!(tree.range(..).count(), 10);
}

#[test]
fn composite_keys_keep_equal_sizes_distinct_after_updates_and_merges() {
    let mut pages = [TreePage::<(u64, u64), 4>::default(); 100];
    let mut tree = BPlusTree::new(&mut pages).unwrap();
    for start in (0..100).rev() {
        assert_eq!(tree.insert((start % 3, start), start + 1), Ok(None));
    }
    for start in 0..100 {
        if start % 3 != 1 {
            assert_eq!(tree.remove((start % 3, start)), Some(start + 1));
        }
    }
    assert_eq!(tree.insert((1, 4), 99), Ok(Some(5)));
    assert_eq!(tree.lower_bound((1, 2)), Some(((1, 4), 99)));
    assert!(
        tree.range((1, 0)..(2, 0))
            .map(|((_, s), _)| s)
            .eq((1..100).step_by(3))
    );
}

// A deliberately linear oracle. Map changes are made only after dropping the
// previous view, and both scratch buffers are reused across builds.
#[test]
fn free_space_indexes_match_core2_before_and_after_fragmentation() {
    let g = Geometry::new(4096).unwrap();
    let mut slots = vec![None; 1024];
    let mut map = FreeSpace::for_empty_volume(g, &mut slots).unwrap();
    let mut addr = vec![TreePage::default(); 16];
    let mut size = vec![SizeIndexPage::default(); 16];
    let mut occupied = Vec::new();
    let mut start = 3;
    for i in 0..700 {
        let extent = Extent::new(g, start, 1).unwrap();
        map.reserve(extent).unwrap();
        occupied.push(extent);
        start += 2 + (i % 7);
    }
    for pass in 0..3 {
        let runs: Vec<_> = map.free_extents().collect();
        let index = map.index(&mut addr, &mut size).unwrap();
        for block in (0..=g.blocks()).chain([u64::MAX]) {
            let expected = runs
                .iter()
                .copied()
                .find(|r| (r.start()..r.end()).contains(&block));
            assert_eq!(index.containing(block), expected);
        }
        for min in (0..=g.blocks()).chain([u64::MAX]) {
            let expected = runs
                .iter()
                .copied()
                .filter(|r| r.blocks() >= min)
                .min_by_key(|r| (r.blocks(), r.start()));
            assert_eq!(index.smallest_at_least(min), expected);
        }
        if pass < 2 {
            for &extent in occupied.iter().skip(pass).step_by(2) {
                map.release(extent).unwrap();
            }
        }
    }
    assert_eq!(map.free_blocks(), 4094);
}

#[test]
fn failed_index_build_exposes_no_partial_view_and_scratch_can_be_reused() {
    let g = Geometry::new(1000).unwrap();
    let mut slots = vec![None; 300];
    let runs: Vec<_> = (0..300)
        .map(|i| Extent::new(g, 2 + i * 3, 1).unwrap())
        .collect();
    let mut map = FreeSpace::from_free_extents(g, &mut slots, &runs).unwrap();
    let mut addr = vec![TreePage::default(); 8];
    let mut size = vec![SizeIndexPage::default(); 8];
    assert!(matches!(
        map.index(&mut addr[..1], &mut size),
        Err(OutOfPages)
    ));
    assert!(matches!(
        map.index(&mut addr, &mut size[..1]),
        Err(OutOfPages)
    ));
    assert!(map.free_extents().eq(runs.iter().copied()));
    assert_eq!(map.free_blocks(), 300);
    let index = map.index(&mut addr, &mut size).unwrap();
    assert_eq!(index.smallest_at_least(1), Some(runs[0]));
    assert_eq!(index.containing(899), Some(runs[299]));
    assert_eq!(index.containing(900), None);
    for r in runs {
        map.reserve(r).unwrap();
    }
    let empty = map.index(&mut addr, &mut size).unwrap();
    assert_eq!(empty.smallest_at_least(0), None);
    assert_eq!(empty.containing(2), None);
}

#[test]
fn free_runs_above_u32_max_keep_their_full_keys_and_values() {
    let g = Geometry::new(u64::MAX / BLOCK_SIZE as u64).unwrap();
    let mut slots = [None; 2];
    let a = Extent::new(g, 1 << 40, 1 << 35).unwrap();
    let b = Extent::new(g, g.blocks() - 2, 2).unwrap();
    let map = FreeSpace::from_free_extents(g, &mut slots, &[a, b]).unwrap();
    let mut addr = [TreePage::default()];
    let mut size = [SizeIndexPage::default()];
    let index = map.index(&mut addr, &mut size).unwrap();
    assert_eq!(index.containing(a.start() - 1), None);
    assert_eq!(index.containing(a.end() - 1), Some(a));
    assert_eq!(index.containing(a.end()), None);
    assert_eq!(index.containing(g.blocks() - 1), Some(b));
    assert_eq!(index.smallest_at_least(1 << 32), Some(a));
    assert_eq!(index.smallest_at_least(1), Some(b));
}

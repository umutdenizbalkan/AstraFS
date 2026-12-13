// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use astrafs_core::{AllocError::*, BLOCK_SIZE, Extent, FreeSpace, Geometry};

fn runs(space: &FreeSpace<'_>) -> Vec<(u64, u64)> {
    space.free_extents().map(|r| (r.start(), r.end())).collect()
}

#[test]
fn headers_are_permanently_reserved_even_on_the_smallest_volumes() {
    let min = Geometry::new(2).unwrap();
    assert_eq!(min.data_range(), 2..2);
    let mut map = FreeSpace::for_empty_volume(min, &mut []).unwrap();
    assert_eq!(map.free_blocks(), 0);
    assert_eq!(map.allocate(1, 1), Err(NoSpace));
    assert_eq!(Extent::new(min, 2, 1), Err(OutOfBounds));

    let g = Geometry::new(3).unwrap();
    for start in [0, 1] {
        assert_eq!(Extent::new(g, start, 3 - start), Err(ReservedBlock));
    }
    assert!(matches!(
        FreeSpace::for_empty_volume(g, &mut []),
        Err(TableFull)
    ));
    let mut slots = [None];
    let mut map = FreeSpace::for_empty_volume(g, &mut slots).unwrap();
    let only = map.allocate(1, 1).unwrap();
    assert_eq!((only.start(), only.end(), only.blocks()), (2, 3, 1));
    assert_eq!(map.allocate(1, 1), Err(NoSpace));
    map.release(only).unwrap();
    assert_eq!(runs(&map), [(2, 3)]);
}

#[test]
fn invalid_requests_and_cross_volume_bounds_leave_the_map_intact() {
    let g = Geometry::new(16).unwrap();
    let mut slots = [None; 3];
    let mut map = FreeSpace::for_empty_volume(g, &mut slots).unwrap();
    assert_eq!(Extent::new(g, 2, 0), Err(ZeroLength));
    assert_eq!(Extent::new(g, u64::MAX, 1), Err(Overflow));
    assert_eq!(Extent::new(g, 2, u64::MAX), Err(Overflow));
    assert_eq!(Extent::new(g, 15, 2), Err(OutOfBounds));
    assert_eq!(map.allocate(0, 1), Err(ZeroLength));
    assert_eq!(map.allocate(u64::MAX, 1), Err(NoSpace));
    for alignment in [0, 3, 6, u64::MAX] {
        assert_eq!(map.allocate(1, alignment), Err(InvalidAlignment));
    }
    assert_eq!(map.allocate(1, 1 << 63), Err(NoSpace));
    let large = Extent::new(Geometry::new(17).unwrap(), 15, 2).unwrap();
    assert_eq!(map.reserve(large), Err(OutOfBounds));
    assert_eq!(map.release(large), Err(OutOfBounds));
    assert_eq!(map.free_blocks(), 14);
    assert_eq!(runs(&map), [(2, 16)]);
}

#[test]
fn largest_geometry_preserves_high_block_numbers_and_exact_accounting() {
    let count = u64::MAX / BLOCK_SIZE as u64;
    let g = Geometry::new(count).unwrap();
    let mut slots = [None; 3];
    let mut map = FreeSpace::for_empty_volume(g, &mut slots).unwrap();
    let aligned = map.allocate(1, 1 << 48).unwrap();
    assert_eq!(aligned.start(), 1 << 48);
    let last = Extent::new(g, count - 1, 1).unwrap();
    map.reserve(last).unwrap();
    assert_eq!(map.free_blocks(), count - 4);
    assert_eq!(runs(&map), [(2, 1 << 48), ((1 << 48) + 1, count - 1)]);
    map.release(aligned).unwrap();
    map.release(last).unwrap();
    let whole = map.allocate(count - 2, 1).unwrap();
    assert_eq!(whole.end(), count);
    assert_eq!(map.free_blocks(), 0);
    map.release(whole).unwrap();
    assert_eq!(runs(&map), [(2, count)]);
}

#[test]
fn splits_preserve_padding_and_releases_merge_both_neighbors() {
    let g = Geometry::new(32).unwrap();
    let mut slots = [None; 3];
    let mut map = FreeSpace::for_empty_volume(g, &mut slots).unwrap();
    let a = map.allocate(5, 8).unwrap();
    let b = map.allocate(3, 16).unwrap();
    assert_eq!(runs(&map), [(2, 8), (13, 16), (19, 32)]);
    assert_eq!(map.free_blocks(), 22);
    assert_eq!(map.allocate(14, 1), Err(NoSpace));
    assert_eq!(map.reserve(Extent::new(g, 7, 2).unwrap()), Err(NotFree));
    assert_eq!(
        map.release(Extent::new(g, 12, 2).unwrap()),
        Err(AlreadyFree)
    );
    assert_eq!(runs(&map), [(2, 8), (13, 16), (19, 32)]);
    map.release(a).unwrap();
    assert_eq!(runs(&map), [(2, 16), (19, 32)]);
    assert_eq!(map.release(a), Err(AlreadyFree));
    map.release(b).unwrap();
    assert_eq!(runs(&map), [(2, 32)]);
    assert_eq!(map.free_blocks(), 30);
}

#[test]
fn full_table_prefers_a_representable_suffix_then_a_later_run() {
    let g = Geometry::new(20).unwrap();
    let mut slots = [None; 2];
    let mut map = FreeSpace::for_empty_volume(g, &mut slots).unwrap();
    map.reserve(Extent::new(g, 10, 2).unwrap()).unwrap();
    // [4,6) would split the first run. [8,10) consumes its end.
    assert_eq!(map.allocate(2, 4).unwrap().start(), 8);
    // [4,7) would also split. The next run starts on an aligned boundary.
    assert_eq!(map.allocate(3, 4).unwrap().start(), 12);
    assert_eq!(runs(&map), [(2, 8), (15, 20)]);
    assert_eq!(map.allocate(1, 4), Err(TableFull));
    assert_eq!(map.reserve(Extent::new(g, 3, 2).unwrap()), Err(TableFull));
    assert_eq!(runs(&map), [(2, 8), (15, 20)]);
    assert_eq!(map.free_blocks(), 11);
}

#[test]
fn release_can_retry_after_growing_a_full_table_without_a_heap() {
    let g = Geometry::new(12).unwrap();
    let a = Extent::new(g, 2, 1).unwrap();
    let mut initial = [None];
    let mut bigger = [Some(a); 3];
    let mut too_small = [None];
    let mut map = FreeSpace::for_empty_volume(g, &mut initial).unwrap();
    let used = map.allocate(6, 1).unwrap();
    assert_eq!(map.release(a), Err(TableFull));
    assert_eq!(runs(&map), [(8, 12)]);
    assert_eq!(map.free_blocks(), 4);
    let old = map.replace_storage(&mut bigger).unwrap();
    assert_eq!(old[0].unwrap().start(), 8);
    map.release(a).unwrap();
    assert_eq!(map.replace_storage(&mut too_small), Err(TableFull));
    assert_eq!(runs(&map), [(2, 3), (8, 12)]);
    assert_eq!(map.free_blocks(), 5);
    map.release(Extent::new(g, 3, used.blocks() - 1).unwrap())
        .unwrap();
    assert_eq!(runs(&map), [(2, 12)]);
    assert_eq!(too_small, [None]);
}

#[test]
fn malformed_import_never_partially_overwrites_scratch() {
    let g = Geometry::new(16).unwrap();
    let a = Extent::new(g, 2, 3).unwrap();
    let b = Extent::new(g, 8, 3).unwrap();
    let mut slots = [Some(b); 2];
    for pair in [
        [a, a],
        [b, a],
        [a, Extent::new(g, 4, 3).unwrap()],
        [a, Extent::new(g, 5, 3).unwrap()],
    ] {
        assert!(matches!(
            FreeSpace::from_free_extents(g, &mut slots, &pair),
            Err(InvalidFreeMap)
        ));
    }
    let past_end = Extent::new(Geometry::new(20).unwrap(), 15, 5).unwrap();
    assert!(matches!(
        FreeSpace::from_free_extents(g, &mut slots, &[a, past_end]),
        Err(OutOfBounds)
    ));
    assert!(matches!(
        FreeSpace::from_free_extents(g, &mut slots[..1], &[a, b]),
        Err(TableFull)
    ));
    assert_eq!(slots, [Some(b); 2]);
    let mut map = FreeSpace::from_free_extents(g, &mut slots, &[]).unwrap();
    assert_eq!(map.free_blocks(), 0);
    assert_eq!(map.reserve(a), Err(NotFree));
    map.release(b).unwrap();
    map.release(a).unwrap();
    assert_eq!(runs(&map), [(2, 5), (8, 11)]);
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Independent oracle for small volumes. Bit i means logical block i is free.
//! Enumerate possible placements one block at a time, then count free runs
//! in the resulting bitmap. The oracle never splits or joins extents.

use astrafs_core::{AllocError, Extent, FreeSpace, Geometry};

#[derive(Clone, Copy, Debug)]
enum Request {
    Allocate { blocks: u64, alignment: u64 },
    Reserve { start: u64, blocks: u64 },
    Release { start: u64, blocks: u64 },
}

use Request::*;

fn mask(start: u64, blocks: u64) -> u64 {
    ((1 << blocks) - 1) << start
}

fn run_count(bits: u64) -> usize {
    (bits & !(bits << 1)).count_ones() as usize
}

struct Model {
    size: u64,
    free: u64,
    capacity: usize,
}

impl Model {
    fn apply(&mut self, request: Request) -> Result<(u64, u64), AllocError> {
        let (start, blocks, updated) = match request {
            Allocate { blocks, alignment } => {
                let mut error = AllocError::NoSpace;
                for start in 2..=self.size - blocks {
                    let bits = mask(start, blocks);
                    if start % alignment != 0 || bits & self.free != bits {
                        continue;
                    }
                    let next = self.free ^ bits;
                    if run_count(next) <= self.capacity {
                        self.free = next;
                        return Ok((start, blocks));
                    }
                    error = AllocError::TableFull;
                }
                return Err(error);
            }
            Reserve { start, blocks } => {
                let bits = mask(start, blocks);
                if bits & self.free != bits {
                    return Err(AllocError::NotFree);
                }
                (start, blocks, self.free ^ bits)
            }
            Release { start, blocks } => {
                let bits = mask(start, blocks);
                if bits & self.free != 0 {
                    return Err(AllocError::AlreadyFree);
                }
                (start, blocks, self.free | bits)
            }
        };
        if run_count(updated) > self.capacity {
            return Err(AllocError::TableFull);
        }
        self.free = updated;
        Ok((start, blocks))
    }

    fn check(&self, map: &FreeSpace<'_>) {
        let mut observed = 0;
        let mut previous_end = 0;
        for run in map.free_extents() {
            assert!(run.start() >= 2 && run.end() <= self.size);
            assert!(
                previous_end < run.start(),
                "unordered, overlapping or adjacent runs"
            );
            assert!(run.start() < run.end());
            observed |= mask(run.start(), run.blocks());
            previous_end = run.end();
        }
        assert_eq!(observed, self.free);
        assert_eq!(map.free_blocks(), u64::from(self.free.count_ones()));
        assert!(run_count(self.free) <= self.capacity);
    }

    fn step(&mut self, map: &mut FreeSpace<'_>, request: Request) {
        let g = Geometry::new(self.size).unwrap();
        let actual = match request {
            Allocate { blocks, alignment } => map.allocate(blocks, alignment),
            Reserve { start, blocks } => {
                let r = Extent::new(g, start, blocks).unwrap();
                map.reserve(r).map(|()| r)
            }
            Release { start, blocks } => {
                let r = Extent::new(g, start, blocks).unwrap();
                map.release(r).map(|()| r)
            }
        };
        let before = self.free;
        assert_eq!(
            actual.map(|e| (e.start(), e.blocks())),
            self.apply(request),
            "request={request:?} free={before:#b} capacity={}",
            self.capacity
        );
        self.check(map);
    }
}

#[test]
fn every_eight_block_map_and_every_in_bounds_request_at_each_capacity() {
    let geometry = Geometry::new(10).unwrap();
    let mut cases = 0;
    for free in (0..256u64).map(|n| n << 2) {
        let mut runs = Vec::new();
        let mut i = 2;
        while i < 10 {
            if free & (1 << i) == 0 {
                i += 1;
                continue;
            }
            let start = i;
            while i < 10 && free & (1 << i) != 0 {
                i += 1;
            }
            runs.push(Extent::new(geometry, start, i - start).unwrap());
        }
        assert_eq!(runs.len(), run_count(free));
        // Four slots can represent every map of eight data blocks.
        for capacity in runs.len()..=4 {
            let mut check = |request| {
                let mut slots = [None; 4];
                let mut map =
                    FreeSpace::from_free_extents(geometry, &mut slots[..capacity], &runs).unwrap();
                let mut model = Model {
                    size: 10,
                    free,
                    capacity,
                };
                model.check(&map);
                model.step(&mut map, request);
                cases += 1;
            };
            for blocks in 1..=8 {
                for alignment in [1, 2, 4, 8, 16] {
                    check(Allocate { blocks, alignment });
                }
                for start in 2..=10 - blocks {
                    check(Reserve { start, blocks });
                    check(Release { start, blocks });
                }
            }
        }
    }
    assert_eq!(cases, 78_848);
}

#[test]
fn mixed_operations_on_the_same_table_match_the_bitmap_after_every_step() {
    let mut seed = 0x4153_5452_4146_5300_u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for capacity in [1, 3, 8, 31] {
        let mut slots = [None; 31];
        let mut model = Model {
            size: 64,
            free: mask(2, 62),
            capacity,
        };
        let mut map =
            FreeSpace::for_empty_volume(Geometry::new(64).unwrap(), &mut slots[..capacity])
                .unwrap();
        for _ in 0..10_000 {
            let blocks = 1 + next() % 8;
            let start = 2 + next() % (63 - blocks);
            let request = match next() % 4 {
                0 => Allocate {
                    blocks,
                    alignment: 1 << (next() % 6),
                },
                1 => Reserve { start, blocks },
                _ => Release { start, blocks },
            };
            model.step(&mut map, request);
        }
    }
}

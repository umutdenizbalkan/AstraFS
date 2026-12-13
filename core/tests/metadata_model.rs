// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Independent oracles. Directories use standard maps, and each file has
//! one cell per logical block. No tree pages or extent lists in either model.

use std::collections::BTreeMap;

use astrafs_core::{
    AllocError, BLOCK_SIZE, Geometry, InodeId, InodeSlot, Mapping, Metadata,
    MetadataError as Error, TreePage,
};

const ROOT: InodeId = InodeId::ROOT;
const B: u64 = BLOCK_SIZE as u64;

struct Rng(u64);

impl Rng {
    fn pick(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % bound as u64) as usize
    }
}

#[test]
fn directory_churn_matches_ordered_maps_and_link_counts() {
    let mut pages = [TreePage::<u64, 4>::default(); 64];
    let mut slots = [InodeSlot::default(); 64];
    let mut entries = [None; 64];
    let mut fs = Metadata::for_empty_volume(
        Geometry::new(2).unwrap(),
        &mut pages,
        &mut slots,
        &mut entries,
        &mut [],
        &mut [],
    )
    .unwrap();
    let dirs = [b"a", b"b", b"c"].map(|name| fs.create_directory(ROOT, name).unwrap());
    let mut model = dirs.map(|_| BTreeMap::<u8, InodeId>::new());
    let mut rng = Rng(0xba5e_0149_abcd_1011);
    let mut last = dirs[2].get();

    for _ in 0..10_000 {
        let (s, t) = (rng.pick(3), rng.pick(3));
        let (x, y) = (rng.pick(16) as u8 + 65, rng.pick(16) as u8 + 65);
        let src = model[s].get(&x).copied();
        let dest = model[t].contains_key(&y);
        match rng.pick(4) {
            0 => {
                let result = fs.create_file(dirs[s], &[x]);
                if src.is_some() {
                    assert_eq!(result, Err(Error::AlreadyExists));
                } else {
                    let id = result.unwrap();
                    last += 1;
                    assert_eq!(id.get(), last);
                    model[s].insert(x, id);
                }
            }
            1 => {
                let result = fs.unlink(dirs[s], &[x], &mut []);
                match model[s].remove(&x) {
                    Some(id) => {
                        result.unwrap();
                        if !model.iter().any(|m| m.values().any(|&n| n == id)) {
                            assert_eq!(fs.inode(id), Err(Error::InodeNotFound));
                        }
                    }
                    None => assert_eq!(result, Err(Error::EntryNotFound)),
                }
            }
            2 => {
                let result = fs.move_entry(dirs[s], &[x], dirs[t], &[y]);
                match src {
                    None => assert_eq!(result, Err(Error::EntryNotFound)),
                    Some(_) if dest && (s, x) != (t, y) => {
                        assert_eq!(result, Err(Error::AlreadyExists))
                    }
                    Some(id) => {
                        result.unwrap();
                        model[s].remove(&x);
                        model[t].insert(y, id);
                    }
                }
            }
            _ => {
                if let Some(id) = src {
                    let result = fs.link(dirs[t], &[y], id);
                    if dest {
                        assert_eq!(result, Err(Error::AlreadyExists));
                    } else {
                        result.unwrap();
                        model[t].insert(y, id);
                    }
                }
            }
        }

        let mut links = BTreeMap::new();
        for (&dir, names) in dirs.iter().zip(&model) {
            let actual = fs.entries(dir).unwrap().map(|e| (e.name()[0], e.target()));
            assert!(actual.eq(names.iter().map(|(&k, &v)| (k, v))));
            for (&name, &id) in names {
                assert_eq!(fs.lookup(dir, &[name]), Ok(id));
                *links.entry(id).or_insert(0) += 1;
            }
        }
        assert_eq!(fs.inode_count(), 4 + links.len());
        for (id, count) in links {
            assert_eq!(fs.inode(id).unwrap().links, count);
        }
    }
}

const DISK: usize = 27;
const LOGICAL: usize = 16;

#[derive(Default)]
struct File {
    size: u64,
    // Physical block number and number of visible bytes in that block.
    cells: [Option<(usize, u64)>; LOGICAL],
}

impl File {
    fn truncate(&mut self, size: u64, free: &mut [bool; DISK]) {
        self.size = size;
        for (i, cell) in self.cells.iter_mut().enumerate() {
            if let Some((block, valid)) = cell {
                let remaining = size.saturating_sub(i as u64 * B);
                if remaining == 0 {
                    assert!(!free[*block]);
                    free[*block] = true;
                    *cell = None;
                } else {
                    *valid = remaining.min(*valid);
                }
            }
        }
    }

    fn check(&self, fs: &Metadata<'_, 4>, id: InodeId) {
        let inode = fs.inode(id).unwrap();
        assert_eq!(inode.size_bytes, self.size);
        assert_eq!(
            inode.allocated_blocks as usize,
            self.cells.iter().flatten().count()
        );
        assert_eq!(fs.map_offset(id, self.size), Ok(Mapping::Eof));

        // Derive expected spans independently by grouping consecutive cells.
        let mut cursor = 0;
        let mut runs = fs.extents(id).unwrap();
        for (i, cell) in self.cells.iter().enumerate() {
            let start = i as u64 * B;
            if start < cursor {
                continue;
            }
            let Some(&(physical, mut len)) = cell.as_ref() else {
                continue;
            };
            check_hole(fs, id, cursor, start);
            for (j, &next_cell) in self.cells.iter().enumerate().skip(i + 1) {
                if !len.is_multiple_of(B) {
                    break;
                }
                let Some((next, bytes)) = next_cell else {
                    break;
                };
                if next != physical + j - i {
                    break;
                }
                len += bytes;
            }
            let run = runs.next().unwrap();
            assert_eq!(run.bytes(), start..start + len);
            assert_eq!(run.physical().start(), physical as u64);
            assert_eq!(run.physical().blocks(), len.div_ceil(B));
            for delta in [0, len - 1] {
                assert_eq!(
                    fs.map_offset(id, start + delta),
                    Ok(Mapping::Data {
                        device_offset: physical as u64 * B + delta,
                        bytes: len - delta,
                    })
                );
            }
            cursor = start + len;
        }
        assert!(runs.next().is_none());
        check_hole(fs, id, cursor, self.size);
    }
}

fn check_hole(fs: &Metadata<'_, 4>, id: InodeId, start: u64, end: u64) {
    if start < end {
        assert_eq!(
            fs.map_offset(id, start),
            Ok(Mapping::Hole { bytes: end - start })
        );
        assert_eq!(fs.map_offset(id, end - 1), Ok(Mapping::Hole { bytes: 1 }));
    }
}

#[test]
fn sparse_growth_reuse_and_truncation_match_independent_block_maps() {
    let mut pages = [TreePage::<u64, 4>::default(); 4];
    let mut slots = [InodeSlot::default(); 8];
    let mut entries = [None; 8];
    let mut runs = [None; DISK];
    let mut space = [None; DISK];
    let mut fs = Metadata::for_empty_volume(
        Geometry::new(DISK as u64).unwrap(),
        &mut pages,
        &mut slots,
        &mut entries,
        &mut runs,
        &mut space,
    )
    .unwrap();
    let mut ids = [0, 1, 2, 3].map(|n| fs.create_file(ROOT, &[b'a' + n]).unwrap());
    let mut files = ids.map(|_| File::default());
    let mut free = [true; DISK];
    free[..2].fill(false);
    let mut rng = Rng(0x4578_f390_3d54_2d33);

    for _ in 0..20_000 {
        let i = rng.pick(files.len());
        let file = &mut files[i];
        let id = ids[i];
        match rng.pick(16) {
            0 => {
                let name = [b'a' + i as u8];
                fs.unlink(ROOT, &name, &mut [None; DISK]).unwrap();
                file.truncate(0, &mut free);
                ids[i] = fs.create_file(ROOT, &name).unwrap();
                assert_eq!(fs.inode(id), Err(Error::InodeNotFound));
            }
            1..=5 => {
                let size = rng.pick(LOGICAL * BLOCK_SIZE + 1) as u64;
                fs.resize(id, size, &mut [None; DISK]).unwrap();
                file.truncate(size, &mut free);
            }
            _ => {
                let start = rng.pick(LOGICAL);
                let blocks = rng.pick((LOGICAL - start).min(4)) + 1;
                let alignment = 1_usize << rng.pick(4);
                let cells = &mut file.cells[start..start + blocks];
                let expected = (2..=DISK - blocks).find(|&n| {
                    n.is_multiple_of(alignment) && free[n..n + blocks].iter().all(|&f| f)
                });
                let plan = fs.prepare_allocation(id, start as u64, blocks as u64, alignment as u64);
                if cells.iter().any(Option::is_some) {
                    assert!(matches!(plan, Err(Error::Overlap)));
                } else if let Some(block) = expected {
                    let plan = plan.unwrap();
                    assert_eq!(plan.extent().start(), block as u64);
                    assert_eq!(plan.extent().blocks(), blocks as u64);
                    if rng.pick(5) != 0 {
                        plan.publish().unwrap();
                        for (j, cell) in cells.iter_mut().enumerate() {
                            *cell = Some((block + j, B));
                            free[block + j] = false;
                        }
                        file.size = file.size.max((start + blocks) as u64 * B);
                    }
                } else {
                    assert!(matches!(plan, Err(Error::Space(AllocError::NoSpace))));
                }
            }
        }

        for (&id, file) in ids.iter().zip(&files) {
            file.check(&fs, id)
        }
        let available = fs.free_space();
        let actual = available.free_extents().flat_map(|e| e.start()..e.end());
        let expected = (2..DISK).filter(|&n| free[n]).map(|n| n as u64);
        assert!(actual.eq(expected));
        assert_eq!(
            available.free_blocks() as usize,
            free.iter().filter(|&&b| b).count()
        );
    }
}

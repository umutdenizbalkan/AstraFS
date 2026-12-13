// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use astrafs_core::{
    AllocError, BLOCK_SIZE, DirEntry, Extent, FileExtent, Geometry, InodeId, InodeKind, InodeSlot,
    MAX_NAME_LEN, Mapping, Metadata, MetadataError as Error, TreeError, TreePage,
};

const ROOT: InodeId = InodeId::ROOT;
const B: u64 = BLOCK_SIZE as u64;

struct Pool {
    pages: Vec<TreePage<u64, 4>>,
    records: Vec<InodeSlot>,
    entries: Vec<Option<DirEntry>>,
    extents: Vec<Option<FileExtent>>,
    free: Vec<Option<Extent>>,
}

impl Pool {
    fn new() -> Self {
        Self {
            pages: vec![TreePage::default(); 16],
            records: vec![InodeSlot::default(); 16],
            entries: vec![None; 16],
            extents: vec![None; 16],
            free: vec![None; 16],
        }
    }

    fn volume(&mut self, blocks: u64) -> Result<Metadata<'_, 4>, Error> {
        Metadata::for_empty_volume(
            Geometry::new(blocks).unwrap(),
            &mut self.pages,
            &mut self.records,
            &mut self.entries,
            &mut self.extents,
            &mut self.free,
        )
    }
}

// Metadata-only tests model successful initialization of each returned block.
fn allocate(
    fs: &mut Metadata<'_, 4>,
    id: InodeId,
    start: u64,
    blocks: u64,
    align: u64,
) -> Result<Extent, Error> {
    let plan = fs.prepare_allocation(id, start, blocks, align)?;
    let taken = plan.extent();
    plan.publish()?;
    Ok(taken)
}

#[test]
fn minimum_volume_needs_only_a_root_and_index() {
    let mut storage = Pool::new();
    storage.entries.clear();
    storage.extents.clear();
    storage.free.clear();
    let mut fs = storage.volume(2).unwrap();
    assert_eq!(InodeId::new(0), None);
    assert_eq!(ROOT.get(), 1);
    assert_eq!(
        fs.inode(ROOT).unwrap().kind,
        InodeKind::Directory { parent: None }
    );
    assert_eq!(fs.inode_count(), 1);
    assert_eq!(fs.create_file(ROOT, b"x"), Err(Error::EntriesFull));
    assert_eq!(fs.free_space().free_blocks(), 0);
    assert_eq!(fs.resize(ROOT, 10, &mut []), Err(Error::NotFile));
    assert_eq!(fs.map_offset(ROOT, 0), Err(Error::NotFile));
    assert_eq!(allocate(&mut fs, ROOT, 0, 1, 1), Err(Error::NotFile));
    assert!(matches!(
        storage.volume(3),
        Err(Error::Space(AllocError::TableFull))
    ));
    storage.records.clear();
    assert!(matches!(storage.volume(2), Err(Error::InodesFull)));
    storage.records.push(InodeSlot::default());
    storage.pages.clear();
    assert!(matches!(
        storage.volume(2),
        Err(Error::Index(TreeError::OutOfPages))
    ));
}

#[test]
fn index_and_slot_exhaustion_preserve_names_and_id_sequence() {
    let mut storage = Pool::new();
    storage.pages.truncate(1);
    storage.records.truncate(5);
    {
        let mut fs = storage.volume(2).unwrap();
        let a = fs.create_file(ROOT, b"a").unwrap();
        fs.create_file(ROOT, b"b").unwrap();
        fs.create_file(ROOT, b"c").unwrap();
        assert_eq!(
            fs.create_file(ROOT, b"d"),
            Err(Error::Index(TreeError::OutOfPages))
        );
        assert_eq!(fs.inode_count(), 4);
        assert_eq!(fs.lookup(ROOT, b"d"), Err(Error::EntryNotFound));
        fs.unlink(ROOT, b"a", &mut []).unwrap();
        assert_eq!(fs.create_file(ROOT, b"d").unwrap().get(), 5);
        assert_eq!(fs.inode(a), Err(Error::InodeNotFound));
        assert_eq!(fs.link(ROOT, b"old", a), Err(Error::InodeNotFound));
        assert_eq!(fs.create_file(a, b"x"), Err(Error::InodeNotFound));
    }
    // Reusing nonempty scratch to initialize a separate empty volume.
    storage.records.truncate(2);
    let mut fs = storage.volume(2).unwrap();
    assert_eq!(fs.entries(ROOT).unwrap().count(), 0);
    let a = fs.create_file(ROOT, b"a").unwrap();
    assert_eq!(fs.create_file(ROOT, b"b"), Err(Error::InodesFull));
    assert_eq!(fs.lookup(ROOT, b"a"), Ok(a));
    assert_eq!(
        allocate(&mut fs, a, 0, 1, 1),
        Err(Error::Space(AllocError::NoSpace))
    );
}

#[test]
fn byte_names_are_validated_scoped_and_ordered() {
    let mut storage = Pool::new();
    let mut fs = storage.volume(8).unwrap();
    for name in [b"".as_slice(), b".", b"..", b"a/b", b"a\0b"] {
        assert_eq!(fs.create_file(ROOT, name), Err(Error::InvalidName));
        assert_eq!(fs.lookup(ROOT, name), Err(Error::InvalidName));
        assert_eq!(fs.unlink(ROOT, name, &mut []), Err(Error::InvalidName));
    }
    assert_eq!(
        fs.create_directory(ROOT, &[1; MAX_NAME_LEN + 1]),
        Err(Error::NameTooLong)
    );
    let d = fs.create_directory(ROOT, b"d").unwrap();
    let x = fs.create_file(ROOT, b"x").unwrap();
    assert_eq!(fs.create_directory(ROOT, b"x"), Err(Error::AlreadyExists));
    assert_eq!(fs.lookup(x, b"x"), Err(Error::NotDirectory));
    assert_eq!(fs.link(ROOT, b"dir", d), Err(Error::NotFile));
    assert_eq!(fs.link(ROOT, b"root", ROOT), Err(Error::NotFile));
    let names = [b"X".as_slice(), b"x", b"xx", &[0xff; MAX_NAME_LEN]];
    for name in names.into_iter().rev() {
        let id = fs.create_file(d, name).unwrap();
        assert_ne!(id, x);
        assert_eq!(fs.lookup(d, name), Ok(id));
    }
    assert!(fs.entries(d).unwrap().map(DirEntry::name).eq(names));
    assert!(fs.entries(ROOT).unwrap().map(DirEntry::target).eq([d, x]));
}

#[test]
fn moves_preserve_identity_and_prevent_cycles_even_with_full_table() {
    let mut storage = Pool::new();
    storage.entries.truncate(4);
    let mut fs = storage.volume(8).unwrap();
    let a = fs.create_directory(ROOT, b"a").unwrap();
    let b = fs.create_directory(a, b"b").unwrap();
    let c = fs.create_directory(b, b"c").unwrap();
    let x = fs.create_file(ROOT, b"x").unwrap();
    assert_eq!(fs.link(a, b"alias", x), Err(Error::EntriesFull));
    assert_eq!(fs.inode(x).unwrap().links, 1);
    assert_eq!(
        fs.unlink(ROOT, b"a", &mut []),
        Err(Error::DirectoryNotEmpty)
    );
    for dest in [a, b, c] {
        assert_eq!(
            fs.move_entry(ROOT, b"a", dest, b"a"),
            Err(Error::DirectoryCycle)
        );
    }
    assert_eq!(
        fs.move_entry(ROOT, b"a", ROOT, b"x"),
        Err(Error::AlreadyExists)
    );
    assert_eq!(fs.move_entry(ROOT, b"a", x, b"z"), Err(Error::NotDirectory));
    assert_eq!(
        fs.move_entry(ROOT, b"a", ROOT, b"."),
        Err(Error::InvalidName)
    );
    assert_eq!(fs.lookup(ROOT, b"a"), Ok(a));
    fs.move_entry(ROOT, b"a", ROOT, b"a").unwrap();
    fs.move_entry(ROOT, b"x", c, b"last").unwrap();
    fs.move_entry(a, b"b", ROOT, b"first").unwrap();
    assert_eq!(
        fs.inode(b).unwrap().kind,
        InodeKind::Directory { parent: Some(ROOT) }
    );
    assert_eq!(fs.lookup(ROOT, b"first"), Ok(b));
    assert_eq!(fs.lookup(c, b"last"), Ok(x));
    fs.move_entry(ROOT, b"a", c, b"child").unwrap();
    assert_eq!(
        fs.move_entry(ROOT, b"first", a, b"loop"),
        Err(Error::DirectoryCycle)
    );
    fs.unlink(c, b"child", &mut []).unwrap();
    assert_eq!(fs.inode(a), Err(Error::InodeNotFound));
    assert_eq!(fs.lookup(c, b"last"), Ok(x));
}

#[test]
fn last_link_reclaims_storage_and_recycled_slots_do_not_alias() {
    let mut storage = Pool::new();
    let mut fs = storage.volume(6).unwrap();
    let dir = fs.create_directory(ROOT, b"d").unwrap();
    let file = fs.create_file(dir, b"data").unwrap();
    fs.link(ROOT, b"alias", file).unwrap();
    assert_eq!(fs.link(ROOT, b"alias", file), Err(Error::AlreadyExists));
    assert_eq!(fs.inode(file).unwrap().links, 2);
    let run = allocate(&mut fs, file, 0, 4, 1).unwrap();
    fs.unlink(dir, b"data", &mut []).unwrap();
    fs.unlink(ROOT, b"d", &mut []).unwrap();
    assert_eq!(fs.lookup(ROOT, b"alias"), Ok(file));
    assert_eq!(fs.inode(file).unwrap().links, 1);
    assert_eq!(fs.free_space().free_blocks(), 0);
    fs.unlink(ROOT, b"alias", &mut []).unwrap();
    assert!(fs.free_space().free_extents().eq([run]));
    let next = fs.create_file(ROOT, b"alias").unwrap();
    assert_ne!(next, file);
    assert_eq!(allocate(&mut fs, next, 0, 4, 1), Ok(run));
    assert_eq!(fs.resize(file, 0, &mut []), Err(Error::InodeNotFound));
    assert_eq!(fs.free_space().free_blocks(), 0);
}

#[test]
fn sparse_offsets_and_partial_truncation_never_expose_clipped_bytes() {
    let mut storage = Pool::new();
    let mut fs = storage.volume(32).unwrap();
    let f = fs.create_file(ROOT, b"sparse").unwrap();
    assert_eq!(fs.map_offset(f, 0), Ok(Mapping::Eof));
    let run = allocate(&mut fs, f, 2, 4, 8).unwrap();
    assert_eq!(run.start(), 8);
    assert_eq!(fs.map_offset(f, 1), Ok(Mapping::Hole { bytes: 2 * B - 1 }));
    assert_eq!(
        fs.map_offset(f, 3 * B + 9),
        Ok(Mapping::Data {
            device_offset: 9 * B + 9,
            bytes: 3 * B - 9
        })
    );
    fs.resize(f, 3 * B + 7, &mut []).unwrap();
    assert_eq!(fs.inode(f).unwrap().allocated_blocks, 2);
    assert_eq!(fs.map_offset(f, 3 * B + 7), Ok(Mapping::Eof));
    fs.resize(f, 7 * B, &mut []).unwrap();
    assert_eq!(
        fs.map_offset(f, 3 * B + 6),
        Ok(Mapping::Data {
            device_offset: 9 * B + 6,
            bytes: 1
        })
    );
    assert_eq!(
        fs.map_offset(f, 3 * B + 7),
        Ok(Mapping::Hole { bytes: 4 * B - 7 })
    );
    assert_eq!(allocate(&mut fs, f, 3, 1, 1), Err(Error::Overlap));
    // Force physical adjacency across a clipped tail. The hidden bytes
    // must still separate the two runs.
    let g = fs.create_file(ROOT, b"prefix").unwrap();
    allocate(&mut fs, g, 0, 6, 1).unwrap();
    assert_eq!(allocate(&mut fs, f, 4, 1, 1).unwrap().start(), 10);
    assert_eq!(fs.extents(f).unwrap().count(), 2);
    assert_eq!(
        fs.map_offset(f, 3 * B + 7),
        Ok(Mapping::Hole { bytes: B - 7 })
    );
    fs.resize(f, 3 * B, &mut [None; 4]).unwrap();
    assert_eq!(fs.inode(f).unwrap().allocated_blocks, 1);
    fs.resize(f, 1, &mut []).unwrap();
    assert_eq!(fs.inode(f).unwrap().allocated_blocks, 0);
    assert_eq!(fs.free_space().free_blocks(), 24);
    assert_eq!(fs.inode(g).unwrap().allocated_blocks, 6);
}

#[test]
fn bridge_merges_both_neighbors_at_capacity_without_consuming_a_slot() {
    let mut storage = Pool::new();
    storage.extents.truncate(2);
    let mut fs = storage.volume(12).unwrap();
    let f = fs.create_file(ROOT, b"x").unwrap();
    allocate(&mut fs, f, 0, 1, 1).unwrap();
    allocate(&mut fs, f, 2, 1, 4).unwrap();
    let before = fs.free_space().free_extents().collect::<Vec<_>>();
    assert_eq!(allocate(&mut fs, f, 4, 1, 1), Err(Error::MappingsFull));
    assert!(fs.free_space().free_extents().eq(before));
    assert_eq!(allocate(&mut fs, f, 1, 1, 1).unwrap().start(), 3);
    let mut it = fs.extents(f).unwrap();
    let merged = it.next().unwrap();
    assert_eq!(merged.bytes(), 0..3 * B);
    assert_eq!(
        merged.physical(),
        Extent::new(Geometry::new(12).unwrap(), 2, 3).unwrap()
    );
    assert_eq!(it.next(), None);
}

#[test]
fn checked_arithmetic_and_nonoverlap_at_both_boundaries() {
    let mut storage = Pool::new();
    let max = u64::MAX / B;
    let mut fs = storage.volume(max).unwrap();
    let f = fs.create_file(ROOT, b"huge").unwrap();
    fs.resize(f, u64::MAX, &mut []).unwrap();
    assert_eq!(fs.map_offset(f, 0), Ok(Mapping::Hole { bytes: u64::MAX }));
    assert_eq!(fs.map_offset(f, u64::MAX), Ok(Mapping::Eof));
    for (start, blocks) in [(u64::MAX, 1), (max, 1), (max - 1, 2), (1, u64::MAX)] {
        assert_eq!(
            allocate(&mut fs, f, start, blocks, 1),
            Err(Error::OffsetOverflow)
        );
    }
    assert_eq!(
        allocate(&mut fs, f, 0, 0, 1),
        Err(Error::Space(AllocError::ZeroLength))
    );
    assert_eq!(
        allocate(&mut fs, f, 0, 1, 3),
        Err(Error::Space(AllocError::InvalidAlignment))
    );
    allocate(&mut fs, f, 2, max - 2, 1).unwrap();
    for (start, blocks) in [(2, 1), (0, 3), (3, 2), (max - 1, 1)] {
        assert_eq!(allocate(&mut fs, f, start, blocks, 1), Err(Error::Overlap));
    }
    assert_eq!(
        fs.map_offset(f, max * B - 1),
        Ok(Mapping::Data {
            device_offset: max * B - 1,
            bytes: 1
        })
    );
    assert_eq!(
        fs.map_offset(f, max * B),
        Ok(Mapping::Hole { bytes: B - 1 })
    );
    fs.resize(f, 0, &mut []).unwrap();
    assert_eq!(fs.free_space().free_blocks(), max - 2);
}

#[test]
fn failed_batch_reclaim_preserves_every_name_mapping_and_free_run() {
    let mut storage = Pool::new();
    storage.free.truncate(1);
    let mut larger = [None; 3];
    let mut fs = storage.volume(7).unwrap();
    let a = fs.create_file(ROOT, b"a").unwrap();
    let b = fs.create_file(ROOT, b"b").unwrap();
    for (file, logical) in [(a, 0), (b, 0), (a, 1), (b, 1)] {
        allocate(&mut fs, file, logical, 1, 1).unwrap();
    }
    // Free block 6. Returning 2 then 4 needs three disjoint slots.
    let snapshot = |fs: &Metadata<'_, 4>| {
        (
            *fs.inode(a).unwrap(),
            *fs.inode(b).unwrap(),
            fs.extents(a).unwrap().collect::<Vec<_>>(),
            fs.extents(b).unwrap().collect::<Vec<_>>(),
            fs.free_space().free_extents().collect::<Vec<_>>(),
            fs.free_space().free_blocks(),
            fs.lookup(ROOT, b"a").unwrap(),
        )
    };
    let before = snapshot(&fs);
    let full = Err(Error::Space(AllocError::TableFull));
    for size in 0..=3 {
        assert_eq!(fs.resize(a, 0, &mut vec![None; size]), full);
        assert_eq!(fs.unlink(ROOT, b"a", &mut vec![None; size]), full);
        assert_eq!(snapshot(&fs), before);
    }
    fs.replace_free_storage(&mut larger).unwrap();
    assert_eq!(fs.resize(a, 0, &mut [None; 2]), full);
    assert_eq!(snapshot(&fs), before);
    fs.unlink(ROOT, b"a", &mut [None; 3]).unwrap();
    assert_eq!(fs.inode(a), Err(Error::InodeNotFound));
    assert_eq!(fs.free_space().free_blocks(), 3);
    fs.resize(b, 0, &mut [None; 3]).unwrap();
    assert_eq!(fs.free_space().free_blocks(), 5);
    assert_eq!(fs.free_space().free_extents().count(), 1);
}

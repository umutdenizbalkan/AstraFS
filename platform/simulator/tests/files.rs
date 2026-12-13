// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use astrafs_core::{
    AllocError, BLOCK_SIZE as B, Block, DirEntry, Extent, FileExtent, InodeId, InodeSlot,
    MAX_NAME_LEN, MetadataError as Meta, RecoveryStorage, TreePage,
    fs::{Access::*, FileError as Error, FileStorage, FileSystem, HandleTable},
    journal::{JournalError, JournalState},
};
use astrafs_simulator::{Operation, Simulator};

const ROOT: InodeId = InodeId::ROOT;
const ID: [u8; 16] = [0x7a; 16];
const MISSING: Error<astrafs_simulator::SimError> = Error::Metadata(Meta::EntryNotFound);

#[derive(Default)]
struct Bank {
    pages: [TreePage<u64, 4>; 16],
    inodes: [InodeSlot; 16],
    entries: [Option<DirEntry>; 24],
    mappings: [Option<FileExtent>; 24],
    free: [Option<Extent>; 24],
}

impl Bank {
    fn storage(&mut self) -> RecoveryStorage<'_, 4> {
        RecoveryStorage {
            pages: &mut self.pages,
            inodes: &mut self.inodes,
            entries: &mut self.entries,
            mappings: &mut self.mappings,
            free: &mut self.free,
        }
    }
}

struct Pool<const W: usize = 5> {
    a: Bank,
    b: Bank,
    scratch: Block,
    images: [Block; W],
    reclaim: [Option<Extent>; 48],
}

impl<const W: usize> Default for Pool<W> {
    fn default() -> Self {
        Self {
            a: Bank::default(),
            b: Bank::default(),
            scratch: [0xde; B],
            images: [[0xad; B]; W],
            reclaim: [None; 48],
        }
    }
}

impl<const W: usize> Pool<W> {
    fn storage(&mut self) -> FileStorage<'_, W, 4> {
        FileStorage {
            banks: [self.a.storage(), self.b.storage()],
            scratch: &mut self.scratch,
            images: &mut self.images,
            reclaim: &mut self.reclaim,
        }
    }
}

#[test]
fn handles_have_access_modes_independent_offsets_and_session_identity() {
    let mut sim = Simulator::new(32).unwrap();
    let mut pool = Pool::<5>::default();
    let mut handles = HandleTable::<2>::default();
    let mut fs = FileSystem::format(&mut sim, ID, pool.storage(), &mut handles).unwrap();
    assert_eq!(fs.state(), JournalState::Clean { sequence: 1 });
    let writer = fs.create(ROOT, b"x", Write).unwrap();
    assert_eq!(writer.volume_id(), ID);
    assert_eq!(
        fs.create(ROOT, b"x", Write).err(),
        Some(Error::Metadata(Meta::AlreadyExists))
    );
    let reader = fs.open(ROOT, b"x", Read).unwrap();
    assert_eq!(fs.create(ROOT, b"y", Write).err(), Some(Error::HandlesFull));
    assert_eq!(fs.lookup(ROOT, b"y"), Err(MISSING));
    assert_eq!(fs.read(writer, &mut [0]), Err(Error::AccessDenied));
    assert_eq!(fs.write(reader, b"a"), Err(Error::AccessDenied));
    assert_eq!(fs.truncate(reader, 2), Err(Error::AccessDenied));
    assert_eq!(fs.write(writer, b"abcdef"), Ok(6));
    let mut buf = [0xff; 4];
    let copy = reader;
    assert_eq!(fs.read(copy, &mut buf), Ok(4));
    assert_eq!(&buf, b"abcd");
    assert_eq!(fs.position(reader), Ok(4));
    assert_eq!(fs.position(writer), Ok(6));
    assert_eq!(fs.write_at(writer, 5, b"!"), Ok(1));
    assert_eq!(fs.read_at(reader, 0, &mut buf), Ok(4));
    assert_eq!(fs.read(reader, &mut buf), Ok(2));
    assert_eq!(&buf, b"e!cd");
    assert_eq!(fs.read(reader, &mut buf), Ok(0));
    fs.close(copy).unwrap();
    let next = fs.open(ROOT, b"x", ReadWrite).unwrap();
    assert_eq!(fs.position(next), Ok(0));
    assert_eq!(fs.close(reader), Err(Error::InvalidHandle));
    assert_eq!(fs.read(reader, &mut buf), Err(Error::InvalidHandle));
    assert_eq!(fs.fsync(reader), Err(Error::InvalidHandle));

    // Even the same ID, slot and serial must not grant access on another session.
    let mut other = Simulator::new(32).unwrap();
    let mut second = Pool::<5>::default();
    let mut table = HandleTable::<2>::default();
    let mut clone = FileSystem::format(&mut other, ID, second.storage(), &mut table).unwrap();
    let foreign = clone.create(ROOT, b"x", Write).unwrap();
    assert_eq!(fs.write(foreign, b"x"), Err(Error::InvalidHandle));
    assert_eq!(clone.close(writer), Err(Error::InvalidHandle));
    assert_eq!(fs.position(writer), Ok(6));
    fs.fsync(next).unwrap();
    fs.sync().unwrap();
    assert!(sim.trace().ends_with(&[Operation::Flush; 2]));
}

#[test]
fn partial_blocks_stay_zero_across_truncate_growth_and_reuse_on_a_full_volume() {
    let mut sim = Simulator::new(12).unwrap(); // exactly two data blocks
    let mut pool = Pool::<5>::default();
    let mut table = HandleTable::<2>::default();
    let mut fs = FileSystem::format(&mut sim, ID, pool.storage(), &mut table).unwrap();
    let h = fs.create(ROOT, b"old", ReadWrite).unwrap();
    fs.write(h, &[0x5a; 2 * B]).unwrap();
    fs.truncate(h, 3).unwrap();
    fs.truncate(h, (2 * B) as u64).unwrap();
    fs.write_at(h, B as u64 + 7, b"x").unwrap();
    assert_eq!(fs.free_blocks(), Ok(0));
    assert_eq!(fs.position(h), Ok((2 * B) as u64));
    let mut sim = Simulator::reopen(sim.into_durable());
    let mut fs = FileSystem::reopen(&mut sim, pool.storage(), &mut table).unwrap();
    let h = fs.open(ROOT, b"old", ReadWrite).unwrap();
    fs.write_at(h, 9, b"ab").unwrap();
    fs.write_at(h, B as u64 - 1, b"cd").unwrap(); // rejoin adjacent runs
    assert_eq!(fs.stat(h).unwrap().allocated_blocks, 2);
    let mut actual = [0xff; 2 * B];
    let mut expected = [0; 2 * B];
    expected[..3].fill(0x5a);
    expected[9..11].copy_from_slice(b"ab");
    expected[B - 1..=B].copy_from_slice(b"cd");
    expected[B + 7] = b'x';
    assert_eq!(fs.read(h, &mut actual), Ok(actual.len()));
    assert_eq!(actual, expected);

    let mut sim = Simulator::reopen(sim.into_durable());
    let mut fs = FileSystem::reopen(&mut sim, pool.storage(), &mut table).unwrap();
    fs.unlink(ROOT, b"old").unwrap();
    let h = fs.create(ROOT, b"new", ReadWrite).unwrap();
    fs.write_at(h, B as u64 - 1, b"uv").unwrap();
    fs.truncate(h, (2 * B) as u64).unwrap();
    expected.fill(0);
    expected[B - 1..=B].copy_from_slice(b"uv");
    assert_eq!(fs.read(h, &mut actual), Ok(actual.len()));
    assert_eq!(actual, expected);
    assert_eq!(fs.free_blocks(), Ok(0));
}

#[test]
fn link_rename_and_last_close_protect_detached_blocks() {
    let mut sim = Simulator::new(13).unwrap();
    let mut pool = Pool::<5>::default();
    let mut table = HandleTable::<4>::default();
    let mut fs = FileSystem::format(&mut sim, ID, pool.storage(), &mut table).unwrap();
    let dir = fs.mkdir(ROOT, b"d").unwrap();
    let a = fs.create(ROOT, b"a", ReadWrite).unwrap();
    fs.write(a, b"new").unwrap();
    let original = fs.stat(a).unwrap().id;
    fs.link(dir, b"link", original).unwrap();
    let state = fs.state();
    fs.rename(dir, b"link", ROOT, b"a").unwrap();
    assert_eq!(fs.state(), state);
    assert_eq!(fs.stat(a).unwrap().links, 2);
    fs.unlink(dir, b"link").unwrap();
    let b = fs.create(dir, b"b", ReadWrite).unwrap();
    fs.write(b, b"old").unwrap();
    let second = fs.open(dir, b"b", Read).unwrap();
    fs.rename(ROOT, b"a", dir, b"b").unwrap();
    assert_eq!(fs.lookup(ROOT, b"a"), Err(MISSING));
    assert_eq!(fs.lookup(dir, b"b"), Ok(original));
    let orphan = fs.stat(b).unwrap();
    assert_eq!(orphan.links, 0);
    assert_eq!(
        fs.link(ROOT, b"again", orphan.id),
        Err(Error::Metadata(Meta::InodeNotFound))
    );
    fs.write(b, b"!").unwrap();
    fs.close(b).unwrap();
    assert_eq!(fs.free_blocks(), Ok(1));
    let c = fs.create(ROOT, b"c", ReadWrite).unwrap();
    fs.write(c, b"123").unwrap();
    let mut bytes = [0; 4];
    assert_eq!(fs.read(second, &mut bytes), Ok(4));
    assert_eq!(&bytes, b"old!");
    assert_eq!(fs.free_blocks(), Ok(0));
    fs.close(second).unwrap();
    assert_eq!(fs.free_blocks(), Ok(1));
    fs.unlink(dir, b"b").unwrap();
    fs.rmdir(ROOT, b"d").unwrap();
    fs.write_at(a, B as u64, b"more").unwrap();
    assert_eq!(fs.free_blocks(), Ok(0));
    assert_eq!(fs.read_at(a, 0, &mut bytes), Ok(4));
    assert_eq!(&bytes, b"new\0");
    fs.fsync(a).unwrap();
    // Restart while the last two blocks still belong to the detached inode.
    let mut sim = Simulator::reopen(sim.into_durable());
    let mut fs = FileSystem::reopen(&mut sim, pool.storage(), &mut table).unwrap();
    assert_eq!(fs.free_blocks(), Ok(2));
    assert_eq!(fs.entries(ROOT).unwrap().count(), 1);
    let h = fs.open(ROOT, b"c", Read).unwrap();
    assert_eq!(fs.read(h, &mut bytes), Ok(3));
    assert_eq!(&bytes[..3], b"123");
    let fresh = fs.create(ROOT, b"a", ReadWrite).unwrap();
    assert!(fs.stat(fresh).unwrap().id > fs.stat(h).unwrap().id);
}

#[test]
fn directory_replacement_preflights_types_and_rolls_back_cycles() {
    let mut sim = Simulator::new(24).unwrap();
    let mut pool = Pool::<5>::default();
    let mut table = HandleTable::<2>::default();
    let mut fs = FileSystem::format(&mut sim, ID, pool.storage(), &mut table).unwrap();
    let d = fs.mkdir(ROOT, b"d").unwrap();
    let child = fs.mkdir(d, b"child").unwrap();
    let target = fs.mkdir(child, b"target").unwrap();
    fs.mkdir(ROOT, b"empty").unwrap();
    fs.create(ROOT, b"file", Read).unwrap();
    let state = fs.state();
    assert_eq!(fs.unlink(ROOT, b"d"), Err(Error::Metadata(Meta::NotFile)));
    assert_eq!(
        fs.open(ROOT, b"d", Read).err(),
        Some(Error::Metadata(Meta::NotFile))
    );
    assert_eq!(
        fs.rmdir(ROOT, b"file"),
        Err(Error::Metadata(Meta::NotDirectory))
    );
    assert_eq!(
        fs.rmdir(ROOT, b"d"),
        Err(Error::Metadata(Meta::DirectoryNotEmpty))
    );
    assert_eq!(
        fs.rename(ROOT, b"file", ROOT, b"empty"),
        Err(Error::Metadata(Meta::NotFile))
    );
    assert_eq!(
        fs.rename(ROOT, b"empty", ROOT, b"file"),
        Err(Error::Metadata(Meta::NotDirectory))
    );
    assert_eq!(
        fs.rename(ROOT, b"empty", ROOT, b"d"),
        Err(Error::Metadata(Meta::DirectoryNotEmpty))
    );
    assert_eq!(
        fs.rename(ROOT, b"d", child, b"target"),
        Err(Error::Metadata(Meta::DirectoryCycle))
    );
    assert_eq!(fs.state(), state);
    assert_eq!(fs.lookup(child, b"target"), Ok(target));
    fs.rename(child, b"target", ROOT, b"empty").unwrap();
    assert_eq!(fs.lookup(ROOT, b"empty"), Ok(target));
    fs.rmdir(d, b"child").unwrap();
    fs.rmdir(ROOT, b"d").unwrap();
    let mut sim = Simulator::reopen(sim.into_durable());
    let fs = FileSystem::reopen(&mut sim, pool.storage(), &mut table).unwrap();
    let names: Vec<_> = fs.entries(ROOT).unwrap().map(DirEntry::name).collect();
    assert_eq!(names, [b"empty".as_slice(), b"file"]);
}

#[test]
fn request_limits_and_out_of_space_do_not_publish_a_prefix() {
    let mut sim = Simulator::new(11).unwrap(); // 4 journal slots and two data blocks
    let mut pool = Pool::<4>::default();
    let mut table = HandleTable::<2>::default();
    let mut fs = FileSystem::format(&mut sim, ID, pool.storage(), &mut table).unwrap();
    let h = fs.create(ROOT, b"f", ReadWrite).unwrap();
    fs.write(h, b"abc").unwrap();
    let state = fs.state();
    assert_eq!(
        fs.write(h, &[7; 3 * B]),
        Err(Error::Journal(JournalError::Full))
    );
    assert_eq!(
        fs.write(h, &[7; 2 * B]),
        Err(Error::Metadata(Meta::Space(AllocError::NoSpace)))
    );
    assert_eq!(fs.state(), state);
    assert_eq!(fs.free_blocks(), Ok(1));
    assert_eq!(fs.position(h), Ok(3));
    assert_eq!(fs.stat(h).unwrap().size_bytes, 3);
    let mut buf = [0; 4];
    assert_eq!(fs.read_at(h, 0, &mut buf), Ok(3));
    assert_eq!(&buf, b"abc\0");
    fs.write(h, &[9; B]).unwrap();
    assert_eq!(fs.free_blocks(), Ok(0));
    let mut sim = Simulator::reopen(sim.into_durable());
    let mut pool = Pool::<2>::default(); // smaller than the on-disk journal
    let mut fs = FileSystem::reopen(&mut sim, pool.storage(), &mut table).unwrap();
    let h = fs.open(ROOT, b"f", ReadWrite).unwrap();
    assert_eq!(
        fs.write_at(h, B as u64 - 1, b"12"),
        Err(Error::Journal(JournalError::Full))
    );
    assert_eq!(fs.read(h, &mut buf), Ok(4));
    assert_eq!(&buf, b"abc\t");
    assert_eq!(fs.write_at(h, 0, b"ok"), Ok(2));
}

#[test]
fn extreme_offsets_sparse_reads_and_empty_io() {
    let mut sim = Simulator::new(32).unwrap();
    let mut pool = Pool::<5>::default();
    let mut table = HandleTable::<2>::default();
    let mut fs = FileSystem::format(&mut sim, ID, pool.storage(), &mut table).unwrap();
    let h = fs.create(ROOT, b"large", ReadWrite).unwrap();
    fs.seek(h, u64::MAX).unwrap();
    let state = fs.state();
    assert_eq!(fs.write(h, b""), Ok(0));
    assert_eq!(fs.read(h, &mut [0]), Ok(0));
    assert_eq!(fs.write(h, b"x"), Err(Error::OffsetOverflow));
    assert_eq!(
        fs.write_at(h, u64::MAX - 1, b"x"),
        Err(Error::OffsetOverflow)
    );
    assert_eq!(fs.position(h), Ok(u64::MAX));
    assert_eq!(fs.state(), state);
    let last = u64::MAX - B as u64;
    fs.write_at(h, last, b"x").unwrap();
    fs.truncate(h, u64::MAX).unwrap();
    assert_eq!(fs.stat(h).unwrap().allocated_blocks, 1);
    let mut sim = Simulator::reopen(sim.into_durable());
    let mut fs = FileSystem::reopen(&mut sim, pool.storage(), &mut table).unwrap();
    let h = fs.open(ROOT, b"large", Read).unwrap();
    fs.seek(h, last - 1).unwrap();
    let mut out = [0x55; B + 2];
    assert_eq!(fs.read(h, &mut out), Ok(B + 1));
    assert_eq!(&out[..2], b"\0x");
    assert_eq!(&out[2..B + 1], &[0; B - 1]);
    assert_eq!(out[B + 1], 0x55);
    assert_eq!(fs.position(h), Ok(u64::MAX));
}

#[test]
fn invalid_storage_is_rejected_before_format_and_catalog_overflow_is_atomic() {
    let mut sim = Simulator::new(32).unwrap();
    let mut pool = Pool::<5>::default();
    let mut table = HandleTable::<1>::default();
    let mut bad = pool.storage();
    bad.banks[0].entries = &mut [];
    assert!(matches!(
        FileSystem::format(&mut sim, ID, bad, &mut table),
        Err(Error::InvalidBuffers)
    ));
    assert!(sim.trace().is_empty());
    let mut fs = FileSystem::format(&mut sim, ID, pool.storage(), &mut table).unwrap();
    // 96 header + 48 root + 16 free + 12*(48 inode + 17 name header + 255 bytes).
    for n in 1..=12 {
        let h = fs.create(ROOT, &[n; MAX_NAME_LEN], Read).unwrap();
        fs.close(h).unwrap();
    }
    let state = fs.state();
    let large = &[0xfe; MAX_NAME_LEN];
    assert_eq!(
        fs.create(ROOT, large, Read).err(),
        Some(Error::Journal(JournalError::CatalogFull))
    );
    assert_eq!(fs.lookup(ROOT, large), Err(MISSING));
    assert_eq!(fs.state(), state);
    let h = fs.create(ROOT, b"s", Read).unwrap();
    assert_eq!(fs.stat(h).unwrap().id.get(), 14);
    let mut sim = Simulator::reopen(sim.into_durable());
    let fs = FileSystem::reopen(&mut sim, pool.storage(), &mut table).unwrap();
    assert_eq!(fs.entries(ROOT).unwrap().count(), 13);
    assert_eq!(fs.lookup(ROOT, large), Err(MISSING));
}

#[test]
fn sparse_writes_and_resizes_match_a_byte_vector_across_restarts() {
    let mut sim = Simulator::new(32).unwrap();
    let mut pool = Pool::<5>::default();
    let mut table = HandleTable::<1>::default();
    let mut model = Vec::new();
    let mut seed = 0x18_7a_27u32;
    let mut rand = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 4) as usize
    };
    let mut out = [0; B * 10];
    for epoch in 0..20 {
        let (mut fs, h) = if epoch == 0 {
            let mut fs = FileSystem::format(&mut sim, ID, pool.storage(), &mut table).unwrap();
            let h = fs.create(ROOT, b"model", ReadWrite).unwrap();
            (fs, h)
        } else {
            let mut fs = FileSystem::reopen(&mut sim, pool.storage(), &mut table).unwrap();
            let h = fs.open(ROOT, b"model", ReadWrite).unwrap();
            (fs, h)
        };
        for step in 0..=20 {
            out.fill(0xff);
            assert_eq!(fs.stat(h).unwrap().size_bytes, model.len() as u64);
            assert_eq!(fs.read_at(h, 0, &mut out), Ok(model.len()));
            assert_eq!(&out[..model.len()], &model, "epoch {epoch} step {step}");
            assert_eq!(out[model.len()], 0xff);
            if step == 20 {
                break;
            }
            let pos = rand() % (B * 7);
            if rand() % 4 == 0 {
                fs.truncate(h, pos as u64).unwrap();
                model.resize(pos, 0);
            } else {
                let len = 1 + rand() % (B * 2);
                let bytes: Vec<_> = (0..len).map(|_| rand() as u8).collect();
                assert_eq!(fs.write_at(h, pos as u64, &bytes), Ok(len));
                model.resize(model.len().max(pos + len), 0);
                model[pos..pos + len].copy_from_slice(&bytes);
            }
        }
        sim = Simulator::reopen(sim.into_durable());
    }
}

#[path = "files/concurrent.rs"]
mod concurrent;

#[path = "files/crash.rs"]
mod crash;

#[test]
fn a_dense_live_tree_must_fit_after_sorted_recovery_too() {
    fn small(pool: &mut Pool<5>) -> FileStorage<'_, 5, 4> {
        let mut storage = pool.storage();
        for bank in &mut storage.banks {
            bank.pages = std::mem::take(&mut bank.pages).split_at_mut(4).0;
        }
        storage
    }
    let mut sim = Simulator::new(24).unwrap();
    let mut pool = Pool::<5>::default();
    let mut table = HandleTable::<1>::default();
    let mut fs = FileSystem::format(&mut sim, ID, small(&mut pool), &mut table).unwrap();
    for name in b"abcdefg" {
        fs.mkdir(ROOT, &[*name]).unwrap();
    }
    // Merge the left leaves. The next split leaves space for nine
    // records in three leaves, but rebuilding nine needs four plus a root.
    fs.rmdir(ROOT, b"a").unwrap();
    fs.mkdir(ROOT, b"h").unwrap();
    let before = fs.state();
    assert_eq!(
        fs.mkdir(ROOT, b"i"),
        Err(Error::Metadata(Meta::Index(
            astrafs_core::TreeError::OutOfPages
        )))
    );
    assert_eq!(fs.state(), before);
    let mut sim = Simulator::reopen(sim.into_durable());
    let fs = FileSystem::reopen(&mut sim, small(&mut pool), &mut table).unwrap();
    assert_eq!(fs.lookup(ROOT, b"i"), Err(MISSING));
    assert_eq!(fs.entries(ROOT).unwrap().count(), 7);
}

#[test]
fn short_reclaim_storage_cannot_expose_an_unrecoverable_unlink() {
    let mut sim = Simulator::new(24).unwrap();
    let mut pool = Pool::<5>::default();
    let mut table = HandleTable::<2>::default();
    let mut storage = pool.storage();
    storage.reclaim = &mut [];
    let mut fs = FileSystem::format(&mut sim, ID, storage, &mut table).unwrap();
    let no_data = fs.create(ROOT, b"empty", ReadWrite).unwrap();
    fs.unlink(ROOT, b"empty").unwrap();
    fs.close(no_data).unwrap();
    let file = fs.create(ROOT, b"x", ReadWrite).unwrap();
    fs.write(file, b"keep").unwrap();
    let before = fs.state();
    assert_eq!(
        fs.unlink(ROOT, b"x"),
        Err(Error::Metadata(Meta::Space(AllocError::TableFull)))
    );
    assert_eq!(fs.state(), before);
    assert_eq!(fs.stat(file).unwrap().links, 1);
    let mut sim = Simulator::reopen(sim.into_durable());
    let mut fs = FileSystem::reopen(&mut sim, pool.storage(), &mut table).unwrap();
    let file = fs.open(ROOT, b"x", Read).unwrap();
    let mut buf = [0; 4];
    assert_eq!(fs.read(file, &mut buf), Ok(4));
    assert_eq!(&buf, b"keep");
}

#[test]
fn sparse_queries_follow_logical_runs_and_keep_the_cursor() {
    let mut sim = Simulator::new(32).unwrap();
    let mut pool = Pool::<5>::default();
    let mut handles = HandleTable::<2>::default();
    let mut fs = FileSystem::format(&mut sim, ID, pool.storage(), &mut handles).unwrap();
    let f = fs.create(ROOT, b"a", Write).unwrap();
    let other = fs.create(ROOT, b"gap", Write).unwrap();
    assert_eq!(fs.next_data(f, 0), Ok(None));
    assert_eq!(fs.next_hole(f, 0), Ok(None));
    let b = B as u64;
    fs.seek(f, 73).unwrap();
    fs.write_at(f, 0, &[0; B]).unwrap();
    fs.write_at(other, 0, b"x").unwrap();
    fs.write_at(f, b, &[1; B]).unwrap();
    fs.write_at(f, 3 * b, b"z").unwrap();
    assert_eq!(fs.next_data(f, 17), Ok(Some(17)));
    assert_eq!(fs.next_hole(f, 0), Ok(Some(2 * b)));
    assert_eq!(fs.next_hole(f, 2 * b + 7), Ok(Some(2 * b + 7)));
    assert_eq!(fs.next_data(f, 2 * b), Ok(Some(3 * b)));
    assert_eq!(fs.next_hole(f, 3 * b), Ok(Some(3 * b + 1)));
    assert_eq!(fs.next_data(f, 3 * b + 1), Ok(None));
    assert_eq!(fs.next_hole(f, 3 * b + 1), Ok(None));
    fs.truncate(f, b + 7).unwrap();
    fs.truncate(f, u64::MAX).unwrap();
    fs.unlink(ROOT, b"a").unwrap();
    assert_eq!(fs.next_hole(f, 1), Ok(Some(b + 7)));
    assert_eq!(fs.next_data(f, b + 7), Ok(None));
    assert_eq!(fs.next_data(f, u64::MAX - 1), Ok(None));
    assert_eq!(fs.next_hole(f, u64::MAX), Ok(None));
    assert_eq!(fs.position(f), Ok(73));
    fs.close(f).unwrap();
    assert_eq!(fs.next_hole(f, 0), Err(Error::InvalidHandle));
    assert_eq!(fs.next_data(f, 0), Err(Error::InvalidHandle));
}

#[test]
fn declined_pending_snapshot_does_no_device_mutations() {
    use astrafs_core::RecoveryError;
    use astrafs_simulator::{Edge, Fault, Operation::*};

    let mut sim = Simulator::new(32).unwrap();
    let mut pool = Pool::<2>::default();
    let mut handles = HandleTable::<2>::default();
    FileSystem::format(&mut sim, ID, pool.storage(), &mut handles).unwrap();
    // Clean open reads capacity, both headers, both controls and the catalog.
    // Fence, log, flush, commit, then cut just after publication.
    let mut sim = Simulator::reopen(sim.into_durable());
    sim.inject_at(10, Fault::PowerCut(Edge::After)).unwrap();
    let mut fs = FileSystem::reopen(&mut sim, pool.storage(), &mut handles).unwrap();
    assert!(fs.create(ROOT, b"pending", ReadWrite).is_err());
    let mut sim = Simulator::reopen(sim.into_durable());
    let result = FileSystem::reopen_if(
        &mut sim,
        pool.storage(),
        &mut handles,
        |layout, snapshot| {
            assert_eq!(snapshot.inode_count(), 2);
            layout.capacity() >= 3
        },
    );
    assert_eq!(
        result.err(),
        Some(Error::Recovery(RecoveryError::RejectedSnapshot))
    );
    assert!(
        sim.trace()
            .iter()
            .all(|op| matches!(op, Capacity | Read(_)))
    );
    let fs = FileSystem::reopen(&mut sim, pool.storage(), &mut handles).unwrap();
    assert!(fs.lookup(ROOT, b"pending").is_ok());
}

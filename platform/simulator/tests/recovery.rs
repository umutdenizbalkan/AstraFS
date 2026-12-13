// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! An independently encoded CORE5 catalog. Corruption cases are submitted
//! through the raw block journal, so even a bad catalog has a valid log CRC.

use astrafs_core::{
    AllocError, BLOCK_SIZE, Block, CatalogError as Bad, DirEntry, Extent, FileExtent, InodeId,
    InodeSlot, Mapping, Metadata, MetadataError, RecoveryError, RecoveryStorage, TreeError,
    TreePage,
    journal::{BlockKind, Journal, JournalError, JournalState, Phase},
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};

type Error = RecoveryError<SimError>;
const ROOT: InodeId = InodeId::ROOT;
const B: u64 = BLOCK_SIZE as u64;
const DIR: usize = 288;
const MAP: usize = 360;
const FREE: usize = 480;
const ZERO: Block = [0; BLOCK_SIZE];

#[derive(Default)]
struct Pool {
    pages: [TreePage<u64, 4>; 8],
    slots: [InodeSlot; 12],
    names: [Option<DirEntry>; 16],
    runs: [Option<FileExtent>; 8],
    free: [Option<Extent>; 8],
}

impl Pool {
    fn storage(&mut self) -> RecoveryStorage<'_, 4> {
        RecoveryStorage {
            pages: &mut self.pages,
            inodes: &mut self.slots,
            entries: &mut self.names,
            mappings: &mut self.runs,
            free: &mut self.free,
        }
    }
}

fn seal(b: &mut Block) {
    let mut crc = !0u32;
    for &byte in &b[..4092] {
        crc ^= u32::from(byte.reverse_bits()) << 24;
        for _ in 0..8 {
            crc = (crc << 1) ^ ((crc >> 31) * 0x1edc_6f41);
        }
    }
    b[4092..].copy_from_slice(&(!crc).reverse_bits().to_le_bytes());
}

fn put(b: &mut Block, pos: usize, fields: &[u64]) {
    for (chunk, n) in b[pos..].as_chunks_mut::<8>().0.iter_mut().zip(fields) {
        chunk.copy_from_slice(&n.to_le_bytes());
    }
}

fn catalog() -> Block {
    let mut b = ZERO;
    b[..8].copy_from_slice(b"AFSCAT01");
    b[8] = 1;
    b[16..32].fill(0xab);
    put(&mut b, 32, &[10, 11, 4, 4, 3, 3, 10, 24]);
    put(&mut b, 96, &[1, 2, 0, 1, 0, 0]);
    put(&mut b, 144, &[2, 2, 1, 1, 0, 0]);
    put(&mut b, 192, &[4, 1, 0, 2, 3 * B, 2]);
    put(&mut b, 240, &[6, 1, 0, 1, B, 1]);
    for (i, (parent, target, byte)) in [(1, 2, b'a'), (1, 4, b'b'), (1, 6, b'c'), (2, 4, 0xfe)]
        .into_iter()
        .enumerate()
    {
        let pos = DIR + 18 * i;
        put(&mut b, pos, &[parent, target]);
        b[pos + 16..pos + 18].copy_from_slice(&[1, byte]);
    }
    put(
        &mut b,
        MAP,
        &[4, 0, 7, 10, 1, 4, 2 * B, 3 * B, 12, 1, 6, 0, B, 15, 1],
    );
    put(&mut b, FREE, &[11, 1, 13, 2, 16, 8]);
    seal(&mut b);
    b
}

fn fixture(catalog: &Block, pending: bool) -> Image {
    let mut sim = Simulator::new(24).unwrap();
    // The commit flush follows eight format operations, four payload
    // writes, their flush and a descriptor write.
    if pending {
        sim.inject_at(14, Fault::PowerCut(Edge::After)).unwrap()
    }
    let mut scratch = ZERO;
    let mut journal = Journal::format(&mut sim, [0xab; 16], 4, 2, &mut scratch).unwrap();
    let mut slots = [None; 4];
    let mut tx = journal.begin(&mut slots).unwrap();
    tx.stage(BlockKind::Data, 10, &[0x11; BLOCK_SIZE]).unwrap();
    tx.stage(BlockKind::Metadata, 8, catalog).unwrap();
    tx.stage(BlockKind::Data, 12, &[0x22; BLOCK_SIZE]).unwrap();
    tx.stage(BlockKind::Data, 15, &[0x33; BLOCK_SIZE]).unwrap();
    let outcome = tx.commit(&mut scratch);
    if pending {
        assert_eq!(
            outcome,
            Err(JournalError::Io {
                phase: Phase::Publish,
                source: SimError::PowerLoss
            })
        );
    } else {
        assert_eq!(outcome, Ok(1));
    }
    sim.into_durable()
}

fn read_only(sim: &Simulator) {
    assert!(
        sim.trace()
            .iter()
            .all(|op| matches!(op, Operation::Capacity | Operation::Read(_)))
    );
}

fn reject(bytes: Block, reason: Bad) {
    for pending in [false, true] {
        let mut sim = Simulator::reopen(fixture(&bytes, pending));
        let mut scratch = ZERO;
        let mut journal = Journal::open(&mut sim, &mut scratch).unwrap();
        let before = journal.state();
        let mut pool = Pool::default();
        assert_eq!(
            journal
                .recover(&mut scratch, &mut [ZERO; 4], pool.storage())
                .err(),
            Some(Error::Catalog(reason)),
            "pending {pending}"
        );
        assert_eq!(journal.state(), before);
        read_only(&sim);
    }
}

#[test]
fn recovered_namespace_can_be_edited_committed_and_opened_again() {
    for pending in [false, true] {
        let mut sim = Simulator::reopen(fixture(&catalog(), pending));
        let mut scratch = ZERO;
        let mut journal = Journal::open(&mut sim, &mut scratch).unwrap();
        let mut pool = Pool::default();
        let mut fs = journal
            .recover(&mut scratch, &mut [ZERO; 4], pool.storage())
            .unwrap();
        let dir = fs.lookup(ROOT, b"a").unwrap();
        let file = fs.lookup(dir, &[0xfe]).unwrap();
        assert_eq!(file.get(), 4);
        assert_eq!(fs.lookup(ROOT, b"b"), Ok(file));
        assert_eq!(fs.inode(file).unwrap().links, 2);
        assert_eq!(
            fs.map_offset(file, 6),
            Ok(Mapping::Data {
                device_offset: 10 * B + 6,
                bytes: 1
            })
        );
        assert_eq!(
            fs.map_offset(file, 7),
            Ok(Mapping::Hole { bytes: 2 * B - 7 })
        );
        assert_eq!(
            fs.map_offset(file, 2 * B),
            Ok(Mapping::Data {
                device_offset: 12 * B,
                bytes: B
            })
        );
        assert!(
            fs.free_space()
                .free_extents()
                .map(|e| e.start()..e.end())
                .eq([11..12, 13..15, 16..24])
        );
        for (home, byte) in [(10, 0x11), (12, 0x22), (15, 0x33)] {
            journal.read_home(home, &mut scratch).unwrap();
            assert_eq!(scratch, [byte; BLOCK_SIZE]);
        }
        fs.unlink(ROOT, b"b", &mut []).unwrap();
        fs.move_entry(dir, &[0xfe], ROOT, b"moved").unwrap();
        fs.unlink(ROOT, b"a", &mut []).unwrap();
        let fresh = fs.create_file(ROOT, b"fresh").unwrap();
        assert_eq!(fresh.get(), 10);
        assert_eq!(fs.inode(dir), Err(MetadataError::InodeNotFound));
        let plan = fs.prepare_allocation(fresh, 0, 1, 1).unwrap();
        assert_eq!(plan.extent().start(), 11);
        plan.publish().unwrap();
        let mut out = ZERO;
        let mut slots = [None; 2];
        let mut tx = journal.begin(&mut slots).unwrap();
        tx.stage_catalog(&fs, &mut out).unwrap();
        tx.stage(BlockKind::Data, 11, &[0x44; BLOCK_SIZE]).unwrap();
        assert_eq!(tx.commit(&mut scratch), Ok(2));

        let mut sim = Simulator::reopen(sim.into_durable());
        let mut j = Journal::open(&mut sim, &mut scratch).unwrap();
        // Reuse the dirty buffers, now containing fewer active entries.
        let mut again = j.recover(&mut scratch, &mut [], pool.storage()).unwrap();
        assert_eq!(again.inode_count(), 4);
        assert_eq!(again.lookup(ROOT, b"fresh"), Ok(fresh));
        assert_eq!(again.lookup(ROOT, b"moved"), Ok(file));
        assert_eq!(again.inode(file).unwrap().links, 1);
        assert_eq!(again.inode(dir), Err(MetadataError::InodeNotFound));
        assert_eq!(again.create_file(ROOT, b"next").unwrap().get(), 11);
        again.unlink(ROOT, b"moved", &mut [None; 8]).unwrap();
        assert_eq!(again.free_space().free_blocks(), 12);
        read_only(&sim);
    }
}

#[test]
fn catalog_integrity_identity_counts_and_padding() {
    reject(ZERO, Bad::Missing);
    let mut b = catalog();
    b[123] ^= 1;
    reject(b, Bad::BadChecksum);
    for (pos, n, reason) in [
        (0, 0, Bad::UnsupportedFormat),
        (8, 0, Bad::WrongSequence),
        (8, 2, Bad::WrongSequence),
        (16, 0, Bad::WrongVolume),
        (32, 6, Bad::NextId),
        (48, 0, Bad::Inode),
        (48, u64::MAX, Bad::Length),
        (56, u64::MAX, Bad::Length),
        (64, u64::MAX, Bad::Length),
        (72, u64::MAX, Bad::Length),
        (80, 9, Bad::WrongGeometry),
        (88, 23, Bad::WrongGeometry),
        (528, 1, Bad::NonzeroPadding),
    ] {
        let mut b = catalog();
        put(&mut b, pos, &[n]);
        seal(&mut b);
        reject(b, reason);
    }
}

#[test]
fn checksummed_bad_inodes_names_and_references_are_refused() {
    for (pos, n, reason) in [
        (96, 2, Bad::Inode),
        (104, 1, Bad::Inode),
        (112, 2, Bad::Inode),
        (120, 2, Bad::Links),
        (144, 0, Bad::Inode),
        (144, 1, Bad::Inode),
        (152, 7, Bad::Inode),
        (160, 0, Bad::Inode),
        (160, 2, Bad::Parent),
        (176, 1, Bad::Inode),
        (192, 2, Bad::Inode),
        (208, 2, Bad::Inode),
        (216, 1, Bad::Links),
        (216, u64::MAX, Bad::Links),
        (240, 3, Bad::Inode),
        (DIR, 0, Bad::Reference),
        (DIR + 8, 1, Bad::Parent),
        (DIR + 8, 7, Bad::Reference),
        (DIR + 54, 4, Bad::Parent),
        (DIR + 54, 9, Bad::Parent),
    ] {
        let mut b = catalog();
        put(&mut b, pos, &[n]);
        seal(&mut b);
        reject(b, reason);
    }
    for (pos, byte, reason) in [
        (DIR + 16, 0, Bad::Name),
        (DIR + 17, 0, Bad::Name),
        (DIR + 17, b'/', Bad::Name),
        (DIR + 17, b'.', Bad::Name),
        (DIR + 17, b'z', Bad::NameOrder),
        (DIR + 35, b'a', Bad::NameOrder),
    ] {
        let mut b = catalog();
        b[pos] = byte;
        seal(&mut b);
        reject(b, reason);
    }
    // Disconnected self-cycle. The parent pointer, name and all link counts agree.
    let mut b = catalog();
    put(&mut b, 160, &[2]);
    put(&mut b, DIR + 8, &[4]);
    put(&mut b, DIR + 54 + 8, &[2]);
    seal(&mut b);
    reject(b, Bad::DirectoryCycle);
}

#[test]
fn checksummed_mapping_and_partition_corruption_is_refused() {
    for (pos, n, reason) in [
        (232, 1, Bad::BlockCount),
        (224, 100, Bad::Mapping),
        (MAP, 2, Bad::Mapping),
        (MAP, 3, Bad::Reference),
        (MAP + 8, 1, Bad::Mapping),
        (MAP + 16, 0, Bad::Mapping),
        (MAP + 16, B + 1, Bad::Mapping),
        (MAP + 24, 9, Bad::Mapping),
        (MAP + 24, 24, Bad::Mapping),
        (MAP + 32, 0, Bad::Mapping),
        (MAP + 32, u64::MAX, Bad::Mapping),
        (MAP + 40 + 24, 10, Bad::PhysicalOverlap),
        (MAP + 80 + 24, 12, Bad::PhysicalOverlap),
        (40, 10, Bad::FreeMap),
        (FREE, 10, Bad::PhysicalOverlap),
        (FREE, 9, Bad::FreeMap),
        (FREE + 8, 0, Bad::FreeMap),
        (FREE + 16, 11, Bad::FreeMap),
        (FREE + 16, 12, Bad::FreeMap),
        (FREE + 32, 15, Bad::FreeMap),
        (FREE + 24, 3, Bad::PhysicalOverlap),
        (FREE + 40, 9, Bad::FreeMap),
    ] {
        let mut b = catalog();
        put(&mut b, pos, &[n]);
        seal(&mut b);
        reject(b, reason);
    }
    let mut b = catalog();
    put(&mut b, 40, &[10]);
    put(&mut b, FREE + 40, &[7]);
    seal(&mut b);
    reject(b, Bad::Partition); // All counts agree but the last block is lost.
    let mut b = catalog();
    put(&mut b, MAP + 48, &[0, B]);
    seal(&mut b);
    reject(b, Bad::Mapping); // Starts inside a clipped block.
    let mut b = catalog();
    put(&mut b, 272, &[u64::MAX]);
    put(&mut b, MAP + 88, &[u64::MAX - (B - 1), u64::MAX]);
    seal(&mut b);
    reject(b, Bad::Mapping); // End of the occupied block would overflow.
}

#[test]
fn caller_storage_shortages_can_retry_the_same_pending_transaction() {
    let image = fixture(&catalog(), true);
    let mut sim = Simulator::reopen(image.clone());
    let mut scratch = ZERO;
    let mut journal = Journal::open(&mut sim, &mut scratch).unwrap();
    let mut pool = Pool::default();
    let mut images = [ZERO; 4];
    for (i, expected) in [
        MetadataError::Index(TreeError::OutOfPages),
        MetadataError::InodesFull,
        MetadataError::EntriesFull,
        MetadataError::MappingsFull,
        MetadataError::Space(AllocError::TableFull),
    ]
    .into_iter()
    .enumerate()
    {
        let mut buffers = pool.storage();
        match i {
            0 => buffers.pages = &mut [],
            1 => buffers.inodes = &mut [],
            2 => buffers.entries = &mut [],
            3 => buffers.mappings = &mut [],
            _ => buffers.free = &mut [],
        }
        assert_eq!(
            journal.recover(&mut scratch, &mut images, buffers).err(),
            Some(Error::Storage(expected))
        );
        assert_eq!(
            journal.state(),
            JournalState::Committed {
                sequence: 1,
                count: 4
            }
        );
    }
    assert_eq!(
        journal
            .recover(&mut scratch, &mut images[..3], pool.storage())
            .err(),
        Some(Error::Journal(JournalError::ScratchTooSmall {
            required: 4
        }))
    );
    let fs = journal
        .recover(&mut scratch, &mut images, pool.storage())
        .unwrap();
    assert_eq!(fs.inode_count(), 4);
    assert_eq!(
        sim.trace()
            .iter()
            .filter(|op| matches!(op, Operation::Write(_)))
            .count(),
        5
    );
    // A failed attempt alone must issue no flushes or home writes.
    let mut sim = Simulator::reopen(image);
    let mut j = Journal::open(&mut sim, &mut scratch).unwrap();
    let mut storage = pool.storage();
    storage.pages = &mut [];
    assert!(j.recover(&mut scratch, &mut images, storage).is_err());
    read_only(&sim);
}

#[test]
fn missing_or_stale_catalog_is_never_treated_as_an_empty_namespace() {
    let mut sim = Simulator::new(24).unwrap();
    let mut scratch = ZERO;
    let mut journal = Journal::format(&mut sim, [0xab; 16], 4, 2, &mut scratch).unwrap();
    let mut pool = Pool::default();
    assert_eq!(
        journal.recover(&mut scratch, &mut [], pool.storage()).err(),
        Some(Error::Catalog(Bad::Missing))
    );

    for pending in [false, true] {
        let mut sim = Simulator::reopen(fixture(&catalog(), false));
        if pending {
            // Five reads, first-use fence, payload, flush, descriptor, flush.
            sim.inject_at(9, Fault::PowerCut(Edge::After)).unwrap();
        }
        let mut j = Journal::open(&mut sim, &mut scratch).unwrap();
        let mut slots = [None];
        let mut tx = j.begin(&mut slots).unwrap();
        tx.stage(BlockKind::Data, 10, &ZERO).unwrap();
        assert_eq!(tx.commit(&mut scratch).is_err(), pending);
        let mut sim = Simulator::reopen(sim.into_durable());
        let mut j = Journal::open(&mut sim, &mut scratch).unwrap();
        let reason = if pending {
            Bad::Missing
        } else {
            Bad::WrongSequence
        };
        assert_eq!(
            j.recover(&mut scratch, &mut [ZERO], pool.storage()).err(),
            Some(Error::Catalog(reason))
        );
        read_only(&sim);
    }
}

#[test]
fn catalog_read_io_is_distinct_from_corruption_and_poisons_the_session() {
    for edge in [Edge::Before, Edge::After] {
        let mut sim = Simulator::reopen(fixture(&catalog(), false));
        sim.inject_at(5, Fault::Io(edge)).unwrap();
        let mut scratch = ZERO;
        let mut pool = Pool::default();
        let mut j = Journal::open(&mut sim, &mut scratch).unwrap();
        assert_eq!(
            j.recover(&mut scratch, &mut [], pool.storage()).err(),
            Some(Error::Journal(JournalError::Io {
                phase: Phase::Read,
                source: SimError::InjectedIo
            }))
        );
        assert_eq!(
            j.recover(&mut scratch, &mut [], pool.storage()).err(),
            Some(Error::Journal(JournalError::ReopenRequired))
        );
        read_only(&sim);
    }
}

#[test]
fn full_volume_and_exhausted_inode_sequence_remain_exhausted() {
    let mut sim = Simulator::new(8).unwrap();
    let mut scratch = ZERO;
    let mut j = Journal::format(&mut sim, [9; 16], 2, 1, &mut scratch).unwrap();
    let mut base = Pool::default();
    let mut fs = Metadata::for_empty_group(
        j.layout(),
        &mut base.pages,
        &mut base.slots,
        &mut base.names,
        &mut base.runs,
        &mut base.free,
    )
    .unwrap();
    let f = fs.create_file(ROOT, b"x").unwrap();
    fs.prepare_allocation(f, 0, 1, 1)
        .unwrap()
        .publish()
        .unwrap();
    let mut out = ZERO;
    let mut slots = [None; 2];
    let mut tx = j.begin(&mut slots).unwrap();
    tx.stage(BlockKind::Data, 7, &ZERO).unwrap();
    tx.stage_catalog(&fs, &mut out).unwrap();
    tx.commit(&mut scratch).unwrap();
    // Zero is the exhaustion sentinel, including after removal of the last issued ID.
    put(&mut out, 32, &[0]);
    seal(&mut out);
    astrafs_core::BlockDevice::write(&mut sim, 6, &out).unwrap();
    astrafs_core::BlockDevice::flush(&mut sim).unwrap();
    let mut sim = Simulator::reopen(sim.into_durable());
    let mut j = Journal::open(&mut sim, &mut scratch).unwrap();
    let mut storage = base.storage();
    storage.free = &mut [];
    let mut live = j.recover(&mut scratch, &mut [], storage).unwrap();
    assert_eq!(live.free_space().free_blocks(), 0);
    assert_eq!(
        live.create_file(ROOT, b"y"),
        Err(MetadataError::IdExhausted)
    );
    assert!(matches!(
        live.prepare_allocation(f, 1, 1, 1),
        Err(MetadataError::Space(AllocError::NoSpace))
    ));
    assert_eq!(
        live.unlink(ROOT, b"x", &mut []),
        Err(MetadataError::Space(AllocError::TableFull))
    );
    assert_eq!(live.lookup(ROOT, b"x"), Ok(f));
    read_only(&sim);
}

#[test]
fn sparse_largest_volume_reconstructs_without_a_per_block_scan() {
    let mut sim = Simulator::new(u64::MAX / B).unwrap();
    let mut scratch = ZERO;
    let mut j = Journal::format(&mut sim, [9; 16], 1, 1, &mut scratch).unwrap();
    let mut pool = Pool::default();
    let mut fs = Metadata::for_empty_group(
        j.layout(),
        &mut pool.pages,
        &mut pool.slots,
        &mut pool.names,
        &mut pool.runs,
        &mut pool.free,
    )
    .unwrap();
    for n in b'a'..=b'h' {
        fs.create_file(ROOT, &[n; 255]).unwrap();
    }
    let f = fs.lookup(ROOT, &[b'a'; 255]).unwrap();
    fs.resize(f, u64::MAX, &mut []).unwrap();
    let mut slots = [None];
    let mut out = ZERO;
    let mut tx = j.begin(&mut slots).unwrap();
    tx.stage_catalog(&fs, &mut out).unwrap();
    tx.commit(&mut scratch).unwrap();

    let mut sim = Simulator::reopen(sim.into_durable());
    let mut j = Journal::open(&mut sim, &mut scratch).unwrap();
    let mut short = pool.storage();
    short.pages = &mut short.pages[..1];
    assert_eq!(
        j.recover(&mut scratch, &mut [], short).err(),
        Some(Error::Storage(MetadataError::Index(TreeError::OutOfPages)))
    );
    let mut live = j.recover(&mut scratch, &mut [], pool.storage()).unwrap();
    assert_eq!(live.free_space().free_blocks(), u64::MAX / B - 6);
    assert_eq!(live.map_offset(f, 0), Ok(Mapping::Hole { bytes: u64::MAX }));
    assert_eq!(live.lookup(ROOT, &[b'h'; 255]).unwrap().get(), 9);
    assert_eq!(live.create_file(ROOT, b"new").unwrap().get(), 10);
    read_only(&sim);
}

#[test]
fn repeated_recovery_preserves_ids_and_never_repairs_headers_implicitly() {
    use astrafs_core::{BlockDevice, Damage, Redundancy, probe};

    let mut sim = Simulator::reopen(fixture(&catalog(), true));
    sim.write(0, &ZERO).unwrap();
    sim.flush().unwrap();
    let mut image = sim.into_durable();
    let mut scratch = ZERO;
    let mut pool = Pool::default();
    // Repeated slot reuse and a sequence transition across 255. Each
    // generation starts with only durable bytes and reused scratch.
    for n in 0..=256u64 {
        let mut sim = Simulator::reopen(image);
        assert_eq!(
            probe(&mut sim, &mut scratch).unwrap().redundancy,
            Redundancy::Degraded(Damage::Blank)
        );
        let mut j = Journal::open(&mut sim, &mut scratch).unwrap();
        let mut draft = j
            .recover(&mut scratch, &mut [ZERO; 4], pool.storage())
            .unwrap();
        assert_eq!(j.state(), JournalState::Clean { sequence: n + 1 });
        if n > 0 {
            let last = draft.lookup(ROOT, b"rolling").unwrap();
            assert_eq!(last.get(), 9 + n);
            assert_eq!(
                draft.map_offset(last, 0),
                Ok(Mapping::Data {
                    device_offset: 11 * B,
                    bytes: n
                })
            );
            assert_eq!(
                draft.map_offset(last, n),
                Ok(Mapping::Hole { bytes: B - n })
            );
            j.read_home(11, &mut scratch).unwrap();
            assert_eq!(scratch, [(n - 1) as u8; BLOCK_SIZE]);
            draft.unlink(ROOT, b"rolling", &mut []).unwrap();
            assert_eq!(draft.inode(last), Err(MetadataError::InodeNotFound));
        }
        let file = draft.create_file(ROOT, b"rolling").unwrap();
        assert_eq!(file.get(), 10 + n);
        let plan = draft.prepare_allocation(file, 0, 1, 1).unwrap();
        assert_eq!(plan.extent().start(), 11);
        let data = [n as u8; BLOCK_SIZE];
        plan.publish().unwrap();
        draft.resize(file, n + 1, &mut []).unwrap();
        draft.resize(file, B, &mut []).unwrap();
        let mut catalog = ZERO;
        let mut slots = [None; 2];
        let mut tx = j.begin(&mut slots).unwrap();
        tx.stage_catalog(&draft, &mut catalog).unwrap();
        tx.stage(BlockKind::Data, 11, &data).unwrap();
        assert_eq!(tx.commit(&mut scratch), Ok(n + 2));
        assert!(
            !sim.trace()
                .iter()
                .any(|op| matches!(op, Operation::Write(0 | 1)))
        );
        image = sim.into_durable();
    }
}

#[test]
fn variable_length_name_cannot_consume_the_crc_or_run_off_the_block() {
    let mut b = catalog();
    put(&mut b, 56, &[15, 0, 0]);
    for i in 0..14 {
        let base = DIR + i * 272;
        put(&mut b, base, &[1, 4]);
        b[base + 16] = 255;
        b[base + 17..base + 272].fill(b'a' + i as u8);
    }
    // The fourteenth name ends beyond byte 4091. The decoder must
    // report a truncated field before accepting any CRC bytes as a name.
    seal(&mut b);
    reject(b, Bad::Length);
}

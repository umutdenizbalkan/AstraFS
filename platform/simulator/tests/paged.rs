// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Filesystem-level contracts for the version 2 and 3 controls and catalog.
#[path = "paged/groups.rs"]
mod groups;
#[path = "paged/incremental.rs"]
mod incremental;
#[cfg(feature = "commit-experiments")]
#[path = "paged/perf2.rs"]
mod perf2;

use Operation::{Capacity, Flush, Read, Write};
use astrafs_core::{
    BLOCK_SIZE as B, Block, BlockDevice, CatalogError, DirEntry, Extent, FileExtent, InodeId,
    InodeSlot, ReadBlocks, RecoveryError, RecoveryLimits, RecoveryResource, RecoveryStorage,
    TreePage,
    fs::{Access::ReadWrite, FileError, FileStorage, FileSystem, HandleTable},
    journal::{self, CatalogFormat, Journal, JournalError, JournalState},
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};

const W: usize = 8;
const ROOT: InodeId = InodeId::ROOT;
const ID: [u8; 16] = [0x85; 16];
const ZERO: Block = [0; B];
const DATA: Block = [0xa7; B];
const HOME: u64 = 12;
const FIRST: u64 = 17;
const CRC: usize = 4092;
const BODY: usize = 4028;
type Error = FileError<SimError>;
type Fs<'a, 'd> = FileSystem<'d, 'a, Simulator, W>;

struct Bank {
    pages: Vec<TreePage>,
    inodes: Vec<InodeSlot>,
    names: Vec<Option<DirEntry>>,
    runs: Vec<Option<FileExtent>>,
    free: Vec<Option<Extent>>,
}

impl Bank {
    fn new() -> Self {
        Self {
            pages: vec![TreePage::default(); 4],
            inodes: vec![InodeSlot::default(); 336],
            names: vec![None; 900],
            runs: vec![None; 410],
            free: vec![None; 411],
        }
    }

    fn storage(&mut self) -> RecoveryStorage<'_> {
        RecoveryStorage {
            pages: &mut self.pages,
            inodes: &mut self.inodes,
            entries: &mut self.names,
            mappings: &mut self.runs,
            free: &mut self.free,
        }
    }
}

struct Pool {
    banks: [Bank; 2],
    images: Vec<Block>,
    scratch: Block,
    reclaim: Vec<Option<Extent>>,
}

impl Pool {
    fn new() -> Self {
        Self {
            banks: [Bank::new(), Bank::new()],
            images: vec![[0xde; B]; W],
            scratch: ZERO,
            reclaim: vec![None; 822],
        }
    }

    fn storage<const S: usize>(&mut self) -> FileStorage<'_, S> {
        let [a, b] = &mut self.banks;
        FileStorage {
            banks: [a.storage(), b.storage()],
            scratch: &mut self.scratch,
            images: (&mut self.images[..S]).try_into().unwrap(),
            reclaim: &mut self.reclaim,
        }
    }
}

fn block(sim: &mut Simulator, n: u64) -> Block {
    let mut b = ZERO;
    sim.read(n, &mut b).unwrap();
    b
}

fn number(b: &Block, at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn put(b: &mut Block, at: usize, words: &[u64]) {
    for (chunk, word) in b[at..].as_chunks_mut::<8>().0.iter_mut().zip(words) {
        *chunk = word.to_le_bytes();
    }
}

fn seal(b: &mut Block, end: usize) -> [u8; 4] {
    let mut value = !0u32;
    for &byte in &b[..end] {
        value ^= u32::from(byte);
        for _ in 0..8 {
            value = (value >> 1) ^ ((value & 1) * 0x82f6_3b78);
        }
    }
    let crc = (!value).to_le_bytes();
    b[end..end + 4].copy_from_slice(&crc);
    crc
}

fn reads_only(sim: &Simulator) {
    assert!(
        sim.trace()
            .iter()
            .all(|op| matches!(op, Capacity | Read(_)))
    );
}

#[test]
fn empty_root_and_page_match_independently_encoded_bytes() {
    let mut sim = Simulator::new(64).unwrap();
    let mut pool = Pool::new();
    let mut handles = HandleTable::<1>::default();
    let fs = Fs::format_paged(&mut sim, ID, pool.storage(), &mut handles).unwrap();
    assert_eq!(fs.layout().catalog_format(), CatalogFormat::Paged);
    assert_eq!(fs.layout().metadata_range(), HOME..FIRST);
    assert_eq!(fs.layout().data_capacity(), 3);
    let mut page = ZERO;
    page[..8].copy_from_slice(b"AFSPAGE2");
    page[8] = 1;
    page[16..32].copy_from_slice(&ID);
    put(&mut page, 32, &[12, 0, 64, 1, 1, 2, 0, 1, 0, 0, 17, 47]);
    let leaf = seal(&mut page, CRC);
    let mut root = ZERO;
    root[..8].copy_from_slice(b"AFSROOT2");
    root[8] = 1;
    root[16..32].copy_from_slice(&ID);
    put(
        &mut root,
        32,
        &[2, 47, 1, 0, 0, 1, 17, 64, 12, 1, 64, 1, 13],
    );
    root[136..140].copy_from_slice(&leaf);
    let digest = seal(&mut root, CRC);
    assert_eq!(block(&mut sim, 12), root);
    assert_eq!(block(&mut sim, 13), page);
    let cp = block(&mut sim, 2);
    let commit = block(&mut sim, 3);
    assert_eq!(&cp[8..10], &[2, 0]);
    assert_eq!(&commit[8..10], &[2, 0]);
    assert_eq!(cp[64..68], digest);
    assert_eq!(commit[72..76], leaf);
    assert_eq!(commit[88..92], digest);
    assert_eq!(block(&mut sim, 4), page);
    assert_eq!(block(&mut sim, 5), root);
}

#[test]
fn invalid_reservations_preserve_freshness_and_raw_paths_cannot_bypass_validation() {
    let mut pool = Pool::new();
    let mut handles = HandleTable::<1>::default();
    let mut sim = Simulator::new(17).unwrap();
    assert_eq!(
        Fs::format_paged(&mut sim, ID, pool.storage(), &mut handles).err(),
        Some(Error::Journal(JournalError::InvalidLayout))
    );
    assert_eq!(
        FileSystem::format_paged(&mut sim, ID, pool.storage::<5>(), &mut handles).err(),
        Some(Error::Journal(JournalError::InvalidLayout))
    );
    reads_only(&sim);
    Fs::format(&mut sim, ID, pool.storage(), &mut handles).unwrap();
    let mut sim = Simulator::reopen(sim.into_durable());
    let fs = Fs::reopen(&mut sim, pool.storage(), &mut handles).unwrap();
    assert_eq!(fs.layout().catalog_format(), CatalogFormat::Compact);
    assert_eq!(fs.layout().data_capacity(), 7);
    reads_only(&sim);
    let mut sim = Simulator::new(18).unwrap();
    Fs::format_paged(&mut sim, ID, pool.storage(), &mut handles).unwrap();
    let mut sim = Simulator::reopen(sim.into_durable());
    let mut j = Journal::open(&mut sim, &mut pool.scratch).unwrap();
    assert_eq!(
        j.begin(&mut [None; W]).err(),
        Some(JournalError::FilesystemRequired)
    );
    assert_eq!(
        j.replay(&mut pool.scratch, &mut pool.images),
        Err(JournalError::FilesystemRequired)
    );
    assert_eq!(
        FileSystem::reopen(&mut sim, pool.storage::<4>(), &mut handles).err(),
        Some(Error::InvalidBuffers)
    );
    reads_only(&sim);
}

// 59 inodes, 58 three-byte names and one free run use 4008 bytes.
// The first data write splits a 40-byte mapping across pages.
fn seed() -> Image {
    let mut sim = Simulator::new(64).unwrap();
    let mut pool = Pool::new();
    let mut handles = HandleTable::<1>::default();
    let mut fs = Fs::format_paged(&mut sim, ID, pool.storage(), &mut handles).unwrap();
    for i in 0..58 {
        let f = fs
            .create(ROOT, format!("{i:03}").as_bytes(), ReadWrite)
            .unwrap();
        fs.close(f).unwrap();
    }
    assert_eq!(number(&block(&mut sim, HOME), 112), 4008);
    sim.into_durable()
}

const WRITE: [Operation; 22] = [
    Capacity,
    Read(0),
    Read(1),
    Read(2),
    Read(3),
    Read(12),
    Read(13),
    Flush,
    Write(4),
    Write(5),
    Write(6),
    Write(7),
    Flush,
    Write(3),
    Flush,
    Write(17),
    Write(13),
    Write(14),
    Write(12),
    Flush,
    Write(2),
    Flush,
];
const REPLAY: [Operation; 18] = [
    Capacity,
    Read(0),
    Read(1),
    Read(2),
    Read(3),
    Read(3),
    Read(4),
    Read(5),
    Read(6),
    Read(7),
    Flush,
    Write(17),
    Write(13),
    Write(14),
    Write(12),
    Flush,
    Write(2),
    Flush,
];

fn update(sim: &mut Simulator, pool: &mut Pool) -> Result<usize, Error> {
    let mut handles = HandleTable::<1>::default();
    let mut fs = Fs::reopen(sim, pool.storage(), &mut handles)?;
    let f = fs.open(ROOT, b"000", ReadWrite)?;
    fs.write(f, &DATA)
}

fn changed(pending: bool) -> Image {
    let mut sim = Simulator::reopen(seed());
    if pending {
        sim.inject_at(14, Fault::PowerCut(Edge::After)).unwrap();
    }
    assert_eq!(update(&mut sim, &mut Pool::new()).is_err(), pending);
    assert_eq!(sim.trace(), if pending { &WRITE[..15] } else { &WRITE[..] });
    sim.into_durable()
}

// Run diagnosis against the exact same crash image, before any recovery.
// Include the entire operation trace so a flush cannot hide behind equal bytes.
fn diagnose(
    image: &Image,
    pool: &mut Pool,
    probe: &Simulator,
) -> Result<journal::CheckReport, RecoveryError<SimError>> {
    let mut sim = Simulator::reopen(image.clone());
    let result = journal::fsck(
        &mut sim,
        &mut pool.scratch,
        &mut pool.images,
        pool.banks[0].storage(),
    );
    reads_only(&sim);
    assert_eq!(sim.trace(), probe.trace());
    assert_eq!(sim.into_durable(), *image);
    result.map_err(|err| err.source)
}

fn verify(mut image: Image, new: bool, pool: &mut Pool) {
    let sequence = if new { 60 } else { 59 };
    let mut handles = HandleTable::<1>::default();
    let mut sim = Simulator::reopen(image.clone());
    let info = journal::inspect(
        &mut sim,
        &mut pool.scratch,
        &mut pool.images,
        pool.banks[0].storage(),
    )
    .unwrap();
    reads_only(&sim);
    let check = diagnose(&image, pool, &sim).unwrap();
    assert_eq!(check.inspection, info);
    assert_eq!(check.accounting.files, 58);
    assert_eq!(check.accounting.allocated_blocks, u64::from(new));
    assert_eq!(info.inodes, 59);
    assert_eq!(info.free_blocks, 47 - u64::from(new));
    image = sim.into_durable();
    for attempt in 0..2 {
        let mut sim = Simulator::reopen(image);
        let mut fs = Fs::reopen(&mut sim, pool.storage(), &mut handles).unwrap();
        assert_eq!(fs.state(), JournalState::Clean { sequence });
        let file = fs.open(ROOT, b"000", ReadWrite).unwrap();
        let mut actual = ZERO;
        let n = fs.read(file, &mut actual).unwrap();
        assert_eq!(n, if new { B } else { 0 });
        if new {
            assert_eq!(actual, DATA);
        }
        if attempt == 1 {
            reads_only(&sim);
        }
        image = sim.into_durable();
    }
}

#[test]
fn every_commit_and_replay_edge_keeps_one_complete_generation() {
    let old = seed();
    let pending = changed(true);
    let mut pool = Pool::new();
    let mut handles = HandleTable::<1>::default();
    for (replay, trace, base) in [(false, &WRITE[..], old), (true, &REPLAY[..], pending)] {
        for (at, op) in trace.iter().enumerate() {
            let mut faults = vec![
                Fault::PowerCut(Edge::Before),
                Fault::PowerCut(Edge::After),
                Fault::Io(Edge::Before),
                Fault::Io(Edge::After),
            ];
            if matches!(op, Write(_)) {
                faults.extend([0, 1, 64, 128, 511, 2048, 4091, 4095, B].map(Fault::Tear));
            }
            for fault in faults {
                let mut sim = Simulator::reopen(base.clone());
                sim.inject_at(at, fault).unwrap();
                if replay {
                    assert!(Fs::reopen(&mut sim, pool.storage(), &mut handles).is_err());
                } else {
                    assert!(update(&mut sim, &mut pool).is_err());
                }
                // Probe attempts the sibling header after a read error.
                // A powered-off simulator records no further operations.
                let last = if at == 1 && matches!(fault, Fault::Io(_)) {
                    2
                } else {
                    at
                };
                assert_eq!(sim.trace(), &trace[..=last], "{at} {fault:?}");
                let new = replay
                    || at > 14
                    || (at == 14
                        && matches!(fault, Fault::PowerCut(Edge::After) | Fault::Io(Edge::After)))
                    || (at == 13 && fault == Fault::Tear(B));
                verify(sim.into_durable(), new, &mut pool);
            }
        }
    }
}

#[test]
fn interrupted_flushes_allow_mixed_homes_but_never_a_mixed_namespace() {
    let base = seed();
    let mut pool = Pool::new();
    for (at, masks, new) in [
        (12, vec![(4, 0x55), (5, 0xff), (6, 1), (7, 0x80)], false),
        (14, vec![(3, 0xff)], true),
        (
            19,
            vec![(17, 0x55), (13, 0x80), (14, 0x01), (12, 0xff)],
            true,
        ),
        (21, vec![(2, 0x01)], true),
    ] {
        let mut sim = Simulator::reopen(base.clone());
        sim.inject_flush_cut_at(at, &masks).unwrap();
        assert!(update(&mut sim, &mut pool).is_err());
        verify(sim.into_durable(), new, &mut pool);
    }
}

fn rejected(image: Image) -> RecoveryError<SimError> {
    let mut pool = Pool::new();
    let mut probe = Simulator::reopen(image.clone());
    let expected = journal::inspect(
        &mut probe,
        &mut pool.scratch,
        &mut pool.images,
        pool.banks[0].storage(),
    )
    .unwrap_err();
    reads_only(&probe);
    assert!(probe.trace().len() <= 10);
    assert_eq!(diagnose(&image, &mut pool, &probe), Err(expected));
    let mut sim = Simulator::reopen(image.clone());
    let mut handles = HandleTable::<1>::default();
    let err = Fs::reopen(&mut sim, pool.storage(), &mut handles)
        .err()
        .unwrap();
    match err {
        Error::Journal(e) => assert_eq!(expected, RecoveryError::Journal(e)),
        Error::Recovery(e) => assert_eq!(expected, e),
        other => panic!("{other:?}"),
    }
    assert_eq!(sim.trace(), probe.trace());
    assert_eq!(sim.into_durable(), image);
    expected
}

// Independently reseal the entire chain to distinguish semantic checks
// from CRC failure. The fixture's descriptor contains data, p0, p1, root.
fn reseal(base: &Image, pending: bool, edit: impl FnOnce(&mut Block, &mut Block)) -> Image {
    let mut sim = Simulator::reopen(base.clone());
    let (home, last) = if pending { (7, 6) } else { (12, 14) };
    let mut root = block(&mut sim, home);
    let mut page = block(&mut sim, last);
    edit(&mut root, &mut page);
    let leaf = seal(&mut page, CRC);
    root[152..156].copy_from_slice(&leaf);
    let digest = seal(&mut root, CRC);
    let mut desc = block(&mut sim, 3);
    desc[104..108].copy_from_slice(&leaf);
    desc[120..124].copy_from_slice(&digest);
    seal(&mut desc, 4091);
    if !pending {
        let mut cp = block(&mut sim, 2);
        cp[64..68].copy_from_slice(&digest);
        seal(&mut cp, 4091);
        sim.write(2, &cp).unwrap();
    }
    sim.write(3, &desc).unwrap();
    sim.write(home, &root).unwrap();
    sim.write(last, &page).unwrap();
    sim.flush().unwrap();
    sim.into_durable()
}

#[test]
fn invalid_pages_counts_and_cross_page_mappings_fail_before_any_installation() {
    use CatalogError::*;
    for pending in [false, true] {
        let base = changed(pending);
        for (at, value, bad) in [
            (8, 59, WrongSequence),
            (16, 0, WrongVolume),
            (48, u64::MAX, Length),
            (96, 13, WrongGeometry),
            (104, 0, Length),
            (104, u64::MAX, Length),
            (112, u64::MAX, Length),
            (112, 4028, Length),
            (120, 99, WrongVolume),
            (128, 17, PageReference),
            (144, 13, PageReference),
            (160, 1, NonzeroPadding),
        ] {
            let image = reseal(&base, pending, |r, _| put(r, at, &[value]));
            assert_eq!(rejected(image), RecoveryError::Catalog(bad), "root {at}");
        }
        for (at, value, bad) in [
            (0, 0, PageReference),
            (8, 59, PageReference),
            (16, 0, PageReference),
            (32, 11, PageReference),
            (40, 0, PageReference),
            (48, 21, PageReference),
            (56, 2, PageReference),
            (64, 1, Mapping),
            (68, 17, PhysicalOverlap),
            (84, 1, NonzeroPadding),
        ] {
            let image = reseal(&base, pending, |_, p| put(p, at, &[value]));
            assert_eq!(rejected(image), RecoveryError::Catalog(bad), "page {at}");
        }
        let mut sim = Simulator::reopen(base.clone());
        let page = if pending { 6 } else { 14 };
        let mut damaged = block(&mut sim, page);
        damaged[CRC] ^= 1;
        sim.write(page, &damaged).unwrap();
        sim.flush().unwrap();
        assert_eq!(
            rejected(sim.into_durable()),
            RecoveryError::Catalog(BadChecksum)
        );
    }
}

#[test]
fn valid_but_unrelated_pages_and_roots_cannot_substitute_for_the_selected_snapshot() {
    for pending in [true, false] {
        let base = changed(pending);
        // An alternate, internally consistent page changes only the sparse
        // file's name. Its CRC alone cannot authorize substitution.
        let (home, first) = if pending { (7, 5) } else { (12, 13) };
        let mut sim = Simulator::reopen(base.clone());
        let mut page = block(&mut sim, first);
        page[64 + 59 * 48 + 17 + 2] = b'!';
        let leaf = seal(&mut page, CRC);
        sim.write(first, &page).unwrap();
        sim.flush().unwrap();
        let image = sim.into_durable();
        rejected(image.clone());
        let mut sim = Simulator::reopen(image);
        let mut root = block(&mut sim, home);
        root[136..140].copy_from_slice(&leaf);
        seal(&mut root, CRC);
        sim.write(home, &root).unwrap();
        sim.flush().unwrap();
        rejected(sim.into_durable());
    }
}

#[test]
fn pending_set_must_match_root_exactly_and_never_fall_back_to_home() {
    let base = changed(true);
    for (at, value) in [(80, 14), (96, 15), (112, 16), (8, 1)] {
        let mut sim = Simulator::reopen(base.clone());
        let mut desc = block(&mut sim, 3);
        desc[at] = value;
        seal(&mut desc, 4091);
        sim.write(3, &desc).unwrap();
        sim.flush().unwrap();
        rejected(sim.into_durable());
    }
    // Descriptor still has two pages. Reseal a canonical one-page root.
    let mut sim = Simulator::reopen(base.clone());
    let mut root = block(&mut sim, 7);
    put(&mut root, 104, &[1, BODY as u64]);
    root[144..160].fill(0);
    let checksum = seal(&mut root, CRC);
    let mut desc = block(&mut sim, 3);
    desc[120..124].copy_from_slice(&checksum);
    seal(&mut desc, 4091);
    sim.write(7, &root).unwrap();
    sim.write(3, &desc).unwrap();
    sim.flush().unwrap();
    assert_eq!(
        rejected(sim.into_durable()),
        RecoveryError::Catalog(CatalogError::PageReference)
    );

    let mut sim = Simulator::reopen(base);
    for n in 12..=14 {
        sim.write(n, &ZERO).unwrap();
    }
    sim.flush().unwrap();
    verify(sim.into_durable(), true, &mut Pool::new());
}

#[test]
fn page_buffers_work_budgets_and_platform_refusal_precede_replay() {
    let mut pool = Pool::new();
    let mut handles = HandleTable::<1>::default();
    for pending in [true, false] {
        let image = changed(pending);
        let required = if pending { 4 } else { 2 };
        let mut sim = Simulator::reopen(image.clone());
        let mut j = Journal::open(&mut sim, &mut pool.scratch).unwrap();
        assert_eq!(
            j.recover(
                &mut pool.scratch,
                &mut pool.images[..required - 1],
                pool.banks[0].storage()
            )
            .err(),
            Some(RecoveryError::Journal(JournalError::ScratchTooSmall {
                required
            }))
        );
        reads_only(&sim);
        assert_eq!(sim.trace().len(), if pending { 5 } else { 6 });
        let mut sim = Simulator::reopen(image.clone());
        let limits = RecoveryLimits {
            name_bytes: 173,
            ..RecoveryLimits::default()
        };
        assert_eq!(
            Fs::reopen_with_policy(&mut sim, pool.storage(), &mut handles, limits, |_, _| true)
                .err(),
            Some(Error::Recovery(RecoveryError::LimitExceeded {
                resource: RecoveryResource::NameBytes,
                limit: 173,
                observed: 174
            }))
        );
        assert_eq!(
            Fs::reopen_if(&mut sim, pool.storage(), &mut handles, |_, _| false).err(),
            Some(Error::Recovery(RecoveryError::RejectedSnapshot))
        );
        reads_only(&sim);
        assert_eq!(sim.into_durable(), image);
        verify(image, true, &mut pool);
    }
}

#[test]
fn full_four_page_catalog_rejects_growth_then_shrinks_ignores_and_reuses_stale_pages() {
    let mut pool = Pool::new();
    let mut handles = HandleTable::<1>::default();
    let mut sim = Simulator::new(64).unwrap();
    let mut fs = Fs::format_paged(&mut sim, ID, pool.storage(), &mut handles).unwrap();
    let f = fs.create(ROOT, b"x", ReadWrite).unwrap();
    let id = fs.stat(f).unwrap().id;
    // 96 bytes of inodes, 18 for x, 16 for the free run, 58 full
    // names and a 189-byte final name exactly fill all four bodies.
    for i in 1..=58 {
        fs.link(ROOT, &[i + 64; 255], id).unwrap();
    }
    let tail = 4 * BODY - (96 + 18 + 16 + 58 * 272) - 17;
    let final_name = vec![0xfd; tail];
    fs.link(ROOT, &final_name, id).unwrap();
    let before = fs.state();
    assert_eq!(
        fs.link(ROOT, b"overflow", id),
        Err(Error::Journal(JournalError::CatalogFull))
    );
    assert_eq!(
        fs.write(f, b"x"),
        Err(Error::Journal(JournalError::CatalogFull))
    );
    assert_eq!(fs.state(), before);
    assert_eq!(fs.stat(f).unwrap().size_bytes, 0);
    assert_eq!(fs.free_blocks(), Ok(47));
    assert_eq!(fs.position(f), Ok(0));
    let mut sim = Simulator::reopen(sim.into_durable());
    let root = block(&mut sim, HOME);
    assert_eq!(number(&root, 104), 4);
    assert_eq!(number(&root, 112), (4 * BODY) as u64);
    let mut fs = Fs::reopen(&mut sim, pool.storage(), &mut handles).unwrap();
    assert_eq!(fs.inode(id).unwrap().links, 60);
    fs.unlink(ROOT, &final_name).unwrap();
    for i in 1..=58 {
        fs.unlink(ROOT, &[i + 64; 255]).unwrap();
    }
    assert_eq!(number(&block(&mut sim, HOME), 104), 1);
    for n in 14..=16 {
        sim.write(n, &[0xfd; B]).unwrap();
    }
    sim.flush().unwrap();
    let mut sim = Simulator::reopen(sim.into_durable());
    let mut fs = Fs::reopen(&mut sim, pool.storage(), &mut handles).unwrap();
    assert_eq!(fs.inode(id).unwrap().links, 1);
    for i in 1..=58 {
        fs.link(ROOT, &[i + 64; 255], id).unwrap();
    }
    let mut sim = Simulator::reopen(sim.into_durable());
    let mut fs = Fs::reopen(&mut sim, pool.storage(), &mut handles).unwrap();
    assert_eq!(fs.inode(id).unwrap().links, 59);
    let f = fs.open(ROOT, b"x", ReadWrite).unwrap();
    assert_eq!(
        fs.write(f, &[1; 3 * B + 1]),
        Err(Error::Journal(JournalError::Full))
    );
    assert_eq!(fs.write(f, &[7; 3 * B]), Ok(3 * B));
    fs.unlink(ROOT, b"x").unwrap();
    let mut sim = Simulator::reopen(sim.into_durable());
    let fs = Fs::reopen(&mut sim, pool.storage(), &mut handles).unwrap();
    assert_eq!(fs.free_blocks(), Ok(44));
    assert_eq!(fs.inode(id).unwrap().links, 58);
}

#[test]
fn paged_limits_admit_many_links_deep_paths_and_sparse_extents() {
    let mut sim = Simulator::new(256).unwrap();
    let mut pool = Pool::new();
    let mut handles = HandleTable::<1>::default();
    let mut fs = Fs::format_paged(&mut sim, ID, pool.storage(), &mut handles).unwrap();
    let mut dir = ROOT;
    for _ in 0..100 {
        dir = fs.mkdir(dir, b"d").unwrap();
    }
    let f = fs.create(dir, b"x", ReadWrite).unwrap();
    let id = fs.stat(f).unwrap().id;
    for i in 0..300 {
        fs.link(ROOT, format!("{i:03}").as_bytes(), id).unwrap();
    }
    let mut sim = Simulator::reopen(sim.into_durable());
    assert_eq!(
        Fs::reopen_with_policy(
            &mut sim,
            pool.storage(),
            &mut handles,
            RecoveryLimits::V0,
            |_, _| true
        )
        .err(),
        Some(Error::Recovery(RecoveryError::LimitExceeded {
            resource: RecoveryResource::Inodes,
            limit: 83,
            observed: 102
        }))
    );
    reads_only(&sim);
    let mut fs = Fs::reopen(&mut sim, pool.storage(), &mut handles).unwrap();
    assert_eq!(fs.inode(id).unwrap().links, 301);
    assert_eq!(fs.lookup(dir, b"x"), Ok(id));
    for i in 0..300 {
        fs.unlink(ROOT, format!("{i:03}").as_bytes()).unwrap();
    }
    let f = fs.open(dir, b"x", ReadWrite).unwrap();
    for i in 0..128u64 {
        assert_eq!(fs.write_at(f, i * 2 * B as u64, &[i as u8]), Ok(1));
    }
    let mut sim = Simulator::reopen(sim.into_durable());
    let mut fs = Fs::reopen(&mut sim, pool.storage(), &mut handles).unwrap();
    let f = fs.open(dir, b"x", ReadWrite).unwrap();
    assert_eq!(fs.stat(f).unwrap().allocated_blocks, 128);
    for i in 0..128u64 {
        let mut byte = [0];
        assert_eq!(fs.read_at(f, i * 2 * B as u64, &mut byte), Ok(1));
        assert_eq!(byte, [i as u8]);
    }
    fs.unlink(dir, b"x").unwrap();
    assert_eq!(fs.free_blocks(), Ok(256 - FIRST - 128));
    // The unlinked file stays pinned live. After a crash the committed
    // catalog returns its blocks to the file allocator, excluding metadata.
    let mut sim = Simulator::reopen(sim.into_durable());
    let fs = Fs::reopen(&mut sim, pool.storage(), &mut handles).unwrap();
    assert_eq!(fs.free_blocks(), Ok(256 - FIRST));
    assert!(fs.inode(id).is_err());
}

#[test]
fn matching_control_sequences_also_require_matching_root_checksums() {
    let mut sim = Simulator::reopen(changed(false));
    let mut cp = block(&mut sim, 2);
    cp[64] ^= 1;
    seal(&mut cp, 4091);
    sim.write(2, &cp).unwrap();
    sim.flush().unwrap();
    assert_eq!(
        rejected(sim.into_durable()),
        RecoveryError::Journal(JournalError::InvalidRecord(journal::RecordError::Conflict))
    );
}

#[test]
fn fsck_requires_every_v2_page_in_a_complete_matching_descriptor() {
    let mut sim = Simulator::reopen(changed(false));
    let mut desc = block(&mut sim, 3);
    // Omit the second of two pages while retaining a well-formed suffix
    // and the original checkpoint's root CRC.
    desc.copy_within(112..128, 96);
    desc[112..128].fill(0);
    desc[14] = 3;
    seal(&mut desc, CRC - 1);
    sim.write(3, &desc).unwrap();
    sim.flush().unwrap();
    let image = sim.into_durable();
    let mut p = Pool::new();
    let mut probe = Simulator::reopen(image.clone());
    journal::inspect(
        &mut probe,
        &mut p.scratch,
        &mut p.images,
        p.banks[0].storage(),
    )
    .unwrap();
    assert_eq!(
        diagnose(&image, &mut p, &probe),
        Err(RecoveryError::Journal(JournalError::InvalidRecord(
            journal::RecordError::Conflict
        )))
    );
}

#[test]
fn page_admission_precedes_clean_page_reads_and_pending_installation() {
    for pending in [false, true] {
        let image = changed(pending);
        let mut p = Pool::new();
        let mut sim = Simulator::reopen(image.clone());
        let limits = RecoveryLimits {
            catalog_pages: 1,
            ..RecoveryLimits::default()
        };
        let err = journal::fsck_with_limits(
            &mut sim,
            &mut p.scratch,
            &mut p.images,
            p.banks[0].storage(),
            limits,
        )
        .unwrap_err();
        assert_eq!(err.kind(), journal::CheckFailure::ResourceLimit);
        assert_eq!(
            err.source,
            RecoveryError::LimitExceeded {
                resource: RecoveryResource::CatalogPages,
                limit: 1,
                observed: 2
            }
        );
        reads_only(&sim);
        if !pending {
            assert_eq!(sim.trace().last(), Some(&Read(HOME)));
        }
        let mut retry = Simulator::reopen(image.clone());
        let mut handles = HandleTable::<1>::default();
        let failed =
            Fs::reopen_with_policy(&mut retry, p.storage(), &mut handles, limits, |_, _| {
                panic!("not admitted")
            });
        assert_eq!(failed.err(), Some(Error::Recovery(err.source)));
        assert_eq!(retry.trace(), sim.trace());
        assert_eq!(retry.into_durable(), image);
        let mut accepted = Simulator::reopen(image);
        Fs::reopen_with_policy(
            &mut accepted,
            p.storage(),
            &mut handles,
            RecoveryLimits {
                catalog_pages: 2,
                ..limits
            },
            |_, _| true,
        )
        .unwrap();
        verify(accepted.into_durable(), true, &mut p);
    }
}

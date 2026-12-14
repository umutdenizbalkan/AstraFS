// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Version 3 inherits only unchanged pages. Exercise both publication paths.
use super::*;
use astrafs_core::journal::{Inspection, RecordError};

const S: usize = W + 5;
const BIND: usize = 4064;
const MASK: usize = BIND + 24;
const OLD: Block = [0x2f; B];
type Inc<'a, 'd> = FileSystem<'d, 'a, Simulator, S>;

fn pool() -> Pool {
    let mut p = Pool::new();
    p.images.resize(S, [0xde; B]);
    p
}

fn inspect(sim: &mut Simulator, p: &mut Pool) -> Result<Inspection, RecoveryError<SimError>> {
    journal::inspect(sim, &mut p.scratch, &mut p.images, p.banks[0].storage())
}

#[test]
fn version_three_binds_both_roots_page_generations_and_the_exact_change_set() {
    let mut sim = Simulator::new(64).unwrap();
    let mut p = pool();
    let mut handles = HandleTable::<1>::default();
    let fs = Inc::format_incremental(&mut sim, ID, p.storage(), &mut handles).unwrap();
    assert_eq!(fs.layout().catalog_format(), CatalogFormat::Incremental);
    assert_eq!(fs.layout().metadata_range(), HOME..FIRST);
    assert_eq!(fs.layout().data_capacity(), 3);
    let mut page = ZERO;
    page[..8].copy_from_slice(b"AFSPAGE3");
    page[8] = 1;
    page[16..32].copy_from_slice(&ID);
    put(&mut page, 32, &[12, 0, 64, 1, 1, 2, 0, 1, 0, 0, 17, 47]);
    let leaf = seal(&mut page, CRC);
    let mut root = ZERO;
    root[..8].copy_from_slice(b"AFSROOT3");
    root[8] = 1;
    root[16..32].copy_from_slice(&ID);
    put(
        &mut root,
        32,
        &[2, 47, 1, 0, 0, 1, 17, 64, 12, 1, 64, 1, 13],
    );
    root[136..140].copy_from_slice(&leaf);
    root[144] = 1;
    let digest = seal(&mut root, CRC);
    assert_eq!(block(&mut sim, 12), root);
    assert_eq!(block(&mut sim, 13), page);
    for role in [2u8, 3] {
        let mut ctrl = ZERO;
        ctrl[0] = 0x5a;
        ctrl[1..8].copy_from_slice(b"AFSJRNL");
        ctrl[8] = 3;
        ctrl[10] = role;
        ctrl[12] = 8;
        ctrl[16..32].copy_from_slice(&ID);
        put(&mut ctrl, 32, &[64, 1, 5, 1]);
        if role == 3 {
            ctrl[14] = 2;
            ctrl[64] = 13;
            ctrl[72..76].copy_from_slice(&leaf);
            ctrl[76] = 1;
            ctrl[80] = 12;
            ctrl[88..92].copy_from_slice(&digest);
            ctrl[92] = 1;
        }
        ctrl[BIND] = 1;
        ctrl[BIND + 8..BIND + 12].copy_from_slice(&digest);
        ctrl[MASK] = 1;
        seal(&mut ctrl, CRC - 1);
        ctrl[B - 1] = 0x5a;
        assert_eq!(block(&mut sim, role.into()), ctrl);
    }
}

fn four_pages(incremental: bool) -> Image {
    let mut sim = Simulator::new(64).unwrap();
    let mut p = pool();
    let mut handles = HandleTable::<1>::default();
    fn populate<const N: usize>(mut fs: FileSystem<'_, '_, Simulator, N>) {
        let f = fs.create(ROOT, b"x", ReadWrite).unwrap();
        let id = fs.stat(f).unwrap().id;
        for i in 65..113 {
            fs.link(ROOT, &[i; 255], id).unwrap();
        }
        fs.write(f, &ZERO).unwrap();
        fs.write_at(f, 0, &OLD).unwrap();
        assert_eq!(fs.state(), JournalState::Clean { sequence: 52 });
    }
    if incremental {
        populate(Inc::format_incremental(&mut sim, ID, p.storage(), &mut handles).unwrap());
    } else {
        populate(Fs::format_paged(&mut sim, ID, p.storage(), &mut handles).unwrap());
    }
    assert_eq!(number(&block(&mut sim, HOME), 104), 4);
    sim.into_durable()
}

fn update(sim: &mut Simulator, p: &mut Pool, append: bool) -> Result<(), Error> {
    let mut handles = HandleTable::<1>::default();
    let mut fs = Inc::reopen(sim, p.storage(), &mut handles)?;
    let f = fs.open(ROOT, b"x", ReadWrite)?;
    assert_eq!(fs.write_at(f, if append { B as u64 } else { 0 }, &DATA)?, B);
    Ok(())
}

fn writes(sim: &Simulator) -> Vec<u64> {
    sim.trace()
        .iter()
        .filter_map(|op| if let Write(n) = op { Some(*n) } else { None })
        .collect()
}

#[test]
fn overwrite_skips_all_metadata_and_append_changes_only_the_first_and_last_page() {
    let mut p = pool();
    for incremental in [false, true] {
        let base = four_pages(incremental);
        let mut sim = Simulator::reopen(base.clone());
        update(&mut sim, &mut p, false).unwrap();
        assert_eq!(sim.trace().iter().filter(|op| **op == Flush).count(), 5); // includes reopen
        assert_eq!(
            sim.trace()
                .iter()
                .filter(|op| matches!(op, Read(_)))
                .count(),
            9
        );
        if !incremental {
            assert_eq!(
                writes(&sim),
                [4, 5, 6, 7, 8, 9, 3, 17, 13, 14, 15, 16, 12, 2]
            );
            continue;
        }
        assert_eq!(writes(&sim), [4, 3, 17, 2]);
        let mut before = Simulator::reopen(base);
        for n in HOME..FIRST {
            assert_eq!(block(&mut sim, n), block(&mut before, n));
        }
        let desc = block(&mut sim, 3);
        assert_eq!(desc[MASK], 0);
        assert_eq!(number(&desc, 56), 53);
        assert_eq!(number(&desc, BIND), 51);
        assert_eq!(desc[BIND..BIND + 12], desc[BIND + 12..MASK]);
        let mut sim = Simulator::reopen(sim.into_durable());
        update(&mut sim, &mut p, true).unwrap();
        assert_eq!(writes(&sim), [4, 5, 6, 7, 3, 18, 13, 16, 12, 2]);
        let desc = block(&mut sim, 3);
        assert_eq!(desc[MASK], 0b1001);
        assert_eq!(number(&desc, BIND), 54);
        assert_eq!(number(&desc, BIND + 12), 51);
        let root = block(&mut sim, 12);
        for i in 0..4 {
            let n = 13 + i;
            let page = block(&mut sim, n);
            assert_eq!(number(&root, 144 + 24 * i as usize), number(&page, 8));
            if n == 14 || n == 15 {
                assert_eq!(page, block(&mut before, n));
            } else {
                assert_eq!(number(&page, 8), 54);
            }
        }
        let mut sim = Simulator::reopen(sim.into_durable());
        let mut handles = HandleTable::<1>::default();
        let mut fs = Inc::reopen(&mut sim, p.storage(), &mut handles).unwrap();
        let mut name = [85; 255];
        name[254] += 1;
        fs.rename(ROOT, &[85; 255], ROOT, &name).unwrap();
        assert_eq!(writes(&sim), [4, 5, 3, 14, 12, 2]);
        assert_eq!(block(&mut sim, 3)[MASK], 2);
        let mut sim = Simulator::reopen(sim.into_durable());
        let fs = Inc::reopen(&mut sim, p.storage(), &mut handles).unwrap();
        assert_eq!(fs.lookup(ROOT, &name), fs.lookup(ROOT, b"x"));
        assert!(fs.lookup(ROOT, &[85; 255]).is_err());
        reads_only(&sim);
    }
}

fn pending(base: &Image, append: bool) -> Image {
    let mut sim = Simulator::reopen(base.clone());
    let publish = if append { 17 } else { 14 };
    sim.inject_at(publish, Fault::PowerCut(Edge::After))
        .unwrap();
    assert!(update(&mut sim, &mut pool(), append).is_err());
    assert_eq!(sim.trace()[publish - 1..], [Write(3), Flush]);
    sim.into_durable()
}

fn verify(mut img: Image, append: bool, published: bool, p: &mut Pool) {
    let mut sim = Simulator::reopen(img.clone());
    let info = inspect(&mut sim, p).unwrap();
    let check = diagnose(&img, p, &sim).unwrap();
    assert_eq!(check.inspection, info);
    assert_eq!(check.accounting.files, 1);
    assert_eq!(check.accounting.entries, 49);
    assert_eq!(
        check.accounting.allocated_blocks,
        1 + u64::from(append && published)
    );
    reads_only(&sim);
    assert_eq!(info.inodes, 2);
    assert_eq!(
        info.metadata_generation,
        if append && published { 53 } else { 51 }
    );
    assert_eq!(info.free_blocks, 46 - u64::from(append && published));
    let seq = 52 + u64::from(published);
    img = sim.into_durable();
    for attempt in 0..2 {
        let mut sim = Simulator::reopen(img);
        let mut handles = HandleTable::<1>::default();
        let mut fs = Inc::reopen(&mut sim, p.storage(), &mut handles).unwrap();
        assert_eq!(fs.state(), JournalState::Clean { sequence: seq });
        let f = fs.open(ROOT, &[112; 255], ReadWrite).unwrap();
        assert_eq!(fs.stat(f).unwrap().links, 49);
        assert_eq!(fs.stat(f).unwrap().id, fs.lookup(ROOT, b"x").unwrap());
        let mut bytes = ZERO;
        assert_eq!(fs.read(f, &mut bytes).unwrap(), B);
        assert_eq!(bytes, if published && !append { DATA } else { OLD });
        if published && append {
            assert_eq!(fs.read(f, &mut bytes).unwrap(), B);
            assert_eq!(bytes, DATA);
        }
        assert_eq!(fs.read(f, &mut bytes).unwrap(), 0);
        if attempt == 1 {
            reads_only(&sim);
        }
        img = sim.into_durable();
    }
}

#[test]
fn every_overwrite_append_and_replay_boundary_recovers_the_published_view_twice() {
    let base = four_pages(true);
    let mut p = pool();
    let mut handles = HandleTable::<1>::default();
    let mut schedules = 0;
    for append in [false, true] {
        let publish = if append { 17 } else { 14 };
        let redo = pending(&base, append);
        for replay in [false, true] {
            let start = if replay { &redo } else { &base };
            let mut run = |sim: &mut Simulator, p: &mut Pool| {
                if replay {
                    Inc::reopen(sim, p.storage(), &mut handles).map(|_| ())
                } else {
                    update(sim, p, append)
                }
            };
            let mut sim = Simulator::reopen(start.clone());
            run(&mut sim, &mut p).unwrap();
            let trace = sim.trace();
            let length = match (append, replay) {
                (false, false) => 19,
                (true, false) => 25,
                (false, true) => 17,
                (true, true) => 20,
            };
            assert_eq!(trace.len(), length);
            if replay {
                let homes = if append {
                    vec![18, 13, 16, 12, 2]
                } else {
                    vec![17, 2]
                };
                assert_eq!(writes(&sim), homes);
                if append {
                    for home in [12, 13, 16] {
                        assert!(!trace.contains(&Read(home)));
                    }
                }
            } else {
                assert_eq!(trace[publish - 1..=publish], [Write(3), Flush]);
            }
            for (at, op) in trace.iter().enumerate() {
                let mut faults = vec![
                    Fault::PowerCut(Edge::Before),
                    Fault::PowerCut(Edge::After),
                    Fault::Io(Edge::Before),
                    Fault::Io(Edge::After),
                ];
                if matches!(op, Write(_)) {
                    faults.extend(
                        [
                            0,
                            1,
                            64,
                            128,
                            511,
                            2048,
                            BIND,
                            BIND + 12,
                            MASK,
                            4091,
                            4095,
                            B,
                        ]
                        .map(Fault::Tear),
                    );
                }
                for fault in faults {
                    let mut sim = Simulator::reopen(start.clone());
                    sim.inject_at(at, fault).unwrap();
                    assert!(run(&mut sim, &mut p).is_err());
                    let last = if at == 1 && matches!(fault, Fault::Io(_)) {
                        2
                    } else {
                        at
                    };
                    assert_eq!(sim.trace(), &trace[..=last], "{at} {fault:?}");
                    let published = replay
                        || at > publish
                        || (at == publish
                            && matches!(
                                fault,
                                Fault::PowerCut(Edge::After) | Fault::Io(Edge::After)
                            ))
                        || (at == publish - 1 && fault == Fault::Tear(B));
                    verify(sim.into_durable(), append, published, &mut p);
                    schedules += 1;
                }
            }
        }
    }
    assert_eq!(schedules, 576);
}

#[test]
fn mixed_installation_and_repeated_checkpoint_loss_preserve_the_same_selection() {
    let base = four_pages(true);
    let mut p = pool();
    for (append, at, masks, new) in [
        (false, 12, vec![(4, 0x55)], false),
        (false, 14, vec![(3, 0xff)], true),
        (false, 16, vec![(17, 0xa5)], true),
        (true, 15, vec![(4, 0xa1), (5, 0x01), (7, 0x80)], false),
        (
            true,
            22,
            vec![(18, 0x55), (13, 0x80), (16, 0x01), (12, 0xff)],
            true,
        ),
        (true, 24, vec![(2, 0x01)], true),
    ] {
        let mut sim = Simulator::reopen(base.clone());
        sim.inject_flush_cut_at(at, &masks).unwrap();
        assert!(update(&mut sim, &mut p, append).is_err());
        let mut img = sim.into_durable();
        if new {
            for _ in 0..2 {
                let mut sim = Simulator::reopen(img);
                sim.inject_at(if append { 18 } else { 15 }, Fault::Tear(MASK))
                    .unwrap();
                let mut handles = HandleTable::<1>::default();
                assert!(Inc::reopen(&mut sim, p.storage(), &mut handles).is_err());
                assert_eq!(sim.trace().last(), Some(&Write(2)));
                img = sim.into_durable();
            }
        }
        verify(img, append, new, &mut p);
    }
}

fn modify(img: &Image, home: u64, change: impl FnOnce(&mut Block)) -> Image {
    let mut sim = Simulator::reopen(img.clone());
    let mut bytes = block(&mut sim, home);
    change(&mut bytes);
    if home == 2 || home == 3 {
        seal(&mut bytes, CRC - 1);
    }
    sim.write(home, &bytes).unwrap();
    sim.flush().unwrap();
    sim.into_durable()
}

fn rejected(img: Image) -> RecoveryError<SimError> {
    let mut p = pool();
    let mut probe = Simulator::reopen(img.clone());
    let error = inspect(&mut probe, &mut p).unwrap_err();
    reads_only(&probe);
    assert_eq!(diagnose(&img, &mut p, &probe), Err(error));
    let mut sim = Simulator::reopen(img);
    let mut handles = HandleTable::<1>::default();
    let actual = Inc::reopen(&mut sim, p.storage(), &mut handles)
        .err()
        .unwrap();
    match actual {
        Error::Journal(e) => assert_eq!(error, RecoveryError::Journal(e)),
        Error::Recovery(e) => assert_eq!(error, e),
        e => panic!("{e:?}"),
    }
    assert_eq!(sim.trace(), probe.trace());
    error
}

fn change_root(img: &Image, edit: impl FnOnce(&mut Block)) -> Image {
    let mut digest = [0; 4];
    let img = modify(img, 7, |root| {
        edit(root);
        digest = seal(root, CRC);
    });
    modify(&img, 3, |desc| {
        desc[120..124].copy_from_slice(&digest);
        desc[BIND + 8..BIND + 12].copy_from_slice(&digest);
    })
}

#[test]
fn mismatched_predecessors_masks_and_generations_fail_before_the_fence() {
    let base = four_pages(true);
    let data = pending(&base, false);
    let append = pending(&base, true);
    let invalid = |e| RecoveryError::Journal(JournalError::InvalidRecord(e));
    for img in [&data, &append] {
        assert_eq!(
            rejected(modify(img, 3, |b| b[BIND + 20] ^= 1)),
            invalid(RecordError::Conflict)
        );
        assert_eq!(
            rejected(modify(img, 3, |b| b[MASK + 1] = 1)),
            invalid(RecordError::NonzeroReserved)
        );
        assert_eq!(
            rejected(modify(img, 3, |b| b[MASK] |= 0x10)),
            invalid(RecordError::BadControl)
        );
        assert_eq!(
            rejected(modify(img, 3, |b| b[BIND] = 0)),
            invalid(RecordError::BadControl)
        );
        assert_eq!(
            rejected(modify(img, 3, |b| b[BIND + 12] = 53)),
            invalid(RecordError::BadControl)
        );
        assert_eq!(
            rejected(modify(img, 3, |b| b[12] = 247)),
            invalid(RecordError::BadLayout)
        );
        assert_eq!(
            rejected(modify(img, 4, |b| b[300] ^= 1)),
            invalid(RecordError::PayloadChecksum { slot: 0 })
        );
        assert_eq!(
            rejected(modify(img, 14, |b| b[8] ^= 1)),
            RecoveryError::Catalog(CatalogError::BadChecksum)
        );
    }
    assert_eq!(
        rejected(modify(&base, 2, |b| {
            b[BIND + 8] ^= 1;
            b[BIND + 20] ^= 1;
        })),
        invalid(RecordError::Conflict)
    );
    assert_eq!(
        rejected(modify(&data, 3, |b| b[MASK] = 1)),
        invalid(RecordError::Conflict)
    );
    assert_eq!(
        rejected(modify(&data, 12, |b| {
            b[8] = 52;
            seal(b, CRC);
        })),
        RecoveryError::Catalog(CatalogError::BadChecksum)
    );
    for mask in [0, 1, 2, 3, 7, 15] {
        assert_eq!(
            rejected(modify(&append, 3, |b| b[MASK] = mask)),
            invalid(RecordError::BadTarget)
        );
    }
    assert_eq!(
        rejected(modify(&append, 3, |b| {
            b[80] = 16;
            b[96] = 13;
        })),
        invalid(RecordError::BadTarget)
    );
    for (at, generation) in [(144, 0), (144, 51), (144, 54), (168, 52), (168, 53)] {
        assert_eq!(
            rejected(change_root(&append, |b| put(b, at, &[generation]))),
            RecoveryError::Catalog(CatalogError::PageReference)
        );
    }
    // Even when the new home already exists, a missing changed image
    // must fail. Remove the first changed entry and compact the payloads.
    let mut sim = Simulator::reopen(append);
    let mut desc = block(&mut sim, 3);
    desc[14] = 3;
    desc[MASK] = 8;
    desc.copy_within(96..128, 80);
    desc[112..128].fill(0);
    seal(&mut desc, CRC - 1);
    let first = block(&mut sim, 5);
    let last = block(&mut sim, 6);
    let root = block(&mut sim, 7);
    for (n, b) in [(3, desc), (13, first), (5, last), (6, root)] {
        sim.write(n, &b).unwrap();
    }
    sim.flush().unwrap();
    assert_eq!(
        rejected(sim.into_durable()),
        RecoveryError::Catalog(CatalogError::PageReference)
    );
}

#[test]
fn admission_and_raw_api_guards_precede_installation() {
    let mut p = pool();
    let mut handles = HandleTable::<1>::default();
    let mut sim = Simulator::new(64).unwrap();
    assert_eq!(
        FileSystem::format_incremental(&mut sim, ID, p.storage::<10>(), &mut handles).err(),
        Some(Error::Journal(JournalError::InvalidLayout))
    );
    reads_only(&sim);
    Inc::format_incremental(&mut sim, ID, p.storage(), &mut handles).unwrap();
    let img = pending(&four_pages(true), true);
    let mut sim = Simulator::reopen(img.clone());
    assert_eq!(
        Inc::reopen_if(&mut sim, p.storage(), &mut handles, |_, _| false).err(),
        Some(Error::Recovery(RecoveryError::RejectedSnapshot))
    );
    assert_eq!(
        FileSystem::reopen(&mut sim, p.storage::<9>(), &mut handles).err(),
        Some(Error::InvalidBuffers)
    );
    let mut j = Journal::open(&mut sim, &mut p.scratch).unwrap();
    assert_eq!(
        j.begin(&mut [None; 8]).err(),
        Some(JournalError::FilesystemRequired)
    );
    assert_eq!(
        j.replay(&mut p.scratch, &mut p.images),
        Err(JournalError::FilesystemRequired)
    );
    assert_eq!(
        j.recover(&mut p.scratch, &mut p.images[..8], p.banks[0].storage())
            .err(),
        Some(RecoveryError::Journal(JournalError::ScratchTooSmall {
            required: 9
        }))
    );
    let limits = RecoveryLimits {
        redo_images: 3,
        ..RecoveryLimits::default()
    };
    assert_eq!(
        j.recover_with_limits(&mut p.scratch, &mut p.images, p.banks[0].storage(), limits)
            .err(),
        Some(RecoveryError::LimitExceeded {
            resource: RecoveryResource::RedoImages,
            limit: 3,
            observed: 4
        })
    );
    reads_only(&sim);
    verify(sim.into_durable(), true, true, &mut p);
}

#[test]
fn shrinking_then_reactivating_identical_tail_bytes_still_rewrites_the_page() {
    let mut p = pool();
    let mut handles = HandleTable::<1>::default();
    let mut sim = Simulator::reopen(four_pages(true));
    let mut fs = Inc::reopen(&mut sim, p.storage(), &mut handles).unwrap();
    for i in (109..113).rev() {
        fs.unlink(ROOT, &[i; 255]).unwrap();
    }
    // With 44 long names, the final 54 bytes occupy page 4.
    let old = block(&mut sim, 16);
    assert_eq!(number(&old, 48), 54);
    let base = sim.into_durable();
    let mut sim = Simulator::reopen(base.clone());
    let mut fs = Inc::reopen(&mut sim, p.storage(), &mut handles).unwrap();
    fs.unlink(ROOT, &[108; 255]).unwrap();
    assert_eq!(number(&block(&mut sim, HOME), 104), 3);
    assert!(!writes(&sim).contains(&16));
    assert_eq!(block(&mut sim, 16), old);
    let mut img = sim.into_durable();
    img = modify(&img, 16, |page| page.fill(0xba));
    let mut sim = Simulator::reopen(img);
    let mut fs = Inc::reopen(&mut sim, p.storage(), &mut handles).unwrap();
    let id = fs.lookup(ROOT, b"x").unwrap();
    fs.link(ROOT, &[108; 255], id).unwrap();
    assert!(writes(&sim).contains(&16));
    let tail = block(&mut sim, 16);
    assert_eq!(old[16..CRC], tail[16..CRC]);
    assert_eq!(number(&tail, 8), 58);
    let mut sim = Simulator::reopen(sim.into_durable());
    assert_eq!(inspect(&mut sim, &mut p).unwrap().metadata_generation, 58);
    reads_only(&sim);

    // Repeat without reopening. The inactive cache slot still contains
    // exactly the desired body. It must still get a fresh generation.
    let mut sim = Simulator::reopen(base);
    let mut fs = Inc::reopen(&mut sim, p.storage(), &mut handles).unwrap();
    fs.unlink(ROOT, &[108; 255]).unwrap();
    fs.link(ROOT, &[108; 255], id).unwrap();
    assert_eq!(block(&mut sim, 16), tail);
    assert!(writes(&sim).contains(&16));
}

#[test]
fn holes_clipped_tails_and_detached_files_have_distinct_publication_rules() {
    let mut sim = Simulator::new(64).unwrap();
    let mut p = pool();
    let mut handles = HandleTable::<2>::default();
    let mut fs = Inc::format_incremental(&mut sim, ID, p.storage(), &mut handles).unwrap();
    let file = fs.create(ROOT, b"file", ReadWrite).unwrap();
    fs.write(file, &OLD).unwrap();
    fs.truncate(file, 7).unwrap();
    fs.truncate(file, (B * 3) as u64).unwrap();
    fs.write_at(file, 4, b"new").unwrap();
    assert_eq!(fs.state(), JournalState::Clean { sequence: 6 });
    let info = inspect(&mut sim, &mut p).unwrap();
    assert_eq!(info.metadata_generation, 5);
    let mut sim = Simulator::reopen(sim.into_durable());
    let mut fs = Inc::reopen(&mut sim, p.storage(), &mut handles).unwrap();
    let f = fs.open(ROOT, b"file", ReadWrite).unwrap();
    fs.write_at(f, 19, b"tail").unwrap();
    fs.write_at(f, (2 * B + 3) as u64, b"hole").unwrap();
    assert_eq!(fs.free_blocks(), Ok(45));
    let mut sim = Simulator::reopen(sim.into_durable());
    assert_eq!(inspect(&mut sim, &mut p).unwrap().metadata_generation, 8);
    let mut fs = Inc::reopen(&mut sim, p.storage(), &mut handles).unwrap();
    let f = fs.open(ROOT, b"file", ReadWrite).unwrap();
    let mut got = vec![0xff; 3 * B];
    assert_eq!(fs.read(f, &mut got).unwrap(), got.len());
    let mut expected = vec![0; 3 * B];
    expected[..4].copy_from_slice(&OLD[..4]);
    expected[4..7].copy_from_slice(b"new");
    expected[19..23].copy_from_slice(b"tail");
    expected[2 * B + 3..2 * B + 7].copy_from_slice(b"hole");
    assert_eq!(got, expected);
    fs.unlink(ROOT, b"file").unwrap();
    assert_eq!(fs.state(), JournalState::Clean { sequence: 9 });
    fs.truncate(f, 0).unwrap();
    assert_eq!(fs.state(), JournalState::Clean { sequence: 9 });
    fs.write_at(f, 0, &DATA).unwrap();
    assert_eq!(fs.state(), JournalState::Clean { sequence: 10 });
    assert_eq!(fs.free_blocks(), Ok(46));
    let image = sim.into_durable();
    let mut sim = Simulator::reopen(image.clone());
    let info = inspect(&mut sim, &mut p).unwrap();
    let report = diagnose(&image, &mut p, &sim).unwrap();
    assert_eq!(report.inspection, info);
    assert_eq!(report.accounting.allocated_blocks, 0);
    assert_eq!(info.metadata_generation, 9);
    assert_eq!(info.inodes, 1);
    assert_eq!(info.free_blocks, 47);
    reads_only(&sim);
}

#[test]
fn later_metadata_change_survives_a_failed_draft_and_log_reuse_after_replay() {
    let mut p = pool();
    let mut handles = HandleTable::<1>::default();
    let mut sim = Simulator::reopen(pending(&four_pages(true), true));
    let mut fs = Inc::reopen(&mut sim, p.storage(), &mut handles).unwrap();
    let f = fs.open(ROOT, b"x", ReadWrite).unwrap();
    let id = fs.stat(f).unwrap().id;
    assert_eq!(
        fs.write(f, &[1; 3 * B + 1]),
        Err(Error::Journal(JournalError::Full))
    );
    for i in 113..123 {
        fs.link(ROOT, &[i; 255], id).unwrap();
    }
    let before = fs.state();
    assert_eq!(
        fs.link(ROOT, &[124; 255], id),
        Err(Error::Journal(JournalError::CatalogFull))
    );
    assert_eq!(fs.state(), before);
    assert_eq!(fs.stat(f).unwrap().links, 59);
    assert_eq!(fs.write(f, &[7; 2 * B]), Ok(2 * B));
    let mut sim = Simulator::reopen(sim.into_durable());
    let info = inspect(&mut sim, &mut p).unwrap();
    assert_eq!(info.metadata_generation, 63);
    assert_eq!(info.state, JournalState::Clean { sequence: 64 });
    let mut fs = Inc::reopen(&mut sim, p.storage(), &mut handles).unwrap();
    assert!(fs.lookup(ROOT, &[124; 255]).is_err());
    let f = fs.open(ROOT, b"x", ReadWrite).unwrap();
    let mut data = vec![0; 2 * B];
    assert_eq!(fs.read(f, &mut data).unwrap(), 2 * B);
    assert!(data.iter().all(|&v| v == 7));
    fs.unlink(ROOT, &[121; 255]).unwrap();
    let mut sim = Simulator::reopen(sim.into_durable());
    assert_eq!(inspect(&mut sim, &mut p).unwrap().metadata_generation, 65);
}

#[test]
fn the_journal_clock_cannot_wrap_even_when_the_root_is_much_older() {
    let mut img = four_pages(true);
    for role in [2, 3] {
        img = modify(&img, role, |b| put(b, 56, &[u64::MAX - 1]));
    }
    let mut p = pool();
    let mut sim = Simulator::reopen(img);
    update(&mut sim, &mut p, false).unwrap();
    let mut sim = Simulator::reopen(sim.into_durable());
    let info = inspect(&mut sim, &mut p).unwrap();
    assert_eq!(info.state, JournalState::Clean { sequence: u64::MAX });
    assert_eq!(info.metadata_generation, 51);
    let mut handles = HandleTable::<1>::default();
    let mut fs = Inc::reopen(&mut sim, p.storage(), &mut handles).unwrap();
    let f = fs.open(ROOT, b"x", ReadWrite).unwrap();
    assert_eq!(
        fs.write(f, &OLD),
        Err(Error::Journal(JournalError::SequenceExhausted))
    );
    assert_eq!(
        fs.truncate(f, 1),
        Err(Error::Journal(JournalError::SequenceExhausted))
    );
    let mut data = ZERO;
    assert_eq!(fs.read(f, &mut data).unwrap(), B);
    assert_eq!(data, DATA);
    reads_only(&sim);
}

#[test]
fn live_reopen_fences_volatile_selection_before_installation_and_log_reuse() {
    let base = four_pages(true);
    let mut p = pool();
    let mut handles = HandleTable::<1>::default();
    for append in [false, true] {
        // Error after writing the descriptor, before its flush. Reopen
        // without disconnecting, then lose power on the first home write.
        let mut sim = Simulator::reopen(base.clone());
        sim.inject_at(if append { 16 } else { 13 }, Fault::Io(Edge::After))
            .unwrap();
        assert!(update(&mut sim, &mut p, append).is_err());
        assert_eq!(sim.trace().last(), Some(&Write(3)));
        let home = if append { 18 } else { 17 };
        let at = sim.trace().len() + 13;
        sim.inject_at(at, Fault::Tear(130)).unwrap();
        assert!(Inc::reopen(&mut sim, p.storage(), &mut handles).is_err());
        assert_eq!(sim.trace()[at - 1..], [Flush, Write(home)]);
        verify(sim.into_durable(), append, true, &mut p);

        // A volatile checkpoint appears clean. Switch publication kinds,
        // then tear the first reused payload before the next commit.
        let mut sim = Simulator::reopen(base.clone());
        sim.inject_at(if append { 23 } else { 17 }, Fault::Io(Edge::After))
            .unwrap();
        assert!(update(&mut sim, &mut p, append).is_err());
        assert_eq!(sim.trace().last(), Some(&Write(2)));
        let at = sim.trace().len() + 11;
        sim.inject_at(at, Fault::Tear(110)).unwrap();
        assert!(update(&mut sim, &mut p, !append).is_err());
        assert_eq!(sim.trace()[at - 1..], [Flush, Write(4)]);
        verify(sim.into_durable(), append, true, &mut p);
    }
}

#[test]
fn a_short_data_only_retry_can_replace_a_torn_sparse_metadata_commit() {
    let mut p = pool();
    let mut img = four_pages(true);
    for (append, prefix) in [(true, MASK + 1), (false, BIND + 4), (true, 65), (false, B)] {
        let mut sim = Simulator::reopen(img);
        sim.inject_at(if append { 16 } else { 13 }, Fault::Tear(prefix))
            .unwrap();
        assert!(update(&mut sim, &mut p, append).is_err());
        assert_eq!(sim.trace().last(), Some(&Write(3)));
        img = sim.into_durable();
        // Inspect and recover a copy, leaving the torn bytes for the retry.
        verify(img.clone(), false, prefix == B, &mut p);
    }
}

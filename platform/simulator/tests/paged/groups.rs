// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Version 4 uses absolute block numbers and one shared flush domain.

#[path = "repair.rs"]
mod repair;

use super::*;
use astrafs_core::{
    Damage, DecodeError, Geometry, Redundancy, discover,
    group::{GroupTable, MAX_GROUPS},
    journal::{CheckError, CheckReport, RecordError},
};

const S: usize = W + 5;
type GroupFs<'a, 'd> = FileSystem<'d, 'a, Simulator, S>;
const BLOCKS: u64 = 66;
const MID: std::ops::Range<u64> = 24..45;

fn pool() -> Pool {
    let mut p = Pool::new();
    p.images.resize(S, ZERO);
    p
}

fn format(sim: &mut Simulator, count: u32) -> Result<GroupTable, Error> {
    GroupFs::format_grouped(
        sim,
        ID,
        count,
        pool().storage(),
        &mut HandleTable::<1>::default(),
    )
}

fn initial() -> Image {
    let mut s = Simulator::new(BLOCKS).unwrap();
    format(&mut s, 3).unwrap();
    s.into_durable()
}

fn check(image: &Image) -> Result<Vec<CheckReport>, CheckError<SimError>> {
    let mut sim = Simulator::reopen(image.clone());
    let mut p = pool();
    let mut reports = vec![];
    let outcome = journal::fsck_volume(
        &mut sim,
        &mut p.scratch,
        &mut p.images,
        p.banks[0].storage(),
        RecoveryLimits::default(),
        |r| reports.push(r),
    );
    reads_only(&sim);
    assert_eq!(sim.into_durable(), *image);
    outcome.map(|()| reports)
}

fn edit(
    sim: &mut Simulator,
    id: u32,
    change: impl FnOnce(&mut GroupFs<'_, '_>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut p = pool();
    let mut handles = HandleTable::<2>::default();
    let mut fs = GroupFs::reopen_group(sim, id, p.storage(), &mut handles)?;
    change(&mut fs)
}

fn only_group(trace: &[Operation], range: std::ops::Range<u64>) {
    for op in trace {
        assert!(
            match *op {
                Capacity | Flush | Read(0 | 1) => true,
                Read(n) | Write(n) => range.contains(&n),
            },
            "{op:?} outside {range:?}"
        );
    }
}

#[test]
fn golden_directory_controls_roots_and_exact_partition() {
    let image = initial();
    let mut sim = Simulator::reopen(image.clone());
    let mut header = ZERO;
    header[..8].copy_from_slice(b"ASTRAFS\0");
    header[8] = 1;
    header[13] = 16;
    put(&mut header, 16, &[BLOCKS]);
    header[24..40].copy_from_slice(&ID);
    header[40] = 1;
    header[56] = 3;
    header[60] = 8;
    put(
        &mut header,
        64,
        &[1, 2, 24, 12, 0, 0, 2, 24, 45, 34, 0, 0, 3, 45, 66, 55, 0, 0],
    );
    seal(&mut header, CRC);
    for n in [0, 1] {
        assert_eq!(block(&mut sim, n), header);
    }
    let reports = check(&image).unwrap();
    assert_eq!(reports.len(), 3);
    for (i, (start, end)) in [(2, 24), (24, 45), (45, 66)].into_iter().enumerate() {
        let layout = reports[i].inspection.layout;
        assert_eq!(layout.group().unwrap().id(), i as u32 + 1);
        assert_eq!(layout.group().unwrap().range(), start..end);
        assert_eq!(layout.payload_range(), start + 2..start + 10);
        assert_eq!(layout.metadata_range(), start + 10..start + 15);
        assert_eq!(layout.data_range(), start + 15..end);
        assert_eq!(reports[i].inspection.free_blocks, end - start - 15);
        let binding = 0x1_0003_0001 + i as u64;
        for n in [start, start + 1] {
            let ctrl = block(&mut sim, n);
            assert_eq!(ctrl[8], 4);
            assert_eq!(number(&ctrl, 40), binding);
            assert_eq!(number(&ctrl, 56), 1);
        }
        let root = block(&mut sim, start + 10);
        let page = block(&mut sim, start + 11);
        assert_eq!(&root[..8], b"AFSROOT4");
        assert_eq!(&page[..8], b"AFSPAGE4");
        assert_eq!(number(&root, 120), binding);
        assert_eq!(number(&page, 56), binding);
        assert_eq!(number(&root, 88), end);
        assert_eq!(number(&page, 112), start + 15);
    }
    assert!(matches!(
        astrafs_core::probe(&mut sim, &mut ZERO.clone()),
        Err(astrafs_core::Error::InvalidHeader {
            reason: DecodeError::UnsupportedVersion(1),
            ..
        })
    ));
    for id in [0, 4, u32::MAX] {
        assert_eq!(
            edit(&mut sim, id, |_| Ok(())),
            Err(Error::Journal(JournalError::WrongGroup))
        );
    }
    reads_only(&sim);
}

#[test]
fn rejected_plans_leave_the_claim_available_and_huge_images_need_no_bitmap() {
    let mut sim = Simulator::new(34).unwrap();
    for n in [0, 1, 3, 65, u32::MAX] {
        assert_eq!(
            format(&mut sim, n),
            Err(Error::Journal(JournalError::InvalidLayout))
        );
    }
    reads_only(&sim);
    let plan = format(&mut sim, 2).unwrap();
    assert_eq!(plan.group(1).unwrap().data_range(), 17..18);
    assert_eq!(plan.group(2).unwrap().data_range(), 33..34);
    let before = sim.trace().len();
    assert_eq!(
        format(&mut sim, 2),
        Err(Error::Journal(JournalError::Volume(
            astrafs_core::Error::NotFresh
        )))
    );
    assert_eq!(&sim.trace()[before..], &[Capacity]);
    let blocks = u64::MAX / B as u64;
    let geometry = Geometry::new(blocks).unwrap();
    for c in [0, 5, 247, usize::MAX] {
        assert_eq!(GroupTable::new(geometry, 2, c), None);
    }
    let mut sim = Simulator::new(blocks).unwrap();
    let table = format(&mut sim, MAX_GROUPS).unwrap();
    assert_eq!(table.group(MAX_GROUPS).unwrap().range().end, blocks);
    let reports = check(&sim.into_durable()).unwrap();
    assert_eq!(reports.len(), MAX_GROUPS as usize);
    assert_eq!(
        reports
            .iter()
            .map(|r| r.inspection.free_blocks)
            .sum::<u64>(),
        blocks - 2 - 64 * 15
    );
}

#[test]
fn no_header_can_publish_an_uninitialized_group() {
    let mut good = Simulator::new(BLOCKS).unwrap();
    format(&mut good, 3).unwrap();
    let ops = good.trace();
    let at = ops.len() - 4;
    assert_eq!(ops[at..], [Write(0), Flush, Write(1), Flush]);
    for (i, op) in ops.iter().enumerate() {
        for edge in [Edge::Before, Edge::After] {
            for fault in [Fault::PowerCut(edge), Fault::Io(edge)] {
                let mut sim = Simulator::new(BLOCKS).unwrap();
                sim.inject_at(i, fault).unwrap();
                assert!(format(&mut sim, 3).is_err());
                assert_eq!(sim.trace(), &ops[..=i]);
                let image = sim.into_durable();
                let completed = i + usize::from(edge == Edge::After);
                if completed < at + 2 {
                    let err = check(&image).unwrap_err();
                    assert!(matches!(
                        err.source,
                        RecoveryError::Journal(JournalError::Volume(
                            astrafs_core::Error::NoValidHeader(_)
                        ))
                    ));
                } else {
                    let reports = check(&image).unwrap();
                    assert_eq!(reports.len(), 3);
                    let redundancy = if completed == ops.len() {
                        Redundancy::Both
                    } else {
                        Redundancy::Degraded(Damage::Blank)
                    };
                    assert!(
                        reports
                            .iter()
                            .all(|r| r.inspection.volume.redundancy == redundancy
                                && r.inspection.state == JournalState::Clean { sequence: 1 })
                    );
                }
            }
        }
        if matches!(op, Write(_)) {
            let mut sim = Simulator::new(BLOCKS).unwrap();
            sim.inject_at(i, Fault::Tear(512)).unwrap();
            assert!(format(&mut sim, 3).is_err());
            let result = check(&sim.into_durable());
            assert_eq!(result.is_ok(), i == at + 2);
        }
    }
}

fn seed() -> Image {
    let mut sim = Simulator::reopen(initial());
    for id in 1..=3 {
        edit(&mut sim, id, |fs| {
            let f = fs.create(ROOT, b"x", ReadWrite)?;
            if id != 2 {
                fs.write(f, &[id as u8; B])?;
            }
            Ok(())
        })
        .unwrap();
    }
    sim.into_durable()
}

fn write(sim: &mut Simulator, id: u32) -> Result<(), Error> {
    edit(sim, id, |fs| {
        let f = fs.open(ROOT, b"x", ReadWrite)?;
        fs.write(f, &DATA)?;
        Ok(())
    })
}

fn verified(base: &Image, image: Image, published: bool) {
    let reports = check(&image).unwrap();
    assert_eq!(reports[1].accounting.allocated_blocks, u64::from(published));
    let mut old = Simulator::reopen(base.clone());
    let mut sim = Simulator::reopen(image);
    for n in (0..BLOCKS).filter(|n| !MID.contains(n)) {
        assert_eq!(block(&mut old, n), block(&mut sim, n), "sibling block {n}");
    }
    for _ in 0..2 {
        let mut next = Simulator::reopen(sim.into_durable());
        edit(&mut next, 2, |fs| {
            assert_eq!(
                fs.state(),
                JournalState::Clean {
                    sequence: 2 + u64::from(published)
                }
            );
            let f = fs.open(ROOT, b"x", ReadWrite)?;
            let mut buf = ZERO;
            assert_eq!(fs.read(f, &mut buf)?, if published { B } else { 0 });
            if published {
                assert_eq!(buf, DATA);
            }
            Ok(())
        })
        .unwrap();
        only_group(next.trace(), MID);
        sim = next;
    }
    reads_only(&sim);
}

fn pending(base: &Image, id: u32) -> Image {
    let mut sim = Simulator::reopen(base.clone());
    let (_, table) = discover(&mut sim, &mut ZERO.clone()).unwrap();
    let commit = table.unwrap().group(id).unwrap().range().start + 1;
    let mut reference = Simulator::reopen(base.clone());
    write(&mut reference, id).unwrap();
    let at = reference
        .trace()
        .iter()
        .position(|op| *op == Write(commit))
        .unwrap()
        + 1;
    assert_eq!(reference.trace()[at], Flush);
    let mut sim = Simulator::reopen(base.clone());
    sim.inject_at(at, Fault::PowerCut(Edge::After)).unwrap();
    assert!(write(&mut sim, id).is_err());
    sim.into_durable()
}

#[test]
fn middle_group_commit_and_replay_faults_cannot_touch_neighbors() {
    let base = seed();
    let mut success = Simulator::reopen(base.clone());
    write(&mut success, 2).unwrap();
    only_group(success.trace(), MID);
    let publication = success
        .trace()
        .iter()
        .position(|op| *op == Write(25))
        .unwrap()
        + 1;
    assert_eq!(success.trace()[publication], Flush);
    let committed = pending(&base, 2);
    let mut replay = Simulator::reopen(committed.clone());
    edit(&mut replay, 2, |_| Ok(())).unwrap();
    only_group(replay.trace(), MID);
    for (install, source, ops) in [
        (false, &base, success.trace()),
        (true, &committed, replay.trace()),
    ] {
        for (index, op) in ops.iter().enumerate() {
            let mut faults = vec![];
            for edge in [Edge::Before, Edge::After] {
                for fault in [Fault::PowerCut(edge), Fault::Io(edge)] {
                    faults.push((
                        fault,
                        index + usize::from(edge == Edge::After) > publication,
                    ));
                }
            }
            if matches!(op, Write(_)) {
                for prefix in [1, 512, B - 1] {
                    faults.push((Fault::Tear(prefix), index > publication));
                }
            }
            for (fault, published) in faults {
                let mut sim = Simulator::reopen(source.clone());
                sim.inject_at(index, fault).unwrap();
                let result = if install {
                    edit(&mut sim, 2, |_| Ok(()))
                } else {
                    write(&mut sim, 2)
                };
                assert!(result.is_err(), "{index} {fault:?}");
                only_group(sim.trace(), MID);
                verified(&base, sim.into_durable(), install || published);
            }
        }
    }
}

#[test]
fn pending_groups_recover_independently_in_either_order() {
    let first = pending(&seed(), 2);
    let both = pending(&first, 3);
    let before = check(&both).unwrap();
    assert!(matches!(
        before[1].inspection.state,
        JournalState::Committed { sequence: 3, .. }
    ));
    assert_eq!(
        before[2].inspection.state,
        JournalState::Committed {
            sequence: 4,
            count: 1
        }
    );
    assert_eq!(before[2].inspection.metadata_generation, 3);
    for order in [[2, 3], [3, 2]] {
        let mut image = both.clone();
        for id in order {
            let mut sim = Simulator::reopen(image);
            edit(&mut sim, id, |fs| {
                let f = fs.open(ROOT, b"x", ReadWrite)?;
                let mut data = ZERO;
                assert_eq!(fs.read(f, &mut data)?, B);
                assert_eq!(data, DATA);
                Ok(())
            })
            .unwrap();
            only_group(sim.trace(), if id == 2 { MID } else { 45..66 });
            image = sim.into_durable();
            let reports = check(&image).unwrap();
            if id == order[0] {
                let other = order[1] as usize - 1;
                assert_eq!(reports[other], before[other]);
            } else {
                assert!(
                    reports
                        .iter()
                        .all(|r| matches!(r.inspection.state, JournalState::Clean { .. }))
                );
            }
        }
    }
}

fn changed_block(image: &Image, n: u64, mutate: impl FnOnce(&mut Block)) -> Image {
    let mut sim = Simulator::reopen(image.clone());
    let mut b = block(&mut sim, n);
    mutate(&mut b);
    sim.write(n, &b).unwrap();
    sim.flush().unwrap();
    sim.into_durable()
}

fn refused(image: &Image, group: Option<u32>) -> RecoveryError<SimError> {
    let err = check(image).unwrap_err();
    assert_eq!(err.group, group);
    let mut sim = Simulator::reopen(image.clone());
    assert!(edit(&mut sim, 2, |_| Ok(())).is_err());
    reads_only(&sim);
    only_group(sim.trace(), MID);
    assert_eq!(sim.into_durable(), *image);
    err.source
}

#[test]
fn directory_damage_conflicts_and_resealed_range_errors_are_distinct() {
    let image = initial();
    let one = changed_block(&image, 0, |b| b[120] ^= 1);
    assert_eq!(
        check(&one).unwrap()[0].inspection.volume.redundancy,
        Redundancy::Degraded(Damage::BadChecksum)
    );
    let both = changed_block(&one, 1, |b| b.fill(0));
    refused(&both, None);
    for (at, value) in [
        (40, 2),
        (56, u64::MAX),
        (112, 1),
        (120, 23),
        (120, 25),
        (128, u64::MAX),
        (136, 55),
        (144, 1),
        (208, 1),
    ] {
        let invalid = changed_block(&image, 0, |b| {
            put(b, at, &[value]);
            seal(b, CRC);
        });
        let err = refused(&invalid, None);
        assert!(matches!(
            err,
            RecoveryError::Journal(JournalError::Volume(astrafs_core::Error::InvalidHeader {
                block: 0,
                ..
            }))
        ));
    }
    // Two independently valid tables for the same geometry and UUID cannot be combined.
    let mut other = Simulator::new(BLOCKS).unwrap();
    format(&mut other, 2).unwrap();
    let conflict = changed_block(&image, 1, |b| *b = block(&mut other, 1));
    assert_eq!(
        refused(&conflict, None),
        RecoveryError::Journal(JournalError::Volume(
            astrafs_core::Error::GroupTableConflict
        ))
    );
}

#[test]
fn foreign_controls_and_redo_destinations_never_authorize_installation() {
    let image = pending(&seed(), 2);
    let legacy = changed_block(&image, 25, |b| {
        b[8] = 3;
        seal(b, CRC - 1);
    });
    assert_eq!(
        refused(&legacy, Some(2)),
        RecoveryError::Journal(JournalError::InvalidRecord(RecordError::BadLayout))
    );
    for n in [24, 25] {
        let mut other = Simulator::reopen(image.clone());
        let copy = changed_block(&image, n, |b| *b = block(&mut other, n + 21));
        assert_eq!(
            refused(&copy, Some(2)),
            RecoveryError::Journal(JournalError::InvalidRecord(RecordError::WrongVolume))
        );
    }
    // Data into a neighbor, log or root, metadata into another group.
    for (at, target) in [
        (64, 17),
        (64, 26),
        (64, 34),
        (64, 45),
        (64, 60),
        (64, u64::MAX),
        (80, 56),
        (96, 55),
    ] {
        let copy = changed_block(&image, 25, |b| {
            put(b, at, &[target]);
            seal(b, CRC - 1);
        });
        assert_eq!(
            refused(&copy, Some(2)),
            RecoveryError::Journal(JournalError::InvalidRecord(RecordError::BadTarget))
        );
    }
    let bad = changed_block(&image, 26, |b| b[1] ^= 1);
    assert_eq!(check(&bad).unwrap_err().block, Some(26));
    refused(&bad, Some(2));
    // Damage in the middle journal cannot veto independent access to group 3.
    let mut sibling = Simulator::reopen(bad);
    write(&mut sibling, 3).unwrap();
    only_group(sibling.trace(), 45..66);
}

// The pending middle-group commit contains data, one page and its root.
// Recompute the complete binding chain to exercise ownership after checksums.
fn resealed(image: &Image, mutate: impl FnOnce(&mut Block, &mut Block)) -> Image {
    let mut sim = Simulator::reopen(image.clone());
    let mut descriptor = block(&mut sim, 25);
    let mut page = block(&mut sim, 27);
    let mut root = block(&mut sim, 28);
    assert_eq!(number(&page, 202), 39);
    assert_eq!(number(&page, 218), 40);
    mutate(&mut root, &mut page);
    let leaf = seal(&mut page, CRC);
    root[136..140].copy_from_slice(&leaf);
    let digest = seal(&mut root, CRC);
    descriptor[88..92].copy_from_slice(&leaf);
    descriptor[104..108].copy_from_slice(&digest);
    descriptor[4072..4076].copy_from_slice(&digest);
    seal(&mut descriptor, CRC - 1);
    for (n, b) in [(25, descriptor), (27, page), (28, root)] {
        sim.write(n, &b).unwrap();
    }
    sim.flush().unwrap();
    sim.into_durable()
}

#[test]
fn resealed_catalog_must_own_its_root_pages_mappings_and_free_runs() {
    let image = pending(&seed(), 2);
    for (at, value, reason) in [
        (56, 0x1_0003_0003, CatalogError::PageReference),
        (32, 55, CatalogError::PageReference),
        (202, 17, CatalogError::Mapping),
        (202, 60, CatalogError::Mapping),
        (218, 17, CatalogError::FreeMap),
        (218, 60, CatalogError::FreeMap),
        (226, 6, CatalogError::FreeMap),
    ] {
        let bad = resealed(&image, |_, p| put(p, at, &[value]));
        assert_eq!(refused(&bad, Some(2)), RecoveryError::Catalog(reason));
    }
    for (at, value, reason) in [
        (88, 66, CatalogError::WrongGeometry),
        (96, 12, CatalogError::WrongGeometry),
        (120, 0x1_0003_0001, CatalogError::WrongVolume),
        (128, 56, CatalogError::PageReference),
    ] {
        let bad = resealed(&image, |root, _| put(root, at, &[value]));
        assert_eq!(refused(&bad, Some(2)), RecoveryError::Catalog(reason));
    }
}

#[test]
fn a_later_device_flush_can_persist_an_ambiguous_sibling_commit() {
    let base = seed();
    let mut reference = Simulator::reopen(base.clone());
    write(&mut reference, 2).unwrap();
    let publish = reference
        .trace()
        .iter()
        .position(|op| *op == Write(25))
        .unwrap()
        + 1;
    for later_flush in [false, true] {
        let mut sim = Simulator::reopen(base.clone());
        sim.inject_at(publish, Fault::Io(Edge::Before)).unwrap();
        edit(&mut sim, 2, |fs| {
            let f = fs.open(ROOT, b"x", ReadWrite)?;
            assert!(fs.write(f, &DATA).is_err());
            assert_eq!(
                fs.state(),
                JournalState::ReopenRequired {
                    phase: journal::Phase::Publish
                }
            );
            assert!(fs.sync().is_err());
            Ok(())
        })
        .unwrap();
        assert_eq!(sim.trace().len(), publish + 1);
        if later_flush {
            // Drop the failed session. A fresh session sees the same device cache.
            let start = sim.trace().len();
            edit(&mut sim, 3, |fs| fs.sync()).unwrap();
            only_group(&sim.trace()[start..], 45..66);
        }
        verified(&base, sim.into_durable(), later_flush);
    }
}

#[test]
fn group_scan_limit_refuses_before_first_control_or_partial_report() {
    use journal::repair::{self, Action};
    let base = pending(&seed(), 2);
    let mut p = pool();
    let limits = RecoveryLimits {
        scan_groups: 2,
        ..RecoveryLimits::default()
    };
    let expected = RecoveryError::LimitExceeded {
        resource: RecoveryResource::ScanGroups,
        limit: 2,
        observed: 3,
    };
    for diagnose in [true, false] {
        let mut sim = Simulator::reopen(base.clone());
        let err = if diagnose {
            journal::fsck_volume(
                &mut sim,
                &mut p.scratch,
                &mut p.images,
                p.banks[0].storage(),
                limits,
                |_| panic!("partial report"),
            )
        } else {
            journal::inspect_volume(
                &mut sim,
                &mut p.scratch,
                &mut p.images,
                p.banks[0].storage(),
                limits,
                |_| panic!("partial report"),
            )
        }
        .unwrap_err();
        assert_eq!(err.source, expected);
        assert_eq!(err.group, None);
        assert_eq!(sim.trace(), [Capacity, Read(0), Read(1)]);
    }
    for action in [
        Action::Header,
        Action::Replay { group: Some(2) },
        Action::Catalog { group: Some(3) },
    ] {
        let mut sim = Simulator::reopen(base.clone());
        let mut spare = ZERO;
        let mut buffers = repair::Buffers {
            scratch: &mut p.scratch,
            spare: &mut spare,
            images: &mut p.images,
            storage: p.banks[0].storage(),
            limits,
        };
        assert!(
            matches!(buffers.apply(&mut sim,action),Err(repair::Error::Check(err)) if err.source==expected)
        );
        assert_eq!(sim.trace(), [Capacity, Read(0), Read(1)]);
        assert_eq!(sim.into_durable(), base);
    }
    let mut seen = 0;
    let mut sim = Simulator::reopen(base);
    journal::fsck_volume(
        &mut sim,
        &mut p.scratch,
        &mut p.images,
        p.banks[0].storage(),
        RecoveryLimits {
            scan_groups: 3,
            ..limits
        },
        |_| seen += 1,
    )
    .unwrap();
    assert_eq!(seen, 3);
    reads_only(&sim);
}

#[test]
fn grouped_page_budget_applies_to_inherited_and_logged_pages_before_redo() {
    let source = seed();
    for (image, id) in [
        (source.clone(), 2),
        (pending(&source, 2), 2),
        (pending(&source, 3), 3),
    ] {
        let mut sim = Simulator::reopen(image.clone());
        let mut p = pool();
        let mut handles = HandleTable::<1>::default();
        let limits = RecoveryLimits {
            catalog_pages: 0,
            ..RecoveryLimits::default()
        };
        assert_eq!(
            GroupFs::reopen_group_with_policy(
                &mut sim,
                id,
                p.storage(),
                &mut handles,
                limits,
                |_, _| false
            )
            .err(),
            Some(Error::Recovery(RecoveryError::LimitExceeded {
                resource: RecoveryResource::CatalogPages,
                limit: 0,
                observed: 1
            }))
        );
        reads_only(&sim);
        assert!(!sim.trace().contains(&Read(if id == 2 { 35 } else { 56 })));
        assert_eq!(sim.into_durable(), image);
        let mut sim = Simulator::reopen(image);
        GroupFs::reopen_group_with_policy(
            &mut sim,
            id,
            p.storage(),
            &mut handles,
            RecoveryLimits {
                catalog_pages: 1,
                ..limits
            },
            |_, _| true,
        )
        .unwrap();
        assert!(check(&sim.into_durable()).is_ok());
    }
}

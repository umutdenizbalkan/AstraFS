// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use super::{
    B, Error, FileSystem, HandleTable, ID, MISSING, Pool, ROOT, Read as ReadOnly, ReadWrite,
};
use astrafs_core::journal::{JournalError, JournalState, Phase};
use astrafs_simulator::{
    Edge::{After, Before},
    Fault, Image,
    Operation::{self, Capacity, Flush, Read, Write},
    SimError, Simulator,
};

const OPEN: [Operation; 6] = [Capacity, Read(0), Read(1), Read(2), Read(3), Read(9)];
const OLD: [u8; 2 * B] = [0x5a; 2 * B];

fn seed() -> Image {
    let mut sim = Simulator::new(20).unwrap();
    let mut pool = Pool::<5>::default();
    let mut table = HandleTable::<2>::default();
    let mut fs = FileSystem::format(&mut sim, ID, pool.storage(), &mut table).unwrap();
    let src = fs.create(ROOT, b"a", ReadWrite).unwrap();
    fs.write(src, &OLD).unwrap();
    let dst = fs.create(ROOT, b"b", ReadWrite).unwrap();
    fs.write(dst, b"old").unwrap();
    assert_eq!(fs.state(), JournalState::Clean { sequence: 5 });
    assert!(!sim.trace().iter().any(|op| matches!(op, Read(_))));
    sim.into_durable()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Overwrite,
    Extend,
    Replace,
    Unlink,
    Truncate,
    Create,
}

impl Change {
    fn trace(self) -> &'static [Operation] {
        match self {
            Self::Overwrite => &[
                Read(10),
                Read(11),
                Flush,
                Write(4),
                Write(5),
                Write(6),
                Flush,
                Write(3),
                Flush,
                Write(10),
                Write(11),
                Write(9),
                Flush,
                Write(2),
                Flush,
            ],
            Self::Extend => &[
                Read(11),
                Flush,
                Write(4),
                Write(5),
                Write(6),
                Flush,
                Write(3),
                Flush,
                Write(11),
                Write(13),
                Write(9),
                Flush,
                Write(2),
                Flush,
            ],
            _ => &[
                Flush,
                Write(4),
                Flush,
                Write(3),
                Flush,
                Write(9),
                Flush,
                Write(2),
                Flush,
            ],
        }
    }

    fn apply(self, sim: &mut Simulator, fault: Option<(usize, Fault)>) {
        let mut pool = Pool::<5>::default();
        let mut table = HandleTable::<3>::default();
        if let Some((pos, f)) = fault {
            sim.inject_at(OPEN.len() + pos, f).unwrap();
        }
        let mut fs = FileSystem::reopen(sim, pool.storage(), &mut table).unwrap();
        let src = fs.open(ROOT, b"a", ReadWrite).unwrap();
        let dst = fs.open(ROOT, b"b", ReadOnly).unwrap();
        let result = match self {
            Self::Overwrite => fs.write_at(src, (B - 2) as u64, b"abcd").map(|_| ()),
            Self::Extend => fs.write_at(src, (2 * B - 2) as u64, b"abcd").map(|_| ()),
            Self::Replace => fs.rename(ROOT, b"a", ROOT, b"b"),
            Self::Unlink => fs.unlink(ROOT, b"b"),
            Self::Truncate => fs.truncate(src, 3),
            Self::Create => fs.create(ROOT, b"c", ReadWrite).map(|_| ()),
        };
        let expected = if let Some((pos, f)) = fault {
            let source = if matches!(f, Fault::Io(_)) {
                SimError::InjectedIo
            } else {
                SimError::PowerLoss
            };
            let JournalState::ReopenRequired { phase } = fs.state() else {
                panic!("unpoisoned session {self:?} {fault:?}: {result:?}")
            };
            assert_eq!(
                result,
                Err(Error::Journal(JournalError::Io { phase, source }))
            );
            let blocked = Error::Journal(JournalError::ReopenRequired);
            assert_eq!(fs.stat(dst), Err(blocked));
            assert_eq!(fs.lookup(ROOT, b"a"), Err(blocked));
            assert_eq!(fs.read(src, &mut [0]), Err(blocked));
            assert_eq!(fs.write(src, b"x"), Err(blocked));
            assert_eq!(fs.sync(), Err(blocked));
            &self.trace()[..=pos]
        } else {
            result.unwrap();
            assert_eq!(fs.state(), JournalState::Clean { sequence: 6 });
            self.trace()
        };
        assert_eq!(&sim.trace()[..OPEN.len()], &OPEN);
        assert_eq!(&sim.trace()[OPEN.len()..], expected);
    }

    fn check(self, image: Image, committed: bool) {
        let mut sim = Simulator::reopen(image);
        let mut pool = Pool::<5>::default();
        let mut table = HandleTable::<3>::default();
        let mut fs = FileSystem::reopen(&mut sim, pool.storage(), &mut table).unwrap();
        let changed = |op| committed && self == op;
        assert_eq!(
            fs.state(),
            JournalState::Clean {
                sequence: 5 + u64::from(committed)
            }
        );
        let name = if changed(Self::Replace) {
            assert_eq!(fs.lookup(ROOT, b"a"), Err(MISSING));
            b"b"
        } else {
            b"a"
        };
        let file = fs.open(ROOT, name, ReadOnly).unwrap();
        assert_eq!(fs.stat(file).unwrap().id.get(), 2);
        let mut expected = OLD.to_vec();
        let mut free = 7;
        if changed(Self::Overwrite) {
            expected[B - 2..B + 2].copy_from_slice(b"abcd");
        } else if changed(Self::Extend) {
            expected.truncate(2 * B - 2);
            expected.extend_from_slice(b"abcd");
            free -= 1;
        } else if changed(Self::Truncate) {
            expected.truncate(3);
            free += 1;
        }
        let mut actual = [0; 2 * B + 4];
        assert_eq!(fs.read(file, &mut actual), Ok(expected.len()));
        assert_eq!(&actual[..expected.len()], expected);
        if changed(Self::Unlink) {
            assert_eq!(fs.lookup(ROOT, b"b"), Err(MISSING));
            free += 1;
        } else if changed(Self::Replace) {
            free += 1;
        } else {
            let other = fs.open(ROOT, b"b", ReadOnly).unwrap();
            assert_eq!(fs.stat(other).unwrap().id.get(), 3);
            assert_eq!(fs.read(other, &mut actual), Ok(3));
            assert_eq!(&actual[..3], b"old");
        }
        if changed(Self::Create) {
            let new = fs.open(ROOT, b"c", ReadOnly).unwrap();
            assert_eq!(fs.stat(new).unwrap().size_bytes, 0);
        } else {
            assert_eq!(fs.lookup(ROOT, b"c"), Err(MISSING));
        }
        assert_eq!(fs.free_blocks(), Ok(free));
    }
}

fn exercise(op: Change) {
    let image = seed();
    let mut sim = Simulator::reopen(image.clone());
    op.apply(&mut sim, None);
    op.check(sim.into_durable(), true);

    let trace = op.trace();
    let descriptor = trace.iter().position(|&step| step == Write(3)).unwrap();
    let publish = descriptor + 1;
    assert_eq!(trace[publish], Flush);
    for (i, step) in trace.iter().enumerate() {
        let run = |fault, committed| {
            let mut sim = Simulator::reopen(image.clone());
            op.apply(&mut sim, Some((i, fault)));
            op.check(sim.into_durable(), committed);
        };
        for edge in [Before, After] {
            let committed = i > publish || (i == publish && edge == After);
            run(Fault::Io(edge), committed);
            run(Fault::PowerCut(edge), committed);
        }
        if matches!(step, Write(_)) {
            // Boundary samples include the CRC field and a fully persisted
            // descriptor with a lost acknowledgement. CORE5 sweeps all prefixes.
            for n in [0, 1, 2, 16, 96, 512, 2048, B - 4, B - 2, B - 1, B] {
                run(
                    Fault::Tear(n),
                    i > descriptor || (i == descriptor && n == B),
                );
            }
        }
    }
}

#[test]
fn data_only_overwrite_includes_the_current_catalog() {
    exercise(Change::Overwrite);
}

#[test]
fn allocating_extension_never_exposes_a_partial_range() {
    exercise(Change::Extend);
}

#[test]
fn namespace_and_truncate_commit_as_a_unit() {
    for change in [
        Change::Create,
        Change::Replace,
        Change::Unlink,
        Change::Truncate,
    ] {
        exercise(change);
    }
}

#[test]
fn read_and_sync_failures_invalidate_the_session() {
    let image = seed();
    for phase in [Phase::Read, Phase::Sync] {
        for fault in [
            Fault::Io(Before),
            Fault::Io(After),
            Fault::PowerCut(Before),
            Fault::PowerCut(After),
        ] {
            let mut sim = Simulator::reopen(image.clone());
            sim.inject_at(OPEN.len(), fault).unwrap();
            let mut pool = Pool::<5>::default();
            let mut table = HandleTable::<1>::default();
            let mut fs = FileSystem::reopen(&mut sim, pool.storage(), &mut table).unwrap();
            let file = fs.open(ROOT, b"a", ReadOnly).unwrap();
            let result = if phase == Phase::Read {
                fs.read(file, &mut [0; 32]).map(|_| ())
            } else {
                fs.fsync(file)
            };
            assert!(
                matches!(result, Err(Error::Journal(JournalError::Io { phase: p, .. })) if p == phase)
            );
            assert_eq!(fs.state(), JournalState::ReopenRequired { phase });
            assert_eq!(
                fs.close(file),
                Err(Error::Journal(JournalError::ReopenRequired))
            );
            assert_eq!(sim.into_durable(), image);
        }
    }
}

#[test]
fn initial_catalog_is_missing_or_a_complete_empty_root() {
    use astrafs_core::{CatalogError, RecoveryError};
    // CORE5 initialization ends at operation 7. Then comes the root transaction.
    let steps = [
        Write(4),
        Flush,
        Write(3),
        Flush,
        Write(9),
        Flush,
        Write(2),
        Flush,
    ];
    for (index, step) in steps.iter().enumerate() {
        let attempt = |fault, committed| {
            let mut sim = Simulator::new(20).unwrap();
            let mut pool = Pool::<5>::default();
            let mut table = HandleTable::<1>::default();
            sim.inject_at(8 + index, fault).unwrap();
            assert!(matches!(
                FileSystem::format(&mut sim, ID, pool.storage(), &mut table),
                Err(Error::Journal(JournalError::Io { .. }))
            ));
            assert_eq!(&sim.trace()[8..], &steps[..=index]);
            let mut sim = Simulator::reopen(sim.into_durable());
            let result = FileSystem::reopen(&mut sim, pool.storage(), &mut table);
            if committed {
                let fs = result.unwrap();
                assert_eq!(fs.state(), JournalState::Clean { sequence: 1 });
                assert_eq!(fs.entries(ROOT).unwrap().count(), 0);
                assert_eq!(fs.free_blocks(), Ok(10));
            } else {
                assert!(matches!(
                    result,
                    Err(Error::Recovery(RecoveryError::Catalog(
                        CatalogError::Missing
                    )))
                ));
                assert_eq!(sim.trace(), OPEN);
            }
        };
        for edge in [Before, After] {
            let committed = index > 3 || (index == 3 && edge == After);
            attempt(Fault::Io(edge), committed);
            attempt(Fault::PowerCut(edge), committed);
        }
        if matches!(step, Write(_)) {
            for n in [0, 1, B - 1, B] {
                attempt(Fault::Tear(n), index > 2 || (index == 2 && n == B));
            }
        }
    }
}

#[test]
fn live_reopen_fences_a_visible_commit_after_lost_acknowledgement() {
    let mut sim = Simulator::reopen(seed());
    let op = Change::Overwrite;
    let descriptor = op
        .trace()
        .iter()
        .position(|&step| step == Write(3))
        .unwrap();
    op.apply(&mut sim, Some((descriptor, Fault::Io(After))));
    // Without a power cut the device still sees the unflushed descriptor.
    let mut pool = Pool::<5>::default();
    let mut table = HandleTable::<1>::default();
    let mut fs = FileSystem::reopen(&mut sim, pool.storage(), &mut table).unwrap();
    assert_eq!(fs.state(), JournalState::Clean { sequence: 6 });
    let h = fs.open(ROOT, b"a", ReadWrite).unwrap();
    // A full overwrite requires no read of this data block.
    assert_eq!(fs.write(h, &OLD[..B]), Ok(B));
    assert!(!sim.trace()[OPEN.len() + descriptor + 1..].contains(&Read(10)));
    let mut sim = Simulator::reopen(sim.into_durable());
    let mut fs = FileSystem::reopen(&mut sim, pool.storage(), &mut table).unwrap();
    let h = fs.open(ROOT, b"a", ReadOnly).unwrap();
    let mut buf = [0; 4];
    assert_eq!(fs.read_at(h, (B - 2) as u64, &mut buf), Ok(4));
    assert_eq!(&buf, b"ZZcd");
}

// Extend changes two data blocks and the catalog. Select persistence at
// the flush itself so even later writes can survive ahead of earlier ones.
fn cut_extension(image: &Image, phase: Phase, sectors: &[(u64, u8)]) -> Image {
    let mut sim = Simulator::reopen(image.clone());
    let last_write = match phase {
        Phase::Log => Write(6),
        Phase::Publish => Write(3),
        Phase::Install => Write(9),
        Phase::Checkpoint => Write(2),
        _ => unreachable!(),
    };
    let trace = Change::Extend.trace();
    let at = trace.iter().position(|op| *op == last_write).unwrap() + 1;
    assert_eq!(trace[at], Flush);
    sim.inject_flush_cut_at(OPEN.len() + at, sectors).unwrap();
    let mut pool = Pool::<5>::default();
    let mut table = HandleTable::<1>::default();
    let mut fs = FileSystem::reopen(&mut sim, pool.storage(), &mut table).unwrap();
    let src = fs.open(ROOT, b"a", ReadWrite).unwrap();
    assert_eq!(
        fs.write_at(src, (2 * B - 2) as u64, b"abcd"),
        Err(Error::Journal(JournalError::Io {
            phase,
            source: SimError::PowerLoss
        }))
    );
    assert_eq!(fs.state(), JournalState::ReopenRequired { phase });
    assert_eq!(&sim.trace()[OPEN.len()..], &trace[..=at]);
    sim.into_durable()
}

#[test]
fn every_block_subset_and_rotated_sector_masks_at_log_and_home_flushes() {
    let image = seed();
    for (phase, blocks) in [(Phase::Log, [4, 5, 6]), (Phase::Install, [11, 13, 9])] {
        let run = |masks: [u8; 3]| {
            let sectors = std::array::from_fn::<_, 3, _>(|i| (blocks[i], masks[i]));
            let cut = cut_extension(&image, phase, &sectors);
            Change::Extend.check(cut, phase == Phase::Install);
        };
        for subset in 0..8 {
            run(std::array::from_fn(|i| {
                if subset & (1 << i) != 0 { 255 } else { 0 }
            }));
        }
        for mask in 0..=u8::MAX {
            run([mask, mask.rotate_left(3), !mask]);
        }
    }
}

#[test]
fn control_sector_subsets_recover_or_refuse_without_writes() {
    use astrafs_core::journal::RecordError;
    let image = seed();
    for (phase, block) in [(Phase::Publish, 3), (Phase::Checkpoint, 2)] {
        for mask in 0..=u8::MAX {
            let cut = cut_extension(&image, phase, &[(block, mask)]);
            // In this three-entry transaction the changed fields are all
            // in sector 0 and the checksum and final tag are in sector 7.
            if mask & 0x81 == 0x80 {
                let mut sim = Simulator::reopen(cut);
                let mut pool = Pool::<5>::default();
                let mut table = HandleTable::<1>::default();
                let result = FileSystem::reopen(&mut sim, pool.storage(), &mut table);
                assert_eq!(
                    result.err(),
                    Some(Error::Journal(JournalError::InvalidRecord(
                        RecordError::Conflict
                    )))
                );
                assert_eq!(sim.trace(), &OPEN[..5]);
            } else {
                let committed = phase == Phase::Checkpoint || mask & 0x81 == 0x81;
                Change::Extend.check(cut, committed);
            }
        }
    }
}

#[test]
fn repeated_partial_home_flushes_keep_the_committed_redo_available() {
    use astrafs_core::RecoveryError;
    let mut cut = cut_extension(&seed(), Phase::Install, &[(9, 0xff)]);
    let replay = [
        Capacity,
        Read(0),
        Read(1),
        Read(2),
        Read(3),
        Read(3),
        Read(4),
        Read(5),
        Read(6),
        Flush,
        Write(11),
        Write(13),
        Write(9),
        Flush,
    ];
    for mask in [0x02, 0x40, 0x55, 0xaa, 0xff] {
        let mut sim = Simulator::reopen(cut);
        sim.inject_flush_cut_at(replay.len() - 1, &[(11, mask), (13, !mask), (9, mask)])
            .unwrap();
        let mut pool = Pool::<5>::default();
        let mut table = HandleTable::<1>::default();
        let result = FileSystem::reopen(&mut sim, pool.storage(), &mut table);
        assert_eq!(
            result.err(),
            Some(Error::Recovery(RecoveryError::Journal(JournalError::Io {
                phase: Phase::Install,
                source: SimError::PowerLoss,
            })))
        );
        assert_eq!(sim.trace(), replay);
        cut = sim.into_durable();
        Change::Extend.check(cut.clone(), true);
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Every run starts from a real, checkpointed CORE4 catalog and file.
//! Only stable device bytes cross the crash boundary.

use Operation::{Capacity, Flush, Read, Write};
use astrafs_core::{
    BLOCK_SIZE, Block, DirEntry, Extent, FileExtent, InodeId, InodeSlot, Mapping, Metadata,
    MetadataError, RecoveryError, RecoveryStorage, TreePage,
    journal::{BlockKind, Journal, JournalError, JournalState, Phase},
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};

type Session<'a> = Journal<'a, Simulator>;
type Error = JournalError<SimError>;
const ROOT: InodeId = InodeId::ROOT;
const OLD: [Block; 2] = [[0x11; BLOCK_SIZE], [0x22; BLOCK_SIZE]];
const NEW: [Block; 2] = [[0x33; BLOCK_SIZE], [0x44; BLOCK_SIZE]];
const OPEN: [Operation; 5] = [Capacity, Read(0), Read(1), Read(2), Read(3)];
const COMMIT: [Operation; 13] = [
    Flush,
    Write(4),
    Write(5),
    Write(6),
    Flush,
    Write(3),
    Flush,
    Write(7),
    Write(8),
    Write(9),
    Flush,
    Write(2),
    Flush,
];
const REDO: [Operation; 11] = [
    Read(3),
    Read(4),
    Read(5),
    Read(6),
    Flush,
    Write(7),
    Write(8),
    Write(9),
    Flush,
    Write(2),
    Flush,
];

#[derive(Default)]
struct Pool {
    pages: [TreePage<u64, 4>; 3],
    slots: [InodeSlot; 4],
    names: [Option<DirEntry>; 4],
    runs: [Option<FileExtent>; 4],
    free: [Option<Extent>; 4],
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

fn check_namespace(fs: &Metadata<'_, 4>, committed: bool) {
    let file = InodeId::new(2).unwrap();
    let b = BLOCK_SIZE as u64;
    let start = if committed { b } else { 0 };
    assert_eq!(fs.inode_count(), 2);
    assert_eq!(fs.inode(file).unwrap().size_bytes, start + 2 * b);
    assert_eq!(fs.inode(file).unwrap().allocated_blocks, 2);
    assert_eq!(fs.inode(file).unwrap().links, if committed { 2 } else { 1 });
    if committed {
        assert_eq!(fs.lookup(ROOT, b"copy"), Ok(file));
        assert_eq!(fs.lookup(ROOT, b"new"), Ok(file));
        assert_eq!(fs.lookup(ROOT, b"old"), Err(MetadataError::EntryNotFound));
        assert_eq!(fs.map_offset(file, 0), Ok(Mapping::Hole { bytes: b }));
    } else {
        assert_eq!(fs.lookup(ROOT, b"old"), Ok(file));
        assert_eq!(fs.lookup(ROOT, b"new"), Err(MetadataError::EntryNotFound));
        assert_eq!(fs.lookup(ROOT, b"copy"), Err(MetadataError::EntryNotFound));
    }
    assert_eq!(
        fs.map_offset(file, start),
        Ok(Mapping::Data {
            device_offset: 8 * b,
            bytes: 2 * b
        })
    );
    assert_eq!(fs.map_offset(file, start + 2 * b), Ok(Mapping::Eof));
    assert!(
        fs.free_space()
            .free_extents()
            .map(|e| e.start()..e.end())
            .eq(core::iter::once(10..12))
    );
}

fn apply(
    journal: &mut Session<'_>,
    state: &Metadata<'_, 4>,
    bytes: &[Block; 2],
    catalog: &mut Block,
) -> Result<u64, Error> {
    let mut slots = [None; 3];
    let mut tx = journal.begin(&mut slots)?;
    tx.stage_catalog(state, catalog)?;
    tx.stage(BlockKind::Data, 8, &bytes[0])?;
    tx.stage(BlockKind::Data, 9, &bytes[1])?;
    tx.commit(&mut [0; BLOCK_SIZE])
}

struct Case<'a> {
    initial: Image,
    draft: Metadata<'a, 4>,
    old: Block,
    new: Block,
}

impl<'a> Case<'a> {
    fn new(pool: &'a mut Pool) -> Self {
        let mut sim = Simulator::new(12).unwrap();
        let mut scratch = [0; BLOCK_SIZE];
        let mut journal = Journal::format(&mut sim, [0x85; 16], 3, 1, &mut scratch).unwrap();
        let layout = journal.layout();
        let mut base = Pool::default();
        let mut live = Metadata::for_empty_group(
            layout,
            &mut base.pages,
            &mut base.slots,
            &mut base.names,
            &mut base.runs,
            &mut base.free,
        )
        .unwrap();
        assert_eq!(live.free_space().free_blocks(), 4);
        let id = live.create_file(ROOT, b"old").unwrap();
        let plan = live.prepare_allocation(id, 0, 2, 1).unwrap();
        assert_eq!(plan.extent().start(), 8);
        plan.publish().unwrap();
        let mut old = [0; BLOCK_SIZE];
        assert_eq!(apply(&mut journal, &live, &OLD, &mut old), Ok(1));

        let mut draft = live
            .draft(
                &mut pool.pages,
                &mut pool.slots,
                &mut pool.names,
                &mut pool.runs,
                &mut pool.free,
            )
            .unwrap();
        draft.move_entry(ROOT, b"old", ROOT, b"new").unwrap();
        draft.link(ROOT, b"copy", id).unwrap();
        draft.resize(id, 0, &mut []).unwrap();
        let plan = draft.prepare_allocation(id, 1, 2, 1).unwrap();
        assert_eq!(plan.extent().start(), 8);
        plan.publish().unwrap();
        assert_eq!(live.lookup(ROOT, b"old"), Ok(id));
        assert_eq!(live.inode(id).unwrap().links, 1);
        assert_eq!(live.inode(id).unwrap().size_bytes, 8192);
        assert_eq!(draft.inode(id).unwrap().links, 2);
        assert_eq!(draft.inode(id).unwrap().size_bytes, 12288);

        let initial = sim.into_durable();
        let mut sim = Simulator::reopen(initial.clone());
        let mut journal = Journal::open(&mut sim, &mut scratch).unwrap();
        let mut new = [0; BLOCK_SIZE];
        assert_eq!(apply(&mut journal, &draft, &NEW, &mut new), Ok(2));
        assert_eq!(journal.state(), JournalState::Clean { sequence: 2 });
        assert_eq!(sim.trace(), [OPEN.as_slice(), &COMMIT].concat());
        assert_ne!(old, new);
        let case = Self {
            initial,
            draft,
            old,
            new,
        };
        case.check(sim.into_durable(), true);
        case
    }

    fn interrupt(&self, step: usize, fault: Fault) -> Simulator {
        let mut sim = Simulator::reopen(self.initial.clone());
        sim.inject_at(OPEN.len() + step, fault).unwrap();
        let mut journal = Journal::open(&mut sim, &mut [0; BLOCK_SIZE]).unwrap();
        let phase = match step {
            0 => Phase::Fence,
            1..=4 => Phase::Log,
            5..=6 => Phase::Publish,
            7..=10 => Phase::Install,
            _ => Phase::Checkpoint,
        };
        let source = if matches!(fault, Fault::Io(_)) {
            SimError::InjectedIo
        } else {
            SimError::PowerLoss
        };
        assert_eq!(
            apply(&mut journal, &self.draft, &NEW, &mut [0; BLOCK_SIZE]),
            Err(Error::Io { phase, source })
        );
        assert_eq!(journal.state(), JournalState::ReopenRequired { phase });
        assert!(matches!(journal.begin(&mut []), Err(Error::ReopenRequired)));
        assert_eq!(
            journal.read_home(7, &mut [0; BLOCK_SIZE]),
            Err(Error::ReopenRequired)
        );
        assert_eq!(&sim.trace()[OPEN.len()..], &COMMIT[..=step]);
        sim
    }

    fn check(&self, image: Image, committed: bool) {
        let mut sim = Simulator::reopen(image);
        let mut scratch = [0; BLOCK_SIZE];
        let mut journal = Journal::open(&mut sim, &mut scratch).unwrap();
        let sequence = if committed { 2 } else { 1 };
        if let JournalState::Committed {
            sequence: seq,
            count,
        } = journal.state()
        {
            assert!(committed);
            assert_eq!((seq, count), (2, 3));
            assert_eq!(
                journal.read_home(7, &mut scratch),
                Err(Error::ReplayRequired)
            );
            assert!(matches!(journal.begin(&mut []), Err(Error::ReplayRequired)));
        }
        let mut pool = Pool::default();
        let live = journal
            .recover(&mut scratch, &mut [[0; BLOCK_SIZE]; 3], pool.storage())
            .unwrap();
        check_namespace(&live, committed);
        assert_eq!(journal.state(), JournalState::Clean { sequence });
        // Discard even the replay session. Neither its pending writes nor
        // its in-memory Clean state may be used to satisfy these checks.
        let mut sim = Simulator::reopen(sim.into_durable());
        let mut journal = Journal::open(&mut sim, &mut scratch).unwrap();
        assert_eq!(journal.state(), JournalState::Clean { sequence });
        assert_eq!(journal.replay(&mut scratch, &mut []), Ok(None));
        let mut recovered = Pool::default();
        let live = journal
            .recover(&mut scratch, &mut [], recovered.storage())
            .unwrap();
        check_namespace(&live, committed);
        let (catalog, data) = if committed {
            (&self.new, &NEW)
        } else {
            (&self.old, &OLD)
        };
        for (home, expected) in [(7, catalog), (8, &data[0]), (9, &data[1])] {
            journal.read_home(home, &mut scratch).unwrap();
            assert_eq!(&scratch, expected, "mixed home block {home}");
        }
        journal.read_home(10, &mut scratch).unwrap();
        assert_eq!(scratch, [0; BLOCK_SIZE]);
        assert!(
            sim.trace()
                .iter()
                .all(|op| matches!(op, Capacity | Read(_)))
        );
    }
}

#[test]
fn every_commit_io_boundary_returns_the_entire_old_or_new_file() {
    let mut pool = Pool::default();
    let case = Case::new(&mut pool);
    for i in 0..COMMIT.len() {
        for edge in [Edge::Before, Edge::After] {
            for fault in [Fault::PowerCut(edge), Fault::Io(edge)] {
                let expected = i > 6 || (i == 6 && edge == Edge::After);
                case.check(case.interrupt(i, fault).into_durable(), expected);
            }
        }
    }
}

#[test]
fn every_write_prefix_including_both_control_transitions() {
    let mut pool = Pool::default();
    let case = Case::new(&mut pool);
    let mut cases = 0;
    for (i, op) in COMMIT.iter().enumerate() {
        if matches!(op, Write(_)) {
            for n in 0..=BLOCK_SIZE {
                let image = case.interrupt(i, Fault::Tear(n)).into_durable();
                // A completely persisted commit record can precede its flush.
                case.check(image, i > 5 || (i == 5 && n == BLOCK_SIZE));
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 32_776);
}

#[test]
fn interruption_during_replay_is_retryable_from_stable_bytes() {
    let mut pool = Pool::default();
    let case = Case::new(&mut pool);
    let log = case
        .interrupt(6, Fault::PowerCut(Edge::After))
        .into_durable();
    for (i, op) in REDO.iter().enumerate() {
        let mut faults = vec![
            Fault::PowerCut(Edge::Before),
            Fault::PowerCut(Edge::After),
            Fault::Io(Edge::Before),
            Fault::Io(Edge::After),
        ];
        if matches!(op, Write(_)) {
            faults.extend([0, 1, 2048, 4095, 4096].map(Fault::Tear));
        }
        for fault in faults {
            let mut sim = Simulator::reopen(log.clone());
            sim.inject_at(OPEN.len() + i, fault).unwrap();
            let mut scratch = [0; BLOCK_SIZE];
            let mut journal = Journal::open(&mut sim, &mut scratch).unwrap();
            assert_eq!(
                journal.replay(&mut scratch, &mut [[0; BLOCK_SIZE]; 2]),
                Err(Error::ScratchTooSmall { required: 3 })
            );
            let mut recovered = Pool::default();
            assert!(matches!(
                journal.recover(&mut scratch, &mut [[0; BLOCK_SIZE]; 3], recovered.storage()),
                Err(RecoveryError::Journal(Error::Io { .. }))
            ));
            assert_eq!(&sim.trace()[OPEN.len()..], &REDO[..=i]);
            case.check(sim.into_durable(), true);
        }
    }
}

#[test]
fn volatile_commit_or_checkpoint_must_be_fenced_on_live_reopen() {
    let mut pool = Pool::default();
    let case = Case::new(&mut pool);

    // A lost acknowledgement left a volatile commit. Tear the first home
    // write on replay. Only a preceding barrier can guarantee durable redo.
    let mut sim = case.interrupt(5, Fault::Io(Edge::After));
    let at = sim.trace().len() + OPEN.len();
    sim.inject_at(at + 5, Fault::Tear(40)).unwrap();
    let mut scratch = [0; BLOCK_SIZE];
    let mut journal = Journal::open(&mut sim, &mut scratch).unwrap();
    assert!(
        journal
            .replay(&mut scratch, &mut [[0; BLOCK_SIZE]; 3])
            .is_err()
    );
    assert_eq!(&sim.trace()[at..], &REDO[..=5]);
    case.check(sim.into_durable(), true);

    // A volatile checkpoint appears clean. Tear a reused log slot. The
    // checkpoint must reach stable storage before that slot gets touched.
    let mut sim = case.interrupt(11, Fault::Io(Edge::After));
    let at = sim.trace().len() + OPEN.len();
    sim.inject_at(at + 1, Fault::Tear(111)).unwrap();
    let mut journal = Journal::open(&mut sim, &mut scratch).unwrap();
    assert_eq!(journal.state(), JournalState::Clean { sequence: 2 });
    assert!(apply(&mut journal, &case.draft, &OLD, &mut scratch).is_err());
    assert_eq!(&sim.trace()[at..], &COMMIT[..=1]);
    case.check(sim.into_durable(), true);
}

#[test]
fn a_torn_commit_can_be_replaced_by_a_shorter_transaction() {
    let mut pool = Pool::default();
    let case = Case::new(&mut pool);
    for prefix in [1, 15, 59, 85, 4095] {
        let mut image = case.interrupt(5, Fault::Tear(prefix)).into_durable();
        // Another torn attempt may have a shorter prefix than the first.
        for n in [24, 1, BLOCK_SIZE] {
            let mut sim = Simulator::reopen(image);
            // Open, fence, log one block, flush, publish.
            sim.inject_at(OPEN.len() + 3, Fault::Tear(n)).unwrap();
            let mut scratch = [0; BLOCK_SIZE];
            let mut j = Journal::open(&mut sim, &mut scratch).unwrap();
            assert_eq!(j.state(), JournalState::Clean { sequence: 1 });
            let mut slots = [None];
            let mut tx = j.begin(&mut slots).unwrap();
            tx.stage(BlockKind::Data, 10, &NEW[0]).unwrap();
            assert_eq!(
                tx.commit(&mut scratch),
                Err(Error::Io {
                    phase: Phase::Publish,
                    source: SimError::PowerLoss
                })
            );
            image = sim.into_durable();
        }
        let mut sim = Simulator::reopen(image);
        let mut scratch = [0; BLOCK_SIZE];
        let mut j = Journal::open(&mut sim, &mut scratch).unwrap();
        assert_eq!(j.replay(&mut scratch, &mut [[0; BLOCK_SIZE]]), Ok(Some(2)));
        for (home, expected) in [(7, &case.old), (8, &OLD[0]), (9, &OLD[1]), (10, &NEW[0])] {
            j.read_home(home, &mut scratch).unwrap();
            assert_eq!(&scratch, expected);
        }
    }
}

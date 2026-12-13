// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use astrafs_core::{
    BLOCK_SIZE, Block, BlockDevice, Error as VolumeError, Geometry, InodeId, InodeSlot, Metadata,
    ReadBlocks, TreePage, format,
    journal::{
        BlockKind::{Data, Metadata as Meta},
        Journal, JournalError as Error, JournalState, MAX_UPDATES, Phase, RecordError,
    },
};
use astrafs_simulator::{Edge, Fault, Operation, SimError, Simulator};

const A: Block = [0x11; BLOCK_SIZE];
const B: Block = [0x22; BLOCK_SIZE];

fn blank() -> Block {
    [0; BLOCK_SIZE]
}

fn fetch(sim: &mut Simulator, home: u64) -> Block {
    let mut out = blank();
    sim.read(home, &mut out).unwrap();
    out
}

// Independent bitwise Castagnoli oracle, no production lookup table.
fn crc(bytes: &[u8]) -> [u8; 4] {
    let mut value = u32::MAX;
    for &byte in bytes {
        value ^= u32::from(byte);
        for _ in 0..8 {
            value = (value >> 1) ^ ((value & 1) * 0x82f6_3b78);
        }
    }
    (!value).to_le_bytes()
}

fn seal(block: &mut Block) {
    let checksum = crc(&block[..4091]);
    block[4091..4095].copy_from_slice(&checksum);
}

fn seed() -> Simulator {
    let mut sim = Simulator::new(16).unwrap();
    let mut journal = Journal::format(&mut sim, [7; 16], 2, 2, &mut blank()).unwrap();
    let mut slots = [None; 2];
    let mut tx = journal.begin(&mut slots).unwrap();
    tx.stage(Data, 15, &A).unwrap();
    tx.stage(Meta, 7, &B).unwrap();
    assert_eq!(tx.commit(&mut blank()), Ok(1));
    sim
}

#[test]
fn format_validates_capacity_and_claim_before_writing() {
    let mut sim = Simulator::new(7).unwrap();
    for (slots, metadata) in [
        (0, 1),
        (MAX_UPDATES + 1, 1),
        (usize::MAX, 1),
        (1, 0),
        (1, 2),
        (1, u64::MAX),
    ] {
        assert!(matches!(
            Journal::format(&mut sim, [1; 16], slots, metadata, &mut blank()),
            Err(Error::InvalidLayout)
        ));
    }
    assert!(sim.trace().iter().all(|op| *op == Operation::Capacity));
    let journal = Journal::format(&mut sim, [2; 16], 1, 1, &mut blank()).unwrap();
    assert_eq!(journal.layout().metadata_range(), 5..6);
    assert_eq!(journal.layout().data_range(), 6..7);
    assert!(matches!(
        Journal::format(&mut sim, [1; 16], 1, 1, &mut blank()),
        Err(Error::Volume(VolumeError::NotFresh))
    ));
    let mut plain = Simulator::new(7).unwrap();
    format(&mut plain, [1; 16], &mut blank()).unwrap();
    assert!(matches!(
        Journal::open(&mut plain, &mut blank()),
        Err(Error::InvalidRecord(_))
    ));
}

#[test]
fn initialization_faults_never_authorize_a_partial_journal() {
    for i in 1..8 {
        for edge in [Edge::Before, Edge::After] {
            for fault in [Fault::PowerCut(edge), Fault::Io(edge)] {
                let mut sim = Simulator::new(9).unwrap();
                sim.inject_at(i, fault).unwrap();
                assert!(Journal::format(&mut sim, [8; 16], 2, 1, &mut blank()).is_err());
                let mut sim = Simulator::reopen(sim.into_durable());
                let opened = Journal::open(&mut sim, &mut blank());
                assert_eq!(opened.is_ok(), i == 7 && edge == Edge::After);
                assert!(
                    sim.trace()
                        .iter()
                        .all(|op| matches!(op, Operation::Capacity | Operation::Read(_)))
                );
            }
        }
    }
}

#[test]
fn aborted_or_invalid_staging_changes_nothing_and_cannot_commit_a_prefix() {
    let mut sim = seed();
    let before = sim.trace().len();
    let mut j = Journal::open(&mut sim, &mut blank()).unwrap();
    let mut slots = [None; 3];
    assert_eq!(
        j.begin(&mut slots).unwrap().commit(&mut blank()),
        Err(Error::Empty)
    );
    for (kind, home) in [
        (Meta, 0),
        (Meta, 1),
        (Data, 2),
        (Meta, 3),
        (Data, 4),
        (Meta, 5),
        (Data, 6),
        (Data, 7),
        (Meta, 8),
        (Data, 16),
        (Data, u64::MAX),
    ] {
        let mut tx = j.begin(&mut slots).unwrap();
        tx.stage(Data, 9, &B).unwrap();
        assert_eq!(tx.stage(kind, home, &A), Err(Error::InvalidTarget(home)));
        assert_eq!(tx.stage(Data, 12, &A), Err(Error::Aborted));
        assert_eq!(tx.commit(&mut blank()), Err(Error::Aborted));
    }
    for cap in [1, 3] {
        let mut tx = j.begin(&mut slots[..cap]).unwrap();
        tx.stage(Data, 9, &A).unwrap();
        if cap > 1 {
            tx.stage(Meta, 6, &B).unwrap()
        }
        assert_eq!(tx.stage(Data, 10, &B), Err(Error::Full));
        assert_eq!(tx.commit(&mut blank()), Err(Error::Aborted));
    }
    let mut tx = j.begin(&mut slots).unwrap();
    tx.stage(Meta, 6, &A).unwrap();
    assert_eq!(tx.stage(Meta, 6, &B), Err(Error::DuplicateTarget(6)));
    tx.abort();
    {
        let mut tx = j.begin(&mut slots).unwrap();
        assert_eq!(tx.sequence(), 2);
        tx.stage(Data, 8, &B).unwrap();
    }
    assert_eq!(j.state(), JournalState::Clean { sequence: 1 });
    assert_eq!(j.read_home(4, &mut blank()), Err(Error::InvalidTarget(4)));
    assert_eq!(sim.trace().len(), before + 5);
}

#[test]
fn complete_descriptor_and_checkpoint_match_independent_bytes() {
    let mut sim = seed();
    let mut expected = blank();
    expected[0] = 0x5a;
    expected[1..8].copy_from_slice(b"AFSJRNL");
    expected[8] = 1;
    expected[10] = 3;
    expected[12] = 2;
    expected[14] = 2;
    expected[16..32].fill(7);
    expected[32] = 16;
    expected[40] = 1;
    expected[48] = 2;
    expected[56] = 1;
    expected[64] = 15;
    expected[72..76].copy_from_slice(&crc(&A));
    expected[76] = 2;
    expected[80] = 7;
    expected[88..92].copy_from_slice(&crc(&B));
    expected[92] = 1;
    expected[4095] = 0x5a;
    seal(&mut expected);
    assert_eq!(fetch(&mut sim, 3), expected);
    expected[10] = 2;
    expected[14] = 0;
    expected[64..96].fill(0);
    seal(&mut expected);
    assert_eq!(fetch(&mut sim, 2), expected);
    for (home, bytes) in [(4, A), (5, B), (7, B), (15, A)] {
        assert_eq!(fetch(&mut sim, home), bytes);
    }
}

#[test]
fn corrupt_or_impossible_records_fail_closed_even_with_valid_crc() {
    use RecordError::*;
    let mut sim = seed();
    let original = fetch(&mut sim, 3);
    let base = sim.into_durable();
    for (at, value, error) in [
        (1, 1, BadControl),
        (8, 4, UnsupportedVersion),
        (10, 2, BadControl),
        (11, 1, BadControl),
        (12, 0, BadLayout),
        (14, 255, BadControl),
        (14, 0, BadControl),
        (16, 3, WrongVolume),
        (32, 17, WrongVolume),
        (40, 3, WrongVolume),
        (48, 3, Conflict),
        (56, 5, Conflict),
        (64, 0, BadTarget),
        (64, 3, BadTarget),
        (64, 4, BadTarget),
        (64, 16, BadTarget),
        (76, 1, BadTarget),
        (76, 0, BadTarget),
        (77, 1, NonzeroReserved),
        (96, 1, NonzeroReserved),
        (4095, 0, BadControl),
    ] {
        let mut sim = Simulator::reopen(base.clone());
        let mut bad = original;
        bad[at] = value;
        seal(&mut bad);
        sim.write(3, &bad).unwrap();
        let before = sim.trace().len();
        assert_eq!(
            Journal::open(&mut sim, &mut blank()).err(),
            Some(Error::InvalidRecord(error)),
            "at {at}"
        );
        assert!(
            sim.trace()[before..]
                .iter()
                .all(|op| matches!(op, Operation::Capacity | Operation::Read(_)))
        );
    }
    let mut sim = Simulator::reopen(base);
    let mut bad = original;
    bad[80] = 15;
    bad[92] = 2;
    seal(&mut bad);
    sim.write(3, &bad).unwrap();
    assert_eq!(
        Journal::open(&mut sim, &mut blank()).err(),
        Some(Error::InvalidRecord(BadTarget))
    );
    bad[700] ^= 1;
    sim.write(3, &bad).unwrap();
    assert_eq!(
        Journal::open(&mut sim, &mut blank()).err(),
        Some(Error::InvalidRecord(BadChecksum))
    );
}

#[test]
fn last_payload_damage_stops_replay_before_the_first_home_write() {
    let mut sim = Simulator::new(16).unwrap();
    // Eight format operations, two log writes, flush, commit write, flush.
    sim.inject_at(12, Fault::PowerCut(Edge::After)).unwrap();
    let mut j = Journal::format(&mut sim, [7; 16], 2, 2, &mut blank()).unwrap();
    let mut slots = [None; 2];
    let mut tx = j.begin(&mut slots).unwrap();
    tx.stage(Data, 15, &A).unwrap();
    tx.stage(Meta, 7, &B).unwrap();
    assert_eq!(
        tx.commit(&mut blank()),
        Err(Error::Io {
            phase: Phase::Publish,
            source: SimError::PowerLoss
        })
    );
    let mut sim = Simulator::reopen(sim.into_durable());
    sim.write(5, &A).unwrap();
    sim.flush().unwrap();
    let before = sim.trace().len();
    let mut j = Journal::open(&mut sim, &mut blank()).unwrap();
    assert_eq!(
        j.replay(&mut blank(), &mut [blank(), blank()]),
        Err(Error::InvalidRecord(RecordError::PayloadChecksum {
            slot: 1
        }))
    );
    assert_eq!(j.read_home(15, &mut blank()), Err(Error::ReplayRequired));
    assert!(
        sim.trace()[before..]
            .iter()
            .all(|op| matches!(op, Operation::Capacity | Operation::Read(_)))
    );
    assert_eq!(fetch(&mut sim, 15), blank());
}

#[test]
fn sequence_exhaustion_cannot_wrap_or_replace_a_durable_commit() {
    let mut sim = seed();
    for home in [2, 3] {
        let mut record = fetch(&mut sim, home);
        record[56..64].fill(0xff);
        seal(&mut record);
        sim.write(home, &record).unwrap();
    }
    sim.flush().unwrap();
    let mut j = Journal::open(&mut sim, &mut blank()).unwrap();
    assert_eq!(j.state(), JournalState::Clean { sequence: u64::MAX });
    assert!(matches!(j.begin(&mut []), Err(Error::SequenceExhausted)));
}

#[test]
fn full_log_then_smaller_transactions_ignore_stale_slots() {
    let mut sim = Simulator::new(1024).unwrap();
    let mut j = Journal::format(&mut sim, [4; 16], MAX_UPDATES, 1, &mut blank()).unwrap();
    let first = j.layout().data_range().start;
    let mut slots = [None; MAX_UPDATES];
    let mut tx = j.begin(&mut slots).unwrap();
    for i in 0..MAX_UPDATES {
        tx.stage(Data, first + i as u64, &A).unwrap()
    }
    assert_eq!(tx.commit(&mut blank()), Ok(1));
    for expected in 2..=257 {
        let mut tx = j.begin(&mut slots).unwrap();
        tx.stage(Data, first, if expected % 2 == 0 { &B } else { &A })
            .unwrap();
        assert_eq!(tx.commit(&mut blank()), Ok(expected));
    }
    let mut sim = Simulator::reopen(sim.into_durable());
    let j = Journal::open(&mut sim, &mut blank()).unwrap();
    assert_eq!(j.state(), JournalState::Clean { sequence: 257 });
    assert_eq!(fetch(&mut sim, first + MAX_UPDATES as u64 - 1), A);
    let block = fetch(&mut sim, 3);
    assert_eq!(&block[56..64], &257u64.to_le_bytes());
    assert!(block[80..4091].iter().all(|&b| b == 0));
}

#[test]
fn catalog_refuses_foreign_state_and_overflow_without_partial_publication() {
    let mut sim = Simulator::new(64).unwrap();
    let mut j = Journal::format(&mut sim, [1; 16], 3, 1, &mut blank()).unwrap();
    let mut pages = [TreePage::<u64, 16>::default(); 4];
    let mut records = [InodeSlot::default(); 20];
    let mut names = [None; 20];
    let mut free = [None];
    let mut slots = [None; 2];
    let mut out = blank();
    {
        let mut slots = [None; 2];
        let wrong = Metadata::for_empty_volume(
            Geometry::new(64).unwrap(),
            &mut pages,
            &mut records,
            &mut names,
            &mut [],
            &mut free,
        )
        .unwrap();
        let mut tx = j.begin(&mut slots).unwrap();
        assert_eq!(tx.stage_catalog(&wrong, &mut out), Err(Error::WrongGroup));
        assert_eq!(tx.commit(&mut blank()), Err(Error::Aborted));
    }
    let mut draft = Metadata::for_empty_group(
        j.layout(),
        &mut pages,
        &mut records,
        &mut names,
        &mut [],
        &mut free,
    )
    .unwrap();
    for c in b'a'..=b'o' {
        draft.create_file(InodeId::ROOT, &[c; 255]).unwrap();
    }
    let mut tx = j.begin(&mut slots).unwrap();
    tx.stage(Data, 12, &A).unwrap();
    assert_eq!(tx.stage_catalog(&draft, &mut out), Err(Error::CatalogFull));
    assert_eq!(tx.commit(&mut blank()), Err(Error::Aborted));
    assert_eq!(j.state(), JournalState::Clean { sequence: 0 });
    assert_eq!(sim.trace().len(), 8);
}

#[test]
fn catalog_bytes_encode_the_private_namespace_and_allocator() {
    let mut sim = Simulator::new(16).unwrap();
    let mut j = Journal::format(&mut sim, [0x87; 16], 2, 1, &mut blank()).unwrap();
    let mut pages = [TreePage::<u64, 4>::default()];
    let mut records = [InodeSlot::default(); 2];
    let mut names = [None];
    let mut mappings = [None];
    let mut free = [None];
    let mut draft = Metadata::for_empty_group(
        j.layout(),
        &mut pages,
        &mut records,
        &mut names,
        &mut mappings,
        &mut free,
    )
    .unwrap();
    let id = draft.create_file(InodeId::ROOT, &[0xff, 0x80]).unwrap();
    let allocation = draft.prepare_allocation(id, 1, 1, 1).unwrap();
    let block = allocation.extent().start();
    assert_eq!(block, 7);
    allocation.publish().unwrap();
    let mut catalog = blank();
    let mut slots = [None; 2];
    let mut tx = j.begin(&mut slots).unwrap();
    tx.stage(Data, block, &A).unwrap();
    tx.stage_catalog(&draft, &mut catalog).unwrap();
    tx.commit(&mut blank()).unwrap();

    let mut bytes = b"AFSCAT01".to_vec();
    bytes.extend(1u64.to_le_bytes());
    bytes.extend([0x87; 16]);
    for field in [
        3u64, 8, 2, 1, 1, 1, 7, 16, // next ID, space, counts and bounds
        1, 2, 0, 1, 0, 0, // root
        2, 1, 0, 1, 8192, 1, // file
        1, 2, // parent and target
    ] {
        bytes.extend(field.to_le_bytes())
    }
    bytes.extend([2, 0xff, 0x80]);
    for field in [2u64, 4096, 8192, 7, 1, 8, 8] {
        bytes.extend(field.to_le_bytes())
    }
    bytes.resize(4092, 0);
    bytes.extend(crc(&bytes));
    assert_eq!(fetch(&mut sim, 6).as_slice(), bytes);
    assert_eq!(fetch(&mut sim, 7), A);
}

#[test]
fn opening_propagates_read_failures_without_writing() {
    let image = seed().into_durable();
    for step in 0..5 {
        for edge in [Edge::Before, Edge::After] {
            let mut sim = Simulator::reopen(image.clone());
            sim.inject_at(step, Fault::Io(edge)).unwrap();
            let expected = if step < 3 {
                Error::Volume(VolumeError::Io(SimError::InjectedIo))
            } else {
                Error::Io {
                    phase: Phase::Inspect,
                    source: SimError::InjectedIo,
                }
            };
            assert_eq!(Journal::open(&mut sim, &mut blank()).err(), Some(expected));
            assert!(
                sim.trace()
                    .iter()
                    .all(|op| matches!(op, Operation::Capacity | Operation::Read(_)))
            );
        }
    }
}

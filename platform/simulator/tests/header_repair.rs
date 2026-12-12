// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use Operation::{Capacity, Flush, Read, Write};
use astrafs_core::{
    BLOCK_SIZE, Block, BlockDevice, Damage, Error, Header, HeaderRepair, ReadBlocks, Redundancy,
    format, probe, repair_header,
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};

const ZERO: Block = [0; BLOCK_SIZE];

fn damaged(target: u64, reason: Damage) -> (Image, Header) {
    let mut sim = Simulator::new(8).unwrap();
    let mut bytes = ZERO;
    let header = format(&mut sim, [0x87; 16], &mut bytes).unwrap();
    match reason {
        Damage::Blank => bytes.fill(0),
        Damage::BadChecksum => bytes[51] ^= 1,
    }
    sim.write(target, &bytes).unwrap();
    sim.write(2, &[0x57; BLOCK_SIZE]).unwrap();
    sim.flush().unwrap();
    (sim.into_durable(), header)
}

fn check_retry(image: Image, expected: Header, target: u64) {
    let mut sim = Simulator::reopen(image);
    let mut scratch = ZERO;
    let found = probe(&mut sim, &mut scratch).unwrap();
    assert_eq!(found.header, expected);
    if let Redundancy::Degraded(_) = found.redundancy {
        assert_eq!(found.selected_block, 1 - target);
    }
    assert_eq!(sim.trace(), [Capacity, Read(0), Read(1)]);
    repair_header(&mut sim, expected, &mut scratch).unwrap();
    assert!(!sim.trace().contains(&Write(1 - target)));
    let mut sim = Simulator::reopen(sim.into_durable());
    let found = probe(&mut sim, &mut scratch).unwrap();
    assert_eq!(found.redundancy, Redundancy::Both);
    assert_eq!(found.header, expected);
    for slot in [0, 1] {
        sim.read(slot, &mut scratch).unwrap();
        assert_eq!(Header::decode(&scratch), Ok(expected));
    }
    sim.read(2, &mut scratch).unwrap();
    assert_eq!(scratch, [0x57; BLOCK_SIZE]);
}

#[test]
fn repair_only_rewrites_the_degraded_sibling_and_verifies_it() {
    for target in [0, 1] {
        for damage in [Damage::Blank, Damage::BadChecksum] {
            let (image, header) = damaged(target, damage);
            let mut sim = Simulator::reopen(image);
            let mut scratch = ZERO;
            assert_eq!(
                repair_header(&mut sim, header, &mut scratch),
                Ok(HeaderRepair::Repaired {
                    block: target,
                    damage
                })
            );
            assert_eq!(
                sim.trace(),
                [
                    Capacity,
                    Read(0),
                    Read(1),
                    Flush,
                    Write(target),
                    Flush,
                    Read(target)
                ]
            );
            let mut sim = Simulator::reopen(sim.into_durable());
            assert_eq!(
                repair_header(&mut sim, header, &mut scratch),
                Ok(HeaderRepair::Unchanged)
            );
            assert_eq!(sim.trace(), [Capacity, Read(0), Read(1)]);
            check_retry(sim.into_durable(), header, target);
        }
    }
}

#[test]
fn stale_expectations_and_conflicts_cannot_overwrite_a_header() {
    let (image, header) = damaged(1, Damage::Blank);
    let mut sim = Simulator::reopen(image);
    let mut foreign = header;
    foreign.volume_id[0] ^= 1;
    let mut newer = header;
    newer.generation = 2.try_into().unwrap();
    let mut scratch = ZERO;
    for unexpected in [foreign, newer] {
        assert_eq!(
            repair_header(&mut sim, unexpected, &mut scratch),
            Err(Error::UnexpectedHeader)
        );
    }
    assert!(
        sim.trace()
            .iter()
            .all(|op| matches!(op, Capacity | Read(_)))
    );
    for other in [foreign, newer] {
        other.encode(&mut scratch);
        sim.write(1, &scratch).unwrap();
        sim.flush().unwrap();
        let offset = sim.trace().len();
        let actual = repair_header(&mut sim, other, &mut scratch);
        if other == foreign {
            assert_eq!(actual, Err(Error::IdentityConflict));
        } else {
            assert_eq!(actual, Ok(HeaderRepair::Unchanged));
        }
        assert_eq!(&sim.trace()[offset..], [Capacity, Read(0), Read(1)]);
    }
    sim.write(0, &ZERO).unwrap();
    sim.write(1, &ZERO).unwrap();
    let before = sim.trace().len();
    assert_eq!(
        repair_header(&mut sim, header, &mut scratch),
        Err(Error::NoValidHeader([Damage::Blank; 2]))
    );
    assert_eq!(&sim.trace()[before..], [Capacity, Read(0), Read(1)]);
}

#[test]
fn repair_can_be_retried_after_any_cut_or_lost_acknowledgement() {
    for target in [0, 1] {
        let (image, header) = damaged(target, Damage::BadChecksum);
        for i in 0..7 {
            for edge in [Edge::Before, Edge::After] {
                for (fault, source) in [
                    (Fault::Io(edge), SimError::InjectedIo),
                    (Fault::PowerCut(edge), SimError::PowerLoss),
                ] {
                    let mut sim = Simulator::reopen(image.clone());
                    sim.inject_at(i, fault).unwrap();
                    assert_eq!(
                        repair_header(&mut sim, header, &mut [0; BLOCK_SIZE]),
                        Err(Error::Io(source))
                    );
                    assert!(!sim.trace().contains(&Write(1 - target)));
                    check_retry(sim.into_durable(), header, target);
                }
            }
        }
    }
}

#[test]
fn every_header_repair_prefix_preserves_the_other_copy() {
    for target in [0, 1] {
        let (image, header) = damaged(target, Damage::Blank);
        for n in 0..=BLOCK_SIZE {
            let mut sim = Simulator::reopen(image.clone());
            sim.inject_at(4, Fault::Tear(n)).unwrap();
            assert_eq!(
                repair_header(&mut sim, header, &mut [0; BLOCK_SIZE]),
                Err(Error::Io(SimError::PowerLoss))
            );
            assert_eq!(
                sim.trace(),
                [Capacity, Read(0), Read(1), Flush, Write(target)]
            );
            check_retry(sim.into_durable(), header, target);
        }
    }
}

#[test]
fn pending_survivor_is_durable_before_the_repair_write() {
    let (image, header) = damaged(1, Damage::Blank);
    let mut sim = Simulator::reopen(image);
    sim.write(0, &ZERO).unwrap();
    sim.flush().unwrap();
    let mut scratch = ZERO;
    header.encode(&mut scratch);
    sim.write(0, &scratch).unwrap();
    sim.inject_at(sim.trace().len() + 4, Fault::Tear(9))
        .unwrap();
    assert_eq!(
        repair_header(&mut sim, header, &mut scratch),
        Err(Error::Io(SimError::PowerLoss))
    );
    check_retry(sim.into_durable(), header, 1);
}

#[test]
fn an_acknowledged_but_discarded_repair_fails_readback() {
    struct Discard(Simulator);
    impl ReadBlocks for Discard {
        type Error = SimError;
        fn capacity(&mut self) -> Result<u64, SimError> {
            self.0.capacity()
        }
        fn read(&mut self, block: u64, out: &mut Block) -> Result<(), SimError> {
            self.0.read(block, out)
        }
    }
    impl BlockDevice for Discard {
        fn write(&mut self, _: u64, _: &Block) -> Result<(), SimError> {
            Ok(())
        }
        fn flush(&mut self) -> Result<(), SimError> {
            self.0.flush()
        }
    }
    let (image, header) = damaged(1, Damage::Blank);
    let mut dev = Discard(Simulator::reopen(image));
    assert_eq!(
        repair_header(&mut dev, header, &mut [0; BLOCK_SIZE]),
        Err(Error::RepairVerificationFailed)
    );
}

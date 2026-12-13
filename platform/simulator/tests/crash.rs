// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use Operation::{Capacity, Flush, Read, Write};
use astrafs_core::{
    BLOCK_SIZE, Block, Damage, Error, Header, ReadBlocks, Redundancy, format, probe,
};
use astrafs_simulator::{
    Edge::{After, Before},
    Fault, Operation, SimError, Simulator,
};

const ID: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
const FORMAT: [Operation; 5] = [Capacity, Write(0), Flush, Write(1), Flush];
const PROBE: [Operation; 3] = [Capacity, Read(0), Read(1)];
const BLANK: Block = [0; BLOCK_SIZE];

// Independent 8-block, generation-one vector. In this fixture the last
// checksum byte is nonzero. No proper prefix can equal the complete header.
fn expected() -> Block {
    let mut bytes = BLANK;
    bytes[..8].copy_from_slice(b"ASTRAFS\0");
    bytes[13] = 0x10;
    bytes[16] = 8;
    bytes[24..40].copy_from_slice(&ID);
    bytes[40] = 1;
    bytes[4092..].copy_from_slice(&[0x35, 0xde, 0x01, 0xb9]);
    bytes
}

fn inspect(sim: Simulator, copies: usize) {
    let mut reopened = Simulator::reopen(sim.into_durable());
    let mut scratch = [0xab; BLOCK_SIZE];
    let result = probe(&mut reopened, &mut scratch);
    assert_eq!(reopened.trace(), PROBE);
    if copies == 0 {
        assert_eq!(result, Err(Error::NoValidHeader([Damage::Blank; 2])));
    } else {
        let found = result.unwrap();
        assert_eq!(found.selected_block, 0);
        assert_eq!(found.header, Header::decode(&expected()).unwrap());
        assert_eq!(
            found.redundancy,
            if copies == 2 {
                Redundancy::Both
            } else {
                Redundancy::Degraded(Damage::Blank)
            }
        );
    }
    for block in 0..2 {
        reopened.read(block as u64, &mut scratch).unwrap();
        assert_eq!(scratch, if block < copies { expected() } else { BLANK });
    }
}

#[test]
fn success_requires_two_ordered_flushes_and_two_exact_durable_headers() {
    let mut sim = Simulator::new(8).unwrap();
    let result = format(&mut sim, ID, &mut [0xff; BLOCK_SIZE]).unwrap();
    assert_eq!(result, Header::decode(&expected()).unwrap());
    assert_eq!(sim.trace(), FORMAT);
    inspect(sim, 2);
}

// Number of durable copies immediately before and after each step.
// These expectations refer to durable data, never to the live pending view.
const BOUNDARIES: [(usize, usize, usize); 4] = [
    (1, 0, 0), // write 0
    (2, 0, 1), // flush 0
    (3, 1, 1), // write 1
    (4, 1, 2), // flush 1
];

#[test]
fn power_cut_at_all_eight_boundaries_requires_a_reopen() {
    for (index, before, after) in BOUNDARIES {
        for (edge, copies) in [(Before, before), (After, after)] {
            let mut sim = Simulator::new(8).unwrap();
            sim.inject_at(index, Fault::PowerCut(edge)).unwrap();
            assert_eq!(
                format(&mut sim, ID, &mut [0; BLOCK_SIZE]),
                Err(Error::Io(SimError::PowerLoss))
            );
            assert_eq!(sim.trace(), &FORMAT[..=index]);
            assert_eq!(sim.capacity(), Err(SimError::PoweredOff));
            inspect(sim, copies);
        }
    }
}

#[test]
fn io_failure_at_all_eight_boundaries_stops_format_even_after_last_flush() {
    for (index, before, after) in BOUNDARIES {
        for (edge, copies) in [(Before, before), (After, after)] {
            let mut sim = Simulator::new(8).unwrap();
            sim.inject_at(index, Fault::Io(edge)).unwrap();
            assert_eq!(
                format(&mut sim, ID, &mut [0; BLOCK_SIZE]),
                Err(Error::Io(SimError::InjectedIo))
            );
            assert_eq!(sim.trace(), &FORMAT[..=index]);
            // A lost acknowledgement cannot authorize a second attempt.
            assert_eq!(
                format(&mut sim, ID, &mut [0; BLOCK_SIZE]),
                Err(Error::NotFresh)
            );
            inspect(sim, copies);
        }
    }
}

#[test]
fn all_8194_prefixes_of_both_writes_reopen_from_durable_bytes_only() {
    let complete = expected();
    for (index, block) in [(1, 0), (3, 1)] {
        for n in 0..=BLOCK_SIZE {
            let mut sim = Simulator::new(8).unwrap();
            sim.inject_at(index, Fault::Tear(n)).unwrap();
            let mut scratch = [0; BLOCK_SIZE];
            assert_eq!(
                format(&mut sim, ID, &mut scratch),
                Err(Error::Io(SimError::PowerLoss))
            );
            assert_eq!(sim.trace(), &FORMAT[..=index]);
            let mut reopened = Simulator::reopen(sim.into_durable());
            let result = probe(&mut reopened, &mut scratch);
            assert_eq!(reopened.trace(), PROBE);
            let damage = if n == 0 {
                Damage::Blank
            } else {
                Damage::BadChecksum
            };
            match (block, n) {
                (0, BLOCK_SIZE) => assert_eq!(
                    result.unwrap().redundancy,
                    Redundancy::Degraded(Damage::Blank)
                ),
                (0, _) => assert_eq!(
                    result,
                    Err(Error::NoValidHeader([damage, Damage::Blank])),
                    "first prefix {n}"
                ),
                (1, BLOCK_SIZE) => assert_eq!(result.unwrap().redundancy, Redundancy::Both),
                (1, _) => {
                    let found = result.unwrap();
                    assert_eq!(
                        found.redundancy,
                        Redundancy::Degraded(damage),
                        "second prefix {n}"
                    );
                    assert_eq!(found.selected_block, 0);
                }
                _ => unreachable!(),
            }
            reopened.read(block, &mut scratch).unwrap();
            assert_eq!(scratch[..n], complete[..n]);
            assert_eq!(scratch[n..], BLANK[n..]);
            reopened.read(1 - block, &mut scratch).unwrap();
            assert_eq!(scratch, if block == 0 { BLANK } else { complete });
        }
    }
}

#[test]
fn a_proper_prefix_can_already_equal_the_whole_header() {
    // This ID produces CRC32C 0x007a8ed7. On a zeroed block, omitting its
    // final byte is indistinguishable from persisting every byte.
    let id = 164u128.to_le_bytes();
    let mut sim = Simulator::new(8).unwrap();
    sim.inject_at(1, Fault::Tear(4095)).unwrap();
    let mut buf = BLANK;
    assert_eq!(
        format(&mut sim, id, &mut buf),
        Err(Error::Io(SimError::PowerLoss))
    );
    assert_eq!(&buf[4092..], &[0xd7, 0x8e, 0x7a, 0x00]);
    let mut reopened = Simulator::reopen(sim.into_durable());
    buf.fill(0xff);
    let found = probe(&mut reopened, &mut buf).unwrap();
    assert_eq!(found.header.volume_id, id);
    assert_eq!(found.redundancy, Redundancy::Degraded(Damage::Blank));
    assert_eq!(reopened.trace(), PROBE);
}

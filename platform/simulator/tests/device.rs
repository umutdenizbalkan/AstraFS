// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use Operation::{Capacity, Read};
use astrafs_core::{
    BLOCK_SIZE, Block, BlockDevice, Damage, Error, GeometryError, ReadBlocks, Redundancy, format,
    probe,
};
use astrafs_simulator::{Edge, Fault, Operation, SimError, Simulator};

const ZERO: Block = [0; BLOCK_SIZE];
const ID: [u8; 16] = [42; 16];
const PROBE: [Operation; 3] = [Capacity, Read(0), Read(1)];

fn formatted() -> Simulator {
    let mut dev = Simulator::new(2).unwrap();
    format(&mut dev, ID, &mut [0; BLOCK_SIZE]).unwrap();
    Simulator::reopen(dev.into_durable())
}

#[test]
fn read_your_writes_flush_all_and_drop_only_the_unflushed_overwrite() {
    let mut dev = Simulator::new(2).unwrap();
    let mut buf = [42; BLOCK_SIZE];
    dev.read(0, &mut buf).unwrap();
    assert_eq!(buf, ZERO);
    dev.write(0, &[1; BLOCK_SIZE]).unwrap();
    dev.write(1, &[2; BLOCK_SIZE]).unwrap();
    dev.write(0, &[3; BLOCK_SIZE]).unwrap();
    dev.read(0, &mut buf).unwrap();
    assert_eq!(buf, [3; BLOCK_SIZE]);
    dev.flush().unwrap();
    dev.flush().unwrap();
    dev.write(1, &[4; BLOCK_SIZE]).unwrap();
    dev.read(1, &mut buf).unwrap();
    assert_eq!(buf, [4; BLOCK_SIZE]);

    let mut dev = Simulator::reopen(dev.into_durable());
    assert!(dev.trace().is_empty());
    dev.read(0, &mut buf).unwrap();
    assert_eq!(buf, [3; BLOCK_SIZE]);
    dev.read(1, &mut buf).unwrap();
    assert_eq!(buf, [2; BLOCK_SIZE]);
}

#[test]
fn torn_overwrite_preserves_old_durable_suffix_and_drops_unrelated_pending_data() {
    let mut dev = Simulator::new(2).unwrap();
    dev.write(0, &[1; BLOCK_SIZE]).unwrap();
    dev.flush().unwrap();
    dev.write(0, &[2; BLOCK_SIZE]).unwrap();
    dev.write(1, &[3; BLOCK_SIZE]).unwrap();
    dev.inject_at(4, Fault::Tear(513)).unwrap();
    assert_eq!(dev.write(0, &[4; BLOCK_SIZE]), Err(SimError::PowerLoss));
    assert_eq!(dev.flush(), Err(SimError::PoweredOff));
    let mut dev = Simulator::reopen(dev.into_durable());
    let mut buf = ZERO;
    dev.read(0, &mut buf).unwrap();
    assert_eq!(&buf[..513], &[4; 513]);
    assert_eq!(&buf[513..], &[1; BLOCK_SIZE - 513]);
    dev.read(1, &mut buf).unwrap();
    assert_eq!(buf, ZERO);
}

#[test]
fn high_block_numbers_do_not_alias_and_out_of_range_io_fails() {
    assert!(matches!(Simulator::new(1), Err(GeometryError::TooSmall)));
    assert!(matches!(
        Simulator::new(u64::MAX),
        Err(GeometryError::ByteLengthOverflow)
    ));
    let count = u64::MAX / 4096;
    let mut dev = Simulator::new(count).unwrap();
    let mut buf = ZERO;
    dev.write(count - 1, &[7; BLOCK_SIZE]).unwrap();
    dev.flush().unwrap();
    for bad in [count, u64::MAX] {
        let error = SimError::Geometry(GeometryError::OutOfBounds(bad));
        assert_eq!(dev.read(bad, &mut buf), Err(error));
        assert_eq!(dev.write(bad, &ZERO), Err(error));
    }
    dev.read(count - 1, &mut buf).unwrap();
    assert_eq!(buf, [7; BLOCK_SIZE]);
    dev.read((count - 1) & u64::from(u32::MAX), &mut buf)
        .unwrap();
    assert_eq!(buf, ZERO);
}

#[test]
fn formatting_rejects_used_and_reopened_images_even_when_both_slots_are_blank() {
    let mut dev = Simulator::new(4).unwrap();
    dev.write(3, &[42; BLOCK_SIZE]).unwrap();
    assert_eq!(
        format(&mut dev, ID, &mut [0; BLOCK_SIZE]),
        Err(Error::NotFresh)
    );
    dev.flush().unwrap();
    assert_eq!(
        format(&mut dev, ID, &mut [0; BLOCK_SIZE]),
        Err(Error::NotFresh)
    );
    assert_eq!(
        dev.trace(),
        [Operation::Write(3), Capacity, Operation::Flush, Capacity]
    );
    for mut old in [
        Simulator::reopen(dev.into_durable()),
        Simulator::reopen(Simulator::new(4).unwrap().into_durable()),
        formatted(),
    ] {
        assert_eq!(
            format(&mut old, ID, &mut [0; BLOCK_SIZE]),
            Err(Error::NotFresh)
        );
        assert_eq!(old.trace(), [Capacity]);
    }
}

#[test]
fn second_format_cannot_change_the_volume_id_or_issue_more_writes() {
    let mut dev = Simulator::new(2).unwrap();
    let mut buf = ZERO;
    let header = format(&mut dev, ID, &mut buf).unwrap();
    let start = dev.trace().len();
    assert_eq!(format(&mut dev, [99; 16], &mut buf), Err(Error::NotFresh));
    assert_eq!(&dev.trace()[start..], [Capacity]);
    assert_eq!(probe(&mut dev, &mut buf).unwrap().header, header);
}

#[test]
fn probe_reads_both_copies_and_never_repairs_either_one() {
    for bad in 0..=1 {
        for damage in [Damage::Blank, Damage::BadChecksum] {
            let mut dev = formatted();
            let mut bytes = ZERO;
            if damage == Damage::BadChecksum {
                dev.read(bad, &mut bytes).unwrap();
                bytes[8] ^= 1; // A version-bit error is not a checksummed upgrade.
            }
            dev.write(bad, &bytes).unwrap();
            dev.flush().unwrap();
            let mut dev = Simulator::reopen(dev.into_durable());
            let mut buf = ZERO;
            let found = probe(&mut dev, &mut buf).unwrap();
            assert_eq!(found.selected_block, 1 - bad);
            assert_eq!(found.header.volume_id, ID);
            assert_eq!(found.redundancy, Redundancy::Degraded(damage));
            assert_eq!(dev.trace(), PROBE);
            dev.read(bad, &mut buf).unwrap();
            assert_eq!(buf, bytes);
        }
    }
}

#[test]
fn two_corrupt_copies_cannot_be_probed() {
    let mut dev = formatted();
    dev.write(0, &[1; BLOCK_SIZE]).unwrap();
    dev.write(1, &[2; BLOCK_SIZE]).unwrap();
    dev.flush().unwrap();
    let mut dev = Simulator::reopen(dev.into_durable());
    assert_eq!(
        probe(&mut dev, &mut [0; BLOCK_SIZE]),
        Err(Error::NoValidHeader([Damage::BadChecksum; 2]))
    );
    assert_eq!(dev.trace(), PROBE);
}

#[test]
fn capacity_and_read_errors_are_never_treated_as_media_damage() {
    for edge in [Edge::Before, Edge::After] {
        for index in 0..=2 {
            let mut dev = formatted();
            dev.inject_at(index, Fault::Io(edge)).unwrap();
            assert_eq!(
                probe(&mut dev, &mut [0; BLOCK_SIZE]),
                Err(Error::Io(SimError::InjectedIo))
            );
            assert_eq!(
                dev.trace(),
                if index == 0 { &PROBE[..1] } else { &PROBE[..] }
            );
        }
        let mut dev = Simulator::new(2).unwrap();
        dev.inject_at(0, Fault::Io(edge)).unwrap();
        assert_eq!(
            format(&mut dev, ID, &mut [0; BLOCK_SIZE]),
            Err(Error::Io(SimError::InjectedIo))
        );
        assert_eq!(dev.trace(), [Capacity]);
    }
}

#[test]
fn invalid_injection_requests_are_rejected_without_mutating_data() {
    let mut dev = Simulator::new(2).unwrap();
    assert_eq!(
        dev.inject_at(0, Fault::Tear(BLOCK_SIZE + 1)),
        Err(SimError::InvalidPrefix(BLOCK_SIZE + 1))
    );
    dev.inject_at(0, Fault::Tear(1)).unwrap();
    assert_eq!(
        dev.inject_at(1, Fault::Io(Edge::Before)),
        Err(SimError::InvalidSchedule)
    );
    assert_eq!(dev.flush(), Err(SimError::TearNeedsWrite));
    assert_eq!(
        dev.inject_at(0, Fault::Tear(0)),
        Err(SimError::InvalidSchedule)
    );
    let mut buf = [1; BLOCK_SIZE];
    dev.read(0, &mut buf).unwrap();
    assert_eq!(buf, ZERO);
}

#[test]
fn a_lost_write_acknowledgement_changes_visibility_but_does_not_flush() {
    for edge in [Edge::Before, Edge::After] {
        let mut dev = Simulator::new(2).unwrap();
        dev.inject_at(0, Fault::Io(edge)).unwrap();
        let data = [9; BLOCK_SIZE];
        assert_eq!(dev.write(1, &data), Err(SimError::InjectedIo));
        let mut buf = ZERO;
        dev.read(1, &mut buf).unwrap();
        assert_eq!(buf, if edge == Edge::After { data } else { ZERO });
        let mut reopened = Simulator::reopen(dev.into_durable());
        reopened.read(1, &mut buf).unwrap();
        assert_eq!(buf, ZERO);
    }
}

#[test]
fn interrupted_flush_selects_sectors_from_latest_writes_only() {
    for mask in 0..=u8::MAX {
        let mut dev = Simulator::new(3).unwrap();
        dev.write(1, &[3; BLOCK_SIZE]).unwrap();
        dev.flush().unwrap();
        dev.write(0, &[4; BLOCK_SIZE]).unwrap();
        dev.write(1, &[5; BLOCK_SIZE]).unwrap();
        let latest = std::array::from_fn(|i| 16 + (i / 512) as u8);
        dev.write(1, &latest).unwrap();
        dev.write(2, &[6; BLOCK_SIZE]).unwrap();
        dev.inject_flush_cut_at(6, &[(2, 0xff), (1, mask)]).unwrap();
        assert_eq!(dev.flush(), Err(SimError::PowerLoss));
        assert_eq!(dev.capacity(), Err(SimError::PoweredOff));
        let mut dev = Simulator::reopen(dev.into_durable());
        let mut buf = ZERO;
        dev.read(0, &mut buf).unwrap();
        assert_eq!(buf, ZERO);
        dev.read(1, &mut buf).unwrap();
        for (i, sector) in buf.as_chunks::<512>().0.iter().enumerate() {
            let value = if mask & (1 << i) == 0 {
                3
            } else {
                16 + i as u8
            };
            assert_eq!(*sector, [value; 512]);
        }
        dev.read(2, &mut buf).unwrap();
        assert_eq!(buf, [6; BLOCK_SIZE]);
    }
}

#[test]
fn invalid_sector_schedule_cannot_partially_persist() {
    let mut dev = Simulator::new(3).unwrap();
    dev.write(0, &[7; BLOCK_SIZE]).unwrap();
    let invalid = Err(SimError::InvalidSchedule);
    assert_eq!(dev.inject_flush_cut_at(0, &[]), invalid);
    assert_eq!(dev.inject_flush_cut_at(1, &[(0, 1), (0, 2)]), invalid);
    assert!(matches!(
        dev.inject_flush_cut_at(1, &[(3, 1)]),
        Err(SimError::Geometry(_))
    ));
    dev.inject_flush_cut_at(1, &[(0, 255), (1, 1)]).unwrap();
    assert_eq!(dev.inject_at(1, Fault::Io(Edge::Before)), invalid);
    assert_eq!(dev.flush(), invalid);
    dev.inject_flush_cut_at(2, &[]).unwrap();
    assert_eq!(dev.capacity(), Err(SimError::InvalidSchedule));
    let mut buf = ZERO;
    dev.read(0, &mut buf).unwrap();
    assert_eq!(buf, [7; BLOCK_SIZE]);
    let mut dev = Simulator::reopen(dev.into_durable());
    dev.read(0, &mut buf).unwrap();
    assert_eq!(buf, ZERO);
}

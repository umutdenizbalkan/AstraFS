// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use astrafs_core::{BLOCK_SIZE, Block, BlockDevice, FreshImage, GeometryError, ReadBlocks};
use astrafs_simulator::{Edge, Fault, SimError, Simulator};

const ZERO: Block = [0; BLOCK_SIZE];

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
fn only_a_new_device_is_fresh_and_only_once() {
    let mut dev = Simulator::new(4).unwrap();
    assert_eq!(
        (dev.claim_fresh(), dev.claim_fresh()),
        (Ok(true), Ok(false))
    );
    // A write takes the claim away, flushed or not.
    let mut dev = Simulator::new(4).unwrap();
    dev.write(3, &[42; BLOCK_SIZE]).unwrap();
    assert_eq!(dev.claim_fresh(), Ok(false));
    dev.flush().unwrap();
    assert_eq!(dev.claim_fresh(), Ok(false));
    // So does a restart, also of a device that is still blank.
    let blank = Simulator::new(4).unwrap().into_durable();
    for image in [dev.into_durable(), blank] {
        assert_eq!(Simulator::reopen(image).claim_fresh(), Ok(false));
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

fn filled(blocks: &[(u64, u8)]) -> Simulator {
    let mut dev = Simulator::new(8).unwrap();
    for (block, value) in blocks {
        dev.write(*block, &[*value; BLOCK_SIZE]).unwrap();
    }
    dev
}

fn first(dev: &mut Simulator, block: u64) -> u8 {
    let mut buf = ZERO;
    dev.read(block, &mut buf).unwrap();
    buf[0]
}

#[test]
fn a_restart_keeps_the_cache_and_a_power_cut_does_not() {
    let mut dev = filled(&[(1, 1), (2, 2)]);
    dev.inject_at(2, Fault::Halt(Edge::Before)).unwrap();
    assert_eq!(dev.flush(), Err(SimError::Halted));
    assert_eq!(dev.capacity(), Err(SimError::Halted));
    assert_eq!(dev.trace().len(), 3);
    let mut dev = dev.restart();
    assert!(dev.trace().is_empty());
    assert_eq!(dev.pending().collect::<Vec<_>>(), [1, 2]);
    assert_eq!((first(&mut dev, 1), first(&mut dev, 2)), (1, 2));
    // The cache was never durable.
    let image = dev.into_durable();
    assert_eq!(image.block(1), Ok(ZERO));
    assert!(matches!(image.block(8), Err(SimError::Geometry(_))));
    // A device without power does not come back with a restart.
    let mut dev = filled(&[(1, 1)]);
    dev.inject_at(1, Fault::PowerCut(Edge::Before)).unwrap();
    assert_eq!(dev.flush(), Err(SimError::PowerLoss));
    assert_eq!(dev.restart().capacity(), Err(SimError::PoweredOff));
}

#[test]
fn a_cut_can_keep_any_sectors_before_any_operation() {
    let mut dev = filled(&[(1, 1), (2, 2)]);
    dev.inject_cut_at(2, &[(1, 0b10)]).unwrap();
    assert_eq!(dev.write(1, &[9; BLOCK_SIZE]), Err(SimError::PowerLoss));
    let block = dev.into_durable().block(1).unwrap();
    assert_eq!((block[0], block[512], block[1024]), (0, 1, 0));
}

#[test]
fn a_failed_flush_loses_the_cache_and_keeps_the_power() {
    let mut dev = filled(&[(1, 1), (2, 2)]);
    dev.inject_flush_failure_at(2, &[(2, 255)]).unwrap();
    assert_eq!(dev.flush(), Err(SimError::InjectedIo));
    assert_eq!((first(&mut dev, 1), first(&mut dev, 2)), (0, 2));
    assert_eq!(dev.pending().count(), 0);
}

#[test]
fn a_lying_flush_shows_its_loss_only_after_the_power_cut() {
    let mut dev = filled(&[(1, 1), (2, 2)]);
    dev.inject_lying_flush_at(2, &[1]).unwrap();
    dev.flush().unwrap();
    assert_eq!((first(&mut dev, 1), first(&mut dev, 2)), (1, 2));
    // A later honest flush does not save it.
    dev.flush().unwrap();
    let image = dev.into_durable();
    assert_eq!(image.block(1), Ok(ZERO));
    assert_eq!(image.block(2), Ok([2; BLOCK_SIZE]));
    // A new write of the block is saved again.
    let mut dev = filled(&[(1, 1)]);
    dev.inject_lying_flush_at(1, &[1]).unwrap();
    dev.flush().unwrap();
    dev.write(1, &[3; BLOCK_SIZE]).unwrap();
    dev.flush().unwrap();
    assert_eq!(dev.into_durable().block(1), Ok([3; BLOCK_SIZE]));
}

#[test]
fn a_misdirected_write_lands_elsewhere() {
    let mut dev = filled(&[(1, 1)]);
    dev.inject_at(1, Fault::Misdirect(5)).unwrap();
    dev.write(1, &[7; BLOCK_SIZE]).unwrap();
    assert_eq!((first(&mut dev, 1), first(&mut dev, 5)), (1, 7));
    dev.flush().unwrap();
    assert_eq!(dev.into_durable().block(5), Ok([7; BLOCK_SIZE]));
    let mut dev = filled(&[]);
    dev.inject_at(0, Fault::Misdirect(5)).unwrap();
    assert_eq!(dev.flush(), Err(SimError::MisdirectNeedsWrite));
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use astrafs_core::{
    AllocError, BLOCK_SIZE, BlockDevice, Extent, FreeSpace, ReadBlocks, Redundancy, format, probe,
};
use astrafs_simulator::{Operation, Simulator};

#[test]
fn filling_and_reusing_every_data_block_preserves_both_durable_headers() {
    let mut sim = Simulator::new(35).unwrap();
    let mut scratch = [0; BLOCK_SIZE];
    let header = format(&mut sim, [0x2a; 16], &mut scratch).unwrap();
    let mut original = [0; BLOCK_SIZE];
    header.encode(&mut original);
    let baseline = sim.trace().len();
    let mut slots = [None; 4];
    let mut map = FreeSpace::for_empty_volume(header.geometry, &mut slots).unwrap();
    let middle = map.allocate(8, 16).unwrap();
    let tail = Extent::new(header.geometry, 32, 3).unwrap();
    map.reserve(tail).unwrap();
    let prefix = map.allocate(14, 1).unwrap();
    let gap = map.allocate(8, 1).unwrap();
    assert_eq!(map.allocate(1, 1), Err(AllocError::NoSpace));
    assert_eq!(sim.trace().len(), baseline);

    for extent in [prefix, middle, gap, tail] {
        for block in extent.start()..extent.end() {
            sim.write(block, &[block as u8; BLOCK_SIZE]).unwrap();
        }
    }
    sim.flush().unwrap();
    for extent in [gap, prefix, tail, middle] {
        map.release(extent).unwrap();
    }
    let all = map.allocate(33, 1).unwrap();
    assert_eq!(all.start()..all.end(), 2..35);
    for block in all.start()..all.end() {
        sim.write(block, &[0x80 | block as u8; BLOCK_SIZE]).unwrap();
    }
    sim.flush().unwrap();
    for op in &sim.trace()[baseline..] {
        assert!(matches!(op, Operation::Write(2..=34) | Operation::Flush));
    }

    // Only the raw blocks are durable in v0. Do not recreate a free map
    // from the volume header after opening an image that contains data.
    let mut reopened = Simulator::reopen(sim.into_durable());
    let result = probe(&mut reopened, &mut scratch).unwrap();
    assert_eq!(result.header, header);
    assert_eq!(result.redundancy, Redundancy::Both);
    for slot in [0, 1] {
        reopened.read(slot, &mut scratch).unwrap();
        assert_eq!(scratch, original);
    }
    for block in 2..35 {
        reopened.read(block, &mut scratch).unwrap();
        assert_eq!(scratch, [0x80 | block as u8; BLOCK_SIZE]);
    }
}

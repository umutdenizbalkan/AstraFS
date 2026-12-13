// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use astrafs_core::{
    BLOCK_SIZE, BlockDevice, InodeId, InodeSlot, Mapping, Metadata, ReadBlocks, Redundancy,
    TreePage, format, probe,
};
use astrafs_simulator::{Edge, Fault, SimError, Simulator};

const B: u64 = BLOCK_SIZE as u64;

fn initialize(
    sim: &mut Simulator,
    fs: &mut Metadata<'_, 4>,
    file: InodeId,
    fill: u8,
) -> Result<(), SimError> {
    let plan = fs.prepare_allocation(file, 1, 2, 1).unwrap();
    let run = plan.extent();
    assert_eq!(run.start()..run.end(), 2..4);
    for block in run.start()..run.end() {
        sim.write(block, &[fill; BLOCK_SIZE])?;
    }
    sim.flush()?;
    plan.publish().unwrap();
    Ok(())
}

#[test]
fn failed_initialization_abandons_mapping_even_if_bytes_reached_storage() {
    for step in 0..3 {
        for edge in [Edge::Before, Edge::After] {
            let mut sim = Simulator::new(4).unwrap();
            let mut buffer = [0; BLOCK_SIZE];
            let header = format(&mut sim, [7; 16], &mut buffer).unwrap();
            let mut pages = [TreePage::<u64, 4>::default()];
            let mut slots = [InodeSlot::default(); 2];
            let mut entries = [None];
            let mut runs = [None];
            let mut space = [None];
            let mut fs = Metadata::for_empty_volume(
                header.geometry,
                &mut pages,
                &mut slots,
                &mut entries,
                &mut runs,
                &mut space,
            )
            .unwrap();
            let file = fs.create_file(InodeId::ROOT, b"image").unwrap();
            sim.inject_at(sim.trace().len() + step, Fault::Io(edge))
                .unwrap();
            assert_eq!(
                initialize(&mut sim, &mut fs, file, 0xc3),
                Err(SimError::InjectedIo)
            );
            assert_eq!(fs.free_space().free_blocks(), 2);
            assert_eq!(fs.inode(file).unwrap().allocated_blocks, 0);
            assert_eq!(fs.extents(file).unwrap().count(), 0);
            assert_eq!(fs.map_offset(file, B), Ok(Mapping::Eof));
            let mut reopened = Simulator::reopen(sim.into_durable());
            let result = probe(&mut reopened, &mut buffer).unwrap();
            assert_eq!(result.header, header);
            assert_eq!(result.redundancy, Redundancy::Both);
            let persisted = step == 2 && edge == Edge::After;
            for block in 2..4 {
                reopened.read(block, &mut buffer).unwrap();
                assert_eq!(buffer, [if persisted { 0xc3 } else { 0 }; BLOCK_SIZE]);
            }
        }
    }
}

#[test]
fn clipped_data_stays_hidden_and_reuse_overwrites_the_previous_owner() {
    let mut sim = Simulator::new(4).unwrap();
    let mut buffer = [0; BLOCK_SIZE];
    let header = format(&mut sim, [0x88; 16], &mut buffer).unwrap();
    let mut pages = [TreePage::<u64, 4>::default()];
    let mut slots = [InodeSlot::default(); 2];
    let mut entries = [None];
    let mut runs = [None];
    let mut space = [None];
    let mut fs = Metadata::for_empty_volume(
        header.geometry,
        &mut pages,
        &mut slots,
        &mut entries,
        &mut runs,
        &mut space,
    )
    .unwrap();

    let file = fs.create_file(InodeId::ROOT, b"first").unwrap();
    initialize(&mut sim, &mut fs, file, 0x3c).unwrap();
    fs.resize(file, B + 9, &mut []).unwrap();
    fs.resize(file, 3 * B, &mut []).unwrap();
    sim.read(2, &mut buffer).unwrap();
    assert_eq!(buffer[9], 0x3c);
    assert_eq!(
        fs.map_offset(file, B),
        Ok(Mapping::Data {
            device_offset: 2 * B,
            bytes: 9
        })
    );
    assert_eq!(
        fs.map_offset(file, B + 9),
        Ok(Mapping::Hole { bytes: 2 * B - 9 })
    );
    fs.unlink(InodeId::ROOT, b"first", &mut []).unwrap();
    let next = fs.create_file(InodeId::ROOT, b"second").unwrap();
    initialize(&mut sim, &mut fs, next, 0xa5).unwrap();
    assert_eq!(fs.map_offset(next, 0), Ok(Mapping::Hole { bytes: B }));
    assert_eq!(
        fs.map_offset(next, B + 11),
        Ok(Mapping::Data {
            device_offset: 2 * B + 11,
            bytes: 2 * B - 11
        })
    );

    // Only headers and raw block contents can be checked after reopening.
    let mut reopened = Simulator::reopen(sim.into_durable());
    let result = probe(&mut reopened, &mut buffer).unwrap();
    assert_eq!(result.header, header);
    assert_eq!(result.redundancy, Redundancy::Both);
    for block in 2..4 {
        reopened.read(block, &mut buffer).unwrap();
        assert_eq!(buffer, [0xa5; BLOCK_SIZE]);
    }
}

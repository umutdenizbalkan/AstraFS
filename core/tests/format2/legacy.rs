// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The existing probe path must not open a format 2 volume for use: it
//! reads both header copies and refuses version 2 by name. Nothing in
//! META2a adds a default or a mount path.

use super::support::*;
use astrafs_core::{Block, DecodeError, Error, Header, ReadBlocks, discover, probe};

/// A read-only device holding a version-2 header pair at blocks 0 and 1.
struct Device {
    blocks: [Block; 2],
    reads: Vec<u64>,
}

impl ReadBlocks for Device {
    type Error = ();

    fn capacity(&mut self) -> Result<u64, ()> {
        Ok(BLOCKS)
    }

    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), ()> {
        self.reads.push(block);
        *out = self.blocks[block as usize];
        Ok(())
    }
}

fn format2_device() -> Device {
    let mut copies = [[0; 4096]; 2];
    for (copy, block) in copies.iter_mut().enumerate() {
        volume_header(DATA_CHECK)
            .encode(copy as u64, block)
            .unwrap();
    }
    Device {
        blocks: copies,
        reads: vec![],
    }
}

#[test]
fn legacy_probe_and_discover_refuse_version_2() {
    let refusal = Error::InvalidHeader {
        block: 0,
        reason: DecodeError::UnsupportedVersion(2),
    };
    let mut scratch = [0; 4096];
    let mut device = format2_device();
    assert_eq!(probe(&mut device, &mut scratch).err(), Some(refusal));
    assert_eq!(device.reads, [0, 1]);
    let mut device = format2_device();
    assert_eq!(discover(&mut device, &mut scratch).err(), Some(refusal));
    let block = format2_device().blocks[0];
    assert_eq!(
        Header::decode(&block),
        Err(DecodeError::UnsupportedVersion(2))
    );
}

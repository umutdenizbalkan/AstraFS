// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A tiny independent v0 model shared by the catalog and recovery properties.
//! Two log slots, one metadata home at 6, data at 7 and four free blocks.
//! The provisional format 2 properties share [`format2`].
#![forbid(unsafe_code)]

pub mod format2;

use astrafs_core::{
    BLOCK_SIZE, Block, DirEntry, Extent, FileExtent, InodeId, InodeSlot, Mapping, Metadata,
    RecoveryStorage, TreePage,
    journal::{BlockKind, Journal, JournalError},
};
use astrafs_simulator::{Operation, SimError, Simulator};

pub const ZERO: Block = [0; BLOCK_SIZE];
pub const ID: [u8; 16] = [0x53; 16];
const B: u64 = BLOCK_SIZE as u64;

#[derive(Default)]
pub struct Bank {
    pages: [TreePage<u64, 4>; 1],
    inodes: [InodeSlot; 3],
    entries: [Option<DirEntry>; 2],
    mappings: [Option<FileExtent>; 1],
    free: [Option<Extent>; 1],
}

impl Bank {
    pub fn storage(&mut self) -> RecoveryStorage<'_, 4> {
        RecoveryStorage {
            pages: &mut self.pages,
            inodes: &mut self.inodes,
            entries: &mut self.entries,
            mappings: &mut self.mappings,
            free: &mut self.free,
        }
    }
}

pub fn read_only(sim: &Simulator) {
    assert!(
        sim.trace()
            .iter()
            .all(|op| matches!(op, Operation::Capacity | Operation::Read(_)))
    );
    assert!(sim.trace().len() <= 8);
}

pub fn put(out: &mut Block, at: usize, values: &[u64]) {
    for (chunk, value) in out[at..].as_chunks_mut::<8>().0.iter_mut().zip(values) {
        chunk.copy_from_slice(&value.to_le_bytes());
    }
}

pub fn seal(out: &mut Block) {
    let mut crc = !0u32;
    for &byte in &out[..4092] {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ ((crc & 1) * 0x82f6_3b78);
        }
    }
    out[4092..].copy_from_slice(&(!crc).to_le_bytes());
}

pub struct File {
    pub name: Vec<u8>,
    start: u64,
    length: u64,
    data: u8,
}

impl File {
    pub fn new(input: &[u8], data: u8) -> Self {
        let mut fields = [0; 10];
        let n = input.len().min(fields.len());
        fields[..n].copy_from_slice(&input[..n]);
        let block = u64::from_le_bytes(fields[..8].try_into().unwrap()) % (u64::MAX / B);
        let length = u16::from_le_bytes([fields[8], fields[9]]);
        let mut name = vec![data];
        name.extend(input.iter().skip(10).take(254).map(|b| match *b {
            0 | b'/' => b'_',
            other => other,
        }));
        Self {
            name,
            start: block * B,
            length: u64::from(length) % B + 1,
            data,
        }
    }

    pub fn catalog(&self, sequence: u64) -> Block {
        let mut b = ZERO;
        b[..8].copy_from_slice(b"AFSCAT01");
        put(&mut b, 8, &[sequence]);
        b[16..32].copy_from_slice(&ID);
        put(&mut b, 32, &[4, 4, 3, 2, 1, 1, 7, 12]);
        put(&mut b, 96, &[1, 2, 0, 1, 0, 0]);
        put(&mut b, 144, &[2, 2, 1, 1, 0, 0]);
        let end = self.start + self.length;
        put(&mut b, 192, &[3, 1, 0, 1, end, 1]);
        put(&mut b, 240, &[1, 2]);
        b[256..258].copy_from_slice(&[1, b'd']);
        put(&mut b, 258, &[2, 3]);
        b[274] = self.name.len() as u8;
        let map = 275 + self.name.len();
        b[275..map].copy_from_slice(&self.name);
        put(&mut b, map, &[3, self.start, end, 7, 1, 8, 4]);
        seal(&mut b);
        b
    }

    pub fn commit(
        &self,
        journal: &mut Journal<'_, Simulator>,
        catalog: &Block,
    ) -> Result<u64, JournalError<SimError>> {
        let mut slots = [None; 2];
        let data = [self.data; BLOCK_SIZE];
        let mut tx = journal.begin(&mut slots)?;
        tx.stage(BlockKind::Metadata, 6, catalog)?;
        tx.stage(BlockKind::Data, 7, &data)?;
        tx.commit(&mut [0; BLOCK_SIZE])
    }

    pub fn verify(&self, state: &Metadata<'_, 4>, journal: &mut Journal<'_, Simulator>) {
        let dir = state.lookup(InodeId::ROOT, b"d").unwrap();
        let file = state.lookup(dir, &self.name).unwrap();
        assert_eq!(file.get(), 3);
        assert_eq!(state.inode_count(), 3);
        assert_eq!(state.free_space().free_blocks(), 4);
        if self.start != 0 {
            assert_eq!(
                state.map_offset(file, 0),
                Ok(Mapping::Hole { bytes: self.start })
            );
        }
        assert_eq!(
            state.map_offset(file, self.start),
            Ok(Mapping::Data {
                device_offset: 7 * B,
                bytes: self.length
            })
        );
        assert_eq!(
            state.map_offset(file, self.start + self.length),
            Ok(Mapping::Eof)
        );
        let mut bytes = ZERO;
        journal.read_home(7, &mut bytes).unwrap();
        assert_eq!(bytes, [self.data; BLOCK_SIZE]);
    }
}

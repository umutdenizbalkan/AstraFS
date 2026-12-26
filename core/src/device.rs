// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The synchronous boundary used to exercise v0. No scheduling policy lives here.

pub const BLOCK_SIZE: usize = 4096;
pub type Block = [u8; BLOCK_SIZE];

// v0 reserves the leading two blocks for the redundant volume header.
const FIRST_DATA_BLOCK: u64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeometryError {
    TooSmall,
    ByteLengthOverflow,
    OutOfBounds(u64),
}

/// A volume whose entire byte length fits in u64, including both header blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry(u64);

impl Geometry {
    pub fn new(blocks: u64) -> Result<Self, GeometryError> {
        if blocks < FIRST_DATA_BLOCK {
            return Err(GeometryError::TooSmall);
        }
        blocks
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or(GeometryError::ByteLengthOverflow)?;
        Ok(Self(blocks))
    }

    pub fn blocks(self) -> u64 {
        self.0
    }

    /// Potential data blocks in v0, excluding both superblocks. This range
    /// is empty on the smallest legal device. It says nothing about usage.
    pub fn data_range(self) -> core::ops::Range<u64> {
        FIRST_DATA_BLOCK..self.0
    }

    /// The constructor checked the size of the entire volume, so any smaller
    /// index and the full block that starts there are byte-addressable.
    pub fn byte_offset(self, block: u64) -> Result<u64, GeometryError> {
        if block >= self.0 {
            return Err(GeometryError::OutOfBounds(block));
        }
        Ok(block * BLOCK_SIZE as u64)
    }
}

/// Successful reads replace the whole buffer, including any pending writes.
/// Capacity is in blocks and must remain stable for the duration of an operation.
/// An error may leave the read buffer unspecified. Short I/O must be an error.
pub trait ReadBlocks {
    type Error;

    /// Sticky failure in a shared I/O domain, including errors reported to
    /// another group. Must be cheap, nonblocking and independent of disk I/O.
    /// Cached operations also consult this before admitting new work.
    fn requires_reopen(&self) -> bool {
        false
    }

    fn capacity(&mut self) -> Result<u64, Self::Error>;
    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), Self::Error>;

    /// The same bytes under the same contract, for a block of file contents. Only
    /// format 2 tells the two apart. A device can keep such blocks out of a cache
    /// for metadata.
    fn read_file_block(&mut self, block: u64, out: &mut Block) -> Result<(), Self::Error> {
        self.read(block, out)
    }
}

/// Opt-in positional reads of one device through shared references.
/// Multiple calls can overlap. They must observe the same bytes as
/// ReadBlocks::read, use only the supplied output, and finish all access
/// to it before returning. Writers still need exclusive access.
pub trait SharedReadBlocks: ReadBlocks + Sync {
    fn read_shared(&self, block: u64, out: &mut Block) -> Result<(), Self::Error>;
}

/// A successful write is visible to reads but may still be volatile. A successful
/// flush makes all prior writes durable. A failed operation can have taken effect.
/// Callers must not infer durability or rollback from an error.
pub trait BlockDevice: ReadBlocks {
    fn write(&mut self, block: u64, data: &Block) -> Result<(), Self::Error>;
    fn flush(&mut self) -> Result<(), Self::Error>;

    /// The same durability and failure contract as flush. The phase only
    /// identifies the caller for tracing. It never permits skipping a sync.
    fn flush_for(&mut self, _phase: crate::journal::Phase) -> Result<(), Self::Error> {
        self.flush()
    }
}

/// Additional capability required by the experimental formatter.
/// Never infer freshness by scanning two blank blocks.
pub trait FreshImage: BlockDevice {
    /// True exactly once on a newly allocated, never written, never reopened
    /// image. A claim remains spent even if a later write or flush fails.
    fn claim_fresh(&mut self) -> Result<bool, Self::Error>;
}

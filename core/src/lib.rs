//! Portable primitives for the experimental AstraFS v0 block format.
#![no_std]
#![forbid(unsafe_code)]

mod checksum;
mod device;
mod header;
mod volume;

pub use device::{BLOCK_SIZE, Block, BlockDevice, FreshImage, Geometry, GeometryError, ReadBlocks};
pub use header::{Damage, DecodeError, Header};
pub use volume::{Error, Probe, Redundancy, format, probe};

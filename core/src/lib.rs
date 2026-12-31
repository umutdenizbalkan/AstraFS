// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The portable core of AstraFS: format 2, which is experimental and not frozen, and the
//! block device below it.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

#[cfg(not(target_pointer_width = "64"))]
compile_error!("AstraFS supports 64-bit targets only (target_pointer_width = \"64\")");

// Some unit tests build their trees with the fixtures of the simulator's tests.
#[cfg(test)]
extern crate self as astrafs_core;

mod checksum;
mod device;
pub mod format2;

pub use device::{
    BLOCK_SIZE, Block, BlockDevice, FreshImage, Geometry, GeometryError, ReadBlocks,
    SharedReadBlocks,
};

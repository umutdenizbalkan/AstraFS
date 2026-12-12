// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Portable primitives for the experimental AstraFS v0 block format.
#![no_std]
#![forbid(unsafe_code)]

mod allocator;
mod btree;
mod checksum;
mod device;
mod header;
pub mod journal;
mod metadata;
mod volume;

pub use allocator::{AllocError, Extent, FreeSpace, FreeSpaceIndex, SizeIndexPage};
pub use btree::{BPlusTree, TreeError, TreePage};
pub use device::{BLOCK_SIZE, Block, BlockDevice, FreshImage, Geometry, GeometryError, ReadBlocks};
pub use header::{Damage, DecodeError, Header};
pub use metadata::{
    Allocation, DirEntry, FileExtent, Inode, InodeId, InodeKind, InodeSlot, MAX_NAME_LEN, Mapping,
    Metadata, MetadataError,
};
pub use volume::{Error, Probe, Redundancy, format, probe};

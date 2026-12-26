// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Portable primitives for the experimental AstraFS v0 block format.
#![no_std]
#![forbid(unsafe_code)]

#[cfg(not(target_pointer_width = "64"))]
compile_error!("AstraFS supports 64-bit targets only (target_pointer_width = \"64\")");

mod allocator;
mod btree;
mod checksum;
mod device;
pub mod format2;
pub mod fs;
pub mod group;
mod header;
pub mod journal;
mod metadata;
mod volume;

pub use allocator::{AllocError, Extent, FreeSpace, FreeSpaceIndex, SizeIndexPage};
pub use btree::{BPlusTree, TreeError, TreePage};
pub use device::{
    BLOCK_SIZE, Block, BlockDevice, FreshImage, Geometry, GeometryError, ReadBlocks,
    SharedReadBlocks,
};
pub use header::{Damage, DecodeError, Header};
pub use metadata::{
    Allocation, CatalogError, DirEntry, FileExtent, Inode, InodeId, InodeKind, InodeSlot,
    MAX_NAME_LEN, Mapping, Metadata, MetadataError, RecoveryError, RecoveryLimits,
    RecoveryResource, RecoveryStorage,
};
pub use volume::{Error, HeaderRepair, Probe, Redundancy, discover, format, probe, repair_header};

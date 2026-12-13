// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Linux regular-file images and the single-session FUSE adapter.
#![forbid(unsafe_code)]

mod image;
mod mount;
pub use image::{Image, ReadOnlyImage};
pub use mount::{CacheMode, mount};

mod workspace;
pub use workspace::{MIN_BLOCKS, MIN_PAGED_BLOCKS, Workspace};

use astrafs_core::journal::{CatalogFormat, Inspection};
use std::{fs::File, io, path::Path};

/// Create a new volume, commit the empty root and sync the containing directory.
pub fn format(path: &Path, blocks: u64, volume_id: [u8; 16]) -> io::Result<()> {
    create(path, blocks, volume_id, CatalogFormat::Compact)
}

/// Create a new image with a version 2 journal and paged catalog.
pub fn format_paged(path: &Path, blocks: u64, volume_id: [u8; 16]) -> io::Result<()> {
    create(path, blocks, volume_id, CatalogFormat::Paged)
}

/// Create a fresh image with version 3 incremental catalog publication.
pub fn format_incremental(path: &Path, blocks: u64, volume_id: [u8; 16]) -> io::Result<()> {
    create(path, blocks, volume_id, CatalogFormat::Incremental)
}

fn create(path: &Path, blocks: u64, volume_id: [u8; 16], format: CatalogFormat) -> io::Result<()> {
    let minimum = match format {
        CatalogFormat::Compact => MIN_BLOCKS,
        CatalogFormat::Paged | CatalogFormat::Incremental => MIN_PAGED_BLOCKS,
    };
    if blocks < minimum {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "image too small for journal and data",
        ));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = File::open(parent)?;
    let mut device = Image::create(path, blocks)?;
    let mut work = Workspace::default();
    match format {
        CatalogFormat::Compact => work.format(&mut device, volume_id),
        CatalogFormat::Paged => work.format_paged(&mut device, volume_id),
        CatalogFormat::Incremental => work.format_incremental(&mut device, volume_id),
    }
    .map_err(operation_error)?;
    dir.sync_all()
}

/// Return the validated checkpoint or pending transaction without replay.
pub fn inspect(path: &Path) -> io::Result<Inspection> {
    Workspace::default()
        .inspect(&mut ReadOnlyImage::open(path)?)
        .map_err(operation_error)
}

fn operation_error(error: impl std::fmt::Debug) -> io::Error {
    io::Error::other(format!("AstraFS: {error:?}"))
}

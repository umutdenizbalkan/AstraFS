// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Linux regular-file images and the single-session FUSE adapter.
#![forbid(unsafe_code)]

mod image;
mod mount;
pub use image::{Image, ReadOnlyImage};
pub use mount::{CacheMode, mount};

mod workspace;
pub use workspace::{MIN_BLOCKS, Workspace};

use astrafs_core::journal::Inspection;
use std::{fs::File, io, path::Path};

/// Create a new volume, commit the empty root and sync the containing directory.
pub fn format(path: &Path, blocks: u64, volume_id: [u8; 16]) -> io::Result<()> {
    if blocks < MIN_BLOCKS {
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
    Workspace::default()
        .format(&mut device, volume_id)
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

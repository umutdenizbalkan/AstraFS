// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Linux regular-file images and grouped FUSE sessions.
#![forbid(unsafe_code)]
// Let Cargo supply the adapter's transitive dependencies for the guide.
#![cfg_attr(doctest, doc = include_str!("../../../doc/conc2.md"))]

#[cfg(feature = "perf-counters")]
pub mod perf;

pub mod cli;
pub mod format2;
mod image;
mod mount;
pub use image::{GroupVolume, GroupWriter, Image, ReadOnlyImage};
pub use mount::{CacheMode, mount, mount_group, mount_groups};

mod workspace;
pub use workspace::{MIN_BLOCKS, MIN_PAGED_BLOCKS, Workspace};

use astrafs_core::journal::{
    CatalogFormat, CheckError, CheckFailure, CheckReport, Inspection, repair,
};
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
    create_with(path, blocks, |work, device| match format {
        CatalogFormat::Compact => work.format(device, volume_id),
        CatalogFormat::Paged => work.format_paged(device, volume_id),
        CatalogFormat::Incremental => work.format_incremental(device, volume_id),
    })
}

/// Create a fresh, partitioned image. Reject invalid layouts before creating a file.
pub fn format_grouped(path: &Path, blocks: u64, volume_id: [u8; 16], count: u32) -> io::Result<()> {
    astrafs_core::Geometry::new(blocks)
        .ok()
        .and_then(|geo| astrafs_core::group::GroupTable::new(geo, count, workspace::PAGED_SLOTS))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected 2–64 groups with at least 46 blocks each after the two headers",
            )
        })?;
    create_with(path, blocks, |work, device| {
        work.format_grouped(device, volume_id, count)
    })
}

fn create_with(
    path: &Path,
    blocks: u64,
    init: impl FnOnce(&mut Workspace, &mut Image) -> Result<(), astrafs_core::fs::FileError<io::Error>>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = File::open(parent)?;
    let mut device = Image::create(path, blocks)?;
    let mut work = Workspace::default();
    init(&mut work, &mut device).map_err(operation_error)?;
    dir.sync_all()
}

/// Return the validated checkpoint or pending transaction without replay.
pub fn inspect(path: &Path) -> io::Result<Inspection> {
    Workspace::default()
        .inspect(&mut ReadOnlyImage::open(path)?)
        .map_err(operation_error)
}

/// Inspect all groups, preserving the original single-image API.
pub fn inspect_volume(path: &Path) -> io::Result<Vec<Inspection>> {
    Workspace::default()
        .inspect_volume(&mut ReadOnlyImage::open(path)?)
        .map_err(operation_error)
}

/// Offline check failures preserve the underlying device or format error.
#[derive(Debug)]
pub enum FsckError {
    Open(io::Error),
    InvalidLength { bytes: u64 },
    Check(CheckError<io::Error>),
}

impl FsckError {
    pub fn kind(&self) -> CheckFailure {
        match self {
            Self::Open(_) => CheckFailure::Io,
            Self::InvalidLength { .. } => CheckFailure::Corrupt,
            Self::Check(e) => e.kind(),
        }
    }
}

/// Diagnose a regular file under a shared lock. Do not mount, replay or repair.
pub fn fsck(path: &Path) -> Result<CheckReport, FsckError> {
    Workspace::default()
        .fsck(&mut checked_image(path)?)
        .map_err(FsckError::Check)
}

/// Check the entire volume and discard partial results on failure.
pub fn fsck_volume(path: &Path) -> Result<Vec<CheckReport>, FsckError> {
    Workspace::default()
        .fsck_volume(&mut checked_image(path)?)
        .map_err(FsckError::Check)
}

impl From<image::OpenError> for FsckError {
    fn from(err: image::OpenError) -> Self {
        match err {
            image::OpenError::Io(e) => Self::Open(e),
            image::OpenError::Length(bytes) => Self::InvalidLength { bytes },
        }
    }
}

fn checked_image(path: &Path) -> Result<ReadOnlyImage, FsckError> {
    ReadOnlyImage::open_checked(path).map_err(Into::into)
}

#[derive(Debug)]
pub enum RepairError {
    Diagnosis(FsckError),
    Refused(repair::Refusal),
    Io(io::Error),
    VerificationFailed { block: Option<u64> },
}

impl From<repair::Error<io::Error>> for RepairError {
    fn from(err: repair::Error<io::Error>) -> Self {
        match err {
            repair::Error::Check(e) => Self::Diagnosis(FsckError::Check(e)),
            repair::Error::Refused(reason) => Self::Refused(reason),
            repair::Error::Io(e) => Self::Io(e),
            repair::Error::VerificationFailed { block } => Self::VerificationFailed { block },
        }
    }
}

/// Examine an offline image under a shared lock. Never writes.
pub fn preview_repair(path: &Path, action: repair::Action) -> Result<repair::Report, RepairError> {
    let mut image = checked_image(path).map_err(RepairError::Diagnosis)?;
    Ok(Workspace::default().preview_repair(&mut image, action)?)
}

/// Lock an offline working copy exclusively. Recompute, apply and verify one
/// action in place. An error does not imply the image is unchanged.
pub fn apply_repair(path: &Path, action: repair::Action) -> Result<repair::Report, RepairError> {
    let mut image = Image::open_repair(path).map_err(|e| RepairError::Diagnosis(e.into()))?;
    Ok(Workspace::default().apply_repair(&mut image, action)?)
}

fn operation_error(error: impl std::fmt::Debug) -> io::Error {
    io::Error::other(format!("AstraFS: {error:?}"))
}

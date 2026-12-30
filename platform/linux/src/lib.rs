// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! AstraFS on Linux: private regular image files, and format 2 through FUSE.
#![forbid(unsafe_code)]

pub mod cli;
pub mod format2;
mod image;
pub use image::{Image, ReadOnlyImage};

use std::{io, path::Path};

/// Why an image could not be opened for an offline check.
#[derive(Debug)]
pub enum FsckError {
    Open(io::Error),
    InvalidLength { bytes: u64 },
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

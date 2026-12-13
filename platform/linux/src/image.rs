// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Positional, whole-block I/O. Never open a device node for data access.

use astrafs_core::{BLOCK_SIZE, Block, BlockDevice, FreshImage, Geometry, ReadBlocks};
use nix::libc;
use std::{
    fs::{File, OpenOptions},
    io::{self, ErrorKind, Result},
    os::{
        fd::AsRawFd,
        unix::fs::{FileExt, OpenOptionsExt},
    },
    path::Path,
};

const B: u64 = BLOCK_SIZE as u64;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, reason)
}

struct Backing {
    file: File,
    geometry: Geometry,
}

impl Drop for Backing {
    fn drop(&mut self) {
        // A concurrent fork can keep the open file description alive until
        // exec, including its flock. End our lock at the end of the session.
        let _ = self.file.unlock();
    }
}

impl Backing {
    fn open(path: &Path, writable: bool) -> Result<Self> {
        // Pin the inode without invoking any device's open method, following
        // a final symlink or blocking on a FIFO. Reopen that exact object.
        let pinned = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
            .open(path)?;
        if !pinned.metadata()?.is_file() {
            return Err(invalid("expected a regular image file"));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(writable)
            .open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))?;
        if writable {
            file.try_lock()?;
        } else {
            file.try_lock_shared()?;
        }
        let len = file.metadata()?.len();
        if !len.is_multiple_of(B) {
            return Err(invalid("image length is not a multiple of 4096"));
        }
        Ok(Self {
            file,
            geometry: geometry(len / B)?,
        })
    }

    fn check(&self) -> Result<()> {
        if self.file.metadata()?.len() != self.geometry.blocks() * B {
            return Err(io::Error::new(ErrorKind::InvalidData, "image size changed"));
        }
        Ok(())
    }

    fn offset(&self, block: u64) -> Result<u64> {
        self.check()?;
        self.geometry
            .byte_offset(block)
            .map_err(|_| invalid("block outside image"))
    }

    fn read(&self, block: u64, out: &mut Block) -> Result<()> {
        self.file.read_exact_at(out, self.offset(block)?)
    }
}

fn geometry(blocks: u64) -> Result<Geometry> {
    if blocks > i64::MAX as u64 / B {
        return Err(invalid("image exceeds Linux signed offset range"));
    }
    Geometry::new(blocks).map_err(|_| invalid("invalid image block count"))
}

/// Existing image opened read-only under a shared advisory lock.
/// Deliberately has no BlockDevice implementation.
pub struct ReadOnlyImage(Backing);

impl ReadOnlyImage {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Backing::open(path.as_ref(), false).map(Self)
    }
}

impl ReadBlocks for ReadOnlyImage {
    type Error = io::Error;

    fn capacity(&mut self) -> Result<u64> {
        self.0.check()?;
        Ok(self.0.geometry.blocks())
    }

    fn read(&mut self, block: u64, out: &mut Block) -> Result<()> {
        self.0.read(block, out)
    }
}

/// Writable regular file held under an exclusive advisory lock.
pub struct Image {
    backing: Backing,
    fresh: bool,
}

impl Image {
    /// Atomically create a private image. Never truncate an existing path.
    pub fn create(path: impl AsRef<Path>, blocks: u64) -> Result<Self> {
        let geometry = geometry(blocks)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.try_lock()?;
        file.set_len(blocks * B)?;
        Ok(Self {
            backing: Backing { file, geometry },
            fresh: true,
        })
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            backing: Backing::open(path.as_ref(), true)?,
            fresh: false,
        })
    }
}

impl ReadBlocks for Image {
    type Error = io::Error;

    fn capacity(&mut self) -> Result<u64> {
        self.backing.check()?;
        Ok(self.backing.geometry.blocks())
    }

    fn read(&mut self, block: u64, out: &mut Block) -> Result<()> {
        self.backing.read(block, out)
    }
}

impl BlockDevice for Image {
    fn write(&mut self, block: u64, data: &Block) -> Result<()> {
        self.fresh = false;
        let offset = self.backing.offset(block)?;
        self.backing.file.write_all_at(data, offset)
    }

    fn flush(&mut self) -> Result<()> {
        self.backing.check()?;
        self.backing.file.sync_all()
    }
}

impl FreshImage for Image {
    fn claim_fresh(&mut self) -> Result<bool> {
        self.backing.check()?;
        Ok(std::mem::take(&mut self.fresh))
    }
}

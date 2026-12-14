// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Positional, whole-block I/O. Never open a device node for data access.

use astrafs_core::{
    BLOCK_SIZE, Block, BlockDevice, FreshImage, Geometry, ReadBlocks, SharedReadBlocks,
};
use nix::libc;
use std::{
    fs::{File, OpenOptions},
    io::{self, ErrorKind, Result},
    os::{
        fd::AsRawFd,
        unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    },
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

const B: u64 = BLOCK_SIZE as u64;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, reason)
}

// Advisory locks only coordinate cooperating processes. Check for visible
// changes between operations as well. Reads can update atime, so exclude it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    fn read(file: &File, geometry: Geometry) -> Result<Self> {
        let m = file.metadata()?;
        if m.len() != geometry.blocks() * B {
            return Err(io::Error::new(ErrorKind::InvalidData, "image size changed"));
        }
        Ok(Self {
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        })
    }
}

struct Backing {
    file: File,
    geometry: Geometry,
    stamp: Stamp,
    failed: AtomicBool,
    #[cfg(test)]
    faults: tests::Faults,
}

// Use the standard exact-transfer loops in both production and fault tests.
impl FileExt for Backing {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        #[cfg(test)]
        let buf = {
            let n = self.faults.limit(tests::Call::Read, buf.len())?;
            &mut buf[..n]
        };
        self.file.read_at(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<usize> {
        #[cfg(test)]
        let buf = &buf[..self.faults.limit(tests::Call::Write, buf.len())?];
        self.file.write_at(buf, offset)
    }
}

impl Drop for Backing {
    fn drop(&mut self) {
        // A concurrent fork can keep the open file description alive until
        // exec, including its flock. End our lock at the end of the session.
        let _ = self.file.unlock();
    }
}

// Keep invalid regular-file geometry distinct from open, lock and stamp
// failures. An external change during the check remains an I/O failure.
pub(crate) enum OpenError {
    Io(io::Error),
    Length(u64),
}

impl From<io::Error> for OpenError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl Backing {
    fn new(file: File, geometry: Geometry) -> Result<Self> {
        let stamp = Stamp::read(&file, geometry)?;
        Ok(Self {
            file,
            geometry,
            stamp,
            failed: AtomicBool::new(false),
            #[cfg(test)]
            faults: tests::Faults::default(),
        })
    }

    fn open(path: &Path, writable: bool) -> Result<Self> {
        Self::open_checked(path, writable).map_err(|err| match err {
            OpenError::Io(e) => e,
            OpenError::Length(_) => {
                invalid("invalid image length (expected at least two whole 4096-byte blocks)")
            }
        })
    }

    fn open_checked(path: &Path, writable: bool) -> std::result::Result<Self, OpenError> {
        // Pin the inode without invoking any device's open method, following
        // a final symlink or blocking on a FIFO. Reopen that exact object.
        let pinned = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
            .open(path)?;
        if !pinned.metadata()?.is_file() {
            return Err(invalid("expected a regular image file").into());
        }
        let file = OpenOptions::new()
            .read(true)
            .write(writable)
            .open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))?;
        if writable {
            file.try_lock().map_err(io::Error::from)?;
        } else {
            file.try_lock_shared().map_err(io::Error::from)?;
        }
        let len = file.metadata()?.len();
        if !len.is_multiple_of(B) || len < 2 * B {
            return Err(OpenError::Length(len));
        }
        Ok(Self::new(file, geometry(len / B)?)?)
    }

    // Readers can overlap pread and metadata checks. Only an exclusive
    // writer can refresh the stamp. No successful reader clears a failure.
    fn check(&self) -> Result<()> {
        if self.failed.load(Ordering::Acquire)
            || self.stamp
                != Stamp::read(&self.file, self.geometry)
                    .inspect_err(|_| self.failed.store(true, Ordering::Release))?
        {
            self.failed.store(true, Ordering::Release);
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "image changed or I/O failed, reopen required",
            ));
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
        let offset = self.offset(block)?;
        self.read_exact_at(out, offset)
            .inspect_err(|_| self.failed.store(true, Ordering::Release))?;
        self.check()
    }

    fn write(&mut self, block: u64, data: &Block) -> Result<()> {
        let offset = self.offset(block)?;
        *self.failed.get_mut() = true;
        self.write_all_at(data, offset)?;
        self.stamp = Stamp::read(&self.file, self.geometry)?;
        *self.failed.get_mut() = false;
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.check()?;
        loop {
            let result = self.file.sync_all();
            #[cfg(test)]
            let result = result.and_then(|_| self.faults.limit(tests::Call::Sync, 0).map(|_| ()));
            match result {
                Ok(()) => return self.check(),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    *self.failed.get_mut() = true;
                    return Err(e);
                }
            }
        }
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
    pub(crate) fn open_checked(path: &Path) -> std::result::Result<Self, OpenError> {
        Backing::open_checked(path, false).map(Self)
    }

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
            backing: Backing::new(file, geometry)?,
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

impl SharedReadBlocks for Image {
    fn read_shared(&self, block: u64, out: &mut Block) -> Result<()> {
        self.backing.read(block, out)
    }
}

impl BlockDevice for Image {
    fn write(&mut self, block: u64, data: &Block) -> Result<()> {
        self.fresh = false;
        self.backing.write(block, data)
    }

    fn flush(&mut self) -> Result<()> {
        self.backing.flush()
    }
}

impl FreshImage for Image {
    fn claim_fresh(&mut self) -> Result<bool> {
        self.backing.check()?;
        Ok(std::mem::take(&mut self.fresh))
    }
}

#[cfg(test)]
mod tests;

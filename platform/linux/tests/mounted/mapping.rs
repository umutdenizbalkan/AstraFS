// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The only raw memory operations in the AstraFS test suite. Only the
//! sparse fixture can construct this guard. The marker pages stay below the minimum EOF.
//! Never form Rust references into mapped pages.

use super::{LEN, MARK, SECOND, SHORT, TAIL};
use nix::libc;
use std::{fs::File, io, os::fd::AsRawFd, thread};

const _: () = assert!(
    MARK < SECOND && SECOND < SHORT && SHORT < TAIL && TAIL < LEN && LEN <= isize::MAX as usize
);

pub(super) struct Mapping(*mut libc::c_void);

impl Mapping {
    pub(super) fn dirty(file: &File) -> io::Result<Self> {
        let mapping = Self::map(file)?;
        mapping.store(false, b'Z');
        Ok(mapping)
    }

    pub(super) fn map(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() != LEN as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unexpected mapping geometry",
            ));
        }
        // SAFETY: The descriptor stays borrowed throughout mmap. Offset zero
        // is aligned, LEN is nonzero and the kernel chooses the address.
        #[expect(unsafe_code, reason = "map the private sparse fixture")]
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                LEN,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // Take ownership before any other fallible step. The mapping keeps
        // the underlying object alive even if the writer is closed.
        let mapping = Self(ptr);
        if ptr.is_null() {
            return Err(io::Error::other("cannot write a mapping at address zero"));
        }
        Ok(mapping)
    }

    pub(super) fn store(&self, second: bool, value: u8) {
        let offset = if second { SECOND } else { MARK };
        // SAFETY: Each thread owns one distinct marker in the live prefix.
        // Neither marker is touched by the resizer or any concurrent reader.
        #[expect(unsafe_code, reason = "dirty a shared page without a write syscall")]
        unsafe {
            self.0.cast::<u8>().add(offset).write_volatile(value)
        };
    }

    pub(super) fn tail(&self) -> u8 {
        // SAFETY: The sparse fixture calls this only at full length, before
        // shrink or after regrowth and join, with no writer to the tail.
        // The address belongs to the original live mapping in both cases.
        #[expect(unsafe_code, reason = "read the regrown mapped tail")]
        unsafe {
            self.0.cast::<u8>().add(TAIL).read_volatile()
        }
    }

    pub(super) fn sync(&self) -> io::Result<()> {
        // SAFETY: The borrow holds the original aligned mapping live over
        // this synchronous call. No pointer escapes to a background task.
        #[expect(unsafe_code, reason = "observe the kernel's mapping sync result")]
        let rc = unsafe { libc::msync(self.0, LEN, libc::MS_SYNC) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: Unique guard, original address and length, no outstanding
        // references. Release once on success, early return or unwind.
        #[expect(unsafe_code, reason = "release the mapping exactly once")]
        let rc = unsafe { libc::munmap(self.0, LEN) };
        if rc != 0 && !thread::panicking() {
            panic!("munmap failed: {}", io::Error::last_os_error());
        }
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The only raw memory operations in the AstraFS test suite. Only the
//! sparse fixture can construct this guard. It keeps the file at a fixed
//! length until unmap and never forms Rust references into mapped pages.

use super::{LEN, MARK};
use nix::libc;
use std::{fs::File, io, os::fd::AsRawFd, thread};

const _: () = assert!(MARK < LEN && LEN <= isize::MAX as usize);

pub(super) struct Mapping(*mut libc::c_void);

impl Mapping {
    pub(super) fn dirty(file: &File) -> io::Result<Self> {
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
        // SAFETY: MARK is in this live writable region. This thread alone
        // writes the initialized byte. The other descriptor reads afterwards.
        #[expect(unsafe_code, reason = "dirty a shared page without a write syscall")]
        unsafe {
            ptr.cast::<u8>().add(MARK).write_volatile(b'Z')
        };
        Ok(mapping)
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

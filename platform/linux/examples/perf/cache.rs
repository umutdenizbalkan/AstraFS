// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Backing page cache conditioning for one private image file. Shared by
//! PERF3 and READ1. Never drops global caches or touches a device.
use nix::fcntl::{PosixFadviseAdvice, posix_fadvise};
use std::{
    fs::{self, File},
    io,
    path::Path,
    process::Command,
    thread,
    time::Duration,
};

/// Request per-file eviction. Advice alone proves nothing. Use `resident`.
pub fn evict(path: &Path) -> io::Result<()> {
    posix_fadvise(
        &File::open(path)?,
        0,
        0,
        PosixFadviseAdvice::POSIX_FADV_DONTNEED,
    )?;
    Ok(())
}

/// Resident bytes of this file in the Linux page cache, from util-linux.
pub fn resident(path: &Path) -> io::Result<u64> {
    let out = Command::new("fincore")
        .env("LC_ALL", "C")
        .args(["--bytes", "--noheadings", "--output", "RES", "--"])
        .arg(path)
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .map_err(io::Error::other)
}

// Sample only our private image and fail the run if the requested state
// cannot be established.
pub fn condition(image: &Path, hot: bool) -> io::Result<u64> {
    let file = File::open(image)?;
    file.sync_all()?;
    let size = file.metadata()?.len();
    for _ in 0..5 {
        if hot {
            std::hint::black_box(fs::read(image)?);
        } else {
            evict(image)?;
        }
        let bytes = resident(image)?;
        if bytes == if hot { size } else { 0 } {
            return Ok(bytes);
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(io::Error::other(
        "image residency did not match the requested cache state",
    ))
}

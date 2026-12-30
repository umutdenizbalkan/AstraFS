// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Private image files and the offline commands on them.

#[path = "images/cli.rs"]
mod cli;
#[path = "images/format2.rs"]
mod format2;
#[path = "images/helpers.rs"]
mod helpers;
#[path = "images/modes.rs"]
mod modes;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2/other_versions.rs"]
mod other_versions;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2_fsck/pack.rs"]
mod pack;
#[allow(dead_code)]
#[path = "images/refusals.rs"]
mod refusals;
#[path = "images/versions.rs"]
mod versions;

use astrafs_core::{BLOCK_SIZE as B, BlockDevice, FreshImage, ReadBlocks};
use astrafs_linux::{Image, ReadOnlyImage, format2::Format2};
use astrafs_simulator::Simulator;
use std::{
    fs::{self, File},
    io,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Command,
};
use tempfile::tempdir;

const VOLUME: [u8; 16] = [0x42; 16];
const BLOCKS: u64 = 600;
const OPT_IN: &str = "--experimental-format2";

fn format(path: &Path, blocks: u64) -> io::Result<()> {
    let options = Format2 {
        journal: 512,
        ..Format2::default()
    };
    astrafs_linux::format2::format(path, blocks, &options)
}

/// The bytes of a golden image.
fn golden(name: &str) -> Vec<u8> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../simulator/tests/golden");
    pack::unpack(&fs::read(folder.join(format!("{name}.gold"))).unwrap())
}

#[test]
fn only_new_regular_images_can_be_formatted() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("new");
    for blocks in [0, 578, i64::MAX as u64 / B as u64 + 1, u64::MAX] {
        assert!(format(&path, blocks).is_err());
        assert!(!path.exists());
    }
    let mut image = Image::create(&path, BLOCKS).unwrap();
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
    assert!(image.claim_fresh().unwrap());
    assert!(!image.claim_fresh().unwrap());
    drop(image);
    let original = fs::read(&path).unwrap();
    assert!(format(&path, BLOCKS).is_err());
    assert_eq!(fs::read(&path).unwrap(), original);
    assert!(!Image::open(&path).unwrap().claim_fresh().unwrap());
    let alias = dir.path().join("link");
    symlink(&path, &alias).unwrap();
    let fifo = dir.path().join("fifo");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
    for p in [dir.path(), &alias, &fifo, Path::new("/dev/null")] {
        assert!(ReadOnlyImage::open(p).is_err());
        assert!(Image::open(p).is_err());
    }
    let raw = dir.path().join("raw");
    let mut image = Image::create(raw, 2).unwrap();
    image.write(1, &[1; B]).unwrap();
    assert!(!image.claim_fresh().unwrap());
}

#[test]
fn locked_positional_io_detects_bad_offsets_and_truncation() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    let mut image = Image::create(&path, 4).unwrap();
    assert!(Image::open(&path).is_err());
    assert!(ReadOnlyImage::open(&path).is_err());
    let mut buf = [0x88; B];
    image.write(3, &buf).unwrap();
    image.read(0, &mut buf).unwrap();
    assert_eq!(buf, [0; B]);
    image.read(3, &mut buf).unwrap();
    assert_eq!(buf, [0x88; B]);
    for offset in [4, u64::MAX] {
        assert!(image.read(offset, &mut buf).is_err());
        assert!(image.write(offset, &buf).is_err());
    }
    image.flush().unwrap();
    drop(image);
    let reader = ReadOnlyImage::open(&path).unwrap();
    assert!(ReadOnlyImage::open(&path).is_ok());
    assert!(Image::open(&path).is_err());
    drop(reader);
    let mut image = Image::open(&path).unwrap();
    // Advisory locks cannot prevent unrelated, non-cooperating processes.
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(4 * B as u64 - 1)
        .unwrap();
    assert!(image.capacity().is_err());
    assert!(image.read(3, &mut buf).is_err());
    assert!(image.write(3, &buf).is_err());
    assert!(image.flush().is_err());
    drop(image);
    assert!(Image::open(&path).is_err());
}

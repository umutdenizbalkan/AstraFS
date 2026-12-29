// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#[path = "images/barriers.rs"]
mod barriers;
#[path = "images/cli.rs"]
mod cli;
#[path = "images/format2.rs"]
mod format2;
#[path = "images/fsck.rs"]
mod fsck;
#[path = "images/groups.rs"]
mod groups;
#[path = "images/helpers.rs"]
mod helpers;
#[path = "images/modes.rs"]
mod modes;
#[path = "images/repair.rs"]
mod repair;

use astrafs_core::{
    BLOCK_SIZE as B, Block, BlockDevice, Damage, FreshImage, InodeId, ReadBlocks, Redundancy,
    fs::Access, journal::JournalState,
};
use astrafs_linux::{Image, MIN_BLOCKS, ReadOnlyImage, Workspace, format, inspect};
use astrafs_simulator::Simulator;
use std::{
    fs::{self, File},
    io,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Command,
};
use tempfile::tempdir;

const ROOT: InodeId = InodeId::ROOT;
const VOLUME: [u8; 16] = [0x42; 16];
const BLOCKS: u64 = 96;
const BIN: &str = env!("CARGO_BIN_EXE_astrafs-linux");

#[test]
fn only_new_regular_images_can_be_formatted() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("new");
    for blocks in [0, MIN_BLOCKS - 1, i64::MAX as u64 / B as u64 + 1, u64::MAX] {
        assert!(format(&path, blocks, VOLUME).is_err());
        assert!(!path.exists());
    }
    let mut image = Image::create(&path, BLOCKS).unwrap();
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
    assert!(image.claim_fresh().unwrap());
    assert!(!image.claim_fresh().unwrap());
    drop(image);
    let original = fs::read(&path).unwrap();
    assert!(format(&path, BLOCKS, VOLUME).is_err());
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

#[test]
fn byte_identical_to_simulator_after_sparse_updates_and_rename() {
    fn edit<D: FreshImage>(d: &mut D)
    where
        D::Error: std::fmt::Debug,
    {
        let mut work = Workspace::default();
        work.format(d, VOLUME).unwrap();
        let mut fs = work.reopen(d).unwrap();
        let sub = fs.mkdir(ROOT, b"d").unwrap();
        let f = fs.create(ROOT, b"x", Access::ReadWrite).unwrap();
        fs.write_at(f, 4095, b"hello").unwrap();
        fs.truncate(f, 4097).unwrap();
        fs.write_at(f, 4100, b"again").unwrap();
        fs.rename(ROOT, b"x", sub, b"y").unwrap();
        fs.fsync(f).unwrap();
    }
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    let mut image = Image::create(&path, BLOCKS).unwrap();
    let mut sim = Simulator::new(BLOCKS).unwrap();
    edit(&mut image);
    edit(&mut sim);
    drop(image);
    let mut image = ReadOnlyImage::open(&path).unwrap();
    let mut sim = Simulator::reopen(sim.into_durable());
    let mut work = Workspace::default();
    assert_eq!(
        work.inspect(&mut image).unwrap(),
        work.inspect(&mut sim).unwrap()
    );
    for i in 0..BLOCKS {
        let (mut a, mut b) = ([0; B], [0; B]);
        image.read(i, &mut a).unwrap();
        sim.read(i, &mut b).unwrap();
        assert_eq!(a, b, "block {i}");
    }
}

#[test]
fn format_and_inspect_commands_preserve_existing_bytes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("volume");
    let output = |op: &str| {
        let mut cmd = Command::new(BIN);
        cmd.arg(op).arg(&path);
        if op == "format" {
            cmd.arg("80");
        }
        cmd.output().unwrap()
    };
    assert!(output("format").status.success());
    let bytes = fs::read(&path).unwrap();
    assert!(!output("format").status.success());
    let check = output("inspect");
    assert!(check.status.success());
    assert!(
        String::from_utf8(check.stdout)
            .unwrap()
            .contains("clean sequence=1")
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let mut degraded = bytes;
    degraded[..B].fill(0);
    fs::write(&path, &degraded).unwrap();
    assert_eq!(
        inspect(&path).unwrap().volume.redundancy,
        Redundancy::Degraded(Damage::Blank)
    );
    assert_eq!(fs::read(&path).unwrap(), degraded);
    degraded[B..2 * B].fill(0);
    fs::write(&path, &degraded).unwrap();
    assert!(!output("inspect").status.success());
    assert_eq!(fs::read(&path).unwrap(), degraded);
}

#[test]
fn sync_survives_process_exit_without_destructors() {
    const KEY: &str = "ASTRAFS_TEST_CHILD_IMAGE";
    if let Some(file) = std::env::var_os(KEY) {
        let mut image = Image::open(file).unwrap();
        let mut work = Workspace::default();
        let mut fs = work.reopen(&mut image).unwrap();
        let h = fs.create(ROOT, b"x", Access::Write).unwrap();
        fs.write(h, b"checkpoint").unwrap();
        fs.fsync(h).unwrap();
        std::process::exit(0);
    }
    let dir = tempdir().unwrap();
    let path = dir.path().join("volume");
    format(&path, BLOCKS, VOLUME).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "sync_survives_process_exit_without_destructors"])
        .env(KEY, &path)
        .status()
        .unwrap();
    assert!(status.success());
    let mut image = Image::open(path).unwrap();
    let mut work = Workspace::default();
    let mut fs = work.reopen(&mut image).unwrap();
    let h = fs.open(ROOT, b"x", Access::Read).unwrap();
    let mut out = [0; 10];
    assert_eq!(fs.read(h, &mut out).unwrap(), 10);
    assert_eq!(&out, b"checkpoint");
}

// Simulate a stopped installer. The selected home write never reaches the OS.
struct Stop {
    image: Image,
    at: u64,
}

impl ReadBlocks for Stop {
    type Error = io::Error;
    fn capacity(&mut self) -> io::Result<u64> {
        self.image.capacity()
    }
    fn read(&mut self, n: u64, b: &mut Block) -> io::Result<()> {
        self.image.read(n, b)
    }
}
impl BlockDevice for Stop {
    fn write(&mut self, n: u64, b: &Block) -> io::Result<()> {
        if n == self.at {
            return Err(io::Error::other("interrupted"));
        }
        self.image.write(n, b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.image.flush()
    }
}

fn pending(path: &Path) {
    format(path, BLOCKS, VOLUME).unwrap();
    let layout = inspect(path).unwrap().layout;
    let mut image = Image::open(path).unwrap();
    let mut work = Workspace::default();
    work.reopen(&mut image)
        .unwrap()
        .create(ROOT, b"pending", Access::Write)
        .unwrap();
    let mut stop = Stop {
        image,
        at: layout.data_range().start,
    };
    let mut fs = work.reopen(&mut stop).unwrap();
    let f = fs.open(ROOT, b"pending", Access::Write).unwrap();
    assert!(fs.write(f, b"new").is_err());
}

#[test]
fn pending_inspection_and_interrupted_recovery() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    pending(&path);
    let before = fs::read(&path).unwrap();
    let info = inspect(&path).unwrap();
    assert_eq!(
        info.state,
        JournalState::Committed {
            sequence: 3,
            count: 2
        }
    );
    assert_eq!(info.free_blocks, BLOCKS - 40);
    let status = Command::new(BIN)
        .arg("inspect")
        .arg(&path)
        .output()
        .unwrap();
    assert!(status.status.success());
    assert!(
        String::from_utf8(status.stdout)
            .unwrap()
            .contains("recovery required")
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    let mut work = Workspace::default();
    for at in [info.layout.metadata_range().start, 2] {
        let mut stop = Stop {
            image: Image::open(&path).unwrap(),
            at,
        };
        assert!(work.reopen(&mut stop).is_err());
        drop(stop);
        let mixed = fs::read(&path).unwrap();
        assert_eq!(inspect(&path).unwrap(), info);
        assert_eq!(fs::read(&path).unwrap(), mixed);
    }
    let mut image = Image::open(&path).unwrap();
    let mut fs = work.reopen(&mut image).unwrap();
    let h = fs.open(ROOT, b"pending", Access::Read).unwrap();
    let mut data = [0; 3];
    assert_eq!(fs.read(h, &mut data).unwrap(), 3);
    assert_eq!(&data, b"new");
    assert_eq!(fs.state(), JournalState::Clean { sequence: 3 });
}

#[test]
fn rejected_log_payload_never_changes_the_image() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    pending(&path);
    let mut bytes = fs::read(&path).unwrap();
    bytes[4 * B] ^= 1;
    fs::write(&path, &bytes).unwrap();
    assert!(inspect(&path).is_err());
    assert!(
        Workspace::default()
            .reopen(&mut Image::open(&path).unwrap())
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

// Independent bit-at-a-time Castagnoli checksum for mutations that must
// reach semantic validation, including the nested catalog in a redo log.
fn crc(data: &[u8]) -> [u8; 4] {
    let mut value = !0u32;
    for &byte in data {
        value ^= u32::from(byte);
        for _ in 0..8 {
            value = (value >> 1) ^ ((value & 1).wrapping_neg() & 0x82f6_3b78);
        }
    }
    (!value).to_le_bytes()
}

fn seal(bytes: &mut [u8], block: usize, end: usize) {
    let start = block * B;
    let sum = crc(&bytes[start..start + end]);
    bytes[start + end..start + end + 4].copy_from_slice(&sum);
}

#[test]
fn unsupported_checksummed_header_never_falls_back_or_repairs() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("volume");
    format(&path, BLOCKS, VOLUME).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes[48] = 1;
    seal(&mut bytes, 0, B - 4);
    fs::write(&path, &bytes).unwrap();
    assert!(inspect(&path).is_err());
    assert!(
        Workspace::default()
            .reopen(&mut Image::open(&path).unwrap())
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

struct AuditDevice<'a> {
    bytes: &'a [u8],
    reads: usize,
    mutations: usize,
}

impl ReadBlocks for AuditDevice<'_> {
    type Error = ();
    fn capacity(&mut self) -> Result<u64, ()> {
        Ok(BLOCKS)
    }
    fn read(&mut self, block: u64, buf: &mut Block) -> Result<(), ()> {
        self.reads += 1;
        assert!(block < BLOCKS);
        let i = block as usize * B;
        buf.copy_from_slice(&self.bytes[i..i + B]);
        Ok(())
    }
}

impl BlockDevice for AuditDevice<'_> {
    fn write(&mut self, _: u64, _: &Block) -> Result<(), ()> {
        self.mutations += 1;
        Err(())
    }
    fn flush(&mut self) -> Result<(), ()> {
        self.mutations += 1;
        Err(())
    }
}

#[test]
fn inspect_and_recovery_refuse_the_same_malformed_transactions_before_writes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("pending");
    pending(&path);
    let original = fs::read(path).unwrap();
    let mut work = Workspace::default();
    let mut bytes = original.clone();
    let mut seed = 0x51a7_b39du32;
    let mut rejected = 0;
    for case in 0..512 {
        bytes.copy_from_slice(&original);
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let block = case % 6;
        let offset = (seed >> 12) as usize % 288;
        bytes[block * B + offset] ^= 1 << (seed & 7);
        if case % 4 < 2 {
            match block {
                0 | 1 => seal(&mut bytes, block, B - 4),
                2 | 3 => seal(&mut bytes, block, B - 5),
                5 => {
                    seal(&mut bytes, 5, B - 4);
                    let sum = crc(&bytes[5 * B..6 * B]);
                    bytes[3 * B + 88..3 * B + 92].copy_from_slice(&sum);
                    seal(&mut bytes, 3, B - 5);
                }
                _ => (),
            }
        }
        let mut image = AuditDevice {
            bytes: &bytes,
            reads: 0,
            mutations: 0,
        };
        let status = work.inspect(&mut image);
        assert!(image.reads <= 7);
        assert_eq!(image.mutations, 0);
        let inspected_reads = image.reads;
        image.reads = 0;
        let diagnosis = work.fsck(&mut image);
        assert_eq!(
            diagnosis.map(|r| r.inspection).map_err(|e| e.source),
            status
        );
        assert_eq!((image.reads, image.mutations), (inspected_reads, 0));
        if status.is_err() {
            rejected += 1;
            image.reads = 0;
            assert!(work.reopen(&mut image).is_err());
            assert!(image.reads <= 7);
            assert_eq!(image.mutations, 0);
        }
    }
    assert!(rejected > 300);
}

#[test]
fn linux_declines_oversized_committed_file_before_replay() {
    use astrafs_core::{RecoveryError, fs::FileError};
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("image");
    format(&path, BLOCKS, VOLUME).unwrap();
    let home = inspect(&path).unwrap().layout.metadata_range().start;
    let mut work = Workspace::default();
    {
        let mut image = Image::open(&path).unwrap();
        let mut fs = work.reopen(&mut image).unwrap();
        let f = fs.create(ROOT, b"sparse", Access::Write).unwrap();
        fs.truncate(f, i64::MAX as u64).unwrap();
        let mut stop = Stop { image, at: home };
        let mut fs = work.reopen(&mut stop).unwrap();
        let f = fs.open(ROOT, b"sparse", Access::Write).unwrap();
        assert!(fs.truncate(f, i64::MAX as u64 + 1).is_err());
    }
    let before = fs::read(&path).unwrap();
    let report = inspect(&path).unwrap();
    assert!(matches!(report.state, JournalState::Committed { .. }));
    assert!(matches!(
        work.reopen(&mut Image::open(&path).unwrap()),
        Err(FileError::Recovery(RecoveryError::RejectedSnapshot))
    ));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(inspect(&path).unwrap(), report);
}

#[test]
fn maximum_misaligned_write_cannot_replay_a_mixed_descriptor() {
    use astrafs_core::{
        fs::FileError,
        journal::{JournalError, Phase, RecordError},
    };
    use astrafs_simulator::{Operation::*, SimError};

    let mut work = Workspace::default();
    let mut sim = Simulator::new(BLOCKS).unwrap();
    work.format(&mut sim, VOLUME).unwrap();
    let mut fs = work.reopen(&mut sim).unwrap();
    fs.create(ROOT, b"max", Access::ReadWrite).unwrap();
    let free = fs.free_blocks().unwrap();
    let seed = sim.into_durable();
    let data = vec![0x6d; 128 * 1024];
    // Six reads including capacity, one fence, 34 log images, flush,
    // descriptor write, then the interrupted publication flush.
    let publish = 6 + 1 + 34 + 2;
    // Only sectors 0, 1 and 7 change. Exercise all eight combinations.
    for mask in [0, 1, 2, 3, 0x80, 0x81, 0x82, 0x83] {
        let mut sim = Simulator::reopen(seed.clone());
        sim.inject_flush_cut_at(publish, &[(3, mask)]).unwrap();
        let mut fs = work.reopen(&mut sim).unwrap();
        let f = fs.open(ROOT, b"max", Access::ReadWrite).unwrap();
        assert_eq!(
            fs.write_at(f, 1, &data),
            Err(FileError::Journal(JournalError::Io {
                phase: Phase::Publish,
                source: SimError::PowerLoss,
            }))
        );
        assert_eq!(&sim.trace()[publish - 1..], &[Write(3), Flush]);

        let mut sim = Simulator::reopen(sim.into_durable());
        let reopened = work.reopen(&mut sim);
        let rejection = match mask {
            2 | 0x81 => Some(RecordError::BadChecksum),
            0x80 | 0x82 => Some(RecordError::Conflict),
            _ => None,
        };
        if let Some(reason) = rejection {
            assert_eq!(
                reopened.err(),
                Some(FileError::Journal(JournalError::InvalidRecord(reason)))
            );
            assert!(
                sim.trace()
                    .iter()
                    .all(|op| matches!(op, Capacity | Read(_)))
            );
            continue;
        }
        let mut fs = reopened.unwrap();
        let f = fs.open(ROOT, b"max", Access::Read).unwrap();
        if mask == 0x83 {
            let mut actual = vec![0xff; data.len() + 1];
            assert_eq!(fs.read(f, &mut actual), Ok(data.len() + 1));
            assert_eq!(actual[0], 0);
            assert_eq!(actual[1..], data);
            assert_eq!(fs.free_blocks(), Ok(free - 33));
        } else {
            assert_eq!(fs.stat(f).unwrap().size_bytes, 0);
            assert_eq!(fs.free_blocks(), Ok(free));
        }
    }
}

#[test]
fn linux_applies_the_same_pending_limits_before_inspection_and_installation() {
    use astrafs_core::{RecoveryError, RecoveryLimits, RecoveryResource, fs::FileError};
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("image");
    pending(&path);
    let bytes = fs::read(&path).unwrap();
    let mut work = Workspace::default();
    for (resource, limit, reads) in [
        (RecoveryResource::RedoImages, 1, 4),
        (RecoveryResource::NameBytes, 6, 7),
    ] {
        let mut limits = RecoveryLimits::default();
        match resource {
            RecoveryResource::RedoImages => limits.redo_images = limit,
            RecoveryResource::NameBytes => limits.name_bytes = limit,
            _ => unreachable!(),
        }
        work.set_recovery_limits(limits);
        let mut device = AuditDevice {
            bytes: &bytes,
            reads: 0,
            mutations: 0,
        };
        let expected = RecoveryError::LimitExceeded {
            resource,
            limit,
            observed: limit + 1,
        };
        let err = work.fsck(&mut device).unwrap_err();
        assert_eq!(
            err.kind(),
            astrafs_core::journal::CheckFailure::ResourceLimit
        );
        assert_eq!(err.source, expected);
        assert_eq!((device.reads, device.mutations), (reads, 0));
        device.reads = 0;
        assert_eq!(work.inspect(&mut device).err(), Some(expected));
        assert_eq!((device.reads, device.mutations), (reads, 0));
        assert_eq!(
            work.reopen(&mut device).err(),
            Some(FileError::Recovery(expected))
        );
        assert_eq!((device.reads, device.mutations), (reads * 2, 0));
    }
    work.set_recovery_limits(RecoveryLimits::default());
    work.reopen(&mut Image::open(&path).unwrap()).unwrap();
    assert_eq!(
        inspect(&path).unwrap().state,
        JournalState::Clean { sequence: 3 }
    );
}

#[test]
fn paged_format_is_explicit_and_preserves_the_misaligned_linux_request_budget() {
    use astrafs_core::journal::CatalogFormat;
    use astrafs_linux::MIN_PAGED_BLOCKS;
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("paged");
    assert_eq!(MIN_PAGED_BLOCKS, 48);
    assert!(astrafs_linux::format_paged(&path, MIN_PAGED_BLOCKS - 1, VOLUME).is_err());
    assert!(!path.exists());
    assert!(
        Command::new(BIN)
            .arg("format")
            .arg(&path)
            .args(["128", "--paged"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let summary = Command::new(BIN)
        .arg("inspect")
        .arg(&path)
        .output()
        .unwrap();
    assert!(summary.status.success());
    assert!(
        String::from_utf8(summary.stdout)
            .unwrap()
            .contains("catalog=Paged metadata=42..47")
    );
    let before = fs::read(&path).unwrap();
    assert!(astrafs_linux::format_paged(&path, 128, VOLUME).is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    let layout = inspect(&path).unwrap().layout;
    assert_eq!(layout.catalog_format(), CatalogFormat::Paged);
    assert_eq!(layout.data_capacity(), 33);
    let data = vec![0x83; 128 * 1024];
    let mut workspace = Workspace::default();
    {
        let mut device = Image::open(&path).unwrap();
        let mut fs = workspace.reopen(&mut device).unwrap();
        let f = fs.create(ROOT, b"file", Access::ReadWrite).unwrap();
        // 48 full names need all four pages.
        let id = fs.stat(f).unwrap().id;
        for i in 0..48 {
            fs.link(ROOT, &[i + 65; 255], id).unwrap();
        }
        assert_eq!(fs.write_at(f, 4095, &data).unwrap(), data.len());
    }
    let mut device = Image::open(&path).unwrap();
    let mut fs = workspace.reopen(&mut device).unwrap();
    let f = fs.open(ROOT, &[112; 255], Access::Read).unwrap();
    assert_eq!(fs.stat(f).unwrap().links, 49);
    let mut out = vec![0; data.len()];
    assert_eq!(fs.read_at(f, 4095, &mut out).unwrap(), out.len());
    assert_eq!(out, data);
}

#[test]
fn incremental_cli_keeps_33_data_slots_and_exposes_the_last_metadata_change() {
    use astrafs_core::journal::CatalogFormat;
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("incremental");
    assert!(astrafs_linux::format_incremental(&path, 47, VOLUME).is_err());
    assert!(!path.exists());
    assert!(
        Command::new(BIN)
            .arg("format")
            .arg(&path)
            .args(["128", "--incremental"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let report = inspect(&path).unwrap();
    assert_eq!(report.layout.catalog_format(), CatalogFormat::Incremental);
    assert_eq!(report.layout.data_capacity(), 33);
    assert_eq!(report.metadata_generation, 1);

    let mut workspace = Workspace::default();
    let mut data = vec![0x19; 128 * 1024];
    for (i, byte) in [0x19, 0x57, 0x80].into_iter().enumerate() {
        let mut device = Image::open(&path).unwrap();
        let mut fs = workspace.reopen(&mut device).unwrap();
        let handle = if i == 0 {
            fs.create(ROOT, b"file", Access::ReadWrite).unwrap()
        } else {
            let handle = fs.open(ROOT, b"file", Access::ReadWrite).unwrap();
            let mut got = vec![0; data.len()];
            assert_eq!(fs.read_at(handle, 4095, &mut got).unwrap(), data.len());
            assert_eq!(got, data);
            handle
        };
        data.fill(byte);
        assert_eq!(fs.write_at(handle, 4095, &data).unwrap(), data.len());
    }
    let before = fs::read(&path).unwrap();
    let summary = Command::new(BIN)
        .arg("inspect")
        .arg(&path)
        .output()
        .unwrap();
    assert!(summary.status.success());
    let text = String::from_utf8(summary.stdout).unwrap();
    for expected in [
        "catalog=Incremental metadata=42..47",
        "metadata_generation=3",
        "clean sequence=5",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    assert!(astrafs_linux::format_incremental(&path, 128, VOLUME).is_err());
    assert_eq!(before, fs::read(&path).unwrap());
}

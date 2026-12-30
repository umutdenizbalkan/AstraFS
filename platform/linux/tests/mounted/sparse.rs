// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Regression for AFS-F01. Use a real shared mapping and a second open
//! description, so a successful pread can be compared to a sparse copy.
use super::*;
use nix::{
    errno::Errno,
    libc,
    unistd::{
        Whence::{SeekData, SeekHole},
        lseek64,
    },
};
#[path = "../format2_mount/mapping.rs"]
mod mapping;
use mapping::Mapping;
mod schedule;

pub(super) const LEN: usize = 32 * 1024;
pub(super) const MARK: usize = 8192 + 17;
const SECOND: usize = MARK + 4096;
const TAIL: usize = 24 * 1024;
const SHORT: usize = TAIL - 13;

/// Dirty one shared page of a LEN-byte file at MARK, run `between`, then
/// return two successive msync results. The guard stays in this fixture.
pub(super) fn store_and_msync(
    file: &File,
    value: u8,
    between: impl FnOnce(),
) -> [std::io::Result<()>; 2] {
    let mapping = Mapping::map(file).unwrap();
    mapping.store(false, value);
    between();
    [mapping.sync(), mapping.sync()]
}

// Copy only the data ranges to a zero-filled destination. A missed page
// must fail even if the tail and all directly read bytes are correct.
fn check_copy(file: &File, stage: &str) {
    let mut expected = vec![0; LEN];
    expected[MARK] = b'Z';
    expected[TAIL] = b'T';
    compare_copy(file, &expected, stage);
}

fn compare_copy(file: &File, expected: &[u8], stage: &str) {
    let mut direct = vec![0; LEN];
    file.read_exact_at(&mut direct, 0).unwrap();
    assert!(direct == expected, "{stage}: unexpected direct read");
    let mut copy = vec![0; LEN];
    let fd = file;
    let mut pos = 0;
    while pos < LEN as i64 {
        let start = match lseek64(fd, pos, SeekData) {
            Err(Errno::ENXIO) => break,
            result => result.unwrap(),
        };
        assert!((pos..LEN as i64).contains(&start));
        let end = lseek64(fd, start, SeekHole).unwrap();
        assert!(start < end && end <= LEN as i64);
        file.read_exact_at(&mut copy[start as usize..end as usize], start as u64)
            .unwrap();
        pos = end;
    }
    assert_eq!(
        copy[MARK], direct[MARK],
        "{stage}: sparse copy skipped byte {MARK}"
    );
    assert!(copy == direct, "{stage}: sparse copy differs from source");
    assert!(lseek64(fd, MARK as i64, SeekHole).unwrap() > MARK as i64);
}

#[test]
#[ignore = "requires /dev/fuse"]
fn shared_mapping_never_disappears_from_a_sparse_copy() {
    for writeback in [false, true] {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("mount");
        let image = tmp.path().join("image");
        fs::create_dir(&dir).unwrap();
        format(&image, 96, [9; 16]).unwrap();
        let path = dir.join("mapped");
        let mount = Mounted::start(&image, &dir, writeback);
        {
            let writer = File::create_new(&path).unwrap();
            writer.set_len(LEN as u64).unwrap();
            writer.write_all_at(b"T", TAIL as u64).unwrap();
            writer.sync_all().unwrap();
            let reader = File::open(&path).unwrap();
            let mapping = Mapping::dirty(&writer).unwrap();
            check_copy(&reader, "dirty");
            mapping.sync().unwrap();
            check_copy(&reader, "msync");
            writer.sync_all().unwrap();
            check_copy(&reader, "fsync");
        }
        mount.finish();
        let mount = Mounted::start(&image, &dir, writeback);
        check_copy(&File::open(path).unwrap(), "remount");
        mount.finish();
    }
}

#[test]
#[ignore = "requires /dev/fuse"]
fn mapped_write_on_full_volume_reports_failure_at_msync() {
    for writeback in [false, true] {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("mount");
        let image = tmp.path().join("image");
        fs::create_dir(&dir).unwrap();
        format(&image, astrafs_linux::MIN_BLOCKS, [3; 16]).unwrap();
        let path = dir.join("mapped");
        let mount = Mounted::start(&image, &dir, writeback);
        {
            let full = File::create_new(dir.join("full")).unwrap();
            full.write_all_at(&[5; 4096], 0).unwrap();
            full.sync_all().unwrap();
            let file = File::create_new(&path).unwrap();
            file.set_len(LEN as u64).unwrap();
            file.sync_all().unwrap();
            let mapping = Mapping::dirty(&file).unwrap();
            let error = mapping.sync().unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
        }
        mount.finish();
        assert_eq!(inspect(&image).unwrap().free_blocks, 0);
        let mount = Mounted::start(&image, &dir, writeback);
        assert!(fs::read(&path).unwrap() == vec![0; LEN]);
        assert!(fs::read(dir.join("full")).unwrap() == [5; 4096]);
        mount.finish();
    }
}

#[test]
#[ignore = "requires /dev/fuse"]
fn mapped_writer_close_and_truncate_do_not_resurrect_cached_bytes() {
    for writeback in [false, true] {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("mount");
        let image = tmp.path().join("image");
        fs::create_dir(&dir).unwrap();
        format(&image, 96, [6; 16]).unwrap();
        let path = dir.join("mapped");
        let mount = Mounted::start(&image, &dir, writeback);
        let writer = File::create_new(&path).unwrap();
        writer.set_len(LEN as u64).unwrap();
        writer.write_all_at(b"T", TAIL as u64).unwrap();
        writer.sync_all().unwrap();
        let reader = File::open(&path).unwrap();
        let mapping = Mapping::dirty(&writer).unwrap();
        drop(writer);
        mapping.sync().unwrap();
        check_copy(&reader, "writer closed");
        drop(mapping);
        // The second descriptor has cached the entire old file. Shrink
        // inside the dirty block, then grow without writing any bytes.
        let resizer = OpenOptions::new().write(true).open(&path).unwrap();
        resizer.set_len(MARK as u64).unwrap();
        resizer.set_len(LEN as u64).unwrap();
        resizer.sync_all().unwrap();
        let mut data = vec![0xff; LEN];
        reader.read_exact_at(&mut data, 0).unwrap();
        assert!(data.iter().all(|b| *b == 0));
        drop((reader, resizer));
        mount.finish();
        let mount = Mounted::start(&image, &dir, writeback);
        assert!(fs::read(path).unwrap() == data);
        mount.finish();
    }
}

#[test]
fn invalid_mapping_inputs_fail_before_the_store() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("fixture");
    let writer = File::create_new(&path).unwrap();
    writer.set_len((LEN - 1) as u64).unwrap();
    assert_eq!(
        Mapping::dirty(&writer).err().unwrap().kind(),
        std::io::ErrorKind::InvalidInput
    );
    writer.set_len(LEN as u64).unwrap();
    let reader = File::open(&path).unwrap();
    assert_eq!(
        Mapping::dirty(&reader).err().unwrap().raw_os_error(),
        Some(libc::EACCES)
    );
    assert_eq!(fs::read(&path).unwrap(), vec![0; LEN]);
}

#[test]
fn mapping_owns_pages_across_close_and_releases_them_on_error() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("fixture");
    let writer = File::create_new(&path).unwrap();
    writer.set_len(LEN as u64).unwrap();
    let mapped = || {
        let inode = path.metadata().unwrap().ino().to_string();
        fs::read_to_string("/proc/self/maps")
            .unwrap()
            .lines()
            .any(|line| {
                line.split_whitespace().nth(4) == Some(inode.as_str()) && line.ends_with("/fixture")
            })
    };
    let run = || -> std::io::Result<()> {
        let mapping = Mapping::dirty(&writer)?;
        drop(writer);
        assert!(mapped());
        mapping.sync()?;
        Err(std::io::Error::other("exit while mapped"))
    };
    assert_eq!(run().unwrap_err().to_string(), "exit while mapped");
    assert!(!mapped());
    assert_eq!(fs::read(&path).unwrap()[MARK], b'Z');
}

#[test]
#[ignore = "requires /dev/fuse"]
fn overlapping_mappings_keep_prefix_and_refault_zero_after_concurrent_truncate() {
    use std::{sync::mpsc, thread};
    for writeback in [false, true] {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("mnt");
        fs::create_dir(&dir).unwrap();
        let image = tmp.path().join("image");
        astrafs_linux::format_incremental(&image, 128, [71; 16]).unwrap();
        let path = dir.join("mapped");
        let mount = Mounted::start(&image, &dir, writeback);
        let mut expected = vec![0; LEN];
        {
            let writer = File::create_new(&path).unwrap();
            writer.set_len(LEN as u64).unwrap();
            let peer = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            let resizer = OpenOptions::new().write(true).open(&path).unwrap();
            let reader = File::open(&path).unwrap();
            let mapping = Mapping::map(&writer).unwrap();
            // A fixed working set for running under a guest memory.high
            // threshold. Avoid unbounded allocations on developer machines.
            let mut pressure = vec![0u8; 32 * 1024 * 1024];
            for round in 1..=12u8 {
                for page in pressure.chunks_mut(4096) {
                    page[0] = round;
                }
                std::hint::black_box(&pressure);
                writer.write_all_at(&[round], TAIL as u64).unwrap();
                writer.sync_all().unwrap();
                assert_eq!(mapping.tail(), round);
                let (ready, wait_ready) = mpsc::channel();
                let (go, wait_go) = mpsc::channel();
                thread::scope(|scope| {
                    let file = &peer;
                    scope.spawn(move || {
                        let other = Mapping::map(file).unwrap();
                        ready.send(()).unwrap();
                        wait_go.recv_timeout(Duration::from_secs(10)).unwrap();
                        other.store(true, round + 40);
                    });
                    wait_ready.recv_timeout(Duration::from_secs(10)).unwrap();
                    mapping.store(false, round);
                    go.send(()).unwrap();
                    resizer.set_len(SHORT as u64).unwrap();
                    resizer.set_len(LEN as u64).unwrap();
                });
                assert_eq!(mapping.tail(), 0, "stale mapped tail in round {round}");
                expected[MARK] = round;
                expected[SECOND] = round + 40;
                compare_copy(&reader, &expected, "regrown while mapped");
                mapping.sync().unwrap();
                writer.sync_all().unwrap();
            }
        }
        mount.finish();
        astrafs_linux::fsck_volume(&image).unwrap();
        let mount = Mounted::start(&image, &dir, writeback);
        compare_copy(&File::open(path).unwrap(), &expected, "remounted");
        mount.finish();
    }
}

#[test]
#[ignore = "requires /dev/fuse"]
fn hole_punch_refuses_dirty_and_clean_ranges_without_losing_bytes() {
    use nix::fcntl::{FallocateFlags as Flags, fallocate};
    for writeback in [false, true] {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("mnt");
        fs::create_dir(&dir).unwrap();
        let image = tmp.path().join("image");
        format(&image, 96, [72; 16]).unwrap();
        let path = dir.join("mapped");
        let mount = Mounted::start(&image, &dir, writeback);
        {
            let file = File::create_new(&path).unwrap();
            file.set_len(LEN as u64).unwrap();
            file.write_all_at(b"T", TAIL as u64).unwrap();
            file.sync_all().unwrap();
            let map = Mapping::dirty(&file).unwrap();
            for (start, len) in [(8192, 4096), (TAIL as i64 - 1, 2)] {
                let flags = Flags::FALLOC_FL_PUNCH_HOLE | Flags::FALLOC_FL_KEEP_SIZE;
                assert_eq!(fallocate(&file, flags, start, len), Err(Errno::EOPNOTSUPP));
                assert_eq!(file.metadata().unwrap().len(), LEN as u64);
                check_copy(&file, "refused punch");
                map.sync().unwrap();
                file.sync_all().unwrap();
            }
        }
        mount.finish();
        let mount = Mounted::start(&image, &dir, writeback);
        check_copy(&File::open(path).unwrap(), "punch remount");
        mount.finish();
    }
}

#[test]
#[ignore = "requires /dev/fuse"]
fn large_sparse_offsets_preserve_data_and_zeroes_across_remount() {
    let end = (6_u64 << 30) + 17;
    let marker = (1_u64 << 32) - 2;
    for writeback in [false, true] {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("mnt");
        fs::create_dir(&dir).unwrap();
        let image = tmp.path().join("image");
        astrafs_linux::format_incremental(&image, 128, [73; 16]).unwrap();
        let path = dir.join("large");
        let mount = Mounted::start(&image, &dir, writeback);
        {
            let file = File::create_new(&path).unwrap();
            file.write_all_at(b"edge", marker).unwrap();
            file.write_all_at(b"x", end - 1).unwrap();
            file.sync_all().unwrap();
        }
        mount.finish();
        let mount = Mounted::start(&image, &dir, writeback);
        {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            assert_eq!(file.metadata().unwrap().len(), end);
            let mut buf = [0; 6];
            file.read_exact_at(&mut buf, marker - 1).unwrap();
            assert_eq!(&buf, b"\0edge\0");
            file.read_exact_at(&mut buf, end - 6).unwrap();
            assert_eq!(&buf, b"\0\0\0\0\0x");
            assert_eq!(lseek64(&file, marker as i64, SeekHole).unwrap(), end as i64);
            file.set_len(marker + 2).unwrap();
            file.set_len(end).unwrap();
            file.sync_all().unwrap();
            file.read_exact_at(&mut buf, marker - 1).unwrap();
            assert_eq!(&buf, b"\0ed\0\0\0");
            file.read_exact_at(&mut buf, end - 6).unwrap();
            assert_eq!(buf, [0; 6]);
        }
        mount.finish();
        assert_eq!(
            astrafs_linux::fsck_volume(&image).unwrap()[0]
                .accounting
                .allocated_blocks,
            1
        );
    }
}

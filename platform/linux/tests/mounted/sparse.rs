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
mod mapping;
use mapping::Mapping;

const LEN: usize = 32 * 1024;
const MARK: usize = 8192 + 17;
const TAIL: usize = 24 * 1024;

// Copy only the data ranges to a zero-filled destination. A missed page
// must fail even if the tail and all directly read bytes are correct.
fn check_copy(file: &File, stage: &str) {
    let mut expected = vec![0; LEN];
    expected[MARK] = b'Z';
    expected[TAIL] = b'T';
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

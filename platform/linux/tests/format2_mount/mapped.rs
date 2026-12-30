// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Shared mappings of sparse files (AFS-F01, AFS-LINUX2). The first store to a hole
//! through a mapping reaches the server late, so a copy that skips holes must still find
//! it. A byte oracle predicts every stable view of the combined schedule. Mapped stores
//! stay on two pages below the shortest length.

use crate::{MODES, Mounted, PLAIN, Rng, clean, format, limits::fill};
use astrafs_core::BLOCK_SIZE;
use nix::{
    errno::Errno,
    fcntl::{FallocateFlags as Flags, fallocate},
    unistd::{
        Whence::{SeekData, SeekHole},
        lseek64,
    },
};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};
use tempfile::{TempDir, tempdir};

#[path = "mapping.rs"]
mod mapping;
pub use mapping::Mapping;

pub const LEN: usize = 32 * 1024;
pub const MARK: usize = 8192 + 17;
const SECOND: usize = MARK + 4096;
const TAIL: usize = 24 * 1024;
const SHORT: usize = TAIL - 13;
const WAIT: Duration = Duration::from_secs(10);
/// A fixed working set, for a run under a memory limit of the guest.
const PRESSURE: usize = 32 * 1024 * 1024;

fn place(mode: &[&str]) -> (TempDir, PathBuf, PathBuf) {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 2_500, mode);
    (dir, image, root)
}

fn code<T>(result: io::Result<T>) -> Option<Errno> {
    let error = result.err()?;
    Some(Errno::from_raw(error.raw_os_error().unwrap()))
}

fn both(path: &Path) -> File {
    let mut options = OpenOptions::new();
    options.read(true).write(true).open(path).unwrap()
}

/// The bytes up to the end, and the blocks that a file has to have.
struct Oracle {
    bytes: Vec<u8>,
    written: BTreeSet<usize>,
}

impl Oracle {
    fn new() -> Self {
        Self {
            bytes: vec![0; LEN],
            written: BTreeSet::new(),
        }
    }

    /// A store through a mapping reaches the server as its whole page, too.
    fn write(&mut self, at: usize, data: &[u8]) {
        self.bytes[at..at + data.len()].copy_from_slice(data);
        self.written
            .extend(at / BLOCK_SIZE..(at + data.len()).div_ceil(BLOCK_SIZE));
    }

    fn resize(&mut self, len: usize) {
        if len < self.bytes.len() {
            self.written.retain(|block| block * BLOCK_SIZE < len);
        }
        self.bytes.resize(len, 0);
    }

    fn punch(&mut self, at: usize, len: usize) {
        self.bytes[at..at + len].fill(0);
        let whole = at.div_ceil(BLOCK_SIZE)..(at + len) / BLOCK_SIZE;
        self.written.retain(|block| !whole.contains(block));
    }
}

/// Compare a direct read and a copy by `SEEK_DATA` and `SEEK_HOLE` with the oracle,
/// up to the exact end.
fn compare(file: &File, oracle: &Oracle, stage: &str) {
    let expected = &oracle.bytes;
    let end = expected.len();
    assert_eq!(file.metadata().unwrap().len(), end as u64, "{stage}: size");
    let mut direct = vec![0xa5; end + 1];
    let mut done = 0;
    while done < direct.len() {
        match file.read_at(&mut direct[done..], done as u64).unwrap() {
            0 => break,
            n => done += n,
        }
    }
    assert_eq!(done, end, "{stage}: a read past the end");
    direct.truncate(end);
    if let Some(at) = direct.iter().zip(expected).position(|(a, b)| a != b) {
        panic!("{stage}: byte {at} is {}, not {}", direct[at], expected[at]);
    }
    let mut copy = vec![0; end];
    let mut at = 0;
    loop {
        let from = match lseek64(file, at, SeekData) {
            Err(Errno::ENXIO) => break,
            result => result.unwrap(),
        };
        let to = lseek64(file, from, SeekHole).unwrap();
        assert!(at <= from && from < to && to <= end as i64, "{stage}");
        file.read_exact_at(&mut copy[from as usize..to as usize], from as u64)
            .unwrap();
        at = to;
    }
    assert!(copy == *expected, "{stage}: the sparse copy differs");
    // One hole at the end, and nothing beyond it.
    assert_eq!(lseek64(file, 0, SeekHole), Ok(end as i64), "{stage}");
    for mode in [SeekData, SeekHole] {
        assert_eq!(lseek64(file, end as i64, mode), Err(Errno::ENXIO));
    }
}

fn punch(file: &File, oracle: &mut Oracle, at: usize, len: usize) {
    let mode = Flags::FALLOC_FL_PUNCH_HOLE | Flags::FALLOC_FL_KEEP_SIZE;
    fallocate(file, mode, at as i64, len as i64).unwrap();
    oracle.punch(at, len);
}

/// The blocks of a stable file are those of the oracle, and one for a map outside the inode.
fn blocks(file: &File, oracle: &Oracle, stage: &str) {
    let has = file.metadata().unwrap().blocks() / 8;
    let data = oracle.written.len() as u64;
    assert!(
        (data..=data + 1).contains(&has),
        "{stage}: {has} for {data}"
    );
}

/// A store through a mapping is in a sparse copy of another descriptor at once, after
/// `msync`, after `fsync` and after a remount.
#[test]
#[ignore = "requires FUSE"]
fn a_mapped_store_is_in_every_sparse_copy() {
    for mode in MODES {
        let (_dir, image, root) = place(mode);
        let path = root.join("mapped");
        let mounted = Mounted::start(&image, &root, &[]);
        let mut oracle = Oracle::new();
        {
            let writer = File::create_new(&path).unwrap();
            writer.set_len(LEN as u64).unwrap();
            writer.write_all_at(b"T", TAIL as u64).unwrap();
            oracle.write(TAIL, b"T");
            writer.sync_all().unwrap();
            let reader = File::open(&path).unwrap();
            let mapping = Mapping::dirty(&both(&path)).unwrap();
            oracle.write(MARK, b"Z");
            compare(&reader, &oracle, "dirty");
            mapping.sync().unwrap();
            compare(&reader, &oracle, "msync");
            writer.sync_all().unwrap();
            compare(&reader, &oracle, "fsync");
        }
        mounted.finish();
        let mounted = Mounted::start(&image, &root, &[]);
        compare(&File::open(&path).unwrap(), &oracle, "remount");
        mounted.finish();
        clean(&image);
    }
}

/// The writer of a mapping closes. The file then shrinks inside the page and grows again,
/// and no old byte comes back, also not from the cache of another descriptor.
#[test]
#[ignore = "requires FUSE"]
fn a_closed_mapping_brings_nothing_back() {
    for mode in MODES {
        let (_dir, image, root) = place(mode);
        let path = root.join("mapped");
        let mounted = Mounted::start(&image, &root, &[]);
        let mut oracle = Oracle::new();
        let writer = File::create_new(&path).unwrap();
        writer.set_len(LEN as u64).unwrap();
        writer.write_all_at(b"T", TAIL as u64).unwrap();
        oracle.write(TAIL, b"T");
        writer.sync_all().unwrap();
        let reader = File::open(&path).unwrap();
        let mapping = Mapping::dirty(&both(&path)).unwrap();
        oracle.write(MARK, b"Z");
        drop(writer);
        mapping.sync().unwrap();
        compare(&reader, &oracle, "writer closed");
        drop(mapping);
        let resizer = OpenOptions::new().write(true).open(&path).unwrap();
        resizer.set_len(MARK as u64).unwrap();
        resizer.set_len(LEN as u64).unwrap();
        oracle.resize(MARK);
        oracle.resize(LEN);
        resizer.sync_all().unwrap();
        assert!(oracle.bytes.iter().all(|b| *b == 0));
        compare(&reader, &oracle, "grown again");
        drop((reader, resizer));
        mounted.finish();
        let mounted = Mounted::start(&image, &root, &[]);
        compare(&File::open(&path).unwrap(), &oracle, "remount");
        mounted.finish();
        clean(&image);
    }
}

/// The guard refuses a file of another size and a descriptor without write access.
#[test]
fn a_wrong_file_is_not_mapped() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("fixture");
    let writer = File::create_new(&path).unwrap();
    writer.set_len((LEN - 1) as u64).unwrap();
    let refused = Mapping::dirty(&writer).err().unwrap();
    assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
    writer.set_len(LEN as u64).unwrap();
    let reader = File::open(&path).unwrap();
    assert_eq!(code(Mapping::dirty(&reader)), Some(Errno::EACCES));
    assert_eq!(fs::read(&path).unwrap(), vec![0; LEN]);
}

/// The guard keeps its pages without the descriptor, and gives them back after an error.
#[test]
fn a_mapping_owns_its_pages() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("fixture");
    let writer = File::create_new(&path).unwrap();
    writer.set_len(LEN as u64).unwrap();
    let mapped = || {
        let inode = path.metadata().unwrap().ino().to_string();
        let maps = fs::read_to_string("/proc/self/maps").unwrap();
        maps.lines().any(|line| {
            line.split_whitespace().nth(4) == Some(&inode) && line.ends_with("/fixture")
        })
    };
    let run = || -> io::Result<()> {
        let mapping = Mapping::dirty(&both(&path))?;
        drop(writer);
        assert!(mapped());
        mapping.sync()?;
        Err(io::Error::other("the end while mapped"))
    };
    assert_eq!(run().unwrap_err().to_string(), "the end while mapped");
    assert!(!mapped());
    assert_eq!(fs::read(&path).unwrap()[MARK], b'Z');
}

/// Two mappings, a second writer, truncates below a page boundary, punches over dirty and
/// clean pages, and memory pressure. The mapped tail is read only at the full length and
/// after all threads have ended.
fn schedule(mode: &[&str], seed: u64) {
    let (_dir, image, root) = place(mode);
    let path = root.join("mapped");
    let mut rng = Rng::new(seed);
    let mut byte = || rng.below(255) as u8 + 1;
    let mut oracle = Oracle::new();
    let mounted = Mounted::start(&image, &root, &[]);
    {
        let writer = both(&{
            File::create_new(&path).unwrap();
            path.clone()
        });
        writer.set_len(LEN as u64).unwrap();
        writer.write_all_at(b"head", 0).unwrap();
        writer.write_all_at(b"T", TAIL as u64).unwrap();
        oracle.write(0, b"head");
        oracle.write(TAIL, b"T");
        writer.sync_all().unwrap();
        let peer = both(&path);
        let resizer = OpenOptions::new().write(true).open(&path).unwrap();
        let reader = File::open(&path).unwrap();
        let first = Mapping::map(&writer).unwrap();
        let mut writer = Some(writer);
        let mut pressure = vec![0u8; PRESSURE];
        compare(&reader, &oracle, "start");
        for round in 1..=12u8 {
            for page in pressure.chunks_mut(BLOCK_SIZE) {
                page[0] = round;
            }
            std::hint::black_box(&pressure);
            assert_eq!(first.tail(), oracle.bytes[TAIL], "round {round}: tail");
            let (a, b, c) = (byte(), byte(), byte());
            let (ready, wait_ready) = mpsc::channel();
            let (go, wait_go) = mpsc::channel();
            let (done, wait_done) = mpsc::channel();
            let at = 4 * BLOCK_SIZE + usize::from(round);
            thread::scope(|scope| {
                let file = &peer;
                // The guard cannot cross threads. Its dirty page outlives the unmap and
                // stays in the page cache until the sync.
                scope.spawn(move || {
                    let second = Mapping::map(file).unwrap();
                    ready.send(()).unwrap();
                    wait_go.recv_timeout(WAIT).unwrap();
                    second.store(true, b);
                    done.send(()).unwrap();
                });
                wait_ready.recv_timeout(WAIT).unwrap();
                first.store(false, a);
                go.send(()).unwrap();
                peer.write_all_at(&[c; 7], at as u64).unwrap();
                peer.write_all_at(&[c ^ 0x5a], 100 + u64::from(round))
                    .unwrap();
                // Every other round shrinks beside the store of the other mapping.
                if round % 2 == 0 {
                    resizer.set_len(SHORT as u64).unwrap();
                    resizer.set_len(LEN as u64).unwrap();
                }
                wait_done.recv_timeout(WAIT).unwrap();
            });
            oracle.write(MARK, &[a]);
            oracle.write(SECOND, &[b]);
            oracle.write(at, &[c; 7]);
            oracle.write(100 + usize::from(round), &[c ^ 0x5a]);
            if round % 2 == 0 {
                oracle.resize(SHORT);
                oracle.resize(LEN);
                assert_eq!(first.tail(), 0, "round {round}: an old mapped tail");
            }
            compare(&reader, &oracle, "dirty");
            match round % 4 {
                // The dirty page of the first mapping, whole.
                1 => punch(&peer, &mut oracle, MARK - MARK % BLOCK_SIZE, BLOCK_SIZE),
                // Parts of both dirty pages.
                3 => punch(&peer, &mut oracle, MARK - 5, BLOCK_SIZE + 10),
                _ => (),
            }
            compare(&reader, &oracle, "punched while dirty");
            if round == 2 {
                drop(writer.take());
                compare(&reader, &oracle, "writer closed");
            }
            // One msync covers the dirty pages of both mappings.
            first.sync().unwrap();
            peer.sync_all().unwrap();
            compare(&reader, &oracle, "msync and fsync");
            blocks(&reader, &oracle, "msync and fsync");
            if round % 3 == 0 {
                punch(&peer, &mut oracle, 4 * BLOCK_SIZE - 9, BLOCK_SIZE + 20);
                compare(&reader, &oracle, "punched while clean");
            }
            resizer.set_len(SHORT as u64).unwrap();
            oracle.resize(SHORT);
            compare(&reader, &oracle, "shrunk");
            resizer.set_len(LEN as u64).unwrap();
            oracle.resize(LEN);
            compare(&reader, &oracle, "grown again");
            assert_eq!(first.tail(), 0, "round {round}: the old tail is back");
            // The range that went is used again, across the same boundary.
            let d = byte();
            peer.write_all_at(&[d; 11], (TAIL - 5) as u64).unwrap();
            oracle.write(TAIL - 5, &[d; 11]);
            compare(&reader, &oracle, "used again");
            peer.sync_all().unwrap();
        }
        drop(pressure);
        first.sync().unwrap();
        peer.sync_all().unwrap();
        compare(&reader, &oracle, "final");
    }
    mounted.finish();
    clean(&image);

    let mounted = Mounted::start(&image, &root, &["--idle-checkpoint", "0"]);
    full(&root, &path, &mut oracle);
    // A full volume does not stop the server, so its end is in order.
    mounted.finish();
    clean(&image);
    let mounted = Mounted::start(&image, &root, &[]);
    let file = File::open(&path).unwrap();
    compare(&file, &oracle, "remounted when full");
    blocks(&file, &oracle, "remounted when full");
    drop(file);
    mounted.finish();
}

/// Holes below both mappings, a full volume, and then the stores. Only the first
/// reporter is certain. The kernel keeps the refused bytes in its cache, and tells each
/// open file once.
fn full(root: &Path, path: &Path, oracle: &mut Oracle) {
    let file = both(path);
    compare(&file, oracle, "remounted");
    blocks(&file, oracle, "remounted");
    let other = both(path);
    let boundary = MARK - MARK % BLOCK_SIZE;
    file.set_len(boundary as u64).unwrap();
    file.set_len(LEN as u64).unwrap();
    oracle.resize(boundary);
    oracle.resize(LEN);
    file.sync_all().unwrap();
    // Several files, so that no block is left for a longer map of one.
    for i in 0..3 {
        let length = fill(&root.join(format!("full{i}")), BLOCK_SIZE);
        println!("MAPPED full{i} has {length} bytes");
        File::open(root).unwrap().sync_all().unwrap();
    }
    let first = Mapping::map(&file).unwrap();
    let second = Mapping::map(&other).unwrap();
    first.store(false, b'N');
    second.store(true, b'S');
    assert_eq!(code(first.sync()), Some(Errno::ENOSPC));
    let later = [
        code(first.sync()),
        code(second.sync()),
        code(file.sync_all()),
        code(other.sync_all()),
    ];
    println!("MAPPED after ENOSPC: {later:?}");
    assert!(
        later
            .iter()
            .all(|code| matches!(code, None | Some(Errno::ENOSPC)))
    );
}

#[test]
#[ignore = "requires FUSE"]
fn mappings_and_changes_match_the_oracle() {
    for (seed, mode) in MODES.into_iter().enumerate() {
        schedule(mode, 0x4c49_4e32 + seed as u64);
    }
}

/// An end above four GiB, a mark across the boundary, and a truncate that leaves half of
/// it. The holes have no blocks.
#[test]
#[ignore = "requires FUSE"]
fn a_hole_across_four_gib_stays_a_hole() {
    let end = (6_u64 << 30) + 17;
    let mark = (1_u64 << 32) - 2;
    let (_dir, image, root) = place(PLAIN);
    let path = root.join("large");
    let mounted = Mounted::start(&image, &root, &[]);
    {
        let file = File::create_new(&path).unwrap();
        file.write_all_at(b"edge", mark).unwrap();
        file.write_all_at(b"x", end - 1).unwrap();
        file.sync_all().unwrap();
    }
    mounted.finish();
    let mounted = Mounted::start(&image, &root, &[]);
    {
        let file = both(&path);
        assert_eq!(file.metadata().unwrap().len(), end);
        // Three blocks of data and the map.
        assert_eq!(file.metadata().unwrap().blocks(), 4 * 8);
        let mut bytes = [0; 6];
        file.read_exact_at(&mut bytes, mark - 1).unwrap();
        assert_eq!(&bytes, b"\0edge\0");
        file.read_exact_at(&mut bytes, end - 6).unwrap();
        assert_eq!(&bytes, b"\0\0\0\0\0x");
        assert_eq!(lseek64(&file, mark as i64, SeekHole), Ok(end as i64));
        file.set_len(mark + 2).unwrap();
        file.set_len(end).unwrap();
        file.sync_all().unwrap();
        file.read_exact_at(&mut bytes, mark - 1).unwrap();
        assert_eq!(&bytes, b"\0ed\0\0\0");
        file.read_exact_at(&mut bytes, end - 6).unwrap();
        assert_eq!(bytes, [0; 6]);
        assert!(file.metadata().unwrap().blocks() <= 2 * 8);
    }
    mounted.finish();
    clean(&image);
}

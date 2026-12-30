// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Buffered and direct reads through a real mount in this process, with every
//! `FUSE_READ` that the kernel sent and the answer to it. A read of an application
//! says nothing about the size of the requests, so the tests look at these.

use super::{Format2, MountLimits, format, mount};
use astrafs_core::{BLOCK_SIZE, format2::mkfs::Integrity};
use nix::{
    fcntl::{PosixFadviseAdvice, posix_fadvise},
    libc::{EIO, O_DIRECT},
};
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{JoinHandle, scope, sleep, spawn},
    time::Duration,
};
use tempfile::tempdir;

#[allow(dead_code)]
#[path = "../../tests/format2_mount/raw.rs"]
pub(super) mod raw;
#[allow(dead_code)]
#[path = "../../tests/format2_mount/recorder.rs"]
mod recorder;
use recorder::{Fault, Recorder};
pub(super) mod space;
mod stopped;

const B: usize = BLOCK_SIZE;
const DIGESTS: Integrity = Integrity::Experimental { data_check: false };
const DATA_CHECK: Integrity = Integrity::Experimental { data_check: true };

/// Offset, length, and what the server answered: bytes or an error.
type Request = (u64, u32, Result<usize, i32>);

static REQUESTS: Mutex<Vec<Request>> = Mutex::new(Vec::new());
/// One mount at a time, because all of them note their requests in one place.
static ALONE: Mutex<()> = Mutex::new(());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// For the other tests of this crate that mount.
pub(super) fn one_mount_at_a_time() -> MutexGuard<'static, ()> {
    lock(&ALONE)
}

/// The server calls this right before it replies.
pub(super) fn note(offset: u64, size: u32, result: &Result<&[u8], i32>) {
    let answer = result.map(<[u8]>::len);
    lock(&REQUESTS).push((offset, size, answer));
}

fn requests() -> Vec<Request> {
    std::mem::take(&mut *lock(&REQUESTS))
}

/// The recorder asks for one. Here it only fails reads.
pub(super) struct Rng;
impl Rng {
    fn below(&mut self, _: usize) -> usize {
        0
    }
}

/// Bytes that are nowhere else on the image.
fn pattern(block: u64) -> Vec<u8> {
    let word = |i: u64| (block << 32 | i | 0xa5a5_0000_0000_0000).to_le_bytes();
    (0..B as u64 / 8).flat_map(word).collect()
}

fn find(image: &Path, block: u64) -> usize {
    let bytes = fs::read(image).unwrap();
    let mut all = bytes.chunks(B).enumerate();
    let place = all.find(|(_, b)| *b == pattern(block)).unwrap().0;
    assert!(all.all(|(_, b)| b != pattern(block)));
    place
}

fn code<T: std::fmt::Debug>(result: io::Result<T>) -> i32 {
    result.unwrap_err().raw_os_error().unwrap()
}

struct Session {
    dir: PathBuf,
    server: Option<JoinHandle<io::Result<()>>>,
}

impl Session {
    fn start(image: &Path, dir: &Path) -> Self {
        let device = || dir.metadata().unwrap().dev();
        let before = device();
        let (path, root) = (image.to_path_buf(), dir.to_path_buf());
        let server = spawn(move || mount(&path, &[(None, &root)], &MountLimits::default()));
        while device() == before {
            assert!(!server.is_finished(), "{:?}", server.join());
            sleep(Duration::from_millis(5));
        }
        requests();
        Self {
            dir: dir.into(),
            server: Some(server),
        }
    }

    /// `direct` goes around the page cache. The other one begins with an empty one.
    fn open(&self, direct: bool) -> File {
        let flags = if direct { O_DIRECT } else { 0 };
        let mut options = OpenOptions::new();
        let options = options.read(true).custom_flags(flags);
        options.open(self.dir.join("file")).unwrap()
    }

    fn stop(mut self) -> io::Result<()> {
        self.detach();
        self.server.take().unwrap().join().unwrap()
    }

    fn detach(&self) {
        for _ in 0..100 {
            let mut command = Command::new("fusermount3");
            if command
                .args(["-u", "-q"])
                .arg(&self.dir)
                .status()
                .unwrap()
                .success()
            {
                return;
            }
            sleep(Duration::from_millis(20));
        }
        panic!("the mount stays busy");
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.server.is_some() {
            self.detach();
        }
    }
}

/// Memory at a block boundary, as `O_DIRECT` can ask for.
fn aligned(space: &mut [u8], length: usize) -> &mut [u8] {
    let at = space.as_ptr().align_offset(B);
    &mut space[at..at + length]
}

/// Blocks of the file that hold data; the others are holes. `tail` more bytes
/// follow the last one.
fn volume(dir: &Path, integrity: Integrity, blocks: &[u64], tail: usize) -> (PathBuf, PathBuf) {
    let (image, root) = (dir.join("image"), dir.join("root"));
    fs::create_dir(&root).unwrap();
    let options = Format2 {
        journal: 512,
        integrity,
        ..Format2::default()
    };
    format(&image, 2_500, &options).unwrap();
    let session = Session::start(&image, &root);
    let file = File::create(root.join("file")).unwrap();
    for block in blocks {
        file.write_all_at(&pattern(*block), block * B as u64)
            .unwrap();
    }
    let end = blocks.last().unwrap() + 1;
    file.write_all_at(&pattern(end)[..tail], end * B as u64)
        .unwrap();
    drop(file);
    session.stop().unwrap();
    (image, root)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Harm {
    /// One wrong byte on the image.
    Byte,
    /// The device cannot read the block.
    Device,
}

/// The file has the blocks of `blocks` and ends `tail` bytes after the last.
/// Block `bad` is harmed. Then one cold read of the whole file, buffered and
/// direct, and each block alone.
fn harmed(integrity: Integrity, harm: Harm, blocks: &[u64], tail: usize, bad: u64) {
    let _alone = lock(&ALONE);
    let dir = tempdir().unwrap();
    let (image, root) = volume(dir.path(), integrity, blocks, tail);
    let place = find(&image, bad);
    if harm == Harm::Byte {
        let file = OpenOptions::new().write(true).open(&image).unwrap();
        file.write_all_at(&[0xff], (place * B + 77) as u64).unwrap();
    }
    let end = blocks.last().unwrap() + 1;
    let size = end as usize * B + tail;
    let expected = |block: u64| match blocks.contains(&block) {
        true => pattern(block),
        false if block == end => pattern(block)[..tail].to_vec(),
        false => vec![0; B],
    };
    let what = format!("{integrity:?} {harm:?} {blocks:?}+{tail} bad={bad}");
    for direct in [false, true] {
        // A device error stops the mount, so each part gets a new one.
        let recorder = (harm == Harm::Device).then(|| Recorder::start(&image));
        let source = recorder.as_ref().map_or(image.clone(), Recorder::image);
        let session = Session::start(&source, &root);
        if let Some(recorder) = &recorder {
            recorder.arm(Fault::Read { block: place });
        }
        let file = session.open(direct);
        // More than the file has, so that the end of the file is inside.
        let mut space = vec![0xee; size + 3 * B];
        let out = aligned(&mut space, size.next_multiple_of(B) + B);
        let result = file.read_at(out, 0);
        let sent = requests();
        println!("READ,{what},direct={direct},{result:?},{sent:?}");
        // The proof that one request went over the bad block and its neighbors.
        let (from, to) = (bad * B as u64, (bad + 1) * B as u64);
        let across = sent.iter().find(|(offset, length, _)| {
            *length as usize >= 2 * B && *offset <= from && offset + u64::from(*length) >= to
        });
        let across = across.unwrap_or_else(|| panic!("{what}: no such request"));
        assert_eq!(across.0, 0, "{what}");
        assert_eq!(across.2, Err(EIO), "{what}");
        // No answer ends before the end of the file without an error.
        for (offset, length, answer) in &sent {
            if let Ok(bytes) = answer {
                let left = size as u64 - offset;
                assert_eq!(*bytes as u64, left.min((*length).into()), "{what}");
            }
        }
        let alone = |block: u64| {
            let mut space = vec![0xee; 2 * B];
            let out = aligned(&mut space, B);
            let bytes = file.read_at(out, block * B as u64)?;
            Ok::<_, io::Error>(out[..bytes].to_vec())
        };
        match (harm, direct) {
            (_, true) => assert_eq!(code(result), EIO, "{what}"),
            // The kernel repeats page by page. What comes before is sound, and
            // an application sees it as a prefix.
            (Harm::Byte, false) if bad > 0 => {
                let bytes = result.unwrap();
                assert_eq!(bytes, bad as usize * B, "{what}");
                for (block, page) in out[..bytes].chunks(B).enumerate() {
                    assert_eq!(page, expected(block as u64), "{what} {block}");
                }
            }
            _ => assert_eq!(code(result), EIO, "{what}"),
        }
        let all = 0..=end - u64::from(tail == 0);
        for block in all {
            let result = alone(block);
            if block == bad || harm == Harm::Device {
                // The whole image counts as failed after an error of the device.
                assert_eq!(code(result), EIO, "{what} {block}");
            } else {
                assert_eq!(result.unwrap(), expected(block), "{what} {block}");
            }
        }
        if harm == Harm::Byte {
            assert_eq!(file.metadata().unwrap().len(), size as u64, "{what}");
        }
        drop(file);
        if harm == Harm::Byte {
            // The group did not stop. A whole block needs none of the old bytes.
            let file = OpenOptions::new().write(true).open(root.join("file"));
            let file = file.unwrap();
            fs::write(root.join("other"), "x").unwrap();
            if direct {
                file.write_all_at(&pattern(bad), from).unwrap();
                assert_eq!(fs::read(root.join("file")).unwrap().len(), size);
                assert_eq!(alone_again(&session, bad), pattern(bad), "{what}");
            }
            drop(file);
        }
        let ended = session.stop();
        assert_eq!(ended.is_ok(), harm == Harm::Byte, "{what} {ended:?}");
    }
}

fn alone_again(session: &Session, block: u64) -> Vec<u8> {
    let mut out = vec![0; B];
    let file = session.open(false);
    file.read_exact_at(&mut out, block * B as u64).unwrap();
    out
}

#[test]
#[ignore = "requires FUSE"]
fn a_damaged_block_fails_the_whole_request() {
    for integrity in [DIGESTS, DATA_CHECK] {
        for bad in 0..3 {
            harmed(integrity, Harm::Byte, &[0, 1, 2], 0, bad);
        }
        // Behind a hole, and before the end of the file inside the request.
        harmed(integrity, Harm::Byte, &[2, 3], 0, 2);
        harmed(integrity, Harm::Byte, &[0, 1, 2], 100, 1);
    }
}

#[test]
#[ignore = "requires FUSE"]
fn an_unreadable_block_fails_the_whole_request() {
    for integrity in [Integrity::Off, DIGESTS, DATA_CHECK] {
        for bad in 0..3 {
            harmed(integrity, Harm::Device, &[0, 1, 2], 0, bad);
        }
        harmed(integrity, Harm::Device, &[2, 3], 0, 2);
    }
}

/// Sound files: one request for all of it, a short answer only at the end, and
/// the largest request that the kernel sends.
#[test]
#[ignore = "requires FUSE"]
fn sound_reads_end_only_at_the_end() {
    let _alone = lock(&ALONE);
    const MOST: usize = super::memory::MAX_WRITE as usize;
    for integrity in [Integrity::Off, DIGESTS, DATA_CHECK] {
        let dir = tempdir().unwrap();
        let blocks: Vec<_> = (0..100).filter(|b| *b != 7).collect();
        let (image, root) = volume(dir.path(), integrity, &blocks, 1_000);
        let size = 100 * B + 1_000;
        let mut whole: Vec<_> = (0..=100).flat_map(pattern).collect();
        whole.truncate(size);
        whole[7 * B..8 * B].fill(0);
        let session = Session::start(&image, &root);
        for (direct, from) in [(true, 0), (true, 64 * B), (true, 96 * B), (false, 0)] {
            let file = session.open(direct);
            if !direct {
                // One readahead of the largest size.
                posix_fadvise(&file, 0, 0, PosixFadviseAdvice::POSIX_FADV_DONTNEED).unwrap();
                posix_fadvise(&file, 0, 0, PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL).unwrap();
            }
            requests();
            let mut space = vec![0xee; size + 80 * B];
            let out = aligned(&mut space, size.next_multiple_of(B) + 64 * B);
            let got = file.read_at(out, from as u64).unwrap();
            assert!(out[..got] == whole[from..from + got]);
            assert_eq!(got, size - from);
            let sent = requests();
            println!("SOUND,{integrity:?},direct={direct},from={from},{sent:?}");
            for (offset, length, answer) in &sent {
                assert!(*length as usize <= MOST, "{sent:?}");
                let left = (size as u64).saturating_sub(*offset);
                assert_eq!(*answer, Ok(left.min((*length).into()) as usize));
            }
            if from == 0 {
                assert!(sent.iter().any(|r| r.1 as usize == MOST), "{sent:?}");
            }
            // Entirely behind the end.
            let out = aligned(&mut space, B);
            assert_eq!(
                file.read_at(out, (size + B) as u64 / B as u64 * B as u64)
                    .unwrap(),
                0
            );
        }
        session.stop().unwrap();
    }
}

/// One read of an application is several requests. The server answers each of them
/// whole or with an error, and the kernel puts the answers together: the requests
/// before the damaged one count, so the application gets a prefix without an error.
/// Only the next read tells the error.
#[test]
#[ignore = "requires FUSE"]
fn a_direct_read_of_several_requests_ends_before_the_damaged_one() {
    let _alone = lock(&ALONE);
    const BLOCKS: u64 = 100;
    const MOST: u64 = super::memory::MAX_WRITE as u64 / B as u64;
    for integrity in [DIGESTS, DATA_CHECK] {
        // At the start, inside and at the end of the third request.
        for bad in [2 * MOST, 70, 3 * MOST - 1] {
            let dir = tempdir().unwrap();
            let blocks: Vec<_> = (0..BLOCKS).collect();
            let (image, root) = volume(dir.path(), integrity, &blocks, 0);
            let place = find(&image, bad);
            let file = OpenOptions::new().write(true).open(&image).unwrap();
            file.write_all_at(&[0xff], (place * B + 77) as u64).unwrap();
            drop(file);
            let session = Session::start(&image, &root);
            let file = session.open(true);
            // Blocks `from` to `to` in one call, and the requests that it became.
            let read = |from: u64, to: u64| {
                requests();
                let length = (to - from) as usize * B;
                let mut space = vec![0xee; length + B];
                let out = aligned(&mut space, length);
                let result = file.read_at(out, from * B as u64);
                if let Ok(bytes) = result {
                    let whole: Vec<_> = (from..to).flat_map(pattern).collect();
                    assert!(out[..bytes] == whole[..bytes]);
                    assert!(out[bytes..].iter().all(|b| *b == 0xee));
                }
                let result = result.map(|bytes| bytes / B);
                let result = result.map_err(|e| e.raw_os_error().unwrap());
                let sent: Vec<_> = requests()
                    .into_iter()
                    .map(|(at, length, answer)| {
                        let blocks = (at / B as u64, u64::from(length) / B as u64);
                        (blocks.0, blocks.1, answer.map(|n| n / B))
                    })
                    .collect();
                println!("SPLIT,{integrity:?},bad={bad},read {from}..{to},{result:?},{sent:?}");
                (result, sent)
            };
            let first = 2 * MOST;
            let (result, sent) = read(0, BLOCKS);
            // The kernel ends the direct part at the failed request. Then it goes on
            // through the page cache, page by page behind a failed readahead, and so
            // finds the healthy blocks of that request.
            assert_eq!(result, Ok(bad as usize));
            let full = Ok(MOST as usize);
            let expected = [(0, MOST, full), (MOST, MOST, full), (first, MOST, Err(EIO))];
            assert_eq!(sent[..3], expected);
            for (at, blocks, answer) in &sent[3..] {
                assert!(*at >= first, "{sent:?}");
                let across = (*at..at + blocks).contains(&bad);
                let whole = (BLOCKS - at).min(*blocks) as usize;
                assert_eq!(*answer, if across { Err(EIO) } else { Ok(whole) });
            }
            // Going on there, or at the damaged block itself, gives the error.
            assert_eq!(read(first, BLOCKS).0, Err(EIO));
            assert_eq!(read(bad, BLOCKS).0, Err(EIO));
            let one = read(bad, bad + 1);
            assert_eq!(one.0, Err(EIO));
            assert!(one.1.contains(&(bad, 1, Err(EIO))), "{one:?}");
            // Everything beside it is there for calls that leave it out.
            if bad > first {
                assert_eq!(read(first, bad).0, Ok((bad - first) as usize));
            }
            let rest = (BLOCKS - bad - 1) as usize;
            assert_eq!(read(bad + 1, BLOCKS).0, Ok(rest));
            drop(file);
            session.stop().unwrap();
        }
    }
}

/// Tells the loop beside a test to end, also if the test fails.
struct Stop<'a>(&'a AtomicBool);
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// The kernel takes a short answer for the end of the file and fills the rest of its
/// pages with zeros. It also cuts the size that it knows, so the next read asks again,
/// but not if other attributes have arrived meanwhile. Then the zeros stay. So this
/// reads beside a loop of `stat`.
#[test]
#[ignore = "requires FUSE"]
fn a_damaged_block_never_reads_as_zeros() {
    let _alone = lock(&ALONE);
    const BLOCKS: usize = 32;
    const BAD: usize = 30;
    let dir = tempdir().unwrap();
    let blocks: Vec<_> = (0..BLOCKS as u64).collect();
    let (image, root) = volume(dir.path(), DIGESTS, &blocks, 0);
    let place = find(&image, BAD as u64);
    let file = OpenOptions::new().write(true).open(&image).unwrap();
    file.write_all_at(&[0xff], (place * B + 77) as u64).unwrap();
    drop(file);
    let session = Session::start(&image, &root);
    let healthy: Vec<_> = (0..BAD as u64).flat_map(pattern).collect();
    let done = AtomicBool::new(false);
    let (mut rounds, mut across) = (0, 0);
    scope(|scope| {
        let stop = Stop(&done);
        let refresh = scope.spawn(|| {
            let mut calls = 0u64;
            while !done.load(Ordering::Relaxed) {
                fs::metadata(root.join("file")).unwrap();
                calls += 1;
            }
            calls
        });
        for round in 0..500 {
            let file = session.open(false);
            posix_fadvise(&file, 0, 0, PosixFadviseAdvice::POSIX_FADV_DONTNEED).unwrap();
            requests();
            let mut out = vec![0xee; BLOCKS * B];
            let mut at = 0;
            let end = loop {
                match file.read_at(&mut out[at..], at as u64) {
                    Ok(0) => break Ok(at),
                    Ok(more) => at += more,
                    Err(error) => break Err(error.raw_os_error()),
                }
            };
            let bad = (BAD * B) as u64;
            let over = |r: &&Request| r.0 < bad && r.0 + u64::from(r.1) > bad;
            across += requests().iter().filter(over).count();
            // All of the healthy bytes, then this error and not the end of the file,
            // and nothing of the damaged block or behind it.
            assert_eq!((at, end), (BAD * B, Err(Some(EIO))), "round {round}");
            assert!(out[..at] == healthy, "round {round}");
            assert!(out[at..].iter().all(|b| *b == 0xee), "round {round}");
            rounds += 1;
        }
        drop(stop);
        let calls = refresh.join().unwrap();
        println!("PREFIX,rounds={rounds},requests over the block={across},stat calls={calls}");
        assert!(calls > 0);
    });
    session.stop().unwrap();
    assert_eq!(rounds, 500);
    assert!(across > 0);
}

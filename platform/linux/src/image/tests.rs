// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use super::*;
use crate::Workspace;
use astrafs_core::{
    InodeId,
    fs::{Access, FileError},
    journal::{JournalError, JournalState, Phase},
};
use std::{collections::VecDeque, sync::Mutex};
use tempfile::tempdir;

const ROOT: InodeId = InodeId::ROOT;

std::thread_local! {
    /// The transfers and syncs that this thread asks for, failed ones included, while a
    /// test wants to know.
    static CALLS: std::cell::RefCell<Option<Vec<(Call, u64)>>> =
        const { std::cell::RefCell::new(None) };
    /// The call that fails once, counted from now.
    static FAIL: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Note every call of this thread from now on.
pub(crate) fn watch() {
    CALLS.set(Some(Vec::new()));
}

/// The calls since [`watch`], each with its block.
pub(crate) fn calls() -> Vec<(Call, u64)> {
    CALLS.take().unwrap_or_default()
}

/// Fail the call after `skip` others of this thread, once, before it does anything.
pub(crate) fn fail_after(skip: usize) {
    FAIL.set(Some(skip));
}

/// Whether that call has not come. It cannot come any more.
pub(crate) fn has_not_failed() -> bool {
    FAIL.take().is_some()
}

pub(super) fn note(call: Call, offset: u64) -> Result<()> {
    CALLS.with_borrow_mut(|calls| {
        if let Some(calls) = calls {
            calls.push((call, offset / BLOCK_SIZE as u64));
        }
    });
    match FAIL.get() {
        Some(0) => {
            FAIL.set(None);
            Err(io::Error::from_raw_os_error(libc::EIO))
        }
        more => {
            FAIL.set(more.map(|n| n - 1));
            Ok(())
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Call {
    Read,
    Write,
    EnterSync,
    Sync,
}

type Response = std::result::Result<usize, i32>;

enum Step {
    Transfer(Response),
    Script(Box<dyn FnOnce() -> Response + Send>),
    Between(Box<dyn FnOnce() + Send>),
}

// Script one call type at a time for a single descriptor. Positive short
// transfers go through the actual file. Sync errors follow the real sync.
#[derive(Default)]
pub(super) struct Faults(Mutex<VecDeque<(Call, Step)>>);

impl Faults {
    pub(super) fn on(&self, call: Call, action: impl FnOnce() -> Response + Send + 'static) {
        self.0
            .lock()
            .unwrap()
            .push_back((call, Step::Script(Box::new(action))));
    }

    pub(super) fn queue(&self, call: Call, script: &[Response]) {
        self.0
            .lock()
            .unwrap()
            .extend(script.iter().map(|r| (call, Step::Transfer(*r))));
    }

    pub(super) fn limit(&self, call: Call, len: usize) -> Result<usize> {
        let mut steps = self.0.lock().unwrap();
        if steps.front().is_some_and(|(which, _)| *which == call) {
            // A scripted transfer may wait for another concurrent read.
            // Never hold the script lock across the callback.
            let step = steps.pop_front().unwrap().1;
            drop(steps);
            let result = match step {
                Step::Transfer(result) => result,
                Step::Script(run) => run(),
                Step::Between(change) => {
                    change();
                    Ok(len)
                }
            };
            return result
                .map(|n| len.min(n))
                .map_err(io::Error::from_raw_os_error);
        }
        Ok(len)
    }
}

#[test]
fn short_and_interrupted_transfers_finish_at_the_right_offsets() {
    let dir = tempdir().unwrap();
    let mut image = Image::create(dir.path().join("image"), 4).unwrap();
    let data: Block = std::array::from_fn(|i| (i % 251) as u8);
    let partial = [Err(libc::EINTR), Ok(7), Ok(509), Err(libc::EINTR), Ok(3)];
    image.backing.faults.queue(Call::Write, &partial);
    image
        .backing
        .faults
        .queue(Call::Sync, &[Err(libc::EINTR), Ok(0)]);
    image.backing.faults.queue(Call::Read, &partial);
    image.write(2, &data).unwrap();
    image.flush().unwrap();
    let mut out = [0; BLOCK_SIZE];
    image.read(2, &mut out).unwrap();
    assert_eq!(out, data);
    assert!(image.backing.faults.0.lock().unwrap().is_empty());
    for block in [1, 3] {
        image.read(block, &mut out).unwrap();
        assert_eq!(out, [0; BLOCK_SIZE]);
    }
}

#[test]
fn visible_external_changes_between_short_transfers_poison_the_session() {
    let dir = tempdir().unwrap();
    for call in [Call::Read, Call::Write] {
        let path = dir
            .path()
            .join(if call == Call::Read { "read" } else { "write" });
        let mut image = Image::create(&path, 4).unwrap();
        let external = OpenOptions::new().write(true).open(&path).unwrap();
        // Run the second descriptor after 128 bytes have transferred, before
        // the exact-transfer loop issues its next positional I/O.
        image.backing.faults.queue(call, &[Ok(128)]);
        image.backing.faults.0.lock().unwrap().push_back((
            call,
            Step::Between(Box::new(move || {
                if call == Call::Read {
                    external.write_all_at(&[7; BLOCK_SIZE], 2 * B).unwrap();
                    external.set_modified(std::time::UNIX_EPOCH).unwrap();
                } else {
                    external.set_len(5 * B).unwrap();
                }
            })),
        ));
        if call == Call::Read {
            let mut buf = [0; BLOCK_SIZE];
            assert_eq!(
                image.read(2, &mut buf).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
            // A discarded read really did span two versions.
            assert_eq!(buf[..128], [0; 128]);
            assert!(buf[128..].iter().all(|&b| b == 7));
        } else {
            assert_eq!(
                image.write(2, &[9; BLOCK_SIZE]).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
            image.backing.file.set_len(4 * B).unwrap();
        }
        assert!(image.capacity().is_err());
        assert!(image.flush().is_err());
        assert!(image.write(1, &[3; BLOCK_SIZE]).is_err());
        let data = std::fs::read(&path).unwrap();
        assert!(data[BLOCK_SIZE..2 * BLOCK_SIZE].iter().all(|&b| b == 0));
    }
}

#[test]
fn no_progress_is_an_error_and_partial_write_requires_reopen() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    let mut image = Image::create(&path, 4).unwrap();
    let mut buf = [0; BLOCK_SIZE];
    image.backing.faults.queue(Call::Read, &[Ok(18), Ok(0)]);
    assert_eq!(
        image.read(0, &mut buf).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
    assert!(image.capacity().is_err());
    drop(image);
    let mut image = Image::open(&path).unwrap();
    image.backing.faults.queue(Call::Write, &[Ok(77), Ok(0)]);
    assert_eq!(
        image.write(2, &[9; BLOCK_SIZE]).unwrap_err().kind(),
        ErrorKind::WriteZero
    );
    assert!(image.flush().is_err());
    assert!(image.write(1, &buf).is_err());
    drop(image);
    ReadOnlyImage::open(path)
        .unwrap()
        .read(2, &mut buf)
        .unwrap();
    assert_eq!(buf[..77], [9; 77]);
    assert!(buf[77..].iter().all(|&b| b == 0));
}

#[test]
fn failed_partial_log_write_does_not_publish_a_name() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("image");
    crate::format(&path, 80, [1; 16]).unwrap();
    let mut image = Image::open(&path).unwrap();
    image
        .backing
        .faults
        .queue(Call::Write, &[Ok(511), Err(libc::EIO)]);
    let mut work = Workspace::default();
    let mut fs = work.reopen(&mut image).unwrap();
    assert!(matches!(fs.create(ROOT, b"x", Access::Write),
        Err(FileError::Journal(JournalError::Io { phase: Phase::Log, source }))
        if source.raw_os_error() == Some(libc::EIO)));
    assert!(fs.sync().is_err());
    drop(image);
    let report = crate::inspect(&path).unwrap();
    assert_eq!(report.state, JournalState::Clean { sequence: 1 });
    assert_eq!(report.inodes, 1);
}

#[test]
fn sync_error_after_each_barrier_of_cross_parent_replacement() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("image");
    let mut work = Workspace::default();
    crate::format(&path, 80, [1; 16]).unwrap();
    let mut image = Image::open(&path).unwrap();
    let mut fs = work.reopen(&mut image).unwrap();
    let dir = fs.mkdir(ROOT, b"sub").unwrap();
    let src = fs.create(ROOT, b"a", Access::Write).unwrap();
    let dst = fs.create(dir, b"b", Access::Write).unwrap();
    fs.write(src, b"source").unwrap();
    fs.write(dst, b"target").unwrap();
    let before = fs.free_blocks().unwrap();
    drop(image);

    for (i, phase) in [
        Phase::Fence,
        Phase::Log,
        Phase::Publish,
        Phase::Install,
        Phase::Checkpoint,
    ]
    .into_iter()
    .enumerate()
    {
        let copy = tmp.path().join(format!("case-{i}"));
        std::fs::copy(&path, &copy).unwrap();
        let mut image = Image::open(&copy).unwrap();
        image.backing.faults.queue(Call::Sync, &vec![Ok(0); i]);
        image.backing.faults.queue(Call::Sync, &[Err(libc::EIO)]);
        let mut fs = work.reopen(&mut image).unwrap();
        let old = fs.open(dir, b"b", Access::Read).unwrap();
        assert!(matches!(fs.rename(ROOT, b"a", dir, b"b"),
            Err(FileError::Journal(JournalError::Io {phase: p, source}))
            if p == phase && source.raw_os_error() == Some(libc::EIO)));
        assert_eq!(fs.state(), JournalState::ReopenRequired { phase });
        assert!(fs.read(old, &mut [0]).is_err());
        assert!(fs.sync().is_err());
        assert!(image.capacity().is_err());
        drop(image);
        let report = crate::inspect(&copy).unwrap();
        assert_eq!(
            matches!(report.state, JournalState::Committed { .. }),
            matches!(phase, Phase::Publish | Phase::Install)
        );
        let committed = matches!(phase, Phase::Publish | Phase::Install | Phase::Checkpoint);
        let mut image = Image::open(&copy).unwrap();
        let mut fs = work.reopen(&mut image).unwrap();
        assert_eq!(fs.lookup(ROOT, b"a").is_err(), committed);
        assert_eq!(fs.free_blocks().unwrap(), before + u64::from(committed));
        let f = fs.open(dir, b"b", Access::Read).unwrap();
        let mut buf = [0; 6];
        assert_eq!(fs.read(f, &mut buf).unwrap(), 6);
        assert_eq!(&buf, if committed { b"source" } else { b"target" });
    }
}

#[test]
fn an_overlapping_short_read_cannot_clear_another_readers_failure() {
    use std::{sync::mpsc, thread, time::Duration};
    let tmp = tempdir().unwrap();
    let mut image = Image::create(tmp.path().join("concurrent"), 4).unwrap();
    let (paused, ready) = mpsc::channel();
    let (proceed, wait) = mpsc::channel();
    let timeout = Duration::from_secs(5);
    image.backing.faults.queue(Call::Read, &[Ok(128)]);
    image.backing.faults.0.lock().unwrap().push_back((
        Call::Read,
        Step::Between(Box::new(move || {
            paused.send(()).unwrap();
            wait.recv_timeout(timeout).unwrap();
        })),
    ));
    image.backing.faults.queue(Call::Read, &[Err(libc::EIO)]);
    thread::scope(|scope| {
        let first = scope.spawn(|| image.read_shared(2, &mut [0; BLOCK_SIZE]));
        ready.recv_timeout(timeout).unwrap();
        let error = image.read_shared(3, &mut [0; BLOCK_SIZE]).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        proceed.send(()).unwrap();
        assert_eq!(
            first.join().unwrap().unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    });
    assert!(image.read_shared(2, &mut [0; BLOCK_SIZE]).is_err());
    assert!(image.write(3, &[9; BLOCK_SIZE]).is_err());
    assert!(image.flush().is_err());
}

/// How long a schedule may wait. Only messages decide its order.
const WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Stop the next call of this kind until the sender speaks. The other end learns that it
/// has come.
fn pause(
    image: &Image,
    at: Call,
    then: Response,
) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (entered, ready) = std::sync::mpsc::channel();
    let (release, go) = std::sync::mpsc::channel();
    image.backing.faults.on(at, move || {
        entered.send(()).unwrap();
        go.recv_timeout(WAIT).expect("nobody goes on");
        then
    });
    (ready, release)
}

fn new(dir: &tempfile::TempDir) -> Image {
    Image::create(dir.path().join("shared"), 4).unwrap()
}

#[test]
fn a_sibling_writes_and_flushes_while_a_transfer_stands() {
    let dir = tempdir().unwrap();
    let mut first = new(&dir);
    let mut second = first.share();
    first.backing.faults.queue(Call::Write, &[Ok(128)]);
    let (ready, release) = pause(&first, Call::Write, Ok(BLOCK_SIZE));
    std::thread::scope(|scope| {
        let stands = scope.spawn(|| first.write(2, &[1; BLOCK_SIZE]));
        ready.recv_timeout(WAIT).unwrap();
        second.write(3, &[7; BLOCK_SIZE]).unwrap();
        second.flush().unwrap();
        assert!(!stands.is_finished());
        release.send(()).unwrap();
        stands.join().unwrap().unwrap();
    });
    first.flush().unwrap();
    let bytes = std::fs::read(dir.path().join("shared")).unwrap();
    assert!(bytes[2 * BLOCK_SIZE..3 * BLOCK_SIZE] == [1; BLOCK_SIZE]);
    assert!(bytes[3 * BLOCK_SIZE..] == [7; BLOCK_SIZE]);
}

/// The error of one flush comes late. A second flush that waits for its turn must not reach
/// the file, since Linux could then report success.
#[test]
fn a_late_flush_error_stops_the_next_flush_before_its_call() {
    let dir = tempdir().unwrap();
    let mut first = new(&dir);
    let mut second = first.share();
    let backing = Arc::clone(&first.backing);
    first.write(2, &[1; BLOCK_SIZE]).unwrap();
    let (ready, release) = pause(&first, Call::Sync, Err(libc::EIO));
    std::thread::scope(|scope| {
        let fails = scope.spawn(|| first.flush());
        ready.recv_timeout(WAIT).unwrap();
        let (queued, waiting) = std::sync::mpsc::channel();
        backing.faults.on(Call::EnterSync, move || {
            queued.send(()).unwrap();
            Ok(0)
        });
        backing
            .faults
            .on(Call::Sync, || panic!("a flush after the failure"));
        let waits = scope.spawn(|| second.flush());
        waiting.recv_timeout(WAIT).unwrap();
        assert!(backing.barrier.try_lock().is_err());
        release.send(()).unwrap();
        let error = fails.join().unwrap().unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        assert!(waits.join().unwrap().is_err());
    });
    for image in [&mut first, &mut second] {
        assert!(image.requires_reopen());
        assert!(image.write(2, &[2; BLOCK_SIZE]).is_err());
        assert!(image.read(2, &mut [0; BLOCK_SIZE]).is_err());
    }
}

#[test]
fn a_late_transfer_cannot_clear_the_failure_of_a_sibling() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("shared");
    let mut first = new(&dir);
    let mut second = first.share();
    first.backing.faults.queue(Call::Write, &[Ok(128)]);
    let (ready, release) = pause(&first, Call::Write, Ok(BLOCK_SIZE));
    std::thread::scope(|scope| {
        let stands = scope.spawn(|| first.write(2, &[1; BLOCK_SIZE]));
        ready.recv_timeout(WAIT).unwrap();
        second.backing.faults.queue(Call::Sync, &[Err(libc::EIO)]);
        assert!(second.flush().is_err());
        let stopped = std::fs::read(&path).unwrap();
        release.send(()).unwrap();
        assert!(stands.join().unwrap().is_err());
        // The rest of the block is not written after the failure.
        assert!(std::fs::read(&path).unwrap() == stopped);
    });
    assert!(first.flush().is_err() && second.write(3, &[1; BLOCK_SIZE]).is_err());
}

#[test]
fn a_change_from_outside_stops_every_sibling() {
    let dir = tempdir().unwrap();
    let mut first = new(&dir);
    let mut second = first.share();
    second.write(3, &[7; BLOCK_SIZE]).unwrap();
    second.flush().unwrap();
    let other = OpenOptions::new()
        .write(true)
        .open(dir.path().join("shared"))
        .unwrap();
    other.set_modified(std::time::UNIX_EPOCH).unwrap();
    assert_eq!(first.flush().unwrap_err().kind(), ErrorKind::InvalidData);
    assert!(second.requires_reopen());
    assert!(second.read(3, &mut [0; BLOCK_SIZE]).is_err());
    assert!(second.flush().is_err());
}

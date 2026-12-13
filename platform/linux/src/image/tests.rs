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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Call {
    Read,
    Write,
    Sync,
}

type Response = std::result::Result<usize, i32>;

// Script one call type at a time for a single descriptor. Positive short
// transfers go through the actual file. Sync errors follow the real sync.
#[derive(Default)]
pub(super) struct Faults(Mutex<VecDeque<(Call, Response)>>);

impl Faults {
    fn queue(&self, call: Call, script: &[Response]) {
        self.0
            .lock()
            .unwrap()
            .extend(script.iter().map(|r| (call, *r)));
    }

    pub(super) fn limit(&self, call: Call, len: usize) -> Result<usize> {
        let mut steps = self.0.lock().unwrap();
        if steps.front().is_some_and(|(which, _)| *which == call) {
            return steps
                .pop_front()
                .unwrap()
                .1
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

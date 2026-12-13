// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Contend on one real image with only two allocatable blocks. The platform
//! chooses admission. A shared borrow covers the entire lookup and copy.
use astrafs_core::{
    BLOCK_SIZE as B, InodeId, MetadataError,
    fs::{Access, FileError},
    journal::JournalState,
};
use astrafs_linux::{Image, Workspace, format_incremental, inspect};
use std::{
    sync::{RwLock, mpsc},
    thread,
    time::Duration,
};
use tempfile::tempdir;

const ROOT: InodeId = InodeId::ROOT;
const ROUNDS: u8 = 32;
const READERS: usize = 4;
const WAIT: Duration = Duration::from_secs(10);

#[test]
fn readers_never_mix_names_or_reused_blocks_under_two_competing_writers() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("two-blocks");
    format_incremental(&path, 49, [0x45; 16]).unwrap();
    {
        let mut image = Image::open(&path).unwrap();
        let mut work = Workspace::default();
        let mut fs = work.reopen(&mut image).unwrap();
        let left = fs.mkdir(ROOT, b"left").unwrap();
        let right = fs.mkdir(ROOT, b"right").unwrap();
        let moving = fs.create(left, b"x", Access::ReadWrite).unwrap();
        let owner = fs.stat(moving).unwrap().id;
        let other = fs.create(ROOT, b"scratch", Access::ReadWrite).unwrap();
        fs.write_at(moving, 0, &[1; 2 * B]).unwrap();
        assert_eq!(fs.free_blocks().unwrap(), 0);
        let session = RwLock::new(fs);
        thread::scope(|scope| {
            let (done, completed) = mpsc::channel();
            let mut starts = Vec::new();
            let session = &session;
            for index in 0..READERS + 2 {
                let (start, ticks) = mpsc::channel();
                starts.push(start);
                let done = done.clone();
                scope.spawn(move || {
                    let mut scratch = [0; B];
                    let mut out = [0; 2 * B];
                    for round in 0..ROUNDS {
                        ticks.recv_timeout(WAIT).unwrap();
                        if index == READERS {
                            let (from, to) = if round % 2 == 0 {
                                (left, right)
                            } else {
                                (right, left)
                            };
                            session
                                .write()
                                .unwrap()
                                .rename(from, b"x", to, b"x")
                                .unwrap();
                        } else if index == READERS + 1 {
                            // Separate publication points. Force reuse by
                            // another inode and then by the original one.
                            session.write().unwrap().truncate(moving, 0).unwrap();
                            session
                                .write()
                                .unwrap()
                                .write_at(other, 0, &[0xfa; 2 * B])
                                .unwrap();
                            session.write().unwrap().truncate(other, 0).unwrap();
                            for tag in [round + 2, round + 66] {
                                session
                                    .write()
                                    .unwrap()
                                    .write_at(moving, 0, &[tag; 2 * B])
                                    .unwrap();
                            }
                        } else {
                            for _ in 0..8 {
                                let view = session.read().unwrap();
                                let a = view.lookup(left, b"x");
                                let b = view.lookup(right, b"x");
                                let id = match (a, b) {
                                    (
                                        Ok(id),
                                        Err(FileError::Metadata(MetadataError::EntryNotFound)),
                                    )
                                    | (
                                        Err(FileError::Metadata(MetadataError::EntryNotFound)),
                                        Ok(id),
                                    ) => id,
                                    pair => panic!("inconsistent lookup {pair:?}"),
                                };
                                assert_eq!(id, owner);
                                let inode = view.inode(id).unwrap();
                                let temp = view.stat(other).unwrap();
                                assert_eq!(
                                    view.free_blocks().unwrap()
                                        + inode.allocated_blocks
                                        + temp.allocated_blocks,
                                    2
                                );
                                out.fill(0xff);
                                let n = view
                                    .read_at_shared(moving, 0, &mut out, &mut scratch)
                                    .unwrap();
                                assert_eq!(n as u64, inode.size_bytes);
                                if n == 0 {
                                    assert!(out.iter().all(|&v| v == 0xff));
                                } else {
                                    assert_eq!(n, 2 * B);
                                    let tag = out[0];
                                    assert!(
                                        [
                                            if round == 0 { 1 } else { round + 65 },
                                            round + 2,
                                            round + 66
                                        ]
                                        .contains(&tag)
                                    );
                                    assert!(out.iter().all(|&byte| byte == tag));
                                }
                            }
                        }
                        done.send(index).unwrap();
                    }
                });
            }
            drop(done);
            // Require progress by every participant in every round.
            for _ in 0..ROUNDS {
                for start in &starts {
                    start.send(()).unwrap();
                }
                let mut seen = [false; READERS + 2];
                for _ in 0..seen.len() {
                    let who = completed
                        .recv_timeout(WAIT)
                        .expect("reader or writer stalled");
                    assert!(!seen[who]);
                    seen[who] = true;
                }
            }
        });
        let mut fs = session.into_inner().unwrap();
        assert_eq!(fs.position(moving).unwrap(), 0);
        fs.fsync(moving).unwrap();
    }
    let report = inspect(&path).unwrap();
    assert_eq!(
        report.state,
        JournalState::Clean {
            sequence: 6 + 6 * u64::from(ROUNDS)
        }
    );
    assert_eq!(report.free_blocks, 0);
    let mut image = Image::open(&path).unwrap();
    let mut work = Workspace::default();
    let mut fs = work.reopen(&mut image).unwrap();
    let left = fs.lookup(ROOT, b"left").unwrap();
    let file = fs.open(left, b"x", Access::Read).unwrap();
    let mut out = [0; 2 * B];
    assert_eq!(
        fs.read_at_shared(file, 0, &mut out, &mut [0; B]).unwrap(),
        2 * B
    );
    assert_eq!(out, [ROUNDS + 65; 2 * B]);
}

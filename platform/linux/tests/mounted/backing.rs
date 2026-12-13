// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A separate FUSE filesystem provides one fixed-size image. Its page
//! cache belongs to Linux. Only the test controls which bytes survive a
//! failed sync. The AstraFS daemon sees an ordinary locked regular file.
use super::*;
use astrafs_core::{BLOCK_SIZE, BlockDevice, InodeId, fs::Access};
use astrafs_linux::{Image, Workspace};
use fuser::{
    FileAttr, FileType, Filesystem, KernelConfig, MountOption, ReplyAttr, ReplyData, ReplyEmpty,
    ReplyEntry, ReplyWrite, Request, TimeOrNow, consts,
};
use nix::{
    libc,
    unistd::{getegid, geteuid},
};
use std::{
    ffi::OsStr,
    sync::{Arc, Mutex, mpsc},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Fault {
    Writeback,
    LoseCommit,
    KeepCommit,
    LoseHomes,
    LoseCheckpoint,
}

struct Media {
    stable: Vec<u8>,
    failed: Option<Fault>,
    writes_after_failure: usize,
}

struct Backing {
    pending: Vec<u8>,
    media: Arc<Mutex<Media>>,
    fault: Option<Fault>,
    held: Option<mpsc::Sender<(i64, Vec<u8>, ReplyData)>>,
    published: bool,
}

impl Backing {
    fn attr(&self, ino: u64) -> FileAttr {
        let dir = ino == 1;
        FileAttr {
            ino,
            size: if dir { 0 } else { self.pending.len() as u64 },
            blocks: self.pending.len() as u64 / 512,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: if dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: if dir { 0o700 } else { 0o600 },
            nlink: if dir { 2 } else { 1 },
            uid: geteuid().as_raw(),
            gid: getegid().as_raw(),
            rdev: 0,
            blksize: BLOCK_SIZE as u32,
            flags: 0,
        }
    }
}

impl Filesystem for Backing {
    fn init(&mut self, _: &Request<'_>, config: &mut KernelConfig) -> Result<(), i32> {
        config
            .add_capabilities(consts::FUSE_WRITEBACK_CACHE)
            .map_err(|_| libc::EOPNOTSUPP)
    }

    fn lookup(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        if parent == 1 && name == "image" {
            reply.entry(&Duration::ZERO, &self.attr(2), 1);
        } else {
            reply.error(libc::ENOENT);
        }
    }

    fn getattr(&mut self, _: &Request<'_>, ino: u64, _: Option<u64>, reply: ReplyAttr) {
        reply.attr(&Duration::ZERO, &self.attr(ino));
    }

    // Writeback can send timestamp updates with fsync.
    fn setattr(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        _: Option<u32>,
        _: Option<u32>,
        _: Option<u32>,
        size: Option<u64>,
        _: Option<TimeOrNow>,
        _: Option<TimeOrNow>,
        _: Option<SystemTime>,
        _: Option<u64>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<u32>,
        reply: ReplyAttr,
    ) {
        if size.is_some() {
            return reply.error(libc::EINVAL);
        }
        reply.attr(&Duration::ZERO, &self.attr(ino));
    }

    fn open(&mut self, _: &Request<'_>, _: u64, _: i32, reply: fuser::ReplyOpen) {
        // Bypass the backing cache only in the parallel-read test.
        let flags = if self.held.is_some() {
            consts::FOPEN_DIRECT_IO
        } else {
            0
        };
        reply.opened(0, flags);
    }

    fn read(
        &mut self,
        _: &Request<'_>,
        _: u64,
        _: u64,
        offset: i64,
        size: u32,
        _: i32,
        _: Option<u64>,
        reply: ReplyData,
    ) {
        let remaining = self.pending.get(offset as usize..).unwrap_or_default();
        let data = &remaining[..remaining.len().min(size as usize)];
        if let Some(held) = &self.held
            && offset >= 47 * BLOCK_SIZE as i64
        {
            // If the controller exits, dropping the unsent reply returns EIO.
            let _ = held.send((offset, data.to_vec(), reply));
        } else {
            reply.data(data);
        }
    }

    fn write(
        &mut self,
        _: &Request<'_>,
        _: u64,
        _: u64,
        offset: i64,
        data: &[u8],
        flags: u32,
        _: i32,
        _: Option<u64>,
        reply: ReplyWrite,
    ) {
        let mut media = self.media.lock().unwrap();
        if media.failed.is_some() {
            media.writes_after_failure += 1;
            return reply.error(libc::EIO);
        }
        if self.fault == Some(Fault::Writeback) && flags & consts::FUSE_WRITE_CACHE != 0 {
            media.failed = self.fault;
            return reply.error(libc::EIO);
        }
        let Some(dst) = self
            .pending
            .get_mut(offset as usize..)
            .and_then(|remaining| remaining.get_mut(..data.len()))
        else {
            return reply.error(libc::EINVAL);
        };
        dst.copy_from_slice(data);
        reply.written(data.len() as u32);
    }

    fn fsync(&mut self, _: &Request<'_>, _: u64, _: u64, _: bool, reply: ReplyEmpty) {
        let mut media = self.media.lock().unwrap();
        if media.failed.is_some() {
            return reply.error(libc::EIO);
        }
        // Follow changed v0 controls, independent of how Linux split or
        // merged the writes. The test issues exactly one new transaction.
        let changed = |block: usize| {
            let range = block * BLOCK_SIZE..(block + 1) * BLOCK_SIZE;
            self.pending[range.clone()] != media.stable[range]
        };
        let publish = changed(3);
        let checkpoint = changed(2);
        let fail = match self.fault {
            None => false,
            Some(Fault::Writeback) => false,
            Some(Fault::LoseCommit | Fault::KeepCommit) => publish,
            Some(Fault::LoseHomes) => self.published && !checkpoint && self.pending != media.stable,
            Some(Fault::LoseCheckpoint) => checkpoint,
        };
        if fail {
            if self.fault == Some(Fault::KeepCommit) {
                media.stable.copy_from_slice(&self.pending);
            }
            media.failed = self.fault;
            return reply.error(libc::EIO);
        }
        self.published |= publish;
        media.stable.copy_from_slice(&self.pending);
        reply.ok();
    }
}

fn exercise_fault(seed: &[u8], fault: Fault, use_image: impl FnOnce(&Path)) -> Vec<u8> {
    let dir = tempdir().unwrap();
    let media = Arc::new(Mutex::new(Media {
        stable: seed.to_vec(),
        failed: None,
        writes_after_failure: 0,
    }));
    let backing = Backing {
        pending: seed.to_vec(),
        media: media.clone(),
        fault: Some(fault),
        held: None,
        published: false,
    };
    let session = fuser::spawn_mount2(
        backing,
        dir.path(),
        &[MountOption::NoDev, MountOption::NoSuid, MountOption::NoExec],
    )
    .unwrap();
    use_image(&dir.path().join("image"));
    session.join();
    let media = media.lock().unwrap();
    assert_eq!(media.failed, Some(fault));
    assert_eq!(media.writes_after_failure, 0);
    media.stable.clone()
}

fn expect_eio(result: std::io::Result<()>) {
    assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EIO));
}

#[test]
#[ignore = "requires /dev/fuse"]
fn linux_reports_delayed_backing_write_error_at_sync() {
    let seed = vec![0; 16 * BLOCK_SIZE];
    let stable = exercise_fault(&seed, Fault::Writeback, |path| {
        let mut image = Image::open(path).unwrap();
        image.write(4, &[0x55; BLOCK_SIZE]).unwrap();
        expect_eio(image.flush());
        assert!(image.write(5, &[1; BLOCK_SIZE]).is_err());
    });
    assert!(stable == seed);
}

#[test]
#[ignore = "requires /dev/fuse"]
fn backing_errors_reach_clients_and_recovery_resolves_ambiguous_sync() {
    check_backing_errors(false);
}

#[test]
#[ignore = "requires /dev/fuse"]
fn incremental_data_only_recovery_resolves_ambiguous_sync() {
    check_backing_errors(true);
}

fn check_backing_errors(incremental: bool) {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("mount");
    let path = dir.join("file");
    let image = tmp.path().join("volume");
    fs::create_dir(&dir).unwrap();
    let create = if incremental {
        astrafs_linux::format_incremental
    } else {
        format
    };
    create(&image, 96, [5; 16]).unwrap();
    {
        let mut device = Image::open(&image).unwrap();
        let mut work = Workspace::default();
        let mut fs = work.reopen(&mut device).unwrap();
        let file = fs.create(InodeId::ROOT, b"file", Access::Write).unwrap();
        fs.write(file, b"before").unwrap();
    }
    let seed = fs::read(&image).unwrap();
    let original = inspect(&image).unwrap();
    let JournalState::Clean { sequence } = original.state else {
        panic!("starting image must be clean")
    };
    for writeback in [false, true] {
        for fault in [
            Fault::Writeback,
            Fault::LoseCommit,
            Fault::KeepCommit,
            Fault::LoseHomes,
            Fault::LoseCheckpoint,
        ] {
            let stable = exercise_fault(&seed, fault, |backing| {
                let mount = Mounted::start(backing, &dir, writeback);
                let parent = File::open(&dir).unwrap();
                let file = OpenOptions::new().write(true).open(&path).unwrap();
                let write = file.write_all_at(b"after!", 0);
                if writeback {
                    write.unwrap();
                } else {
                    expect_eio(write);
                }
                expect_eio(file.sync_data());
                expect_eio(file.sync_all());
                expect_eio(parent.sync_all());
                drop((file, parent));
                mount.unmount(Some(match fault {
                    Fault::Writeback => "Backing I/O failed during Log",
                    Fault::LoseCommit | Fault::KeepCommit => {
                        "Backing I/O failed during Publish. The commit outcome is unknown."
                    }
                    Fault::LoseHomes => {
                        "Backing I/O failed during Install. The commit was already published."
                    }
                    Fault::LoseCheckpoint => {
                        "Backing I/O failed during Checkpoint. The commit was already published."
                    }
                }));
            });
            // Discard both mounts and their caches. Reopen only stable bytes.
            fs::write(&image, stable).unwrap();
            let committed = matches!(
                fault,
                Fault::KeepCommit | Fault::LoseHomes | Fault::LoseCheckpoint
            );
            let report = inspect(&image).unwrap();
            let mut expected_report = original;
            if committed {
                expected_report.state = JournalState::Committed {
                    sequence: sequence + 1,
                    count: if incremental { 1 } else { 2 },
                };
                if !incremental {
                    expected_report.metadata_generation = sequence + 1;
                }
            }
            assert_eq!(report, expected_report);
            let mount = Mounted::start(&image, &dir, writeback);
            let expected = if committed { b"after!" } else { b"before" };
            assert_eq!(fs::read(&path).unwrap(), expected);
            mount.finish();
            expected_report.state = JournalState::Clean {
                sequence: sequence + u64::from(committed),
            };
            assert_eq!(inspect(&image).unwrap(), expected_report);
        }
    }
}

#[test]
#[ignore = "requires /dev/fuse"]
fn two_mounted_readers_reach_storage_before_either_reply() {
    let tmp = tempdir().unwrap();
    let image = tmp.path().join("seed");
    astrafs_linux::format_incremental(&image, 96, [0x2d; 16]).unwrap();
    {
        let mut device = Image::open(&image).unwrap();
        let mut work = Workspace::default();
        let mut fs = work.reopen(&mut device).unwrap();
        assert_eq!(fs.layout().data_range().start, 47);
        for byte in *b"ab" {
            let f = fs.create(InodeId::ROOT, &[byte], Access::Write).unwrap();
            fs.write(f, &[byte; BLOCK_SIZE]).unwrap();
        }
    }
    for writeback in [false, true] {
        let dir = tempdir().unwrap();
        let lower = tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let seed = fs::read(&image).unwrap();
        let backing = Backing {
            media: Arc::new(Mutex::new(Media {
                stable: seed.clone(),
                failed: None,
                writes_after_failure: 0,
            })),
            pending: seed,
            held: Some(tx),
            fault: None,
            published: false,
        };
        let session = fuser::spawn_mount2(
            backing,
            lower.path(),
            &[MountOption::NoDev, MountOption::NoSuid, MountOption::NoExec],
        )
        .unwrap();
        let mount = Mounted::start(&lower.path().join("image"), dir.path(), writeback);
        // Complete both opens before either data request. The backing
        // server will withhold the first reply until the second arrives.
        let a = File::open(dir.path().join("a")).unwrap();
        let b = File::open(dir.path().join("b")).unwrap();
        std::thread::scope(move |s| {
            let read = |file: File, byte| {
                let mut data = [0; BLOCK_SIZE];
                file.read_exact_at(&mut data, 0).unwrap();
                assert_eq!(data, [byte; BLOCK_SIZE]);
            };
            s.spawn(move || read(a, b'a'));
            s.spawn(move || read(b, b'b'));
            let mut requests = Vec::new();
            for _ in 0..2 {
                requests.push(
                    rx.recv_timeout(Duration::from_secs(10))
                        .expect("both reads must reach backing storage"),
                );
            }
            let mut offsets = [requests[0].0, requests[1].0];
            offsets.sort();
            assert_eq!(
                offsets,
                [(47 * BLOCK_SIZE) as i64, (48 * BLOCK_SIZE) as i64]
            );
            for (_, data, reply) in requests.into_iter().rev() {
                reply.data(&data);
            }
        });
        mount.finish();
        session.join();
    }
}

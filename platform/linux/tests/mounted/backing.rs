// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A separate FUSE filesystem provides one fixed-size image. Its page
//! cache belongs to Linux. Only the test controls which bytes survive a
//! failed sync. The AstraFS daemon sees an ordinary locked regular file.
use super::*;
use astrafs_core::{BLOCK_SIZE, BlockDevice, InodeId, fs::Access};
use astrafs_linux::{Image, Workspace};
use fuser::{
    BsdFileFlags, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, InitFlags, KernelConfig, LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyData,
    ReplyEmpty, ReplyEntry, ReplyWrite, Request, TimeOrNow, WriteFlags,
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
    published: bool,
    failed: Option<Fault>,
    writes_after_failure: usize,
}

struct Backing {
    pending: Mutex<Vec<u8>>,
    media: Arc<Mutex<Media>>,
    fault: Option<Fault>,
    held: Option<mpsc::Sender<(u64, Vec<u8>, ReplyData)>>,
}

impl Backing {
    fn attr(&self, ino: u64) -> FileAttr {
        let len = self.pending.lock().unwrap().len() as u64;
        let dir = ino == 1;
        FileAttr {
            ino: INodeNo(ino),
            size: if dir { 0 } else { len },
            blocks: len / 512,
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
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        config
            .add_capabilities(InitFlags::FUSE_WRITEBACK_CACHE)
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EOPNOTSUPP))
    }

    fn lookup(&self, _: &Request, INodeNo(parent): INodeNo, name: &OsStr, reply: ReplyEntry) {
        if parent == 1 && name == "image" {
            reply.entry(&Duration::ZERO, &self.attr(2), Generation(1));
        } else {
            reply.error(Errno::ENOENT);
        }
    }

    fn getattr(&self, _: &Request, INodeNo(ino): INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        reply.attr(&Duration::ZERO, &self.attr(ino));
    }

    // Writeback can send timestamp updates with fsync.
    fn setattr(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        _: Option<u32>,
        _: Option<u32>,
        _: Option<u32>,
        size: Option<u64>,
        _: Option<TimeOrNow>,
        _: Option<TimeOrNow>,
        _: Option<SystemTime>,
        _: Option<FileHandle>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<BsdFileFlags>,
        _: bool,
        reply: ReplyAttr,
    ) {
        if size.is_some() {
            return reply.error(Errno::EINVAL);
        }
        reply.attr(&Duration::ZERO, &self.attr(ino));
    }

    fn open(&self, _: &Request, _: INodeNo, _: OpenFlags, _: bool, reply: fuser::ReplyOpen) {
        // Bypass the backing cache in tests that hold reads.
        let flags = if self.held.is_some() {
            FopenFlags::FOPEN_DIRECT_IO
        } else {
            FopenFlags::empty()
        };
        reply.opened(FileHandle(0), flags);
    }

    fn read(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let Ok(offset_index) = usize::try_from(offset) else {
            return reply.error(Errno::EINVAL);
        };
        let pending = self.pending.lock().unwrap();
        let remaining = pending.get(offset_index..).unwrap_or_default();
        let data = &remaining[..remaining.len().min(size as usize)];
        if let Some(held) = &self.held
            && offset >= 47 * BLOCK_SIZE as u64
        {
            // If the controller exits, dropping the unsent reply returns EIO.
            let _ = held.send((offset, data.to_vec(), reply));
        } else {
            reply.data(data);
        }
    }

    fn write(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        offset: u64,
        data: &[u8],
        flags: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let mut media = self.media.lock().unwrap();
        if media.failed.is_some() {
            media.writes_after_failure += 1;
            return reply.error(Errno::EIO);
        }
        if self.fault == Some(Fault::Writeback) && flags.contains(WriteFlags::FUSE_WRITE_CACHE) {
            media.failed = self.fault;
            return reply.error(Errno::EIO);
        }
        let Ok(offset) = usize::try_from(offset) else {
            return reply.error(Errno::EINVAL);
        };
        let mut pending = self.pending.lock().unwrap();
        let Some(dst) = pending
            .get_mut(offset..)
            .and_then(|remaining| remaining.get_mut(..data.len()))
        else {
            return reply.error(Errno::EINVAL);
        };
        dst.copy_from_slice(data);
        reply.written(data.len() as u32);
    }

    fn fsync(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        let mut media = self.media.lock().unwrap();
        if media.failed.is_some() {
            return reply.error(Errno::EIO);
        }
        let pending = self.pending.lock().unwrap();
        // Follow the first pair of controls, independent of how Linux split or
        // merged the writes. The test issues exactly one new transaction.
        let changed = |block: usize| {
            let range = block * BLOCK_SIZE..(block + 1) * BLOCK_SIZE;
            pending[range.clone()] != media.stable[range]
        };
        let publish = changed(3);
        let checkpoint = changed(2);
        let fail = match self.fault {
            None => false,
            Some(Fault::Writeback) => false,
            Some(Fault::LoseCommit | Fault::KeepCommit) => publish,
            Some(Fault::LoseHomes) => media.published && !checkpoint && *pending != media.stable,
            Some(Fault::LoseCheckpoint) => checkpoint,
        };
        if fail {
            if self.fault == Some(Fault::KeepCommit) {
                media.stable.copy_from_slice(&pending);
            }
            media.failed = self.fault;
            return reply.error(Errno::EIO);
        }
        media.published |= publish;
        media.stable.copy_from_slice(&pending);
        reply.ok();
    }
}

fn backing_config() -> fuser::Config {
    let mut config = fuser::Config::default();
    config.mount_options = vec![MountOption::NoDev, MountOption::NoSuid, MountOption::NoExec];
    config
}

fn exercise_fault(seed: &[u8], fault: Fault, use_image: impl FnOnce(&Path)) -> Vec<u8> {
    let dir = tempdir().unwrap();
    let media = Arc::new(Mutex::new(Media {
        stable: seed.to_vec(),
        failed: None,
        writes_after_failure: 0,
        published: false,
    }));
    let backing = Backing {
        pending: Mutex::new(seed.to_vec()),
        media: media.clone(),
        fault: Some(fault),
        held: None,
    };
    let session = fuser::spawn_mount(backing, dir.path(), &backing_config()).unwrap();
    use_image(&dir.path().join("image"));
    session.umount_and_join().unwrap();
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
    for writeback in [false, true] {
        let (dir, lower, session, rx) = held_reads(b"ab");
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
                [(47 * BLOCK_SIZE) as u64, (48 * BLOCK_SIZE) as u64]
            );
            for (_, data, reply) in requests.into_iter().rev() {
                reply.data(&data);
            }
        });
        mount.finish();
        session.umount_and_join().unwrap();
    }
}

#[test]
#[ignore = "requires /dev/fuse"]
fn both_mounts_stop_on_ambiguous_publication_and_restart_from_surviving_bytes() {
    let tmp = tempdir().unwrap();
    let image = tmp.path().join("volume");
    let one = tmp.path().join("one");
    let two = tmp.path().join("two");
    fs::create_dir(&one).unwrap();
    fs::create_dir(&two).unwrap();
    astrafs_linux::format_grouped(&image, 130, [0x51; 16], 2).unwrap();
    {
        let mut device = Image::open(&image).unwrap();
        let mut work = Workspace::default();
        for id in [1, 2] {
            let mut fs = work.reopen_group(&mut device, id).unwrap();
            let f = fs.create(InodeId::ROOT, b"local", Access::Write).unwrap();
            fs.write(f, b"before").unwrap();
        }
    }
    let seed = fs::read(&image).unwrap();
    for fault in [Fault::LoseCommit, Fault::KeepCommit] {
        let stable = exercise_fault(&seed, fault, |backing| {
            let daemon = Mounted::pair(backing, &one, &two, false);
            let file = OpenOptions::new()
                .write(true)
                .open(one.join("local"))
                .unwrap();
            let sibling = OpenOptions::new()
                .write(true)
                .open(two.join("local"))
                .unwrap();
            let parent = File::open(&two).unwrap();
            let mut cached = fs::read_dir(&two).unwrap();
            expect_eio(file.write_all_at(b"after!", 0));
            expect_eio(sibling.sync_all());
            expect_eio(sibling.write_all_at(b"denied", 0));
            expect_eio(parent.sync_all());
            assert_eq!(
                cached.next().unwrap().unwrap_err().raw_os_error(),
                Some(libc::EIO)
            );
            drop((file, sibling, parent, cached));
            daemon.unmount(Some(
                "group 1: Backing I/O failed during Publish. The commit outcome is unknown.",
            ));
        });
        fs::write(&image, stable).unwrap();
        let reports = astrafs_linux::fsck_volume(&image).unwrap();
        let kept = fault == Fault::KeepCommit;
        assert_eq!(
            matches!(reports[0].inspection.state, JournalState::Committed { .. }),
            kept
        );
        assert!(matches!(
            reports[1].inspection.state,
            JournalState::Clean { .. }
        ));
        let daemon = Mounted::pair(&image, &one, &two, false);
        assert_eq!(
            fs::read(one.join("local")).unwrap(),
            if kept { b"after!" } else { b"before" }
        );
        assert_eq!(fs::read(two.join("local")).unwrap(), b"before");
        daemon.finish();
        assert!(
            astrafs_linux::fsck_volume(&image)
                .unwrap()
                .iter()
                .all(|r| matches!(r.inspection.state, JournalState::Clean { .. }))
        );
    }
}

type Held = mpsc::Receiver<(u64, Vec<u8>, ReplyData)>;

fn held_reads(
    names: &[u8],
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    fuser::BackgroundSession,
    Held,
) {
    let tmp = tempdir().unwrap();
    let image = tmp.path().join("seed");
    astrafs_linux::format_incremental(&image, 96, [0x2d; 16]).unwrap();
    {
        let mut device = Image::open(&image).unwrap();
        let mut work = Workspace::default();
        let mut fs = work.reopen(&mut device).unwrap();
        assert_eq!(fs.layout().data_range().start, 47);
        for &byte in names {
            let f = fs.create(InodeId::ROOT, &[byte], Access::Write).unwrap();
            fs.write(f, &[byte; BLOCK_SIZE]).unwrap();
        }
    }

    let dir = tempdir().unwrap();
    let (lower, session, rx) = hold_backing(fs::read(&image).unwrap());
    (dir, lower, session, rx)
}

fn hold_backing(seed: Vec<u8>) -> (tempfile::TempDir, fuser::BackgroundSession, Held) {
    let lower = tempdir().unwrap();
    let (tx, rx) = mpsc::channel();
    let backing = Backing {
        media: Arc::new(Mutex::new(Media {
            stable: seed.clone(),
            failed: None,
            writes_after_failure: 0,
            published: false,
        })),
        pending: Mutex::new(seed),
        held: Some(tx),
        fault: None,
    };
    let session = fuser::spawn_mount(backing, lower.path(), &backing_config()).unwrap();

    (lower, session, rx)
}

#[test]
#[ignore = "requires /dev/fuse"]
fn cancelled_checker_observes_signal_after_blocked_read_and_releases_lock() {
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    let tmp = tempdir().unwrap();
    let input = tmp.path().join("seed");
    // A second group's metadata reaches the held region of the backing server.
    astrafs_linux::format_grouped(&input, 192, [7; 16], 2).unwrap();
    let (lower, _session, rx) = hold_backing(fs::read(&input).unwrap());
    let image = lower.path().join("image");
    let child = Command::new(env!("CARGO_BIN_EXE_astrafs-fsck"))
        .arg("-n")
        .arg(&image)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (_, data, reply) = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("checker reached second group");
    assert!(Image::open(&image).is_err());
    kill(
        Pid::from_raw(i32::try_from(child.id()).unwrap()),
        Signal::SIGTERM,
    )
    .unwrap();
    reply.data(&data);
    drop(rx);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(32), "{out:?}");
    assert!(out.stdout.is_empty());
    assert_eq!(out.stderr, b"status=cancelled\n");
    Image::open(&image).unwrap();
}

#[test]
#[ignore = "requires /dev/fuse"]
fn interrupted_reader_with_all_workers_busy_does_not_cancel_its_neighbors() {
    use nix::fcntl::{PosixFadviseAdvice::POSIX_FADV_RANDOM, posix_fadvise};
    use std::os::unix::process::ExitStatusExt;
    for writeback in [false, true] {
        let (dir, lower, session, rx) = held_reads(b"abcd");
        let image = lower.path().join("image");
        let mount = Mounted::start(&image, dir.path(), writeback);
        let path = dir.path().join("a");
        let victim = File::open(&path).unwrap();
        posix_fadvise(&victim, 0, 0, POSIX_FADV_RANDOM).unwrap();
        // No opens or releases between the first and last read admission.
        let others = ["b", "c", "d"].map(|name| File::open(dir.path().join(name)).unwrap());
        let mut client = Command::new("cat")
            .stdin(victim.try_clone().unwrap())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::scope(|scope| {
            for (file, byte) in others.iter().zip(*b"bcd") {
                scope.spawn(move || {
                    let mut buf = [0; BLOCK_SIZE];
                    file.read_exact_at(&mut buf, 0).unwrap();
                    assert_eq!(buf, [byte; BLOCK_SIZE]);
                });
            }
            let mut requests = Vec::new();
            for _ in 0..4 {
                requests.push(rx.recv_timeout(Duration::from_secs(10)).unwrap());
            }
            requests.sort_by_key(|r| r.0);
            assert_eq!(requests[0].0, 47 * BLOCK_SIZE as u64);
            client.kill().unwrap();
            // The task can exit before its backing read completes. Keep
            // the descriptor open in this process until every worker drains.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut exited = false;
            while std::time::Instant::now() < deadline {
                if client.try_wait().unwrap().is_some() {
                    exited = true;
                    break;
                }
                sleep(Duration::from_millis(10));
            }
            for (_, bytes, reply) in requests.into_iter().rev() {
                reply.data(&bytes);
            }
            assert_eq!(client.wait().unwrap().signal(), Some(libc::SIGKILL));
            assert!(exited, "client still blocked on its held backing read");
        });
        drop((victim, others));
        let writer = OpenOptions::new().write(true).open(path).unwrap();
        writer.set_len(0).unwrap();
        writer.sync_all().unwrap();
        drop(writer);
        mount.finish();
        let check = astrafs_linux::fsck_volume(&image).unwrap();
        assert_eq!(check[0].accounting.allocated_blocks, 3);
        session.umount_and_join().unwrap();
    }
}

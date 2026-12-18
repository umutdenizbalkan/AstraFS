// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Run explicitly on Linux with access to /dev/fuse and fusermount3.
#[path = "mounted/cli.rs"]
mod cli;

use astrafs_core::journal::JournalState;
use astrafs_linux::{format, inspect};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread::sleep,
    time::Duration,
};
use tempfile::tempdir;

struct Mounted {
    daemon: Child,
    dir: PathBuf,
    peer: Option<PathBuf>,
    active: bool,
}

impl Mounted {
    fn start(image: &Path, dir: &Path, writeback: bool) -> Self {
        Self::start_selected(image, dir, writeback, None)
    }

    fn start_selected(image: &Path, dir: &Path, writeback: bool, group: Option<u32>) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_astrafs-linux"));
        cmd.arg("mount").arg(image).arg(dir).stderr(Stdio::piped());
        if let Some(id) = group {
            cmd.arg("--group").arg(id.to_string());
        }
        Self::launch(cmd, dir, None, writeback)
    }

    fn pair(image: &Path, dir: &Path, peer: &Path, writeback: bool) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_astrafs-linux"));
        // Supply the roots in reverse order. The IDs must stay paired with their directories.
        cmd.arg("mount-groups")
            .arg(image)
            .arg("2")
            .arg(peer)
            .arg("1")
            .arg(dir)
            .stderr(Stdio::piped());
        Self::launch(cmd, dir, Some(peer), writeback)
    }

    fn launch(mut cmd: Command, dir: &Path, peer: Option<&Path>, writeback: bool) -> Self {
        let roots: Vec<_> = std::iter::once(dir)
            .chain(peer)
            .map(|path| (path, path.metadata().unwrap().dev()))
            .collect();
        if writeback {
            cmd.arg("--writeback");
        }
        let mut guard = Self {
            daemon: cmd.spawn().unwrap(),
            dir: dir.into(),
            peer: peer.map(Path::to_owned),
            active: true,
        };
        for _ in 0..200 {
            if let Some(status) = guard.daemon.try_wait().unwrap() {
                panic!("mount exited early: {status} {}", guard.diagnostics());
            }
            if roots
                .iter()
                .all(|(p, dev)| p.metadata().is_ok_and(|m| m.dev() != *dev))
            {
                return guard;
            }
            sleep(Duration::from_millis(25));
        }
        panic!("timed out waiting for FUSE");
    }

    fn diagnostics(&mut self) -> String {
        let mut log = String::new();
        self.daemon
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut log)
            .unwrap();
        log
    }

    fn finish(self) {
        self.unmount(None);
    }

    fn detach_peer(&mut self) {
        if let Some(peer) = &self.peer {
            assert!(
                Command::new("fusermount3")
                    .arg("-u")
                    .arg(peer)
                    .status()
                    .unwrap()
                    .success()
            );
            self.peer = None;
        }
    }

    /// Unmount every root, then return the daemon's exit code and diagnostics.
    fn stop(mut self) -> (Option<i32>, String) {
        self.detach_peer();
        assert!(
            Command::new("fusermount3")
                .arg("-u")
                .arg(&self.dir)
                .status()
                .unwrap()
                .success()
        );
        self.active = false;
        let status = self.daemon.wait().unwrap();
        (status.code(), self.diagnostics())
    }

    fn unmount(self, expected_error: Option<&str>) {
        let (code, log) = self.stop();
        assert_eq!(code, Some(i32::from(expected_error.is_some())), "{log}");
        if let Some(message) = expected_error {
            assert!(log.contains(message), "expected {message:?} in {log:?}");
        }
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if self.active {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
            if let Some(peer) = &self.peer {
                let _ = Command::new("fusermount3").arg("-uz").arg(peer).status();
            }
            let _ = Command::new("fusermount3")
                .arg("-uz")
                .arg(&self.dir)
                .status();
        }
    }
}

fn exercise(writeback: bool) {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("mount");
    let image = tmp.path().join("image");
    fs::create_dir(&dir).unwrap();
    format(&image, 256, [9; 16]).unwrap();
    let mount = Mounted::start(&image, &dir, writeback);
    assert!(inspect(&image).is_err());
    let sub = dir.join("sub");
    fs::create_dir(&sub).unwrap();
    let from = dir.join("a");
    let to = sub.join("b");
    let mut expected = vec![7; 160 * 1024];
    {
        let mut file = File::create(&from).unwrap();
        file.write_all(&expected).unwrap();
        file.sync_data().unwrap();
    }
    // In writeback mode the kernel can request a read for this O_WRONLY update.
    let f = OpenOptions::new().write(true).open(&from).unwrap();
    f.write_all_at(b"hello", 4094).unwrap();
    expected[4094..4099].copy_from_slice(b"hello");
    f.sync_all().unwrap();
    drop(f.try_clone().unwrap());
    f.set_len(5000).unwrap();
    f.set_len(160 * 1024).unwrap();
    expected[5000..].fill(0);
    f.write_all_at(b"z", 159 * 1024).unwrap();
    expected[159 * 1024] = b'z';
    f.sync_all().unwrap();
    drop(f);
    fs::write(&to, b"replaced").unwrap();
    let mut old = File::open(&to).unwrap();
    fs::rename(&from, &to).unwrap();
    assert!(!from.exists());
    let mut buf = String::new();
    old.read_to_string(&mut buf).unwrap();
    assert_eq!(buf, "replaced");
    assert_eq!(old.metadata().unwrap().nlink(), 0);
    drop(old);
    fs::hard_link(&to, &from).unwrap();
    assert_eq!(to.metadata().unwrap().nlink(), 2);
    fs::remove_file(&from).unwrap();
    assert_eq!(
        fs::read_dir(&sub)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name(),
        "b"
    );
    for path in [&dir, &sub] {
        File::open(path).unwrap().sync_all().unwrap();
    }
    mount.finish();
    assert!(matches!(
        inspect(&image).unwrap().state,
        JournalState::Clean { .. }
    ));
    let mount = Mounted::start(&image, &dir, writeback);
    assert_eq!(fs::read(&to).unwrap(), expected);
    assert_eq!(to.metadata().unwrap().nlink(), 1);
    let mut open = OpenOptions::new().read(true).write(true).open(&to).unwrap();
    fs::remove_file(&to).unwrap();
    fs::remove_dir(&sub).unwrap();
    open.write_all(b"detached").unwrap();
    open.sync_all().unwrap();
    open.seek(SeekFrom::Start(0)).unwrap();
    let mut bytes = [0; 8];
    open.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"detached");
    drop(open);
    mount.finish();
    let report = inspect(&image).unwrap();
    assert_eq!(report.inodes, 1);
    assert_eq!(report.free_blocks, 256 - report.layout.data_range().start);
}

#[test]
#[ignore = "requires /dev/fuse"]
fn kernel_write_through() {
    exercise(false);
}

#[test]
#[ignore = "requires /dev/fuse"]
fn kernel_writeback() {
    exercise(true);
}

#[test]
#[ignore = "requires /dev/fuse"]
fn daemon_loss_after_sync() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("mount");
    let image = tmp.path().join("image");
    fs::create_dir(&dir).unwrap();
    format(&image, 80, [5; 16]).unwrap();
    let mount = Mounted::start(&image, &dir, false);
    let name = dir.join("synced");
    let mut file = File::create(&name).unwrap();
    file.write_all(b"persist").unwrap();
    file.sync_all().unwrap();
    File::open(&dir).unwrap().sync_all().unwrap();
    drop(mount); // kill while file is open and detach the dead mount
    drop(file);
    let mount = Mounted::start(&image, &dir, false);
    assert_eq!(fs::read(name).unwrap(), b"persist");
    mount.finish();
}

#[test]
#[ignore = "requires /dev/fuse"]
fn full_volume_reports_space_error_by_sync() {
    for writeback in [false, true] {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("mount");
        let image = tmp.path().join("image");
        fs::create_dir(&dir).unwrap();
        format(&image, astrafs_linux::MIN_BLOCKS, [1; 16]).unwrap();
        let mount = Mounted::start(&image, &dir, writeback);
        let path = dir.join("full");
        let mut file = File::create(&path).unwrap();
        file.write_all(&[0x55; 4096]).unwrap();
        file.sync_all().unwrap();
        let error = file
            .write_all(b"x")
            .and_then(|_| file.sync_all())
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(nix::libc::ENOSPC));
        drop(file);
        mount.finish();
        let mount = Mounted::start(&image, &dir, false);
        assert_eq!(fs::read(&path).unwrap(), [0x55; 4096]);
        mount.finish();
    }
}

#[test]
#[ignore = "requires /dev/fuse"]
fn sparse_seek_survives_remount() {
    use nix::{
        errno::Errno,
        unistd::{
            Whence::{SeekData, SeekHole},
            lseek,
        },
    };

    for writeback in [false, true] {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("mount");
        let image = tmp.path().join("image");
        fs::create_dir(&dir).unwrap();
        format(&image, 96, [8; 16]).unwrap();
        let path = dir.join("sparse");
        for create in [true, false] {
            let mount = Mounted::start(&image, &dir, writeback);
            let file = if create {
                let file = File::create_new(&path).unwrap();
                assert_eq!(lseek(&file, 0, SeekHole), Err(Errno::ENXIO));
                file.write_all_at(&[1; 4096], 4096).unwrap();
                file.write_all_at(&[2; 4096], 16384).unwrap();
                assert_eq!(lseek(&file, 0, SeekData), Ok(0));
                assert_eq!(lseek(&file, 4096, SeekHole), Ok(20480));
                file.sync_all().unwrap();
                file
            } else {
                File::open(&path).unwrap()
            };
            let fd = &file;
            assert_eq!(lseek(fd, 0, SeekData), Ok(0));
            assert_eq!(lseek(fd, 7, SeekHole), Ok(20480));
            assert_eq!(lseek(fd, 8192, SeekData), Ok(8192));
            assert_eq!(lseek(fd, 4300, SeekData), Ok(4300));
            assert_eq!(lseek(fd, 16384, SeekHole), Ok(20480));
            for mode in [SeekData, SeekHole] {
                assert_eq!(lseek(fd, 20480, mode), Err(Errno::ENXIO));
                assert_eq!(lseek(fd, 20481, mode), Err(Errno::ENXIO));
            }
            drop(file);
            mount.finish();
        }
    }
}

#[test]
#[ignore = "requires /dev/fuse"]
fn independent_appends_and_exclusive_names() {
    for writeback in [false, true] {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("mount");
        let image = tmp.path().join("image");
        fs::create_dir(&dir).unwrap();
        format(&image, 96, [8; 16]).unwrap();
        let path = dir.join("records");
        let mount = Mounted::start(&image, &dir, writeback);
        File::create_new(&path).unwrap();
        assert_eq!(
            File::create_new(&path).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        let start = std::sync::Barrier::new(2);
        let open = || OpenOptions::new().append(true).open(&path).unwrap();
        std::thread::scope(|scope| {
            for (writer, mut file) in [(0, open()), (1, open())] {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for seq in 0..16 {
                        assert_eq!(file.write(&[writer, seq, writer, seq]).unwrap(), 4);
                    }
                    file.sync_all().unwrap();
                });
            }
        });
        #[cfg(target_env = "gnu")]
        {
            use nix::{
                errno::Errno,
                fcntl::{AT_FDCWD, RenameFlags, renameat2},
            };
            let source = dir.join("source");
            let target = dir.join("target");
            fs::write(&source, b"keep").unwrap();
            let rename = |to: &Path, flags| renameat2(AT_FDCWD, &source, AT_FDCWD, to, flags);
            assert_eq!(
                rename(&path, RenameFlags::RENAME_NOREPLACE),
                Err(Errno::EEXIST)
            );
            assert_eq!(
                rename(&path, RenameFlags::RENAME_EXCHANGE),
                Err(Errno::EOPNOTSUPP)
            );
            rename(&target, RenameFlags::RENAME_NOREPLACE).unwrap();
            assert_eq!(fs::read(target).unwrap(), b"keep");
        }
        mount.finish();
        let mount = Mounted::start(&image, &dir, writeback);
        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 128);
        let mut next = [0u8; 2];
        for record in bytes.as_chunks::<4>().0 {
            let id = record[0];
            let seq = &mut next[id as usize];
            assert_eq!(*record, [id, *seq, id, *seq]);
            *seq += 1;
        }
        assert_eq!(next, [16, 16]);
        mount.finish();
    }
}

#[test]
#[ignore = "requires /dev/fuse"]
fn observed_external_change_fails_sync_and_shutdown() {
    for writeback in [false, true] {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("mount");
        let image = tmp.path().join("image");
        fs::create_dir(&dir).unwrap();
        format(&image, 96, [8; 16]).unwrap();
        let path = dir.join("synced");
        let mount = Mounted::start(&image, &dir, writeback);
        let mut file = File::create_new(&path).unwrap();
        file.write_all(b"keep").unwrap();
        file.sync_all().unwrap();
        let parent = File::open(&dir).unwrap();
        parent.sync_all().unwrap();

        // Bypass the advisory lock on this disposable image. Change only
        // a free block and force a distinct timestamp even on coarse clocks.
        let other = OpenOptions::new().write(true).open(&image).unwrap();
        other.write_all_at(b"!", 96 * 4096 - 1).unwrap();
        other.set_modified(std::time::UNIX_EPOCH).unwrap();
        drop(other);
        let before = fs::read(&image).unwrap();
        for f in [&file, &parent] {
            assert_eq!(
                f.sync_all().unwrap_err().raw_os_error(),
                Some(nix::libc::EIO)
            );
        }
        drop((file, parent));
        mount.unmount(Some("Backing I/O failed during Sync"));
        assert_eq!(fs::read(&image).unwrap(), before);
        let mount = Mounted::start(&image, &dir, writeback);
        assert_eq!(fs::read(path).unwrap(), b"keep");
        mount.finish();
    }
}

#[path = "mounted/sparse.rs"]
mod sparse;

#[path = "mounted/backing.rs"]
mod backing;

#[path = "mounted/lower.rs"]
mod lower;

#[path = "mounted/delivery.rs"]
mod delivery;

#[test]
#[ignore = "requires /dev/fuse"]
fn paged_catalog_survives_growth_rename_and_shrink_across_mounts() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("mount");
    let image = tmp.path().join("paged");
    fs::create_dir(&dir).unwrap();
    astrafs_linux::format_paged(&image, 128, [0x38; 16]).unwrap();
    let mount = Mounted::start(&image, &dir, false);
    let source = dir.join("source");
    fs::write(&source, b"paged").unwrap();
    let names: Vec<_> = (0..52)
        .map(|n| dir.join(format!("{n:03}{}", "x".repeat(235))))
        .collect();
    for path in &names {
        fs::hard_link(&source, path).unwrap();
    }
    let sub = dir.join("sub");
    fs::create_dir(&sub).unwrap();
    let target = sub.join("target");
    fs::rename(&source, &target).unwrap();
    File::open(&dir).unwrap().sync_all().unwrap();
    mount.finish();

    let mount = Mounted::start(&image, &dir, true);
    assert_eq!(fs::metadata(&target).unwrap().nlink(), 53);
    for path in names {
        assert_eq!(fs::read(&path).unwrap(), b"paged");
        fs::remove_file(&path).unwrap();
    }
    fs::write(&target, b"updated").unwrap();
    File::open(&target).unwrap().sync_all().unwrap();
    mount.finish();

    let mount = Mounted::start(&image, &dir, false);
    assert_eq!(fs::metadata(&target).unwrap().nlink(), 1);
    assert_eq!(fs::read(&target).unwrap(), b"updated");
    mount.finish();
    assert_eq!(inspect(&image).unwrap().inodes, 3);
}

#[test]
#[ignore = "requires /dev/fuse"]
fn incremental_overwrites_keep_the_root_across_cache_modes() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("mount");
    let image = tmp.path().join("incremental");
    fs::create_dir(&dir).unwrap();
    astrafs_linux::format_incremental(&image, 128, [0x39; 16]).unwrap();
    let path = dir.join("source");
    let mount = Mounted::start(&image, &dir, false);
    let mut expected = vec![0x28; 8192];
    fs::write(&path, &expected).unwrap();
    let alias = dir.join("alias");
    fs::hard_link(&path, &alias).unwrap();
    mount.finish();
    let mut before = inspect(&image).unwrap();
    for (mode, byte) in [(false, 0x41), (true, 0x42)] {
        let mount = Mounted::start(&image, &dir, mode);
        assert_eq!(fs::read(&alias).unwrap(), expected);
        {
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            file.write_all_at(&[byte; 4096], 2048).unwrap();
            file.sync_all().unwrap();
        }
        expected[2048..6144].fill(byte);
        mount.finish();
        let after = inspect(&image).unwrap();
        assert_eq!(before.metadata_generation, after.metadata_generation);
        let JournalState::Clean { sequence: old } = before.state else {
            panic!()
        };
        assert!(matches!(after.state,JournalState::Clean{sequence} if sequence > old));
        before = after;
    }
    let mount = Mounted::start(&image, &dir, false);
    assert_eq!(fs::read(&path).unwrap(), expected);
    fs::rename(&path, dir.join("renamed")).unwrap();
    mount.finish();
    let after = inspect(&image).unwrap();
    assert!(after.metadata_generation > before.metadata_generation);
    assert_eq!(
        after.state,
        JournalState::Clean {
            sequence: after.metadata_generation
        }
    );
}

#[test]
#[ignore = "requires /dev/fuse"]
fn grouped_mount_requires_selection_and_keeps_one_exclusive_image_lock() {
    let tmp = tempdir().unwrap();
    let image = tmp.path().join("volume");
    let dir = tmp.path().join("mount");
    fs::create_dir(&dir).unwrap();
    astrafs_linux::format_grouped(&image, 256, [5; 16], 2).unwrap();
    let before = fs::read(&image).unwrap();
    for args in [vec![], vec!["--group", "0"], vec!["--group", "3"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_astrafs-linux"))
            .arg("mount")
            .arg(&image)
            .arg(&dir)
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert_eq!(fs::read(&image).unwrap(), before);
    }
    for (id, remount) in [(2, false), (1, false), (2, true), (1, true)] {
        let mount = Mounted::start_selected(&image, &dir, id == 2, Some(id));
        assert!(astrafs_linux::Image::open(&image).is_err());
        assert!(astrafs_linux::fsck_volume(&image).is_err());
        let name = dir.join("same");
        let bytes = vec![id as u8; 8193];
        assert_eq!(name.exists(), remount);
        if remount {
            assert_eq!(fs::read(&name).unwrap(), bytes);
        } else {
            let mut f = File::create(&name).unwrap();
            f.write_all(&bytes).unwrap();
            f.sync_all().unwrap();
        }
        mount.finish();
    }
    let checks = astrafs_linux::fsck_volume(&image).unwrap();
    assert_eq!(checks.len(), 2);
    assert!(
        checks
            .iter()
            .all(|c| c.accounting.files == 1 && c.accounting.allocated_blocks == 3)
    );
}

#[test]
#[ignore = "requires /dev/fuse"]
fn independently_mounted_groups_reject_cross_root_changes_and_drain_separately() {
    let tmp = tempdir().unwrap();
    let image = tmp.path().join("volume");
    let a = tmp.path().join("one");
    let b = tmp.path().join("two");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    astrafs_linux::format_grouped(&image, 130, [0x5e; 16], 2).unwrap();
    for writeback in [false, true] {
        let mut daemon = Mounted::pair(&image, &a, &b, writeback);
        assert!(astrafs_linux::Image::open(&image).is_err());
        std::thread::scope(|s| {
            for (root, tag) in [(&a, 0x11u8), (&b, 0x22u8)] {
                s.spawn(move || {
                    let file = File::create(root.join("local")).unwrap();
                    for i in 0..6 {
                        file.write_all_at(&[tag + i; 4097], 0).unwrap();
                        file.sync_all().unwrap();
                    }
                });
            }
        });
        let left = a.join("local");
        let right = b.join("local");
        assert_eq!(
            fs::rename(&left, &right).unwrap_err().raw_os_error(),
            Some(nix::libc::EXDEV)
        );
        assert_eq!(
            fs::hard_link(&right, a.join("other"))
                .unwrap_err()
                .raw_os_error(),
            Some(nix::libc::EXDEV)
        );
        assert_eq!(fs::read(&left).unwrap(), vec![0x16; 4097]);
        assert_eq!(fs::read(&right).unwrap(), vec![0x27; 4097]);
        daemon.detach_peer();
        assert!(daemon.daemon.try_wait().unwrap().is_none());
        assert!(astrafs_linux::fsck_volume(&image).is_err());
        fs::write(a.join("last"), b"one still active").unwrap();
        File::open(a.join("last")).unwrap().sync_all().unwrap();
        daemon.finish();
        let checked = astrafs_linux::fsck_volume(&image).unwrap();
        assert_eq!(checked[0].accounting.files, 2);
        assert_eq!(checked[1].accounting.files, 1);
        let remount = Mounted::pair(&image, &a, &b, false);
        assert_eq!(fs::read(left).unwrap(), vec![0x16; 4097]);
        assert_eq!(fs::read(right).unwrap(), vec![0x27; 4097]);
        assert_eq!(fs::read(a.join("last")).unwrap(), b"one still active");
        assert!(!b.join("last").exists());
        remount.finish();
    }
}

#[test]
#[ignore = "requires /dev/fuse"]
fn group_mount_preflight_refuses_aliases_and_bad_selections_before_attachment() {
    use astrafs_linux::{CacheMode, mount_groups};
    let tmp = tempdir().unwrap();
    let image = tmp.path().join("volume");
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    let alias = tmp.path().join("alias");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    std::os::unix::fs::symlink(&a, &alias).unwrap();
    astrafs_linux::format_grouped(&image, 130, [0x12; 16], 2).unwrap();
    let before = fs::read(&image).unwrap();
    for (id, dir) in [(2, &alias), (1, &b), (3, &b)] {
        assert!(mount_groups(&image, &[(1, &a), (id, dir)], CacheMode::WriteThrough).is_err());
        assert_eq!(
            a.metadata().unwrap().dev(),
            tmp.path().metadata().unwrap().dev()
        );
        assert_eq!(fs::read(&image).unwrap(), before);
    }
    astrafs_linux::fsck_volume(&image).unwrap();
}

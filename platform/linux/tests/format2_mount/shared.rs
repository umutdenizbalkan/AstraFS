// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Several users of one image: two writers of one file, a stranger who changes the image,
//! two groups on one device that fails late or is full, readers that all wait for the
//! device, and a check that is stopped while it waits.

use crate::{
    ASTRAFS, FSCK, MODES, Mounted, PLAIN, Rng, clean, format,
    limits::{fill, in_its_own_process},
    recorder::{Fault, Op, Recorder},
    sessions::until,
    sound,
};
use astrafs_core::BLOCK_SIZE;
use astrafs_linux::Image;
use nix::{
    errno::Errno,
    fcntl::{
        AT_FDCWD,
        PosixFadviseAdvice::{POSIX_FADV_DONTNEED, POSIX_FADV_RANDOM},
        RenameFlags, posix_fadvise, renameat2,
    },
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::{fs::FileExt, process::ExitStatusExt},
    path::PathBuf,
    process::{Command, Stdio},
    sync::Barrier,
    thread,
    time::UNIX_EPOCH,
};
use tempfile::{TempDir, tempdir};

fn place(mode: &[&str]) -> (TempDir, PathBuf, PathBuf) {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 2_500, mode);
    (dir, image, root)
}

fn fails<T: std::fmt::Debug>(result: io::Result<T>, with: Errno) {
    assert_eq!(result.unwrap_err().raw_os_error(), Some(with as i32));
}

/// Two descriptors append at once. No record is lost, torn or out of order. A name is
/// taken once, and a rename that must not replace leaves both files.
#[test]
#[ignore = "requires FUSE"]
fn appends_and_names_belong_to_one_writer() {
    for mode in MODES {
        let (_dir, image, root) = place(mode);
        let path = root.join("records");
        let mounted = Mounted::start(&image, &root, &[]);
        File::create_new(&path).unwrap();
        fails(File::create_new(&path), Errno::EEXIST);
        let start = Barrier::new(2);
        thread::scope(|scope| {
            for writer in [0, 1] {
                let mut file = OpenOptions::new().append(true).open(&path).unwrap();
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
        let (source, target) = (root.join("source"), root.join("target"));
        fs::write(&source, b"keep").unwrap();
        let rename = |to| {
            renameat2(
                AT_FDCWD,
                &source,
                AT_FDCWD,
                to,
                RenameFlags::RENAME_NOREPLACE,
            )
        };
        assert_eq!(rename(&path), Err(Errno::EEXIST));
        rename(&target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        mounted.finish();
        let mounted = Mounted::start(&image, &root, &[]);
        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 128);
        let mut next = [0u8; 2];
        for record in bytes.as_chunks::<4>().0 {
            let seq = &mut next[usize::from(record[0])];
            assert_eq!(*record, [record[0], *seq, record[0], *seq]);
            *seq += 1;
        }
        assert_eq!(next, [16, 16]);
        mounted.finish();
        clean(&image);
    }
}

/// Somebody writes to the image without the lock. The next sync finds out, nothing is
/// written after it, and the unmount fails, too.
#[test]
#[ignore = "requires FUSE"]
fn a_change_from_outside_stops_the_mount() {
    for mode in MODES {
        let (_dir, image, root) = place(mode);
        let path = root.join("synced");
        let mounted = Mounted::start(&image, &root, &["--idle-checkpoint", "0"]);
        let mut file = File::create_new(&path).unwrap();
        file.write_all(b"keep").unwrap();
        file.sync_all().unwrap();
        let parent = File::open(&root).unwrap();
        parent.sync_all().unwrap();
        // A free block, and a time that differs on every clock.
        let other = OpenOptions::new().write(true).open(&image).unwrap();
        other.write_all_at(b"!", 2_500 * 4096 - 1).unwrap();
        other.set_modified(UNIX_EPOCH).unwrap();
        drop(other);
        let before = fs::read(&image).unwrap();
        fails(file.write_all_at(b"late", 0), Errno::EIO);
        fails(file.sync_all(), Errno::EIO);
        fails(parent.sync_all(), Errno::EIO);
        drop((file, parent));
        let (code, log) = mounted.stop();
        assert!(code == 1 && log.contains("group 1"), "{log}");
        assert!(fs::read(&image).unwrap() == before);
        let mounted = Mounted::start(&image, &root, &[]);
        assert_eq!(fs::read(&path).unwrap(), b"keep");
        mounted.finish();
        clean(&image);
    }
}

/// Two groups share one device. A failed flush or write of one stops the other as well,
/// since nobody knows what else is lost. All that was synced before is there again.
#[test]
#[ignore = "requires FUSE"]
fn a_failed_device_stops_every_group() {
    for (seed, mode) in MODES.into_iter().enumerate() {
        for fault in [Fault::Write { skip: 1 }, Fault::Flush { skip: 0 }] {
            let dir = tempdir().unwrap();
            let image = dir.path().join("image");
            let roots = [dir.path().join("one"), dir.path().join("two")];
            roots.iter().for_each(|root| fs::create_dir(root).unwrap());
            let mut options = vec!["--groups", "2"];
            options.extend(mode);
            format(&image, 3_000, &options);
            let recorder = Recorder::start(&image);
            let pairs = [(1, &*roots[0]), (2, &*roots[1])];
            let idle = ["--idle-checkpoint", "0"];
            let mounted = Mounted::groups(&recorder.image(), &pairs, &idle);
            let files = roots.each_ref().map(|root| {
                let file = File::create_new(root.join("file")).unwrap();
                file.write_all_at(b"before", 0).unwrap();
                file.sync_all().unwrap();
                file
            });
            recorder.arm(fault);
            fails(files[1].write_all_at(b"after!", 0), Errno::EIO);
            assert!(recorder.fired());
            let end = recorder.len();
            fails(files[1].sync_all(), Errno::EIO);
            fails(files[0].sync_all(), Errno::EIO);
            fails(files[0].sync_data(), Errno::EIO);
            fails(files[0].write_all_at(b"denied", 0), Errno::EIO);
            fails(File::create_new(roots[0].join("late")), Errno::EIO);
            drop(files);
            let (code, log) = mounted.stop();
            assert_eq!(code, 1, "{log}");
            for group in ["group 1", "group 2"] {
                assert!(log.contains(group), "{log}");
            }
            assert_eq!(recorder.len(), end, "a write or a flush after the failure");
            let log = recorder.stop();
            let mut rng = Rng::new(seed as u64);
            for keep in [0, 2, 4] {
                log.cut(log.events.len(), keep, &mut rng, &image);
                sound(&image);
                let mounted = Mounted::groups(&image, &pairs, &[]);
                assert_eq!(fs::read(roots[0].join("file")).unwrap(), b"before");
                let second = fs::read(roots[1].join("file")).unwrap();
                assert!(second == b"before" || second == b"after!", "{second:?}");
                assert!(!roots[0].join("late").exists());
                mounted.finish();
                clean(&image);
            }
        }
    }
}

/// The page cache of the host takes a write, and the device refuses it later. The flush
/// of that commit reports it, so the request that asked for it fails.
#[test]
#[ignore = "requires FUSE"]
fn a_late_write_error_reaches_the_caller() {
    let zeros = tempdir().unwrap();
    let raw = zeros.path().join("raw");
    drop(Image::create(&raw, 16).unwrap());
    // First Linux itself, below the image layer alone.
    let recorder = Recorder::cached(&raw);
    let mut image = Image::open(recorder.image()).unwrap();
    recorder.arm(Fault::Write { skip: 0 });
    use astrafs_core::BlockDevice;
    image.write(4, &[0x55; BLOCK_SIZE]).unwrap();
    assert!(!recorder.fired(), "the write went through at once");
    fails(image.flush(), Errno::EIO);
    assert!(recorder.fired());
    assert!(image.write(5, &[1; BLOCK_SIZE]).is_err());
    assert!(image.flush().is_err());
    drop(image);
    assert_eq!(recorder.len(), 0);
    recorder.stop();

    for (seed, mode) in MODES.into_iter().enumerate() {
        let (_dir, image, root) = place(mode);
        let recorder = Recorder::cached(&image);
        let idle = ["--idle-checkpoint", "0"];
        let mounted = Mounted::start(&recorder.image(), &root, &idle);
        let file = File::create_new(root.join("file")).unwrap();
        file.write_all_at(b"before", 0).unwrap();
        file.sync_all().unwrap();
        recorder.arm(Fault::Write { skip: 0 });
        fails(file.write_all_at(b"after!", 0), Errno::EIO);
        assert!(recorder.fired());
        let flushes = recorder.writes_and_flushes(0).1;
        fails(file.sync_all(), Errno::EIO);
        fails(File::create_new(root.join("late")), Errno::EIO);
        drop(file);
        assert_eq!(mounted.stop().0, 1);
        // The kernel may still write what it has. No flush ever blesses it.
        assert_eq!(recorder.writes_and_flushes(0).1, flushes);
        let log = recorder.stop();
        let mut rng = Rng::new(seed as u64);
        for keep in [0, 2, 4] {
            log.cut(log.events.len(), keep, &mut rng, &image);
            sound(&image);
            let mounted = Mounted::start(&image, &root, &[]);
            let found = fs::read(root.join("file")).unwrap();
            assert!(found == b"before" || found == b"after!", "{found:?}");
            assert!(!root.join("late").exists());
            mounted.finish();
            clean(&image);
        }
    }
}

/// A full volume refuses before it writes and goes on. A full device below it is a
/// failure like any other.
#[test]
#[ignore = "requires FUSE"]
fn a_full_device_is_no_full_volume() {
    for mode in MODES {
        let (_dir, image, root) = place(mode);
        let recorder = Recorder::start(&image);
        let mounted = Mounted::start(&recorder.image(), &root, &["--idle-checkpoint", "0"]);
        let file = File::create_new(root.join("file")).unwrap();
        file.write_all_at(b"before", 0).unwrap();
        fill(&root.join("full"), 128 << 10);
        fill(&root.join("rest"), BLOCK_SIZE);
        // The volume has tried to make space. Now it knows that there is none.
        let new = |block: u64| file.write_all_at(&[1; BLOCK_SIZE], block * BLOCK_SIZE as u64);
        while new(9).is_ok() {
            fill(&root.join("rest"), BLOCK_SIZE);
            file.set_len(6).unwrap();
        }
        fails(new(4), Errno::ENOSPC);
        file.sync_all().unwrap();
        fs::remove_file(root.join("full")).unwrap();
        until("space", || new(4).is_ok());
        file.sync_all().unwrap();

        recorder.arm(Fault::Space { skip: 0 });
        // Not the `ENOSPC` of a full volume, which is an answer of the allocator alone.
        fails(file.write_all_at(b"after!", 0), Errno::EIO);
        assert!(recorder.fired());
        let end = recorder.len();
        fails(file.sync_all(), Errno::EIO);
        fails(File::create_new(root.join("new")), Errno::EIO);
        drop(file);
        let (code, log) = mounted.stop();
        assert!(code == 1 && log.contains("group 1"), "{log}");
        assert_eq!(recorder.len(), end);
        let log = recorder.stop();
        log.cut(log.events.len(), 4, &mut Rng::new(1), &image);
        let mounted = Mounted::start(&image, &root, &[]);
        // What the successful requests made, and nothing else: five blocks with a hole.
        let mut expected = vec![0; 5 * BLOCK_SIZE];
        expected[..6].copy_from_slice(b"before");
        expected[4 * BLOCK_SIZE..].fill(1);
        let found = fs::read(root.join("file")).unwrap();
        assert_eq!(found.len(), expected.len());
        let wrong = found.iter().zip(&expected).position(|(a, b)| a != b);
        assert_eq!(wrong, None, "the first wrong byte");
        let refused = fs::symlink_metadata(root.join("new"));
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::NotFound);
        mounted.finish();
        clean(&image);
    }
}

/// Every sync has succeeded. Only the checkpoint of the unmount fails, and nobody but the
/// exit code can tell.
#[test]
#[ignore = "requires FUSE"]
fn a_failed_end_is_in_the_exit_code() {
    for mode in MODES {
        for fault in [Fault::Write { skip: 0 }, Fault::Flush { skip: 0 }] {
            let (_dir, image, root) = place(mode);
            let recorder = Recorder::start(&image);
            let mounted = Mounted::start(&recorder.image(), &root, &["--idle-checkpoint", "0"]);
            let file = File::create_new(root.join("file")).unwrap();
            file.write_all_at(b"after!", 0).unwrap();
            file.sync_all().unwrap();
            File::open(&root).unwrap().sync_all().unwrap();
            drop(file);
            recorder.arm(fault);
            let (code, log) = mounted.stop();
            assert!(recorder.fired(), "the unmount has written nothing");
            assert!(code == 1 && log.contains("group 1"), "{log}");
            let log = recorder.stop();
            log.cut(log.events.len(), 0, &mut Rng::new(1), &image);
            sound(&image);
            let mounted = Mounted::start(&image, &root, &[]);
            assert_eq!(fs::read(root.join("file")).unwrap(), b"after!");
            mounted.finish();
            clean(&image);
        }
    }
}

/// Files of one block each, and where those blocks are.
fn files(image: &std::path::Path, root: &std::path::Path, names: &[u8]) -> Vec<usize> {
    let mounted = Mounted::start(image, root, &[]);
    for byte in names {
        fs::write(
            root.join(char::from(*byte).to_string()),
            [*byte; BLOCK_SIZE],
        )
        .unwrap();
    }
    mounted.finish();
    let bytes = fs::read(image).unwrap();
    let find = |byte: &u8| {
        bytes
            .chunks(BLOCK_SIZE)
            .position(|b| b == [*byte; BLOCK_SIZE])
    };
    names.iter().map(|byte| find(byte).unwrap()).collect()
}

/// The device answers no reader until all of them have asked, and then the last one first.
/// A process that another test starts closes its copies of the files here, and each close
/// is a request that needs a worker. So this has a process of its own.
#[test]
#[ignore = "requires FUSE"]
fn readers_do_not_wait_for_each_other() {
    in_its_own_process("shared::readers_do_not_wait_for_each_other", two_readers);
}

fn two_readers() {
    for mode in MODES {
        let (_dir, image, root) = place(mode);
        let at = files(&image, &root, b"ab");
        assert!(at[0].abs_diff(at[1]) < 64);
        let recorder = Recorder::start(&image);
        let mounted = Mounted::start(&recorder.image(), &root, &[]);
        let open = ["a", "b"].map(|name| File::open(root.join(name)).unwrap());
        let (first, last) = (at[0].min(at[1]), at[0].max(at[1]));
        recorder.arm(Fault::Hold {
            block: first,
            count: last - first + 1,
        });
        thread::scope(|scope| {
            for (file, byte) in open.iter().zip(*b"ab") {
                scope.spawn(move || {
                    let mut page = [0; BLOCK_SIZE];
                    file.read_exact_at(&mut page, 0).unwrap();
                    assert_eq!(page, [byte; BLOCK_SIZE]);
                });
            }
            let both = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                until("both reads", || recorder.held() == 2);
            }));
            // Always, or the scope waits for ever.
            recorder.release();
            both.unwrap();
        });
        drop(open);
        mounted.finish();
        recorder.stop();
    }
}

/// Four readers wait for the device, and one of them is killed. The others get their
/// bytes. The dead one ends at once if a worker is free for the close of its file.
/// Otherwise it ends with the first answer of the device.
#[test]
#[ignore = "requires FUSE"]
fn a_killed_reader_leaves_its_neighbors_alone() {
    let name = "shared::a_killed_reader_leaves_its_neighbors_alone";
    in_its_own_process(name, || {
        for mode in MODES {
            for threads in ["4", "5"] {
                killed_reader(mode, threads);
            }
        }
    });
}

fn killed_reader(mode: &[&str], threads: &str) {
    let (_dir, image, root) = place(mode);
    let at = files(&image, &root, b"abcd");
    let first = *at.iter().min().unwrap();
    let count = at.iter().max().unwrap() - first + 1;
    assert!(count < 128);
    let recorder = Recorder::start(&image);
    let options = ["--threads", threads, "--idle-checkpoint", "0"];
    let mounted = Mounted::start(&recorder.image(), &root, &options);
    let open = ["a", "b", "c", "d"].map(|name| File::open(root.join(name)).unwrap());
    posix_fadvise(&open[0], 0, 0, POSIX_FADV_RANDOM).unwrap();
    recorder.arm(Fault::Hold {
        block: first,
        count,
    });
    let mut client = Command::new("cat")
        .stdin(open[0].try_clone().unwrap())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    thread::scope(|scope| {
        for (file, byte) in open.iter().zip(*b"abcd").skip(1) {
            scope.spawn(move || {
                let mut page = [0; BLOCK_SIZE];
                file.read_exact_at(&mut page, 0).unwrap();
                assert_eq!(page, [byte; BLOCK_SIZE]);
            });
        }
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            until("four reads", || recorder.held() == 4);
            client.kill().unwrap();
            if threads == "5" {
                until("the client", || client.try_wait().unwrap().is_some());
            }
            assert_eq!(recorder.held(), 4);
        }));
        recorder.release();
        ended.unwrap();
    });
    assert_eq!(
        client.wait().unwrap().signal(),
        Some(Signal::SIGKILL as i32)
    );
    // The file of the dead reader still works.
    let mut page = [0; BLOCK_SIZE];
    posix_fadvise(&open[0], 0, 0, POSIX_FADV_DONTNEED).unwrap();
    open[0].read_exact_at(&mut page, 0).unwrap();
    assert_eq!(page, [b'a'; BLOCK_SIZE]);
    drop(open);
    fs::write(root.join("a"), "").unwrap();
    mounted.finish();
    let log = recorder.stop();
    log.cut(log.events.len(), 0, &mut Rng::new(1), &image);
    clean(&image);
}

/// A signal comes while the check waits for the device. The check ends after that read,
/// reports nothing, and its lock is gone.
#[test]
#[ignore = "requires FUSE"]
fn a_stopped_check_gives_its_lock_back() {
    let (_dir, image, root) = place(PLAIN);
    let at = files(&image, &root, b"a")[0];
    let recorder = Recorder::start(&image);
    let control = Command::new(FSCK).arg("-n").arg(recorder.image()).output();
    assert_eq!(control.unwrap().status.code(), Some(0));
    // A bitmap block of the group, which every check reads.
    let bitmap = crate::report(&image).groups[0].group.bitmap_start() as usize;
    assert!(recorder.trace().contains(&Op::Read(bitmap)), "{at}");
    recorder.arm(Fault::Hold {
        block: bitmap,
        count: 1,
    });
    let child = Command::new(FSCK)
        .arg("-n")
        .arg(recorder.image())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    until("the read of the check", || recorder.held() == 1);
    assert!(Image::open(recorder.image()).is_err());
    let mount = Command::new(ASTRAFS)
        .arg("mount")
        .arg(recorder.image())
        .arg(&root)
        .arg(crate::OPT_IN)
        .output();
    assert_eq!(mount.unwrap().status.code(), Some(1));
    kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM).unwrap();
    recorder.release();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(32), "{out:?}");
    assert!(out.stdout.is_empty());
    assert_eq!(out.stderr, b"status=cancelled\n");
    drop(Image::open(recorder.image()).unwrap());
    recorder.stop();
}

/// 16 MiB and 17 bytes in one stream, far more than one commit or the cache holds. No block
/// has the contents of another one, so a wrong place or an old block is seen.
#[test]
#[ignore = "requires FUSE"]
fn a_long_dense_stream_has_a_partial_end() {
    const CHUNK: usize = 128 << 10;
    let len = (16_usize << 20) + 17;
    let part = |at: usize| -> Vec<u8> {
        let words = (at / 8..).map(|w| {
            (w as u64)
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                .rotate_left(23)
        });
        let size = CHUNK.min(len - at);
        let mut bytes: Vec<u8> = words
            .take(size.div_ceil(8))
            .flat_map(u64::to_le_bytes)
            .collect();
        bytes.truncate(size);
        bytes
    };
    for mode in MODES {
        let (_dir, image, root) = place(mode);
        fs::remove_file(&image).unwrap();
        format(&image, 6_000, mode);
        let small = ["--cache-mib", "4"];
        let path = root.join("stream");
        let mounted = Mounted::start(&image, &root, &small);
        let mut file = File::create_new(&path).unwrap();
        for at in (0..len).step_by(CHUNK) {
            file.write_all(&part(at)).unwrap();
        }
        file.sync_all().unwrap();
        drop(file);
        mounted.finish();
        let checked = clean(&image);
        assert_eq!(
            checked.groups[0].data_blocks,
            len.div_ceil(BLOCK_SIZE) as u64
        );
        let mounted = Mounted::start(&image, &root, &small);
        let file = File::open(&path).unwrap();
        assert_eq!(file.metadata().unwrap().len(), len as u64);
        for at in (0..len).step_by(CHUNK) {
            let want = part(at);
            // One byte more than there is, at the end.
            let mut got = vec![0; want.len() + usize::from(at + CHUNK >= len)];
            let n = file.read_at(&mut got, at as u64).unwrap();
            assert!(n == want.len() && got[..n] == want, "{at}");
        }
        drop(file);
        mounted.finish();
    }
}

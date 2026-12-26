// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One write or flush of the image fails. From then on the group takes no change,
//! each later write and sync reports the error, and the unmount fails too.

use crate::{
    MODES, Mounted, Rng, clean, format,
    model::{difference, walk},
    recorder::{Fault, Recorder},
    sound,
};
use nix::errno::Errno;
use std::{fs, io, os::unix::fs::FileExt};
use tempfile::tempdir;

fn eio<T: std::fmt::Debug>(result: io::Result<T>) {
    assert_eq!(result.unwrap_err().raw_os_error(), Some(Errno::EIO as i32));
}

fn fault(mode: &[&str], fault: Fault, seed: u64) {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 2_500, mode);
    let recorder = Recorder::start(&image);
    let options = ["--idle-checkpoint", "0"];
    let mounted = Mounted::start(&recorder.image(), &root, &options);
    fs::write(root.join("old"), "old").unwrap();
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join("old"));
    let file = file.unwrap();
    file.sync_all().unwrap();
    let before = walk(&root);
    recorder.arm(fault);
    // One change is one commit, so a later fault fails a later file.
    let mut made = 0;
    while !recorder.fired() {
        let result = fs::write(root.join(format!("new{made}")), "");
        if recorder.fired() {
            eio(result);
        } else {
            result.unwrap();
            made += 1;
        }
    }
    let marks = recorder.len();
    eio(file.write_all_at(b"x", 0));
    eio(file.sync_all());
    eio(file.sync_data());
    eio(file.set_len(0));
    eio(fs::File::open(&root)
        .unwrap_or_else(|_| file.try_clone().unwrap())
        .sync_all());
    eio(fs::create_dir(root.join("dir")));
    eio(fs::remove_file(root.join("old")));
    eio(fs::rename(root.join("old"), root.join("new")));
    assert_eq!(recorder.len(), marks, "a write after the failure");
    drop(file);
    let (code, log) = mounted.stop();
    assert!(code != 0 && log.contains("group 1"), "{log}");
    assert_eq!(recorder.len(), marks, "a write after the failure");

    let log = recorder.stop();
    let mut rng = Rng::new(seed);
    for keep in 0..=4 {
        log.cut(log.events.len(), keep, &mut rng, &image);
        sound(&image);
        let mounted = Mounted::start(&image, &root, &[]);
        let mut found = walk(&root);
        for i in 0..made {
            assert!(
                found.remove(&format!("new{i}")).is_some(),
                "file {i} is lost"
            );
        }
        // The failed one may be there.
        found.remove(&format!("new{made}"));
        assert_eq!(difference(&found, &before), None);
        mounted.finish();
        clean(&image);
    }
}

#[test]
#[ignore = "requires FUSE"]
fn a_failed_write_stops_the_group() {
    for mode in MODES {
        for skip in [0, 1, 3, 6, 40] {
            fault(mode, Fault::Write { skip }, skip as u64);
        }
    }
}

#[test]
#[ignore = "requires FUSE"]
fn a_failed_flush_stops_the_group() {
    for mode in MODES {
        for skip in [0, 1, 2, 9] {
            fault(mode, Fault::Flush { skip }, skip as u64);
        }
    }
}

/// The device cannot read one block of a file. No answer hides that, and the
/// whole image counts as failed until the next mount.
#[test]
#[ignore = "requires FUSE"]
fn a_failed_read_is_an_error() {
    for mode in MODES {
        let dir = tempdir().unwrap();
        let (image, root) = (dir.path().join("image"), dir.path().join("root"));
        fs::create_dir(&root).unwrap();
        format(&image, 2_500, mode);
        let bytes = Rng::new(7).bytes(3 * 4096);
        let mounted = Mounted::start(&image, &root, &[]);
        fs::write(root.join("file"), &bytes).unwrap();
        mounted.finish();
        let blocks = fs::read(&image).unwrap();
        let block = blocks.chunks(4096).position(|b| *b == bytes[4096..8192]);
        let recorder = Recorder::start(&image);
        let mounted = Mounted::start(&recorder.image(), &root, &[]);
        let block = block.unwrap();
        recorder.arm(Fault::Read { block });
        eio(fs::read(root.join("file")));
        eio(fs::write(root.join("new"), ""));
        let (code, log) = mounted.stop();
        assert!(code != 0 && log.contains("group 1"), "{log}");
        recorder.stop();
        let mounted = Mounted::start(&image, &root, &[]);
        assert_eq!(fs::read(root.join("file")).unwrap(), bytes);
        mounted.finish();
        clean(&image);
    }
}

/// The checkpoint of an idle group fails without a request. The next sync tells.
#[test]
#[ignore = "requires FUSE"]
fn a_failed_idle_checkpoint_is_reported() {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 2_500, &[]);
    let recorder = Recorder::start(&image);
    let options = ["--idle-checkpoint", "0.3"];
    let mounted = Mounted::start(&recorder.image(), &root, &options);
    let file = fs::File::create(root.join("file")).unwrap();
    file.write_all_at(b"data", 0).unwrap();
    recorder.arm(Fault::Write { skip: 2 });
    crate::sessions::until("the checkpoint", || recorder.fired());
    // The state is locked until the checkpoint has returned.
    eio(file.sync_all());
    eio(file.write_all_at(b"more", 0));
    drop(file);
    assert_ne!(mounted.stop().0, 0);
    let log = recorder.stop();
    log.cut(log.events.len(), 2, &mut Rng::new(1), &image);
    let mounted = Mounted::start(&image, &root, &[]);
    assert_eq!(fs::read(root.join("file")).unwrap(), b"data");
    mounted.finish();
    clean(&image);
}

/// The idle checkpoint comes once after the last commit, and never without one.
#[test]
#[ignore = "requires FUSE"]
fn an_idle_group_runs_one_checkpoint() {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 2_500, &[]);
    let recorder = Recorder::start(&image);
    let options = ["--idle-checkpoint", "0.2", "--stats"];
    let mounted = Mounted::start(&recorder.image(), &root, &options);
    let quiet = std::time::Duration::from_millis(700);
    std::thread::sleep(quiet);
    let start = recorder.len();
    fs::write(root.join("file"), "x").unwrap();
    let written = recorder.len();
    std::thread::sleep(quiet);
    let done = recorder.len();
    assert_eq!(recorder.writes_and_flushes(written).1, 3, "one checkpoint");
    std::thread::sleep(quiet);
    fs::read(root.join("file")).unwrap();
    assert_eq!(recorder.len(), done);
    let log = mounted.finish();
    assert!(log.contains("idle_checkpoints: 1,"), "{start} {log}");
    drop(recorder);
}

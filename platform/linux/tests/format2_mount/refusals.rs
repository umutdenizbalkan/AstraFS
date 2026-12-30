// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What a mount refuses, what it says, and that it writes nothing then. And the
//! requests that format 2 does not support.

use crate::{ASTRAFS, Mounted, OPT_IN, PLAIN, clean, format};
use astrafs_core::{
    BLOCK_SIZE,
    format2::{fsck::Status, layout::TailSlot},
};
use nix::errno::Errno;
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
    process::Command,
};
use tempfile::tempdir;

/// Run a command that has to fail, and return what it says.
fn refused(args: &[&str], image: &Path, rest: &[&str]) -> String {
    let before = fs::read(image).unwrap();
    let mut command = Command::new(ASTRAFS);
    let out = command.args(args).arg(image).args(rest).output().unwrap();
    assert!(!out.status.success());
    assert!(fs::read(image).unwrap() == before, "the image has changed");
    String::from_utf8(out.stderr).unwrap()
}

#[test]
#[ignore = "requires FUSE"]
fn a_mount_needs_the_opt_in_and_a_volume() {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    let root = root.to_str().unwrap();
    format(&image, 3_000, PLAIN);
    for rest in [&[root][..], &[root, "--writeback"], &[root, "--group", "1"]] {
        let log = refused(&["mount"], &image, rest);
        assert!(log.contains(OPT_IN), "{log}");
    }
    let log = refused(&["mount"], &image, &[root, "--group", "2", OPT_IN]);
    assert!(log.contains("no storage group 2"), "{log}");
    let log = refused(&["mount"], &image, &[root, OPT_IN, "--threads", "0"]);
    assert!(log.contains("threads"), "{log}");
    clean(&image);

    let log = refused(&["format"], &image, &["9000", OPT_IN]);
    assert!(log.contains("exists"), "{log}");
    // No image is left behind.
    let small = dir.path().join("small");
    let made = Command::new(ASTRAFS)
        .arg("format")
        .arg(&small)
        .args(["100", OPT_IN])
        .output();
    assert!(!made.unwrap().status.success() && !small.exists());
}

/// Other versions, pairs of versions, blank and damaged headers: the same cases as offline.
/// The device has its counters in the simulator tests. Here the bytes, the time of the last
/// write and the directory show that nothing has happened.
#[test]
#[ignore = "requires FUSE"]
fn no_foreign_or_mixed_volume_is_mounted() {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    let at = root.to_str().unwrap();
    let device = root.metadata().unwrap().dev();
    let all = crate::cases::cases();
    for case in &all {
        fs::write(&image, &case.image).unwrap();
        let time = image.metadata().unwrap().modified().unwrap();
        for options in [
            &[at, OPT_IN][..],
            &[at, "--group", "1", OPT_IN],
            &["--groups", "1", at, OPT_IN],
        ] {
            let log = refused(&["mount"], &image, options);
            assert!(log.contains(&case.mount), "{}: {log}", case.name);
        }
        assert_eq!(image.metadata().unwrap().modified().unwrap(), time);
        assert_eq!(root.metadata().unwrap().dev(), device);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    }
    println!("REFUSED,mounts={}", 3 * all.len());
    // A volume of this user without a foreign copy, and with one copy that is damaged.
    fs::remove_file(&image).unwrap();
    format(&image, 3_000, PLAIN);
    let good = fs::read(&image).unwrap();
    let mut half = good.clone();
    half[99] ^= 1;
    for (bytes, warned) in [(good, false), (half, true)] {
        fs::write(&image, bytes).unwrap();
        let mounted = Mounted::start(&image, &root, &[]);
        fs::write(root.join("file"), "x").unwrap();
        let log = mounted.finish();
        assert_eq!(log.contains("one header copy is damaged"), warned, "{log}");
        let checked = crate::report(&image);
        let status = [Status::Clean, Status::Degraded][usize::from(warned)];
        assert_eq!(checked.report.status(), status);
        assert_eq!(checked.groups[0].files, 1);
    }
}

#[test]
#[ignore = "requires FUSE"]
fn a_refused_recovery_writes_nothing() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("image");
    let roots = [dir.path().join("a"), dir.path().join("b")];
    for root in &roots {
        fs::create_dir(root).unwrap();
    }
    format(&image, 6_000, &["--groups", "2"]);
    let pairs = [(1, &*roots[0]), (2, &*roots[1])];
    let mounted = Mounted::groups(&image, &pairs, &["--idle-checkpoint", "0"]);
    for root in &roots {
        fs::write(root.join("file"), "x").unwrap();
    }
    mounted.kill();
    // Both groups have a replay. The second one has no valid tail any more.
    let checked = crate::report(&image);
    assert_eq!(checked.report.pending, 2);
    let group = checked.groups[1].group;
    let file = OpenOptions::new().write(true).open(&image).unwrap();
    for slot in [TailSlot::A, TailSlot::B] {
        for slot in slot.copies() {
            let at = group.tail_address(slot) * BLOCK_SIZE as u64;
            file.write_all_at(&[0xff], at + 100).unwrap();
        }
    }
    drop(file);
    let (a, b) = (roots[0].to_str().unwrap(), roots[1].to_str().unwrap());
    // Alone and as the first one, it is all that the mount has touched.
    let first = ["--groups", "2", b, "1", a, OPT_IN];
    for (rest, args) in [
        (" Not examined: group 1.", &first[..]),
        ("", &[b, "--group", "2", OPT_IN][..]),
    ] {
        let log = refused(&["mount"], &image, args);
        for part in [
            "group 2: recovery refuses: no journal tail is valid (",
            &format!("). Nothing was written.{rest} No group is mounted. Run `astrafs check"),
        ] {
            assert!(log.contains(part), "{part}: {log}");
        }
    }
    // Only group 1 is still sound enough to count.
    assert_eq!(crate::report(&image).report.pending, 1);
    // Behind another group it leaves that one recovered. See `recovery` for the rest.
    let before = fs::read(&image).unwrap();
    let out = Command::new(ASTRAFS)
        .args(["mount".as_ref(), image.as_os_str()])
        .args(["--groups", "1", a, "2", b, OPT_IN])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let log = String::from_utf8(out.stderr).unwrap();
    assert!(!log.contains("Nothing was written."), "{log}");
    assert!(
        log.contains("Nothing was written to this group. Recovered before and complete: group 1.")
    );
    let after = fs::read(&image).unwrap();
    let second = group.start() as usize * BLOCK_SIZE..group.end() as usize * BLOCK_SIZE;
    assert!(before[second.clone()] == after[second]);
    let checked = crate::report(&image);
    assert_eq!(checked.report.pending, 0);
    // The other group is usable alone.
    let one = Mounted::groups(&image, &pairs[..1], &[]);
    assert_eq!(fs::read(roots[0].join("file")).unwrap(), b"x");
    one.finish();
}

#[test]
#[ignore = "requires FUSE"]
fn a_mount_locks_the_image() {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    let other = dir.path().join("other");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&other).unwrap();
    format(&image, 3_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    refused(&["mount"], &image, &[other.to_str().unwrap(), OPT_IN]);
    refused(&["check"], &image, &[]);
    mounted.finish();
    clean(&image);
}

#[test]
#[ignore = "requires FUSE"]
fn unsupported_requests() {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 3_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    let path = root.join("file");
    fs::write(&path, "text").unwrap();
    let before = path.metadata().unwrap();
    let code = |r: std::io::Result<()>| Errno::from_raw(r.unwrap_err().raw_os_error().unwrap());
    let file = File::options().write(true).open(&path).unwrap();
    use nix::fcntl::{FallocateFlags, fallocate};
    for mode in [
        FallocateFlags::empty(),
        FallocateFlags::FALLOC_FL_ZERO_RANGE,
    ] {
        assert_eq!(fallocate(&file, mode, 0, 4096), Err(Errno::EOPNOTSUPP));
    }
    let exchange = nix::fcntl::RenameFlags::RENAME_EXCHANGE;
    let cwd = nix::fcntl::AT_FDCWD;
    fs::write(root.join("two"), "").unwrap();
    assert_eq!(
        nix::fcntl::renameat2(cwd, &path, cwd, &root.join("two"), exchange),
        Err(Errno::EOPNOTSUPP)
    );
    let long = "n".repeat(256);
    assert_eq!(code(fs::write(root.join(&long), "")), Errno::ENAMETOOLONG);
    fs::write(root.join(&long[1..]), "").unwrap();
    assert_eq!(code(fs::hard_link(&root, root.join("dir"))), Errno::EPERM);
    let after = path.metadata().unwrap();
    assert_eq!(before.permissions(), after.permissions());
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
    drop(file);
    mounted.finish();
    clean(&image);
}

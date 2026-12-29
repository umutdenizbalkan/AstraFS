// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Owners, permissions, times and file types on a real mount (AFS-POSIX1). Each test holds
//! for an ordinary user and for the superuser, and says where the two differ. The image is
//! then read by a decoder of its own.

use crate::{
    DIGESTS, MODES, Mounted, PLAIN, Rng, clean, format,
    raw::{Raw, all_shown, place_of, records, same, shown},
    recorder::{Fault, Recorder},
    seeds, sound,
};
use astrafs_core::format2::mkfs::{self, Integrity, MkfsConfig};
use astrafs_linux::Image;
use nix::{
    errno::Errno,
    fcntl::{AT_FDCWD, OFlag},
    sys::{
        stat::{Mode, SFlag, UtimensatFlags, futimens, makedev, mknod, utimensat},
        time::TimeSpec,
    },
    unistd::{Gid, Uid, getegid, geteuid, getgroups, mkfifo, setfsgid, setfsuid},
};
use std::{
    fs::{self, DirBuilder, File, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::unix::{
        fs::{
            DirBuilderExt, FileExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
            chown, fchown, lchown, symlink,
        },
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::{TempDir, tempdir};

const OMIT: TimeSpec = TimeSpec::UTIME_OMIT;
const NOW: TimeSpec = TimeSpec::UTIME_NOW;

/// The guard for shared mappings of the HARDEN5 tests, over three pages here.
#[allow(dead_code)]
#[path = "../mounted/mapping.rs"]
mod mapping;
const MARK: usize = 10;
const SECOND: usize = 5_000;
const SHORT: usize = 9_000;
const TAIL: usize = 12_000;
const LEN: usize = 3 * 4096;

fn is_root() -> bool {
    geteuid().is_root()
}

fn me() -> (u32, u32) {
    (geteuid().as_raw(), getegid().as_raw())
}

/// Image and root in a fresh directory.
fn place() -> (TempDir, PathBuf, PathBuf) {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    (dir, image, root)
}

fn errno<T>(result: io::Result<T>) -> Errno {
    match result {
        Ok(_) => panic!("no error"),
        Err(e) => Errno::from_raw(e.raw_os_error().unwrap()),
    }
}

fn chmod(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, Permissions::from_mode(mode))
}

fn mode(path: &Path) -> u32 {
    path.symlink_metadata().unwrap().mode()
}

fn at(seconds: i64, nanoseconds: i64) -> TimeSpec {
    TimeSpec::new(seconds, nanoseconds)
}

fn utimes(path: &Path, atime: TimeSpec, mtime: TimeSpec) -> Result<(), Errno> {
    let flag = UtimensatFlags::NoFollowSymlink;
    utimensat(AT_FDCWD, path, &atime, &mtime, flag)
}

/// Run in a shell, because a umask belongs to the whole process.
fn shell(dir: &Path, script: &str) {
    let mut command = Command::new("sh");
    let out = command.args(["-ec", script]).current_dir(dir).output();
    let out = out.unwrap();
    assert!(out.status.success(), "{script}: {out:?}");
}

/// The umask of this process, which nobody changes.
fn umask() -> u32 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find_map(|l| l.strip_prefix("Umask:"));
    u32::from_str_radix(line.unwrap().trim(), 8).unwrap()
}

/// Damage in the inodes of one group. Those of the other change as before.
#[test]
#[ignore = "requires FUSE"]
fn a_damaged_group_and_a_healthy_one() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("image");
    let roots = ["one", "two"].map(|n| dir.path().join(n));
    roots.iter().for_each(|r| fs::create_dir(r).unwrap());
    format(&image, 6_000, &["--groups", "2"]);
    let pairs = [(1, &*roots[0]), (2, &*roots[1])];
    let name = |i: u32| format!("f{i}");
    let mounted = Mounted::groups(&image, &pairs, &[]);
    for i in 0..40 {
        roots
            .iter()
            .for_each(|r| drop(File::create(r.join(name(i))).unwrap()));
    }
    let last = shown(&roots[0].join(name(39))).0;
    mounted.finish();
    // The leaf of the root is another one, so the group can be mounted.
    let (block, offset) = place_of(&image, last);
    assert_ne!(block, place_of(&image, 1).0);
    let file = OpenOptions::new().read(true).write(true).open(&image);
    let file = file.unwrap();
    let mut byte = [0];
    let at = block * 4096 + offset as u64 + 24;
    file.read_exact_at(&mut byte, at).unwrap();
    file.write_all_at(&[byte[0] ^ 1], at).unwrap();
    let before = bytes_of(&image, block);

    let mounted = Mounted::groups(&image, &pairs, &[]);
    assert_eq!(errno(chmod(&roots[0].join(name(39)), 0o600)), Errno::EIO);
    for i in 0..40 {
        let path = roots[1].join(name(i));
        chmod(&path, 0o600 + i % 8).unwrap();
        utimes(&path, at_second(i), OMIT).unwrap();
        assert_eq!(mode(&path), 0o100_600 + i % 8);
    }
    mounted.kill();
    // The damaged group never got another version of that leaf.
    assert_eq!(bytes_of(&image, block), before);
    let mounted = Mounted::groups(&image, &pairs[1..], &[]);
    for i in 0..40 {
        let r = shown(&roots[1].join(name(i))).1;
        assert_eq!((r.mode, r.times[0]), (0o100_600 + i % 8, (i.into(), 7)));
    }
    mounted.finish();
}

fn at_second(i: u32) -> TimeSpec {
    at(i.into(), 7)
}

fn bytes_of(image: &Path, block: u64) -> Vec<u8> {
    let mut bytes = vec![0; 4096];
    File::open(image)
        .unwrap()
        .read_exact_at(&mut bytes, block * 4096)
        .unwrap();
    bytes
}

/// The first case of all: whoever formats an image can use the root of each group.
#[test]
#[ignore = "requires FUSE"]
fn a_new_image_belongs_to_its_maker() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("image");
    let roots = ["one", "two"].map(|n| dir.path().join(n));
    roots.iter().for_each(|r| fs::create_dir(r).unwrap());
    format(&image, 6_000, &["--groups", "2"]);
    for group in records(&image) {
        let r = &group[&1];
        assert_eq!((group.len(), r.mode), (1, 0o040_755));
        assert_eq!((r.uid, r.gid), me());
    }
    let pairs = [(1, &*roots[0]), (2, &*roots[1])];
    for round in 0..3 {
        let mounted = Mounted::groups(&image, &pairs, &[]);
        for root in &roots {
            let r = shown(root).1;
            assert_eq!((r.mode, r.uid, r.gid), (0o040_755, me().0, me().1));
            for i in 0..round {
                assert_eq!(fs::read(root.join(format!("{i}"))).unwrap(), [i; 9]);
            }
            fs::write(root.join(format!("{round}")), [round; 9]).unwrap();
            let r = shown(&root.join(format!("{round}"))).1;
            assert_eq!((r.uid, r.gid, r.links), (me().0, me().1, 1));
        }
        // The next round recovers from what the image has at this moment.
        if round == 1 {
            mounted.kill();
            sound(&image);
        } else {
            mounted.finish();
            clean(&image);
        }
    }
}

/// An image from before AFS-POSIX1 with its real 0:0 root, or for the superuser one that
/// belongs to somebody else.
fn foreign(image: &Path) -> (u32, u32) {
    let owner = if is_root() { (4_242, 4_243) } else { (0, 0) };
    let blocks = 3_000;
    let mut file = Image::create(image, blocks).unwrap();
    let config = MkfsConfig {
        blocks,
        groups: 1,
        journal: 512,
        volume_id: [1; 16],
        hash_key: [2; 16],
        label: [0; 64],
        integrity: Integrity::Off,
        uid: owner.0,
        gid: owner.1,
        time: Default::default(),
    };
    mkfs::format(&mut file, &config).unwrap();
    owner
}

/// A mount shows the stored owner and changes nothing about it. For an ordinary user the
/// root is then read-only, and only the superuser can hand it over.
#[test]
#[ignore = "requires FUSE"]
fn an_old_image_keeps_its_owner() {
    let (_dir, image, root) = place();
    let owner = foreign(&image);
    let before = records(&image)[0][&1].clone();
    let mounted = Mounted::start(&image, &root, &[]);
    let r = shown(&root).1;
    assert_eq!((r.mode, r.uid, r.gid), (0o040_755, owner.0, owner.1));
    assert_eq!(r.times, [(0, 0); 3]);
    if !is_root() {
        assert_eq!(errno(fs::write(root.join("file"), "")), Errno::EACCES);
        assert_eq!(errno(fs::create_dir(root.join("dir"))), Errno::EACCES);
        let user = me();
        let taken = chown(&root, Some(user.0), Some(user.1));
        assert_eq!(errno(taken), Errno::EPERM);
        assert_eq!(errno(chmod(&root, 0o777)), Errno::EPERM);
        assert_eq!(utimes(&root, at(1, 1), at(1, 1)), Err(Errno::EPERM));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    }
    mounted.finish();
    clean(&image);
    assert_eq!(records(&image)[0][&1], before, "a mount claims nothing");
    if is_root() {
        // The remedy: the owner of the mount is the superuser, for this one change.
        let mounted = Mounted::start(&image, &root, &[]);
        chown(&root, Some(1_000), Some(1_001)).unwrap();
        mounted.finish();
        let after = records(&image)[0][&1].clone();
        let want = Raw {
            uid: 1_000,
            gid: 1_001,
            change: before.change + 1,
            times: [before.times[0], before.times[1], after.times[2]],
            ..before
        };
        assert_eq!(after, want);
        clean(&image);
    }
}

/// The umask counts once. A mode of zero stays zero, and so does an explicit one.
#[test]
#[ignore = "requires FUSE"]
fn modes_of_new_inodes() {
    let (_dir, image, root) = place();
    format(&image, 3_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    let mut want = Vec::new();
    for mask in [0o022, 0o027, 0o077] {
        let (f, d, p) = (
            format!("f{mask:o}"),
            format!("d{mask:o}"),
            format!("p{mask:o}"),
        );
        shell(
            &root,
            &format!("umask {mask:o}; : >{f}; mkdir {d}; mkfifo {p}"),
        );
        want.push((f, 0o100_666 & !mask));
        want.push((d, 0o040_777 & !mask));
        want.push((p, 0o010_666 & !mask));
    }
    let mask = umask();
    for bits in [0, 0o111, 0o755, 0o777, 0o4755, 0o1000] {
        let (f, d) = (format!("open{bits:o}"), format!("dir{bits:o}"));
        let mut open = OpenOptions::new();
        let open = open.write(true).create_new(true).mode(bits);
        // The mode is for later opens. This one may write.
        let mut file = open.open(root.join(&f)).unwrap();
        file.write_all(b"").unwrap();
        DirBuilder::new().mode(bits).create(root.join(&d)).unwrap();
        want.push((f, 0o100_000 | bits & !mask));
        // The kernel takes only the permissions and the sticky bit for a directory.
        want.push((d, 0o040_000 | bits & !mask & 0o1777));
    }
    for (name, mode_) in &want {
        let r = shown(&root.join(name)).1;
        assert_eq!((r.mode, r.uid, r.gid), (*mode_, me().0, me().1), "{name}");
    }
    // A symlink has no umask.
    symlink("x", root.join("link")).unwrap();
    assert_eq!(mode(&root.join("link")), 0o120_777);
    let seen = all_shown(&root);
    mounted.finish();
    same(&seen, &records(&image)[0]);
    clean(&image);
}

/// A directory with the set-group-ID bit hands on its group, and to directories the bit.
#[test]
#[ignore = "requires FUSE"]
fn a_directory_with_a_group_of_its_own() {
    let (_dir, image, root) = place();
    format(&image, 3_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    let own = me().1;
    let mut others = getgroups().unwrap().into_iter().map(|g| g.as_raw());
    let other = if is_root() {
        Some(4_242)
    } else {
        others.find(|g| *g != own)
    };
    // A user of one group only cannot give a directory away. The unit test of the rule
    // does not need one.
    println!("GROUP,own={own},other={other:?}");
    let group = other.unwrap_or(own);
    let dir = root.join("dir");
    fs::create_dir(&dir).unwrap();
    chown(&dir, None, Some(group)).unwrap();
    chmod(&dir, 0o2770).unwrap();
    assert_eq!(mode(&dir), 0o042_770);
    shell(
        &dir,
        "umask 027; : >file; mkdir sub; mkfifo fifo; ln -s x link; mkdir sub/sub",
    );
    let seen = |name: &str| {
        let r = shown(&dir.join(name)).1;
        (r.mode, r.uid, r.gid)
    };
    let uid = me().0;
    assert_eq!(seen("file"), (0o100_640, uid, group));
    assert_eq!(seen("sub"), (0o042_750, uid, group));
    assert_eq!(seen("sub/sub"), (0o042_750, uid, group));
    assert_eq!(seen("fifo"), (0o010_640, uid, group));
    assert_eq!(seen("link"), (0o120_777, uid, group));
    // Without the bit it is the group of the process again.
    chmod(&dir, 0o770).unwrap();
    shell(&dir, "umask 027; : >after");
    assert_eq!(seen("after"), (0o100_640, uid, own));
    mounted.finish();
    clean(&image);
}

/// Who may do what, and that a refusal changes nothing.
#[test]
#[ignore = "requires FUSE"]
fn permissions_decide() {
    let (_dir, image, root) = place();
    format(&image, 3_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    let (file, dir) = (root.join("file"), root.join("dir"));
    fs::write(&file, "text").unwrap();
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("inner"), "inner").unwrap();
    fs::hard_link(&file, dir.join("same")).unwrap();
    let writer = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&file)
        .unwrap();

    // The mode belongs to the inode, not to one of its names. Who has it open keeps that.
    chmod(&dir.join("same"), 0o400).unwrap();
    assert_eq!(mode(&file), 0o100_400);
    writer.write_all_at(b"TEXT", 0).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"TEXT");
    let write = || OpenOptions::new().write(true).open(&file);
    chmod(&file, 0).unwrap();
    if is_root() {
        write().unwrap();
        File::open(&file).unwrap();
    } else {
        assert_eq!(errno(write()), Errno::EACCES);
        assert_eq!(errno(File::open(&file)), Errno::EACCES);
        assert_eq!(errno(File::create(&file)), Errno::EACCES);
    }
    writer.write_all_at(b"next", 0).unwrap();
    assert_eq!(shown(&file).1.size, 4);

    // A directory: `x` finds names, `r` lists them, `w` with `x` changes them.
    if !is_root() {
        chmod(&dir, 0o600).unwrap();
        assert_eq!(errno(File::open(dir.join("inner"))), Errno::EACCES);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        chmod(&dir, 0o100).unwrap();
        assert_eq!(fs::read(dir.join("inner")).unwrap(), b"inner");
        assert_eq!(errno(fs::read_dir(&dir)), Errno::EACCES);
        chmod(&dir, 0o500).unwrap();
        assert_eq!(errno(fs::remove_file(dir.join("inner"))), Errno::EACCES);
        assert_eq!(errno(fs::write(dir.join("new"), "")), Errno::EACCES);
        let moved = fs::rename(dir.join("inner"), root.join("inner"));
        assert_eq!(errno(moved), Errno::EACCES);

        // Nobody gives a file away, or takes a group that is not theirs.
        let before = shown(&file);
        for (uid, gid) in [(Some(0), None), (None, Some(0)), (Some(4_242), Some(4_242))] {
            assert_eq!(errno(chown(&file, uid, gid)), Errno::EPERM);
            assert_eq!(errno(fchown(&writer, uid, gid)), Errno::EPERM);
        }
        assert_eq!(shown(&file), before);
        chmod(&dir, 0o700).unwrap();
        // The set-group-ID bit needs a member of the group. Here it is one.
        chmod(&file, 0o2700).unwrap();
        assert_eq!(mode(&file), 0o102_700);
    }
    // An owner that stays the same is still a change, and both left out are none.
    let before = shown(&file).1;
    thread::sleep(Duration::from_millis(20));
    chown(&file, None, None).unwrap();
    assert_eq!(shown(&file).1, before);
    chown(&file, Some(me().0), Some(me().1)).unwrap();
    let after = shown(&file).1;
    assert!(after.times[2] > before.times[2]);
    assert_eq!(after.times[..2], before.times[..2]);

    // A sticky directory is no obstacle to its owner.
    chmod(&dir, 0o1777).unwrap();
    assert_eq!(mode(&dir), 0o041_777);
    fs::rename(dir.join("inner"), dir.join("moved")).unwrap();
    fs::remove_file(dir.join("moved")).unwrap();
    drop(writer);
    let seen = all_shown(&root);
    mounted.finish();
    same(&seen, &records(&image)[0]);
    clean(&image);
}

/// The superuser can make what an ordinary owner of a mount never meets: files of others.
/// The kernel then judges by the stored owner. Nobody else reaches the mount at all.
#[test]
#[ignore = "requires FUSE"]
fn nobody_else_reaches_the_mount() {
    let (dir, image, root) = place();
    format(&image, 3_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    fs::write(root.join("open"), "x").unwrap();
    chmod(&root.join("open"), 0o777).unwrap();
    if is_root() {
        fs::set_permissions(dir.path(), Permissions::from_mode(0o755)).unwrap();
        use std::os::unix::process::CommandExt;
        let path = root.join("open");
        let out = Command::new("cat")
            .arg(&path)
            .uid(65_534)
            .gid(65_534)
            .output();
        let out = out.unwrap();
        // From the restriction of the mount, although each mode allows it.
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && log.contains("Permission denied"),
            "{log}"
        );
        chown(&path, Some(7), Some(8)).unwrap();
        assert_eq!((shown(&path).1.uid, shown(&path).1.gid), (7, 8));
    } else {
        let options = fs::read_to_string("/proc/self/mountinfo").unwrap();
        let line = options.lines().find(|l| l.contains(root.to_str().unwrap()));
        let line = line.unwrap();
        for option in [
            "nosuid",
            "nodev",
            "noexec",
            "noatime",
            "default_permissions",
        ] {
            assert!(line.contains(option), "{line}");
        }
        assert!(!line.contains("allow_other"), "{line}");
    }
    mounted.finish();
    clean(&image);
}

/// The owner of a new inode comes with the request. The kernel sends the file system IDs of
/// the thread, and lets the mounting user in by the other IDs. So the superuser can create
/// with another group. A request with another user passes the kernel, and `fuser` refuses it:
/// without `allow_other` no other user gets to the server.
#[test]
#[ignore = "requires FUSE"]
fn the_request_names_the_owner() {
    if !is_root() {
        return;
    }
    let (dir, image, root) = place();
    chmod(dir.path(), 0o755).unwrap();
    format(&image, 3_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    let open = root.join("open");
    fs::create_dir(&open).unwrap();
    chmod(&open, 0o777).unwrap();
    let before = shown(&open);
    let other = |uid: u32, gid: u32, run: &(dyn Fn() + Sync)| {
        thread::scope(|scope| {
            let thread = scope.spawn(|| {
                setfsgid(Gid::from_raw(gid));
                setfsuid(Uid::from_raw(uid));
                run();
            });
            thread.join().unwrap();
        });
    };
    other(1_234, 4_242, &|| {
        assert_eq!(errno(open.join("no").symlink_metadata()), Errno::EACCES);
        assert_eq!(errno(File::create(open.join("no"))), Errno::EACCES);
    });
    assert_eq!(shown(&open), before);
    let names = ["file", "directory", "fifo", "link"];
    other(0, 4_242, &|| {
        File::create(open.join("file")).unwrap();
        fs::create_dir(open.join("directory")).unwrap();
        mkfifo(&open.join("fifo"), Mode::S_IRUSR).unwrap();
        symlink("x", open.join("link")).unwrap();
    });
    File::create(open.join("mine")).unwrap();
    let check = || {
        for name in names {
            let r = shown(&open.join(name)).1;
            assert_eq!((r.uid, r.gid), (0, 4_242), "{name}");
        }
        assert_eq!(shown(&open.join("mine")).1.gid, me().1);
    };
    check();
    mounted.kill();
    let mounted = Mounted::start(&image, &root, &[]);
    check();
    let now = all_shown(&root);
    mounted.finish();
    clean(&image);
    same(&now, &records(&image)[0]);
}

/// The kernel works out which set-ID bits go, and each time the whole answer arrives.
#[test]
#[ignore = "requires FUSE"]
fn set_id_bits_go_with_changes() {
    let (_dir, image, root) = place();
    format(&image, 3_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    let path = root.join("file");
    fs::write(&path, vec![1; 9_000]).unwrap();
    type Change = fn(&Path) -> io::Result<()>;
    // The superuser keeps the bits, except with a new owner.
    let changes: [(&str, bool, Change); 5] = [
        ("write", true, |p| {
            OpenOptions::new().write(true).open(p)?.write_all(b"new")
        }),
        ("truncate", true, |p| {
            OpenOptions::new().write(true).open(p)?.set_len(5_000)
        }),
        ("open and truncate", true, |p| File::create(p).map(drop)),
        ("chown", false, |p| chown(p, Some(me().0), None)),
        ("chgrp", false, |p| chown(p, None, Some(me().1))),
    ];
    for (what, by_contents, change) in changes {
        // Without group execute the group bit means something else, and it stays with
        // a new owner. A member of the group keeps it with a write too.
        for (from, to) in [(0o6777, 0o777), (0o4711, 0o711), (0o755, 0o755)] {
            chmod(&path, from).unwrap();
            let before = shown(&path).1;
            thread::sleep(Duration::from_millis(5));
            change(&path).unwrap();
            let after = shown(&path).1;
            let to = if is_root() && by_contents { from } else { to };
            assert_eq!(after.mode, 0o100_000 | to, "{what} of {from:o}");
            assert_eq!(after.times[0], before.times[0]);
            assert!(after.times[2] > before.times[2], "{what}");
            assert_eq!(after.times[1] > before.times[1], by_contents, "{what}");
        }
    }
    let seen = all_shown(&root);
    mounted.finish();
    same(&seen, &records(&image)[0]);
    clean(&image);
}

/// Every time that a caller can name comes back as it was, now and after a restart.
#[test]
#[ignore = "requires FUSE"]
fn times_as_they_were_given() {
    let (_dir, image, root) = place();
    format(&image, 3_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    let times = [
        (0, 0),
        (0, 1),
        (1, 999_999_999),
        // Half a second before 1970, and one with a whole second.
        (-1, 500_000_000),
        (-1, 0),
        (-2_208_988_800, 123_456_789),
        // On both sides of 2038 and of 2446, where other formats end.
        (2_147_483_647, 999_999_999),
        (2_147_483_648, 1),
        (15_032_385_536, 7),
        (i64::MAX - 1, 999_999_999),
        // The kernel has no parts of the first and of the last second.
        (i64::MAX, 0),
        (i64::MIN, 0),
    ];
    for (i, (seconds, nanoseconds)) in times.into_iter().enumerate() {
        let path = root.join(format!("{i}"));
        fs::write(&path, "x").unwrap();
        let other = times[(i + 1) % times.len()];
        utimes(&path, at(seconds, nanoseconds), at(other.0, other.1)).unwrap();
        let r = shown(&path).1;
        assert_eq!(r.times[..2], [(seconds, nanoseconds), other]);
        assert!(r.times[2] > r.birth, "the change time is now");
    }
    let path = root.join("0");
    let file = OpenOptions::new().write(true).open(&path).unwrap();
    let step = |atime, mtime| {
        thread::sleep(Duration::from_millis(5));
        let before = shown(&path).1;
        futimens(&file, &atime, &mtime).unwrap();
        (before, shown(&path).1)
    };
    // One of both left out keeps its value and its nanoseconds.
    let (before, after) = step(OMIT, at(77, 78));
    assert_eq!(after.times[..2], [before.times[0], (77, 78)]);
    assert!(after.times[2] > before.times[2]);
    let (before, after) = step(at(-5, 6), OMIT);
    assert_eq!(after.times[..2], [(-5, 6), before.times[1]]);
    // The old value again is a change. Nothing at all is none.
    let (before, after) = step(at(-5, 6), at(77, 78));
    assert_eq!(after.times[..2], before.times[..2]);
    assert!(after.times[2] > before.times[2]);
    let (before, after) = step(OMIT, OMIT);
    assert_eq!(after, before);
    // Now, and backward again.
    let clock = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let (_, after) = step(NOW, NOW);
    assert!(after.times[0].0 >= clock.as_secs() as i64);
    assert_eq!(after.times[0], after.times[1]);
    assert_eq!(after.times[1], after.times[2], "one moment for one request");
    let (_, after) = step(at(1, 2), at(3, 4));
    assert_eq!(after.times[..2], [(1, 2), (3, 4)]);
    // Reading changes no time.
    assert_eq!(fs::read(&path).unwrap(), b"x");
    assert_eq!(fs::read_dir(&root).unwrap().count(), times.len());
    assert_eq!(shown(&path).1, after);
    let wrong = futimens(&file, &at(0, 1_000_000_000), &OMIT);
    assert_eq!(wrong, Err(Errno::EINVAL));
    assert_eq!(shown(&path).1, after);
    let seen = all_shown(&root);
    drop(file);
    mounted.kill();
    // From the bytes of the device alone, and then from the homes.
    let mounted = Mounted::start(&image, &root, &[]);
    assert_eq!(all_shown(&root), seen);
    mounted.finish();
    same(&seen, &records(&image)[0]);
    clean(&image);
}

/// The table of the times in `doc/posix1.md`, as an application sees it.
#[test]
#[ignore = "requires FUSE"]
fn times_of_each_operation() {
    let (_dir, image, root) = place();
    format(&image, 6_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    let (d, e) = (root.join("d"), root.join("e"));
    fs::create_dir(&d).unwrap();
    fs::create_dir(&e).unwrap();
    let f = d.join("f");
    fs::write(&f, vec![1; 9_000]).unwrap();
    fs::write(e.join("victim"), "").unwrap();
    fs::hard_link(e.join("victim"), root.join("kept")).unwrap();
    let file = OpenOptions::new().read(true).write(true).open(&f).unwrap();
    /// Which times of an inode move: none, the change time, both.
    const NONE: (bool, bool) = (false, false);
    const CTIME: (bool, bool) = (false, true);
    const BOTH: (bool, bool) = (true, true);
    type Moves = (bool, bool);
    let check = |what: &str, want: [Moves; 4], act: &dyn Fn()| {
        let watched = [&d, &e, &root.join("kept")];
        let look = || {
            let of = |r: Raw| (r.times, r.birth);
            let inode = |m: fs::Metadata| {
                let times = [
                    (m.atime(), m.atime_nsec()),
                    (m.mtime(), m.mtime_nsec()),
                    (m.ctime(), m.ctime_nsec()),
                ];
                (times, (0, 0))
            };
            let [d, e, kept] = watched.map(|p| of(shown(p).1));
            [d, e, inode(file.metadata().unwrap()), kept]
        };
        let before = look();
        thread::sleep(Duration::from_millis(3));
        act();
        let after = look();
        for i in 0..4 {
            let who = ["d", "e", "the file", "the replaced file"][i];
            let (old, new) = (before[i], after[i]);
            assert_eq!(new.0[0], old.0[0], "{what}: access time of {who}");
            assert_eq!(new.1, old.1, "{what}: birth time of {who}");
            let moved = (new.0[1] > old.0[1], new.0[2] > old.0[2]);
            assert_eq!(moved, want[i], "{what}: {who}");
            assert!(moved.0 || new.0[1] == old.0[1], "{what}: {who}");
        }
    };
    // Directory d, directory e, the open file, the file that a rename replaces.
    let write = || file.write_all_at(b"xy", 4_000).unwrap();
    check("write", [NONE, NONE, BOTH, NONE], &write);
    let read = || assert_eq!(fs::read(&f).unwrap().len(), 9_000);
    check("read", [NONE; 4], &read);
    check("list", [NONE; 4], &|| {
        assert_eq!(fs::read_dir(&d).unwrap().count(), 1)
    });
    check("truncate", [NONE, NONE, BOTH, NONE], &|| {
        file.set_len(8_000).unwrap()
    });
    check("ftruncate, equal", [NONE, NONE, BOTH, NONE], &|| {
        file.set_len(8_000).unwrap();
    });
    check("truncate, equal", [NONE; 4], &|| {
        nix::unistd::truncate(&f, 8_000).unwrap();
    });
    check("punch", [NONE, NONE, BOTH, NONE], &|| {
        use nix::fcntl::{FallocateFlags, fallocate};
        let mode = FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE;
        fallocate(&file, mode, 0, 4_096).unwrap();
    });
    check("chmod", [NONE, NONE, CTIME, NONE], &|| {
        chmod(&f, 0o600).unwrap()
    });
    check("chown", [NONE, NONE, CTIME, NONE], &|| {
        chown(&f, Some(me().0), None).unwrap();
    });
    check("link", [NONE, BOTH, CTIME, NONE], &|| {
        fs::hard_link(&f, e.join("l")).unwrap();
    });
    check("unlink", [NONE, BOTH, CTIME, NONE], &|| {
        fs::remove_file(e.join("l")).unwrap();
    });
    check("create", [NONE, BOTH, NONE, NONE], &|| {
        File::create_new(e.join("new")).unwrap();
    });
    check("mkdir", [NONE, BOTH, NONE, NONE], &|| {
        fs::create_dir(e.join("sub")).unwrap();
    });
    check("mkdir below", [NONE; 4], &|| {
        fs::create_dir(e.join("sub/sub")).unwrap();
    });
    check("mknod", [NONE, BOTH, NONE, NONE], &|| {
        mkfifo(&e.join("fifo"), Mode::S_IRWXU).unwrap();
    });
    check("symlink", [NONE, BOTH, NONE, NONE], &|| {
        symlink("x", e.join("link")).unwrap();
    });
    check("rename", [BOTH, NONE, CTIME, NONE], &|| {
        fs::rename(&f, d.join("g")).unwrap();
    });
    check("rename and replace", [BOTH, BOTH, CTIME, CTIME], &|| {
        fs::rename(d.join("g"), e.join("victim")).unwrap();
    });
    check("unlink the last name", [NONE, BOTH, CTIME, NONE], &|| {
        fs::remove_file(e.join("victim")).unwrap();
    });
    // Nobody sees a mapped write before it is written back.
    file.set_len(LEN as u64).unwrap();
    check("mapped write", [NONE, NONE, BOTH, NONE], &|| {
        let map = mapping::Mapping::dirty(&file).unwrap();
        map.sync().unwrap();
        drop(map);
        file.sync_all().unwrap();
    });
    drop(file);
    let seen = all_shown(&root);
    mounted.finish();
    same(&seen, &records(&image)[0]);
    clean(&image);
}

/// An inode without a name goes on as long as somebody has it open.
#[test]
#[ignore = "requires FUSE"]
fn a_file_without_a_name() {
    let (_dir, image, root) = place();
    format(&image, 3_000, DIGESTS);
    let mounted = Mounted::start(&image, &root, &[]);
    let path = root.join("file");
    fs::write(&path, "text").unwrap();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    fs::remove_file(&path).unwrap();
    let old = file.metadata().unwrap();
    file.set_permissions(Permissions::from_mode(0o4604))
        .unwrap();
    futimens(&file, &at(-1, 5), &at(9, 10)).unwrap();
    fchown(&file, Some(me().0), Some(me().1)).unwrap();
    let m = file.metadata().unwrap();
    // A file without execute bits: the user bit goes with the new owner.
    assert_eq!((m.mode(), m.nlink()), (0o100_604, 0));
    assert_eq!((m.atime(), m.atime_nsec()), (-1, 5));
    assert_eq!((m.mtime(), m.mtime_nsec()), (9, 10));
    assert_eq!(m.ino(), old.ino());
    file.set_len(2).unwrap();
    file.write_all_at(b"!", 2).unwrap();
    let mut bytes = [0; 3];
    file.read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(&bytes, b"te!");
    // A new file is another inode.
    fs::write(&path, "new").unwrap();
    assert_ne!(shown(&path).0, old.ino());
    let dir = root.join("dir");
    fs::create_dir(&dir).unwrap();
    let open = File::open(&dir).unwrap();
    fs::remove_dir(&dir).unwrap();
    open.set_permissions(Permissions::from_mode(0o711)).unwrap();
    let m = open.metadata().unwrap();
    assert_eq!((m.mode(), m.nlink()), (0o040_711, 0));
    drop((file, open));
    mounted.finish();
    // The kernel tells about the last close at some later time. An inode that is still
    // there waits for its removal, and has no name.
    let records = records(&image);
    assert_eq!(records[0].values().filter(|r| r.links != 0).count(), 2);
    clean(&image);
}

/// Names that differ in the case alone are different files.
#[test]
#[ignore = "requires FUSE"]
fn case_matters() {
    let (_dir, image, root) = place();
    format(&image, 3_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    let (small, large) = (root.join("readme"), root.join("README"));
    fs::write(&small, "small").unwrap();
    fs::write(&large, "LARGE").unwrap();
    let before = shown(&large);
    chmod(&small, 0o400).unwrap();
    utimes(&small, at(1, 2), at(3, 4)).unwrap();
    assert_eq!(shown(&large), before);
    assert_eq!(mode(&small), 0o100_400);
    assert_eq!(fs::read(&large).unwrap(), b"LARGE");
    let error = errno(File::open(root.join("Readme")));
    assert_eq!(error, Errno::ENOENT);
    mounted.finish();
    clean(&image);
}

/// Symlinks: targets as they were given, and attributes of the link itself.
#[test]
#[ignore = "requires FUSE"]
fn symlinks_have_attributes_of_their_own() {
    for options in MODES {
        let (_dir, image, root) = place();
        format(&image, 3_000, options);
        let mounted = Mounted::start(&image, &root, &[]);
        fs::create_dir(root.join("dir")).unwrap();
        fs::write(root.join("dir/file"), "text").unwrap();
        let file = shown(&root.join("dir/file"));
        let long = format!("{}dir/file", "./".repeat(2_000));
        assert_eq!(long.len(), 4_008);
        for (name, target) in [
            ("short", "dir/file"),
            ("edge", &*format!("{}dir/file", "./".repeat(52))),
            ("long", &*long),
            ("dangling", "nowhere"),
            ("loop", "loop"),
        ] {
            let link = root.join(name);
            symlink(target, &link).unwrap();
            assert_eq!(fs::read_link(&link).unwrap(), Path::new(target));
            utimes(&link, at(-7, 8), at(9, 10)).unwrap();
            lchown(&link, Some(me().0), Some(me().1)).unwrap();
            let r = shown(&link).1;
            assert_eq!((r.mode, r.size), (0o120_777, target.len() as u64));
            assert_eq!(r.times[..2], [(-7, 8), (9, 10)]);
            assert_eq!(fs::read_link(&link).unwrap(), Path::new(target));
        }
        // Following and not following.
        assert_eq!(shown(&root.join("dir/file")), file);
        for name in ["short", "edge", "long"] {
            let m = root.join(name).metadata().unwrap();
            assert_eq!((m.ino(), m.len()), (file.0, 4));
            assert_eq!(fs::read(root.join(name)).unwrap(), b"text");
        }
        chmod(&root.join("short"), 0o600).unwrap();
        assert_eq!(mode(&root.join("dir/file")), 0o100_600);
        assert_eq!(mode(&root.join("short")), 0o120_777);
        assert_eq!(errno(File::open(root.join("dangling"))), Errno::ENOENT);
        assert_eq!(errno(File::open(root.join("loop"))), Errno::ELOOP);
        let mut open = OpenOptions::new();
        let no_follow = open.read(true).custom_flags(OFlag::O_NOFOLLOW.bits());
        assert_eq!(errno(no_follow.open(root.join("short"))), Errno::ELOOP);
        // One link takes the place of another, and a file that of a link.
        fs::rename(root.join("long"), root.join("dangling")).unwrap();
        fs::rename(root.join("dir/file"), root.join("short")).unwrap();
        assert_eq!(shown(&root.join("short")).0, file.0);
        assert_eq!(
            fs::read_link(root.join("dangling")).unwrap(),
            Path::new(&long)
        );
        let seen = all_shown(&root);
        mounted.kill();
        let mounted = Mounted::start(&image, &root, &[]);
        assert_eq!(all_shown(&root), seen);
        assert_eq!(
            fs::read_link(root.join("dangling")).unwrap(),
            Path::new(&long)
        );
        mounted.finish();
        same(&seen, &records(&image)[0]);
        clean(&image);
    }
}

/// FIFOs and sockets do their work, devices have only a number.
#[test]
#[ignore = "requires FUSE"]
fn special_files() {
    let (_dir, image, root) = place();
    format(&image, 3_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    let fifo = root.join("fifo");
    mkfifo(&fifo, Mode::from_bits_truncate(0o600)).unwrap();
    let reader = thread::spawn({
        let fifo = fifo.clone();
        move || {
            let mut out = Vec::new();
            File::open(fifo).unwrap().read_to_end(&mut out).unwrap();
            out
        }
    });
    let bytes = Rng::new(5).bytes(200_000);
    let mut writer = OpenOptions::new().write(true).open(&fifo).unwrap();
    writer.write_all(&bytes).unwrap();
    drop(writer);
    assert!(reader.join().unwrap() == bytes);

    // The path of a socket has to be short.
    let short = tempdir().unwrap();
    let way = short.path().join("r");
    symlink(&root, &way).unwrap();
    let listener = UnixListener::bind(way.join("socket")).unwrap();
    let mut client = UnixStream::connect(way.join("socket")).unwrap();
    client.write_all(b"ping").unwrap();
    let (mut server, _) = listener.accept().unwrap();
    let mut word = [0; 4];
    server.read_exact(&mut word).unwrap();
    assert_eq!(&word, b"ping");
    server.write_all(b"pong").unwrap();
    client.read_exact(&mut word).unwrap();
    assert_eq!(&word, b"pong");
    let again = UnixListener::bind(way.join("socket"));
    assert_eq!(errno(again), Errno::EADDRINUSE);

    let rw = Mode::from_bits_truncate(0o600);
    let regular = root.join("regular");
    mknod(&regular, SFlag::S_IFREG, rw, 0).unwrap();
    fs::write(&regular, "contents").unwrap();
    let numbers = [(0, 0), (1, 3), (8, 256), (259, 65_537), (4_095, 1_048_575)];
    for (i, (major, minor)) in numbers.into_iter().enumerate() {
        for (kind, name) in [(SFlag::S_IFCHR, "c"), (SFlag::S_IFBLK, "b")] {
            let path = root.join(format!("{name}{i}"));
            let made = mknod(&path, kind, rw, makedev(major, minor));
            // The pair 0:0 as a character device is a whiteout, which anybody can make.
            if is_root() || (kind, major, minor) == (SFlag::S_IFCHR, 0, 0) {
                made.unwrap();
                let r = shown(&path).1;
                assert_eq!(r.mode, kind.bits() | 0o600);
                assert_eq!((r.device, r.size, r.blocks), ((major, minor), 0, 0));
                // The mount has `nodev`, so no driver is ever asked.
                assert_eq!(errno(File::open(&path)), Errno::EACCES);
            } else {
                assert_eq!(made, Err(Errno::EPERM));
            }
        }
    }
    let kind = |name: &str| {
        let mut all = fs::read_dir(&root).unwrap().map(|e| e.unwrap());
        let entry = all.find(|e| e.file_name() == name).unwrap();
        entry.file_type().unwrap()
    };
    assert!(kind("fifo").is_fifo() && kind("socket").is_socket());
    assert!(kind("c0").is_char_device() && kind("regular").is_file());
    assert!(!is_root() || kind("b4").is_block_device());

    // Names, attributes and removal are those of any inode.
    for path in [&fifo, &root.join("socket"), &root.join("c0")] {
        chmod(path, 0o640).unwrap();
        utimes(path, at(-1, 1), at(2, 3)).unwrap();
        let other = path.with_extension("other");
        fs::hard_link(path, &other).unwrap();
        let r = shown(&other).1;
        assert_eq!((r.mode & 0o7777, r.links, r.size), (0o640, 2, 0));
        assert_eq!(r.times[..2], [(-1, 1), (2, 3)]);
        fs::rename(&other, &regular).unwrap();
    }
    fs::remove_file(&regular).unwrap();
    let seen = all_shown(&root);
    drop((listener, client, server));
    mounted.kill();
    let mounted = Mounted::start(&image, &root, &[]);
    assert_eq!(all_shown(&root), seen);
    for name in ["fifo", "socket", "c0"] {
        fs::remove_file(root.join(name)).unwrap();
    }
    mounted.finish();
    let rest = &records(&image)[0];
    assert_eq!(rest.len(), if is_root() { 10 } else { 1 });
    clean(&image);
}

/// Data and attributes of one file in all modes: neither loses the other.
#[test]
#[ignore = "requires FUSE"]
fn contents_and_attributes_together() {
    for options in MODES {
        let (_dir, image, root) = place();
        format(&image, 6_000, options);
        let mounted = Mounted::start(&image, &root, &[]);
        let path = root.join("file");
        let mut bytes = Rng::new(3).bytes(LEN);
        fs::write(&path, &bytes).unwrap();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        // The mapping, then a mode without a new write.
        let map = mapping::Mapping::dirty(&file).unwrap();
        bytes[MARK] = b'Z';
        map.sync().unwrap();
        drop(map);
        let far = (1 << 32) + 5_000;
        file.set_len(far).unwrap();
        file.write_all_at(b"far", far - 3).unwrap();
        file.sync_all().unwrap();
        let before = shown(&path).1;
        chmod(&path, 0o440).unwrap();
        utimes(&path, at(-1, 999_999_999), at(4_102_444_800, 1)).unwrap();
        let after = shown(&path).1;
        assert_eq!(after.blocks, before.blocks);
        assert_eq!((after.size, after.links), (far, 1));
        let seen = all_shown(&root);
        drop(file);
        mounted.kill();
        let mounted = Mounted::start(&image, &root, &[]);
        assert_eq!(all_shown(&root), seen);
        let file = File::open(&path).unwrap();
        let mut head = vec![0; LEN];
        file.read_exact_at(&mut head, 0).unwrap();
        assert!(head == bytes);
        let mut end = [0; 9];
        file.read_exact_at(&mut end, far - 9).unwrap();
        assert_eq!(&end, b"\0\0\0\0\0\0far");
        drop(file);
        mounted.finish();
        same(&seen, &records(&image)[0]);
        clean(&image);
    }
}

/// What step `i` gives the file. Each value tells its step.
fn step(path: &Path, i: u32) -> io::Result<()> {
    let time = at(i64::from(i) - 40, i64::from(i) * 1_000 + 1);
    match i % 4 {
        0 => chmod(path, 0o600 | (i / 4 % 64)),
        1 => utimes(path, OMIT, time).map_err(Into::into),
        2 => utimes(path, time, OMIT).map_err(Into::into),
        _ => {
            let file = OpenOptions::new().write(true).open(path)?;
            // Only a time that is asked for in the same request would stay.
            file.set_len(u64::from(i))
        }
    }
}

type Time = (i64, i64);

/// Mode, access time, modification time if it was asked for, and size after `n` steps. A new size takes the modification time.
fn after(n: u32) -> (u32, Time, Option<Time>, u64) {
    let last = |kind: u32| (0..n).rev().find(|i| i % 4 == kind);
    let time = |i: u32| (i64::from(i) - 40, i64::from(i) * 1_000 + 1);
    let mtime = last(1).filter(|i| last(3).is_none_or(|size| size < *i));
    (
        last(0).map_or(0o100_600, |i| 0o100_600 | (i / 4 % 64)),
        last(2).map_or((0, 0), time),
        mtime.map(time),
        last(3).map_or(0, u64::from),
    )
}

/// The file is as after the acknowledged steps, or one more.
fn holds(path: &Path, done: u32, what: &str) {
    let r = shown(path).1;
    let fits = |n: u32| {
        let (mode, atime, mtime, size) = after(n);
        (r.mode, r.times[0], r.size) == (mode, atime, size) && mtime.is_none_or(|t| t == r.times[1])
    };
    assert!(fits(done) || fits(done + 1), "{what}, {done} steps: {r:?}");
}

fn start(root: &Path) -> PathBuf {
    let path = root.join("file");
    File::create(&path).unwrap();
    chmod(&path, 0o600).unwrap();
    utimes(&path, at(0, 0), OMIT).unwrap();
    path
}

/// The server dies while attributes change.
#[test]
#[ignore = "requires FUSE"]
fn kills_between_changes() {
    for (options, seed) in MODES.into_iter().zip(seeds(1_300, 3)) {
        let (_dir, image, root) = place();
        format(&image, 3_000, options);
        let mut rng = Rng::new(seed);
        let (mut done, mut path) = (0, None);
        for round in 0..6 {
            let idle = [&[][..], &["--idle-checkpoint", "0.01"]][round % 2];
            let mounted = Mounted::start(&image, &root, idle);
            match &path {
                None => path = Some(start(&root)),
                Some(path) => {
                    holds(path, done, &format!("seed {seed} round {round}"));
                    // Do the one that may be missing again.
                    step(path, done).unwrap();
                    done += 1;
                }
            }
            let path = path.as_deref().unwrap();
            done = thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut i = done;
                    while step(path, i).is_ok() {
                        i += 1;
                    }
                    i
                });
                thread::sleep(Duration::from_millis(30 + rng.next() % 120));
                mounted.kill_under(|| worker.join().unwrap())
            });
            sound(&image);
        }
        println!("ATTRIBUTE KILLS seed {seed}: 6 kills, {done} acknowledged steps");
        assert!(done > 30);
        let mounted = Mounted::start(&image, &root, &[]);
        holds(path.as_deref().unwrap(), done, "the end");
        mounted.finish();
        clean(&image);
    }
}

/// The power fails below the file system. What was acknowledged is there.
#[test]
#[ignore = "requires FUSE"]
fn power_cuts_between_changes() {
    for (options, seed) in MODES.into_iter().zip(seeds(1_400, 3)) {
        let (_dir, image, root) = place();
        format(&image, 2_500, options);
        let recorder = Recorder::start(&image);
        let mounted = Mounted::start(&recorder.image(), &root, &["--idle-checkpoint", "0.004"]);
        let path = start(&root);
        let mut marks = vec![recorder.len()];
        for i in 0..120 {
            step(&path, i).unwrap();
            if i % 20 == 0 {
                thread::sleep(Duration::from_millis(8));
            }
            marks.push(recorder.len());
        }
        mounted.finish();
        let log = recorder.stop();
        let mut rng = Rng::new(seed);
        for round in 0..24 {
            let cut = marks[0] + rng.below(log.events.len() + 1 - marks[0]);
            log.cut(cut, round % 5, &mut rng, &image);
            sound(&image);
            let done = marks.iter().rposition(|m| *m <= cut).unwrap() as u32;
            let mounted = Mounted::start(&image, &root, &[]);
            holds(&path, done, &format!("seed {seed} cut {cut}"));
            mounted.finish();
            clean(&image);
        }
        println!("ATTRIBUTE CUTS seed {seed}: {} events", log.events.len());
    }
}

/// A write or a flush of the image fails under a change of attributes. The caller gets an
/// error, so does every later change, and a restart has the state before or after.
#[test]
#[ignore = "requires FUSE"]
fn a_failed_commit_of_attributes() {
    let faults = [
        Fault::Write { skip: 0 },
        Fault::Write { skip: 1 },
        Fault::Flush { skip: 0 },
    ];
    for options in MODES {
        for (fault, seed) in faults.into_iter().zip(1..) {
            let (_dir, image, root) = place();
            format(&image, 2_500, options);
            let recorder = Recorder::start(&image);
            let mounted = Mounted::start(&recorder.image(), &root, &["--idle-checkpoint", "0"]);
            let path = start(&root);
            fs::write(&path, "text").unwrap();
            let before = shown(&path).1;
            recorder.arm(fault);
            let failed = utimes(&path, at(-1, 1), at(-2, 2));
            assert_eq!(failed, Err(Errno::EIO));
            assert!(recorder.fired());
            let marks = recorder.len();
            assert_eq!(errno(chmod(&path, 0)), Errno::EIO);
            assert_eq!(utimes(&path, NOW, NOW), Err(Errno::EIO));
            assert_eq!(mkfifo(&root.join("p"), Mode::empty()), Err(Errno::EIO));
            assert_eq!(recorder.len(), marks, "a write after the failure");
            let (code, log) = mounted.stop();
            assert!(code != 0 && log.contains("group 1"), "{log}");
            let log = recorder.stop();
            for keep in 0..=4 {
                log.cut(log.events.len(), keep, &mut Rng::new(seed), &image);
                sound(&image);
                let mounted = Mounted::start(&image, &root, &[]);
                let r = shown(&path).1;
                let mut new = before.clone();
                new.times = [(-1, 1), (-2, 2), r.times[2]];
                assert!(r == before || r == new, "{r:?}");
                assert_eq!(fs::read(&path).unwrap(), b"text");
                mounted.finish();
                clean(&image);
            }
        }
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The one way to give the root of an older image to an ordinary user: the procedure of
//! `doc/posix1.md`, step by step. The superuser does it in a mount namespace of its own, so
//! that nobody else can mount there, and changes only a directory that is open and known to
//! be the root of the right group. The ordinary user is `nobody`, in processes of its own.

use crate::{
    ASTRAFS, Mounted, OPT_IN,
    attributes::foreign,
    clean,
    raw::{Raw, records},
};
use nix::unistd::geteuid;
use std::{
    fs::{self, File, Permissions},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, PermissionsExt, chown, fchown},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};
use tempfile::tempdir;

/// `nobody` and its group exist everywhere, and `fusermount3` wants a user with a name.
const USER: (u32, u32) = (65_534, 65_534);
const PLACE: &str = "ASTRAFS_HANDOVER_PLACE";
const CASE: &str = "ASTRAFS_HANDOVER_CASE";

/// The number that the kernel gives to the mount of an open file.
fn mount_of(file: &File) -> Result<u64, String> {
    let path = format!("/proc/self/fdinfo/{}", file.as_raw_fd());
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let id = text.lines().find_map(|l| l.strip_prefix("mnt_id:"));
    id.and_then(|i| i.trim().parse().ok())
        .ok_or("no number of a mount".into())
}

/// Whether `source` is one that a format 2 mount gives to this group.
fn is_source(source: &str, group: u32) -> bool {
    let parts: Vec<_> = source.split('-').collect();
    let [name, random, number] = parts[..] else {
        return false;
    };
    let is_hex = random.len() == 16 && random.bytes().all(|b| b.is_ascii_hexdigit());
    name == "astrafs" && is_hex && number == group.to_string()
}

/// The root of `group`, open, once `server` has admitted requests to it. `under` is the
/// directory at `root` before the start. `look` runs for each look that still finds it.
/// Nothing is changed here, and every doubt is an error.
fn verified(
    server: &mut Child,
    under: &File,
    root: &Path,
    group: u32,
    mut look: impl FnMut(),
) -> Result<File, String> {
    let below = mount_of(under)?;
    let start = Instant::now();
    let (dir, mount) = loop {
        if let Some(status) = server.try_wait().map_err(|e| e.to_string())? {
            return Err(format!("the server has ended: {status}"));
        }
        if start.elapsed() > Duration::from_secs(20) {
            return Err("nothing is mounted".into());
        }
        // On the new mount the server has to answer this. It answers after the admission,
        // or not at all.
        let dir = File::open(root).map_err(|e| format!("no answer: {e}"))?;
        let mount = mount_of(&dir)?;
        if mount != below {
            break (dir, mount);
        }
        look();
        sleep(Duration::from_millis(5));
    };
    let seen = dir.metadata().map_err(|e| format!("no answer: {e}"))?;
    let table = fs::read_to_string("/proc/self/mountinfo").map_err(|e| e.to_string())?;
    let lines = table.lines().map(|l| l.split(' ').collect::<Vec<_>>());
    let here: Vec<_> = lines.filter(|l| Path::new(l[4]) == root).collect();
    let [line] = &here[..] else {
        return Err(format!("{} mounts at the directory", here.len()));
    };
    let end = line.iter().position(|f| *f == "-").ok_or("a bad table")?;
    let (kind, source) = (line[end + 1], line[end + 2]);
    let device = nix::sys::stat::major(seen.dev()).to_string()
        + ":"
        + &nix::sys::stat::minor(seen.dev()).to_string();
    if line[0] != mount.to_string() || line[2] != device || line[3] != "/" {
        return Err("the open directory is not the root of this mount".into());
    }
    if kind != "fuse" || !is_source(source, group) {
        return Err(format!("{kind} {source} is not group {group}"));
    }
    if !seen.is_dir() || seen.ino() != 1 {
        return Err("not the root of a group".into());
    }
    match server.try_wait() {
        Ok(None) => Ok(dir),
        other => Err(format!("the server has ended: {other:?}")),
    }
}

/// Unmount what [`verified`] has found, if it is still there.
fn unmount(root: &Path, mount: u64) {
    let dir = File::open(root).unwrap();
    assert_eq!(mount_of(&dir), Ok(mount), "something else is there");
    drop(dir);
    crate::unmount(root);
}

fn mount_command(astrafs: &Path, image: &Path, root: &Path, group: u32) -> Command {
    let mut command = Command::new(astrafs);
    command.arg("mount").arg(image).arg(root);
    command.args(["--group", &group.to_string(), OPT_IN]);
    command
}

/// `command` behind a gate: it starts when its standard input ends.
fn gated(command: &Command) -> Command {
    let mut late = Command::new("sh");
    late.args(["-c", "read -r _; exec \"$@\" </dev/null", "gate"]);
    late.arg(command.get_program()).args(command.get_args());
    late.stdin(Stdio::piped());
    late
}

fn owner(file: &File) -> (u32, u32) {
    let m = file.metadata().unwrap();
    (m.uid(), m.gid())
}

/// The part of the superuser. Runs only as a child of the test below, in a mount namespace
/// that has no other process.
#[test]
#[ignore = "requires FUSE and a mount namespace of its own"]
fn superuser_child() {
    let (Ok(place), Ok(case)) = (std::env::var(PLACE), std::env::var(CASE)) else {
        return;
    };
    let place = PathBuf::from(place);
    // Whoever mounts has to own the directory, so the superuser takes another one.
    let (image, root) = (place.join("image"), place.join("two"));
    let under = File::open(&root).unwrap();
    assert_eq!(owner(&under), (0, 0));
    let ours = mount_command(Path::new(ASTRAFS), &image, &root, 1);
    let mut looks = 0;
    match &*case {
        // The mount comes late. Until then every look finds the directory below.
        "late" => {
            let mut server = gated(&ours).spawn().unwrap();
            let mut gate = server.stdin.take();
            let dir = verified(&mut server, &under, &root, 1, || {
                looks += 1;
                if looks == 100 {
                    assert_eq!(owner(&under), (0, 0));
                    drop(gate.take());
                }
            });
            let dir = dir.unwrap();
            assert!(looks >= 100);
            assert_eq!(owner(&dir), (0, 0));
            fchown(&dir, Some(USER.0), Some(USER.1)).unwrap();
            assert_eq!(owner(&dir), USER);
            let mount = mount_of(&dir).unwrap();
            drop(dir);
            unmount(&root, mount);
            assert!(server.wait().unwrap().success());
        }
        // No image, so no mount: the server ends.
        "failed" => {
            let none = place.join("none");
            let mut server = mount_command(Path::new(ASTRAFS), &none, &root, 1);
            let mut server = server.stderr(Stdio::null()).spawn().unwrap();
            let error = verified(&mut server, &under, &root, 1, || ()).unwrap_err();
            assert!(error.contains("the server has ended"), "{error}");
        }
        // Another file system at the place, while the server has not even begun.
        "covered" => {
            let mut server = gated(&ours).spawn().unwrap();
            let args = ["-t", "tmpfs", "-o", "mode=755,uid=7,size=64k", "none"];
            let made = Command::new("mount").args(args).arg(&root).status();
            assert!(made.unwrap().success());
            let error = verified(&mut server, &under, &root, 1, || ()).unwrap_err();
            assert!(error.contains("is not group 1"), "{error}");
            let top = File::open(&root).unwrap();
            assert_eq!(owner(&top).0, 7);
            drop(top);
            assert!(
                Command::new("umount")
                    .arg(&root)
                    .status()
                    .unwrap()
                    .success()
            );
            server.kill().unwrap();
            server.wait().unwrap();
        }
        // An AstraFS mount, but of another group.
        "other group" => {
            let mut server = mount_command(Path::new(ASTRAFS), &image, &root, 2);
            let mut server = server.spawn().unwrap();
            let error = verified(&mut server, &under, &root, 1, || ()).unwrap_err();
            assert!(error.contains("is not group 1"), "{error}");
            crate::unmount(&root);
            assert!(server.wait().unwrap().success());
        }
        other => panic!("{other}"),
    }
    assert_eq!(owner(&under), (0, 0));
}

/// Run the part of the superuser for one case.
fn superuser(place: &Path, case: &str) {
    let mut command = Command::new("unshare");
    command.args(["--mount", "--propagation", "private"]);
    command.arg(std::env::current_exe().unwrap());
    command.args(["handover::superuser_child", "--exact", "--ignored"]);
    let out = command.env(PLACE, place).env(CASE, case).output().unwrap();
    let log = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{case}: {log}");
    assert!(log.contains("1 passed"), "{case}: {log}");
    println!("HANDOVER,superuser,{case}");
}

/// Mount group 1 as `USER`, run `script` there as `USER`, and let `USER` unmount.
fn user(place: &Path, script: &str) -> String {
    let (image, root) = (place.join("image"), place.join("one"));
    let as_user = |mut command: Command| {
        command.uid(USER.0).gid(USER.1).current_dir("/");
        command
    };
    let mut mounted = Mounted::run(
        as_user(mount_command(&place.join("astrafs"), &image, &root, 1)),
        &[&root],
    );
    let mut shell = as_user(Command::new("sh"));
    shell.args(["-c", script]).current_dir("/").arg(&root);
    let out = shell.output().unwrap();
    let mut end = as_user(Command::new("fusermount3"));
    assert!(end.arg("-u").arg(&root).status().unwrap().success());
    mounted.dirs.clear();
    mounted.finish();
    println!("HANDOVER,{USER:?},{}", script.replace('\n', "; "));
    String::from_utf8(out.stdout).unwrap() + &String::from_utf8(out.stderr).unwrap()
}

/// One image of the time before AFS-POSIX1, with files in two groups, from the first refusal
/// to the first new file. Only the superuser can do all of it.
#[test]
#[ignore = "requires FUSE, and the superuser for all of it"]
fn an_old_root_changes_hands_once() {
    if !geteuid().is_root() {
        println!("HANDOVER,skipped: not the superuser");
        return;
    }
    let mode = fs::metadata("/dev/fuse").unwrap().mode();
    assert_eq!(mode & 0o006, 0o006, "an ordinary user needs /dev/fuse");
    let dir = tempdir().unwrap();
    let place = dir.path();
    fs::set_permissions(place, Permissions::from_mode(0o755)).unwrap();
    fs::copy(ASTRAFS, place.join("astrafs")).unwrap();
    let image = place.join("image");
    let roots = ["one", "two"].map(|n| place.join(n));
    roots.iter().for_each(|r| fs::create_dir(r).unwrap());
    foreign(&image, 2, (0, 0));

    // Superuser: files of both, in both groups.
    let pairs = [(1, &*roots[0]), (2, &*roots[1])];
    let mounted = Mounted::groups(&image, &pairs, &[]);
    for root in &roots {
        fs::write(root.join("of the user"), "kept").unwrap();
        fs::set_permissions(root.join("of the user"), Permissions::from_mode(0o600)).unwrap();
        chown(root.join("of the user"), Some(USER.0), Some(USER.1)).unwrap();
        fs::create_dir(root.join("dir")).unwrap();
        fs::write(root.join("dir/of root"), "kept too").unwrap();
    }
    mounted.finish();
    let before = records(&image);
    for group in &before {
        assert_eq!((group.len(), group[&1].uid, group[&1].gid), (4, 0, 0));
    }
    // What the user has outside the image: the file, and the directory for the mount.
    for path in [&image, &roots[0]] {
        chown(path, Some(USER.0), Some(USER.1)).unwrap();
    }
    // The directories below the mounts, for the user and for the superuser.
    let seen = || {
        roots.each_ref().map(|r| {
            let m = r.metadata().unwrap();
            assert_eq!(fs::read_dir(r).unwrap().count(), 0);
            (m.dev(), m.ino(), m.mode(), m.uid(), m.gid(), m.ctime_nsec())
        })
    };
    let below = seen();
    assert_eq!((below[0].3, below[1].3), (USER.0, 0));

    // User: may read, and may neither create nor take the root.
    let said = user(
        place,
        "cd \"$0\" || exit\nstat -c 'root %u:%g %a' .\ncat 'of the user'\ntrue >new\nchown 65534:65534 .",
    );
    assert!(said.contains("root 0:0 755\nkept"), "{said}");
    assert!(said.contains("Permission denied"), "{said}");
    assert!(said.contains("Operation not permitted"), "{said}");
    assert!(records(&image) == before);
    assert_eq!(seen(), below);

    // Superuser: three starts that do not lead to the root of group 1. Nothing changes.
    for case in ["failed", "covered", "other group"] {
        superuser(place, case);
        assert!(records(&image) == before, "{case}");
        assert_eq!(seen(), below);
    }
    clean(&image);

    // Superuser: the transfer, once.
    superuser(place, "late");
    assert_eq!(seen(), below);
    clean(&image);
    let after = records(&image);
    let root = after[0][&1].clone();
    let old = before[0][&1].clone();
    assert!(root.times[2] > old.times[2]);
    let want = Raw {
        uid: USER.0,
        gid: USER.1,
        change: old.change + 1,
        times: [old.times[0], old.times[1], root.times[2]],
        ..old
    };
    assert_eq!(root, want);
    let mut others = after.clone();
    others[0].insert(1, before[0][&1].clone());
    assert!(others == before, "only one record of group 1");

    // User: works in the old root, with the old files as they were.
    let said = user(
        place,
        "cd \"$0\" || exit\nstat -c 'root %u:%g %a' .\ncat 'of the user' 'dir/of root'\necho new >new && mkdir more && cat new\ntrue >'dir/no'",
    );
    assert!(
        said.contains("root 65534:65534 755\nkeptkept toonew\n"),
        "{said}"
    );
    assert!(
        said.contains("Permission denied"),
        "the directory of root: {said}"
    );
    assert_eq!(seen(), below);
    clean(&image);
    let last = records(&image);
    assert!(last[1] == before[1], "the other group");
    assert_eq!(last[0].len(), before[0].len() + 2);
    for (number, record) in &before[0] {
        if *number != 1 {
            assert_eq!(&last[0][number], record);
        }
    }
}

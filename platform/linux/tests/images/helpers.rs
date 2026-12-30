// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Exercise the helper binaries directly and under real Linux front ends.
use super::*;
use std::{ffi::OsStr, os::unix::ffi::OsStrExt, process::Output};

pub(super) const MKFS: &str = env!("CARGO_BIN_EXE_astrafs-mkfs");
pub(super) const FSCK: &str = env!("CARGO_BIN_EXE_astrafs-fsck");

fn expect(cmd: &mut Command, code: i32) -> Output {
    let result = cmd.output().unwrap();
    assert_eq!(result.status.code(), Some(code), "{cmd:?}: {result:?}");
    result
}

#[test]
fn modes_are_exclusive_and_even_yes_leaves_replay_pending() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("copy");
    fs::write(&path, golden("pending-plain")).unwrap();
    let bytes = fs::read(&path).unwrap();
    for opts in [
        &[][..],
        &["-n"],
        &["-a"],
        &["-p"],
        &["-y"],
        &["-fv", "-n"],
        &["-af"],
    ] {
        let out = expect(Command::new(FSCK).args(opts).arg(&path), 4);
        assert!(out.stdout.starts_with(b"status=replay_required format=2\n"));
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    for opts in [
        &["-A"][..],
        &["--apply"],
        &["--repair"],
        &["-ny"],
        &["-p", "-n"],
        &["-ay"],
        &["-n", "-a"],
        &["-t", "astrafs"],
        &["-n", "extra"],
    ] {
        let out = expect(Command::new(FSCK).args(opts).arg(&path), 16);
        assert!(out.stdout.is_empty());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    expect(Command::new(FSCK).arg("-n"), 16);
    expect(Command::new(FSCK).arg(&path).arg("-y"), 16);
    expect(Command::new(FSCK).arg(&path).arg(&path), 16);
}

#[test]
fn helper_grammar_preserves_raw_paths_and_never_forces_a_target() {
    let dir = tempdir().unwrap();
    let raw = OsStr::from_bytes(b"-raw-\xff");
    let path = dir.path().join(raw);
    for opts in [
        &["-F", OPT_IN][..],
        &[OPT_IN, "--force"],
        &[OPT_IN, "--groups", "65"],
        &[OPT_IN, "--groups", "-2"],
    ] {
        expect(Command::new(MKFS).args(opts).arg(&path).arg("600"), 1);
        assert!(!path.exists());
    }
    for n in [
        "-1",
        "600KiB",
        "0",
        "18446744073709551615",
        "18446744073709551616",
    ] {
        expect(Command::new(MKFS).arg(OPT_IN).arg(&path).arg(n), 1);
        assert!(!path.exists());
    }
    expect(Command::new(MKFS).arg(OPT_IN).arg(&path), 1);
    let make = |opts: &[&str], code| {
        let mut command = Command::new(MKFS);
        command
            .current_dir(dir.path())
            .args([OPT_IN, "--journal", "512"]);
        expect(command.args(opts).arg(raw).arg("600"), code);
    };
    make(&[], 1);
    make(&["--"], 0);
    expect(
        Command::new(FSCK)
            .current_dir(dir.path())
            .args(["-n", "--"])
            .arg(raw),
        0,
    );
    let bytes = fs::read(&path).unwrap();
    let link = dir.path().join("link");
    symlink(&path, &link).unwrap();
    for p in [&link, dir.path(), Path::new("/dev/null")] {
        expect(Command::new(MKFS).arg(OPT_IN).arg(p).arg("600"), 1);
        expect(Command::new(FSCK).arg("-p").arg(p), 8);
    }
    for opts in [&["-F", OPT_IN][..], &[OPT_IN]] {
        expect(Command::new(MKFS).args(opts).arg(&path).arg("600"), 1);
    }
    assert_eq!(fs::read(&path).unwrap(), bytes);
    for bin in [MKFS, FSCK] {
        for flag in ["--help", "--version"] {
            assert!(!expect(Command::new(bin).arg(flag), 0).stdout.is_empty());
        }
    }
}

// No host installation, fstab edit, real device, service start or mount.
// Always give util-linux an explicit absolute target and a private fstab.
fn stage(dir: &Path) -> std::path::PathBuf {
    let sbin = dir.join("sbin");
    for (bin, name) in [(MKFS, "mkfs.astrafs"), (FSCK, "fsck.astrafs")] {
        expect(
            Command::new("install")
                .args(["-Dm755", bin])
                .arg(sbin.join(name)),
            0,
        );
    }
    sbin
}

#[test]
#[ignore = "requires util-linux and install"]
fn util_linux_dispatches_and_returns_linux_status_bits() {
    let dir = tempdir().unwrap();
    let sbin = stage(dir.path());
    let image = dir.path().join("volume");
    let fstab = dir.path().join("fstab");
    fs::write(&fstab, []).unwrap();
    let front = |tool: &str| {
        let mut cmd = Command::new(format!("/usr/sbin/{tool}"));
        cmd.env("PATH", &sbin)
            .env("FSTAB_FILE", &fstab)
            .env("LC_ALL", "C");
        cmd
    };
    let mkfs = || {
        let mut cmd = front("mkfs");
        cmd.args(["-t", "astrafs", OPT_IN, "--groups", "2", "--journal", "512"])
            .arg(&image)
            .arg("1200");
        cmd
    };
    let check = |opts: &[&str], code| {
        let before = fs::read(&image).unwrap();
        let out = expect(
            front("fsck")
                .args(["-T", "-t", "astrafs"])
                .args(opts)
                .arg(&image),
            code,
        );
        assert_eq!(fs::read(&image).unwrap(), before);
        out
    };
    expect(&mut mkfs(), 0);
    let clean = fs::read(&image).unwrap();
    expect(&mut mkfs(), 1);
    assert_eq!(fs::read(&image).unwrap(), clean);
    let out = check(&["-n"], 0);
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains(" groups=2 ")
    );
    let writer = Image::open(&image).unwrap();
    check(&["-n"], 8);
    drop(writer);
    let mut degraded = clean;
    degraded[..B].fill(0);
    fs::write(&image, &degraded).unwrap();
    for flag in ["-n", "-a", "-p", "-y", "-fn"] {
        let out = check(&[flag], 4);
        assert!(out.stdout.starts_with(b"status=degraded format=2\n"));
        if matches!(flag, "-a" | "-p" | "-y") {
            assert!(
                String::from_utf8(out.stderr)
                    .unwrap()
                    .contains("automatic repair disabled")
            );
        }
    }
    check(&["-n", "-y"], 16);
    fs::remove_file(&image).unwrap();
    fs::write(&image, golden("pending-plain")).unwrap();
    check(&["-a", "-f"], 4);
    fs::write(&image, b"short").unwrap();
    check(&["-n"], 4);
}

#[test]
#[ignore = "requires systemd-fstab-generator, systemd-fsck and install"]
fn systemd_discovers_staged_checker_but_cannot_boot_a_regular_image() {
    let dir = tempdir().unwrap();
    let sbin = stage(dir.path());
    let fstab = dir.path().join("fstab");
    let empty = dir.path().join("empty");
    fs::create_dir(&empty).unwrap();
    // The generator needs both the generic dispatcher and the named helper.
    for dir in [&empty, &sbin] {
        symlink("/usr/sbin/fsck", dir.join("fsck")).unwrap();
    }
    for (idx, (pass, path, required)) in [(2, &empty, false), (2, &sbin, true), (0, &sbin, false)]
        .into_iter()
        .enumerate()
    {
        let units = dir.path().join(format!("units{idx}"));
        fs::create_dir(&units).unwrap();
        fs::write(
            &fstab,
            format!("/dev/disk/by-label/AstraFSTest /mnt/astrafstest astrafs defaults 0 {pass}\n"),
        )
        .unwrap();
        expect(
            Command::new("/usr/lib/systemd/system-generators/systemd-fstab-generator")
                .env("SYSTEMD_FSTAB", &fstab)
                .env("SYSTEMD_IN_INITRD", "0")
                .env("SYSTEMD_PROC_CMDLINE", "")
                .env("PATH", path)
                .arg(&units)
                .arg(&units)
                .arg(&units),
            0,
        );
        let unit = fs::read_to_string(units.join("mnt-astrafstest.mount")).unwrap();
        assert!(unit.contains("Type=astrafs"));
        for edge in ["Requires=systemd-fsck@", "After=systemd-fsck@"] {
            assert_eq!(unit.contains(edge), required, "{unit}");
        }
    }
    let path = dir.path().join("volume");
    format(&path, BLOCKS).unwrap();
    let before = fs::read(&path).unwrap();
    let out = expect(
        Command::new("/usr/lib/systemd/systemd-fsck")
            .env("SYSTEMD_PROC_CMDLINE", "")
            .env("LC_ALL", "C")
            .env("SYSTEMD_LOG_TARGET", "console")
            .arg(&path),
        1,
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("block device"),
        "{out:?}"
    );
    assert_eq!(fs::read(&path).unwrap(), before);
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Exercise the installed command grammar as processes on private images.
use super::*;
use std::process::Output;

pub(super) const PRIMARY: &str = env!("CARGO_BIN_EXE_astrafs");

fn call(cmd: &str, path: &Path, args: &[&str], code: i32) -> Output {
    let out = Command::new(PRIMARY)
        .arg(cmd)
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{cmd} {args:?} {out:?}");
    out
}

/// Both checkers say the same about an image that they cannot open.
fn no_check(path: &Path) {
    let before = fs::read(path).unwrap();
    let primary = call("check", path, &[], 32);
    let helper = Command::new(helpers::FSCK)
        .arg("-n")
        .arg(path)
        .output()
        .unwrap();
    assert_eq!(helper.status.code(), Some(8));
    assert_eq!(
        (helper.stdout, helper.stderr),
        (primary.stdout, primary.stderr)
    );
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn syntax_and_help_cannot_mutate_or_create_an_image() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    fs::write(&path, golden("pending-plain")).unwrap();
    let before = fs::read(&path).unwrap();
    let run = |args: &[&str], code| {
        let out = Command::new(PRIMARY)
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?} {out:?}");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        out
    };
    let help = String::from_utf8(run(&["--help"], 0).stdout).unwrap();
    for name in ["format", "check", "repair", "mount"] {
        let cmd = format!("astrafs {name} ");
        assert!(help.contains(&cmd));
        let topic = String::from_utf8(run(&[name, "--help"], 0).stdout).unwrap();
        assert!(topic.contains(&cmd));
    }
    for gone in [
        "inspect",
        "--paged",
        "--incremental",
        "--writeback",
        "--header",
        "--replay",
    ] {
        assert!(!help.contains(gone), "{gone}");
    }
    for args in [
        &[][..],
        &["format", "--force", "600", OPT_IN],
        &["format", "new", "600", OPT_IN, "--force"],
        &["format", "new", "600", "--force", OPT_IN],
        &["format", "new", "600", OPT_IN, OPT_IN],
        &["format", "new", "18446744073709551616", OPT_IN],
        &["format", "new", "600", OPT_IN, "--groups", "-1"],
        &["check", "--repair"],
        &["check", "image", "--apply"],
        &["check", "image", "--repair"],
        &["repair", "image"],
        &["repair", "image", "--apply"],
        &["repair", "image", "--summaries", "--apply", "--group", "1"],
        &["repair", "image", "--summaries", "--summaries", "--apply"],
        &["repair", "image", "--summaries", "--apply", "--apply"],
        &["mount", "image", OPT_IN],
        &["mount", "image", "--groups", OPT_IN],
        &["mount", "image", "--groups", "1", "dir", "2", OPT_IN],
        &["mount", "image", "dir", "--group", "4294967296", OPT_IN],
        &["mount", "image", "dir", OPT_IN, "--force"],
        &["resize", "image", "1000"],
        &["tune", "image"],
        &["subvolume", "image"],
    ] {
        let out = run(args, 64);
        assert!(out.stdout.is_empty() && !out.stderr.is_empty());
    }
    for args in [
        &["format", "new", "1", OPT_IN][..],
        &["format", "new", "600", OPT_IN, "--journal", "511"],
        &["format", "new", "60000", OPT_IN, "--groups", "65"],
        &["format", "new", "18446744073709551615", OPT_IN],
    ] {
        run(args, 1);
    }
}

#[test]
fn refusal_of_busy_or_aliased_images_and_nonempty_mountpoints() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("image");
    // Its summary block is wrong, so that a repair would write.
    let mut damaged = golden("filled-plain");
    format(&image, BLOCKS).unwrap();
    let group = astrafs_linux::format2::check(&image, Default::default())
        .unwrap()
        .groups[0]
        .group;
    damaged[group.summary_start() as usize * B + 64] ^= 1;
    fs::write(&image, &damaged).unwrap();
    let repair = |path: &Path, code| {
        call("repair", path, &["--summaries", "--apply"], code);
        assert_eq!(fs::read(&image).unwrap() == damaged, code != 0);
    };
    let lock = Image::open(&image).unwrap();
    no_check(&image);
    repair(&image, 32);
    drop(lock);
    let link = dir.path().join("link");
    symlink(&image, &link).unwrap();
    no_check(&link);
    repair(&link, 32);
    let alias = dir.path().join("alias");
    fs::hard_link(&image, &alias).unwrap();
    repair(&image, 32);
    let root = dir.path().join("nonempty");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("keep"), b"keep").unwrap();
    call("mount", &image, &[root.to_str().unwrap(), OPT_IN], 1);
    assert_eq!(fs::read(root.join("keep")).unwrap(), b"keep");
    // Without the second name the same repair goes through.
    fs::remove_file(&alias).unwrap();
    repair(&image, 0);
}

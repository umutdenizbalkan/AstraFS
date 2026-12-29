// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Exercise both installed command grammars as processes on private images.
use super::*;
use astrafs_linux::{format_grouped, format_incremental, format_paged, inspect_volume};
use std::{ffi::OsStr, os::unix::ffi::OsStrExt, process::Output};

pub(super) const PRIMARY: &str = env!("CARGO_BIN_EXE_astrafs");

fn call(bin: &str, cmd: &str, path: &Path, args: &[&str], code: i32) -> Output {
    let out = Command::new(bin)
        .arg(cmd)
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{cmd} {args:?} {out:?}");
    out
}

pub(super) fn diagnose(path: &Path, code: i32) -> Output {
    let before = fs::read(path).unwrap();
    let legacy = call(BIN, "fsck", path, &[], code);
    assert_eq!(fs::read(path).unwrap(), before);
    let primary = call(PRIMARY, "check", path, &[], code);
    assert_eq!(primary, legacy);
    assert_eq!(fs::read(path).unwrap(), before);
    let linux = match code {
        0 => 0,
        1..=4 => 4,
        8 | 16 | 32 => 8,
        _ => unreachable!(),
    };
    let helper = call(helpers::FSCK, "-n", path, &[], linux);
    assert_eq!(helper.stdout, primary.stdout);
    assert_eq!(helper.stderr, primary.stderr);
    assert_eq!(fs::read(path).unwrap(), before);
    primary
}

#[test]
fn both_formatters_match_the_typed_engine_and_each_others_reports() {
    let dir = tempdir().unwrap();
    let image = dir.path().join(OsStr::from_bytes(b"image with space-\xff"));
    let expected = dir.path().join("reference");
    for options in [
        &[][..],
        &["--paged"],
        &["--incremental"],
        &["--groups", "2"],
    ] {
        for bin in [PRIMARY, BIN, helpers::MKFS] {
            let args = [&["192"][..], options].concat();
            let out = if bin == helpers::MKFS {
                let out = Command::new(bin)
                    .args(options)
                    .arg(&image)
                    .arg("192")
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
                out
            } else {
                call(bin, "format", &image, &args, 0)
            };
            assert_eq!(out.stdout, b"Created 192 blocks\n");
            assert!(out.stderr.is_empty());
            // Each formatter generates a fresh ID. Reconstruct the entire
            // expected image with that ID rather than ignoring checksum bytes.
            let id = inspect_volume(&image).unwrap()[0].volume.header.volume_id;
            match options {
                [] => format(&expected, 192, id),
                ["--paged"] => format_paged(&expected, 192, id),
                ["--incremental"] => format_incremental(&expected, 192, id),
                ["--groups", "2"] => format_grouped(&expected, 192, id, 2),
                _ => unreachable!(),
            }
            .unwrap();
            let bytes = fs::read(&expected).unwrap();
            assert_eq!(fs::read(&image).unwrap(), bytes);
            let old = call(BIN, "inspect", &image, &[], 0);
            assert_eq!(call(PRIMARY, "inspect", &image, &[], 0), old);
            assert_eq!(fs::read(&image).unwrap(), bytes);
            diagnose(&image, 0);
            for name in [PRIMARY, BIN] {
                call(name, "format", &image, &args, 1);
                assert_eq!(fs::read(&image).unwrap(), bytes);
            }
            fs::remove_file(&image).unwrap();
            fs::remove_file(&expected).unwrap();
        }
    }
}

fn compare_repair(path: &Path, action: &[&str], code: i32) {
    let sibling = path.with_extension("legacy");
    fs::copy(path, &sibling).unwrap();
    let before = fs::read(path).unwrap();
    let legacy = call(BIN, "repair", &sibling, action, code);
    assert_eq!(call(PRIMARY, "repair", path, action, code), legacy);
    let after = fs::read(path).unwrap();
    assert_eq!(after, fs::read(&sibling).unwrap());
    if code != 0 || action.last() != Some(&"--apply") {
        assert_eq!(after, before);
    }
}

#[test]
fn preview_apply_and_recheck_match_on_independent_copies() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("copy");
    pending(&path);
    let mut bytes = fs::read(&path).unwrap();
    bytes[..B].fill(0);
    fs::write(&path, &bytes).unwrap();
    diagnose(&path, 3);
    assert_eq!(
        call(PRIMARY, "inspect", &path, &[], 0),
        call(BIN, "inspect", &path, &[], 0)
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
    compare_repair(&path, &["--header"], 0);
    compare_repair(&path, &["--header", "--apply"], 0);
    diagnose(&path, 2);
    compare_repair(&path, &["--replay"], 0);
    compare_repair(&path, &["--replay", "--apply"], 0);
    diagnose(&path, 0);
    let good = fs::read(&path).unwrap();
    compare_repair(&path, &["--replay", "--apply"], 0);
    assert_eq!(fs::read(&path).unwrap(), good);
}

#[test]
fn grouped_repair_respects_selection_and_preserves_neighbors() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("grouped");
    format_grouped(&path, 192, VOLUME, 2).unwrap();
    let home = inspect_volume(&path).unwrap()[1]
        .layout
        .metadata_range()
        .start as usize;
    let good = fs::read(&path).unwrap();
    let mut bytes = good.clone();
    bytes[home * B + 71] ^= 1;
    fs::write(&path, bytes).unwrap();
    diagnose(&path, 4);
    compare_repair(&path, &["--catalog", "--apply"], 4);
    compare_repair(&path, &["--catalog", "--group", "2"], 0);
    compare_repair(&path, &["--catalog", "--group", "2", "--apply"], 0);
    assert_eq!(fs::read(&path).unwrap(), good);
    diagnose(&path, 0);
}

#[test]
fn syntax_and_help_cannot_mutate_or_create_an_image() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    pending(&path);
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
    for name in ["format", "inspect", "check", "repair", "mount"] {
        let cmd = format!("astrafs {name} ");
        assert!(help.contains(&cmd));
        let topic = String::from_utf8(run(&[name, "--help"], 0).stdout).unwrap();
        assert!(topic.contains(&cmd));
    }
    for args in [
        &[][..],
        &["format", "--force", "192"],
        &["format", "new", "192", "--force"],
        &["format", "new", "192", "--incremental", "--paged"],
        &["format", "new", "18446744073709551616"],
        &["format", "new", "192", "--groups", "-1"],
        &["inspect", "image", "--apply"],
        &["check", "--repair"],
        &["check", "image", "--apply"],
        &["check", "image", "--repair"],
        &["repair", "image", "--apply"],
        &["repair", "image", "--replay", "--apply", "--group", "1"],
        &["repair", "image", "--header", "--replay", "--apply"],
        &["repair", "image", "--replay", "--apply", "--apply"],
        &["mount", "image", "--writeback"],
        &["mount", "image", "--groups", "1", "dir"],
        &["mount", "image", "--groups", "1", "dir", "2", "--writeback"],
        &["mount", "image", "dir", "--group", "4294967296"],
        &["resize", "image", "1000"],
        &["tune", "image"],
        &["subvolume", "image"],
    ] {
        let out = run(args, 64);
        assert!(out.stdout.is_empty() && !out.stderr.is_empty());
    }
    for args in [
        &["format", "new", "1"][..],
        &["format", "new", "192", "--groups", "65"],
        &["format", "new", "18446744073709551615"],
    ] {
        run(args, 1);
    }
}

#[test]
fn refusal_of_busy_or_aliased_images_and_nonempty_mountpoints() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("image");
    format(&image, BLOCKS, VOLUME).unwrap();
    let before = fs::read(&image).unwrap();
    let lock = Image::open(&image).unwrap();
    diagnose(&image, 32);
    call(PRIMARY, "inspect", &image, &[], 1);
    call(PRIMARY, "repair", &image, &["--header", "--apply"], 32);
    drop(lock);
    let link = dir.path().join("link");
    symlink(&image, &link).unwrap();
    diagnose(&link, 32);
    call(PRIMARY, "repair", &link, &["--header", "--apply"], 32);
    fs::hard_link(&image, dir.path().join("alias")).unwrap();
    call(PRIMARY, "repair", &image, &["--header", "--apply"], 32);
    let root = dir.path().join("nonempty");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("keep"), b"keep").unwrap();
    for bin in [BIN, PRIMARY] {
        call(bin, "mount", &image, &[root.to_str().unwrap()], 1);
    }
    assert_eq!(fs::read(root.join("keep")).unwrap(), b"keep");
    assert_eq!(fs::read(&image).unwrap(), before);
}

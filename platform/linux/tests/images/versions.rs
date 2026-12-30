// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Offline commands on images that are no volume of format 2, and command lines of the
//! retired formats. None of them may write, replace or create anything. The mount has the
//! same cases in `format2_mount`.

use super::*;
use crate::refusals::{Case, cases, good};
use std::{process::Output, time::SystemTime};

fn run(program: &str, args: &[&str]) -> Output {
    Command::new(program).args(args).output().unwrap()
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap()
}

/// Contents and time of the last write. The second one also shows a write of equal bytes.
fn state(path: &Path) -> (Vec<u8>, SystemTime) {
    let changed = path.metadata().unwrap().modified().unwrap();
    (fs::read(path).unwrap(), changed)
}

#[test]
fn every_offline_command_refuses_and_leaves_the_bytes_alone() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    let file = path.to_str().unwrap();
    let all = cases();
    for Case {
        name,
        image,
        code,
        check,
        ..
    } in &all
    {
        fs::write(&path, image).unwrap();
        let before = state(&path);
        let expect = |program: &str, args: &[&str], code: i32| {
            let out = run(program, args);
            assert_eq!(out.status.code(), Some(code), "{name}: {args:?} {out:?}");
            assert!(state(&path) == before, "{name}: {args:?} wrote");
            assert!(out.stdout.is_empty(), "{name}: {args:?}");
            text(out.stderr)
        };
        let line = expect(cli::PRIMARY, &["check", file], *code);
        assert!(line.starts_with(check), "{name}: {line}");
        assert_eq!(line.lines().count(), 1, "{line}");
        for args in [
            &["check", file, "--data"][..],
            &["repair", file, "--summaries"],
            &["repair", file, "--summaries", "--apply"],
        ] {
            assert_eq!(expect(cli::PRIMARY, args, *code), line, "{name}: {args:?}");
        }
        for mode in ["-n", "-p", "-y"] {
            let said = expect(helpers::FSCK, &[mode, file], *code);
            assert!(said.contains(&line), "{name}: {mode} {said}");
        }
        let said = expect(cli::PRIMARY, &["format", file, "2000", OPT_IN], 1);
        assert!(said.contains("exists"), "{said}");
        let said = expect(helpers::MKFS, &[OPT_IN, file, "2000"], 1);
        assert!(said.contains("exists"), "{said}");
    }
    println!("REFUSED,images={}", all.len());
    assert_eq!(all.len(), 12 + 2 + 1 + 3 + 12 + 4);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

/// One blank or damaged copy next to a good one is a degraded volume and no refusal.
#[test]
fn one_good_copy_is_enough_without_a_foreign_one() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    let file = path.to_str().unwrap();
    for (blank, copy) in [(true, 0), (true, 1), (false, 0), (false, 1)] {
        let mut image = good();
        match blank {
            true => image[copy * B..][..B].fill(0),
            false => image[copy * B + 99] ^= 1,
        }
        fs::write(&path, &image).unwrap();
        let out = run(cli::PRIMARY, &["check", file]);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let said = text(out.stdout);
        assert!(said.starts_with("status=degraded format=2\n"), "{said}");
        let used = ["headers=secondary", "headers=primary"][copy];
        assert!(said.contains(used), "{said}");
        assert_eq!(run(helpers::FSCK, &["-n", file]).status.code(), Some(4));
        assert!(fs::read(&path).unwrap() == image);
    }
    fs::write(&path, good()).unwrap();
    assert_eq!(run(cli::PRIMARY, &["check", file]).status.code(), Some(0));
    assert_eq!(run(helpers::FSCK, &["-n", file]).status.code(), Some(0));
}

/// The command lines that used to make, mount or repair the retired formats. The path is
/// free, or it has a user's file, an old volume or one of format 2.
#[test]
fn old_command_lines_are_wrong_usage_whatever_is_at_the_path() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("root");
    fs::create_dir(&root).unwrap();
    let root = root.to_str().unwrap();
    let lines: &[&[&str]] = &[
        &["format", "IMAGE", "2000"],
        &["format", "IMAGE", "2000", "--paged"],
        &["format", "IMAGE", "2000", "--incremental"],
        &["format", "IMAGE", "2000", "--groups", "2"],
        &["format", "IMAGE", "2000", OPT_IN, "--paged"],
        &["format", "IMAGE", "2000", OPT_IN, "--incremental"],
        &["format", "IMAGE", "2000", "--incremental", OPT_IN],
        &["mount", "IMAGE", root],
        &["mount", "IMAGE", root, "--writeback"],
        &["mount", "IMAGE", root, "--group", "1"],
        &["mount", "IMAGE", "--groups", "1", root],
        &["mount", "IMAGE", "--groups", "1", root, "--writeback"],
        &["mount", "IMAGE", root, OPT_IN, "--writeback"],
        &["mount", "IMAGE", root, "--writeback", OPT_IN],
        &["mount-groups", "IMAGE", "1", root],
        &["inspect", "IMAGE"],
        &["fsck", "IMAGE"],
        &["repair", "IMAGE", "--header"],
        &["repair", "IMAGE", "--header", "--apply"],
        &["repair", "IMAGE", "--replay"],
        &["repair", "IMAGE", "--replay", "--apply"],
        &["repair", "IMAGE", "--catalog"],
        &["repair", "IMAGE", "--catalog", "--group", "1", "--apply"],
        &["repair", "IMAGE", "--summaries", "--replay", "--apply"],
    ];
    let helper: &[&[&str]] = &[
        &["IMAGE", "2000"],
        &["--", "IMAGE", "2000"],
        &["--paged", "IMAGE", "2000"],
        &["--incremental", "--", "IMAGE", "2000"],
        &["--groups", "2", "IMAGE", "2000"],
        &[OPT_IN, "--paged", "IMAGE", "2000"],
        &["--incremental", OPT_IN, "IMAGE", "2000"],
    ];
    let path = dir.path().join("image");
    let old = cases().swap_remove(0).image;
    for content in [None, Some(b"mine".to_vec()), Some(old), Some(good())] {
        if let Some(content) = &content {
            fs::write(&path, content).unwrap();
        }
        let before = content.is_some().then(|| state(&path));
        for (program, lines, code) in [(cli::PRIMARY, lines, 64), (helpers::MKFS, helper, 1)] {
            for line in lines {
                let args: Vec<_> = line
                    .iter()
                    .map(|a| {
                        if *a == "IMAGE" {
                            path.to_str().unwrap()
                        } else {
                            a
                        }
                    })
                    .collect();
                let out = run(program, &args);
                assert_eq!(out.status.code(), Some(code), "{line:?} {out:?}");
                assert!(out.stdout.is_empty());
                assert!(text(out.stderr).contains(OPT_IN), "{line:?}");
                assert!(path.exists().then(|| state(&path)) == before, "{line:?}");
                assert_eq!(fs::read_dir(root).unwrap().count(), 0);
            }
        }
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    println!("OLD LINES,{}", lines.len() + helper.len());
}

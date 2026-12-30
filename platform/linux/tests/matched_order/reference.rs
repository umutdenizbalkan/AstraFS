// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A command that fails has not confirmed the program for v3, whatever it has printed. The
//! control of all of these is `an_empty_directory_reaches_the_first_trial`.

use crate::stage::{REACHED, Stage, executable, tree};
use std::fs;

const HEAD: &str = "f8af307d37038dbf377583c4e2ee0487c0fe2b6a";

#[test]
fn a_failed_check_of_the_reference_is_no_check() {
    let git = |head: &str, status: &str| {
        let body =
            format!("case \"$*\" in\n*rev-parse*) echo {HEAD}; {head} ;;\n*) {status} ;;\nesac");
        ("tools/git", body)
    };
    let v3 = |format: &str, inspect: &str| {
        let body = format!("case $1 in\nformat) {format} ;;\ninspect) {inspect} ;;\nesac");
        ("v3", body)
    };
    let (made, good) = (
        "echo probe > \"$2\"",
        "echo catalog=Incremental metadata=42..47",
    );
    let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let hash = |body: &str| ("tools/sha256sum", body.to_owned());
    let cmp = |code: u32| ("tools/cmp", format!("exit {code}"));
    for ((name, body), reason) in [
        (git("exit 1", ":"), "is not in a checkout"),
        (git(":", "exit 1"), "git cannot tell"),
        (git(":", "echo fatal >&2; exit 128"), "git cannot tell"),
        (git(":", "echo ' M x'; exit 1"), "git cannot tell"),
        (git(":", "echo ' M x'"), "has changes"),
        (cmp(0), "is the program under test"),
        (cmp(2), "cannot compare"),
        (cmp(127), "cannot compare"),
        (v3("exit 1", good), "makes no v3 image"),
        (v3(&format!("{made}; exit 1"), good), "makes no v3 image"),
        (v3(made, &format!("{good}; exit 1")), "makes no v3 image"),
        (v3(made, &format!("{good} >&2")), "makes no v3 image"),
        (v3(made, ":"), "makes no v3 image"),
        (
            v3(made, "echo catalog=Paged metadata=42..47"),
            "makes no v3 image",
        ),
        (v3(made, "echo catalog=Incremental2"), "makes no v3 image"),
        (v3(made, "echo no catalog=Incremental"), "makes no v3 image"),
        (hash("exit 1"), "cannot hash"),
        (hash(&format!("echo '{digest}  -'; exit 1")), "cannot hash"),
        (hash(":"), "no SHA-256"),
        (hash("echo e3b0c442  -"), "no SHA-256"),
    ] {
        let stage = Stage::new();
        stage.script(name, &body);
        let before = stage.tree();
        let out = stage
            .command()
            .args(["--v3", "work", "1"])
            .output()
            .unwrap();
        stage.refused(&out, reason, &before);
        // None of these belongs to a run without v3.
        let out = stage.command().args(["work", "1"]).output().unwrap();
        assert_eq!(out.status.code(), REACHED, "{name}: {out:?}");
        assert!(!stage.path("work/v3.txt").exists());
    }
    // Without the program under test nobody can say that v3 is another one.
    let stage = Stage::new();
    fs::remove_file(stage.path("target/release/astrafs")).unwrap();
    let before = stage.tree();
    let out = stage
        .command()
        .args(["--v3", "work", "1"])
        .output()
        .unwrap();
    stage.refused(&out, "cannot compare", &before);
}

#[test]
fn the_record_has_the_whole_digest() {
    let stage = Stage::new();
    let out = stage
        .command()
        .args(["--v3", "work", "1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), REACHED);
    let record = fs::read_to_string(stage.path("work/v3.txt")).unwrap();
    let digest = std::process::Command::new("sha256sum")
        .arg(stage.path("v3"))
        .output()
        .unwrap();
    let digest = String::from_utf8(digest.stdout).unwrap();
    let digest = digest.split(' ').next().unwrap();
    assert_eq!(record, format!("revision={HEAD} sha256={digest}\n"));
}

/// The images of the trials are looked at as well: the new one, and once more before the
/// mount that is measured. A failed look ends the run before that mount and before any row.
///
/// The server has to be the program of `ASTRAFS_V3_BIN` itself, so here that is a copy of
/// bash. Its first argument is then the name of a script in the current directory.
#[test]
fn an_image_that_is_not_confirmed_is_not_measured() {
    // The look that fails, after that at the probe, and the mounts before it. In the control
    // none fails, and the workload ends the run.
    for (bad, mounts) in [(2, 0), (3, 1), (0, 2)] {
        for failure in ["echo catalog=Incremental; exit 1", "echo catalog=Compact"] {
            let stage = Stage::new();
            let bash = std::process::Command::new("bash")
                .args(["-c", "echo \"$BASH\""])
                .output()
                .unwrap();
            let bash = String::from_utf8(bash.stdout).unwrap();
            executable(&stage.path("v3"), &fs::read(bash.trim()).unwrap());
            stage.script("format", "echo image > \"$1\"");
            stage.script(
                "inspect",
                &format!(
                    "echo look >> looks\nif [ $(wc -l < looks) = {bad} ]; then {failure}\n\
                     else echo catalog=Incremental; fi"
                ),
            );
            stage.script("check", ":");
            stage.script(
                "mount",
                "echo mount >> mounts; : > mounted\nwhile [ -e mounted ]; do sleep 0.01; done",
            );
            stage.script("tools/mountpoint", "[ -e mounted ]");
            stage.script("tools/fusermount3", "rm mounted");
            stage.script("tools/dd", ":");
            stage.script(
                "target/release/examples/matched",
                "[ $1 = prepare ] || exit 71",
            );
            let out = stage
                .command()
                .args(["--v3", "work", "1"])
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stderr);
            if bad == 0 {
                assert_eq!(out.status.code(), REACHED, "{said}");
            } else {
                assert_eq!(out.status.code(), Some(1), "{said}");
                assert!(said.contains("the image of v3 is none"), "{said}");
            }
            let seen = fs::read_to_string(stage.path("mounts")).unwrap_or_default();
            assert_eq!(seen.lines().count(), mounts, "{said}");
            assert!(!stage.path("mounted").exists());
            let work = tree(&stage.path("work"));
            for table in ["matched.csv", "mounts.csv"] {
                let text = work[std::path::Path::new(table)].as_ref().unwrap();
                assert_eq!(text.iter().filter(|b| **b == b'\n').count(), 1, "{table}");
            }
        }
    }
}

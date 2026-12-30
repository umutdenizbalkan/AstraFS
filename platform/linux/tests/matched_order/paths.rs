// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! `run.sh` uses the directory and the program that it was given, also if a name ends with
//! a newline. The shell drops those from the output of a command, and what is left can be
//! the name of a neighbor.

use crate::stage::{REACHED, Stage, reference, tree};
use std::{
    fs,
    os::unix::fs::symlink,
    process::{Command, Stdio},
};

const NAMES: [&str; 4] = ["with a space", "results\n", "results\n\n", "results\n."];

/// The directory `name`, a link to it, and `results`, which a shell would make of its name.
fn neighbors(name: &str) -> Stage {
    let stage = Stage::new();
    for dir in ["results", name] {
        fs::create_dir(stage.path(dir)).unwrap();
    }
    symlink(stage.path(name), stage.path("alias")).unwrap();
    stage
}

#[test]
fn the_run_is_in_the_directory_that_was_given() {
    for options in [&[] as &[&str], &["--v3"]] {
        for name in NAMES {
            for given in [name, "alias"] {
                let stage = neighbors(name);
                let mut command = stage.command();
                let out = command.args(options).args([given, "1"]).output().unwrap();
                assert_eq!(out.status.code(), REACHED, "{name:?}: {out:?}");
                let image = stage.path(name).join("scratch/image");
                let seen = fs::read_to_string(stage.path("trials")).unwrap();
                let start = format!("format {} 262144 --", image.display());
                assert!(seen.starts_with(&start), "{seen:?}");
                assert_eq!(tree(&stage.path(name)).len(), 4 + options.len());
                assert!(tree(&stage.path("results")).is_empty(), "{name:?}");

                // The same with something in it.
                let stage = neighbors(name);
                fs::write(stage.path(name).join("marker"), "keep").unwrap();
                let before = stage.tree();
                let mut command = stage.command();
                let out = command.args(options).args([given, "1"]).output().unwrap();
                stage.refused(&out, "is not empty", &before);
            }
        }
    }
}

/// The program that is checked, hashed and run is the one that was given, and git looks at
/// the directory which that program is in.
#[test]
fn the_reference_is_the_program_that_was_given() {
    let programs = ["build/astrafs", "build/astrafs\n", "build\n/astrafs"];
    for (chosen, name) in programs.iter().enumerate() {
        for alias in [false, true] {
            let stage = Stage::new();
            for dir in ["build", "build\n"] {
                fs::create_dir(stage.path(dir)).unwrap();
            }
            for (i, name) in programs.iter().enumerate() {
                stage.script(name, &reference(&format!("echo {i} >> ran")));
            }
            stage.script(
                "tools/git",
                "printf '%s %s|' \"$1\" \"$2\" >> asked\ncase \"$*\" in\n\
                 *rev-parse*) echo f8af307d37038dbf377583c4e2ee0487c0fe2b6a ;;\nesac",
            );
            let path = stage.path(name);
            symlink(&path, stage.path("alias")).unwrap();
            let given = if alias {
                stage.path("alias")
            } else {
                path.clone()
            };
            let mut command = stage.command();
            command.env("ASTRAFS_V3_BIN", given);
            let out = command.args(["--v3", "work", "1"]).output().unwrap();
            assert_eq!(out.status.code(), REACHED, "{name:?}: {out:?}");
            // The two calls of the probe and the first format.
            let ran = fs::read_to_string(stage.path("ran")).unwrap();
            assert_eq!(ran, format!("{chosen}\n").repeat(3), "{name:?}");
            let asked = fs::read_to_string(stage.path("asked")).unwrap();
            let dir = path.parent().unwrap().display();
            assert_eq!(asked, format!("-C {dir}|").repeat(2), "{name:?}");
            // From its bytes, for sha256sum has its own way with such a name.
            let mut digest = Command::new("sha256sum");
            digest.stdin(Stdio::from(fs::File::open(&path).unwrap()));
            let digest = String::from_utf8(digest.output().unwrap().stdout).unwrap();
            let digest = digest.split(' ').next().unwrap();
            let record = fs::read_to_string(stage.path("work/v3.txt")).unwrap();
            assert!(record.ends_with(&format!(" sha256={digest}\n")), "{record}");
        }
    }
}

/// The text of a failed `realpath` is no path, even if it looks like one.
#[test]
fn a_path_that_cannot_be_resolved_is_refused() {
    for (fails, reason) in [
        ("work", "WORK: cannot resolve"),
        ("v3", "ASTRAFS_V3_BIN: cannot resolve"),
    ] {
        let stage = Stage::new();
        stage.script(
            "tools/realpath",
            &format!("echo \"$PWD/${{2##*/}}\"\n[ \"${{2##*/}}\" != {fails} ]"),
        );
        let before = stage.tree();
        let mut command = stage.command();
        let out = command.args(["--v3", "work", "1"]).output().unwrap();
        stage.refused(&out, reason, &before);
    }
}

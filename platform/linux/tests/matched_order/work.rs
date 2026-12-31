// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! `run.sh` takes an empty directory for itself, and a schedule that has runs.

use crate::{
    SCRIPT,
    stage::{REACHED, Stage, tree},
};
use std::{
    fs,
    os::unix::fs::symlink,
    path::Path,
    process::{Child, Command, Stdio},
};

const MODES: [&[&str]; 2] = [&[], &["--v3"]];
const USAGE: &str = "run.sh [--v3] WORK [TRIALS]";

/// The control of all refusals: the same stage reaches the first trial, and has written
/// nothing but the files of its own.
#[test]
fn an_empty_directory_reaches_the_first_trial() {
    for options in MODES {
        for count in [&[] as &[&str], &["1"], &["6"], &["9999"]] {
            let stage = Stage::new();
            let mut command = stage.command();
            let out = command.args(options).arg("work").args(count).output();
            let out = out.unwrap();
            assert_eq!(out.status.code(), REACHED, "{out:?}");
            let image = stage.path("work/scratch/image").display().to_string();
            let option = if options.is_empty() {
                "--experimental-format2"
            } else {
                "--incremental"
            };
            let call = format!("format {image} 262144 {option}");
            assert_eq!(stage.trials(), [call]);
            let found = tree(&stage.path("work"));
            let names: Vec<_> = found.keys().map(|p| p.to_str().unwrap()).collect();
            let files = ["matched.csv", "mnt", "mounts.csv", "scratch", "v3.txt"];
            assert_eq!(names, files[..4 + options.len()]);
            for table in ["matched.csv", "mounts.csv"] {
                let text = fs::read_to_string(stage.path("work").join(table)).unwrap();
                assert!(text.starts_with("path,trial,") && text.lines().count() == 1);
            }
            assert_eq!(fs::read_dir(stage.path("tmp")).unwrap().count(), 0);
        }
    }
}

#[test]
fn wrong_arguments_are_refused_before_anything_is_written() {
    let stage = Stage::new();
    fs::write(stage.path("file"), "a file").unwrap();
    let before = stage.tree();
    for options in MODES {
        let refuse = |arguments: &[&str], reason: &str| {
            let mut command = stage.command();
            let out = command.args(options).args(arguments).output().unwrap();
            stage.refused(&out, reason, &before);
            stage.refused(&out, USAGE, &before);
        };
        refuse(&[], "expected");
        refuse(&["work", "1", "1"], "expected");
        refuse(&["--order", "1", "1"], "expected");
        refuse(&["work", "1", "--order"], "expected");
        for work in ["", "nothing", "file", "--v4"] {
            refuse(&[work, "1"], "is no directory");
            refuse(&[work], "is no directory");
        }
        for count in [
            "",
            "0",
            "00",
            "01",
            "-1",
            "+1",
            " 1",
            "1 ",
            "1\n",
            "1.0",
            "1e3",
            "0x10",
            "six",
            "t",
            "--v3",
            "10000",
            "9223372036854775807",
            "9223372036854775808",
            "18446744073709551617",
        ] {
            refuse(&["work", count], "not a number from 1 to 9999");
            refuse(&["--order", count], "not a number from 1 to 9999");
        }
    }
}

#[test]
fn six_trials_are_the_default() {
    for (options, lines) in [(&["--order"] as &[&str], 30), (&["--v3", "--order"], 36)] {
        // Without a program, a target or a directory.
        let print = |count: &[&str]| {
            let mut command = Command::new("bash");
            command
                .env_remove("ASTRAFS_V3_BIN")
                .env_remove("ASTRAFS_BASE");
            let out = command.arg(SCRIPT).args(options).args(count).output();
            let out = out.unwrap();
            assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let default = print(&[]);
        assert_eq!(default.lines().count(), lines);
        assert_eq!(default, print(&["6"]));
        assert_eq!(print(&["9999"]).lines().count(), lines / 6 * 9_999);
    }
}

/// Whatever is in the directory, the run touches nothing in it and nothing that a link in
/// it leads to.
#[test]
fn a_directory_with_anything_in_it_is_left_alone() {
    let names = [
        "image",
        "matched.csv",
        "mounts.csv",
        "v3.txt",
        "mnt",
        "scratch",
        "other",
        ".hidden",
        "\n",
    ];
    for options in MODES {
        let refuse = |make: &dyn Fn(&Stage)| {
            let stage = Stage::new();
            fs::write(stage.path("outside"), "outside").unwrap();
            make(&stage);
            let before = stage.tree();
            let mut command = stage.command();
            let out = command.args(options).args(["work", "1"]).output().unwrap();
            stage.refused(&out, "is not empty", &before);
        };
        for name in names {
            let at = |stage: &Stage| stage.path("work").join(name);
            refuse(&|stage| fs::write(at(stage), "original").unwrap());
            refuse(&|stage| fs::create_dir(at(stage)).unwrap());
            refuse(&|stage| symlink(stage.path("outside"), at(stage)).unwrap());
            refuse(&|stage| symlink(stage.path("nothing"), at(stage)).unwrap());
        }
        // An earlier run.
        refuse(&|stage| {
            for name in &names[..4] {
                fs::write(stage.path("work").join(name), name).unwrap();
            }
            fs::create_dir(stage.path("work/mnt")).unwrap();
        });
    }
}

/// Of the runs that start together one goes on. The others leave its files alone.
#[test]
fn one_run_takes_the_directory() {
    for options in MODES {
        for _ in 0..4 {
            let stage = Stage::new();
            let start = |_| {
                let mut command = stage.command();
                command.args(options).args(["work", "1"]);
                command.stdout(Stdio::piped()).stderr(Stdio::piped());
                command.spawn().unwrap()
            };
            let runs: Vec<Child> = (0..8).map(start).collect();
            let mut won = 0;
            for run in runs {
                let out = run.wait_with_output().unwrap();
                let said = String::from_utf8_lossy(&out.stderr);
                if out.status.code() == REACHED {
                    won += 1;
                } else {
                    assert_eq!(out.status.code(), Some(1), "{said}");
                    assert!(said.contains("cannot take") || said.contains("is not empty"));
                }
            }
            assert_eq!((won, stage.trials().len()), (1, 1));
            assert_eq!(tree(&stage.path("work")).len(), 4 + options.len());
        }
    }
}

/// The claim is a lock, because not every `mkdir` tells two runs of the same moment apart.
#[test]
fn a_run_that_goes_on_keeps_the_directory() {
    for options in MODES {
        let stage = Stage::new();
        let before = stage.tree();
        let claim = fs::File::open(stage.path("work")).unwrap();
        claim.lock().unwrap();
        let start = || {
            let mut command = stage.command();
            command.args(options).args(["work", "1"]).output().unwrap()
        };
        stage.refused(&start(), "cannot take", &before);
        drop(claim);
        assert_eq!(start().status.code(), REACHED);
    }
}

/// The same between the look at the directory and the claim, where a test with real
/// programs would have to be lucky.
#[test]
fn a_late_neighbor_keeps_its_files() {
    for options in MODES {
        for (theirs, reason) in [
            ("mnt/file", "cannot take"),
            ("matched.csv", "is not empty"),
            (".hidden", "is not empty"),
        ] {
            let stage = Stage::new();
            let before = stage.tree();
            // The first directory of the run is its claim. Somebody is faster.
            let faster = format!(
                "PATH=/usr/bin:/bin\nmkdir -p \"$(dirname work/{theirs})\"\n\
                 echo theirs > work/{theirs}\nexec mkdir \"$@\""
            );
            stage.script("tools/mkdir", &faster);
            let mut command = stage.command();
            let out = command.args(options).args(["work", "1"]).output().unwrap();
            let after = stage.tree();
            stage.refused(&out, reason, &after);
            let mut new = after;
            new.retain(|path, _| !before.contains_key(path));
            assert!(new.remove(Path::new("tools/mkdir")).is_some());
            let file = new
                .remove(Path::new("work").join(theirs).as_path())
                .unwrap();
            assert_eq!(file.unwrap(), b"theirs\n");
            // At most the directory of that file is left.
            assert_eq!(new.len(), usize::from(theirs.contains('/')), "{new:?}");
        }
    }
}

/// An order that ends early is no order. Bash takes `echo` from the environment here.
#[test]
fn a_failed_order_is_no_schedule() {
    for options in MODES {
        for broken in [
            "() { return 1; }",
            // One line in the middle, with an error and without.
            "() { [ \"$*\" != '1 format2-digests own' ] && builtin echo \"$@\"; }",
            "() { [ \"$*\" = '1 format2-digests own' ] || builtin echo \"$@\"; }",
        ] {
            let stage = Stage::new();
            let before = stage.tree();
            let mut command = stage.command();
            command.env("BASH_FUNC_echo%%", broken);
            let out = command.args(options).args(["work", "2"]).output().unwrap();
            stage.refused(&out, "the order", &before);
            // The list alone. Nobody can see a line that is missing without an error.
            if !broken.contains("||") {
                let mut command = stage.command();
                command.env("BASH_FUNC_echo%%", broken);
                let out = command.args(options).arg("--order").output().unwrap();
                assert_eq!(out.status.code(), Some(1), "{broken}");
            }
        }
        let stage = Stage::new();
        let full = fs::File::options().write(true).open("/dev/full").unwrap();
        let mut command = stage.command();
        let out = command.args(options).arg("--order").stdout(full).output();
        assert_eq!(out.unwrap().status.code(), Some(1));
    }
}

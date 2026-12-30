// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The order of the runs in `examples/matched/run.sh`, as the script itself prints it. It
//! runs the lines of the same function. And that no program but the pinned one can stand
//! for v3, and what the script does before its first trial. Nothing is mounted.

#[path = "matched_order/paths.rs"]
mod paths;
#[path = "matched_order/reference.rs"]
mod reference;
#[path = "matched_order/stage.rs"]
mod stage;
#[path = "matched_order/work.rs"]
mod work;

use stage::executable;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    process::Command,
};

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/matched/run.sh");
const PATHS: [&str; 6] = [
    "v3",
    "format2",
    "format2-digests",
    "format2-data-check",
    "ext4",
    "xfs",
];

/// Path and build of each run, by trial, with v3 and all others.
fn order(trials: usize, base: bool) -> Vec<Vec<(String, String)>> {
    listed(&["--v3"], trials, base)
}

fn listed(options: &[&str], trials: usize, base: bool) -> Vec<Vec<(String, String)>> {
    let mut command = Command::new("bash");
    command.arg(SCRIPT).args(options);
    command.args(["--order", &trials.to_string()]);
    command.env_remove("ASTRAFS_BASE");
    if base {
        command.env("ASTRAFS_BASE", "/nowhere");
    }
    let out = command.output().unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    let mut all = vec![Vec::new(); trials];
    let mut last = 1;
    for line in String::from_utf8(out.stdout).unwrap().lines() {
        let [trial, path, build] = line.split(' ').collect::<Vec<_>>()[..] else {
            panic!("{line}");
        };
        let trial: usize = trial.parse().unwrap();
        assert!(trial == last || trial == last + 1, "{line}");
        last = trial;
        all[trial - 1].push((path.to_owned(), build.to_owned()));
    }
    all
}

/// The paths of a trial, with the two builds of one as one run.
fn paths(trial: &[(String, String)]) -> Vec<&str> {
    let mut all: Vec<_> = trial.iter().map(|run| run.0.as_str()).collect();
    all.dedup();
    all
}

#[test]
fn six_trials_are_balanced() {
    for base in [false, true] {
        let trials = order(6, base);
        let mut places = BTreeSet::new();
        let mut before = BTreeMap::new();
        let mut neighbors = BTreeSet::new();
        for trial in &trials {
            let row = paths(trial);
            assert_eq!(BTreeSet::from_iter(&row), BTreeSet::from_iter(&PATHS));
            assert_eq!(row.len(), 6);
            for (i, path) in row.iter().enumerate() {
                places.insert((path.to_string(), i));
                for later in &row[i + 1..] {
                    let pair = (path.to_string(), later.to_string());
                    *before.entry(pair).or_insert(0) += 1;
                }
            }
            for pair in row.windows(2) {
                neighbors.insert((pair[0].to_string(), pair[1].to_string()));
            }
        }
        // Six trials with six places have no room for a repetition in any of these.
        assert_eq!(places.len(), 36, "each path at each place");
        assert_eq!(before.len(), 30);
        assert!(before.values().all(|n| *n == 3), "{before:?}");
        assert_eq!(neighbors.len(), 30, "each path directly after each other");
    }
}

/// Both builds of a path run side by side, each first in half of the trials, and over
/// twelve trials once at each place of the path.
#[test]
fn both_builds_go_first_equally_often() {
    let trials = order(12, true);
    let mut first = BTreeSet::new();
    for (t, trial) in trials.iter().enumerate() {
        assert_eq!(trial.len(), 9);
        let row = paths(trial);
        for (i, path) in row.iter().enumerate() {
            let builds: Vec<_> = trial
                .iter()
                .filter(|r| r.0 == *path)
                .map(|r| &r.1)
                .collect();
            if ["v3", "ext4", "xfs"].contains(path) {
                assert_eq!(builds, ["own"]);
            } else {
                let mut sorted = builds.clone();
                sorted.sort();
                assert_eq!(sorted, ["base", "own"]);
                assert!(first.insert((path.to_string(), builds[0].clone(), i, t / 6)));
            }
        }
    }
    for path in &PATHS[1..4] {
        for build in ["own", "base"] {
            let of = |half: Option<usize>| -> Vec<usize> {
                let hit = |f: &&(String, String, usize, usize)| {
                    f.0 == *path && f.1 == build && half.is_none_or(|h| h == f.3)
                };
                first.iter().filter(hit).map(|f| f.2).collect()
            };
            assert_eq!(of(Some(0)).len(), 3, "{path} {build}");
            assert_eq!(of(Some(1)).len(), 3, "{path} {build}");
            assert_eq!(of(None), [0, 1, 2, 3, 4, 5], "{path} {build}");
        }
    }
}

/// The run of CI: every path once, without v3.
#[test]
fn one_trial_without_v3_has_every_other_path() {
    let trials = listed(&[], 1, false);
    let runs: Vec<_> = trials[0]
        .iter()
        .map(|r| (r.0.as_str(), r.1.as_str()))
        .collect();
    assert_eq!(runs.len(), 5);
    assert!(PATHS[1..].iter().all(|p| runs.contains(&(p, "own"))));
}

/// Leaving v3 out changes nothing about the others: the same order, so that each path is
/// before each other one in three of six trials.
#[test]
fn the_other_paths_keep_their_order_without_v3() {
    for base in [false, true] {
        let mut with = order(12, base);
        for trial in &mut with {
            let count = trial.len();
            trial.retain(|run| run.0 != "v3");
            assert_eq!(trial.len(), count - 1);
        }
        assert_eq!(listed(&[], 12, base), with);
    }
}

/// A request for v3 fails before anything is written if the program is not there, is no
/// program, or is a build of another revision, such as the one under test.
#[test]
fn only_a_build_of_the_pinned_revision_stands_for_v3() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let copy = dir.path().join("astrafs");
    let own = env!("CARGO_BIN_EXE_astrafs");
    fs::create_dir(&work).unwrap();
    fs::copy(own, &copy).unwrap();
    let nothing = dir.path().join("nothing");
    // The program of these tests can be in the checkout of its source or outside of any.
    let revision = "f8af307d37038dbf377583c4e2ee0487c0fe2b6a";
    for (program, reason) in [
        (None, "--v3 needs ASTRAFS_V3_BIN"),
        (Some(nothing.as_path()), "is no program"),
        (Some(work.as_path()), "is no program"),
        (Some(copy.as_path()), "is not in a checkout"),
        (Some(Path::new(own)), "checkout of"),
    ] {
        let mut command = Command::new("bash");
        command.args([SCRIPT, "--v3"]).arg(&work).arg("1");
        command.env_remove("ASTRAFS_V3_BIN");
        command.env("GIT_CEILING_DIRECTORIES", dir.path());
        if let Some(program) = program {
            command.env("ASTRAFS_V3_BIN", program);
        }
        let out = command.output().unwrap();
        let said = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains(reason), "{said}");
        assert_eq!(said.contains("is no program"), !said.contains(revision));
        assert!(out.stdout.is_empty());
        assert_eq!(fs::read_dir(&work).unwrap().count(), 0, "{said}");
    }
}

/// Each check of the program alone. A `git` of this test names the revision, so that
/// everything before the check in question passes.
#[test]
fn a_mislabeled_program_does_not_stand_for_v3() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    fs::create_dir_all(path("target/release")).unwrap();
    fs::create_dir(path("work")).unwrap();
    fs::create_dir(path("tools")).unwrap();
    let own = env!("CARGO_BIN_EXE_astrafs");
    fs::copy(own, path("target/release/astrafs")).unwrap();
    fs::copy(own, path("copy")).unwrap();
    // The same source in another build: other bytes, and it still runs.
    let mut other = fs::read(own).unwrap();
    other.push(0);
    executable(&path("other"), &other);

    let pinned = "f8af307d37038dbf377583c4e2ee0487c0fe2b6a";
    let main = "1d7784167807d6e731737bfa0a04406dc7948903";
    for (program, revision, changes, reason) in [
        ("other", main, "", "is at 1d77841"),
        ("other", pinned, " M core/src/lib.rs", "has changes"),
        ("copy", pinned, "", "is the program under test"),
        ("other", pinned, "", "makes no v3 image"),
    ] {
        let git = format!(
            "#!/bin/sh\ncase \"$*\" in\n*rev-parse*) echo {revision} ;;\n*) echo '{changes}' ;;\nesac\n"
        );
        executable(&path("tools/git"), git.as_bytes());
        let path_of_all = std::env::var("PATH").unwrap();
        let tools = format!("{}:{path_of_all}", path("tools").display());
        let out = Command::new("bash")
            .args([SCRIPT, "--v3"])
            .arg(path("work"))
            .arg("1")
            .env("PATH", tools)
            .env("ASTRAFS_TARGET", path("target"))
            .env("ASTRAFS_V3_BIN", path(program))
            .output()
            .unwrap();
        let said = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains(reason), "{said}");
        assert!(out.stdout.is_empty());
        assert_eq!(fs::read_dir(path("work")).unwrap().count(), 0, "{said}");
    }
}

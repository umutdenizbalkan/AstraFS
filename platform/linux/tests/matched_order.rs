// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The order of the runs in `examples/matched/run.sh`, as the script itself prints it. It
//! runs the lines of the same function. Nothing is mounted.

use std::{
    collections::{BTreeMap, BTreeSet},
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

/// Path and build of each run, by trial.
fn order(trials: usize, base: bool) -> Vec<Vec<(String, String)>> {
    let mut command = Command::new("bash");
    command.args([SCRIPT, "--order", &trials.to_string()]);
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
        assert_eq!(trial.len(), 10);
        let row = paths(trial);
        for (i, path) in row.iter().enumerate() {
            let builds: Vec<_> = trial
                .iter()
                .filter(|r| r.0 == *path)
                .map(|r| &r.1)
                .collect();
            if ["ext4", "xfs"].contains(path) {
                assert_eq!(builds, ["own"]);
            } else {
                let mut sorted = builds.clone();
                sorted.sort();
                assert_eq!(sorted, ["base", "own"]);
                assert!(first.insert((path.to_string(), builds[0].clone(), i, t / 6)));
            }
        }
    }
    for path in &PATHS[..4] {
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

/// The run of CI: every path once.
#[test]
fn one_trial_has_every_path() {
    let trials = order(1, false);
    let runs: Vec<_> = trials[0]
        .iter()
        .map(|r| (r.0.as_str(), r.1.as_str()))
        .collect();
    assert_eq!(runs.len(), 6);
    assert!(PATHS.iter().all(|p| runs.contains(&(p, "own"))));
}

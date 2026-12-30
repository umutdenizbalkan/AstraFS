// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A private stage for `run.sh` with stand-ins for every program that it calls. The
//! program under test ends its first format with code 71, so a run stops at its first trial.

use crate::SCRIPT;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::TempDir;

/// The code of a run that has reached its first trial.
pub const REACHED: Option<i32> = Some(71);

const TRIAL: &str = "echo \"$*\" >> \"$TRIALS_SEEN\"; exit 71";

/// A stand-in for the program of v3 that runs `first` at each call.
pub fn reference(first: &str) -> String {
    format!(
        "{first}\ncase \"$1 $3\" in\n'format 128') echo probe > \"$2\" ;;\nformat*) {TRIAL} ;;\n\
         inspect*) printf 'volume=0 blocks=128 headers=Both\\ncatalog=Incremental \
         metadata=42..47\\n' ;;\n*) exit 95 ;;\nesac"
    )
}

/// A program at `path`. Another process writes it: a test that starts a program at this
/// moment would take an open file along, and then nobody can run it.
pub fn executable(path: &Path, bytes: &[u8]) {
    let source = path.with_extension("source");
    fs::write(&source, bytes).unwrap();
    let mut install = Command::new("install");
    install.args(["-m", "755"]).arg(&source).arg(path);
    assert!(install.status().unwrap().success());
    fs::remove_file(source).unwrap();
}

/// What is at each path below a directory: the bytes of a file, the target of a link, or
/// nothing for a directory.
pub type Tree = BTreeMap<PathBuf, Option<Vec<u8>>>;

pub fn tree(root: &Path) -> Tree {
    let mut all = Tree::new();
    let mut open = vec![root.to_owned()];
    while let Some(dir) = open.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let kind = path.symlink_metadata().unwrap().file_type();
            let found = if kind.is_symlink() {
                let target = fs::read_link(&path).unwrap();
                Some(target.into_os_string().into_encoded_bytes())
            } else if kind.is_dir() {
                open.push(path.clone());
                None
            } else {
                Some(fs::read(&path).unwrap())
            };
            all.insert(path.strip_prefix(root).unwrap().to_owned(), found);
        }
    }
    all
}

pub struct Stage {
    dir: TempDir,
}

impl Stage {
    pub fn new() -> Self {
        let stage = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        for dir in ["work", "tools", "tmp", "target/release/examples"] {
            fs::create_dir_all(stage.path(dir)).unwrap();
        }
        stage.script("target/release/astrafs", TRIAL);
        for name in [
            "mount",
            "umount",
            "fusermount3",
            "losetup",
            "mkfs.ext4",
            "mkfs.xfs",
            "e2fsck",
            "xfs_repair",
            "dd",
        ] {
            stage.script(&format!("tools/{name}"), "exit 94");
        }
        stage.script("tools/sync", "exit 0");
        // The pinned program in its clean checkout.
        stage.script(
            "tools/git",
            "case \"$*\" in\n*rev-parse*) echo f8af307d37038dbf377583c4e2ee0487c0fe2b6a ;;\n\
             *status*) ;;\n*) exit 99 ;;\nesac",
        );
        stage.script("v3", &reference(":"));
        stage
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn script(&self, name: &str, body: &str) {
        executable(&self.path(name), format!("#!/bin/sh\n{body}\n").as_bytes());
    }

    pub fn command(&self) -> Command {
        let mut command = Command::new("bash");
        let tools = self.path("tools").into_os_string().into_string().unwrap();
        command
            .arg(SCRIPT)
            .current_dir(self.dir.path())
            .env(
                "PATH",
                format!("{tools}:{}", std::env::var("PATH").unwrap()),
            )
            .env("TMPDIR", self.path("tmp"))
            .env("ASTRAFS_TARGET", self.path("target"))
            .env("ASTRAFS_V3_BIN", self.path("v3"))
            .env("TRIALS_SEEN", self.path("trials"))
            .env_remove("ASTRAFS_BASE");
        command
    }

    /// The first calls of the trials.
    pub fn trials(&self) -> Vec<String> {
        let seen = fs::read_to_string(self.path("trials")).unwrap_or_default();
        seen.lines().map(str::to_owned).collect()
    }

    /// The run was refused for `reason`, no trial began and the stage is `before`.
    pub fn refused(&self, out: &Output, reason: &str, before: &Tree) {
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{reason}: {said}");
        assert!(said.contains("run.sh: "), "{reason}: {said}");
        assert!(said.contains(reason), "{reason}: {said}");
        assert!(out.stdout.is_empty(), "{reason}");
        assert!(tree(self.dir.path()) == *before, "{reason}: {said}");
    }

    pub fn tree(&self) -> Tree {
        tree(self.dir.path())
    }
}

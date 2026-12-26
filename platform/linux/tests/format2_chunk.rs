// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! `Chunk` through a real mount. The mount cannot build such a tree itself, so the
//! simulator's fixture of 8 levels becomes the first group of a volume with two.
//! Run explicitly on Linux with access to /dev/fuse and fusermount3.

#[allow(dead_code)]
#[path = "../../simulator/tests/format2_files/bench.rs"]
mod bench;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2_trees/desk.rs"]
mod desk;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2/fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2_files/graft.rs"]
mod graft;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2_trees/grove.rs"]
mod grove;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2_files/model.rs"]
mod model;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2/rig.rs"]
mod rig;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2_files/tall.rs"]
mod tall;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2_names/world.rs"]
mod world;

use astrafs_core::format2::{
    Context,
    fsck::{Code, Options, Status},
    mkfs::{self, MkfsConfig},
};
use astrafs_linux::{
    Image,
    format2::{Checked, check},
};
use bench::{DATA_CHECK, DIGESTS, Mode, PLAIN};
use nix::libc::EIO;
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};
use tempfile::tempdir;

const B: usize = 4096;

struct Mounted {
    server: Child,
    roots: [PathBuf; 2],
}

impl Mounted {
    /// Both groups, without a checkpoint that only time asks for.
    fn start(image: &Path, roots: &[PathBuf; 2]) -> Self {
        let device = || roots.each_ref().map(|r| r.metadata().unwrap().dev());
        let before = device();
        let mut command = Command::new(env!("CARGO_BIN_EXE_astrafs"));
        command.arg("mount").arg(image).arg("--groups");
        command.arg("1").arg(&roots[0]).arg("2").arg(&roots[1]);
        command.args(["--experimental-format2", "--idle-checkpoint", "0"]);
        let mut mounted = Self {
            server: command.stderr(Stdio::null()).spawn().unwrap(),
            roots: roots.clone(),
        };
        let start = Instant::now();
        while device().iter().zip(&before).any(|(a, b)| a == b) {
            assert_eq!(mounted.server.try_wait().unwrap(), None);
            assert!(start.elapsed() < Duration::from_secs(20));
            sleep(Duration::from_millis(5));
        }
        mounted
    }

    fn unmount(&self) {
        for root in &self.roots {
            for _ in 0..100 {
                let mut command = Command::new("fusermount3");
                let done = command.args(["-u", "-q"]).arg(root).status().unwrap();
                if done.success() {
                    break;
                }
                sleep(Duration::from_millis(20));
            }
        }
    }

    fn finish(mut self) {
        self.unmount();
        assert!(self.server.wait().unwrap().success());
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if self.server.try_wait().unwrap().is_none() {
            self.unmount();
            let _ = self.server.kill();
            let _ = self.server.wait();
        }
    }
}

/// A volume of two such groups. The first one has the blocks of the fixture.
fn volume(path: &Path, image: &astrafs_simulator::Image, ctx: &Context, mode: Mode) {
    let blocks = ctx.group.end();
    let config = MkfsConfig {
        blocks: 2 * blocks - 2,
        groups: 2,
        journal: 512,
        volume_id: ctx.volume_id,
        hash_key: ctx.hash_key,
        label: [0; 64],
        integrity: mode.integrity,
        time: Default::default(),
    };
    let mut file = Image::create(path, config.blocks).unwrap();
    let decoded = mkfs::format(&mut file, &config).unwrap();
    drop(file);
    let own = Context::new(&decoded, 1).unwrap();
    assert_eq!(own.group, ctx.group);
    let file = OpenOptions::new().write(true).open(path).unwrap();
    for block in 2..blocks {
        let page = image.block(block).unwrap();
        // The file is new, so the others are zero already.
        if page != [0; B] || block < ctx.group.data_start() {
            file.write_all_at(&page, block * B as u64).unwrap();
        }
    }
}

fn checked(image: &Path) -> Checked {
    let options = Options {
        data: true,
        ..Options::default()
    };
    check(image, options).unwrap().unwrap()
}

/// How often the check has found what. The fixture marks blocks as used that no
/// file has. Only the free count of the anchor may change.
fn findings(checked: &Checked) -> BTreeMap<String, u64> {
    let all = checked
        .findings
        .iter()
        .filter(|f| f.code != Code::FreeCount);
    let mut counts = BTreeMap::new();
    for finding in all {
        *counts.entry(format!("{:?}", finding.code)).or_default() += 1;
    }
    counts
}

fn refusal(mode: Mode) {
    let dir = tempdir().unwrap();
    let image = dir.path().join("image");
    let roots = ["one", "two"].map(|n| dir.path().join(n));
    roots.iter().for_each(|r| fs::create_dir(r).unwrap());
    let tall = tall::fixture(mode, 8, true);
    volume(&image, &tall.image, &tall.ctx, mode);
    let before = findings(&checked(&image));

    let mounted = Mounted::start(&image, &roots);
    let path = roots[0].join("file0");
    let file = OpenOptions::new().read(true).write(true).open(&path);
    let file = file.unwrap();
    // One acknowledged change of the same file, and one of the other group.
    file.write_all_at(&[0x5a; B], 0).unwrap();
    fs::write(roots[1].join("other"), "before").unwrap();
    let old = fs::read(&path).unwrap();
    let state = path.metadata().unwrap();
    assert!(old[..B] == [0x5a; B] && old.len() as u64 == state.len());

    let (at, bytes) = (tall.op_start(), tall.op_bytes());
    assert!(at > state.len());
    let written = image.metadata().unwrap();
    sleep(Duration::from_millis(20));
    for _ in 0..3 {
        let error = file.write_all_at(&bytes, at).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(EIO));
    }
    // Not one block was written, not even beside the volume's state.
    let now = image.metadata().unwrap();
    let time = |m: &fs::Metadata| (m.mtime(), m.mtime_nsec(), m.blocks());
    assert_eq!(time(&now), time(&written));
    let same = path.metadata().unwrap();
    assert_eq!((same.len(), same.blocks()), (state.len(), state.blocks()));
    assert_eq!(same.modified().unwrap(), state.modified().unwrap());
    assert!(fs::read(&path).unwrap() == old);

    // Neither this group nor the other one has stopped.
    file.sync_all().unwrap();
    fs::write(roots[0].join("new"), "new").unwrap();
    fs::write(roots[1].join("other"), "after").unwrap();
    // A smaller step: the file ends behind its last blocks first.
    let copy = |root: &Path| File::open(root.join("file0")).unwrap();
    file.set_len(at).unwrap();
    file.write_all_at(&bytes, at).unwrap();
    drop(file);
    mounted.finish();

    let after = checked(&image);
    assert_eq!(findings(&after), before);
    assert_eq!(after.report.pending, 0);
    println!("CHUNK,{mode:?},{:?},{before:?}", after.report.status());
    assert_ne!(
        after.report.status(),
        Status::Clean,
        "the fixture has leaks"
    );

    let mounted = Mounted::start(&image, &roots);
    let mut page = vec![0; B];
    let file = copy(&roots[0]);
    file.read_exact_at(&mut page, at).unwrap();
    assert!(page == bytes);
    let mut whole = vec![0; at as usize];
    file.read_exact_at(&mut whole, 0).unwrap();
    assert!(whole[..old.len()] == old && whole[old.len()..].iter().all(|b| *b == 0));
    assert_eq!(fs::read(roots[1].join("other")).unwrap(), b"after");
    assert_eq!(fs::read(roots[0].join("new")).unwrap(), b"new");
    drop(file);
    mounted.finish();
}

#[test]
#[ignore = "requires FUSE"]
fn a_tree_too_high_for_a_chunk_is_eio_plain() {
    refusal(PLAIN);
}

#[test]
#[ignore = "requires FUSE"]
fn a_tree_too_high_for_a_chunk_is_eio_digests() {
    refusal(DIGESTS);
}

#[test]
#[ignore = "requires FUSE"]
fn a_tree_too_high_for_a_chunk_is_eio_data_check() {
    refusal(DATA_CHECK);
}

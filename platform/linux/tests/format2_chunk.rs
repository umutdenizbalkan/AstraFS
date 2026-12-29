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
#[path = "format2_mount/recorder.rs"]
mod recorder;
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
    attributes::AttributeUpdate,
    fsck::{Code, Options, Status},
    mkfs::{self, MkfsConfig},
};
use astrafs_linux::{
    Image,
    format2::{Checked, check},
};
use bench::{DATA_CHECK, DIGESTS, Mode, PLAIN};
use nix::{
    libc::EIO,
    unistd::{getegid, geteuid},
};
use recorder::Recorder;
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};
use tempfile::tempdir;

const B: usize = 4096;

/// The recorder asks for one to cut its log. Nothing here does.
struct Rng;
impl Rng {
    fn below(&mut self, _: usize) -> usize {
        0
    }
}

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

    /// End the server without a chance to write anything.
    fn kill(mut self) {
        self.server.kill().unwrap();
        self.server.wait().unwrap();
        self.unmount();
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

/// The inodes of the fixture belong to the user of this test. The kernel decides by the
/// stored owner, and only the superuser would get at the files of others.
fn given_to_us(
    image: &astrafs_simulator::Image,
    ctx: &Context,
    mode: Mode,
) -> astrafs_simulator::Image {
    let update = AttributeUpdate {
        uid: Some(geteuid().as_raw()),
        gid: Some(getegid().as_raw()),
        ..Default::default()
    };
    let ((), image) = world::on(image, ctx, mode.order, |w| {
        for number in 1..=3 {
            w.plan(|ns, plan| ns.set_attributes(plan, bench::id(number), &update, world::at(1)))
                .unwrap();
        }
        w.checkpoint();
    });
    image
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
        uid: geteuid().as_raw(),
        gid: getegid().as_raw(),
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

/// The complete check of the image. Its counts have every finding, also those that
/// are not listed.
fn checked(image: &Path) -> Checked {
    let options = Options {
        data: true,
        shown: u64::MAX,
    };
    let checked = check(image, options).unwrap().unwrap();
    assert_eq!(checked.report.omitted, 0);
    checked
}

/// Clean, with nothing found at all but the free count of an anchor, which may lag
/// behind plain data writes.
fn clean(image: &Path, what: &str) {
    let checked = checked(image);
    let found: Vec<_> = checked.report.counts.iter().collect();
    println!("CHECK,{what},{:?},{found:?}", checked.report.status());
    assert_eq!(checked.report.status(), Status::Clean, "{what}: {found:?}");
    assert_eq!(checked.report.pending, 0, "{what}");
    assert!(found.iter().all(|(code, _)| *code == Code::FreeCount));
}

/// Everything that `stat` tells about a file.
fn attributes(path: &Path) -> impl PartialEq + std::fmt::Debug + use<> {
    let m = path.metadata().unwrap();
    let times = [m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()];
    let owner = (m.mode(), m.uid(), m.gid(), m.nlink());
    (m.ino(), m.len(), m.blocks(), times, owner)
}

/// What the tests know about the two groups.
struct Case<'a> {
    recorder: &'a Recorder,
    roots: &'a [PathBuf; 2],
    at: u64,
    bytes: Vec<u8>,
}

impl Case<'_> {
    /// The write is refused, and nobody can tell that it was tried.
    fn refused(&self) {
        let path = self.roots[0].join("file0");
        let file = OpenOptions::new().read(true).write(true).open(&path);
        let file = file.unwrap();
        let old = fs::read(&path).unwrap();
        let names = ["file0", "file1", ""].map(|n| self.roots[0].join(n));
        let before = names.each_ref().map(|n| attributes(n));
        assert!(self.at > old.len() as u64);
        let events = self.recorder.len();
        for _ in 0..3 {
            let error = file.write_all_at(&self.bytes, self.at).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(EIO));
        }
        let (writes, flushes) = self.recorder.writes_and_flushes(events);
        println!("REFUSED,3 calls,writes={writes},flushes={flushes},events before={events}");
        assert_eq!((writes, flushes), (0, 0));
        assert_eq!(names.each_ref().map(|n| attributes(n)), before);
        assert!(fs::read(&path).unwrap() == old);
        // Nor does it follow later.
        file.sync_all().unwrap();
        assert_eq!(self.recorder.len(), events);
    }

    /// A change of the file and new files in both groups, each of which reaches the
    /// device.
    fn usable(&self, tag: u8) {
        let path = self.roots[0].join("file0");
        let file = OpenOptions::new().write(true).open(path).unwrap();
        let events = self.recorder.len();
        file.write_all_at(&[tag; B], 0).unwrap();
        assert!(self.recorder.len() > events, "the recorder sees writes");
        for root in self.roots {
            let events = self.recorder.len();
            fs::write(root.join(format!("new{tag}")), [tag; 100]).unwrap();
            assert!(self.recorder.writes_and_flushes(events).1 > 0);
        }
    }

    /// The contents after `usable` with each of `tags`. `old` is what the file began with.
    fn contents(&self, tags: &[u8], old: &[u8]) {
        let whole = fs::read(self.roots[0].join("file0")).unwrap();
        assert_eq!(whole.len(), old.len());
        assert_eq!(whole[..B], [*tags.last().unwrap(); B]);
        assert!(whole[B..] == old[B..]);
        for root in self.roots {
            for tag in tags {
                let new = fs::read(root.join(format!("new{tag}"))).unwrap();
                assert_eq!(new, [*tag; 100]);
            }
        }
    }
}

fn refusal(mode: Mode) {
    let dir = tempdir().unwrap();
    let image = dir.path().join("image");
    let roots = ["one", "two"].map(|n| dir.path().join(n));
    roots.iter().for_each(|r| fs::create_dir(r).unwrap());
    let tall = tall::fixture(mode, 8, true);
    let mine = given_to_us(&tall.image, &tall.ctx, mode);
    volume(&image, &mine, &tall.ctx, mode);
    let (at, bytes) = (tall.op_start(), tall.op_bytes());
    drop((tall.image, mine));
    let base = checked(&image);
    let found: Vec<_> = base.report.counts.iter().collect();
    assert_eq!((base.report.status(), found), (Status::Clean, Vec::new()));

    // The server writes to the image through this, so it sees every write and flush.
    let recorder = Recorder::over(&image);
    let source = recorder.image();
    let case = Case {
        recorder: &recorder,
        roots: &roots,
        at,
        bytes,
    };

    // The refusal in a fresh mount, after changes, and then an orderly end.
    let mounted = Mounted::start(&source, &roots);
    let old = fs::read(roots[0].join("file0")).unwrap();
    case.refused();
    case.usable(1);
    case.refused();
    case.usable(2);
    mounted.finish();
    clean(&source, "after a checkpoint");

    // The same, and the server is killed with transactions in the journals.
    let mounted = Mounted::start(&source, &roots);
    case.contents(&[1, 2], &old);
    case.usable(3);
    case.refused();
    mounted.kill();
    assert_eq!(checked(&source).report.pending, 2, "both have to replay");
    let mounted = Mounted::start(&source, &roots);
    case.contents(&[1, 2, 3], &old);
    case.refused();
    mounted.finish();
    clean(&source, "after a recovery");

    // A smaller step: the file ends behind its last blocks first.
    let mounted = Mounted::start(&source, &roots);
    let path = roots[0].join("file0");
    let file = OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(at).unwrap();
    file.write_all_at(&case.bytes, at).unwrap();
    drop(file);
    mounted.finish();
    clean(&source, "after the smaller step");
    let mounted = Mounted::start(&source, &roots);
    let whole = fs::read(&path).unwrap();
    assert_eq!(whole.len(), at as usize + B);
    assert!(whole[..B] == [3; B] && whole[B..old.len()] == old[B..]);
    assert!(whole[old.len()..at as usize].iter().all(|b| *b == 0));
    assert!(whole[at as usize..] == case.bytes);
    mounted.finish();
    recorder.stop();
    // The file below says the same.
    clean(&image, "without the recorder");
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

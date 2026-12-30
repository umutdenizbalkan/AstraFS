// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The format 2 mount from outside: the real command, a real FUSE mount and the
//! offline check. Run explicitly on Linux with access to /dev/fuse and fusermount3.

#[path = "format2_mount/attributes.rs"]
mod attributes;
#[path = "format2_mount/capture.rs"]
mod capture;
#[allow(dead_code)]
#[path = "images/refusals.rs"]
mod cases;
#[path = "format2_mount/faults.rs"]
mod faults;
#[path = "format2_mount/handover.rs"]
mod handover;
#[path = "format2_mount/integrity.rs"]
mod integrity;
#[path = "format2_mount/kill.rs"]
mod kill;
#[path = "format2_mount/limits.rs"]
mod limits;
#[path = "format2_mount/mapped.rs"]
mod mapped;
#[path = "format2_mount/model.rs"]
mod model;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2/other_versions.rs"]
mod other_versions;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2_fsck/pack.rs"]
mod pack;
#[path = "format2_mount/power.rs"]
mod power;
#[path = "format2_mount/raw.rs"]
mod raw;
#[path = "format2_mount/recorder.rs"]
mod recorder;
#[path = "format2_mount/recovery.rs"]
mod recovery;
#[path = "format2_mount/refusals.rs"]
mod refusals;
#[path = "format2_mount/reports.rs"]
mod reports;
#[path = "format2_mount/sessions.rs"]
mod sessions;
#[path = "format2_mount/shared.rs"]
mod shared;
#[path = "format2_mount/space.rs"]
mod space;

use astrafs_core::format2::fsck::{Options, Status};
use astrafs_linux::format2::{Checked, check};
use capture::Capture;
use std::{
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    process::{Child, Command},
    thread::sleep,
    time::{Duration, Instant},
};

const ASTRAFS: &str = env!("CARGO_BIN_EXE_astrafs");
const FSCK: &str = env!("CARGO_BIN_EXE_astrafs-fsck");
const OPT_IN: &str = "--experimental-format2";

/// The options of `format` for each mode.
const PLAIN: &[&str] = &[];
const DIGESTS: &[&str] = &["--experimental-digests"];
const DATA_CHECK: &[&str] = &["--experimental-data-check"];
const MODES: [&[&str]; 3] = [PLAIN, DIGESTS, DATA_CHECK];

/// Create a volume with the smallest journal, so that checkpoints are frequent.
fn format(image: &Path, blocks: u64, options: &[&str]) {
    let out = Command::new(ASTRAFS)
        .arg("format")
        .arg(image)
        .arg(blocks.to_string())
        .args([OPT_IN, "--journal", "512"])
        .args(options)
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{log}");
    assert!(log.contains("not frozen"), "{log}");
}

/// The bytes of a golden image.
fn golden(name: &str) -> Vec<u8> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../simulator/tests/golden");
    pack::unpack(&std::fs::read(folder.join(format!("{name}.gold"))).unwrap())
}

struct Mounted {
    server: Child,
    said: Capture,
    dirs: Vec<PathBuf>,
}

impl Mounted {
    fn start(image: &Path, dir: &Path, options: &[&str]) -> Self {
        let mut command = Command::new(ASTRAFS);
        command.arg("mount").arg(image).arg(dir);
        Self::launch(command, &[dir], options)
    }

    fn groups(image: &Path, dirs: &[(u32, &Path)], options: &[&str]) -> Self {
        let mut command = Command::new(ASTRAFS);
        command.arg("mount").arg(image).arg("--groups");
        for (id, dir) in dirs {
            command.arg(id.to_string()).arg(dir);
        }
        let dirs: Vec<_> = dirs.iter().map(|d| d.1).collect();
        Self::launch(command, &dirs, options)
    }

    fn launch(mut command: Command, dirs: &[&Path], options: &[&str]) -> Self {
        command.arg(OPT_IN).args(options);
        Self::run(command, dirs)
    }

    fn run(mut command: Command, dirs: &[&Path]) -> Self {
        let device = |dir: &Path| dir.metadata().map(|m| m.dev()).ok();
        let before: Vec<_> = dirs.iter().map(|d| device(d)).collect();
        let (server, said) = Capture::spawn(&mut command).unwrap();
        let mut mounted = Self {
            server,
            said,
            dirs: dirs.iter().map(|d| d.to_path_buf()).collect(),
        };
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            if let Some(status) = mounted.server.try_wait().unwrap() {
                mounted.dirs.clear();
                panic!("the mount ended: {status} {}", mounted.said.text());
            }
            let ready = |(dir, old): (&&Path, &Option<u64>)| device(dir) != *old;
            if dirs.iter().zip(&before).all(ready) {
                return mounted;
            }
            sleep(Duration::from_millis(5));
        }
        panic!("no mount after 20 seconds: {}", mounted.said.text());
    }

    /// Unmount all roots in an orderly way. Returns the exit code and what the server
    /// said.
    fn stop(mut self) -> (i32, String) {
        // They stay on the list until all are gone, for the drop after a failure.
        for dir in &self.dirs {
            unmount(dir);
        }
        self.dirs.clear();
        let status = self.server.wait().unwrap();
        (status.code().unwrap_or(-1), self.said.text())
    }

    /// The same, and it has to succeed.
    fn finish(self) -> String {
        let (code, log) = self.stop();
        assert_eq!(code, 0, "{log}");
        log
    }

    /// Kill the server, then remove the dead mount.
    fn kill(self) {
        self.kill_under(|| ());
    }

    /// The same with `wait` between both. Whoever still works in the mount has to end
    /// there. Without the mount its paths would lead into the directory below, which
    /// answers for no server.
    fn kill_under<R>(mut self, wait: impl FnOnce() -> R) -> R {
        self.server.kill().unwrap();
        self.server.wait().unwrap();
        let result = wait();
        self.detach();
        result
    }

    fn detach(&mut self) {
        for dir in std::mem::take(&mut self.dirs) {
            let _ = Command::new("fusermount3")
                .args(["-u", "-z", "-q"])
                .arg(dir)
                .status();
        }
    }

    /// A number of kilobytes from the server's status in procfs.
    fn memory(&self, field: &str) -> u64 {
        let path = format!("/proc/{}/status", self.server.id());
        let text = std::fs::read_to_string(path).unwrap();
        let line = text.lines().find(|l| l.starts_with(field)).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    /// What each thread but the first has ever used of its stack, in KiB of whole pages: the
    /// resident pages from its first frame down. The kernel takes none back while there is
    /// room. A thread that waits for the kernel shows where its stack is, and all of them do.
    fn stacks(&self) -> Vec<u64> {
        /// What the standard library asks for.
        const SIZE: u64 = 2 << 20;
        /// More than a waiting thread has above it.
        const ABOVE: u64 = 64 << 10;
        let proc = std::path::PathBuf::from(format!("/proc/{}", self.server.id()));
        let number = |text: &str| u64::from_str_radix(text.trim_start_matches("0x"), 16).unwrap();
        let of_thread = |task: std::path::PathBuf| {
            let mut tries = 0..1_000;
            let pointer = loop {
                assert!(tries.next().is_some(), "{task:?} never waits");
                let text = std::fs::read_to_string(task.join("syscall")).unwrap();
                if let Some(pointer) = text.split_whitespace().nth(7) {
                    break number(pointer);
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            };
            let (mut range, mut page) = (0..0, 0);
            let text = std::fs::read_to_string(proc.join("smaps")).unwrap();
            for line in text.lines() {
                let first = line.split(' ').next().unwrap();
                if let Some((from, to)) = first.split_once('-') {
                    range = number(from)..number(to);
                } else if range.contains(&pointer) && first == "KernelPageSize:" {
                    let size: u64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
                    page = size << 10;
                    break;
                }
            }
            assert_ne!(page, 0, "no memory at {pointer:#x}");
            let from = range.start.max(pointer.saturating_sub(SIZE - ABOVE)) / page;
            let to = range.end.min(pointer + ABOVE).div_ceil(page);
            let mut map = vec![0; (to - from) as usize * 8];
            let file = std::fs::File::open(proc.join("pagemap")).unwrap();
            file.read_exact_at(&mut map, from * 8).unwrap();
            // The highest bit says that the page is there.
            let there = map
                .as_chunks::<8>()
                .0
                .iter()
                .filter(|entry| entry[7] & 0x80 != 0);
            there.count() as u64 * (page >> 10)
        };
        let tasks = std::fs::read_dir(proc.join("task")).unwrap();
        tasks
            .map(|task| task.unwrap())
            .filter(|task| *task.file_name() != *self.server.id().to_string())
            .map(|task| of_thread(task.path()))
            .collect()
    }

    /// All bytes that the server has read, also from the page cache of the host.
    fn bytes_read(&self) -> u64 {
        let text = std::fs::read_to_string(format!("/proc/{}/io", self.server.id())).unwrap();
        let line = text.lines().find_map(|l| l.strip_prefix("rchar: "));
        line.unwrap().parse().unwrap()
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if !self.dirs.is_empty() {
            self.detach();
            let _ = self.server.kill();
            let _ = self.server.wait();
        }
    }
}

/// A process that another test has just started can hold a directory for a moment.
fn unmount(dir: &Path) {
    for _ in 0..100 {
        let out = Command::new("fusermount3").arg("-u").arg(dir).output();
        let out = out.unwrap();
        if out.status.success() {
            return;
        }
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(log.contains("busy"), "{log}");
        sleep(Duration::from_millis(20));
    }
    panic!("{} stays busy", dir.display());
}

fn report(image: &Path) -> Checked {
    let options = Options {
        data: true,
        ..Options::default()
    };
    check(image, options).unwrap()
}

/// The check after an orderly unmount: nothing to report and nothing to replay.
fn clean(image: &Path) -> Checked {
    let checked = report(image);
    let status = checked.report.status();
    assert_eq!(status, Status::Clean, "{:?}", checked.findings);
    checked
}

/// The check of what a crash has left. It may need a replay and nothing else.
fn sound(image: &Path) {
    let checked = report(image);
    let status = checked.report.status();
    let good = matches!(
        status,
        // A torn summary or tail copy is what the next recovery rebuilds.
        Status::Clean | Status::Degraded | Status::ReplayRequired | Status::ReplayRequiredDegraded
    );
    assert!(good, "{status:?} {:?}", checked.findings);
}

/// A small generator, so that a failure can be repeated by its seed.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 16
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn bytes(&mut self, count: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(count + 8);
        while out.len() < count {
            out.extend_from_slice(&self.next().to_le_bytes());
        }
        out.truncate(count);
        out
    }
}

/// `ASTRAFS_MOUNT_SEED=n` repeats one seed, `ASTRAFS_MOUNT_ROUNDS=n` runs more.
fn seeds(base: u64, count: u64) -> Vec<u64> {
    let number = |name| std::env::var(name).ok().map(|v| v.parse::<u64>().unwrap());
    match number("ASTRAFS_MOUNT_SEED") {
        Some(seed) => vec![seed],
        None => {
            let count = number("ASTRAFS_MOUNT_ROUNDS").unwrap_or(count);
            (base..base + count).collect()
        }
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A start that fails at each of its steps, through real mounts in this process. The mount
//! calls [`step`] before each thread and each mount, so a test can refuse exactly one of
//! them, and look around at that moment. Every wait has an end.

use super::{
    MountLimits, mount,
    shortages::{self, LIMITS, live, pending},
    start::{Gate, Starter},
    tests::one_mount_at_a_time,
};
use astrafs_core::format2::mkfs::Integrity;
use std::{
    cell::RefCell,
    collections::BTreeSet,
    fs,
    io::{self, Write as _},
    os::unix::fs::MetadataExt,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    process::{Command, abort},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle, sleep},
    time::{Duration, Instant},
};
use tempfile::{TempDir, tempdir};

/// Longer than any sound start, even on a busy machine.
const LIMIT: Duration = Duration::from_secs(20);

type Hook = Box<dyn FnMut(&str, u32) -> io::Result<()>>;

std::thread_local! {
    /// Of the thread that mounts.
    static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

/// Called before each step of a start: `keep`, `work`, `hold` and `root` for the threads of
/// a group, `mount` for its mount, and `run` for the thread that the FUSE library makes.
pub(super) fn step(role: &str, group: u32) -> io::Result<()> {
    HOOK.with_borrow_mut(|hook| match hook {
        Some(hook) => hook(role, group),
        None => Ok(()),
    })
}

fn no_thread() -> io::Error {
    io::Error::from_raw_os_error(nix::libc::EAGAIN)
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < LIMIT, "no end: {what}");
        sleep(Duration::from_millis(2));
    }
}

/// Ends this process after 5 minutes, unless it is dropped before. After a mistake in the
/// start a file call can wait in the kernel for a mount that nobody serves. No other wait
/// here can end that. The end of the process closes the connection, so the call fails. The
/// disconnected mountpoint stays, and has to be unmounted by hand.
struct Alarm(#[expect(dead_code, reason = "only its end matters")] mpsc::Sender<()>);

impl Alarm {
    fn new() -> Self {
        let (send, ended) = mpsc::channel();
        thread::spawn(move || {
            let end = ended.recv_timeout(Duration::from_secs(300));
            if end == Err(mpsc::RecvTimeoutError::Timeout) {
                // Not through the macro, whose text the test harness keeps until the end.
                let _ = writeln!(io::stderr(), "no end: a call waits for a dead mount");
                abort();
            }
        });
        Self(send)
    }
}

/// Mountpoints below `dir`, from the kernel.
fn mounts(dir: &Path) -> usize {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    let below = |line: &&str| Path::new(line.split(' ').nth(4).unwrap()).starts_with(dir);
    table.lines().filter(below).count()
}

/// Unmount what a failed test has left, so that its threads can end.
struct Volume {
    dir: TempDir,
    image: PathBuf,
    roots: Vec<PathBuf>,
    /// The image after a kill, with a file that is waiting for reclamation, and what the
    /// recovery alone makes of it.
    killed: Vec<u8>,
    recovered: Vec<u8>,
    waiting: Vec<u64>,
}

impl Drop for Volume {
    fn drop(&mut self) {
        for root in &self.roots {
            let mut command = Command::new("fusermount3");
            let _ = command.args(["-u", "-z", "-q"]).arg(root).status();
        }
    }
}

impl Volume {
    fn new(groups: usize) -> Self {
        let dir = tempdir().unwrap();
        let image = dir.path().join("image");
        pending(&image, 512, &vec![2; groups], Integrity::Off);
        let ids: Vec<_> = (1..=groups as u32).collect();
        // Blocks that only reclamation frees, in each group.
        shortages::mounted(&image, &ids, |ready| {
            for group in ready {
                let (attr, fh) = group.engine.create(1, b"gone").unwrap();
                group
                    .engine
                    .write(attr.ino.0, fh, 0, &[9; 100_000])
                    .unwrap();
                group.engine.release(fh).unwrap();
                group.engine.unlink(1, b"gone", false).unwrap();
            }
        })
        .unwrap();
        let killed = fs::read(&image).unwrap();
        let waiting = live(&image);
        assert!(waiting.iter().all(|n| *n != 0));
        shortages::mounted(&image, &ids, |_| ()).unwrap();
        let recovered = fs::read(&image).unwrap();
        assert!(recovered != killed);
        let roots: Vec<_> = ids
            .iter()
            .map(|id| dir.path().join(format!("root{id}")))
            .collect();
        for root in &roots {
            fs::create_dir(root).unwrap();
        }
        Self {
            dir,
            image,
            roots,
            killed,
            recovered,
            waiting,
        }
    }

    fn start(
        &self,
        threads: usize,
        hook: impl FnMut(&str, u32) -> io::Result<()> + Send + 'static,
    ) -> JoinHandle<io::Result<()>> {
        let (image, roots) = (self.image.clone(), self.roots.clone());
        let limits = MountLimits { threads, ..LIMITS };
        thread::spawn(move || {
            HOOK.set(Some(Box::new(hook)));
            let pairs: Vec<_> = (1..).map(Some).zip(roots.iter().map(|r| &**r)).collect();
            mount(&image, &pairs, &limits)
        })
    }

    /// Every group answers and has its files.
    fn check_all(&self) {
        for (id, root) in (1..).zip(&self.roots) {
            check(id, root);
        }
    }
}

fn check(id: u8, root: &Path) {
    let names: BTreeSet<_> = fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["f0", "f1"].map(String::from).into());
    for name in names {
        assert_eq!(fs::read(root.join(name)).unwrap(), [id; 100]);
    }
}

fn finish(server: JoinHandle<io::Result<()>>) -> io::Result<()> {
    until("the mount", || server.is_finished());
    server.join().expect("the mount panicked")
}

fn unmount(root: &Path) {
    until("an unmount", || {
        let mut command = Command::new("fusermount3");
        command
            .args(["-u", "-q"])
            .arg(root)
            .status()
            .unwrap()
            .success()
    });
}

/// Wait until the group behind `root` is mounted, for a directory that was on `device`.
fn mounted(root: &Path, device: u64) -> bool {
    // `stat` of a mounted root asks the server. Before the start this would wait.
    let info = fs::read_to_string("/proc/self/mountinfo").unwrap();
    let below = |line: &str| Path::new(line.split(' ').nth(4).unwrap()) == root;
    info.lines().any(below) && root.metadata().is_ok_and(|m| m.dev() != device)
}

/// Mount without a failure, look at every file, and unmount one group after the other
/// while the rest goes on.
fn sound(volume: &Volume, threads: usize) {
    let device = volume.dir.path().metadata().unwrap().dev();
    let server = volume.start(threads, |_, _| Ok(()));
    until("the mounts", || {
        volume.roots.iter().all(|root| mounted(root, device))
    });
    volume.check_all();
    for at in 0..volume.roots.len() {
        unmount(&volume.roots[at]);
        for (id, root) in (1..).zip(&volume.roots).skip(at + 1) {
            check(id, root);
            fs::write(root.join("new"), b"x").unwrap();
            fs::remove_file(root.join("new")).unwrap();
        }
        assert_eq!(mounts(volume.dir.path()), volume.roots.len() - at - 1);
    }
    finish(server).unwrap();
}

/// The steps of a start in their order.
fn steps(groups: u32, threads: usize) -> Vec<(&'static str, u32)> {
    let mut all = Vec::new();
    for id in 1..=groups {
        all.push(("keep", id));
        all.extend(vec![("work", id); threads]);
        all.extend([("hold", id), ("root", id)]);
    }
    for id in 1..=groups {
        all.extend([("run", id), ("mount", id)]);
    }
    all
}

/// Refuse each step in turn. Each time nothing stays, nothing ran, and the next mount works.
fn every_step(groups: u32, threads: usize) {
    let _alone = one_mount_at_a_time();
    let _alarm = Alarm::new();
    let volume = Volume::new(groups as usize);
    let all = steps(groups, threads);
    for (at, (role, id)) in all.iter().enumerate() {
        fs::write(&volume.image, &volume.killed).unwrap();
        let taken = Arc::new(Mutex::new(Vec::new()));
        let (notes, first) = (Arc::clone(&taken), volume.roots[0].clone());
        let (send, asked) = mpsc::channel();
        let mut n = 0;
        let server = volume.start(threads, move |role, id| {
            notes.lock().unwrap().push((role.to_owned(), id));
            n += 1;
            if n <= at {
                return Ok(());
            }
            if n > at + 1 {
                return Ok(());
            }
            if role == "mount" && id > 1 {
                // The first group is mounted already. An application asks it now.
                let (first, send) = (first.clone(), send.clone());
                let asked = thread::spawn(move || {
                    let result = fs::read_dir(&first).map(Iterator::count);
                    send.send(result).unwrap();
                });
                sleep(Duration::from_millis(60));
                assert!(!asked.is_finished(), "a request ran before the start");
            } else {
                // Time for a thread that does not wait for its turn.
                sleep(Duration::from_millis(20));
            }
            Err(no_thread())
        });
        let error = finish(server).unwrap_err().to_string();
        let step = format!("{role} {id}");
        assert_eq!(mounts(volume.dir.path()), 0, "{step}");
        let after = fs::read(&volume.image).unwrap();
        assert_eq!(live(&volume.image), vec![0; groups as usize], "{step}");
        if *role == "run" {
            // The library fails after the start. The others had begun, and are gone too.
            let start = format!("group {id}: the FUSE library did not start: ");
            assert!(error.starts_with(&start), "{error}");
            assert!(
                error.ends_with("All groups have recovered, and all are unmounted"),
                "{error}"
            );
        } else {
            let what = if *role == "mount" {
                String::new()
            } else {
                "no thread for the mount: ".into()
            };
            assert_eq!(
                error,
                format!(
                    "group {id}: {what}{}. All groups have recovered, and none is mounted",
                    no_thread()
                )
            );
            // No reclamation and no checkpoint: exactly what the recovery left.
            assert!(after == volume.recovered, "{step}");
            let taken = taken.lock().unwrap();
            let expected = all[..=at]
                .iter()
                .map(|(role, id)| ((*role).to_owned(), *id));
            assert!(taken.iter().cloned().eq(expected), "{taken:?}");
        }
        if *role == "mount" && *id > 1 {
            // The kernel ends the request with the mount.
            let answer = asked.recv_timeout(LIMIT).unwrap();
            assert!(answer.is_err(), "{step}: {answer:?}");
        }
        sound(&volume, threads);
    }
    assert!(volume.waiting.iter().all(|n| *n != 0));
    println!(
        "STARTS,groups={groups},threads={threads},{} steps",
        all.len()
    );
}

#[test]
#[ignore = "requires FUSE"]
fn one_group_starts_or_leaves_nothing() {
    every_step(1, 1);
}

#[test]
#[ignore = "requires FUSE"]
fn several_groups_start_together_or_not_at_all() {
    every_step(3, 2);
}

/// A request that comes between the first mount and the start waits and is then answered.
#[test]
#[ignore = "requires FUSE"]
fn an_early_request_waits_for_the_start() {
    let _alone = one_mount_at_a_time();
    let _alarm = Alarm::new();
    let volume = Volume::new(3);
    fs::write(&volume.image, &volume.killed).unwrap();
    let (first, image) = (volume.roots[0].clone(), volume.image.clone());
    let recovered = volume.recovered.clone();
    let (send, asked) = mpsc::channel();
    let server = volume.start(2, move |role, id| {
        if (role, id) == ("mount", 3) {
            let (first, send) = (first.clone(), send.clone());
            let request = thread::spawn(move || {
                let result = fs::read_dir(&first).map(Iterator::count);
                send.send(result).unwrap();
            });
            sleep(Duration::from_millis(60));
            assert!(!request.is_finished(), "a request ran before the start");
            assert!(fs::read(&image).unwrap() == recovered);
        }
        Ok(())
    });
    assert_eq!(asked.recv_timeout(LIMIT).unwrap().unwrap(), 2);
    volume.check_all();
    // After the start reclamation runs without a request.
    until("the reclamation", || {
        fs::read(&volume.image).unwrap() != volume.recovered
    });
    for root in volume.roots.iter().rev() {
        unmount(root);
    }
    finish(server).unwrap();
}

/// The gate alone, without a mount: also a panic between two threads ends the wait.
#[test]
fn a_gate_never_keeps_a_thread() {
    let (send, done) = mpsc::channel();
    thread::spawn(move || {
        let gate = Gate::new();
        let ran = Mutex::new(Vec::new());
        let begin = |count: u32, open: bool, fail: bool| {
            thread::scope(|scope| {
                let mut starter = Starter::new(scope, &gate);
                let ran = &ran;
                let threads: Vec<_> = (0..count)
                    .map(|i| {
                        let run = move || ran.lock().unwrap().push(i);
                        starter.spawn("test", i, run).unwrap()
                    })
                    .collect();
                assert!(ran.lock().unwrap().is_empty());
                assert!(!fail, "between two threads");
                if open {
                    starter.open();
                } else {
                    drop(starter);
                }
                let ends = threads.into_iter().map(|t| t.join().unwrap());
                ends.filter(Option::is_some).count()
            })
        };
        let panicked = catch_unwind(AssertUnwindSafe(|| begin(3, true, true)));
        assert!(panicked.is_err());
        assert_eq!(ran.lock().unwrap().len(), 0);
        // This gate is cancelled for good, and a new one opens.
        assert_eq!(begin(2, true, false), 0);
        let gate = Gate::new();
        let count = thread::scope(|scope| {
            let mut starter = Starter::new(scope, &gate);
            let threads = [1, 2].map(|i| starter.spawn("test", i, move || i).unwrap());
            starter.open();
            threads.map(|t| t.join().unwrap())
        });
        assert_eq!(count, [Some(1), Some(2)]);
        send.send(()).unwrap();
    });
    done.recv_timeout(LIMIT).unwrap();
}

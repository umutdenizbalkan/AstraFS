// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A start that fails at each of its steps, through real mounts in this process. The mount
//! calls [`step`] before each thread and each mount, so a test can refuse exactly one of
//! them, and look around at that moment. Every wait has an end.

use super::{
    MountLimits,
    memory::GROWTH,
    mount,
    server::Server,
    shortages::{self, LIMITS, live, pending},
    start::{Ending, Left, Session, Start, Starter, left, look_at},
    tests::one_mount_at_a_time,
};
use astrafs_core::format2::{
    fsck::{Options, Status},
    mkfs::Integrity,
};
use nix::errno::Errno;
use std::{
    cell::RefCell,
    collections::BTreeSet,
    fs,
    io::{self, Write as _},
    os::unix::{fs::MetadataExt, process::ExitStatusExt},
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

/// The same for the threads of the mount, by the role: `session` right before the FUSE
/// library takes over, and `ended` after it, where an error takes the place of the result.
/// Also `ask` before the child process of a group, and `answer` when the session has its
/// question and nobody has the answer.
pub(super) type Shared = Arc<dyn Fn(&Start, &str, u32) -> io::Result<()> + Send + Sync>;

std::thread_local! {
    static SHARED: RefCell<Option<Shared>> = const { RefCell::new(None) };
}

pub(super) fn shared() -> Option<Shared> {
    SHARED.take()
}

/// Run a session with the hooks around it.
pub(super) fn session(start: &Start, id: u32, session: fuser::Session<Server>) -> io::Result<()> {
    let hook = |role| {
        start
            .hook
            .as_ref()
            .map_or(Ok(()), |hook| hook(start, role, id))
    };
    hook("session")?;
    let served = session.run();
    hook("ended")?;
    served
}

fn shared_step(start: &Start, role: &str, at: usize) -> io::Result<()> {
    let hook = start.hook.as_ref();
    hook.map_or(Ok(()), |hook| hook(start, role, at as u32 + 1))
}

pub(super) fn asks(start: &Start, at: usize) -> io::Result<()> {
    shared_step(start, "ask", at)
}

pub(super) fn answer(start: &Start, at: usize) {
    shared_step(start, "answer", at).unwrap();
}

/// The directory for [`the_child_of_a_start_looks_once`].
const LOOK: &str = "ASTRAFS_TEST_LOOK";

/// The child process of a start. These tests are no `astrafs`, so one of them does its work.
pub(super) fn question(dir: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "format2::starts::the_child_of_a_start_looks_once",
        ])
        .env(LOOK, dir);
    command
}

/// The process of a thread. The harness runs a test in a second thread, and the kernel
/// tells the server the number of the thread. In `astrafs` they are the same.
pub(super) fn process(thread: u32) -> u32 {
    let status = fs::read_to_string(format!("/proc/{thread}/status")).unwrap_or_default();
    let line = status.lines().find_map(|line| line.strip_prefix("Tgid:"));
    line.and_then(|n| n.trim().parse().ok()).unwrap_or(thread)
}

/// Its result is an error of the system, or 0. With [`LOOK`] this is the child itself.
#[test]
fn the_child_of_a_start_looks_once() {
    if let Some(dir) = std::env::var_os(LOOK) {
        std::process::exit(look_at(Path::new(&dir)).into());
    }
    let dir = tempdir().unwrap();
    for (path, code) in [
        (dir.path().to_path_buf(), 0),
        (dir.path().join("none"), nix::libc::ENOENT),
    ] {
        assert_eq!(i32::from(look_at(&path)), code);
        let out = question(&path).output().unwrap();
        assert_eq!(out.status.code(), Some(code));
    }
}

/// Called before each step of a start: `keep`, `work`, `hold` and `root` for the threads of
/// a group, `mount` for its mount, `run` for the thread that the FUSE library makes, and
/// `unmount` after a failure.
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
/// here can end that, and neither can the end of the process, as long as this process
/// has the request. So the alarm cuts off the mounts first. The
/// disconnected mountpoints stay, and have to be unmounted by hand.
struct Alarm(#[expect(dead_code, reason = "only its end matters")] mpsc::Sender<()>);

impl Alarm {
    fn new(cuts: Cuts, time: Duration) -> Self {
        let (send, ended) = mpsc::channel();
        thread::spawn(move || {
            let end = ended.recv_timeout(time);
            if end == Err(mpsc::RecvTimeoutError::Timeout) {
                // Not through the macro, whose text the test harness keeps until the end.
                let _ = writeln!(io::stderr(), "no end: a call waits for a dead mount");
                cuts.cut();
                abort();
            }
        });
        Self(send)
    }
}

/// The FUSE connections of the mounts below a directory, to cut them off as far as that
/// is possible. After an unmount a connection can live on, and nobody finds it any more.
/// So they are remembered before it, as open files, which never lead to a later mount.
#[derive(Clone)]
struct Cuts {
    dir: PathBuf,
    /// In this order, because the files use the other.
    open: Arc<Mutex<(Vec<fs::File>, Option<Connections>)>>,
}

impl Cuts {
    fn new(dir: &Path) -> Self {
        Self {
            dir: dir.into(),
            open: Arc::default(),
        }
    }

    fn remember(&self) {
        let (files, control) = &mut *self.open.lock().unwrap_or_else(|e| e.into_inner());
        if control.is_none() {
            *control = Connections::find();
        }
        if let Some(control) = control {
            let mounts = mountpoints(&self.dir);
            files.extend(mounts.iter().filter_map(|at| control.open(at).ok()));
        }
    }

    fn cut(&self) {
        self.remember();
        for mut file in &self.forget().0 {
            let _ = file.write_all(b"1");
        }
    }

    /// The end of the result closes the files and gives up the control. The alarm has a
    /// copy of this, and its thread may never come to that.
    fn forget(&self) -> (Vec<fs::File>, Option<Connections>) {
        std::mem::take(&mut *self.open.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// Mountpoints below `dir`, from the kernel.
fn mountpoints(dir: &Path) -> Vec<PathBuf> {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    let all = table.lines().map(|line| line.split(' ').nth(4).unwrap());
    all.map(PathBuf::from)
        .filter(|at| at.starts_with(dir))
        .collect()
}

fn mounts(dir: &Path) -> usize {
    mountpoints(dir).len()
}

/// Each in a directory of its own, so that a test can move that.
fn root_of(dir: &Path, id: u32) -> PathBuf {
    dir.join(format!("{id}/root"))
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
    cuts: Cuts,
    /// The last one, so that it still watches the unmounts of the drop.
    _alarm: Alarm,
}

impl Drop for Volume {
    fn drop(&mut self) {
        if thread::panicking() {
            // A request that nobody will answer must not keep this process.
            self.cuts.cut();
        }
        drop(self.cuts.forget());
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
        let roots: Vec<_> = ids.iter().map(|id| root_of(dir.path(), *id)).collect();
        for root in &roots {
            fs::create_dir_all(root).unwrap();
        }
        let cuts = Cuts::new(dir.path());
        let alarm = Alarm::new(cuts.clone(), Duration::from_secs(300));
        Self {
            dir,
            image,
            roots,
            killed,
            recovered,
            waiting,
            cuts,
            _alarm: alarm,
        }
    }

    fn start(
        &self,
        threads: usize,
        hook: impl FnMut(&str, u32) -> io::Result<()> + Send + 'static,
    ) -> JoinHandle<io::Result<()>> {
        self.start_with(threads, hook, Arc::new(|_, _, _| Ok(())))
    }

    fn start_with(
        &self,
        threads: usize,
        mut hook: impl FnMut(&str, u32) -> io::Result<()> + Send + 'static,
        shared: Shared,
    ) -> JoinHandle<io::Result<()>> {
        let cuts = self.cuts.clone();
        let hook = move |role: &str, id| {
            if role == "unmount" {
                cuts.remember();
            }
            hook(role, id)
        };
        let (image, roots) = (self.image.clone(), self.roots.clone());
        let limits = MountLimits { threads, ..LIMITS };
        thread::spawn(move || {
            HOOK.set(Some(Box::new(hook)));
            SHARED.set(Some(shared));
            let pairs: Vec<_> = (1..).map(Some).zip(roots.iter().map(|r| &**r)).collect();
            mount(&image, &pairs, &limits)
        })
    }

    /// Refuse the request for memory after `refused` others, if any, and give all of them
    /// to `then` when the mount is over.
    fn start_asking(
        &self,
        threads: usize,
        refused: Option<usize>,
        then: impl FnOnce(Vec<(&'static str, u64)>) + Send + 'static,
    ) -> JoinHandle<io::Result<()>> {
        let (image, roots) = (self.image.clone(), self.roots.clone());
        let limits = MountLimits { threads, ..LIMITS };
        thread::spawn(move || {
            let pairs: Vec<_> = (1..).map(Some).zip(roots.iter().map(|r| &**r)).collect();
            shortages::asked();
            if let Some(skip) = refused {
                shortages::refuse(skip);
            }
            let result = mount(&image, &pairs, &limits);
            assert!(!shortages::still_waiting(), "the request never came");
            then(shortages::asked());
            result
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
        let what = match *role {
            // The library fails, and that is after every mount.
            "run" => "the FUSE session ended during the start: n_threads".into(),
            "mount" => no_thread().to_string(),
            _ => format!("no thread for the mount: {}", no_thread()),
        };
        assert_eq!(
            error,
            format!("group {id}: {what}. All groups have recovered, and none is mounted")
        );
        // No reclamation and no checkpoint: exactly what the recovery left.
        assert!(after == volume.recovered, "{step}");
        let taken = taken.lock().unwrap();
        // After a failure of the library the other mounts still come.
        let count = if *role == "run" { all.len() } else { at + 1 };
        let expected = all[..count]
            .iter()
            .map(|(role, id)| ((*role).to_owned(), *id));
        let unmounts = taken.iter().skip(count).map(|(role, _)| role.as_str());
        assert!(taken.iter().take(count).cloned().eq(expected), "{taken:?}");
        let mounted = match *role {
            "run" => groups,
            "mount" => id - 1,
            _ => 0,
        };
        assert!(unmounts.eq(vec!["unmount"; mounted as usize]), "{taken:?}");
        drop(taken);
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

/// How a session of the library fails, and when.
#[derive(Debug, Clone, Copy)]
enum Fault {
    /// That of group 3 ends with an error before it takes a request.
    Library,
    /// The kernel ends the connection of group 3 before that.
    Aborted,
    /// That of group 1 worked, and ends with an error before the last one works.
    Late,
}

/// Whether the transactions that wait in each group are as wanted. The mount keeps its
/// lock, so this looks at a copy. The mount can write while that is made, so an unsound
/// copy only means to look again.
fn waiting(volume: &Volume, wanted: impl FnOnce(&[u64]) -> bool) -> bool {
    let copy = volume.dir.path().join("copy");
    fs::copy(&volume.image, &copy).unwrap();
    let Ok(Some(checked)) = super::check(&copy, Options::default()) else {
        return false;
    };
    let sound = matches!(
        checked.report.status(),
        Status::Clean | Status::ReplayRequired
    );
    let all: Vec<_> = checked.groups.iter().map(|g| g.transactions).collect();
    sound && wanted(&all)
}

/// The first groups work and have requests and orphans that wait, and the last one is late.
/// Nothing runs until it works too. If it fails instead, the requests end with an error,
/// nothing has run at all, and the next mount has everything.
#[test]
#[ignore = "requires FUSE"]
fn a_late_session_holds_all_work_back() {
    let _alone = one_mount_at_a_time();
    let volume = Volume::new(3);
    let control = Arc::new(Connections::new());
    let cases = [
        None,
        Some(Fault::Library),
        Some(Fault::Aborted),
        Some(Fault::Late),
    ];
    for fault in cases {
        fs::write(&volume.image, &volume.killed).unwrap();
        // The session of the last group stops here until the test has looked around.
        let (held, is_held) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let (roots, control) = (volume.roots.clone(), Arc::clone(&control));
        let shared: Shared = Arc::new(move |start, role, id| {
            match (role, id, fault) {
                ("session", 3, _) => {
                    held.send(()).unwrap();
                    wait.lock().unwrap().recv_timeout(LIMIT).unwrap();
                    match fault {
                        Some(Fault::Library) => return Err(no_thread()),
                        Some(Fault::Aborted) => control.abort(&roots[2]),
                        Some(Fault::Late) => {
                            control.abort(&roots[0]);
                            until("group 1", || start.state(0) == Session::Ended);
                        }
                        None => {}
                    }
                }
                ("ended", 1, Some(Fault::Late)) => return Err(no_thread()),
                _ => {}
            }
            Ok(())
        });
        let server = volume.start_with(2, |_, _| Ok(()), shared);
        is_held.recv_timeout(LIMIT).unwrap();
        // The other groups have a session that works. An application comes now: it reads, it
        // makes a directory, and it wants to know the space, like the mount itself. A group
        // whose connection is to end has no request, because one that waits holds its loop.
        let (send, answers) = mpsc::channel();
        let ask = |what: fn(&Path) -> io::Result<()>, root: &Path| {
            let (send, root) = (send.clone(), root.to_path_buf());
            thread::spawn(move || send.send(what(&root)).unwrap());
        };
        let asked = match fault {
            Some(Fault::Late) => &volume.roots[1..],
            _ => &volume.roots[..],
        };
        for root in asked {
            ask(|root| fs::create_dir(root.join("early")), root);
            ask(|root| fs::read_dir(root).map(drop), root);
            ask(|root| Ok(nix::sys::statfs::statfs(root).map(drop)?), root);
        }
        // Long enough for all of it and for reclamation, if anything let them.
        let early = answers.recv_timeout(Duration::from_millis(300));
        assert!(early.is_err(), "{fault:?}: {early:?}");
        assert!(fs::read(&volume.image).unwrap() == volume.recovered);
        go.send(()).unwrap();
        let answers: Vec<_> = (0..3 * asked.len())
            .map(|_| answers.recv_timeout(LIMIT).unwrap())
            .collect();
        if let Some(fault) = fault {
            let error = format!("the FUSE session ended during the start: {}", no_thread());
            let gone = "its FUSE connection ended during the start";
            let (id, what, dead) = match fault {
                Fault::Library => (3, &error[..], false),
                Fault::Aborted => (3, gone, true),
                Fault::Late => (1, &error[..], true),
            };
            let root = &volume.roots[id - 1];
            let end = if dead {
                format!(
                    "none is served. A dead mount of group {id} is left. Remove it with \
                     `fusermount3 -u {}`.",
                    root.display()
                )
            } else {
                "none is mounted".into()
            };
            assert_eq!(
                finish(server).unwrap_err().to_string(),
                format!("group {id}: {what}. All groups have recovered, and {end}")
            );
            // Every request that had come to a mount has failed.
            assert!(answers.iter().all(Result::is_err), "{answers:?}");
            println!("HELD,{fault:?},{} early requests failed", answers.len());
            assert_eq!(mounts(volume.dir.path()), usize::from(dead));
            if dead {
                unmount(root);
            }
            assert!(fs::read(&volume.image).unwrap() == volume.recovered);
            sound(&volume, 2);
        } else {
            assert!(answers.iter().all(Result::is_ok), "{answers:?}");
            // Reclamation runs in every group, without another request.
            until("the reclamation", || {
                waiting(&volume, |all| all.iter().all(|n| *n >= 2))
            });
            for root in &volume.roots {
                assert!(root.join("early").is_dir());
                fs::remove_dir(root.join("early")).unwrap();
                unmount(root);
            }
            finish(server).unwrap();
            assert_eq!(live(&volume.image), [0; 3]);
        }
    }
}

/// After the admission a session that fails ends only its own group, whether or not an
/// application has ever used it. What the group has acknowledged is there after that and
/// after the next recovery.
#[test]
#[ignore = "requires FUSE"]
fn a_later_failure_is_one_of_its_group_only() {
    let _alone = one_mount_at_a_time();
    let volume = Volume::new(3);
    let device = volume.dir.path().metadata().unwrap().dev();
    let control = Connections::new();
    // The last one is cut off by the kernel, so its mount stays without a server.
    for (used, cut) in [(false, false), (true, false), (true, true)] {
        fs::write(&volume.image, &volume.killed).unwrap();
        let shared: Shared = Arc::new(|_, role, id| match (role, id) {
            ("ended", 2) => Err(io::Error::from_raw_os_error(nix::libc::EIO)),
            _ => Ok(()),
        });
        let server = volume.start_with(2, |_, _| Ok(()), shared);
        until("the mounts", || mounts(volume.dir.path()) == 3);
        // Group 2 gets no request at all unless it is its turn.
        let [first, second, third] = &volume.roots[..] else {
            panic!("three groups")
        };
        until("the others", || {
            mounted(first, device) && mounted(third, device)
        });
        fs::write(first.join("one"), b"one").unwrap();
        if used {
            fs::write(second.join("kept"), b"kept").unwrap();
        }
        // The kernel lets the session go, and the hook makes an error of it.
        if cut {
            control.abort(second);
        } else {
            unmount(second);
        }
        until("the end of group 2", || waiting(&volume, |all| all[1] == 0));
        for (id, root) in [(1, first), (3, third)] {
            fs::write(root.join("more"), b"more").unwrap();
            assert_eq!(fs::read(root.join("more")).unwrap(), b"more");
            fs::remove_file(root.join("more")).unwrap();
            assert_eq!(fs::read(root.join("f0")).unwrap(), [id; 100]);
        }
        assert_eq!(mounts(volume.dir.path()), 2 + usize::from(cut));
        assert!(!server.is_finished());
        fs::remove_file(first.join("one")).unwrap();
        unmount(first);
        unmount(third);
        let mut text = format!(
            "group 2: the FUSE session failed: {}. Every completed change is durable.",
            io::Error::from_raw_os_error(nix::libc::EIO)
        );
        if cut {
            text += &format!(
                " A dead mount of group 2 is left. Remove it with `fusermount3 -u {}`.",
                second.display()
            );
        }
        assert_eq!(finish(server).unwrap_err().to_string(), text);
        if cut {
            unmount(second);
        }
        assert_eq!(live(&volume.image), [0; 3]);
        // From the bytes alone, on a mount of its own.
        let server = volume.start(2, |_, _| Ok(()));
        until("the mounts", || {
            volume.roots.iter().all(|root| mounted(root, device))
        });
        if used {
            assert_eq!(fs::read(second.join("kept")).unwrap(), b"kept");
            fs::remove_file(second.join("kept")).unwrap();
        }
        volume.check_all();
        volume.roots.iter().for_each(|root| unmount(root));
        finish(server).unwrap();
    }
}

/// Requests of a start for memory, from the options to the last session. Each refusal ends
/// the mount with the state of the groups in its error, and the same mount works after it.
#[test]
#[ignore = "requires FUSE"]
fn every_request_for_memory_of_a_start_can_be_refused() {
    let _alone = one_mount_at_a_time();
    let volume = Volume::new(3);
    fs::write(&volume.image, &volume.killed).unwrap();
    let begin = |refused: Option<usize>| {
        let (send, asked) = mpsc::channel();
        let server = volume.start_asking(2, refused, move |all| {
            let _ = send.send(all);
        });
        (server, asked)
    };
    let (server, asked) = begin(None);
    let device = volume.dir.path().metadata().unwrap().dev();
    until("the mounts", || {
        volume.roots.iter().all(|root| mounted(root, device))
    });
    volume.roots.iter().for_each(|root| unmount(root));
    finish(server).unwrap();
    let asked = asked.recv_timeout(LIMIT).unwrap();
    let growth = asked.iter().filter(|(w, _)| *w == GROWTH).count();
    let last = asked.iter().rposition(|(w, _)| *w == GROWTH).unwrap();
    let after: Vec<_> = asked[last + 1..].iter().map(|(what, _)| *what).collect();
    // One list of the serving threads, one of the threads of each group, and the place of a
    // session again after each mount.
    let mut expected = vec!["the start"; 1 + 3];
    expected.extend(["a FUSE session"; 3]);
    assert_eq!(after, expected);
    let first = asked.iter().position(|(w, _)| *w == GROWTH).unwrap();
    println!(
        "ASKED,{} before the first recovery,{growth} steps of scans,{} after the last one: {:?}",
        first,
        after.len(),
        &asked[last + 1..]
    );

    // The middle part has its own test without FUSE. Here come both ends of the list: what
    // `mount` itself asks for, one request of each kind, and all after the recoveries.
    let mut kinds = BTreeSet::new();
    let picked = (0..asked.len()).filter(|at| *at > last || kinds.insert(asked[*at].0));
    let mut ends = [0; 3];
    for at in picked.collect::<Vec<_>>() {
        fs::write(&volume.image, &volume.killed).unwrap();
        let (server, _) = begin(Some(at));
        let error = finish(server).unwrap_err();
        let (what, bytes) = asked[at];
        let text = error.to_string();
        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory, "{text}");
        assert_eq!(mounts(volume.dir.path()), 0, "{what}");
        let image = fs::read(&volume.image).unwrap();
        if at < first {
            let start = format!(
                "not enough memory for the mount: {bytes} bytes for {what}. Nothing was written."
            );
            assert!(text.starts_with(&start), "{text}");
            assert!(image == volume.killed, "{what}");
            ends[0] += 1;
        } else if at <= last {
            assert!(text.starts_with("group 1: not enough memory"), "{text}");
            assert!(image == volume.killed, "{what}");
            ends[1] += 1;
        } else {
            assert_eq!(
                text,
                format!(
                    "not enough memory for the mount: {bytes} bytes for {what}. All groups have \
                     recovered, and none is mounted"
                )
            );
            assert!(image == volume.recovered, "{what}");
            ends[2] += 1;
        }
        fs::write(&volume.image, &volume.killed).unwrap();
        sound(&volume, 2);
    }
    println!("REFUSED IN A START,before, during and after the recoveries: {ends:?}");
    assert_eq!(ends[2], after.len());
}

/// An unmount that fails after a failed start is reported, and so is a mount that stays.
#[test]
#[ignore = "requires FUSE"]
fn a_failed_cleanup_is_said() {
    let _alone = one_mount_at_a_time();
    let volume = Volume::new(3);
    // The unmount of group 2 fails once. Then the end of its session removes it, so the
    // message has to say that nothing is mounted.
    let server = volume.start(1, |role, id| match (role, id) {
        ("mount", 3) | ("unmount", 2) => Err(no_thread()),
        _ => Ok(()),
    });
    let error = finish(server).unwrap_err().to_string();
    assert!(error.ends_with("All groups have recovered, and none is mounted"));
    assert_eq!(mounts(volume.dir.path()), 0);

    // Each answer of the kernel to a look at the directory.
    let dir = Path::new("/a dir");
    let said = |seen| left(seen).advice(7, dir);
    assert_eq!(left(Ok(())), Left::Nothing);
    assert_eq!(said(Ok(())), "");
    for errno in [Errno::ENOTCONN, Errno::ECONNABORTED] {
        assert_eq!(left(Err(errno)), Left::Dead);
        assert_eq!(
            said(Err(errno)),
            " A dead mount of group 7 is left. Remove it with `fusermount3 -u /a dir`."
        );
    }
    for errno in [Errno::EACCES, Errno::ENOENT, Errno::EIO] {
        assert_eq!(left(Err(errno)), Left::Unknown);
        assert!(said(Err(errno)).starts_with(" Group 7 may still have a dead mount."));
    }

    // A real one: the kernel ends the connection of group 1 while group 3 starts. Its
    // directory still belongs to a mount then, and the library leaves it there.
    let control = Connections::new();
    let (root, control) = (volume.roots[0].clone(), Arc::new(control));
    let abort = Arc::clone(&control);
    let shared: Shared = Arc::new(move |start, role, id| {
        if (role, id) == ("session", 3) {
            abort.abort(&root);
            until("group 1", || start.state(0) == Session::Ended);
        }
        Ok(())
    });
    fs::write(&volume.image, &volume.killed).unwrap();
    let server = volume.start_with(1, |_, _| Ok(()), shared);
    let error = finish(server).unwrap_err().to_string();
    let first = volume.roots[0].display();
    assert_eq!(
        error,
        format!(
            "group 1: its FUSE connection ended during the start. All groups have recovered, and \
             none is served. A dead mount of group 1 is left. Remove it with `fusermount3 -u \
             {first}`."
        )
    );
    assert_eq!(mounts(volume.dir.path()), 1);
    assert!(fs::read(&volume.image).unwrap() == volume.recovered);
    // The advice is right.
    unmount(&volume.roots[0]);
    sound(&volume, 1);
}

/// The path of group 1 leads to something else before its session runs: its parent is
/// moved and made again, or another file system is mounted over it. The question of the
/// mount ends there, and the session never sees it. No group is admitted, and the command
/// says what to do. Only the superuser can do the second.
#[test]
#[ignore = "requires FUSE"]
fn something_else_at_a_mountpoint_cancels_the_start() {
    let _one = one_mount_at_a_time();
    let volume = Volume::new(3);
    let first = volume.roots[0].clone();
    let parent = first.parent().unwrap().to_path_buf();
    let moved = volume.dir.path().join("moved");
    let superuser = nix::unistd::geteuid().is_root();
    println!("COVERED,{superuser}");
    for cover in [false, true] {
        if cover && !superuser {
            continue;
        }
        let (last, is_last) = mpsc::channel();
        fs::write(&volume.image, &volume.killed).unwrap();
        let (root, from, to) = (first.clone(), parent.clone(), moved.clone());
        let server = volume.start(1, move |role, id| {
            if (role, id) == ("unmount", 3) {
                last.send(()).unwrap();
            }
            if (role, id) == ("mount", 3) {
                if cover {
                    let mut cover = Command::new("mount");
                    let cover = cover.args(["-t", "tmpfs", "none"]).arg(&root).status();
                    assert!(cover.unwrap().success());
                } else {
                    fs::rename(&from, &to).unwrap();
                    fs::create_dir_all(&root).unwrap();
                }
            }
            Ok(())
        });
        // The mount of group 1 is still served somewhere: it refuses everything.
        is_last.recv_timeout(LIMIT).unwrap();
        until("the end of the others", || mounts(volume.dir.path()) == 1);
        assert!(!server.is_finished());
        let now = if cover {
            first.clone()
        } else {
            moved.join("root")
        };
        assert!(mountpoints(volume.dir.path()).iter().eq([&now]));
        let seen = fs::create_dir(now.join("early")).unwrap_err();
        assert_eq!(seen.raw_os_error(), Some(nix::libc::EIO));
        unmount(&now);
        assert_eq!(
            finish(server).unwrap_err().to_string(),
            format!(
                "group 1: {} does not lead to the new mount. All groups have recovered, and none \
                 is mounted",
                first.display()
            )
        );
        assert_eq!(mounts(volume.dir.path()), 0);
        assert!(fs::read(&volume.image).unwrap() == volume.recovered);
        if !cover {
            fs::remove_dir_all(&parent).unwrap();
            fs::rename(&moved, &parent).unwrap();
        }
        sound(&volume, 1);
    }
}

/// The mount cannot make the process that looks at group 2.
#[test]
#[ignore = "requires FUSE"]
fn a_group_that_nobody_can_look_at_cancels_the_start() {
    let _one = one_mount_at_a_time();
    let volume = Volume::new(3);
    fs::write(&volume.image, &volume.killed).unwrap();
    let shared: Shared = Arc::new(|_, role, id| match (role, id) {
        ("ask", 2) => Err(no_thread()),
        _ => Ok(()),
    });
    let server = volume.start_with(1, |_, _| Ok(()), shared);
    assert_eq!(
        finish(server).unwrap_err().to_string(),
        format!(
            "group 2: the new mount cannot be looked at: {}. All groups have recovered, and none \
             is mounted",
            no_thread()
        )
    );
    assert_eq!(mounts(volume.dir.path()), 0);
    assert!(fs::read(&volume.image).unwrap() == volume.recovered);
    sound(&volume, 1);
}

/// The image and the directories for the server in the next test, and which one it is.
const ABORT: &str = "ASTRAFS_TEST_ABORT";
const WAITS: &str = "ASTRAFS_TEST_WAITS";

/// The server of the next test. It never returns.
fn abort_with_a_request(dir: &Path, waits: bool) {
    let roots = [1, 2, 3].map(|id| root_of(dir, id));
    let pairs: Vec<_> = (1..).map(Some).zip(roots.iter().map(|r| &**r)).collect();
    let _alarm = waits.then(|| Alarm::new(Cuts::new(dir), Duration::from_secs(1)));
    let first = roots[0].clone();
    SHARED.set(Some(Arc::new(move |_, role, id| {
        match (role, id) {
            ("answer", 2) if !waits => abort(),
            // The session of group 1 works, and takes a request of this process.
            ("session", 2) if waits => {
                let _ = fs::create_dir(first.join("early"));
                sleep(LIMIT * 2);
            }
            _ => (),
        }
        Ok(())
    })));
    let limits = MountLimits {
        threads: 1,
        ..LIMITS
    };
    mount(&dir.join("image"), &pairs, &limits).unwrap();
}

/// A library ends the process while a session has the question of the mount and has not
/// answered. A thread of the same process that waited for that answer could never end, and
/// neither could the process: not even a kill helps. The tests do have such threads, for
/// the requests of applications, so the second case is about their own [`Alarm`].
#[test]
#[ignore = "requires FUSE"]
fn an_abort_before_an_answer_ends_the_process() {
    if let Some(dir) = std::env::var_os(ABORT) {
        return abort_with_a_request(Path::new(&dir), std::env::var_os(WAITS).is_some());
    }
    let _one = one_mount_at_a_time();
    let volume = Volume::new(3);
    for waits in [false, true] {
        fs::write(&volume.image, &volume.killed).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--ignored", "--exact"])
            .arg("format2::starts::an_abort_before_an_answer_ends_the_process")
            .env(ABORT, volume.dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if waits {
            command.env(WAITS, "1");
        }
        let mut server = command.spawn().unwrap();
        let start = Instant::now();
        let status = loop {
            let status = server.try_wait().unwrap();
            if status.is_some() || start.elapsed() > LIMIT {
                break status;
            }
            sleep(Duration::from_millis(2));
        };
        if status.is_none() {
            // Only this frees it.
            volume.cuts.cut();
            server.wait().unwrap();
        }
        let status = status.expect("the process waits for its own answer");
        assert_eq!(status.signal(), Some(nix::libc::SIGABRT));
        // Three mounts without a server, and nothing has run.
        assert_eq!(mounts(volume.dir.path()), 3);
        for root in &volume.roots {
            assert_eq!(left(nix::sys::statfs::statfs(root).map(drop)), Left::Dead);
            unmount(root);
        }
        assert!(fs::read(&volume.image).unwrap() == volume.recovered);
        sound(&volume, 1);
    }
}

/// Where the kernel ends a FUSE connection on request.
struct Connections {
    dir: PathBuf,
    own: Option<TempDir>,
}

impl Connections {
    fn new() -> Self {
        Self::find().expect("no control of FUSE connections")
    }

    fn find() -> Option<Self> {
        let dir = PathBuf::from("/sys/fs/fuse/connections");
        let table = fs::read_to_string("/proc/self/mounts").ok()?;
        // Another test can have its own somewhere else.
        if table.contains(" /sys/fs/fuse/connections fusectl ") {
            return Some(Self { dir, own: None });
        }
        // A container of the superuser can lack it.
        let own = tempdir().ok()?;
        let status = Command::new("mount")
            .args(["-t", "fusectl", "none"])
            .arg(own.path())
            .status();
        status.ok()?.success().then(|| Self {
            dir: own.path().into(),
            own: Some(own),
        })
    }

    /// The file that cuts off the mount at `root`.
    fn open(&self, root: &Path) -> io::Result<fs::File> {
        let info = fs::read_to_string("/proc/self/mountinfo")?;
        let mut lines = info.lines().map(|l| l.split(' ').collect::<Vec<_>>());
        let line = lines.find(|l| Path::new(l[4]) == root).unwrap();
        let id = line[2].split(':').nth(1).unwrap();
        let path = self.dir.join(id).join("abort");
        fs::OpenOptions::new().write(true).open(path)
    }

    fn abort(&self, root: &Path) {
        self.open(root).unwrap().write_all(b"1").unwrap();
    }
}

impl Drop for Connections {
    fn drop(&mut self) {
        if let Some(own) = &self.own {
            let _ = Command::new("umount").arg(own.path()).status();
        }
    }
}

/// The start alone, without a mount: every order of what the threads can do. Also a panic
/// between two threads ends the wait.
#[test]
fn a_start_never_keeps_a_thread() {
    let (send, done) = mpsc::channel();
    thread::spawn(move || {
        let run = |sessions: [Option<Session>; 3], fail: bool| {
            let start = Start::new(3).unwrap();
            let ran = Mutex::new(Vec::new());
            let result = thread::scope(|scope| {
                let mut starter = Starter::new(scope, &start, Vec::new());
                let (start, ran) = (&start, &ran);
                for (at, end) in sessions.into_iter().enumerate() {
                    let work = move || {
                        if start.admitted() {
                            ran.lock().unwrap().push(at);
                        }
                    };
                    starter.spawn("test", at as u32, work).unwrap();
                    let session = move || {
                        if !start.turn(at) {
                            return;
                        }
                        let ending = Ending(start, at);
                        match end {
                            // It works until the start is over, one way or the other.
                            Some(Session::Works) => {
                                start.works(at);
                                start.admitted();
                            }
                            // Something else answers for it.
                            Some(Session::Unseen) => {
                                start.ask(at, Path::new("/"));
                                start.admitted();
                            }
                            // It works, and ends before the last one does.
                            Some(Session::Ended) => start.works(at),
                            _ => {}
                        }
                        ending.now();
                    };
                    starter.spawn("test", at as u32, session).unwrap();
                }
                assert!(ran.lock().unwrap().is_empty());
                assert!(!fail, "between two threads");
                for (at, end) in sessions.iter().enumerate() {
                    let state = start.run_next(at);
                    if state != Session::Works {
                        return Err((at, state));
                    }
                    if *end == Some(Session::Ended) {
                        // Its end comes before the admission.
                        until("an end", || start.state(at) == Session::Ended);
                    }
                }
                starter.admit().map_err(|at| (at, Session::Ended))
            });
            let mut ran = ran.into_inner().unwrap();
            ran.sort_unstable();
            (result, ran)
        };
        let (works, unseen, ended) = (
            Some(Session::Works),
            Some(Session::Unseen),
            Some(Session::Ended),
        );
        assert_eq!(run([works; 3], false), (Ok(()), vec![0, 1, 2]));
        for at in 0..3 {
            let mut all = [works; 3];
            all[at] = unseen;
            assert_eq!(run(all, false), (Err((at, Session::Unseen)), vec![]));
            all[at] = None;
            assert_eq!(run(all, false), (Err((at, Session::Ended)), vec![]));
            all[at] = ended;
            // The mount sees the end at once, or at the admission.
            let (result, ran) = run(all, false);
            assert_eq!((result, ran), (Err((at, Session::Ended)), vec![]));
        }
        let panicked = catch_unwind(AssertUnwindSafe(|| run([works; 3], true)));
        assert!(panicked.is_err());
        send.send(()).unwrap();
    });
    done.recv_timeout(LIMIT).unwrap();
}

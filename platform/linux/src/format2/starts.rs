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
    start::{Ending, Failure, Group, Phase, Question, Start, Starter, Turn, is_dead, look_at},
    tests::one_mount_at_a_time,
};
use astrafs_core::format2::{
    fsck::{Options, Status},
    mkfs::Integrity,
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write as _},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        process::ExitStatusExt,
    },
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    process::{Command, abort},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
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

/// Tell when the question of the next mount of this thread is about to have its answer.
/// Requests of a test that come earlier would leave that question to the engine.
pub(super) fn tell_of_the_answer(tell: std::sync::mpsc::Sender<()>) {
    let tell = Mutex::new(tell);
    SHARED.set(Some(Arc::new(move |_, role, _| {
        if role == "answer" {
            let _ = tell.lock().unwrap().send(());
        }
        Ok(())
    })));
}

std::thread_local! {
    static UNCUT: Cell<bool> = const { Cell::new(false) };
}

/// Whether the mounts of this thread have no control of FUSE connections.
pub(super) fn uncut() -> bool {
    UNCUT.get()
}

/// The places below this directory cannot read the table of mounts.
static BLIND: Mutex<Option<PathBuf>> = Mutex::new(None);

pub(super) struct Blind;

impl Blind {
    pub fn new(dir: &Path) -> Self {
        *BLIND.lock().unwrap() = Some(dir.into());
        Self
    }
}

impl Drop for Blind {
    fn drop(&mut self) {
        *BLIND.lock().unwrap() = None;
    }
}

/// Whether a place at `dir` can read the table.
pub(super) fn sees(dir: &Path) -> io::Result<()> {
    let blind = BLIND.lock().unwrap();
    match blind.as_ref().is_some_and(|blind| dir.starts_with(blind)) {
        true => Err(io::Error::from_raw_os_error(nix::libc::EACCES)),
        false => Ok(()),
    }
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

/// In the loop of the library, at a request for the space that is not the question.
pub(super) fn space(start: &Start, at: usize) {
    shared_step(start, "space", at).unwrap();
}

/// At the question of the mount after the admission.
pub(super) fn late(start: &Start, at: usize) {
    shared_step(start, "late", at).unwrap();
}

/// The directory for [`the_child_of_a_start_looks_once`].
const LOOK: &str = "ASTRAFS_TEST_LOOK";
/// Behind this comes a command that takes the place of the child.
const SCRIPT: &str = "/script";

/// The next requests seem to come from this process.
static POSED: AtomicU32 = AtomicU32::new(0);

/// The child process of a start. These tests are no `astrafs`, so one of them does its work.
pub(super) fn question(dir: &Path) -> Command {
    if let Ok(script) = dir.strip_prefix(SCRIPT) {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        return command;
    }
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
    match POSED.load(Ordering::SeqCst) {
        0 => {}
        posed => return posed,
    }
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
/// `unmount` after a failure. `admit` comes right before the last look at the paths.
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

    /// Without control of FUSE connections.
    fn start_uncut(
        &self,
        threads: usize,
        hook: impl FnMut(&str, u32) -> io::Result<()> + Send + 'static,
    ) -> JoinHandle<io::Result<()>> {
        let hook = Mutex::new(hook);
        self.start(threads, move |role, id| {
            UNCUT.set(true);
            hook.lock().unwrap()(role, id)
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
        all.extend([("run", id), ("mount", id), ("look", id)]);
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
            "mount" | "look" => no_thread().to_string(),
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
            "look" => *id,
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
                            until("group 1", || start.state().groups[0].ended);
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

    // A real one: the kernel ends the connection of group 1 while group 3 starts. Its
    // directory still belongs to a mount then, and the library leaves it there.
    let control = Connections::new();
    let (root, control) = (volume.roots[0].clone(), Arc::new(control));
    let abort = Arc::clone(&control);
    let shared: Shared = Arc::new(move |start, role, id| {
        if (role, id) == ("session", 3) {
            abort.abort(&root);
            until("group 1", || start.state().groups[0].ended);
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

/// What the path of a group leads to instead of its mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Other {
    /// An empty directory. The parent of the mount was moved, and made again.
    Directory,
    /// The mount of another program that works.
    Alive,
    /// One without a server.
    Dead,
    /// A file system that is mounted over it. Only the superuser can do that.
    Over,
    /// The same over the directory above, with another one in it at the very same path.
    Above,
}

impl Other {
    /// Whether the mount of the group has to stay, without a server.
    fn covers(self) -> bool {
        matches!(self, Self::Over | Self::Above)
    }
}

/// Another image with its own mount, which comes to the path of the first one because
/// the directories above both change their names.
struct Stranger {
    volume: Volume,
    server: Mutex<Option<JoinHandle<io::Result<()>>>>,
    other: Other,
    /// The directory above the path, and where it goes.
    parent: PathBuf,
    moved: PathBuf,
}

/// Every line below `dir` with a source that begins like this, without its path, which can
/// change.
fn table(dir: &Path, source: &str) -> Vec<String> {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    let all = table.lines().filter(|line| {
        let at = line.split(' ').nth(4).unwrap();
        let (_, about) = line.split_once(" - ").unwrap();
        Path::new(at).starts_with(dir) && about.split(' ').nth(1).unwrap().starts_with(source)
    });
    all.map(|line| line.split(' ').take(3).collect::<Vec<_>>().join(" "))
        .collect()
}

impl Stranger {
    fn new(own: &Volume, other: Other) -> Self {
        let volume = Volume::new(1);
        let server = matches!(other, Other::Alive | Other::Dead).then(|| {
            let device = volume.dir.path().metadata().unwrap().dev();
            let server = volume.start(1, |_, _| Ok(()));
            until("the stranger", || mounted(&volume.roots[0], device));
            server
        });
        if other == Other::Dead {
            Connections::new().abort(&volume.roots[0]);
        }
        let parent = own.roots[0].parent().unwrap().to_path_buf();
        Self {
            volume,
            server: Mutex::new(server),
            other,
            moved: own.dir.path().join("moved"),
            parent,
        }
    }

    fn root(&self) -> PathBuf {
        self.parent.join("root")
    }

    /// Where the mount of group 1 is after [`Self::come`].
    fn first(&self) -> PathBuf {
        match self.other {
            Other::Over | Other::Above => self.root(),
            _ => self.moved.join("root"),
        }
    }

    fn come(&self) {
        if self.other.covers() {
            let cover = |at: &Path| {
                let mut cover = Command::new("mount");
                let cover = cover.args(["-t", "tmpfs", "stranger"]).arg(at);
                assert!(cover.status().unwrap().success());
            };
            if self.other == Other::Above {
                cover(&self.parent);
                fs::create_dir(self.root()).unwrap();
            }
            cover(&self.root());
            fs::write(self.root().join("f0"), [1; 100]).unwrap();
            fs::write(self.root().join("f1"), [1; 100]).unwrap();
            return;
        }
        fs::rename(&self.parent, &self.moved).unwrap();
        match self.other {
            Other::Directory => fs::create_dir_all(self.root()).unwrap(),
            _ => fs::rename(self.volume.roots[0].parent().unwrap(), &self.parent).unwrap(),
        }
    }

    /// The numbers of its mount, which no later mount can have by itself.
    fn numbers(&self) -> Vec<String> {
        let source = match self.other {
            Other::Over | Other::Above => "stranger",
            _ => "astrafs",
        };
        table(&self.parent, source)
    }

    /// It is as it was: mounted, with its files, and in use.
    fn is_well(&self) {
        let root = self.root();
        match self.other {
            Other::Directory => assert_eq!(fs::read_dir(&root).unwrap().count(), 0),
            Other::Dead => {
                let error = nix::sys::statfs::statfs(&root).unwrap_err();
                assert!(is_dead(error), "{error}");
            }
            Other::Alive | Other::Over | Other::Above => {
                check(1, &root);
                fs::write(root.join("more"), b"more").unwrap();
                assert_eq!(fs::read(root.join("more")).unwrap(), b"more");
                fs::remove_file(root.join("more")).unwrap();
            }
        }
    }

    /// Everything back to its place, and the end of the other mount.
    fn go(&self) {
        match self.other {
            Other::Over => return unmount(&self.root()),
            Other::Above => {
                unmount(&self.root());
                return unmount(&self.parent);
            }
            Other::Directory => fs::remove_dir_all(&self.parent).unwrap(),
            _ => fs::rename(&self.parent, self.volume.roots[0].parent().unwrap()).unwrap(),
        }
        fs::rename(&self.moved, &self.parent).unwrap();
        if let Some(server) = self.server.lock().unwrap().take() {
            unmount(&self.volume.roots[0]);
            let end = finish(server);
            assert_eq!(end.is_ok(), self.other == Other::Alive, "{end:?}");
        }
    }
}

fn superuser() -> bool {
    nix::unistd::geteuid().is_root()
}

/// When the stranger comes, and what ends the start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Moment {
    /// Right after its own mount, before anybody has looked which one that is.
    Seen,
    /// The same, and the start fails at once.
    Unseen,
    /// Before the last mount, which fails.
    Mount,
    /// Before the last mount, and the question of the mount finds it.
    Question,
    /// The same, but an application has used the mount before the question could end.
    Request,
    /// When all sessions work, right before the admission.
    Admission,
}

/// The path of group 1 leads to something else at any moment of a start, also before the mount
/// has seen which one is its own: the start fails,
/// its three mounts go, and the something is still mounted, still works and is unchanged. An
/// unmount by path would take it instead.
#[test]
#[ignore = "requires FUSE"]
fn something_else_at_a_mountpoint_cancels_the_start() {
    let _one = one_mount_at_a_time();
    let volume = Volume::new(3);
    println!("COVERED,{}", superuser());
    let mut runs = 0;
    for other in [
        Other::Directory,
        Other::Alive,
        Other::Dead,
        Other::Over,
        Other::Above,
    ] {
        if other.covers() && !superuser() {
            continue;
        }
        for moment in [
            Moment::Seen,
            Moment::Unseen,
            Moment::Mount,
            Moment::Question,
            Moment::Request,
            Moment::Admission,
        ] {
            // Nobody comes to a mount below another one.
            if other.covers() && moment == Moment::Request {
                continue;
            }
            fs::write(&volume.image, &volume.killed).unwrap();
            let stranger = Arc::new(Stranger::new(&volume, other));
            let numbers = Arc::new(Mutex::new(Vec::new()));
            let (comes, notes) = (Arc::clone(&stranger), Arc::clone(&numbers));
            let come = move || {
                comes.come();
                *notes.lock().unwrap() = comes.numbers();
            };
            let first = stranger.first();
            let (send, asked) = mpsc::channel();
            let shared: Shared = Arc::new(move |start, role, id| {
                if (role, id, moment) == ("ask", 1, Moment::Request) {
                    let (send, first) = (send.clone(), first.clone());
                    thread::spawn(move || send.send(fs::create_dir(first.join("early"))));
                    until("a callback", || start.state().groups[0].works);
                }
                Ok(())
            });
            let server = volume.start_with(
                1,
                move |role, id| {
                    match (role, id, moment) {
                        ("look", 1, Moment::Seen) => come(),
                        ("mount", 3, Moment::Mount) | ("look", 1, Moment::Unseen) => {
                            come();
                            return Err(no_thread());
                        }
                        ("mount", 3, Moment::Question | Moment::Request) => come(),
                        ("admit", _, Moment::Admission) => come(),
                        _ => {}
                    }
                    Ok(())
                },
                shared,
            );
            let error = finish(server).unwrap_err().to_string();
            let case = format!("{other:?} {moment:?}: {error}");
            assert_eq!(*numbers.lock().unwrap(), stranger.numbers(), "{case}");
            stranger.is_well();
            let begin = match moment {
                Moment::Unseen => format!("group 1: {}", no_thread()),
                Moment::Mount => format!("group 3: {}", no_thread()),
                _ => format!(
                    "group 1: {} does not lead to the new mount",
                    volume.roots[0].display()
                ),
            };
            let end = if other.covers() {
                let hider = match other {
                    Other::Above => stranger.parent.display(),
                    _ => volume.roots[0].display(),
                };
                // It cannot go without the one on it, so only its connection has ended.
                format!(
                    "none is served. A dead mount of group 1 is left at {at}, because {hider} belongs \
                     to another mount, which was left alone. When nobody needs that, unmount it, \
                     and then remove the dead one with `fusermount3 -u {at}`.",
                    at = volume.roots[0].display()
                )
            } else {
                "none is mounted".into()
            };
            assert_eq!(
                error,
                format!("{begin}. All groups have recovered, and {end}"),
                "{case}"
            );
            if moment == Moment::Request {
                assert!(asked.recv_timeout(LIMIT).unwrap().is_err());
            }
            assert!(
                fs::read(&volume.image).unwrap() == volume.recovered,
                "{case}"
            );
            stranger.go();
            if other.covers() {
                // The advice is right.
                unmount(&volume.roots[0]);
            }
            assert_eq!(mounts(volume.dir.path()), 0, "{case}");
            sound(&volume, 1);
            runs += 1;
        }
    }
    println!("STRANGERS,{runs} starts");
}

/// The same with a mount on top, and no control of FUSE connections. Then nothing safe can
/// be done, so the mount stays and refuses everything until somebody unmounts both.
#[test]
#[ignore = "requires FUSE"]
fn a_mount_below_another_one_waits_for_an_unmount() {
    let _one = one_mount_at_a_time();
    if !superuser() {
        return println!("ONLY AS ROOT");
    }
    let volume = Volume::new(3);
    // Whether the session of the covered mount runs already.
    for runs in [false, true] {
        fs::write(&volume.image, &volume.killed).unwrap();
        let stranger = Arc::new(Stranger::new(&volume, Other::Over));
        let comes = Arc::clone(&stranger);
        let (last, is_last) = mpsc::channel();
        let server = volume.start_uncut(1, move |role, id| {
            match (role, id) {
                ("mount", 3) if !runs => {
                    comes.come();
                    return Err(no_thread());
                }
                ("admit", _) => comes.come(),
                ("unmount", 2) => last.send(()).unwrap(),
                _ => {}
            }
            Ok(())
        });
        is_last.recv_timeout(LIMIT).unwrap();
        // It and the one on top.
        until("the end of the others", || mounts(volume.dir.path()) == 2);
        sleep(Duration::from_millis(300));
        assert!(!server.is_finished());
        stranger.is_well();
        stranger.go();
        let at = volume.roots[0].clone();
        if runs {
            // From here on the path leads to it again, and nothing is on it.
            let seen = fs::create_dir(at.join("early")).unwrap_err();
            assert_eq!(seen.raw_os_error(), Some(nix::libc::EIO));
            unmount(&at);
        }
        // Without a loop only `destroy` waits, and it sees that the way is free.
        let error = finish(server).unwrap_err().to_string();
        assert!(
            error.ends_with("All groups have recovered, and none is mounted"),
            "{error}"
        );
        assert_eq!(mounts(volume.dir.path()), 0);
        assert!(fs::read(&volume.image).unwrap() == volume.recovered);
        sound(&volume, 1);
    }
}

/// After the admission the loop of the library ends, and its connection is alive. The
/// library now unmounts by itself, by path, and that leads to a stranger, or to the mount
/// with a stranger below it.
#[test]
#[ignore = "requires FUSE"]
fn the_library_never_unmounts_a_stranger() {
    let _one = one_mount_at_a_time();
    let volume = Volume::new(3);
    let device = volume.dir.path().metadata().unwrap().dev();
    // The mount finds it, too.
    let _control = Connections::new();
    // None for no stranger.
    let cases = [
        None,
        Some(Other::Directory),
        Some(Other::Alive),
        Some(Other::Dead),
        Some(Other::Over),
        Some(Other::Above),
    ];
    for (other, below) in cases
        .map(|other| (other, false))
        .into_iter()
        .chain([(None, true)])
    {
        if (other.is_some_and(Other::covers) || below) && !superuser() {
            continue;
        }
        fs::write(&volume.image, &volume.killed).unwrap();
        let stranger = other.map(|other| Stranger::new(&volume, other));
        // The child of the start can come late, after a request of `mounted`.
        let armed = Arc::new(AtomicBool::new(false));
        let is_armed = Arc::clone(&armed);
        let shared: Shared = Arc::new(move |_, role, id| {
            if (role, id) == ("space", 1) && is_armed.load(Ordering::SeqCst) {
                std::panic::resume_unwind(Box::new("the loop ends"));
            }
            Ok(())
        });
        let server = volume.start_with(1, |_, _| Ok(()), shared);
        until("the mounts", || {
            volume.roots.iter().all(|root| mounted(root, device))
        });
        let mut at = volume.roots[0].clone();
        fs::write(at.join("kept"), b"kept").unwrap();
        let held = fs::File::open(&at).unwrap();
        let sub = at.join("sub");
        if below {
            fs::create_dir(&sub).unwrap();
            let mut mount = Command::new("mount");
            mount.args(["-t", "tmpfs", "stranger"]).arg(&sub);
            assert!(mount.status().unwrap().success());
        }
        let mut numbers = table(volume.dir.path(), "stranger");
        if let Some(stranger) = &stranger {
            stranger.come();
            at = stranger.first();
            numbers = stranger.numbers();
        }
        // Through an open file, because the path of a covered mount leads to the other.
        armed.store(true, Ordering::SeqCst);
        let seen = nix::sys::statfs::fstatfs(&held);
        assert!(seen.is_err(), "{other:?} {below} {seen:?}");
        drop(held);
        until("the end of group 1", || waiting(&volume, |all| all[0] == 0));
        for (id, root) in [(2, &volume.roots[1]), (3, &volume.roots[2])] {
            check(id, root);
        }
        let covered = other.is_some_and(Other::covers);
        until("the end of its mount", || {
            covered || below || !mountpoints(volume.dir.path()).contains(&at) || other.is_none()
        });
        unmount(&volume.roots[1]);
        unmount(&volume.roots[2]);
        let error = finish(server).unwrap_err().to_string();
        let mut text = "group 1: the FUSE session failed: event loop thread panicked. Every \
                        completed change is durable."
            .to_owned();
        if covered || below {
            let on_it = match &stranger {
                Some(stranger) if other == Some(Other::Above) => &stranger.parent,
                _ if below => &sub,
                _ => &at,
            };
            text += &format!(
                " A dead mount of group 1 is left at {at}, because {} belongs to another mount, \
                 which was left alone. When nobody needs that, unmount it, and then remove the \
                 dead one with `fusermount3 -u {at}`.",
                on_it.display(),
                at = at.display()
            );
        }
        assert_eq!(error, text, "{other:?}");
        match stranger {
            Some(stranger) => {
                assert_eq!(numbers, stranger.numbers());
                stranger.is_well();
                stranger.go();
            }
            None => assert_eq!(numbers, table(volume.dir.path(), "stranger")),
        }
        if below {
            // Its path is behind a dead mount. The superuser can take both at once.
            assert_eq!(numbers.len(), 1);
            let status = Command::new("umount").arg("-l").arg(&at).status();
            assert!(status.unwrap().success());
        } else if covered {
            unmount(&at);
        }
        assert_eq!(mounts(volume.dir.path()), 0, "{other:?}");
        // From the bytes alone.
        let server = volume.start(1, |_, _| Ok(()));
        until("the mounts", || {
            volume.roots.iter().all(|root| mounted(root, device))
        });
        assert_eq!(fs::read(volume.roots[0].join("kept")).unwrap(), b"kept");
        volume.roots.iter().for_each(|root| unmount(root));
        finish(server).unwrap();
        assert_eq!(live(&volume.image), [0; 3]);
    }
}

/// The kernel cuts off a group in operation, and nothing else is wrong. The library
/// reports that like an unmount. The mount that is left tells the difference.
#[test]
#[ignore = "requires FUSE"]
fn a_connection_that_is_cut_off_is_no_unmount() {
    let _one = one_mount_at_a_time();
    let volume = Volume::new(3);
    let device = volume.dir.path().metadata().unwrap().dev();
    let control = Connections::new();
    // Whether somebody removes the dead mount before the command looks for it. Then nothing
    // tells the two ends apart, and the command cannot report it.
    for removed in [false, true] {
        fs::write(&volume.image, &volume.killed).unwrap();
        let (seen, is_seen) = mpsc::channel();
        let root = volume.roots[1].clone();
        let shared: Shared = Arc::new(move |_, role, id| {
            if (role, id) == ("ended", 2) {
                if removed {
                    unmount(&root);
                }
                seen.send(()).unwrap();
            }
            Ok(())
        });
        let server = volume.start_with(2, |_, _| Ok(()), shared);
        until("the mounts", || {
            volume.roots.iter().all(|root| mounted(root, device))
        });
        let [first, second, third] = &volume.roots[..] else {
            panic!("three groups")
        };
        fs::write(second.join("kept"), b"kept").unwrap();
        control.abort(second);
        is_seen.recv_timeout(LIMIT).unwrap();
        until("the end of group 2", || waiting(&volume, |all| all[1] == 0));
        for (id, root) in [(1, first), (3, third)] {
            fs::write(root.join("more"), b"more").unwrap();
            fs::remove_file(root.join("more")).unwrap();
            check(id, root);
            unmount(root);
        }
        if removed {
            finish(server).unwrap();
        } else {
            assert_eq!(
                finish(server).unwrap_err().to_string(),
                format!(
                    "group 2: the FUSE connection ended without an unmount. Every completed change is \
                 durable. A dead mount of group 2 is left. Remove it with `fusermount3 -u {}`.",
                    second.display()
                )
            );
            assert_eq!(mounts(volume.dir.path()), 1);
            unmount(second);
        }
        assert_eq!(mounts(volume.dir.path()), 0);
        assert_eq!(live(&volume.image), [0; 3]);
        let server = volume.start(2, |_, _| Ok(()));
        until("the mounts", || {
            volume.roots.iter().all(|root| mounted(root, device))
        });
        assert_eq!(fs::read(second.join("kept")).unwrap(), b"kept");
        fs::remove_file(second.join("kept")).unwrap();
        volume.check_all();
        volume.roots.iter().for_each(|root| unmount(root));
        finish(server).unwrap();
    }
}

/// After the admission somebody moves the mount of group 2, and then the kernel cuts it off.
/// The library reports that like an unmount, and the known path leads nowhere.
#[test]
#[ignore = "requires FUSE"]
fn a_moved_mount_without_a_server_is_no_unmount() {
    let _one = one_mount_at_a_time();
    let volume = Volume::new(3);
    let device = volume.dir.path().metadata().unwrap().dev();
    let control = Connections::new();
    let server = volume.start(1, |_, _| Ok(()));
    until("the mounts", || {
        volume.roots.iter().all(|root| mounted(root, device))
    });
    let second = &volume.roots[1];
    let (parent, moved) = (second.parent().unwrap(), volume.dir.path().join("moved"));
    fs::rename(parent, &moved).unwrap();
    // It goes on there.
    check(2, &moved.join("root"));
    fs::write(moved.join("root/kept"), b"kept").unwrap();
    control.abort(&moved.join("root"));
    until("the end of group 2", || waiting(&volume, |all| all[1] == 0));
    unmount(&volume.roots[0]);
    unmount(&volume.roots[2]);
    let error = finish(server).unwrap_err().to_string();
    let at = moved.join("root");
    assert_eq!(
        error,
        format!(
            "group 2: the FUSE connection ended without an unmount. Every completed change is \
             durable. A dead mount of group 2 is left. Remove it with `fusermount3 -u {}`.",
            at.display()
        )
    );
    // The advice is right.
    unmount(&at);
    assert_eq!(mounts(volume.dir.path()), 0);
    fs::rename(&moved, parent).unwrap();
    sound_with(&volume, "kept");
}

/// Nobody can read the table of mounts at the end of a session. The library reports a normal
/// end, and the mount says that it does not know. With the table the same end is quiet.
#[test]
#[ignore = "requires FUSE"]
fn an_end_that_nobody_can_check_is_said() {
    let _one = one_mount_at_a_time();
    let volume = Volume::new(3);
    let device = volume.dir.path().metadata().unwrap().dev();
    for (blind, cancelled) in [(false, false), (true, false), (true, true), (false, true)] {
        fs::write(&volume.image, &volume.killed).unwrap();
        let hidden = Arc::new(Mutex::new(None));
        let (hides, second) = (Arc::clone(&hidden), volume.roots[1].clone());
        let shared: Shared = Arc::new(move |_, role, id| {
            if blind && (role, id) == ("ended", 2) {
                *hides.lock().unwrap() = Some(Blind::new(&second));
            }
            Ok(())
        });
        let sources = Arc::new(Mutex::new(Vec::new()));
        let (notes, dir) = (Arc::clone(&sources), volume.dir.path().to_path_buf());
        let hook = move |role: &str, _| {
            if role == "admit" {
                *notes.lock().unwrap() = names(&dir);
                if cancelled {
                    return Err(no_thread());
                }
            }
            Ok(())
        };
        let server = volume.start_with(1, hook, shared);
        if !cancelled {
            until("the mounts", || {
                volume.roots.iter().all(|root| mounted(root, device))
            });
            volume.roots.iter().for_each(|root| unmount(root));
        }
        let end = finish(server);
        drop(hidden.lock().unwrap().take());
        assert_eq!(mounts(volume.dir.path()), 0);
        let sources = sources.lock().unwrap();
        // One for each group, and a new one each time.
        assert_eq!(sources.iter().collect::<BTreeSet<_>>().len(), 3);
        let unknown = format!(
            " Nobody can tell whether a dead mount of group 2 is left. If there is one, `findmnt -S \
             {}` shows where.",
            sources[1]
        );
        assert!(sources[1].starts_with("astrafs-") && sources[1].ends_with("-2"));
        let wanted = match (blind, cancelled) {
            (false, false) => None,
            (true, false) => Some(format!(
                "group 2: the FUSE session ended. Every completed change is durable.{unknown}"
            )),
            (true, true) => Some(format!(
                "{}. All groups have recovered, and none is served.{unknown}",
                no_thread()
            )),
            (false, true) => Some(format!(
                "{}. All groups have recovered, and none is mounted",
                no_thread()
            )),
        };
        assert_eq!(end.err().map(|e| e.to_string()), wanted);
        sound(&volume, 1);
    }
}

/// A process keeps the root of group 1 open while the start is cancelled. The unmount leaves
/// the connection alive then, and nothing in the table leads to it. It ends all the same.
#[test]
#[ignore = "requires FUSE"]
fn a_mount_in_use_ends_with_its_start() {
    let _one = one_mount_at_a_time();
    let volume = Volume::new(3);
    fs::write(&volume.image, &volume.killed).unwrap();
    // The mount finds it, too.
    let _control = Connections::new();
    let (send, held) = mpsc::channel();
    let first = volume.roots[0].clone();
    let server = volume.start(1, move |role, _| {
        if role != "admit" {
            return Ok(());
        }
        // As a place only, so this is no request.
        let mut open = fs::OpenOptions::new();
        open.read(true).custom_flags(nix::libc::O_PATH);
        send.send(open.open(&first).unwrap()).unwrap();
        Err(no_thread())
    });
    let held = held.recv_timeout(LIMIT).unwrap();
    let error = finish(server).unwrap_err().to_string();
    assert_eq!(
        error,
        format!(
            "{}. All groups have recovered, and none is mounted",
            no_thread()
        )
    );
    let seen = nix::sys::statfs::fstatfs(&held).unwrap_err();
    assert!(is_dead(seen), "{seen}");
    drop(held);
    assert_eq!(mounts(volume.dir.path()), 0);
    assert!(fs::read(&volume.image).unwrap() == volume.recovered);
    sound(&volume, 1);
}

/// The sources of the mounts below `dir` in the order of the groups.
fn names(dir: &Path) -> Vec<String> {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    let mut all: Vec<_> = table
        .lines()
        .filter(|line| Path::new(line.split(' ').nth(4).unwrap()).starts_with(dir))
        .map(|line| line.split_once(" - ").unwrap().1.split(' ').nth(1).unwrap())
        .map(str::to_owned)
        .collect();
    all.sort();
    all
}

/// A second mount of the same session, made by the superuser, at any moment. The first one
/// goes, and the other stays without a server and has a name in the message.
#[test]
#[ignore = "requires FUSE"]
fn a_copy_of_a_mount_is_left_and_said() {
    let _one = one_mount_at_a_time();
    if !superuser() {
        return println!("ONLY AS ROOT");
    }
    let volume = Volume::new(3);
    let copy = volume.dir.path().join("copy-of-1");
    fs::create_dir(&copy).unwrap();
    // Whether the first one has moved when the mount looks for it, and something else is at the
    // path. Then none is certain, and the library must not unmount either.
    for moved in [false, true] {
        fs::write(&volume.image, &volume.killed).unwrap();
        let (first, at) = (volume.roots[0].clone(), copy.clone());
        let away = volume.dir.path().join("moved");
        let to = away.clone();
        let server = volume.start(1, move |role, id| {
            if (role, id) == ("look", 1) {
                let mut bind = Command::new("mount");
                bind.arg("--bind").args([&first, &at]);
                assert!(bind.status().unwrap().success());
                if moved {
                    fs::rename(first.parent().unwrap(), &to).unwrap();
                    fs::create_dir_all(&first).unwrap();
                    let mut other = Command::new("mount");
                    other.args(["-t", "tmpfs", "stranger"]).arg(&first);
                    assert!(other.status().unwrap().success());
                }
            }
            match role {
                "admit" => Err(no_thread()),
                _ => Ok(()),
            }
        });
        let error = finish(server).unwrap_err().to_string();
        println!("COPY,{moved},{error}");
        if moved {
            assert_eq!(table(volume.dir.path(), "stranger").len(), 1);
            unmount(&volume.roots[0]);
            fs::remove_dir_all(volume.roots[0].parent().unwrap()).unwrap();
        }
        let left = mountpoints(volume.dir.path());
        if moved {
            assert!(error.starts_with(
                "group 1: there are several mounts of its session, and none is certain to be the \
                 first. All groups have recovered, and none is served. A dead mount of group 1 is \
                 left. Remove it with `fusermount3 -u "
            ));
            // Nobody could tell which to unmount, so only the connection has ended.
            assert_eq!(left.len(), 2);
        } else {
            assert_eq!(
                error,
                format!(
                    "{}. All groups have recovered, and none is served. A dead mount of group 1 is \
                     left. Remove it with `fusermount3 -u {}`.",
                    no_thread(),
                    copy.display()
                )
            );
            assert_eq!(left, std::slice::from_ref(&copy));
        }
        left.iter().for_each(|at| unmount(at));
        if moved {
            fs::rename(&away, volume.roots[0].parent().unwrap()).unwrap();
        }
        sound(&volume, 1);
    }
}

/// All groups work after a new mount, and group 2 has kept this file.
fn sound_with(volume: &Volume, kept: &str) {
    let device = volume.dir.path().metadata().unwrap().dev();
    let server = volume.start(1, |_, _| Ok(()));
    until("the mounts", || {
        volume.roots.iter().all(|root| mounted(root, device))
    });
    let kept = volume.roots[1].join(kept);
    assert_eq!(fs::read(&kept).unwrap(), b"kept");
    fs::remove_file(kept).unwrap();
    volume.check_all();
    volume.roots.iter().for_each(|root| unmount(root));
    finish(server).unwrap();
}

/// The children of this process: those that live, and those that have ended and still have
/// their number.
fn children() -> (usize, usize) {
    let own = std::process::id().to_string();
    let (mut live, mut ended) = (0, 0);
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // Behind the name, which can have spaces.
        let mut fields = stat.rsplit(") ").next().unwrap().split(' ');
        let (state, parent) = (fields.next().unwrap(), fields.next().unwrap());
        match (parent == own, state) {
            (false, _) => {}
            (true, "Z" | "X") => ended += 1,
            (true, _) => live += 1,
        }
    }
    (live, ended)
}

/// If an application comes to each group before its session runs, every child waits behind
/// such a request until the admission. So there are as many as groups, and never more. They
/// end with the admission or with the cancellation.
#[test]
#[ignore = "requires FUSE"]
fn each_group_has_one_child_at_most() {
    let _one = one_mount_at_a_time();
    for groups in [1, 2, 4, 8] {
        let volume = Volume::new(groups);
        for (early, fails) in [(false, false), (true, false), (true, true)] {
            fs::write(&volume.image, &volume.killed).unwrap();
            let most = Arc::new(Mutex::new((0, (0, 0))));
            let note = Arc::clone(&most);
            let seen = move || {
                let now = children();
                let mut most = note.lock().unwrap();
                *most = (most.0.max(now.0 + now.1), now);
            };
            let ask = seen.clone();
            let shared: Shared = Arc::new(move |_, role, _| {
                if role == "ask" {
                    ask();
                }
                Ok(())
            });
            let (send, asked) = mpsc::channel();
            let (roots, control) = (volume.roots.clone(), Connections::new());
            let server = volume.start_with(
                1,
                move |role, id| {
                    if role == "look" && id as usize == groups && early {
                        for root in roots.clone() {
                            let send = send.clone();
                            thread::spawn(move || send.send(nix::sys::statfs::statfs(&root).err()));
                        }
                        // No session runs yet, so these are the first requests.
                        let waits = |root: &PathBuf| control.requests(root) == 1;
                        until("the requests", || roots.iter().all(waits));
                    }
                    if role == "admit" {
                        seen();
                        if fails {
                            return Err(no_thread());
                        }
                    }
                    Ok(())
                },
                shared,
            );
            if early {
                for _ in 0..groups {
                    let answer = asked.recv_timeout(LIMIT).unwrap();
                    assert_eq!(answer.is_some(), fails, "{answer:?}");
                }
            }
            if fails {
                let error = finish(server).unwrap_err().to_string();
                assert!(error.ends_with("and none is mounted"), "{error}");
                assert!(fs::read(&volume.image).unwrap() == volume.recovered);
            } else {
                let device = volume.dir.path().metadata().unwrap().dev();
                until("the mounts", || {
                    volume.roots.iter().all(|root| mounted(root, device))
                });
                until("the end of the children", || children() == (0, 0));
                volume.check_all();
                volume.roots.iter().for_each(|root| unmount(root));
                finish(server).unwrap();
            }
            assert_eq!(children(), (0, 0));
            assert_eq!(mounts(volume.dir.path()), 0);
            let (most, last) = *most.lock().unwrap();
            println!("CHILDREN,{groups},{early},{fails},{most},{last:?}");
            assert!(most <= groups);
            if early {
                assert_eq!(last, (groups, 0));
            }
        }
        sound(&volume, 1);
    }
}

fn space_of(root: &Path) -> [u64; 8] {
    let s = nix::sys::statfs::statfs(root).unwrap();
    [
        s.blocks(),
        s.blocks_free(),
        s.blocks_available(),
        s.files(),
        s.files_free(),
        s.block_size() as u64,
        s.maximum_name_length() as u64,
        s.optimal_transfer_size() as u64,
    ]
}

/// The number of the process that asked belongs to the start only. Here a later one
/// has the same number, and asks a group that has had no other request at all.
#[test]
#[ignore = "requires FUSE"]
fn the_number_of_the_child_means_nothing_later() {
    let _one = one_mount_at_a_time();
    let volume = Volume::new(3);
    // No reclamation is left that would change the free space.
    sound(&volume, 1);
    let known = Arc::new(Mutex::new(BTreeMap::new()));
    let notes = Arc::clone(&known);
    let shared: Shared = Arc::new(move |start, role, id| {
        if role == "answer" {
            let group = start.state().groups[id as usize - 1];
            notes.lock().unwrap().insert(id, group.question);
        }
        Ok(())
    });
    let server = volume.start_with(1, |_, _| Ok(()), shared);
    let device = volume.dir.path().metadata().unwrap().dev();
    // Without a request of any application.
    until("the questions", || known.lock().unwrap().len() == 3);
    until("the admission", || mounted(&volume.roots[2], device));
    let numbers: Vec<_> = known.lock().unwrap().values().copied().collect();
    let all: Vec<_> = numbers
        .iter()
        .map(|question| match question {
            Question::Asked(number) => *number,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(all.iter().collect::<BTreeSet<_>>().len(), 3);
    for (number, root) in all.iter().zip(&volume.roots) {
        POSED.store(*number, Ordering::SeqCst);
        let posed = space_of(root);
        POSED.store(0, Ordering::SeqCst);
        assert_eq!(posed, space_of(root));
        assert!(posed.iter().all(|field| *field != 0), "{posed:?}");
        assert_eq!(posed[5..], [4096, 255, 4096]);
    }
    volume.check_all();
    volume.roots.iter().for_each(|root| unmount(root));
    finish(server).unwrap();
}

/// An application asks for the space before the mount knows the number of its child, and
/// again before the admission. It waits, and gets the real numbers.
#[test]
#[ignore = "requires FUSE"]
fn an_application_that_asks_first_gets_the_real_space() {
    let _one = one_mount_at_a_time();
    let volume = Volume::new(3);
    let (send, asked) = mpsc::channel();
    let roots = volume.roots.clone();
    let shared: Shared = Arc::new(move |start, role, id| {
        if role == "ask" {
            let (send, root) = (send.clone(), roots[id as usize - 1].clone());
            thread::spawn(move || send.send(space_of(&root)));
            // Its request has come, and waits for the number of the child.
            sleep(Duration::from_millis(60));
            let group = start.state().groups[id as usize - 1];
            assert_eq!(group, Group::default());
        }
        Ok(())
    });
    let server = volume.start_with(1, |_, _| Ok(()), shared);
    for _ in 0..3 {
        let space = asked.recv_timeout(LIMIT).unwrap();
        assert!(space.iter().all(|field| *field != 0), "{space:?}");
    }
    volume.check_all();
    volume.roots.iter().for_each(|root| unmount(root));
    finish(server).unwrap();
}

/// An application comes first with another request, so the question of the mount waits
/// until the admission. It is no request for the space even then: a start counts nothing,
/// and the first application that asks gets the real numbers.
#[test]
#[ignore = "requires FUSE"]
fn a_late_question_is_no_request_for_the_space() {
    let _one = one_mount_at_a_time();
    let volume = Volume::new(3);
    let roots = volume.roots.clone();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let note = Arc::clone(&seen);
    let shared: Shared = Arc::new(move |start, role, id| {
        match role {
            "ask" => {
                let root = roots[id as usize - 1].clone();
                thread::spawn(move || fs::metadata(root));
                until("the request", || {
                    start.state().groups[id as usize - 1].works
                });
            }
            "late" | "space" => note.lock().unwrap().push((role.to_owned(), id)),
            _ => {}
        }
        Ok(())
    });
    let server = volume.start_with(1, |_, _| Ok(()), shared);
    let device = volume.dir.path().metadata().unwrap().dev();
    until("the mounts", || {
        volume.roots.iter().all(|root| mounted(root, device))
    });
    until("the questions", || seen.lock().unwrap().len() == 3);
    until("the end of the children", || children() == (0, 0));
    let mut all = std::mem::take(&mut *seen.lock().unwrap());
    all.sort();
    assert_eq!(all, [1, 2, 3].map(|id| ("late".to_owned(), id)));
    for root in &volume.roots {
        let space = space_of(root);
        assert!(space.iter().all(|field| *field != 0), "{space:?}");
    }
    let all = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(all, [1, 2, 3].map(|id| ("space".to_owned(), id)));
    volume.check_all();
    volume.roots.iter().for_each(|root| unmount(root));
    finish(server).unwrap();
}

/// The number of the child means it only once, and only until its end.
#[test]
fn the_number_of_a_late_child_ends_with_the_child() {
    for asks in [true, false] {
        let start = Arc::new(Start::new(1).unwrap());
        start.tell(|turn| turn.allow(0));
        start.works(0);
        let dir = tempfile::tempdir().unwrap();
        let go = dir.path().join("go");
        let wait = format!("until test -e {}; do sleep 0.01; done", go.display());
        let other = Arc::clone(&start);
        let asked = thread::spawn(move || other.ask(0, &Path::new(SCRIPT).join(wait)));
        start.run_next(0).unwrap();
        let Question::Asked(number) = start.state().groups[0].question else {
            panic!("no question");
        };
        start.admit().unwrap();
        // For the start the number is over, as before.
        assert!(!start.take(0, number));
        assert!(!start.is_own(0, 0) && !start.is_own(0, number + 1));
        if asks {
            assert!(start.is_own(0, number));
            assert!(!start.is_own(0, number));
        }
        fs::write(go, "").unwrap();
        asked.join().unwrap();
        assert!(!start.is_own(0, number) && !start.is_own(0, 0));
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
            let error = nix::sys::statfs::statfs(root).unwrap_err();
            assert!(is_dead(error), "{error}");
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

    /// The control files of the mount at `root`.
    fn of(&self, root: &Path) -> io::Result<PathBuf> {
        let info = fs::read_to_string("/proc/self/mountinfo")?;
        let mut lines = info.lines().map(|l| l.split(' ').collect::<Vec<_>>());
        let line = lines.find(|l| Path::new(l[4]) == root).unwrap();
        let id = line[2].split(':').nth(1).unwrap();
        Ok(self.dir.join(id))
    }

    /// The file that cuts off the mount at `root`.
    fn open(&self, root: &Path) -> io::Result<fs::File> {
        let path = self.of(root)?.join("abort");
        fs::OpenOptions::new().write(true).open(path)
    }

    /// How many requests to the mount at `root` have no answer yet.
    fn requests(&self, root: &Path) -> usize {
        let text = fs::read_to_string(self.of(root).unwrap().join("waiting")).unwrap();
        text.trim().parse().unwrap()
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

/// The session of a group in the next test.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Does {
    Work,
    Nothing,
    WorkAndEnd,
    End,
}

/// The start alone, without a mount: every order of what the threads can do. Also a panic
/// between two threads ends the wait.
#[test]
fn a_start_never_keeps_a_thread() {
    let (send, done) = mpsc::channel();
    thread::spawn(move || {
        let run = |sessions: [Does; 3], fail: bool| {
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
                            Does::Work => {
                                start.tell(|turn| turn.asked(at, 7));
                                // The end of an earlier group can come right before this.
                                let is_over = || start.state().phase == Phase::Cancelled;
                                assert!(start.take(at, 7) || is_over());
                                start.admitted();
                            }
                            // Something else answers for it.
                            Does::Nothing => {
                                start.ask(at, Path::new("/"));
                                start.admitted();
                            }
                            // It works, and ends before the last one does.
                            Does::WorkAndEnd => {
                                start.tell(|turn| turn.asked(at, 7));
                                start.works(at);
                            }
                            Does::End => {}
                        }
                        ending.now();
                    };
                    starter.spawn("test", at as u32, session).unwrap();
                }
                assert!(ran.lock().unwrap().is_empty());
                assert!(!fail, "between two threads");
                for (at, end) in sessions.iter().enumerate() {
                    start.run_next(at)?;
                    if *end == Does::WorkAndEnd {
                        // Its end comes before the admission.
                        until("an end", || start.state().groups[at].ended);
                    }
                }
                starter.admit()
            });
            let mut ran = ran.into_inner().unwrap();
            ran.sort_unstable();
            (result, ran)
        };
        assert_eq!(run([Does::Work; 3], false), (Ok(()), vec![0, 1, 2]));
        for at in 0..3 {
            for (does, failure) in [
                (Does::Nothing, Failure::Unseen),
                (Does::End, Failure::Ended),
                // The mount sees the end at once, or at the admission.
                (Does::WorkAndEnd, Failure::Ended),
            ] {
                let mut all = [Does::Work; 3];
                all[at] = does;
                assert_eq!(run(all, false), (Err((at, failure)), vec![]));
            }
        }
        let panicked = catch_unwind(AssertUnwindSafe(|| run([Does::Work; 3], true)));
        assert!(panicked.is_err());
        send.send(()).unwrap();
    });
    done.recv_timeout(LIMIT).unwrap();
}

/// What can happen to a start. The number is that of a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    /// The session of the next group may run.
    Next,
    /// The mount knows the number of the child.
    Asked(usize),
    /// There is no child.
    NoChild(usize),
    /// A request of an application.
    Request(usize),
    /// A request for the space from the child, and from another process.
    Child(usize),
    Stranger(usize),
    /// The child has ended: with an answer, at a dead mount, or in any other way.
    Zero(usize),
    Dead(usize),
    Killed(usize),
    /// The session has ended.
    End(usize),
    Admit,
    Cancel,
}
use Event::*;

/// What must be true after a history. It looks at the history alone and has no state, so
/// it repeats nothing of the code. `None` stands for a start that is still going on.
struct Rules<'h> {
    groups: usize,
    history: &'h [Event],
}

impl Rules<'_> {
    fn before(&self, at: usize) -> Rules<'_> {
        Rules {
            groups: self.groups,
            history: &self.history[..at],
        }
    }

    /// Whether `event` happened when `is` was true.
    fn once(&self, event: Event, is: impl Fn(&Rules<'_>) -> bool) -> bool {
        let mut all = self.history.iter().enumerate();
        all.any(|(at, e)| *e == event && is(&self.before(at)))
    }

    fn has(&self, event: Event) -> bool {
        self.history.contains(&event)
    }

    fn over(&self) -> Option<bool> {
        self.history
            .iter()
            .enumerate()
            .find_map(|(at, event)| match event {
                Admit if self.before(at).is_complete() => Some(true),
                Cancel => Some(false),
                _ => None,
            })
    }

    /// The session may run, and the start goes on.
    fn runs(&self, group: usize) -> bool {
        let allowed = self.history.iter().filter(|e| **e == Next).count();
        allowed > group && self.over().is_none()
    }

    /// The child is known and may still ask.
    fn is_asking(&self, group: usize) -> bool {
        self.once(Asked(group), |then| {
            then.runs(group) && !then.has_failed(group)
        }) && !self.is_answered(group)
            && !self.has_failed(group)
    }

    fn is_answered(&self, group: usize) -> bool {
        self.once(Child(group), |then| {
            then.runs(group) && then.is_asking(group)
        })
    }

    /// Why the question failed. The first reason is the only one.
    fn why(&self, group: usize) -> Option<Failure> {
        self.history.iter().enumerate().find_map(|(at, event)| {
            let then = self.before(at);
            let failure = match event {
                NoChild(g) if *g == group && !then.once(Asked(group), |t| t.runs(group)) => {
                    Failure::Unasked(11)
                }
                Zero(g) if *g == group && then.is_asking(group) => Failure::Unseen,
                Dead(g) if *g == group && then.is_asking(group) => Failure::Disconnected,
                Killed(g) if *g == group && then.is_asking(group) => Failure::Unasked(4),
                _ => return None,
            };
            then.runs(group).then_some(failure)
        })
    }

    fn has_failed(&self, group: usize) -> bool {
        self.why(group).is_some()
    }

    /// Every group has a session that works and has not ended, and a question without a
    /// failure.
    fn is_complete(&self) -> bool {
        (0..self.groups).all(|group| {
            let works = self.has(Request(group)) || self.is_answered(group);
            let asked = self.is_asking(group) || self.is_answered(group);
            self.runs(group) && works && asked && !self.has(End(group))
        })
    }

    fn failure(&self) -> Option<(usize, Failure)> {
        (0..self.groups).find_map(|group| {
            let why = self.why(group);
            let ended = self.has(End(group)).then_some(Failure::Ended);
            let first = why.filter(|why| *why == Failure::Unseen);
            Some((group, first.or(ended).or(why)?))
        })
    }
}

/// The number of the child of a group, and of another process.
fn number(group: usize) -> u32 {
    100 + group as u32
}

/// Run a history and compare each step.
fn compare(groups: usize, history: &[Event]) -> Turn {
    let mut turn = Turn::new(vec![Group::default(); groups]);
    let mut next = 0;
    for (at, event) in history.iter().enumerate() {
        let rules = Rules {
            groups,
            history: &history[..=at],
        };
        let then = rules.before(at);
        match *event {
            Next => {
                turn.allow(next);
                next += 1;
            }
            Asked(g) => turn.asked(g, number(g)),
            // There is one child or none.
            NoChild(g) if then.once(Asked(g), |t| t.runs(g)) => {}
            NoChild(g) => turn.failed(g, Failure::Unasked(11)),
            Request(g) => turn.works(g),
            Child(g) => {
                let taken = turn.take(g, number(g));
                let should = then.runs(g) && then.is_asking(g);
                assert_eq!(taken, should, "{history:?} at {at}");
            }
            Stranger(g) => assert!(!turn.take(g, 7), "{history:?} at {at}"),
            // A child that the mount does not know cannot end for it.
            Zero(g) if then.once(Asked(g), |t| t.runs(g)) => turn.failed(g, Failure::Unseen),
            Dead(g) if then.once(Asked(g), |t| t.runs(g)) => turn.failed(g, Failure::Disconnected),
            Killed(g) if then.once(Asked(g), |t| t.runs(g)) => turn.failed(g, Failure::Unasked(4)),
            Zero(_) | Dead(_) | Killed(_) => {}
            End(g) => turn.ended(g),
            Admit => {
                let admitted = turn.admit().is_ok();
                let should = then.over().is_none() && then.is_complete();
                assert_eq!(admitted, should, "{history:?} at {at}");
            }
            Cancel => turn.cancel(),
        }
        let over = match turn.phase {
            Phase::Admitted => Some(true),
            Phase::Cancelled => Some(false),
            Phase::Prepare(_) => None,
        };
        assert_eq!(over, rules.over(), "{history:?} at {at}");
        assert_eq!(turn.failure(), rules.failure(), "{history:?} at {at}");
        // Before the end of the start a number means something only while its process asks.
        for (g, group) in turn.groups.iter().enumerate() {
            let asks = matches!(group.question, Question::Asked(_));
            assert_eq!(asks, rules.runs(g) && rules.is_asking(g), "{history:?}");
        }
    }
    turn
}

/// All orders of up to six events of one group, and all orders of a sound start of two
/// groups with one more event, against rules that know only the history.
#[test]
fn every_order_of_a_start_follows_the_rules() {
    let one = [
        Next,
        Asked(0),
        NoChild(0),
        Request(0),
        Child(0),
        Stranger(0),
        Zero(0),
        Dead(0),
        Killed(0),
        End(0),
        Admit,
        Cancel,
    ];
    let mut counts = [0_u64; 2];
    let mut admitted = [0_u64; 2];
    let mut lists: Vec<Vec<Event>> = vec![vec![]];
    for _ in 0..5 {
        lists = lists
            .iter()
            .flat_map(|list| one.iter().map(move |e| [&list[..], &[*e]].concat()))
            .collect();
        for list in &lists {
            counts[0] += 1;
            admitted[0] += u64::from(compare(1, list).phase == Phase::Admitted);
        }
    }
    fn orders(rest: &mut Vec<Event>, list: &mut Vec<Event>, then: &mut dyn FnMut(&[Event])) {
        if rest.is_empty() {
            return then(list);
        }
        for at in 0..rest.len() {
            // Two equal events have one order.
            if rest[..at].contains(&rest[at]) {
                continue;
            }
            let event = rest.remove(at);
            list.push(event);
            orders(rest, list, then);
            list.pop();
            rest.insert(at, event);
        }
    }
    let more = [
        NoChild(1),
        Request(0),
        Stranger(0),
        Child(0),
        Zero(0),
        Dead(1),
        Killed(0),
        End(0),
        Cancel,
        Admit,
    ];
    for event in more {
        let mut all = vec![
            Next,
            Next,
            Asked(0),
            Asked(1),
            Child(0),
            Request(1),
            Admit,
            event,
        ];
        orders(&mut all, &mut Vec::new(), &mut |list| {
            counts[1] += 1;
            admitted[1] += u64::from(compare(2, list).phase == Phase::Admitted);
        });
    }
    println!("ORDERS,one group {counts:?} histories, {admitted:?} of them admitted");
    assert!(admitted.iter().all(|n| *n != 0));
}

/// Two events that belong together have the same end in both orders, and a callback never
/// makes up for a failure.
#[test]
fn the_order_of_a_callback_and_a_failure_does_not_matter() {
    for (failure, expected) in [
        (Zero(0), Failure::Unseen),
        (Dead(0), Failure::Disconnected),
        (Killed(0), Failure::Unasked(4)),
        (End(0), Failure::Ended),
    ] {
        for pair in [[Request(0), failure], [failure, Request(0)]] {
            let list = [&[Next, Asked(0)], &pair[..], &[Admit]].concat();
            let turn = compare(1, &list);
            assert_eq!(turn.failure(), Some((0, expected)), "{list:?}");
            assert_eq!(turn.phase, Phase::Prepare(1));
        }
    }
    for pair in [[Request(0), NoChild(0)], [NoChild(0), Request(0)]] {
        let list = [&[Next], &pair[..], &[Admit]].concat();
        let turn = compare(1, &list);
        assert_eq!(turn.failure(), Some((0, Failure::Unasked(11))), "{list:?}");
    }
}

/// Real children that end in every way, with a session that has worked before or does so
/// after it.
#[test]
fn each_end_of_a_child_is_its_own_failure() {
    let script = |text: &str| Path::new(SCRIPT).join(text);
    for (dir, expected) in [
        (PathBuf::from("/"), Failure::Unseen),
        (PathBuf::from("/none"), Failure::Unasked(2)),
        (script("exit 107"), Failure::Disconnected),
        (script("exit 103"), Failure::Disconnected),
        (script("exit 13"), Failure::Unasked(13)),
        (script("kill -9 $$"), Failure::Unasked(nix::libc::EINTR)),
    ] {
        for first in [false, true] {
            let start = Start::new(1).unwrap();
            start.tell(|turn| turn.allow(0));
            if first {
                start.works(0);
            }
            start.ask(0, &dir);
            start.works(0);
            assert_eq!(start.run_next(0), Err((0, expected)), "{dir:?}");
        }
    }
    // The program is not there.
    let refused: Shared = Arc::new(|_, _, _| Err(no_thread()));
    SHARED.set(Some(refused));
    let start = Start::new(1).unwrap();
    start.tell(|turn| turn.allow(0));
    start.ask(0, Path::new("/"));
    let code = nix::libc::EAGAIN;
    assert_eq!(start.run_next(0), Err((0, Failure::Unasked(code))));
}

/// The request of the child is here before its number. It waits for that, and a second one
/// and one of another process are no question. A cancelled start frees all of them.
#[test]
fn a_question_waits_for_its_number_and_counts_once() {
    let start = Arc::new(Start::new(1).unwrap());
    let ask = |process| {
        let (start, (send, taken)) = (Arc::clone(&start), mpsc::channel());
        thread::spawn(move || send.send(start.take(0, process)));
        taken
    };
    start.tell(|turn| turn.allow(0));
    let early = ask(5);
    let stranger = ask(6);
    assert!(early.recv_timeout(Duration::from_millis(50)).is_err());
    assert!(stranger.recv_timeout(Duration::from_millis(1)).is_err());
    start.tell(|turn| turn.asked(0, 5));
    assert!(early.recv_timeout(LIMIT).unwrap());
    assert!(!stranger.recv_timeout(LIMIT).unwrap());
    assert!(!ask(5).recv_timeout(LIMIT).unwrap());
    assert_eq!(start.run_next(0), Ok(()));

    let start = Arc::new(Start::new(1).unwrap());
    start.tell(|turn| turn.allow(0));
    let (other, (send, taken)) = (Arc::clone(&start), mpsc::channel());
    thread::spawn(move || send.send(other.take(0, 5)));
    assert!(taken.recv_timeout(Duration::from_millis(50)).is_err());
    start.tell(Turn::cancel);
    assert!(!taken.recv_timeout(LIMIT).unwrap());
    // Also a number that comes too late.
    start.tell(|turn| turn.asked(0, 5));
    assert!(!start.take(0, 5));
}

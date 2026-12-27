// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The start of a mount after its last recovery: all threads of all groups, then all
//! mounts, then one FUSE session after the other, then the first request.
//!
//! Everybody waits at one [`Start`]. The mount is admitted when all groups are ready, and
//! only then may a request or reclamation run. Until then each failure cancels the start:
//! every thread ends, every mount goes, and a request that an application has sent already
//! ends with an error.
//!
//! Four things about each group are kept apart:
//!
//! - **The session works.** The FUSE library does not say so. But it takes requests only in
//!   a thread of its own, and only after that has its buffer. So any callback proves it.
//! - **The path leads to the mount.** A callback does not prove that, because an application
//!   can come another way. The mount compares its [`Place`] with the path, last of all
//!   right before the admission.
//! - **The question.** So that a callback comes at all, the background thread of each group,
//!   which has nothing else to do yet, has a child process ask for the space of the new
//!   mount. The kernel never answers that from a cache. See [`Question`].
//! - **The session has ended.** Nothing makes up for that.
//!
//! The child must be another process. A thread that waits for an answer of its own process
//! cannot be killed once the server has taken its request. If a library ends the process
//! right then, the thread waits for a server that waits for the end of the thread, for ever.

use super::{
    memory::{Shortage, table},
    place::{Held, Place},
};
use nix::{
    errno::Errno,
    sys::{
        statfs::statfs,
        wait::{Id, WaitPidFlag, WaitStatus, waitid},
    },
    unistd::Pid,
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
    thread::{self, Scope, ScopedJoinHandle},
    time::Duration,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    /// The sessions of so many groups may run. No request may.
    Prepare(usize),
    /// Requests and reclamation run. No failure of one group ends another from here on.
    Admitted,
    Cancelled,
}

/// The question of the mount to one group. It goes forward only, and there is one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Question {
    /// Not asked yet, or the process that asks has no known number yet. A request for the
    /// space of the mount can be the one, so it waits.
    #[default]
    Coming,
    /// This process asks. It has not ended, or its number is still taken, so no other process
    /// can have the number.
    Asked(u32),
    /// The session has the question. The number means nothing any more.
    Answered,
    /// It has failed. Nothing that comes later makes up for that.
    Failed(Failure),
    /// The start is over, and the question does not matter.
    Over,
}

/// Why a group ends the start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Failure {
    /// The question had an answer, and not from the session. Something else is at the path,
    /// or nothing because the mount is gone.
    Unseen,
    /// The question came to a mount without a server, this one or another.
    Disconnected,
    /// The question could not be asked, or its process ended in some other way.
    Unasked(i32),
    /// The session has ended.
    Ended,
    /// The path leads to something else, and the mount is still there. Only a look at the
    /// mounts says this, never the question alone.
    Elsewhere,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Group {
    /// The session has had a callback.
    pub works: bool,
    pub question: Question,
    /// The session is over.
    pub ended: bool,
}

impl Group {
    /// The most telling reason first.
    fn failure(&self) -> Option<Failure> {
        match self.question {
            Question::Failed(Failure::Unseen) => Some(Failure::Unseen),
            _ if self.ended => Some(Failure::Ended),
            Question::Failed(failure) => Some(failure),
            _ => None,
        }
    }

    /// If an application came first, its request keeps the loop of the library until the
    /// admission, and the question waits behind it. So it needs no answer.
    fn is_ready(&self) -> bool {
        let asked = matches!(self.question, Question::Asked(_) | Question::Answered);
        self.works && asked && self.failure().is_none()
    }
}

/// The whole state of a start. Each change is one of these functions, and none waits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Turn {
    pub phase: Phase,
    /// Threads that have come here.
    arrived: usize,
    pub groups: Vec<Group>,
}

impl Turn {
    pub fn new(groups: Vec<Group>) -> Self {
        Self {
            phase: Phase::Prepare(0),
            arrived: 0,
            groups,
        }
    }

    fn group(&mut self, at: usize) -> Option<&mut Group> {
        self.groups.get_mut(at)
    }

    /// The group if its session may run and the start is not over.
    fn preparing(&mut self, at: usize) -> Option<&mut Group> {
        match self.phase {
            Phase::Prepare(n) if n > at => self.group(at),
            _ => None,
        }
    }

    /// Let the session at `at` run.
    pub fn allow(&mut self, at: usize) {
        if matches!(self.phase, Phase::Prepare(_)) {
            self.phase = Phase::Prepare(at + 1);
        }
    }

    /// A callback of the session.
    pub fn works(&mut self, at: usize) {
        if let Some(group) = self.group(at) {
            group.works = true;
        }
    }

    pub fn asked(&mut self, at: usize, process: u32) {
        if let Some(group) = self.preparing(at)
            && group.question == Question::Coming
        {
            group.question = Question::Asked(process);
        }
    }

    /// Whether nobody can say yet who asks.
    fn is_coming(&self, at: usize) -> bool {
        let question = self.groups.get(at).map(|group| group.question);
        matches!(self.phase, Phase::Prepare(_)) && question == Some(Question::Coming)
    }

    /// Take the question, if `process` asks it. That happens once at most, and only here.
    pub fn take(&mut self, at: usize, process: u32) -> bool {
        match self.preparing(at) {
            Some(group) if group.question == Question::Asked(process) => {
                group.works = true;
                group.question = Question::Answered;
                true
            }
            _ => false,
        }
    }

    /// The question has ended without the session, for this reason.
    pub fn failed(&mut self, at: usize, failure: Failure) {
        if let Some(group) = self.preparing(at)
            && matches!(group.question, Question::Coming | Question::Asked(_))
        {
            group.question = Question::Failed(failure);
        }
    }

    pub fn ended(&mut self, at: usize) {
        if let Some(group) = self.group(at) {
            group.ended = true;
        }
    }

    /// The first group that ends the start.
    pub fn failure(&self) -> Option<(usize, Failure)> {
        let mut all = self.groups.iter().enumerate();
        all.find_map(|(at, group)| Some((at, group.failure()?)))
    }

    /// Admit requests to every group, if each is ready.
    pub fn admit(&mut self) -> Result<(), (usize, Failure)> {
        if let Some(failure) = self.failure() {
            return Err(failure);
        }
        let ready = self.groups.iter().position(|group| !group.is_ready());
        let all = matches!(self.phase, Phase::Prepare(n) if n >= self.groups.len());
        if !all || ready.is_some() {
            // The mount never asks this early.
            return Err((ready.unwrap_or(0), Failure::Ended));
        }
        self.over(Phase::Admitted);
        Ok(())
    }

    /// No effect after the admission.
    pub fn cancel(&mut self) {
        if self.phase != Phase::Admitted {
            self.over(Phase::Cancelled);
        }
    }

    /// From here on no number of a process means anything.
    fn over(&mut self, phase: Phase) {
        self.phase = phase;
        for group in &mut self.groups {
            if matches!(group.question, Question::Coming | Question::Asked(_)) {
                group.question = Question::Over;
            }
        }
    }
}

pub(super) struct Start {
    turn: Mutex<Turn>,
    changed: Condvar,
    /// The child of each group that has not had its answer, or 0. Its number is still taken,
    /// so no other process can have it. It decides nothing about the start.
    askers: Vec<AtomicU32>,
    #[cfg(test)]
    pub hook: Option<super::starts::Shared>,
}

impl Start {
    /// For so many groups, in the order of the mount.
    pub fn new(groups: usize) -> Result<Self, Shortage> {
        Ok(Self {
            turn: Mutex::new(Turn::new(table(groups, "the start", Group::default)?)),
            changed: Condvar::new(),
            askers: table(groups, "the start", AtomicU32::default)?,
            #[cfg(test)]
            hook: super::starts::shared(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Turn> {
        // Plain values. No panic can leave them half done.
        self.turn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change<T>(&self, f: impl FnOnce(&mut Turn) -> T) -> T {
        let result = f(&mut self.lock());
        self.changed.notify_all();
        result
    }

    fn wait(&self, more: impl Fn(&Turn) -> bool) -> MutexGuard<'_, Turn> {
        let turn = self.changed.wait_while(self.lock(), |turn| more(turn));
        turn.unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait until requests may run. False if the mount never starts.
    pub fn admitted(&self) -> bool {
        self.wait(|turn| matches!(turn.phase, Phase::Prepare(_)))
            .phase
            == Phase::Admitted
    }

    /// Wait until the session of the group at `at` may run. False if it never will.
    pub fn turn(&self, at: usize) -> bool {
        let turn = self.wait(|turn| matches!(turn.phase, Phase::Prepare(n) if n <= at));
        turn.phase != Phase::Cancelled
    }

    /// A callback of the session runs.
    pub fn works(&self, at: usize) {
        self.change(|turn| turn.works(at));
    }

    /// The session is over, for whatever reason. True if that is not part of the start.
    fn ended(&self, at: usize) -> bool {
        self.change(|turn| {
            turn.ended(at);
            turn.phase == Phase::Admitted
        })
    }

    /// Whether this request is the question of the mount and not one of an application.
    /// True once at most.
    pub fn take(&self, at: usize, process: u32) -> bool {
        // It can be here before the number of its process is. That number comes without
        // the help of any session.
        drop(self.wait(|turn| turn.is_coming(at)));
        #[cfg(test)]
        if self.state().groups[at].question == Question::Asked(process) {
            super::starts::answer(self, at);
        }
        let taken = self.change(|turn| turn.take(at, process));
        if taken {
            // One question has one answer.
            self.is_own(at, process);
        }
        taken
    }

    /// Whether this is the request of the child, which can also come after the admission if
    /// an application came first. True once at most. It needs no lock.
    pub fn is_own(&self, at: usize, process: u32) -> bool {
        let asker = &self.askers[at];
        process != 0
            && asker.load(Ordering::Relaxed) == process
            && asker
                .compare_exchange(process, 0, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
    }

    /// Cause a request to the session at `dir`, and wait for its end. It has one: the
    /// answer, or the end of the connection.
    pub fn ask(&self, at: usize, dir: &Path) {
        let mut asked = question(dir);
        asked.stdin(Stdio::null());
        asked.stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(test)]
        let may = super::starts::asks(self, at);
        #[cfg(not(test))]
        let may = Ok(());
        let mut child = match may.and_then(|()| asked.spawn()) {
            Ok(child) => child,
            Err(error) => {
                let code = error.raw_os_error().unwrap_or(nix::libc::EIO);
                return self.change(|turn| turn.failed(at, Failure::Unasked(code)));
            }
        };
        // The admission needs the next change, so whoever has seen it sees this.
        self.askers[at].store(child.id(), Ordering::Relaxed);
        self.change(|turn| turn.asked(at, child.id()));
        // Without giving up its number, which means something until the next change.
        let failure = failure(end_of(child.id()));
        self.askers[at].store(0, Ordering::Relaxed);
        self.change(|turn| turn.failed(at, failure));
        let _ = child.wait();
    }

    /// Let the next session run, and wait until it is ready or any group has failed.
    pub fn run_next(&self, at: usize) -> Result<(), (usize, Failure)> {
        self.change(|turn| turn.allow(at));
        let is_ready = |turn: &Turn| turn.groups.get(at).is_some_and(Group::is_ready);
        let turn = self.wait(|turn| turn.failure().is_none() && !is_ready(turn));
        turn.failure().map_or(Ok(()), Err)
    }

    #[cfg(test)]
    pub fn tell<T>(&self, f: impl FnOnce(&mut Turn) -> T) -> T {
        self.change(f)
    }

    #[cfg(test)]
    pub fn state(&self) -> Turn {
        self.lock().clone()
    }

    pub(super) fn admit(&self) -> Result<(), (usize, Failure)> {
        self.change(Turn::admit)
    }

    fn cancel(&self) {
        self.change(Turn::cancel);
    }
}

/// Wait for the end of a child, and leave its number taken.
fn end_of(process: u32) -> nix::Result<WaitStatus> {
    let child = Pid::from_raw(process as i32);
    loop {
        match waitid(Id::Pid(child), WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT) {
            Err(Errno::EINTR) => {}
            end => return end,
        }
    }
}

/// What the end of the child means if the session has not seen the question.
fn failure(end: nix::Result<WaitStatus>) -> Failure {
    match end {
        Ok(WaitStatus::Exited(_, 0)) => Failure::Unseen,
        Ok(WaitStatus::Exited(_, code)) if is_dead(Errno::from_raw(code)) => Failure::Disconnected,
        Ok(WaitStatus::Exited(_, code)) => Failure::Unasked(code),
        Ok(_) => Failure::Unasked(nix::libc::EINTR),
        Err(error) => Failure::Unasked(error as i32),
    }
}

/// Marks the end of a session, also after a panic.
pub(super) struct Ending<'s>(pub &'s Start, pub usize);

impl Ending<'_> {
    /// Whether the mount had been admitted.
    pub fn now(self) -> bool {
        self.0.ended(self.1)
    }
}

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        self.0.ended(self.1);
    }
}

/// Takes a mount to its admission. Dropped before that, also by a panic, it cancels the
/// start and unmounts, so the scope around it can end.
pub(super) struct Starter<'scope, 'env> {
    scope: &'scope Scope<'scope, 'env>,
    start: &'scope Start,
    started: usize,
    /// The groups that have a mount. Has its full size from the beginning.
    pub mounts: Vec<Arc<Place>>,
}

impl<'scope, 'env> Starter<'scope, 'env> {
    pub fn new(
        scope: &'scope Scope<'scope, 'env>,
        start: &'scope Start,
        mounts: Vec<Arc<Place>>,
    ) -> Self {
        Self {
            scope,
            start,
            started: 0,
            mounts,
        }
    }

    /// A thread that runs `f`, which has to wait for its moment. This returns when the
    /// thread is there, so what the libraries take for a new thread is taken before the
    /// next one, and before the first request.
    pub fn spawn<T: Send + 'scope>(
        &mut self,
        role: &str,
        group: u32,
        f: impl FnOnce() -> T + Send + 'scope,
    ) -> io::Result<ScopedJoinHandle<'scope, T>> {
        let start = self.start;
        let name = format!("{role}-{group}");
        #[cfg(test)]
        let made = super::starts::step(role, group);
        #[cfg(not(test))]
        let made = Ok(());
        let made = made.and_then(|()| {
            let thread = thread::Builder::new().name(name);
            thread.spawn_scoped(self.scope, move || {
                start.change(|turn| turn.arrived += 1);
                f()
            })
        });
        let thread = made.map_err(|e| {
            let text = format!("group {group}: no thread for the mount: {e}");
            io::Error::new(e.kind(), text)
        })?;
        self.started += 1;
        drop(start.wait(|turn| turn.arrived < self.started));
        Ok(thread)
    }

    /// Every session works. From now on each group lives by itself.
    pub fn admit(&mut self) -> Result<(), (usize, Failure)> {
        self.start.admit()?;
        self.mounts.clear();
        Ok(())
    }
}

impl Drop for Starter<'_, '_> {
    fn drop(&mut self) {
        // No effect after the admission.
        self.start.cancel();
        for place in &self.mounts {
            #[cfg(test)]
            let refused = super::starts::step("unmount", place.group).err();
            #[cfg(not(test))]
            let refused = None;
            let released = match refused {
                Some(error) => Err(Held::Refused(place.dir.clone(), error)),
                None => place.release(),
            };
            if let Err(held) = released {
                // Now, because a session that is still there waits for exactly this.
                let group = place.group;
                eprintln!("astrafs: group {group}: the start failed, and its mount {held}");
            }
        }
    }
}

pub(super) fn is_dead(error: Errno) -> bool {
    matches!(error, Errno::ENOTCONN | Errno::ECONNABORTED)
}

/// What the child process of a start does: ask for the space of the file system at `dir`,
/// and end with the number of the error, or 0.
pub fn look_at(dir: &Path) -> u8 {
    statfs(dir).map_or_else(|error| error as i32 as u8, |_| 0)
}

/// The word that makes `astrafs` this child.
pub const LOOK_AT: &str = "look-at-mount";

/// This program again, for one [`look_at`].
#[cfg(not(test))]
fn question(dir: &Path) -> std::process::Command {
    let mut command = std::process::Command::new("/proc/self/exe");
    command.arg(LOOK_AT).arg(dir);
    command
}

#[cfg(test)]
use super::starts::question;

/// The task of the calling thread in `/proc`.
pub(super) fn task() -> Option<PathBuf> {
    let link = fs::read_link("/proc/thread-self").ok()?;
    Some(Path::new("/proc").join(link))
}

/// Wait until the kernel no longer counts a thread that has been joined. A join returns a
/// moment before that. Without `/proc` there is nothing to see. This only makes room for
/// the next thread. Nothing takes it for a sign of anything.
pub(super) fn gone(task: Option<PathBuf>) {
    let Some(task) = task else { return };
    for _ in 0..10_000 {
        if !task.exists() {
            return;
        }
        thread::sleep(Duration::from_micros(100));
    }
}

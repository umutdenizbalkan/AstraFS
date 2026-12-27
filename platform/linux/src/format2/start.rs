// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The start of a mount after its last recovery: all threads of all groups, then all
//! mounts, then one FUSE session after the other, then the first request.
//!
//! Everybody waits at one [`Start`]. The mount is admitted when every group has shown that
//! its session works, and only then may a request or reclamation run. Until then each
//! failure cancels the start: every thread ends, every mount goes, and a request that an
//! application has sent already ends with an error.
//!
//! The FUSE library does not say when a session works. But it takes requests only in a
//! thread of its own, and only after that thread has its buffer. So one callback proves
//! both. The mount does not wait for an application to cause it: the background thread of
//! each group, which has nothing else to do yet, has a child process ask for the space of
//! the new mount. The kernel never answers that from a cache.
//!
//! It must be another process. A thread that waits for an answer of its own process cannot
//! be killed once the server has taken its request. If a library ends the process right
//! then, the thread waits for a server that waits for the end of the thread, for ever.

use super::memory::{Shortage, table};
use nix::{errno::Errno, sys::statfs::statfs};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Condvar, Mutex, MutexGuard, PoisonError},
    thread::{self, Scope, ScopedJoinHandle},
    time::Duration,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The sessions of so many groups may run. No request may.
    Prepare(usize),
    /// Requests and reclamation run. No failure of one group ends another from here on.
    Admitted,
    Cancelled,
}

/// The FUSE session of one group.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Session {
    /// Nothing has been seen of it.
    #[default]
    Waiting,
    /// It has taken a request, so it has its thread and its buffer.
    Works,
    /// The question of the mount had an end, and the session has not seen it. Something
    /// else is at the directory.
    Unseen,
    /// The question could not be asked, for this reason of the system.
    Unasked(i32),
    Ended,
}

#[derive(Default)]
struct Group {
    session: Session,
    /// The process that asks for the space of the mount, once it is known.
    asker: Option<u32>,
}

struct Turn {
    phase: Phase,
    /// Threads that have come here.
    arrived: usize,
    groups: Vec<Group>,
}

pub(super) struct Start {
    turn: Mutex<Turn>,
    changed: Condvar,
    #[cfg(test)]
    pub hook: Option<super::starts::Shared>,
}

impl Start {
    /// For so many groups, in the order of the mount.
    pub fn new(groups: usize) -> Result<Self, Shortage> {
        Ok(Self {
            turn: Mutex::new(Turn {
                phase: Phase::Prepare(0),
                arrived: 0,
                groups: table(groups, "the start", Group::default)?,
            }),
            changed: Condvar::new(),
            #[cfg(test)]
            hook: super::starts::shared(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Turn> {
        // Plain values. No panic can leave them half done.
        self.turn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, f: impl FnOnce(&mut Turn)) {
        f(&mut self.lock());
        self.changed.notify_all();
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

    fn set(&self, at: usize, from: &[Session], to: Session) {
        self.change(|turn| {
            if let Some(group) = turn.groups.get_mut(at)
                && from.contains(&group.session)
            {
                group.session = to;
            }
        });
    }

    /// A callback of the session runs.
    pub fn works(&self, at: usize) {
        self.set(at, &[Session::Waiting, Session::Unseen], Session::Works);
    }

    /// The session is over, for whatever reason. True if that is not part of the start.
    fn ended(&self, at: usize) -> bool {
        self.change(|turn| {
            if let Some(group) = turn.groups.get_mut(at) {
                group.session = Session::Ended;
            }
        });
        self.lock().phase == Phase::Admitted
    }

    /// Whether this process is the one that asks for the mount and not an application.
    pub fn is_asker(&self, at: usize, process: u32) -> bool {
        // Its request can be here before its number is.
        let asker = |turn: &Turn| turn.groups.get(at).and_then(|g| g.asker);
        let more = |turn: &Turn| matches!(turn.phase, Phase::Prepare(_)) && asker(turn).is_none();
        asker(&self.wait(more)) == Some(process)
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
        let end = may.and_then(|()| asked.spawn()).and_then(|mut child| {
            self.change(|turn| {
                if let Some(group) = turn.groups.get_mut(at) {
                    group.asker = Some(child.id());
                }
            });
            child.wait()
        });
        let state = match end.map(|status| status.code()) {
            Ok(Some(0)) => Session::Unseen,
            // Then the session ends as well, and says more.
            Ok(Some(code)) if is_dead(Errno::from_raw(code)) => return,
            Ok(code) => Session::Unasked(code.unwrap_or(nix::libc::EINTR)),
            Err(error) => Session::Unasked(error.raw_os_error().unwrap_or(nix::libc::EIO)),
        };
        self.set(at, &[Session::Waiting], state);
    }

    /// Let the next session run, and wait until it works or never will.
    pub fn run_next(&self, at: usize) -> Session {
        self.change(|turn| turn.phase = Phase::Prepare(at + 1));
        let waits = |turn: &Turn| turn.groups.get(at).map(|g| g.session) == Some(Session::Waiting);
        let turn = self.wait(waits);
        turn.groups
            .get(at)
            .map_or(Session::Ended, |group| group.session)
    }

    fn is_unseen(&self, at: usize) -> bool {
        let turn = self.lock();
        turn.groups.get(at).map(|g| g.session) == Some(Session::Unseen)
    }

    #[cfg(test)]
    pub fn state(&self, at: usize) -> Session {
        self.lock().groups[at].session
    }

    /// Admit requests to every group, if all of them still work. Otherwise the place of one
    /// that does not.
    fn admit(&self) -> Result<(), usize> {
        let mut turn = self.lock();
        let bad = turn.groups.iter().position(|g| g.session != Session::Works);
        if let Some(at) = bad {
            return Err(at);
        }
        turn.phase = Phase::Admitted;
        drop(turn);
        self.changed.notify_all();
        Ok(())
    }

    fn cancel(&self) {
        self.change(|turn| {
            if turn.phase != Phase::Admitted {
                turn.phase = Phase::Cancelled;
            }
        });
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

/// A group that has a mount, until the admission.
pub(super) struct Mounted<'d> {
    pub group: u32,
    pub dir: &'d Path,
    pub unmounter: fuser::SessionUnmounter,
}

/// Takes a mount to its admission. Dropped before that, also by a panic, it cancels the
/// start and unmounts, so the scope around it can end.
pub(super) struct Starter<'scope, 'env> {
    scope: &'scope Scope<'scope, 'env>,
    start: &'scope Start,
    started: usize,
    /// Has its full size from the beginning.
    pub mounts: Vec<Mounted<'env>>,
}

impl<'scope, 'env> Starter<'scope, 'env> {
    pub fn new(
        scope: &'scope Scope<'scope, 'env>,
        start: &'scope Start,
        mounts: Vec<Mounted<'env>>,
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
    pub fn admit(&mut self) -> Result<(), usize> {
        self.start.admit()?;
        self.mounts.clear();
        Ok(())
    }
}

impl Drop for Starter<'_, '_> {
    fn drop(&mut self) {
        // No effect after the admission.
        self.start.cancel();
        for (at, mount) in self.mounts.iter_mut().enumerate() {
            #[cfg(test)]
            let tried = super::starts::step("unmount", mount.group);
            #[cfg(not(test))]
            let tried = Ok(());
            let problem = match tried.and_then(|()| mount.unmounter.unmount()) {
                Err(error) => format!("cannot be unmounted: {error}"),
                // Then the library may have unmounted that and not the group.
                Ok(()) if self.start.is_unseen(at) => "has something else mounted on it".into(),
                Ok(()) => continue,
            };
            // Now, because a session that is still there waits for exactly this.
            let (group, dir) = (mount.group, mount.dir.display());
            eprintln!(
                "astrafs: group {group}: the start failed, and {dir} {problem}. If the command \
                 does not end, unmount it by hand with `fusermount3 -u {dir}`"
            );
        }
    }
}

/// What is at a mountpoint after the end of its session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Left {
    Nothing,
    /// A mount without a server. Only an unmount from outside removes it.
    Dead,
    /// The kernel does not say.
    Unknown,
}

/// Look at the directory. No session of this mount may be there any more, so this never
/// waits for one.
pub(super) fn left_at(dir: &Path) -> Left {
    left(statfs(dir).map(drop))
}

fn is_dead(error: Errno) -> bool {
    matches!(error, Errno::ENOTCONN | Errno::ECONNABORTED)
}

pub(super) fn left(seen: nix::Result<()>) -> Left {
    match seen {
        Ok(()) => Left::Nothing,
        Err(error) if is_dead(error) => Left::Dead,
        Err(_) => Left::Unknown,
    }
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

impl Left {
    /// The sentence for an error message. Nothing if nothing is left.
    pub fn advice(self, group: u32, dir: &Path) -> String {
        let dir = dir.display();
        match self {
            Self::Nothing => String::new(),
            Self::Dead => format!(
                " A dead mount of group {group} is left. Remove it with `fusermount3 -u {dir}`."
            ),
            Self::Unknown => format!(
                " Group {group} may still have a dead mount. Look at {dir}, and remove it with \
                 `fusermount3 -u {dir}`."
            ),
        }
    }
}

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

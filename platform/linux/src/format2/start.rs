// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The start of a mount after its last recovery: all threads of all groups, then all
//! mounts, then the first request.
//!
//! Every thread waits at one [`Gate`] before it does anything. It opens when nothing is
//! left that this crate can refuse. Until then a failure cancels the start: each thread
//! ends, and then the mounts go. So nothing has to be unmounted from outside, and no
//! request and no reclamation has run.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Condvar, Mutex, MutexGuard, PoisonError},
    thread::{self, Scope, ScopedJoinHandle},
    time::Duration,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Closed,
    Open,
    Cancelled,
}

struct Turn {
    phase: Phase,
    /// Threads that have come here.
    arrived: usize,
}

pub(super) struct Gate {
    turn: Mutex<Turn>,
    changed: Condvar,
}

impl Gate {
    pub fn new() -> Self {
        Self {
            turn: Mutex::new(Turn {
                phase: Phase::Closed,
                arrived: 0,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Turn> {
        // Two plain values. No panic can leave them half done.
        self.turn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait(&self, more: impl Fn(&Turn) -> bool) -> Phase {
        let turn = self.changed.wait_while(self.lock(), |turn| more(turn));
        turn.unwrap_or_else(PoisonError::into_inner).phase
    }

    /// The first thing that a thread does. False if the mount never starts.
    fn pass(&self) -> bool {
        self.lock().arrived += 1;
        self.changed.notify_all();
        self.wait(|turn| turn.phase == Phase::Closed) == Phase::Open
    }

    fn leave(&self, phase: Phase) {
        let mut turn = self.lock();
        if turn.phase == Phase::Closed {
            turn.phase = phase;
        }
        drop(turn);
        self.changed.notify_all();
    }
}

/// Creates the threads of a mount. Dropped before [`Starter::open`], also by a panic, it
/// cancels the start, so the scope around it can end.
pub(super) struct Starter<'scope, 'env> {
    scope: &'scope Scope<'scope, 'env>,
    gate: &'scope Gate,
    started: usize,
}

impl<'scope, 'env> Starter<'scope, 'env> {
    pub fn new(scope: &'scope Scope<'scope, 'env>, gate: &'scope Gate) -> Self {
        Self {
            scope,
            gate,
            started: 0,
        }
    }

    /// A thread that runs `f` once the gate is open. It gives `None` after a cancelled
    /// start. This waits until the thread is there, so what the libraries take for a new
    /// thread is taken before the next one, and before the first request.
    pub fn spawn<T: Send + 'scope>(
        &mut self,
        role: &str,
        group: u32,
        f: impl FnOnce() -> T + Send + 'scope,
    ) -> io::Result<ScopedJoinHandle<'scope, Option<T>>> {
        let gate = self.gate;
        let name = format!("{role}-{group}");
        #[cfg(test)]
        let made = super::starts::step(role, group);
        #[cfg(not(test))]
        let made = Ok(());
        let made = made.and_then(|()| {
            let thread = thread::Builder::new().name(name);
            thread.spawn_scoped(self.scope, move || gate.pass().then(f))
        });
        let thread = made.map_err(|e| {
            let text = format!("group {group}: no thread for the mount: {e}");
            io::Error::new(e.kind(), text)
        })?;
        self.started += 1;
        gate.wait(|turn| turn.arrived < self.started);
        Ok(thread)
    }

    /// Everything is there. The mount runs from now on.
    pub fn open(self) {
        self.gate.leave(Phase::Open);
    }
}

impl Drop for Starter<'_, '_> {
    fn drop(&mut self) {
        // No effect on an open gate.
        self.gate.leave(Phase::Cancelled);
    }
}

/// The task of the calling thread in `/proc`.
pub(super) fn task() -> Option<PathBuf> {
    let link = fs::read_link("/proc/thread-self").ok()?;
    Some(Path::new("/proc").join(link))
}

/// Wait until the kernel no longer counts a thread that has been joined. A join returns a
/// moment before that. Without `/proc` there is nothing to see.
pub(super) fn gone(task: Option<PathBuf>) {
    let Some(task) = task else { return };
    for _ in 0..10_000 {
        if !task.exists() {
            return;
        }
        thread::sleep(Duration::from_micros(100));
    }
}

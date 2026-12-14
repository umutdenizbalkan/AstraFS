// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! PERF3 experiment. One file, one owner of the journal, bounded FIFO.
//! No invocation from a filesystem callback or from a normal mount.
mod bench;
pub(crate) use bench::run;
#[cfg(test)]
mod tests;

use astrafs_core::{
    Block, BlockDevice,
    fs::{
        FileError, FileSystem, Handle,
        group_commit::{MAX_GROUP, Overwrite},
    },
    journal::{JournalError, MAX_UPDATES, Phase},
};
use std::{
    collections::VecDeque,
    sync::{
        Condvar, Mutex,
        mpsc::{Receiver, Sender, channel},
    },
    time::{Duration, Instant},
};

const CAPACITY: usize = 8;
const WINDOW: Duration = Duration::from_micros(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cause {
    BeforePublish,
    PublicationUnknown,
    CommittedDrain,
    CallerSync,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Cancelled,
    Expired,
    Closed,
    Group(Cause),
    NotSubmitted(Cause),
}
type Result<T> = std::result::Result<T, Failure>;

struct Write {
    offset: u64,
    bytes: Box<Block>,
    sync: bool,
}

#[derive(Debug, Clone, Copy)]
struct Ack {
    sequence: u64,
    width: usize,
    admitted: Instant,
    sealed: Instant,
    at: Instant,
}

struct Request {
    write: Write,
    id: u64,
    admitted: Instant,
    deadline: Instant,
    ack: Sender<Result<Ack>>,
    drained: Sender<Result<Instant>>,
}

impl Request {
    fn reject(self, reason: Failure) {
        let _ = self.ack.send(Err(reason));
        let _ = self.drained.send(Err(reason));
    }
}

struct Ticket<'q> {
    queue: &'q Queue,
    id: u64,
    ack: Receiver<Result<Ack>>,
    drained: Receiver<Result<Instant>>,
}

impl Ticket<'_> {
    // Cancellation and sealing compete under the same mutex. A lost race
    // must wait for the real result, even if the client has since gone away.
    fn cancel(&self) -> bool {
        let mut state = self.queue.state.lock().unwrap();
        let Some(index) = state
            .pending
            .iter()
            .position(|request| request.id == self.id)
        else {
            return false;
        };
        let removed = state.pending.remove(index).unwrap();
        drop(state);
        removed.reject(Failure::Cancelled);
        self.queue.changed.notify_all();
        true
    }
}

#[derive(Default)]
struct State {
    pending: VecDeque<Request>,
    next_id: u64,
    closed: bool,
    stopped: Option<Cause>,
}

struct Queue {
    state: Mutex<State>,
    changed: Condvar,
    width: usize,
    window: Duration,
}

impl Queue {
    fn new(width: usize, window: Duration) -> Self {
        assert!((1..=MAX_GROUP).contains(&width));
        Self {
            state: Mutex::default(),
            changed: Condvar::new(),
            width,
            window,
        }
    }

    // A blocked producer retains its own block. The queue owns at most
    // CAPACITY waiting blocks plus one active group on the service thread.
    fn submit(&self, write: Write, deadline: Instant) -> Result<Ticket<'_>> {
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(cause) = state.stopped {
                return Err(Failure::NotSubmitted(cause));
            }
            if state.closed {
                return Err(Failure::Closed);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(Failure::Expired);
            }
            if state.pending.len() < CAPACITY {
                let id = state.next_id;
                state.next_id = id.checked_add(1).ok_or(Failure::Closed)?;
                let (ack, rx) = channel();
                let (drained, done) = channel();
                state.pending.push_back(Request {
                    write,
                    id,
                    admitted: now,
                    deadline,
                    ack,
                    drained,
                });
                drop(state);
                self.changed.notify_all();
                return Ok(Ticket {
                    queue: self,
                    id,
                    ack: rx,
                    drained: done,
                });
            }
            state = self.changed.wait_timeout(state, deadline - now).unwrap().0;
        }
    }

    fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.changed.notify_all();
    }

    fn stop(&self, cause: Cause) {
        let waiting = {
            let mut state = self.state.lock().unwrap();
            state.stopped = Some(cause);
            std::mem::take(&mut state.pending)
        };
        self.changed.notify_all();
        for request in waiting {
            request.reject(Failure::NotSubmitted(cause));
        }
    }

    fn take(&self) -> Option<(Instant, Vec<Request>)> {
        let mut state = self.state.lock().unwrap();
        loop {
            let now = Instant::now();
            if let Some(i) = state.pending.iter().position(|r| r.deadline <= now) {
                state.pending.remove(i).unwrap().reject(Failure::Expired);
                self.changed.notify_all();
                continue;
            }
            let Some(head) = state.pending.front() else {
                if state.closed || state.stopped.is_some() {
                    return None;
                }
                state = self.changed.wait(state).unwrap();
                continue;
            };
            // Never pass a sync or combine two versions of the same block.
            // Repeated wakeups cannot restart the oldest request's window.
            let mut count = 1;
            if !head.write.sync {
                for next in state.pending.iter().take(self.width).skip(1) {
                    if next.write.sync
                        || state
                            .pending
                            .iter()
                            .take(count)
                            .any(|r| r.write.offset == next.write.offset)
                    {
                        break;
                    }
                    count += 1;
                }
            }
            let until = head.admitted + self.window;
            if !state.closed
                && !head.write.sync
                && count < self.width
                && count == state.pending.len()
                && now < until
                && state.pending.iter().all(|r| r.deadline > until)
            {
                state = self.changed.wait_timeout(state, until - now).unwrap().0;
                continue;
            }
            // This is the cancellation cutoff. No lock is held through I/O.
            let group = state.pending.drain(..count).collect();
            drop(state);
            self.changed.notify_all();
            return Some((now, group));
        }
    }

    fn serve<D: BlockDevice>(
        &self,
        fs: &mut FileSystem<'_, '_, D, MAX_UPDATES>,
        handle: Handle<'_>,
    ) -> std::result::Result<(), Cause> {
        while let Some((sealed, group)) = self.take() {
            let result = publish(fs, handle, &group, sealed);
            if let Err(cause) = result {
                self.stop(cause);
                // Acknowledged non-sync writes keep their durable result.
                // Only the separate drain notification can now report failure.
                let early = cause == Cause::CommittedDrain && !group[0].write.sync;
                for r in group {
                    if early {
                        let _ = r.drained.send(Err(Failure::Group(cause)));
                    } else {
                        r.reject(Failure::Group(cause));
                    }
                }
                return Err(cause);
            }
            let done = Instant::now();
            for r in group {
                let _ = r.drained.send(Ok(done));
            }
        }
        Ok(())
    }
}

fn publish<D: BlockDevice>(
    fs: &mut FileSystem<'_, '_, D, MAX_UPDATES>,
    handle: Handle<'_>,
    group: &[Request],
    sealed: Instant,
) -> std::result::Result<(), Cause> {
    let batch: Vec<_> = group
        .iter()
        .map(|r| Overwrite {
            handle,
            offset: r.write.offset,
            data: &r.write.bytes,
        })
        .collect();
    let pending = fs.publish_overwrites(&batch).map_err(|e| match e {
        FileError::Journal(JournalError::Io {
            phase: Phase::Publish,
            ..
        }) => Cause::PublicationUnknown,
        _ => Cause::BeforePublish,
    })?;
    let sequence = pending.sequence();
    let acknowledge = || {
        let at = Instant::now();
        for r in group {
            let _ = r.ack.send(Ok(Ack {
                sequence,
                width: group.len(),
                admitted: r.admitted,
                sealed,
                at,
            }));
        }
    };
    let sync = group[0].write.sync;
    if !sync {
        acknowledge();
    }
    pending.finish().map_err(|_| Cause::CommittedDrain)?;
    if sync {
        fs.fsync(handle).map_err(|_| Cause::CallerSync)?;
        acknowledge();
    }
    Ok(())
}

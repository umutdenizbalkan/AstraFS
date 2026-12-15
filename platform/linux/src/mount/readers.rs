// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One dispatcher admits requests in order. Reads may complete out of order.
//! Only the dispatcher takes the exclusive side of the session lock.

use super::{Adapter, Result};
#[cfg(feature = "perf-counters")]
use crate::perf;
use astrafs_core::{BLOCK_SIZE, Block};
use nix::libc;
use std::{
    io,
    sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard, mpsc},
    thread,
};

pub(super) const WORKERS: usize = 4;

#[derive(Clone, Copy)]
pub(super) struct Read {
    pub ino: u64,
    pub fh: u64,
    pub offset: i64,
    pub size: u32,
}

pub(super) struct Buffers {
    pub scratch: Block,
    pub data: Vec<u8>,
}

impl Default for Buffers {
    fn default() -> Self {
        Self {
            scratch: [0; BLOCK_SIZE],
            data: Vec::new(),
        }
    }
}

type Complete = Box<dyn FnOnce(Result<&[u8]>) + Send>;

struct Job {
    #[cfg(feature = "perf-counters")]
    queued: perf::Timer,
    request: Read,
    admitted: mpsc::Sender<()>,
    complete: Complete,
}

pub(super) struct Dispatcher<'g, T> {
    session: &'g RwLock<T>,
    send: mpsc::SyncSender<Job>,
}

impl<T> Dispatcher<'_, T> {
    pub(super) fn shared(&self) -> Result<RwLockReadGuard<'_, T>> {
        #[cfg(feature = "perf-counters")]
        let _elapsed = perf::timer(&perf::LOCK_NS);
        self.session.read().map_err(|_| libc::EIO)
    }

    pub(super) fn exclusive(&mut self) -> Result<RwLockWriteGuard<'_, T>> {
        #[cfg(feature = "perf-counters")]
        let _elapsed = perf::timer(&perf::LOCK_NS);
        self.session.write().map_err(|_| libc::EIO)
    }

    pub(super) fn submit(
        &mut self,
        request: Read,
        complete: impl FnOnce(Result<&[u8]>) + Send + 'static,
    ) {
        // A zero-capacity handoff bounds memory. Never wait for a worker
        // while holding a session guard. Each admission has its own ack.
        let (admitted, wait) = mpsc::channel();
        let job = Job {
            #[cfg(feature = "perf-counters")]
            queued: perf::timer(&perf::WORKER_NS),
            request,
            admitted,
            complete: Box::new(complete),
        };
        if let Err(e) = self.send.send(job) {
            (e.0.complete)(Err(libc::EIO));
            return;
        }
        // The worker owns the reply now. A later writer cannot get ahead
        // of this read, even if the worker was descheduled after receive.
        let _ = wait.recv();
    }
}

pub(super) fn run<'s, 'd, 'a>(
    adapter: Adapter<'s, 'd, 'a>,
    serve: impl FnOnce(Dispatcher<'_, Adapter<'s, 'd, 'a>>) -> io::Result<()>,
) -> io::Result<()> {
    let session = RwLock::new(adapter);
    thread::scope(|scope| {
        let (send, receive) = mpsc::sync_channel::<Job>(0);
        let receive = Arc::new(Mutex::new(receive));
        for i in 0..WORKERS {
            let queue = receive.clone();
            let session = &session;
            thread::Builder::new()
                .name(format!("astrafs-read-{i}"))
                .spawn_scoped(scope, move || {
                    let mut buffers = Buffers::default();
                    loop {
                        // Serialize only the receive. Release the queue mutex
                        // before requesting a guard or touching the device.
                        let next = match queue.lock() {
                            Ok(rx) => rx.recv(),
                            Err(_) => return,
                        };
                        let Ok(job) = next else { return };
                        #[cfg(feature = "perf-counters")]
                        {
                            drop(job.queued);
                            perf::add(&perf::READ_JOBS, 1);
                        }
                        #[cfg(feature = "perf-counters")]
                        let elapsed = perf::timer(&perf::LOCK_NS);
                        let guard = session.read();
                        #[cfg(feature = "perf-counters")]
                        drop(elapsed);
                        let _ = job.admitted.send(());
                        let result = match &guard {
                            Ok(adapter) => adapter.read_file(job.request, &mut buffers),
                            Err(_) => Err(libc::EIO),
                        };
                        // Keep the guard and buffers through the single reply
                        // attempt, even when the client has gone away.
                        (job.complete)(result);
                    }
                })?;
        }
        drop(receive);
        // Dropping the sole sender ends idle receives. Scoped joins drain
        // every admitted read before mount can sync or release the image.
        serve(Dispatcher {
            session: &session,
            send,
        })
    })
}

#[cfg(test)]
mod tests;

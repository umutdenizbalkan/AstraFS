// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Opt-in process-wide counters for one benchmark run at a time. Sampling
//! assumes quiescent boundaries. Only the sampler waits on the probe count.
use astrafs_core::{
    Block,
    fs::{FileError, FileSystem, Handle},
    journal::{JournalLayout, MAX_UPDATES, Phase},
};
use std::{io, sync::Mutex};
use std::{
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};

macro_rules! counters {
    ($($field:ident: $counter:ident),+ $(,)?) => {
        $(pub(crate) static $counter: AtomicU64 = AtomicU64::new(0);)+

        /// Traffic counts are in blocks, times are summed elapsed nanoseconds.
        #[derive(Debug, Default, PartialEq, Eq)]
        pub struct Counters {
            $(pub $field: u64,)+
            pub barriers:Vec<(Phase,u64)>,
        }

        /// Reset all counters and return their previous values. Use only
        /// between phases and never across unrelated mounts or writers.
        pub fn take() -> Counters {
            let barriers=std::mem::replace(&mut *samples(),Vec::with_capacity(LIMIT));
            Counters { $($field: $counter.swap(0, Relaxed),)+ barriers }
        }
    };
}

counters! {
    reads: READS, payload: PAYLOAD, commit: COMMIT, checkpoint: CHECKPOINT,
    catalog: CATALOG, data: DATA, other: OTHER, flushes: FLUSHES,
    io_ns: IO_NS, flush_ns: FLUSH_NS, lock_ns: LOCK_NS, handoff_ns: HANDOFF_NS,
    commands: COMMANDS, copied_bytes: COPIED_BYTES, write_sync_ns: WRITE_SYNC_NS, copy_ns: COPY_NS,
    core_read_ns: CORE_READ_NS, mappings: MAPPINGS, map_ns: MAP_NS,
    group_ns: GROUP_NS, pread_ns: PREAD_NS, preads: PREADS,
    worker_ns: WORKER_NS, read_jobs: READ_JOBS,
    dispatch_ns: DISPATCH_NS,reply_ns: REPLY_NS, replies: REPLIES,
}

// The client can wake before reply.data() returns to the worker.
// Only the benchmark sampler waits. Neither a worker nor an interrupt
// looks at this counter to decide who owns the reply.
static ACTIVE: AtomicU64 = AtomicU64::new(0);
pub(crate) struct ReadProbe;

pub(crate) fn begin_read() -> ReadProbe {
    ACTIVE.fetch_add(1, Relaxed);
    ReadProbe
}

impl Drop for ReadProbe {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, std::sync::atomic::Ordering::Release);
    }
}

/// Wait for already submitted reply attempts after all clients have joined.
/// This does not prevent new work and cannot drain kernel readahead.
pub fn await_replies() {
    let start = Instant::now();
    while ACTIVE.load(std::sync::atomic::Ordering::Acquire) != 0 {
        assert!(start.elapsed().as_secs() < 5, "benchmark failed to quiesce");
        std::thread::yield_now();
    }
}

// PERF4 validates the phase order for up to 1,024 requests. Each
// singleton can require four journal barriers and one caller sync.
const LIMIT: usize = if cfg!(feature = "commit-experiments") {
    5 * 1024
} else {
    1024
};
static SAMPLES: Mutex<Vec<(Phase, u64)>> = Mutex::new(Vec::new());
fn samples() -> std::sync::MutexGuard<'static, Vec<(Phase, u64)>> {
    SAMPLES.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn barrier<T>(phase: Phase, flush: impl FnOnce() -> T) -> T {
    let begin = Instant::now();
    let result = flush();
    let ns = begin.elapsed().as_nanos() as u64;
    add(&FLUSHES, 1);
    add(&FLUSH_NS, ns);
    let mut trace = samples();
    if trace.len() < LIMIT {
        trace.push((phase, ns));
    }
    result
}

/// Measure the same shared read for the API control and FUSE workers.
pub fn read(
    fs: &FileSystem<'_, '_, crate::Image, MAX_UPDATES>,
    handle: Handle<'_>,
    offset: u64,
    out: &mut [u8],
    scratch: &mut Block,
) -> Result<usize, FileError<io::Error>> {
    let _core = timer(&CORE_READ_NS);
    fs.read_at_shared_observed(handle, offset, out, scratch, || {
        add(&MAPPINGS, 1);
        timer(&MAP_NS)
    })
}

static ROOT: AtomicU64 = AtomicU64::new(0);
static FIRST_DATA: AtomicU64 = AtomicU64::new(0);

/// Configure a single legacy-layout volume before measurement. No
/// classification is attempted for shared storage-group devices.
pub fn configure(layout: JournalLayout) {
    assert!(layout.group().is_none());
    assert_eq!((layout.checkpoint(), layout.commit_block()), (2, 3));
    ROOT.store(layout.metadata_range().start, Relaxed);
    FIRST_DATA.store(layout.data_range().start, Relaxed);
}

pub(crate) fn written(block: u64) {
    let root = ROOT.load(Relaxed);
    let counter = match block {
        _ if root == 0 => &OTHER,
        2 => &CHECKPOINT,
        3 => &COMMIT,
        0 | 1 => &OTHER,
        n if n < root => &PAYLOAD,
        n if n < FIRST_DATA.load(Relaxed) => &CATALOG,
        _ => &DATA,
    };
    add(counter, 1);
}

pub(crate) fn add(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Relaxed);
}

pub(crate) struct Timer(&'static AtomicU64, Instant);

pub(crate) fn timer(counter: &'static AtomicU64) -> Timer {
    Timer(counter, Instant::now())
}

impl Drop for Timer {
    fn drop(&mut self) {
        add(self.0, self.1.elapsed().as_nanos() as u64);
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Opt-in process-wide counters for one PERF1 run at a time. Sampling
//! assumes quiescent boundaries. These never participate in synchronization.
use astrafs_core::journal::JournalLayout;
use std::{
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};

macro_rules! counters {
    ($($field:ident: $counter:ident),+ $(,)?) => {
        $(pub(crate) static $counter: AtomicU64 = AtomicU64::new(0);)+

        /// Traffic counts are in blocks, times are summed elapsed nanoseconds.
        #[derive(Debug, Default, PartialEq, Eq)]
        pub struct Counters { $(pub $field: u64,)+ }

        /// Reset all counters and return their previous values. Use only
        /// between phases and never across unrelated mounts or writers.
        pub fn take() -> Counters {
            Counters { $($field: $counter.swap(0, Relaxed),)+ }
        }
    };
}

counters! {
    reads: READS, payload: PAYLOAD, commit: COMMIT, checkpoint: CHECKPOINT,
    catalog: CATALOG, data: DATA, other: OTHER, flushes: FLUSHES,
    io_ns: IO_NS, flush_ns: FLUSH_NS, lock_ns: LOCK_NS, handoff_ns: HANDOFF_NS,
    commands: COMMANDS, copied_bytes: COPIED_BYTES, write_sync_ns: WRITE_SYNC_NS, copy_ns: COPY_NS,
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

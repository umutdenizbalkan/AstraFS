// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The only place that touches process-wide counters. In the plain build
//! every sample is unavailable, never zero.
use astrafs_core::{
    Block,
    fs::{FileError, FileSystem, Handle},
    journal::MAX_UPDATES,
};
use astrafs_linux::Image;
use std::io;

pub type Fs<'d, 'a> = FileSystem<'d, 'a, Image, MAX_UPDATES>;

/// Totals over one timed pass, across all clients, roots and workers.
/// Times are summed nanoseconds from concurrent threads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Probe {
    pub jobs: u64,
    pub replies: u64,
    pub commands: u64,
    pub blocks: u64,
    pub mappings: u64,
    pub preads: u64,
    pub dispatch_ns: u64,
    pub worker_ns: u64,
    pub lock_ns: u64,
    pub map_ns: u64,
    pub group_ns: u64,
    pub core_ns: u64,
    pub backing_ns: u64,
    pub pread_ns: u64,
    pub reply_ns: u64,
    pub writes: u64,
    pub flushes: u64,
    pub copied: u64,
}

pub const FIELDS: [&str; 18] = [
    "jobs",
    "replies",
    "commands",
    "blocks",
    "mappings",
    "preads",
    "dispatch_ns",
    "worker_ns",
    "lock_ns",
    "map_ns",
    "group_ns",
    "core_ns",
    "backing_ns",
    "pread_ns",
    "reply_ns",
    "writes",
    "flushes",
    "copied_bytes",
];

impl Probe {
    pub fn values(&self) -> [u64; 18] {
        [
            self.jobs,
            self.replies,
            self.commands,
            self.blocks,
            self.mappings,
            self.preads,
            self.dispatch_ns,
            self.worker_ns,
            self.lock_ns,
            self.map_ns,
            self.group_ns,
            self.core_ns,
            self.backing_ns,
            self.pread_ns,
            self.reply_ns,
            self.writes,
            self.flushes,
            self.copied,
        ]
    }

    pub fn from_values(v: [u64; 18]) -> Self {
        let [
            jobs,
            replies,
            commands,
            blocks,
            mappings,
            preads,
            dispatch_ns,
            worker_ns,
            lock_ns,
            map_ns,
            group_ns,
            core_ns,
            backing_ns,
            pread_ns,
            reply_ns,
            writes,
            flushes,
            copied,
        ] = v;
        Self {
            jobs,
            replies,
            commands,
            blocks,
            mappings,
            preads,
            dispatch_ns,
            worker_ns,
            lock_ns,
            map_ns,
            group_ns,
            core_ns,
            backing_ns,
            pread_ns,
            reply_ns,
            writes,
            flushes,
            copied,
        }
    }

    /// Reconcile one pass of aligned 4 KiB reads against the requests.
    /// Mounted passes can be served by the kernel cache. Nothing may write.
    pub fn validate(&self, fuse: bool, first: bool, reads: u64) -> Result<(), String> {
        let fail = |why: &str| Err(format!("{why}: {self:?}"));
        if self.writes != 0 || self.flushes != 0 || self.copied != 0 {
            return fail("read phase wrote, flushed or copied");
        }
        if self.replies != self.jobs {
            return fail("worker reply attempts differ from jobs");
        }
        if self.blocks != self.mappings || self.preads < self.blocks {
            return fail("block reads differ from lookups or backing calls");
        }
        if fuse {
            if self.blocks != self.jobs || self.jobs > reads || self.commands < self.jobs {
                return fail("mounted jobs do not match block reads");
            }
            if first && self.jobs != reads {
                return fail("first mounted pass missed the daemon");
            }
        } else if self.jobs + self.replies + self.commands != 0 || self.blocks != reads {
            return fail("direct reads do not match requests");
        }
        // Nested timers: core covers lookup and backing, which covers pread.
        if self.core_ns < self.map_ns
            || self.core_ns < self.backing_ns
            || self.backing_ns < self.pread_ns
            || (self.blocks == 0 && self.core_ns + self.dispatch_ns + self.worker_ns != 0)
        {
            return fail("nested timers are inconsistent");
        }
        Ok(())
    }
}

/// Discard counts from setup at a quiescent boundary.
pub fn reset() {
    #[cfg(feature = "perf-counters")]
    astrafs_linux::perf::take();
}

/// Collect after all clients joined. Waits for reply attempts already
/// started by workers, then resets. Never per group.
pub fn sample() -> Option<Probe> {
    #[cfg(feature = "perf-counters")]
    {
        use astrafs_linux::perf;
        perf::await_replies();
        let c = perf::take();
        Some(Probe {
            jobs: c.read_jobs,
            replies: c.replies,
            commands: c.commands,
            blocks: c.reads,
            mappings: c.mappings,
            preads: c.preads,
            dispatch_ns: c.dispatch_ns,
            worker_ns: c.worker_ns,
            lock_ns: c.lock_ns,
            map_ns: c.map_ns,
            group_ns: c.group_ns,
            core_ns: c.core_read_ns,
            backing_ns: c.io_ns,
            pread_ns: c.pread_ns,
            reply_ns: c.reply_ns,
            writes: c.payload + c.commit + c.checkpoint + c.catalog + c.data + c.other,
            flushes: c.flushes,
            copied: c.copied_bytes,
        })
    }
    #[cfg(not(feature = "perf-counters"))]
    None
}

/// The direct API uses the same shared entry point as a mounted worker.
pub fn read(
    fs: &Fs<'_, '_>,
    handle: Handle<'_>,
    offset: u64,
    out: &mut [u8],
    scratch: &mut Block,
) -> Result<usize, FileError<io::Error>> {
    #[cfg(feature = "perf-counters")]
    return astrafs_linux::perf::read(fs, handle, offset, out, scratch);
    #[cfg(not(feature = "perf-counters"))]
    fs.read_at_shared(handle, offset, out, scratch)
}

/// Tests that perform I/O share the process-wide counters. Hold this.
#[cfg(test)]
pub static EXCLUSIVE: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    fn direct(n: u64) -> Probe {
        Probe {
            blocks: n,
            mappings: n,
            preads: n,
            core_ns: 30,
            backing_ns: 20,
            pread_ns: 10,
            map_ns: 5,
            ..Default::default()
        }
    }

    #[test]
    fn accounting_rejects_missing_replies_writes_and_unmatched_reads() {
        assert_eq!(Probe::from_values(direct(4).values()), direct(4));
        direct(4).validate(false, true, 4).unwrap();
        let mounted = Probe {
            jobs: 4,
            replies: 4,
            commands: 5,
            dispatch_ns: 1,
            worker_ns: 1,
            ..direct(4)
        };
        mounted.validate(true, true, 4).unwrap();
        // A cached repeat sends fewer jobs and no backing reads.
        Probe::default().validate(true, false, 4).unwrap();
        let bad = [
            (
                Probe {
                    replies: 3,
                    ..mounted
                },
                true,
                true,
            ),
            (
                Probe {
                    jobs: 3,
                    replies: 3,
                    ..mounted
                },
                true,
                true,
            ),
            (
                Probe {
                    jobs: 5,
                    replies: 5,
                    ..mounted
                },
                true,
                false,
            ),
            (
                Probe {
                    flushes: 1,
                    ..mounted
                },
                true,
                false,
            ),
            (
                Probe {
                    writes: 1,
                    ..direct(4)
                },
                false,
                true,
            ),
            (
                Probe {
                    copied: 1,
                    ..direct(4)
                },
                false,
                true,
            ),
            (
                Probe {
                    mappings: 3,
                    ..direct(4)
                },
                false,
                true,
            ),
            (
                Probe {
                    preads: 3,
                    ..direct(4)
                },
                false,
                true,
            ),
            (
                Probe {
                    jobs: 1,
                    ..direct(4)
                },
                false,
                true,
            ),
            (direct(3), false, true),
            (
                Probe {
                    pread_ns: 21,
                    ..direct(4)
                },
                false,
                true,
            ),
            (
                Probe {
                    map_ns: 31,
                    ..direct(4)
                },
                false,
                true,
            ),
            (
                Probe {
                    worker_ns: 1,
                    ..Probe::default()
                },
                true,
                false,
            ),
        ];
        for (probe, fuse, first) in bad {
            assert!(probe.validate(fuse, first, 4).is_err(), "{probe:?}");
        }
    }
}

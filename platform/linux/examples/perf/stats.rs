// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use astrafs_linux::perf::{self, Counters};
use rustix::time::{ClockId, clock_gettime};
use std::time::Instant;

fn cpu() -> u64 {
    // Includes all client threads and the in-process FUSE daemon.
    let t = clock_gettime(ClockId::ProcessCPUTime);
    (t.tv_sec as u64) * 1_000_000_000 + t.tv_nsec as u64
}

pub struct Start {
    cpu: u64,
    wall: Instant,
}

pub struct Row {
    pub workload: &'static str,
    pub clients: usize,
    pub size: usize,
    pub n: usize,
    pub elapsed: u64,
    pub cpu: u64,
    pub latency: [u64; 3],
    pub sync: [u64; 3],
    pub counts: Counters,
}

pub fn ns(start: Instant) -> u64 {
    start.elapsed().as_nanos() as u64
}

// Nearest rank on the raw operation durations. At fewer than 1,000
// observations p99.9 is the maximum. Always print n alongside it.
fn quantiles(times: &mut [u64]) -> [u64; 3] {
    if times.is_empty() {
        return [0; 3];
    }
    times.sort_unstable();
    [500, 990, 999].map(|p| times[(times.len() * p).div_ceil(1000) - 1])
}

impl Start {
    pub fn now() -> Self {
        perf::take();
        Self {
            cpu: cpu(),
            wall: Instant::now(),
        }
    }

    pub fn stop(self) -> End {
        let elapsed = ns(self.wall);
        End {
            elapsed,
            cpu: cpu() - self.cpu,
            counts: perf::take(),
        }
    }
}

pub struct End {
    elapsed: u64,
    cpu: u64,
    counts: Counters,
}

impl End {
    pub fn row(
        self,
        workload: &'static str,
        clients: usize,
        size: usize,
        times: &mut [u64],
        sync: &mut [u64],
    ) -> Row {
        assert!(self.elapsed > 0 && !times.is_empty());
        assert!(sync.is_empty() || sync.len() == times.len());
        Row {
            workload,
            clients,
            size,
            n: times.len(),
            elapsed: self.elapsed,
            cpu: self.cpu,
            latency: quantiles(times),
            sync: quantiles(sync),
            counts: self.counts,
        }
    }
}

pub const HEADER: &str = "path,trial,workload,clients,bytes,n,elapsed_ns,cpu_ns,ops_s,mib_s,cpu_us_op,p50_ns,p99_ns,p999_ns,sync_p50_ns,sync_p99_ns,sync_p999_ns,read_blocks,payload_blocks,commit_blocks,checkpoint_blocks,catalog_home_blocks,data_home_blocks,other_blocks,flushes,io_ns,flush_ns,lock_ns,handoff_ns,commands,copied_bytes,write_sync_ns,copy_ns";

impl Row {
    pub fn csv(&self, path: &str, trial: u32) -> String {
        let n = self.n as f64;
        let rate = n * 1e9 / self.elapsed as f64;
        let mib = rate * self.size as f64 / 1048576.0;
        let mut fields = vec![
            path.to_owned(),
            trial.to_string(),
            self.workload.to_string(),
            self.clients.to_string(),
            self.size.to_string(),
            self.n.to_string(),
            self.elapsed.to_string(),
            self.cpu.to_string(),
            format!("{rate:.3}"),
            format!("{mib:.3}"),
            format!("{:.3}", self.cpu as f64 / n / 1000.0),
        ];
        let c = &self.counts;
        fields.extend(
            self.latency
                .into_iter()
                .chain(self.sync)
                .chain([
                    c.reads,
                    c.payload,
                    c.commit,
                    c.checkpoint,
                    c.catalog,
                    c.data,
                    c.other,
                    c.flushes,
                    c.io_ns,
                    c.flush_ns,
                    c.lock_ns,
                    c.handoff_ns,
                    c.commands,
                    c.copied_bytes,
                    c.write_sync_ns,
                    c.copy_ns,
                ])
                .map(|x| x.to_string()),
        );
        fields.join(",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ranks_and_rates_keep_sample_denominators() {
        assert_eq!(quantiles(&mut []), [0; 3]);
        assert_eq!(quantiles(&mut [10, 4, 1, 7]), [4, 10, 10]);
        let mut times: Vec<_> = (1..=1000).rev().collect();
        assert_eq!(quantiles(&mut times), [500, 990, 999]);
        let r = End {
            elapsed: 1_000_000_000,
            cpu: 500_000_000,
            counts: Default::default(),
        }
        .row("read", 4, 4096, &mut [1; 256], &mut []);
        let s = r.csv("api", 1);
        assert_eq!(s.split(',').count(), HEADER.split(',').count());
        assert_eq!(
            &s.split(',').collect::<Vec<_>>()[8..11],
            ["256.000", "1.000", "1953.125"]
        );
    }
}

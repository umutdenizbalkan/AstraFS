// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

mod ready;
use super::{Ack, Failure, Phase, Policy, Queue, Ticket, WINDOW, Write};
use crate::{
    stats::{cpu, quantiles},
    targets::{Api, Target, check_with, error, pattern, prepare, session},
    workload::shuffle,
};
use astrafs_core::BLOCK_SIZE as B;
use astrafs_linux::perf;
pub(crate) use ready::{run_fair, run_ready};
use std::{
    io,
    path::Path,
    sync::{Barrier, OnceLock},
    thread,
    time::{Duration, Instant},
};

const REQUESTS: usize = 128;
const CLIENTS: usize = 4;
const DEADLINE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
enum Load {
    Idle,
    LegacyMixed,
    Spaced,
    Burst,
    Pressure,
    Mixed,
}

impl Load {
    fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Spaced => "spaced",
            Self::Burst => "burst",
            Self::Pressure => "pressure",
            Self::Mixed | Self::LegacyMixed => "mixed",
        }
    }
    fn clients(self) -> usize {
        if matches!(self, Self::Idle) {
            1
        } else {
            CLIENTS
        }
    }
    fn due(self, i: usize) -> Duration {
        let us = match self {
            Self::Idle => 0,
            Self::Spaced => i * 1200,
            Self::Burst => (i / CLIENTS) * CLIENTS * 1200,
            Self::Pressure | Self::Mixed | Self::LegacyMixed => i * 25,
        };
        Duration::from_micros(us as u64)
    }
    fn sync(self, i: usize) -> bool {
        // Preserve PERF3's exact schedule. In PERF4 rotate the sync role
        // across producers so each sees the same number of boundaries.
        match self {
            Self::LegacyMixed => i % 8 == 7,
            Self::Mixed => i % 8 == 4 + (i / 8) % CLIENTS,
            _ => false,
        }
    }
}

struct Sample {
    id: u64,
    arrival: u64,
    bypass: usize,
    lane: usize,
    ack: Ack,
    done: Instant,
    sync: bool,
    waited: bool,
    other_admissions: u64,
    // Scheduling slip, admission, queue, offer-to-ack, offer-to-drain.
    ns: [u64; 5],
}

fn complete(
    ticket: Ticket<'_>,
    lane: usize,
    due: Instant,
    offered: Instant,
    sync: bool,
) -> io::Result<Sample> {
    let ack = ticket.ack.recv().map_err(error)?.map_err(error)?;
    let done = ticket.drained.recv().map_err(error)?.map_err(error)?;
    let ns = [
        offered - due,
        ack.admitted - offered,
        ack.sealed - ack.admitted,
        ack.at - offered,
        done - offered,
    ]
    .map(|v| v.as_nanos() as u64);
    Ok(Sample {
        id: ticket.id,
        arrival: ticket.arrival,
        bypass: 0,
        lane,
        ack,
        done,
        waited: ticket.waited,
        other_admissions: ticket.other_admissions,
        sync,
        ns,
    })
}

struct Trial {
    samples: Vec<Sample>,
    elapsed: u64,
    cpu: u64,
    sizes: [u64; 4],
    counts: perf::Counters,
}

fn drive(
    t: &mut Api<'_, '_>,
    plan: &[usize],
    source: &[u8],
    policy: Policy,
    load: Load,
) -> io::Result<(Vec<Sample>, u64, u64)> {
    let q = Queue::new(policy);
    let requests = plan.len();
    // Exercise both completion channels before each trial, outside timing.
    let warmup = q
        .begin(
            Write {
                offset: 0,
                bytes: Box::new([0; B]),
                sync: false,
            },
            Instant::now() + DEADLINE,
        )
        .map_err(error)?;
    assert!(warmup.cancellation()());
    let cancel = warmup.wait().map_err(error)?;
    assert!(matches!(cancel.ack.recv(), Ok(Err(Failure::Cancelled))));
    assert!(matches!(cancel.drained.recv(), Ok(Err(Failure::Cancelled))));
    let origin = OnceLock::<Instant>::new();
    let clients = load.clients();
    let ready = Barrier::new(clients + 1);
    let go = Barrier::new(clients + 1);
    let blocks = source.as_chunks::<B>().0;
    thread::scope(|scope| {
        let server = scope.spawn(|| q.serve(&mut t.fs, t.handle));
        let mut producers = Vec::new();
        for lane in 0..clients {
            let (q, ready, go, origin) = (&q, &ready, &go, &origin);
            producers.push(scope.spawn(move || -> io::Result<Vec<Sample>> {
                let mut tickets = Vec::with_capacity(requests / clients);
                let mut samples = Vec::with_capacity(requests / clients);
                ready.wait();
                go.wait();
                let start = *origin.get().unwrap();
                for i in (lane..requests).step_by(clients) {
                    let due = start + load.due(i);
                    let at = plan[i];
                    let sync = load.sync(i);
                    let write = Write {
                        offset: at as u64,
                        bytes: Box::new(blocks[at / B]),
                        sync,
                    };
                    let delay = due.saturating_duration_since(Instant::now());
                    if !delay.is_zero() {
                        thread::sleep(delay);
                    }
                    let offered = Instant::now();
                    let ticket = q.submit(write, offered + DEADLINE).map_err(error)?;
                    if matches!(load, Load::Idle) {
                        // One producer. No scheduled arrival or peer until drain.
                        samples.push(complete(ticket, lane, offered, offered, sync)?);
                    } else {
                        tickets.push((due, offered, sync, ticket));
                    }
                }
                for (due, offered, sync, ticket) in tickets {
                    samples.push(complete(ticket, lane, due, offered, sync)?);
                }
                Ok(samples)
            }));
        }
        ready.wait();
        let cpu_start = cpu();
        let start = Instant::now();
        origin.set(start).unwrap();
        go.wait();
        // Clients must be able to wait for the last partial group without
        // a close, including a lone ready-only request.
        let mut samples = Vec::with_capacity(requests);
        let mut failure = None;
        for p in producers {
            match p
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("producer panicked")))
            {
                Ok(s) => samples.extend(s),
                Err(e) => failure = Some(e),
            }
        }
        if failure.is_some() {
            q.shutdown();
        } else {
            q.close();
        }
        server
            .join()
            .map_err(|_| io::Error::other("server panicked"))?
            .map_err(error)?;
        if let Some(e) = failure {
            return Err(e);
        }
        Ok((
            samples,
            start.elapsed().as_nanos() as u64,
            cpu() - cpu_start,
        ))
    })
}

const HEADER: &str = "trial,load,width,clients,spacing_us,window_us,requests,syncs,elapsed_ns,commits,flushes,g1,g2,g3,g4,slip_p50_ns,slip_p99_ns,admit_p50_ns,admit_p99_ns,wait_p50_ns,wait_p99_ns,ack_p50_ns,ack_p99_ns,drain_p50_ns,drain_p99_ns";

fn measure(
    base: &Path,
    trial: u32,
    load: Load,
    policy: Policy,
    requests: usize,
) -> io::Result<Trial> {
    let dir = tempfile::Builder::new()
        .prefix("astrafs-queue-")
        .tempdir_in(base)?;
    let path = dir.path().join("volume");
    prepare(&path, false)?;
    let plan = shuffle(trial);
    let plan = &plan[..requests];
    let source = pattern(1);
    let mut expected = pattern(0);
    let (mut samples, elapsed, cpu, counts) = session(&path, false, |t| {
        t.write(0, &expected[..B])?;
        t.sync_file()?;
        perf::take();
        let (samples, elapsed, cpu) = drive(t, plan, &source, policy, load)?;
        Ok((samples, elapsed, cpu, perf::take()))
    })?;
    for &at in plan {
        expected[at..at + B].copy_from_slice(&source[at..at + B]);
    }
    check_with(&path, &expected)?;
    dir.close()?;
    assert_eq!(samples.len(), requests);
    samples.sort_unstable_by_key(|s| s.id);
    // Compute true overtakes outside timing from two independent orders.
    // The prefix of admissions before registration cannot contain a bypass.
    for i in 0..samples.len() {
        let (before, tail) = samples.split_at_mut(i);
        let s = &mut tail[0];
        s.bypass = before
            .iter()
            .rev()
            .take(s.other_admissions as usize)
            .filter(|prev| prev.arrival > s.arrival)
            .count();
        if policy == Policy::Fair {
            assert_eq!(s.arrival, s.id);
            assert_eq!(s.bypass, 0);
            assert!(s.other_admissions < load.clients() as u64);
        }
    }
    let sizes = validate(&samples, policy, load, &counts);
    Ok(Trial {
        samples,
        elapsed,
        cpu,
        sizes,
        counts,
    })
}

// Check FIFO order at admission, independently of producer wakeup order.
// The cancelled warm-up consumed ID 0. Missing or expired tickets fail the run.
fn validate(samples: &[Sample], policy: Policy, load: Load, c: &perf::Counters) -> [u64; 4] {
    let mut sizes = [0; 4];
    let mut previous = None;
    let mut barriers = c.barriers.iter().map(|&(phase, _)| phase);
    assert_eq!(c.barriers.len() as u64, c.flushes);
    for (i, s) in samples.iter().enumerate() {
        assert_eq!(s.id, i as u64 + 1);
        assert!(s.ack.admitted <= s.ack.sealed && s.ack.sealed <= s.ack.at && s.ack.at <= s.done);
        assert!(s.waited || s.other_admissions == 0);
    }
    for group in samples.chunk_by(|a, b| a.ack.sequence == b.ack.sequence) {
        let head = &group[0];
        assert!(group.len() <= policy.width());
        if let Some((seq, done)) = previous {
            assert_eq!(head.ack.sequence, seq + 1);
            assert!(done <= head.ack.sealed);
        }
        for s in group {
            assert_eq!(s.ack.width, group.len());
            assert_eq!(
                (s.ack.sealed, s.ack.at, s.done),
                (head.ack.sealed, head.ack.at, head.done)
            );
            assert!(!s.sync || group.len() == 1);
        }
        for phase in [
            Phase::Log,
            Phase::Publish,
            Phase::Install,
            Phase::Checkpoint,
        ] {
            assert_eq!(barriers.next(), Some(phase));
        }
        if head.sync {
            assert_eq!(barriers.next(), Some(Phase::Sync));
        }
        previous = Some((head.ack.sequence, head.done));
        sizes[group.len() - 1] += 1;
    }
    assert_eq!(barriers.next(), None);
    let n = samples.len() as u64;
    let syncs = samples.iter().filter(|s| s.sync).count() as u64;
    assert_eq!(
        syncs,
        if matches!(load, Load::Mixed | Load::LegacyMixed) {
            n / 8
        } else {
            0
        }
    );
    if matches!(load, Load::Idle) {
        assert_eq!(sizes, [n, 0, 0, 0]);
        assert!(samples.iter().all(|s| !s.waited));
    }
    assert_eq!(c.commit, sizes.iter().sum::<u64>());
    assert_eq!((c.payload, c.data, c.checkpoint), (n, n, c.commit));
    assert_eq!((c.catalog, c.other), (0, 0));
    assert_eq!(c.flushes, c.commit * 4 + syncs);
    sizes
}

fn trial_row(base: &Path, trial: u32, load: Load, policy: Policy) -> io::Result<String> {
    let Trial {
        samples,
        elapsed,
        sizes,
        counts: c,
        ..
    } = measure(base, trial, load, policy, REQUESTS)?;
    let syncs = samples.iter().filter(|s| s.sync).count() as u64;
    let spacing = load.due(1).as_micros() as u64;
    let width = policy.width();
    let load = load.label();
    let mut fields = vec![trial.to_string(), load.to_string(), width.to_string()];
    fields.extend(
        [
            CLIENTS as u64,
            spacing,
            if width == 1 {
                0
            } else {
                WINDOW.as_micros() as u64
            },
            REQUESTS as u64,
            syncs,
            elapsed,
            c.commit,
            c.flushes,
        ]
        .into_iter()
        .chain(sizes)
        .map(|x| x.to_string()),
    );
    for i in 0..5 {
        let mut values: Vec<_> = samples.iter().map(|s| s.ns[i]).collect();
        let [p50, p99, _] = quantiles(&mut values);
        fields.extend([p50.to_string(), p99.to_string()]);
    }
    Ok(fields.join(","))
}

pub(crate) fn run(base: &Path, trial: u32) -> io::Result<()> {
    let mut order = [Load::Spaced, Load::Pressure, Load::LegacyMixed];
    order.rotate_left(((trial - 1) % 3) as usize);
    let mut rows = Vec::new();
    for load in order {
        let mut policies = [Policy::Single, Policy::Fixed];
        if trial.is_multiple_of(2) {
            policies.reverse();
        }
        for policy in policies {
            rows.push(trial_row(base, trial, load, policy)?);
        }
    }
    println!("{HEADER}");
    for row in rows {
        println!("{row}");
    }
    Ok(())
}

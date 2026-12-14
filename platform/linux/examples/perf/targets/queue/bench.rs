// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use super::{Failure, Queue, WINDOW, Write};
use crate::{
    stats::quantiles,
    targets::{Api, Target, check_with, error, pattern, prepare, session},
    workload::shuffle,
};
use astrafs_core::BLOCK_SIZE as B;
use astrafs_linux::perf;
use std::{
    collections::BTreeMap,
    io,
    path::Path,
    sync::{Barrier, OnceLock},
    thread,
    time::{Duration, Instant},
};

const REQUESTS: usize = 128;
const CLIENTS: usize = 4;
const DEADLINE: Duration = Duration::from_secs(10);

struct Sample {
    sequence: u64,
    width: usize,
    sync: bool,
    // Producer scheduling slip, admission, queue, offer-to-ack, offer-to-drain.
    ns: [u64; 5],
}

fn drive(
    t: &mut Api<'_, '_>,
    plan: &[usize],
    source: &[u8],
    width: usize,
    spacing: u64,
    mixed: bool,
) -> io::Result<(Vec<Sample>, u64)> {
    let q = Queue::new(width, WINDOW);
    // Exercise both completion channels before each trial, outside timing.
    let cancel = q
        .submit(
            Write {
                offset: 0,
                bytes: Box::new([0; B]),
                sync: false,
            },
            Instant::now() + DEADLINE,
        )
        .map_err(error)?;
    assert!(cancel.cancel());
    assert!(matches!(cancel.ack.recv(), Ok(Err(Failure::Cancelled))));
    assert!(matches!(cancel.drained.recv(), Ok(Err(Failure::Cancelled))));
    let origin = OnceLock::<Instant>::new();
    let ready = Barrier::new(CLIENTS + 1);
    let go = Barrier::new(CLIENTS + 1);
    let blocks = source.as_chunks::<B>().0;
    thread::scope(|scope| {
        let server = scope.spawn(|| q.serve(&mut t.fs, t.handle));
        let mut producers = Vec::new();
        for lane in 0..CLIENTS {
            let (q, ready, go, origin) = (&q, &ready, &go, &origin);
            producers.push(scope.spawn(move || -> io::Result<Vec<Sample>> {
                let mut tickets = Vec::with_capacity(REQUESTS / CLIENTS);
                ready.wait();
                go.wait();
                let start = *origin.get().unwrap();
                for i in (lane..REQUESTS).step_by(CLIENTS) {
                    let due = start + Duration::from_micros(i as u64 * spacing);
                    let at = plan[i];
                    let sync = mixed && i % 8 == 7;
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
                    tickets.push((due, offered, sync, ticket));
                }
                tickets
                    .into_iter()
                    .map(|(due, offered, sync, ticket)| {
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
                            sequence: ack.sequence,
                            width: ack.width,
                            sync,
                            ns,
                        })
                    })
                    .collect()
            }));
        }
        ready.wait();
        let start = Instant::now();
        origin.set(start).unwrap();
        go.wait();
        // Clients must be able to wait for the last partial group without
        // a close. The oldest member's window guarantees dispatch.
        let mut samples = Vec::with_capacity(REQUESTS);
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
        q.close();
        server
            .join()
            .map_err(|_| io::Error::other("server panicked"))?
            .map_err(error)?;
        if let Some(e) = failure {
            return Err(e);
        }
        Ok((samples, start.elapsed().as_nanos() as u64))
    })
}

const HEADER: &str = "trial,load,width,clients,spacing_us,window_us,requests,syncs,elapsed_ns,commits,flushes,g1,g2,g3,g4,slip_p50_ns,slip_p99_ns,admit_p50_ns,admit_p99_ns,wait_p50_ns,wait_p99_ns,ack_p50_ns,ack_p99_ns,drain_p50_ns,drain_p99_ns";

fn trial_row(base: &Path, trial: u32, load: &str, width: usize) -> io::Result<String> {
    let dir = tempfile::Builder::new()
        .prefix("astrafs-queue-")
        .tempdir_in(base)?;
    let path = dir.path().join("volume");
    prepare(&path, false)?;
    let plan = shuffle(trial);
    let source = pattern(1);
    let mut expected = pattern(0);
    let spacing = if load == "spaced" { 1200 } else { 25 };
    let (samples, elapsed, c) = session(&path, false, |t| {
        t.write(0, &expected[..B])?;
        t.sync_file()?;
        perf::take();
        let (samples, elapsed) = drive(t, &plan, &source, width, spacing, load == "mixed")?;
        Ok((samples, elapsed, perf::take()))
    })?;
    for &at in &plan[..REQUESTS] {
        expected[at..at + B].copy_from_slice(&source[at..at + B]);
    }
    check_with(&path, &expected)?;
    dir.close()?;
    let syncs = samples.iter().filter(|s| s.sync).count() as u64;
    let mut groups = BTreeMap::new();
    for sample in &samples {
        assert!(sample.width <= width && (!sample.sync || sample.width == 1));
        let (declared, n) = groups.entry(sample.sequence).or_insert((sample.width, 0));
        assert_eq!(*declared, sample.width);
        *n += 1;
    }
    let mut sizes = [0u64; 4];
    for (_, (declared, n)) in groups {
        assert_eq!(declared, n);
        sizes[n - 1] += 1;
    }
    assert_eq!(samples.len(), REQUESTS);
    assert_eq!(syncs, if load == "mixed" { 16 } else { 0 });
    assert_eq!(c.commit, sizes.iter().sum::<u64>());
    assert_eq!(
        (c.payload, c.data, c.checkpoint),
        (REQUESTS as u64, REQUESTS as u64, c.commit)
    );
    assert_eq!(c.flushes, c.commit * 4 + syncs);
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
    let mut order = ["spaced", "pressure", "mixed"];
    order.rotate_left(((trial - 1) % 3) as usize);
    let mut rows = Vec::new();
    for load in order {
        for width in if trial % 2 == 1 { [1, 4] } else { [4, 1] } {
            rows.push(trial_row(base, trial, load, width)?);
        }
    }
    println!("{HEADER}");
    for row in rows {
        println!("{row}");
    }
    Ok(())
}

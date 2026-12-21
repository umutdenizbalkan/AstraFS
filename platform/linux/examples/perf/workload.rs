// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use super::{
    Target, plan,
    stats::{Row, Start, ns},
};
use astrafs_core::BLOCK_SIZE as B;
use std::{io, sync::Barrier, thread, time::Instant};

const BLOCKS: usize = 1024;
pub const SIZE: usize = B * BLOCKS;
pub const CHUNK: usize = 128 * 1024;
pub(super) const RANDOM_WRITES: usize = 128;
const RENAMES: usize = 64;
/// Pattern epoch of the stream after a complete run.
pub const FINAL: u64 = 4;

// Fisher-Yates with a fixed seed per trial, shared by every path.
pub(super) fn shuffle(trial: u32) -> Vec<usize> {
    plan::shuffle(trial, BLOCKS)
}

pub fn pattern(epoch: u64) -> Vec<u8> {
    plan::pattern(epoch, SIZE)
}

fn check(actual: &[u8], expected: &[u8]) -> io::Result<()> {
    if actual == expected {
        Ok(())
    } else {
        Err(io::Error::other("readback mismatch"))
    }
}

pub fn verify(t: &impl Target, expected: &[u8]) -> io::Result<()> {
    let mut scratch = [0; B];
    let mut buf = vec![0; CHUNK];
    for (i, part) in expected.as_chunks::<CHUNK>().0.iter().enumerate() {
        t.read(i * CHUNK, &mut buf, &mut scratch)?;
        check(&buf, part)?;
    }
    Ok(())
}

pub(super) fn reads(
    t: &impl Target,
    expected: &[u8],
    label: &'static str,
    size: usize,
    offsets: &[usize],
    clients: usize,
) -> io::Result<Row> {
    let mut bytes = vec![0xa5; offsets.len() * size];
    let mut times = vec![0; offsets.len()];
    let per = offsets.len() / clients;
    assert_eq!(per * clients, offsets.len());
    let ready = Barrier::new(clients + 1);
    let go = Barrier::new(clients + 1);
    let end = thread::scope(|s| -> io::Result<_> {
        let mut jobs = Vec::with_capacity(clients);
        for ((out, samples), plan) in bytes
            .chunks_exact_mut(per * size)
            .zip(times.chunks_exact_mut(per))
            .zip(offsets.chunks_exact(per))
        {
            let (ready, go) = (&ready, &go);
            jobs.push(s.spawn(move || -> io::Result<()> {
                let mut scratch = [0; B];
                ready.wait();
                go.wait();
                for ((slot, sample), &at) in out.chunks_exact_mut(size).zip(samples).zip(plan) {
                    let start = Instant::now();
                    t.read(at, slot, &mut scratch)?;
                    *sample = ns(start);
                }
                Ok(())
            }));
        }
        ready.wait();
        let start = Start::now();
        go.wait();
        for job in jobs {
            job.join()
                .map_err(|_| io::Error::other("reader failed"))??;
        }
        Ok(start.stop())
    })?;
    for (buf, &at) in bytes.chunks_exact(size).zip(offsets) {
        check(buf, &expected[at..at + size])?;
    }
    Ok(end.row(label, clients, size, &mut times, &mut []))
}

fn mutations(
    label: &'static str,
    n: usize,
    size: usize,
    mut operation: impl FnMut(usize) -> io::Result<u64>,
) -> io::Result<Row> {
    let mut times = vec![0; n];
    let mut sync = vec![0; n];
    let start = Start::now();
    for i in 0..n {
        let op = Instant::now();
        sync[i] = operation(i)?;
        times[i] = ns(op);
    }
    Ok(start.stop().row(label, 1, size, &mut times, &mut sync))
}

pub(super) fn setup(
    t: &mut impl Target,
    expected: &[u8],
    random: &[usize],
) -> io::Result<Vec<Row>> {
    let mut warm = random.repeat(4);
    for (lane, plan) in warm.as_chunks_mut::<BLOCKS>().0.iter_mut().enumerate() {
        plan.rotate_left(lane * 257);
    }
    let sequential: Vec<_> = (0..SIZE).step_by(CHUNK).collect();
    let rows = vec![
        reads(t, expected, "first4k", B, random, 1)?,
        reads(t, expected, "warm4k", B, &warm, 1)?,
        reads(t, expected, "warm4k", B, &warm, 4)?,
        reads(t, expected, "warm128k", CHUNK, &sequential.repeat(4), 1)?,
    ];
    // Settle the first mutation fence and warm allocation state identically.
    t.write(0, &expected[..B])?;
    t.sync_file()?;
    Ok(rows)
}

pub fn run(t: &mut impl Target, trial: u32) -> io::Result<Vec<Row>> {
    run_with_sync(t, trial, true)
}

pub(super) fn run_with_sync(
    t: &mut impl Target,
    trial: u32,
    explicit_sync: bool,
) -> io::Result<Vec<Row>> {
    let mut expected = pattern(0);
    let random = shuffle(trial);
    let mut rows = setup(t, &expected, &random)?;
    let sequential: Vec<_> = (0..SIZE).step_by(CHUNK).collect();
    let random = &random[..RANDOM_WRITES];
    // PERF6 repeats both overwrites with fdatasync after the PERF1 rows, so
    // those rows keep their order, offsets and preceding state.
    let fsync = [
        ("overwrite4k", B, random, 1),
        ("overwrite128k", CHUNK, &sequential, 2),
    ];
    let fdatasync = [
        ("overwrite4k_fdatasync", B, random, 3),
        ("overwrite128k_fdatasync", CHUNK, &sequential, FINAL),
    ];
    let mut overwrite = |t: &mut _, (name, size, plan, epoch): (_, _, &[_], _), data| {
        let source = pattern(epoch);
        let row = mutations(name, plan.len(), size, |i| {
            let at = plan[i];
            Target::write(t, at, &source[at..at + size])?;
            if !explicit_sync {
                return Ok(0);
            }
            let sync = Instant::now();
            if data {
                Target::sync_data(t)?;
            } else {
                Target::sync_file(t)?;
            }
            Ok(ns(sync))
        })?;
        for &at in plan {
            expected[at..at + size].copy_from_slice(&source[at..at + size]);
        }
        verify(t, &expected)?;
        Ok::<_, io::Error>(row)
    };
    for case in fsync {
        rows.push(overwrite(t, case, false)?);
    }
    rows.push(mutations("rename", RENAMES, 0, |i| {
        t.rename(i % 2 == 0)?;
        if !explicit_sync {
            return Ok(0);
        }
        let sync = Instant::now();
        t.sync_dir()?;
        Ok(ns(sync))
    })?);
    for case in fdatasync {
        rows.push(overwrite(t, case, true)?);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trace_visits_every_block_once_and_changes_by_trial() {
        let mut order = shuffle(1);
        assert_eq!(order, shuffle(1));
        assert_ne!(order, shuffle(2));
        order.sort_unstable();
        assert_eq!(order, (0..SIZE).step_by(B).collect::<Vec<_>>());
        assert_eq!(RENAMES % 2, 0);
    }
}

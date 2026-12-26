// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The timed workloads of doc/format2-mount.md on any mounted directory. It has no
//! counters and does not know the file system, so that every one gets the same calls.
//! `run.sh` beside it mounts them.
//!
//! `matched prepare DIR` writes the files. After a remount, `matched run DIR TRIAL`
//! prints one CSV row for each workload. `matched many DIR FROM TO` creates files.
#![forbid(unsafe_code)]

#[path = "../perf/plan.rs"]
mod plan;

use std::{
    env,
    fs::{self, File},
    io,
    os::unix::fs::FileExt,
    path::Path,
    time::Instant,
};

const B: usize = 4096;
const CHUNK: usize = 128 * 1024;
/// The stream of PERF1: 4 MiB.
const BLOCKS: usize = 1024;
const RANDOM: usize = 512;
const RENAMES: usize = 256;

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let number = |s: &str| s.parse::<u32>().map_err(io::Error::other);
    match args[..] {
        ["prepare", dir] => prepare(dir.as_ref()),
        ["run", dir, trial] => run(dir.as_ref(), number(trial)?),
        ["many", dir, from, to] => many(dir.as_ref(), number(from)?, number(to)?),
        _ => Err(io::Error::other(
            "usage: matched prepare DIR | run DIR TRIAL | many DIR FROM TO",
        )),
    }
}

fn prepare(dir: &Path) -> io::Result<()> {
    File::create_new(dir.join("a"))?.sync_all()?;
    let stream = File::create_new(dir.join("stream"))?;
    for (i, part) in plan::pattern(0, BLOCKS * B).chunks(CHUNK).enumerate() {
        stream.write_all_at(part, (i * CHUNK) as u64)?;
    }
    stream.sync_all()?;
    File::open(dir)?.sync_all()
}

/// Empty files, a thousand in each directory.
fn many(dir: &Path, from: u32, to: u32) -> io::Result<()> {
    for i in from..to {
        let below = dir.join(format!("d{:04}", i / 1000));
        if i == from || i % 1000 == 0 {
            fs::create_dir_all(&below)?;
        }
        File::create_new(below.join(format!("f{i:07}")))?;
    }
    Ok(())
}

fn timed(name: &str, n: usize, mut op: impl FnMut(usize) -> io::Result<()>) -> io::Result<()> {
    let mut times = Vec::with_capacity(n);
    let start = Instant::now();
    for i in 0..n {
        let one = Instant::now();
        op(i)?;
        times.push(one.elapsed().as_nanos());
    }
    let elapsed = start.elapsed().as_nanos();
    times.sort_unstable();
    let rank = |p: usize| times[(n * p).div_ceil(100) - 1];
    let rate = n as f64 * 1e9 / elapsed as f64;
    println!("{name},{n},{elapsed},{rate:.1},{},{}", rank(50), rank(99));
    Ok(())
}

fn run(dir: &Path, trial: u32) -> io::Result<()> {
    let stream = File::options()
        .read(true)
        .write(true)
        .open(dir.join("stream"))?;
    let parent = File::open(dir)?;
    let random = plan::shuffle(trial, BLOCKS);
    let mut expected = plan::pattern(0, BLOCKS * B);
    // The kernel must not read ahead, so that each read is one request.
    let advice = nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM;
    nix::fcntl::posix_fadvise(&stream, 0, 0, advice)?;
    let mut page = [0; B];
    timed("read4k_first", random.len(), |i| {
        stream.read_exact_at(&mut page, random[i] as u64)?;
        match page == expected[random[i]..random[i] + B] {
            true => Ok(()),
            false => Err(io::Error::other("wrong data")),
        }
    })?;

    // The order differs between trials, so that no workload always follows another.
    let mut order = [
        "fsync4k",
        "fdatasync4k",
        "fsync128k",
        "fdatasync128k",
        "rename",
    ];
    let first = trial as usize % order.len();
    order.rotate_left(first);
    let (a, b) = (dir.join("a"), dir.join("b"));
    for (epoch, name) in (1..).zip(order) {
        let source = plan::pattern(epoch, BLOCKS * B);
        let (n, size) = match name {
            "rename" => {
                timed(name, RENAMES, |i| {
                    let (from, to) = if i % 2 == 0 { (&a, &b) } else { (&b, &a) };
                    fs::rename(from, to)?;
                    parent.sync_all()
                })?;
                continue;
            }
            "fsync4k" | "fdatasync4k" => (RANDOM, B),
            _ => (4 * BLOCKS * B / CHUNK, CHUNK),
        };
        timed(name, n, |i| {
            let at = if size == B {
                random[i]
            } else {
                i * CHUNK % (BLOCKS * B)
            };
            stream.write_all_at(&source[at..at + size], at as u64)?;
            expected[at..at + size].copy_from_slice(&source[at..at + size]);
            if name.starts_with("fdatasync") {
                stream.sync_data()
            } else {
                stream.sync_all()
            }
        })?;
    }
    let mut found = vec![0; expected.len()];
    stream.read_exact_at(&mut found, 0)?;
    if found == expected && a.exists() && !b.exists() {
        Ok(())
    } else {
        Err(io::Error::other("wrong contents or names at the end"))
    }
}

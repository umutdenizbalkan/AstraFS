// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The timed workloads of doc/format2-mount.md on any mounted directory. It has no
//! counters and does not know the file system, so that every one gets the same calls.
//! `run.sh` beside it mounts them.
//!
//! `matched prepare DIR` writes the files. After a remount, `matched run DIR TRIAL`
//! prints one CSV row for each workload. `matched many DIR FROM TO` creates files.
//!
//! The rest is for doc/metaperf1.md. `matched overwrite DIR LAYOUT SYNC TRIAL` times
//! 128 KiB overwrites that all begin with the same layout: `fragmented` has one extent for
//! each block, `long` one for each earlier write. SYNC is `fsync` or `fdatasync`.
//! For doc/integrity1.md `matched small DIR TRIAL` times 4 KiB overwrites with both sync
//! calls: `inline` in a file of one block, and `tree` in one of 64 blocks that begins with
//! one extent for each block. In format 2 the first has its mapping in the inode and the
//! second in a block of its own.
//! `matched remove DIR TRIAL` times the ways to give blocks back. With the process of the
//! server in `MATCHED_PID` each row ends with its processor time in nanoseconds, of all
//! and of user code alone, the second in steps of a clock tick. `MATCHED_WINDOWS` prints
//! the monotonic time of each timed part to standard error, for a profiler.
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
/// Of 32 overwrites or one truncate, each after a new layout.
const ROUNDS: u32 = 4;

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let number = |s: &str| s.parse::<u32>().map_err(io::Error::other);
    match args[..] {
        ["prepare", dir] => prepare(dir.as_ref()),
        ["run", dir, trial] => run(dir.as_ref(), number(trial)?),
        ["overwrite", dir, layout, sync, trial] => {
            overwrite(dir.as_ref(), layout, sync, number(trial)?)
        }
        ["small", dir, trial] => small(dir.as_ref(), number(trial)?),
        ["remove", dir, trial] => remove(dir.as_ref(), number(trial)?),
        ["many", dir, from, to] => many(dir.as_ref(), number(from)?, number(to)?),
        _ => Err(io::Error::other(
            "usage: matched prepare DIR | run DIR TRIAL | many DIR FROM TO | \
             overwrite DIR fragmented|long fsync|fdatasync TRIAL | remove DIR TRIAL | \
             small DIR TRIAL",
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

/// Processor time of the server so far: all, and user code.
fn processor() -> io::Result<Option<(u64, u64)>> {
    let Ok(pid) = env::var("MATCHED_PID") else {
        return Ok(None);
    };
    let bad = || io::Error::other("no processor time");
    let mut all = 0;
    for task in fs::read_dir(format!("/proc/{pid}/task"))? {
        let line = fs::read_to_string(task?.path().join("schedstat"))?;
        let first = line.split(' ').next().and_then(|n| n.parse::<u64>().ok());
        all += first.ok_or_else(bad)?;
    }
    let line = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    // The name of the program can have spaces. User time is the twelfth after it.
    let ticks = line.rsplit(')').next().and_then(|l| l.split(' ').nth(12));
    let ticks: u64 = ticks.and_then(|n| n.parse().ok()).ok_or_else(bad)?;
    Ok(Some((all, ticks * 10_000_000)))
}

/// The times of one workload, which may run in several rounds.
#[derive(Default)]
struct Times {
    each: Vec<u128>,
    elapsed: u128,
    processor: Option<(u64, u64)>,
    windows: Vec<(i128, i128)>,
}

fn monotonic() -> i128 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    i128::from(now.tv_sec) * 1_000_000_000 + i128::from(now.tv_nsec)
}

impl Times {
    fn round(&mut self, n: usize, mut op: impl FnMut(usize) -> io::Result<()>) -> io::Result<()> {
        self.each.reserve(n);
        let before = processor()?;
        let begin = monotonic();
        let start = Instant::now();
        for i in 0..n {
            let one = Instant::now();
            op(i)?;
            self.each.push(one.elapsed().as_nanos());
        }
        self.elapsed += start.elapsed().as_nanos();
        self.windows.push((begin, monotonic()));
        if let (Some(a), Some(b)) = (before, processor()?) {
            let sum = self.processor.get_or_insert_default();
            *sum = (sum.0 + b.0 - a.0, sum.1 + b.1 - a.1);
        }
        Ok(())
    }

    fn print(mut self, name: &str) {
        if env::var_os("MATCHED_WINDOWS").is_some() {
            for (from, to) in &self.windows {
                eprintln!("window,{name},{from},{to}");
            }
        }
        self.each.sort_unstable();
        let n = self.each.len();
        let rank = |p: usize| self.each[(n * p).div_ceil(100) - 1];
        let rate = n as f64 * 1e9 / self.elapsed as f64;
        let (p50, p99) = (rank(50), rank(99));
        print!("{name},{n},{},{rate:.1},{p50},{p99}", self.elapsed);
        match self.processor {
            Some((all, user)) => println!(",{all},{user}"),
            None => println!(),
        }
    }
}

fn timed(name: &str, n: usize, op: impl FnMut(usize) -> io::Result<()>) -> io::Result<()> {
    let mut times = Times::default();
    times.round(n, op)?;
    times.print(name);
    Ok(())
}

/// Give `file` one extent for each block, or for each 128 KiB.
fn lay_out(file: &File, layout: &str, order: &[usize], source: &[u8]) -> io::Result<()> {
    if layout == "fragmented" {
        for at in order {
            file.write_all_at(&source[*at..at + B], *at as u64)?;
        }
    } else {
        for (i, part) in source.chunks(CHUNK).enumerate() {
            file.write_all_at(part, (i * CHUNK) as u64)?;
        }
    }
    file.sync_all()
}

fn overwrite(dir: &Path, layout: &str, sync: &str, trial: u32) -> io::Result<()> {
    let known = matches!(layout, "fragmented" | "long") && matches!(sync, "fsync" | "fdatasync");
    if !known {
        return Err(io::Error::other("unknown layout or sync"));
    }
    let path = dir.join(format!("{layout}-{sync}"));
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    let mut times = Times::default();
    for round in 0..ROUNDS {
        let order = plan::shuffle(trial * 100 + round, BLOCKS);
        let old = plan::pattern(u64::from(2 * round), BLOCKS * B);
        lay_out(&file, layout, &order, &old)?;
        let source = plan::pattern(u64::from(2 * round + 1), BLOCKS * B);
        times.round(BLOCKS * B / CHUNK, |i| {
            let at = i * CHUNK;
            file.write_all_at(&source[at..at + CHUNK], at as u64)?;
            if sync == "fsync" {
                file.sync_all()
            } else {
                file.sync_data()
            }
        })?;
        let mut found = vec![0; source.len()];
        file.read_exact_at(&mut found, 0)?;
        if found != source {
            return Err(io::Error::other("wrong contents"));
        }
    }
    times.print(&format!("{sync}128k_{layout}"));
    fs::remove_file(path)
}

fn small(dir: &Path, trial: u32) -> io::Result<()> {
    const TREE: usize = 64;
    let mut cases = [
        ("inline", 1, "fsync"),
        ("tree", TREE, "fdatasync"),
        ("inline", 1, "fdatasync"),
        ("tree", TREE, "fsync"),
    ];
    let first = trial as usize % cases.len();
    cases.rotate_left(first);
    for (layout, blocks, sync) in cases {
        let name = format!("{sync}4k_{layout}");
        let path = dir.join(&name);
        let mut options = File::options();
        let file = options
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        let mut expected = plan::pattern(0, blocks * B);
        let order = plan::shuffle(trial, blocks);
        lay_out(&file, "fragmented", &order, &expected)?;
        let source = plan::pattern(1, RANDOM * B);
        timed(&name, RANDOM, |i| {
            let at = order[i * 7 % blocks];
            let new = &source[i * B..(i + 1) * B];
            file.write_all_at(new, at as u64)?;
            expected[at..at + B].copy_from_slice(new);
            if sync == "fsync" {
                file.sync_all()
            } else {
                file.sync_data()
            }
        })?;
        let mut found = vec![0; expected.len()];
        file.read_exact_at(&mut found, 0)?;
        if found != expected {
            return Err(io::Error::other("wrong contents"));
        }
        fs::remove_file(path)?;
    }
    Ok(())
}

fn remove(dir: &Path, trial: u32) -> io::Result<()> {
    let parent = File::open(dir)?;
    // Small parts: one block and one inode for each file.
    let name = |i: usize| dir.join(format!("small{i}"));
    for i in 0..RENAMES {
        File::create_new(name(i))?.write_all_at(&[1; B], 0)?;
    }
    parent.sync_all()?;
    timed("unlink_small", RENAMES, |i| {
        fs::remove_file(name(i))?;
        parent.sync_all()
    })?;
    // Large parts: 1,024 extents. The calls return when their part is durable, and the
    // server frees the rest in the background, outside of the timed part.
    for layout in ["fragmented", "long"] {
        let path = dir.join(layout);
        let file = File::create_new(&path)?;
        let mut times = Times::default();
        for round in 0..ROUNDS {
            let order = plan::shuffle(trial * 100 + round, BLOCKS);
            lay_out(&file, layout, &order, &plan::pattern(1, BLOCKS * B))?;
            times.round(1, |_| {
                file.set_len(B as u64)?;
                file.set_len(0)?;
                file.sync_all()
            })?;
        }
        times.print(&format!("truncate4m_{layout}"));
        fs::remove_file(path)?;
    }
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

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Disposable, buffered experiments. See doc/perf1.md through doc/perf4.md
//! and doc/perf6.md.
#![forbid(unsafe_code)]
mod cache;
mod plan;
mod stats;
mod targets;
mod workload;

use astrafs_linux::{CacheMode, mount};
use nix::sys::statfs::{BTRFS_SUPER_MAGIC, EXT4_SUPER_MAGIC, XFS_SUPER_MAGIC, statfs};
use stats::Row;
use std::{
    env, fs, io,
    os::unix::fs::MetadataExt,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};
use targets::Target;

fn mounted<T>(
    image: &Path,
    dir: &Path,
    work: impl FnOnce(&Path) -> io::Result<T>,
) -> io::Result<T> {
    let device = dir.metadata()?.dev();
    let (path, point) = (image.to_owned(), dir.to_owned());
    let server = thread::spawn(move || mount(&path, &point, CacheMode::WriteThrough));
    let join = |server: thread::JoinHandle<io::Result<()>>| {
        server
            .join()
            .map_err(|_| io::Error::other("mount thread failed"))?
    };
    let start = Instant::now();
    while dir.metadata()?.dev() == device {
        if server.is_finished() {
            join(server)?;
            return Err(io::Error::other("mount exited before serving"));
        }
        if start.elapsed() > Duration::from_secs(30) {
            return Err(io::Error::other("mount timed out"));
        }
        thread::sleep(Duration::from_millis(10));
    }
    let result = work(dir);
    if !Command::new("fusermount3")
        .arg("-u")
        .arg(dir)
        .status()?
        .success()
    {
        return Err(io::Error::other("unmount failed"));
    }
    join(server)?;
    result
}

fn run(mode: &str, base: &Path, trial: u32) -> io::Result<(&'static str, Vec<Row>)> {
    let mut temp = tempfile::Builder::new()
        .prefix("astrafs-perf-")
        .tempdir_in(base.canonicalize()?)?;
    let image = temp.path().join("volume");
    let (label, rows) = match mode {
        "native" => {
            let label = match statfs(temp.path())?.filesystem_type() {
                EXT4_SUPER_MAGIC => "ext4",
                BTRFS_SUPER_MAGIC => "btrfs",
                XFS_SUPER_MAGIC => "xfs",
                _ => "native",
            };
            (label, targets::posix(temp.path(), trial, true)?)
        }
        #[cfg(feature = "commit-experiments")]
        "checkpoint" | "defer" | "group4" => {
            let mode = match mode {
                "checkpoint" => "checkpoint",
                "defer" => "defer",
                _ => "group4",
            };
            targets::prepare(&image, false)?;
            (mode, targets::experiment(&image, trial, mode)?)
        }
        "api" | "compact" | "fuse" => {
            targets::prepare(&image, mode == "compact")?;
            let pair = match mode {
                "fuse" => {
                    let point = temp.path().join("mount");
                    fs::create_dir(&point)?;
                    // Never recursively clean through a potentially live mount.
                    temp.disable_cleanup(true);
                    let rows = mounted(&image, &point, |dir| targets::posix(dir, trial, false))
                        .inspect_err(|_| eprintln!("retained {}", point.display()))?;
                    temp.disable_cleanup(false);
                    ("fuse", rows)
                }
                "compact" => ("compact", targets::api(&image, trial)?),
                _ => ("api", targets::api(&image, trial)?),
            };
            targets::check(&image)?;
            pair
        }
        _ => return Err(usage()),
    };
    temp.close()?;
    Ok((label, rows))
}

fn usage() -> io::Error {
    let modes = if cfg!(feature = "commit-experiments") {
        "native|compact|api|fuse|reads3|checkpoint|defer|group4|queue3|queue4|conc3"
    } else {
        "native|compact|api|fuse|reads3"
    };
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("usage: perf {modes} DIRECTORY POSITIVE_TRIAL"),
    )
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().collect();
    let [_, mode, base, number] = args.as_slice() else {
        return Err(usage());
    };
    let trial = number
        .to_str()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&n| n > 0)
        .ok_or_else(usage)?;
    let mode = mode.to_str().ok_or_else(usage)?;
    match mode {
        "reads3" => return targets::read_profile::run(Path::new(base), trial),
        #[cfg(feature = "commit-experiments")]
        "queue3" => return targets::queue::run(Path::new(base), trial),
        #[cfg(feature = "commit-experiments")]
        "queue4" => return targets::queue::run_ready(Path::new(base), trial),
        #[cfg(feature = "commit-experiments")]
        "conc3" => return targets::queue::run_fair(Path::new(base), trial),
        _ => {}
    }
    let (label, rows) = run(mode, Path::new(base), trial)?;
    println!("{}", stats::header());
    for row in rows {
        println!("{}", row.csv(label, trial));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_order(c: &astrafs_linux::perf::Counters, n: u64, explicit: bool) {
        use astrafs_core::journal::Phase::*;
        let expected = [Log, Publish, Install, Checkpoint, Sync];
        let stages = &expected[..4 + usize::from(explicit)];
        assert_eq!(c.barriers.len(), n as usize * stages.len());
        for transaction in c.barriers.chunks_exact(stages.len()) {
            assert!(transaction.iter().map(|s| s.0).eq(stages.iter().copied()));
        }
    }

    // A single test owns the process-wide counters across the entire matrix.
    #[test]
    fn isolated_trials_preserve_neighbors_and_match_the_commit_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let neighbor = dir.path().join("stream");
        fs::write(&neighbor, b"keep").unwrap();
        for mode in ["compact", "api", "native"] {
            let (_, rows) = run(mode, dir.path(), 1).unwrap();
            assert_eq!(rows.len(), 9);
            for row in rows {
                let _csv = row.csv(mode, 1);
                let c = row.counts;
                let n = row.n as u64;
                if mode == "native" {
                    assert_eq!(c, Default::default());
                    continue;
                }
                let blocks = (row.size / astrafs_core::BLOCK_SIZE) as u64;
                if row.workload.starts_with("warm") || row.workload == "first4k" {
                    assert_eq!(c.reads, n * blocks);
                    assert_eq!(c.mappings, c.reads);
                    assert!(c.preads >= c.reads);
                    assert!(c.core_read_ns >= c.io_ns && c.io_ns >= c.pread_ns);
                    assert_eq!(
                        c.flushes
                            + c.payload
                            + c.commit
                            + c.checkpoint
                            + c.catalog
                            + c.data
                            + c.other,
                        0
                    );
                    continue;
                }
                let catalog = match (row.workload, mode) {
                    (_, "compact") => 1,
                    ("rename", _) => 2,
                    _ => 0,
                };
                assert_order(&c, n, true);
                assert_eq!((c.reads, c.other), (0, 0));
                assert_eq!((c.commit, c.checkpoint, c.flushes), (n, n, 5 * n));
                assert_eq!(
                    (c.catalog, c.data, c.payload),
                    (catalog * n, blocks * n, (catalog + blocks) * n)
                );
            }
        }
        #[cfg(feature = "commit-experiments")]
        for mode in ["checkpoint", "defer", "group4"] {
            let (_, rows) = run(mode, dir.path(), 1).unwrap();
            for row in rows {
                let _csv = row.csv(mode, 1);
                if row.counts.flushes == 0 {
                    continue;
                }
                assert_order(&row.counts, row.n as u64, false);
                assert_eq!(row.sync, [0; 3]);
                if mode != "checkpoint" {
                    assert_eq!(row.counts.data, 128);
                    assert_eq!(row.counts.payload, 128);
                    assert_eq!(row.n, if mode == "group4" { 32 } else { 128 });
                    assert!(row.ack[0] > 0);
                    assert!(row.ack.into_iter().zip(row.latency).all(|(a, t)| a <= t));
                }
            }
        }
        assert_eq!(fs::read(neighbor).unwrap(), b"keep");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

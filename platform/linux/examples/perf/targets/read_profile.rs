// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! PERF3 compares fresh and populated FUSE caches at two backing cache states.
use super::{Posix, Target, check_with, pattern, prepare, session, workload};
use crate::{
    cache::{condition, resident},
    mounted,
    stats::Row,
};
use astrafs_core::BLOCK_SIZE;
use nix::fcntl::{PosixFadviseAdvice, posix_fadvise};
use std::{fs, io, path::Path};

fn measure(t: &impl Target, expected: &[u8], plan: &[usize]) -> io::Result<[Row; 2]> {
    let pass = |name| workload::reads(t, expected, name, BLOCK_SIZE, plan, 1);
    Ok([pass("first")?, pass("repeat")?])
}

fn trial_rows(base: &Path, trial: u32, fuse: bool, hot: bool) -> io::Result<Vec<String>> {
    let mut temp = tempfile::Builder::new()
        .prefix("astrafs-read-")
        .tempdir_in(base.canonicalize()?)?;
    let image = temp.path().join("volume");
    prepare(&image, false)?;
    let expected = pattern(0);
    let plan = workload::shuffle(trial);
    let bytes = condition(&image, hot)?;
    let (opened, rows) = if fuse {
        let point = temp.path().join("mount");
        fs::create_dir(&point)?;
        temp.disable_cleanup(true);
        let output = mounted(&image, &point, |dir| {
            let files = Posix::open(dir)?;
            posix_fadvise(&files.stream, 0, 0, PosixFadviseAdvice::POSIX_FADV_RANDOM)?;
            Ok((resident(&image)?, measure(&files, &expected, &plan)?))
        })
        .inspect_err(|_| eprintln!("retained {}", point.display()))?;
        temp.disable_cleanup(false);
        output
    } else {
        session(&image, false, |api| {
            Ok((resident(&image)?, measure(api, &expected, &plan)?))
        })?
    };
    check_with(&image, &expected)?;
    temp.close()?;
    let path = if fuse { "fuse" } else { "api" };
    let state = if hot { "hot" } else { "evicted" };
    let mut output = Vec::new();
    for row in rows {
        let c = row.counts;
        if c.flushes != 0
            || c.read_jobs != c.replies
            || c.reads != c.mappings
            || c.preads < c.reads
            || (row.workload == "first" && (c.reads != row.n as u64 || (fuse && c.replies == 0)))
        {
            return Err(io::Error::other("incomplete read profile"));
        }
        let mut fields = vec![
            trial.to_string(),
            path.into(),
            state.into(),
            row.workload.into(),
        ];
        fields.extend(
            [
                bytes,
                opened,
                row.n as u64,
                row.elapsed,
                row.cpu,
                row.latency[0],
                row.latency[1],
                row.latency[2],
                c.read_jobs,
                c.replies,
                c.reads,
                c.preads,
                c.dispatch_ns,
                c.worker_ns,
                c.pread_ns,
                c.reply_ns,
                c.core_read_ns,
                c.map_ns,
                c.lock_ns,
            ]
            .map(|n| n.to_string()),
        );
        output.push(fields.join(","));
    }
    Ok(output)
}

pub(super) const HEADER: &str = "trial,path,backing,pass,prepared_bytes,opened_bytes,n,elapsed_ns,cpu_ns,p50_ns,p99_ns,p999_ns,jobs,replies,blocks,preads,dispatch_ns,worker_ns,pread_ns,reply_ns,core_read_ns,map_ns,lock_ns";

pub(crate) fn run(base: &Path, trial: u32) -> io::Result<()> {
    let mut modes = [(false, false), (true, false), (false, true), (true, true)];
    modes.rotate_left(((trial - 1) % 4) as usize);
    let mut rows = Vec::new();
    for (fuse, hot) in modes {
        rows.extend(trial_rows(base, trial, fuse, hot)?);
    }
    println!("{HEADER}");
    for row in rows {
        println!("{row}");
    }
    Ok(())
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! AFS-READ1 compares Linux read handoff with counters absent and enabled.
//! Build this example twice, once without features and once with only
//! `perf-counters`. See doc/read1.md for the matrix and the decision.
#![forbid(unsafe_code)]
#[path = "../perf/cache.rs"]
mod cache;
mod layout;
#[path = "../perf/plan.rs"]
mod plan;
mod probe;
mod rows;
mod run;
mod wake;

use std::{env, ffi::OsString, io, path::Path};

/// Counters are compiled into the Linux library, not only the example.
pub const VARIANT: &str = if cfg!(feature = "perf-counters") {
    "on"
} else {
    "off"
};

fn usage() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "usage: read1 smoke|full DIRECTORY POSITIVE_TRIAL\n       \
         read1 wake POSITIVE_TRIAL\n       read1 check|summary CSV...\n       read1 identity",
    )
}

fn trial(arg: &OsString) -> io::Result<u32> {
    arg.to_str()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&n| n > 0)
        .ok_or_else(usage)
}

// Matched variants must differ only in perf-counters. The queue and
// publication experiments change the core and the library.
fn measured_build() -> io::Result<()> {
    if cfg!(feature = "commit-experiments") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "build READ1 without commit-experiments",
        ));
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let (mode, rest) = args.split_first().ok_or_else(usage)?;
    match (mode.to_str().ok_or_else(usage)?, rest) {
        ("identity", []) => {
            println!(
                "variant={VARIANT} perf_counters={} commit_experiments={} debug_assertions={}",
                cfg!(feature = "perf-counters"),
                cfg!(feature = "commit-experiments"),
                cfg!(debug_assertions),
            );
            Ok(())
        }
        (mode @ ("smoke" | "full"), [dir, number]) => {
            measured_build()?;
            let scale = if mode == "full" {
                run::Scale::FULL
            } else {
                run::Scale::SMOKE
            };
            run::trial(Path::new(dir), trial(number)?, scale)
        }
        ("wake", [number]) => {
            measured_build()?;
            wake::run(trial(number)?)
        }
        ("check", files) if !files.is_empty() => rows::check_files(files),
        ("summary", files) if !files.is_empty() => rows::summary_files(files),
        _ => Err(usage()),
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![forbid(unsafe_code)]

use astrafs_core::{
    Redundancy,
    journal::{CheckFailure, JournalState},
};
use astrafs_linux::{
    CacheMode, FsckError, format, format_incremental, format_paged, fsck, inspect, mount,
};
use std::{
    env,
    fs::File,
    io::{self, Read, Write},
    path::Path,
    process::ExitCode,
};

const USAGE: &str = "usage: astrafs-linux format IMAGE BLOCKS [--paged | --incremental]
       astrafs-linux inspect IMAGE
       astrafs-linux fsck IMAGE
       astrafs-linux mount IMAGE EMPTY_DIRECTORY [--writeback]
unmount with fusermount3 -u DIRECTORY";

fn check(path: &Path) -> io::Result<ExitCode> {
    let report = match fsck(path) {
        Ok(report) => report,
        Err(err) => {
            let (status, code) = match err.kind() {
                CheckFailure::Corrupt => ("corrupt", 4),
                CheckFailure::Unsupported => ("unsupported", 8),
                CheckFailure::ResourceLimit => ("resource_limit", 16),
                CheckFailure::Io => ("io_error", 32),
            };
            let mut out = io::stderr().lock();
            write!(out, "status={status}")?;
            match err {
                FsckError::Open(e) => writeln!(out, " open={e}")?,
                FsckError::InvalidLength { bytes } => writeln!(out, " invalid_length={bytes}")?,
                FsckError::Check(e) => {
                    if let Some(block) = e.block {
                        write!(out, " block={block}")?;
                    }
                    writeln!(out, " cause={:?}", e.source)?;
                }
            }
            return Ok(ExitCode::from(code));
        }
    };
    let info = report.inspection;
    let (sequence, pending) = match info.state {
        JournalState::Clean { sequence } => (sequence, 0),
        JournalState::Committed { sequence, count } => (sequence, count),
        JournalState::ReopenRequired { .. } => return Err(io::Error::other("check interrupted")),
    };
    let degraded = matches!(info.volume.redundancy, Redundancy::Degraded(_));
    let (status, code) = match (pending > 0, degraded) {
        (false, false) => ("clean", 0),
        (false, true) => ("degraded", 1),
        (true, false) => ("replay_required", 2),
        (true, true) => ("replay_required_degraded", 3),
    };
    let mut out = io::stdout().lock();
    writeln!(out, "status={status}")?;
    let header = info.volume.header;
    write!(out, "volume=")?;
    for byte in header.volume_id {
        write!(out, "{byte:02x}")?;
    }
    writeln!(
        out,
        " blocks={} header_block={} header_generation={} headers={:?}",
        header.geometry.blocks(),
        info.volume.selected_block,
        header.generation,
        info.volume.redundancy
    )?;
    writeln!(
        out,
        "catalog={:?} catalog_home={} metadata_generation={} sequence={sequence} pending_images={pending}",
        info.layout.catalog_format(),
        info.layout.metadata_range().start,
        info.metadata_generation
    )?;
    if let Some(block) = report.torn_control {
        writeln!(out, "torn_control={block}")?;
    }
    let a = report.accounting;
    writeln!(
        out,
        "inodes={} directories={} files={} entries={}",
        info.inodes, a.directories, a.files, a.entries
    )?;
    writeln!(
        out,
        "reserved_blocks={} allocated_blocks={} free_blocks={} mappings={} free_runs={}",
        info.layout.data_range().start,
        a.allocated_blocks,
        info.free_blocks,
        a.mappings,
        a.free_runs
    )?;
    out.flush()?;
    Ok(ExitCode::from(code))
}

fn run() -> io::Result<ExitCode> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let usage = || io::Error::new(io::ErrorKind::InvalidInput, USAGE);
    match args.as_slice() {
        [cmd] if cmd == "--help" => println!("{USAGE}"),
        [cmd, path, count, options @ ..] if cmd == "format" => {
            let create = match options {
                [] => format,
                [flag] if flag == "--paged" => format_paged,
                [flag] if flag == "--incremental" => format_incremental,
                _ => return Err(usage()),
            };
            let blocks = count
                .to_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(usage)?;
            let mut id = [0; 16];
            File::open("/dev/urandom")?.read_exact(&mut id)?;
            create(Path::new(path), blocks, id)?;
            println!("Created {blocks} blocks");
        }
        [cmd, path] if cmd == "fsck" && !path.as_encoded_bytes().starts_with(b"-") => {
            return check(Path::new(path)).or_else(|e| {
                eprintln!("status=io_error output={e}");
                Ok(ExitCode::from(32))
            });
        }
        [cmd, ..] if cmd == "fsck" => {
            eprintln!("{USAGE}");
            return Ok(ExitCode::from(64));
        }
        [cmd, path] if cmd == "inspect" => {
            let report = inspect(Path::new(path))?;
            let header = report.volume.header;
            print!("volume=");
            for b in header.volume_id {
                print!("{b:02x}");
            }
            println!(
                " blocks={} headers={:?}",
                header.geometry.blocks(),
                report.volume.redundancy
            );
            println!(
                "catalog={:?} metadata={:?}",
                report.layout.catalog_format(),
                report.layout.metadata_range()
            );
            println!("metadata_generation={}", report.metadata_generation);
            match report.state {
                JournalState::Clean { sequence } => println!("clean sequence={sequence}"),
                JournalState::Committed { sequence, count } => {
                    println!("recovery required sequence={sequence} images={count}")
                }
                JournalState::ReopenRequired { .. } => {
                    return Err(io::Error::other("inspection interrupted"));
                }
            }
            println!(
                "inodes={} free_blocks={}",
                report.inodes, report.free_blocks
            );
        }
        [cmd, path, dir, options @ ..] if cmd == "mount" => {
            let mode = match options {
                [] => CacheMode::WriteThrough,
                [flag] if flag == "--writeback" => CacheMode::Writeback,
                _ => return Err(usage()),
            };
            mount(Path::new(path), Path::new(dir), mode)?;
        }
        _ => return Err(usage()),
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match run() {
        Ok(status) => status,
        Err(e) => {
            eprintln!("astrafs-linux: {e}");
            ExitCode::FAILURE
        }
    }
}

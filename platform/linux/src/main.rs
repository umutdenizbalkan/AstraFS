// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![forbid(unsafe_code)]

mod repair;

use astrafs_core::{
    Redundancy,
    journal::{CheckFailure, JournalState},
};
use astrafs_linux::{
    CacheMode, FsckError, format, format_grouped, format_incremental, format_paged, fsck_volume,
    inspect_volume, mount, mount_group, mount_groups,
};
use std::{
    env,
    fs::File,
    io::{self, Read, Write},
    path::Path,
    process::ExitCode,
};

const USAGE: &str =
    "usage: astrafs-linux format IMAGE BLOCKS [--paged | --incremental | --groups COUNT]
       astrafs-linux inspect IMAGE
       astrafs-linux fsck IMAGE
       astrafs-linux repair COPY --header [--apply]
       astrafs-linux repair COPY (--replay | --catalog) [--group ID] [--apply]
         Preview by default. --apply changes the supplied offline copy in place.
       astrafs-linux mount IMAGE EMPTY_DIRECTORY [--group ID] [--writeback]
       astrafs-linux mount-groups IMAGE ID DIRECTORY ID DIRECTORY [ID DIRECTORY ...] [--writeback]
unmount each root with fusermount3 -u DIRECTORY";

fn check_failure(err: FsckError) -> io::Result<ExitCode> {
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
            if let Some(group) = e.group {
                write!(out, " group={group}")?;
            }
            if let Some(block) = e.block {
                write!(out, " block={block}")?;
            }
            writeln!(out, " cause={:?}", e.source)?;
        }
    }
    Ok(ExitCode::from(code))
}

fn check(path: &Path) -> io::Result<ExitCode> {
    let reports = match fsck_volume(path) {
        Ok(report) => report,
        Err(err) => return check_failure(err),
    };
    let info = reports
        .first()
        .ok_or_else(|| io::Error::other("empty volume report"))?
        .inspection;
    let pending = reports
        .iter()
        .any(|r| matches!(r.inspection.state, JournalState::Committed { .. }));
    let degraded = matches!(info.volume.redundancy, Redundancy::Degraded(_));
    let (status, code) = match (pending, degraded) {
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
    if reports.len() > 1 {
        let allocated: u64 = reports.iter().map(|r| r.accounting.allocated_blocks).sum();
        let free: u64 = reports.iter().map(|r| r.inspection.free_blocks).sum();
        writeln!(
            out,
            "groups={} total_reserved={} total_allocated={allocated} total_free={free}",
            reports.len(),
            header.geometry.blocks() - allocated - free
        )?;
    }
    for report in reports {
        print_group(&mut out, report)?;
    }
    out.flush()?;
    Ok(ExitCode::from(code))
}

fn print_group(out: &mut impl Write, report: astrafs_core::journal::CheckReport) -> io::Result<()> {
    let info = report.inspection;
    let (sequence, pending) = match info.state {
        JournalState::Clean { sequence } => (sequence, 0),
        JournalState::Committed { sequence, count } => (sequence, count),
        JournalState::ReopenRequired { .. } => return Err(io::Error::other("check interrupted")),
    };
    let mut start = 0;
    if let Some(group) = info.layout.group() {
        start = group.range().start;
        writeln!(
            out,
            "group={} range={:?} data={:?}",
            group.id(),
            group.range(),
            group.data_range()
        )?;
    }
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
        info.layout.data_range().start - start,
        a.allocated_blocks,
        info.free_blocks,
        a.mappings,
        a.free_runs
    )
}

fn run() -> io::Result<ExitCode> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let usage = || io::Error::new(io::ErrorKind::InvalidInput, USAGE);
    match args.as_slice() {
        [cmd] if cmd == "--help" => println!("{USAGE}"),
        [cmd, path, count, options @ ..] if cmd == "format" => {
            let blocks = count
                .to_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(usage)?;
            let mut id = [0; 16];
            File::open("/dev/urandom")?.read_exact(&mut id)?;
            let path = Path::new(path);
            match options {
                [] => format(path, blocks, id),
                [flag] if flag == "--paged" => format_paged(path, blocks, id),
                [flag] if flag == "--incremental" => format_incremental(path, blocks, id),
                [flag, n] if flag == "--groups" => format_grouped(
                    path,
                    blocks,
                    id,
                    n.to_str().and_then(|v| v.parse().ok()).ok_or_else(usage)?,
                ),
                _ => return Err(usage()),
            }?;
            println!("Created {blocks} blocks");
        }
        [cmd, args @ ..] if cmd == "repair" => {
            return repair::run(args).or_else(|e| {
                eprintln!("status=io_error output={e} Recheck the copy before reuse.");
                Ok(ExitCode::from(32))
            });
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
            for report in inspect_volume(Path::new(path))? {
                if let Some(g) = report.layout.group() {
                    println!(
                        "group={} range={:?} data={:?}",
                        g.id(),
                        g.range(),
                        g.data_range()
                    );
                }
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
        }
        [cmd, path, args @ ..] if cmd == "mount-groups" => {
            let (pairs, cache) = match args {
                [pairs @ .., flag] if flag == "--writeback" => (pairs, CacheMode::Writeback),
                _ => (args, CacheMode::WriteThrough),
            };
            let (pairs, tail) = pairs.as_chunks::<2>();
            if !tail.is_empty()
                || !(2..=astrafs_core::group::MAX_GROUPS as usize).contains(&pairs.len())
            {
                return Err(usage());
            }
            let mut groups = Vec::with_capacity(pairs.len());
            for [id, dir] in pairs {
                let id = id.to_str().and_then(|n| n.parse().ok()).ok_or_else(usage)?;
                groups.push((id, Path::new(dir)));
            }
            mount_groups(Path::new(path), &groups, cache)?;
        }
        [cmd, path, dir, options @ ..] if cmd == "mount" => {
            let (group, options) = match options {
                [flag, n, rest @ ..] if flag == "--group" => (
                    Some(n.to_str().and_then(|v| v.parse().ok()).ok_or_else(usage)?),
                    rest,
                ),
                _ => (None, options),
            };
            let mode = match options {
                [] => CacheMode::WriteThrough,
                [flag] if flag == "--writeback" => CacheMode::Writeback,
                _ => return Err(usage()),
            };
            match group {
                Some(id) => mount_group(Path::new(path), Path::new(dir), mode, id),
                None => mount(Path::new(path), Path::new(dir), mode),
            }?;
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

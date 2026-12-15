// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Render validated reports for both command names.
use crate::{FsckError, fsck_volume, inspect_volume};
use astrafs_core::{
    Redundancy,
    journal::{CheckFailure, JournalState},
};
use std::{
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

pub(super) fn check_failure(err: FsckError) -> io::Result<ExitCode> {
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

pub(super) fn check(path: &Path) -> io::Result<ExitCode> {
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

pub(super) fn inspect(path: &Path) -> io::Result<()> {
    let reports = inspect_volume(path)?;
    let mut out = io::stdout().lock();
    for report in reports {
        if let Some(g) = report.layout.group() {
            writeln!(
                out,
                "group={} range={:?} data={:?}",
                g.id(),
                g.range(),
                g.data_range()
            )?;
        }
        let header = report.volume.header;
        write!(out, "volume=")?;
        for b in header.volume_id {
            write!(out, "{b:02x}")?;
        }
        writeln!(
            out,
            " blocks={} headers={:?}",
            header.geometry.blocks(),
            report.volume.redundancy
        )?;
        writeln!(
            out,
            "catalog={:?} metadata={:?}",
            report.layout.catalog_format(),
            report.layout.metadata_range()
        )?;
        writeln!(out, "metadata_generation={}", report.metadata_generation)?;
        match report.state {
            JournalState::Clean { sequence } => writeln!(out, "clean sequence={sequence}")?,
            JournalState::Committed { sequence, count } => {
                writeln!(out, "recovery required sequence={sequence} images={count}")?
            }
            JournalState::ReopenRequired { .. } => {
                return Err(io::Error::other("inspection interrupted"));
            }
        }
        writeln!(
            out,
            "inodes={} free_blocks={}",
            report.inodes, report.free_blocks
        )?;
    }
    out.flush()
}

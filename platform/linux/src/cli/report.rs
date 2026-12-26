// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Render validated reports for both command names.
use super::format2;
use crate::{FsckError, fsck_volume, inspect_volume};
use astrafs_core::{
    Redundancy,
    format2::fsck::Options,
    journal::{CheckFailure, CheckReport, JournalState},
};
use std::{
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

// The native CLI and fsck(8) assign different meanings to the same bits.
// Keep the typed diagnosis until the executable selects its exit convention.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Diagnosis {
    Clean,
    Degraded,
    Replay,
    ReplayDegraded,
    Failed(CheckFailure),
}

impl Diagnosis {
    pub(super) const fn native(self) -> (&'static str, u8) {
        match self {
            Self::Clean => ("clean", 0),
            Self::Degraded => ("degraded", 1),
            Self::Replay => ("replay_required", 2),
            Self::ReplayDegraded => ("replay_required_degraded", 3),
            Self::Failed(CheckFailure::Corrupt) => ("corrupt", 4),
            Self::Failed(CheckFailure::Unsupported) => ("unsupported", 8),
            Self::Failed(CheckFailure::ResourceLimit) => ("resource_limit", 16),
            Self::Failed(CheckFailure::Io) => ("io_error", 32),
        }
    }
}

pub(super) fn check_failure(err: FsckError) -> io::Result<ExitCode> {
    failure(err).map(|d| ExitCode::from(d.native().1))
}

pub(super) fn failure(err: FsckError) -> io::Result<Diagnosis> {
    let diagnosis = Diagnosis::Failed(err.kind());
    let status = diagnosis.native().0;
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
    Ok(diagnosis)
}

/// Check an image of any version. `data` is for format 2 only.
pub(super) fn check(path: &Path, data: bool) -> io::Result<ExitCode> {
    let options = Options {
        data,
        ..Options::default()
    };
    let diagnosis = match crate::format2::check(path, options) {
        Ok(None) if data => {
            writeln!(
                io::stderr(),
                "--data needs an image with file digests (format 2)"
            )?;
            return Ok(ExitCode::from(64));
        }
        Ok(None) => render(fsck_volume(path)),
        Ok(Some(checked)) => format2::render(Ok(checked)),
        Err(error) => format2::render(Err(error)),
    }?;
    Ok(ExitCode::from(diagnosis.native().1))
}

pub(super) fn render(result: Result<Vec<CheckReport>, FsckError>) -> io::Result<Diagnosis> {
    let reports = match result {
        Ok(report) => report,
        Err(err) => return failure(err),
    };
    let info = reports
        .first()
        .ok_or_else(|| io::Error::other("empty volume report"))?
        .inspection;
    let pending = reports
        .iter()
        .any(|r| matches!(r.inspection.state, JournalState::Committed { .. }));
    let degraded = matches!(info.volume.redundancy, Redundancy::Degraded(_));
    let diagnosis = match (pending, degraded) {
        (false, false) => Diagnosis::Clean,
        (false, true) => Diagnosis::Degraded,
        (true, false) => Diagnosis::Replay,
        (true, true) => Diagnosis::ReplayDegraded,
    };
    let status = diagnosis.native().0;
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
    Ok(diagnosis)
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

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Reports of the checker and of its summary repair.

use super::report::{Diagnosis, Failure, failure};
use crate::format2::{CheckError, Checked, SummaryError, SummaryRepair};
use astrafs_core::format2::{
    fsck::{
        Code, Contents, Detail, Finding, GroupReport, Options, RepairError, Report, Status,
        header_status,
    },
    header::{Access, CopiesError, Damage, HeaderChoice, VERSION},
    journal::tail::SlotState,
    layout::TailSlot,
};
use std::{
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

const fn diagnosis(status: Status) -> Diagnosis {
    match status {
        Status::Clean => Diagnosis::Clean,
        Status::Degraded => Diagnosis::Degraded,
        Status::ReplayRequired => Diagnosis::Replay,
        Status::ReplayRequiredDegraded => Diagnosis::ReplayDegraded,
        Status::Unsupported => Diagnosis::Failed(Failure::Unsupported),
        Status::Corrupt => Diagnosis::Failed(Failure::Corrupt),
        Status::ResourceLimit => Diagnosis::Failed(Failure::ResourceLimit),
    }
}

/// Check an image. The exit code is that of the native convention.
pub(super) fn check(path: &Path, data: bool) -> io::Result<ExitCode> {
    let options = Options {
        data,
        ..Options::default()
    };
    let diagnosis = render(crate::format2::check(path, options))?;
    Ok(ExitCode::from(diagnosis.native().1))
}

pub(super) fn render(result: Result<Checked, CheckError>) -> io::Result<Diagnosis> {
    let checked = match result {
        Ok(checked) => checked,
        Err(error) => return failed(error),
    };
    let diagnosis = diagnosis(checked.report.status());
    let mut out = io::stdout().lock();
    writeln!(out, "status={} format=2", diagnosis.native().0)?;
    volume(&mut out, &checked)?;
    contents(&mut out, &checked.report)?;
    for finding in &checked.findings {
        print(&mut out, finding)?;
    }
    if checked.report.omitted != 0 {
        writeln!(out, "omitted_findings={}", checked.report.omitted)?;
        for (code, count) in checked.report.counts.iter() {
            writeln!(out, "count code={} findings={count}", code.name())?;
        }
    }
    for report in &checked.groups {
        group(&mut out, report)?;
    }
    out.flush()?;
    Ok(diagnosis)
}

fn failed(error: CheckError) -> io::Result<Diagnosis> {
    let (failure_kind, text) = match error {
        CheckError::Image(e) => return failure(e),
        // Neither of these two is a damaged volume of format 2.
        CheckError::Header(CopiesError::OtherVersion { found }) => (
            Failure::Unsupported,
            format!("version={found} supported={VERSION}"),
        ),
        CheckError::Header(CopiesError::NoValidCopy([Damage::Blank, Damage::Blank])) => {
            (Failure::Corrupt, "cause=blank_image".into())
        }
        CheckError::Header(e) => {
            let kind = match header_status(&e) {
                Status::Unsupported => Failure::Unsupported,
                _ => Failure::Corrupt,
            };
            (kind, format!("format=2 header={e:?}"))
        }
        CheckError::Geometry(e) => (Failure::Corrupt, format!("format=2 geometry={e:?}")),
        CheckError::Memory => (Failure::ResourceLimit, "format=2 cause=memory".into()),
        CheckError::Read(e) => (
            Failure::Io,
            format!(
                "format=2 group={} block={} cause={:?}",
                e.group, e.block, e.error
            ),
        ),
    };
    let diagnosis = Diagnosis::Failed(failure_kind);
    let status = diagnosis.native().0;
    writeln!(io::stderr(), "status={status} {text}")?;
    Ok(diagnosis)
}

fn volume(out: &mut impl Write, checked: &Checked) -> io::Result<()> {
    let decoded = checked.choice.decoded();
    let header = &decoded.header;
    write!(out, "volume=")?;
    for byte in header.volume_id {
        write!(out, "{byte:02x}")?;
    }
    let headers = match checked.choice {
        HeaderChoice::Both(_) => "both",
        HeaderChoice::Degraded { copy: 0, .. } => "primary",
        HeaderChoice::Degraded { .. } => "secondary",
    };
    let access = match decoded.access {
        Access::ReadWrite => "read_write",
        Access::ReadOnly { .. } => "read_only",
    };
    writeln!(
        out,
        " blocks={} groups={} headers={headers} access={access}",
        header.blocks, header.groups
    )
}

/// What the check knows about file contents. The status does not say it.
fn contents(out: &mut impl Write, report: &Report) -> io::Result<()> {
    let state = match report.contents {
        Contents::NotRequested => "not_requested",
        Contents::NoDigests => "unverifiable",
        Contents::Incomplete => "incomplete",
        Contents::Complete => "compared",
    };
    writeln!(
        out,
        "data={state} written_blocks={} compared_blocks={} mismatched_blocks={}",
        report.written,
        report.digests,
        report.counts.of(Code::Digest)
    )
}

fn print(out: &mut impl Write, finding: &Finding) -> io::Result<()> {
    write!(out, "finding={}", finding.code.name())?;
    if let Some(group) = finding.group {
        write!(out, " group={group}")?;
    }
    if let Some(block) = finding.block {
        write!(out, " block={block}")?;
    }
    if let Some(inode) = finding.inode {
        write!(out, " inode={inode}")?;
    }
    match finding.detail {
        Detail::None => {}
        Detail::Count { stored, found } => write!(out, " stored={stored} found={found}")?,
        Detail::Blocks(blocks) => write!(out, " blocks={blocks}")?,
        Detail::Entry { key, target } => write!(out, " key={key:#x} target={target}")?,
        Detail::Bits(bits) => write!(out, " bits={bits:#x}")?,
        Detail::Error(e) => write!(out, " cause={e:?}")?,
        Detail::Header(e) => write!(out, " cause={e:?}")?,
        Detail::Refusal(e) => write!(out, " cause={e:?}")?,
        Detail::Data(e) => write!(out, " logical={}", e.logical)?,
        Detail::Digest { logical, error } => write!(out, " logical={logical} cause={error:?}")?,
        Detail::Part(e) => write!(out, " part={e:?}")?,
        Detail::Shortage(e) => write!(out, " memory={e:?}")?,
    }
    writeln!(out)
}

fn group(out: &mut impl Write, report: &GroupReport) -> io::Result<()> {
    let group = &report.group;
    writeln!(
        out,
        "group={} range={}..{} data_start={}",
        group.id(),
        group.start(),
        group.end(),
        group.data_start()
    )?;
    for (slot, state) in TailSlot::ALL.into_iter().zip(&report.tails) {
        write!(out, "tail={}", group.tail_address(slot))?;
        let (name, tail) = match state {
            SlotState::Blank => ("blank", None),
            SlotState::Invalid(_) => ("invalid", None),
            SlotState::CleanContradiction { tail, .. } => ("contradictory", Some(*tail)),
            SlotState::Valid(tail) => ("valid", Some(**tail)),
        };
        write!(out, " state={name}")?;
        if let Some(t) = tail {
            write!(
                out,
                " k={} c={} epoch={} floor={} flags={} selected={}",
                t.k,
                t.c,
                t.epoch,
                t.floor,
                t.flags,
                report.tail == Some(t)
            )?;
        }
        writeln!(out)?;
    }
    write!(
        out,
        "sequence={} pending_transactions={} pending_images={}",
        report.newest, report.transactions, report.images
    )?;
    if let Some((sequence, cause)) = &report.discarded {
        write!(out, " discarded={sequence} cause={cause:?}")?;
    }
    writeln!(out)?;
    writeln!(
        out,
        "inodes={} directories={} files={} entries={} orphans={}",
        report.inodes, report.directories, report.files, report.entries, report.orphans
    )?;
    writeln!(
        out,
        "tree_blocks={} data_blocks={} free_blocks={} mappings={} digests={} reads={}",
        report.tree_blocks,
        report.data_blocks,
        report.free_blocks,
        report.items,
        report.digests,
        report.reads
    )
}

pub(super) fn repair(
    result: Result<SummaryRepair, SummaryError>,
    apply: bool,
) -> io::Result<ExitCode> {
    let done = match result {
        Ok(done) => done,
        Err(error) => {
            // A refusal comes before the first write.
            if apply
                && matches!(
                    error,
                    SummaryError::Repair(
                        RepairError::Changed(_)
                            | RepairError::Io { .. }
                            | RepairError::Flush(_)
                            | RepairError::Recheck(_)
                            | RepairError::Verification
                    )
                )
            {
                writeln!(
                    io::stderr(),
                    "Repair failed. Recheck the copy before reuse. Writes may have persisted."
                )?;
            }
            return refused(error);
        }
    };
    let status = match done.blocks.len() {
        0 => "unchanged",
        _ if done.repair.applied => "applied",
        _ => "planned",
    };
    let mode = if apply { "apply" } else { "preview" };
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "status={status} mode={mode} action=summaries format=2 blocks={}",
        done.blocks.len()
    )?;
    for (group, block) in &done.blocks {
        writeln!(out, "summary={block} group={group}")?;
    }
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}

fn refused(error: SummaryError) -> io::Result<ExitCode> {
    let mut out = io::stderr();
    match error {
        SummaryError::Check(e) => return failed(e).map(|d| ExitCode::from(d.native().1)),
        SummaryError::Repair(RepairError::Read(e) | RepairError::Recheck(e)) => {
            return failed(CheckError::Read(e)).map(|d| ExitCode::from(d.native().1));
        }
        SummaryError::Repair(RepairError::Refused(reason)) => {
            writeln!(out, "status=refused reason={reason:?}")?;
            return Ok(ExitCode::from(4));
        }
        SummaryError::Repair(RepairError::Verification) => {
            writeln!(out, "status=verification_failed")?;
        }
        SummaryError::Repair(e) => writeln!(out, "status=io_error repair={e:?}")?,
    }
    Ok(ExitCode::from(32))
}

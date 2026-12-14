// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Command-line boundary for one explicit offline repair.
use super::{USAGE, check_failure};
use astrafs_core::{
    Redundancy,
    journal::repair::{Action, Change},
};
use astrafs_linux::{RepairError, apply_repair, preview_repair};
use std::{
    ffi::OsString,
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

fn parse(args: &[OsString]) -> Option<(&Path, Action, bool)> {
    let [path, option, tail @ ..] = args else {
        return None;
    };
    if path.as_encoded_bytes().starts_with(b"-") {
        return None;
    }
    let (args, apply) = match tail {
        [rest @ .., flag] if flag == "--apply" => (rest, true),
        _ => (tail, false),
    };
    let group = match args {
        [] => None,
        [flag, id] if flag == "--group" => Some(id.to_str()?.parse().ok()?),
        _ => return None,
    };
    let action = match option.to_str()? {
        "--header" if group.is_none() => Action::Header,
        "--replay" => Action::Replay { group },
        "--catalog" => Action::Catalog { group },
        _ => return None,
    };
    Some((Path::new(path), action, apply))
}

pub(super) fn run(args: &[OsString]) -> io::Result<ExitCode> {
    let Some((path, action, apply)) = parse(args) else {
        writeln!(io::stderr(), "{USAGE}")?;
        return Ok(ExitCode::from(64));
    };
    let (name, group) = match action {
        Action::Header => ("header", None),
        Action::Replay { group } => ("replay", group),
        Action::Catalog { group } => ("catalog", group),
    };
    let (mode, result) = if apply {
        ("apply", apply_repair(path, action))
    } else {
        ("preview", preview_repair(path, action))
    };
    let report = match result {
        Ok(r) => r,
        Err(err) => {
            if apply {
                writeln!(
                    io::stderr(),
                    "Repair failed. Recheck the copy before reuse. Writes may have persisted."
                )?;
            }
            return failure(err);
        }
    };
    let status = match report.change {
        Change::Unchanged => "unchanged",
        _ if apply => "applied",
        _ => "planned",
    };
    let mut out = io::stdout().lock();
    write!(out, "status={status} mode={mode} action={name}")?;
    if let Some(id) = group {
        write!(out, " group={id}")?;
    }
    match report.change {
        Change::Unchanged => {}
        Change::Header { source, target } | Change::Catalog { source, target } => {
            write!(out, " source={source} target={target}")?;
        }
        Change::Replay {
            sequence,
            images,
            checkpoint,
        } => {
            write!(
                out,
                " sequence={sequence} images={images} checkpoint={checkpoint}"
            )?;
        }
    }
    write!(out, " volume=")?;
    for byte in report.volume.header.volume_id {
        write!(out, "{byte:02x}")?;
    }
    writeln!(
        out,
        " degraded={} pending_groups={} torn_controls={}",
        matches!(report.volume.redundancy, Redundancy::Degraded(_)),
        report.pending_groups,
        report.torn_controls
    )?;
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}

fn failure(error: RepairError) -> io::Result<ExitCode> {
    let mut out = io::stderr();
    match error {
        RepairError::Diagnosis(err) => return check_failure(err),
        RepairError::Refused(reason) => {
            writeln!(out, "status=refused reason={reason:?}")?;
            return Ok(ExitCode::from(4));
        }
        RepairError::Io(e) => writeln!(out, "status=io_error repair={e}")?,
        RepairError::VerificationFailed { block } => {
            write!(out, "status=verification_failed")?;
            if let Some(n) = block {
                write!(out, " block={n}")?;
            }
            writeln!(out)?;
        }
    }
    Ok(ExitCode::from(32))
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The command line. All storage access goes through the Linux image and mount APIs.
mod experimental;
mod format2;
mod helpers;
pub use helpers::{fsck_helper, mkfs_helper};
mod report;

use std::{
    env,
    ffi::OsString,
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

const COMMANDS: &[(&str, &str)] = &[
    (
        "format",
        "astrafs format IMAGE BLOCKS --experimental-format2 [--groups COUNT] [--journal BLOCKS]
                 [--no-integrity | --experimental-digests | --experimental-data-check]
    Create a new regular image in 4096-byte blocks. Never overwrite an existing path.
    The format is not frozen: a later version may not read the image. So the option
    --experimental-format2 is required.
    --no-integrity creates it without file digests. For now that is also the default.
    The other two add digests, the second with one-flush commits. An image keeps its mode.",
    ),
    (
        "check",
        "astrafs check IMAGE [--data]
    Check every group offline, read-only. Never replay or repair.
    --data also compares each written file block with its digest.
    An image without digests has nothing to compare. The line data= says how far this went.
    Data of pending one-flush commits is verified with and without it: finding=journal_data.",
    ),
    (
        "repair",
        "astrafs repair COPY --summaries [--apply]
    Preview the repair on an independent offline copy. Only a final --apply writes.",
    ),
    (
        "mount",
        "astrafs mount IMAGE EMPTY_DIRECTORY [--group ID] --experimental-format2 [OPTIONS]
  astrafs mount IMAGE --groups ID DIRECTORY [ID DIRECTORY ...] --experimental-format2 [OPTIONS]
    OPTIONS: [--cache-mib N] [--open-files N] [--inode-state N] [--pinned-blocks N]
             [--held-extents N] [--threads N] [--idle-checkpoint SECONDS] [--stats]
    Mount through FUSE. May replay. The format is not frozen, so the option
    --experimental-format2 is required. The limits hold for each group.
    Unmount each root with fusermount3 -u DIRECTORY.",
    ),
];

enum Command<'a> {
    Format(&'a Path, u64, crate::format2::Format2),
    Check(&'a Path, bool),
    Summaries(&'a Path, bool),
    Mount(
        &'a Path,
        experimental::Roots<'a>,
        crate::format2::MountLimits,
    ),
}

fn help(mut out: impl Write, topic: Option<&str>) -> io::Result<()> {
    writeln!(out, "AstraFS for private Linux test images only")?;
    for &(name, usage) in COMMANDS {
        if topic.is_none_or(|t| t == name) {
            writeln!(out, "  {usage}")?;
        }
    }
    Ok(())
}

fn path(s: &OsString) -> Option<&Path> {
    if s.is_empty() || s.as_encoded_bytes().starts_with(b"-") {
        return None;
    }
    Some(Path::new(s))
}

/// Parse every argument before consulting randomness or opening a path. An option that is
/// not known, and a `format` or `mount` without the opt-in, are wrong usage.
fn parse(args: &[OsString]) -> Option<Command<'_>> {
    let [command, image, tail @ ..] = args else {
        return None;
    };
    let image = path(image)?;
    match (command.to_str()?, tail) {
        ("format", options) => experimental::format(image, options),
        ("mount", options) => experimental::mount(image, options),
        ("check", []) => Some(Command::Check(image, false)),
        ("check", [flag]) if flag == "--data" => Some(Command::Check(image, true)),
        ("repair", [flag]) if flag == "--summaries" => Some(Command::Summaries(image, false)),
        ("repair", [flag, apply]) if flag == "--summaries" && apply == "--apply" => {
            Some(Command::Summaries(image, true))
        }
        _ => None,
    }
}

fn dispatch(args: &[OsString]) -> io::Result<ExitCode> {
    let is_help = |s: &OsString| s == "--help" || s == "-h";
    let topic = args.first().and_then(|s| s.to_str());
    match args {
        [word, dir] if word == crate::format2::LOOK_AT => {
            // The start of a mount runs this. It is no command for people.
            return Ok(ExitCode::from(crate::format2::look_at(Path::new(dir))));
        }
        [flag] if is_help(flag) => help(io::stdout().lock(), None)?,
        [_, flag] if is_help(flag) && COMMANDS.iter().any(|(name, _)| Some(*name) == topic) => {
            help(io::stdout().lock(), topic)?;
        }
        _ => {
            if let Some(command) = parse(args) {
                return command.execute();
            }
            help(io::stderr().lock(), None)?;
            return Ok(ExitCode::from(64));
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Run `astrafs` with the process arguments and streams.
pub fn run() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match dispatch(&args) {
        Ok(code) => code,
        Err(e) => {
            let _ = writeln!(io::stderr(), "astrafs: {e}");
            ExitCode::FAILURE
        }
    }
}

impl Command<'_> {
    fn execute(self) -> io::Result<ExitCode> {
        match self {
            Self::Check(path, data) => {
                return format2::check(path, data).or_else(|e| {
                    let _ = writeln!(io::stderr(), "status=io_error output={e}");
                    Ok(ExitCode::from(32))
                });
            }
            Self::Summaries(path, apply) => {
                return format2::repair(crate::format2::repair_summaries(path, apply), apply)
                    .or_else(|e| {
                        let _ = writeln!(
                            io::stderr(),
                            "status=io_error output={e} Recheck the copy before reuse."
                        );
                        Ok(ExitCode::from(32))
                    });
            }
            Self::Format(path, blocks, options) => {
                writeln!(io::stderr(), "astrafs: {}", crate::format2::WARNING)?;
                crate::format2::format(path, blocks, &options)?;
                writeln!(io::stdout(), "Created {blocks} blocks, format 2")?;
            }
            Self::Mount(image, roots, limits) => {
                writeln!(io::stderr(), "astrafs: {}", crate::format2::WARNING)?;
                crate::format2::mount(image, &roots, &limits)?;
            }
        }
        Ok(ExitCode::SUCCESS)
    }
}

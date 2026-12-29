// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Shared command boundary. Each executable selects its grammar explicitly.
//! All storage access goes through the Linux image and mount APIs.
mod experimental;
mod format2;
mod helpers;
pub use helpers::{fsck_helper, mkfs_helper};
mod repair;
mod report;

use crate::{
    CacheMode, format, format_grouped, format_incremental, format_paged, mount, mount_group,
    mount_groups,
};
use astrafs_core::{group::MAX_GROUPS, journal::repair::Action};
use std::{
    env,
    ffi::OsString,
    fs::File,
    io::{self, Read, Write},
    path::Path,
    process::ExitCode,
};

const LEGACY_USAGE: &str =
    "usage: astrafs-linux format IMAGE BLOCKS [--paged | --incremental | --groups COUNT]
       astrafs-linux inspect IMAGE
       astrafs-linux fsck IMAGE
       astrafs-linux repair COPY --header [--apply]
       astrafs-linux repair COPY (--replay | --catalog) [--group ID] [--apply]
         Preview by default. --apply changes the supplied offline copy in place.
       astrafs-linux mount IMAGE EMPTY_DIRECTORY [--group ID] [--writeback]
       astrafs-linux mount-groups IMAGE ID DIRECTORY ID DIRECTORY [ID DIRECTORY ...] [--writeback]
unmount each root with fusermount3 -u DIRECTORY";

const COMMANDS: &[(&str, &str)] = &[
    (
        "format",
        "astrafs format IMAGE BLOCKS [--paged | --incremental | --groups COUNT]
  astrafs format IMAGE BLOCKS --experimental-format2 [--groups COUNT] [--journal BLOCKS]
                 [--no-integrity | --experimental-digests | --experimental-data-check]
    Create a new regular image in 4096-byte blocks. Never overwrite an existing path.
    Format 2 is not frozen: a later version may not read the image.
    --no-integrity creates it without file digests. For now that is also the default.
    The other two add digests, the second with one-flush commits. An image keeps its mode.",
    ),
    (
        "inspect",
        "astrafs inspect IMAGE
    Inspect all groups offline without replay.",
    ),
    (
        "check",
        "astrafs check IMAGE [--data]
    Check every group offline, read-only. Never replay or repair.
    --data also compares each written file block with its digest, for format 2 only.
    An image without digests has nothing to compare. The line data= says how far this went.
    Data of pending one-flush commits is verified with and without it: finding=journal_data.",
    ),
    (
        "repair",
        "astrafs repair COPY --header [--apply]
  astrafs repair COPY (--replay | --catalog) [--group ID] [--apply]
  astrafs repair COPY --summaries [--apply]    (format 2 only)
    Preview one action on an independent offline copy. Only a final --apply writes.",
    ),
    (
        "mount",
        "astrafs mount IMAGE EMPTY_DIRECTORY [--group ID] [--writeback]
  astrafs mount IMAGE --groups ID DIRECTORY ID DIRECTORY [ID DIRECTORY ...] [--writeback]
  astrafs mount IMAGE ... --experimental-format2 [--cache-mib N] [--open-files N]
                [--inode-state N] [--pinned-blocks N] [--held-extents N]
                [--threads N] [--idle-checkpoint SECONDS] [--stats]
    Mount through FUSE. May replay. Writeback is experimental.
    A format 2 image needs its option. The limits hold for each group.
    Unmount each root with fusermount3 -u DIRECTORY.",
    ),
];

/// Select a stable command spelling independently of `argv[0]`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Program {
    /// Primary image CLI with check and mount --groups.
    Astrafs,
    /// Existing astrafs-linux syntax, diagnostics and exit codes.
    Legacy,
}

enum Layout {
    Compact,
    Paged,
    Incremental,
    Groups(u32),
}

impl Layout {
    fn parse(options: &[OsString]) -> Option<Self> {
        match options {
            [] => Some(Self::Compact),
            [f] if f == "--paged" => Some(Self::Paged),
            [f] if f == "--incremental" => Some(Self::Incremental),
            [f, n] if f == "--groups" => Some(Self::Groups(n.to_str()?.parse().ok()?)),
            _ => None,
        }
    }
}

enum Command<'a> {
    Format(&'a Path, u64, Layout),
    Inspect(&'a Path),
    Check(&'a Path, bool),
    Repair(&'a Path, Action, bool),
    Summaries(&'a Path, bool),
    Mount(&'a Path, &'a Path, Option<u32>, CacheMode),
    Groups(&'a Path, Vec<(u32, &'a Path)>, CacheMode),
    Format2(&'a Path, u64, crate::format2::Format2),
    Mount2(
        &'a Path,
        experimental::Roots<'a>,
        crate::format2::MountLimits,
    ),
}

fn cache(args: &[OsString]) -> (&[OsString], CacheMode) {
    match args {
        [rest @ .., flag] if flag == "--writeback" => (rest, CacheMode::Writeback),
        _ => (args, CacheMode::WriteThrough),
    }
}

impl Program {
    fn help(self, mut out: impl Write, topic: Option<&str>) -> io::Result<()> {
        if self == Self::Legacy {
            return writeln!(out, "{LEGACY_USAGE}");
        }
        writeln!(out, "AstraFS for private Linux test images only")?;
        for &(name, usage) in COMMANDS {
            if topic.is_none_or(|t| t == name) {
                writeln!(out, "  {usage}")?;
            }
        }
        Ok(())
    }

    fn path(self, s: &OsString) -> Option<&Path> {
        // Keep historical positional path handling for the compatibility tool.
        if self == Self::Astrafs && (s.is_empty() || s.as_encoded_bytes().starts_with(b"-")) {
            return None;
        }
        Some(Path::new(s))
    }

    fn groups<'a>(self, image: &'a Path, args: &'a [OsString]) -> Option<Command<'a>> {
        let (args, mode) = cache(args);
        let (pairs, tail) = args.as_chunks::<2>();
        if !tail.is_empty() || !(2..=MAX_GROUPS as usize).contains(&pairs.len()) {
            return None;
        }
        let mut roots = Vec::with_capacity(pairs.len());
        for [id, dir] in pairs {
            roots.push((id.to_str()?.parse().ok()?, self.path(dir)?));
        }
        Some(Command::Groups(image, roots, mode))
    }

    // Parse every argument before consulting randomness or opening a path.
    fn parse<'a>(self, args: &'a [OsString]) -> Option<Command<'a>> {
        let [cmd, path, tail @ ..] = args else {
            return None;
        };
        let image = self.path(path)?;
        if self == Self::Astrafs
            && let Some(command) = experimental::parse(self, cmd, image, tail)
        {
            return command;
        }
        match (cmd.to_str()?, tail) {
            ("format", [n, options @ ..]) => {
                let blocks = n.to_str()?.parse().ok()?;
                let layout = Layout::parse(options)?;
                Some(Command::Format(image, blocks, layout))
            }
            ("inspect", []) => Some(Command::Inspect(image)),
            ("check", []) if self == Self::Astrafs => Some(Command::Check(image, false)),
            ("check", [f]) if self == Self::Astrafs && f == "--data" => {
                Some(Command::Check(image, true))
            }
            ("fsck", []) if self == Self::Legacy && !path.as_encoded_bytes().starts_with(b"-") => {
                Some(Command::Check(image, false))
            }
            ("repair", [f, opts @ ..]) if self == Self::Astrafs && f == "--summaries" => match opts
            {
                [] => Some(Command::Summaries(image, false)),
                [flag] if flag == "--apply" => Some(Command::Summaries(image, true)),
                _ => None,
            },
            ("repair", opts) if !path.as_encoded_bytes().starts_with(b"-") => {
                let (action, apply) = repair::parse(opts)?;
                Some(Command::Repair(image, action, apply))
            }
            ("mount-groups", args) if self == Self::Legacy => self.groups(image, args),
            ("mount", [f, pairs @ ..]) if self == Self::Astrafs && f == "--groups" => {
                self.groups(image, pairs)
            }
            ("mount", [dir, options @ ..]) => {
                let (opts, mode) = cache(options);
                let group = match opts {
                    [] => None,
                    [f, id] if f == "--group" => Some(id.to_str()?.parse().ok()?),
                    _ => return None,
                };
                Some(Command::Mount(image, self.path(dir)?, group, mode))
            }
            _ => None,
        }
    }

    fn dispatch(self, args: &[OsString]) -> io::Result<ExitCode> {
        let is_help = |s: &OsString| s == "--help" || (self == Self::Astrafs && s == "-h");
        let topic = args.first().and_then(|s| s.to_str());
        match args {
            [word, dir] if self == Self::Astrafs && word == crate::format2::LOOK_AT => {
                // The start of a format 2 mount runs this. It is no command for people.
                return Ok(ExitCode::from(crate::format2::look_at(Path::new(dir))));
            }
            [flag] if is_help(flag) => self.help(io::stdout().lock(), None)?,
            [_, flag]
                if self == Self::Astrafs
                    && is_help(flag)
                    && COMMANDS.iter().any(|(name, _)| Some(*name) == topic) =>
            {
                self.help(io::stdout().lock(), topic)?;
            }
            _ => match self.parse(args) {
                Some(command) => return command.execute(),
                None if self == Self::Legacy && !matches!(topic, Some("fsck" | "repair")) => {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, LEGACY_USAGE));
                }
                None => {
                    self.help(io::stderr().lock(), None)?;
                    return Ok(ExitCode::from(64));
                }
            },
        }
        Ok(ExitCode::SUCCESS)
    }

    /// Run the selected executable using the process arguments and streams.
    pub fn run(self) -> ExitCode {
        let args: Vec<_> = env::args_os().skip(1).collect();
        match self.dispatch(&args) {
            Ok(code) => code,
            Err(e) => {
                let name = if self == Self::Astrafs {
                    "astrafs"
                } else {
                    "astrafs-linux"
                };
                let _ = writeln!(io::stderr(), "{name}: {e}");
                ExitCode::FAILURE
            }
        }
    }
}

impl Command<'_> {
    fn execute(self) -> io::Result<ExitCode> {
        match self {
            Self::Format(path, blocks, layout) => {
                let mut id = [0; 16];
                File::open("/dev/urandom")?.read_exact(&mut id)?;
                match layout {
                    Layout::Compact => format(path, blocks, id),
                    Layout::Paged => format_paged(path, blocks, id),
                    Layout::Incremental => format_incremental(path, blocks, id),
                    Layout::Groups(count) => format_grouped(path, blocks, id, count),
                }?;
                writeln!(io::stdout(), "Created {blocks} blocks")?;
            }
            Self::Inspect(path) => report::inspect(path)?,
            Self::Check(path, data) => {
                return report::check(path, data).or_else(|e| {
                    let _ = writeln!(io::stderr(), "status=io_error output={e}");
                    Ok(ExitCode::from(32))
                });
            }
            Self::Repair(path, action, apply) => {
                return repair::run(path, action, apply).or_else(|e| {
                    let _ = writeln!(
                        io::stderr(),
                        "status=io_error output={e} Recheck the copy before reuse."
                    );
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
            Self::Format2(path, blocks, options) => {
                writeln!(io::stderr(), "astrafs: {}", crate::format2::WARNING)?;
                crate::format2::format(path, blocks, &options)?;
                writeln!(io::stdout(), "Created {blocks} blocks, format 2")?;
            }
            Self::Mount2(image, roots, limits) => {
                writeln!(io::stderr(), "astrafs: {}", crate::format2::WARNING)?;
                crate::format2::mount(image, &roots, &limits)?;
            }
            Self::Mount(image, dir, group, mode) => match group {
                Some(id) => mount_group(image, dir, mode, id),
                None => mount(image, dir, mode),
            }?,
            Self::Groups(image, roots, mode) => mount_groups(image, &roots, mode)?,
        }
        Ok(ExitCode::SUCCESS)
    }
}

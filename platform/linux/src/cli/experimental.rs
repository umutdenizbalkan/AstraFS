// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The options of format 2. They exist only next to the explicit opt-in.

use super::{Command, Program};
use crate::format2::{Format2, MountLimits};
use astrafs_core::{format2::mkfs::Integrity, group::MAX_GROUPS};
use std::{ffi::OsString, path::Path, str::FromStr, time::Duration};

const OPT_IN: &str = "--experimental-format2";

/// Group and directory of each root. No group stands for the only one.
pub(super) type Roots<'a> = Vec<(Option<u32>, &'a Path)>;

/// `None` if the opt-in is not there: the older grammar decides then. `Some(None)`
/// is a wrong use of it.
pub(super) fn parse<'a>(
    program: Program,
    command: &OsString,
    image: &'a Path,
    tail: &'a [OsString],
) -> Option<Option<Command<'a>>> {
    let at = tail.iter().position(|s| s == OPT_IN)?;
    let (before, after) = (&tail[..at], &tail[at + 1..]);
    Some(match command.to_str() {
        Some("format") => format(image, before, after),
        Some("mount") => mount(program, image, before, after),
        _ => None,
    })
}

fn number<T: FromStr>(text: Option<&OsString>) -> Option<T> {
    text?.to_str()?.parse().ok()
}

/// The same for `mkfs.astrafs`, whose options come before the image.
pub(super) fn format_helper<'a>(
    image: &'a Path,
    blocks: &OsString,
    options: &[OsString],
) -> Option<Option<Command<'a>>> {
    let at = options.iter().position(|s| s == OPT_IN)?;
    let blocks = std::slice::from_ref(blocks);
    Some(match &options[..at] {
        [] => format(image, blocks, &options[1..]),
        _ => None,
    })
}

fn format<'a>(image: &'a Path, before: &[OsString], after: &[OsString]) -> Option<Command<'a>> {
    let [blocks] = before else { return None };
    let blocks = number(Some(blocks))?;
    let mut options = Format2::default();
    // One of these flags at most, in any order. Nothing is opened before all of them are read.
    let mut integrity = None;
    let mut args = after.iter();
    while let Some(arg) = args.next() {
        match arg.to_str()? {
            "--groups" => options.groups = number(args.next())?,
            "--journal" => options.journal = number(args.next())?,
            flag @ ("--no-integrity" | "--experimental-digests" | "--experimental-data-check") => {
                let wanted = match flag {
                    "--no-integrity" => Integrity::Off,
                    _ => Integrity::Experimental {
                        data_check: flag == "--experimental-data-check",
                    },
                };
                if integrity.replace(wanted).is_some() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    options.integrity = integrity.unwrap_or(options.integrity);
    Some(Command::Format2(image, blocks, options))
}

fn mount<'a>(
    program: Program,
    image: &'a Path,
    before: &'a [OsString],
    after: &[OsString],
) -> Option<Command<'a>> {
    let roots = match before {
        [flag, pairs @ ..] if flag == "--groups" => {
            let (pairs, rest) = pairs.as_chunks::<2>();
            if !rest.is_empty() || !(1..=MAX_GROUPS as usize).contains(&pairs.len()) {
                return None;
            }
            let root =
                |[id, dir]: &'a [OsString; 2]| Some((Some(number(Some(id))?), program.path(dir)?));
            pairs.iter().map(root).collect::<Option<Roots<'a>>>()?
        }
        [dir] => vec![(None, program.path(dir)?)],
        [dir, flag, id] if flag == "--group" => {
            vec![(Some(number(Some(id))?), program.path(dir)?)]
        }
        _ => return None,
    };
    let mut limits = MountLimits::default();
    let mut args = after.iter();
    while let Some(arg) = args.next() {
        if arg == "--stats" {
            limits.report = true;
            continue;
        }
        let value = args.next();
        match arg.to_str()? {
            "--cache-mib" => limits.cache_bytes = number::<u64>(value)?.checked_mul(1 << 20)?,
            "--open-files" => limits.open_files = number(value)?,
            "--inode-state" => limits.inode_state = number(value)?,
            "--pinned-blocks" => limits.pinned_blocks = Some(number(value)?),
            "--held-extents" => limits.held_extents = number(value)?,
            "--threads" => limits.threads = number(value)?,
            "--idle-checkpoint" => limits.idle_checkpoint = seconds(value)?,
            _ => return None,
        }
    }
    Some(Command::Mount2(image, roots, limits))
}

/// Whole seconds or a fraction. Zero turns the checkpoint off.
fn seconds(text: Option<&OsString>) -> Option<Duration> {
    Duration::try_from_secs_f64(number(text)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<OsString> {
        line.split_whitespace().map(OsString::from).collect()
    }

    fn parsed(line: &str, check: impl FnOnce(Option<Command<'_>>)) {
        check(Program::Astrafs.parse(&args(line)));
    }

    #[test]
    fn the_opt_in_is_explicit() {
        parsed("format a 9000", |c| {
            assert!(matches!(c, Some(Command::Format(_, 9000, _))));
        });
        parsed("format a 9000 --experimental-format2", |c| {
            let Some(Command::Format2(_, 9000, options)) = c else {
                panic!()
            };
            assert_eq!(options, Format2::default());
            assert_eq!(options.integrity, Integrity::Off);
        });
        let line =
            "format a 9 --experimental-format2 --journal 512 --groups 2 --experimental-data-check";
        parsed(line, |c| {
            let Some(Command::Format2(_, 9, options)) = c else {
                panic!()
            };
            assert_eq!((options.journal, options.groups), (512, 2));
            assert_eq!(
                options.integrity,
                Integrity::Experimental { data_check: true }
            );
        });
        parsed("format a 9 --experimental-format2 --no-integrity", |c| {
            let Some(Command::Format2(_, 9, options)) = c else {
                panic!()
            };
            assert_eq!(options.integrity, Integrity::Off);
        });
        for wrong in [
            "format a 9 --no-integrity",
            "format a 9 --no-integrity --experimental-format2",
            "format a 9 --paged --experimental-format2",
            "format a 9 --experimental-digests",
            "format a 9 --experimental-format2 --experimental-digests --experimental-data-check",
            "format a 9 --experimental-format2 --journal",
            "check a --experimental-format2",
            "mount a d --cache-mib 4",
            "mount a d --experimental-format2 --writeback",
            "mount a d --experimental-format2 --cache-mib x",
            "mount a d --experimental-format2 --idle-checkpoint -1",
            "mount a --groups 1 --experimental-format2",
        ] {
            parsed(wrong, |c| assert!(c.is_none(), "{wrong}"));
        }
        // The older tool knows none of it.
        assert!(
            Program::Legacy
                .parse(&args("mount a d --experimental-format2"))
                .is_none()
        );
    }

    #[test]
    fn mount_limits() {
        parsed("mount a d --experimental-format2", |c| {
            let Some(Command::Mount2(_, roots, limits)) = c else {
                panic!()
            };
            assert_eq!(roots, [(None, Path::new("d"))]);
            assert_eq!(limits, MountLimits::default());
            assert_eq!(limits.idle_checkpoint, Duration::from_secs(5));
        });
        let line = "mount a --groups 2 d 1 e --experimental-format2 --cache-mib 1 --open-files 3 \
                    --inode-state 4 --pinned-blocks 300 --held-extents 9 --stats --threads 2 --idle-checkpoint 0.5";
        parsed(line, |c| {
            let Some(Command::Mount2(_, roots, limits)) = c else {
                panic!()
            };
            assert_eq!(
                roots,
                [(Some(2), Path::new("d")), (Some(1), Path::new("e"))]
            );
            let wanted = MountLimits {
                cache_bytes: 1 << 20,
                open_files: 3,
                inode_state: 4,
                pinned_blocks: Some(300),
                held_extents: 9,
                threads: 2,
                idle_checkpoint: Duration::from_millis(500),
                report: true,
            };
            assert_eq!(limits, wanted);
        });
    }
}

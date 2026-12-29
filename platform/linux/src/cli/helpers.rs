// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Linux helper conventions for private regular images. No repair entry point.
use super::{
    Command, Layout, experimental,
    report::{self, Diagnosis},
};
use crate::{FsckError, ReadOnlyImage, Workspace, checked_image, format2};
use astrafs_core::{
    Block, ReadBlocks,
    format2::fsck::Options,
    journal::{CheckFailure, CheckReport},
};
use nix::sys::{
    signal::{SigSet, SigmaskHow, Signal},
    signalfd::{SfdFlags, SignalFd},
};
use std::{
    env,
    ffi::OsString,
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

const MKFS: &str =
    "usage: mkfs.astrafs [--paged | --incremental | --groups COUNT] [--] IMAGE BLOCKS
       mkfs.astrafs --experimental-format2 [--groups COUNT] [--journal BLOCKS]
           [--no-integrity | --experimental-digests | --experimental-data-check]
           [--] IMAGE BLOCKS
Create a new private regular image. BLOCKS counts 4096-byte blocks.
--no-integrity creates format 2 without file digests. For now that is also the default.
No overwrite, device formatting or automatic sizing.";
const FSCK: &str = "usage: fsck.astrafs [-fv] [-n | -a | -p | -y] [--] IMAGE
Offline diagnosis only. All modes are read-only, including preen and yes.
Use astrafs repair on an independent copy for explicit repair.";
const UNCORRECTED: u8 = 4;
const OPERATIONAL: u8 = 8;
const USAGE: u8 = 16;
const CANCELLED: u8 = 32;

fn info(args: &[OsString], usage: &str, name: &str) -> io::Result<bool> {
    match args {
        [arg] if arg == "--help" || arg == "-h" => writeln!(io::stdout(), "{usage}")?,
        [arg] if arg == "--version" || arg == "-V" => {
            writeln!(io::stdout(), "{name} {}", env!("CARGO_PKG_VERSION"))?
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn format_args(args: &[OsString]) -> Option<Command<'_>> {
    let [opts @ .., image, count] = args else {
        return None;
    };
    let opts = match opts {
        [rest @ .., end] if end == "--" => rest,
        _ if image.as_encoded_bytes().starts_with(b"-") => return None,
        _ => opts,
    };
    if image.is_empty() {
        return None;
    }
    if let Some(command) = experimental::format_helper(Path::new(image), count, opts) {
        return command;
    }
    Some(Command::Format(
        Path::new(image),
        count.to_str()?.parse().ok()?,
        Layout::parse(opts)?,
    ))
}

/// Entry point for the staged mkfs.astrafs executable.
pub fn mkfs_helper() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match info(&args, MKFS, "mkfs.astrafs").and_then(|printed| {
        if printed {
            return Ok(ExitCode::SUCCESS);
        }
        let Some(cmd) = format_args(&args) else {
            writeln!(io::stderr(), "{MKFS}")?;
            return Ok(ExitCode::FAILURE);
        };
        cmd.execute()
    }) {
        Ok(code) => code,
        Err(e) => {
            let _ = writeln!(io::stderr(), "mkfs.astrafs: {e}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    No,
    Preen,
    Yes,
}

fn check_args(args: &[OsString]) -> Option<(&Path, bool)> {
    let [opts @ .., path] = args else { return None };
    let mut mode = None;
    let mut verbose = false;
    let opts = match opts {
        [rest @ .., end] if end == "--" => rest,
        _ if path.as_encoded_bytes().starts_with(b"-") => return None,
        _ => opts,
    };
    if path.is_empty() {
        return None;
    }
    for opt in opts {
        let flags = opt.to_str()?.strip_prefix('-')?;
        if flags.is_empty() {
            return None;
        }
        for ch in flags.chars() {
            let next = match ch {
                'n' => Mode::No,
                'a' | 'p' => Mode::Preen,
                'y' => Mode::Yes,
                'f' => continue, // Every invocation already performs a full check.
                'v' => {
                    verbose = true;
                    continue;
                }
                _ => return None,
            };
            if mode.is_some_and(|old| old != next) {
                return None;
            }
            mode = Some(next);
        }
    }
    Some((
        Path::new(path),
        verbose || matches!(mode, Some(Mode::Preen | Mode::Yes)),
    ))
}

fn linux_status(d: Diagnosis) -> u8 {
    match d {
        Diagnosis::Clean => 0,
        Diagnosis::Degraded
        | Diagnosis::Replay
        | Diagnosis::ReplayDegraded
        | Diagnosis::Failed(CheckFailure::Corrupt) => UNCORRECTED,
        Diagnosis::Failed(
            CheckFailure::Unsupported | CheckFailure::ResourceLimit | CheckFailure::Io,
        ) => OPERATIONAL,
    }
}

// Check cancellation at block boundaries. An Interrupted I/O error alone
// is not evidence of a user request. Never expose a partial volume report.
struct Scan<'a> {
    image: ReadOnlyImage,
    signals: &'a SignalFd,
    cancelled: bool,
}

impl ReadBlocks for Scan<'_> {
    type Error = io::Error;
    fn capacity(&mut self) -> io::Result<u64> {
        self.image.capacity()
    }
    fn read(&mut self, block: u64, out: &mut Block) -> io::Result<()> {
        if self.cancelled || self.signals.read_signal()?.is_some() {
            self.cancelled = true;
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.image.read(block, out)
    }
}

/// The result for the version of the image.
enum Reports {
    Legacy(Result<Vec<CheckReport>, FsckError>),
    Format2(Box<Result<format2::Checked, format2::CheckError>>),
}

fn scan(path: &Path, signals: &SignalFd) -> io::Result<Option<Reports>> {
    let image = match checked_image(path) {
        Ok(image) => image,
        Err(err) => return Ok(Some(Reports::Legacy(Err(err)))),
    };
    let mut scan = Scan {
        image,
        signals,
        cancelled: false,
    };
    let result = match format2::detect(&mut scan) {
        Err(e) => Reports::Legacy(Err(FsckError::Open(e))),
        Ok(true) => Reports::Format2(Box::new(format2::check_on(&mut scan, Options::default()))),
        Ok(false) => Reports::Legacy(
            Workspace::default()
                .fsck_volume(&mut scan)
                .map_err(FsckError::Check),
        ),
    };
    if scan.cancelled || signals.read_signal()?.is_some() {
        return Ok(None);
    }
    Ok(Some(result))
}

// Only the single-threaded checker changes its signal mask. Restore it
// before writing to stdout, including on errors opening the descriptor.
fn with_signals<T>(run: impl FnOnce(&SignalFd) -> io::Result<T>) -> io::Result<T> {
    let mut mask = SigSet::empty();
    mask.add(Signal::SIGINT);
    mask.add(Signal::SIGTERM);
    let old = mask.thread_swap_mask(SigmaskHow::SIG_BLOCK)?;
    let result = SignalFd::with_flags(&mask, SfdFlags::SFD_NONBLOCK | SfdFlags::SFD_CLOEXEC)
        .map_err(io::Error::from)
        .and_then(|fd| run(&fd));
    old.thread_set_mask()?;
    result
}

fn check(args: &[OsString]) -> io::Result<u8> {
    if info(args, FSCK, "fsck.astrafs")? {
        return Ok(0);
    }
    let Some((path, notice)) = check_args(args) else {
        writeln!(io::stderr(), "{FSCK}")?;
        return Ok(USAGE);
    };
    if notice {
        writeln!(
            io::stderr(),
            "fsck.astrafs: read-only check, automatic repair disabled"
        )?;
    }
    let Some(result) = with_signals(|signals| scan(path, signals))? else {
        writeln!(io::stderr(), "status=cancelled")?;
        return Ok(CANCELLED);
    };
    match result {
        Reports::Legacy(result) => report::render(result),
        Reports::Format2(result) => super::format2::render(*result),
    }
    .map(linux_status)
}

/// Entry point for the single-threaded fsck.astrafs executable.
pub fn fsck_helper() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match check(&args) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            let _ = writeln!(io::stderr(), "fsck.astrafs: {e}");
            ExitCode::from(OPERATIONAL)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signals_stop_offline_reads_and_restore_the_mask() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        crate::format_incremental(&path, 128, [3; 16]).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        for signal in [Signal::SIGINT, Signal::SIGTERM] {
            let old = SigSet::thread_get_mask().unwrap();
            let result = with_signals(|fd| {
                nix::sys::signal::raise(signal)?;
                scan(&path, fd)
            })
            .unwrap();
            assert!(result.is_none());
            assert_eq!(SigSet::thread_get_mask().unwrap(), old);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
        assert!(crate::fsck_volume(&path).is_ok());
    }

    #[test]
    fn no_failure_can_request_reboot_or_claim_a_fix() {
        for failure in [
            CheckFailure::Unsupported,
            CheckFailure::ResourceLimit,
            CheckFailure::Io,
        ] {
            assert_eq!(linux_status(Diagnosis::Failed(failure)), 8);
        }
        assert_eq!(linux_status(Diagnosis::Failed(CheckFailure::Corrupt)), 4);
    }
}

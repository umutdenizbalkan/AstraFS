// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The outcome of a check, for the exit codes of both conventions.
use crate::FsckError;
use std::io::{self, Write};

/// Why a check has no report of a usable volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Failure {
    Corrupt,
    Unsupported,
    ResourceLimit,
    Io,
}

// The native CLI and fsck(8) assign different meanings to the same bits.
// Keep the typed diagnosis until the executable selects its exit convention.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Diagnosis {
    Clean,
    Degraded,
    Replay,
    ReplayDegraded,
    Failed(Failure),
}

impl Diagnosis {
    pub(super) const fn native(self) -> (&'static str, u8) {
        match self {
            Self::Clean => ("clean", 0),
            Self::Degraded => ("degraded", 1),
            Self::Replay => ("replay_required", 2),
            Self::ReplayDegraded => ("replay_required_degraded", 3),
            Self::Failed(Failure::Corrupt) => ("corrupt", 4),
            Self::Failed(Failure::Unsupported) => ("unsupported", 8),
            Self::Failed(Failure::ResourceLimit) => ("resource_limit", 16),
            Self::Failed(Failure::Io) => ("io_error", 32),
        }
    }
}

/// An image that could not even be opened.
pub(super) fn failure(err: FsckError) -> io::Result<Diagnosis> {
    let (failure, text) = match err {
        FsckError::Open(e) => (Failure::Io, format!("open={e}")),
        FsckError::InvalidLength { bytes } => (Failure::Corrupt, format!("invalid_length={bytes}")),
    };
    let diagnosis = Diagnosis::Failed(failure);
    writeln!(io::stderr(), "status={} {text}", diagnosis.native().0)?;
    Ok(diagnosis)
}

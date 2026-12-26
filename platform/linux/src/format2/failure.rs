// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Why a mount could not recover its groups, and what has become of each of them.

use super::memory::Shortage;
use astrafs_core::format2::journal::{
    Step,
    recover::RecoverError,
    scan::{Refusal, ScanError},
};
use std::{
    fmt,
    io::{self, ErrorKind},
    path::PathBuf,
};

#[derive(Debug)]
pub enum RecoveryCause {
    /// The mount could not reserve its memory. It does so before the first group.
    Memory(Shortage),
    Recovery(RecoverError<io::Error>),
}

/// The error behind the [`io::Error`] of a mount whose recovery failed. Groups recover
/// in the order of the mount. The first failure ends it, and the groups before keep
/// what they have.
#[derive(Debug)]
pub struct RecoveryFailure {
    pub image: PathBuf,
    /// All groups of the mount, in its order.
    pub order: Vec<u32>,
    /// How many of them have recovered.
    pub done: usize,
    pub cause: RecoveryCause,
}

impl RecoveryFailure {
    /// Groups whose recovery is complete and durable.
    pub fn completed(&self) -> &[u32] {
        self.order.get(..self.done).unwrap_or_default()
    }

    /// The group that failed. `None` if the mount never came to the first one.
    pub fn failed(&self) -> Option<u32> {
        match self.cause {
            RecoveryCause::Memory(_) => None,
            RecoveryCause::Recovery(_) => self.order.get(self.done).copied(),
        }
    }

    /// Groups that the mount has neither read nor written.
    pub fn untouched(&self) -> &[u32] {
        let first = self.done + usize::from(self.failed().is_some());
        self.order.get(first..).unwrap_or_default()
    }

    /// Whether the failed group may have changed. No write comes before the fence.
    pub fn may_have_written(&self) -> bool {
        match &self.cause {
            RecoveryCause::Recovery(RecoverError::Io { step, .. }) => *step != Step::Fence,
            RecoveryCause::Recovery(RecoverError::Structure { .. }) => true,
            _ => false,
        }
    }

    /// Whether the image itself failed, and with it every group.
    fn device(&self) -> bool {
        matches!(
            &self.cause,
            RecoveryCause::Recovery(
                RecoverError::Io { .. }
                    | RecoverError::ReopenRequired
                    | RecoverError::Scan(ScanError::Read { .. })
            )
        )
    }

    fn kind(&self) -> ErrorKind {
        match &self.cause {
            RecoveryCause::Memory(_)
            | RecoveryCause::Recovery(RecoverError::Scan(ScanError::Resource(_))) => {
                ErrorKind::OutOfMemory
            }
            RecoveryCause::Recovery(_) => ErrorKind::InvalidData,
        }
    }
}

impl From<RecoveryFailure> for io::Error {
    fn from(failure: RecoveryFailure) -> Self {
        Self::new(failure.kind(), failure)
    }
}

impl std::error::Error for RecoveryFailure {}

impl fmt::Display for RecoveryFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(group) = self.failed() {
            write!(f, "group {group}: ")?;
        }
        match &self.cause {
            RecoveryCause::Memory(shortage) => {
                write!(f, "not enough memory for the mount: {shortage}. ")?;
            }
            RecoveryCause::Recovery(RecoverError::Scan(ScanError::Refused(refusal))) => {
                write!(f, "recovery refuses: {} ({refusal:?}). ", reason(refusal))?;
            }
            RecoveryCause::Recovery(RecoverError::Scan(ScanError::Resource(error))) => {
                write!(f, "not enough memory for the recovery: {error:?}. ")?;
            }
            RecoveryCause::Recovery(RecoverError::Counter(error)) => {
                write!(
                    f,
                    "recovery refuses: a journal counter is used up ({error:?}). "
                )?;
            }
            RecoveryCause::Recovery(error) => write!(f, "recovery failed: {error:?}. ")?,
        }
        f.write_str(match (self.may_have_written(), self.done) {
            (true, _) => "This group may have changed, and its next recovery starts over.",
            (false, 0) => "Nothing was written.",
            (false, _) => "Nothing was written to this group.",
        })?;
        if self.device() {
            f.write_str(" The I/O error stops the whole image until the next mount.")?;
        }
        list(f, " Recovered before and complete", self.completed())?;
        list(f, " Not examined", self.untouched())?;
        let image = self.image.display();
        write!(
            f,
            " No group is mounted. Run `astrafs check {image}` for a report."
        )
    }
}

fn list(f: &mut fmt::Formatter<'_>, what: &str, groups: &[u32]) -> fmt::Result {
    let Some((first, rest)) = groups.split_first() else {
        return Ok(());
    };
    let many = if rest.is_empty() { "" } else { "s" };
    write!(f, "{what}: group{many} {first}")?;
    for group in rest {
        write!(f, ", {group}")?;
    }
    f.write_str(".")
}

/// The refusal in words. Its evidence comes behind them.
const fn reason(refusal: &Refusal) -> &'static str {
    match refusal {
        Refusal::Unformatted => "the group has no journal tail",
        Refusal::NoValidTail(_) => "no journal tail is valid",
        Refusal::CleanContradiction(_) => "a journal tail contradicts itself",
        Refusal::ContradictoryTails(_) => "the journal tails contradict each other",
        Refusal::TailCopies { .. } => "two copies of a journal tail differ",
        Refusal::Descriptor { .. } => "a transaction in the journal is not valid",
        Refusal::RingOverlap { .. } => "a transaction overlaps an older one",
        Refusal::Hybrid { .. } => "a transaction uses an unsupported feature",
        Refusal::DataBudget { .. } | Refusal::DataCount { .. } => {
            "a transaction disagrees with its data count"
        }
        Refusal::CoveredImage { .. } | Refusal::CoveredGap { .. } => {
            "a transaction that was being installed is damaged or missing"
        }
        Refusal::FollowedImage { .. } => "a transaction before the newest one is damaged",
        Refusal::GapEvidence { .. } => "the journal shows that a transaction is lost",
    }
}

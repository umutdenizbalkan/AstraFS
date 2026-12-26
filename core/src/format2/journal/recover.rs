// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Phase 2: the writes of a writable recovery, for one group.
//!
//! The order is fixed: preflight, fence, tail repair, floor record, homes and
//! summaries, final recovery tail. Each write step is flushed before the next starts.
//! A preflight refusal writes and flushes nothing. After the fence starts,
//! the first error ends the recovery: it is returned as it was, nothing more
//! is issued, and no [`Admission`] exists. The next open classifies the
//! bytes that it then finds.

use super::{
    install::{Halt, Io, Step, Traffic},
    scan::{self, Classification, Refusal, Retention, ScanError},
    storage::{Damage, Pages, Record, Storage},
    tail::Tail,
};
use crate::{
    BlockDevice,
    format2::{envelope::Context, error::Error, header::Access},
};

/// Why a group did not recover. No writer is admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverError<E> {
    /// The volume has read-only features that this code lacks, so it takes no
    /// writable recovery. No device operation. Inspection stays available.
    ReadOnly { unsupported: u64 },
    /// The device reports an earlier failure and must be reopened. Seen at
    /// entry or right before the fence. Zero writes and zero flushes.
    ReopenRequired,
    /// Phase 1 gave no classification. Zero writes and zero flushes.
    Scan(ScanError<E>),
    /// The publication count or the epoch would overflow; the error names
    /// it. Zero writes and zero flushes.
    Counter(Error),
    /// The initiating I/O error of phase 2. Durability is uncertain.
    Io { step: Step, error: E },
    /// A bitmap home needed to rebuild a damaged summary fails its own check.
    /// This is a phase-2 failure and not a refusal: the floor is durable and
    /// homes may have been written, but not flushed. Every accepted
    /// transaction stays covered.
    Structure { step: Step, error: Error },
}

impl<E> RecoverError<E> {
    /// The typed refusal, if this is one.
    pub const fn refusal(&self) -> Option<&Refusal> {
        match self {
            Self::Scan(ScanError::Refused(refusal)) => Some(refusal),
            _ => None,
        }
    }
}

impl<E> From<Halt<E>> for RecoverError<E> {
    fn from(halt: Halt<E>) -> Self {
        match halt {
            Halt::Io { step, error } => Self::Io { step, error },
            Halt::Structure { step, error } => Self::Structure { step, error },
        }
    }
}

/// Proof that a group's recovery finished with a flushed final tail. Only
/// [`recover`] creates it, and the writer consumes it.
#[derive(Debug, PartialEq, Eq)]
pub struct Admission {
    pub(crate) context: Context,
    pub(crate) tail: Tail,
}

impl Admission {
    /// The final recovery tail.
    pub const fn tail(&self) -> &Tail {
        &self.tail
    }
}

/// A completed recovery.
#[derive(Debug, PartialEq, Eq)]
pub struct Recovery {
    pub admission: Admission,
    pub classification: Classification,
    /// Copies of the selected tail that were missing or stale and restored.
    pub tail_repairs: u64,
    /// Phase 2 only. The reads are summary and bitmap homes, never the ring.
    pub traffic: Traffic,
    /// Summary blocks that were torn or damaged and rebuilt from bitmaps.
    pub summaries_rebuilt: u64,
}

/// What phase 1 decided, with the records of the accepted transactions and the
/// damaged data blocks that these install. Their
/// [`first_damage`](super::storage::TransactionRecord::first_damage) counts
/// into `damage`.
#[derive(Debug, Clone, Copy)]
pub struct Evidence<'a> {
    pub classification: &'a Classification,
    pub records: &'a [Record],
    pub damage: &'a [Damage],
}

/// Recover one group and leave the storage with its report: the accepted
/// transactions and the damaged blocks. Recover groups one at a time.
pub fn recover<D: BlockDevice, P: Pages + ?Sized>(
    device: &mut D,
    context: &Context,
    storage: &mut Storage<'_, P>,
) -> Result<Recovery, RecoverError<D::Error>> {
    recover_observed(device, context, storage, |_| {})
}

/// As [`recover`], and `observe` sees the evidence once: after the last check
/// that can refuse and before the first flush or write. The final recovery tail
/// starts a new epoch. After it, no later scan can tell that a transaction was
/// discarded, also if this call then fails or the power goes. So a report that
/// must not get lost belongs here.
///
/// A refusal is never observed. It changes nothing, and its error has the
/// evidence.
pub fn recover_observed<D: BlockDevice, P: Pages + ?Sized>(
    device: &mut D,
    context: &Context,
    storage: &mut Storage<'_, P>,
    observe: impl FnOnce(Evidence<'_>),
) -> Result<Recovery, RecoverError<D::Error>> {
    // Preflight. A context also exists for a volume that is only inspected.
    if let Access::ReadOnly { unsupported } = context.features.access() {
        return Err(RecoverError::ReadOnly { unsupported });
    }
    if device.requires_reopen() {
        return Err(RecoverError::ReopenRequired);
    }
    // The scan reserves all memory that phase 2 uses.
    let classification =
        scan::classify(device, context, storage, Retention::Retain).map_err(RecoverError::Scan)?;
    classification
        .require_counters()
        .map_err(RecoverError::Counter)?;
    // A shared failure can appear while the scan reads.
    if device.requires_reopen() {
        return Err(RecoverError::ReopenRequired);
    }
    observe(Evidence {
        classification: &classification,
        records: storage.records,
        damage: &storage.damage[..classification.damage],
    });

    let mut io = Io {
        device,
        traffic: Traffic::default(),
    };
    io.flush(Step::Fence)?;
    let mut tail = classification.tail;
    // The next publications overwrite the other parity. Until then, a lost
    // copy leaves the selected tail one fault away from an older one.
    let lost = classification.tails.lost_copies();
    let page = &mut storage.buffers.shared[1];
    io.write_tails(Step::TailRepair, &tail, lost, context, page)?;
    let tail_repairs = io.traffic.writes;
    if tail_repairs != 0 {
        io.flush(Step::TailRepairFlush)?;
    }
    if classification.needs_floor() {
        tail = Tail {
            k: tail.k + 1,
            flags: 0,
            floor: classification.newest,
            ..tail
        };
        io.publish(
            [Step::FloorRecord, Step::FloorFlush],
            &tail,
            context,
            &mut storage.buffers.shared[1],
        )?;
    }
    let mut summaries_rebuilt = 0;
    if classification.transactions != 0 {
        summaries_rebuilt = io.install(
            context,
            &storage.records[..classification.images],
            storage.pages,
            storage.buffers,
            classification.newest,
        )?;
    }
    let tail = Tail {
        k: tail.k + 1,
        c: classification.newest,
        next: classification.next,
        chain: classification.chain,
        flags: 0,
        epoch: tail.epoch + 1,
        floor: 0,
    };
    io.publish(
        [Step::Tail, Step::TailFlush],
        &tail,
        context,
        &mut storage.buffers.shared[1],
    )?;
    Ok(Recovery {
        admission: Admission {
            context: *context,
            tail,
        },
        classification,
        tail_repairs,
        traffic: io.traffic,
        summaries_rebuilt,
    })
}

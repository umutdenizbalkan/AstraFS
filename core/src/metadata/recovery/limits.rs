// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Admission budgets for one filesystem inspection or recovery.
//! These are independent of the caller's actual buffer capacities.

use super::{CRC, RecoveryError};
use crate::journal::MAX_UPDATES;

pub(super) const INODE_BYTES: usize = 48;
pub(super) const MAPPING_BYTES: usize = 40;
pub(super) const FREE_BYTES: usize = 16;
pub(super) const ENTRY_PREFIX: usize = 17;
pub(super) const RECORD_BYTES: usize = CRC - 96;
pub(super) const MAX_SLOTS: usize = RECORD_BYTES / INODE_BYTES;

/// Upper bounds on input-driven work. The default admits every v0 layout.
/// Lowering a field restricts admission, never the cost of an individual
/// later edit. Raising a field cannot relax format or storage checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryLimits {
    pub redo_images: usize,
    pub inodes: usize,
    pub entries: usize,
    /// Sum of the variable-length name bytes in the catalog.
    pub name_bytes: usize,
    pub mappings: usize,
    pub free_runs: usize,
    /// Number of directory parent edges to root. Root has depth zero.
    pub directory_depth: usize,
}

impl RecoveryLimits {
    /// Independent ceilings. All record kinds share one block.
    pub const V0: Self = Self {
        redo_images: MAX_UPDATES,
        inodes: MAX_SLOTS,
        entries: RECORD_BYTES / (ENTRY_PREFIX + 1),
        name_bytes: RECORD_BYTES,
        mappings: RECORD_BYTES / MAPPING_BYTES,
        free_runs: RECORD_BYTES / FREE_BYTES,
        directory_depth: MAX_SLOTS - 1,
    };
}

impl Default for RecoveryLimits {
    fn default() -> Self {
        Self::V0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryResource {
    RedoImages,
    Inodes,
    Entries,
    NameBytes,
    Mappings,
    FreeRuns,
    DirectoryDepth,
}

impl RecoveryResource {
    pub(crate) fn check<E>(self, limit: usize, observed: usize) -> Result<(), RecoveryError<E>> {
        if observed > limit {
            return Err(RecoveryError::LimitExceeded {
                resource: self,
                limit,
                observed,
            });
        }
        Ok(())
    }
}

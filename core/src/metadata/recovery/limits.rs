// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Admission budgets for one filesystem inspection or recovery.
//! These are independent of the caller's actual buffer capacities.

use super::{CRC, PREFIX, RecoveryError, pages};
use crate::journal::{MAX_CATALOG_PAGES, MAX_UPDATES};

pub(super) const INODE_BYTES: usize = 48;
pub(super) const MAPPING_BYTES: usize = 40;
pub(super) const FREE_BYTES: usize = 16;
pub(super) const ENTRY_PREFIX: usize = 17;
const RECORD_BYTES: usize = pages::BODY * MAX_CATALOG_PAGES;
pub(super) const MAX_SLOTS: usize = RECORD_BYTES / INODE_BYTES;

/// Upper bounds on input-driven work. The default admits both catalog formats.
/// Lowering a field restricts admission, never the cost of an individual
/// later edit. Raising a field cannot relax format or storage checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryLimits {
    /// Maximum groups for a whole-volume scan or repair. A legacy volume
    /// counts as one. A single selected journal never traverses siblings.
    pub scan_groups: usize,
    /// Active record pages per group, excluding the root. Compact uses none.
    pub catalog_pages: usize,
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
    /// Original independent ceilings for the compact catalog.
    pub const V0: Self = Self::for_bytes(CRC - PREFIX);
    /// Version 2 record bytes span all four reserved page bodies.
    pub const PAGED: Self = Self::for_bytes(RECORD_BYTES);

    pub(crate) fn check_scan<E>(
        self,
        table: Option<crate::group::GroupTable>,
    ) -> Result<(), RecoveryError<E>> {
        RecoveryResource::ScanGroups
            .check(self.scan_groups, table.map_or(1, |t| t.count() as usize))
    }

    const fn for_bytes(bytes: usize) -> Self {
        Self {
            scan_groups: crate::group::MAX_GROUPS as usize,
            catalog_pages: MAX_CATALOG_PAGES,
            redo_images: MAX_UPDATES,
            inodes: bytes / INODE_BYTES,
            entries: bytes / (ENTRY_PREFIX + 1),
            name_bytes: bytes,
            mappings: bytes / MAPPING_BYTES,
            free_runs: bytes / FREE_BYTES,
            directory_depth: bytes / INODE_BYTES - 1,
        }
    }
}

impl Default for RecoveryLimits {
    fn default() -> Self {
        Self::PAGED
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryResource {
    ScanGroups,
    CatalogPages,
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

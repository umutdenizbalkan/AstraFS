// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Offline diagnosis of the selected restart view, without installation.

use super::{
    Block, CatalogError, CatalogFormat, Inspection, JournalError, JournalLayout, MAX_CATALOG_PAGES,
    Mode, ReadBlocks, RecordError, RecoveryError, RecoveryLimits, RecoveryStorage, Snapshot, View,
    read_selected, read_view, record,
};
use crate::{DecodeError, Error};

/// Counts from a forward namespace walk and a physical block sweep.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Accounting {
    /// Includes the root.
    pub directories: usize,
    /// Count each reachable file once, even with multiple names.
    pub files: usize,
    /// Excludes the implicit root reference.
    pub entries: usize,
    pub mappings: usize,
    pub allocated_blocks: u64,
    pub free_runs: usize,
}

/// A consistent restart view can still need replay or have a damaged header.
/// Consult `inspection.state` and `inspection.volume.redundancy` independently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckReport {
    pub inspection: Inspection,
    /// Control block with a recognized prefix tear, if any.
    pub torn_control: Option<u64>,
    pub accounting: Accounting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckFailure {
    Corrupt,
    Unsupported,
    ResourceLimit,
    Io,
}

/// Stop at the first failure. Preserve the exact diagnostic, including I/O
/// errors, admission budgets and the affected record or catalog invariant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckError<E> {
    /// Present only after a valid directory selected a named group.
    pub group: Option<u32>,
    /// Physical location when attributable to one block. A graph or
    /// cross-record conflict need not have a unique location.
    pub block: Option<u64>,
    pub source: RecoveryError<E>,
}

impl<E> CheckError<E> {
    pub fn kind(&self) -> CheckFailure {
        use JournalError::{InvalidRecord, Io, ScratchTooSmall, Volume};
        use RecoveryError::{Catalog, Journal, LimitExceeded, Storage};
        match &self.source {
            Journal(Io { .. } | Volume(Error::Io(_))) => CheckFailure::Io,
            Storage(_) | LimitExceeded { .. } | Journal(ScratchTooSmall { .. }) => {
                CheckFailure::ResourceLimit
            }
            Catalog(CatalogError::UnsupportedFormat)
            | Journal(InvalidRecord(RecordError::UnsupportedVersion))
            | Journal(Volume(Error::InvalidHeader {
                reason:
                    DecodeError::UnsupportedVersion(_)
                    | DecodeError::UnsupportedFeatures(_)
                    | DecodeError::BlockSize(_),
                ..
            })) => CheckFailure::Unsupported,
            _ => CheckFailure::Corrupt,
        }
    }
}

// The checkpoint makes log payload slots reusable. An intact matching
// descriptor still describes the installed catalog. Compare its metadata
// entries with the selected homes without consulting stale payload bytes.
#[derive(Default)]
pub(super) struct Checkpoint {
    catalog: Option<u32>,
    pages: [Option<u32>; MAX_CATALOG_PAGES],
}

impl Checkpoint {
    pub(super) fn capture(layout: JournalLayout, descriptor: &Block) -> Self {
        let mut result = Self::default();
        let home = layout.metadata_range().start;
        for i in 0..record::entry_count(descriptor) {
            let (block, crc) = record::entry(descriptor, i);
            if block == home {
                result.catalog = Some(crc);
            } else if layout.catalog_format() != CatalogFormat::Compact
                && layout.metadata_range().contains(&block)
            {
                // Paged layouts reserve exactly four slots after the root.
                result.pages[(block - home - 1) as usize] = Some(crc);
            }
        }
        result
    }

    pub(super) fn matches(self, layout: JournalLayout, snapshot: &Snapshot<'_>) -> bool {
        let home = layout.metadata_range().start;
        match snapshot {
            Snapshot::Compact(bytes) => {
                self.catalog == Some(record::payload_crc(layout, home, bytes))
            }
            Snapshot::Paged(root, _) => {
                // Control selection already bound the root checksum. V2
                // logs every active page. V3 logs just the changed mask,
                // checked against the descriptor and page generations.
                self.pages.iter().enumerate().all(|(i, crc)| match crc {
                    Some(crc) => i < root.count() && *crc == root.page_crc(i),
                    None => {
                        layout.catalog_format() == CatalogFormat::Incremental || i >= root.count()
                    }
                })
            }
        }
    }
}

// A failed first header read still allows the probe to try the second.
// Record the first failed read separately from the last decoded block.
struct Reader<'a, D> {
    device: &'a mut D,
    last: Option<u64>,
    failed: Option<u64>,
}

impl<D: ReadBlocks> ReadBlocks for Reader<'_, D> {
    type Error = D::Error;

    fn capacity(&mut self) -> Result<u64, Self::Error> {
        self.device.capacity()
    }

    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), Self::Error> {
        self.last = Some(block);
        self.device.read(block, out).inspect_err(|_| {
            self.failed.get_or_insert(block);
        })
    }
}

/// Check a stable offline image, using only read capability. This checks
/// metadata and active redo, not the contents of checkpointed file data.
pub fn fsck<D: ReadBlocks, const N: usize>(
    device: &mut D,
    scratch: &mut Block,
    images: &mut [Block],
    storage: RecoveryStorage<'_, N>,
) -> Result<CheckReport, CheckError<D::Error>> {
    fsck_with_limits(device, scratch, images, storage, RecoveryLimits::default())
}

/// Apply recovery budgets before following links or sorting any mappings.
/// No additional device reads are needed after snapshot validation.
pub fn fsck_with_limits<D: ReadBlocks, const N: usize>(
    device: &mut D,
    scratch: &mut Block,
    images: &mut [Block],
    storage: RecoveryStorage<'_, N>,
    limits: RecoveryLimits,
) -> Result<CheckReport, CheckError<D::Error>> {
    let mut reader = Reader {
        device,
        last: None,
        failed: None,
    };
    read_view(
        &mut reader,
        scratch,
        images,
        storage,
        limits,
        Mode::Diagnose,
    )
    .and_then(report)
    .map_err(|source| reader.failure(None, source))
}

impl<D: ReadBlocks> Reader<'_, D> {
    fn failure(&self, group: Option<u32>, source: RecoveryError<D::Error>) -> CheckError<D::Error> {
        use RecoveryError::Journal;
        let block = match &source {
            Journal(JournalError::Volume(Error::InvalidHeader { block, .. })) => Some(*block),
            Journal(JournalError::InvalidRecord(RecordError::Conflict)) => None,
            // Control decode and payload CRC checks immediately follow the read.
            Journal(JournalError::InvalidRecord(_)) => self.last,
            _ => self.failed,
        };
        CheckError {
            group,
            block,
            source,
        }
    }
}

fn report<E, const N: usize>(view: View<'_, N>) -> Result<CheckReport, RecoveryError<E>> {
    let accounting = view.metadata.check(view.inspection.layout)?;
    Ok(CheckReport {
        inspection: view.inspection,
        torn_control: view.torn_control,
        accounting,
    })
}

/// Check the complete volume with one reusable bank. The visitor receives
/// results in ascending group order. Discard partial output on any error.
pub fn fsck_volume<D: ReadBlocks, const N: usize>(
    device: &mut D,
    scratch: &mut Block,
    images: &mut [Block],
    storage: RecoveryStorage<'_, N>,
    limits: RecoveryLimits,
    mut visit: impl FnMut(CheckReport),
) -> Result<(), CheckError<D::Error>> {
    scan(
        device,
        scratch,
        images,
        storage,
        limits,
        Mode::Diagnose,
        |view| {
            visit(report(view)?);
            Ok(())
        },
    )
}

/// Inspect every group or the legacy singleton, without installing any redo.
/// Only a successful return validates the complete volume.
pub fn inspect_volume<D: ReadBlocks, const N: usize>(
    device: &mut D,
    scratch: &mut Block,
    images: &mut [Block],
    storage: RecoveryStorage<'_, N>,
    limits: RecoveryLimits,
    mut visit: impl FnMut(Inspection),
) -> Result<(), CheckError<D::Error>> {
    scan(
        device,
        scratch,
        images,
        storage,
        limits,
        Mode::Inspect,
        |view| {
            visit(view.inspection);
            Ok(())
        },
    )
}

fn scan<D: ReadBlocks, const N: usize>(
    device: &mut D,
    scratch: &mut Block,
    images: &mut [Block],
    mut storage: RecoveryStorage<'_, N>,
    limits: RecoveryLimits,
    mode: Mode,
    mut visit: impl FnMut(View<'_, N>) -> Result<(), RecoveryError<D::Error>>,
) -> Result<(), CheckError<D::Error>> {
    let mut reader = Reader {
        device,
        last: None,
        failed: None,
    };
    let (volume, table) = crate::discover(&mut reader, scratch)
        .map_err(|e| reader.failure(None, JournalError::Volume(e).into()))?;
    limits
        .check_scan(table)
        .map_err(|e| reader.failure(None, e))?;
    let mut check = |group: Option<crate::group::Group>| {
        read_selected(
            &mut reader,
            scratch,
            images,
            storage.reborrow(),
            limits,
            mode,
            (volume, group),
        )
        .and_then(&mut visit)
        .map_err(|source| reader.failure(group.map(|g| g.id()), source))
    };
    if let Some(table) = table {
        for group in table.groups() {
            check(Some(group))?;
        }
    } else {
        check(None)?;
    }
    Ok(())
}

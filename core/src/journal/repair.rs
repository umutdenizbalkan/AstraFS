// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Explicit offline repair. Preview needs only read access. Apply always
//! makes a new plan on a stable, exclusively owned device and verifies it.
use super::{
    Block, BlockDevice, CatalogFormat, CheckError, CheckReport, Group, Journal, JournalError,
    JournalState, Phase, Probe, ReadBlocks, RecoveryError, RecoveryLimits, RecoveryStorage,
    fsck_volume, record,
};
use crate::{
    BLOCK_SIZE, Redundancy, btree::DEFAULT_FANOUT, checksum::crc32c, discover, group::GroupTable,
};

/// Select one action only. A group is required exactly for grouped journals.
/// Header repair always addresses the shared volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Header,
    Replay { group: Option<u32> },
    Catalog { group: Option<u32> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Unchanged,
    Header {
        source: u64,
        target: u64,
    },
    Replay {
        sequence: u64,
        images: usize,
        checkpoint: u64,
    },
    Catalog {
        source: u64,
        target: u64,
    },
}

/// The state is observed before a preview or after a verified application.
/// Pending and torn counts cover the entire volume, including other groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    pub volume: Probe,
    pub pending_groups: usize,
    pub torn_controls: usize,
    pub change: Change,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    WrongGroup,
    CompactCatalog,
    ReplayFirst,
    TornDescriptor,
    MultipleDamagedHomes,
    MissingReplacement,
    Changed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    Check(CheckError<E>),
    Refused(Refusal),
    Io(E),
    VerificationFailed { block: Option<u64> },
}

fn failure<E>(group: Option<Group>, err: impl Into<RecoveryError<E>>) -> Error<E> {
    Error::Check(CheckError {
        group: group.map(Group::id),
        block: None,
        source: err.into(),
    })
}

type Result<T, E> = core::result::Result<T, Error<E>>;

/// One spare block holds a proposed replacement throughout diagnosis.
/// The other buffers have the same requirements as volume-wide FSCK.
pub struct Buffers<'a, const N: usize = DEFAULT_FANOUT> {
    pub scratch: &'a mut Block,
    pub spare: &'a mut Block,
    pub images: &'a mut [Block],
    pub storage: RecoveryStorage<'a, N>,
    pub limits: RecoveryLimits,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Inventory {
    report: Report,
    selected: Option<CheckReport>,
}

type Directory = (Probe, Option<GroupTable>);

fn directory<D: ReadBlocks>(device: &mut D, scratch: &mut Block) -> Result<Directory, D::Error> {
    discover(device, scratch).map_err(|e| failure(None, JournalError::Volume(e)))
}

fn select<E>(action: Action, table: Option<GroupTable>) -> Result<Option<Group>, E> {
    let id = match action {
        Action::Header => return Ok(None),
        Action::Replay { group } | Action::Catalog { group } => group,
    };
    match (id, table) {
        (None, None) => Ok(None),
        (Some(id), Some(t)) => t
            .group(id)
            .map(Some)
            .ok_or(Error::Refused(Refusal::WrongGroup)),
        _ => Err(Error::Refused(Refusal::WrongGroup)),
    }
}

// Only the proposed home is substituted. All unrelated state, including
// both controls and other groups, is checked against the original device.
struct Overlay<'a, D> {
    device: &'a mut D,
    replacement: Option<(u64, &'a Block)>,
    used: bool,
}

impl<D: ReadBlocks> ReadBlocks for Overlay<'_, D> {
    type Error = D::Error;
    fn capacity(&mut self) -> core::result::Result<u64, D::Error> {
        self.device.capacity()
    }
    fn read(&mut self, n: u64, out: &mut Block) -> core::result::Result<(), D::Error> {
        if let Some((home, bytes)) = self.replacement
            && home == n
        {
            *out = *bytes;
            self.used = true;
            return Ok(());
        }
        self.device.read(n, out)
    }
}

const CRC: usize = BLOCK_SIZE - 4;

fn damaged(bytes: &Block) -> bool {
    bytes.iter().all(|b| *b == 0) || crc32c(&bytes[..CRC]).to_le_bytes() != bytes[CRC..]
}

impl<const N: usize> Buffers<'_, N> {
    /// Read-only preview. No plan is accepted as authority for a later write.
    pub fn preview<D: ReadBlocks>(
        &mut self,
        device: &mut D,
        action: Action,
    ) -> Result<Report, D::Error> {
        self.prepare(device, action)
            .map(|(_, inventory)| inventory.report)
    }

    fn prepare<D: ReadBlocks>(
        &mut self,
        device: &mut D,
        action: Action,
    ) -> Result<(Directory, Inventory), D::Error> {
        let (volume, table) = directory(device, self.scratch)?;
        self.limits
            .check_scan(table)
            .map_err(|e| failure(None, e))?;
        let group = select(action, table)?;
        let mut change = Change::Unchanged;
        match action {
            Action::Header if matches!(volume.redundancy, Redundancy::Degraded(_)) => {
                let source = volume.selected_block;
                match table {
                    Some(t) => t.encode(volume.header, self.spare),
                    None => volume.header.encode(self.spare),
                }
                change = Change::Header {
                    source,
                    target: 1 - source,
                };
            }
            Action::Catalog { .. } => change = self.catalog(device, volume, group)?,
            _ => {}
        }
        let mut inventory = self.scan(device, volume, group, change)?;
        if let Action::Replay { .. } = action {
            let target = inventory
                .selected
                .ok_or(Error::Refused(Refusal::WrongGroup))?
                .inspection;
            if let JournalState::Committed { sequence, count } = target.state {
                inventory.report.change = Change::Replay {
                    sequence,
                    images: count,
                    checkpoint: target.layout.checkpoint(),
                };
            }
        }
        Ok(((volume, table), inventory))
    }

    fn scan<D: ReadBlocks>(
        &mut self,
        device: &mut D,
        volume: Probe,
        group: Option<Group>,
        change: Change,
    ) -> Result<Inventory, D::Error> {
        let replacement = match change {
            Change::Catalog { target, .. } => Some((target, &*self.spare)),
            _ => None,
        };
        let mut view = Overlay {
            device,
            replacement,
            used: false,
        };
        let mut report = Report {
            volume,
            pending_groups: 0,
            torn_controls: 0,
            change,
        };
        let mut selected = None;
        let mut changed = false;
        fsck_volume(
            &mut view,
            self.scratch,
            self.images,
            self.storage.reborrow(),
            self.limits,
            |r| {
                changed |= r.inspection.volume != volume;
                report.pending_groups +=
                    usize::from(matches!(r.inspection.state, JournalState::Committed { .. }));
                report.torn_controls += usize::from(r.torn_control.is_some());
                if r.inspection.layout.group() == group {
                    selected = Some(r);
                }
            },
        )
        .map_err(Error::Check)?;
        if changed
            || (group.is_some() && selected.is_none())
            || (replacement.is_some() && !view.used)
        {
            return Err(Error::Refused(Refusal::Changed));
        }
        Ok(Inventory { report, selected })
    }

    // After checkpoint the payload slots are reusable. A retained slot is
    // evidence only if the intact current descriptor binds this exact home
    // and content, and the resulting complete restart view passes FSCK.
    fn catalog<D: ReadBlocks>(
        &mut self,
        device: &mut D,
        volume: Probe,
        group: Option<Group>,
    ) -> Result<Change, D::Error> {
        let (journal, tear) = Journal::from_probe(device, self.scratch, volume, group)
            .map_err(|e| failure(group, e))?;
        let layout = journal.layout();
        if layout.catalog_format() == CatalogFormat::Compact {
            // A v1 descriptor checksums the whole codeword, a constant residue.
            return Err(Error::Refused(Refusal::CompactCatalog));
        }
        if !matches!(journal.state(), JournalState::Clean { .. }) {
            return Err(Error::Refused(Refusal::ReplayFirst));
        }
        if tear.is_some() {
            return Err(Error::Refused(Refusal::TornDescriptor));
        }
        // from_probe left the complete validated descriptor in scratch.
        let mut candidate = None;
        for i in 0..record::entry_count(self.scratch) {
            let (home, expected) = record::entry(self.scratch, i);
            if !layout.metadata_range().contains(&home) {
                continue;
            }
            device.read(home, self.spare).map_err(Error::Io)?;
            if damaged(self.spare) {
                if candidate.is_some() {
                    return Err(Error::Refused(Refusal::MultipleDamagedHomes));
                }
                candidate = Some((layout.payload_range().start + i as u64, home, expected));
            }
        }
        let Some((source, target, expected)) = candidate else {
            return Ok(Change::Unchanged);
        };
        device.read(source, self.spare).map_err(Error::Io)?;
        if damaged(self.spare) || record::payload_crc(layout, target, self.spare) != expected {
            return Err(Error::Refused(Refusal::MissingReplacement));
        }
        Ok(Change::Catalog { source, target })
    }

    /// Apply exactly one action on an exclusive offline device. Errors after
    /// writes can leave durable effects. Reopen and diagnose before retrying.
    pub fn apply<D: BlockDevice>(
        &mut self,
        device: &mut D,
        action: Action,
    ) -> Result<Report, D::Error> {
        let (dir, mut expected) = self.prepare(device, action)?;
        let group = select(action, dir.1)?;
        let change = expected.report.change;
        if change == Change::Unchanged {
            return Ok(expected.report);
        }
        if directory(device, self.scratch)? != dir {
            return Err(Error::Refused(Refusal::Changed));
        }
        match change {
            Change::Header { source, target } | Change::Catalog { source, target } => {
                device.read(source, self.scratch).map_err(Error::Io)?;
                if self.scratch != self.spare {
                    return Err(Error::Refused(Refusal::Changed));
                }
                if matches!(change, Change::Catalog { .. }) {
                    device.read(target, self.scratch).map_err(Error::Io)?;
                    if !damaged(self.scratch) {
                        return Err(Error::Refused(Refusal::Changed));
                    }
                }
                // Stabilize the only known good source before touching its peer.
                device.flush().map_err(Error::Io)?;
                device.write(target, self.spare).map_err(Error::Io)?;
                device.flush().map_err(Error::Io)?;
                device.read(target, self.scratch).map_err(Error::Io)?;
                if self.scratch != self.spare {
                    return Err(Error::VerificationFailed {
                        block: Some(target),
                    });
                }
                if matches!(change, Change::Header { .. }) {
                    let v = &mut expected.report.volume;
                    v.selected_block = 0;
                    v.redundancy = Redundancy::Both;
                    if let Some(r) = &mut expected.selected {
                        r.inspection.volume = *v;
                    }
                }
            }
            Change::Replay { sequence, .. } => {
                let r = expected
                    .selected
                    .as_mut()
                    .ok_or(Error::Refused(Refusal::WrongGroup))?;
                self.replay(device, group, *r)?;
                r.inspection.state = JournalState::Clean { sequence };
                expected.report.pending_groups -= 1;
                expected.report.torn_controls -= usize::from(r.torn_control.take().is_some());
            }
            Change::Unchanged => return Ok(expected.report),
        }
        // Never use the overlay for verification. Re-read the actual homes.
        expected.report.change = Change::Unchanged;
        let mut after = self.scan(device, expected.report.volume, group, Change::Unchanged)?;
        if after != expected {
            return Err(Error::VerificationFailed { block: None });
        }
        after.report.change = change;
        Ok(after.report)
    }

    fn replay<D: BlockDevice>(
        &mut self,
        device: &mut D,
        group: Option<Group>,
        expected: CheckReport,
    ) -> Result<(), D::Error> {
        let info = expected.inspection;
        let (mut journal, tear) = Journal::from_probe(device, self.scratch, info.volume, group)
            .map_err(|e| failure(group, e))?;
        if journal.layout() != info.layout
            || journal.state() != info.state
            || tear != expected.torn_control
            || journal.publication.root.generation != info.metadata_generation
        {
            return Err(Error::Refused(Refusal::Changed));
        }
        let (metadata, redo) = journal
            .validate_snapshot(
                self.scratch,
                self.images,
                self.storage.reborrow(),
                self.limits,
                None,
            )
            .map_err(|e| failure(group, e))?;
        if metadata.check(info.layout).map_err(|e| failure(group, e))? != expected.accounting {
            return Err(Error::Refused(Refusal::Changed));
        }
        let redo = redo.ok_or(Error::Refused(Refusal::Changed))?;
        journal.write_homes(&redo).map_err(|e| failure(group, e))?;
        // The log remains authoritative until every home, including file
        // data, has been read back and compared to the validated after-image.
        for (i, image) in redo.images.iter().enumerate() {
            let home = record::entry(redo.descriptor, i).0;
            journal
                .io(Phase::Install, |d| d.read(home, self.spare))
                .map_err(|e| failure(group, e))?;
            if image != self.spare {
                return Err(Error::VerificationFailed { block: Some(home) });
            }
        }
        journal
            .publish_checkpoint(redo.sequence, redo.descriptor)
            .map_err(|e| failure(group, e))?;
        let checkpoint = info.layout.checkpoint();
        device.read(checkpoint, self.spare).map_err(Error::Io)?;
        if self.spare != redo.descriptor {
            return Err(Error::VerificationFailed {
                block: Some(checkpoint),
            });
        }
        Ok(())
    }
}

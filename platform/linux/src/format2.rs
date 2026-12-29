// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The provisional format 2 on image files: the check and the repair of summary
//! blocks, and behind an explicit opt-in the formatter and the mount.

mod attributes;
mod disk;
mod engine;
mod failure;
mod memory;
mod mount;
mod place;
mod report;
#[cfg(test)]
mod running;
mod server;
#[cfg(test)]
mod shortages;
mod start;
#[cfg(test)]
mod starts;
mod tables;
#[cfg(test)]
mod tests;
pub use engine::MountStats;
pub use failure::{RecoveryCause, RecoveryFailure};
pub use memory::{MountLimits, Shortage};
pub use mount::{Format2, WARNING, format, mount};
#[doc(hidden)]
pub use start::{LOOK_AT, look_at};

use crate::{FsckError, Image, ReadOnlyImage, checked_image};
use astrafs_core::{
    BLOCK_SIZE, Block, ReadBlocks,
    format2::{
        Context, Error,
        fsck::{
            self, Buffers, Finding, GroupReport, InodeSlot, Memory, Options, ReadError, Repair,
            RepairError, Report, Sink, Table,
        },
        header::{CopiesError, HeaderChoice, is_format2},
        journal::storage::{self, Damage, Exhausted, Limits, Pages, Record, Storage},
        mkfs::{OpenError, open},
    },
};
use std::{io, path::Path};

/// A vector that grows on request. A refused allocation ends the check with
/// `resource_limit`.
#[derive(Default)]
struct Grown<T>(Vec<T>);

impl<T: Clone + Default> Grown<T> {
    fn grow(&mut self, count: usize) -> Result<(), Exhausted> {
        let more = count.saturating_sub(self.0.len());
        self.0.try_reserve(more).map_err(|_| Exhausted)?;
        self.0.resize(self.0.len() + more, T::default());
        Ok(())
    }
}

impl<T: Clone + Default> Table<T> for Grown<T> {
    fn reserve(&mut self, count: usize) -> Result<(), Exhausted> {
        self.grow(count)
    }
    fn slots(&mut self) -> &mut [T] {
        &mut self.0
    }
}

#[derive(Clone)]
struct Page(Block);

impl Default for Page {
    fn default() -> Self {
        Self([0; BLOCK_SIZE])
    }
}

#[derive(Default)]
struct Images(Grown<Page>);

impl Pages for Images {
    fn reserve(&mut self, count: usize) -> Result<(), Exhausted> {
        self.0.grow(count)
    }
    fn page(&self, index: usize) -> Option<&Block> {
        self.0.0.get(index).map(|p| &p.0)
    }
    fn page_mut(&mut self, index: usize) -> Option<&mut Block> {
        self.0.0.get_mut(index).map(|p| &mut p.0)
    }
}

/// Everything that a check found.
#[derive(Debug, Clone)]
pub struct Checked {
    pub choice: HeaderChoice,
    pub report: Report,
    pub findings: Vec<Finding>,
    pub groups: Vec<GroupReport>,
}

#[derive(Debug)]
pub enum CheckError {
    Image(FsckError),
    /// The header copies give no volume.
    Header(CopiesError),
    /// The volume is larger than the image.
    Geometry(Error),
    /// A read failed. The report is not complete and is not shown.
    Read(ReadError<io::Error>),
    /// The fixed tables of the check could not be allocated.
    Memory,
}

#[derive(Debug)]
pub enum SummaryError {
    /// The image is not a format 2 volume that can be opened.
    Check(CheckError),
    NotFormat2,
    Repair(RepairError<io::Error>),
}

/// The outcome of a summary repair, and the group and block of each summary.
#[derive(Debug, Clone)]
pub struct SummaryRepair {
    pub repair: Repair,
    pub blocks: Vec<(u32, u64)>,
}

#[derive(Default)]
struct Collected {
    findings: Vec<Finding>,
    groups: Vec<GroupReport>,
}

impl Sink for Collected {
    fn finding(&mut self, finding: &Finding) {
        self.findings.push(*finding);
    }
    fn group(&mut self, report: &GroupReport) {
        self.groups.push(*report);
    }
}

fn opened<D: ReadBlocks<Error = io::Error>>(device: &mut D) -> Result<HeaderChoice, CheckError> {
    open(device).map_err(|e| match e {
        OpenError::Device(e) => CheckError::Image(FsckError::Open(e)),
        OpenError::Header(e) => CheckError::Header(e),
        OpenError::Geometry(e) => CheckError::Geometry(e),
        OpenError::ReadOnly { .. } => CheckError::Image(FsckError::Open(io::Error::other(
            "a read-only open asked for write access",
        ))),
    })
}

/// Run `f` with all memory of a check. The journal tables have their full size,
/// and the rest grows with the volume.
fn with_memory<R>(
    choice: &HeaderChoice,
    f: impl FnOnce(&mut Memory<'_, Images>) -> R,
) -> Option<R> {
    let (journal, _) = fsck::needs(choice);
    let context = Context::new(choice.decoded(), 1)?;
    let mut images = Images::default();
    let mut records = Grown::<Record>::default();
    let mut damage = Grown::<Damage>::default();
    records.grow(usize::try_from(journal.records).ok()?).ok()?;
    damage.grow(usize::try_from(journal.damage).ok()?).ok()?;
    let (mut owned, mut inodes) = (Grown::<u64>::default(), Grown::<InodeSlot>::default());
    let mut buffers = Box::<Buffers>::default();
    let mut fixed = Box::<storage::Buffers>::default();
    Some(f(&mut Memory {
        journal: Storage {
            pages: &mut images,
            records: &mut records.0,
            damage: &mut damage.0,
            buffers: &mut fixed,
            limits: Limits::for_group(&context),
        },
        owned: &mut owned,
        inodes: &mut inodes,
        buffers: &mut buffers,
    }))
}

/// Whether the image has a header of format 2.
pub fn detect<D: ReadBlocks>(device: &mut D) -> Result<bool, D::Error> {
    let mut copies = [[0; BLOCK_SIZE]; 2];
    for (block, copy) in (0..).zip(&mut copies) {
        device.read(block, copy)?;
    }
    Ok(is_format2(&copies))
}

/// Check a volume through any reader. Never writes, replays or repairs.
pub fn check_on<D: ReadBlocks<Error = io::Error>>(
    device: &mut D,
    options: Options,
) -> Result<Checked, CheckError> {
    let choice = opened(device)?;
    let mut found = Collected::default();
    let report = with_memory(&choice, |memory| {
        fsck::check(device, &choice, memory, options, &mut found)
    });
    let report = report
        .ok_or(CheckError::Memory)?
        .map_err(CheckError::Read)?;
    Ok(Checked {
        choice,
        report,
        findings: found.findings,
        groups: found.groups,
    })
}

/// Check an image under a shared lock. `None` if it is not format 2.
pub fn check(path: &Path, options: Options) -> Result<Option<Checked>, CheckError> {
    let mut image: ReadOnlyImage = checked_image(path).map_err(CheckError::Image)?;
    let failed = |e| CheckError::Image(FsckError::Open(e));
    if !detect(&mut image).map_err(failed)? {
        return Ok(None);
    }
    check_on(&mut image, options).map(Some)
}

/// List the summary blocks that differ from the bitmap. With `apply`, lock an
/// offline working copy and rewrite them. The image is never written otherwise,
/// and nothing is written if anything else is wrong.
pub fn repair_summaries(path: &Path, apply: bool) -> Result<SummaryRepair, SummaryError> {
    let image = |e| SummaryError::Check(CheckError::Image(e));
    let mut device = if apply {
        Image::open_repair(path).map_err(|e| image(e.into()))?
    } else {
        // A preview takes the shared lock of a check and cannot write.
        return preview(path);
    };
    repair_on(&mut device, true)
}

/// A reader that refuses every write.
struct Preview(ReadOnlyImage);

impl ReadBlocks for Preview {
    type Error = io::Error;
    fn capacity(&mut self) -> io::Result<u64> {
        self.0.capacity()
    }
    fn read(&mut self, block: u64, out: &mut Block) -> io::Result<()> {
        self.0.read(block, out)
    }
}

impl astrafs_core::BlockDevice for Preview {
    fn write(&mut self, _: u64, _: &Block) -> io::Result<()> {
        Err(io::ErrorKind::PermissionDenied.into())
    }
    fn flush(&mut self) -> io::Result<()> {
        Err(io::ErrorKind::PermissionDenied.into())
    }
}

fn preview(path: &Path) -> Result<SummaryRepair, SummaryError> {
    let image = checked_image(path).map_err(|e| SummaryError::Check(CheckError::Image(e)))?;
    repair_on(&mut Preview(image), false)
}

fn repair_on<D: astrafs_core::BlockDevice<Error = io::Error>>(
    device: &mut D,
    apply: bool,
) -> Result<SummaryRepair, SummaryError> {
    let failed = |e| SummaryError::Check(CheckError::Image(FsckError::Open(e)));
    if !detect(device).map_err(failed)? {
        return Err(SummaryError::NotFormat2);
    }
    let choice = opened(device).map_err(SummaryError::Check)?;
    let mut blocks = Vec::new();
    let result = with_memory(&choice, |memory| {
        let planned = &mut |group, block| blocks.push((group, block));
        fsck::repair_summaries(
            device,
            &choice,
            memory,
            apply,
            &mut Collected::default(),
            planned,
        )
    });
    let repair = result
        .ok_or(SummaryError::Check(CheckError::Memory))?
        .map_err(SummaryError::Repair)?;
    Ok(SummaryRepair { repair, blocks })
}

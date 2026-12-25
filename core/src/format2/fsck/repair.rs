// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Offline repair of summary blocks, which are derived from the bitmap.
//!
//! The volume must need no replay, and nothing but the summaries may be wrong.
//! The repair reads the bitmap homes, builds each damaged summary block anew,
//! writes it in place and flushes once. It also flushes if it finds nothing to
//! write, for the cached blocks of a repair that did not finish. A crash leaves each block old, new or
//! torn. All three are summaries to repair, so the repair can run again.

use super::{Code, Counts, GroupReport, Memory, Options, ReadError, Report, Sink, check};
use crate::{
    Block, BlockDevice,
    format2::{
        envelope::{Context, Generation},
        error::Error,
        free::{Bitmap, Summary},
        header::HeaderChoice,
        journal::storage::Pages,
        layout::{MAX_GROUPS, SUMMARY_ENTRIES_PER_BLOCK},
    },
};

/// Why nothing was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairRefusal {
    /// Recovery has to run first.
    Replay,
    /// Something other than a summary is wrong.
    Finding(Code),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairError<E> {
    /// The check before the repair could not read a block. Nothing was written.
    Read(ReadError<E>),
    Refused(RepairRefusal),
    /// A bitmap block changed after the check. Summary blocks may have changed.
    Changed(Error),
    /// Reading a bitmap block or writing `block` failed. Summary blocks may have changed.
    Io {
        block: u64,
        error: E,
    },
    /// The flush failed. Summary blocks may have changed.
    Flush(E),
    /// The check after the repair could not read a block.
    Recheck(ReadError<E>),
    /// The check after the repair still finds something.
    Verification,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Repair {
    /// The check before the repair.
    pub report: Report,
    /// Summary blocks that are wrong. With `apply` they were written.
    pub blocks: u64,
    pub applied: bool,
}

/// Findings that a repair of the summaries removes or may leave.
const fn permitted(code: Code) -> bool {
    matches!(
        code,
        Code::SummaryBlock | Code::SummaryEntry | Code::CleanFlag | Code::FreeCount
    )
}

fn admit(report: &Report) -> Result<(), RepairRefusal> {
    if let Some((code, _)) = report.counts.iter().find(|(code, _)| !permitted(*code)) {
        return Err(RepairRefusal::Finding(code));
    }
    if report.pending != 0 {
        return Err(RepairRefusal::Replay);
    }
    Ok(())
}

/// Takes no findings, for the check after a repair.
struct Quiet;

impl Sink for Quiet {
    fn finding(&mut self, _: &super::Finding) {}
    fn group(&mut self, _: &GroupReport) {}
}

/// Passes everything on and keeps the newest sequence of each group.
struct Newest<'s> {
    sink: &'s mut dyn Sink,
    of: [u64; MAX_GROUPS as usize + 1],
}

impl Sink for Newest<'_> {
    fn finding(&mut self, finding: &super::Finding) {
        self.sink.finding(finding);
    }
    fn group(&mut self, report: &GroupReport) {
        if let Some(newest) = self.of.get_mut(report.group.id() as usize) {
            *newest = report.newest;
        }
        self.sink.group(report);
    }
}

const fn left(counts: &Counts) -> u64 {
    counts.of(Code::SummaryBlock) + counts.of(Code::SummaryEntry)
}

/// Check the volume and list its wrong summary blocks through `planned`, with
/// the group of each. With `apply`, rewrite them, flush, and check again.
///
/// The caller holds the volume alone. A wrong advisory free count is reported
/// and stays, because the anchor is not derived data.
pub fn repair_summaries<D: BlockDevice, P: Pages + ?Sized>(
    device: &mut D,
    choice: &HeaderChoice,
    memory: &mut Memory<'_, P>,
    apply: bool,
    sink: &mut dyn Sink,
    planned: &mut dyn FnMut(u32, u64),
) -> Result<Repair, RepairError<D::Error>> {
    let options = Options::default();
    let mut sink = Newest {
        sink,
        of: [0; MAX_GROUPS as usize + 1],
    };
    let report = check(device, choice, memory, options, &mut sink).map_err(RepairError::Read)?;
    admit(&report).map_err(RepairError::Refused)?;
    let mut repair = Repair {
        report,
        blocks: 0,
        applied: false,
    };
    if left(&report.counts) == 0 {
        if apply {
            // An interrupted repair may have left good blocks in a cache.
            device.flush().map_err(RepairError::Flush)?;
        }
        return Ok(repair);
    }
    let decoded = choice.decoded();
    for id in 1..=decoded.header.groups {
        let Some(context) = Context::new(decoded, id) else {
            continue;
        };
        for index in 0..context.group.summary_blocks() {
            let [new, old] = &mut memory.buffers.work;
            let address = context.group.summary_start() + index;
            let newest = Generation::AtMost(sink.of[id as usize]);
            build(device, &context, index, newest, new, old)?;
            let io = |error| RepairError::Io {
                block: address,
                error,
            };
            device.read(address, old).map_err(io)?;
            if same(old, new, address, newest, &context) {
                continue;
            }
            repair.blocks += 1;
            planned(id, address);
            if apply {
                device.write(address, new).map_err(io)?;
            }
        }
    }
    if !apply {
        return Ok(repair);
    }
    device.flush().map_err(RepairError::Flush)?;
    let after = check(device, choice, memory, options, &mut Quiet).map_err(RepairError::Recheck)?;
    if admit(&after).is_err() || left(&after.counts) != 0 {
        return Err(RepairError::Verification);
    }
    repair.applied = true;
    Ok(repair)
}

/// Whether the old block is valid and has the same entries. Its generation is
/// its own.
fn same(old: &Block, new: &Block, address: u64, newest: Generation, context: &Context) -> bool {
    Summary::decode(old, address, newest, context).is_ok() && old[64..4092] == new[64..4092]
}

/// The summary block that follows from the bitmap homes. Its generation is the
/// newest of theirs, which the check has compared with the newest sequence.
fn build<D: BlockDevice>(
    device: &mut D,
    context: &Context,
    index: u64,
    limit: Generation,
    out: &mut Block,
    page: &mut Block,
) -> Result<(), RepairError<D::Error>> {
    let group = &context.group;
    let address = group.summary_start() + index;
    Summary::blank(address, context, out).map_err(RepairError::Changed)?;
    let first = index * SUMMARY_ENTRIES_PER_BLOCK;
    let last = (first + SUMMARY_ENTRIES_PER_BLOCK).min(group.bitmap_blocks());
    let mut newest = 1;
    for k in first..last {
        let block = group.bitmap_start() + k;
        device
            .read(block, page)
            .map_err(|error| RepairError::Io { block, error })?;
        let bitmap = Bitmap::decode(page, block, limit, context).map_err(RepairError::Changed)?;
        newest = newest.max(bitmap.envelope().generation);
        Summary::set(out, (k - first) as usize, bitmap.summary());
    }
    Summary::reseal(out, address, newest, context).map_err(RepairError::Changed)
}

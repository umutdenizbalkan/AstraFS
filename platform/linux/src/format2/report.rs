// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What the recovery of a mount tells the operator. It writes line by line from
//! the records that recovery has anyway and keeps nothing.

use astrafs_core::format2::{
    Context,
    journal::{
        recover::{Evidence, Recovery},
        scan::DiscardCause,
    },
};
use std::io::{self, StderrLock, Write};

/// Standard error behind a buffer that needs no allocation. A recovery prints between its
/// scan and its first write, where a shortage of memory must not matter any more.
struct Lines<'a> {
    out: StderrLock<'a>,
    buffer: [u8; 4096],
    length: usize,
}

impl Write for Lines<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.length == self.buffer.len() {
            self.flush()?;
        }
        let free = &mut self.buffer[self.length..];
        let count = free.len().min(bytes.len());
        free[..count].copy_from_slice(&bytes[..count]);
        self.length += count;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        let length = std::mem::take(&mut self.length);
        self.out.write_all(&self.buffer[..length])
    }
}

/// Write to standard error now. A closed one must not end the mount.
pub(super) fn print(f: impl FnOnce(&mut dyn Write) -> io::Result<()>) {
    let mut out = Lines {
        out: io::stderr().lock(),
        buffer: [0; 4096],
        length: 0,
    };
    let _ = f(&mut out).and_then(|()| out.flush());
}

/// Everything that recovery gives up or installs damaged. Nothing for a clean
/// journal or an ordinary replay. The caller prints it before recovery writes,
/// because afterwards the journal does not show it any more.
pub(super) fn losses(
    out: &mut dyn Write,
    context: &Context,
    evidence: &Evidence<'_>,
) -> io::Result<()> {
    let group = context.group.id();
    let found = evidence.classification;
    for i in 0..found.transactions {
        let Some(record) = found.transaction(evidence.records, context, i) else {
            continue;
        };
        let own = evidence.damage.iter().skip(record.first_damage);
        for d in own.take(record.damage) {
            writeln!(
                out,
                "astrafs: warning: group {group}: transaction {} is kept, but a data block that \
                 it wrote is damaged: inode {}, file block {}, block {}",
                record.sequence, d.inode, d.logical, d.physical
            )?;
        }
    }
    let Some(discard) = &found.discarded else {
        return Ok(());
    };
    write!(
        out,
        "astrafs: warning: group {group}: recovery discards the newest transaction {}, whose \
         descriptor is at block {}: ",
        discard.sequence, discard.position
    )?;
    match &discard.cause {
        DiscardCause::Image { entry, home, error } => {
            write!(out, "its journal image {entry}")?;
            let place = context
                .group
                .image_address(discard.position, (*entry).into());
            if let Some(place) = place {
                write!(out, " at block {place}")?;
            }
            write!(out, " for block {home} is not valid ({error})")?;
        }
        DiscardCause::Data(d) => write!(
            out,
            "a data block that it wrote is damaged: inode {}, file block {}, block {}",
            d.inode, d.logical, d.physical
        )?,
    }
    writeln!(
        out,
        ". Either its commit was interrupted and never acknowledged, or it was damaged later. The \
         journal cannot tell which. The group continues after transaction {}. After this \
         recovery no check shows the discarded one again",
        found.newest
    )
}

/// The counts of a finished recovery, for `--stats`.
pub(super) fn counts(
    out: &mut dyn Write,
    context: &Context,
    recovery: &Recovery,
) -> io::Result<()> {
    let found = &recovery.classification;
    let copies = found.tails.lost_copies();
    write!(
        out,
        "astrafs: group {}: recovery: newest transaction {}, {} replayed with {} images, {} \
         discarded, {} damaged data blocks, stop {:?}, {} tail copies repaired",
        context.group.id(),
        found.newest,
        found.transactions,
        found.images,
        usize::from(found.discarded.is_some()),
        found.damage,
        found.stop,
        recovery.tail_repairs,
    )?;
    for (i, slot) in copies.enumerate() {
        let before = if i == 0 { " at block" } else { "," };
        write!(out, "{before} {}", context.group.tail_address(slot))?;
    }
    writeln!(
        out,
        ", {} summary blocks rebuilt, {:?}, then {:?}",
        recovery.summaries_rebuilt, found.reads, recovery.traffic
    )
}

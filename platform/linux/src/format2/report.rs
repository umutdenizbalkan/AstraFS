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
    names::NameError,
    query::FileError,
    view::ViewError,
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

/// The places that a mount names at most. A process may read a damaged block again and
/// again, and an image can have any number of them.
pub(super) const NAMED: usize = 64;

/// The kind of a failure, and its block, inode and file block as far as they are known.
type Where = (u8, u64, u64, u64);

/// The blocks that requests could not use since the mount. Each is named once.
pub(super) struct Failures {
    places: [Where; NAMED],
    count: usize,
}

/// What there is to say about one more failure.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Say {
    /// It is no failure of a block.
    Nothing,
    /// The same place was named before, or the last line has said that no more follow.
    Known,
    Place,
    /// The first one that has no room any more.
    NoMore,
}

impl Failures {
    pub const fn new() -> Self {
        Self {
            places: [(0, 0, 0, 0); NAMED],
            count: 0,
        }
    }

    pub fn note(&mut self, error: &FileError<io::Error>) -> Say {
        let place = match error {
            FileError::Damaged {
                inode,
                logical,
                physical,
            } => (0, *physical, *inode, *logical),
            FileError::Unread {
                inode,
                logical,
                physical,
                ..
            } => (1, *physical, *inode, *logical),
            FileError::Inode(NameError::View(ViewError::Read { block, .. })) => (2, *block, 0, 0),
            FileError::Inode(NameError::View(ViewError::Structure(e))) => {
                (3, e.address.unwrap_or(0), 0, 0)
            }
            _ => return Say::Nothing,
        };
        if self.count > NAMED || self.places[..self.count].contains(&place) {
            return Say::Known;
        }
        self.count += 1;
        let Some(free) = self.places.get_mut(self.count - 1) else {
            return Say::NoMore;
        };
        *free = place;
        Say::Place
    }
}

/// One failure of [`Failures::note`]. A wrong digest, a device that cannot read and damaged
/// metadata have lines of their own.
pub(super) fn failure(
    out: &mut dyn Write,
    group: u32,
    say: &Say,
    error: &FileError<io::Error>,
) -> io::Result<()> {
    if matches!(say, Say::Nothing | Say::Known) {
        return Ok(());
    }
    write!(out, "astrafs: warning: group {group}: ")?;
    if *say == Say::NoMore {
        return writeln!(
            out,
            "requests fail at more than {NAMED} places. The others are not named here. After the \
             unmount `astrafs check --data` counts the damaged blocks"
        );
    }
    match error {
        FileError::Damaged {
            inode,
            logical,
            physical,
        } => writeln!(
            out,
            "the contents of inode {inode}, file block {logical}, block {physical} do not match \
             their digest. Requests that need the block fail"
        ),
        FileError::Unread {
            inode,
            logical,
            physical,
            error,
        } => writeln!(
            out,
            "the device cannot read inode {inode}, file block {logical}, block {physical}: {error}"
        ),
        FileError::Inode(NameError::View(ViewError::Read { block, error })) => {
            writeln!(
                out,
                "the device cannot read the metadata block {block}: {error}"
            )
        }
        FileError::Inode(NameError::View(ViewError::Structure(error))) => {
            writeln!(out, "metadata is damaged: {error}")
        }
        _ => Ok(()),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    const fn damaged(logical: u64) -> FileError<io::Error> {
        FileError::Damaged {
            inode: 2,
            logical,
            physical: 100 + logical,
        }
    }

    #[test]
    fn each_place_is_named_once_and_only_so_many() {
        let mut failures = Failures::new();
        let mut lines = Vec::new();
        for _ in 0..3 {
            for logical in 0..NAMED as u64 + 9 {
                let error = damaged(logical);
                let say = failures.note(&error);
                failure(&mut lines, 7, &say, &error).unwrap();
            }
        }
        let lines = String::from_utf8(lines).unwrap();
        let lines: Vec<_> = lines.lines().collect();
        assert_eq!(lines.len(), NAMED + 1);
        for (logical, line) in lines[..NAMED].iter().enumerate() {
            let place = format!(
                "group 7: the contents of inode 2, file block {logical}, block {} do not match",
                100 + logical
            );
            assert!(line.contains(&place), "{line}");
        }
        assert!(lines[NAMED].contains("more than 64 places"), "{lines:?}");
    }

    /// The same block can fail in several ways, and what is no failure of a block has no line.
    #[test]
    fn each_kind_has_its_line() {
        let gone = || io::Error::other("gone");
        let unread = FileError::Unread {
            inode: 2,
            logical: 3,
            physical: 103,
            error: gone(),
        };
        let metadata = FileError::Inode(NameError::View(ViewError::Read {
            block: 103,
            error: gone(),
        }));
        let mut failures = Failures::new();
        for (error, text) in [
            (damaged(3), "do not match their digest"),
            (unread, "cannot read inode 2, file block 3, block 103: gone"),
            (metadata, "cannot read the metadata block 103: gone"),
        ] {
            let say = failures.note(&error);
            assert_eq!(say, Say::Place);
            let mut line = Vec::new();
            failure(&mut line, 1, &say, &error).unwrap();
            let line = String::from_utf8(line).unwrap();
            assert!(line.contains(text) && line.ends_with('\n'), "{line}");
            assert_eq!(failures.note(&error), Say::Known);
        }
        for error in [
            FileError::Range,
            FileError::Inode(NameError::NotFound),
            FileError::Inode(NameError::View(ViewError::Stopped)),
        ] {
            assert_eq!(failures.note(&error), Say::Nothing);
        }
    }
}

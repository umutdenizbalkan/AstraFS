// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Admit whole sets before any session is opened. The backing descriptor
//! and its failure latch outlive every grant, including on a scoped thread.

use super::{Backing, Group, Image, Mutex, Result, invalid};
use crate::Workspace;
use astrafs_core::{
    BLOCK_SIZE, Header, discover,
    fs::{FileError, FileSystem},
    group::GroupTable,
    journal::MAX_UPDATES,
};
use std::{
    io,
    path::Path,
    sync::{Arc, atomic::Ordering},
};

/// One exclusively locked grouped file. A reservation is independent of
/// journal commit. It does not confer atomicity across groups.
pub struct GroupVolume {
    backing: Arc<Backing>,
    header: Header,
    table: GroupTable,
    claimed: Mutex<u64>,
}

fn bit(group: Group) -> u64 {
    // Group is constructed only by a validated table (IDs 1 through 64).
    1u64 << (group.id() - 1)
}

impl GroupVolume {
    /// Validate the shared directory. Local recovery runs on writer reopen.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut image = Image::open(path)?;
        let (probe, table) =
            discover(&mut image, &mut [0; BLOCK_SIZE]).map_err(crate::operation_error)?;
        Ok(Self {
            backing: image.backing,
            header: probe.header,
            table: table.ok_or_else(|| invalid("expected a grouped volume"))?,
            claimed: Mutex::new(0),
        })
    }

    pub fn table(&self) -> GroupTable {
        self.table
    }

    pub fn requires_reopen(&self) -> bool {
        self.backing.failed.load(Ordering::Acquire)
    }

    /// Reserve distinct IDs together, returning writers in increasing ID
    /// order. A conflict returns WouldBlock without holding a partial set.
    /// No waiting for a group, callbacks or disk I/O under the admission lock.
    pub fn try_claim(&self, ids: &[u32]) -> Result<Vec<GroupWriter<'_>>> {
        if ids.is_empty() || ids.len() > self.table.count() as usize {
            return Err(invalid("invalid number of storage groups"));
        }
        let mut mask = 0;
        for &id in ids {
            let group = self
                .table
                .group(id)
                .ok_or_else(|| invalid("no such storage group"))?;
            if mask & bit(group) != 0 {
                return Err(invalid("duplicate storage group"));
            }
            mask |= bit(group);
        }
        let mut writers = Vec::with_capacity(ids.len());
        {
            let mut claimed = self.claimed.lock().map_err(|_| self.backing.stop())?;
            self.backing.healthy()?;
            if *claimed & mask != 0 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            *claimed |= mask;
        }
        for group in self.table.groups().filter(|g| mask & bit(*g) != 0) {
            writers.push(GroupWriter {
                volume: self,
                group,
                image: Image {
                    backing: Arc::clone(&self.backing),
                    group: Some(group),
                    fresh: false,
                },
            });
        }
        Ok(writers)
    }
}

/// Exclusive, movable permit for one group's namespace. The backing image
/// stays private. Releasing this permit never clears a device failure.
pub struct GroupWriter<'v> {
    volume: &'v GroupVolume,
    group: Group,
    image: Image,
}

impl GroupWriter<'_> {
    pub fn group(&self) -> Group {
        self.group
    }

    /// Validate this group's snapshot before installing any redo. Each
    /// concurrent session needs a separate workspace and handle table.
    pub fn reopen<'d, 'a>(
        &'d mut self,
        work: &'a mut Workspace,
    ) -> std::result::Result<FileSystem<'d, 'a, Image, MAX_UPDATES>, FileError<io::Error>> {
        work.reopen_claimed(&mut self.image, self.group, self.volume.header)
    }
}

impl Drop for GroupWriter<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.volume.backing.failed.store(true, Ordering::Release);
        }
        match self.volume.claimed.lock() {
            Ok(mut mask) => *mask &= !bit(self.group),
            Err(_) => {
                self.volume.backing.failed.store(true, Ordering::Release);
            }
        }
    }
}

#[cfg(test)]
mod tests;

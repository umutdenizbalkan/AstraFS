// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Changes of the attributes of an inode: permissions, owners and explicit times.
//!
//! An [`AttributeUpdate`] names the fields that change. All others stay: the type, the
//! identity with its generation, the birth time, links, size, blocks and the data fork
//! with its digests. A request with a size goes through
//! [`Files::truncate_with`](super::files::Files::truncate_with), so that both are in one
//! record. Whether the caller may do this is not a question here.

use super::{
    alloc::{Operation, Plan, Purpose},
    inode::{InodeRecord, Timestamp},
    journal::storage::Pages,
    mutate::{Editor, Memory},
    names::{InodeId, NameError, ruled},
    namespace::{Namespace, check_time, recorded},
    query::sound_inode,
    reclaim::stored_with_orphan,
};
use crate::ReadBlocks;

/// The fields to change. `None` leaves one as it is, which is not the same as a time that
/// is set to its old value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AttributeUpdate {
    /// The low 12 mode bits.
    pub permissions: Option<u16>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub atime: Option<Timestamp>,
    pub mtime: Option<Timestamp>,
}

impl AttributeUpdate {
    /// Nothing to change.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.permissions.is_none_or(|p| p <= 0o7777)
            && self.atime.is_none_or(check_time)
            && self.mtime.is_none_or(check_time)
    }

    /// Replace the named fields. The caller has stamped the record before.
    pub(crate) const fn apply(&self, record: &mut InodeRecord) {
        if let Some(permissions) = self.permissions {
            record.mode = (record.mode & !0o7777) | permissions;
        }
        if let Some(uid) = self.uid {
            record.uid = uid;
        }
        if let Some(gid) = self.gid {
            record.gid = gid;
        }
        if let Some(atime) = self.atime {
            record.atime = atime;
        }
        if let Some(mtime) = self.mtime {
            record.mtime = mtime;
        }
    }
}

impl<D: ReadBlocks, P: Pages + ?Sized, W: Memory> Namespace<'_, '_, '_, '_, D, P, W> {
    /// Change attributes of an inode of any type. One that has lost its last name is
    /// found while it [is open](Self::is_open).
    ///
    /// `now` becomes the change time, and the change counter goes on by one, also if the
    /// new values are the old ones. An empty update changes nothing at all. Logs one
    /// block, the inode leaf, and takes no new one.
    ///
    /// A record that contradicts itself is refused like in the operations on names and
    /// files, before anything is promised: a new version of it would hide where the damage
    /// came from. The number of a device is none of this and stays the business of whoever
    /// asks for it.
    ///
    /// Returns the record that this plan stores, or the one that stays if there is nothing
    /// to change. It is what a caller can tell about the inode after the commit, without a
    /// read that could fail then.
    pub fn set_attributes<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        id: InodeId,
        update: &AttributeUpdate,
        now: Timestamp,
    ) -> Result<InodeRecord, NameError<D::Error>> {
        if !update.is_valid() || !check_time(now) {
            return Err(NameError::Attributes);
        }
        let is_open = self.is_open;
        let mut e = self.edit(plan)?;
        recorded(|told| e.run(|e| e.set_attributes(id, update, now, is_open, told)))
    }
}

impl<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized> Editor<'_, '_, '_, '_, '_, D, P, Q> {
    /// See [`Namespace::set_attributes`]. `told` gets the record.
    #[inline(always)]
    fn set_attributes(
        &mut self,
        id: InodeId,
        update: &AttributeUpdate,
        now: Timestamp,
        is_open: &dyn Fn(u64) -> bool,
        told: &mut InodeRecord,
    ) -> Result<(), NameError<D::Error>> {
        let number = self.here(id)?;
        self.find_named(number, is_open, told)?;
        if update.is_empty() {
            return Ok(());
        }
        self.reserve(
            Operation::AttributeChange,
            Purpose::Deletion,
            0,
            [(0, 0); 2],
            0,
        )?;
        let result = self.update(number, None, |record| {
            record.stamp(now, false);
            update.apply(record);
            *told = *record;
            Ok(())
        });
        self.finish(result)
    }

    /// The inode `number`, if it has a name or is open.
    #[inline(never)]
    fn find_named(
        &mut self,
        number: u64,
        is_open: &dyn Fn(u64) -> bool,
        told: &mut InodeRecord,
    ) -> Result<(), NameError<D::Error>> {
        self.look(|view, work| {
            ruled(view, work, |view, work| {
                // The orphan tree is only read for an inode without a name.
                let kept = match stored_with_orphan(view, number, false, work.near, told)? {
                    Ok(kept) => kept,
                    Err(error) => return Ok(Err(error)),
                };
                if !kept.exists || !(told.links != 0 || is_open(number)) {
                    return Err(NameError::NotFound);
                }
                Ok(sound_inode(told, view.horizon(), view.context()))
            })
        })
    }
}

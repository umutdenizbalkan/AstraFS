// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use super::{InodeId, InodeKind, Metadata, MetadataError as Error};
use crate::Extent;

pub const MAX_NAME_LEN: usize = 255;

/// One raw byte name in a parent directory. Names have no UTF-8 requirement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirEntry {
    parent: InodeId,
    target: InodeId,
    len: u8,
    name: [u8; MAX_NAME_LEN],
}

impl DirEntry {
    pub(super) fn validate_name(name: &[u8]) -> Result<(), Error> {
        if name.len() > MAX_NAME_LEN {
            return Err(Error::NameTooLong);
        }
        if matches!(name, b"" | b"." | b"..") || name.contains(&0) || name.contains(&b'/') {
            return Err(Error::InvalidName);
        }
        Ok(())
    }

    // Only called with a validated name.
    pub(super) fn new(parent: InodeId, name: &[u8], target: InodeId) -> Self {
        let mut bytes = [0; MAX_NAME_LEN];
        bytes[..name.len()].copy_from_slice(name);
        Self {
            parent,
            target,
            len: name.len() as u8,
            name: bytes,
        }
    }

    pub fn name(&self) -> &[u8] {
        &self.name[..self.len as usize]
    }

    pub(super) fn parent(&self) -> InodeId {
        self.parent
    }

    pub fn target(&self) -> InodeId {
        self.target
    }
}

impl<const N: usize> Metadata<'_, N> {
    fn parent_of(&self, id: InodeId) -> Result<Option<InodeId>, Error> {
        match self.inode(id)?.kind {
            InodeKind::Directory { parent } => Ok(parent),
            InodeKind::File => Err(Error::NotDirectory),
        }
    }

    /// Direct children in raw byte order. Dot entries are implicit.
    pub fn entries(&self, parent: InodeId) -> Result<impl Iterator<Item = &DirEntry>, Error> {
        self.parent_of(parent)?;
        let items = self.entries.active();
        let first = items.partition_point(|item| item.as_ref().is_some_and(|e| e.parent < parent));
        Ok(items[first..]
            .iter()
            .flatten()
            .take_while(move |e| e.parent == parent))
    }

    // One lower bound serves both lookup and ordered insertion.
    fn locate(&self, parent: InodeId, name: &[u8]) -> Result<(usize, Option<InodeId>), Error> {
        self.parent_of(parent)?;
        DirEntry::validate_name(name)?;
        let items = self.entries.active();
        let key = (parent, name);
        let i =
            items.partition_point(|item| item.as_ref().is_some_and(|e| (e.parent, e.name()) < key));
        let target = items
            .get(i)
            .and_then(Option::as_ref)
            .filter(|e| (e.parent, e.name()) == key)
            .map(|e| e.target);
        Ok((i, target))
    }

    fn vacancy(&self, parent: InodeId, name: &[u8]) -> Result<usize, Error> {
        let (index, found) = self.locate(parent, name)?;
        if found.is_some() {
            return Err(Error::AlreadyExists);
        }
        if self.entries.full() {
            return Err(Error::EntriesFull);
        }
        Ok(index)
    }

    pub fn lookup(&self, parent: InodeId, name: &[u8]) -> Result<InodeId, Error> {
        self.locate(parent, name)?.1.ok_or(Error::EntryNotFound)
    }

    fn create(&mut self, parent: InodeId, name: &[u8], kind: InodeKind) -> Result<InodeId, Error> {
        let index = self.vacancy(parent, name)?;
        let id = self.insert_inode(kind)?;
        self.entries.insert(index, DirEntry::new(parent, name, id));
        Ok(id)
    }

    /// Insert an empty regular file and its first name.
    pub fn create_file(&mut self, parent: InodeId, name: &[u8]) -> Result<InodeId, Error> {
        self.create(parent, name, InodeKind::File)
    }

    pub fn create_directory(&mut self, parent: InodeId, name: &[u8]) -> Result<InodeId, Error> {
        self.create(
            parent,
            name,
            InodeKind::Directory {
                parent: Some(parent),
            },
        )
    }

    /// Add a hard link to an existing regular file.
    pub fn link(&mut self, parent: InodeId, name: &[u8], file: InodeId) -> Result<(), Error> {
        let index = self.vacancy(parent, name)?;
        let slot = self.file_slot(file)?;
        let links = self
            .record(slot)
            .links
            .checked_add(1)
            .ok_or(Error::LinkOverflow)?;
        self.entries
            .insert(index, DirEntry::new(parent, name, file));
        self.record_mut(slot).links = links;
        Ok(())
    }

    /// Move or rename one entry without replacing another entry. The source
    /// slot is reusable even if no spare directory storage is available.
    pub fn move_entry(
        &mut self,
        from: InodeId,
        name: &[u8],
        to: InodeId,
        new_name: &[u8],
    ) -> Result<(), Error> {
        let (old, target) = self.locate(from, name)?;
        let id = target.ok_or(Error::EntryNotFound)?;
        if (from, name) == (to, new_name) {
            return Ok(());
        }
        let (new, occupied) = self.locate(to, new_name)?;
        if occupied.is_some() {
            return Err(Error::AlreadyExists);
        }
        let slot = self.slot(id)?;
        if from != to && matches!(self.record(slot).kind, InodeKind::Directory { .. }) {
            // Directories have one parent and no hard links. Reject any move
            // placing the source in its own subtree before changing a parent.
            let mut ancestor = Some(to);
            while let Some(dir) = ancestor {
                if dir == id {
                    return Err(Error::DirectoryCycle);
                }
                ancestor = self.parent_of(dir)?;
            }
            self.record_mut(slot).kind = InodeKind::Directory { parent: Some(to) };
        }
        self.entries.erase(old..old + 1);
        let adjusted = new - usize::from(old < new);
        self.entries
            .insert(adjusted, DirEntry::new(to, new_name, id));
        Ok(())
    }

    // Only the handle owner calls this on the last close of an unlinked file.
    pub(crate) fn reclaim_unlinked(
        &mut self,
        id: InodeId,
        scratch: &mut [Option<Extent>],
    ) -> Result<(), Error> {
        let slot = self.file_slot(id)?;
        if self.record(slot).links == 0 {
            self.shrink(slot, 0, scratch)?;
            self.retire(id, slot);
        }
        Ok(())
    }

    /// Remove one name. The last link reclaims all blocks before dropping
    /// the inode. See resize for the scratch requirement. No open handles exist.
    pub fn unlink(
        &mut self,
        parent: InodeId,
        name: &[u8],
        scratch: &mut [Option<Extent>],
    ) -> Result<(), Error> {
        self.remove_entry(parent, name, false, scratch)
    }

    pub(crate) fn remove_entry(
        &mut self,
        parent: InodeId,
        name: &[u8],
        keep_open: bool,
        scratch: &mut [Option<Extent>],
    ) -> Result<(), Error> {
        let (i, target) = self.locate(parent, name)?;
        let id = target.ok_or(Error::EntryNotFound)?;
        let slot = self.slot(id)?;
        let inode = self.record(slot);
        if inode.links > 1 || (keep_open && inode.kind == InodeKind::File) {
            self.record_mut(slot).links -= 1;
        } else {
            match inode.kind {
                InodeKind::File => self.shrink(slot, 0, scratch)?,
                InodeKind::Directory { .. } => {
                    if self.entries(id)?.next().is_some() {
                        return Err(Error::DirectoryNotEmpty);
                    }
                }
            }
            self.retire(id, slot);
        }
        self.entries.erase(i..i + 1);
        Ok(())
    }
}

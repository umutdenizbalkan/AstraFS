// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Directory entries, link counts and the way from each directory to the root.

use super::{Code, Detail, group::Checker};
use crate::{
    Block, ReadBlocks,
    format2::{
        dir::{DirEntry, DirLeaf, entry_key},
        error::{Error, Field, Problem, Structure},
        inode::{FileType, InodeRecord},
        journal::storage::Pages,
    },
};

const NUMBER: u64 = (1 << 56) - 1;
const KIND: u64 = 0xf << 56;
const ORPHAN: u64 = 1 << 60;
const CURSOR: u64 = 1 << 61;
/// On the way that is being followed.
const PATH: u64 = 1 << 62;
/// The way from here is known.
const DONE: u64 = 1 << 63;
const NOBODY: u32 = u32::MAX;

/// What the check keeps of one inode. The table is sorted by number.
#[derive(Debug, Clone, Copy, Default)]
pub struct InodeSlot {
    /// Bits 0 to 55 are the number, 56 to 59 the type, then the marks above.
    word: u64,
    /// The parent of a directory, or the cursor of a pending truncate.
    other: u64,
    pub(super) links: u32,
    /// Entries that name the inode.
    names: u32,
    /// Entries of a directory that name a directory.
    below: u32,
    /// The slot of the directory with the first entry.
    holder: u32,
}

const _: () = assert!(size_of::<InodeSlot>() == 32);

impl InodeSlot {
    pub(super) fn of(record: &InodeRecord) -> Self {
        let kind = record.file_type().map_or(0, FileType::entry_kind);
        let is_dir = record.file_type() == Some(FileType::Directory);
        Self {
            word: record.number | u64::from(kind) << 56,
            other: if is_dir { record.type_word } else { 0 },
            links: record.links,
            names: 0,
            below: 0,
            holder: NOBODY,
        }
    }

    pub(super) const fn number(&self) -> u64 {
        self.word & NUMBER
    }

    const fn kind(&self) -> u8 {
        ((self.word & KIND) >> 56) as u8
    }

    pub(super) const fn is(&self, kind: FileType) -> bool {
        self.kind() == kind.entry_kind()
    }

    pub(super) fn find(slots: &[Self], number: u64) -> Option<usize> {
        slots.binary_search_by_key(&number, Self::number).ok()
    }

    pub(super) const fn set_orphan(&mut self) {
        self.word |= ORPHAN;
    }

    /// Only for a regular file.
    pub(super) const fn set_cursor(&mut self, cursor: u64) {
        self.word |= CURSOR;
        self.other = cursor;
    }

    pub(super) const fn cursor(&self) -> Option<u64> {
        if self.word & CURSOR == 0 {
            None
        } else {
            Some(self.other)
        }
    }

    const fn has(&self, mark: u64) -> bool {
        self.word & mark != 0
    }
}

/// The names of one hash bucket of one directory, each with its length before
/// it. Keys rise, so a bucket ends where the next one begins, and it has at
/// most 128 names of at most 255 bytes.
pub(super) struct Bucket<'b> {
    bytes: &'b mut [u8],
    used: usize,
    hash: Option<u64>,
}

impl<'b> Bucket<'b> {
    pub fn new(pages: &'b mut [Block; 8]) -> Self {
        Self {
            bytes: pages.as_flattened_mut(),
            used: 0,
            hash: None,
        }
    }

    /// Add a name, and return whether the bucket had it.
    fn add(&mut self, hash: u64, name: &[u8]) -> bool {
        if self.hash != Some(hash) {
            self.hash = Some(hash);
            self.used = 0;
        }
        let mut at = 0;
        while at < self.used {
            let end = at + 1 + usize::from(self.bytes[at]);
            if &self.bytes[at + 1..end] == name {
                return true;
            }
            at = end;
        }
        let end = at + 1 + name.len();
        if let Some(room) = self.bytes.get_mut(at..end) {
            room[0] = name.len() as u8;
            room[1..].copy_from_slice(name);
            self.used = end;
        }
        false
    }
}

impl<D: ReadBlocks, P: Pages + ?Sized> Checker<'_, '_, D, P> {
    /// The entries of one leaf of the directory in slot `own`.
    pub fn names(
        &mut self,
        leaf: &DirLeaf<'_>,
        slots: &mut [InodeSlot],
        own: usize,
        bucket: &mut Bucket<'_>,
        hidden: bool,
    ) {
        for entry in (0..leaf.len()).filter_map(|i| leaf.entry(i)) {
            self.report.entries += 1;
            self.name(&entry, leaf.envelope().address, slots, own, bucket, hidden);
        }
    }

    fn name(
        &mut self,
        entry: &DirEntry<'_>,
        address: u64,
        slots: &mut [InodeSlot],
        own: usize,
        bucket: &mut Bucket<'_>,
        hidden: bool,
    ) {
        let holder = slots[own].number();
        let at = (Some(address), Some(holder));
        let detail = Detail::Entry {
            key: entry.key,
            target: entry.inode,
        };
        let computed = entry_key(&self.context.hash_key, entry.name, 0).unwrap_or(0);
        if entry.key >> 7 != computed >> 7 {
            let problem = Problem::Recomputed {
                stored: entry.key,
                computed: computed | (entry.key & 0x7f),
            };
            let error = Error::new(Structure::DirEntry, Field::Key, problem);
            self.add(Code::EntryKey, at.0, at.1, Detail::Error(error));
        }
        if bucket.add(entry.key >> 7, entry.name) {
            self.add(Code::DuplicateName, at.0, at.1, detail);
        }
        let Some(target) = InodeSlot::find(slots, entry.inode) else {
            if !hidden {
                self.add(Code::EntryTarget, at.0, at.1, detail);
            }
            return;
        };
        let is_dir = slots[target].is(FileType::Directory);
        if slots[target].kind() != entry.kind {
            self.add(Code::EntryType, at.0, at.1, detail);
        }
        if is_dir && slots[target].other != holder {
            let counts = Detail::Count {
                stored: slots[target].other,
                found: holder,
            };
            self.add(Code::Parent, at.0, Some(entry.inode), counts);
        }
        if is_dir {
            slots[own].below = slots[own].below.saturating_add(1);
        }
        let slot = &mut slots[target];
        slot.names = slot.names.saturating_add(1);
        if slot.holder == NOBODY {
            slot.holder = own as u32;
        }
    }

    /// Step 5. `whole` tells whether every entry was seen, and `orphans`
    /// whether every orphan record was.
    pub fn links(&mut self, slots: &mut [InodeSlot], whole: bool, orphans: bool) {
        for i in 0..slots.len() {
            let slot = slots[i];
            let inode = Some(slot.number());
            let is_root = slot.number() == 1;
            let is_dir = slot.is(FileType::Directory);
            if slot.links == 0 && !slot.has(ORPHAN) && orphans && !is_root {
                self.add(Code::OrphanMissing, None, inode, Detail::None);
            }
            // The entries that were seen suffice for this one.
            if is_dir && slot.names > u32::from(!is_root) {
                let detail = Detail::Count {
                    stored: u64::from(!is_root),
                    found: slot.names.into(),
                };
                self.add(Code::DirectoryNames, None, inode, detail);
            }
            let removed = slot.links == 0 && slot.names == 0 && !is_root;
            let found = if is_dir && !removed {
                2 + u64::from(slot.below)
            } else {
                slot.names.into()
            };
            if whole && u64::from(slot.links) != found {
                let stored = slot.links.into();
                self.add(
                    Code::LinkCount,
                    None,
                    inode,
                    Detail::Count { stored, found },
                );
            }
            if is_dir {
                self.follow(slots, i, whole);
            }
        }
    }

    /// Follow the holders from directory `from` upwards. Each slot is passed
    /// once, because the way ends at the first one that is done. Only the top
    /// of a lost part is reported, and one directory of each cycle.
    fn follow(&mut self, slots: &mut [InodeSlot], from: usize, whole: bool) {
        let mut at = from;
        while !slots[at].has(PATH | DONE) {
            slots[at].word |= PATH;
            let slot = slots[at];
            if slot.number() == 1 {
                break;
            }
            if slot.holder == NOBODY {
                if whole && slot.links != 0 {
                    self.add(Code::Unreachable, None, Some(slot.number()), Detail::None);
                }
                break;
            }
            at = slot.holder as usize;
            if slots[at].has(PATH) {
                self.add(Code::Cycle, None, Some(slots[at].number()), Detail::None);
                break;
            }
        }
        let mut at = from;
        while slots[at].has(PATH) {
            slots[at].word = slots[at].word & !PATH | DONE;
            if slots[at].holder == NOBODY {
                break;
            }
            at = slots[at].holder as usize;
        }
    }
}

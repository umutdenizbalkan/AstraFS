// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Journal-backed file operations for a single storage group.
//! Each persistent mutation commits its complete
//! write set before making it visible. Handles belong to one live session.

#[cfg(feature = "experimental-commit")]
pub mod group_commit;
mod io;

use crate::{
    Block, BlockDevice, DirEntry, Extent, FreshImage, Inode, InodeId, InodeKind, Metadata,
    MetadataError, RecoveryError, RecoveryLimits, RecoveryStorage,
    btree::DEFAULT_FANOUT,
    group::GroupTable,
    journal::{
        BlockKind, CatalogFormat, Journal, JournalError, JournalLayout, JournalState, MAX_UPDATES,
        Transaction,
    },
    metadata::pages::published_at,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileError<E> {
    Journal(JournalError<E>),
    Recovery(RecoveryError<E>),
    Metadata(MetadataError),
    InvalidBuffers,
    InvalidHandle,
    HandlesFull,
    HandleExhausted,
    AccessDenied,
    OffsetOverflow,
}

impl<E> From<MetadataError> for FileError<E> {
    fn from(e: MetadataError) -> Self {
        Self::Metadata(e)
    }
}

impl<E> From<JournalError<E>> for FileError<E> {
    fn from(e: JournalError<E>) -> Self {
        Self::Journal(e)
    }
}

impl<E> From<RecoveryError<E>> for FileError<E> {
    fn from(e: RecoveryError<E>) -> Self {
        Self::Recovery(e)
    }
}

type Result<T, E> = core::result::Result<T, FileError<E>>;

/// Two equally sized metadata banks, one scratch block, W journal images
/// (including catalog staging and any cache), and free-map scratch space.
pub struct FileStorage<'a, const W: usize, const N: usize = DEFAULT_FANOUT> {
    pub banks: [RecoveryStorage<'a, N>; 2],
    pub scratch: &'a mut Block,
    pub images: &'a mut [Block; W],
    pub reclaim: &'a mut [Option<Extent>],
}

impl<const W: usize, const N: usize> FileStorage<'_, W, N> {
    fn validate<E>(&self) -> Result<(), E> {
        let [a, b] = &self.banks;
        if !(1..=MAX_UPDATES).contains(&W)
            || N < 4
            || !N.is_multiple_of(2)
            || a.inodes.is_empty()
            || a.pages.is_empty()
            || a.pages.len() != b.pages.len()
            || a.inodes.len() != b.inodes.len()
            || a.entries.len() != b.entries.len()
            || a.mappings.len() != b.mappings.len()
            || a.free.len() != b.free.len()
        {
            return Err(FileError::InvalidBuffers);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    ReadWrite,
}

#[derive(Clone, Copy)]
struct OpenFile {
    id: InodeId,
    serial: u64,
    cursor: u64,
    access: Access,
}

/// Caller-owned open file descriptions. Reusing this table for a new
/// session requires ending all uses of the old session's handles.
pub struct HandleTable<const H: usize> {
    volume: [u8; 16],
    slots: [Option<OpenFile>; H],
}

impl<const H: usize> Default for HandleTable<H> {
    fn default() -> Self {
        Self {
            volume: [0; 16],
            slots: [None; H],
        }
    }
}

/// Copying a handle shares its cursor. Closing any copy invalidates them all.
/// Two independent opens have different cursors and close separately.
#[derive(Debug, Clone, Copy)]
pub struct Handle<'a> {
    volume: &'a [u8; 16],
    slot: usize,
    serial: u64,
}

impl Handle<'_> {
    pub fn volume_id(&self) -> [u8; 16] {
        *self.volume
    }
}

// Read mappings directly from the live bank until the first mutable
// access. A pure overwrite needs neither a bank copy nor a dirty hint.
struct Draft<'m, 'a, const N: usize> {
    live: &'m Metadata<'a, N>,
    private: &'m mut Metadata<'a, N>,
    dirty: bool,
}

impl<'a, const N: usize> Draft<'_, 'a, N> {
    fn get(&self) -> &Metadata<'a, N> {
        if self.dirty { self.private } else { self.live }
    }

    fn modify(&mut self) -> &mut Metadata<'a, N> {
        if !self.dirty {
            self.private.copy_from(self.live);
            self.dirty = true;
        }
        self.private
    }
}

/// Exclusive session. Ordinary mutations finish checkpointing before return.
/// Only the optional group-commit experiment can retain a pending checkpoint.
pub struct FileSystem<'d, 'a, D, const W: usize, const N: usize = DEFAULT_FANOUT> {
    journal: Journal<'d, D>,
    live: Metadata<'a, N>,
    draft: Metadata<'a, N>,
    scratch: &'a mut Block,
    images: &'a mut [Block; W],
    reclaim: &'a mut [Option<Extent>],
    volume: &'a [u8; 16],
    handles: &'a mut [Option<OpenFile>],
    last_serial: u64,
}

impl<'d, 'a, D: FreshImage, const W: usize, const N: usize> FileSystem<'d, 'a, D, W, N> {
    /// Initialize a fresh device with W log slots and one metadata home.
    /// Success includes a durable catalog for the empty root.
    pub fn format<const H: usize>(
        device: &'d mut D,
        volume_id: [u8; 16],
        storage: FileStorage<'a, W, N>,
        handles: &'a mut HandleTable<H>,
    ) -> Result<Self, D::Error> {
        Self::initialize(device, volume_id, storage, handles, CatalogFormat::Compact)
    }

    /// Opt in to the version 2 root and four reserved record pages. W
    /// includes the entire metadata reservation and at least one data slot.
    pub fn format_paged<const H: usize>(
        device: &'d mut D,
        volume_id: [u8; 16],
        storage: FileStorage<'a, W, N>,
        handles: &'a mut HandleTable<H>,
    ) -> Result<Self, D::Error> {
        Self::initialize(device, volume_id, storage, handles, CatalogFormat::Paged)
    }

    /// Opt in to incremental version 3. W reserves five buffers for the
    /// installed catalog, five for staging and at least one for file data.
    pub fn format_incremental<const H: usize>(
        device: &'d mut D,
        volume_id: [u8; 16],
        storage: FileStorage<'a, W, N>,
        handles: &'a mut HandleTable<H>,
    ) -> Result<Self, D::Error> {
        Self::initialize(
            device,
            volume_id,
            storage,
            handles,
            CatalogFormat::Incremental,
        )
    }

    fn initialize<const H: usize>(
        device: &'d mut D,
        volume_id: [u8; 16],
        storage: FileStorage<'a, W, N>,
        handles: &'a mut HandleTable<H>,
        format: CatalogFormat,
    ) -> Result<Self, D::Error> {
        storage.validate()?;
        if storage.banks[0].free.is_empty() {
            return Err(FileError::InvalidBuffers);
        }
        let journal = Journal::initialize(
            device,
            volume_id,
            W.checked_sub(format.cache_slots())
                .ok_or(FileError::InvalidBuffers)?,
            format.slots() as u64,
            format,
            storage.scratch,
        )?;
        Self::start_empty(journal, storage, handles)
    }

    /// Initialize independent version 4 journals with a shared pair of
    /// volume headers. Publish neither header until all roots are durable.
    pub fn format_grouped<const H: usize>(
        device: &mut D,
        volume_id: [u8; 16],
        count: u32,
        mut storage: FileStorage<'_, W, N>,
        handles: &mut HandleTable<H>,
    ) -> Result<GroupTable, D::Error> {
        storage.validate()?;
        if storage.banks[0].free.is_empty() {
            return Err(FileError::InvalidBuffers);
        }
        let geometry = crate::volume::geometry(device).map_err(JournalError::Volume)?;
        let capacity = W
            .checked_sub(CatalogFormat::Incremental.cache_slots())
            .ok_or(FileError::InvalidBuffers)?;
        let table =
            GroupTable::new(geometry, count, capacity).ok_or(JournalError::InvalidLayout)?;
        let header = crate::Header {
            geometry,
            volume_id,
            generation: core::num::NonZeroU64::MIN,
        };
        let io = |source| JournalError::Io {
            phase: crate::journal::Phase::Initialize,
            source,
        };
        if !device.claim_fresh().map_err(io)? {
            return Err(JournalError::Volume(crate::Error::NotFresh).into());
        }
        for group in table.groups() {
            let layout =
                JournalLayout::grouped(header, group).ok_or(JournalError::InvalidLayout)?;
            let journal = Journal::initialize_controls(device, layout, storage.scratch)?;
            let [a, b] = &mut storage.banks;
            let bank = FileStorage::<W, N> {
                banks: [a.reborrow(), b.reborrow()],
                scratch: storage.scratch,
                images: storage.images,
                reclaim: storage.reclaim,
            };
            FileSystem::start_empty(journal, bank, handles)?;
        }
        table.encode(header, storage.scratch);
        for block in [0, 1] {
            device.write(block, storage.scratch).map_err(io)?;
            device.flush().map_err(io)?;
        }
        Ok(table)
    }

    fn start_empty<const H: usize>(
        journal: Journal<'d, D>,
        storage: FileStorage<'a, W, N>,
        handles: &'a mut HandleTable<H>,
    ) -> Result<Self, D::Error> {
        let mut fs = Self::start(journal, storage, handles, |journal, _, _, a| {
            Ok(Metadata::for_empty_group(
                journal.layout(),
                a.pages,
                a.inodes,
                a.entries,
                a.mappings,
                a.free,
            )?)
        })?;
        fs.edit(|_, _, _, _| Ok(()))?;
        Ok(fs)
    }
}

impl<'d, 'a, D: BlockDevice, const W: usize, const N: usize> FileSystem<'d, 'a, D, W, N> {
    /// Validate the catalog and finish any committed redo before opening.
    pub fn reopen<const H: usize>(
        device: &'d mut D,
        storage: FileStorage<'a, W, N>,
        handles: &'a mut HandleTable<H>,
    ) -> Result<Self, D::Error> {
        Self::reopen_if(device, storage, handles, |_, _| true)
    }

    /// Check platform limits against the validated checkpoint or committed
    /// snapshot. Rejection leaves the device untouched. If accepted, replay
    /// uses precisely the already validated buffers, without a second read.
    pub fn reopen_if<const H: usize>(
        device: &'d mut D,
        storage: FileStorage<'a, W, N>,
        handles: &'a mut HandleTable<H>,
        accept: impl FnOnce(JournalLayout, &Metadata<'_, N>) -> bool,
    ) -> Result<Self, D::Error> {
        Self::reopen_with_policy(device, storage, handles, RecoveryLimits::default(), accept)
    }

    /// Apply budgets during parsing, then check the validated snapshot
    /// against platform policy before any installation.
    pub fn reopen_with_policy<const H: usize>(
        device: &'d mut D,
        storage: FileStorage<'a, W, N>,
        handles: &'a mut HandleTable<H>,
        limits: RecoveryLimits,
        accept: impl FnOnce(JournalLayout, &Metadata<'_, N>) -> bool,
    ) -> Result<Self, D::Error> {
        storage.validate()?;
        let journal = Journal::open(device, storage.scratch)?;
        Self::resume(journal, storage, handles, limits, accept)
    }

    /// Open only the named storage group. IDs and handles belong to its
    /// namespace. A shared device error ends this exclusive session.
    pub fn reopen_group<const H: usize>(
        device: &'d mut D,
        id: u32,
        storage: FileStorage<'a, W, N>,
        handles: &'a mut HandleTable<H>,
    ) -> Result<Self, D::Error> {
        Self::reopen_group_with_policy(
            device,
            id,
            storage,
            handles,
            RecoveryLimits::default(),
            |_, _| true,
        )
    }

    pub fn reopen_group_with_policy<const H: usize>(
        device: &'d mut D,
        id: u32,
        storage: FileStorage<'a, W, N>,
        handles: &'a mut HandleTable<H>,
        limits: RecoveryLimits,
        accept: impl FnOnce(JournalLayout, &Metadata<'_, N>) -> bool,
    ) -> Result<Self, D::Error> {
        storage.validate()?;
        let journal = Journal::open_group(device, id, storage.scratch)?;
        Self::resume(journal, storage, handles, limits, accept)
    }

    fn resume<const H: usize>(
        journal: Journal<'d, D>,
        storage: FileStorage<'a, W, N>,
        handles: &'a mut HandleTable<H>,
        limits: RecoveryLimits,
        accept: impl FnOnce(JournalLayout, &Metadata<'_, N>) -> bool,
    ) -> Result<Self, D::Error> {
        let format = journal.layout().catalog_format();
        if W < format.slots() + format.cache_slots() {
            return Err(FileError::InvalidBuffers);
        }
        Self::start(
            journal,
            storage,
            handles,
            |journal, scratch, images, bank| {
                Ok(journal.recover_if(scratch, images, bank, limits, accept)?)
            },
        )
    }

    fn start<const H: usize>(
        mut journal: Journal<'d, D>,
        storage: FileStorage<'a, W, N>,
        handles: &'a mut HandleTable<H>,
        load: impl FnOnce(
            &mut Journal<'d, D>,
            &mut Block,
            &mut [Block],
            RecoveryStorage<'a, N>,
        ) -> Result<Metadata<'a, N>, D::Error>,
    ) -> Result<Self, D::Error> {
        let FileStorage {
            banks: [a, b],
            scratch,
            images,
            reclaim,
        } = storage;
        let live = load(&mut journal, scratch, images, a)?;
        let draft = live.draft(b.pages, b.inodes, b.entries, b.mappings, b.free)?;
        handles.volume = journal.layout().header().volume_id;
        handles.slots.fill(None);
        Ok(Self {
            journal,
            live,
            draft,
            scratch,
            images,
            reclaim,
            volume: &handles.volume,
            handles: &mut handles.slots,
            last_serial: 0,
        })
    }

    pub fn state(&self) -> JournalState {
        self.journal.state()
    }

    fn ready(&self) -> Result<(), D::Error> {
        self.journal.clean_sequence()?;
        Ok(())
    }

    // The immutable after-images stay borrowed until the checkpoint completes.
    // Any earlier error drops the transaction and leaves the live bank alone.
    fn edit<T>(
        &mut self,
        change: impl for<'b> FnOnce(
            &mut Draft<'_, 'a, N>,
            &mut [Option<Extent>],
            &mut Transaction<'_, 'd, 'b, D>,
            &'b mut [Block],
        ) -> Result<T, D::Error>,
    ) -> Result<T, D::Error> {
        let layout = self.journal.layout();
        let mut slots = [None; W];
        let mut tx = self.journal.begin_snapshot(&mut slots)?;
        let mut draft = Draft {
            live: &self.live,
            private: &mut self.draft,
            dirty: false,
        };
        let format = layout.catalog_format();
        let (cache, staging) = self.images.split_at_mut(format.cache_slots());
        let (catalog, data) = staging.split_at_mut(format.slots());
        let result = change(&mut draft, self.reclaim, &mut tx, data)?;
        let metadata_dirty = draft.dirty;
        let sequence = tx.sequence();
        let incremental = format == CatalogFormat::Incremental;
        let mut refresh = 0;
        if !incremental || metadata_dirty || sequence == 1 {
            let view = draft.get().restart_view(self.reclaim)?;
            let previous = if sequence == 1 { &[][..] } else { &cache[..] };
            let active = draft
                .get()
                .encode_snapshot(layout, sequence, view, catalog, previous)?;
            let home = layout.metadata_range().start;
            for (i, page) in catalog[..active].iter().enumerate().skip(1) {
                if !incremental || published_at(page, sequence) {
                    tx.stage(BlockKind::Metadata, home + i as u64, page)?;
                }
            }
            if !incremental || published_at(&catalog[0], sequence) {
                tx.stage(BlockKind::Metadata, home, &catalog[0])?;
                if incremental {
                    refresh = active;
                }
            }
        }
        // A change confined to a pinned, unlinked inode may have no
        // persistent effect. Never publish an empty descriptor.
        if !tx.is_empty() {
            tx.commit(self.scratch)?;
            for (old, new) in cache.iter_mut().zip(&catalog[..refresh]) {
                if published_at(new, sequence) {
                    old.copy_from_slice(new);
                }
            }
        }
        if metadata_dirty {
            core::mem::swap(&mut self.live, &mut self.draft);
        }
        Ok(result)
    }

    fn change<T>(
        &mut self,
        op: impl FnOnce(
            &mut Metadata<'a, N>,
            &mut [Option<Extent>],
        ) -> core::result::Result<T, MetadataError>,
    ) -> Result<T, D::Error> {
        self.edit(|draft, scratch, _, _| Ok(op(draft.modify(), scratch)?))
    }

    /// Read current attributes by volume-local ID, including a pinned inode.
    pub fn inode(&self, id: InodeId) -> Result<Inode, D::Error> {
        self.ready()?;
        Ok(*self.live.inode(id)?)
    }

    pub fn layout(&self) -> crate::journal::JournalLayout {
        self.journal.layout()
    }

    pub fn lookup(&self, parent: InodeId, name: &[u8]) -> Result<InodeId, D::Error> {
        self.ready()?;
        Ok(self.live.lookup(parent, name)?)
    }

    pub fn entries(&self, parent: InodeId) -> Result<impl Iterator<Item = &DirEntry>, D::Error> {
        self.ready()?;
        Ok(self.live.entries(parent)?)
    }

    /// Currently allocatable blocks. Open files without names still pin storage.
    pub fn free_blocks(&self) -> Result<u64, D::Error> {
        self.ready()?;
        Ok(self.live.free_space().free_blocks())
    }

    pub fn mkdir(&mut self, parent: InodeId, name: &[u8]) -> Result<InodeId, D::Error> {
        self.change(|draft, _| draft.create_directory(parent, name))
    }

    pub fn rmdir(&mut self, parent: InodeId, name: &[u8]) -> Result<(), D::Error> {
        let id = self.lookup(parent, name)?;
        if self.live.inode(id)?.kind == InodeKind::File {
            return Err(MetadataError::NotDirectory.into());
        }
        self.change(|draft, scratch| draft.unlink(parent, name, scratch))
    }

    pub fn link(&mut self, parent: InodeId, name: &[u8], file: InodeId) -> Result<(), D::Error> {
        self.ready()?;
        // A stale numeric ID must not resurrect a detached file.
        if self.live.inode(file)?.links == 0 {
            return Err(MetadataError::InodeNotFound.into());
        }
        self.change(|draft, _| draft.link(parent, name, file))
    }

    fn is_open(&self, id: InodeId) -> bool {
        self.handles.iter().flatten().any(|file| file.id == id)
    }

    /// Replace an existing destination atomically. A directory can replace
    /// only an empty directory. Two names of the same inode are a no-op.
    pub fn rename(
        &mut self,
        from: InodeId,
        name: &[u8],
        to: InodeId,
        new_name: &[u8],
    ) -> Result<(), D::Error> {
        let src = self.lookup(from, name)?;
        let replacement = match self.live.lookup(to, new_name) {
            Ok(id) if id == src => return Ok(()),
            Ok(id) => {
                let source_dir = self.live.inode(src)?.kind != InodeKind::File;
                let target_dir = self.live.inode(id)?.kind != InodeKind::File;
                if source_dir && !target_dir {
                    return Err(MetadataError::NotDirectory.into());
                }
                if !source_dir && target_dir {
                    return Err(MetadataError::NotFile.into());
                }
                Some(self.is_open(id))
            }
            Err(MetadataError::EntryNotFound) => None,
            Err(e) => return Err(e.into()),
        };
        self.change(|draft, scratch| {
            if let Some(keep) = replacement {
                draft.remove_entry(to, new_name, keep, scratch)?;
            }
            draft.move_entry(from, name, to, new_name)
        })
    }

    pub fn unlink(&mut self, parent: InodeId, name: &[u8]) -> Result<(), D::Error> {
        let id = self.lookup(parent, name)?;
        if self.live.inode(id)?.kind != InodeKind::File {
            return Err(MetadataError::NotFile.into());
        }
        let keep = self.is_open(id);
        self.change(|draft, scratch| draft.remove_entry(parent, name, keep, scratch))
    }

    /// Preflight a batch of opens before a namespace change. An adapter
    /// must keep exclusive access and perform no intervening opens. Check
    /// both reusable slots and the non-reusable handle serials.
    pub fn check_handle_capacity(&self, needed: usize) -> Result<(), D::Error> {
        self.ready()?;
        let mut empty = self.handles.iter().filter(|slot| slot.is_none());
        if needed > 0 && empty.nth(needed - 1).is_none() {
            return Err(FileError::HandlesFull);
        }
        self.last_serial
            .checked_add(needed as u64)
            .ok_or(FileError::HandleExhausted)?;
        Ok(())
    }

    fn vacant(&self) -> Result<(usize, u64), D::Error> {
        self.ready()?;
        let slot = self
            .handles
            .iter()
            .position(Option::is_none)
            .ok_or(FileError::HandlesFull)?;
        let serial = self
            .last_serial
            .checked_add(1)
            .ok_or(FileError::HandleExhausted)?;
        Ok((slot, serial))
    }

    fn attach(&mut self, (slot, serial): (usize, u64), id: InodeId, access: Access) -> Handle<'a> {
        self.handles[slot] = Some(OpenFile {
            id,
            serial,
            cursor: 0,
            access,
        });
        self.last_serial = serial;
        Handle {
            volume: self.volume,
            slot,
            serial,
        }
    }

    /// Create exclusively and open. Reserve handle capacity before creating a name.
    pub fn create(
        &mut self,
        parent: InodeId,
        name: &[u8],
        access: Access,
    ) -> Result<Handle<'a>, D::Error> {
        let vacant = self.vacant()?;
        let id = self.change(|draft, _| draft.create_file(parent, name))?;
        Ok(self.attach(vacant, id, access))
    }

    pub fn open(
        &mut self,
        parent: InodeId,
        name: &[u8],
        access: Access,
    ) -> Result<Handle<'a>, D::Error> {
        let id = self.lookup(parent, name)?;
        self.open_inode(id, access)
    }

    /// Open an inode already resolved by a trusted namespace adapter.
    /// The caller is responsible for access policy and reference lifetime.
    pub fn open_inode(&mut self, id: InodeId, access: Access) -> Result<Handle<'a>, D::Error> {
        self.ready()?;
        if self.live.inode(id)?.kind != InodeKind::File {
            return Err(MetadataError::NotFile.into());
        }
        let vacant = self.vacant()?;
        Ok(self.attach(vacant, id, access))
    }

    fn file(&self, handle: Handle<'_>) -> Result<OpenFile, D::Error> {
        self.ready()?;
        // Table identity separates concurrent sessions even for cloned images
        // with identical volume IDs. A handle borrows its table until last use.
        if !core::ptr::eq(handle.volume, self.volume) {
            return Err(FileError::InvalidHandle);
        }
        self.handles
            .get(handle.slot)
            .copied()
            .flatten()
            .filter(|file| file.serial == handle.serial)
            .ok_or(FileError::InvalidHandle)
    }

    pub fn stat(&self, handle: Handle<'_>) -> Result<Inode, D::Error> {
        Ok(*self.live.inode(self.file(handle)?.id)?)
    }

    pub fn close(&mut self, handle: Handle<'_>) -> Result<(), D::Error> {
        let file = self.file(handle)?;
        if !self
            .handles
            .iter()
            .flatten()
            .any(|other| other.id == file.id && other.serial != file.serial)
        {
            // Final unlink already committed the post-close catalog. Last
            // close only releases the in-memory reservation.
            self.live.reclaim_unlinked(file.id, self.reclaim)?;
        }
        self.handles[handle.slot] = None;
        Ok(())
    }

    /// Commits already checkpoint on success. An explicit sync still
    /// issues a device flush and reports a lost acknowledgement.
    pub fn sync(&mut self) -> Result<(), D::Error> {
        Ok(self.journal.sync()?)
    }

    /// One journal per session means the barrier covers the entire group.
    pub fn fsync(&mut self, handle: Handle<'_>) -> Result<(), D::Error> {
        self.file(handle)?;
        self.sync()
    }
}

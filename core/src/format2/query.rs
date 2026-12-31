// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The mapping query and file reads of one group (META2c.3).
//!
//! [`map`] answers with one range of one kind. It merges neighboring items
//! that are contiguous logically and physically and share a state, whatever
//! their generations and wherever a leaf ends. On disk only items with equal
//! generations merge, so an answer can span many items. It visits at most
//! [`QUERY_LEAVES`] mapping leaves.
//!
//! **Sequences.** An [`OpenFile`] carries the file's mapping sequence in
//! memory. Every change of the mapping gives it a new value, also a change
//! that only an open plan holds. The rules for a caller that caches answers:
//!
//! - Keep one `OpenFile` for each inode while any answer about it may be
//!   cached. A new one starts its count again, so an answer must not outlive
//!   the `OpenFile` that it came from.
//! - Hold the inode's mapping lock across a query, across a change, and across
//!   the comparison with [`OpenFile::is_current`] and the use of an answer that
//!   follows it. The `&mut` of every changing operation asks for that.
//! - Call [`OpenFile::settle`] for every changed file when its plan has ended,
//!   by a commit or in any other way. No answer outlives the plan.
//! - An answer holds only in the view that gave it: [`Mapping::plan`] names the
//!   plan, or none for the committed state. While a plan has changed the file,
//!   both views are current under one sequence and can differ, so the sequence
//!   alone does not tell them apart. Use an answer of the committed state for
//!   readers and one of the plan for the plan's own work, and give the view to
//!   [`OpenFile::is_current`].
//! - An unlinked file has no name that could prove its use. Only the
//!   `OpenFile` inside an [`Opens`](super::opens::Opens) table reaches it.
//! - Edits through the public staging calls of the allocator know no
//!   `OpenFile`. Whoever makes them drops the answers about that file.

use super::{
    alloc::PlanError,
    envelope::Context,
    error::{Field, Problem},
    inode::{FileType, InodeRecord, MAX_SIZE, fork},
    journal::storage::Pages,
    mapping::{Item, ItemRef, MAX_LOGICAL, State, verify_digest},
    mutate::Memory,
    names::{InodeId, Judged, NameError, inode, judge, record_error, sound_directory},
    orphan::OrphanRecord,
    reclaim::stored_with_orphan,
    tree::{Cursor, Extents, FileMap, TreeError, extent_root, inline_of},
    view::{View, ViewError},
};
use crate::{Block, ReadBlocks};

/// Mapping leaves that one query visits at most: the first and 16 more.
pub const QUERY_LEAVES: u64 = 17;
/// Bytes per block.
pub(crate) const BLOCK: u64 = 4096;

/// Why a file operation did not happen. The comment names the Linux error for
/// each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileError<E> {
    /// The inode, a tree or the plan refused.
    Inode(NameError<E>),
    /// Neither a directory nor a regular file (`EINVAL`).
    NotRegular,
    /// Past the largest file size (`EFBIG`).
    TooLarge,
    /// An offset past the largest file size, or an empty range (`EINVAL`).
    Range,
    /// A file block does not match its digest (`EIO`). The structure of the
    /// group is sound and the group goes on.
    Damaged {
        inode: u64,
        logical: u64,
        physical: u64,
    },
    /// The device could not read a file block (`EIO`). The group goes on.
    Unread {
        inode: u64,
        logical: u64,
        physical: u64,
        error: E,
    },
    /// A truncate of this file is not finished, and the call would touch blocks past
    /// the end or make the file longer. Nothing has changed. Finish the truncate with
    /// [`Files::reclaim_inode`], a transaction for each call, and repeat the call. No
    /// error for user space.
    ///
    /// [`Files::reclaim_inode`]: super::files::Files::reclaim_inode
    Pending { inode: u64 },
    /// The budget of one chunk (98 images, 32 mapping leaves, 48 bitmap blocks)
    /// does not hold the first step and what prepares it. That takes a mapping of
    /// eight levels with two items of another writer that pass the end of their
    /// leaves. Nothing has changed. The
    /// numbers are upper bounds: what the preparations had changed, and the worst
    /// case of the step that found no room.
    Chunk {
        images: u64,
        leaves: u64,
        bitmaps: u64,
    },
}

impl<E, F> From<F> for FileError<E>
where
    NameError<E>: From<F>,
{
    fn from(error: F) -> Self {
        Self::Inode(error.into())
    }
}

/// An inode with its volatile mapping sequence. See the [module](self) for its
/// lifetime.
#[derive(Debug)]
pub struct OpenFile {
    id: InodeId,
    sequence: u64,
    pending: bool,
    /// The generation of the inode, if a table of open references holds this.
    held: Option<u64>,
}

impl OpenFile {
    /// For a file that has a name. This is no proof of an open reference, so an
    /// unlinked inode is not found through it.
    pub const fn new(id: InodeId) -> Self {
        Self {
            id,
            sequence: 0,
            pending: false,
            held: None,
        }
    }
    /// For an inode with an open reference.
    pub(crate) const fn held(id: InodeId, generation: u64) -> Self {
        Self {
            held: Some(generation),
            ..Self::new(id)
        }
    }
    pub const fn id(&self) -> InodeId {
        self.id
    }
    /// The current mapping sequence.
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }
    /// Whether an answer still describes the file in the view of the plan with
    /// the number `plan` ([`Plan::id`](super::alloc::Plan::id)), or in the
    /// committed state for `None`. The counter has 64 bits and does not come
    /// around.
    pub fn is_current(&self, mapping: &Mapping, plan: Option<u64>) -> bool {
        mapping.sequence == self.sequence && mapping.plan == plan
    }
    /// Whether an open plan may have changed the mapping.
    pub const fn is_pending(&self) -> bool {
        self.pending
    }
    /// The plan that changed the file has been committed or dropped.
    pub const fn settle(&mut self) {
        if self.pending {
            self.sequence = self.sequence.wrapping_add(1);
            self.pending = false;
        }
    }
    pub(crate) const fn change(&mut self) {
        self.sequence = self.sequence.wrapping_add(1);
        self.pending = true;
    }
}

/// What the caller wants to do with the range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    /// Ends at the file size, where the answer is [`Kind::Eof`].
    Read,
    /// The mapping as it is, up to the largest file size. A write reserves
    /// nothing here: the plan's write chooses its blocks itself.
    Write,
    /// Like `Write`.
    Zero,
    /// Like `Write`, so that it also shows what lies beyond the size.
    Report,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Data,
    /// Allocated and without contents. Reads as zeros.
    Unwritten,
    /// Reads as zeros.
    Hole,
    /// The offset is at or past the end for this intent.
    Eof,
}

/// One answer of [`map`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapping {
    pub kind: Kind,
    /// The first byte of the range, at or below the requested offset.
    pub offset: u64,
    /// Bytes from `offset` on. Can pass the requested range. To continue, ask
    /// for `offset + length`.
    pub length: u64,
    /// The device block that holds `offset`, for `Data` and `Unwritten`.
    pub physical: Option<u64>,
    /// The mapping sequence at the time of the answer.
    pub sequence: u64,
    /// The plan whose view gave the answer. `None` for the committed state.
    pub plan: Option<u64>,
}

/// A stored inode, linked or not, whose record agrees with itself.
pub(crate) fn stored_file<D: ReadBlocks>(
    view: &mut View<'_, D>,
    number: u64,
    page: &mut Block,
) -> Result<Judged<InodeRecord>, NameError<D::Error>> {
    let record = inode(view, number, page)?.ok_or(NameError::NotFound)?;
    let context = *view.context();
    let horizon = view.horizon();
    Ok(sound_file(&record, horizon, &context).map(|()| record))
}

/// Whether the record of a regular file or symlink agrees with itself: its blocks are
/// those of its inline items, and a tree has a block per level and one mapped
/// block at least.
pub(crate) fn sound_file(record: &InodeRecord, horizon: u64, context: &Context) -> Judged<()> {
    if !matches!(
        record.file_type(),
        Some(FileType::Regular | FileType::Symlink)
    ) || (record.data_format == fork::EMPTY && record.blocks == 0)
    {
        return Ok(());
    }
    let (counted, exact) = match extent_root(record)? {
        FileMap::Tree(root) => (u64::from(root.level()) + 2, false),
        FileMap::Inline => {
            let items = inline_of(record, horizon, context)?;
            let all = (0..items.len()).filter_map(|i| items.item(i, context));
            (all.map(|i| u64::from(i.item().blocks)).sum(), true)
        }
        FileMap::Empty | FileMap::Target => (0, true),
    };
    if record.blocks == counted || (!exact && record.blocks > counted) {
        return Ok(());
    }
    let problem = Problem::Recomputed {
        stored: record.blocks,
        computed: counted,
    };
    Err(record_error(Field::Blocks, problem))
}

/// Whether the record of an inode of any type agrees with itself. A directory that has
/// lost its name has lost its two links as well, and nothing else.
pub(crate) fn sound_inode(record: &InodeRecord, horizon: u64, context: &Context) -> Judged<()> {
    if record.file_type() != Some(FileType::Directory) {
        return sound_file(record, horizon, context);
    }
    if record.links != 0 {
        return sound_directory(record);
    }
    sound_directory(&InodeRecord {
        links: 2,
        ..*record
    })
}

/// The record of the regular file `file`, in the group of the view, goes to `told`. Returns
/// what is left to do for it. With `asks` also for a file with a name, which costs a walk
/// if the group has an orphan tree. An unlinked file needs a held `file`.
pub(crate) fn file<D: ReadBlocks>(
    view: &mut View<'_, D>,
    file: &OpenFile,
    asks: bool,
    page: &mut Block,
    told: &mut InodeRecord,
) -> Result<Option<OrphanRecord>, FileError<D::Error>> {
    let orphan = held(view, file, asks, page, told)?;
    match told.file_type() {
        Some(FileType::Regular) => Ok(orphan),
        Some(FileType::Directory) => Err(NameError::IsDirectory.into()),
        _ => Err(FileError::NotRegular),
    }
}

/// The same for a symbolic link.
pub(crate) fn link<D: ReadBlocks>(
    view: &mut View<'_, D>,
    file: &OpenFile,
    page: &mut Block,
    told: &mut InodeRecord,
) -> Result<(), FileError<D::Error>> {
    held(view, file, false, page, told)?;
    if told.file_type() == Some(FileType::Symlink) {
        Ok(())
    } else {
        Err(FileError::NotRegular)
    }
}

/// The inode of `file`, whatever it is, in `told`.
fn held<D: ReadBlocks>(
    view: &mut View<'_, D>,
    file: &OpenFile,
    asks: bool,
    page: &mut Block,
    told: &mut InodeRecord,
) -> Result<Option<OrphanRecord>, FileError<D::Error>> {
    let id = file.id;
    if id.group != view.context().group.id() {
        return Err(NameError::CrossGroup.into());
    }
    let orphan = judge(view, page, |view, page| {
        let kept = match stored_with_orphan(view, id.number, asks, page, told)? {
            Ok(kept) => kept,
            Err(error) => return Ok(Err(error)),
        };
        // The numbers of a group are never issued twice, so another generation
        // is a reference of another volume or time.
        let known = |generation| generation == told.generation;
        if !kept.exists || !file.held.map_or(told.links != 0, known) {
            return Err(NameError::NotFound);
        }
        Ok(sound_file(told, view.horizon(), view.context()).map(|()| kept.orphan))
    })?;
    Ok(orphan)
}

/// A range that grows with each item of a walk in order.
struct Answer {
    /// The block that the caller asks for.
    at: u64,
    kind: Kind,
    start: u64,
    end: u64,
    physical: u64,
}

impl Answer {
    /// Take the next item. Returns whether the one after it can still matter.
    fn take(&mut self, item: &Item) -> bool {
        if item.end() <= self.at {
            self.start = item.end();
            return true;
        }
        let kind = match item.state {
            State::Written => Kind::Data,
            State::Unwritten => Kind::Unwritten,
        };
        if self.kind == Kind::Hole {
            if item.logical > self.at {
                self.end = item.logical;
                return false;
            }
            self.kind = kind;
            self.start = item.logical;
            self.physical = item.physical;
        } else {
            let next = self.physical + (self.end - self.start);
            if (kind, item.logical, item.physical) != (self.kind, self.end, next) {
                return false;
            }
        }
        self.end = item.end();
        true
    }
}

/// The part of an item before block `cut`.
fn before(item: &Item, cut: u64) -> Option<Item> {
    let blocks = item.end().min(cut).checked_sub(item.logical)?;
    (blocks != 0).then(|| item.part(0, blocks as u32))
}

/// Where the block of `offset` lies, with everything around it that continues
/// the same mapping. Stops at a gap, at another state, at the end for this
/// intent, or before leaf 18. `length` names the caller's range and is only
/// checked: the answer does not end with it, as `doc/format1.md` asks.
pub fn map<D: ReadBlocks>(
    view: &mut View<'_, D>,
    file: &OpenFile,
    offset: u64,
    length: u64,
    intent: Intent,
    work: &mut impl Memory,
) -> Result<Mapping, FileError<D::Error>> {
    if offset > MAX_SIZE || length == 0 {
        return Err(FileError::Range);
    }
    let work = &mut work.lend();
    let (pages, near) = work.split(0);
    let plan = view.stamp().plan.map(|p| p.0);
    let asks = intent != Intent::Read;
    let mut record = InodeRecord::default();
    let orphan = self::file(view, file, asks, near, &mut record)?;
    // What a truncate has cut off is no part of the file any more.
    let cut = match orphan {
        Some(o) if o.kind.truncates() => record.size.div_ceil(BLOCK),
        _ => MAX_LOGICAL,
    };
    let limit = match intent {
        Intent::Read => record.size,
        Intent::Write | Intent::Zero | Intent::Report => MAX_SIZE,
    };
    if offset >= limit {
        return Ok(Mapping {
            kind: Kind::Eof,
            offset,
            length: 0,
            physical: None,
            sequence: file.sequence,
            plan,
        });
    }
    let at = offset / BLOCK;
    let last = limit.div_ceil(BLOCK);
    let mut answer = Answer {
        at,
        kind: Kind::Hole,
        start: 0,
        end: MAX_LOGICAL,
        physical: 0,
    };
    let context = *view.context();
    match extent_root(&record).map_err(ViewError::Structure)? {
        FileMap::Tree(root) => {
            let mut cursor = Cursor::seek(view, &root, at, pages)?;
            cursor.limit_leaves(QUERY_LEAVES);
            // An item further on may be known before the walk comes to it.
            let after = cursor.step_back(view)?;
            loop {
                let more = match cursor.next(view) {
                    Ok(Some(item)) => {
                        before(item.item(), cut).is_some_and(|item| answer.take(&item))
                    }
                    Ok(None) | Err(TreeError::Limit { .. }) => false,
                    Err(error) => return Err(error.into()),
                };
                if !more || (answer.kind != Kind::Hole && answer.end >= last) {
                    break;
                }
                if let (Kind::Hole, Some(after)) = (answer.kind, after) {
                    answer.end = if after < cut { after } else { MAX_LOGICAL };
                    break;
                }
            }
        }
        FileMap::Inline => {
            let items = inline_of(&record, view.horizon(), &context);
            let items = items.map_err(ViewError::Structure)?;
            for i in 0..items.len() {
                let item = items.item(i, &context);
                let Some(item) = item.and_then(|i| before(i.item(), cut)) else {
                    break;
                };
                if !answer.take(&item) {
                    break;
                }
            }
        }
        FileMap::Empty | FileMap::Target => {}
    }
    let start = answer.start * BLOCK;
    Ok(Mapping {
        kind: answer.kind,
        offset: start,
        length: (answer.end * BLOCK).min(limit) - start,
        physical: (answer.kind != Kind::Hole).then_some(answer.physical),
        sequence: file.sequence,
        plan,
    })
}

/// New file blocks of one open plan, in the caller's memory: one page for each
/// block and one table entry. They reach the device with the commit, so until
/// then the plan's reads come here.
#[derive(Debug)]
pub struct FileData<'d, S: Pages + ?Sized> {
    pages: &'d mut S,
    /// Address and page number. The first `count` in ascending order of the
    /// address, the rest are free pages.
    table: &'d mut [(u64, u32)],
    count: usize,
    owner: Option<super::view::ViewStamp>,
}

impl<'d, S: Pages + ?Sized> FileData<'d, S> {
    /// Room for `table.len()` blocks. A plan for the data-check order can commit
    /// 256.
    pub fn new(pages: &'d mut S, table: &'d mut [(u64, u32)]) -> Self {
        for (page, entry) in (0..).zip(table.iter_mut()) {
            *entry = (0, page);
        }
        Self {
            pages,
            table,
            count: 0,
            owner: None,
        }
    }

    /// The blocks in ascending order, for
    /// [`Allocator::commit`](super::alloc::Allocator::commit).
    pub fn blocks(&self) -> impl Iterator<Item = (u64, &Block)> {
        let used = self.table[..self.count].iter();
        used.filter_map(|(block, page)| Some((*block, self.pages.page(*page as usize)?)))
    }

    pub const fn len(&self) -> usize {
        self.count
    }
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Belong to the plan `owner` from now on. What another plan left here goes.
    pub(crate) fn bind(&mut self, owner: super::view::ViewStamp) {
        if self.owner != Some(owner) {
            self.owner = Some(owner);
            self.count = 0;
        }
    }

    pub(crate) fn is_of(&self, owner: &super::view::ViewStamp) -> bool {
        self.owner.as_ref() == Some(owner)
    }

    pub(crate) const fn capacity(&self) -> usize {
        self.table.len()
    }

    pub(crate) const fn free(&self) -> usize {
        self.table.len() - self.count
    }

    /// Make the next `blocks` free pages available.
    pub(crate) fn reserve(&mut self, blocks: usize) -> bool {
        // Free pages can be any, once blocks have been given up.
        let next = self.table[self.count..].iter().take(blocks);
        let most = next.map(|t| t.1 as usize + 1).max().unwrap_or(0);
        blocks <= self.free() && self.pages.reserve(most).is_ok()
    }

    /// Free page `index`, not yet a block.
    pub(crate) fn spare(&mut self, index: usize) -> Option<&mut Block> {
        let page = self.table.get(self.count + index)?.1;
        self.pages.page_mut(page as usize)
    }

    /// Give the first free page the address `block`, which has none yet.
    pub(crate) fn adopt(&mut self, block: u64) {
        let page = self.table[self.count].1;
        let at = self.table[..self.count].partition_point(|t| t.0 < block);
        self.table.copy_within(at..self.count, at + 1);
        self.table[at] = (block, page);
        self.count += 1;
    }

    fn find(&self, block: u64) -> Option<usize> {
        self.table[..self.count]
            .binary_search_by_key(&block, |t| t.0)
            .ok()
    }

    pub(crate) fn get(&self, block: u64) -> Option<&Block> {
        self.pages.page(self.table[self.find(block)?].1 as usize)
    }

    pub(crate) fn get_mut(&mut self, block: u64) -> Option<&mut Block> {
        let page = self.table[self.find(block)?].1;
        self.pages.page_mut(page as usize)
    }

    /// Forget `blocks` blocks from `start` on, as far as they are here.
    pub(crate) fn remove(&mut self, start: u64, blocks: u32) {
        let end = start + u64::from(blocks);
        let used = &mut self.table[..self.count];
        let from = used.partition_point(|t| t.0 < start);
        let to = used.partition_point(|t| t.0 < end);
        used[from..].rotate_left(to - from);
        self.count -= to - from;
    }
}

/// The contents of block `j` of a written item, checked against its digest if
/// the volume has digests. `staged` holds the blocks of the view's plan.
pub(crate) fn load<D: ReadBlocks, S: Pages + ?Sized>(
    view: &mut View<'_, D>,
    staged: Option<&FileData<'_, S>>,
    (inode, generation): (u64, u64),
    item: &ItemRef<'_>,
    j: u32,
    page: &mut Block,
) -> Result<(), FileError<D::Error>> {
    let block = item.item().physical + u64::from(j);
    let logical = item.item().logical + u64::from(j);
    let newest = view.stamp().base.newest();
    if item.item().data_generation > newest {
        let found = staged.and_then(|s| s.get(block));
        *page = *found.ok_or(PlanError::Data { block })?;
        return Ok(());
    }
    match view.read_data(block, page) {
        Ok(()) => {}
        Err(ViewError::Read { error, .. }) => {
            return Err(FileError::Unread {
                inode,
                logical,
                physical: block,
                error,
            });
        }
        Err(error) => return Err(error.into()),
    }
    let context = view.context();
    if context.features.integrity()
        && verify_digest(item, j, inode, generation, context, page).is_err()
    {
        return Err(FileError::Damaged {
            inode,
            logical,
            physical: block,
        });
    }
    Ok(())
}

/// Read from `offset` on into `out`, up to the file size. Returns the bytes
/// read. Holes and unwritten blocks give zeros without a device read. After an
/// error the bytes before it count, and the next read meets the error again.
///
/// So a short result is not always the end of the file. A caller that cannot
/// ask again needs [`read_whole`].
///
/// `staged` holds the new blocks of the view's plan. `None` for the committed
/// state.
pub fn read<D: ReadBlocks, S: Pages + ?Sized>(
    view: &mut View<'_, D>,
    staged: Option<&FileData<'_, S>>,
    file: &OpenFile,
    offset: u64,
    out: &mut [u8],
    work: &mut impl Memory,
) -> Result<usize, FileError<D::Error>> {
    let mut done = 0;
    match transfer(view, staged, file, offset, out, work, &mut done) {
        Err(FileError::Damaged { .. } | FileError::Unread { .. }) if done > 0 => Ok(done),
        result => result,
    }
}

/// As [`read`], with the same device reads, but any error up to the end of the
/// range or of the file is returned. A result shorter than `out` is always the
/// end of the file. After an error the contents of `out` mean nothing.
///
/// For callers that take a short result for the end of the file, such as a page
/// cache.
pub fn read_whole<D: ReadBlocks, S: Pages + ?Sized>(
    view: &mut View<'_, D>,
    staged: Option<&FileData<'_, S>>,
    file: &OpenFile,
    offset: u64,
    out: &mut [u8],
    work: &mut impl Memory,
) -> Result<usize, FileError<D::Error>> {
    transfer(view, staged, file, offset, out, work, &mut 0)
}

/// Fill `out` up to the end of the file. At an error `done` is the number of
/// bytes before the block that failed.
fn transfer<D: ReadBlocks, S: Pages + ?Sized>(
    view: &mut View<'_, D>,
    staged: Option<&FileData<'_, S>>,
    file: &OpenFile,
    offset: u64,
    out: &mut [u8],
    work: &mut impl Memory,
    done: &mut usize,
) -> Result<usize, FileError<D::Error>> {
    let work = &mut work.lend();
    let (pages, near) = work.split(0);
    let mut record = InodeRecord::default();
    self::file(view, file, false, near, &mut record)?;
    let left = record.size.saturating_sub(offset);
    let length = usize::try_from(left).unwrap_or(usize::MAX).min(out.len());
    let out = &mut out[..length];
    if out.is_empty() {
        return Ok(0);
    }
    out.fill(0);
    let end = offset + length as u64;
    let owner = (record.number, record.generation);
    let mut copy =
        |view: &mut View<'_, D>, item: &ItemRef<'_>| -> Result<(), FileError<D::Error>> {
            let own = item.item();
            if own.state == State::Unwritten {
                return Ok(());
            }
            let from = own.logical.max(offset / BLOCK);
            for block in from..own.end().min(end.div_ceil(BLOCK)) {
                let j = (block - own.logical) as u32;
                let start = (block * BLOCK).max(offset);
                let stop = (block * BLOCK + BLOCK).min(end);
                let (to, inside) = ((start - offset) as usize, (start % BLOCK) as usize);
                *done = to;
                load(view, staged, owner, item, j, near)?;
                let bytes = (stop - start) as usize;
                out[to..to + bytes].copy_from_slice(&near[inside..inside + bytes]);
            }
            Ok(())
        };
    let context = *view.context();
    match extent_root(&record).map_err(ViewError::Structure)? {
        FileMap::Tree(root) => {
            let mut cursor = Cursor::<Extents>::seek(view, &root, offset / BLOCK, pages)?;
            cursor.end_before(end.div_ceil(BLOCK));
            cursor.step_back(view)?;
            while let Some(item) = cursor.next(view)? {
                copy(view, &item)?;
            }
        }
        FileMap::Inline => {
            let items = inline_of(&record, view.horizon(), &context);
            let items = items.map_err(ViewError::Structure)?;
            (0..items.len())
                .filter_map(|i| items.item(i, &context))
                .try_for_each(|item| copy(view, &item))?;
        }
        FileMap::Empty | FileMap::Target => {}
    }
    Ok(length)
}

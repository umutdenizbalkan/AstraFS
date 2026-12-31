// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Symbolic links of one group (META2c.7).
//!
//! A target of up to 112 bytes lies in the inode. A longer one takes one new block,
//! which is written like file data: before the descriptor or with it, never through
//! the ring. With `INTEGRITY` it has a digest. A target never changes. It is checked
//! for its length and for NUL bytes, and not resolved.

use super::{
    alloc::{Content, Need, Operation, Plan, PlanError, Purpose, Request},
    files::{FileMemory, Files},
    inode::{FORK, FileType, InodeRecord, fork},
    journal::{
        descriptor::MAX_DATA_CHECK,
        storage::{Pages, Resource, ResourceError},
        writer::{CommitOrder, MAX_DATA},
    },
    mapping::{Binding, DIGEST, INLINE_KEY, ITEM_HEADER, Item, State},
    mutate::{Editor, Memory},
    names::{InodeId, NameError, check_target},
    namespace::{Attributes, New, recorded},
    query::{FileData, FileError, OpenFile, link, load},
    tree::{FileMap, extent_root, inline_of},
    view::{View, ViewError},
};
use crate::{ReadBlocks, format2::inode::Timestamp};

/// The longest target that lies in the inode.
pub const INLINE_TARGET: usize = FORK;

impl<D, P, S, W> Files<'_, '_, '_, '_, '_, D, P, S, W>
where
    D: ReadBlocks,
    P: Pages + ?Sized,
    S: Pages + ?Sized,
    W: FileMemory,
{
    /// Create a symbolic link to `target` and return its record. A plan that has
    /// one with a long target needs the same `data` until its commit.
    ///
    /// All of it is there after a crash, or nothing. A refusal leaves the plan and
    /// its data as they were. A read that fails after the first change makes the plan
    /// useless, as for every operation on names.
    pub fn symlink<Q: Pages + ?Sized>(
        &mut self,
        plan: &mut Plan<'_, Q>,
        parent: InodeId,
        name: &[u8],
        target: &[u8],
        attributes: &Attributes,
        now: Timestamp,
    ) -> Result<InodeRecord, NameError<D::Error>> {
        check_target(target).map_err(NameError::Target)?;
        self.ledger.ready(self.writer, plan)?;
        self.data.bind(plan.key());
        let most = match self.order {
            CommitOrder::DataCheck => usize::from(MAX_DATA_CHECK),
            CommitOrder::TwoFlush => MAX_DATA,
        };
        let data = &mut *self.data;
        let mut e = Editor::new(
            &mut *self.device,
            self.writer,
            &mut *self.ledger,
            plan,
            self.work.lend(),
            &mut self.counts,
        );
        let long = target.len() > INLINE_TARGET;
        let new = New {
            kind: FileType::Symlink,
            device: None,
            operation: if long {
                Operation::LongSymlink
            } else {
                Operation::Create
            },
            attributes,
            now,
        };
        let fill = |e: &mut Editor<'_, '_, '_, '_, '_, D, P, Q>, record: &mut InodeRecord, near| {
            record.size = target.len() as u64;
            if !long {
                record.data_format = fork::INLINE;
                record.data_bytes = target.len() as u16;
                record.fork[..target.len()].copy_from_slice(target);
                return Ok(());
            }
            // Pages first: a refused block is the only one that needs an undo.
            if data.len() >= most || !data.reserve(1) {
                return Err(PlanError::Resource(ResourceError {
                    resource: Resource::Pages,
                    limit: data.capacity().min(most) as u64,
                    needed: data.len() as u64 + 1,
                })
                .into());
            }
            let block = one_block(e, near)?;
            let item = Item {
                logical: 0,
                physical: block,
                blocks: 1,
                state: State::Written,
                allocation_generation: record.generation,
                data_generation: record.generation,
            };
            let page = data.spare(0).ok_or(PlanError::Data { block })?;
            page.fill(0);
            page[..target.len()].copy_from_slice(target);
            let context = *e.writer.context();
            let start = INLINE_KEY + ITEM_HEADER;
            record.data_format = fork::EXTENTS;
            record.data_bytes = start as u16;
            record.blocks = 1;
            record.fork[INLINE_KEY..start].copy_from_slice(&item.header());
            if context.features.integrity() {
                let binding =
                    Binding::for_item(&context, record.number, record.generation, &item, 0);
                let digest = binding.ok_or(PlanError::Data { block })?.digest(page);
                record.fork[start..start + DIGEST].copy_from_slice(&digest.to_le_bytes());
                record.data_bytes += DIGEST as u16;
            }
            data.adopt(block);
            Ok(())
        };
        recorded(|record| e.run(|e| e.create(parent, name, &new, record, fill)))
    }
}

/// Promise and allocate the block of a long target.
fn one_block<D: ReadBlocks, P: Pages + ?Sized, Q: Pages + ?Sized>(
    e: &mut Editor<'_, '_, '_, '_, '_, D, P, Q>,
    goal: u64,
) -> Result<u64, PlanError<D::Error>> {
    let need = Need::images(0).with(Purpose::Ordinary, 1);
    loop {
        match e.promise(&need) {
            Ok(()) => break,
            Err(PlanError::Budget { .. }) => {}
            Err(error) => return Err(error),
        }
    }
    let mut request = Request {
        goal,
        blocks: 1,
        least: 1,
        purpose: Purpose::Ordinary,
        content: Content::Data,
    };
    loop {
        match e.choose(&request) {
            Ok(run) => return Ok(run.start()),
            Err(PlanError::Budget { resume }) => request.goal = resume,
            Err(error) => return Err(error),
        }
    }
}

/// Copy the target of a symbolic link into `out`, as much as fits, and return its
/// length. `staged` holds the new blocks of the view's plan, `None` for the committed
/// state. Another kind of inode is [`FileError::NotRegular`] (`EINVAL`).
pub fn read_link<D: ReadBlocks, S: Pages + ?Sized>(
    view: &mut View<'_, D>,
    staged: Option<&FileData<'_, S>>,
    file: &OpenFile,
    out: &mut [u8],
    work: &mut impl Memory,
) -> Result<usize, FileError<D::Error>> {
    let work = work.lend();
    let page = work.near;
    let mut record = InodeRecord::default();
    link(view, file, page, &mut record)?;
    let length = record.size as usize;
    let most = length.min(out.len());
    match extent_root(&record).map_err(ViewError::Structure)? {
        FileMap::Target => out[..most].copy_from_slice(&record.fork[..most]),
        FileMap::Inline => {
            let context = *view.context();
            let items = inline_of(&record, view.horizon(), &context);
            let items = items.map_err(ViewError::Structure)?;
            // The record's checks ask for exactly one written block.
            let item = items.item(0, &context).ok_or(FileError::NotRegular)?;
            load(
                view,
                staged,
                (record.number, record.generation),
                &item,
                0,
                page,
            )?;
            out[..most].copy_from_slice(&page[..most]);
        }
        FileMap::Empty | FileMap::Tree(_) => return Err(FileError::NotRegular),
    }
    Ok(length)
}

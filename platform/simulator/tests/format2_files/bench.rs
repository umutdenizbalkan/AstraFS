// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! An open group with files, their models and one plan at a time.

use crate::{
    desk::volume,
    model::{BLOCK, FileOp, Model},
    rig::{Heap, store},
    world::{
        Cost, Op, PURPOSES, State, World, apply, at, attributes, on, open, recovered, state_of,
    },
};
use astrafs_core::{
    BlockDevice, ReadBlocks,
    format2::{
        Context,
        alloc::{Need, Plan, PlanError},
        files::{FileWork, Files, Truncated},
        inode::MAX_SIZE,
        journal::writer::{CommitOrder, Trigger},
        mkfs::Integrity,
        names::{InodeId, NameError},
        namespace::Namespace,
        query::{FileData, FileError, Intent, Kind, Mapping, OpenFile},
        view::{Committed, Counts},
    },
};
use astrafs_simulator::{Image, Simulator};
use std::collections::BTreeMap;

/// Integrity and the commit order that goes with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub integrity: Integrity,
    pub order: CommitOrder,
}

pub const PLAIN: Mode = Mode {
    integrity: Integrity::Off,
    order: CommitOrder::TwoFlush,
};
pub const DIGESTS: Mode = Mode {
    integrity: Integrity::Experimental { data_check: false },
    order: CommitOrder::TwoFlush,
};
pub const DATA_CHECK: Mode = Mode {
    integrity: Integrity::Experimental { data_check: true },
    order: CommitOrder::DataCheck,
};
pub const MODES: [Mode; 3] = [PLAIN, DIGESTS, DATA_CHECK];

pub type Tools<'n, 'a, 'l, 'd, D> = Files<'n, 'a, 'a, 'l, 'd, D, Heap, Heap>;
pub type Opens = BTreeMap<u64, OpenFile>;

pub fn id(number: u64) -> InodeId {
    InodeId { group: 1, number }
}

/// Old bytes that no file may show.
pub const JUNK: u8 = 0xd7;

/// A new group of about `dynamic` blocks with files 2 to `files + 1`, at rest.
/// All free blocks hold [`JUNK`].
pub fn started(dynamic: u64, mode: Mode, files: u64) -> (Image, Context) {
    let (image, ctx) = clean(dynamic, mode, files);
    let used = state_of(&image, &ctx).used;
    let free = (ctx.group.data_start()..ctx.group.end()).filter(|b| !used.contains(b));
    let junk: Vec<_> = free.map(|b| (b, [JUNK; 4096])).collect();
    (store(&image, &junk), ctx)
}

/// The same with free blocks of zeros, for groups of any size.
pub fn clean(dynamic: u64, mode: Mode, files: u64) -> (Image, Context) {
    let (image, ctx) = volume(2 + 515 + dynamic, mode.integrity);
    let ((), image) = on(&image, &ctx, mode.order, |w| {
        for i in 0..files {
            let number = w.make(Op::Create(1, format!("file{i}").into_bytes()));
            assert_eq!(number, i + 2);
        }
        w.checkpoint();
    });
    (image, ctx)
}

/// One chunk of an operation. Returns the bytes done, for a truncate 1 if more is
/// left to do.
pub fn step<D: ReadBlocks>(
    files: &mut Tools<'_, '_, '_, '_, D>,
    plan: &mut Plan<'_, Heap>,
    file: &mut OpenFile,
    op: &FileOp,
    seconds: i64,
) -> Result<u64, FileError<D::Error>> {
    let now = at(seconds);
    match op {
        FileOp::Write(offset, bytes) => {
            let done = files.write(plan, file, *offset, bytes, now)?;
            Ok(done as u64)
        }
        FileOp::Preallocate(offset, length, keep) => {
            files.preallocate(plan, file, *offset, *length, *keep, now)
        }
        FileOp::Zero(offset, length, keep) => files.zero(plan, file, *offset, *length, *keep, now),
        FileOp::Punch(offset, length) => files.punch(plan, file, *offset, *length, now),
        FileOp::Truncate(size) => {
            // A byte that the call does not have: do it again.
            let done = files.truncate(plan, file, *size, now)?;
            Ok(u64::from(done == Truncated::Pending))
        }
    }
}

pub struct Bench<'b, 'w, 'a, 'l, D> {
    pub w: &'b mut World<'w, 'a, 'l, D>,
    pub work: Box<FileWork>,
    pub heap: Heap,
    pub table: Vec<(u64, u32)>,
    pub open: Opens,
    pub models: BTreeMap<u64, Model>,
    /// Images and data blocks of the last plan, and the most of any.
    pub most: Most,
    pub last: Most,
    /// Run no checkpoint. A plan that needs one fails, so the ring gets full.
    pub fills: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Most {
    pub images: usize,
    pub data: usize,
    /// Staged mapping leaves and bitmap blocks.
    pub leaves: usize,
    pub bitmaps: usize,
}

/// Use the files of an image, then lose power.
pub fn with<R>(
    image: &Image,
    ctx: &Context,
    mode: Mode,
    f: impl FnOnce(&mut Bench<'_, '_, '_, '_, Simulator>) -> R,
) -> (R, Image) {
    on(image, ctx, mode.order, |w| f(&mut Bench::new(w)))
}

/// The same on any device.
pub fn with_device<D: BlockDevice, R>(
    device: &mut D,
    ctx: &Context,
    mode: Mode,
    f: impl FnOnce(&mut Bench<'_, '_, '_, '_, D>) -> R,
) -> R
where
    D::Error: core::fmt::Debug + PartialEq,
{
    open(device, ctx, mode.order, |w| f(&mut Bench::new(w)))
}

impl<'b, 'w, 'a, 'l, D: BlockDevice> Bench<'b, 'w, 'a, 'l, D>
where
    D::Error: core::fmt::Debug + PartialEq,
{
    pub fn new(w: &'b mut World<'w, 'a, 'l, D>) -> Self {
        Self {
            w,
            work: Box::default(),
            heap: Heap::default(),
            table: vec![(0, 0); 512],
            open: Opens::new(),
            models: BTreeMap::new(),
            most: Most::default(),
            last: Most::default(),
            fills: false,
        }
    }

    /// Learn a file from the stored state, for a group that was not empty.
    pub fn learn(&mut self, number: u64) {
        let state = self.w.state();
        let record = &state.inodes[&number];
        let mut model = Model {
            size: record.size,
            ..Model::default()
        };
        for (at, cell) in &state.files[&number].cells {
            let mut bytes = Box::new([0; 4096]);
            let visible = record.size.saturating_sub(at * BLOCK).min(BLOCK) as usize;
            if let Some(stored) = &cell.bytes {
                bytes[..visible].copy_from_slice(&stored[..visible]);
            }
            let slot = crate::model::Slot {
                written: cell.written != 0,
                bytes,
                allocated: cell.allocated,
                data: cell.written,
                physical: Some(cell.physical),
            };
            model.slots.insert(*at, slot);
        }
        self.models.insert(number, model);
    }

    /// One plan: `f`, then the commit. An error drops the plan. Checkpoints run
    /// when the group asks for one.
    pub fn plan<R>(
        &mut self,
        mut f: impl FnMut(
            &mut Tools<'_, '_, '_, '_, D>,
            &mut Plan<'_, Heap>,
            &mut Opens,
        ) -> Result<R, FileError<D::Error>>,
    ) -> Result<R, FileError<D::Error>> {
        if !self.fills && self.w.writer.checkpoint_due().is_some() {
            self.w.checkpoint();
        }
        loop {
            let w = &mut *self.w;
            let mut plan =
                w.ledger
                    .begin(w.device, w.writer, w.sheets.storage(), &Need::default())?;
            let mut data = FileData::new(&mut self.heap, &mut self.table);
            let mut files = Files {
                device: &mut *w.device,
                writer: &*w.writer,
                ledger: &mut *w.ledger,
                work: &mut *self.work,
                data: &mut data,
                order: w.order,
                counts: Counts::default(),
            };
            let result = f(&mut files, &mut plan, &mut self.open);
            w.last = Cost {
                walks: files.counts,
                ledger: w.last.ledger,
                images: plan.images(),
                allocated: PURPOSES.iter().map(|p| plan.drawn(*p).0).sum(),
                freed: plan.released().iter().map(|r| u64::from(r.1)).sum(),
            };
            let result = result.and_then(|value| {
                self.last = Most {
                    images: plan.images(),
                    data: data.len(),
                    leaves: plan.touched().1,
                    bitmaps: plan.touched().2,
                };
                self.most.images = self.most.images.max(plan.images());
                self.most.data = self.most.data.max(data.len());
                w.most_images = w.most_images.max(plan.images());
                if plan.images() != 0 {
                    let blocks: Vec<_> = data.blocks().collect();
                    w.ledger
                        .commit(w.device, w.writer, &mut plan, &blocks, w.order)?;
                }
                Ok(value)
            });
            w.ledger.abort(plan);
            self.open.values_mut().for_each(OpenFile::settle);
            if let Err(FileError::Inode(NameError::Plan(PlanError::CheckpointRequired(why)))) =
                result
                && !self.fills
            {
                self.w.waits += u64::from(matches!(why, Trigger::Reuse { .. }));
                self.w.checkpoint();
                continue;
            }
            return result;
        }
    }

    /// One chunk in a plan of its own. The model follows.
    pub fn chunk(&mut self, number: u64, op: &FileOp) -> Result<u64, FileError<D::Error>> {
        self.w.clock += 1;
        let clock = self.w.clock;
        let (done, sequence) = self.plan(|files, plan, open| {
            let file = open
                .entry(number)
                .or_insert_with(|| OpenFile::new(id(number)));
            let done = step(files, plan, file, op, clock)?;
            Ok((done, plan.sequence()))
        })?;
        let model = self.models.entry(number).or_default();
        model.apply(op, done, sequence);
        Ok(done)
    }

    /// A whole operation, one plan for each chunk. Returns the chunks.
    pub fn run(&mut self, number: u64, op: &FileOp) -> Result<usize, FileError<D::Error>> {
        let mut left = op.clone();
        let mut chunks = 0;
        loop {
            let done = self.chunk(number, &left)?;
            chunks += 1;
            let length = left.length();
            if done == length {
                return Ok(chunks);
            }
            assert!(done > 0, "{left:?} does not go on");
            left = left.after(done);
        }
    }

    /// The same, and check everything after each chunk.
    pub fn checked(&mut self, number: u64, op: &FileOp) -> usize {
        let mut left = op.clone();
        let mut chunks = 0;
        let mut before = self.w.state();
        loop {
            let done = self.chunk(number, &left).unwrap();
            chunks += 1;
            before = self.check(&before);
            if done == left.length() {
                return chunks;
            }
            assert!(done > 0, "{left:?} does not go on");
            left = left.after(done);
        }
    }

    /// All of `ops` in one plan, each in one chunk.
    pub fn batch(&mut self, number: u64, ops: &[FileOp]) {
        self.w.clock += 1;
        let clock = self.w.clock;
        let sequence = self.plan(|files, plan, open| {
            let file = open
                .entry(number)
                .or_insert_with(|| OpenFile::new(id(number)));
            for op in ops {
                assert_eq!(step(files, plan, file, op, clock)?, op.length());
            }
            Ok(plan.sequence())
        });
        let sequence = sequence.unwrap();
        let model = self.models.entry(number).or_default();
        for op in ops {
            model.apply(op, op.length(), sequence);
        }
    }

    /// Hold the acknowledged state and the answers of all files against the
    /// models. `before` is the state before the last plan.
    pub fn check(&mut self, before: &State) -> State {
        let state = self.check_state(before);
        let numbers: Vec<_> = self.models.keys().copied().collect();
        for number in numbers {
            self.check_answers(number, state.files[&number].leaves <= 17);
        }
        state
    }

    /// The first half of [`Self::check`].
    pub fn check_state(&mut self, before: &State) -> State {
        let state = self.w.state();
        let group = self.w.writer.context().group;
        let free = self
            .w
            .ledger
            .free_blocks(&mut *self.w.device, self.w.writer);
        let used = state.used.len() as u64;
        assert_eq!(free.ok(), Some(group.end() - group.data_start() - used));
        for (number, model) in &mut self.models {
            let (record, file) = (&state.inodes[number], &state.files[number]);
            let Some(cut) = state.pending(*number) else {
                model.check(record, file, &before.used);
                continue;
            };
            // What waits for reclamation is no part of the file any more.
            let mut file = file.clone();
            file.cells.split_off(&cut);
            model.check(record, &file, &before.used);
        }
        state
    }

    /// Read the file and walk its mapping with each intent.
    pub fn check_answers(&mut self, number: u64, whole: bool) {
        self.check_reads(number);
        for intent in [Intent::Read, Intent::Write, Intent::Zero, Intent::Report] {
            self.check_map(number, whole, intent);
        }
    }

    /// Read the file in unaligned pieces, all of it or, if it is mostly holes,
    /// around its blocks.
    pub fn check_reads(&mut self, number: u64) {
        let model = self.models[&number].clone();
        let sparse = model.size > (1 << 26).min((1 << 20) + ((model.slots.len() as u64) << 18));
        let mut next = model.slots.keys();
        let mut offset = 0;
        while offset < model.size {
            let length = 40_000 + (offset % 7) as usize;
            let bytes = self.read(number, offset, length).unwrap();
            assert!(bytes == model.bytes(offset, length), "bytes at {offset}");
            offset += bytes.len() as u64;
            if sparse {
                let Some(at) = next.find(|at| (**at + 1) * BLOCK > offset) else {
                    break;
                };
                offset = offset.max((at * BLOCK).saturating_sub(5_000));
            }
        }
        assert!(self.read(number, model.size, 9).unwrap().is_empty());
    }

    pub fn check_map(&mut self, number: u64, whole: bool, intent: Intent) {
        let model = self.models[&number].clone();
        let limit = match intent {
            Intent::Read => model.size,
            _ => MAX_SIZE,
        };
        let mut offset = 0;
        loop {
            let answer = self.map(number, offset, 1, intent).unwrap();
            model.check_answer(offset, limit, &answer, whole);
            if answer.kind == Kind::Eof {
                break;
            }
            offset = answer.offset + answer.length;
        }
    }

    pub fn read(
        &mut self,
        number: u64,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, FileError<D::Error>> {
        let mut out = vec![0xee; length];
        let done = self.look(|files, open| {
            let file = open
                .entry(number)
                .or_insert_with(|| OpenFile::new(id(number)));
            files.read(None::<&Plan<'_, Heap>>, file, offset, &mut out)
        })?;
        assert!(out[done..].iter().all(|b| *b == 0 || *b == 0xee));
        out.truncate(done);
        Ok(out)
    }

    pub fn map(
        &mut self,
        number: u64,
        offset: u64,
        length: u64,
        intent: Intent,
    ) -> Result<Mapping, FileError<D::Error>> {
        self.look(|files, open| {
            let file = open
                .entry(number)
                .or_insert_with(|| OpenFile::new(id(number)));
            files.map(None::<&Plan<'_, Heap>>, file, offset, length, intent)
        })
    }

    /// Ask the committed state. The counts are in `w.last.walks`.
    pub fn look<R>(&mut self, f: impl FnOnce(&mut Tools<'_, '_, '_, '_, D>, &mut Opens) -> R) -> R {
        let w = &mut *self.w;
        let mut data = FileData::new(&mut self.heap, &mut self.table);
        let mut files = Files {
            device: &mut *w.device,
            writer: &*w.writer,
            ledger: &mut *w.ledger,
            work: &mut *self.work,
            data: &mut data,
            order: w.order,
            counts: Counts::default(),
        };
        let result = f(&mut files, &mut self.open);
        w.last.walks = files.counts;
        result
    }
}

/// A namespace operation inside a plan of file operations.
pub fn name_in<D: ReadBlocks>(
    files: &mut Tools<'_, '_, '_, '_, D>,
    plan: &mut Plan<'_, Heap>,
    op: &Op,
    seconds: i64,
) -> Result<crate::world::Done, NameError<D::Error>> {
    let mut ns = Namespace {
        device: &mut *files.device,
        writer: files.writer,
        ledger: &mut *files.ledger,
        work: files.work.names(),
        is_open: &|_| false,
        counts: Counts::default(),
    };
    apply(&mut ns, plan, op, seconds)
}

/// A new symlink inside a plan of other operations.
pub fn link_in<D: ReadBlocks>(
    files: &mut Tools<'_, '_, '_, '_, D>,
    plan: &mut Plan<'_, Heap>,
    dir: u64,
    name: &[u8],
    target: &[u8],
    seconds: i64,
) -> Result<u64, NameError<D::Error>> {
    let parent = InodeId {
        group: files.writer.context().group.id(),
        number: dir,
    };
    let (attributes, now) = (attributes(seconds), at(seconds));
    let made = files.symlink(plan, parent, name, target, &attributes, now)?;
    Ok(made.number)
}

/// Recover from the bytes alone, twice. The files must be as in `state`.
pub fn survives(image: &Image, ctx: &Context, state: &State) -> Image {
    let (first, image) = recovered(image, ctx);
    assert!(first == *state, "the first recovery changes the group");
    let (second, image) = recovered(&image, ctx);
    assert!(second == *state, "the second recovery changes the group");
    image
}

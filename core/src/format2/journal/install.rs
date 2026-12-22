// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The device steps that recovery and checkpoints share: tail publication,
//! home images and derived summaries. Each function stops at the first error
//! and issues nothing after it.

use super::{
    storage::{Buffers, ImageRecord, Pages},
    tail::Tail,
};
use crate::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        envelope::{Context, Generation},
        error::{Error, Field, Problem, Structure},
        free::{Bitmap, Summary},
        layout::SUMMARY_ENTRIES_PER_BLOCK,
    },
};

/// Device operations issued, a failed one included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Traffic {
    pub reads: u64,
    pub writes: u64,
    pub flushes: u64,
}

/// The step that an I/O error interrupted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Recovery's first flush, before any write.
    Fence,
    /// New data blocks of a two-flush commit.
    Data,
    DataFlush,
    /// Descriptor and images, and with `DATA_CHECK` the data blocks.
    Commit,
    CommitFlush,
    FloorRecord,
    FloorFlush,
    /// Home images and summaries.
    Homes,
    HomesFlush,
    /// The clean-flag proof of a checkpoint.
    Proof,
    /// The checkpoint tail or the final recovery tail.
    Tail,
    TailFlush,
}

/// Why a step stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Halt<E> {
    Io { step: Step, error: E },
    Structure { step: Step, error: Error },
}

pub(crate) struct Io<'d, D> {
    pub device: &'d mut D,
    pub traffic: Traffic,
}

pub(crate) type Done<T, D> = Result<T, Halt<<D as ReadBlocks>::Error>>;

impl<D: BlockDevice> Io<'_, D> {
    pub fn read(&mut self, step: Step, block: u64, out: &mut Block) -> Done<(), D> {
        self.traffic.reads += 1;
        self.device
            .read(block, out)
            .map_err(|error| Halt::Io { step, error })
    }

    pub fn write(&mut self, step: Step, block: u64, data: &Block) -> Done<(), D> {
        self.traffic.writes += 1;
        self.device
            .write(block, data)
            .map_err(|error| Halt::Io { step, error })
    }

    pub fn flush(&mut self, step: Step) -> Done<(), D> {
        self.traffic.flushes += 1;
        self.device
            .flush()
            .map_err(|error| Halt::Io { step, error })
    }

    /// Write one tail and flush it: a publication.
    pub fn publish(
        &mut self,
        steps: [Step; 2],
        tail: &Tail,
        context: &Context,
        page: &mut Block,
    ) -> Done<(), D> {
        tail.encode(context, page)
            .map_err(|error| Halt::Structure {
                step: steps[0],
                error,
            })?;
        self.write(steps[0], context.group.tail_address(tail.slot()), page)?;
        self.flush(steps[1])
    }

    /// Write the images to their homes in order, skipping superseded ones,
    /// then bring the summaries of their bitmap blocks up to date, then
    /// flush. Returns how many summary blocks had to be rebuilt.
    ///
    /// A summary home is not logged, so an interrupted installation can
    /// leave it torn. Such a page is rebuilt from every bitmap block that it
    /// covers. All of them are current by then: the logged ones were just
    /// written, and no installation touched the others.
    pub fn install<P: Pages + ?Sized>(
        &mut self,
        context: &Context,
        images: &[ImageRecord],
        pages: &P,
        buffers: &mut Buffers,
        sequence: u64,
    ) -> Done<u64, D> {
        let step = Step::Homes;
        let group = &context.group;
        let structure = |error| Halt::Structure { step, error };
        let lost = |home| {
            let problem = Problem::Range {
                min: 0,
                max: 0,
                actual: home,
            };
            structure(Error::new(Structure::Image, Field::Home, problem))
        };
        for (i, record) in images.iter().enumerate() {
            if !record.superseded {
                let page = pages.page(i).ok_or(lost(record.home))?;
                self.write(step, record.home, page)?;
            }
        }
        let mut rebuilt = 0;
        for j in 0..group.summary_blocks() {
            let covers = |record: &ImageRecord| {
                !record.superseded
                    && group
                        .bitmap_index(record.home)
                        .is_some_and(|k| k / SUMMARY_ENTRIES_PER_BLOCK == j)
            };
            if !images.iter().any(covers) {
                continue;
            }
            let address = group.summary_start() + j;
            let page = &mut buffers.shared[0];
            self.read(step, address, page)?;
            if Summary::decode(page, address, Generation::AtMost(sequence), context).is_err() {
                self.rebuild(context, address, sequence, page, &mut buffers.data)?;
                rebuilt += 1;
            }
            // Later versions of a bitmap block come last and win.
            let mut failed = None;
            let entries = images
                .iter()
                .enumerate()
                .filter(|(_, r)| covers(r))
                .filter_map(|(i, r)| {
                    let page = pages.page(i)?;
                    let limit = Generation::AtMost(sequence);
                    match Bitmap::decode(page, r.home, limit, context) {
                        Ok(bitmap) => Some((bitmap.index(), bitmap.summary())),
                        Err(error) => {
                            failed.get_or_insert(error);
                            None
                        }
                    }
                });
            Summary::patch(page, address, sequence, context, entries).map_err(structure)?;
            if let Some(error) = failed {
                return Err(structure(error));
            }
            self.write(step, address, page)?;
        }
        self.flush(Step::HomesFlush)?;
        Ok(rebuilt)
    }

    fn rebuild(
        &mut self,
        context: &Context,
        address: u64,
        sequence: u64,
        page: &mut Block,
        scratch: &mut Block,
    ) -> Done<(), D> {
        let step = Step::Homes;
        let structure = |error| Halt::Structure { step, error };
        let group = &context.group;
        Summary::blank(address, context, page).map_err(structure)?;
        let first = (address - group.summary_start()) * SUMMARY_ENTRIES_PER_BLOCK;
        let last = (first + SUMMARY_ENTRIES_PER_BLOCK).min(group.bitmap_blocks());
        for k in first..last {
            let home = group.bitmap_start() + k;
            self.read(step, home, scratch)?;
            let bitmap = Bitmap::decode(scratch, home, Generation::AtMost(sequence), context)
                .map_err(structure)?;
            Summary::patch(
                page,
                address,
                sequence,
                context,
                core::iter::once((k, bitmap.summary())),
            )
            .map_err(structure)?;
        }
        Ok(())
    }
}

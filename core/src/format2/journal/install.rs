// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The device steps that recovery and checkpoints share: tail publication,
//! home images and derived summaries. Each function stops at the first error
//! and issues nothing after it.

use super::{
    storage::{Buffers, ImageRecord, Pages, Record},
    tail::Tail,
};
use crate::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        envelope::{Context, Generation},
        error::{Error, Field, Problem, Structure},
        free::{Bitmap, Summary},
        layout::{SUMMARY_ENTRIES_PER_BLOCK, TailSlot},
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
    /// Recovery restores the lost copy of the selected tail.
    TailRepair,
    TailRepairFlush,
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

    /// Write both copies of one tail and flush them: a publication.
    pub fn publish(
        &mut self,
        steps: [Step; 2],
        tail: &Tail,
        context: &Context,
        page: &mut Block,
    ) -> Done<(), D> {
        self.write_tails(steps[0], tail, tail.slot().copies(), context, page)?;
        self.flush(steps[1])
    }

    /// Write `tail` to these blocks of its parity.
    pub fn write_tails(
        &mut self,
        step: Step,
        tail: &Tail,
        slots: impl IntoIterator<Item = TailSlot>,
        context: &Context,
        page: &mut Block,
    ) -> Done<(), D> {
        for slot in slots {
            tail.encode_at(slot, context, page)
                .map_err(|error| Halt::Structure { step, error })?;
            self.write(step, context.group.tail_address(slot), page)?;
        }
        Ok(())
    }

    /// Write the images to their homes in order, skipping superseded ones,
    /// then bring the summaries of their bitmap blocks up to date, then
    /// flush. Returns how many summary blocks had to be rebuilt.
    ///
    /// The bitmap images choose the summary pages, so each touched page costs
    /// one read, one write and two walks of the image records, and a page
    /// that no image touches costs nothing. One page is held at a time.
    pub fn install<P: Pages + ?Sized>(
        &mut self,
        context: &Context,
        images: &[Record],
        pages: &P,
        buffers: &mut Buffers,
        sequence: u64,
    ) -> Done<u64, D> {
        // Every slot in range holds an image. Another kind must not be skipped.
        if let Some(i) = images.iter().position(|r| r.image().is_none()) {
            return Err(lost(i as u64));
        }
        for (i, record) in installed(images) {
            let page = pages.page(i).ok_or(lost(record.home))?;
            self.write(Step::Homes, record.home, page)?;
        }
        let touched = |after: Option<u64>| {
            installed(images)
                .filter_map(|(_, r)| context.group.bitmap_index(r.home))
                .map(|k| k / SUMMARY_ENTRIES_PER_BLOCK)
                .filter(|&j| after.is_none_or(|last| j > last))
                .min()
        };
        let mut rebuilt = 0;
        let mut next = touched(None);
        while let Some(j) = next {
            rebuilt += u64::from(self.summarize(context, images, pages, buffers, sequence, j)?);
            next = touched(Some(j));
        }
        self.flush(Step::HomesFlush)?;
        Ok(rebuilt)
    }

    /// Update summary page `j` from the installed bitmap versions. Returns
    /// whether the page had to be rebuilt.
    ///
    /// A summary home is not logged, so an interrupted installation can leave
    /// it torn. Then every entry is recomputed: an installed bitmap block
    /// from memory, any other from its home. The page is sealed once.
    fn summarize<P: Pages + ?Sized>(
        &mut self,
        context: &Context,
        images: &[Record],
        pages: &P,
        buffers: &mut Buffers,
        sequence: u64,
        j: u64,
    ) -> Done<bool, D> {
        let step = Step::Homes;
        let structure = |error| Halt::Structure { step, error };
        let limit = Generation::AtMost(sequence);
        let group = &context.group;
        let address = group.summary_start() + j;
        let first = j * SUMMARY_ENTRIES_PER_BLOCK;
        let count = (group.bitmap_blocks() - first).min(SUMMARY_ENTRIES_PER_BLOCK);
        // The pending records of phase 1 are done. This page now holds one bit
        // for each entry already taken from an image.
        let [page, _, seen] = &mut buffers.shared;
        seen.fill(0);

        self.read(step, address, page)?;
        let damaged = Summary::decode(page, address, limit, context).is_err();
        if damaged {
            Summary::blank(address, context, page).map_err(structure)?;
        }
        // Newest first: the first version found of a bitmap block counts.
        for (i, record) in installed(images).rev() {
            let entry = group
                .bitmap_index(record.home)
                .and_then(|k| page_entry(k, first, count));
            let Some(e) = entry.filter(|e| seen[e / 8] & 1 << (e % 8) == 0) else {
                continue;
            };
            seen[e / 8] |= 1 << (e % 8);
            let image = pages.page(i).ok_or(lost(record.home))?;
            let bitmap = Bitmap::decode(image, record.home, limit, context).map_err(structure)?;
            Summary::set(page, e, bitmap.summary());
        }
        if damaged {
            for e in (0..count as usize).filter(|e| seen[e / 8] & 1 << (e % 8) == 0) {
                let home = group.bitmap_start() + first + e as u64;
                self.read(step, home, &mut buffers.data)?;
                let bitmap =
                    Bitmap::decode(&buffers.data, home, limit, context).map_err(structure)?;
                Summary::set(page, e, bitmap.summary());
            }
        }
        Summary::reseal(page, address, sequence, context).map_err(structure)?;
        self.write(step, address, page)?;
        Ok(damaged)
    }
}

/// The images that reach their homes, with their page numbers.
fn installed(images: &[Record]) -> impl DoubleEndedIterator<Item = (usize, ImageRecord)> + '_ {
    images
        .iter()
        .enumerate()
        .filter_map(|(i, record)| Some((i, record.image()?)))
        .filter(|(_, image)| !image.superseded)
}

/// The entry of bitmap block `k` in the summary page that starts at bitmap
/// block `first` and has `count` entries, at most 1,007. The page is decided
/// in `u64`: a group can have more than `2^32` bitmap blocks, and a distant
/// one must not alias an entry of this page where `usize` has 32 bits.
fn page_entry(k: u64, first: u64, count: u64) -> Option<usize> {
    k.checked_sub(first)
        .filter(|&e| e < count)
        .and_then(|e| usize::try_from(e).ok())
}

/// The page of a retained image is missing. The reservation excludes it.
const fn lost<E>(home: u64) -> Halt<E> {
    let problem = Problem::Range {
        min: 0,
        max: 0,
        actual: home,
    };
    Halt::Structure {
        step: Step::Homes,
        error: Error::new(Structure::Image, Field::Home, problem),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_membership_is_decided_in_64_bits() {
        const FULL: u64 = SUMMARY_ENTRIES_PER_BLOCK;
        // A full page in the middle.
        let first = 3 * FULL;
        assert_eq!(page_entry(first - 1, first, FULL), None);
        assert_eq!(page_entry(0, first, FULL), None);
        assert_eq!(page_entry(first, first, FULL), Some(0));
        assert_eq!(page_entry(first + FULL - 1, first, FULL), Some(1006));
        assert_eq!(page_entry(first + FULL, first, FULL), None);
        // A short last page.
        assert_eq!(page_entry(first + 4, first, 5), Some(4));
        assert_eq!(page_entry(first + 5, first, 5), None);

        // 2^32 + 2 bitmap blocks, the first and the last one touched.
        let far = (1u64 << 32) + 1;
        assert_eq!(page_entry(0, 0, FULL), Some(0));
        assert_eq!(page_entry(far, 0, FULL), None);
        assert_eq!((far / FULL, far % FULL), (4_265_111, 520));
        let page = far / FULL * FULL;
        assert_eq!(page_entry(far, page, far + 1 - page), Some(520));
        assert_eq!(page_entry(0, page, far + 1 - page), None);
        for wrap in 1..4u64 {
            assert_eq!(page_entry(wrap << 32, 0, FULL), None);
        }
        assert_eq!(page_entry(u64::MAX, 0, FULL), None);

        // The replaced order of the two steps, with a 32-bit `usize` spelled
        // out: the distant block became entry 1 of page zero.
        let narrowed = |k: u64, first: u64| {
            let entry = k.checked_sub(first).map(|e| e as u32);
            entry.filter(|&e| u64::from(e) < FULL)
        };
        assert_eq!(narrowed(far, 0), Some(1));
    }
}

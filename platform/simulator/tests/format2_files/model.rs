// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What a file must hold, block by block, without items, trees or extents. The
//! model knows from the operation alone which blocks stay where they are,
//! which are new and what their generations are.

use crate::world::{Mapped, Rec};
use astrafs_core::{
    Block,
    format2::query::{Kind, Mapping},
};
use std::collections::{BTreeMap, BTreeSet};

pub const BLOCK: u64 = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileOp {
    Write(u64, Vec<u8>),
    /// Offset, length, whether the size stays.
    Preallocate(u64, u64, bool),
    Zero(u64, u64, bool),
    Punch(u64, u64),
    Truncate(u64),
}

impl FileOp {
    /// Bytes that all chunks do together. 0 for a truncate, which has none.
    pub fn length(&self) -> u64 {
        match self {
            Self::Write(_, bytes) => bytes.len() as u64,
            Self::Preallocate(_, n, _) | Self::Zero(_, n, _) | Self::Punch(_, n) => *n,
            Self::Truncate(_) => 0,
        }
    }

    /// The operation without its first `done` bytes.
    pub fn after(&self, done: u64) -> Self {
        match self {
            Self::Write(at, bytes) => Self::Write(at + done, bytes[done as usize..].to_vec()),
            Self::Preallocate(at, n, keep) => Self::Preallocate(at + done, n - done, *keep),
            Self::Zero(at, n, keep) => Self::Zero(at + done, n - done, *keep),
            Self::Punch(at, n) => Self::Punch(at + done, n - done),
            Self::Truncate(size) => Self::Truncate(*size),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Slot {
    pub written: bool,
    /// Zero past the end of the file and for unwritten blocks.
    pub bytes: Box<Block>,
    pub allocated: u64,
    pub data: u64,
    /// `None` for a block that the open plan has allocated.
    pub physical: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Model {
    pub size: u64,
    pub slots: BTreeMap<u64, Slot>,
    /// Changes of the inode by file operations.
    pub changes: u64,
}

impl Model {
    /// Put `bytes` at `from` of block `at`, in the transaction `sequence`.
    fn put(&mut self, at: u64, from: usize, bytes: &[u8], sequence: u64) {
        let slot = self.slots.entry(at).or_insert_with(|| Slot {
            written: false,
            bytes: Box::new([0; 4096]),
            allocated: sequence,
            data: 0,
            physical: None,
        });
        if slot.written && slot.data != sequence {
            slot.allocated = sequence;
            slot.physical = None;
        }
        slot.written = true;
        slot.data = sequence;
        slot.bytes[from..from + bytes.len()].copy_from_slice(bytes);
    }

    fn clear_tail(&mut self, sequence: u64) {
        let at = self.size / BLOCK;
        if !self.size.is_multiple_of(BLOCK) && self.slots.get(&at).is_some_and(|s| s.written) {
            self.put(at, 0, &[], sequence);
        }
    }

    /// Bytes `a..b` of the file become `bytes`, or zeros.
    fn write(&mut self, a: u64, b: u64, bytes: Option<&[u8]>, sequence: u64) {
        for at in a / BLOCK..b.div_ceil(BLOCK) {
            let (from, to) = (a.max(at * BLOCK), b.min((at + 1) * BLOCK));
            let zeros = [0; 4096];
            let part = bytes.map_or(&zeros[..(to - from) as usize], |bytes| {
                &bytes[(from - a) as usize..(to - a) as usize]
            });
            self.put(at, (from % BLOCK) as usize, part, sequence);
        }
    }

    fn reserve(&mut self, at: u64, sequence: u64) {
        self.slots.entry(at).or_insert_with(|| Slot {
            written: false,
            bytes: Box::new([0; 4096]),
            allocated: sequence,
            data: 0,
            physical: None,
        });
    }

    /// The first `done` bytes of an operation, or all of a truncate. What was asked
    /// for beyond them does not matter, except that zeros and holes take a block as a
    /// whole if the range goes on past its end.
    pub fn apply(&mut self, op: &FileOp, done: u64, sequence: u64) {
        let before = self.clone();
        let tail = self.size / BLOCK;
        match op {
            FileOp::Write(at, bytes) if done > 0 => {
                if at / BLOCK > tail {
                    self.clear_tail(sequence);
                }
                let end = at + done;
                self.write(*at, end, Some(&bytes[..done as usize]), sequence);
                self.size = self.size.max(end);
            }
            FileOp::Preallocate(at, n, keep) if done > 0 => {
                if !keep && at + done > self.size {
                    self.clear_tail(sequence);
                }
                let end = at + done;
                (at / BLOCK..end.div_ceil(BLOCK)).for_each(|b| self.reserve(b, sequence));
                if !keep {
                    self.size = self.size.max(end);
                }
            }
            FileOp::Zero(at, n, keep) if done > 0 => {
                if !keep && at + done > self.size && at / BLOCK > tail {
                    self.clear_tail(sequence);
                }
                for (b, whole) in self.blocks_of(*at, *n, done) {
                    let slot = self.slots.get(&b);
                    if !slot.is_some_and(|s| s.written) {
                        self.reserve(b, sequence);
                    } else if whole {
                        let slot = self.slots.get_mut(&b).unwrap();
                        if slot.data != sequence {
                            slot.allocated = sequence;
                            slot.physical = None;
                        }
                        (slot.written, slot.data) = (false, 0);
                        slot.bytes.fill(0);
                    } else {
                        self.zero_part(b, *at, at + n, sequence);
                    }
                }
                if !keep {
                    self.size = self.size.max(at + done);
                }
            }
            FileOp::Punch(at, n) if done > 0 => {
                for (b, whole) in self.blocks_of(*at, *n, done) {
                    if whole {
                        self.slots.remove(&b);
                    } else if self.slots.get(&b).is_some_and(|s| s.written) {
                        self.zero_part(b, *at, at + n, sequence);
                    }
                }
            }
            FileOp::Truncate(size) => {
                if *size > self.size {
                    self.clear_tail(sequence);
                } else {
                    self.slots.split_off(&size.div_ceil(BLOCK));
                    let inside = (size % BLOCK) as usize;
                    if inside != 0
                        && let Some(slot) = self.slots.get_mut(&(size / BLOCK))
                    {
                        slot.bytes[inside..].fill(0);
                    }
                }
                self.size = *size;
            }
            _ => {}
        }
        // A write of the same bytes is a change too. It shows in a generation,
        // unless this plan has written the block before.
        let wrote = matches!(op, FileOp::Write(..)) && done > 0;
        let edges = matches!(op, FileOp::Zero(..) | FileOp::Punch(..))
            && self.partly_written(op, done, sequence);
        self.changes += u64::from(wrote || edges || *self != before);
    }

    /// Whether the zeros of an edge went into a written block.
    fn partly_written(&self, op: &FileOp, done: u64, sequence: u64) -> bool {
        let (FileOp::Zero(at, n, _) | FileOp::Punch(at, n)) = op else {
            return false;
        };
        let written = |b: &u64| self.slots.get(b).is_some_and(|s| s.data == sequence);
        let mut blocks = self.blocks_of(*at, *n, done).into_iter();
        blocks.any(|(b, whole)| !whole && written(&b))
    }

    fn zero_part(&mut self, b: u64, a: u64, end: u64, sequence: u64) {
        let (from, to) = (a.max(b * BLOCK), end.min((b + 1) * BLOCK));
        self.write(from, to, None, sequence);
    }

    /// The blocks that `done` bytes touch, and whether the whole range covers
    /// each down to the last byte of the file in it.
    fn blocks_of(&self, at: u64, n: u64, done: u64) -> Vec<(u64, bool)> {
        let end = at + n;
        let all = at / BLOCK..(at + done).div_ceil(BLOCK);
        let mapped = self.slots.range(all.clone()).map(|s| *s.0);
        // Holes matter only to operations on ranges of a normal length.
        let blocks: Vec<_> = if done > 1 << 30 {
            mapped.collect()
        } else {
            all.collect()
        };
        blocks
            .into_iter()
            .map(|b| {
                let last = ((b + 1) * BLOCK).min(if end >= self.size {
                    end
                } else {
                    (b + 1) * BLOCK
                });
                (b, b * BLOCK >= at && last <= end)
            })
            .collect()
    }

    pub fn bytes(&self, offset: u64, length: usize) -> Vec<u8> {
        let end = self.size.min(offset.saturating_add(length as u64));
        let mut out = vec![0; end.saturating_sub(offset) as usize];
        if out.is_empty() {
            return out;
        }
        for (at, slot) in self.slots.range(offset / BLOCK..end.div_ceil(BLOCK)) {
            let (from, to) = (offset.max(at * BLOCK), end.min((at + 1) * BLOCK));
            let inside = (from % BLOCK) as usize;
            let bytes = &slot.bytes[inside..inside + (to - from) as usize];
            out[(from - offset) as usize..(to - offset) as usize].copy_from_slice(bytes);
        }
        out
    }

    /// Hold the stored mapping against the model, then learn where the new
    /// blocks are. No new block may have been in use before the plan.
    pub fn check(&mut self, record: &Rec, file: &Mapped, before: &BTreeSet<u64>) {
        assert_eq!(record.size, self.size);
        let keys: Vec<_> = file.cells.keys().collect();
        assert_eq!(keys, self.slots.keys().collect::<Vec<_>>());
        for ((at, slot), cell) in self.slots.iter_mut().zip(file.cells.values()) {
            assert_eq!(slot.written, cell.written != 0, "state of {at}");
            let generations = (cell.allocated, cell.written);
            assert_eq!((slot.allocated, slot.data), generations, "block {at}");
            match slot.physical {
                Some(block) => assert_eq!(block, cell.physical, "block {at} has moved"),
                None => assert!(!before.contains(&cell.physical), "block {at} is reused"),
            }
            slot.physical = Some(cell.physical);
            let visible = self.size.saturating_sub(at * BLOCK).min(BLOCK) as usize;
            if let Some(bytes) = &cell.bytes {
                assert!(bytes[..visible] == slot.bytes[..visible], "bytes of {at}");
            }
        }
    }

    /// The longest range around `offset` that an answer can give, by the blocks
    /// alone: kind, first and last block, physical block of the first.
    pub fn answer(&self, offset: u64) -> (Kind, u64, u64, Option<u64>) {
        let at = offset / BLOCK;
        let Some(slot) = self.slots.get(&at) else {
            let end = self.slots.range(at..).next().map_or(1 << 51, |s| *s.0);
            let start = self.slots.range(..at).next_back().map_or(0, |s| s.0 + 1);
            return (Kind::Hole, start, end, None);
        };
        let same = |b: u64| {
            let other = self.slots.get(&b)?;
            let next = slot.physical?.wrapping_add(b).wrapping_sub(at);
            (other.written == slot.written && other.physical == Some(next)).then_some(())
        };
        let start = (0..at).rev().take_while(|b| same(*b).is_some()).last();
        let end = (at + 1..).take_while(|b| same(*b).is_some()).last();
        let start = start.unwrap_or(at);
        let kind = if slot.written {
            Kind::Data
        } else {
            Kind::Unwritten
        };
        let physical = slot.physical.map(|p| p - (at - start));
        (kind, start, end.unwrap_or(at) + 1, physical)
    }

    /// Hold one answer against the blocks. `whole` asks for the longest range
    /// after the offset, which only the leaf limit may shorten.
    pub fn check_answer(&self, offset: u64, limit: u64, answer: &Mapping, whole: bool) {
        if offset >= limit {
            assert_eq!((answer.kind, answer.length), (Kind::Eof, 0));
            return;
        }
        let (kind, start, end, physical) = self.answer(offset);
        assert_eq!(answer.kind, kind, "{offset}");
        let first = answer.offset / BLOCK;
        assert!(answer.offset.is_multiple_of(BLOCK) && answer.offset <= offset);
        assert!(first >= start, "{offset}: {answer:?} starts before {start}");
        assert_eq!(answer.physical, physical.map(|p| p + first - start));
        let most = end.saturating_mul(BLOCK).min(limit);
        let last = answer.offset + answer.length;
        assert!(
            last > offset && last <= most,
            "{offset}: {answer:?}, {most}"
        );
        if whole {
            assert_eq!(last, most, "{offset}: {answer:?}");
        }
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A walk over the leaves of one tree that goes on past a damaged block.
//!
//! The path is at most eight blocks, one page for each level. A child must have
//! the type, the level, the owner and the address that its parent promises, and
//! all its keys must lie in the entry's range.

use super::{Code, Detail, Part, group::Checker};
use crate::{
    Block, ReadBlocks,
    format2::{
        bytes::u64_at,
        dir::DirLeaf,
        envelope::{self, Envelope, Expect, Generation, Magic, MagicRule, Owner, Position},
        error::{Error, Field, Problem, Structure},
        inode::InodeLeaf,
        journal::storage::Pages,
        mapping::ExtentLeaf,
        node::InternalNode,
        orphan::OrphanLeaf,
    },
};

/// Whether the blocks of a tree are met for the first time. A second walk
/// repeats no finding and no claim.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Pass {
    First,
    Again,
}

#[derive(Clone, Copy, Default)]
struct Step {
    next: u16,
    count: u16,
    high: Option<u64>,
}

pub(super) struct Walk {
    magic: Magic,
    /// Number and generation of the inode that owns the tree.
    owner: Option<(u64, u64)>,
    pass: Pass,
    root: Option<(u64, u8)>,
    path: [Step; 8],
    /// The level of the node at the end of the path, plus one.
    level: usize,
    top: usize,
    /// Blocks that the tree refers to.
    pub blocks: u64,
    /// A subtree is missing.
    pub hidden: bool,
}

impl Walk {
    pub fn new(magic: Magic, owner: Option<(u64, u64)>, root: (u64, u8), pass: Pass) -> Self {
        Self {
            magic,
            owner,
            pass,
            root: Some(root),
            path: [Step::default(); 8],
            level: 0,
            top: usize::from(root.1),
            blocks: 0,
            hidden: false,
        }
    }

    /// The next leaf that passes its checks, in key order. It is in page 0.
    pub fn next<D: ReadBlocks, P: Pages + ?Sized>(
        &mut self,
        checker: &mut Checker<'_, '_, D, P>,
        pages: &mut [Block; 8],
    ) -> Result<Option<Envelope>, (u64, D::Error)> {
        if let Some((address, level)) = self.root.take() {
            let level = usize::from(level.min(7));
            // Past the top, where an ended walk also stops.
            self.level = level + 1;
            if let Some(leaf) = self.enter(checker, pages, address, level, (0, None), true)? {
                return Ok(Some(leaf));
            }
        }
        while self.level <= self.top {
            let level = self.level;
            let step = self.path[level];
            if step.next == step.count {
                self.level += 1;
                continue;
            }
            self.path[level].next += 1;
            let at = 64 + 16 * usize::from(step.next);
            let word = |at| u64_at(&pages[level], at).unwrap_or(0);
            let (low, child) = (word(at), word(at + 8));
            let high = if step.next + 1 < step.count {
                Some(word(at + 16))
            } else {
                step.high
            };
            if let Some(leaf) = self.enter(checker, pages, child, level - 1, (low, high), false)? {
                return Ok(Some(leaf));
            }
        }
        Ok(None)
    }

    /// Read and judge one block. Returns it if it is a leaf, and makes it the
    /// end of the path if it is a node.
    fn enter<D: ReadBlocks, P: Pages + ?Sized>(
        &mut self,
        checker: &mut Checker<'_, '_, D, P>,
        pages: &mut [Block; 8],
        address: u64,
        level: usize,
        range: (u64, Option<u64>),
        is_root: bool,
    ) -> Result<Option<Envelope>, (u64, D::Error)> {
        let inode = self.owner.map(|o| o.0);
        let first = self.pass == Pass::First;
        if checker.exhausted {
            self.hidden = true;
            return Ok(None);
        }
        self.blocks += 1;
        if first {
            checker.report.tree_blocks += 1;
            checker.claim(address, 1, inode);
        }
        let page = &mut pages[level];
        checker.fetch(address, page)?;
        match self.judge(checker, page, address, level, range, is_root) {
            Ok(envelope) if level == 0 => Ok(Some(envelope)),
            Ok(envelope) => {
                self.path[level] = Step {
                    next: 0,
                    count: envelope.count,
                    high: range.1,
                };
                self.level = level;
                Ok(None)
            }
            Err(error) => {
                self.hidden = true;
                if first {
                    checker.add(Code::Tree, Some(address), inode, Detail::Error(error));
                }
                checker.bad += 1;
                // Twice for the second walk of the inode tree.
                if checker.bad > 2 * checker.dynamic() {
                    checker.exhausted = true;
                    checker.unchecked(Part::Trees);
                }
                Ok(None)
            }
        }
    }

    fn judge<D: ReadBlocks, P: Pages + ?Sized>(
        &self,
        checker: &Checker<'_, '_, D, P>,
        page: &Block,
        address: u64,
        level: usize,
        (low, high): (u64, Option<u64>),
        is_root: bool,
    ) -> Result<Envelope, Error> {
        let context = &checker.context;
        let expected = Expect {
            magic: MagicRule::Exactly(self.magic, level as u8),
            address,
            owner: self
                .owner
                .map_or(Owner::Group, |(number, generation)| Owner::Inode {
                    number,
                    generation,
                }),
            generation: Generation::AtMost(checker.newest),
            position: if is_root {
                Position::Root
            } else {
                Position::NonRoot
            },
        };
        let envelope = envelope::check(page, &expected, context)?;
        if level > 0 {
            InternalNode::check_body(page, &envelope, context)?.check_range(low, high)?;
            return Ok(envelope);
        }
        let stride = match self.magic {
            Magic::Inode => InodeLeaf::check_body(page, &envelope, context).map(|_| 256)?,
            Magic::Orphan => OrphanLeaf::check_body(page, &envelope).map(|_| 32)?,
            Magic::Directory => DirLeaf::check_body(page, &envelope).map(|_| 12)?,
            _ => ExtentLeaf::check_body(page, &envelope, context).map(|_| 12)?,
        };
        let structure = match self.magic {
            Magic::Inode => Structure::InodeLeaf,
            Magic::Orphan => Structure::OrphanLeaf,
            _ => Structure::SlottedLeaf,
        };
        let count = usize::from(envelope.count);
        if count == 0 {
            // An empty tree has no root.
            return Err(Error::new(structure, Field::Count, Problem::Zero).at(address));
        }
        // The keys rise, so the first and the last decide.
        for i in [0, count - 1] {
            let key = u64_at(page, 64 + stride * i).unwrap_or(0);
            if key < low || high.is_some_and(|h| key >= h) {
                let problem = Problem::Range {
                    min: low,
                    max: high.map_or(u64::MAX, |h| h - 1),
                    actual: key,
                };
                return Err(Error::new(structure, Field::Key, problem)
                    .item(i)
                    .at(address));
            }
        }
        Ok(envelope)
    }
}

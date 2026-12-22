// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Internal tree nodes, shared by every tree.
//!
//! Context checks here: children inside the group's dynamic area and, when
//! the caller knows them, keys inside the parent's range. Left to the
//! [tree walk](super::tree): each child's level is one lower and its keys lie in
//! the entry's range.

use super::{
    bytes::u64_at,
    envelope::{self, Context, Envelope, Expect, MAX_LEVEL, dynamic, finish, reserved},
    error::{Error, Field, Problem, Result, Structure, range},
};
use crate::Block;

const N: Structure = Structure::InternalNode;
/// Entries per internal node: a 4,028-byte body of 16-byte entries.
pub const NODE_CAPACITY: usize = 251;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeEntry {
    pub key: u64,
    pub child: u64,
}

/// A checked internal node.
#[derive(Debug, Clone, Copy)]
pub struct InternalNode<'a> {
    block: &'a Block,
    envelope: Envelope,
}

fn entry(block: &Block, index: usize) -> NodeEntry {
    let at = 64 + 16 * index;
    NodeEntry {
        key: u64_at(block, at).unwrap_or(0),
        child: u64_at(block, at + 8).unwrap_or(0),
    }
}

impl<'a> InternalNode<'a> {
    /// Encode a node. `envelope.level` must be 1 to 7 and `envelope.count`
    /// is set from `entries`.
    pub fn encode(
        envelope: &Envelope,
        entries: &[NodeEntry],
        expected: &Expect,
        context: &Context,
        out: &mut Block,
    ) -> Result<()> {
        out.fill(0);
        if entries.len() > NODE_CAPACITY {
            return Err(Error::new(
                N,
                Field::Count,
                Problem::Capacity {
                    capacity: NODE_CAPACITY as u64,
                    actual: entries.len() as u64,
                },
            )
            .at(envelope.address));
        }
        let mut header = *envelope;
        header.count = entries.len() as u16;
        header.write(out);
        for (i, e) in entries.iter().enumerate() {
            let at = 64 + 16 * i;
            out[at..at + 8].copy_from_slice(&e.key.to_le_bytes());
            out[at + 8..at + 16].copy_from_slice(&e.child.to_le_bytes());
        }
        finish(out, |block| {
            InternalNode::decode(block, expected, context).map(|_| ())
        })
    }

    pub fn decode(block: &'a Block, expected: &Expect, context: &Context) -> Result<Self> {
        let envelope = envelope::check(block, expected, context)?;
        Self::check_body(block, &envelope, context)
    }

    /// Body checks after a passing envelope: strictly increasing keys,
    /// children in the dynamic area and zero unused bytes.
    pub(crate) fn check_body(
        block: &'a Block,
        envelope: &Envelope,
        context: &Context,
    ) -> Result<Self> {
        let at = |e: Error| e.at_opt(Some(envelope.address));
        // Only tree types pass the envelope check with a level above 0.
        range(N, Field::Level, 1, MAX_LEVEL.into(), envelope.level.into()).map_err(at)?;
        let count = usize::from(envelope.count);
        let mut previous = None;
        for i in 0..count {
            let e = entry(block, i);
            if let Some(previous) = previous
                && e.key <= previous
            {
                return Err(at(Error::new(
                    N,
                    Field::Key,
                    Problem::Order {
                        previous,
                        actual: e.key,
                    },
                )
                .item(i)));
            }
            previous = Some(e.key);
            dynamic(N, Field::Child, context, e.child).map_err(|err| at(err.item(i)))?;
        }
        reserved(N, 64 + 16 * count, envelope::CHECKSUM, block).map_err(at)?;
        Ok(Self {
            block,
            envelope: *envelope,
        })
    }

    /// The checked envelope.
    pub const fn envelope(&self) -> &Envelope {
        &self.envelope
    }

    pub fn len(&self) -> usize {
        usize::from(self.envelope.count)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn entry(&self, index: usize) -> Option<NodeEntry> {
        (index < self.len()).then(|| entry(self.block, index))
    }

    pub fn entries(&self) -> impl Iterator<Item = NodeEntry> + '_ {
        (0..self.len()).map(|i| entry(self.block, i))
    }

    /// Context check: every key lies in `[low, high)` from the parent entry.
    /// `high` is `None` for the last entry of a root path.
    pub fn check_range(&self, low: u64, high: Option<u64>) -> Result<()> {
        for (i, e) in self.entries().enumerate() {
            let max = high.map_or(u64::MAX, |h| h.saturating_sub(1));
            if e.key < low || high.is_some_and(|h| e.key >= h) {
                return Err(Error::new(
                    N,
                    Field::Key,
                    Problem::Range {
                        min: low,
                        max,
                        actual: e.key,
                    },
                )
                .item(i)
                .at(self.envelope.address));
            }
        }
        Ok(())
    }
}

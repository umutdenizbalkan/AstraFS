// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The group anchor at the first block of each group.
//!
//! Deferred to FSCK (META2c.5): the next inode number lies above every inode in the
//! tree, the inode and directory counts are exact, and the advisory free
//! count agrees with the summaries.

use super::{
    bytes::{u8_at, u64_at},
    envelope::{
        self, Context, Envelope, Expect, Generation, MAX_INODE, MAX_LEVEL, Magic, dynamic, finish,
        reserved,
    },
    error::{Error, Field, Problem, Result, Structure, expect, range},
};
use crate::Block;

const A: Structure = Structure::Anchor;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Anchor {
    pub inode_root: u64,
    pub inode_root_level: u8,
    pub orphan_root: u64,
    pub orphan_root_level: u8,
    pub quota_root: u64,
    pub quota_root_level: u8,
    pub next_inode: u64,
    pub inodes: u64,
    pub directories: u64,
    /// Advisory. Not checked here.
    pub free_blocks: u64,
    pub reserve_blocks: u64,
}

impl Anchor {
    pub fn encode(&self, generation: u64, context: &Context, out: &mut Block) -> Result<()> {
        out.fill(0);
        let address = context.group.start();
        Envelope {
            magic: Magic::Anchor,
            address,
            volume_id: context.volume_id,
            group: context.group.id(),
            level: 0,
            count: 0,
            owner: 0,
            generation,
            owner_generation: 0,
        }
        .write(out);
        out[64..72].copy_from_slice(&self.inode_root.to_le_bytes());
        out[72] = self.inode_root_level;
        out[73] = self.orphan_root_level;
        out[74] = self.quota_root_level;
        out[80..88].copy_from_slice(&self.orphan_root.to_le_bytes());
        out[88..96].copy_from_slice(&self.quota_root.to_le_bytes());
        out[96..104].copy_from_slice(&self.next_inode.to_le_bytes());
        out[104..112].copy_from_slice(&self.inodes.to_le_bytes());
        out[112..120].copy_from_slice(&self.directories.to_le_bytes());
        out[120..128].copy_from_slice(&self.free_blocks.to_le_bytes());
        out[128..136].copy_from_slice(&self.reserve_blocks.to_le_bytes());
        finish(out, |block| {
            Self::decode(block, Generation::Exactly(generation), context).map(|_| ())
        })
    }

    /// Check the envelope, then the body. The anchor sits at the group start.
    pub fn decode(block: &Block, generation: Generation, context: &Context) -> Result<Self> {
        let address = context.group.start();
        let envelope = envelope::check(
            block,
            &Expect::group(Magic::Anchor, address, generation),
            context,
        )?;
        Self::check_body(block, &envelope, context)
    }

    /// Body checks after a passing envelope.
    pub(crate) fn check_body(
        block: &Block,
        envelope: &Envelope,
        context: &Context,
    ) -> Result<Self> {
        Self::body(block, context).map_err(|e| e.at_opt(Some(envelope.address)))
    }

    fn body(block: &Block, context: &Context) -> Result<Self> {
        let read = |at| u64_at(block, at).unwrap_or(0);
        let level = |at| u8_at(block, at).unwrap_or(0);
        let anchor = Self {
            inode_root: read(64),
            inode_root_level: level(72),
            orphan_root_level: level(73),
            quota_root_level: level(74),
            orphan_root: read(80),
            quota_root: read(88),
            next_inode: read(96),
            inodes: read(104),
            directories: read(112),
            free_blocks: read(120),
            reserve_blocks: read(128),
        };
        dynamic(A, Field::InodeRoot, context, anchor.inode_root)?;
        range(
            A,
            Field::InodeRootLevel,
            0,
            MAX_LEVEL.into(),
            anchor.inode_root_level.into(),
        )?;
        optional_root(
            context,
            (Field::OrphanRoot, anchor.orphan_root),
            (Field::OrphanRootLevel, anchor.orphan_root_level),
        )?;
        if context.features.quota() {
            optional_root(
                context,
                (Field::QuotaRoot, anchor.quota_root),
                (Field::QuotaRootLevel, anchor.quota_root_level),
            )?;
        } else {
            expect(A, Field::QuotaRootLevel, 0, anchor.quota_root_level.into())?;
            expect(A, Field::QuotaRoot, 0, anchor.quota_root)?;
        }
        reserved(A, 75, 80, block)?;
        range(A, Field::NextInode, 2, MAX_INODE + 1, anchor.next_inode)?;
        // Inode 1 is the root directory, and numbers below the next inode
        // number are distinct, so these bounds follow from the stated rules.
        range(A, Field::Inodes, 1, anchor.next_inode - 1, anchor.inodes)?;
        range(A, Field::Directories, 1, anchor.inodes, anchor.directories)?;
        if anchor.reserve_blocks >= context.group.size() {
            return Err(Error::new(
                A,
                Field::ReserveBlocks,
                Problem::Range {
                    min: 0,
                    max: context.group.size() - 1,
                    actual: anchor.reserve_blocks,
                },
            ));
        }
        reserved(A, 136, envelope::CHECKSUM, block)?;
        Ok(anchor)
    }
}

/// A root that is 0 when its tree is empty, with level 0 in that case.
fn optional_root(context: &Context, root: (Field, u64), level: (Field, u8)) -> Result<()> {
    range(A, level.0, 0, MAX_LEVEL.into(), level.1.into())?;
    if root.1 == 0 {
        expect(A, level.0, 0, level.1.into())
    } else {
        dynamic(A, root.0, context, root.1)
    }
}

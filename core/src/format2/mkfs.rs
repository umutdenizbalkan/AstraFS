// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! **Provisional** format 2 `mkfs` and volume open (META2b).
//!
//! Nothing calls this by default. The legacy formatters, their probe and
//! every mount path are unchanged, and no command-line tool selects it. The
//! layout is not frozen, so an image written here may become unreadable.
//!
//! The formatter writes every group first and flushes, and only then writes
//! both header copies and flushes again. A cut before the first header write
//! leaves no volume. Once a header write is issued, a cut can leave a valid
//! copy, and the groups under it are complete because they were flushed.

use super::{
    anchor::Anchor,
    envelope::{BODY, Context, Envelope, Expect, Generation, Magic, MagicRule, Owner, Position},
    error::Error,
    free::{Bitmap, Summary, SummaryEntry},
    header::{
        Access, CopiesError, Decoded, Features, HeaderChoice, VolumeHeader, feature, select_copies,
    },
    inode::{InodeLeaf, InodeRecord, Timestamp, mode},
    journal::tail::Tail,
    layout::{BITS_PER_BITMAP_BLOCK, GroupLayout, SUMMARY_ENTRIES_PER_BLOCK, TailSlot},
};
use crate::{BLOCK_SIZE, Block, FreshImage, ReadBlocks};

/// The integrity configuration of a new image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Integrity {
    /// No data digests. The default until INTEGRITY1 passes its guardrails.
    #[default]
    Off,
    /// XXH64 data digests, and one-flush `DATA_CHECK` commits if asked. For
    /// experiments only.
    Experimental { data_check: bool },
}

impl Integrity {
    const fn features(self) -> Features {
        let incompat = match self {
            Self::Off => 0,
            Self::Experimental { data_check } => {
                let check = if data_check { feature::DATA_CHECK } else { 0 };
                feature::INTEGRITY | feature::DATA_XXH64 | check
            }
        };
        Features {
            compat: 0,
            ro_compat: 0,
            incompat,
        }
    }
}

/// Everything a new image needs. The volume ID and the hash key come from
/// the caller, because the core has no source of randomness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MkfsConfig {
    pub blocks: u64,
    pub groups: u32,
    pub journal: u32,
    pub volume_id: [u8; 16],
    pub hash_key: [u8; 16],
    pub label: [u8; 64],
    pub integrity: Integrity,
    /// The owner of each root directory. Its mode is 0755.
    pub uid: u32,
    pub gid: u32,
    /// All four times of each root directory.
    pub time: Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MkfsError<E> {
    Device(E),
    /// The configuration breaks a format rule. No device write was issued.
    Config(Error),
    /// The device is smaller than the volume. No device write was issued.
    DeviceTooSmall {
        blocks: u64,
        capacity: u64,
    },
    /// The device is not a freshly allocated image.
    NotFresh,
    /// A block read back differs from the block written.
    Verify {
        block: u64,
    },
}

/// The default reserve: 1/128 of the group, between 512 and 262,144 blocks,
/// and at most half of the dynamic area.
pub const fn default_reserve(group: &GroupLayout) -> u64 {
    let share = group.size() / 128;
    let share = if share < 512 {
        512
    } else if share > 262_144 {
        262_144
    } else {
        share
    };
    let half = (group.end() - group.data_start()) / 2;
    if share < half { share } else { half }
}

/// The free blocks of a new group: everything but the fixed regions and the
/// inode root leaf.
pub const fn initial_free(group: &GroupLayout) -> u64 {
    group.end() - group.data_start() - 1
}

/// The fixed regions, then the inode root leaf, then nothing up to the end.
const fn allocated(group: &GroupLayout, index: u64) -> bool {
    index <= group.data_start() - group.start() || index >= group.size()
}

fn root_leaf(config: &MkfsConfig, context: &Context, out: &mut Block) -> Result<(), Error> {
    let address = context.group.data_start();
    let record = InodeRecord {
        number: 1,
        generation: 1,
        mode: mode::S_IFDIR | 0o755,
        links: 2,
        uid: config.uid,
        gid: config.gid,
        atime: config.time,
        mtime: config.time,
        ctime: config.time,
        birth: config.time,
        change: 1,
        type_word: 1,
        ..InodeRecord::default()
    };
    let envelope = Envelope {
        magic: Magic::Inode,
        address,
        volume_id: context.volume_id,
        group: context.group.id(),
        level: 0,
        count: 1,
        owner: 0,
        generation: 1,
        owner_generation: 0,
    };
    let expected = Expect {
        magic: MagicRule::Exactly(Magic::Inode, 0),
        address,
        owner: Owner::Group,
        generation: Generation::Exactly(1),
        position: Position::Root,
    };
    InodeLeaf::encode(&envelope, &[record], &expected, context, out)
}

/// Build block `address` of a new group. Every block the formatter writes
/// comes from here, so the read-back comparison rebuilds the same bytes.
fn group_block(
    config: &MkfsConfig,
    context: &Context,
    address: u64,
    out: &mut Block,
) -> Result<(), Error> {
    let group = &context.group;
    out.fill(0);
    if address == group.start() {
        return Anchor {
            inode_root: group.data_start(),
            next_inode: 2,
            inodes: 1,
            directories: 1,
            free_blocks: initial_free(group),
            reserve_blocks: default_reserve(group),
            ..Anchor::default()
        }
        .encode(1, context, out);
    }
    for slot in TailSlot::B.copies() {
        if address != group.tail_address(slot) {
            continue;
        }
        return Tail {
            k: 1,
            c: 1,
            next: group.ring_start(),
            chain: 0,
            flags: 0,
            epoch: 0,
            floor: 0,
        }
        .encode_at(slot, context, out);
    }
    if let Some(k) = group.bitmap_index(address) {
        let mut bits = [0; BODY];
        for i in 0..BITS_PER_BITMAP_BLOCK {
            if allocated(group, k * BITS_PER_BITMAP_BLOCK + i) {
                bits[(i / 8) as usize] |= 1 << (i % 8);
            }
        }
        return Bitmap::encode(k, &bits, 1, context, out);
    }
    if let Some(j) = group.summary_index(address) {
        let mut values = [SummaryEntry::default(); SUMMARY_ENTRIES_PER_BLOCK as usize];
        let first = j * SUMMARY_ENTRIES_PER_BLOCK;
        let count = (group.bitmap_blocks() - first).min(SUMMARY_ENTRIES_PER_BLOCK) as usize;
        for (k, value) in (first..).zip(values[..count].iter_mut()) {
            // Allocation is a prefix and the space past the end, so the
            // free bits of one block are one run.
            let low = (k * BITS_PER_BITMAP_BLOCK).max(group.data_start() - group.start() + 1);
            let high = ((k + 1) * BITS_PER_BITMAP_BLOCK).min(group.size());
            let free = high.saturating_sub(low) as u16;
            *value = SummaryEntry {
                free,
                longest: free,
            };
        }
        return Summary::encode(j, &values[..count], 1, context, out);
    }
    if address == group.data_start() {
        return root_leaf(config, context, out);
    }
    // Tail A, its mirror and the ring stay blank.
    Ok(())
}

/// Format a fresh image. The configuration is checked completely before the
/// device is claimed. Success means that every block was written, flushed
/// and read back.
///
/// A group takes `J + M + S + 2` writes, from its anchor through its inode
/// root leaf. The two header copies follow, with two flushes in all. The ring
/// is written as zeros, so no older descriptor can survive in it.
pub fn format<D: FreshImage>(
    device: &mut D,
    config: &MkfsConfig,
) -> Result<Decoded, MkfsError<D::Error>> {
    use MkfsError::{Config, Device};
    let header = VolumeHeader {
        blocks: config.blocks,
        volume_id: config.volume_id,
        generation: 1,
        features: config.integrity.features(),
        groups: config.groups,
        journal: config.journal,
        hash_key: config.hash_key,
        label: config.label,
    };
    let mut block = [0; BLOCK_SIZE];
    let decoded = header.encode(0, &mut block).map_err(Config)?;
    // The codec judges the caller's root fields. They are the same in every
    // group, so the first root leaf stands for all.
    if let Some(context) = Context::new(&decoded, 1) {
        root_leaf(config, &context, &mut block).map_err(Config)?;
    }
    let capacity = device.capacity().map_err(Device)?;
    if capacity < config.blocks {
        return Err(MkfsError::DeviceTooSmall {
            blocks: config.blocks,
            capacity,
        });
    }
    if !device.claim_fresh().map_err(Device)? {
        return Err(MkfsError::NotFresh);
    }
    each_group_block(&decoded, |context, address| {
        group_block(config, context, address, &mut block).map_err(Config)?;
        device.write(address, &block).map_err(Device)
    })?;
    device.flush().map_err(Device)?;
    for copy in 0..2 {
        header.encode(copy, &mut block).map_err(Config)?;
        device.write(copy, &block).map_err(Device)?;
    }
    device.flush().map_err(Device)?;

    let mut read = [0; BLOCK_SIZE];
    for copy in 0..2 {
        header.encode(copy, &mut block).map_err(Config)?;
        device.read(copy, &mut read).map_err(Device)?;
        if read != block {
            return Err(MkfsError::Verify { block: copy });
        }
    }
    each_group_block(&decoded, |context, address| {
        group_block(config, context, address, &mut block).map_err(Config)?;
        device.read(address, &mut read).map_err(Device)?;
        if read == block {
            Ok(())
        } else {
            Err(MkfsError::Verify { block: address })
        }
    })?;
    Ok(decoded)
}

/// Visit every block the formatter writes: each group from its anchor
/// through the inode root leaf.
fn each_group_block<E>(
    decoded: &Decoded,
    mut visit: impl FnMut(&Context, u64) -> Result<(), E>,
) -> Result<(), E> {
    for id in 1..=decoded.layout.groups() {
        let Some(context) = Context::new(decoded, id) else {
            break;
        };
        for address in context.group.start()..=context.group.data_start() {
            visit(&context, address)?;
        }
    }
    Ok(())
}

/// Why a format 2 volume cannot be opened. No journal block was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenError<E> {
    Device(E),
    Header(CopiesError),
    /// The volume is larger than the device.
    Geometry(Error),
    /// Unsupported read-only features forbid a writable open.
    ReadOnly {
        unsupported: u64,
    },
}

/// Read and select the header copies, then check the volume against the
/// device. Every geometry, feature and `J * N` check completes here, before
/// any journal I/O. Never writes: a damaged copy is only reported.
pub fn open<D: ReadBlocks>(device: &mut D) -> Result<HeaderChoice, OpenError<D::Error>> {
    let capacity = device.capacity().map_err(OpenError::Device)?;
    let mut copies = [[0; BLOCK_SIZE]; 2];
    for (copy, block) in (0..).zip(copies.iter_mut()) {
        device.read(copy, block).map_err(OpenError::Device)?;
    }
    let choice = select_copies(&copies[0], &copies[1]).map_err(OpenError::Header)?;
    choice
        .decoded()
        .check_device(capacity)
        .map_err(OpenError::Geometry)?;
    Ok(choice)
}

/// [`open`], and refuse a volume with read-only features this code lacks.
pub fn open_writable<D: ReadBlocks>(device: &mut D) -> Result<HeaderChoice, OpenError<D::Error>> {
    let choice = open(device)?;
    match choice.decoded().access {
        Access::ReadWrite => Ok(choice),
        Access::ReadOnly { unsupported } => Err(OpenError::ReadOnly { unsupported }),
    }
}

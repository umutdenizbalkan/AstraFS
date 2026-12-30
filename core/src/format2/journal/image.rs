// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Journal image checks (C6, C7), the kind-2 binding (C8 in the same
//! transaction) and the data-check block set of a transaction.
//!
//! The order follows the format: every image first, then, only when every
//! image passed, the binding. An image that fails, is missing, or whose C8
//! digest fails is an image failure, which the decision table judges by
//! coverage and successor. A complete set whose images all pass and which
//! still disagrees with its binding is a contradiction, which refuses in
//! every column.
//!
//! The table's first failing row decides, and image failure is the earlier
//! row. So every uniquely bound image has its C8 checked before a missing or
//! duplicate binding of another image counts, and the order of the entries
//! never changes the class of the outcome. Nothing here applies the decision
//! table or reads a device.

use super::descriptor::{Descriptor, Entry, Kind};
use crate::{
    Block,
    checksum::crc32c,
    format2::{
        anchor::Anchor,
        dir::DirLeaf,
        envelope::{
            self, Context, Envelope, Expect, Generation, Magic, MagicRule, Owner, Position,
        },
        error::{Error, Field, Problem, Result, Structure},
        free::Bitmap,
        inode::InodeLeaf,
        mapping::{Binding, ExtentLeaf, ItemRef, State, verify_digest},
        node::InternalNode,
        orphan::OrphanLeaf,
    },
};

const IM: Structure = Structure::Image;
const HB: Structure = Structure::HybridBinding;
const DC: Structure = Structure::DataCheck;

/// Run the body checks of a loggable block whose envelope passed.
fn check_body(block: &Block, envelope: &Envelope, context: &Context) -> Result<()> {
    match (envelope.magic, envelope.level) {
        (Magic::Anchor, _) => Anchor::check_body(block, envelope, context).map(|_| ()),
        (Magic::Bitmap, _) => Bitmap::check_body(block, envelope, context).map(|_| ()),
        (Magic::Inode, 0) => InodeLeaf::check_records(block, envelope, context),
        (Magic::Orphan, 0) => OrphanLeaf::check_body(block, envelope).map(|_| ()),
        (Magic::Directory, 0) => DirLeaf::check_body(block, envelope).map(|_| ()),
        (Magic::Extent, 0) => ExtentLeaf::check_body(block, envelope, context).map(|_| ()),
        (magic, level) if magic.is_tree() && level > 0 => {
            InternalNode::check_body(block, envelope, context).map(|_| ())
        }
        (magic, _) => Err(Error::new(
            IM,
            Field::Magic,
            Problem::Unsupported {
                value: u64::from_le_bytes(magic.bytes()),
            },
        )
        .at(envelope.address)),
    }
}

/// The kind-1 image check. The recomputed canonical checksum, selected by
/// the stored magic and level, must equal both the image's stored checksum
/// and the entry (C6). Then the envelope: address equal to the home,
/// generation equal to the transaction, this group, a loggable type at a
/// home of its kind. Then the body checks of its type.
#[inline(never)]
pub fn check_metadata_image(
    entry: &Entry,
    image: &Block,
    sequence: u64,
    context: &Context,
) -> Result<Envelope> {
    let env = check_image_envelope(entry, image, sequence, context);
    if let Ok(envelope) = &env
        && let Err(error) = check_body(image, envelope, context)
    {
        return Err(error);
    }
    env
}

/// All of it before the body.
#[inline(never)]
fn check_image_envelope(
    entry: &Entry,
    image: &Block,
    sequence: u64,
    context: &Context,
) -> Result<Envelope> {
    let computed = envelope::canonical(image);
    let stored = envelope::stored(image);
    if stored != computed {
        return Err(
            Error::new(IM, Field::Checksum, Problem::Checksum { stored, computed }).at(entry.home),
        );
    }
    if entry.checksum != computed {
        return Err(Error::new(
            IM,
            Field::ImageChecksum,
            Problem::Recomputed {
                stored: entry.checksum.into(),
                computed: computed.into(),
            },
        )
        .at(entry.home));
    }
    let env = envelope_of(entry, image, sequence, context)?;
    let group = &context.group;
    let home_fits = match env.magic {
        Magic::Anchor => entry.home == group.start(),
        Magic::Bitmap => group.bitmap_index(entry.home).is_some(),
        _ => group.is_dynamic(entry.home),
    };
    if !home_fits {
        return Err(
            Error::new(IM, Field::Home, Problem::Unsupported { value: entry.home }).at(entry.home),
        );
    }
    Ok(env)
}

/// The kind-2 image check (C7): the CRC32C of all 4,096 raw bytes equals the
/// entry. C7 alone never establishes a binding.
pub fn check_data_image(entry: &Entry, image: &Block) -> Result<()> {
    let computed = crc32c(image);
    if computed == entry.checksum {
        Ok(())
    } else {
        Err(Error::new(
            IM,
            Field::ImageChecksum,
            Problem::Recomputed {
                stored: entry.checksum.into(),
                computed: computed.into(),
            },
        )
        .at(entry.home))
    }
}

/// Why a transaction's images do not pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageError {
    /// An image failed C6, its envelope or body, C7, or its C8 digest, or is
    /// missing. Judged by the decision table; a torn newest commit and
    /// damage look the same here.
    Failure { entry: usize, error: Error },
    /// Every image passed, and the set contradicts its own binding: kind 2
    /// without `INTEGRITY`, or not exactly one written item that maps the
    /// home with this transaction as its data generation. Reported only when
    /// no uniquely bound image failed its C8. Refuses always.
    Contradiction { entry: usize, error: Error },
}

/// An item found in a mapping image.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Found<'a> {
    pub item: ItemRef<'a>,
    pub inode: u64,
    pub inode_generation: u64,
}

impl Found<'_> {
    /// The binding fields and digest of block `j` of the item.
    pub fn block(&self, j: u32) -> DataBlock {
        let item = self.item.item();
        DataBlock {
            inode: self.inode,
            inode_generation: self.inode_generation,
            logical: item.logical + u64::from(j),
            physical: item.physical + u64::from(j),
            allocation_generation: item.allocation_generation,
            digest: self.item.digest(j).unwrap_or(0),
        }
    }
}

/// Call `visit` for every written item whose data generation is `sequence`,
/// in one kind-1 image that already passed [`check_metadata_image`].
pub(crate) fn for_each_item_in<'a>(
    entry: &Entry,
    image: &'a Block,
    sequence: u64,
    context: &Context,
    visit: &mut impl FnMut(Found<'a>) -> Result<()>,
) -> Result<()> {
    if entry.kind != Kind::Metadata || image[36] != 0 {
        return Ok(());
    }
    let envelope = check_mappings(entry, image, sequence, context)?;
    for_each_item_of(&envelope, image, sequence, context, visit)
}

/// The same for an image whose envelope [`check_metadata_image`] or [`check_mappings`] just
/// returned.
pub(crate) fn for_each_item_of<'a>(
    envelope: &Envelope,
    image: &'a Block,
    sequence: u64,
    context: &Context,
    visit: &mut impl FnMut(Found<'a>) -> Result<()>,
) -> Result<()> {
    for_each_mapping_of(envelope, image, context, &mut |found| {
        let item = found.item.item();
        if item.state == State::Written && item.data_generation == sequence {
            visit(found)?;
        }
        Ok(())
    })
}

/// The same for every item, whatever its state and age. Only a mapping leaf and
/// the inline items of an inode leaf hold any.
pub(crate) fn for_each_mapping_of<'a>(
    envelope: &Envelope,
    image: &'a Block,
    context: &Context,
    visit: &mut impl FnMut(Found<'a>) -> Result<()>,
) -> Result<()> {
    match (envelope.magic, envelope.level) {
        (Magic::Extent, 0) => for_each_in_extents(envelope, image, context, visit),
        (Magic::Inode, 0) => for_each_in_inodes(envelope, image, context, visit),
        _ => Ok(()),
    }
}

#[inline(never)]
fn for_each_in_extents<'a>(
    envelope: &Envelope,
    image: &'a Block,
    context: &Context,
    visit: &mut impl FnMut(Found<'a>) -> Result<()>,
) -> Result<()> {
    let leaf = ExtentLeaf::checked(image, envelope);
    for k in 0..leaf.len() {
        if let Some(item) = leaf.item(k, context) {
            visit(Found {
                item,
                inode: envelope.owner,
                inode_generation: envelope.owner_generation,
            })?;
        }
    }
    Ok(())
}

#[inline(never)]
fn for_each_in_inodes<'a>(
    envelope: &Envelope,
    image: &'a Block,
    context: &Context,
    visit: &mut impl FnMut(Found<'a>) -> Result<()>,
) -> Result<()> {
    let leaf = InodeLeaf::checked(image, envelope);
    for r in 0..leaf.len() {
        let (Some((inode, inode_generation)), Some(items)) =
            (leaf.owner(r), leaf.inline_items(r, context))
        else {
            continue;
        };
        for k in 0..items.len() {
            if let Some(item) = items.item(k, context) {
                visit(Found {
                    item,
                    inode,
                    inode_generation,
                })?;
            }
        }
    }
    Ok(())
}

/// The envelope of a leaf, and its body if it can hold mappings, before
/// [`for_each_mapping_of`]. These are the deepest calls of a commit, so they are over, with
/// all they had on the stack, before the first item is visited.
#[inline(never)]
pub(crate) fn check_mappings(
    entry: &Entry,
    image: &Block,
    sequence: u64,
    context: &Context,
) -> Result<Envelope> {
    let env = envelope_of(entry, image, sequence, context)?;
    match env.magic {
        Magic::Extent => ExtentLeaf::check_body(image, &env, context).map(|_| ())?,
        Magic::Inode => InodeLeaf::check_records(image, &env, context)?,
        _ => {}
    }
    Ok(env)
}

/// What the envelope of a kind-1 image must be.
#[inline(never)]
fn envelope_of(entry: &Entry, image: &Block, sequence: u64, context: &Context) -> Result<Envelope> {
    let expected = Expect {
        magic: MagicRule::Loggable,
        address: entry.home,
        owner: Owner::TypeRule,
        generation: Generation::Exactly(sequence),
        position: Position::Unknown,
    };
    envelope::check(image, &expected, context)
}

/// [`for_each_item_in`] over every image of a transaction.
fn for_each_item<'a>(
    descriptor: &Descriptor<'_>,
    images: &[&'a Block],
    context: &Context,
    mut visit: impl FnMut(Found<'a>) -> Result<()>,
) -> Result<()> {
    let sequence = descriptor.header().sequence;
    for (i, image) in images.iter().enumerate() {
        if let Some(entry) = descriptor.entry(i) {
            for_each_item_in(&entry, image, sequence, context, &mut visit)?;
        }
    }
    Ok(())
}

/// Step 1 for every image, then step 2, the binding of every kind-2 image.
/// `images[i]` is the block read for entry `i`; fewer images than entries
/// means the rest are missing, an image failure.
///
/// Precedence, whatever the entry order: a failure of step 1, then a failed
/// C8 of a uniquely bound image, then a contradiction. Within each, the
/// lowest entry is reported.
pub fn check_images(
    descriptor: &Descriptor<'_>,
    images: &[&Block],
    context: &Context,
) -> core::result::Result<(), ImageError> {
    let sequence = descriptor.header().sequence;
    for i in 0..descriptor.len() {
        let Some(entry) = descriptor.entry(i) else {
            continue;
        };
        let Some(image) = images.get(i) else {
            return Err(ImageError::Failure {
                entry: i,
                error: Error::new(
                    IM,
                    Field::Count,
                    Problem::Expected {
                        expected: descriptor.len() as u64,
                        actual: images.len() as u64,
                    },
                )
                .at(entry.home),
            });
        };
        let result = match entry.kind {
            Kind::Metadata => check_metadata_image(&entry, image, sequence, context).map(|_| ()),
            Kind::Data => check_data_image(&entry, image),
        };
        result.map_err(|error| ImageError::Failure { entry: i, error })?;
    }
    let mut contradicts = None;
    for i in 0..descriptor.len() {
        let Some(entry) = descriptor.entry(i).filter(|e| e.kind == Kind::Data) else {
            continue;
        };
        let contradiction = |error: Error| ImageError::Contradiction {
            entry: i,
            error: error.at(entry.home),
        };
        if !context.features.integrity() {
            return Err(contradiction(Error::new(
                HB,
                Field::Kind,
                Problem::Unsupported {
                    value: Kind::Data.byte().into(),
                },
            )));
        }
        let mut matches = 0u64;
        let mut first = None;
        for_each_item(descriptor, images, context, |found| {
            let item = found.item.item();
            if item.physical <= entry.home && entry.home - item.physical < u64::from(item.blocks) {
                matches += 1;
                first.get_or_insert(found);
            }
            Ok(())
        })
        .map_err(|error| ImageError::Failure { entry: i, error })?;
        let found = match (matches, first) {
            (1, Some(found)) => found,
            _ => {
                // Keep it, and still check the C8 of the other images.
                contradicts.get_or_insert(contradiction(Error::new(
                    HB,
                    Field::Item,
                    Problem::Expected {
                        expected: 1,
                        actual: matches,
                    },
                )));
                continue;
            }
        };
        let j = (entry.home - found.item.item().physical) as u32;
        let data = images[i];
        verify_digest(
            &found.item,
            j,
            found.inode,
            found.inode_generation,
            context,
            data,
        )
        .map_err(|error| ImageError::Failure { entry: i, error })?;
    }
    contradicts.map_or(Ok(()), Err)
}

/// One data block a data-check transaction must verify: the 48 bytes a
/// diagnostic keeps, plus the group context for the binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DataBlock {
    pub inode: u64,
    pub inode_generation: u64,
    pub logical: u64,
    pub physical: u64,
    pub allocation_generation: u64,
    pub digest: u64,
}

impl DataBlock {
    /// Verify the data read from `physical` against the digest.
    pub fn verify(&self, context: &Context, data: &Block) -> Result<()> {
        let binding = Binding {
            volume_id: context.volume_id,
            group: context.group.id(),
            inode: self.inode,
            inode_generation: self.inode_generation,
            logical: self.logical,
            physical: self.physical,
            allocation_generation: self.allocation_generation,
        };
        let computed = binding.digest(data);
        if computed == self.digest {
            Ok(())
        } else {
            Err(Error::new(
                Structure::DataDigest,
                Field::Digest,
                Problem::Recomputed {
                    stored: self.digest,
                    computed,
                },
            )
            .at(self.physical))
        }
    }
}

/// The distinct new data blocks of a data-check transaction: every block of
/// the written items whose data generation is the transaction, in its
/// mapping leaf images and the inline items of its inode leaf images. Their
/// number must equal the descriptor's data count, or the volume is corrupt.
/// `out` must hold the data count; the search stops as soon as it would
/// exceed it. Returns 0 for a transaction without the data-check flag. Call
/// only after [`check_images`] passed.
pub fn data_check_blocks(
    descriptor: &Descriptor<'_>,
    images: &[&Block],
    context: &Context,
    out: &mut [DataBlock],
) -> Result<usize> {
    let header = descriptor.header();
    if !header.data_check {
        return Ok(0);
    }
    let want = usize::from(header.data_count);
    if out.len() < want {
        return Err(Error::new(
            DC,
            Field::DataCount,
            Problem::Capacity {
                capacity: out.len() as u64,
                actual: want as u64,
            },
        )
        .at(header.position));
    }
    let mut found = 0usize;
    for_each_item(descriptor, images, context, |f| {
        for j in 0..f.item.item().blocks {
            let block = f.block(j);
            if let Some(seen) = out[..found].iter().find(|b| b.physical == block.physical) {
                if *seen != block {
                    return Err(Error::new(
                        DC,
                        Field::Physical,
                        Problem::Duplicate {
                            value: block.physical,
                        },
                    ));
                }
                continue;
            }
            if found == want {
                return Err(Error::new(
                    DC,
                    Field::DataCount,
                    Problem::Expected {
                        expected: want as u64,
                        actual: want as u64 + 1,
                    },
                ));
            }
            out[found] = block;
            found += 1;
        }
        Ok(())
    })
    .map_err(|e| e.at_opt(Some(header.position)))?;
    if found != want {
        return Err(Error::new(
            DC,
            Field::DataCount,
            Problem::Expected {
                expected: want as u64,
                actual: found as u64,
            },
        )
        .at(header.position));
    }
    Ok(found)
}

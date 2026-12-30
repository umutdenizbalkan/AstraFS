// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Journal descriptors and the classification of the block at an expected
//! ring position.
//!
//! The classification assumes a metadata-only journal. With hybrid images a
//! raw kind-2 image from an earlier lap could sit at a reachable position and
//! resemble a descriptor (`doc/format1.md`, raw hybrid images at the expected
//! cursor). That case is open under Q6 and Q7, hybrid is not enabled, and the
//! typed chain conflict below is meant only for genuine descriptors.

use crate::{
    Block,
    format2::{
        bytes::{u8_at, u16_at, u32_at, u64_at},
        envelope::{
            self, CHECKSUM, Context, Envelope, Expect, Generation, Magic, finish, reserved,
        },
        error::{Error, Field, Problem, Result, Structure, expect, range},
    },
};

const D: Structure = Structure::Descriptor;
/// Images per transaction.
pub const MAX_IMAGES: usize = 250;
/// Data blocks a data-check transaction may verify.
pub const MAX_DATA_CHECK: u16 = 256;
/// Descriptor flags bit 0: a data-check transaction.
pub const DATA_CHECK_FLAG: u16 = 1;
const ENTRIES: usize = 80;
const ENTRY: usize = 16;

/// An image's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A metadata image. Its entry holds the canonical checksum (C6).
    Metadata,
    /// A raw data image for the hybrid policy. Its entry holds the CRC32C of
    /// all 4,096 bytes (C7), and its binding needs a verified C8 digest.
    Data,
}

impl Kind {
    pub const fn byte(self) -> u8 {
        match self {
            Self::Metadata => 1,
            Self::Data => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub home: u64,
    /// C6 for kind 1, C7 for kind 2.
    pub checksum: u32,
    pub kind: Kind,
}

/// The descriptor fields outside the envelope and the entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// The ring position, which is also the envelope address.
    pub position: u64,
    /// The transaction sequence, the envelope generation.
    pub sequence: u64,
    /// C5: the C2 checksum of descriptor `t - 1`.
    pub chain: u32,
    pub data_check: bool,
    pub data_count: u16,
    pub epoch: u64,
}

/// A descriptor that passed its envelope and body checks.
#[derive(Debug, Clone, Copy)]
pub struct Descriptor<'a> {
    block: &'a Block,
    envelope: Envelope,
    header: Header,
}

/// See [`Descriptor::detach`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct Detached {
    envelope: Envelope,
    header: Header,
}

fn entry(block: &Block, index: usize) -> Result<Entry> {
    let at = ENTRIES + ENTRY * index;
    let kind = match u8_at(block, at + 12).unwrap_or(0) {
        1 => Kind::Metadata,
        2 => Kind::Data,
        other => {
            return Err(Error::new(
                D,
                Field::Kind,
                Problem::Unknown {
                    value: other.into(),
                },
            ));
        }
    };
    reserved(D, at + 13, at + 16, block)?;
    Ok(Entry {
        home: u64_at(block, at).unwrap_or(0),
        checksum: u32_at(block, at + 8).unwrap_or(0),
        kind,
    })
}

/// Kind 1 homes are the anchor, a bitmap block or the dynamic area; kind 2
/// homes, file data, lie in the dynamic area.
fn check_home(e: &Entry, context: &Context) -> Result<()> {
    let group = &context.group;
    let allowed = match e.kind {
        Kind::Metadata => {
            e.home == group.start()
                || group.bitmap_index(e.home).is_some()
                || group.is_dynamic(e.home)
        }
        Kind::Data => group.is_dynamic(e.home),
    };
    if allowed {
        Ok(())
    } else {
        Err(Error::new(
            D,
            Field::Home,
            Problem::Unsupported { value: e.home },
        ))
    }
}

/// A descriptor is read only at a ring position.
fn check_position(position: u64, context: &Context) -> Result<()> {
    let group = &context.group;
    let first = group.ring_start();
    range(
        D,
        Field::Position,
        first,
        first + group.ring_len() - 1,
        position,
    )
    .map_err(|e| e.at(position))
}

impl<'a> Descriptor<'a> {
    pub fn encode(
        header: &Header,
        entries: &[Entry],
        context: &Context,
        out: &mut Block,
    ) -> Result<()> {
        let entry = |i| entries.get(i).copied();
        Self::encode_with(header, entries.len(), entry, context, out)
    }

    /// The same for entries that lie elsewhere. Entry `i` that is missing stays zero, and
    /// the check at the end refuses its kind.
    pub(crate) fn encode_with(
        header: &Header,
        count: usize,
        entry: impl Fn(usize) -> Option<Entry>,
        context: &Context,
        out: &mut Block,
    ) -> Result<()> {
        out.fill(0);
        range(D, Field::Count, 1, MAX_IMAGES as u64, count as u64)
            .map_err(|e| e.at(header.position))?;
        Envelope {
            magic: Magic::Descriptor,
            address: header.position,
            volume_id: context.volume_id,
            group: context.group.id(),
            level: 0,
            count: count as u16,
            owner: 0,
            generation: header.sequence,
            owner_generation: 0,
        }
        .write(out);
        out[64..68].copy_from_slice(&header.chain.to_le_bytes());
        let flags = if header.data_check {
            DATA_CHECK_FLAG
        } else {
            0
        };
        out[68..70].copy_from_slice(&flags.to_le_bytes());
        out[70..72].copy_from_slice(&header.data_count.to_le_bytes());
        out[72..80].copy_from_slice(&header.epoch.to_le_bytes());
        for (i, e) in (0..count).filter_map(|i| Some((i, entry(i)?))) {
            let at = ENTRIES + ENTRY * i;
            out[at..at + 8].copy_from_slice(&e.home.to_le_bytes());
            out[at + 8..at + 12].copy_from_slice(&e.checksum.to_le_bytes());
            out[at + 12] = e.kind.byte();
        }
        let (position, sequence) = (header.position, header.sequence);
        finish(out, |block| {
            Descriptor::decode(block, position, Generation::Exactly(sequence), context).map(|_| ())
        })
    }

    /// Check the descriptor read at ring `position`.
    pub fn decode(
        block: &'a Block,
        position: u64,
        generation: Generation,
        context: &Context,
    ) -> Result<Self> {
        check_position(position, context)?;
        let expected = Expect::group(Magic::Descriptor, position, generation);
        let envelope = envelope::check(block, &expected, context)?;
        Self::check_body(block, &envelope, context)
    }

    /// Body checks: flags, data count, entries, unique homes and zero unused
    /// entries. Kind 2 is accepted here: without `INTEGRITY` it contradicts
    /// the transaction's binding, which the image check refuses.
    fn check_body(block: &'a Block, envelope: &Envelope, context: &Context) -> Result<Self> {
        let at = |e: Error| e.at_opt(Some(envelope.address));
        let flags = u16_at(block, 68).unwrap_or(0);
        let undefined = flags & !DATA_CHECK_FLAG;
        if undefined != 0 {
            return Err(at(Error::new(
                D,
                Field::DescriptorFlags,
                Problem::Unknown {
                    value: undefined.into(),
                },
            )));
        }
        let data_check = flags & DATA_CHECK_FLAG != 0;
        if data_check && !context.features.data_check() {
            return Err(at(Error::new(
                D,
                Field::DescriptorFlags,
                Problem::Unsupported {
                    value: DATA_CHECK_FLAG.into(),
                },
            )));
        }
        let data_count = u16_at(block, 70).unwrap_or(0);
        if data_check {
            range(
                D,
                Field::DataCount,
                1,
                MAX_DATA_CHECK.into(),
                data_count.into(),
            )
            .map_err(at)?;
        } else {
            expect(D, Field::DataCount, 0, data_count.into()).map_err(at)?;
        }
        let count = usize::from(envelope.count);
        for i in 0..count {
            let e = entry(block, i).map_err(|x| at(x.item(i)))?;
            check_home(&e, context).map_err(|x| at(x.item(i)))?;
            for j in 0..i {
                if entry(block, j).map(|o| o.home) == Ok(e.home) {
                    return Err(at(Error::new(
                        D,
                        Field::Home,
                        Problem::Duplicate { value: e.home },
                    )
                    .item(i)));
                }
            }
        }
        reserved(D, ENTRIES + ENTRY * count, CHECKSUM, block).map_err(at)?;
        Ok(Self {
            block,
            envelope: *envelope,
            header: Header {
                position: envelope.address,
                sequence: envelope.generation,
                chain: u32_at(block, 64).unwrap_or(0),
                data_check,
                data_count,
                epoch: u64_at(block, 72).unwrap_or(0),
            },
        })
    }

    /// The verified fields without the block, to carry a lookahead forward.
    pub(crate) const fn detach(&self) -> Detached {
        Detached {
            envelope: self.envelope,
            header: self.header,
        }
    }

    /// Reattach fields to the unchanged block that they were verified from.
    pub(crate) const fn attach(block: &'a Block, checked: Detached) -> Self {
        Self {
            block,
            envelope: checked.envelope,
            header: checked.header,
        }
    }

    /// The checked envelope.
    pub const fn envelope(&self) -> &Envelope {
        &self.envelope
    }

    /// The checked header fields.
    pub const fn header(&self) -> Header {
        self.header
    }

    pub fn len(&self) -> usize {
        usize::from(self.envelope.count)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn entry(&self, index: usize) -> Option<Entry> {
        if index >= self.len() {
            return None;
        }
        entry(self.block, index).ok()
    }

    /// The C2 checksum of this descriptor, as verified: the next chain (C5).
    pub fn checksum(&self) -> u32 {
        envelope::stored(self.block)
    }

    /// The ring block of image `index`.
    pub fn image_address(&self, index: usize, context: &Context) -> Option<u64> {
        (index < self.len())
            .then(|| {
                context
                    .group
                    .image_address(self.header.position, index as u64)
            })
            .flatten()
    }

    /// The expected position of the next descriptor.
    pub fn next_position(&self, context: &Context) -> Option<u64> {
        context
            .group
            .next_descriptor(self.header.position, self.len() as u64)
    }

    pub fn block(&self) -> &'a Block {
        self.block
    }
}

/// What the scan expects at the next position: from the selected tail for
/// the first descriptor after it, else from the descriptor verified before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expected {
    pub position: u64,
    pub sequence: u64,
    pub chain: u32,
    /// The selected tail's epoch.
    pub epoch: u64,
}

/// Why the scan ends at this position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// A zero block: an empty slot.
    Empty,
    /// The block fails C2 or the envelope check: a recognizable incomplete
    /// end.
    Incomplete(Error),
    /// A valid descriptor of an earlier epoch: retired history or an earlier
    /// lap.
    Retired { epoch: u64 },
    /// A valid current-epoch descriptor with a smaller sequence: an earlier
    /// lap.
    EarlierLap { sequence: u64 },
}

/// The block at the expected position.
#[derive(Debug, Clone, Copy)]
pub enum Successor<'a> {
    /// A valid successor: right position and address, this volume and group,
    /// the selected epoch, sequence `t + 1` and `t`'s verified checksum as
    /// chain. Its images are not judged here.
    Valid(Descriptor<'a>),
    End(End),
}

/// Typed refusals. Replay, check and repair write nothing on any of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The expected position itself is not a ring position. The block was not
    /// judged. A stored address that differs from a valid position is an
    /// [`End::Incomplete`] instead.
    InvalidPosition { error: Error },
    /// **META2a D1:** the block passes C2 and the whole
    /// expected envelope and then fails a descriptor body check. It is no
    /// recognizable tear, so it is not an end of the ring: it names no
    /// successor and permits no discard, no installation and no scan past it.
    /// The matching checksum does not prove where the bytes came from. Its
    /// epoch, sequence and chain are not judged, since the body is not valid.
    /// `error` keeps the field, the entry index when there is one and the
    /// problem.
    InvalidBody { position: u64, error: Error },
    /// A valid descriptor of a later epoch: a newer tail existed and is gone,
    /// or the ring was altered.
    FutureEpoch {
        position: u64,
        expected: u64,
        actual: u64,
    },
    /// A current-epoch descriptor with the expected sequence and another
    /// chain.
    ChainConflict {
        position: u64,
        sequence: u64,
        expected: u32,
        stored: u32,
    },
    /// A valid current-epoch descriptor with a larger sequence. The writer
    /// never leaves one here, so a tail or a transaction is lost.
    LargerSequence {
        position: u64,
        expected: u64,
        actual: u64,
    },
}

/// Gap evidence: whether the block at `position`, which no accepted
/// transaction owns, is a valid descriptor of a later epoch, or of the
/// selected `epoch` with a sequence above `examined`, the newest one that the
/// scan judged. Returns its epoch and sequence.
///
/// The writer issues a transaction only after the flush of the one before, and
/// a tail before the epoch that it starts. So an honest crash leaves none.
/// Such a block is a reason to refuse and never one to replay.
pub fn gap_evidence(
    block: &Block,
    position: u64,
    epoch: u64,
    examined: u64,
    context: &Context,
) -> Option<(u64, u64)> {
    // Most blocks here are images or zero. No other magic can pass the checks.
    if block[..8] != Magic::Descriptor.bytes() {
        return None;
    }
    let any = Generation::AtMost(u64::MAX);
    let header = Descriptor::decode(block, position, any, context)
        .ok()?
        .header;
    let newer = header.epoch > epoch || header.epoch == epoch && header.sequence > examined;
    newer.then_some((header.epoch, header.sequence))
}

/// Classify the block read at `expected.position`: the position itself, a
/// blank block, C2 and the envelope, the body, then epoch, sequence and
/// chain. Meant for a metadata-only journal (see the module notes).
pub fn classify<'a>(
    block: &'a Block,
    expected: &Expected,
    context: &Context,
) -> core::result::Result<Successor<'a>, Refusal> {
    check_position(expected.position, context)
        .map_err(|error| Refusal::InvalidPosition { error })?;
    if block.iter().all(|&b| b == 0) {
        return Ok(Successor::End(End::Empty));
    }
    let want = Expect::group(
        Magic::Descriptor,
        expected.position,
        Generation::AtMost(u64::MAX),
    );
    let envelope = match envelope::check(block, &want, context) {
        Ok(envelope) => envelope,
        Err(e) => return Ok(Successor::End(End::Incomplete(e))),
    };
    let descriptor = Descriptor::check_body(block, &envelope, context).map_err(|error| {
        Refusal::InvalidBody {
            position: expected.position,
            error,
        }
    })?;
    let h = descriptor.header;
    if h.epoch < expected.epoch {
        return Ok(Successor::End(End::Retired { epoch: h.epoch }));
    }
    if h.epoch > expected.epoch {
        return Err(Refusal::FutureEpoch {
            position: expected.position,
            expected: expected.epoch,
            actual: h.epoch,
        });
    }
    if h.sequence < expected.sequence {
        return Ok(Successor::End(End::EarlierLap {
            sequence: h.sequence,
        }));
    }
    if h.sequence > expected.sequence {
        return Err(Refusal::LargerSequence {
            position: expected.position,
            expected: expected.sequence,
            actual: h.sequence,
        });
    }
    if h.chain != expected.chain {
        return Err(Refusal::ChainConflict {
            position: expected.position,
            sequence: h.sequence,
            expected: expected.chain,
            stored: h.chain,
        });
    }
    Ok(Successor::Valid(descriptor))
}

/// The ring bound on data-check blocks: the data counts of the transactions
/// after the tail sum to at most `J - 2`. Check each descriptor before any
/// data block is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataBudget {
    used: u64,
    limit: u64,
}

impl DataBudget {
    pub const fn new(context: &Context) -> Self {
        Self {
            used: 0,
            limit: context.group.data_cap(),
        }
    }

    pub fn admit(&mut self, descriptor: &Descriptor<'_>) -> Result<()> {
        let used = self.used + u64::from(descriptor.header.data_count);
        range(D, Field::DataCount, 0, self.limit, used)
            .map_err(|e| e.at(descriptor.header.position))?;
        self.used = used;
        Ok(())
    }

    pub const fn used(&self) -> u64 {
        self.used
    }
}

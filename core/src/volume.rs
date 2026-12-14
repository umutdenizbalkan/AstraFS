// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use core::num::NonZeroU64;

use crate::{
    Block, BlockDevice, Damage, DecodeError, FreshImage, Geometry, GeometryError, Header,
    ReadBlocks, group::GroupTable,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    Io(E),
    Geometry(GeometryError),
    NotFresh,
    UnexpectedHeader,
    RepairVerificationFailed,
    InvalidHeader { block: u64, reason: DecodeError },
    NoValidHeader([Damage; 2]),
    IdentityConflict,
    GenerationConflict,
    GroupTableConflict,
    GeometryConflict,
    CapacityMismatch { declared: u64, actual: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redundancy {
    Both,
    /// The reason the unselected copy could not be used.
    Degraded(Damage),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub header: Header,
    pub selected_block: u64,
    pub redundancy: Redundancy,
}

pub(crate) fn geometry<D: ReadBlocks>(device: &mut D) -> Result<Geometry, Error<D::Error>> {
    Geometry::new(device.capacity().map_err(Error::Io)?).map_err(Error::Geometry)
}

/// Create generation one on a fresh image. An error, including the final flush
/// failing, does not imply the image is blank. Reopen and probe before use.
pub fn format<D: FreshImage>(
    device: &mut D,
    volume_id: [u8; 16],
    scratch: &mut Block,
) -> Result<Header, Error<D::Error>> {
    let geometry = geometry(device)?;
    format_with_geometry(device, geometry, volume_id, scratch)
}

// Both formatters validate capacity before spending the one-use fresh claim.
pub(crate) fn format_with_geometry<D: FreshImage>(
    device: &mut D,
    geometry: Geometry,
    volume_id: [u8; 16],
    scratch: &mut Block,
) -> Result<Header, Error<D::Error>> {
    let header = Header {
        geometry,
        volume_id,
        generation: NonZeroU64::MIN,
    };
    if !device.claim_fresh().map_err(Error::Io)? {
        return Err(Error::NotFresh);
    }
    header.encode(scratch);
    for block in [0, 1] {
        device.write(block, scratch).map_err(Error::Io)?;
        device.flush().map_err(Error::Io)?;
    }
    Ok(header)
}

type Decoded = (Header, Option<GroupTable>);

enum CopyState {
    Valid(Decoded),
    Damaged(Damage),
}

fn classify<E>(block: u64, decoded: Result<Decoded, DecodeError>) -> Result<CopyState, Error<E>> {
    match decoded {
        Ok(header) => Ok(CopyState::Valid(header)),
        Err(DecodeError::Damaged(reason)) => Ok(CopyState::Damaged(reason)),
        Err(reason) => Err(Error::InvalidHeader { block, reason }),
    }
}

/// Inspect both copies using one scratch block. Never repair, write or flush.
/// Reads include any pending writes. Use a freshly reopened image for crash tests.
pub fn probe<D: ReadBlocks>(device: &mut D, scratch: &mut Block) -> Result<Probe, Error<D::Error>> {
    read_volume(device, scratch, false).map(|(probe, _)| probe)
}

/// Discover both legacy and grouped volumes. A grouped volume requires an
/// explicit ID for writable reopen. Never silently select its first group.
pub fn discover<D: ReadBlocks>(
    device: &mut D,
    scratch: &mut Block,
) -> Result<(Probe, Option<GroupTable>), Error<D::Error>> {
    read_volume(device, scratch, true)
}

fn read_volume<D: ReadBlocks>(
    device: &mut D,
    scratch: &mut Block,
    allow_groups: bool,
) -> Result<(Probe, Option<GroupTable>), Error<D::Error>> {
    use CopyState::{Damaged, Valid};

    let actual = geometry(device)?;
    // Attempt both reads, even if the first failed. I/O errors take precedence
    // over semantic errors and can never silently downgrade redundancy.
    let a = device
        .read(0, scratch)
        .map(|()| Header::decode_volume(scratch, allow_groups));
    let b = device
        .read(1, scratch)
        .map(|()| Header::decode_volume(scratch, allow_groups));
    let (a, b) = (a.map_err(Error::Io)?, b.map_err(Error::Io)?);

    let ((header, groups), selected_block, redundancy) = match (classify(0, a)?, classify(1, b)?) {
        (Damaged(a), Damaged(b)) => return Err(Error::NoValidHeader([a, b])),
        (Valid(h), Damaged(reason)) => (h, 0, Redundancy::Degraded(reason)),
        (Damaged(reason), Valid(h)) => (h, 1, Redundancy::Degraded(reason)),
        (Valid((a, ga)), Valid((b, gb))) => {
            if a.volume_id != b.volume_id {
                return Err(Error::IdentityConflict);
            }
            if a.generation == b.generation && a != b {
                return Err(Error::GenerationConflict);
            }
            if a.geometry != b.geometry {
                return Err(Error::GeometryConflict);
            }
            if ga != gb {
                return Err(Error::GroupTableConflict);
            }
            if b.generation > a.generation {
                ((b, gb), 1, Redundancy::Both)
            } else {
                ((a, ga), 0, Redundancy::Both)
            }
        }
    };
    if header.geometry != actual {
        return Err(Error::CapacityMismatch {
            declared: header.geometry.blocks(),
            actual: actual.blocks(),
        });
    }
    Ok((
        Probe {
            header,
            selected_block,
            redundancy,
        },
        groups,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderRepair {
    /// Both copies were readable. Never overwrite a valid older generation.
    Unchanged,
    Repaired {
        block: u64,
        damage: Damage,
    },
}

/// Explicitly restore one blank or checksum-damaged v0 header. Re-probe
/// under the exclusive borrow and require the caller's expected identity,
/// geometry and generation. Never guess between conflicting valid copies.
/// On any I/O error inspect again before deciding whether to retry.
pub fn repair_header<D: BlockDevice>(
    device: &mut D,
    expected: Header,
    scratch: &mut Block,
) -> Result<HeaderRepair, Error<D::Error>> {
    let observed = probe(device, scratch)?;
    if observed.header != expected {
        return Err(Error::UnexpectedHeader);
    }
    let Redundancy::Degraded(damage) = observed.redundancy else {
        return Ok(HeaderRepair::Unchanged);
    };
    let block = 1 - observed.selected_block;
    // The surviving header may itself be a pending write on a live device.
    device.flush().map_err(Error::Io)?;
    expected.encode(scratch);
    device.write(block, scratch).map_err(Error::Io)?;
    device.flush().map_err(Error::Io)?;
    device.read(block, scratch).map_err(Error::Io)?;
    if Header::decode(scratch) != Ok(expected) {
        return Err(Error::RepairVerificationFailed);
    }
    Ok(HeaderRepair::Repaired { block, damage })
}

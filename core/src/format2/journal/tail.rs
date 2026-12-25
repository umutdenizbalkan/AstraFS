// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Tail records A and B with their mirrors, the states of the four blocks and
//! the adjacent-publication rules.
//!
//! Each publication is two blocks that one flush covers. So a single fault
//! after the flush leaves one copy, and the largest valid `k` is the newest
//! publication. Recovery restores a lost copy before it writes anything else.
//! Without that, an interrupted final tail and one more fault could bring an
//! older tail back. Two faults, or one beside an interrupted publication that
//! recovery did not yet see, can still hide a tail: the scan's gap evidence is
//! the only other sign.
//!
//! **T1:** the clean flag asserts that the summaries and
//! the anchor's free count are durable and exact for the state installed
//! through the tail's `c`. A clear flag asserts nothing. Neither value shows
//! freshness, an empty ring or a clean shutdown, and neither lets recovery be
//! skipped. Only a checkpoint tail that completes an installation at the same
//! epoch may set it. That completion clears a floor `a` and has `c = a`, which
//! is above an older `c >= 1`, so a set flag implies `floor == 0` and `c > 1`.
//! A sealed tail that breaks this contradicts itself, and [`Tails::select`]
//! refuses instead of falling back to another block. The condition is
//! necessary, not sufficient. A sole tail does not show which publication
//! wrote it, and that the summaries really are durable is the writer's proof
//! (META2b).

use core::ops::Deref;

use crate::{
    Block,
    format2::{
        bytes::{u32_at, u64_at},
        envelope::{
            self, CHECKSUM, Context, Envelope, Expect, Generation, Magic, finish, reserved,
        },
        error::{Error, Field, Problem, Result, Structure, expect, range},
        layout::TailSlot,
    },
};

const T: Structure = Structure::Tail;
const P: Structure = Structure::TailPair;
/// Tail flags bit 0: the summaries and the anchor's free count are durable
/// and exact for the state installed through `c`.
pub const CLEAN: u32 = 1;

/// The logical fields of a tail record, to encode one. The checkpoint
/// sequence `c` is the envelope generation. Decoding gives a [`CheckedTail`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tail {
    /// The publication count `k >= 1`. Its parity names the slot.
    pub k: u64,
    /// The checkpoint sequence.
    pub c: u64,
    /// The ring position of descriptor `c + 1`.
    pub next: u64,
    /// C5: the C2 checksum of descriptor `c`, 0 when `c = 1`.
    pub chain: u32,
    pub flags: u32,
    pub epoch: u64,
    /// The install floor `a`, or 0.
    pub floor: u64,
}

/// A tail that passed every check of its slot. Its fields can be read but not
/// changed. Copy the inner [`Tail`] to build another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckedTail(Tail);

impl Deref for CheckedTail {
    type Target = Tail;

    fn deref(&self) -> &Tail {
        &self.0
    }
}

impl Tail {
    pub const fn slot(&self) -> TailSlot {
        TailSlot::for_count(self.k)
    }

    /// Encode the copy for the primary slot that `k` names.
    pub fn encode(&self, context: &Context, out: &mut Block) -> Result<()> {
        self.encode_at(self.slot(), context, out)
    }

    /// Encode the copy for `slot`, which must have the parity of `k`. The
    /// copies differ in their address and checksum only.
    pub fn encode_at(&self, slot: TailSlot, context: &Context, out: &mut Block) -> Result<()> {
        out.fill(0);
        let address = context.group.tail_address(slot);
        Envelope {
            magic: Magic::Tail,
            address,
            volume_id: context.volume_id,
            group: context.group.id(),
            level: 0,
            count: 0,
            owner: 0,
            generation: self.c,
            owner_generation: 0,
        }
        .write(out);
        out[64..72].copy_from_slice(&self.k.to_le_bytes());
        out[72..80].copy_from_slice(&self.next.to_le_bytes());
        out[80..84].copy_from_slice(&self.chain.to_le_bytes());
        out[84..88].copy_from_slice(&self.flags.to_le_bytes());
        out[88..96].copy_from_slice(&self.epoch.to_le_bytes());
        out[96..104].copy_from_slice(&self.floor.to_le_bytes());
        finish(out, |block| Tail::decode(block, slot, context).map(|_| ()))
    }

    /// Check the envelope and body of the block read from `slot`.
    pub fn decode(block: &Block, slot: TailSlot, context: &Context) -> Result<CheckedTail> {
        let tail = Self::fields(block, slot, context)?;
        match tail.clean_contradiction() {
            None => Ok(CheckedTail(tail)),
            Some(_) => Err(clean_error(slot, context)),
        }
    }

    /// Every check except the clean flag against the floor and `c`.
    fn fields(block: &Block, slot: TailSlot, context: &Context) -> Result<Self> {
        let address = context.group.tail_address(slot);
        // The tail defines the checkpoint sequence, so only `c >= 1` applies.
        let expected = Expect::group(Magic::Tail, address, Generation::AtMost(u64::MAX));
        let envelope = envelope::check(block, &expected, context)?;
        Self::check_body(block, &envelope, slot, context).map_err(|e| e.at_opt(Some(address)))
    }

    /// T1: a set clean flag implies `floor == 0` and `c > 1`.
    fn clean_contradiction(&self) -> Option<CleanContradiction> {
        if self.flags & CLEAN == 0 {
            None
        } else if self.floor != 0 {
            Some(CleanContradiction::ActiveFloor)
        } else if self.c <= 1 {
            Some(CleanContradiction::NoCheckpoint)
        } else {
            None
        }
    }

    fn check_body(
        block: &Block,
        envelope: &Envelope,
        slot: TailSlot,
        context: &Context,
    ) -> Result<Self> {
        let read = |at| u64_at(block, at).unwrap_or(0);
        let tail = Self {
            k: read(64),
            c: envelope.generation,
            next: read(72),
            chain: u32_at(block, 80).unwrap_or(0),
            flags: u32_at(block, 84).unwrap_or(0),
            epoch: read(88),
            floor: read(96),
        };
        range(T, Field::PublicationCount, 1, u64::MAX, tail.k)?;
        if tail.slot() != slot.primary() {
            return Err(Error::new(
                T,
                Field::PublicationCount,
                Problem::Unknown { value: tail.k },
            ));
        }
        let group = &context.group;
        range(
            T,
            Field::NextPosition,
            group.ring_start(),
            group.ring_start() + group.ring_len() - 1,
            tail.next,
        )?;
        if tail.c == 1 {
            expect(T, Field::Chain, 0, tail.chain.into())?;
        }
        let undefined = tail.flags & !CLEAN;
        if undefined != 0 {
            return Err(Error::new(
                T,
                Field::TailFlags,
                Problem::Unknown {
                    value: undefined.into(),
                },
            ));
        }
        if tail.floor != 0 {
            check_floor(tail.c, tail.floor, group.floor_span())?;
        }
        reserved(T, 104, CHECKSUM, block)?;
        Ok(tail)
    }

    /// Counter check before recovery's fence: `publications` more tails, and
    /// one epoch step if the last is a final recovery tail. Neither counter
    /// wraps. The error names the field.
    pub fn require_publications(&self, publications: u64, advances_epoch: bool) -> Result<()> {
        if self.k.checked_add(publications).is_none() {
            return Err(Error::new(T, Field::PublicationCount, Problem::Overflow));
        }
        if advances_epoch && self.epoch.checked_add(1).is_none() {
            return Err(Error::new(T, Field::Epoch, Problem::Overflow));
        }
        Ok(())
    }
}

/// The rule for an active floor `a`: `a > c` and `a - c <= span`. The
/// distance is compared, never `c + span`, which can exceed `u64::MAX` while
/// the floor itself is valid. When `c` is `u64::MAX` no floor is valid.
fn check_floor(c: u64, floor: u64, span: u64) -> Result<()> {
    if floor > c && floor - c <= span {
        return Ok(());
    }
    Err(Error::new(
        T,
        Field::InstallFloor,
        above(c, c.saturating_add(span), floor),
    ))
}

/// Why `actual` is not in `previous + 1 ..= max`. When `previous` has no
/// larger value, the range is empty and the problem is the order.
fn above(previous: u64, max: u64, actual: u64) -> Problem {
    match previous.checked_add(1) {
        Some(min) => Problem::Range { min, max, actual },
        None => Problem::Order { previous, actual },
    }
}

/// Why a set clean flag contradicts the rest of its own tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanContradiction {
    /// The install floor is active. This is the reason for `c = 1` too when
    /// the floor is not 0.
    ActiveFloor,
    /// The floor is 0 and `c = 1`: no checkpoint has completed yet.
    NoCheckpoint,
}

/// The error for either reason, at the slot's address.
fn clean_error(slot: TailSlot, context: &Context) -> Error {
    let problem = Problem::Expected {
        expected: 0,
        actual: CLEAN.into(),
    };
    Error::new(T, Field::TailFlags, problem).at(context.group.tail_address(slot))
}

/// The state of one slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotState {
    /// All 4,096 bytes are zero.
    Blank,
    /// Not blank, and fails C2, the envelope, the parity of `k`, a reserved
    /// byte, the floor bound or another field rule. Reported.
    Invalid(Error),
    /// Sealed and otherwise valid, but the clean flag contradicts the floor
    /// or `c`. Not a missing slot: ignoring it could expose an older tail.
    CleanContradiction {
        tail: Tail,
        reason: CleanContradiction,
        error: Error,
    },
    Valid(CheckedTail),
}

pub fn classify_slot(block: &Block, slot: TailSlot, context: &Context) -> SlotState {
    if block.iter().all(|&b| b == 0) {
        return SlotState::Blank;
    }
    let tail = match Tail::fields(block, slot, context) {
        Ok(tail) => tail,
        Err(e) => return SlotState::Invalid(e),
    };
    match tail.clean_contradiction() {
        None => SlotState::Valid(CheckedTail(tail)),
        Some(reason) => SlotState::CleanContradiction {
            tail,
            reason,
            error: clean_error(slot, context),
        },
    }
}

/// The three permitted publications between a stale slot and the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    /// The newer slot raises the floor and keeps `c`, next, chain and epoch.
    FloorRecord,
    /// The newer slot clears the floor with `c = a`. `final_recovery` is true
    /// when it advances the epoch by one.
    Completion { final_recovery: bool },
    /// Both floors are 0, `c`, next and chain are kept and the epoch advances
    /// by exactly one.
    RecoveryWithoutInstallation,
}

/// The adjacent-publication rule for a stale slot and the next one, both
/// tails of the same group.
///
/// **T1:** a floor record and every final recovery tail
/// clear the clean flag, whatever the stale slot holds. A completion at the
/// same epoch may carry either value. No transition changes only the flag.
pub fn check_pair(
    stale: &CheckedTail,
    newer: &CheckedTail,
) -> core::result::Result<Transition, PairError> {
    let attempted = if newer.floor != 0 {
        Transition::FloorRecord
    } else if stale.floor != 0 {
        Transition::Completion {
            final_recovery: newer.epoch != stale.epoch,
        }
    } else {
        Transition::RecoveryWithoutInstallation
    };
    let refuse = |field, expected: u64, actual: u64| PairError {
        attempted,
        error: Error::new(P, field, Problem::Expected { expected, actual }),
    };
    let next_k = stale.k.checked_add(1).ok_or(PairError {
        attempted,
        error: Error::new(P, Field::PublicationCount, Problem::Overflow),
    })?;
    if newer.k != next_k {
        return Err(refuse(Field::PublicationCount, next_k, newer.k));
    }
    let same = |field, a: u64, b: u64| {
        if a == b {
            Ok(())
        } else {
            Err(refuse(field, a, b))
        }
    };
    let epoch_step = stale.epoch.checked_add(1);
    match attempted {
        Transition::FloorRecord => {
            if newer.floor <= stale.floor {
                return Err(PairError {
                    attempted,
                    error: Error::new(
                        P,
                        Field::InstallFloor,
                        above(stale.floor, u64::MAX, newer.floor),
                    ),
                });
            }
            same(Field::Generation, stale.c, newer.c)?;
            same(Field::NextPosition, stale.next, newer.next)?;
            same(Field::Chain, stale.chain.into(), newer.chain.into())?;
            same(Field::Epoch, stale.epoch, newer.epoch)?;
        }
        Transition::Completion { .. } => {
            same(Field::Generation, stale.floor, newer.c)?;
            if newer.epoch != stale.epoch && Some(newer.epoch) != epoch_step {
                return Err(refuse(Field::Epoch, stale.epoch, newer.epoch));
            }
        }
        Transition::RecoveryWithoutInstallation => {
            same(Field::Generation, stale.c, newer.c)?;
            same(Field::NextPosition, stale.next, newer.next)?;
            same(Field::Chain, stale.chain.into(), newer.chain.into())?;
            match epoch_step {
                Some(step) => same(Field::Epoch, step, newer.epoch)?,
                None => {
                    return Err(PairError {
                        attempted,
                        error: Error::new(P, Field::Epoch, Problem::Overflow),
                    });
                }
            }
        }
    }
    let may_be_clean = attempted
        == Transition::Completion {
            final_recovery: false,
        };
    if !may_be_clean {
        same(Field::TailFlags, 0, (newer.flags & CLEAN).into())?;
    }
    Ok(attempted)
}

/// A contradictory pair: the transition the newer slot's floors suggest and
/// the first field that breaks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairError {
    pub attempted: Transition,
    pub error: Error,
}

/// The first field in which two copies of one publication differ.
fn compare_copies(first: &Tail, second: &Tail) -> Result<()> {
    for (field, a, b) in [
        (Field::PublicationCount, first.k, second.k),
        (Field::Generation, first.c, second.c),
        (Field::NextPosition, first.next, second.next),
        (Field::Chain, first.chain.into(), second.chain.into()),
        (Field::TailFlags, first.flags.into(), second.flags.into()),
        (Field::Epoch, first.epoch, second.epoch),
        (Field::InstallFloor, first.floor, second.floor),
    ] {
        expect(P, field, a, b)?;
    }
    Ok(())
}

/// The outcome of tail selection. Only the first two variants give a tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailSelection {
    /// The newest publication and the one before it, a permitted transition.
    Pair {
        selected: CheckedTail,
        stale: CheckedTail,
        transition: Transition,
    },
    /// No block holds publication `k - 1`. The state after format, after a
    /// torn publication that recovery has not repaired, or after a fault.
    Sole { tail: CheckedTail },
    /// All four blocks are blank: the group is not formatted.
    Unformatted,
    /// No valid block, and not all blank. Replay refuses.
    NoValidSlot,
    /// At least one block is sealed and its clean flag contradicts its own
    /// floor or `c`. Replay refuses, whatever the others hold and whichever
    /// is newer.
    CleanContradiction,
    /// Publications `k` and `k - 1` are not adjacent. Replay refuses.
    Contradictory {
        selected: CheckedTail,
        stale: CheckedTail,
        reason: PairError,
    },
    /// Two valid copies of publication `k` or `k - 1` differ. Replay refuses.
    CopiesDiffer { k: u64, error: Error },
}

/// The four tail blocks of a group and what they select.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tails {
    /// In the order of [`TailSlot::ALL`].
    pub slots: [SlotState; TailSlot::ALL.len()],
    pub selection: TailSelection,
}

impl Tails {
    /// Apply the selection rules to the states of all four blocks. Reads no
    /// ring block. A valid copy older than `k - 1` is ignored: the next
    /// publications replace it.
    pub fn select(slots: [SlotState; TailSlot::ALL.len()]) -> Self {
        Self {
            slots,
            selection: choose(&slots),
        }
    }

    pub const fn slot(&self, slot: TailSlot) -> &SlotState {
        &self.slots[slot as usize]
    }

    /// The selected tail, if the rules give one.
    pub const fn selected(&self) -> Option<&CheckedTail> {
        match &self.selection {
            TailSelection::Pair { selected, .. } | TailSelection::Sole { tail: selected } => {
                Some(selected)
            }
            _ => None,
        }
    }

    /// The copies of the selected tail that are missing or stale, for
    /// recovery to restore.
    pub fn lost_copies(&self) -> impl Iterator<Item = TailSlot> + '_ {
        self.selected().into_iter().flat_map(|tail| {
            let copies = tail.slot().copies().into_iter();
            copies.filter(|slot| *self.slot(*slot) != SlotState::Valid(*tail))
        })
    }
}

fn choose(slots: &[SlotState]) -> TailSelection {
    if slots
        .iter()
        .any(|s| matches!(s, SlotState::CleanContradiction { .. }))
    {
        return TailSelection::CleanContradiction;
    }
    let valid = || {
        slots.iter().filter_map(|s| match s {
            SlotState::Valid(tail) => Some(tail),
            _ => None,
        })
    };
    let Some(selected) = valid().max_by_key(|t| t.k) else {
        return match slots.iter().all(|s| *s == SlotState::Blank) {
            true => TailSelection::Unformatted,
            false => TailSelection::NoValidSlot,
        };
    };
    let stale = valid().find(|t| t.k == selected.k - 1);
    for one in [Some(selected), stale].into_iter().flatten() {
        for other in valid().filter(|t| t.k == one.k) {
            if let Err(error) = compare_copies(one, other) {
                return TailSelection::CopiesDiffer { k: one.k, error };
            }
        }
    }
    let selected = *selected;
    let Some(&stale) = stale else {
        return TailSelection::Sole { tail: selected };
    };
    match check_pair(&stale, &selected) {
        Ok(transition) => TailSelection::Pair {
            selected,
            stale,
            transition,
        },
        Err(reason) => TailSelection::Contradictory {
            selected,
            stale,
            reason,
        },
    }
}

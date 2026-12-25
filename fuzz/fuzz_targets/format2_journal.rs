// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![no_main]
#![forbid(unsafe_code)]

use astrafs_core::{
    Block,
    format2::{
        Context, Field,
        envelope::{self, Expect, Generation, Magic, MagicRule, Owner, Position},
        inode::{FORK, InodeLeaf, InodeRecord, fork, mode},
        journal::{
            descriptor::{
                self, DataBudget, Descriptor, End, Entry, Expected, Header, Kind, MAX_IMAGES,
                Refusal, Successor,
            },
            image::{self, DataBlock, ImageError},
            tail::{
                self, CheckedTail, CleanContradiction, SlotState, Tail, TailSelection, Tails,
                Transition,
            },
        },
        layout::TailSlot,
        mapping::{Binding, InlineItems, Item, ItemSpec, State},
    },
};
use astrafs_properties::format2::{
    Fields, block_of, context, crc32c, dynamic, envelope, mutate, refused, reseal, reseal_records,
    round_trip,
};
use libfuzzer_sys::fuzz_target;

// Tail pairs ----------------------------------------------------------------

/// A slot's state from its raw bytes, by the format's rules and `u128`
/// arithmetic. It shares no code with the decoder but the layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Blank,
    Invalid,
    Clean(CleanContradiction),
    Valid,
}

fn word(block: &Block, at: usize) -> u64 {
    u64::from_le_bytes(block[at..at + 8].try_into().unwrap())
}

fn slot_model(block: &Block, slot: TailSlot, context: &Context) -> Slot {
    if block.iter().all(|&b| b == 0) {
        return Slot::Blank;
    }
    let group = &context.group;
    let odd = matches!(slot, TailSlot::B | TailSlot::MirrorB);
    // Primaries are the first two journal blocks, mirrors the last two.
    let address = match slot {
        TailSlot::A => group.start() + 1,
        TailSlot::B => group.start() + 2,
        TailSlot::MirrorA => group.start() + u64::from(group.journal()) - 1,
        TailSlot::MirrorB => group.start() + u64::from(group.journal()),
    };
    let (k, c, next, floor) = (
        word(block, 64),
        word(block, 48),
        word(block, 72),
        word(block, 96),
    );
    let half = |at: usize| u32::from_le_bytes(block[at..at + 4].try_into().unwrap());
    let ring = u64::from(group.journal()) - 4;
    let first = group.start() + 3;
    let bound = u128::from(c) + u128::from(ring / 2);
    let formed = crc32c(&block[..4092]) == half(4092)
        && &block[..8] == b"AFS2JTAL"
        && word(block, 8) == address
        && block[16..32] == context.volume_id
        && half(32) == group.id()
        && block[36..48] == [0; 12]
        && c != 0
        && word(block, 56) == 0
        && k != 0
        && (k % 2 == 1) == odd
        && (first..first + ring).contains(&next)
        && (c != 1 || half(80) == 0)
        && half(84) <= 1
        && (floor == 0 || (c < floor && u128::from(floor) <= bound))
        && block[104..4092].iter().all(|&b| b == 0);
    match (formed, half(84), floor, c) {
        (false, ..) => Slot::Invalid,
        (true, 0, ..) => Slot::Valid,
        (true, _, 0, 1) => Slot::Clean(CleanContradiction::NoCheckpoint),
        (true, _, 0, _) => Slot::Valid,
        (true, ..) => Slot::Clean(CleanContradiction::ActiveFloor),
    }
}

/// The three transitions in `u128`, with T1. `None` is a contradiction.
fn pair_model(s: &Tail, n: &Tail) -> Option<Transition> {
    let one_more = |a: u64, b: u64| u128::from(a) + 1 == u128::from(b);
    let unmoved = (s.c, s.next, s.chain) == (n.c, n.next, n.chain);
    let clean = n.flags & 1 == 1;
    if !one_more(s.k, n.k) {
        None
    } else if n.floor != 0 {
        (n.floor > s.floor && unmoved && s.epoch == n.epoch && !clean)
            .then_some(Transition::FloorRecord)
    } else if s.floor != 0 {
        let final_recovery = one_more(s.epoch, n.epoch);
        (n.c == s.floor && (final_recovery && !clean || s.epoch == n.epoch))
            .then_some(Transition::Completion { final_recovery })
    } else {
        (unmoved && one_more(s.epoch, n.epoch) && !clean)
            .then_some(Transition::RecoveryWithoutInstallation)
    }
}

/// What four slot states select, by the format's rules.
fn selection_model(states: &[SlotState; 4]) -> &'static str {
    if states
        .iter()
        .any(|s| matches!(s, SlotState::CleanContradiction { .. }))
    {
        return "clean";
    }
    let valid: Vec<Tail> = states
        .iter()
        .filter_map(|s| match s {
            SlotState::Valid(t) => Some(**t),
            _ => None,
        })
        .collect();
    let Some(k) = valid.iter().map(|t| t.k).max() else {
        return if states.iter().all(|s| *s == SlotState::Blank) {
            "unformatted"
        } else {
            "none"
        };
    };
    let of = |k: u64| valid.iter().filter(move |t| t.k == k).collect::<Vec<_>>();
    let (newest, older) = (of(k), of(k - 1));
    if [&newest, &older]
        .iter()
        .any(|c| c.windows(2).any(|w| w[0] != w[1]))
    {
        return "differ";
    }
    match older.first() {
        None => "sole",
        Some(older) if pair_model(older, newest[0]).is_some() => "pair",
        Some(_) => "contradictory",
    }
}

/// Selection from all four blocks agrees with the raw-byte model of each
/// slot, the selection model and the pair model. A valid slot is canonical,
/// and one whose clean flag contradicts it is never treated as missing.
fn select_four(blocks: &[Block; 4], context: &Context) -> TailSelection {
    let mut states = [SlotState::Blank; 4];
    for ((block, slot), out) in blocks.iter().zip(TailSlot::ALL).zip(&mut states) {
        let address = context.group.tail_address(slot);
        round_trip(
            block,
            Tail::decode(block, slot, context),
            address,
            |t, out| t.encode_at(slot, context, out),
        );
        *out = tail::classify_slot(block, slot, context);
        let state = match *out {
            SlotState::Blank => Slot::Blank,
            SlotState::Invalid(_) => Slot::Invalid,
            SlotState::CleanContradiction { reason, error, .. } => {
                assert_eq!(
                    (error.address, error.field),
                    (Some(address), Field::TailFlags)
                );
                Slot::Clean(reason)
            }
            SlotState::Valid(_) => Slot::Valid,
        };
        assert_eq!(state, slot_model(block, slot, context));
    }
    let tails = Tails::select(states);
    assert_eq!(tails.slots, states);
    let holds = |t: &CheckedTail| states.contains(&SlotState::Valid(*t));
    let name = match &tails.selection {
        TailSelection::Unformatted => "unformatted",
        TailSelection::NoValidSlot => "none",
        TailSelection::CleanContradiction => "clean",
        TailSelection::CopiesDiffer { .. } => "differ",
        TailSelection::Sole { tail } => {
            assert!(holds(tail));
            "sole"
        }
        TailSelection::Pair {
            selected,
            stale,
            transition,
        } => {
            assert!(holds(selected) && holds(stale));
            assert_eq!(pair_model(stale, selected), Some(*transition));
            assert_eq!(tail::check_pair(stale, selected), Ok(*transition));
            "pair"
        }
        TailSelection::Contradictory {
            selected,
            stale,
            reason,
        } => {
            assert!(holds(selected) && holds(stale));
            assert_eq!(tail::check_pair(stale, selected), Err(*reason));
            "contradictory"
        }
    };
    assert_eq!(name, selection_model(&states));
    // Recovery repairs copies of the selected tail only, in its own slots.
    let lost: Vec<_> = tails.lost_copies().collect();
    match tails.selected() {
        None => assert!(lost.is_empty()),
        Some(t) => {
            assert!(lost.len() < 2);
            for slot in TailSlot::ALL {
                let own = slot.primary() == t.slot() && *tails.slot(slot) != SlotState::Valid(*t);
                assert_eq!(lost.contains(&slot), own);
            }
        }
    }
    tails.selection
}

/// The mirror of a primary block: its own address, and a new checksum if the
/// old one was right.
fn mirror(block: &Block, slot: TailSlot, context: &Context) -> Block {
    let [from, to] = slot.copies().map(|s| context.group.tail_address(s));
    let mut out = *block;
    if word(block, 8) == from {
        let sealed = crc32c(&block[..4092]).to_le_bytes() == block[4092..];
        out[8..16].copy_from_slice(&to.to_le_bytes());
        if sealed {
            reseal(&mut out);
        }
    }
    out
}

/// Two publications select the same whether both copies of each are there,
/// or only the primaries, or only the mirrors.
fn select(a: &Block, b: &Block, context: &Context) -> TailSelection {
    let (ma, mb) = (
        mirror(a, TailSlot::A, context),
        mirror(b, TailSlot::B, context),
    );
    let none = [0; 4096];
    let both = select_four(&[*a, *b, ma, mb], context);
    // A block that only names its primary is no copy.
    if [(a, TailSlot::A), (b, TailSlot::B)]
        .iter()
        .all(|(x, s)| x[..] == none[..] || word(x, 8) == context.group.tail_address(*s))
    {
        // The errors name the block, but the outcome is the same.
        for one in [
            [*a, *b, none, none],
            [none, none, ma, mb],
            [*a, none, none, mb],
        ] {
            assert_eq!(select_four(&one, context), both);
        }
    }
    both
}

fn put(tail: &Tail, context: &Context, slots: &mut [Block; 2]) -> bool {
    let mut out = [0; 4096];
    match tail.encode(context, &mut out) {
        Ok(()) => {
            slots[usize::from(tail.slot() == TailSlot::B)] = out;
            true
        }
        Err(e) => {
            refused(&out);
            assert_eq!(e.address, Some(context.group.tail_address(tail.slot())));
            false
        }
    }
}

/// A stale tail and its successor by one of the three permitted
/// transitions, or an arbitrary successor; sometimes with one checked field
/// off. Both valid gives exactly the intended outcome.
fn pairs(f: &mut Fields<'_>, context: &Context) {
    let group = context.group;
    let (first, last) = (
        group.ring_start(),
        group.ring_start() + group.ring_len() - 1,
    );
    let limit = |c: u64| c.saturating_add(u64::from(group.journal() - 4) / 2);
    // Small sequences, or ones whose floor bound nears or passes u64::MAX.
    let c = if f.u8().is_multiple_of(4) {
        u64::MAX - f.within(0, 1024)
    } else {
        f.edge(1, 1 << 40)
    };
    let floor = if f.u8() & 1 == 0 {
        0
    } else {
        f.edge(c.saturating_add(1), limit(c))
    };
    let stale = Tail {
        k: f.edge(1, 1 << 40),
        c,
        next: f.edge(first, last),
        chain: if c == 1 { 0 } else { f.u32() },
        // Mostly clear for a floor record, which may never be clean.
        flags: match (floor, f.u8() % 16) {
            (_, 0) => 2,
            (0, n) => u32::from(n % 2),
            (_, n) => u32::from(n == 1),
        },
        epoch: f.edge(0, 1 << 40),
        floor,
    };
    let mut newer = Tail {
        k: stale.k.wrapping_add(1),
        flags: 0,
        ..stale
    };
    let intended = match f.u8() % 4 {
        0 => {
            newer.floor = f.edge(stale.floor.max(c).saturating_add(1), limit(c));
            (newer.floor > stale.floor).then_some(Transition::FloorRecord)
        }
        1 => {
            let final_recovery = f.u8() & 1 == 1;
            newer.c = stale.floor;
            newer.next = f.edge(first, last);
            newer.chain = f.u32();
            newer.floor = 0;
            // Only a checkpoint tail may set the clean flag.
            newer.flags = u32::from(!final_recovery && f.u8() & 1 == 1);
            newer.epoch = stale.epoch.wrapping_add(final_recovery.into());
            (stale.floor != 0 && newer.epoch >= stale.epoch)
                .then_some(Transition::Completion { final_recovery })
        }
        2 => {
            newer.floor = 0;
            newer.epoch = stale.epoch.wrapping_add(1);
            (stale.floor == 0 && newer.epoch > stale.epoch)
                .then_some(Transition::RecoveryWithoutInstallation)
        }
        _ => {
            newer = Tail {
                k: f.edge(1, u64::MAX),
                c: f.edge(1, u64::MAX),
                next: f.edge(first, last),
                chain: f.u32(),
                flags: f.u32() % 4,
                epoch: f.u64(),
                floor: f.edge(0, u64::MAX),
            };
            None
        }
    };
    // One checked field off. Completion leaves next and chain free.
    let off = match (intended, f.u8() % 8) {
        (None, _) => None,
        (Some(_), 0) => {
            newer.c = newer.c.wrapping_add(1 + u64::from(f.u8() % 4));
            Some(Field::Generation)
        }
        (Some(t), 1) => {
            // `edge` also gives positions outside the ring, up to u64::MAX.
            newer.next = if newer.next == last {
                first
            } else {
                newer.next.wrapping_add(1)
            };
            (!matches!(t, Transition::Completion { .. })).then_some(Field::NextPosition)
        }
        (Some(t), 2) => {
            newer.chain ^= 1 << (f.u8() % 32);
            (!matches!(t, Transition::Completion { .. })).then_some(Field::Chain)
        }
        (Some(t), 3) => {
            // A completion may advance the epoch by one, so step by two.
            newer.epoch = match t {
                Transition::Completion { .. } => stale.epoch.wrapping_add(2),
                _ => newer.epoch.wrapping_add(1),
            };
            Some(Field::Epoch)
        }
        (Some(t), 4) => {
            // A checkpoint tail may carry either value.
            newer.flags ^= 1;
            (t != Transition::Completion {
                final_recovery: false,
            })
            .then_some(Field::TailFlags)
        }
        _ => None,
    };
    let mut slots = [[0; 4096]; 2];
    let written = [
        put(&stale, context, &mut slots),
        put(&newer, context, &mut slots),
    ];
    let selection = select(&slots[0], &slots[1], context);
    if let (Some(transition), [true, true]) = (intended, written) {
        match (selection, off) {
            (TailSelection::Pair { transition: t, .. }, None) => assert_eq!(t, transition),
            (TailSelection::Contradictory { reason, .. }, Some(field)) => {
                assert_eq!(reason.error.field, field);
            }
            (selection, off) => panic!("{selection:?} for {transition:?} with {off:?} off"),
        }
    }

    // A sealed floor record made clean refuses, whatever the other slot
    // holds, and never exposes an older tail.
    for i in 0..2 {
        if word(&slots[i], 96) != 0 {
            let mut clean = slots;
            clean[i][84] = 1;
            reseal(&mut clean[i]);
            for other in [clean[1 - i], [0; 4096]] {
                clean[1 - i] = other;
                let got = select(&clean[0], &clean[1], context);
                assert!(matches!(got, TailSelection::CleanContradiction), "{got:?}");
            }
        }
    }

    // CLEAN before any checkpoint, in either slot. The encoder refuses it, so
    // the flag is set in a sealed tail at c = 1, with or without a floor.
    for i in 0..2 {
        let initial = Tail {
            k: 2 * (stale.k % (1 << 40)) + 2 + i as u64,
            c: 1,
            next: first + f.u64() % (last - first + 1),
            chain: 0,
            flags: 0,
            epoch: stale.epoch,
            floor: if f.u8() & 1 == 0 { 0 } else { 2 },
        };
        let mut sealed = slots;
        assert!(put(&initial, context, &mut sealed));
        select(&sealed[0], &sealed[1], context);
        sealed[i][84] = 1;
        reseal(&mut sealed[i]);
        let reason = if initial.floor == 0 {
            CleanContradiction::NoCheckpoint
        } else {
            CleanContradiction::ActiveFloor
        };
        let slot = [TailSlot::A, TailSlot::B][i];
        assert!(matches!(
            tail::classify_slot(&sealed[i], slot, context),
            SlotState::CleanContradiction { reason: r, .. } if r == reason
        ));
        let damaged = mutate(&slots[1 - i], f);
        for other in [slots[1 - i], damaged, [0; 4096]] {
            sealed[1 - i] = other;
            let got = select(&sealed[0], &sealed[1], context);
            assert!(matches!(got, TailSelection::CleanContradiction), "{got:?}");
        }
    }

    // Counters never wrap before recovery's fence.
    let publications = f.edge(0, 4);
    let advances = f.u8() & 1 == 1;
    let fits = stale.k.checked_add(publications).is_some()
        && (!advances || stale.epoch.checked_add(1).is_some());
    assert_eq!(
        stale.require_publications(publications, advances).is_ok(),
        fits
    );

    // Two copies of one publication that differ in one field.
    let mut other = stale;
    match f.u8() % 4 {
        0 => other.epoch ^= 1,
        1 => {
            other.next = if other.next == last {
                first
            } else {
                other.next.wrapping_add(1)
            }
        }
        2 => other.c = other.c.wrapping_add(1),
        _ => other.chain ^= 1,
    }
    let slot = stale.slot().copies()[1];
    let mut second = [0; 4096];
    if written[0] && stale.flags & 1 == 0 && other.encode_at(slot, context, &mut second).is_ok() {
        let mut four = [slots[0], slots[1], [0; 4096], [0; 4096]];
        four[slot as usize] = second;
        // A third publication may hide them, but only two or more later.
        let got = select_four(&four, context);
        let hidden = written[1] && newer.k > stale.k.saturating_add(1);
        assert!(
            hidden
                || matches!(got, TailSelection::CopiesDiffer { k, .. } if k == stale.k)
                || matches!(got, TailSelection::CleanContradiction)
                || newer.slot() == stale.slot(),
            "{got:?}"
        );
    }

    // A damaged or resealed slot of the pair.
    let i = usize::from(f.u8() & 1);
    slots[i] = mutate(&slots[i], f);
    if f.u8() & 1 == 1 {
        reseal(&mut slots[i]);
    }
    select(&slots[0], &slots[1], context);
}

// Descriptors ---------------------------------------------------------------

#[derive(Debug, PartialEq)]
enum Want {
    End(End),
    Valid(Header),
    Refused(Refusal),
}

/// Whether a descriptor body passes, from its raw bytes.
fn body_model(block: &Block, context: &Context) -> bool {
    let group = &context.group;
    let half = |at: usize| u16::from_le_bytes([block[at], block[at + 1]]);
    let count = usize::from(half(38));
    let data_count = half(70);
    let flags_pass = match half(68) {
        0 => data_count == 0,
        1 => context.features.data_check() && (1..=256).contains(&data_count),
        _ => false,
    };
    let homes: Vec<u64> = (0..count).map(|i| word(block, 80 + 16 * i)).collect();
    let dynamic = |home: u64| group.data_start() <= home && home < group.end();
    let bitmap = |home: u64| group.bitmap_start() <= home && home < group.summary_start();
    let entries_pass = homes.iter().enumerate().all(|(i, &home)| {
        let at = 80 + 16 * i;
        let allowed = match block[at + 12] {
            1 => home == group.start() || bitmap(home) || dynamic(home),
            2 => dynamic(home),
            _ => false,
        };
        allowed && block[at + 13..at + 16] == [0; 3] && !homes[..i].contains(&home)
    });
    flags_pass && entries_pass && block[80 + 16 * count..4092].iter().all(|&b| b == 0)
}

/// Classification agrees with a model of the format's order: the cursor, a
/// blank block, the envelope, the body (D1), then epoch, sequence and chain
/// from the raw bytes.
fn judge(block: &Block, expected: &Expected, context: &Context) {
    let position = expected.position;
    let ring = u64::from(context.group.journal()) - 4;
    let first = context.group.start() + 3;
    let want = Expect::group(Magic::Descriptor, position, Generation::AtMost(u64::MAX));
    let outcome = outcome(block, expected, context);
    if !(first..first + ring).contains(&position) {
        // Refused before any byte is judged, blank or not.
        let Want::Refused(Refusal::InvalidPosition { error }) = outcome else {
            panic!("cursor {position} gave {outcome:?}")
        };
        assert_eq!(
            (error.field, error.address),
            (Field::Position, Some(position))
        );
        return;
    }
    if block.iter().all(|&b| b == 0) {
        assert_eq!(outcome, Want::End(End::Empty));
        return;
    }
    if let Err(e) = envelope::check(block, &want, context) {
        assert_eq!(outcome, Want::End(End::Incomplete(e)));
        return;
    }
    let body = Descriptor::decode(block, position, Generation::AtMost(u64::MAX), context);
    assert_eq!(body.is_ok(), body_model(block, context));
    let d = match body {
        Err(error) => {
            // A sealed descriptor with an invalid body refuses, whatever
            // epoch, sequence and chain its bytes hold.
            assert_eq!(
                outcome,
                Want::Refused(Refusal::InvalidBody { position, error })
            );
            return;
        }
        Ok(d) => d,
    };
    let (epoch, sequence) = (word(block, 72), word(block, 48));
    let chain = u32::from_le_bytes(block[64..68].try_into().unwrap());
    let model = if epoch < expected.epoch {
        Want::End(End::Retired { epoch })
    } else if epoch > expected.epoch {
        Want::Refused(Refusal::FutureEpoch {
            position,
            expected: expected.epoch,
            actual: epoch,
        })
    } else if sequence < expected.sequence {
        Want::End(End::EarlierLap { sequence })
    } else if sequence > expected.sequence {
        Want::Refused(Refusal::LargerSequence {
            position,
            expected: expected.sequence,
            actual: sequence,
        })
    } else if chain != expected.chain {
        Want::Refused(Refusal::ChainConflict {
            position,
            sequence,
            expected: expected.chain,
            stored: chain,
        })
    } else {
        Want::Valid(d.header())
    };
    assert_eq!(outcome, model);
}

/// Gap evidence is a whole valid descriptor at its position with a later
/// epoch, or with this epoch and a sequence above the newest examined.
fn evidence(block: &Block, expected: &Expected, context: &Context) {
    let position = expected.position;
    let any = Generation::AtMost(u64::MAX);
    let valid = Descriptor::decode(block, position, any, context).is_ok();
    let (epoch, sequence) = (word(block, 72), word(block, 48));
    let newer = (epoch, sequence) > (expected.epoch, expected.sequence);
    let model = (valid && (epoch > expected.epoch || epoch == expected.epoch && newer))
        .then_some((epoch, sequence));
    assert_eq!(
        descriptor::gap_evidence(block, position, expected.epoch, expected.sequence, context),
        model
    );
}

fn outcome(block: &Block, expected: &Expected, context: &Context) -> Want {
    match descriptor::classify(block, expected, context) {
        Ok(Successor::Valid(d)) => Want::Valid(d.header()),
        Ok(Successor::End(end)) => Want::End(end),
        Err(refusal) => Want::Refused(refusal),
    }
}

fn decode(block: &Block, position: u64, generation: Generation, context: &Context) {
    let result = Descriptor::decode(block, position, generation, context).map(|d| {
        let entries: Vec<Entry> = (0..d.len()).filter_map(|i| d.entry(i)).collect();
        (d.header(), entries)
    });
    round_trip(block, result, position, |(header, entries), out| {
        Descriptor::encode(header, entries, context, out)
    });
}

fn descriptors(f: &mut Fields<'_>, context: &Context) {
    let group = context.group;
    let (first, last) = (
        group.ring_start(),
        group.ring_start() + group.ring_len() - 1,
    );
    let flagged = f.u8();
    let data_check = (context.features.data_check() && flagged & 1 == 1) || flagged % 32 == 2;
    let header = Header {
        position: f.edge(first, last),
        sequence: f.edge(1, u64::MAX),
        chain: f.u32(),
        data_check,
        data_count: match (data_check, f.u8() % 16) {
            (true, _) => f.edge(1, 256) as u16,
            (false, 0) => 1,
            (false, _) => 0,
        },
        epoch: f.edge(1, u64::MAX - 1),
    };
    let mut entries: Vec<Entry> = Vec::new();
    for _ in 0..=usize::from(f.u8()) % (MAX_IMAGES + 1) {
        let kind = if f.u8().is_multiple_of(4) {
            Kind::Data
        } else {
            Kind::Metadata
        };
        let home = match f.u8() % 8 {
            0 => group.start(),
            1 => group.bitmap_start() + f.u64() % group.bitmap_blocks(),
            2 => f.u64(),
            _ => dynamic(f, context),
        };
        if entries.iter().all(|e| e.home != home) {
            entries.push(Entry {
                home,
                checksum: f.u32(),
                kind,
            });
        }
    }
    let mut seed = [0; 4096];
    if let Err(e) = Descriptor::encode(&header, &entries, context, &mut seed) {
        refused(&seed);
        if entries.len() <= MAX_IMAGES {
            assert_eq!(e.address, Some(header.position));
        }
        return;
    }
    decode(
        &seed,
        header.position,
        Generation::Exactly(header.sequence),
        context,
    );
    let d = Descriptor::decode(
        &seed,
        header.position,
        Generation::AtMost(u64::MAX),
        context,
    )
    .expect("the seed");
    let mut budget = DataBudget::new(context);
    let fits = u64::from(header.data_count) <= group.data_cap();
    assert_eq!(budget.admit(&d).is_ok(), fits);
    assert_eq!(
        budget.used(),
        if fits { header.data_count.into() } else { 0 }
    );

    // Each expectation the scan can hold at this position.
    let exact = Expected {
        position: header.position,
        sequence: header.sequence,
        chain: header.chain,
        epoch: header.epoch,
    };
    let other_chain = header.chain ^ (1 | f.u32());
    let case = match f.u8() % 6 {
        0 => Some((exact, Want::Valid(header))),
        1 => header.epoch.checked_add(1).map(|epoch| {
            let retired = End::Retired {
                epoch: header.epoch,
            };
            (Expected { epoch, ..exact }, Want::End(retired))
        }),
        2 => header.epoch.checked_sub(1).map(|epoch| {
            let refusal = Refusal::FutureEpoch {
                position: header.position,
                expected: epoch,
                actual: header.epoch,
            };
            (Expected { epoch, ..exact }, Want::Refused(refusal))
        }),
        3 => header.sequence.checked_add(1).map(|sequence| {
            let lap = End::EarlierLap {
                sequence: header.sequence,
            };
            (Expected { sequence, ..exact }, Want::End(lap))
        }),
        4 => header.sequence.checked_sub(1).map(|sequence| {
            let larger = Refusal::LargerSequence {
                position: header.position,
                expected: sequence,
                actual: header.sequence,
            };
            (Expected { sequence, ..exact }, Want::Refused(larger))
        }),
        _ => {
            let refusal = Refusal::ChainConflict {
                position: header.position,
                sequence: header.sequence,
                expected: other_chain,
                stored: header.chain,
            };
            let expected = Expected {
                chain: other_chain,
                ..exact
            };
            Some((expected, Want::Refused(refusal)))
        }
    };
    let Some((expected, outcome)) = case else {
        return;
    };
    judge(&seed, &expected, context);
    evidence(&seed, &expected, context);
    assert_eq!(self::outcome(&seed, &expected, context), outcome);

    // Mutations of the valid descriptor, resealed or not, and a blank slot.
    let mut block = mutate(&seed, f);
    if f.u8() & 1 == 1 {
        reseal(&mut block);
    }
    decode(
        &block,
        header.position,
        Generation::AtMost(u64::MAX),
        context,
    );
    judge(&block, &expected, context);
    judge(&[0; 4096], &expected, context);

    // The seed moved to any address and read there: never a successor
    // outside the ring.
    let mut moved = seed;
    let position = f.edge(first, last);
    moved[8..16].copy_from_slice(&position.to_le_bytes());
    reseal(&mut moved);
    for block in [&moved, &seed, &[0; 4096]] {
        judge(block, &Expected { position, ..exact }, context);
    }
    // One body byte changed under a valid seal.
    let mut body = seed;
    let at = 68 + usize::from(f.u16()) % (4092 - 68);
    body[at] ^= 1 << (f.u8() % 8);
    reseal(&mut body);
    judge(&body, &exact, context);
}

// Transactions --------------------------------------------------------------

/// One inode leaf image holding a regular file whose inline item was
/// written by this transaction, and optionally the raw images of its data
/// blocks (the hybrid policy, kind 2).
fn transactions(f: &mut Fields<'_>, context: &Context, raw: &Block) {
    let group = context.group;
    let integrity = context.features.integrity();
    let sequence = f.within(2, 1 << 40);
    let home = dynamic(f, context);
    let blocks = 1 + u32::from(f.u8() % 4);
    let n = u64::from(blocks);
    let room = group.end() - group.data_start() - n;
    let mut physical = group.data_start() + f.u64() % (room + 1);
    if (physical..physical + n).contains(&home) {
        physical = if home + 1 + n <= group.end() {
            home + 1
        } else {
            home - n
        };
    }
    let data: Vec<Block> = (0..blocks)
        .map(|j| {
            let mut d = *raw;
            d[0] ^= j as u8;
            d
        })
        .collect();
    let (inode, inode_generation) = (2 + f.u64() % 1_000, 1 + u64::from(f.u32()));
    let item = Item {
        logical: f.u64() % (1 << 40),
        physical,
        blocks,
        state: State::Written,
        allocation_generation: f.within(1, sequence),
        data_generation: sequence,
    };
    let digests: Vec<u64> = if integrity {
        (0..blocks)
            .map(|j| {
                let binding = Binding::for_item(context, inode, inode_generation, &item, j);
                binding.expect("a binding").digest(&data[j as usize])
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut fork = [0; FORK];
    let spec = [ItemSpec {
        item,
        digests: &digests,
    }];
    let used = InlineItems::pack(&spec, integrity, &mut fork).expect("up to four blocks fit");
    let record = InodeRecord {
        number: inode,
        generation: inode_generation,
        mode: mode::S_IFREG | 0o644,
        data_format: fork::EXTENTS,
        links: 1,
        size: 4096 * (item.logical + n),
        blocks: n,
        data_bytes: used as u16,
        fork,
        ..InodeRecord::default()
    };
    let leaf = Expect {
        magic: MagicRule::Exactly(Magic::Inode, 0),
        address: home,
        owner: Owner::Group,
        generation: Generation::Exactly(sequence),
        position: Position::Unknown,
    };
    let mut image = [0; 4096];
    let header = envelope(Magic::Inode, home, sequence, context);
    InodeLeaf::encode(&header, &[record], &leaf, context, &mut image).expect("the image");

    let hybrid = f.u8() & 1 == 1;
    let mut entries = vec![Entry {
        home,
        checksum: envelope::canonical(&image),
        kind: Kind::Metadata,
    }];
    if hybrid {
        for j in 0..blocks {
            entries.push(Entry {
                home: physical + u64::from(j),
                checksum: crc32c(&data[j as usize]),
                kind: Kind::Data,
            });
        }
    }
    let data_check = context.features.data_check();
    let header = Header {
        position: group.ring_start() + f.u64() % group.ring_len(),
        sequence,
        chain: f.u32(),
        data_check,
        data_count: if data_check { blocks as u16 } else { 0 },
        epoch: f.u64(),
    };
    let mut images: Vec<&Block> = vec![&image];
    if hybrid {
        images.extend(data.iter());
    }
    let check = |entries: &[Entry], images: &[&Block]| {
        let mut block = [0; 4096];
        Descriptor::encode(&header, entries, context, &mut block).expect("the descriptor");
        let d = Descriptor::decode(
            &block,
            header.position,
            Generation::Exactly(sequence),
            context,
        )
        .expect("the descriptor");
        let result = image::check_images(&d, images, context);
        let mut found = [DataBlock::default(); 4];
        let blocks = result
            .is_ok()
            .then(|| image::data_check_blocks(&d, images, context, &mut found));
        (result, blocks, found)
    };

    // The complete set passes, and a data-check transaction lists every
    // new block, each verifying against its data. Kind 2 without INTEGRITY
    // contradicts the transaction's binding.
    let first_data = entries.iter().position(|e| e.kind == Kind::Data);
    let (result, listed, found) = check(&entries, &images);
    match (first_data, integrity) {
        (Some(entry), false) => assert!(matches!(
            result,
            Err(ImageError::Contradiction { entry: e, .. }) if e == entry
        )),
        _ => assert_eq!(result, Ok(())),
    }
    if result.is_ok() {
        assert_eq!(
            listed,
            Some(Ok(if data_check { blocks as usize } else { 0 }))
        );
        for (j, block) in found.iter().take(listed.unwrap().unwrap()).enumerate() {
            assert_eq!(block.physical, physical + j as u64);
            assert_eq!(block.verify(context, &data[j]), Ok(()));
        }
    }

    // A missing image is an image failure.
    let last = images.len() - 1;
    assert!(matches!(
        check(&entries, &images[..last]).0,
        Err(ImageError::Failure { entry, .. }) if entry == last
    ));

    // One flipped bit in a raw data image fails its C7.
    if hybrid {
        let j = usize::from(f.u8()) % data.len();
        let mut flipped = data[j];
        flipped[usize::from(f.u16()) % 4096] ^= 1 << (f.u8() % 8);
        let mut changed = images.clone();
        changed[1 + j] = &flipped;
        assert!(matches!(
            check(&entries, &changed).0,
            Err(ImageError::Failure { entry, .. }) if entry == 1 + j
        ));
    }

    // C7 alone never binds: a raw image of a block that no written item of
    // this transaction maps contradicts the set.
    let mut stray = group.data_start() + f.u64() % (group.end() - group.data_start());
    while stray == home || (physical..physical + n).contains(&stray) {
        stray = if stray + 1 < group.end() {
            stray + 1
        } else {
            group.data_start()
        };
    }
    let mut more = entries.clone();
    more.push(Entry {
        home: stray,
        checksum: crc32c(raw),
        kind: Kind::Data,
    });
    let mut with_stray = images.clone();
    with_stray.push(raw);
    let contradicting = if integrity {
        more.len() - 1
    } else {
        first_data.unwrap_or(more.len() - 1)
    };
    match check(&more, &with_stray).0 {
        Err(ImageError::Contradiction { entry, error }) => {
            assert_eq!(entry, contradicting);
            assert_eq!(error.address, Some(more[entry].home));
        }
        other => panic!("a stray raw image gave {other:?}"),
    }

    // The class of a kind-2 set depends on the set, not on its order. The
    // stray image contradicts; a wrong C8 of a bound block outranks it.
    if integrity && hybrid {
        let j = usize::from(f.u8()) % digests.len();
        for wrong in [false, true] {
            let mut stored = digests.clone();
            if wrong {
                stored[j] ^= 1 << (f.u8() % 64);
            }
            let mut fork = [0; FORK];
            let spec = [ItemSpec {
                item,
                digests: &stored,
            }];
            InlineItems::pack(&spec, true, &mut fork).expect("the same length");
            let mut leaf_block = [0; 4096];
            InodeLeaf::encode(
                &envelope(Magic::Inode, home, sequence, context),
                &[InodeRecord { fork, ..record }],
                &leaf,
                context,
                &mut leaf_block,
            )
            .expect("the image");
            let mut set: Vec<(Entry, &Block)> = more
                .iter()
                .copied()
                .zip(with_stray.iter().copied())
                .collect();
            set[0] = (
                Entry {
                    checksum: envelope::canonical(&leaf_block),
                    ..more[0]
                },
                &leaf_block,
            );
            for i in (1..set.len()).rev() {
                set.swap(i, usize::from(f.u8()) % (i + 1));
            }
            let entries: Vec<Entry> = set.iter().map(|s| s.0).collect();
            let images: Vec<&Block> = set.iter().map(|s| s.1).collect();
            let at = |home| entries.iter().position(|e| e.home == home).unwrap();
            match check(&entries, &images).0 {
                Err(ImageError::Failure { entry, error }) if wrong => {
                    assert_eq!(entry, at(physical + j as u64));
                    assert_eq!(error.field, Field::Digest);
                }
                Err(ImageError::Contradiction { entry, .. }) if !wrong => {
                    assert_eq!(entry, at(stray));
                }
                other => panic!("wrong C8 {wrong}: {other:?}"),
            }
            assert!(matches!(
                check(&entries, &images[..images.len() - 1]).0,
                Err(ImageError::Failure { entry, .. }) if entry == images.len() - 1
            ));
        }
    }

    // A changed leaf image, resealed with its entry updated or not. Images
    // are judged before any binding, so a failing leaf image is reported
    // as entry 0 whatever the binding would say.
    let mut changed = mutate(&image, f);
    if f.u8() & 1 == 1 {
        reseal_records(&mut changed);
        entries[0].checksum = envelope::canonical(&changed);
    }
    let alone = image::check_metadata_image(&entries[0], &changed, sequence, context);
    let mut changed_images = images.clone();
    changed_images[0] = &changed;
    match (alone, check(&entries, &changed_images).0) {
        (Err(e), Err(ImageError::Failure { entry: 0, error })) => assert_eq!(e, error),
        (Err(e), result) => panic!("a failing image {e} gave {result:?}"),
        (
            Ok(_),
            Err(ImageError::Failure { entry, .. } | ImageError::Contradiction { entry, .. }),
        ) => {
            assert!(entry >= 1);
        }
        (Ok(_), Ok(())) => {}
    }
}

fuzz_target!(|input: &[u8]| {
    let mut f = Fields::new(input);
    let context = context(&mut f);

    // Arbitrary bytes as tails, descriptors and expectations.
    let raw = block_of(input);
    let mut resealed = raw;
    reseal(&mut resealed);
    select(&raw, &resealed, &context);
    select(&resealed, &resealed, &context);
    let expected = Expected {
        // Mostly in the ring, so that the block itself is judged.
        position: f.edge(
            context.group.ring_start(),
            context.group.ring_start() + context.group.ring_len() - 1,
        ),
        sequence: f.u64(),
        chain: f.u32(),
        epoch: f.u64(),
    };
    for block in [&raw, &resealed] {
        judge(block, &expected, &context);
        evidence(block, &expected, &context);
        decode(
            block,
            expected.position,
            Generation::AtMost(u64::MAX),
            &context,
        );
    }

    pairs(&mut f, &context);
    descriptors(&mut f, &context);
    transactions(&mut f, &context, &raw);
});

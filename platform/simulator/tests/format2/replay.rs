// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Phase 1 on damaged, stale and contradictory rings and tails. Every
//! history comes from the writer; only the named damage is applied by hand.
//! `refusal` repeats each classification as a recovery and as both
//! diagnostics, twice, and requires zero writes and zero flushes.

use crate::{
    fixture::{Op, Txn, Volume, content},
    rig::{
        both, commit, diagnose, formatted, peek, poke, reader, refusal, reopen, reseal, selected,
        session, sole_tail, store,
    },
};
use astrafs_core::{
    Block,
    format2::{
        Context, Field, Problem,
        envelope::canonical,
        journal::{
            descriptor::{Descriptor, End, Entry, Header, Kind, Refusal as Bad},
            scan::{DiscardCause, Refusal, Retention, StopReason},
            storage::Damage,
            tail::{CLEAN, SlotState, Tail, TailSelection},
            writer::{Clean, CommitOrder, Trigger, WriteError},
        },
        layout::TailSlot,
    },
};
use astrafs_simulator::Image;

/// Three live transactions after a checkpoint, and where each one lies.
struct Live {
    image: Image,
    ctx: Context,
    states: Vec<Volume>,
    txns: Vec<Txn>,
    at: Vec<u64>,
}

fn live(order: CommitOrder) -> Live {
    let (image, ctx, mut v) = formatted(order, 64);
    let setup = v.apply(&[Op::Create("a"), Op::Write("a", 0, vec![1]), Op::Create("b")]);
    let mut states = vec![v.clone()];
    let mut txns = Vec::new();
    for tag in 2..5 {
        txns.push(v.apply(&[Op::Write("a", 0, vec![tag])]));
        states.push(v.clone());
    }
    let (at, image) = session(&image, &ctx, |w, sim| {
        commit(w, sim, &setup).unwrap();
        w.checkpoint(sim, Clean::Never).unwrap();
        let mut at = Vec::new();
        for txn in &txns {
            at.push(w.tail().next + w.ring_used());
            commit(w, sim, txn).unwrap();
        }
        at.push(w.tail().next + w.ring_used());
        at
    });
    Live {
        image,
        ctx,
        states,
        txns,
        at,
    }
}

fn accepted(
    image: &Image,
    live: &Live,
    n: usize,
) -> astrafs_core::format2::journal::recover::Recovery {
    let (r, end, _) = reopen(image, &live.ctx).unwrap();
    assert_eq!(r.classification.transactions, n);
    live.states[n].check(&mut reader(&end), &[]).unwrap();
    // The same bytes give the same classification to a diagnostic.
    for retention in [Retention::Retain, Retention::Release] {
        let (mut c, _) = diagnose(image, &live.ctx, retention).unwrap();
        c.usage = r.classification.usage;
        assert_eq!(c, r.classification);
    }
    // And a second open finds nothing left to do.
    let (again, end, _) = reopen(&end, &live.ctx).unwrap();
    assert_eq!(again.classification.transactions, 0);
    live.states[n].check(&mut reader(&end), &[]).unwrap();
    r
}

type Change<'a> = &'a dyn Fn(&mut Block);

/// A metadata image from another transaction, and a body damaged under an
/// unchanged trailer: both fail C6 or the generation, by position.
#[test]
fn substituted_and_damaged_images() {
    for order in [CommitOrder::TwoFlush, CommitOrder::DataCheck] {
        let live = live(order);
        let stale = peek(&live.image, live.at[0] + 1);
        let changes: [(&str, Change<'_>); 3] = [
            ("substituted", &|b| *b = stale),
            ("damaged body", &|b| b[700] ^= 0x10),
            ("resealed body", &|b| {
                b[4000] ^= 1;
                reseal(b);
            }),
        ];
        for (name, change) in changes {
            // In the newest transaction it is a discard, reported.
            let image = poke(&live.image, live.at[2] + 1, change);
            let r = accepted(&image, &live, 2);
            let d = r.classification.discarded.unwrap();
            assert_eq!((d.sequence, d.position), (5, live.at[2]), "{name}");
            let home = live.txns[2].images[0].0;
            assert!(matches!(d.cause, DiscardCause::Image { entry: 0, home: h, .. } if h == home));
            assert_eq!(r.classification.stop.reason, StopReason::Discarded);
            // In a followed one it refuses.
            let image = poke(&live.image, live.at[1] + 1, change);
            if name == "substituted"
                && peek(&image, live.at[1] + 1) == peek(&live.image, live.at[1] + 1)
            {
                continue;
            }
            match refusal(&image, &live.ctx) {
                Refusal::FollowedImage {
                    sequence: 4,
                    entry: 0,
                    ..
                } => {}
                other => panic!("{name}: {other:?}"),
            }
        }
    }
}

fn redo(block: &Block, live: &Live, change: impl FnOnce(&mut Header, &mut Vec<Entry>)) -> Block {
    redo_in(block, &live.ctx, change)
}

pub fn redo_in(
    block: &Block,
    ctx: &Context,
    change: impl FnOnce(&mut Header, &mut Vec<Entry>),
) -> Block {
    let position = u64::from_le_bytes(block[8..16].try_into().unwrap());
    let limit = astrafs_core::format2::envelope::Generation::AtMost(u64::MAX);
    let d = Descriptor::decode(block, position, limit, ctx).unwrap();
    let mut header = d.header();
    let mut entries = (0..d.len()).map(|i| d.entry(i).unwrap()).collect();
    change(&mut header, &mut entries);
    let mut out = [0; 4096];
    Descriptor::encode(&header, &entries, ctx, &mut out).unwrap();
    out
}

/// The block at an expected position, one row per outcome. The cursor is
/// that of the second live transaction, after a valid first one.
#[test]
fn expected_position_table() {
    let live = live(CommitOrder::DataCheck);
    let at = live.at[1];
    let good = peek(&live.image, at);
    let put = |block| store(&live.image, &[(at, block)]);
    // Without the third transaction the scan ends at that position. Behind it,
    // the third one is evidence, whatever the end looks like.
    let stop = |image: &Image| {
        assert!(matches!(
            refusal(image, &live.ctx),
            Refusal::GapEvidence { position, sequence: 5, examined: 3, .. }
                if position == live.at[2]
        ));
        let alone = store(image, &[(live.at[2], [0; 4096])]);
        let r = accepted(&alone, &live, 1);
        assert_eq!(r.classification.discarded, None);
        let stop = r.classification.stop;
        assert_eq!((stop.position, stop.sequence), (at, 4));
        match stop.reason {
            StopReason::End(end) => end,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(stop(&put([0; 4096])), End::Empty);
    let mut torn = good;
    torn[512..].fill(0);
    assert!(matches!(stop(&put(torn)), End::Incomplete(_)));
    let mut elsewhere = good;
    elsewhere[8] ^= 1;
    reseal(&mut elsewhere);
    assert!(matches!(stop(&put(elsewhere)), End::Incomplete(_)));
    let earlier = redo(&good, &live, |h, _| h.epoch -= 1);
    assert_eq!(stop(&put(earlier)), End::Retired { epoch: 0 });
    let lap = redo(&good, &live, |h, _| h.sequence = 2);
    assert_eq!(stop(&put(lap)), End::EarlierLap { sequence: 2 });

    // Typed refusals never become an end or a gap.
    let typed = |block| match refusal(&put(block), &live.ctx) {
        Refusal::Descriptor {
            position,
            sequence: 4,
            refusal,
        } if position == at => refusal,
        other => panic!("{other:?}"),
    };
    let future = redo(&good, &live, |h, _| h.epoch += 1);
    assert!(matches!(typed(future), Bad::FutureEpoch { .. }));
    let conflict = redo(&good, &live, |h, _| h.chain ^= 1);
    assert!(matches!(typed(conflict), Bad::ChainConflict { .. }));
    let larger = redo(&good, &live, |h, _| h.sequence = 9);
    assert!(matches!(typed(larger), Bad::LargerSequence { .. }));
    // An invalid body outranks an earlier epoch, a sequence and a chain.
    let mut body = redo(&good, &live, |h, _| {
        h.epoch -= 1;
        h.sequence = 2;
        h.chain ^= 1;
    });
    body[92] = 3;
    reseal(&mut body);
    assert!(matches!(typed(body), Bad::InvalidBody { .. }));

    // Hybrid stays disabled: refused before its images are read.
    let hybrid = redo(&good, &live, |_, e| {
        e[0].kind = Kind::Data;
        e[0].home = live.ctx.group.data_start() + 9;
    });
    let image = put(hybrid);
    assert!(matches!(
        refusal(&image, &live.ctx),
        Refusal::Hybrid {
            sequence: 4,
            entry: 0,
            ..
        }
    ));
}

/// The first position after the tail obeys the same rules, with the tail's
/// chain, and across a ring end.
#[test]
fn the_tail_supplies_the_first_expectation() {
    let live = live(CommitOrder::TwoFlush);
    let first = peek(&live.image, live.at[0]);
    let conflict = redo(&first, &live, |h, _| h.chain ^= 0x100);
    let image = store(&live.image, &[(live.at[0], conflict)]);
    match refusal(&image, &live.ctx) {
        Refusal::Descriptor {
            sequence: 3,
            refusal: Bad::ChainConflict { .. },
            ..
        } => {}
        other => panic!("{other:?}"),
    }
}

/// Counts are judged before any data block is read.
#[test]
fn data_counts() {
    let live = live(CommitOrder::DataCheck);
    let at = live.at[2];
    let good = peek(&live.image, at);
    for (count, actual) in [(2, 1), (256, 1)] {
        let bad = redo(&good, &live, |h, _| h.data_count = count);
        let image = store(&live.image, &[(at, bad)]);
        match refusal(&image, &live.ctx) {
            Refusal::DataCount { sequence: 5, error } => assert_eq!(
                error.problem,
                Problem::Expected {
                    expected: count.into(),
                    actual
                }
            ),
            other => panic!("{other:?}"),
        }
        // Only the two good predecessors' blocks were read.
        assert_eq!(data_reads(&image, &live.ctx), 2);
    }
    // An image failure outranks the count.
    let bad = redo(&good, &live, |h, _| h.data_count = 2);
    let image = store(&live.image, &[(at, bad)]);
    let image = poke(&image, at + 2, |b| b[99] ^= 1);
    let c = accepted(&image, &live, 2).classification;
    assert!(matches!(
        c.discarded.unwrap().cause,
        DiscardCause::Image { entry: 1, .. }
    ));
}

fn data_reads(image: &Image, ctx: &Context) -> usize {
    use astrafs_core::format2::journal::recover::recover;
    use astrafs_simulator::{Operation, Simulator};
    let mut sim = Simulator::reopen(image.clone());
    let _ = recover(&mut sim, ctx, &mut crate::rig::Memory::new(ctx).storage());
    sim.trace()
        .iter()
        .filter(|op| matches!(op, Operation::Read(b) if ctx.group.is_dynamic(*b)))
        .count()
}

/// A ring whose counts sum above J - 2. The writer cannot produce it, so the
/// second descriptor's count is raised by hand.
#[test]
fn cumulative_data_count() {
    let (image, ctx, mut v) = formatted(CommitOrder::DataCheck, 900);
    let txns = [
        v.apply(&[Op::Create("a"), Op::Create("b")]),
        v.apply(&[Op::Write("a", 0, (0..256).collect())]),
        v.apply(&[Op::Write("b", 0, (0..254).collect())]),
    ];
    let (at, image) = session(&image, &ctx, |w, sim| {
        for t in &txns[..2] {
            commit(w, sim, t).unwrap();
        }
        let at = w.tail().next + w.ring_used();
        commit(w, sim, &txns[2]).unwrap();
        at
    });
    let (c, _) = diagnose(&image, &ctx, Retention::Release).unwrap();
    assert_eq!((c.reads.data, c.transactions), (510, 3));
    let live = Live {
        image: image.clone(),
        ctx,
        states: vec![],
        txns: vec![],
        at: vec![],
    };
    let bad = redo(&peek(&image, at), &live, |h, _| h.data_count = 255);
    let image = store(&image, &[(at, bad)]);
    match refusal(&image, &ctx) {
        Refusal::DataBudget { sequence: 4, error } => assert_eq!(
            error.problem,
            Problem::Range {
                min: 0,
                max: 510,
                actual: 511
            }
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(data_reads(&image, &ctx), 256);
}

/// A sealed successor with more images than free ring positions, after 252
/// small transactions. It refuses and is never a discard.
#[test]
fn a_descriptor_cannot_overlap_the_live_ring() {
    let (image, ctx, mut v) = formatted(CommitOrder::TwoFlush, 64);
    let first = v.apply(&[Op::Create("a")]);
    let touches: Vec<_> = (0..250).map(|_| v.apply(&[Op::Touch("a")])).collect();
    let last = v.clone().apply(&[Op::Touch("a")]);
    let large = v.apply(&[Op::Create("b")]);
    assert_eq!(large.images.len(), 3);
    let (at, image) = session(&image, &ctx, |w, sim| {
        for t in [&first].into_iter().chain(&touches) {
            commit(w, sim, t).unwrap();
        }
        let at = w.tail().next + w.ring_used();
        assert_eq!(
            commit(w, sim, &large),
            Err(WriteError::CheckpointRequired(Trigger::RingSpace))
        );
        commit(w, sim, &last).unwrap();
        at
    });
    // Two ring blocks follow the descriptor, for three images.
    assert_eq!(at + 3, ctx.group.ring_start() + 508);
    let descriptor = redo_in(&peek(&image, at), &ctx, |_, entries| {
        *entries = large
            .images
            .iter()
            .map(|(home, bytes)| Entry {
                home: *home,
                checksum: canonical(bytes),
                kind: Kind::Metadata,
            })
            .collect();
    });
    let image = store(
        &image,
        &[
            (at, descriptor),
            (at + 1, *large.images[0].1),
            (at + 2, *large.images[1].1),
        ],
    );
    let overlap = Refusal::RingOverlap {
        position: at,
        sequence: 253,
        required: 4,
        remaining: 3,
    };
    assert_eq!(refusal(&image, &ctx), overlap);
}

/// Tail selection before any ring read.
#[test]
fn tail_states() {
    let live = live(CommitOrder::TwoFlush);
    let ctx = &live.ctx;
    let tail = selected(&live.image, ctx);
    let (a, b) = (
        ctx.group.tail_address(TailSlot::A),
        ctx.group.tail_address(TailSlot::B),
    );
    assert_eq!((tail.k, tail.slot(), tail.c), (4, TailSlot::A, 2));
    let encode = |tail: Tail| {
        let mut block = [0; 4096];
        tail.encode(ctx, &mut block).unwrap();
        block
    };
    // A flag or floor that encode refuses, sealed by hand.
    let forge = |tail: Tail, flags: u32, floor: u64| {
        let mut block = encode(tail);
        block[84..88].copy_from_slice(&flags.to_le_bytes());
        block[96..104].copy_from_slice(&floor.to_le_bytes());
        reseal(&mut block);
        block
    };
    // Each block stands for both of its copies.
    let put = |blocks: &[(u64, Block)]| {
        let slot = |at| if at == a { TailSlot::A } else { TailSlot::B };
        let all: Vec<_> = blocks
            .iter()
            .flat_map(|(at, block)| both(ctx, slot(*at), *block))
            .collect();
        store(&live.image, &all)
    };
    let zero = [0; 4096];
    assert_eq!(
        refusal(&put(&[(a, zero), (b, zero)]), ctx),
        Refusal::Unformatted
    );
    let bad = put(&[(a, content(1).as_ref().to_owned()), (b, zero)]);
    assert!(matches!(refusal(&bad, ctx), Refusal::NoValidTail(_)));

    // The clean contradiction wins in either slot, over a valid, a blank and
    // an invalid other slot.
    let older = Tail {
        k: 3,
        c: 1,
        next: ctx.group.ring_start(),
        chain: 0,
        floor: 0,
        ..tail
    };
    for other in [None, Some(zero), Some([7; 4096])] {
        for (slot, block) in [
            (a, forge(tail, CLEAN, 4)),
            (b, forge(older, CLEAN, 0)),
            (b, forge(older, CLEAN, 2)),
        ] {
            let mut blocks = vec![(slot, block)];
            blocks.extend(other.map(|o| (a + b - slot, o)));
            match refusal(&put(&blocks), ctx) {
                Refusal::CleanContradiction(e) => {
                    assert_eq!((e.field, e.address), (Field::TailFlags, Some(slot)));
                }
                other => panic!("{other:?}"),
            }
        }
    }

    // Pairs that no protocol step leaves.
    let floor = Tail { floor: 2, ..older };
    for stale in [
        older,
        Tail { floor: 3, ..older },
        Tail {
            epoch: tail.epoch + 1,
            ..floor
        },
        Tail { k: 5, ..floor },
    ] {
        let image = put(&[(b, encode(stale))]);
        assert!(matches!(
            refusal(&image, ctx),
            Refusal::ContradictoryTails(_)
        ));
    }

    // One valid slot recovers and stays distinguishable from a pair.
    let sole = put(&[(b, [9; 4096])]);
    let r = accepted(&sole, &live, 3);
    assert!(matches!(
        r.classification.tails.selection,
        TailSelection::Sole { .. }
    ));
    for slot in TailSlot::B.copies() {
        assert!(matches!(
            r.classification.tails.slot(slot),
            SlotState::Invalid(_)
        ));
    }
    // So does a copy of `k - 2`, which no rule compares.
    let old = put(&[(b, encode(Tail { k: 1, ..older }))]);
    let r = accepted(&old, &live, 3);
    assert!(matches!(
        r.classification.tails.selection,
        TailSelection::Sole { .. }
    ));
    let r = accepted(&sole_tail(&live.image, ctx, &tail), &live, 3);
    for slot in TailSlot::B.copies() {
        assert_eq!(r.classification.tails.slot(slot), &SlotState::Blank);
    }

    // Copies that differ refuse, for the newest publication and the one
    // before it.
    for (tail, k) in [
        (Tail { epoch: 9, ..tail }, 4),
        (Tail { floor: 1, ..floor }, 3),
    ] {
        let mut block = [0; 4096];
        let mirror = tail.slot().copies()[1];
        let tail = Tail {
            floor: if k == 3 { 7 } else { 0 },
            ..tail
        };
        tail.encode_at(mirror, ctx, &mut block).unwrap();
        let image = store(&live.image, &[(ctx.group.tail_address(mirror), block)]);
        assert!(matches!(
            refusal(&image, ctx),
            Refusal::TailCopies { k: found, .. } if found == k
        ));
    }
}

/// The inline and the extent path of a data-check transaction, with inode
/// and allocation generations that differ, in both retention modes.
#[test]
fn bindings_of_inline_and_leaf_items() {
    let (image, ctx, mut v) = formatted(CommitOrder::DataCheck, 64);
    let setup = [
        v.apply(&[Op::Create("a")]),
        v.apply(&[Op::Create("b"), Op::Reserve("b", 0, 4)]),
        v.apply(&[Op::Write("a", 0, vec![1])]),
    ];
    // One transaction: a's inline item is fresh, b's conversion keeps the
    // allocation generation of its reservation, and three separate items
    // give c a mapping leaf.
    let both = v.apply(&[
        Op::Write("a", 0, vec![2]),
        Op::Write("b", 1, vec![3, 4]),
        Op::Create("c"),
        Op::Write("c", 0, vec![5]),
        Op::Write("c", 2, vec![6]),
        Op::Write("c", 4, vec![7]),
    ]);
    let ((), image) = session(&image, &ctx, |w, sim| {
        for t in &setup {
            commit(w, sim, t).unwrap();
        }
        w.checkpoint(sim, Clean::Never).unwrap();
        commit(w, sim, &both).unwrap();
    });
    let (c, _) = diagnose(&image, &ctx, Retention::Release).unwrap();
    assert_eq!((c.transactions, c.reads.data), (1, both.data.len() as u64));
    let magic = |m: &[u8]| both.images.iter().any(|(_, b)| b.starts_with(m));
    assert!(magic(b"AFS2EXTT") && magic(b"AFS2INOD"));

    // Damage each block in turn. Both modes name the same block, inode and
    // logical address, although the released one never sees an image twice.
    for (name, logical) in [("a", 0), ("b", 1), ("b", 2), ("c", 0), ("c", 2), ("c", 4)] {
        let physical = v.physical(name, logical);
        let bad = poke(&image, physical, |b| b[4095] ^= 1);
        let want = Damage {
            inode: v.inode(name),
            logical,
            physical,
        };
        let mut seen = Vec::new();
        for retention in [Retention::Retain, Retention::Release] {
            let (mut c, _) = diagnose(&bad, &ctx, retention).unwrap();
            assert_eq!(c.discarded.unwrap().cause, DiscardCause::Data(want));
            c.usage = Default::default();
            seen.push(c);
        }
        assert_eq!(seen[0], seen[1]);
    }
    // Swapping two blocks' bytes keeps every content valid somewhere, and
    // the binding still tells them apart.
    let (x, y) = (v.physical("c", 0), v.physical("c", 2));
    let swapped = store(&image, &[(x, peek(&image, y)), (y, peek(&image, x))]);
    let (c, _) = diagnose(&swapped, &ctx, Retention::Retain).unwrap();
    assert!(c.discarded.is_some());
}

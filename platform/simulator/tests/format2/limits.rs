// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What one fault does to an acknowledged history, on the real engine (Q6
//! and Q7). Each history has honest flushes, and then one ring block or one
//! tail block becomes garbage or returns to its earlier content.
//!
//! Within that scope recovery refuses or gives the exact state. The one loss
//! it may have is the newest transaction, before a later commit or checkpoint
//! proves it: those bytes equal an interrupted commit. The tests at the end
//! show what lies outside the scope.

use crate::{
    fixture::{Op, Txn, Volume, content},
    replay::redo_in,
    rig::{
        Event, Memory, Recorder, both, commit, formatted, peek, reader, refusal, reopen, selected,
        session, store, tails,
    },
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        journal::{
            descriptor::Refusal as Bad,
            recover::{RecoverError, Recovery, recover},
            scan::{DiscardCause, Refusal, ScanError, StopReason},
            tail::Tail,
            writer::{Clean, CommitOrder},
        },
        layout::TailSlot,
    },
};
use astrafs_simulator::{Image, Simulator};

const ORDERS: [CommitOrder; 2] = [CommitOrder::TwoFlush, CommitOrder::DataCheck];

pub struct Base {
    pub image: Image,
    pub ctx: Context,
    pub v2: Volume,
    /// Transactions 3 and 4 with their states.
    pub next: [(Txn, Volume); 2],
}

pub fn base(order: CommitOrder) -> Base {
    let (image, ctx, mut v) = formatted(order, 64);
    let setup = v.apply(&[Op::Create("a"), Op::Create("b"), Op::Write("a", 0, vec![1])]);
    let (_, image) = session(&image, &ctx, |w, sim| {
        commit(w, sim, &setup).unwrap();
        w.checkpoint(sim, Clean::Never).unwrap();
    });
    v.quarantine.clear();
    let v2 = v.clone();
    let next = [("a", 5), ("b", 6)].map(|(name, tag)| {
        let txn = v.apply(&[Op::Write(name, 0, vec![tag])]);
        (txn, v.clone())
    });
    Base {
        image,
        ctx,
        v2,
        next,
    }
}

/// Acknowledge the first `n` transactions. Returns the image and where each
/// descriptor lies.
pub fn acknowledge(b: &Base, n: usize) -> (Image, Vec<u64>) {
    let (at, image) = session(&b.image, &b.ctx, |w, sim| {
        let mut at = Vec::new();
        for (txn, _) in &b.next[..n] {
            at.push(w.tail().next + w.ring_used());
            commit(w, sim, txn).unwrap();
        }
        at
    });
    (image, at)
}

fn report(case: &str, order: CommitOrder, observed: &str) {
    println!("Q67,{case},{order:?},{observed}");
}

/// The two forms of a fault on one block: garbage, and a lost write that
/// leaves what `before` holds.
fn faulty(image: &Image, before: &Image, block: u64) -> [Image; 2] {
    [[0xee; 4096], peek(before, block)].map(|bytes| store(image, &[(block, bytes)]))
}

fn evidence(image: &Image, ctx: &Context) -> (u64, u64) {
    match refusal(image, ctx) {
        Refusal::GapEvidence {
            position, sequence, ..
        } => (position, sequence),
        other => panic!("{other:?}"),
    }
}

/// The accepted window: the newest transaction is lost, and nothing else.
#[test]
fn the_newest_transaction_has_a_window() {
    for order in ORDERS {
        let b = base(order);
        for n in [1, 2] {
            let (full, at) = acknowledge(&b, n);
            let before = [&b.v2, &b.next[0].1][n - 1];
            let last = at[n - 1];
            let end = last + b.next[n - 1].0.images.len() as u64;
            for block in last..=end {
                for lost in faulty(&full, &b.image, block) {
                    let (r, end, _) = reopen(&lost, &b.ctx).unwrap();
                    let c = r.classification;
                    assert_eq!(c.transactions, n - 1);
                    // The scan can only tell which part is missing.
                    match c.discarded {
                        None => assert!(matches!(c.stop.reason, StopReason::End(_))),
                        Some(d) => assert!(matches!(d.cause, DiscardCause::Image { .. })),
                    }
                    assert_eq!(c.discarded.is_none(), block == last);
                    before.check(&mut reader(&end), &[]).unwrap();
                }
            }
        }
        report("newest descriptor or image", order, "lost: the window");
    }
}

/// A checkpoint closes the window as soon as its floor record is durable.
#[test]
fn a_floor_record_closes_the_window() {
    for order in ORDERS {
        let b = base(order);
        let (floor, image) = session(&b.image, &b.ctx, |w, sim| {
            commit(w, sim, &b.next[0].0).unwrap();
            Tail {
                k: w.tail().k + 1,
                floor: 3,
                ..*w.tail()
            }
        });
        let mut block = [0; 4096];
        floor.encode(&b.ctx, &mut block).unwrap();
        let image = store(&image, &both(&b.ctx, floor.slot(), block));
        for position in floor.next..=floor.next + b.next[0].0.images.len() as u64 {
            for bad in faulty(&image, &b.image, position) {
                let refused = refusal(&bad, &b.ctx);
                match position == floor.next {
                    true => assert!(matches!(refused, Refusal::CoveredGap { floor: 3, .. })),
                    false => assert!(matches!(refused, Refusal::CoveredImage { floor: 3, .. })),
                }
            }
        }
        report("newest under a floor", order, "refused");
    }
}

/// Any block of a transaction that another one follows.
#[test]
fn a_lost_middle_block_refuses() {
    for order in ORDERS {
        let b = base(order);
        let (full, at) = acknowledge(&b, 2);
        for bad in faulty(&full, &b.image, at[0]) {
            // Transaction 4 is intact behind the end, and proves the loss.
            assert_eq!(evidence(&bad, &b.ctx), (at[1], 4));
        }
        for block in at[0] + 1..at[1] {
            for bad in faulty(&full, &b.image, block) {
                assert!(matches!(
                    refusal(&bad, &b.ctx),
                    Refusal::FollowedImage { sequence: 3, .. }
                ));
            }
        }
        report("middle descriptor", order, "refused: gap evidence");
    }
}

/// Every position behind the end is inspected, also across the ring's end.
#[test]
fn evidence_is_found_at_every_ring_position() {
    let b = base(CommitOrder::TwoFlush);
    let (full, at) = acknowledge(&b, 1);
    let g = &b.ctx.group;
    let images = b.next[0].0.images.len() as u64;
    let good = peek(&full, at[0]);
    let next = selected(&full, &b.ctx);
    for index in 0..g.ring_len() {
        let position = g.ring_start() + index;
        if (at[0]..=at[0] + images).contains(&position) {
            continue;
        }
        let place = |sequence, epoch| {
            let block = redo_in(&good, &b.ctx, |h, _| {
                (h.position, h.sequence, h.epoch) = (position, sequence, epoch);
            });
            store(&full, &[(position, block)])
        };
        // The position after the prefix has its own, earlier refusals.
        if position == at[0] + images + 1 {
            assert!(matches!(
                refusal(&place(5, next.epoch), &b.ctx),
                Refusal::Descriptor {
                    refusal: Bad::LargerSequence {
                        expected: 4,
                        actual: 5,
                        ..
                    },
                    ..
                }
            ));
            continue;
        }
        assert_eq!(evidence(&place(4, next.epoch), &b.ctx), (position, 4));
        if index % 50 == 0 {
            assert_eq!(evidence(&place(2, next.epoch + 1), &b.ctx), (position, 2));
            for old in [place(3, next.epoch), place(9, next.epoch - 1)] {
                let (r, end, _) = reopen(&old, &b.ctx).unwrap();
                assert_eq!(r.classification.reads.ring, g.ring_len());
                b.next[0].1.check(&mut reader(&end), &[]).unwrap();
            }
        }
    }
    // Inside a transaction that would be discarded, as the failed image and
    // behind it.
    for image in 1..=images {
        let position = at[0] + image;
        let block = redo_in(&good, &b.ctx, |h, _| {
            (h.position, h.sequence) = (position, 4)
        });
        let mut bad = store(&full, &[(position, block)]);
        assert_eq!(evidence(&bad, &b.ctx), (position, 4));
        if image > 1 {
            bad = store(&bad, &[(at[0] + 1, [0; 4096])]);
            assert_eq!(evidence(&bad, &b.ctx), (position, 4));
        }
    }
}

/// One tail block, in each role, before and after the ring was reused.
#[test]
fn any_one_tail_block_can_be_lost() {
    for order in ORDERS {
        let b = base(order);
        for n in 0..=2 {
            let (full, _) = acknowledge(&b, n);
            let want = [&b.v2, &b.next[0].1, &b.next[1].1][n];
            let good = selected(&full, &b.ctx);
            for slot in TailSlot::ALL {
                let address = b.ctx.group.tail_address(slot);
                for bad in faulty(&full, &b.image, address) {
                    let (r, end, _) = reopen(&bad, &b.ctx).unwrap();
                    assert_eq!(r.classification.tail, good);
                    assert_eq!(r.classification.transactions, n);
                    let lost = slot.primary() == good.slot()
                        && peek(&bad, address) != peek(&full, address);
                    assert_eq!(r.tail_repairs, u64::from(lost));
                    // The repair costs one write and one flush.
                    let (healthy, ..) = reopen(&full, &b.ctx).unwrap();
                    let (x, y) = (r.traffic, healthy.traffic);
                    assert_eq!(x.writes - y.writes, u64::from(lost));
                    assert_eq!(x.flushes - y.flushes, u64::from(lost));
                    want.check(&mut reader(&end), &[]).unwrap();
                }
            }
        }
        report("one tail block", order, "recovered, and the copy restored");
    }
}

/// The shortest counterexample of the search without the tail repair, on the
/// engine: two discards, two interrupted final tails and one lost tail block.
/// Transaction A was discarded first and must not return.
#[test]
fn a_discarded_transaction_stays_away_after_five_crashes() {
    let b = base(CommitOrder::DataCheck);
    let ((), opened) = session(&b.image, &b.ctx, |_, _| {});
    let intended = &b.next[0].0;
    let ((), whole) = session(&b.image, &b.ctx, |w, sim| {
        commit(w, sim, intended).unwrap();
    });
    let p = intended.data[0].0;
    // A lacks its data and is discarded. Later its block holds those bytes.
    let torn = store(&whole, &[(p, peek(&opened, p))]);
    let (r, retired, _) = reopen(&torn, &b.ctx).unwrap();
    assert_eq!(r.classification.discarded.unwrap().sequence, 3);
    let reused = store(&retired, &[(p, *content(5))]);
    let tail = selected(&reused, &b.ctx);

    let mut runs = 0;
    // Two interrupted recoveries, each at every barrier with every outcome.
    let mut states = vec![reused.clone()];
    for _ in 0..2 {
        let mut next = Vec::new();
        for image in &states {
            for cut in recovery_cuts(image, &b.ctx) {
                if !next.contains(&cut) {
                    next.push(cut);
                }
            }
        }
        states = next;
    }
    for image in &states {
        for slot in TailSlot::ALL {
            // What the block held before the last write is among these.
            let address = b.ctx.group.tail_address(slot);
            for old in [&torn, &whole, &retired, &reused] {
                for bad in faulty(image, old, address) {
                    runs += 1;
                    match reopen_or_refuse(&bad, &b.ctx) {
                        Some((r, end)) => {
                            assert_eq!(r.classification.transactions, 0);
                            assert!(r.classification.tail.epoch >= tail.epoch);
                            b.v2.check(&mut reader(&end), &[]).unwrap();
                        }
                        None => panic!("one lost tail block refused"),
                    }
                }
            }
        }
    }
    println!(
        "Q67,repeated recovery,{} states,{runs} faults",
        states.len()
    );
}

/// The durable states that a power cut leaves in each barrier of a recovery:
/// every write absent, whole or torn.
fn recovery_cuts(image: &Image, ctx: &Context) -> Vec<Image> {
    let mut device = Recorder::new(Simulator::reopen(image.clone()));
    recover(&mut device, ctx, &mut Memory::new(ctx).storage()).unwrap();
    let mut base = image.clone();
    let mut pending: Vec<(u64, Block)> = Vec::new();
    let mut out = Vec::new();
    for event in &device.log {
        match event {
            Event::Read => {}
            Event::Write(block, bytes) => pending.push((*block, **bytes)),
            Event::Flush => {
                for choice in 0..3_u32.pow(pending.len() as u32) {
                    let mut rest = choice;
                    let mut some = Vec::new();
                    for (block, bytes) in &pending {
                        match rest % 3 {
                            0 => {}
                            1 => some.push((*block, *bytes)),
                            _ => {
                                let mut torn = peek(&base, *block);
                                torn[..512].copy_from_slice(&bytes[..512]);
                                some.push((*block, torn));
                            }
                        }
                        rest /= 3;
                    }
                    out.push(store(&base, &some));
                }
                base = store(&base, &pending);
                pending.clear();
            }
        }
    }
    out
}

fn reopen_or_refuse(image: &Image, ctx: &Context) -> Option<(Recovery, Image)> {
    match reopen(image, ctx) {
        Ok((r, end, _)) => Some((r, end)),
        Err(RecoverError::Scan(ScanError::Refused(_))) => None,
        Err(e) => panic!("{e:?}"),
    }
}

/// Power fails at each barrier of the recovery that repairs a tail copy. The
/// repair never changes what the next recovery finds, and once its flush
/// returned, another lost block changes nothing either.
#[test]
fn crashes_during_the_tail_repair() {
    for order in ORDERS {
        let b = base(order);
        let (full, _) = acknowledge(&b, 1);
        let good = selected(&full, &b.ctx);
        let copies = good.slot().copies().map(|s| b.ctx.group.tail_address(s));
        let mut cuts = 0;
        for lost in copies {
            for bad in faulty(&full, &b.image, lost) {
                for cut in recovery_cuts(&bad, &b.ctx) {
                    cuts += 1;
                    let (_, end, _) = reopen(&cut, &b.ctx).unwrap();
                    b.next[0].1.check(&mut reader(&end), &[]).unwrap();
                    // Both copies of the newest tail are whole again.
                    assert_eq!(tails(&end, &b.ctx).lost_copies().count(), 0);
                }
            }
        }
        report(
            "cut in the tail repair",
            order,
            &format!("{cuts} cuts, exact"),
        );
    }
}

/// Outside the scope: both copies of the newest tail at once. After the ring
/// was reused, the later epoch still refuses. Before that nothing shows it,
/// and the homes happen to be the same.
#[test]
fn both_copies_lost_is_outside_the_scope() {
    for order in ORDERS {
        let b = base(order);
        for (n, refused) in [(0, false), (1, true)] {
            let (full, at) = acknowledge(&b, n);
            let tail = selected(&full, &b.ctx);
            let old = tail.slot().copies().map(|s| b.ctx.group.tail_address(s));
            let bad = store(&full, &old.map(|a| (a, peek(&b.image, a))));
            if refused {
                assert!(matches!(
                    refusal(&bad, &b.ctx),
                    Refusal::Descriptor { position, refusal: Bad::FutureEpoch { .. }, .. }
                        if position == at[0]
                ));
            } else {
                let (r, end, _) = reopen(&bad, &b.ctx).unwrap();
                assert_eq!(r.classification.tail.k, tail.k - 1);
                b.v2.check(&mut reader(&end), &[]).unwrap();
            }
        }
        report("both tail copies", order, "no guarantee");
    }
}

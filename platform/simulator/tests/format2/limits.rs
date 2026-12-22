// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Known limitations, run and recorded. Each test states the fault, the
//! guarantee that was asked for and what recovery does instead. They assert
//! the observed outcome only so that a change of behavior is noticed. None
//! of them is evidence of durability, and Q6 and Q7 stay open.
//!
//! Three of the four Q6 cases lose acknowledged transactions. The fourth
//! refuses, which the Q6 policy allows where safe recovery is impossible: it
//! keeps the evidence and loses availability.
//!
//! Each history has one fault, a write that the device acknowledged and lost
//! or reverted, after honest flushes.

use crate::{
    fixture::{Op, Txn, Volume, content},
    rig::{commit, formatted, peek, reader, refusal, reopen, selected, session, store},
};
use astrafs_core::format2::{
    Context,
    journal::{
        descriptor::{End, Refusal as Bad},
        scan::{DiscardCause, Refusal, StopReason},
        tail::TailSelection,
        writer::{Clean, CommitOrder},
    },
    layout::TailSlot,
};
use astrafs_simulator::Image;

const ORDERS: [CommitOrder; 2] = [CommitOrder::TwoFlush, CommitOrder::DataCheck];

struct Base {
    image: Image,
    ctx: Context,
    v2: Volume,
    /// Transactions 3 and 4 with their states.
    next: [(Txn, Volume); 2],
}

fn base(order: CommitOrder) -> Base {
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
fn acknowledge(b: &Base, n: usize) -> (Image, Vec<u64>) {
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

fn report(case: &str, order: CommitOrder, wanted: &str, observed: &str) {
    println!("LIMIT,{case},{order:?},wanted: {wanted},observed: {observed}");
}

#[test]
fn q6_missing_newest_descriptor() {
    for order in ORDERS {
        let b = base(order);
        let (full, at) = acknowledge(&b, 1);
        // The write to the newest descriptor's position was lost.
        let lost = store(&full, &[(at[0], peek(&b.image, at[0]))]);
        let (r, end, _) = reopen(&lost, &b.ctx).unwrap();
        assert_eq!(r.classification.transactions, 0);
        assert_eq!(r.classification.discarded, None);
        assert_eq!(r.classification.stop.reason, StopReason::End(End::Empty));
        b.v2.check(&mut reader(&end), &[]).unwrap();
        report(
            "Q6 newest descriptor",
            order,
            "transaction 3 or a refusal",
            "silently lost",
        );
    }
}

#[test]
fn q6_missing_newest_image() {
    for order in ORDERS {
        let b = base(order);
        let (full, at) = acknowledge(&b, 1);
        let lost = store(&full, &[(at[0] + 2, peek(&b.image, at[0] + 2))]);
        let (r, end, _) = reopen(&lost, &b.ctx).unwrap();
        let discard = r.classification.discarded.unwrap();
        assert!(matches!(
            discard.cause,
            DiscardCause::Image { entry: 1, .. }
        ));
        b.v2.check(&mut reader(&end), &[]).unwrap();
        report(
            "Q6 newest image",
            order,
            "transaction 3 or a refusal",
            "lost, with a discard report that a torn commit also gives",
        );
    }
}

#[test]
fn q6_missing_middle_descriptor_with_later_history() {
    for order in ORDERS {
        let b = base(order);
        let (full, at) = acknowledge(&b, 2);
        let lost = store(&full, &[(at[0], peek(&b.image, at[0]))]);
        let (r, end, _) = reopen(&lost, &b.ctx).unwrap();
        // Transaction 4 is intact in the ring. The scan ends before it.
        assert_eq!(peek(&end, at[1]), peek(&full, at[1]));
        assert_eq!(r.classification.newest, 2);
        b.v2.check(&mut reader(&end), &[]).unwrap();
        report(
            "Q6 middle descriptor",
            order,
            "transactions 3 and 4 or a refusal",
            "both lost, only the end at sequence 3 is reported",
        );
    }
}

#[test]
fn q6_latest_tail_lost_after_reuse() {
    for order in ORDERS {
        let b = base(order);
        let before = selected(&b.image, &b.ctx);
        // This session's recovery publishes the tail that is lost later.
        let (full, at) = acknowledge(&b, 1);
        let tail = selected(&full, &b.ctx);
        assert_eq!((tail.k, tail.epoch), (before.k + 1, before.epoch + 1));
        let slot = b.ctx.group.tail_address(tail.slot());
        // The slot reverts to its earlier content.
        let lost = store(&full, &[(slot, peek(&b.image, slot))]);
        match refusal(&lost, &b.ctx) {
            Refusal::Descriptor {
                position,
                refusal: Bad::FutureEpoch { .. },
                ..
            } => assert_eq!(position, at[0]),
            other => panic!("{other:?}"),
        }
        report(
            "Q6 latest tail after reuse",
            order,
            "transaction 3 or a refusal",
            "refusal: future epoch, evidence kept, group unavailable",
        );
    }
}

/// The tail-fallback design test: a discarded transaction returns when the
/// tail that retired it is lost.
#[test]
fn q7_tail_fallback_resurrects_discarded_history() {
    let order = CommitOrder::DataCheck;
    let b = base(order);
    let ((), opened) = session(&b.image, &b.ctx, |_, _| {});
    let intended = &b.next[0].0;
    // A commits everything but its data block, and is discarded.
    let ((), whole) = session(&b.image, &b.ctx, |w, sim| {
        commit(w, sim, intended).unwrap();
    });
    let p = intended.data[0].0;
    let torn = store(&whole, &[(p, peek(&opened, p))]);
    let (r, retired, _) = reopen(&torn, &b.ctx).unwrap();
    assert_eq!(r.classification.discarded.unwrap().sequence, 3);

    // B takes P and writes the same bytes. Power fails before its commit.
    let reused = store(&retired, &[(p, *content(5))]);
    let (r, end, _) = reopen(&reused, &b.ctx).unwrap();
    assert_eq!(r.classification.transactions, 0);
    b.v2.check(&mut reader(&end), &[]).unwrap();

    // The same bytes, with the retiring tail reverted by one lost write.
    let slot = b.ctx.group.tail_address(selected(&retired, &b.ctx).slot());
    let lost = store(&reused, &[(slot, peek(&torn, slot))]);
    let (r, end, _) = reopen(&lost, &b.ctx).unwrap();
    assert_eq!(r.classification.transactions, 1);
    b.next[0].1.check(&mut reader(&end), &[]).unwrap();
    // The device cannot tell this from an acknowledged transaction 3.
    let same = |x: &Image, y: &Image| (0..b.ctx.group.end()).all(|n| peek(x, n) == peek(y, n));
    assert!(same(&lost, &whole));
    report(
        "Q7 tail fallback",
        order,
        "transaction 3 stays discarded",
        "installed: resurrection",
    );
}

/// The newest tail fails its check: the older one is used, and a sole tail
/// is reported as such. It proves nothing about freshness.
#[test]
fn q7_an_older_tail_is_selected() {
    for order in ORDERS {
        let b = base(order);
        // Nothing new in the ring yet.
        let ((), opened) = session(&b.image, &b.ctx, |_, _| {});
        let newest = selected(&opened, &b.ctx);
        let slot = b.ctx.group.tail_address(newest.slot());
        let bad = store(&opened, &[(slot, [0xee; 4096])]);
        let (r, end, _) = reopen(&bad, &b.ctx).unwrap();
        let c = r.classification;
        assert!(matches!(c.tails, TailSelection::Sole { .. }));
        assert_eq!((c.tail.k, c.tail.epoch), (newest.k - 1, newest.epoch - 1));
        // The homes happen to be the same here. The epoch is used twice.
        assert_eq!(r.admission.tail().epoch, newest.epoch);
        b.v2.check(&mut reader(&end), &[]).unwrap();
        report(
            "Q7 older tail",
            order,
            "the newest tail or a refusal",
            "the older tail, reported as a sole slot, and one epoch issued twice",
        );
    }
}

/// The older slot reverts to what it held two publications before.
#[test]
fn q7_a_reverted_stale_slot_refuses() {
    for order in ORDERS {
        let b = base(order);
        let tail = selected(&b.image, &b.ctx);
        let stale = match tail.slot() {
            TailSlot::A => TailSlot::B,
            TailSlot::B => TailSlot::A,
        };
        let slot = b.ctx.group.tail_address(stale);
        let (first, ..) = formatted(order, 64);
        let bad = store(&b.image, &[(slot, peek(&first, slot))]);
        assert!(matches!(
            refusal(&bad, &b.ctx),
            Refusal::ContradictoryTails(_)
        ));
        report(
            "Q7 reverted stale slot",
            order,
            "the newest tail, which is intact",
            "refusal: contradictory tails",
        );
    }
}

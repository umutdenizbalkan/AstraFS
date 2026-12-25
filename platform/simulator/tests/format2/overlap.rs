// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The end of the free ring: a successor that fits exactly, and a sealed one
//! that names more positions than remain. The writer never issues the second
//! kind, so it is made by hand. `refusal` checks recovery and both
//! diagnostics twice, with zero writes and zero flushes.

use crate::{
    fixture::{Bytes, Txn},
    replay::redo_in,
    resources::{copies, full, full_then, metadata},
    rig::{
        Memory, both, commit, diagnose, formatted, mutations, peek, poke, refusal, reopen,
        ring_reads, selected, sole_tail, store,
    },
};
use astrafs_core::format2::{
    Context,
    envelope::canonical,
    inode::{InodeLeaf, InodeRecord},
    journal::{
        descriptor::{Descriptor, End, Entry, Header, Kind, Refusal as Bad},
        recover::{RecoverError, recover},
        scan::{DiscardCause, Refusal, Retention, StopReason},
        tail::Tail,
        writer::{CommitOrder, Trigger, WriteError},
    },
};
use astrafs_simulator::{Image, Simulator};

/// Transactions 3 and 4 with 250 images each. Six positions stay free.
struct Ring {
    image: Image,
    ctx: Context,
    txns: [Txn; 2],
    tail: Tail,
}

fn ring() -> Ring {
    let (image, ctx, txns) = full(false);
    let tail = selected(&image, &ctx);
    Ring {
        image,
        ctx,
        txns,
        tail,
    }
}

impl Ring {
    /// The `n`th position after the tail.
    fn at(&self, n: u64) -> u64 {
        let g = &self.ctx.group;
        g.ring_start() + (self.tail.next - g.ring_start() + n) % g.ring_len()
    }

    /// `count` more leaves at new homes, for transaction 5.
    fn next(&self, count: u64) -> Txn {
        let home = self.txns[0].images[0].0 - 80;
        metadata(copies(&self.txns[0].images[0].1, home..home + count, 5))
    }

    /// A descriptor for `txn` after transaction 4, then `change`.
    fn descriptor(&self, txn: &Txn, change: impl FnOnce(&mut Header)) -> astrafs_core::Block {
        let last = peek(&self.image, self.at(251));
        let chain = u32::from_le_bytes(last[4092..].try_into().unwrap());
        redo_in(&last, &self.ctx, |header, entries| {
            header.position = self.at(502);
            header.sequence = 5;
            header.chain = chain;
            *entries = entries_of(&txn.images);
            change(header);
        })
    }

    /// The hand-made transaction 5 of six images, five of them present.
    fn overlapping(&self, change: impl FnOnce(&mut Header)) -> Image {
        let txn = self.next(6);
        let mut blocks = vec![(self.at(502), self.descriptor(&txn, change))];
        for (n, (_, bytes)) in (503..508).zip(&txn.images) {
            blocks.push((self.at(n), **bytes));
        }
        store(&self.image, &blocks)
    }

    fn with_floor(&self, image: &Image, floor: u64) -> Image {
        let tail = Tail {
            k: self.tail.k + 1,
            floor,
            ..self.tail
        };
        let mut block = [0; 4096];
        tail.encode(&self.ctx, &mut block).unwrap();
        store(image, &both(&self.ctx, tail.slot(), block))
    }
}

fn entries_of(images: &[(u64, Bytes)]) -> Vec<Entry> {
    images
        .iter()
        .map(|(home, bytes)| Entry {
            home: *home,
            checksum: canonical(bytes),
            kind: Kind::Metadata,
        })
        .collect()
}

/// Seven positions for six free ones. The image budget is 505 pages and the
/// transaction would need 506, so a check after the charge would give a
/// resource error for recovery and a discard for diagnostics.
#[test]
fn an_overlap_refuses_before_any_charge() {
    let r = ring();
    let bad = r.overlapping(|_| {});
    let want = Refusal::RingOverlap {
        position: r.at(502),
        sequence: 5,
        required: 7,
        remaining: 6,
    };
    // Without a floor, with one over transaction 4, and with one over 5.
    for image in [bad.clone(), r.with_floor(&bad, 4), r.with_floor(&bad, 5)] {
        assert_eq!(refusal(&image, &r.ctx), want);
        // No image of transaction 5 is read, and no room for one is needed.
        let mut memory = Memory::new(&r.ctx);
        memory.heap.cap = Some(500);
        memory.limits.images = 500;
        let mut sim = Simulator::reopen(image.clone());
        let error = recover(&mut sim, &r.ctx, &mut memory.storage()).unwrap_err();
        assert_eq!(error.refusal(), Some(&want));
        assert_eq!(ring_reads(sim.trace(), &r.ctx), 503);
        assert_eq!((memory.heap.pages.len(), mutations(sim.trace())), (500, 0));
    }
    println!("OVERLAP,required=7,remaining=6,ring reads=503,mutations=0");
    // It outranks a failed image of its predecessor, like every refusal of
    // the block after a transaction. The predecessor is not accepted, but its
    // whole span counts: 6 positions are left, and not 508 - 251 = 257.
    let both = poke(&bad, r.at(400), |b| b[700] ^= 1);
    assert_eq!(refusal(&both, &r.ctx), want);
    // A covered failure is found first and also refuses.
    let covered = r.with_floor(&both, 4);
    assert!(matches!(
        refusal(&covered, &r.ctx),
        Refusal::CoveredImage { sequence: 4, .. }
    ));
}

/// The span counts only for a successor. The rules that come before it keep
/// their outcomes for the same six entries.
#[test]
fn other_descriptors_keep_their_rules() {
    let r = ring();
    let epoch = r.tail.epoch;
    type Change = fn(&mut Header);
    let stops: [(End, Change); 2] = [
        (End::Retired { epoch: epoch - 1 }, |h| h.epoch -= 1),
        (End::EarlierLap { sequence: 2 }, |h| h.sequence = 2),
    ];
    for (end, change) in stops {
        let image = r.overlapping(change);
        let (done, ..) = reopen(&image, &r.ctx).unwrap();
        let c = done.classification;
        assert_eq!((c.images, c.discarded), (500, None));
        assert_eq!(c.stop.reason, StopReason::End(end));
    }
    let refusals = [
        r.overlapping(|h| h.epoch += 1),
        r.overlapping(|h| h.chain ^= 1),
        r.overlapping(|h| h.sequence = 6),
    ]
    .map(|image| match refusal(&image, &r.ctx) {
        Refusal::Descriptor { refusal, .. } => refusal,
        other => panic!("{other:?}"),
    });
    assert!(matches!(refusals[0], Bad::FutureEpoch { .. }));
    assert!(matches!(refusals[1], Bad::ChainConflict { .. }));
    assert!(matches!(refusals[2], Bad::LargerSequence { actual: 6, .. }));
}

/// Exactly fitting: five images fill the ring, across its end.
#[test]
fn an_exact_fit_fills_the_ring() {
    let r = exact_fit();
    for floor in [None, Some(5)] {
        let image = floor.map_or(r.image.clone(), |f| r.with_floor(&r.image, f));
        let mut sim = Simulator::reopen(image.clone());
        let done = recover(&mut sim, &r.ctx, &mut Memory::new(&r.ctx).storage()).unwrap();
        let c = done.classification;
        assert_eq!((c.transactions, c.images, c.reads.ring), (3, 505, 508));
        assert_eq!(ring_reads(sim.trace(), &r.ctx), 508);
        assert_eq!(c.stop.reason, StopReason::RingFull);
        assert_eq!(
            (c.next, done.admission.tail().next),
            (r.tail.next, r.tail.next)
        );
    }
    // A failed image inside the ring stays with the decision table.
    let bad = poke(&r.image, r.at(507), |b| b[700] ^= 1);
    for retention in [Retention::Retain, Retention::Release] {
        let (c, _) = diagnose(&bad, &r.ctx, retention).unwrap();
        assert_eq!((c.images, c.reads.ring), (500, 508));
        assert!(matches!(
            c.discarded.unwrap().cause,
            DiscardCause::Image { entry: 4, .. }
        ));
    }
    assert!(matches!(
        refusal(&r.with_floor(&bad, 5), &r.ctx),
        Refusal::CoveredImage {
            sequence: 5,
            entry: 4,
            ..
        }
    ));
}

/// Transactions 3 to 5 with 250, 250 and five images. The writer refuses a
/// sixth image without any I/O.
fn exact_fit() -> Ring {
    let (image, ctx, txns) = full_then(false, |w, sim, txns| {
        let next = |count| {
            let home = txns[0].images[0].0 - 80;
            metadata(copies(&txns[0].images[0].1, home..home + count, 5))
        };
        let before = sim.trace().len();
        assert_eq!(
            commit(w, sim, &next(6)),
            Err(WriteError::CheckpointRequired(Trigger::RingSpace))
        );
        assert_eq!(sim.trace().len(), before);
        commit(w, sim, &next(5)).unwrap();
        assert_eq!((w.ring_used(), w.usage().images), (508, 505));
    });
    let tail = selected(&image, &ctx);
    Ring {
        image,
        ctx,
        txns,
        tail,
    }
}

/// The 505-image history for the reservation tests.
pub fn largest() -> (Image, Context) {
    let r = exact_fit();
    (r.image, r.ctx)
}

/// A separate synthetic ring whose descriptor checksums were computed by the
/// Python encoder in `tools/format2_vectors.py`, not by this code. It pins
/// the bytes only; no tree points at these leaves.
#[test]
fn an_independent_byte_reference() {
    let (image, mut ctx, _) = formatted(CommitOrder::TwoFlush, 702);
    assert_eq!(ctx.group.size(), 1217);
    ctx.volume_id = std::array::from_fn(|i| i as u8);
    let record = InodeRecord {
        number: 1,
        generation: 1,
        mode: 0o40755,
        links: 2,
        change: 1,
        type_word: 1,
        ..InodeRecord::default()
    };
    let leaf = |home: u64, sequence: u64| {
        use astrafs_core::format2::envelope::{
            Envelope, Expect, Generation, Magic, MagicRule, Owner, Position,
        };
        let envelope = Envelope {
            magic: Magic::Inode,
            address: home,
            volume_id: ctx.volume_id,
            group: 1,
            level: 0,
            count: 1,
            owner: 0,
            generation: sequence,
            owner_generation: 0,
        };
        let expected = Expect {
            magic: MagicRule::Exactly(Magic::Inode, 0),
            address: home,
            owner: Owner::Group,
            generation: Generation::Exactly(sequence),
            position: Position::Unknown,
        };
        let mut out = [0; 4096];
        InodeLeaf::encode(&envelope, &[record], &expected, &ctx, &mut out).unwrap();
        (home, std::sync::Arc::new(out))
    };
    let mut blocks = Vec::new();
    let mut chain = 0;
    let mut home = 518;
    for (position, sequence, count, checksum) in [
        (5, 2, 250, 0x938e_31d2),
        (256, 3, 250, 0x70b8_a325),
        (507, 4, 5, 0x7c69_ef55),
        (507, 4, 6, 0x1620_4328),
    ] {
        let images: Vec<_> = (home..home + count).map(|h| leaf(h, sequence)).collect();
        let header = Header {
            position,
            sequence,
            chain,
            data_check: false,
            data_count: 0,
            epoch: 1,
        };
        let mut block = [0; 4096];
        Descriptor::encode(&header, &entries_of(&images), &ctx, &mut block).unwrap();
        let sealed = u32::from_le_bytes(block[4092..].try_into().unwrap());
        assert_eq!(sealed, checksum, "{position} {count}");
        blocks.push((position, block));
        if count == 250 {
            chain = sealed;
            home += count;
        }
        if count != 6 {
            blocks.extend((position + 1..).zip(images.iter().map(|i| *i.1)));
        }
    }
    // The last block is the six-entry descriptor, over the same position.
    let large = blocks.pop().unwrap();
    let tail = Tail {
        k: 1,
        c: 1,
        next: 5,
        chain: 0,
        flags: 0,
        epoch: 1,
        floor: 0,
    };
    let fits = store(&sole_tail(&image, &ctx, &tail), &blocks);
    let (c, _) = diagnose(&fits, &ctx, Retention::Retain).unwrap();
    assert_eq!((c.images, c.reads.ring, c.next), (505, 508, 5));
    assert_eq!(
        refusal(&store(&fits, &[large]), &ctx),
        Refusal::RingOverlap {
            position: 507,
            sequence: 4,
            required: 7,
            remaining: 6
        }
    );
    // The first descriptor lies where the sixth image would.
    assert!(matches!(
        reopen(&store(&fits, &[large]), &ctx),
        Err(RecoverError::Scan(_))
    ));
}

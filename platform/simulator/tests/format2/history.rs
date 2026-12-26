// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The end-to-end history of the task: format, first open, transaction 2,
//! checkpoint, transaction 3, power cut, installation, recovery tail, reopen.

use crate::{
    fixture::{Op, Volume},
    rig::{Do, formatted, peek, reader, reopen, run, selected},
};
use astrafs_core::{
    Block,
    format2::{
        envelope::Generation,
        journal::{
            descriptor::{Descriptor, End, Entry, Kind},
            image::check_metadata_image,
            scan::StopReason,
            tail::{Tail, TailSelection, Transition},
            writer::CommitOrder,
        },
        layout::TailSlot,
    },
};
use astrafs_simulator::Image;

const ORDERS: [CommitOrder; 2] = [CommitOrder::TwoFlush, CommitOrder::DataCheck];

fn slots(image: &Image, volume: &Volume) -> [Option<Tail>; 2] {
    let copy = |slot| {
        let block = peek(image, volume.ctx.group.tail_address(slot));
        Tail::decode(&block, slot, &volume.ctx).ok().map(|t| *t)
    };
    let read = |slot: TailSlot| {
        let [primary, mirror] = slot.copies().map(copy);
        assert_eq!(primary, mirror);
        primary
    };
    [read(TailSlot::A), read(TailSlot::B)]
}

fn descriptor(block: &Block, position: u64, volume: &Volume) -> (u64, u32, u64, u32) {
    let limit = Generation::AtMost(u64::MAX);
    let d = Descriptor::decode(block, position, limit, &volume.ctx).unwrap();
    let h = d.header();
    (h.sequence, h.chain, h.epoch, d.checksum())
}

/// Each step's tail fields come from the reachable-history table of
/// `doc/format1.md`; the checksums come from the blocks this run wrote.
#[test]
fn from_format_to_a_second_reopen() {
    for order in ORDERS {
        let (image, ctx, v1) = formatted(order, 64);
        let ring = ctx.group.ring_start();
        let first = Tail {
            k: 1,
            c: 1,
            next: ring,
            chain: 0,
            flags: 0,
            epoch: 0,
            floor: 0,
        };
        assert_eq!(slots(&image, &v1), [None, Some(first)]);
        v1.check(&mut reader(&image), &[]).unwrap();

        let mut v2 = v1.clone();
        let t2 = v2.apply(&[Op::Create("a"), Op::Write("a", 0, vec![21])]);
        let mut v3 = v2.clone();
        let t3 = v3.apply(&[Op::Write("a", 0, vec![31])]);
        // The power cut follows transaction 3's acknowledgement, before any
        // checkpoint of it.
        let history = run(
            &image,
            &v1.ctx,
            &[
                Do::Commit(t2.clone()),
                Do::Checkpoint,
                Do::Commit(t3.clone()),
            ],
        );
        let cut = history.finished;

        let d2 = descriptor(&peek(&cut, ring), ring, &v1);
        assert_eq!((d2.0, d2.1, d2.2), (2, 0, 1));
        let next = ring + 1 + t2.images.len() as u64;
        let d3 = descriptor(&peek(&cut, next), next, &v1);
        assert_eq!((d3.0, d3.1, d3.2), (3, d2.3, 1));
        let floor2 = Tail {
            k: 3,
            floor: 2,
            epoch: 1,
            ..first
        };
        let done2 = Tail {
            k: 4,
            c: 2,
            next,
            chain: d2.3,
            floor: 0,
            ..floor2
        };
        assert_eq!(slots(&cut, &v1), [Some(done2), Some(floor2)]);
        // The checkpoint installed transaction 2, and 3 is only in the ring.
        // Its homes and the old file block are still complete.
        v2.check(&mut reader(&cut), &[]).unwrap();
        for (home, block) in &t2.images {
            assert_eq!(peek(&cut, *home), **block);
        }
        // Both image sets, as the ring holds them.
        for (at, txn) in [(ring, &t2), (next, &t3)] {
            for (i, (_, block)) in (0..).zip(&txn.images) {
                assert_eq!(peek(&cut, at + 1 + i), **block);
            }
        }

        let (recovery, installed, damage) = reopen(&cut, &ctx).unwrap();
        assert!(damage.is_empty());
        let c = recovery.classification;
        assert_eq!((c.transactions, c.newest, c.discarded), (1, 3, None));
        assert_eq!(c.images, t3.images.len());
        assert_eq!(c.stop.reason, StopReason::End(End::Empty));
        let after3 = next + 1 + t3.images.len() as u64;
        let floor3 = Tail {
            k: 5,
            floor: 3,
            ..done2
        };
        let done3 = Tail {
            k: 6,
            c: 3,
            next: after3,
            chain: d3.3,
            epoch: 2,
            ..done2
        };
        assert_eq!(slots(&installed, &v1), [Some(done3), Some(floor3)]);
        assert_eq!(recovery.admission.tail(), &done3);
        assert_eq!((recovery.traffic.flushes, recovery.traffic.reads), (4, 1));
        // Homes, one summary block and two copies of two tails.
        assert_eq!(recovery.traffic.writes, t3.images.len() as u64 + 5);
        assert_eq!(recovery.tail_repairs, 0);
        v3.check(&mut reader(&installed), &[]).unwrap();

        let (again, last, _) = reopen(&installed, &ctx).unwrap();
        assert_eq!(again.classification.transactions, 0);
        assert_eq!((again.traffic.writes, again.traffic.flushes), (2, 2));
        assert_eq!(
            selected(&last, &ctx),
            Tail {
                k: 7,
                epoch: 3,
                ..done3
            }
        );
        assert!(matches!(
            again.classification.tails.selection,
            TailSelection::Pair {
                transition: Transition::Completion {
                    final_recovery: true
                },
                ..
            }
        ));
        v3.check(&mut reader(&last), &[]).unwrap();
        println!(
            "{order:?}: d2 {:#010x} at {ring}, d3 {:#010x} at {next}",
            d2.3, d3.3
        );

        // Negative control: the images of transaction 2 cannot stand in for
        // those of transaction 3, even with a matching entry.
        for (home, block) in &t2.images {
            let entry = Entry {
                home: *home,
                checksum: u32::from_le_bytes(block[4092..].try_into().unwrap()),
                kind: Kind::Metadata,
            };
            assert!(check_metadata_image(&entry, block, 2, &ctx).is_ok());
            assert!(check_metadata_image(&entry, block, 3, &ctx).is_err());
        }
    }
}

// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Transactions that go straight to the writer. Their order belongs to the caller and
//! stays: in the descriptor, the ring and the pins.

use crate::{
    desk::{Writer, volume_with},
    fixture::{Op as Act, Txn},
    grove::{context, leaf},
    rig::{borrow, both, formatted_with, peek, reader, store},
    tape::{ALL, Book, Follower, LIES, Lie, Tape, Told, fate, ranks, session, state},
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        journal::{
            tail::Tail,
            writer::{Clean, CommitOrder, Transaction},
        },
        mkfs::Integrity,
        tree::{Directory, Inodes, Orphans},
    },
};
use astrafs_simulator::{Image, Simulator};
use std::collections::BTreeMap;

pub const MODES: [Integrity; 3] = [
    Integrity::Off,
    Integrity::Experimental { data_check: false },
    Integrity::Experimental { data_check: true },
];

/// A leaf of one of three kinds that no other home, tag or sequence has.
pub fn image(ctx: &Context, home: u64, sequence: u64, tag: u64) -> Block {
    let keys: Vec<_> = (2 + tag % 90..12 + tag % 90).collect();
    match home % 3 {
        0 => leaf::<Inodes>(ctx, home, sequence, &keys),
        1 => leaf::<Orphans>(ctx, home, sequence, &keys),
        _ => leaf::<Directory>(ctx, home, sequence, &keys),
    }
}

/// An image with a checkpoint at sequence 8, which makes every fixture item old enough.
pub fn ground(journal: u32, blocks: u64, mode: Integrity) -> (Image, Context) {
    let (image, ctx) = volume_with(journal, blocks, mode);
    let (_, tape) = session(&image, &ctx, ALL, |tape, writer, _| {
        while writer.newest() < 8 {
            let sequence = writer.next_sequence().unwrap();
            let home = ctx.group.data_start() + 100;
            put(
                tape,
                writer,
                &[(home, self::image(&ctx, home, sequence, 0))],
            );
        }
        writer.checkpoint(tape, Clean::Never).unwrap();
    });
    (tape.sim.into_durable(), ctx)
}

/// A volume of 32 TiB with nothing but its tail, so that homes use the high half of an
/// address. A direct transaction of leaves needs no more.
fn high() -> (Image, Context) {
    let blocks = (1 << 33) + (1 << 20);
    let ctx = context(blocks, 1, 512, 1);
    let tail = Tail {
        k: 8,
        c: 8,
        next: ctx.group.ring_start(),
        chain: 0,
        flags: 0,
        epoch: 1,
        floor: 0,
    };
    let mut block = [0; 4096];
    tail.encode(&ctx, &mut block).unwrap();
    let blank = Simulator::new(blocks).unwrap().into_durable();
    (store(&blank, &both(&ctx, tail.slot(), block)), ctx)
}

pub fn put(tape: &mut Tape, writer: &mut Writer<'_>, images: &[(u64, Block)]) -> String {
    let images: Vec<_> = images.iter().map(|(home, b)| (*home, b)).collect();
    let transaction = Transaction {
        images: &images,
        data: &[],
        freed: &[],
        order: CommitOrder::TwoFlush,
    };
    format!("{:?}", writer.commit(tape, &transaction).unwrap())
}

pub fn told(images: &[(u64, Block)]) -> Vec<Told<'_>> {
    images.iter().map(|(home, b)| (*home, Some(b))).collect()
}

/// One session: some older pins, the transaction, and a later one that supersedes a part of
/// it. Then a checkpoint or a crash without one.
fn series(book: &mut Book, name: &str, soil: &(Image, Context), all: &[u64], checkpoint: bool) {
    let (start, ctx) = soil;
    let n = all.len();
    let mut last = BTreeMap::new();
    let mut fresh: Vec<_> = (0..2).map(|i| all.iter().max().unwrap() + 1 + i).collect();
    fresh.push(all[n / 2]);
    let watched: Vec<_> = all.iter().chain(&fresh[..2]).copied().collect();
    let name = format!(
        "{name}, {}",
        if checkpoint { "checkpoint" } else { "crash" }
    );
    let (_, tape) = session(start, ctx, ALL, |tape, writer, _| {
        let mut follower = Follower::at(writer);
        let first = [all[n - 1], all[0], all[n / 2]];
        let first = &first[..n.min(3)];
        for (step, homes) in [first, all, &fresh[..]].into_iter().enumerate() {
            let sequence = writer.next_sequence().unwrap();
            let tag = step as u64 * 7 + 1;
            let images: Vec<_> = homes
                .iter()
                .map(|home| (*home, image(ctx, *home, sequence, tag + home)))
                .collect();
            let from = tape.log.len();
            let result = put(tape, writer, &images);
            let ops = &tape.log[from..];
            let pinned = |home| writer.pinned(home).copied();
            follower.commit(ctx, ops, &told(&images), &[], false, pinned);
            // Up to its end the shorter session is the same as the other one.
            if checkpoint || n > 200 {
                let what = format!("{name}, step {step}");
                book.note(&what, &result, ops, &state(writer, &watched));
            }
            last.extend(images);
            for home in &watched {
                assert!(
                    writer.pinned(*home) == last.get(home),
                    "{name}: pin of {home}"
                );
            }
        }
        if checkpoint {
            let from = tape.log.len();
            let done = writer.checkpoint(tape, Clean::Never).unwrap();
            let state = state(writer, &watched);
            book.note(
                &format!("{name}, checkpoint"),
                &done,
                &tape.log[from..],
                &state,
            );
        }
    });
    let image = tape.sim.into_durable();
    let image = fate(book, &name, &image, ctx).unwrap();
    for (home, bytes) in last {
        assert!(peek(&image, home) == bytes, "{name}: home {home}");
    }
}

/// Every order for small and full transactions, in each mode.
#[test]
fn the_order_of_the_caller_stays() {
    let mut book = Book::new("direct");
    for (m, mode) in MODES.into_iter().enumerate() {
        let soil = ground(512, 4_000, mode);
        let base = soil.1.group.data_start() + 200;
        for n in [1, 2, 3, 17, 249, 250] {
            for lie in LIES {
                let all: Vec<_> = ranks(n, lie)
                    .iter()
                    .map(|r| base + 7 * *r as u64 + (r % 5) as u64)
                    .collect();
                // Large ones end both ways in one mode only.
                for checkpoint in [true, false] {
                    if n > 200 && checkpoint != (m == 1) && m != 0 {
                        continue;
                    }
                    let name = format!("{mode:?}, {n} images, {lie:?}");
                    series(&mut book, &name, &soil, &all, checkpoint);
                }
            }
        }
    }
    book.close(include_str!("main/direct.txt"));
}

/// Homes that differ in the high half of the address, and others in the low half only.
#[test]
fn homes_above_four_billion_blocks() {
    let mut book = Book::new("high");
    let soil = high();
    let base = soil.1.group.data_start() + 200;
    for lie in LIES {
        let all: Vec<_> = ranks(250, lie)
            .iter()
            .map(|r| base + ((*r as u64 % 3) << 32) + (*r as u64 / 3) * 3)
            .collect();
        assert!(all.iter().any(|h| h >> 33 == 1));
        series(&mut book, &format!("high, {lie:?}"), &soil, &all, true);
    }
    book.close(include_str!("main/high.txt"));
}

/// Transactions of any size that go around the ring several times, with the checkpoints
/// that [`submit`](astrafs_core::format2::journal::writer::GroupWriter::submit) runs.
#[test]
fn around_the_ring() {
    let mut book = Book::new("ring");
    let soil = ground(512, 4_000, MODES[1]);
    let ctx = &soil.1;
    let base = ctx.group.data_start() + 200;
    let watched: Vec<_> = (0..300).map(|i| base + i).collect();
    let mut last = BTreeMap::new();
    let (wrapped, tape) = session(&soil.0, ctx, ALL, |tape, writer, _| {
        let mut follower = Follower::at(writer);
        let mut rng = crate::rig::Rng(0x5249_4e47);
        let (mut wrapped, mut checkpoints) = (0, 0);
        // A long one is followed by a short one three times.
        for (i, n) in [250, 1, 97, 2, 200, 3, 250, 1, 64, 250, 2, 9, 180, 41, 5]
            .into_iter()
            .enumerate()
        {
            let sequence = writer.next_sequence().unwrap();
            let lie = Lie::Shuffled(rng.next());
            let from = rng.below(300 - n as u64);
            let images: Vec<_> = ranks(n, lie)
                .iter()
                .map(|r| base + from + *r as u64)
                .map(|home| (home, image(ctx, home, sequence, i as u64)))
                .collect();
            let refs: Vec<_> = images.iter().map(|(home, b)| (*home, b)).collect();
            let transaction = Transaction {
                images: &refs,
                data: &[],
                freed: &[],
                order: CommitOrder::TwoFlush,
            };
            let start = tape.log.len();
            let result = writer.submit(tape, &transaction, Clean::Never).unwrap();
            let ops = &tape.log[start..];
            // The checkpoint of a submit has a price of its own.
            let traffic = result.0.map(|c| c.traffic).unwrap_or_default();
            let own = (traffic.reads + traffic.writes + traffic.flushes) as usize;
            checkpoints += u64::from(result.0.is_some());
            let end = ctx.group.ring_start() + ctx.group.ring_len();
            wrapped += u64::from(follower.position + n as u64 >= end);
            let pinned = |home| writer.pinned(home).copied();
            follower.commit(ctx, &ops[own..], &told(&images), &[], false, pinned);
            book.note(
                &format!("{i}, {n} images"),
                &result,
                ops,
                &state(writer, &watched),
            );
            last.extend(images);
        }
        assert!(checkpoints >= 3, "{checkpoints}");
        wrapped
    });
    assert!(wrapped >= 2, "{wrapped}");
    let image = fate(&mut book, "ring", &tape.sim.into_durable(), ctx).unwrap();
    for (home, bytes) in last {
        assert!(peek(&image, home) == bytes, "home {home}");
    }
    book.close(include_str!("main/ring.txt"));
}

/// The images of a fixture transaction in another order.
pub fn laid(txn: &Txn, lie: Lie) -> Txn {
    Txn {
        images: ranks(txn.images.len(), lie)
            .iter()
            .map(|r| txn.images[*r].clone())
            .collect(),
        ..txn.clone()
    }
}

/// Real file data with real mappings: two flushes with and without digests, and one flush
/// with them. The images lie in any order, and the data stays strictly ascending.
#[test]
fn file_data_beside_images_in_any_order() {
    let mut book = Book::new("data");
    for (order, mode) in [
        (CommitOrder::TwoFlush, MODES[0]),
        (CommitOrder::TwoFlush, MODES[1]),
        (CommitOrder::DataCheck, MODES[2]),
    ] {
        for lie in LIES {
            let (image, ctx, mut volume) = formatted_with(order, 128, mode);
            let name = format!("{order:?}, {mode:?}, {lie:?}");
            let (_, tape) = session(&image, &ctx, ALL, |tape, writer, _| {
                let mut follower = Follower::at(writer);
                for (i, acts) in [
                    vec![Act::Mkdir("d"), Act::Create("a"), Act::Create("b")],
                    vec![
                        Act::Write("a", 0, vec![1, 2, 3]),
                        Act::Write("b", 5, vec![4]),
                    ],
                    vec![
                        Act::Write("a", 1, vec![5]),
                        Act::Create("c"),
                        Act::Write("c", 0, vec![6, 7]),
                    ],
                    vec![Act::Touch("b")],
                ]
                .iter()
                .enumerate()
                {
                    let txn = laid(&volume.apply(acts), lie);
                    let from = tape.log.len();
                    let done = borrow(&txn, |t| writer.commit(tape, t)).unwrap();
                    let images: Vec<_> = txn.images.iter().map(|(h, b)| (*h, Some(&**b))).collect();
                    let data: Vec<_> = txn.data.iter().map(|(h, b)| (*h, &**b)).collect();
                    let ops = &tape.log[from..];
                    let check = order == CommitOrder::DataCheck;
                    let pinned = |home| writer.pinned(home).copied();
                    follower.commit(&ctx, ops, &images, &data, check, pinned);
                    let homes: Vec<_> = volume.homes.keys().copied().collect();
                    book.note(&format!("{name}, {i}"), &done, ops, &state(writer, &homes));
                }
            });
            let image = fate(&mut book, &name, &tape.sim.into_durable(), &ctx).unwrap();
            volume.check(&mut reader(&image), &[]).unwrap();
        }
    }
    book.close(include_str!("main/data.txt"));
}

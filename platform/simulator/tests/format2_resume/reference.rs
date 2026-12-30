// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The results of the synchronous lookup, saved with the code of `3b7ba56`, before any of
//! it was shared with the other driver.
//!
//! `lookups.txt` has a line for each tree with sums that a person can read and a hash of
//! every detail: the item, each claim of the path, the error, the counts, the addresses
//! read and whether the group has stopped. The driver that waits for each read has to give
//! the same for every single lookup. To see the details or to write the file of
//! another base:
//!
//! ```sh
//! ASTRAFS_LOOKUPS=lookups.txt ASTRAFS_LOOKUP_DETAILS=details.txt \
//!   cargo test --release -p astrafs-simulator --test format2_resume reference::
//! ```

use crate::{
    desk::session,
    forest::{
        DAMAGES, MODES, Outcome, PLACES, Place, Stand, damage, delayed, direct, empty_root, model,
        on_stand, plant, probes, put, soil,
    },
    grove::Kind,
    rig::store,
};
use astrafs_core::format2::tree::{Directory, Extents, Inodes, Orphans};
use astrafs_simulator::Simulator;
use std::fmt::Write;

fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
}

#[derive(Default)]
struct Book {
    lines: String,
    details: String,
}

impl Book {
    fn page(&mut self, what: &str, outcomes: &[(u64, Outcome)]) {
        let mut text = String::new();
        for (key, outcome) in outcomes {
            writeln!(text, "{what},{key},{outcome:?}").unwrap();
        }
        let sum = |f: fn(&Outcome) -> u64| outcomes.iter().map(|o| f(&o.1)).sum::<u64>();
        writeln!(
            self.lines,
            "{what},lookups={},found={},errors={},stopped={},visits={},reads={},pins={},steps={},hash={:016x}",
            outcomes.len(),
            sum(|o| o.item.is_some().into()),
            sum(|o| o.error.is_some().into()),
            sum(|o| o.stopped.into()),
            sum(|o| o.counts.visits),
            sum(|o| o.counts.reads),
            sum(|o| o.counts.pin_hits),
            sum(|o| o.counts.steps),
            fnv(&text),
        )
        .unwrap();
        self.details += &text;
    }
}

fn healthy<K: Kind>(book: &mut Book) {
    for mode in MODES {
        let soil = soil(mode);
        for level in 0..8 {
            for place in PLACES {
                let (outcomes, _) = on_stand::<K, _>(&soil, level, place, |sim, writer, stand| {
                    let all = probes(stand).into_iter().map(|key| {
                        let outcome = direct(writer, sim, &soil.1, &stand.root, key);
                        outcome.check(stand, key);
                        let later = delayed(writer, sim, &soil.1, &stand.root, key);
                        assert_eq!(later, outcome, "{key}");
                        (key, outcome)
                    });
                    all.collect::<Vec<_>>()
                });
                let what = format!("{:?},{mode:?},level={level},{place:?}", K::MAGIC);
                book.page(&what, &outcomes);
            }
        }
        // A root leaf without a key.
        let mut sim = Simulator::reopen(soil.0.clone());
        let ctx = &soil.1;
        let outcomes = session(&mut sim, ctx, |sim, writer, _| {
            let home = ctx.group.data_start() + 40;
            let page = empty_root::<K>(ctx, home, writer.next_sequence().unwrap());
            put(writer, sim, &[(home, page)]);
            [0, 1, 77, u64::MAX].map(|key| {
                let outcome = direct(writer, sim, ctx, &K::root(home, 0), key);
                let later = delayed(writer, sim, ctx, &K::root(home, 0), key);
                assert_eq!(later, outcome);
                assert_eq!((outcome.item, outcome.path.len()), (None, 1));
                (key, outcome)
            })
        });
        let what = format!("{:?},{mode:?},empty", K::MAGIC);
        book.page(&what, &outcomes.unwrap().1);
    }
}

/// Each damage to each block of one path, at home.
fn damaged<K: Kind>(book: &mut Book) {
    let soil = soil(MODES[0]);
    let ctx = &soil.1;
    for level in [0, 3, 7] {
        let mut sim = Simulator::reopen(soil.0.clone());
        let made = session(&mut sim, ctx, |sim, writer, _| {
            let stand: Stand<K> = plant(
                writer,
                sim,
                ctx,
                level,
                Place::Homes,
                0x4b + u64::from(level),
            );
            (stand, writer.newest())
        });
        let (stand, newest) = made.unwrap().1;
        let image = sim.into_durable();
        let key = stand.keys[stand.keys.len() / 2];
        let mut outcomes = Vec::new();
        for (home, ..) in model(&stand, key).path {
            for how in 0..DAMAGES {
                let bad = damage::<K>(&stand.blocks[&home], how, newest);
                // Each in a group of its own, because the first one can stop it.
                let [outcome, later] = [direct::<K>, delayed::<K>].map(|driver| {
                    let mut sim = Simulator::reopen(store(&image, &[(home, bad)]));
                    let outcome = session(&mut sim, ctx, |sim, writer, _| {
                        driver(writer, sim, ctx, &stand.root, key)
                    });
                    outcome.unwrap().1
                });
                assert_eq!(later, outcome, "damage {how} of {home}");
                outcomes.push((how as u64, outcome));
            }
        }
        book.page(&format!("{:?},damaged,level={level}", K::MAGIC), &outcomes);
    }
}

#[test]
fn lookups_give_what_they_gave_before() {
    let mut book = Book::default();
    healthy::<Inodes>(&mut book);
    healthy::<Orphans>(&mut book);
    healthy::<Directory>(&mut book);
    healthy::<Extents>(&mut book);
    damaged::<Inodes>(&mut book);
    damaged::<Orphans>(&mut book);
    damaged::<Directory>(&mut book);
    damaged::<Extents>(&mut book);
    for (variable, text) in [
        ("ASTRAFS_LOOKUPS", &book.lines),
        ("ASTRAFS_LOOKUP_DETAILS", &book.details),
    ] {
        if let Ok(path) = std::env::var(variable) {
            std::fs::write(path, text).unwrap();
        }
    }
    let saved = include_str!("lookups.txt");
    assert_eq!(book.lines.lines().count(), saved.lines().count());
    for (now, before) in book.lines.lines().zip(saved.lines()) {
        assert_eq!(now, before);
    }
}

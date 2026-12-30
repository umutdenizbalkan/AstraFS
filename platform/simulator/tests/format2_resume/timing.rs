// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! CPU time of lookups on a device without a cost of its own. Run it alone, and compare
//! two builds in turns:
//!
//! ```sh
//! cargo test --release -p astrafs-simulator --test format2_resume timing:: -- --ignored --nocapture
//! ```

use crate::{
    forest::{MODES, Place, Stand, on_stand, soil},
    grove::Kind,
    stacks::Flat,
};
use astrafs_core::format2::{
    tree::{Directory, Extents, Inodes, Orphans, lookup},
    view::View,
};
use std::time::Instant;

const ROUNDS: usize = 40;
const PASSES: usize = 400;

/// The fastest and the median round, in ns for each lookup.
pub fn time(what: &str, lookups: usize, mut pass: impl FnMut()) {
    let mut rounds: Vec<_> = (0..ROUNDS)
        .map(|_| {
            let from = Instant::now();
            for _ in 0..PASSES {
                pass();
            }
            from.elapsed().as_nanos() as f64 / (PASSES * lookups) as f64
        })
        .collect();
    rounds.sort_by(f64::total_cmp);
    println!(
        "TIME,{what},min={:.1},median={:.1}",
        rounds[0],
        rounds[ROUNDS / 2]
    );
}

fn kind<K: Kind>() {
    let soil = soil(MODES[0]);
    for (level, place) in [
        (0, Place::Pins),
        (3, Place::Pins),
        (3, Place::Homes),
        (7, Place::Homes),
    ] {
        on_stand::<K, _>(&soil, level, place, |sim, writer, stand: &Stand<K>| {
            let mut device = Flat::of(sim);
            let what = format!("{:?},level={level},{place:?}", K::MAGIC);
            let mut page = [0; 4096];
            time(&format!("direct,{what}"), stand.keys.len(), || {
                for key in &stand.keys {
                    let mut view = View::new(&mut device, writer);
                    let found = lookup(&mut view, &stand.root, *key, &mut page).unwrap();
                    assert!(found.item.is_some());
                }
            });
        });
    }
}

#[test]
#[ignore = "a measurement"]
fn cpu() {
    kind::<Inodes>();
    kind::<Orphans>();
    kind::<Directory>();
    kind::<Extents>();
}

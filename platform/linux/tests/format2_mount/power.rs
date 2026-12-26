// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Power cuts below the file system. The image lies on a recorder that knows which
//! writes a flush has covered. A cut keeps those and any part of the others.

use crate::{
    DATA_CHECK, DIGESTS, Mounted, PLAIN, Rng, clean, format,
    model::{Session, Tree, difference, walk},
    recorder::Recorder,
    seeds, sound,
};
use std::{fs, path::Path};
use tempfile::tempdir;

/// The tree is that of the last acknowledged step or of the one after it.
fn holds(found: &Path, states: &[Mark], cut: usize, seed: u64) {
    let last = states.iter().rposition(|s| s.at <= cut).unwrap();
    let found = walk(found);
    let next = states.get(last + 1).map_or(&[][..], |s| &s.maybe);
    let old = difference(&found, &states[last].tree.seen());
    assert!(
        old.is_none() || next.iter().any(|t| difference(&found, &t.seen()).is_none()),
        "seed {seed} cut {cut} after step {last}: {old:?}"
    );
}

/// The state after a step, those on the way to it, and the end of its log.
struct Mark {
    at: usize,
    tree: Tree,
    maybe: Vec<Tree>,
}

fn cuts(mode: &[&str], seed: u64) {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 2_500, mode);
    let recorder = Recorder::start(&image);
    // A checkpoint in the middle of the steps, too.
    let options = ["--idle-checkpoint", "0.004"];
    let mounted = Mounted::start(&recorder.image(), &root, &options);
    let mut session = Session::new(&root, seed);
    let mut states = vec![Mark {
        at: 0,
        tree: session.tree.clone(),
        maybe: Vec::new(),
    }];
    for step in 0..250 {
        session
            .step()
            .unwrap_or_else(|e| panic!("seed {seed} step {step}: {e}"));
        if step % 25 == 0 {
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        states.push(Mark {
            at: recorder.len(),
            tree: session.tree.clone(),
            maybe: std::mem::take(&mut session.maybe),
        });
    }
    session.close_all();
    mounted.finish();
    let log = recorder.stop();
    let mut rng = Rng::new(seed + 9);
    for round in 0..24 {
        let cut = rng.below(log.events.len() + 1);
        log.cut(cut, round % 5, &mut rng, &image);
        sound(&image);
        if round % 3 != 0 {
            let mounted = Mounted::start(&image, &root, &[]);
            holds(&root, &states, cut, seed);
            mounted.finish();
            clean(&image);
            continue;
        }
        // The power fails again in the recovery or in the unmount after it.
        let recorder = Recorder::start(&image);
        let mounted = Mounted::start(&recorder.image(), &root, &[]);
        holds(&root, &states, cut, seed);
        mounted.finish();
        let again = recorder.stop();
        for keep in [0, 2, 4] {
            let second = rng.below(again.events.len() + 1);
            again.cut(second, keep, &mut rng, &image);
            sound(&image);
            let mounted = Mounted::start(&image, &root, &[]);
            holds(&root, &states, cut, seed);
            mounted.finish();
            clean(&image);
        }
    }
    println!(
        "POWER seed {seed}: {} events, 48 restarts",
        log.events.len()
    );
}

#[test]
#[ignore = "requires FUSE"]
fn power_cuts_plain() {
    seeds(800, 3).into_iter().for_each(|seed| cuts(PLAIN, seed));
}

#[test]
#[ignore = "requires FUSE"]
fn power_cuts_digests() {
    seeds(900, 3)
        .into_iter()
        .for_each(|seed| cuts(DIGESTS, seed));
}

#[test]
#[ignore = "requires FUSE"]
fn power_cuts_data_check() {
    seeds(1000, 3)
        .into_iter()
        .for_each(|seed| cuts(DATA_CHECK, seed));
}

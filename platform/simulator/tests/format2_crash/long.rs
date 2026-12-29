// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Random histories with fixed seeds. Every operation is judged when it is done, so
//! the first failure ends the shortest failing prefix, and that is what a test prints.
//! `CRASH_REPLAY=mode,blocks,rounds,acts,faults,seed,more` with the test `replay` runs one
//! history again. The failed test prints the line.

use crate::{
    bench::{MODES, Mode},
    life::{Counts, MORE, More, Shape, history},
    play::brief,
    rig::Rng,
};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

fn run(shape: Shape, seed: u64) -> Counts {
    let mut rng = Rng(seed);
    let mut acts = Vec::new();
    let result = catch_unwind(AssertUnwindSafe(|| {
        history(
            &shape,
            &mut |act| acts.push(brief(&format!("{act:?}"))),
            &mut |n| rng.below(n),
        )
    }));
    match result {
        Ok(counts) => {
            println!("{} {shape:?} seed={seed:#x} {counts:?}", label(&shape));
            counts
        }
        Err(cause) => {
            let mode = MODES
                .iter()
                .position(|m| format!("{m:?}") == format!("{:?}", shape.mode));
            println!(
                "FAILED after {} acts. CRASH_REPLAY={},{},{},{},{},{seed},{}",
                acts.len(),
                mode.unwrap(),
                shape.blocks,
                shape.rounds,
                shape.acts,
                shape.faults,
                MORE.iter().position(|m| *m == shape.more).unwrap()
            );
            acts.iter().for_each(|a| println!("    {a}"));
            resume_unwind(cause);
        }
    }
}

fn label(shape: &Shape) -> &'static str {
    if shape.faults == 0 { "LONG" } else { "FAULTS" }
}

/// Small groups are full most of the time, and all of them have the smallest ring.
const SIZES: [u64; 3] = [90, 300, 900];

fn set(mode: Mode, seeds: std::ops::Range<u64>, rounds: usize, faults: usize, more: More) {
    let mut all = Counts::default();
    for seed in seeds {
        let shape = Shape {
            mode,
            blocks: SIZES[seed as usize % SIZES.len()],
            rounds,
            acts: 12,
            faults,
            more,
        };
        let base = match (more, faults) {
            (More::Nothing, 0) => 0x2c60_1000,
            (More::Nothing, _) => 0x2c60_2000,
            (More::Links, _) => 0x2c70_1000,
            (More::Attributes, _) => 0x2c80_1000,
        };
        let c = run(shape, base + seed);
        all += c;
    }
    println!(
        "{} in all, {mode:?}: {all:?}",
        if faults == 0 { "LONG" } else { "FAULTS" }
    );
    assert!(all.commits > 0 && all.deepest > 4);
    if faults == 0 {
        assert!(all.full > 0);
    } else {
        assert!(all.right > 0 && all.refused > 0 && all.lost > 0, "{all:?}");
    }
}

/// Does nothing without the variable.
#[test]
fn replay() {
    let Ok(line) = std::env::var("CRASH_REPLAY") else {
        return;
    };
    let n: Vec<u64> = line.split(',').map(|n| n.parse().unwrap()).collect();
    let shape = Shape {
        mode: MODES[n[0] as usize],
        blocks: n[1],
        rounds: n[2] as usize,
        acts: n[3],
        faults: n[4] as usize,
        more: MORE[n.get(6).map_or(0, |n| *n as usize)],
    };
    run(shape, n[5]);
}

macro_rules! runs {
    ($($short:ident $long:ident $mode:literal $faults:literal $more:ident,)*) => { $(
        #[test]
        fn $short() {
            set(MODES[$mode], 0..6, 40, $faults, More::$more);
        }

        #[test]
        #[ignore = "the long matrix has a job of its own"]
        fn $long() {
            // Those with faults take longer.
            let last = if $faults == 0 { 46 } else { 21 };
            set(MODES[$mode], 6..last, 250, $faults * 2, More::$more);
        }
    )* };
}

runs! {
    histories_plain long_histories_plain 0 0 Nothing,
    histories_digests long_histories_digests 1 0 Nothing,
    histories_data_check long_histories_data_check 2 0 Nothing,
    faults_plain long_faults_plain 0 8 Nothing,
    faults_digests long_faults_digests 1 8 Nothing,
    faults_data_check long_faults_data_check 2 8 Nothing,
    symlinks_plain long_symlinks_plain 0 4 Links,
    symlinks_digests long_symlinks_digests 1 4 Links,
    symlinks_data_check long_symlinks_data_check 2 4 Links,
    attributes_plain long_attributes_plain 0 4 Attributes,
    attributes_digests long_attributes_digests 1 4 Attributes,
    attributes_data_check long_attributes_data_check 2 4 Attributes,
}

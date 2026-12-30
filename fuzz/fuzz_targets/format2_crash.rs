// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Whole histories of a group with crashes: names, files, reclamation, checkpoints and
//! restarts. The input chooses the operations, where the power or the system goes, what
//! the device keeps, and one damaged journal block between completed recoveries.
//! `platform/simulator/tests/format2_crash/life.rs` judges every step.

#![no_main]
#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_files/bench.rs"]
mod bench;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_trees/desk.rs"]
mod desk;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2/fixture.rs"]
mod fixture;
#[allow(dead_code, unused_imports)]
#[path = "../../platform/simulator/tests/format2_files/generated.rs"]
mod generated;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_files/graft.rs"]
mod graft;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_trees/grove.rs"]
mod grove;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_crash/judge.rs"]
mod judge;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_names/model.rs"]
mod kin;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_orphans/lab.rs"]
mod lab;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_crash/life.rs"]
mod life;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_files/model.rs"]
mod model;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_crash/play.rs"]
mod play;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2/rig.rs"]
mod rig;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_crash/truth.rs"]
mod truth;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_names/world.rs"]
mod world;

use astrafs_properties::format2::Fields;
use bench::MODES;
use libfuzzer_sys::fuzz_target;
use life::{MORE, Shape, history};

fuzz_target!(|input: &[u8]| {
    let mut fields = Fields::new(input);
    let choice = usize::from(fields.u8());
    let shape = Shape {
        mode: MODES[choice % 3],
        blocks: [90, 300][choice / 3 % 2],
        // Long histories with fixed seeds are in the simulator tests.
        rounds: 5,
        acts: 5,
        faults: choice / 6 % 3,
        more: MORE[choice / 18 % 3],
    };
    let mut pick = |n: u64| u64::from(fields.u16()) % n;
    history(&shape, &mut |_| {}, &mut pick);
});

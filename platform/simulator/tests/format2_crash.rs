// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Crash qualification with real metadata operations (AFS-META2c.6).
//! `doc/format2-crash.md` has the coverage table and the results.

#[allow(dead_code)]
#[path = "format2_files/bench.rs"]
mod bench;
#[allow(dead_code)]
#[path = "format2_trees/desk.rs"]
mod desk;
#[allow(dead_code)]
#[path = "format2/fixture.rs"]
mod fixture;
#[allow(dead_code, unused_imports)]
#[path = "format2_files/generated.rs"]
mod generated;
#[allow(dead_code)]
#[path = "format2_files/graft.rs"]
mod graft;
#[allow(dead_code)]
#[path = "format2_trees/grove.rs"]
mod grove;
#[allow(dead_code)]
#[path = "format2_files/model.rs"]
mod model;
#[allow(dead_code)]
#[path = "format2_names/plant.rs"]
mod plant;
#[allow(dead_code)]
#[path = "format2/rig.rs"]
mod rig;
#[allow(dead_code)]
#[path = "format2_names/volume.rs"]
mod volume;
#[allow(dead_code)]
#[path = "format2_names/world.rs"]
mod world;

#[allow(dead_code)]
#[path = "format2_orphans/lab.rs"]
mod lab;

#[allow(dead_code)]
#[path = "format2_names/model.rs"]
mod kin;

#[path = "format2_crash/costs.rs"]
mod costs;
#[path = "format2_crash/deep.rs"]
mod deep;
#[path = "format2_crash/faults.rs"]
mod faults;
#[path = "format2_crash/groups.rs"]
mod groups;
#[path = "format2_crash/judge.rs"]
mod judge;
#[path = "format2_crash/life.rs"]
mod life;
#[path = "format2_crash/long.rs"]
mod long;
#[path = "format2_crash/matrix.rs"]
mod matrix;
#[path = "format2_crash/matrix_runs.rs"]
mod matrix_runs;
#[path = "format2_crash/near_full.rs"]
mod near_full;
#[allow(dead_code)]
#[path = "format2_crash/play.rs"]
mod play;
#[allow(dead_code)]
#[path = "format2_crash/truth.rs"]
mod truth;
#[path = "format2_crash/window.rs"]
mod window;

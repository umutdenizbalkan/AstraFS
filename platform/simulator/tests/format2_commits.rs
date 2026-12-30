// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The exact behavior of format 2 commits (AFS-KCORE1b): what each one issues, refuses and
//! leaves behind, for transactions in any order. `doc/kcore1.md` maps each requirement to a
//! test here.

#[allow(dead_code)]
#[path = "format2_trees/desk.rs"]
mod desk;
#[allow(dead_code)]
#[path = "format2/fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "format2_trees/grove.rs"]
mod grove;
#[allow(dead_code)]
#[path = "format2/rig.rs"]
mod rig;
#[allow(dead_code)]
#[path = "format2_names/world.rs"]
mod world;

#[path = "format2_commits/costs.rs"]
mod costs;
#[path = "format2_commits/crash.rs"]
mod crash;
#[path = "format2_commits/direct.rs"]
mod direct;
#[path = "format2_commits/plans.rs"]
mod plans;
#[path = "format2_commits/refusals.rs"]
mod refusals;
#[path = "format2_commits/tape.rs"]
mod tape;

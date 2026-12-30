// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Exact lookups that can wait for their reads, and the stack of the operations that a
//! kernel would need (AFS-KCORE1a). `doc/kcore1.md` maps each requirement to a test here.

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
#[path = "format2/stack.rs"]
mod stack;

#[path = "format2_resume/forest.rs"]
mod forest;
#[path = "format2_resume/health.rs"]
mod health;
#[path = "format2_resume/inline.rs"]
mod inline;
#[path = "format2_resume/moving.rs"]
mod moving;
#[path = "format2_resume/reference.rs"]
mod reference;
#[path = "format2_resume/schedule.rs"]
mod schedule;
#[path = "format2_resume/stacks.rs"]
mod stacks;
#[path = "format2_resume/timing.rs"]
mod timing;
